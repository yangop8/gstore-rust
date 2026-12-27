# 基准测试(gstore-bench)

> Phase 6(`docs/PHASE6_PLAN.md`)的测量记录:方法、数据生成器与 UBA / WatDiv 的区别、测量规程、闸门与阈值、基线的 bless 规则、最终结果、退出闸门 G1–G7 的判定,以及与上游 gStore 的对比和它的限制。命令与选项的完整说明在 [`bench/README.md`](../bench/README.md)。
>
> 数字的出处:标记 `<!-- gstore-bench report ARGS -->` … `<!-- /gstore-bench report -->` 之间的表格由 `gstore-bench report ARGS` 从提交的 `bench/results/*.json` 生成,不要手改(`gstore-bench report --update docs/BENCHMARKS.md` 重新生成,`--check` 校验);其余数字或者出自这些文件,或者出自某个工作包的"安静测量阶段"(quiet stage:空闲的参考机,同一会话里测基线与分支),逐处注明。各包的测量记录已并入 `CHANGELOG.md` 的 Phase 6 一节。第 10 节是之后 IMDb 基准后续(查询性能)的整体测量:工具包在仓库之外,数字出自它的脚本(`devcheck.py`、`bench.py`、`ka_sweep.py`、`ask_check.py`;§10.2 另用了仓库外的一个驱动脚本和一个分配计数 shim),不来自 `bench/results`。

## 1. 方法

`gstore-bench`(工作区成员 `bench/`,R1-BENCH 引入,R4-CLOSURE-A 扩展)是 Phase 6 唯一的测量工具:每轮的验收比值、CI 闸门和本文的表格都出自它。它只经真实的命令行工具和公开 API 测量:

- **每一步一个新的子进程**(`gstore-bench __child`:标准输入一个 JSON 请求,标准输出恰好一行 `GSTORE_BENCH_RESULT {json}`,每阶段有超时;崩溃或超时使整次运行以退出码 2 失败,从不算通过)。
- **build**:真实的 `gbuild`(`gbuild`、`gbuild --disk`、`gbuild --rocksdb`,命令行只在 `bench/src/runner/backends.rs` 一处),记墙钟时间、`gbuild` 的峰值 RSS(`getrusage(RUSAGE_CHILDREN)`)、库目录的字节数(不计解析日志、磁盘布局的 `LOCK` 和 RocksDB 的 `rocksdb/LOG*`,它们在相同的两次构建之间也会不同),以及批量构建的摘要(各阶段耗时、内存预算与峰值、词表、线程、溢出的 run)。
- **open**:`Database::open` 一次(给了 `--drop-caches` 时先清页缓存,即"冷"打开),再在新进程里打开 `--open-reps` 次,取中位数为"热"打开;记打开后的 RSS 与词计数,`triple_num` 必须等于生成器的去重三元组数。
- **query**:在 `--query-procs` 个新进程里各自打开、关掉查询缓存,每条查询先跑一次、再热跑 `reps` 次;每条查询取**各进程热中位数的最小值**。要多个进程,是因为每个进程的哈希种子和堆布局不同:在 Phase 6 之前的引擎上,univ 8 的某些查询在一个进程里能比下一个进程慢约 1.5 倍,单进程中位数让 Q1–Q14 几何均值在两次运行之间漂移 ±10%(R1-BENCH 的记录)。每次运行、每个进程、每个后端的行数和行哈希(`rows_fnv64`,与行序无关的多重集哈希)都必须相同。
- **conc**:进程内的单库 `Server`(`GET /sparql`,TSV)和多库 `ApiServer`(`GET /api?operation=query`,JSON),闭环 keep-alive 客户端,qps、平均与 p95 延迟;同一端点同一查询的所有响应体必须相同。
- **update**(会写,排在后面):单条 `INSERT DATA` / `DELETE DATA`(每条必须恰好改动一个三元组)、插入一个与数据不相交的更新块(`triple_num` 精确增长)、带着它 checkpoint 并重新打开(必须是原数加块的三元组数)、再删除它(必须删掉块的每个三元组,回到原数)、重跑全部查询(答案必须不变)、checkpoint、重新打开(原数),并在重新打开的库上再跑一遍全部查询(答案必须不变)。评审 infra#9 之前所有写都在唯一一次 checkpoint 之前撤销,重开后也不复核答案,所以一个把待写的插入和删除一起丢掉的 checkpoint 也能通过;测试钩子 `--inject lose-writes:update` 现在使 `exact.update_round_trip` 失败。
- **mixed**(也会写):每个端点(`/sparql`、`/api`)和 `check_point` 设置(off、on)下,若干闭环读者跑一条查询(LUBM `q4`,WatDiv-like `F5`),同时一个写者每 100 ms 发一条单三元组 `INSERT DATA`;读者 qps 与延迟、已确认的写及其延迟。每个读者拿到的答案必须相同(按行的多重集比较:写入会改变规划器用来估计连接代价的计数,从而改变行序),每次写都必须报告改动一个三元组。同一阶段还取 20 个 `/api begin` 样本(每个都回滚):延迟,以及持有事务快照时服务器进程的 RSS 增长(G4 的 `/begin` 一行)。
- **校准**(`calib/1`:排序 2 Mi 个 `u64`、1 Mi 键的 `HashMap`、格式化 500 Ki 个 IRI,各取五次的最小值,外加一次 fsync 探测)最先运行,也在子进程里;计时闸门用它归一化。

结果文件是 `gstore-bench/2` 格式的 JSON(`bench/src/schema.rs`;所有 `gstore-bench/1` 文件按 `/2` 读入,缺少较新的字段):环境、校准、负载(生成器版本、数据哈希、查询文本哈希、WatDiv-like 模板的绑定、更新块),以及每次运行的 build、open、query、内存、update、conc、mixed 数据与测量它的二进制和选项。同一后端测两次(例如磁盘布局的两种查询模式)用 `--label`:运行的键变成 `backend@label`(`disk@stream`、`disk@materialize`),再用 `gstore-bench merge` 合并成一个文件。

## 2. 数据生成器(与 UBA / WatDiv 的区别)

**LUBM-like**(`bench/src/lubm.rs`,版本 `lubm-like/1`)是设计阶段 Python 原型 `gen_lubm.py` 的 Rust 移植(原型不在仓库里):UBA 的基数、`testdata/lubm/lubm.nt` 的 univ-bench IRI、UBA 会写出的重复 `rdf:type ub:University` 行,并保证 `testdata/lubm/lubm_q*.rq` 的全部 14 条查询在任何规模下都非空(查询文本原样收录,哈希固定)。每所大学、每个系一个 SplitMix64 流。**它不是 UBA**:数据既不与 UBA 的输出逐字节一致,也不与 Python 原型的输出一致;`docs/PHASE6_PLAN.md` §0 的 eaf5320 基线(用 Python 生成器测得)因此只说明量级,Phase 6 的每个验收比值都对 `bench/results/pre-phase6-lubm{8,38}.json` 计算——那是 R1-BENCH 用本工具在 Phase 6 之前的代码上、在空闲的参考机上记录的。规模(seed 0,出自各结果文件的 `workload` 字段与 `bench/README.md`):

| 规模 | 系 | 行数 | 去重三元组 | 数据 fnv64 |
|---|---:|---:|---:|---|
| univ 1(`smoke`) | 21 | 143,930 | 139,905 | `b45d2e4d786f1a33` |
| univ 8 | 156 | 1,064,650 | 1,029,275 | `ed44da2e7b3bbb98` |
| univ 38 | 779 | 5,363,690 | 5,181,103 | `fcd6493725f3c66a` |
| univ 82(约等于上游的 lubm10M) | — | 11,527,626 | 11,135,159 | `bd6f9eb8d771a130` |

更新块是 `University<univ>` 的 Department0(去掉大学的类型行),与数据集不相交。

**WatDiv-like**(`bench/src/watdiv.rs`,版本 `watdiv-like/1`,R4-CLOSURE-A)在词汇、模式形状和查询形状上仿照 Waterloo SPARQL Diversity Test Suite(WatDiv),**但它是自己的生成器**:数据不是 WatDiv 的,和 WatDiv 的数据与答案都没有逐字节或逐条的兼容性。前缀用 WatDiv 的(`wsdbm:`、`sorg:`、`gr:`、`rev:`、`foaf:`、`og:`、`mo:`、`gn:`、`dc:`);可伸缩的类随规模 s 增长(User 1000·s、Product 250·s、Review 1500·s、Offer 900·s、Purchase 1500·s、Retailer 12·s、Website 50·s),其余保持 WatDiv 的大小(City 240、Country 25、Topic 250、SubGenre 145 等)。社交边(`wsdbm:friendOf`、`wsdbm:follows`)和大多数引用按整数权重的 Zipf 分布选目标,输出在任何平台上都一样。模板里的固定常量(`Product0`、`Role2`、`Country1`、`Country5`、`Language0`、`ProductCategory2`)一定存在,每个类的 0 号实体带着让每个模板在占位符绑定到它时可答的三元组。规模 1 为 105,620 个三元组(golden 哈希 `70c039a88063c158`),规模 10 为 995,333 个(`19b2d2742cc622ad`)。

20 个模板 `bench/queries/watdiv/{L1-5,S1-7,F1-5,C1-3}.rq`(线形、星形、雪花形、复杂形,对应 WatDiv 的基本测试集),每个以 `#mapping vN wsdbm:Class uniform` 头说明占位符(C1–C3 是 `#mapping none`)。**ASK 遍历**确定性地绑定模板:每个模板从它自己的 SplitMix64 流取至多 32 个候选绑定(在类中均匀取;第 32 个是 0 号实体),第一个让 `ASK` 形式为真的候选胜出。绑定结果缓存在数据文件旁(`<stem>.queries.json`),也记进结果文件(每条查询的 `bindings` 与 `tries`)。只移植了 `uniform` 映射;WatDiv 的 `zipfian` / `normal` 映射和压力测试查询生成器没有移植。

## 3. 测量规程

