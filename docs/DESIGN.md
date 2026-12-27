# gStore-rust 设计文档

用Rust重写[pkumod/gStore](https://github.com/pkumod/gStore)的主干。本文记录架构、与原C++实现的对应关系,以及取舍。

## 1. gStore是什么

gStore是北大的RDF三元组存储/图数据库:把RDF数据(三元组`<主语,谓语,宾语>`)存成图,用SPARQL做子图匹配查询。原仓库约13万行C++,模块包括Parser、KVstore、Database、Query、Signature(VS-tree)、Server、Cluster、GRPC等。

核心数据通路(主干)是:
```
RDF文件 → RDF解析 → 字典编码(string↔id) → 六重索引存储 → 落盘
SPARQL → SPARQL解析 → BGP查询计划 → 索引匹配+连接 → FILTER → 结果集
```

Rust重写从这条主干起步,后续阶段补齐了上游的外围(服务器、`/api`协议、事务、推理、PFN、批量构建等,对照见`docs/CPP_PARITY.md`)。本文§2–§7描述**当前**架构,§8是初版时的差异记录(历史)。分层总览:

```text
bin/(gbuild gquery gserver gconsole …)
  └─ 服务器:server.rs(单库SPARQL协议) · http_api.rs + gapi/(多库REST + 上游/api) · console/
       └─ db::Database 门面(构建/打开/保存/查询/更新/事务/备份/推理/PFN)
            ├─ parser/(RDF读取器、SPARQL查询+更新)
            ├─ query/(两套执行器:物化的engine.rs、流式的topk.rs;优化器、候选集、VS-tree策略)
            ├─ reason/、pfn/、analytics/(推理、用户函数、图函数)
            └─ 存储:dict/ + store/(内存、TripleSource接缝) · kvstore/(磁盘布局) · backend/(RocksDB) · bulk/(批量构建)
```

## 2. 核心数据模型(对应`src/Util/GlobalTypedef.h`)

gStore用整数ID表示RDF项,并用ID区间区分类别:

| 类别 | C++类型 | Rust类型 | ID空间 |
|------|---------|----------|--------|
| 实体(IRI/空节点) | `TYPE_ENTITY_LITERAL_ID`(u32) | `EntityId`/`EntityLiteralId`(u32) | `[0, LITERAL_FIRST_ID)` |
| 字面量(Literal) | 同上 | 同上 | `[LITERAL_FIRST_ID, 2*LITERAL_FIRST_ID)` |
| 谓语(Predicate) | `TYPE_PREDICATE_ID`(int) | `PredId`(u32) | 独立空间`[0, …)` |

- `LITERAL_FIRST_ID = 2_000_000_000`,与原版一致。宾语位置的ID只要`>= LITERAL_FIRST_ID`就是字面量,否则是实体。这样一个`u32`既能当实体ID也能当字面量ID,查询时无需额外类型标志。
- 无效ID:实体/字面量用`u32::MAX`(`INVALID_ENTITY_LITERAL_ID`),谓语用单独的`NONE`。

RDF项(对应`src/Util/Triple.h`):
- `Term`:`Iri(String)` | `Literal{value, datatype, lang}` | `Blank(String)`
- `Triple`:三个`Term`
- 宾语类型`ObjectType{Entity, Literal}`,对应`TripleWithObjType`。

## 3. 字典层(对应`KVstore`的entity2id/literal2id/predicate2id + id2*)

`src/dict`提供string↔id双向映射,三套独立的interner:实体、字面量、谓语。字典的键是RDF项的存储形式(`Term::dict_key`:IRI写成`<…>`,空节点`_:label`,字面量`"…"`加`@lang`或`^^<dt>`)。字面量对外暴露的ID = 内部下标 + `LITERAL_FIRST_ID`。

- **内存字典**:每个串只存一次(`Arc<str>`),串→id一侧是开放寻址的id表,id→串一侧是向量;三个interner各是写时复制的`Arc<InternerData>`,克隆O(1),第一次改动只复制被改的那个。从存储读入的字典每个词只分配一个串(`Dictionary::from_shared`;其它调用者用`from_slots`),id表分批填充(`IdTable::of`:64个词的位置一起预取再一起写,处理器不必逐个等内存)。
- **磁盘字典**:磁盘布局的字典在`kvstore.kv`里(`*2id` B+树 + `id2*` IvArray,对应上游的SS/SI/II/IS B+树);Stream模式经out-of-core的`DiskDict`与有界缓存访问,不整体载入。RocksDB布局的字典在RocksDB的列族里。
- 对外API返回`TermStr`(内存时是借用,磁盘时是`Arc<str>`)。
- **id回收**:删除后无人引用的id先retire,没有更早的`DictPin`存活时才release,最低id优先复用(见`docs/STORAGE_BACKEND.md`"字典"与"id回收")。
- 所有读取器、SPARQL词法器与项构造函数共用`model::term`的一套项校验规则(语言标签、空节点标签、IRIREF),所以每个存进字典的项都能经严格的N-Triples读取器读回。

## 4. 存储层(对应`KVstore`的subID2values/objID2values/preID2values)

原版KVstore为每个主语/宾语/谓语维护一个值列表(VList),编码成紧凑字节块存进B+树。其布局(见`KVstore.h`顶部注释):
- `s2xx`:subID → 该主语的 (谓语,宾语) 列表 ⇒ 支持 `s→p*`、`s→o*`、`sp→o*`、`s→(p,o)*`
- `o2xx`:objID → 该宾语的 (谓语,主语) 列表 ⇒ 支持 `o→p*`、`o→s*`、`op→s*`、`o→(p,s)*`
- `p2xx`:preID → 该谓语的 (主语,宾语) 对列表 ⇒ 支持 `p→s*`、`p→o*`、`p→(s,o)*`
- 派生:`so→p`(`getpreIDlistBysubIDobjID`),`spo`存在性(`existThisTriple`)

`src/store`的`TripleStore`用同样的索引划分,覆盖全部7类三元组模式:

| 模式 | 已知 | 走的索引 |
|------|------|----------|
| `s p o` | 全已知 | exist检查 |
| `s p ?` | 主+谓 | s2po |
| `s ? o` | 主+宾 | so2p / s2po过滤 |
| `? p o` | 谓+宾 | o2ps |
| `s ? ?` | 主 | s2po |
| `? p ?` | 谓 | p2so |
| `? ? o` | 宾 | o2ps |
| `? ? ?` | 全未知 | 全表扫描 |

内存表示:`HashMap<key, Vec<(a,b)>>` + 排序去重,提供二分/合并连接所需的有序列表。

> 现状(Phase 6 后):三张有序邻接表放在一个`Arc`包着的`StoreData`里,`TripleStore`写时复制(克隆O(1),第一次写复制一次);批量写`insert_many`/`remove_many`一趟归并进每个被触及的列表;每个谓词的去重subject/object数精确维护。所有后端返回列表都遵守`TripleSource`的顺序契约(见`docs/STORAGE_BACKEND.md`"读面契约")。向空store批量载入(`bulk_load`)只按主语排序一次:宾语索引由这个顺序经基数排序得到,每个谓词的列表再从两个索引里分发出来(谓词很多、或输入已按谓词有序时仍走原来的排序)。store还记着查询算出的东西(谓词的去重宾语、组的大小、值的顺序、实体集合,见§10"第三轮"),副本带走它们,并与原件共享没有被写动过的部分。

## 5. 解析层(对应`src/Parser`)

**RDF读取器**(`src/parser`):

- N-Triples、N-Quads、Turtle、TriG从任意`BufRead`**流式**读取,内存有界:`stream::CharSource`逐字符解码(只保留读缓冲与少量前瞻),`StatementSink`逐语句接收结果并决定语法错误的含义(严格:失败;宽容:记录到上游的`parse_error.log`、跳过该语句继续,同上游`RDFParser`),单个记号的长度有上限(`rdf_max_token_size`)。Turtle/TriG支持`@prefix`/`@base`与SPARQL风格的`PREFIX`/`BASE`、前缀名、`a`、谓宾列表与宾语列表、`[ … ]`空节点属性列表与`( … )`集合(嵌套深度上限256)、各类字面量。
- RDF/XML、JSON-LD、RDFa整篇解析。
- `stream::BlankLabeler`给空节点命名:批量导入时每篇文档一个作用域,两份文件(或两次`gadd`/`batchInsert`)的空节点永不合并;产出的每个标签都是合法的空节点标签,能被导出再读回。
- `parser::import`是批量导入的入口:按扩展名选格式、目录与URL、宽容/严格模式、命名图;`bulk`在其上做外部排序的批量构建(§7)。

**SPARQL**(`src/parser/sparql`):手写词法器 + 递归下降解析,产出`ast.rs`的AST(对应上游的`QueryTree`)。覆盖SPARQL 1.1查询与更新:

- 查询形式:`SELECT`(含表达式投影、`DISTINCT`/`REDUCED`)、`ASK`、`CONSTRUCT`、`DESCRIBE`;
- 图模式代数`GraphPattern`:BGP、属性路径、`Join`、`UNION`、`OPTIONAL`(`LeftJoin`)、`MINUS`、`FILTER`(含`EXISTS`/`NOT EXISTS`)、`BIND`、`VALUES`、子查询、`GRAPH`、`SERVICE`;
- 聚合、`GROUP BY`、`HAVING`、`ORDER BY`、`LIMIT`/`OFFSET`;
- 更新:`INSERT DATA`/`DELETE DATA`、`DELETE/INSERT … WHERE`(含`WITH`/`USING`)、`LOAD`、`CLEAR`、`DROP`、`CREATE`、`ADD`/`MOVE`/`COPY`;
- gStore扩展:高级图函数(`shortestPath(…)`、`PR(…)`等,见`analytics::gfun`)与`PFN.name({…})`(见`docs/PFN.md`)。

数据集子句`FROM`/`FROM NAMED`不支持。

## 6. 查询引擎(对应`src/Query` + `src/Database/Executor|Join|Optimizer`)

求值器`query::engine::Evaluator`对任何实现了`TripleSource`读接缝的后端运行(内存`TripleStore`、Stream模式的`DiskTriples`、RocksDB、事务覆盖层、`cluster::ShardedStore`),所以同一套优化器与执行器服务所有布局。

**两套执行器**(都在`Evaluator`上):

- **物化执行器**(`engine.rs`的`eval_*`):自底向上求出每个图模式的全部解,再做`ORDER BY`、`DISTINCT`、`OFFSET`/`LIMIT`与投影。BGP的流程:常量解析成id(缺一个常量则整个BGP为空)→ 每个变量的精确候选集(`query::candidates`,常量边的索引列表求交,上游`FilterPlan`/`CacheConstantCandidates`的移植)与VS-tree候选(`signature`,按`query::VsPolicy`决定是否查树)→ 代价优化器定计划 → 按计划用索引查找 + unification扩展部分解。
- **流式执行器**(`topk.rs`的`stream_*`):`LIMIT`且无`ORDER BY`的SELECT/CONSTRUCT、`ASK`、`EXISTS`逐个拉取解,够数即停;`ORDER BY` + `LIMIT`经大小为OFFSET+LIMIT的有界堆(Top-K);线性`ORDER BY`键 + 树形BGP用上游DP-B Top-K的移植。它产出与物化执行器**完全相同**的行与行序(`TopKOptions`可关掉,`tests/dt_topk.rs`在随机数据与查询上核对)。两套执行器各自实现代数算子(合并它们记在`docs/REFACTOR_BACKLOG.md`,review query#17/design#10);OPTIONAL、MINUS与含可能未绑定共享变量的连接,两者都用`src/query/probe.rs`(`engine`的私有子模块)的`RowIndex`哈希索引。

**计划**:

- `query::optimizer`:上游`PlanGenerator`动态规划优化器的移植——左深DP(流水线连接顺序)与bushy DP(`ConsiderBinaryJoin`,两个连通半边的二元哈希连接);System-R式代价模型,基数来自它会扫描的索引,连接基数用谓词统计的去重subject/object数(NDV),并用精确候选集收紧。DP表即计划缓存。
- `query::planner`:上游NodeScore启发式 + 采样基数估计 + 卫星节点后置,用于大查询。
- 组内多个合取项按大小定连接顺序,用哈希连接两两合并。

**表达式与结果**:`query::value::Value`是FILTER/BIND/聚合求值的运行时类型(SPARQL比较语义、EBV、`ORDER BY`全序、数值塔);内建函数在`parser/sparql/builtins.rs`与`engine.rs`;用户函数经`FunctionRegistry`注册。`ResultSet`是变量名 + 行,按需序列化为SPARQL JSON/XML/CSV/TSV(`sparql_results`)或N-Triples。

**取消、预算与错误**:每条语句可带取消标志(`/cancel`、`query_timeout`的deadline);图函数的输出与PFN调用的燃料按每查询计预算;后端报告的读错误使这条语句失败(契约C2)。

**推理**(`src/reason`):RDFS物化(库API)、上游的JSON规则`reasonManage`、库自己的文本规则;都只读写默认图。

## 7. 持久化(对应`KVstore`落盘 + `Database::save/load`)

数据库是一个`<name>.db`目录,有三种布局(`db::StorageKind`,`Database::open`自动识别):

- **快照**:字典与索引用`serde`+`bincode`整体序列化成一组文件(`dict.bin`、`store.bin`、`named.bin`、`meta.bin`、`vstree.bin`),经提交记录(`SNAPSHOT.commit`)作为一组原子写入;打开时整体载入内存。
- **磁盘**:`kvstore.kv` + `vstree.kv`——固定大小页、CLOCK页缓存、WAL、B+树上的六重索引与GSPO四元组索引和字典(`src/kvstore`,格式版本与特性位见`kvstore/format.rs`)。默认的Materialize模式把工作集载入内存并写穿到磁盘;Stream模式(`DiskTriples`/`DiskDict`)按需分页读取,内存有界。
- **RocksDB**(特性`rocksdb`):`rocksdb/`目录,`backend::rocks::RocksStore`。

磁盘与RocksDB布局可由批量构建(`bulk`:外部排序、自底向上写页镜像或SST,崩溃安全地安装)生成。替换整个目录的路径都先在旁边暂存、fsync,再一次交换进位(`db::fsutil::StagedDir`)。详见`docs/STORAGE_BACKEND.md`。

## 8. 初版与原版的差异(历史记录)

> 本节记录主干初版时的取舍,**不是**当前状态:后来的阶段补齐了其中的功能缺口(快照布局仍整体序列化,另有磁盘与RocksDB布局);gRPC线格式、完整MVCC版本链等至今仍是有意的偏离(见`docs/CPP_PARITY.md`)。当前架构见下面的说明与§2–§7。

1. 索引在内存,落盘用整体序列化(非B+树分页)。
2. 暂不实现VS-tree签名索引(它是查询剪枝优化,不影响正确性)。
3. 连接顺序用贪心(连通+选择度)启发式 + 哈希连接,非原版的代价优化器。
4. SPARQL支持主干子集:SELECT/ASK、BGP、UNION、FILTER、ORDER/LIMIT/OFFSET、DISTINCT、INSERT/DELETE DATA;尚缺OPTIONAL/MINUS/聚合/属性路径/子查询。
5. 暂不含Server/HTTP/GRPC/Cluster/事务MVCC/推理。

以上差异均不影响"导入RDF→存储→SPARQL查询"主干的正确性,且都在REFACTOR_BACKLOG.md中作为可演进项记录。

> 现状:上面1–5是主干初版时的差异,后来的阶段已逐项补齐(VS-tree、代价优化器、完整SPARQL 1.1、Server/事务/推理等,见`docs/CPP_PARITY.md`);Phase 6 的查询路径与并发见§10、§11。

## 9. 测试策略

- **单元测试(UT)**:每个模块`#[cfg(test)]`内联测试,覆盖编码/解码、各访问模式、解析边界、FILTER语义、连接正确性。
- **数据测试(DT)**:`tests/`下端到端,用真实数据(`testdata/small`、`testdata/num`、`testdata/lubm`)构建数据库并断言SPARQL结果,含save/load往返、增删改后的结果一致性。LUBM(10万三元组)兼作规模与正确性回归。

## 10. 查询路径(Phase 6)

Phase 6(`docs/PHASE6_PLAN.md`)没有改动查询语义:每一项优化都要求计划、答案及无 `ORDER BY` 时的解序不变(另有说明的除外)。

- **语句与共享读路径**:`gstore::Statement`(`parse` / `is_update` / `text` / `query`)把解析与执行分开。`Database::read_as(&self, &Statement, cancel, pfn)` 与 `query_read(&self, &str, cancel, pfn)` 在共享的 `&Database` 上运行 SELECT / ASK / CONSTRUCT / DESCRIBE(查询缓存、VS-tree、命名图、函数、PFN、`SERVICE` 策略、CSR 等与 `query` 相同),UPDATE 在做任何事之前就被拒绝;`execute_as(&mut self, Statement, …)` 两种都能跑。`query` / `query_cancellable` / `query_as` 的签名不变,委托给它们。
- **每语句读错误**:每条查询、UPDATE 的 `WHERE` 求值与 UPDATE 操作、CSR 构建、导出都在一个 `ReadScope` 里运行;后端报告的读错误使这条语句失败,结果不进缓存(契约 C2,见 `docs/STORAGE_BACKEND.md`)。
- **代价模型只计数**:规划器与代价模型用 C1 计数方法(`count_*`、`distinct_p_of_*`)而不是物化列表,所有估计值不变;`TripleStore` 精确维护每个谓词的去重 subject / object 数,代价模型不再每条查询扫描(LUBM Q4 的热点)。哈希连接的表用 std-only 的 FxHash 风格哈希(输出顺序不变:左为主、右为次)。
- **候选集生成**(所有布局,所得集合相同):一个变量的常量边列表按长度从短到长求交;比当前集合长得多的列表不读,改为逐个测试集合成员;只有按谓词平均长度估计为短的列表才精确计数,其余按估计排序;已按契约有序的列表不再排序。一个 BGP 编译期间,候选生成与优化器要的精确计数来自同一个备忘(`query::count_memo`)。
- **扫描里的候选查找**:`?s p ?o` 若 subject 或 object 变量的候选集足够小,就逐个查找候选而不是扫描整个谓词:界是该谓词三元组数的 1/8,但读者会读完时,subject 的候选集要小于 1/64(RocksDB 1/16,`TripleSource::scan_per_lookup`);否则列表与候选集归并,不为每个三元组查一次集合(测试次数多时用位图,`query::members`);一端常量、另一端变量最多 64 个候选(且相对谓词平均列表长度很少)的模式,对候选做 `exists` 测试——同样的三元组、同样的顺序。LUBM Q4 因此不再随数据增长。
- **常量星形**:至多三个模式、都绑定同一个变量且另两个位置是常量(`?x p o`、`s p ?x`)的 BGP 不做计划搜索:解就是该变量的候选,按升序。
- **VS-tree**:
  - 内存树是带父指针的 arena 加实体 id → 叶子的定位表(构建与载入时重建,不序列化),`update` 是 O(树高);批量构建按签名 limb 再按 id 做非稳定排序(与旧的稳定排序产生相同的 `vstree.bin` / `vstree.kv` 字节)。
  - 内存树上,若一个 subject 变量已有不超过 max(1024, 实体数/32) 个 id 的精确候选集,就逐个 probe 而不遍历树,结果与"遍历 ∩ 候选"完全相等。
  - 删除不再使树失效:签名只会少位,存储的条目仍是可靠超集;`Database::vs_shrink_debt()` 计数,`rebuild_index()` 收紧。对有效的内存树,插入(以及回滚时重新加回被删的三元组)经 `VsTree::union_into` 把新边的位按 O(树高) 并进条目及其祖先;还不在树里的实体、以及得到第一条边的实体(新词或被复用的 id)取精确签名。`CLEAR`、推理,以及对只读 out-of-core 树的插入,仍使树失效。
  - **VS-tree 策略**(`gstore::query::VsPolicy`):`Auto`(默认)在两者都计算候选集的地方给出与 `Tree` 完全相同的集合,只是在可证明精确的地方更便宜——候选集已满足查询签名的全部位时跳过树(*skipped*);out-of-core 树(`vstree.kv`)不读,剩余的谓词位对 store 检查(*store-checked*),没有候选集的变量从 store 的 posting list 取出带这些位的实体(*listed*);内存树的 probe 与遍历不变。`Auto` 还拒绝不划算的*种子*(给没有候选集的变量的第一个集合):*declined (single)*——计划读不到该变量的集合(它只出现在一个模式里;贪心规划器另有规则;下推进该 BGP 的 FILTER 以等值比较它时除外,见 `optimizer::plan_reads_candidates`),计划、答案与解序都与 `Tree` 相同,只省下工作;*declined (large)*——store 对种子大小的上界(用精确统计,不读列表)超过 `SEED_LIMIT` = 2¹⁶:答案相同,但种子会降低该变量的去重值估计,所以计划与无 `ORDER BY` 的解序可能与 `Tree` 不同。out-of-core 树上种子是 posting list 的列举,其代价由同样的精确计数给出:不超过该 BGP 在没有种子时最便宜的起点(扫描一个模式,外加每个扫描到的三元组一次查找)就照样列举(与 `Tree` 的集合、计划与解序相同),在 `ASK` / `EXISTS` 里(遍历到第一个解即停)也一样;内存树上超过上限的种子总是拒绝。确切条件见 `src/query/vs_policy.rs`。`Tree` 是旧行为,`Off` 从不查树(答案相同,计划与无 `ORDER BY` 的解序可能不同)。优先级:`Evaluator::with_vs_policy` > `query::scoped_vs_policy`(每线程守卫)> `query::set_default_vs_policy` > 环境变量 `GSTORE_VS_POLICY=auto|tree|off`(只读一次;没有 `conf.ini` 键)。每线程的决策计数:`query::vs_stats()` / `reset_vs_stats()`(`skipped`、`store_checked`、`listed`、`probed`、`walked`、`seeded`、`declined_single`、`declined_large`、`off`)。
  - RocksDB 库打开时不再重建 VS-tree,直到 `rebuild_index()`(或 `vstree_on_open`);没有 `ORDER BY` 时,行序可能与经树过滤的求值不同(答案作为多重集相同)。
- **IMDb 基准后续(查询性能)**:答案不变;解序变化只在 `CHANGELOG.md` 的 "Query performance (IMDb benchmark follow-up)" 一节列出的确切条件下发生。
  - **惰性扫描**:`TripleSource` 的六个 `for_each_*` 访问者扫描与列表方法访问同样的条目、同样的顺序;执行器逐个三元组地读,`ASK` / `EXISTS` / `LIMIT` 只读到所需为止;取消标志在单个模式的扫描里每读 1024 个三元组轮询一次;`ASK { ?s ?p ?o }`(以及代入外层解之后的同形 `EXISTS`)用数据集的精确三元组计数回答。
  - **侧向信息传递**(`src/query/sip.rs`,模块文档给出限制的契约及其能到达的范围):`OPTIONAL` 的右侧、组里 store 能精确计数的合取项,按前面的解绑定的值受限求值;BGP 在计划选定之后才把这些值作为候选集加入,所以计划、计划缓存与解序都不变。组的连接顺序对精确计数的合取项使用 store 的计数,依赖契约 C1 的 `count_so_by_p` 与 `triple_count` 等于 `iter_all` 的长度。计划与候选集无关的受限 BGP(一个模式、常量星形或已缓存的计划)跳过 VS-tree 精化,这依赖树持有每个实体签名的超集(只在 `index_valid` 时使用)。
  - **FILTER 下推**(`src/query/filter_push.rs`,模块文档给出契约:哪些合取项移动、在哪里检查、扫描界与唯一的解序变化及其确切条件):BGP(或 BGP 上的 BIND 链)之上的 FILTER 在 BGP 的连接里、其变量一绑定就检查;它与常量的比较作为连接顺序的 filter estimates(优化器模块文档 "Filter estimates";带估计选出的计划只有在全扫描不超过不带估计的计划的 `ESTIMATE_SCAN_LIMIT` = 4 倍时才用)。
  - **聚合**(`src/query/aggregate.rs`):只有计数的 SELECT 不物化其解;`GROUP BY` 一遍按 id 编号分组;`ORDER BY` 对裸变量的排序键每个不同 id 只算一次(字典在磁盘上、排序 ≥ 4096 行时,按 id 顺序读这些键,`Dictionary::visit_sorted`,既不进 `TermCache` 也不进 `IdMemo`,`docs/REFACTOR_BACKLOG.md` K.9);`GROUP BY` 之后的 `ORDER BY … LIMIT` 用有界堆——行与行序与原来的求值相同。
- **第三轮(IMDb 工具包,性能)**:答案不变,解序只有一处修正(`xsd:double` 与 `xsd:float` 的 `NaN` 键并列,保持解序)。各规则的条件、代价界与"为什么答案和解序不变"的论证在各模块的文档里,这里只说它们在哪里、怎么配合;数字见 `docs/BENCHMARKS.md` §10.3。
  - **计数与分组来自索引**(`src/query/index_agg.rs`;`TopKOptions::early_termination` 关掉时不用):单个模式的 `COUNT` 是 store 的统计(契约:精确);结果只有计数时,不影响计数的 `OPTIONAL` 不求值。**星形计数**(`src/query/star_count.rs`):同一主语变量周围的模式彼此独立,所以每个主语的解数是它在各谓词里行程长度的乘积;行程来自列表、"主语 + 计数"的索引(`subject_runs`,RocksDB)或逐主语查找,按代价选。共享宾语的谓词另有三种走法:两个现成的列表整体归并(`src/query/pair_merge.rs`),按宾语顺序并排走(`by_object`;Stream 上走过几片叶子后成块交出并归并,读过的留作列表,两边相距太远时退回逐个查找),或经主语。**单个模式的 `GROUP BY`** 先排组的*大小*:上百万个组只有很少几种计数,`HAVING`、投影与排序键每种大小只算一次,只看会显示的组;计数之上的平均、最大、直方图只需要大小。
  - **value sets**(`src/query/value_sets.rs`):计划选定之后、执行之前,把 FILTER 对一个变量的限制变成候选集——等值与 `IN` 直接给出 id,其余的把谓词的每个去重宾语测一次——再经 store 的列表推到主语。与 `sip` 一样只裁剪候选集,不动计划,所以解与解序不变。能省多少决定能花多少;可能提前停止的读者(`Evaluator::wanting`)整条查询共用一个小的固定预算。为一个集合读过的三元组在查询期间按主语排好留着(每个 BGP 至多 1,048,576 个),它的模式从那里取,不再读一次;索引不在内存里时,集合还可以花掉它所省查找的一半。整个谓词上的文本条件按字典的存放顺序测每个去重宾语。bushy 计划先向小的左操作数要第一个解,空连接在准备任何东西之前就被看出。
  - **编译的 FILTER**(`src/query/term_test.rs`、`filter_push.rs`):与常量的比较、`IN` / `NOT IN`、`CONTAINS` / `STRSTARTS` / `STRENDS` / 常量模式的 `REGEX`(也在 `STR` / `LCASE` / `UCASE` 之上)以及它们的 `||`,求值 8 次之后编译,直接在字典的串上判定;`!CONTAINS(…)` 等文本函数的否定也编译,但因为多数文本都满足它,从不因它而先测一个长谓词的全部宾语(去重宾语很少时,仍与其它条件一样先逐个测一次)。字典在磁盘上时,物化执行器按批(至多 1,024 行)逐个条件测试:字典缓存的查找成组进行,没缓存的按页的顺序读;字典还为 FILTER 读过的文本记 8 个字节(含有哪些字母对,`src/dict/text_marks.rs`),多数不含常量的文本不必再取串。不能编译的(`!` 之下的其它条件,`!(… IN …)` 即 `NOT IN` 除外;有一部分不属于上述形式的 `||`)仍由求值器计算。长的 `IN` 列表在求值次数够多之后才排序查找。
  - **top-k**:堆满之后,第一个键比堆里最差的还差的部分解在绑定该变量的那一步就丢掉(`src/query/key_bound.rs`);第一个键是 `?x <p> ?v` 的宾语、计划从 `?x` 开始时,从最好的值开始一批一批地求值(`src/query/best_first.rs`),值的顺序由 store 保存(`src/store/value_order.rs`)。一次尝试最多花整个求值至少要花的 1/8,不成就从头做完整求值;`k` 太大、连最少的代价都超过这个数时不试(大约是内存里该谓词每 500 个三元组取一行,RocksDB 650,Stream 1200),不同的值多于约 260 万个的谓词不排顺序。它与堆、DP-B 并列,DP-B 仍先试。
  - **一处排序**(`src/query/key_order.rs`):所有按 `ORDER BY` 键的完整排序都在这里,一次一个键,后面的键只为前面并列的行计算;键的文本放在一个缓冲区里;排序轮询取消标志。外层看不见的子 `SELECT` 排序键不计算。
  - **连接步骤的三种读法**(`src/query/list_step.rs`,物化执行器):每行一次查找;整个谓词的列表读一次(已在内存里的列表从 8 行起用;内存 store 上还要求每行不超过 512 对,Stream 与 RocksDB 留下的列表没有这个限制);宾语已绑定时按宾语顺序走。由 store 的价格(`pair_list_cost`、`lookup_cost`、`exists_cost`)决定。store 的索引不在内存里时,查找按 4,096 行一批:主语升序、每个一次(`for_each_pair_of`,至多留 65,536 对),行再按原来的顺序扩展。流式执行器仍逐行查找。
  - **可能提前停止的扫描**(`for_each_so_by_p_early`):Stream 与 RocksDB 没有按主语排的谓词索引,先逐主语走,直到走的代价达到列表的价格,再从列表接着读。
  - **哪个列表会被读进来并留下**(`src/store/list_account.rs`、`src/store/list_cache.rs`;Stream 与 RocksDB):不用列表的读者报告自己花了多少(`note_lookups`),store 把它从列表的价格里减掉。RocksDB 上全额计入;Stream 上最多抵五分之三,只有自己的查找就值剩下五分之二的查询才一次读完它;查找花满整个价格之后,列表由查询**分段制作**(`src/store/list_making.rs`,至多约 420 万对的列表):每条不用列表而去查找的查询,不论缺的是不是这一个,都做一段,约占它自己查找时间的四分之一到五分之二,做完之后大家都能用。没有线程,同时只做一个列表。去留按使用情况定:放得下就都留,放不下时,新列表只能顶替自它自己上次被要求以来没人用过的列表。写入把列表与累计一起清空;白买过的列表下次要三倍、再下次九倍的价。
  - **查询之间保留的状态**:上面的列表、去重宾语、*listed* 种子(`listed_entities`)、组的大小(`src/store/group_counts.rs`)、值的顺序,都只是加速:键是 store 的 epoch 或谓词本身的变化,读到一半被写入超过的不会借出。各自的上限见 `docs/DEPLOY.md` 的 "Memory a database keeps for its queries"。
- **结果物化**:SELECT 结果按 4096 行一块物化;字典在磁盘上时,每块每个 id 空间一次排序批量解析。FILTER / BIND / ORDER BY 的 id → term / value 备忘(`IdMemo`)只用于 out-of-core 字典,每查询至多 8 MiB。
- **子串索引**:`CONTAINS` / `STRSTARTS` / `STRENDS` / 无元字符 `REGEX` 的 trigram 候选剪枝索引按字典 generation 缓存在数据库里(`Database::string_index()` / `cached_string_index()`);新增或释放词之后,下一次使用时扩充它,不重建。只对内存字典构建,建成后常驻内存(R2-DICT 的安静测量阶段,phase6 `0c9bdb6`:univ 38 时 430,954,544 字节)。**字典有 65,536 个词或更多时,前三个不同的常量不建索引**(`src/query/substrings.rs`):各把字典的文本读一遍,所得列表与索引给出的相同,并留给下一条同常量的查询(至多 8 个列表、8 MiB,直到索引建成或字典改变);第四个不同的常量由提问的那条查询建索引,并等它建完。不足三个字节的常量没有 trigram,既不读列表也不用索引。候选集不超过 4096 个、或谓词不超过 4096 个三元组时直接测试,不要列表。构建按 id 顺序走一遍字典,posting 收集在以三个字节为下标的两级表里,最后才填哈希表。out-of-core 字典上子串 FILTER 直接扫描(D5)。

## 11. 并发(Phase 6)

**`Database` 是 `Send + Sync`**(编译期断言保证):`&self` 方法可以并发运行,`&mut self` 方法需要独占。内部同步:查询缓存在 mutex 后面,条目是共享的 `Arc`,在释放锁之后才复制出来;磁盘写穿 sink 与待报告的持久化错误各在一个 mutex 后面;增量备份的检查点是原子量;`persist_lock` 串行化 `save`、`checkpoint`、`sync`、`backup`、`backup_incremental`。被 panic 毒化的锁会被恢复:缓存清空,磁盘 sink 标记为 broken(之后的提交点失败,直到重新打开)。

**锁顺序(契约 C8)**,从外到内,永不反向:

```text
ApiState(持有它时从不等待数据库锁)
  → 一个数据库的守卫(单库 Server 的 RwLock<Database> / ApiServer 的 DbCell)
    → 该库规则目录的锁
      → Database 内部:persist_lock → 磁盘 sink → persist_error → pager
        → DiskTriples 写闸门 → pager
```

叶子锁只持有几条指令、其下不调用任何东西:取消桥(cancel bridge)的注册表、`gapi::ops_db` 正在运行的统计刷新的注册表。redo 日志与 update 日志的两个追加器(`Database` 的 `redo_writer` 与 `update_writer`,`src/db/logs.rs` 的 `LogWriter`)是 `persist_lock` 之下的叶子 mutex:只为一次追加或一次尾部扫描持有,持有时不再取任何锁。`backup` 与 `backup_incremental` 先取该库规则目录的锁(复制推理规则),再取 `persist_lock`,符合上面的顺序(review-fix campaign,r3-db-redo;conc#13)。没有线程同时持有两个数据库守卫、重复获取自己已持有的守卫,或不先放下共享守卫就升级为独占;同一库在同一线程上的重入 `DbCell::read` / `write` 在所有构建里都返回错误("refused instead of deadlocking")而不是死锁。每个逻辑 kvstore 写在整个操作期间持有 pager 写锁;`DiskDict::intern` 只拿 pager 写锁(闸门 → pager 从不反向)。

**HTTP 服务器:读共享、写独占**(`src/server.rs`、`src/http_api.rs`):

- 单库 `Server`(`gserver <dir>`):`RwLock<Database>`(容忍毒化的 `read_locked` / `write_locked`)。请求在取任何锁**之前**解析成 `Statement`(语法错误直接 `400`);读在共享守卫下经 `Database::read_as` 运行,UPDATE 在独占守卫下经 `execute_as` 运行,check_point 保存在释放守卫之前完成。`/status` 不取库锁,读服务器在每次写之后发布的计数(`DbCounters`,顺序锁)。
- 多库 `ApiServer`(`gserver --api`,REST 与上游 `/api`):每个已载入库一个 `DbCell`。共享:语句读(含事务所有者的读)、导出、备份、`loadcsr`、统计从未算过时的 `monitor` / `schema`、推理规则的 Check。独占:更新、begin / commit / rollback、checkpoint / save、upload、batch、unload / drop / restore / retire、关闭时的最后一轮、推理 Execute / Disable;安装新的 `[query]` 设置与发布展开(unwind)了的写段的数字只用 `try_write`(库忙时由下一个发现它空闲的请求或它的下一次写来做,`read_synced`)。无守卫:`/status`、`/monitor`、`/show`、`/api` `show` / `stat`,以及统计已算过的 `/api` `monitor` / `schema`。语句只解析一次(权限检查用的那次就是执行的那次)。
- **监控不等库锁**:每个库在每个独占段结束时和载入后,经顺序锁发布三元组数(事务期间是已提交的数)、实体 / 字面量 / 谓词数、变更计数、上次保存时间、索引 / 事务 / dirty 标志;`/api monitor` / `schema` 的类统计、subject 数与 schema 图由后台刷新(每库同时一个,共享守卫),请求最多等它 40 ms,否则用上一版数据的统计加当前计数作答;只有从未算过统计的库才在请求路径上计算。事务打开期间它们报告已提交状态(事务快照的统计,按 `/begin` 时的变更计数缓存)。`diskUsed` 只在改变了数据或保存了的独占段之后、释放守卫之后测量,从不在请求路径上遍历目录。
- **PFN**:`PfnRegistry` 把每个用户解析过的 `data.json` 缓存为共享的 `Arc<[PfnInfo]>`;模块加载按函数 single-flight,并发的首次调用等待同一次加载。
- 同一秒对同一库(同一目标路径)的多个备份,REST 与 `/api` 都算,按 `BackupClaim` 排成先后。

最终参考结果 `bench/results/phase6-final-lubm38.json`(univ 38)里,Q4 从 1 个客户端到 8 个客户端的吞吐:快照布局 `/sparql` 6223.2 → 33157.8 qps、`/api` 2504.1 → 11600.3 qps;Stream 磁盘库 `/sparql` 4801.1 → 19492.9 qps、`/api` 1967.6 → 9309.4 qps。

**写时复制快照**:

- **字典**:三个 interner 是 `Arc<InternerData>`,克隆 O(1),第一次改动只复制被改的那个 interner;插入已有词、查找、释放不存在的键从不复制。
- **`TripleStore`**:索引在一个 `Arc` 包着的 `StoreData` 里,克隆 O(1),对共享 store 的第一次写复制一次,不改变任何东西的写从不复制;命名图的 store 同样共享。
- **`ConcurrentDb`**(`src/concurrent.rs`):发布一个内存库的 `Snapshot` 是 O(1)——字典、默认图与命名图都共享;权威库的 store 保留一份 **spare copy**(`TripleStore::keep_spare_copies`):发布后的第一次写重放自上一版以来的变更(O(变更))把不再被读者持有的旧副本追上,而不是复制整个 store(仍有读者持有两版之前的快照时退回整份复制)。代价是内存里至多三份索引(库、spare、构造时的基准快照)。没有内存 store 的库(Stream 磁盘库、RocksDB)每次发布仍物化整个 store(在 `ReadScope` 里):`ConcurrentDb` 的快照是长期存在的版本视图,而 `DiskReadView` 在下一次写时就过期(pager MVCC 延后,D2)。
- **HTTP `/begin`**:事务的 `ReadSnapshot` 持有一个 `SnapStore`——内存 store(也包括 Materialize 磁盘库的工作集)的写时复制克隆,或 Stream 磁盘库的 `DiskTriples::read_view()`;RocksDB 库仍物化整个 store(D4)。字典与命名图共享,`/begin` 时记下已提交的三元组数;内存库上事务的第一次写复制一次 store,打开的事务在结束前一直持有 `/begin` 时的副本。最终参考结果的 `/api begin` 点(univ 38,20 个样本):快照布局中位数 0.38 ms、RSS 增长 0.1 MiB,Stream 0.44 ms、0.1 MiB,RocksDB 2132.55 ms、269.3 MiB(`bench/results/phase6-final-lubm38.json`)。

**`DiskReadView`:磁盘快照**。磁盘快照读在 store 的写闸门下运行(`DiskReadView::with_base`,经 `DiskSource`,在一个 `ReadScope` 里),求值器拿闸门的取消标志;请求自己的取消标志(`/cancel`、超过宽限期的关闭)由一个共享的小线程转发给它(取消桥,有转发登记时每 5 ms 轮询一次)。快照的 CSR 按视图的 epoch 作键,逐谓词构建,谓词之间检查闸门的取消标志(`CsrGraph::build_cancellable`),在自己的 read scope 里构建,出错不缓存。提交的 drain 取消在途的快照读并使视图过期;过期的读在当时的数据库上重跑(`ApiInner::read_committed`,在守卫下重新检查它是否仍被服务、是否有事务打开),回答已提交状态,三次尝试中最后一次持守卫读取;视图已关闭(库被卸载)则回答"not loaded"。所以 `/commit` 不再等待长的快照读。一个事务快照的非事务读只用库的守卫找到快照,进入闸门之前就放掉守卫——持独占守卫的 `/commit` 再 drain 闸门时从不等它。

**pin 与 id 回收**(`docs/STORAGE_BACKEND.md` "id回收"):被删词的 id 先 retire,在没有比 retire 更早的 `DictPin` 存活时才 release 供复用。

- 内存快照(`ConcurrentDb` 的、`/begin` 的)拥有写时复制的 id 版本,不需要 pin。
- 磁盘 `/begin` 快照只在自己的 `DiskReadView` 里读字典,写闸门在任何释放之前先 drain 它,所以取 `clone_unpinned()`:提交的释放不被推迟。
- `ConcurrentDb` 包着 Stream 库时,快照在读视图之外解析物化的 store,所以 pin 住共享的磁盘字典;它构造时的基准快照(`VersionView` 的后备)在整个生命周期都 pin 着,因而它存活期间不释放 id,被丢弃时才运行这些释放并持久化(丢弃时仍被读者持有的快照的 id 随库一起丢失,同重启)。
- Stream 库的释放只等待**比候选资格更早**的 pin:候选带 pin 时钟的戳、按戳排序,pin 期间不重复检查,pin 消失后每个候选检查一次;读错误使某个候选悬而未决时只有它等下一次检查(至多 4 次,之后留给 `gcompact --reclaim`)。被推迟的释放只在内存里,重启时丢失(孤儿词,`gcompact --reclaim` 补收)。

**已知限制**(各有后续项,见 `docs/REFACTOR_BACKLOG.md` §I):

- 快照布局开着 check_point 时,每个已确认的更新在独占守卫下重写整个快照,读者只能用保存之间的空隙:最终参考结果的混合负载(8 个读 Q4 的客户端 + 每 100 ms 一次单条插入,univ 38)里,快照布局 check_point on 的读吞吐 `/sparql` 12.5 qps、`/api` 10.1 qps,off 时 31966.8 / 10764.0 qps;磁盘布局按提交点增量提交,Stream on 时 19226.9 / 8675.0 qps(`bench/results/phase6-final-lubm38.json`)。
- `/api stat` 每个请求做一次阻塞的 200 ms CPU 采样(上游语义)。
- 在内存 `ConcurrentDb` 上,一次释放了某个词的删除会在已发布快照共享该 interner 时复制整个 interner(`Interner::retire` 里的 `Arc::make_mut`,O(词数));HTTP `/commit` 已在提交前放掉 `/begin` 快照,不受影响。