- **参考机**:4 vCPU(Intel Xeon @ 2.10GHz)、16 GB 的虚拟机。`docs/PHASE6_PLAN.md` §2 的闸门都在这台机器上、"没有其它重任务运行"时测量。
- **安静的机器**:最终测量(R4-CLOSURE 的安静阶段,phase6 `769c627`,2026-11-04)期间除测量外没有任何任务运行;`vmstat` 每 15 s 采样一次,univ 8 / 38 / WatDiv 运行期间 CPU 平均忙 45%(8 客户端并发点上可达 90%),univ 82 运行期间 31%,steal ≤ 2%,校准分数 67–79 ms。每个结果文件记录自己的校准分数。
- **串行化**:每个重的命令都在 `flock /tmp/gstore-bench.lock` 下运行,多个会话的测量从不重叠。生成的 `.nt` 文件经 `/tmp/gstore-bench-cache/`(`$GSTORE_BENCH_CACHE`)共享,带旁注文件(生成器版本、参数、大小、哈希);`--verify-data` 重新哈希缓存的数据文件、重跑缓存的 WatDiv-like 绑定的 ASK 遍历。
- **冷打开**:`--drop-caches`(需要 root)在第一次打开前清掉页缓存,"open first" 一列因此是冷打开。
- **重复次数**:reference 配置每条查询 5 个进程 × 5 次热运行,取各进程热中位数的最小值;打开 1 次冷 + 若干次热(取中位数);并发每点 5 s;混合负载 8 个读者 × 5 s 每点。
- **A/B**:每个包测自己的验收时,基线二进制与分支二进制**在同一会话里**交替运行;跨会话只比较对 `pre-phase6` 文件的比值。
- **磁盘**:测完立即删库(harness 在每个后端之后删除),至少保留 7 GiB 空闲;univ 82 的数据(2.04 GB 的 N-Triples)在测量后删除。
- **构建**:`cargo build --release -p gstore -p gstore-bench --bin gbuild --bin gstore-bench`;RocksDB 用 `--features gstore/rocksdb,gstore-bench/rocksdb` 构建在单独的 `CARGO_TARGET_DIR` 里,再用 `merge` 合并结果。复现命令见 [§9](#9-复现)。

## 4. 闸门与阈值(CI)

`gstore-bench check` / `compare` / `ci` 按 `bench/thresholds.json`(`gstore-bench-gates/1`)判定一个结果相对基线是否通过:

- **精确闸门**(从不重试):生成器版本与数据哈希、查询文本哈希(也对固定值)、`triple_num == unique_triples`、每条查询的行数与行哈希等于基线且跨后端相同、跨运行稳定且非空、更新往返、并发响应体相同、混合负载的答案相同与写入确认、基线里的每个后端和阶段都在,以及与基线运行相同的构建器、热重复次数和查询进程数(`exact.config`,评审 infra#10;`check` 未指定时就取基线的这些设置)。
- **计时**(单侧,按校准归一化:测得时间除以校准比,校准比截在 [0.5, 2]):单条查询 `(m + 0.1 ms) / (b + 0.1 ms) > 3.0` 失败;每个后端对**全部**查询取 `(m + 0.05 ms) / (b + 0.05 ms)`、每个比值截在 `[1/3, 3]` 的几何均值,超过 `max(1.5, s)` 失败,`s` 是基线运行自身的进程间离散度(每条查询最慢进程中位数对最快进程中位数的同一比值的几何均值,`gates::query_spread`),上限 `max_spread` 1.6;构建 `> 2.0`(磁盘 `> 2.5`,下限 100 ms);热打开 `> 2.5`(下限 20 ms)。评审 infra#2 / #4 之前单条查询的下限是 2 ms、几何均值只计基线 ≥ 1 ms 的查询:smoke 基线 68 条查询里有 41 条低于 1 ms(0.01–0.7 ms),它们慢 50–300 倍 CI 仍然通过(验证者把每条亚毫秒查询调到 3 ms,456 个闸门全过);而 1.5 的几何均值上限落在基线自身的进程间离散度之内(LUBM 快照 1.68)。`bench/tests/smoke_gate_sensitivity.rs` 在 smoke 基线的量级上固定新的灵敏度:基线对它自己最慢的进程通过,任何一条查询单独慢 50 倍失败(包括 0.01 ms 的),约 0.02 ms 的查询慢 20 倍失败,金丝雀 2 倍时每个负载的几何均值都失败,均匀 1.3 倍通过。
- **内存**:`(m + 32 MiB) / (b + 32 MiB) > 1.5` 失败(构建峰值、打开后、查询高水位)。
- **大小**:库字节数 `> 1.10 ×` 失败。在 Phase 6 收尾之前是 1.25;字节数是确定的(最终的三次 CI 运行里每个对象都恰为 1.00),所以收紧不需要噪声余量。
- 并发与混合负载的吞吐、`/begin` 延迟和更新时间只报告(`info.*`),不判失败。
- **新的条目只报告**(`info.new`):基线没有的负载、运行或查询不判失败;基线有而结果缺的仍然失败。每个负载对基线中同 id 的负载单独判定;未加标签的基线运行与它的后端的每个带标签运行比较(`disk@stream` 与 `disk@materialize` 都对 pre-Phase-6 的 `disk` 判定)。
- **重试**:计时或内存闸门失败时只重跑失败的阶段,至多 2 次,取中位数的最小值;重跑的 open / query 阶段先重建被 update / mixed 阶段改过的库。
- **金丝雀**:`--self-test-slowdown 2` 与 `3` 把结果自身的每个时间乘 2 / 3 再对自己判定,都必须失败(退出码 1)。`bench/tests/gates.rs` 固定了闸门的灵敏度:均匀慢 1.3 倍通过、1.6 倍失败,一条 ≥ 20 ms 的查询慢 4 倍失败,一条 0.2 ms 的查询慢 50 倍失败,内存 1.32 倍通过,行哈希改变不经重试直接失败。

CI(`.github/workflows/bench.yml`):`smoke` 任务(push 与 PR)做 release 构建、文档表格检查(每个行首有标记的已跟踪 Markdown 文件:README.md、CHANGELOG.md、本文与 bench/README.md;评审 infra#6 之前只查前两个)、`gstore-bench ci`(LUBM-like univ 1 与 WatDiv-like 规模 1,快照与磁盘布局,对 `bench/baselines/smoke.json`)和 2 倍、3 倍两个金丝雀;`rocksdb-correctness` 任务跑 `cargo test -p gstore-bench --features rocksdb`(端到端测试要求一个带 RocksDB、比它编译所用的每个源文件(目标目录里 rustc 的 dep-info 为 `gbuild` 和 gstore 库列出的文件;`#[cfg(test)]` 模块和其他二进制不算)都新的 `gbuild`,缺失或过期即失败,不再悄悄退回库构建器,评审 infra#18);`reference` 任务(手动或每周)只报告:按 Phase 6 收尾的方式记录(快照与 RocksDB,再用 `--label materialize` / `--label stream` 各测一次磁盘布局,合并),先对最新的 `bench/results/phase6-final-lubm<规模>.json` 比较,WatDiv-like 一节对 `phase6-final-watdiv10.json` 比较,pre-Phase-6 的总览放在后面(评审 infra#8:原来只对 pre-Phase-6 比较,Phase 6 收尾之后的退化看不见,WatDiv-like 一节总是"新的")。`ci.yml` 的 test 任务也做同样的文档表格检查(bench.yml 忽略只改 Markdown 的提交),并直接运行测试步骤已构建的 `target/debug/gstore-bench`(评审 infra#13:原来的 `cargo run -p gstore-bench` 在 dev profile 下把 gstore 再编译一遍;即使用 `--profile test`,只为 gstore-bench 解析的 feature(serde)也与整个工作区的不同,gstore 仍会再编译一次)。

## 5. 基线与 bless 规则

- `bench/baselines/smoke.json` 是 CI 的基线;`bench/results/pre-phase6-lubm{8,38}.json` 是 Phase 6 每个验收比值的参照,**不再改写**。
- **何时重新 bless `smoke.json`**:一个改动让结果快了 ≥ 1.5 倍,或者有意改变了格式 / 库大小(计划 §5.6(d))。bless 只从一次通过的结果做(`gstore-bench bless --from RESULT`),拒绝没通过自身精确检查的结果,也拒绝(评审 infra#10)debug 构建测得的结果、脏工作树或没有提交号的结果、用库构建器或 `debug` 目录里的 `gbuild` 构建的运行、运行开始时 1 分钟负载高于每 CPU `bless.max_load_per_cpu`(1.0)的忙机器,以及查询进程间离散度超过 `geomean.max_spread`(1.6)的噪声机器;`--provisional` 仍然 bless,但标为 `"provisional": true` 并把原因写进 note。`ci` 拒绝对 provisional 或不合格的基线判定(退出码 2,不做测量),除非 `--allow-provisional`;`check` 只警告。现在提交的 `smoke.json` 满足全部条件(release、干净的 `769c627`、`cli`、负载 3.16 / 4 CPU、最大离散度 1.56),不需要重新 bless。
- **Phase 6 收尾时的 bless**(R4-CLOSURE 安静阶段):对第 2 轮的基线(`0c9bdb6`)跑两次 `ci`,均 PASS(307 个闸门,"1 new workload(s) not in the baseline",即 WatDiv-like 一节);磁盘布局的查询几何均值是基线的 0.59 / 0.60(快 1.5 倍以上),新负载、混合负载和 `/begin` 点都还没被判定,所以用第一次通过的结果(校准 72.1 ms)重新 bless(提交 `5faf215`)。新基线是 `gstore-bench/2`,含 LUBM-like univ 1 与 WatDiv-like 规模 1、快照与磁盘布局、混合负载与 `/api begin` 点;R4 之前的 harness 读不了它(有意为之)。之后对新基线 `ci` 四次 PASS(456 个闸门),金丝雀退出码 1。
- **阈值只在测得的波动允许时收紧**:空闲机上三次运行的最大闸门比值是几何均值 1.42(WatDiv-like 快照的一次运行)、单条查询 1.41、热打开 1.28、构建 1.17、内存 1.07、大小恰为 1.00。所以只把大小闸门从 1.25 收紧到 1.10(提交 `85686e5`),计时和内存闸门不变(它们还被 `bench/tests/gates.rs` 的上述灵敏度固定)。等有 CI runner 上的波动数据再考虑计时闸门。

## 6. 最终结果

R4-CLOSURE 的最终参考运行:reference 配置,`--drop-caches --verify-data`;univ 8 与 38、WatDiv-like 规模 10 在 phase6 `769c627`(第 1–4 轮全部合并、评审修复、R4-RECLAIM / R4-SNAP / R4-VS 的安静阶段之后)上测量,univ 82 用 `85686e5` 重建的 harness 测量(gstore 代码相同)。每个文件里四种运行:快照布局(`snapshot`)、磁盘布局的 Stream 模式(`disk@stream`)与 Materialize 模式(`disk@materialize`)、RocksDB(univ 82 不含 RocksDB,G7 不需要它)。"vs base" 一列是对 `pre-phase6` 同规模文件的比值,磁盘布局的两种模式都对 pre-Phase-6 的 `disk` 运行。

### 6.1 LUBM-like univ 8 与 univ 38:总览

Phase 6 之前(`bench/results/pre-phase6-lubm{8,38}.json`):

<!-- gstore-bench report --table overview bench/results/pre-phase6-lubm8.json bench/results/pre-phase6-lubm38.json -->
| workload | backend | build s | build peak MiB | dir MB | open first ms | open warm ms | RSS after open MiB | query HWM MiB | geomean ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| lubm-like univ 8 | snapshot | 15.32 | 154.2 | 85.5 | 335.6 (cold) | 292.1 | 125.8 | 152.5 | 7.91 |
| lubm-like univ 8 | disk | 263.74 | 164.7 | 175.0 | 2240.5 (cold) | 1447.3 | 129.7 | 167.5 | 18.99 |
| lubm-like univ 8 | rocksdb | 53.93 | 285.5 | 41.2 | 9958.8 (cold) | 9988.7 | 145.8 | 184.9 | 43.27 |
| lubm-like univ 38 | snapshot | 76.82 | 741.0 | 430.8 | 1588.4 (cold) | 1464.6 | 596.4 | 710.3 | 46.65 |
| lubm-like univ 38 | disk | 1627.59 | 738.1 | 889.8 | 12387.4 (cold) | 7673.5 | 544.0 | 740.6 | 146.92 |
| lubm-like univ 38 | rocksdb | 277.76 | 634.2 | 206.3 | 60810.7 (cold) | 59389.4 | 522.0 | 663.3 | 311.50 |
<!-- /gstore-bench report -->

Phase 6 结束时(`bench/results/phase6-final-lubm{8,38}.json`):

<!-- gstore-bench report --table overview bench/results/phase6-final-lubm8.json bench/results/phase6-final-lubm38.json --compare bench/results/pre-phase6-lubm8.json --compare bench/results/pre-phase6-lubm38.json -->
| workload | backend | build s | build peak MiB | dir MB | open first ms | open warm ms | RSS after open MiB | query HWM MiB | geomean ms | build vs base | open vs base | geomean vs base |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| lubm-like univ 8 | snapshot | 5.41 | 112.8 | 85.5 | 233.6 (cold) | 202.6 | 102.2 | 128.4 | 2.16 | 0.35× | 0.69× | 0.27× |
| lubm-like univ 8 | disk@materialize | 3.55 | 108.4 | 130.2 | 305.8 (cold) | 267.2 | 89.1 | 115.5 | 2.05 | 0.01× | 0.18× | 0.11× |
| lubm-like univ 8 | disk@stream | 3.65 | 96.9 | 130.2 | 4.1 (cold) | 0.8 | 6.0 | 66.0 | 3.06 | 0.01× | 0.00× | 0.16× |
| lubm-like univ 8 | rocksdb | 4.31 | 92.6 | 31.1 | 164.4 (cold) | 144.1 | 66.4 | 102.0 | 5.16 | 0.08× | 0.01× | 0.12× |
| lubm-like univ 38 | snapshot | 29.60 | 550.1 | 430.8 | 1184.8 (cold) | 1033.0 | 489.1 | 601.0 | 10.15 | 0.39× | 0.71× | 0.22× |
| lubm-like univ 38 | disk@materialize | 21.06 | 400.3 | 654.0 | 1817.3 (cold) | 1720.8 | 351.0 | 457.1 | 7.83 | 0.01× | 0.22× | 0.05× |
| lubm-like univ 38 | disk@stream | 18.38 | 398.2 | 654.0 | 7.5 (cold) | 0.9 | 6.1 | 207.3 | 11.55 | 0.01× | 0.00× | 0.08× |
| lubm-like univ 38 | rocksdb | 19.50 | 401.6 | 155.7 | 738.9 (cold) | 678.0 | 270.8 | 436.2 | 25.00 | 0.07× | 0.01× | 0.08× |
<!-- /gstore-bench report -->

`phase6-final-lubm{8,38}-compare.md` 是 `gstore-bench compare` 对 pre-Phase-6 的完整闸门表(各 373 个闸门,PASS);`-compare-r3.md` 对第 3 轮(各 365 个,PASS);`-compare-r3-stream.md` 是 Stream 运行单独对第 3 轮的 Stream 运行(各 106 个,PASS;由最终文件去掉其它运行后比较,没有改动任何数字)。

### 6.2 univ 38:每条查询

热中位数(ms),"vs base" 是对 pre-Phase-6 同一后端的比值(按校准归一化之前的原始值):

<!-- gstore-bench report --table queries bench/results/phase6-final-lubm38.json --compare bench/results/pre-phase6-lubm38.json -->
| query | rows | snapshot first ms | snapshot median ms | snapshot vs base | disk@materialize first ms | disk@materialize median ms | disk@materialize vs base | disk@stream first ms | disk@stream median ms | disk@stream vs base | rocksdb first ms | rocksdb median ms | rocksdb vs base |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| q1 | 3 | 0.19 | 0.01 | 0.01× | 0.17 | 0.01 | 0.00× | 0.31 | 0.02 | 0.00× | 0.35 | 0.04 | 0.00× |
| q2 | 115 | 39.03 | 37.56 | 0.74× | 32.84 | 28.64 | 0.15× | 85.32 | 56.64 | 0.30× | 580.79 | 585.74 | 0.80× |
| q3 | 10 | 0.09 | 0.01 | 0.01× | 0.09 | 0.01 | 0.00× | 0.17 | 0.02 | 0.00× | 0.32 | 0.07 | 0.00× |
| q4 | 9 | 0.10 | 0.05 | 0.00× | 0.10 | 0.05 | 0.00× | 0.20 | 0.07 | 0.00× | 0.36 | 0.26 | 0.00× |
| q5 | 576 | 265.79 | 234.72 | 0.70× | 264.95 | 232.52 | 0.37× | 328.85 | 274.10 | 0.44× | 395.86 | 353.87 | 0.66× |
| q6 | 404399 | 82.44 | 80.77 | 0.43× | 92.64 | 91.93 | 0.18× | 265.73 | 194.76 | 0.38× | 224.42 | 232.11 | 0.50× |
| q7 | 23 | 277.73 | 256.74 | 0.64× | 251.28 | 256.17 | 0.22× | 368.96 | 278.73 | 0.24× | 435.28 | 394.93 | 0.40× |
| q8 | 10778 | 238.14 | 244.63 | 0.67× | 215.27 | 274.91 | 0.32× | 253.72 | 256.85 | 0.29× | 384.88 | 421.28 | 0.47× |
| q9 | 5507 | 333.54 | 343.83 | 0.65× | 329.93 | 347.49 | 0.24× | 515.48 | 521.65 | 0.36× | 721.98 | 742.08 | 0.35× |
| q10 | 3 | 220.69 | 231.74 | 0.71× | 224.12 | 232.61 | 0.33× | 236.31 | 219.28 | 0.31× | 369.32 | 400.01 | 0.67× |
| q11 | 325 | 2.70 | 1.31 | 1.20× | 0.50 | 0.17 | 0.12× | 1.20 | 0.26 | 0.17× | 11.57 | 2.01 | 0.12× |
| q12 | 21 | 1.05 | 0.49 | 0.84× | 0.17 | 0.08 | 0.11× | 1.15 | 0.17 | 0.23× | 0.44 | 0.22 | 0.02× |
| q13 | 432512 | 100.11 | 96.02 | 0.43× | 105.42 | 107.74 | 0.12× | 217.72 | 215.91 | 0.24× | 247.34 | 257.25 | 0.50× |
| q14 | 305503 | 62.49 | 62.22 | 0.47× | 71.71 | 72.48 | 0.23× | 151.63 | 155.96 | 0.49× | 187.78 | 208.59 | 0.55× |
<!-- /gstore-bench report -->

### 6.3 univ 38:批量构建、更新

`gbuild --disk` / `--rocksdb` 的批量构建摘要(默认 1,024 MiB 预算,4 线程):

<!-- gstore-bench report --table build bench/results/phase6-final-lubm38.json -->
| workload | backend | gbuild phases ms | budget MiB | budget peak MiB | term map MiB | threads | spilled runs | spilled MiB |
|---|---|---|---:|---:|---:|---:|---:|---:|
| lubm-like univ 38 | disk@materialize | parse+encode 18861, spo 721, index 922, pos 472, osp+vstree 921, dictionary 453, finish 531, install 4 | 1024.0 | 384.2 | 155.0 | 4 | 0 | 82.7 |
| lubm-like univ 38 | disk@stream | parse+encode 16110, spo 736, index 1044, pos 536, osp+vstree 1044, dictionary 378, finish 477, install 3 | 1024.0 | 352.2 | 155.0 | 4 | 0 | 82.7 |
| lubm-like univ 38 | rocksdb | parse+encode 16799, spo 1490, index 1080, pos 700, osp 740, x-counts 608, dictionary 203, ingest 94, install 1 | 1024.0 | 314.7 | 155.0 | 4 | 0 | 0.0 |
<!-- /gstore-bench report -->

<!-- gstore-bench report --table update bench/results/phase6-final-lubm38.json -->
| workload | backend | single insert median / p95 ms | single delete median / p95 ms | chunk triples | chunk insert ms | chunk delete ms | checkpoint ms | reopen ms | entities before → after | round trip |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| lubm-like univ 38 | snapshot | 0.01 / 0.17 | 0.01 / 0.01 | 6478 | 41.7 | 31.6 | 1156.6 | 780.5 | 842657 → 842657 | ok |
| lubm-like univ 38 | disk@materialize | 1.70 / 3.16 | 1.85 / 2.62 | 6478 | 949.5 | 954.7 | 0.1 | 2797.7 | 842657 → 842657 | ok |
| lubm-like univ 38 | disk@stream | 1.98 / 2.83 | 2.57 / 3.62 | 6478 | 938.3 | 1015.3 | 0.1 | 1.0 | 842657 → 842657 | ok |
| lubm-like univ 38 | rocksdb | 0.20 / 0.37 | 0.25 / 0.46 | 6478 | 131.9 | 128.8 | 43.3 | 641.5 | 842657 → 842657 | ok |
<!-- /gstore-bench report -->

更新往返之后每个布局都回到新建库时的词计数(842,657 个实体):删除释放的 id 被回收(R4-RECLAIM)。

### 6.4 univ 38:并发、混合负载、`/begin`

闭环客户端,每点 5 s;"qps vs base" 是对 pre-Phase-6 同一点的比值(pre 的快照布局 8 客户端 Q4 只有 13.4 qps):

<!-- gstore-bench report --table conc bench/results/phase6-final-lubm38.json --compare bench/results/pre-phase6-lubm38.json -->
| workload | backend | endpoint | query | clients | qps | mean ms | p95 ms | errors | bodies | qps vs base |
|---|---|---|---|---:|---:|---:|---:|---:|---|---:|
| lubm-like univ 38 | snapshot | sparql | q1 | 1 | 11539.8 | 0.09 | 0.14 | 0 | identical | 20.10× |
| lubm-like univ 38 | snapshot | sparql | q1 | 8 | 74691.0 | 0.10 | 0.28 | 0 | identical | 127.58× |
| lubm-like univ 38 | snapshot | sparql | q4 | 1 | 6223.2 | 0.16 | 0.25 | 0 | identical | 363.36× |
| lubm-like univ 38 | snapshot | sparql | q4 | 8 | 33157.8 | 0.24 | 0.52 | 0 | identical | 2472.61× |
| lubm-like univ 38 | snapshot | api | q1 | 1 | 5391.5 | 0.17 | 0.35 | 0 | identical | 9.04× |
| lubm-like univ 38 | snapshot | api | q1 | 8 | 15417.4 | 0.50 | 1.18 | 0 | identical | 24.95× |
| lubm-like univ 38 | snapshot | api | q4 | 1 | 2504.1 | 0.36 | 0.66 | 0 | identical | 140.65× |
| lubm-like univ 38 | snapshot | api | q4 | 8 | 11600.3 | 0.64 | 1.42 | 0 | identical | 754.93× |
| lubm-like univ 38 | disk@materialize | sparql | q1 | 1 | 12086.2 | 0.08 | 0.12 | 0 | identical | 518.02× |
| lubm-like univ 38 | disk@materialize | sparql | q1 | 8 | 73472.2 | 0.10 | 0.28 | 0 | identical | 3268.44× |
| lubm-like univ 38 | disk@materialize | sparql | q4 | 1 | 5795.0 | 0.17 | 0.30 | 0 | identical | 460.01× |
| lubm-like univ 38 | disk@materialize | sparql | q4 | 8 | 32814.9 | 0.24 | 0.52 | 0 | identical | 2807.77× |
| lubm-like univ 38 | disk@materialize | api | q1 | 1 | 5379.9 | 0.18 | 0.34 | 0 | identical | 230.89× |
| lubm-like univ 38 | disk@materialize | api | q1 | 8 | 15604.2 | 0.50 | 1.16 | 0 | identical | 703.52× |
| lubm-like univ 38 | disk@materialize | api | q4 | 1 | 2596.5 | 0.34 | 0.61 | 0 | identical | 223.01× |
| lubm-like univ 38 | disk@materialize | api | q4 | 8 | 11694.5 | 0.64 | 1.39 | 0 | identical | 1019.30× |
| lubm-like univ 38 | disk@stream | sparql | q1 | 1 | 10898.0 | 0.09 | 0.13 | 0 | identical | 467.09× |
| lubm-like univ 38 | disk@stream | sparql | q1 | 8 | 42034.8 | 0.19 | 0.44 | 0 | identical | 1869.93× |
| lubm-like univ 38 | disk@stream | sparql | q4 | 1 | 4801.1 | 0.21 | 0.37 | 0 | identical | 381.12× |
| lubm-like univ 38 | disk@stream | sparql | q4 | 8 | 19492.9 | 0.40 | 0.86 | 0 | identical | 1667.89× |
| lubm-like univ 38 | disk@stream | api | q1 | 1 | 4698.6 | 0.20 | 0.38 | 0 | identical | 201.65× |
| lubm-like univ 38 | disk@stream | api | q1 | 8 | 13915.2 | 0.56 | 1.27 | 0 | identical | 627.37× |
| lubm-like univ 38 | disk@stream | api | q4 | 1 | 1967.6 | 0.46 | 0.73 | 0 | identical | 168.99× |
| lubm-like univ 38 | disk@stream | api | q4 | 8 | 9309.4 | 0.81 | 1.72 | 0 | identical | 811.42× |
| lubm-like univ 38 | rocksdb | sparql | q1 | 1 | 8236.1 | 0.12 | 0.20 | 0 | identical | 546.66× |
| lubm-like univ 38 | rocksdb | sparql | q1 | 8 | 49920.8 | 0.15 | 0.40 | 0 | identical | 3476.00× |
| lubm-like univ 38 | rocksdb | sparql | q4 | 1 | 2529.2 | 0.39 | 0.64 | 0 | identical | 2114.26× |
| lubm-like univ 38 | rocksdb | sparql | q4 | 8 | 10860.0 | 0.73 | 1.60 | 0 | identical | 9340.00× |
| lubm-like univ 38 | rocksdb | api | q1 | 1 | 3781.1 | 0.25 | 0.49 | 0 | identical | 238.77× |
| lubm-like univ 38 | rocksdb | api | q1 | 8 | 11894.6 | 0.65 | 1.50 | 0 | identical | 787.67× |
| lubm-like univ 38 | rocksdb | api | q4 | 1 | 1629.8 | 0.57 | 0.91 | 0 | identical | 1347.27× |
| lubm-like univ 38 | rocksdb | api | q4 | 8 | 6206.7 | 1.23 | 2.62 | 0 | identical | 5329.54× |
<!-- /gstore-bench report -->

混合负载(8 个 Q4 读者 + 每 100 ms 一次单三元组写)与 `/api begin` 点(pre-Phase-6 的 harness 还没有这两项,所以没有比值):

<!-- gstore-bench report --table mixed bench/results/phase6-final-lubm38.json -->
| workload | backend | endpoint | check_point | query | readers | reader qps | mean ms | p95 ms | writes / errors | write mean / p95 ms | bodies |
|---|---|---|---|---|---:|---:|---:|---:|---:|---:|---|
| lubm-like univ 38 | snapshot | sparql | off | q4 | 8 | 31966.8 | 0.24 | 0.54 | 51 / 0 | 0.81 / 1.53 | identical |
| lubm-like univ 38 | snapshot | sparql | on | q4 | 8 | 12.5 | 639.14 | 1124.47 | 6 / 0 | 1089.12 / 1126.97 | identical |
| lubm-like univ 38 | snapshot | api | off | q4 | 8 | 10764.0 | 0.68 | 1.48 | 51 / 0 | 1.44 / 3.14 | identical |
| lubm-like univ 38 | snapshot | api | on | q4 | 8 | 10.1 | 791.24 | 1111.74 | 6 / 0 | 1065.65 / 1111.98 | identical |
| lubm-like univ 38 | disk@materialize | sparql | off | q4 | 8 | 31264.8 | 0.25 | 0.54 | 51 / 0 | 6.00 / 4.97 | identical |
| lubm-like univ 38 | disk@materialize | sparql | on | q4 | 8 | 30304.8 | 0.25 | 0.56 | 51 / 0 | 4.04 / 6.45 | identical |
| lubm-like univ 38 | disk@materialize | api | off | q4 | 8 | 10306.0 | 0.71 | 1.61 | 51 / 0 | 4.40 / 5.52 | identical |
| lubm-like univ 38 | disk@materialize | api | on | q4 | 8 | 9101.0 | 0.80 | 1.82 | 51 / 0 | 4.58 / 6.28 | identical |
| lubm-like univ 38 | disk@stream | sparql | off | q4 | 8 | 20629.9 | 0.38 | 0.82 | 51 / 0 | 3.60 / 4.75 | identical |
| lubm-like univ 38 | disk@stream | sparql | on | q4 | 8 | 19226.9 | 0.41 | 0.85 | 51 / 0 | 8.04 / 5.87 | identical |
| lubm-like univ 38 | disk@stream | api | off | q4 | 8 | 8437.2 | 0.87 | 1.90 | 51 / 0 | 4.58 / 6.13 | identical |
| lubm-like univ 38 | disk@stream | api | on | q4 | 8 | 8675.0 | 0.85 | 1.93 | 51 / 0 | 4.37 / 6.14 | identical |
| lubm-like univ 38 | rocksdb | sparql | off | q4 | 8 | 8552.1 | 0.93 | 1.94 | 51 / 0 | 2.28 / 3.36 | identical |
| lubm-like univ 38 | rocksdb | sparql | on | q4 | 8 | 894.3 | 8.93 | 4.54 | 19 / 0 | 284.88 / 4943.28 | identical |
| lubm-like univ 38 | rocksdb | api | off | q4 | 8 | 5692.0 | 1.32 | 2.74 | 51 / 0 | 3.12 / 4.34 | identical |
| lubm-like univ 38 | rocksdb | api | on | q4 | 8 | 545.1 | 14.58 | 7.51 | 22 / 0 | 262.03 / 1678.29 | identical |

| workload | backend | /api begin samples | median ms | p95 ms | max ms | RSS growth first / max MiB |
|---|---|---:|---:|---:|---:|---:|
| lubm-like univ 38 | snapshot | 20 | 0.38 | 0.51 | 1.13 | 0.1 / 0.1 |
| lubm-like univ 38 | disk@materialize | 20 | 0.38 | 0.60 | 0.93 | 0.0 / 0.0 |
| lubm-like univ 38 | disk@stream | 20 | 0.44 | 0.59 | 0.62 | 0.1 / 0.1 |
| lubm-like univ 38 | rocksdb | 20 | 2132.55 | 3013.19 | 3191.01 | 269.3 / 269.3 |
<!-- /gstore-bench report -->

快照布局在 `check_point` on 时读者只剩 12.5 / 10.1 qps:每次已确认的写都在独占守卫下重写整个快照(univ 38 每次 1.07–1.09 s),5 s 里只完成 6 次写;磁盘布局按提交点增量写入,没有这个代价。RocksDB 的 `/begin` 仍物化 store(计划 §8 D4)。

### 6.5 univ 82 与 WatDiv-like 规模 10

<!-- gstore-bench report --table overview bench/results/phase6-final-lubm82.json bench/results/phase6-final-watdiv10.json -->
| workload | backend | build s | build peak MiB | dir MB | open first ms | open warm ms | RSS after open MiB | query HWM MiB | geomean ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| lubm-like univ 82 | snapshot | 69.79 | 1175.4 | 926.5 | 2715.3 (cold) | 2395.9 | 1046.0 | 1245.0 | 21.94 |
| lubm-like univ 82 | disk@materialize | 49.53 | 645.1 | 1405.5 | 4412.0 (cold) | 3404.1 | 734.4 | 939.5 | 16.09 |
| lubm-like univ 82 | disk@stream | 45.88 | 610.0 | 1405.5 | 4.8 (cold) | 0.9 | 6.4 | 380.8 | 30.18 |
| watdiv-like scale 10 | snapshot | 3.61 | 59.8 | 44.3 | 119.4 (cold) | 100.0 | 60.4 | 79.2 | 0.33 |
| watdiv-like scale 10 | disk@materialize | 2.63 | 54.1 | 83.2 | 290.5 (cold) | 209.7 | 66.0 | 84.5 | 0.26 |
| watdiv-like scale 10 | disk@stream | 2.78 | 53.9 | 83.2 | 7.0 (cold) | 1.0 | 6.3 | 43.3 | 0.41 |
| watdiv-like scale 10 | rocksdb | 3.12 | 67.1 | 27.2 | 92.8 (cold) | 77.0 | 35.2 | 66.6 | 1.19 |
<!-- /gstore-bench report -->

univ 82 的磁盘构建在 1,024 MiB 预算内溢出了 4 个 run(`phase6-final-lubm82.json` 的构建摘要:583.6 MiB,预算峰值 384.7 / 385.0 MiB,词表 310.0 MiB);univ 38 的构建没有溢出的 run(§6.3)。每条查询(univ 82):

<!-- gstore-bench report --table queries bench/results/phase6-final-lubm82.json -->
| query | rows | snapshot first ms | snapshot median ms | disk@materialize first ms | disk@materialize median ms | disk@stream first ms | disk@stream median ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| q1 | 3 | 0.18 | 0.01 | 0.15 | 0.01 | 0.28 | 0.02 |
| q2 | 262 | 88.41 | 85.26 | 77.17 | 71.19 | 202.74 | 145.01 |
| q3 | 10 | 0.10 | 0.01 | 0.10 | 0.02 | 0.22 | 0.02 |
| q4 | 9 | 0.09 | 0.05 | 0.11 | 0.06 | 0.30 | 0.07 |
| q5 | 576 | 696.21 | 645.81 | 771.44 | 707.75 | 819.45 | 777.01 |
| q6 | 870165 | 206.95 | 211.91 | 220.95 | 220.72 | 744.62 | 984.84 |
| q7 | 23 | 858.08 | 800.42 | 728.60 | 847.33 | 1028.46 | 950.42 |
| q8 | 10778 | 664.35 | 707.01 | 677.51 | 744.53 | 916.26 | 813.41 |
| q9 | 11724 | 999.13 | 899.91 | 961.69 | 988.72 | 1581.62 | 1451.28 |
| q10 | 3 | 652.35 | 646.54 | 738.27 | 685.87 | 740.39 | 881.52 |
| q11 | 325 | 6.54 | 3.61 | 0.61 | 0.23 | 11.47 | 0.49 |
| q12 | 21 | 2.50 | 1.21 | 0.26 | 0.13 | 2.92 | 0.31 |
| q13 | 930549 | 253.07 | 255.45 | 270.64 | 282.09 | 1067.70 | 1303.58 |
| q14 | 658632 | 154.71 | 141.28 | 159.76 | 165.29 | 808.84 | 876.09 |
<!-- /gstore-bench report -->

Stream 模式的大结果查询在 univ 82 增长得比数据快:Q6 / Q13 / Q14 分别是快照布局的 4.65 / 5.10 / 6.20 倍(univ 38 是 2.41 / 2.25 / 2.51 倍)。R4-VS 的剖析把 Stream 的大结果开销归于经字典 `TermCache` 解析每个结果 id(未命中时读 `id2*`);这些结果有 0.66–0.93M 行,它们的不同词在 univ 82 已装不进默认 64 MiB 的 `TermCache`(`DEFAULT_TERM_CACHE_BYTES`),这能解释超线性增长,但这一阶段没有专门剖析(没有闸门依赖它)。打开仍是 O(1):热 0.9 ms、冷 4.8 ms、打开后 6.4 MiB。

WatDiv-like 规模 10 的每个模板(20 个绑定后的模板在四种布局上行数与行哈希相同):

<!-- gstore-bench report --table queries bench/results/phase6-final-watdiv10.json -->
| query | rows | snapshot first ms | snapshot median ms | disk@materialize first ms | disk@materialize median ms | disk@stream first ms | disk@stream median ms | rocksdb first ms | rocksdb median ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| L1 | 2 | 1.18 | 0.75 | 1.00 | 0.68 | 1.65 | 0.69 | 3.88 | 3.03 |
| L2 | 23 | 0.98 | 0.49 | 0.46 | 0.17 | 2.23 | 0.58 | 2.03 | 1.30 |
| L3 | 22 | 0.06 | 0.01 | 0.05 | 0.02 | 0.20 | 0.05 | 0.22 | 0.06 |
| L4 | 8 | 0.04 | 0.01 | 0.04 | 0.01 | 0.14 | 0.03 | 0.21 | 0.07 |
| L5 | 2 | 0.29 | 0.17 | 0.14 | 0.05 | 0.48 | 0.14 | 0.45 | 0.31 |
| S1 | 9 | 1.44 | 1.46 | 1.35 | 1.42 | 1.98 | 1.53 | 3.80 | 3.32 |
| S2 | 8 | 0.14 | 0.05 | 0.14 | 0.05 | 0.32 | 0.11 | 0.83 | 0.49 |
| S3 | 55 | 0.19 | 0.08 | 0.16 | 0.09 | 0.64 | 0.17 | 1.80 | 0.68 |
| S4 | 2 | 0.31 | 0.22 | 0.06 | 0.03 | 0.14 | 0.06 | 0.32 | 0.15 |
| S5 | 7 | 0.08 | 0.03 | 0.07 | 0.04 | 0.20 | 0.08 | 0.42 | 0.24 |
| S6 | 4 | 0.04 | 0.02 | 0.03 | 0.02 | 0.09 | 0.03 | 0.38 | 0.11 |
| S7 | 1 | 0.02 | 0.01 | 0.02 | 0.01 | 0.04 | 0.02 | 0.07 | 0.03 |
| F1 | 1 | 0.20 | 0.11 | 0.16 | 0.11 | 0.34 | 0.20 | 2.39 | 1.50 |
| F2 | 1 | 0.89 | 0.88 | 0.74 | 0.72 | 1.00 | 0.84 | 2.15 | 1.68 |
| F3 | 51 | 8.80 | 5.94 | 7.66 | 5.12 | 10.81 | 6.33 | 13.30 | 9.54 |
| F4 | 8 | 3.14 | 2.91 | 2.22 | 2.15 | 3.13 | 2.13 | 3.49 | 3.09 |
| F5 | 37 | 1.20 | 1.09 | 1.12 | 0.96 | 2.10 | 1.01 | 11.95 | 9.06 |
| C1 | 95 | 4.60 | 4.25 | 3.89 | 3.67 | 7.16 | 3.90 | 28.14 | 28.12 |
| C2 | 2855 | 19.84 | 20.34 | 18.84 | 18.59 | 26.98 | 21.21 | 44.58 | 38.22 |
| C3 | 85286 | 27.23 | 25.59 | 27.47 | 19.41 | 36.82 | 23.04 | 84.39 | 69.46 |
<!-- /gstore-bench report -->

WatDiv-like 的混合负载(8 个 F5 读者 + 每 100 ms 一次写)暴露了 Stream 模式在持续写入下的弱点:`/sparql`、check_point off 时 Stream 读者 191.6 qps,Materialize 2,550.3 qps(`phase6-final-watdiv10.json`)。每次已确认的写都推进 `DiskTriples` 的 epoch,长 posting list 缓存(`ListCache`)在新 epoch 的第一次读取时整体清空,F5 的长列表因此每 100 ms 重新从 B+ 树读一遍。LUBM Q4 不受影响。

### 6.6 VS-tree 开 / 关

计划 §8 D6 要求先对比 VS-tree 开与关。R4-VS 的安静阶段(代码 `b9e8dc0`,univ 38,Stream 模式):强制旧行为 `GSTORE_VS_POLICY=tree`(每个主语变量都遍历树,磁盘库遍历 `vstree.kv` 的页)时 Q1–Q14 几何均值 47.70 ms,默认的 `VsPolicy::Auto`(候选集与树给出的完全相同,但对 out-of-core 树改从 store 计算,从不读 `vstree.kv` 的页)时 11.66 ms;两者的行与行序相同。`VsPolicy::Off`(完全不用树)会改变 LUBM Q2 在 univ 38 的计划(行相同、顺序不同)并且更慢:树给出的候选集影响计划,所以 `Auto` 保留候选集、只改变计算方式。

## 7. 退出闸门 G1–G7

目标见 `docs/PHASE6_PLAN.md` §2;除非注明,在 univ 38 测量。实测值出自上面的 `bench/results/phase6-final-*.json`,例外都注明了出处:G4 的监控端点和 G5 的 churn 不在 reference 配置里,取自同一份 gstore 代码(`b9e8dc0`)的 R4-SNAP 与 R4-RECLAIM 安静阶段;G1b 另测的三对打开与 G6 的测试计数出自 R4-CLOSURE 安静阶段本身(没有提交为结果文件)。

| 闸门 | 目标 | 实测 | 结论 | 原因 / 后续 |
|---|---|---|---|---|
| **G1a** 磁盘构建(`gbuild --disk`,批量) | ≤ 0.04 × pre(1,627.6 s → ≤ 65.1 s);`--memory 1024` 时峰值 RSS ≤ 1.25 GiB;`kvstore.kv` ≤ 0.75 × pre | Stream / Materialize 两次运行的构建 18.38 s / 21.06 s = **0.011× / 0.013×**;默认 1,024 MiB 预算下峰值 398 / 400 MiB(预算峰值 352 / 384 MiB,没有溢出的 run);`kvstore.kv` 542,609,408 字节 = **0.697×** | **通过** | |
| **G1b** 磁盘打开(Stream) | 热 ≤ 0.5 s,冷 ≤ 2.0 s;open(univ 38) / open(univ 8) ≤ 1.5 | 热 **0.92 ms**,冷(清页缓存后)**7.5 ms**;热的比值 **1.13**(0.92 / 0.81 ms);冷的比值在参考那一对里是 1.82(7.5 / 4.1 ms),另测三对(univ 8:5.3 / 5.1 / 8.1 ms;univ 38:7.8 / 7.3 / 4.3 ms)后四对的中位数是 7.4 / 5.2 = **1.43**,热中位数 0.91 / 0.85 = 1.07 | **通过** | 冷打开的数字是每次运行一个毫秒级的设备延迟样本(univ 8 的 4.1–8.1 ms 与 univ 38 的 4.3–7.8 ms 范围重叠);打开读的是固定的一组页,univ 82 也是冷 4.8 ms、热 0.9 ms |
| **G1c** 磁盘内存(Stream) | 打开后 RSS ≤ 120 MiB;Q1–Q14 期间 VmHWM ≤ 400 MiB;打开后 RSS 的 univ 38 / univ 8 比值 ≤ 1.5 | **6.1 MiB**;**207.3 MiB**;**1.01**(6.13 / 6.05)。univ 82:6.4 MiB、380.8 MiB | **通过** | |
| **G1d** 磁盘延迟(Stream) | Q1–Q14 几何均值 ≤ 0.6 × pre 磁盘,且 ≤ 1.5 × 同一提交的快照布局;没有查询 > 3 × 快照 | 11.55 ms = **0.079×** pre(146.92)、**1.14×** 快照(10.15);最差 Q14 **2.51×**、Q6 2.41×、Q13 2.25×(Materialize:0.053×、0.77×,最差 Q14 1.16×) | **通过** | 默认磁盘查询模式仍是 Materialize:R3-STREAM 自己的翻转条件(每条查询 ≤ 2.0 × Materialize:这里 Q14 2.15×、Q6 2.12×、Q12 2.07×、Q13 2.00×;几何均值 ≤ 1.4 ×:这里 1.48×)仍不满足,Stream 的大结果在 univ 82 扩展得更差(§6.5) |
| **G2** 内存 / 快照布局 | 构建 ≤ 0.5 × pre;打开后 RSS ≤ 0.9 × pre;几何均值 ≤ 0.9 × pre;Q4 ≤ 25 ms;Q1/Q3/Q4/Q11/Q12 的 univ 38 / univ 8 延迟比 ≤ 2.0 | 构建 29.60 s = **0.385×**;RSS 489.1 MiB = **0.820×**;几何均值 10.15 ms = **0.218×**;Q4 **0.049 ms**;比值 Q1 **1.03**、Q3 **1.04**、Q4 **0.97**、Q11 **5.58**(1.305 / 0.234 ms)、Q12 **4.91**(0.494 / 0.101 ms) | **未通过**(Q11、Q12 的扩展性) | 亚毫秒查询,内存 VS-tree 的 probe 随数据增长(R4-VS:快照布局 probe 花 1.27 / 0.53 ms,磁盘布局对 store 检查花 0.46 / 0.21 ms)。不是第 4 轮的退化:对 `d702463` 的同会话 A/B 时间相同(R4-VS 1.409 对 1.407 ms;R4-SNAP 0.98× / 0.95×),基线的比值是 6.02 / 4.99;磁盘布局对 store 检查,比值是 1.23 / 1.85(Stream)、1.30 / 1.65(Materialize)。后续(R4-VS 请求 4,`src/db`、`src/query`):`Database` 一侧证明树是精确的(`vs_shrink_debt() == 0`)之后,快照布局也改为对 store 检查;计划 §8 D6 |
| **G3** RocksDB | 构建 ≤ 0.25 × pre;打开 ≤ 10 s;Q1–Q14 几何均值 ≤ 0.8 × pre | 构建 19.50 s = **0.070×**(277.76 s);打开 **0.74 s** 冷 / 0.68 s 热(pre 60.8 / 59.4 s);几何均值 25.00 ms = **0.080×**(311.50) | **通过** | Q2 仍扩展得最差(univ 38 585.7 ms,univ 8 5.49 ms;R4-VS 请求 6) |
| **G4** 并发 | 经 `/sparql` 与 `/api`、在内存与 Stream 磁盘库上,8 客户端的 Q4 qps ≥ 2.5 × 1 客户端;`/begin` ≤ 5 ms(内存)、≤ 50 ms(磁盘);`/begin` 时 RSS 增长 ≤ 4 MiB(内存)、≤ 16 MiB(磁盘);长查询运行时监控 ≤ 100 ms | Q4 8 / 1:快照 **5.33 / 4.63**,Stream **4.06 / 4.73**(univ 8:快照 5.24 / 3.89、Stream 4.35 / 4.38;univ 38 的 Materialize 5.66 / 4.50、pre 快照 0.78 / 0.86);`/api begin` 中位数内存 **0.38 ms**(最大 1.13),Stream **0.44 ms**(最大 0.62);RSS 增长 **+0.07 / +0.06 MiB**;监控(R4-SNAP 安静阶段,同一代码,univ 38):`/status`、REST `/monitor` 与 `/show`、`/api show`、`/api monitor` 在长查询期间、变更之后、保存期间都 ≤ **48.4 ms**(快照)/ ≤ **43.4 ms**(Stream);**`/api stat` 201.6–219.8 ms** | **未通过**(按字面:`/api stat`) | `/api stat` 按设计每个请求阻塞采样 200 ms CPU(上游语义),除此之外 ≤ 18 ms。后续:`src/gapi/ops_sys.rs` 改为后台 CPU 采样器。不在 §2 的界内、但一起测量的:快照布局 `check_point` on 时的混合负载仍低于 pre(univ 38 12.5 / 10.1 qps,pre 的只读 8 客户端 13.4 / 15.4;univ 8 42.2 / 38.1,pre 76.3 / 76.5),与基线相同:每次写都在独占守卫下保存整个快照(univ 38 每次 1.07–1.09 s,univ 82 2.4–2.9 s)。后续:从捕获的写时复制镜像保存(`db/persist.rs`,与 §8 D2 相关);磁盘布局满足每个混合负载目标(Stream 在 check_point on 时 19,227 / 8,675 qps) |
| **G5** id 回收 | 10 轮 churn:live 计数恰等于被引用的词、在第 0 轮的 ±5% 内、高水位 ≤ 1.05 × live 峰值;删除开销内存与磁盘 ≤ 10%、RocksDB ≤ 20% | (R4-RECLAIM 安静阶段,`b9e8dc0`)内存、Stream、Materialize、RocksDB 的全部 11 轮 live = 被引用;高水位 **1.000**;第 4 轮 **+5.20%**(268,332 / 255,061;数据本身 +5.23%;Off 2.27 倍);删除 Immediate / Off:内存 **1.13 / 1.12**(两天各一次)、Stream **0.63**、**Materialize 1.14**、RocksDB **0.98** | **未通过**(±5%;内存与 Materialize 的删除开销) | ±5%:被引用的词自己就变了 +5.2%(各大学大小不同;每轮 live / triples 都是 0.2480)——后续:等大的大学,或按每三元组定界。内存(+12–13%;回收步骤本身 3.4%,第 1 轮 1.006):id 复用在后续轮次留下的状态——后续:每条语句一次 retire / release、位图空闲列表。Materialize(+14%,默认磁盘模式):每次释放是两次 B+ 树写,按现有的每写代价——后续:`kvstore::bptree` 的批量叶子更新路径。R4-RECLAIM 自己的 RSS 与 `kvstore.kv` 界(不属 §2)也没满足(1.53 倍、1.47 倍;文件只增不减,§8 D9) |
| **G6** 正确性 | 每种布局与模式的答案数与行哈希相同;完整测试矩阵、`conformance.sh`、崩溃测试全绿 | univ 8 与 38 的四种布局、univ 82 的三种,Q1–Q14 行数与行哈希都相同,等于 pre-Phase-6 的,每个进程里稳定;WatDiv-like 在四种布局上答案相同;每个更新往返、并发响应体和混合负载点一致;测试(R4-CLOSURE 安静阶段,`85686e5`,gstore 代码同 `769c627`):工作区两种磁盘模式各 2,375 个通过,RocksDB 2,202,特性组合 2,192,gstore-bench 69(+ RocksDB 69),conformance 6 / 6 组,0 失败 | **通过** | 逐特性矩阵最后一次在 `e941a2b` 上运行(之后只有 `rocksdb` 门控的代码变过,它在这里跑了) |
| **G7** "与上游同量级"(univ 82 对 lubm10M) | 构建 µs/三元组、字节/三元组和每条可比查询 ≤ 10 × 上游;≤ 3 × 计为**达成** | 快照 / 磁盘(默认 Materialize):构建 **6.27 / 4.45 µs**(上游 23 的 0.27× / 0.19×);**83.2 / 126.2 字节/三元组**(264 的 0.32× / 0.48×);Q1 0.013 / 0.014 ms(24),Q2 **85.3 / 71.2 ms**(144 的 0.59× / 0.49×),Q3 0.014 / 0.016(29),Q4 0.052 / 0.055(37),Q14 **141.3 / 165.3 ms**(223 的 0.63× / 0.74×) | **通过**(每项 ≤ 1×) | Stream(可选)在 10 倍以内,但 Q14 是上游的 3.93 倍(876 ms)、Q2 1.01 倍。限制见 §8 |

**小结**:G1a、G1b、G1c、G1d、G3、G6、G7 通过;G2、G4、G5 在上表所列的项上未通过,每项都记了实测值、原因与后续(计划 §5.7)。没有一项是第 4 轮的退化:G2 的 Q11 / Q12 和 G4 的 `/api stat`、快照布局 check_point 保存与基线相同(同会话 A/B),G5 的未达项是回收设计的代价,R4-RECLAIM 的安静阶段剖析(callgrind)并记录了它们。

## 8. 与上游 gStore 的对比(G7)及其限制

上游参照是 gStore 0.5.0 在 lubm10M 上的正式实验(`formal_experiment.tex`,见 `docs/PHASE6_PLAN.md` §0):构建 248.5 s、索引 2.86 GB,即每三元组 23 µs、264 字节;可比的查询 q8 ≈ Q1 24 ms、q1 ≈ Q2 144 ms、q10 ≈ Q3 29 ms、q4 ≈ Q4 37 ms、q13 ≈ Q14 223 ms。比值 = 本仓 / 上游:

| 指标 | 上游 | 快照布局 | 磁盘布局(Materialize,默认) | 磁盘布局(Stream,可选) |
|---|---:|---:|---:|---:|
| 构建 µs/三元组 | 23 | 6.27(**0.27×**) | 4.45(**0.19×**) | 4.12(0.18×) |
| 字节/三元组 | 264 | 83.2(**0.32×**) | 126.2(**0.48×**) | 126.2(0.48×) |
| Q1 ms | 24 | 0.013(0.0006×) | 0.014(0.0006×) | 0.019(0.0008×) |
| Q2 ms | 144 | 85.26(**0.59×**) | 71.19(**0.49×**) | 145.0(1.01×) |
| Q3 ms | 29 | 0.014(0.0005×) | 0.016(0.0005×) | 0.018(0.0006×) |
| Q4 ms | 37 | 0.052(0.0014×) | 0.055(0.0015×) | 0.075(0.002×) |
| Q14 ms | 223 | 141.3(**0.63×**) | 165.3(**0.74×**) | 876.1(3.93×) |

本仓的数字出自 `bench/results/phase6-final-lubm82.json`(构建时间与库字节数除以 11,135,159 个三元组;查询是热中位数)。这张表应当这样读:

- **数据不同**:LUBM-like 生成器不是 UBA(§2);univ 82 是 11.1M 个三元组,lubm10M 约 10.8M。
- **硬件不同**:上游的实验机器与本仓的 4 vCPU 参考机不同,没有在同一台机器上运行上游。
- **harness 不同**:上游的 harness 每条查询约有 23 ms 的下限;本仓的数字是进程内的热中位数。Q1、Q3、Q4 在本仓是亚毫秒级,这几项比值主要量的是上游的下限,不说明引擎本身差几个数量级。
- **索引不同**:上游的数字是它自己的(磁盘)索引;本仓快照布局是内存快照,只在磁盘布局一列上可以和"磁盘索引"直接对照。字节/三元组计的是整个库目录。
- **不是外推**:G7 在 univ 82 上实测,没有从 univ 38 外推。

结论:在快照布局和默认模式的磁盘布局上,每个指标都不超过上游(G7 达成);Stream 模式在 10 倍以内,但 Q14 超过 3 倍。

## 9. 复现

最终参考文件的命令(R4-CLOSURE 安静阶段;从工作区根目录运行,需要 root 才能 `--drop-caches`):

```sh
cargo build --release -p gstore -p gstore-bench --bin gbuild --bin gstore-bench
CARGO_TARGET_DIR=target-rocks cargo build --release -p gstore -p gstore-bench --bin gbuild --bin gstore-bench \
    --features gstore/rocksdb,gstore-bench/rocksdb
export GSTORE_BENCH_CACHE=/tmp/gstore-bench-cache B=target/release/gstore-bench R=target-rocks/release/gstore-bench
for s in 8 38; do
  flock /tmp/gstore-bench.lock $B run --profile reference --scale $s --extra none --backends snapshot \
      --drop-caches --verify-data --out f$s-s.json
  flock /tmp/gstore-bench.lock $B run --profile reference --scale $s --extra none --backends disk \
      --env GSTORE_DISK_QUERY_MODE=stream --label stream --drop-caches --verify-data --out f$s-ds.json
  flock /tmp/gstore-bench.lock $B run --profile reference --scale $s --extra none --backends disk \
      --env GSTORE_DISK_QUERY_MODE=memory --label materialize --drop-caches --verify-data --out f$s-dm.json
  flock /tmp/gstore-bench.lock $R run --profile reference --scale $s --extra none --backends rocksdb \
      --bin-dir target-rocks/release --drop-caches --verify-data --out f$s-r.json
  $B merge --out bench/results/phase6-final-lubm$s.json f$s-s.json f$s-ds.json f$s-dm.json f$s-r.json
  $B compare bench/results/pre-phase6-lubm$s.json bench/results/phase6-final-lubm$s.json --markdown \
      > bench/results/phase6-final-lubm$s-compare.md
done
# WatDiv-like 规模 10:同样四次运行,用 --workload watdiv(不加 --scale / --extra),合并成 phase6-final-watdiv10.json;
# univ 82:--scale 82 的 snapshot、disk --label materialize、disk --label stream 三次运行,合并成 phase6-final-lubm82.json
$B report --update README.md CHANGELOG.md docs/BENCHMARKS.md
$B report --check README.md CHANGELOG.md docs/BENCHMARKS.md
```

Phase 6 之前在 univ 38 上的记录用了 39 分钟(快照 + 磁盘,其中磁盘构建 27 分钟)和 24 分钟(RocksDB:9 次约 60 s 的打开)(`bench/README.md`);现在 univ 38 的四种构建都在 30 s 以内(§6.1)。单独测 smoke:`target/release/gstore-bench ci`(对 `bench/baselines/smoke.json`)。

## 10. IMDb 基准后续(查询性能)

发布候选在 IMDb 数据上的一次基准测试找出了每种布局上的慢查询形状和服务端行为。工具包和数据都在仓库之外;数据只许非商业使用,所以这里不出现取自它的任何内容,查询只用工具包的编号(q01–q20、a01–a05、x01–x13)。七个工作包(perf-server-cli、perf-vs-seed、perf-agg、perf-stream-scan、perf-layout-scan、perf-sip-join、perf-filter-plan)修复了它们,集成步骤把它们合在一起。行为变化(包括解序变化的完整条件)、每个包自己的数字和接受的代价见 `CHANGELOG.md` 的 "Query performance (IMDb benchmark follow-up)" 一节;这里记录集成后的整体测量。

**方法**:工具包的 `devcheck.py`(每次运行启动一个 gserver,查询缓存关闭,每条查询先跑一次再跑 N 次热运行,取热中位数,单位 ms;每个答案都对照工具包的期望答案检查)。基线是工具包的 `bin-baseline`(`f585d65`,rustc 1.89.0,`--features rocksdb`);对比的是集成头用同一编译器构建的 release(`cargo +1.89 build --release --locked -p gstore --features rocksdb`,单独的 target 目录)。同一会话里交替运行基线和集成头;下表的 base 是基线,head 是集成头。机器 4 vCPU、15 GiB,与其他作业共享,每次运行的负载记录在 devcheck 输出里。

运行(2026-12-14 06:03–06:31 UTC,负载 1.0–1.1,其他作业都已停止):快照库 `devcheck BIN --all --warm 3`,顺序 base、head、base、head(表中 `r1 / r2`);磁盘库 Stream 与 Materialize 模式 `--all --mode stream|materialize --warm 1`,RocksDB `--all --rocks --warm 1`,各一对。每次运行 38 条查询都 OK,0 MISMATCH,0 ERROR。热中位数,单位 ms:

| 查询 | 快照 base | 快照 head | 磁盘 Stream base | head | 磁盘 Materialize base | head | RocksDB base | head |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| q01 | 0.172 / 0.253 | 0.169 / 0.254 | 0.260 | 0.425 | 0.226 | 0.303 | 0.245 | 0.385 |
| q02 | 268 / 247 | 0.704 / 0.662 | 213 | 1.44 | 197 | 1.02 | 222 | 1.26 |
| q03 | 0.176 / 0.285 | 0.140 / 0.147 | 0.264 | 0.282 | 0.228 | 0.219 | 0.237 | 0.210 |
| q04 | 815 / 848 | 1.53 / 1.37 | 722 | 2.34 | 659 | 1.52 | 818 | 2.39 |
| q05 | 3519 / 3457 | 1.89 / 1.90 | 3789 | 3.30 | 3222 | 2.39 | 3795 | 4.49 |
| q06 | 450 / 448 | 47.3 / 44.9 | 785 | 132 | 368 | 72.5 | 2477 | 150 |
| q07 | 233 / 233 | 110 / 109 | 393 | 363 | 169 | 140 | 749 | 719 |
| q08 | 798 / 800 | 79.6 / 79.9 | 1416 | 86.4 | 716 | 101 | 2903 | 129 |
| q09 | 51.5 / 50.1 | 1.13 / 0.994 | 7.85 | 2.07 | 27.2 | 0.755 | 21.6 | 18.9 |
| q10 | 205 / 204 | 2.44 / 2.22 | 108 | 3.55 | 139 | 2.31 | 95.8 | 4.34 |
| q11 | 6501 / 6630 | 601 / 621 | 11179 | 613 | 6418 | 615 | 6854 | 933 |
| q12 | 390 / 389 | 0.201 / 0.196 | 565 | 0.429 | 334 | 0.253 | 551 | 0.235 |
| q13 | 638 / 633 | 90.3 / 102 | 2109 | 81.5 | 565 | 98.7 | 722 | 222 |
| q14 | 360 / 365 | 156 / 169 | 1320 | 408 | 336 | 226 | 1386 | 723 |
| q15 | 0.148 / 0.147 | 0.125 / 0.163 | 0.201 | 0.167 | 0.180 | 0.183 | 0.256 | 0.173 |
| q16 | 167 / 168 | 1.28 / 1.14 | 253 | 1.51 | 141 | 0.777 | 22.9 | 18.3 |
| q17 | 828 / 823 | 57.2 / 63.5 | 1901 | 152 | 703 | 111 | 4343 | 181 |
| q18 | 309 / 316 | 88.7 / 87.3 | 1467 | 284 | 244 | 115 | 2326 | 274 |
| q19 | 0.200 / 0.214 | 0.221 / 0.194 | 0.385 | 0.226 | 0.252 | 0.432 | 0.363 | 0.269 |
| q20 | 0.452 / 0.585 | 0.466 / 0.625 | 0.889 | 0.813 | 0.448 | 0.526 | 0.997 | 0.932 |
| a01 | 163 / 166 | 0.118 / 0.115 | 853 | 0.137 | 164 | 0.138 | 3176 | 0.141 |
| a02 | 107 / 109 | 0.116 / 0.126 | 3.97 | 0.343 | 21.0 | 0.134 | 17.9 | 0.152 |
| a03 | 6898 / 6883 | 0.180 / 0.237 | 36144 | 0.275 | 6913 | 0.223 | 132078 | 0.243 |
| a04 | 163 / 168 | 0.110 / 0.135 | 864 | 31.0 | 163 | 0.128 | 3136 | 0.135 |
| a05 | 51.1 / 51.9 | 0.267 / 0.338 | 2.47 | 0.719 | 2.48 | 0.608 | 44.7 | 0.516 |
| x01 | 78.5 / 78.9 | 0.703 / 0.689 | 20.8 | 2.04 | 76.6 | 0.907 | 3.91 | 2.64 |
| x02 | 44.9 / 46.7 | 105 / 109 | 5.47 | 5.97 | 8.80 | 9.95 | 2129 | 964 |
| x03 | 577 / 612 | 353 / 348 | 659 | 383 | 489 | 406 | 615 | 569 |
| x04 | 0.206 / 0.193 | 0.217 / 0.354 | 0.467 | 0.344 | 0.313 | 0.374 | 0.639 | 0.321 |
| x05 | 462 / 453 | 50.3 / 55.1 | 1684 | 67.2 | 432 | 60.8 | 528 | 153 |
| x06 | 340 / 341 | 261 / 264 | 670 | 530 | 292 | 318 | 1321 | 843 |
| x07 | 33.8 / 34.6 | 38.2 / 38.9 | 1.26 | 1.43 | 1.81 | 2.51 | 400 | 290 |
| x08 | 11466 / 11546 | 0.254 / 0.241 | 12547 | 0.274 | 11483 | 0.295 | 14446 | 0.378 |
| x09 | 6541 / 6583 | 1686 / 1724 | 11440 | 3024 | 6390 | 1781 | 6722 | 2098 |
| x10 | 6753 / 6793 | 897 / 887 | 7727 | 1741 | 6758 | 894 | 10063 | 4081 |
| x11 | 1992 / 1963 | 0.200 / 0.209 | 3119 | 0.394 | 2017 | 0.419 | 5146 | 0.535 |
| x12 | 252 / 248 | 0.333 / 0.292 | 395 | 0.979 | 234 | 0.642 | 271 | 0.421 |
| x13 | 255 / 257 | 0.347 / 0.621 | 447 | 1.34 | 240 | 0.549 | 276 | 1.15 |

汇总(热中位数之和,base → head;服务结束时的 VmHWM):快照 51.8 s → 4.67 s,8719 / 8689 → 3874 / 3861 MiB;磁盘 Stream 102.8 s → 7.93 s,5453 → 639 MiB;磁盘 Materialize 49.9 s → 4.97 s,7796 → 2977 MiB;RocksDB 207.7 s → 12.4 s,7203 → 2521 MiB。38 条里快 2 倍以上的:快照 28 条、Stream 27 条、Materialize 26 条、RocksDB 24 条。

慢于 base 10% 以上的只有:
- 快照 x02(45.8 → 107)和 x07(34.2 → 38.5):接受的代价,内存 VS-tree 拒绝了两个大而几乎不重叠的总体的种子(`CHANGELOG.md`,"Accepted trade-offs";`docs/REFACTOR_BACKLOG.md` K.1)。
- 磁盘 x02 / x07:一次热运行的样本;交替复测(`x02 x07 x06 q01 q19 x04 q20 --mode stream|materialize --warm 9`,base、head、base、head)给出 Stream x02 7.78 / 7.82 → 8.07 / 9.13,x07 0.961 / 0.995 → 1.20 / 1.31;Materialize x02 14.1 / 14.6 → 15.1 / 16.5,x07 1.50 / 1.43 → 1.76 / 1.65,x06 272 / 271 → 284 / 286。没有集成加入的列出规则时,这两条在 Stream 模式下是 550 ms 与 209 ms(perf-vs-seed 的复测);差额(0.3–1.4 ms)在种子被列出时才出现(`GSTORE_VS_POLICY=off` 时 Stream x02 307 / 297 → 280 / 278,x07 105 / 105 → 104 / 102),原因当时未查明(K.1)。后来 K.9 的排查发现,列出种子时筛选 bit class 成员的过滤(`bit_class_members`:复制每个 posting list,再逐个检查是否实体)占 Stream x02 指令的 62%;改为对每个有序列表二分截取(§10.2)之后复测(`--warm 9`,base 与修复后交替两对),两条都低于 base:Stream x02 9.90 / 11.5 → 4.46 / 2.39,x07 1.31 / 1.50 → 1.07 / 0.58;Materialize x02 22.1 / 22.8 → 6.99 / 7.56,x07 1.79 / 1.68 → 0.92 / 1.45。原先的差额多半就是这个过滤(base 的路径没有剖析)。x06 保留 base 的计划(filter-plan 的扫描上限),等值条件在该计划的最后一步检查,+5–7%。
- 亚毫秒的点查询(q01、q19、q20、x04,`--warm 1` 或 3 的样本):复测时持平,例如 RocksDB `q01 q03 q15 q19 x04 --rocks --warm 30` 两对交替:q01 0.129 / 0.124 → 0.128 / 0.119,q19 0.170 / 0.170 → 0.153 / 0.149,x04 0.161 / 0.159 → 0.154 / 0.151。

RocksDB 上 layout-scan 与 stream-scan 合并后的复核(`a01 a02 a04 a05 q06 q08 q17 x11 --rocks --warm 3`,两对交替;a03 只在上表的 `--all` 里):a01 3217 / 3214 → 0.161 / 0.148,a02 17.5 / 17.4 → 0.147 / 0.155,a04 3236 / 3249 → 0.121 / 0.121,a05 46.9 / 48.0 → 0.438 / 0.261,q06 2518 / 2506 → 157 / 146,q08 2932 / 2927 → 135 / 129,q17 4362 / 4342 → 181 / 173,x11 5033 / 5006 → 0.245 / 0.241;VmHWM 3066 / 3071 → 1159 / 1160 MiB。

集成复审之后的修复(`ASK` / `EXISTS` 里的种子):上表 a02 的 head 数字来自修复之前。那时 `Auto` 在 `ASK` / `EXISTS` 的模式里对 out-of-core 树一律拒绝超过上限的种子,两个大总体没有共同主语时,遍历要先扫完其中一个才知道没有解;修复后与其它 BGP 一样按列举的代价决定。磁盘库,都用 rustc 1.99.1 构建,`--warm 5`,依次运行,负载 1–3,各二进制答案相同。e1–e4 是复审用的形状,各是一个人物谓词与一个作品谓词上的 BGP `?x :p ?a . ?x :q ?b`:e1 是死亡年份与评分上的 `ASK`,e2 是姓名与标题上的 `ASK`,e3 / e4 在一个小的锚定模式上逐行做 e1 那个 BGP 的 `FILTER NOT EXISTS` / e2 那个 BGP 的 `FILTER EXISTS`。base → 修复前 → 修复后:

| 查询 | Stream | Materialize |
|---|---|---|
| a02 | 3.52 → 0.176 → 2.08 | 24.6 → 0.181 → 20.5 |
| e1 | 1.04 → 124 → 0.894 | 1.24 → 36.0 → 1.66 |
| e2 | 5.18 → 334 → 13.1 | 9.65 → 110 → 22.1 |
| e3 | 118 → 19811 → 125 | 182 → 5674 → 195 |
| e4 | 747 → 55824 → 2096 | 1237 → 17596 → 2629 |

交替复测(base、修复后、base、修复后;Stream `--warm 9`,Materialize `--warm 5`;负载 0.9–1.0):Stream a02 3.18 / 3.27 → 2.25 / 3.17,e1 0.962 / 0.838 → 0.918 / 1.73,e2 7.89 / 8.74 → 8.76 / 11.4,e3 115 / 123 → 123 / 129,e4 1264 / 1303 → 1278 / 1267;Materialize a02 26.8 / 27.6 → 20.2 / 21.5,e1 1.48 / 1.65 → 1.69 / 1.51,e2 22.3 / 21.5 → 18.7 / 21.1,e3 190 / 190 → 202 / 199,e4 3132 / 3566 → 3220 / 3062。与 base 持平,上表一次运行里 e2、e4 的差距没有重现。a02 把收益还了回去(遍历本可在第一个解就停,种子却照样被列举),但不慢于 base:接受的代价(`CHANGELOG.md`,"Accepted trade-offs";`docs/REFACTOR_BACKLOG.md` K.1)。

### 10.1 同编译器复测(2026-12-14)

集成头推送之后,另一个会话把 base(`f585d65`)和 head(`9f80b46`)完整重测了一遍:两边都用 rustc 1.89.0 以 `--release --features rocksdb` 构建,2026-12-14 13:10–14:31 UTC,机器上没有其他作业。每种布局每边一次 `--all --warm 5`(工具包的 `bench.py`,先后顺序按布局交替),除 ask-check 外启动前把库文件读进 page cache,查询缓存关闭,`thread_num` 30。数据、查询常量和机器都与第一次 IMDb 报告不同,所以不能与它比;与 §10 的集成表(06:03–06:31 UTC 的运行)和其后的复审修复测量也是不同的会话,只宜比较同一次运行里的 base 与 head。汇总:

| 布局 | 热中位数之和 base → head | 倍数 | 单查询比值的几何平均 | 快 ≥ 2× / ≥ 10× | 答案 OK base / head | 结束时 VmHWM base → head |
|---|---:|---:|---:|---:|---|---:|
| 快照 | 62.5 s → 6.0 s | 10.5× | 35.44× | 28 / 20 | 38/38 / 38/38 | 9634 → 4079 MiB |
| 磁盘 Stream | 122.6 s → 10.2 s | 12.1× | 22.72× | 26 / 19 | 38/38 / 38/38 | 7497 → 1105 MiB |
| 磁盘 Materialize | 59.7 s → 5.9 s | 10.2× | 22.22× | 24 / 17 | 38/38 / 38/38 | 9262 → 3328 MiB |
| RocksDB | 265.2 s → 15.0 s | 17.7× | 27.34× | 24 / 17 | 38/38 / 38/38 | 8926 → 3153 MiB |

集成时的计数(上文汇总里 Stream 27 条、Materialize 26 条快 2 倍以上;`CHANGELOG.md` 集成表的 ≥ 2× / ≥ 10× 是 27 / 20 与 26 / 17)测于集成复审修 a02 之前。修复后 a02 在 Stream 上是 1.60×、Materialize 上 1.10×:Stream 的差别全在 a02(集成表 11.6×);Materialize 只算 a02(157×)会是 25 / 16,复测是 24 / 17,因为 q18 降到 2× 以下(2.12× → 1.75×)、a05 升过 10×(4.08× → 10.5×),这两处是会话差异。

- 并发(`bench.py`,8 个 keep-alive 客户端各 500 个请求,另有 1 个每次新建连接的客户端):forced close Stream 81.8% → 0,快照 75.7% → 0;吞吐 2.03×、1.82×。
- keep-alive sweep(`ka_sweep.py`,Stream,1–16 个客户端,两轮):`BrokenPipe` base 306 个(31 000 次请求)→ head 0;head 的 forced close 处处为 0,p99 0.450–0.591 ms(base 0.457–0.834,10 格里 7 格低于 base)。
- ask-check(`ask_check.py`,a01–a05,每种布局新起一个服务器):Stream 结束时 VmHWM 694 → 50 MiB(快照 2859 → 2531,RocksDB 1559 → 1038;起点 2531、11、1038 MiB)。
- 磁盘库默认模式的 `gadd` / `gsub`(`bench.py`,10 万条,单次):gadd 25.9 s / 2096 MiB → 18.5 s / 63 MiB,gsub 36.0 s / 2253 MiB → 24.9 s / 58 MiB。head 的 Stream 模式不顺带重建过期的 `vstree.kv`,重建推迟到下一次 Materialize 模式打开(或带 `vstree_on_open` 的 Stream 打开),这部分代价不在数字里:base 的 gsub 让库增大 3.1 MiB,峰值 RSS 比它的 gadd 高 157 MiB(`CHANGELOG.md`)。
- RocksDB 的写入与 `gbuild`(`bench.py`;隔离复测,顺序 base、head、head、base):gadd 7.50 / 7.73 → 7.23 / 7.07 s,gsub 7.53 / 7.65 → 7.55 / 7.98 s,峰值 RSS 两边都是 1059–1064 MiB;gbuild 115.4 / 103.5 → 112.1 / 103.8 s,持平(单次复测里看似变慢的 106.2 → 113.2 s 是单次噪声加时间漂移)。快照与磁盘的 gbuild(单次)150.1 → 148.6 s、102.6 → 93.7 s,峰值 RSS 与库大小两边相同。

隔离复测(`devcheck.py`,14:36–15:35 UTC,138 次运行,逐个执行,答案全部 OK)的结论:
- 热中位数上真正变慢的只有快照 x02 51.2 → 127.9 ms(0.40×)和 x07 37.7 → 46.0 ms(0.82×),各 4 组交替全部更慢,即接受的代价(K.1)。磁盘上 x02 / x07 / x06 的残留开销,这次的单次运行分辨不了,以上文的交替测量为准。
- 单次复测里另外 13 个慢 10% 以上的亚毫秒点,每边 3–11 次交替运行后都是噪声(RocksDB 只有每边 3 次);Materialize 的 q01、q15 有约 15–20 µs 的倾向(0.135 → 0.149、0.126 → 0.147 ms,11 组交替),统计上不显著。
- 大查询之后,同一 worker 线程上接下来的 1–3 个请求会有 glibc malloc 停顿,逐次减弱;不影响 `--all` 顺序的热中位数,但同一线程上之后的大查询也会变慢:磁盘 Stream 上某段历史之后紧跟 x03 的请求 head 77–98 ms、base 0.90 ms;x09 之后 head 51–57 ms、base 9–11 ms。**已修复**(`docs/REFACTOR_BACKLOG.md` K.9):同样的历史之后,修复后的代码 0.64–1.02 ms,之后的大查询也不再变慢,见 §10.2。

### 10.2 分配器停顿的修复(K.9,2026-12-17)

§10.1 的 glibc malloc 停顿由 `b6a9fce`…`092140a` 修复(`CHANGELOG.md`,"Allocator stall fix (K.9)";`docs/REFACTOR_BACKLOG.md` K.9):`OPTIONAL` / `MINUS` 探测的 `RowIndex` 不再给每个键两个小堆块;out-of-core 字典上 ≥ 4096 行的大排序解码键时既不进 term cache 也不进 id memo;解的行至多 6 个槽时内联存放,投影出的结果行也是;有 `LIMIT`、无 `DISTINCT` 的分组查询只投影 OFFSET + LIMIT 个分组行;`COUNT(DISTINCT *)` 的集合也内联。答案与解序不变。

两边都用 rustc 1.89 以 `--release --features rocksdb` 构建:修复前是 `9f80b46`(§10.1 的 head,查询代码相同),修复后是 `092140a`;之后的 bit class 剪切(`7d39d31`)只在下文 x02 一条里。机器 4 vCPU、15 GiB,除测量外空闲(负载 0.4–1.0)。除工具包的 `devcheck.py`、`bench.py` 外,还用了一个在一个 keep-alive 连接上按给定顺序发查询、记录每次耗时的驱动脚本,以及一个统计每次分配调用的 `LD_PRELOAD` shim,都在仓库之外。

`--all`(`devcheck.py --all --warm 5`,修复前后交替两对):每种布局每次运行 38/38 OK。

| 布局 | 热中位数之和 修复前 → 修复后 | 修复后 / 修复前 | 结束时 VmHWM 修复前 → 修复后 | `--all` 顺序里 x04 的首次运行 修复前 → 修复后 |
|---|---:|---:|---:|---:|
| 快照 | 5.58 / 5.65 s → 4.89 / 4.38 s | 0.83 | 4083.9 / 4079.8 → 3984.5 / 3984.4 MiB | 2.17 / 2.17 → 0.73 / 0.69 ms |
| 磁盘 Stream | 10.80 / 10.68 s → 7.43 / 8.17 s | 0.73 | 1147.9 / 1058.2 → 897.8 / 897.9 MiB | 113.0 / 110.1 → 0.71 / 0.64 ms |
| 磁盘 Materialize | 6.04 / 6.16 s → 4.99 / 4.69 s | 0.79 | 3314.3 / 3306.8 → 3206.9 / 3209.4 MiB | 2.09 / 2.23 → 0.65 / 0.63 ms |
| RocksDB | 17.78 / 17.53 s → 17.32 / 13.79 s | 0.88 | 3182.6 / 3182.7 → 2751.1 / 2747.3 MiB | 1.48 / 2.37 → 0.74 / 0.77 ms |

这次 Materialize 上修复前的 x04 没有停顿(§10.1 的复测里 head 的 `--all` 运行是 101 / 95.6 / 2.39 ms);RocksDB 的计时噪声大,修复后两次运行的总和相差 26%。大查询的热中位数(两次的均值,修复前 → 修复后,ms):

| 查询 | 快照 | 磁盘 Stream | 磁盘 Materialize | RocksDB |
|---|---:|---:|---:|---:|
| x03 | 509 → 161 | 670 → 175 | 559 → 189 | 816 → 369 |
| x09 | 2095 → 1949 | 4018 → 2571 | 2294 → 2000 | 3198 → 2394 |
| q11 | 674 → 542 | 803 → 563 | 688 → 552 | 1236 → 987 |
| q13 | 121.5 → 95.6 | 123 → 107 | 137 → 91.9 | 344 → 318 |
| x05 | 100 → 66.1 | 103 → 68.9 | 105 → 60.6 | 263 → 215 |
| q14 | 180 → 176 | 466 → 517 | 214 → 230 | 1115 → 969 |
| q18 | 122 → 88.2 | 408 → 303 | 180 → 128 | 344 → 358 |
| x10 | 977 → 809 | 2438 → 1992 | 983 → 787 | 5600 → 5286 |
| x02 | 117 → 113 | 9.02 → 8.05 | 12.8 → 14.3 | 1444 → 1338 |

- 1 ms 以上的查询里,两对都快 10% 以上的:快照 10 条、Stream 13 条、Materialize 9 条、RocksDB 8 条;两对都慢 10% 以上的:没有。均值慢 10% 以上、但只在一对里慢的(噪声):Stream q04、q14,RocksDB q02、q07(RocksDB 的 q02 / q07 单独对中间构建复测,没有差别);Materialize x02 两对都慢(+21%、+3%,均值 +11%),只在一对里慢 10% 以上;两个构建执行的指令相同,是放置或噪声(bit class 剪切之后在 Stream 与 Materialize 上都快得多,见下文 x02)。1 ms 以上、两对都慢的只有这一条。q14 在 Stream 与 Materialize 上均值都慢(+11%、+7%),各只在一对里慢。两对都慢 10% 以上的亚毫秒查询:快照 q15、a02、a05、x11,Materialize x11、x12、x13,RocksDB q01、x11,慢 0.02–0.21 ms;其中 Materialize x11–x13(慢 0.12–0.19 ms)修复后执行的指令少 2.6–7.2%(callgrind),新起的服务器上和重放整个 `--all` 历史之后成对测量都相差在 ±0.03 ms 以内,是噪声。
- 分配调用(新起的 Stream 服务器上单条查询,shim 统计所有线程):x03 3,461,432 → 10,925,q13 1,249,524 → 7,025,q11 7,824,523 → 2,846,820,x09 12,178,826 → 5,797,793;同时存活的小块的峰值 1,235,491 → 1,770、1,244,468 → 2,059、3,095,666 → 2,930、5,638,148 → 约 945,000(x09 分组行的排序键串)。x09 之后 worker 的 arena 里 unsorted 链上剩 2 块(修复前 33,806)。

停顿的历史(磁盘 Stream,一个 keep-alive 连接,x04 的首次运行,ms;"q17 … x03 ×6" 是 K.9 复现用的顺序 q17、q18、a01–a05、x01、x02、x03,各 6 次):

| 历史 | 修复前 | 修复后 |
|---|---|---|
| `x09 ×2` | 52.8 / 54.7 / 53.3 | 1.02 / 0.85 |
| `q18 ×6`、`x03 ×2` | 124.1 / 104.5 / 117.1 | 0.78 / 0.72 |
| q17 … x03 ×6 | 112.4 / 114.6 | 0.72 / 0.82 |
| glibc mmap 阈值固定为 128 KiB:`x03 ×2` | 2.28 / 0.67 / 91.54 / 1.24 | 0.77 / 0.72 / 0.71 / 0.79 |
| 同上:`q18 ×6`、`x03 ×2` | 142.70 / 6.04 / 119.51 / 113.46 | 1.02 / 1.02 / 0.77 / 0.97 |
| 同上:`x09 ×2` | 49.23 / 49.52 | 1.06 / 0.87 / 0.91 / 0.90 |

这些运行里 x09 修复前 3.75–3.85 s、修复后 2.33–2.92 s,x03 410–650 → 174–325 ms。只修了 `RowIndex` 与大排序的中间构建上,`x09 ×2` 之后 x03 的中位数是 192–209 ms(没有 x09 时 200–216 ms,修复前 893 ms),q13 的热运行 114–126 ms(没有 x09 时 106–131 ms,修复前 385–388 ms):之后的大查询不再变慢。

- 合成数据(仓库外的生成器,默认参数,约 530 万条三元组,不含 IMDb 内容;磁盘 Stream,`gbuild --disk`,默认 `dict_cache_mb`,修复前后交替;s03、s09、s18 是与 x03、x09、q18 同类的大查询,s04 是一个小查询,s05 读出 2 万行):`s18 ×4`、`s03 ×2` 之后 s04 首次运行修复后 0.49–1.29 ms(7 次中 7 次 ≤ 3 ms),修复前这次只有 1 次停顿(75.44 ms,其余 1.84–3.01);改用 `s18 ×6`:修复前 82.57–91.78 ms(3 次全部停顿),修复后 0.50–0.60。`s09 ×2` 之后 s04 修复后 0.64–0.75 ms,修复前 12.38–14.05。`s09 ×2` 之后 s05 的首次运行修复后是新起服务器上首次运行的 0.80 倍(中位数;58.0–72.4 对 71.5–100.4 ms),修复前 1.37 倍(116.5–125.2 对 78.9–102.6 ms)。历史查询本身也更快:s09 中位数 4031 → 2764 ms,s03 522 → 223 ms,s18 1000 → 958 ms。
- 并发(`bench.py concurrency stream`,默认参数:8 个 keep-alive 客户端各 500 个请求,q01、q03、q15、q19,另有 1 个每次新建连接的客户端;两边各两次,再各两次 `--requests 5000`):每次全部请求 OK,0 错误、0 HTTP 错误、0 错误响应体;吞吐修复后 30,929 / 30,526、5000 请求时 26,712 / 27,870 rps,修复前 28,023 / 36,058、26,089 / 27,148 rps;p99 0.742 / 0.852、0.931 / 0.841 ms 对 0.991 / 0.791、0.955 / 0.881 ms,在运行间的波动之内。
- x02:修复时 Stream 上每次运行在四个大的临时块里分配约 29 MB,其中两个是 `bit_class_members` 复制的两个主语列表。K.9 没有给 x02 增加指令:callgrind 下每次运行 Stream 47.54 M、Materialize 73.03 M 条,修复前(`9f80b46`)、中间构建 `0e53577` 与修复后(`092140a`)总数相差不到 0.003%,占 Stream 93%、Materialize 98% 指令的那几个函数的计数一条不差;构建之间的差别都在放置上。(1)默认 malloc 下,某些历史之后 glibc 每次运行都把这些块重新缺页(2,691 页,每次 3–6 ms),另一些历史之后不会,哪个构建会取决于历史:新起的 Stream 服务器上每个构建都会(最后一个块落在 glibc 新建、运行后又解除映射的次级 arena 堆里);Stream 上 q08 之后修复后的构建会(9.3–11.1 ms),修复前的不会(5.5–7.7 ms);在 Materialize 上重放 `devcheck --all` 的顺序时反过来,修复前的构建会、修复后的不会。`GLIBC_TUNABLES=glibc.malloc.arena_max=1` 时都不会每次运行重新缺页。(2)新起的服务器上修复后与修复前没有一致的差别:新起的服务器并排、逐请求交错测量(每轮在每个服务器上跑一次 x02、顺序轮换,30 轮一组,按组做符号检验),成对差在 −0.6 至 +0.5 ms 之间,符号在批次之间翻转。之前记的"新起服务器上修复后仍慢约 1 ms"比较的是先后起的服务器(每个构建 1–8 个),而宿主机的速度在漂移。(3)中间构建 `0e53577` 比两者快 0.15–0.9 ms(各批次成对差的中位数),只是因为它的链接把 `retain(is_entity_id)` 那个 29 字节的循环(Stream x02 指令的 62%)放在了 64 字节行里的另一个位置(偏移 16,其它构建是 48):重新链接 `092140a` 自己的目标文件、把含这个循环的代码单元后移 32 字节(x02 的热代码里只有这个循环在行内的偏移变了,变成 16),它就和 `0e53577` 一样快,即循环的对齐。`7d39d31` 去掉了这个循环:过滤改为在每个有序列表的第一个字面量 id 处截断(二分查找),单谓词的 class 直接用存储返回的列表、不再复制。x02 每次 47.54 → 16.51 M 条指令(Stream)、73.03 → 42.00 M(Materialize);Stream 上大的临时块剩两个(约 15 MB,列表缓存的副本),每个服务器上至多再缺页一次、不再每次运行都缺页。交错测量,新起的 Stream 服务器上 x02(两批,各 16 组):单 arena 4.13 / 4.16 ms,`092140a` 7.97 / 8.26、`9f80b46` 7.97 / 8.25 ms,对 `092140a` 成对 −3.77 / −3.98 ms;默认 malloc 4.26 / 4.32 ms,对 13.46 / 13.64、13.71 / 13.52 ms,成对 −9.26 / −9.31 ms;每组都更快(p = 3e-5)。q08 之后 2.5–3.9 ms(`9f80b46` 5.9–7.1、`092140a` 9.7–11.5 ms)。同样的设计下 x07 1.38 → 0.82 ms,a02 2.72 → 2.25 ms,q17 175 → 164 ms。`devcheck --all`(对 `092140a` 交替两对,38/38 OK):x02 Stream 7.47 / 6.70 → 2.56 / 2.60 ms,Materialize 10.5 / 10.9 → 5.97 / 6.55 ms;两对都慢 5% 且 0.2 ms 以上的九条里只有 Stream q14 执行改动的代码(指令少 0.4%),单独以相反顺序复测时只有 Materialize q10 仍慢,交错测量则不慢(3.22 → 3.12 ms,12 组里 3 组慢)。别的历史下剩下的两个块会不会又被每次重新缺页,仍取决于放置。
- 宽行:超过 6 个槽的行放在堆上,仍是每行一个堆块,每行比修复前多 32 字节。按 8 个变量分组(新起的服务器,两次):Stream VmHWM 185.3 / 185.1 → 213.7 / 213.8 MiB(分组本身在打开后的峰值 174 → 199 MiB,+14%),快照 2606.6 / 2606.5 → 2636.5 / 2636.6 MiB;5 个变量时 Stream 137.8 / 137.4 → 142.6 / 142.5 MiB,快照 2611.0 / 2611.1 → 2601.5 / 2601.8 MiB。LUBM(`testdata/lubm` 的 14 条查询各 3 次,新起的服务器,4 种布局)全部回答;结束时 VmHWM 多 1.4–2.9 MiB(29.0–32.5 对 26.8–30.2 MiB),是文件页(二进制更大),打开后的匿名内存两边相同。

### 10.3 第三轮:计数、分组、过滤与 top-k(2026-12)

第三轮(`922de03` 之后的全部提交;`CHANGELOG.md`,"Performance round 3")分四波,每波几个并行的工作包。它改的不再是个别慢查询,而是每条查询都在重复的工作:为一个计数、几个值或前十行读完整个谓词,逐行查找一次扫描就能给出的东西,以及把上一条查询刚算过的再算一遍。答案不变;解序除一处修正(`NaN` 键的并列)外不变。机制见 `docs/DESIGN.md` §10,数据库因此常驻的内存见 `docs/DEPLOY.md` 的 "Memory a database keeps for its queries"。

**方法**:与 §10.1、§10.2 相同的工具包、数据与四种布局。两边都用 rustc 1.89 以 `--release --features rocksdb` 构建;`devcheck.py --all --warm 5`:每种布局新起一个服务器,38 条查询按固定顺序进行,每条先跑一次(**首次运行**),紧接着再跑 5 次取中位数(**热**),然后才换下一条;四个版本(起点、第 3 波后、第 4 波前半后、最终代码)在每种布局上轮流测三轮,第二轮次序相反,机器上没有其他作业。下面每条查询的数字是三轮的中位数。每个答案都对照期望答案检查。读这些数字时要知道:

- **查询结果缓存是关的。** 产品默认开着它(`query_cache_size`,64 MiB):同一文本第二次运行由它回答,0.1–0.2 ms,这一轮之前就是如此。热运行的数字说的是它帮不上忙的情况:换了常量、`LIMIT` 或聚合的查询,结果大到不进缓存的查询,以及写入之后。
- **热运行含有前几次运行留下的东西**:长列表、组的大小、值的顺序、列出的种子、子串列表。它们由写入清除,重启后要重新得到;每次查询前都有写入的负载得不到这一部分。
- 首次运行之和里,一条查询可能用到同一服务器上排在它前面的查询留下的东西(例如 x09 用 q11 数过的组),库文件在 page cache 里;它不是"单独冷启动"的时间。
- RocksDB 与 Stream 上,值得保留的列表要在查询回来几次之后才读(`CHANGELOG.md`,"What you notice first");中间单独一次变慢的运行是在为后面的运行读列表。`EvalStats::list_rent` 与两个 store 的 `kept_list_counts()` 可以看出来。
- **Stream 的长列表由查询分段制作**,要 38 条查询轮流跑十几到二十几轮之后才齐。`devcheck.py --all` 把每条查询连跑 6 次再换下一条,所以下面的表里看不到它的好处(单独测得 1.07 倍);轮流跑的数字见下文"轮流运行"。

**各波之后的总和**(38 条之和,ms;起点是 `f7e9943`,代码与 `922de03` 相同;第 3 波后是 `db0f11e`,第 4 波前半之后是 `71b0af1`,最终代码是 `49ade82`):

| 布局 | 热:起点 | 第 3 波后 | 第 4 波前半后 | 最终 | 首次:起点 | 第 3 波后 | 第 4 波前半后 | 最终 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 快照 | 4,694 | 386 | 61.4 | 50.8 | 9,086 | 2,325 | 214 | 227 |
| 磁盘 Stream | 7,348 | 460 | 148 | 138 | 9,696 | 992 | 692 | 733 |
| 磁盘 Materialize | 4,395 | 361 | 69.9 | 57.3 | 9,409 | 2,589 | 343 | 353 |
| RocksDB | 11,639 | 962 | 510 | 79.2 | 17,370 | 3,322 | 1,007 | 948 |

第 3 波后快照、Materialize 与 RocksDB 的首次运行之和里,最大的一条是 q18(约 1.8–2 s):它当时要等子串索引建成;第 4 波起前三个常量改为读一遍字典。

**最终汇总**。起点 → 最终代码,方法如上;"几何平均"是单查询热中位数之比(起点 / 最终)的几何平均,"快 ≥ 2× / ≥ 10×"与"慢 > 10%"是查询条数(后者只算起点在 1 ms 以上、三轮都慢的)。

| 布局 | 热中位数之和 | 倍数 | 首次运行之和 | 倍数 | 几何平均 | 快 ≥ 2× / ≥ 10× | 慢 > 10% | 答案 OK 起点 / 最终 | 结束时 VmHWM |
|---|---:|---:|---:|---:|---:|---:|---:|---|---:|
| 快照 | 4,694 → 50.8 | 92.5× | 9,086 → 227 | 40.0× | 9.31× | 17 / 13 | 0 | 38 / 38 | 3,988 → 2,572 MiB |
| 磁盘 Stream | 7,348 → 138 | 53.3× | 9,696 → 733 | 13.2× | 9.87× | 18 / 12 | 0 | 38 / 38 | 824 → 149 MiB |
| 磁盘 Materialize | 4,395 → 57.3 | 76.7× | 9,409 → 353 | 26.6× | 9.40× | 20 / 13 | 0 | 38 / 38 | 3,222 → 2,091 MiB |
| RocksDB | 11,639 → 79.2 | 147× | 17,370 → 948 | 18.3× | 16.1× | 20 / 15 | 0 | 38 / 38 | 2,750 → 1,254 MiB |

**逐条查询,热中位数**。起点 → 最终代码,ms。

| 查询 | 快照 | 磁盘 Stream | 磁盘 Materialize | RocksDB |
|---|---:|---:|---:|---:|
| q01 | 0.28 → 0.17 | 0.24 → 0.21 | 0.23 → 0.27 | 0.25 → 0.24 |
| q02 | 0.68 → 0.62 | 1.09 → 0.96 | 0.59 → 0.68 | 1.21 → 0.96 |
| q03 | 0.16 → 0.16 | 0.20 → 0.19 | 0.17 → 0.19 | 0.26 → 0.21 |
| q04 | 1.51 → 1.25 | 2.01 → 1.53 | 1.51 → 0.98 | 2.54 → 1.75 |
| q05 | 1.68 → 1.85 | 2.55 → 2.20 | 2.72 → 1.99 | 4.36 → 3.55 |
| q06 | 41.2 → 1.51 | 120 → 4.16 | 56.4 → 1.72 | 145 → 3.04 |
| q07 | 104 → 8.16 | 381 → 40.7 | 129 → 8.61 | 729 → 7.74 |
| q08 | 62.9 → 1.85 | 84.0 → 3.27 | 89.5 → 3.89 | 119 → 4.60 |
| q09 | 1.19 → 0.81 | 2.12 → 1.12 | 0.72 → 0.82 | 17.5 → 2.60 |
| q10 | 2.43 → 1.81 | 3.95 → 2.23 | 2.19 → 1.70 | 3.88 → 2.68 |
| q11 | 475 → 0.20 | 556 → 0.22 | 530 → 0.22 | 787 → 0.20 |
| q12 | 0.15 → 0.15 | 0.19 → 0.13 | 0.32 → 0.15 | 0.17 → 0.13 |
| q13 | 88.5 → 0.25 | 106 → 0.29 | 91.4 → 0.22 | 209 → 0.18 |
| q14 | 150 → 0.81 | 403 → 1.36 | 174 → 0.77 | 681 → 1.54 |
| q15 | 0.22 → 0.23 | 0.32 → 0.22 | 0.23 → 0.16 | 0.16 → 0.35 |
| q16 | 1.10 → 0.95 | 1.26 → 1.34 | 0.71 → 0.64 | 15.6 → 1.38 |
| q17 | 52.7 → 13.2 | 154 → 35.9 | 96.3 → 15.0 | 218 → 30.3 |
| q18 | 81.4 → 11.4 | 263 → 34.6 | 110 → 13.6 | 238 → 11.2 |
| q19 | 0.23 → 0.39 | 0.28 → 0.27 | 0.30 → 0.20 | 0.26 → 0.20 |
| q20 | 0.67 → 0.37 | 0.56 → 0.66 | 0.63 → 0.36 | 0.81 → 0.57 |
| a01 | 0.14 → 0.16 | 0.16 → 0.23 | 0.20 → 0.13 | 0.21 → 0.24 |
| a02 | 0.13 → 0.14 | 1.66 → 0.17 | 22.5 → 0.29 | 0.18 → 0.16 |
| a03 | 0.24 → 0.20 | 0.37 → 0.22 | 0.30 → 0.20 | 0.40 → 0.24 |
| a04 | 0.13 → 0.13 | 41.2 → 0.14 | 0.14 → 0.13 | 0.15 → 0.13 |
| a05 | 0.23 → 0.21 | 0.36 → 0.39 | 0.43 → 0.36 | 0.36 → 0.24 |
| x01 | 0.87 → 0.78 | 2.09 → 1.29 | 1.30 → 0.62 | 2.71 → 1.52 |
| x02 | 88.2 → 0.18 | 3.56 → 0.19 | 8.43 → 0.32 | 859 → 0.18 |
| x03 | 182 → 0.12 | 182 → 0.14 | 188 → 0.15 | 312 → 0.14 |
| x04 | 0.49 → 0.16 | 0.36 → 0.16 | 0.48 → 0.15 | 0.53 → 0.19 |
| x05 | 68.9 → 0.52 | 66.1 → 0.44 | 78.3 → 0.39 | 154 → 0.36 |
| x06 | 289 → 0.18 | 541 → 0.27 | 309 → 0.34 | 901 → 0.16 |
| x07 | 46.5 → 0.15 | 0.75 → 0.16 | 1.32 → 0.17 | 281 → 0.12 |
| x08 | 0.35 → 0.22 | 0.28 → 0.21 | 0.36 → 0.17 | 0.38 → 0.18 |
| x09 | 2,196 → 0.56 | 2,446 → 0.56 | 1,829 → 0.74 | 2,362 → 0.45 |
| x10 | 753 → 0.15 | 1,978 → 0.16 | 667 → 0.18 | 3,589 → 0.12 |
| x11 | 0.35 → 0.13 | 0.32 → 0.20 | 0.32 → 0.16 | 0.42 → 0.20 |
| x12 | 0.42 → 0.22 | 0.59 → 0.57 | 0.35 → 0.20 | 0.39 → 0.38 |
| x13 | 0.44 → 0.46 | 1.08 → 0.71 | 0.42 → 0.41 | 0.88 → 0.83 |

**逐条查询,首次运行**。起点 → 最终代码,ms;只列起点或最终代码在某种布局上超过 10 ms 的查询。其余 18 条(q01–q04、q10、q12、q15、q19、q20、a01、a03、a05、x01、x04、x08、x11–x13)合计:快照 13.8 → 10.4,Stream 28.1 → 21.7,Materialize 14.1 → 10.3,RocksDB 30.4 → 19.0。

| 查询 | 快照 | 磁盘 Stream | 磁盘 Materialize | RocksDB |
|---|---:|---:|---:|---:|
| q05 | 2.18 → 2.37 | 12.3 → 10.7 | 3.17 → 2.22 | 8.41 → 10.4 |
| q06 | 41.5 → 8.54 | 222 → 91.3 | 75.2 → 21.4 | 285 → 29.7 |
| q07 | 104 → 12.8 | 592 → 39.2 | 151 → 8.46 | 1,083 → 256 |
| q08 | 66.5 → 2.70 | 138 → 30.1 | 118 → 11.8 | 160 → 103 |
| q09 | 1.56 → 1.33 | 8.06 → 3.89 | 1.15 → 0.84 | 21.1 → 2.87 |
| q11 | 478 → 46.0 | 742 → 51.8 | 531 → 40.2 | 900 → 109 |
| q13 | 94.6 → 5.57 | 158 → 8.90 | 114 → 4.71 | 232 → 0.33 |
| q14 | 134 → 14.8 | 474 → 44.9 | 173 → 20.0 | 707 → 19.3 |
| q16 | 1.49 → 1.44 | 7.56 → 1.88 | 0.91 → 0.71 | 19.7 → 1.37 |
| q17 | 54.0 → 12.0 | 347 → 214 | 101 → 59.0 | 237 → 54.4 |
| q18 | 4,610 → 102 | 327 → 174 | 4,964 → 134 | 5,210 → 339 |
| a02 | 0.18 → 0.17 | 9.99 → 6.53 | 19.7 → 19.8 | 0.39 → 0.28 |
| a04 | 0.14 → 0.13 | 45.8 → 0.19 | 0.21 → 0.16 | 0.28 → 0.20 |
| x02 | 91.6 → 0.25 | 4.28 → 4.62 | 9.88 → 0.25 | 973 → 0.35 |
| x03 | 184 → 0.15 | 221 → 0.17 | 202 → 0.18 | 321 → 0.16 |
| x05 | 62.1 → 4.64 | 77.7 → 7.35 | 75.9 → 4.62 | 153 → 0.58 |
| x06 | 329 → 0.27 | 1,568 → 19.7 | 301 → 13.4 | 890 → 0.35 |
| x07 | 48.0 → 0.17 | 14.2 → 0.28 | 1.85 → 0.24 | 318 → 0.18 |
| x09 | 2,066 → 0.81 | 2,779 → 1.70 | 1,927 → 0.80 | 2,290 → 0.61 |
| x10 | 704 → 0.30 | 1,920 → 0.22 | 625 → 0.23 | 3,530 → 0.16 |

三轮都比起点慢 10% 以上的查询:没有(热运行不论长短,首次运行看 1 ms 以上的)。按三轮的中位数,152 个(查询,布局)里热运行有 11 个慢 10% 以上,都在 2 ms 以下,至多慢 0.2 ms;1 ms 以上的首次运行有 3 个(Stream 的 x12 1.2 → 1.3,RocksDB 的 q01 0.93 → 1.03 与 q05 8.4 → 10.4 ms)。剩下的时间集中在少数几条:q07、q17、q18 三条占热运行之和的 62–81%;首次运行里还有 q11、q06 与 q08。

哪条查询由什么变快(机制见 `docs/DESIGN.md` §10):

| 机制 | 查询 |
|---|---|
| 单个模式的计数来自统计;不影响计数的 `OPTIONAL` 不求值 | x10、x03 |
| 星形计数:按主语的行程长度相乘,两个列表归并,或按宾语并行走 | x02、x07、q07 |
| 分组来自索引,先排组的大小,store 记住大小 | q11、q13、x05、x09 |
| FILTER 的取值先于计划求出(value sets) | x06、q06、q08、q17、q18 |
| `ORDER BY` 的界,以及从最好的值开始 | q14 |
| 文本条件在字典的串上判定;前几个子串常量读一遍字典 | q18 |
| 可能提前停止的扫描先逐主语走;列出的种子留给下一条查询 | a02、a04、a05、q09、q16、x02、x07 |
| RocksDB 保留长列表 | RocksDB 上的 q06、q07、q08、q14、q17、q18 |
| Stream 的查询分段制作长列表(只在轮流运行时) | Stream 上的 q07、q06、q17、q10、q08 |

其余查询是点查询,或是 §10 已经修好的形状,这一轮没有改变它们。

**轮流运行(Stream,分段制作的列表)**。38 条查询依次各跑一次为一轮,共 60 轮,一个进程,只计查询线程的 CPU 时间,查询结果缓存关;两边(合入分段制作之前与之后)逐轮交替,各用自己的库副本,机器上有其他作业。三组,第 27–60 轮的中位数,ms:

| 查询 | 之前 | 之后 | 三组的倍数 |
|---|---:|---:|---|
| q07 | 43–47 | 7.9–8.5 | 0.18 / 0.18 / 0.18 |
| q06 | 8.4–9.1 | 3.1–3.3 | 0.36 / 0.36 / 0.37 |
| q17 | 33–35 | 19–21 | 0.59 / 0.56 / 0.57 |
| q10 | 2.4–2.6 | 1.9–2.1 | 0.82 / 0.81 / 0.80 |
| q08 | 4.8–5.2 | 4.3–4.7 | 0.91 / 0.89 / 0.89 |
| q18 | 34–37 | 34–38 | 1.03 / 1.01 / 0.97 |
| 38 条之和 | 142–153 | 87–95 | 0.62 / 0.61 / 0.61 |

代价在前面:列表从第 4 轮开始做,在第 5、14、17、26 轮做成;第 4–10 轮各是之前的 1.05–1.10 倍,累计约在第 15 轮持平,26 轮累计 0.8–0.9 倍,60 轮累计 0.71–0.75 倍。只有查找的查询在此期间要 1.1–1.3 倍的时间,最坏 1.5 倍;一条查询若自己就很贵、但又不如列表贵,会接连慢几次,之前只慢一次(合成数据,300 万对的列表:一次 269 ms 加五次 88–107 ms,之前是一次 297 ms;14 次合计是之前的 1.26 倍)。稳定之后 q04 是之前的 1.09–1.15 倍(2.3 → 2.5 ms),q05、x01、q14、q16(都在 4 ms 以下)是 1.02–1.11 倍。`--all` 之后服务器的内存 134 → 194 MiB。每 8 或 60 条查询写一次时没有列表开始做,进程的 CPU 时间仍是 0.91 与 0.80 倍:这来自一次读完一个长列表变快了。

**轮流运行(四种布局)**。同样 38 条查询依次各跑一次为一轮,一个服务器,经 HTTP 计墙钟时间,查询结果缓存关,机器上没有其他作业;三个版本在时间上紧挨着交替(同一版本隔几分钟再测会差到 30%,所以只比相邻的),Stream 四组,其余三组。每轮之和稳定之后的中位数,ms:

| 布局 | 第 3 波后 | 第 4 波前半后 | 最终 | 第 3 波后 / 最终 |
|---|---:|---:|---:|---|
| 快照 | 394–413 | 76–85 | 62–66 | 6.0–6.5× |
| 磁盘 Stream(第 27–50 轮) | 514–574 | 196–213 | 119–122 | 4.2–4.8× |
| 磁盘 Materialize | 392–432 | 83–86 | 68–76 | 5.2–6.4× |
| RocksDB | 1006–1164 | 544–595 | 82–89 | 11.3–14.0× |

Stream 的每轮之和在第 3–16 轮是 160–215 ms,第 17 轮起(又有长列表做成)100–155 ms。

**对照最初版本**(`f585d65`,§10.1 的 base;同一次测量,`--warm 1`,每种布局一次,答案全部 OK):38 条的热运行之和快照 68.8、Stream 139、Materialize 65.7、RocksDB 231 s,首次运行 77.8、159、75.8、264 s;最终代码是它的 1/1,356、1/1,009、1/1,147、1/2,918(热)与 1/342、1/216、1/215、1/279(首次)。总和由几条当初要几秒到一两分钟的查询决定;单条查询的几何平均是 417、378、287、616 倍。

**工具包之外**(各包自己的测量,机器上有其他作业,只宜看数量级;起点或该包的基线 → 该包):

| 操作 | 之前 | 之后 |
|---|---:|---:|
| `gbuild --disk`,工具包的 N-Triples 文件 | 64 s | 26 s |
| `gbuild`,快照,同一文件 | 127 s | 73 s |
| 打开磁盘库(Materialize,文件在 page cache 里) | 4.6 s | 3.0 s |
| 同上,page cache 已清 | 7.7 s | 5.2 s |
| 打开 RocksDB 库(`gquery` 加一个空 `ASK`) | 4.5 s | 3.3 s |
| `gadd` 3 万条合成语句到工具包磁盘库的副本 | 4.0 s | 1.25 s |
| `gsub` 同样的语句 | 10.5 s | 0.9 s |
| RocksDB,page cache 已清,q07 首次运行 | 2.3–2.5 s | 0.9 s |
| 所有标题上的 `REGEX`(`COUNT(*)`),Stream | 1.2 s | 0.15 s |
| 所有人名上两个字母的 `CONTAINS`(`COUNT(*)`),Stream | 7.3 s | 0.3 s |
| 8 个客户端同时跑 12 条查询的混合各两遍,快照 / Stream / Materialize / RocksDB | 3.9 / 23 / 5.4 / 19 s | 0.7 / 2.2 / 0.6 / 2.4 s |

快照的打开:优先级提高、因此有核可用时 5.6 → 4.2 s;page cache 已清时约 7.3 → 6.2 s;文件在 page cache 里、四个核都忙时看不出差别。

**变慢的和没有帮助的**,连同数字:`CHANGELOG.md`,"Performance round 3" 的 "Accepted trade-offs"。要点:为后面的查询做一次准备的那次运行(值的顺序至多 5 倍;RocksDB 读列表至多 3 倍);每两三条查询之间就有写入时,RocksDB 在时间上没有好处,执行的指令最多多五分之一;一个进程里用到四个或更多不同的子串常量时,除了建索引还要多读三遍字典;约 2 ms 以下的若干形状慢 1.15–2.2 倍。没有做的事:`docs/REFACTOR_BACKLOG.md` 第 L 部分。

### 10.4 第四轮:Stream 模式(2026-12)

这一轮(`56131e3` 之后的提交;`CHANGELOG.md`,"Stream mode, fourth round")只针对不载入内存就查询的磁盘库(`disk_query_mode=stream`)。第三轮之后它稳定下来的时间花在逐个判定的字符串、每次从根走下去的查找、FILTER 刚读过又再读一遍的三元组,以及要等近二十轮才被列表取代的整谓词遍历上;首次运行的时间花在一页一页地读谓词上。答案与解序在每种布局上都不变。机制见 `docs/STORAGE_BACKEND.md` 与 `docs/DESIGN.md` §10。

**方法**:与 §10.3 相同的工具包、数据与两种跑法:

- **连着跑**:`devcheck.py --all --mode stream --warm 5`,新起一个服务器,每条查询先跑一次(首次),紧接着 5 次取中位数(热),再换下一条;三轮。
- **轮流跑**:38 条查询依次各跑一次为一轮,一个服务器;三组。服务器上实际的负载更像这一种:一条查询回来时,别的查询已经用过缓存。

三个版本(第 3 波后 `db0f11e`;这一轮之前 `49ade82`,代码与 `56131e3` 相同;最终代码 `2e3cdb8`)在时间上紧挨着交替(连着跑的第二轮次序相反),机器上没有其他作业;rustc 1.89,`--release --features rocksdb`,查询结果缓存关。每个答案都对照期望答案检查,全部正确。§10.3 里"读这些数字时要知道"的各条在这里同样适用。

**总和**(38 条之和,ms):

| | 第 3 波后 | 这一轮之前 | 最终 | 第 3 波后 / 最终 | 这一轮之前 / 最终 |
|---|---:|---:|---:|---:|---:|
| 连着跑:热中位数之和 | 470 | 144 | 60.1 | 7.8× | 2.4× |
| 连着跑:首次运行之和 | 1,067 | 802 | 424 | 2.5× | 1.9× |
| 轮流跑:第 1 轮 | 1,008 | 815 | 442 | 2.3× | 1.8× |
| 轮流跑:第 2 轮 | 534 | 211 | 123 | 4.4× | 1.7× |
| 轮流跑:第 3–5 轮 | 469 | 171 | 70.6 | 6.6× | 2.4× |
| 轮流跑:稳定后 | 470 | 104 | 70.0 | 6.7× | 1.5× |
| 轮流跑:前 12 轮累计 | 6,306 | 2,662 | 1,259 | 5.0× | 2.1× |
| 连着跑结束时的 VmHWM,MiB | 282 | 149 | 138 | | |
| 轮流跑结束时的 VmHWM,MiB | 432(12 轮) | 450(40 轮) | 227(40 轮) | | |

"稳定后"是后一半各轮的中位数:第 3 波后跑 12 轮,另两个版本 40 轮。每条查询连着跑 31 次(另测两轮)时,没有一条查询的累计时间比之前长;38 条合计 4.5–4.6 → 2.1 s。三轮(三组)之间,最终代码的热运行之和是 60.0–62.2 ms,稳定后是 68.7–70.8 ms。

**逐条查询**,这一轮之前 → 最终代码,ms;三轮(三组)的中位数。

| 查询 | 首次:之前 → 之后 | 热:之前 → 之后 | 轮流,稳定后:之前 → 之后 |
|---|---:|---:|---:|
| q01 | 0.83 → 0.70 | 0.23 → 0.20 | 0.28 → 0.26 |
| q02 | 2.97 → 2.60 | 1.04 → 0.76 | 0.86 → 0.75 |
| q03 | 0.34 → 0.34 | 0.17 → 0.19 | 0.28 → 0.27 |
| q04 | 4.85 → 4.27 | 1.68 → 1.31 | 2.85 → 2.50 |
| q05 | 10.6 → 9.03 | 2.55 → 1.77 | 4.16 → 3.46 |
| q06 | 110 → 28.6 | 5.28 → 1.96 | 3.64 → 3.06 |
| q07 | 41.0 → 39.7 | 46.3 → 8.66 | 8.74 → 9.06 |
| q08 | 34.2 → 24.6 | 4.23 → 3.38 | 4.92 → 3.93 |
| q09 | 4.77 → 4.79 | 1.25 → 1.23 | 2.08 → 1.83 |
| q10 | 5.56 → 3.99 | 2.58 → 1.79 | 2.82 → 2.20 |
| q11 | 54.5 → 28.7 | 0.22 → 0.23 | 0.40 → 0.41 |
| q12 | 0.19 → 0.19 | 0.13 → 0.12 | 0.35 → 0.24 |
| q13 | 9.58 → 4.25 | 0.22 → 0.20 | 0.33 → 0.30 |
| q14 | 48.8 → 41.5 | 1.49 → 1.38 | 1.84 → 1.67 |
| q15 | 0.36 → 0.36 | 0.12 → 0.15 | 0.31 → 0.29 |
| q16 | 1.63 → 1.54 | 1.17 → 1.12 | 1.33 → 1.33 |
| q17 | 221 → 79.9 | 34.7 → 18.1 | 22.8 → 14.6 |
| q18 | 201 → 119 | 34.3 → 12.8 | 36.6 → 12.9 |
| q19 | 0.57 → 0.53 | 0.16 → 0.20 | 0.51 → 0.51 |
| q20 | 0.78 → 0.73 | 0.39 → 0.39 | 0.83 → 0.72 |
| a01 | 0.20 → 0.17 | 0.12 → 0.13 | 0.26 → 0.26 |
| a02 | 6.34 → 2.35 | 0.14 → 0.13 | 0.26 → 0.28 |
| a03 | 0.38 → 0.36 | 0.18 → 0.19 | 0.31 → 0.31 |
| a04 | 0.15 → 0.17 | 0.11 → 0.13 | 0.20 → 0.20 |
| a05 | 0.26 → 0.31 | 0.21 → 0.21 | 0.26 → 0.26 |
| x01 | 2.35 → 1.66 | 1.32 → 0.61 | 2.28 → 1.61 |
| x02 | 5.36 → 2.62 | 0.16 → 0.14 | 0.32 → 0.28 |
| x03 | 0.16 → 0.16 | 0.11 → 0.10 | 0.17 → 0.16 |
| x04 | 0.34 → 0.48 | 0.14 → 0.15 | 0.23 → 0.22 |
| x05 | 7.53 → 3.73 | 0.52 → 0.40 | 0.55 → 0.51 |
| x06 | 20.4 → 11.2 | 0.20 → 0.17 | 0.23 → 0.22 |
| x07 | 0.19 → 1.34 | 0.13 → 0.14 | 0.16 → 0.15 |
| x08 | 0.26 → 0.27 | 0.16 → 0.16 | 0.20 → 0.19 |
| x09 | 1.88 → 1.50 | 0.70 → 0.50 | 0.65 → 0.63 |
| x10 | 0.21 → 0.21 | 0.13 → 0.13 | 0.14 → 0.15 |
| x11 | 0.26 → 0.25 | 0.13 → 0.14 | 0.19 → 0.18 |
| x12 | 1.23 → 0.80 | 0.39 → 0.31 | 0.91 → 0.72 |
| x13 | 0.72 → 0.52 | 0.57 → 0.41 | 0.92 → 0.68 |

要点:

- **稳定得更早。** 轮流跑时最终代码从第 3 轮起就是 63–78 ms;之前要到第 17 轮(q07 的列表做成)与第 26 轮(q17)才降下来。q17 的成对列表仍要等约三十轮:在那之前每次约 17–23 ms,之后 13–15 ms。
- **三轮都比之前慢 10% 以上的**:热运行没有;首次运行只有 x07(0.19 → 1.34 ms),以前它能用上排在前面的查询留下的列表;单独在新起的服务器上,它的首次运行是 23–25 → 5.7–6.2 ms。
- 剩下的时间集中在三条:q07、q17、q18 占热运行之和的三分之二,都是要走遍一两个长谓词或判定大量字符串的查询。38 条里有 26 条在两种跑法下都不到 1 ms,这一轮基本没有改变它们的热运行(首次运行里 q11、q13、a02、x02、x05、x06 少了约一半),所以单条查询热中位数之比的几何平均只有 1.22 倍(对第 3 波后 2.37 倍)。

哪条查询由什么变快:

| 机制 | 查询 |
|---|---|
| 按宾语的遍历把读过的留作列表,下一次在内存里归并 | q07 |
| 文本条件成批判定,字典记住每个串含哪些字母对 | q18 |
| FILTER 求取值时读过的三元组留给模式用;多行的主语一起查找;查找从上一次的位置继续 | q17、q06、q08、q10、x01、q02、q04、q05 |
| 长谓词绕过 page cache 成批读,主语在位图里标记 | q06、q08、q11、q13、q14、q17、q18、x02、x05、x06 的首次运行 |
| 读入的页用被换出的页的缓冲区 | 所有要从文件读页的查询,各少量 |

**其他布局**。文本函数的否定(`!CONTAINS` 等)与字符串的大小比较、FILTER 读过的三元组、主语无序时在列表里成组的查找、星形计数里两个现成列表的归并与结果输出的改动对每种布局都生效;文本条件的成批判定与字母对的标记(字典在磁盘上时才有)和其余的只对 Stream:

| 布局 | 热中位数之和 | 首次运行之和 | 轮流跑,稳定后 |
|---|---:|---:|---:|
| 快照 | 48.9 → 44.1 | 224 → 217 | 56.1 → 50.0 |
| 磁盘 Materialize | 55.2 → 47.0 | 352 → 340 | 60.2 → 54.8 |
| RocksDB | 85.2 → 74.2 | 1,020 → 925 | 81.2 → 73.6 |

(ms,之前 → 之后;连着跑三轮,轮流跑两组各 12 轮。)1 ms 以上的热运行里,三轮都慢 10% 以上的只有 RocksDB 上的 q18:热中位数 11.5 → 14.7 ms。它的长列表改在第六次运行时才读(那一次约 100 ms),之前是在头两次:首次运行 356 → 270 ms,读过列表之后 10.5–11 ms,与之前相同或略快。1 ms 以上的首次运行里,三轮都慢 10% 以上的只有 RocksDB 上的 q20(2.3 → 11.7 ms):那是一次约 10 ms 的停顿,两个版本都有,落在哪条查询上不同(再测三轮,之前的版本里它也落在 q20 与 q18 上),原因没有查。

**变慢的**,连同数字:`CHANGELOG.md` 同一节的 "Accepted trade-offs"。没有做的事:`docs/REFACTOR_BACKLOG.md` 第 M 部分。
