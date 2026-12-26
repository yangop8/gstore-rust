//! Aggregates answered from the store's indexes and statistics, without
//! producing the WHERE solutions.
//!
//! A child module of the evaluator, like `aggregate` (which counts, groups
//! and sorts solutions that were produced). It never changes an answer: a
//! query it does not take falls through to the evaluation it replaces, and
//! one it takes returns the same rows in the same order. Its rules run only
//! with [`TopKOptions::early_termination`] on.
//!
//! # Counts of one triple pattern
//!
//! A query whose only results are counts (`count_items` in `aggregate`) and
//! whose WHERE clause is one triple pattern with distinct variables has one
//! solution per triple the pattern matches, so its counts are statistics of
//! the store, exact by the contract of [`TripleSource`] ("Statistics are
//! exact"):
//!
//! | pattern | `COUNT(*)`, `COUNT(?v)` | `COUNT(DISTINCT ?v)` |
//! |---|---|---|
//! | `?s ?p ?o` | `triple_count` | `distinct_subjects`, `num_predicates`, `distinct_objects` |
//! | `?s <p> ?o` | `count_so_by_p` | `pred_distinct_subj`, `pred_distinct_obj` |
//! | `<s> <p> ?o` | `count_o_by_sp` | the same |
//! | `?s <p> <o>` | `count_s_by_po` | the same |
//!
//! A variable the pattern does not bind counts 0, and so does everything
//! when a constant of the pattern is not in the dictionary. The counts of a
//! query come all from the store or all from its streamed solutions: when one
//! has no entry in the table, reading the others would save nothing.
//!
//! What is not read from the store:
//!
//! * a mixed variable (in predicate position here and bound some other way
//!   elsewhere) and a variable the pattern repeats: such a pattern does not
//!   have one solution per triple;
//! * the counts of a predicate whose count is not below 2³¹
//!   (`EXACT_COUNT_LIMIT`): the on-disk store keeps it in 32 bits that
//!   saturate at `u32::MAX`, and a transaction adjusts a saturated count;
//! * a distinct count for which the store has to look at more than
//!   [`STAT_PROBE_LIMIT`] keys ([`TripleSource::distinct_stat_probes`]): the
//!   ones a transaction changed, or, over shards, the lists they gather.
//!   That work cannot be cancelled, the streamed count can.
//!
//! # `OPTIONAL`s that change no count
//!
//! `L OPTIONAL { ?c <p> ?o }` has exactly the solutions of `L`, one for one,
//! when `<p>` has at most one triple per subject — `count_so_by_p` equals
//! `pred_distinct_subj` — and `L` always binds `?c`: a solution of `L` either
//! gains its one `?o` or stays as it is. When only counts are asked for, and
//! none of `?o`, the `OPTIONAL` is not evaluated. The mirrored form
//! `OPTIONAL { ?s <p> ?c }` needs at most one triple per object. An
//! `OPTIONAL` of one pattern all of whose variables `L` always binds
//! (`OPTIONAL { ?c <p> "x" }`, `OPTIONAL { ?a <p> ?b }`) matches once or not
//! at all whatever the statistics say, and so does one of the first two
//! forms whose predicate is not in the dictionary.
//!
//! The rule takes the `OPTIONAL`s off the end of the WHERE clause one at a
//! time until one does not qualify; what is left is counted from the store
//! when it is one triple pattern or a star (below), else streamed.
//! Conditions on the query are checked before any statistic is read, and what
//! a statistic costs before it is read: a few solutions of `L` are looked up
//! faster than a list is gathered from shards. An `OPTIONAL` with a `FILTER`
//! stays, and so does one that binds a variable that occurs anywhere else.
//!
//! When every count is `DISTINCT`, an `OPTIONAL` of one pattern whose own
//! variable is not counted changes none of them, however often it matches: it
//! only repeats solutions.
//!
//! # Counts of a subject star
//!
//! What is left when it is more than one pattern, all of them around one
//! subject variable: `?c <p> ?a . ?c <q> ?b OPTIONAL { ?c <r> ?x }`. For one
//! subject the patterns are independent, so its solutions are the product of
//! the lengths of its runs in the predicates' pair lists, and a count is a
//! sum of products — module `star_count`, which also chooses between reading
//! a list and looking its subjects up.
//!
//! # `GROUP BY` one variable of one triple pattern
//!
//! `SELECT ?o (COUNT(*) AS ?n) WHERE { ?s <p> ?o } GROUP BY ?o` — how often
//! each object, subject or predicate occurs — needs no solution either: the
//! groups are the runs of equal ids in an index, a group a few integers
//! ([`Group`]) instead of a row per solution.
//!
//! **When.** The WHERE clause is `?s <p> ?o` grouped by one of its two
//! variables, or `?s ?p ?o` grouped by `?p` (distinct variables, none mixed;
//! every predicate read has fewer than 2³¹ triples). Every aggregate is the
//! group's size `n` — `COUNT(*)`, `COUNT(?v)`, `COUNT(DISTINCT ?v)` over the
//! one other variable, as the pairs of a predicate are distinct — or 1,
//! `COUNT(DISTINCT ?g)` of the grouping variable. Every projection is the
//! grouping variable or a pure expression over aggregates, constants and
//! aliases before it; `HAVING` is pure over aggregates and constants; an
//! `ORDER BY` key is pure and either over aggregates, constants and aliases,
//! so a function of `n`, or over the grouping variable. (Pure:
//! `order_key_is_pure` in `aggregate`.) No trailing `VALUES`, no projected
//! graph function. Everything else — also a query that is an error, such as
//! one that projects a variable it does not group by, and a `HAVING` that
//! names an alias, which is unbound there — takes the general path.
//!
//! **Groups.** By `?o`: [`TripleSource::object_counts`], where the store has
//! an index by object; else one pass over the lent pair list
//! ([`TripleSource::with_so_by_p`]) with a counter per object, in a table
//! indexed by id while the dictionary's id ranges are at most
//! [`DENSE_IDS_PER_PAIR`] times as long as the list, in a hash map
//! otherwise. By `?s`: the runs of the lent list. By `?p`: the predicates'
//! counts, in a store with [`TRIPLES_PER_PREDICATE`] triples or more for each
//! predicate of the dictionary; a smaller one is scanned (general path).
//!
//! **Sizes.** The groups are summed up by size first ([`GroupCounts`]): there
//! are few different sizes, however many groups. What depends on `n` alone —
//! `HAVING`, the projected values, the `ORDER BY` keys that are functions of
//! it — is computed once per size, and the first keys, as far as they are such
//! functions, put the sizes in order: only the groups of the first sizes that
//! have `OFFSET + LIMIT` groups together can be shown, and only they are
//! looked at from there on. When the first key is `n` itself, the sizes are in
//! order as they are, and those after the ones shown are not computed either.
//! The largest groups the summary names, up to about sixteen thousand; for
//! others the counted groups are gone through again. (So they are when the
//! query counted them itself and most of them are left in one run: they stay
//! in the order an index gave them.) The summary of a predicate
//! is asked of the store ([`TripleSource::group_counts`]), which has it made
//! from the counted groups and may keep it until the predicate changes: the
//! next query over the same groups then counts nothing, unless it shows groups
//! that are not named.
//!
//! **Order.** The general path numbers the groups by their first solutions,
//! and the solutions of `?s <p> ?o` come as the pairs of `so_by_p`, ascending
//! by `(s, o)`. The first one of object `o` is `(its smallest subject, o)`,
//! so the pairs `(smallest subject, o)` order the objects' groups as those
//! numbers do; subjects' groups come ascending, and so do predicates' (a full
//! scan is ascending by predicate). `ORDER BY` sorts by the keys and then by
//! that position, only as far as `OFFSET + LIMIT` asks (`key_order`; without
//! `DISTINCT`, and with [`TopKOptions::bounded_heap`] on). Groups of sizes that
//! tie on the first keys are one run, which the keys after those put in order:
//! a key over the grouping variable is computed once per group whose earlier
//! keys tie, in id order and past the term caches. Groups with a bare
//! `?o` among their keys rarely tie on all of them, so a store that counts
//! objects without their subjects (RocksDB, from its counters) is not asked
//! for the smallest subjects then: they are read for the groups that do tie,
//! if there are any.
//!
//! # Aggregates over the groups
//!
//! `SELECT (AVG(?n) AS ?mean) { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s <p> ?o }
//! GROUP BY ?o }` — an aggregate query over a sub-`SELECT` of the kind above of
//! which it reads only columns that depend on the group's size — has as many
//! different solutions as there are sizes. It is computed from the summary: one
//! solution per size, with the number of its groups that `OFFSET` and `LIMIT`
//! of the sub-`SELECT` leave as its *weight*. `COUNT`, `SUM` and `AVG` count a
//! solution as often as its weight says, everything else is the general path's
//! aggregation: grouping, `HAVING`, aliases, order, cut.
//!
//! **When.** The WHERE clause is that sub-`SELECT` (without `DISTINCT`), or it
//! and pure `FILTER`s, in a store of 2048 triples or more (in a small named
//! graph the groups are few). The query has no trailing `VALUES`; what it names
//! of the sub-`SELECT` is not the grouping variable; its `GROUP BY` keys and
//! the arguments of its aggregates are pure. The aggregates are `COUNT`,
//! `SUM`, `AVG`, `MIN` and `MAX`; `SUM` and `AVG` without `DISTINCT`, the
//! others also with it, as repeated solutions do not change what they give
//! then. The arguments of `SUM` and `AVG` are integers by their form — counts,
//! integer constants, `+`, `-`, `*` and aliases of those —, as adding a double
//! `k` times is not multiplying it by `k`. Whether one of them leaves the
//! integers of 64 bits is seen only once the groups are counted: such a query
//! takes the general path then, which asks for the groups again (a store that
//! does not keep their sizes counts them twice).
//!
//! **Order.** Which solution comes first matters to a query with `GROUP BY`,
//! whose groups are numbered by their first solutions, and to one with
//! `HAVING`, which sees the first solution's value of a column outside an
//! aggregate, also when the solutions are one group. The solutions of
//! different sizes come in the order of the sub-`SELECT` when its first key is
//! the size itself. Otherwise sizes can tie, and then one size's solutions
//! stand between another's: such a sub-`SELECT` is taken only without `OFFSET`
//! and `LIMIT`, and if the order matters only when all its keys depend on the
//! size; the sizes that tie then come in the order of their first groups
//! ([`SizeClass::first`](crate::store::SizeClass::first)). A query that reads
//! no column at all (`COUNT(*)`) only asks how many groups there are, in
//! whatever order.

use super::aggregate::{plain, reads_only, variables_read, CountItem};
use super::key_order::{order_by_keys, order_runs_by_keys, order_ties, RowKeys};
use super::*;
use crate::store::group_counts::{worth_keeping, BySize, Group, GroupCounts};
use crate::store::{DistinctStat, GroupSide, ObjectCounts, ObjectRun, EXACT_COUNT_LIMIT};

/// The most keys a store may have to look at for a distinct-value statistic
/// to be used ([`TripleSource::distinct_stat_probes`]): nothing polls the
/// cancel flag between them.
pub(super) const STAT_PROBE_LIMIT: u64 = 4096;

/// Objects are counted in a table indexed by id when the dictionary has at
/// most this many ids per pair counted (four bytes each).
const DENSE_IDS_PER_PAIR: u64 = 8;

/// `GROUP BY ?p` asks the store for the count of every predicate of the
/// dictionary when it has at least this many triples for each: a named graph
/// shares its dictionary with every other graph, and a small one is read
/// faster than it is asked.
const TRIPLES_PER_PREDICATE: u64 = 4;

/// The smallest subjects of tied groups are looked up one by one when there
/// are at least this many pairs per such group; else the index is read again.
const PAIRS_PER_LOOKUP: u64 = 64;

/// How many items a loop here handles between two polls of the cancel flag.
const POLL: usize = 1024;

/// What the groups are, for the predicate given if it is a constant.
#[derive(Clone, Copy)]
enum GroupedBy {
    Subject(u32),
    Object(u32),
    Predicate,
    /// There is none: the predicate is not in the dictionary.
    Nothing,
}

/// An `ORDER BY` key of a [`GroupQuery`].
enum GroupKey {
    /// A function of the group's size.
    Size(Expr),
    /// The grouping variable itself.
    Term,
    /// A function of the grouping variable.
    OfTerm(Expr),
}

/// A `SELECT … GROUP BY` whose groups can be read from an index.
struct GroupQuery {
    grouped_by: GroupedBy,
    /// The grouping variable's column.
    col: usize,
    /// The group rows' columns: the WHERE clause's, one per aggregate, one
    /// per alias.
    glayout: VarLayout,
    /// Per aggregate its column, and whether it is the group's size (else 1).
    aggs: Vec<(usize, bool)>,
    /// Aggregates replaced by their columns, here and below.
    having: Vec<Expr>,
    /// The SELECT expressions with their columns, in order.
    aliases: Vec<(usize, Expr)>,
    /// Per projection, its column (`col` for the grouping variable).
    items: Vec<usize>,
    keys: Vec<GroupKey>,
    descending: Vec<bool>,
}

impl GroupQuery {
    /// How many of the first `ORDER BY` keys depend on the group's size only.
    fn size_keys(&self) -> usize {
        let of_size = |k: &&GroupKey| matches!(k, GroupKey::Size(_));
        self.keys.iter().take_while(of_size).count()
    }

    /// Whether the first `ORDER BY` key is the group's size itself, so that
    /// groups of different sizes never tie.
    fn is_by_size(&self) -> bool {
        matches!(self.keys.first(), Some(GroupKey::Size(e)) if self.is_size(e))
    }

    /// Whether `e`, over the columns of the group rows, is an integer whenever
    /// it has a value — of any length: it may overflow.
    fn is_integer(&self, e: &Expr) -> bool {
        match e {
            Expr::Var(v) => self.glayout.index.get(v).is_some_and(|&col| {
                let alias = self.aliases.iter().find(|(at, _)| *at == col);
                self.aggs.iter().any(|&(at, _)| at == col)
                    || alias.is_some_and(|(_, e)| self.is_integer(e))
            }),
            Expr::Const(t) => matches!(Value::from_term(t), Value::Int(_)),
            Expr::Unary(_, a) => self.is_integer(a),
            Expr::Arith(ArithOp::Add | ArithOp::Sub | ArithOp::Mul, a, b) => {
                self.is_integer(a) && self.is_integer(b)
            }
            _ => false,
        }
    }

    /// Whether `e`, over the group rows, is the group's size: an aggregate, or
    /// an alias of one.
    fn is_size(&self, e: &Expr) -> bool {
        let Expr::Var(v) = e else {
            return false;
        };
        let Some(&col) = self.glayout.index.get(v) else {
            return false;
        };
        let alias = self.aliases.iter().find(|(at, _)| *at == col);
        // (An expression names aliases before it only.)
        self.aggs.contains(&(col, true)) || alias.is_some_and(|(_, e)| self.is_size(e))
    }
}

/// An aggregate query over the rows of a [`GroupQuery`] that reads nothing of
/// them but what depends on the groups' sizes (see the module docs).
struct SizeAggregate<'q> {
    /// Without `ORDER BY` keys when the order of its rows does not matter.
    groups: GroupQuery,
    /// Which of its rows there are: from its `OFFSET`, up to its `LIMIT`.
    shown: std::ops::Range<usize>,
    /// Whether it matters which row comes first.
    ordered: bool,
    /// The columns that are read, in the query's solutions and in the rows.
    columns: Vec<(usize, usize)>,
    /// The `FILTER`s over the rows.
    filters: &'q [Expr],
    /// The arguments of `SUM` and `AVG`.
    sums: Vec<Expr>,
}

/// The sizes whose groups a [`GroupQuery`] may show (see
/// `Evaluator::chosen_sizes`).
#[derive(Default)]
struct ChosenSizes {
    /// Their positions among [`GroupCounts::classes`], in the order of the
    /// query's first keys, the ones that depend on the size.
    classes: Vec<usize>,
    /// The group row of each: all of it but the grouping variable.
    rows: Vec<Binding>,
    /// The runs of sizes that tie on those keys, one after the other; also of
    /// one size.
    runs: Vec<std::ops::Range<usize>>,
}

/// A counter per object id.
struct ObjectTable {
    entities: Vec<u32>,
    literals: Vec<u32>,
    /// Ids beyond the tables, and all of them when there are none.
    rest: HashMap<u32, u32, FxBuildHasher>,
}

impl ObjectTable {
    #[inline]
    fn count(&mut self, id: u32) -> &mut u32 {
        let slot = if id < LITERAL_FIRST_ID {
            self.entities.get_mut(id as usize)
        } else {
            self.literals.get_mut((id - LITERAL_FIRST_ID) as usize)
        };
        match slot {
            Some(n) => n,
            None => self.rest.entry(id).or_insert(0),
        }
    }
}

/// How a count is read from the store.
#[derive(Clone, Copy)]
enum StoredCount {
    /// 0: the pattern does not bind the variable.
    Zero,
    /// The number of triples the pattern matches.
    Triples,
    /// A distinct-value statistic.
    Distinct(DistinctStat),
}

/// An end of an `OPTIONAL`'s triple pattern, for one solution of its left
/// side.
enum End<'t> {
    Constant,
    /// A variable the left side always binds.
    Given,
    /// Any other variable.
    Free(&'t str),
}

impl<'t> End<'t> {
    /// `None` for a mixed variable.
    fn of(t: &'t PatternTerm, left: &GraphPattern, layout: &VarLayout) -> Option<End<'t>> {
        let Some(v) = t.as_var() else {
            return Some(End::Constant);
        };
        if layout.pred_alias.contains_key(layout.index.get(v)?) {
            return None;
        }
        Some(if always_binds(left, v) {
            End::Given
        } else {
            End::Free(v)
        })
    }
}

/// Whether every solution of `gp` binds `v`. Conservative: `false` for what
/// it does not look into (a sub-`SELECT`, a `SERVICE`).
fn always_binds(gp: &GraphPattern, v: &str) -> bool {
    let is = |t: &PatternTerm| t.as_var() == Some(v);
    match gp {
        GraphPattern::Empty | GraphPattern::SubSelect(_) | GraphPattern::Service { .. } => false,
        GraphPattern::Bgp(tps) => tps
            .iter()
            .any(|tp| is(&tp.subject) || is(&tp.predicate) || is(&tp.object)),
        GraphPattern::Path(p) => is(&p.subject) || is(&p.object),
        GraphPattern::Join(a, b) => always_binds(a, v) || always_binds(b, v),
        GraphPattern::Union(a, b) => always_binds(a, v) && always_binds(b, v),
        // An OPTIONAL's or a MINUS's right side binds nothing for sure, and a
        // BIND whose expression fails leaves its variable unbound.
        GraphPattern::LeftJoin(a, _, _)
        | GraphPattern::Minus(a, _)
        | GraphPattern::Filter(_, a)
        | GraphPattern::Extend(a, _, _)
        | GraphPattern::Graph(_, a) => always_binds(a, v),
        GraphPattern::Values(vars, rows) => vars
            .iter()
            .position(|x| x == v)
            .is_some_and(|i| rows.iter().all(|r| matches!(r.get(i), Some(Some(_))))),
    }
}

/// Whether one of `items` counts the variable in column `col`.
fn counts_column(items: &[CountItem], col: usize) -> bool {
    items
        .iter()
        .any(|item| matches!(item, CountItem::Var { col: Some(c), .. } if *c == col))
}

/// Whether one of `items` counts solutions, not different terms: whether it
/// matters how often a solution is repeated.
fn counts_solutions(items: &[CountItem]) -> bool {
    items.iter().any(|item| {
        !matches!(
            item,
            CountItem::Var { col: None, .. } | CountItem::Var { distinct: true, .. }
        )
    })
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// `gp` compiled when it is one triple pattern with exactly one solution
    /// per triple it matches: its variables are distinct and none is mixed.
    /// `None` otherwise; `Some(None)` when a constant is not in the
    /// dictionary (no triple matches).
    fn lone_pattern(&self, gp: &GraphPattern, layout: &VarLayout) -> Option<Option<PatPlan>> {
        let GraphPattern::Bgp(tps) = gp else {
            return None;
        };
        let [tp] = tps.as_slice() else {
            return None;
        };
        let mut seen = Vec::with_capacity(3);
        for v in [&tp.subject, &tp.predicate, &tp.object]
            .into_iter()
            .filter_map(PatternTerm::as_var)
        {
            let col = *layout.index.get(v)?;
            if seen.contains(&col) || layout.pred_alias.contains_key(&col) {
                return None;
            }
            seen.push(col);
        }
        Some(self.compile_pattern(tp, layout))
    }

    /// Whether the store answers the distinct-value statistics `stats` from
    /// few enough keys ([`STAT_PROBE_LIMIT`]).
    pub(super) fn stats_are_cheap(&self, stats: &[DistinctStat]) -> bool {
        let probes = stats
            .iter()
            .map(|&s| self.store.distinct_stat_probes(s))
            .fold(0, u64::saturating_add);
        probes <= STAT_PROBE_LIMIT
    }

    pub(super) fn distinct_stat(&self, stat: DistinctStat) -> u64 {
        (match stat {
            DistinctStat::Subjects => self.store.distinct_subjects(),
            DistinctStat::Objects => self.store.distinct_objects(),
            DistinctStat::Predicates => self.store.num_predicates(),
            DistinctStat::SubjectsOf(p) => self.store.pred_distinct_subj(p),
            DistinctStat::ObjectsOf(p) => self.store.pred_distinct_obj(p),
        }) as u64
    }

    /// Every count of `items` over the solutions of `pattern`, from the
    /// store (see the module docs); `None` when one of them has to be
    /// counted from the solutions.
    pub(super) fn store_counts(
        &self,
        items: &[CountItem],
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Option<Vec<u64>> {
        let Some(plan) = self.lone_pattern(pattern, layout)? else {
            self.bump(|s| s.index_counts += 1);
            return Some(vec![0; items.len()]);
        };
        // The variables with the statistic their distinct values have.
        type Column = (usize, StoredCount);
        let columns: Vec<Column> = match (plan.s, plan.p, plan.o) {
            (Slot::Var(s), Slot::Var(p), Slot::Var(o)) => vec![
                (s, StoredCount::Distinct(DistinctStat::Subjects)),
                (p, StoredCount::Distinct(DistinctStat::Predicates)),
                (o, StoredCount::Distinct(DistinctStat::Objects)),
            ],
            (Slot::Var(s), Slot::Const(p), Slot::Var(o)) => vec![
                (s, StoredCount::Distinct(DistinctStat::SubjectsOf(p))),
                (o, StoredCount::Distinct(DistinctStat::ObjectsOf(p))),
            ],
            (Slot::Const(_), Slot::Const(_), Slot::Var(v))
            | (Slot::Var(v), Slot::Const(_), Slot::Const(_)) => vec![(v, StoredCount::Triples)],
            _ => return None,
        };
        let counts: Vec<StoredCount> = items
            .iter()
            .map(|item| match *item {
                CountItem::Star => Some(StoredCount::Triples),
                CountItem::Var { col: None, .. } => Some(StoredCount::Zero),
                CountItem::Var {
                    col: Some(col),
                    distinct,
                } => {
                    let &(_, stat) = columns.iter().find(|&&(c, _)| c == col)?;
                    Some(if distinct { stat } else { StoredCount::Triples })
                }
            })
            .collect::<Option<_>>()?;
        let mut stats: Vec<DistinctStat> = Vec::new();
        for c in &counts {
            if let StoredCount::Distinct(stat) = *c {
                if !stats.contains(&stat) {
                    stats.push(stat);
                }
            }
        }
        if !self.stats_are_cheap(&stats) {
            return None;
        }
        // The number of triples; `None` for a predicate whose statistics may
        // not be exact.
        let triples = match (plan.s, plan.p, plan.o) {
            (Slot::Const(s), Slot::Const(p), _) => self.store.count_o_by_sp(s, p),
            (_, Slot::Const(p), Slot::Const(o)) => self.store.count_s_by_po(p, o),
            (_, Slot::Const(p), _) => {
                let n = self.store.count_so_by_p(p);
                if n >= EXACT_COUNT_LIMIT {
                    return None;
                }
                n
            }
            _ => self.store.triple_count(),
        };
        self.bump(|s| s.index_counts += 1);
        Some(
            counts
                .into_iter()
                .map(|c| match c {
                    StoredCount::Zero => 0,
                    StoredCount::Triples => triples,
                    StoredCount::Distinct(stat) => self.distinct_stat(stat),
                })
                .collect(),
        )
    }

    /// `pattern` without the `OPTIONAL`s at its end that change neither how
    /// many solutions there are nor what `items` count (see the module docs).
    pub(super) fn without_idle_optionals<'p>(
        &self,
        items: &[CountItem],
        mut pattern: &'p GraphPattern,
        layout: &VarLayout,
    ) -> &'p GraphPattern {
        while let GraphPattern::LeftJoin(left, right, filters) = pattern {
            if !filters.is_empty() || !self.optional_changes_no_count(items, left, right, layout) {
                break;
            }
            self.bump(|s| s.skipped_optionals += 1);
            pattern = left;
        }
        pattern
    }

    /// Whether `left OPTIONAL { right }` has one solution per solution of
    /// `left` and binds nothing `items` count that `left` does not.
    fn optional_changes_no_count(
        &self,
        items: &[CountItem],
        left: &GraphPattern,
        right: &GraphPattern,
        layout: &VarLayout,
    ) -> bool {
        let GraphPattern::Bgp(tps) = right else {
            return false;
        };
        let [tp] = tps.as_slice() else {
            return false;
        };
        if tp.predicate.as_var().is_some() {
            return false;
        }
        let end = |t| End::of(t, left, layout);
        let (Some(s), Some(o)) = (end(&tp.subject), end(&tp.object)) else {
            return false;
        };
        let (free, subject_given) = match (s, o) {
            // At most the one triple `left`'s solution spells out.
            (End::Constant | End::Given, End::Constant | End::Given) => return true,
            (End::Given, End::Free(v)) => (v, true),
            (End::Free(v), End::Given) => (v, false),
            _ => return false,
        };
        // The new variable is the OPTIONAL's alone. (The rest of such a query
        // names no variable, and the OPTIONALs after this one, taken off
        // already, did not name it: they would not have qualified.)
        let mut left_vars = Vec::new();
        left.collect_vars(&mut left_vars);
        if left_vars.iter().any(|v| v == free)
            || layout
                .index
                .get(free)
                .is_none_or(|&col| counts_column(items, col))
        {
            return false;
        }
        // It may only repeat solutions of `left`, which only a count of them
        // sees.
        if !counts_solutions(items) {
            return true;
        }
        match self.pred_id_of(&tp.predicate) {
            Some(p) => self.matches_at_most_once(p, subject_given),
            None => true,
        }
    }

    /// Whether `?s <p> ?o` has at most one solution for a given subject
    /// (`subject_given`) or object, by the statistics.
    fn matches_at_most_once(&self, p: PredId, subject_given: bool) -> bool {
        let stat = if subject_given {
            DistinctStat::SubjectsOf(p)
        } else {
            DistinctStat::ObjectsOf(p)
        };
        if !self.stats_are_cheap(&[stat]) {
            return false;
        }
        let n = self.store.count_so_by_p(p);
        n < EXACT_COUNT_LIMIT && self.distinct_stat(stat) == n
    }

    // ---- GROUP BY over one pattern ---------------------------------------

    /// The rows of a `SELECT … GROUP BY` over one triple pattern, projected
    /// and ordered (`DISTINCT`, `OFFSET` and `LIMIT` are still to be
    /// applied), from the indexes; `None` when `q` is not such a query (see
    /// the module docs) or early termination is off.
    pub(super) fn index_group_rows(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Result<Option<Vec<Binding>>> {
        if !self.topk.early_termination || plain() || q.group_by.len() != 1 {
            return Ok(None);
        }
        let Some(plan) = self.lone_pattern(pattern, layout) else {
            return Ok(None);
        };
        let Some(gq) = self.group_query(q, pattern, plan, layout) else {
            return Ok(None);
        };
        let limit = match q.limit {
            Some(limit) if !q.distinct => q.offset.unwrap_or(0).saturating_add(limit),
            _ => usize::MAX,
        };
        let cut = if self.topk.bounded_heap {
            limit
        } else {
            usize::MAX
        };
        let chosen = self.chosen_groups(&gq, cut);
        self.check_cancel()?;
        let Some((mut groups, sizes)) = chosen else {
            return Ok(None);
        };
        groups.truncate(limit);
        let mut rows = Vec::with_capacity(groups.len());
        for chunk in groups.chunks(POLL) {
            if self.cancelled() {
                break;
            }
            rows.extend(chunk.iter().map(|g| -> Binding {
                let size = &sizes[g.n as usize];
                gq.items
                    .iter()
                    .map(|&col| {
                        if col == gq.col {
                            Some(g.key)
                        } else {
                            size[col]
                        }
                    })
                    .collect()
            }));
        }
        self.check_cancel()?;
        Ok(Some(rows))
    }

    /// `q`, whose WHERE clause is the one triple pattern `pattern` (compiled:
    /// `plan`), when its groups and all it shows of them can be read from an
    /// index. Looks at the query only.
    fn group_query(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        plan: Option<PatPlan>,
        layout: &VarLayout,
    ) -> Option<GroupQuery> {
        let ([Expr::Var(var)], Projection::Items(items), None) =
            (q.group_by.as_slice(), &q.projection, &q.values)
        else {
            return None;
        };
        let GraphPattern::Bgp(tps) = pattern else {
            return None;
        };
        let tp = tps.first()?;
        let subject = tp.subject.as_var()?;
        let object = tp.object.as_var()?;
        let one_predicate = tp.predicate.as_var().is_none();
        let grouped_by = match plan.map(|plan| plan.p) {
            Some(Slot::Var(_)) if tp.predicate.as_var() == Some(var) => GroupedBy::Predicate,
            Some(Slot::Const(p)) if var == object => GroupedBy::Object(p),
            Some(Slot::Const(p)) if var == subject => GroupedBy::Subject(p),
            None if var == object || var == subject => GroupedBy::Nothing,
            _ => return None,
        };
        let binds = |v: &str| layout.index.contains_key(v);

        // The aggregates, each the group's size or 1.
        let mut lifted: Vec<Expr> = Vec::new();
        let exprs: Vec<Option<Expr>> = items
            .iter()
            .map(|it| match it {
                SelectItem::Var(_) => None,
                SelectItem::Expr(e, _) => Some(lift_aggregates(e, &mut lifted)),
            })
            .collect();
        let having: Vec<Expr> = q
            .having
            .iter()
            .map(|h| lift_aggregates(h, &mut lifted))
            .collect();
        let order_by: Vec<Expr> = q
            .order_by
            .iter()
            .map(|o| lift_aggregates(&o.expr, &mut lifted))
            .collect();
        let mut glayout = group_layout(layout, lifted.len());
        let mut aggs = Vec::with_capacity(lifted.len());
        for (i, a) in lifted.iter().enumerate() {
            let Expr::Aggregate {
                func: AggFunc::Count,
                distinct,
                arg,
                ..
            } = a
            else {
                return None;
            };
            let is_size = match (arg.as_deref(), *distinct) {
                (None, false) => true,
                (Some(Expr::Var(v)), _) if !binds(v) => return None,
                (Some(Expr::Var(_)), false) => true,
                (Some(Expr::Var(v)), true) if v == var => false,
                // The pairs of one predicate differ, so a group's values of
                // the other variable do.
                (Some(Expr::Var(_)), true) if one_predicate => true,
                _ => return None,
            };
            aggs.push((layout.len() + i, is_size));
        }

        // Whether `e` is pure and names nothing but aggregates and `names`.
        let only = |e: &Expr, names: &[&str]| {
            let mut known = true;
            each_expr_var(e, &mut |v| {
                known &= names.contains(&v) || (0..lifted.len()).any(|i| v == agg_var(i));
            });
            known && self.order_key_is_pure(e)
        };
        if !having.iter().all(|h| only(h, &[])) {
            return None;
        }
        let mut names: Vec<&str> = Vec::new();
        let mut aliases = Vec::new();
        let mut columns = Vec::with_capacity(items.len());
        let col = *layout.index.get(var)?;
        for (it, e) in items.iter().zip(exprs) {
            match (it, e) {
                (SelectItem::Var(v), _) if v == var => columns.push(col),
                (SelectItem::Expr(_, alias), Some(e)) => {
                    if binds(alias) || names.contains(&alias.as_str()) || !only(&e, &names) {
                        return None;
                    }
                    let at = glayout.names.len();
                    glayout.index.insert(alias.clone(), at);
                    glayout.names.push(alias.clone());
                    glayout.is_pred.push(false);
                    names.push(alias);
                    aliases.push((at, e));
                    columns.push(at);
                }
                _ => return None,
            }
        }
        let keys = order_by
            .into_iter()
            .map(|e| {
                if matches!(&e, Expr::Var(v) if v == var) {
                    return Some(GroupKey::Term);
                }
                if only(&e, &names) {
                    return Some(GroupKey::Size(e));
                }
                let mut of_term = self.order_key_is_pure(&e);
                each_expr_var(&e, &mut |v| of_term &= v == var);
                of_term.then_some(GroupKey::OfTerm(e))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(GroupQuery {
            grouped_by,
            col,
            glayout,
            aggs,
            having,
            aliases,
            items: columns,
            keys,
            descending: q.order_by.iter().map(|o| o.descending).collect(),
        })
    }

    // ---- aggregates over the sizes of groups ------------------------------

    /// The rows of the aggregate query `q` when its WHERE clause `pattern` is
    /// a sub-`SELECT` of group counts of which it reads only what depends on
    /// the groups' sizes (see the module docs): ordered, with `DISTINCT`,
    /// `OFFSET` and `LIMIT` still to be applied. `None` when it is not, or
    /// early termination is off.
    pub(super) fn size_aggregate_rows(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Result<Option<Vec<Binding>>> {
        if !self.topk.early_termination || plain() {
            return Ok(None);
        }
        let (filters, inner) = match pattern {
            GraphPattern::Filter(filters, inner) => (filters.as_slice(), &**inner),
            inner => (&[][..], inner),
        };
        let GraphPattern::SubSelect(sub) = inner else {
            return Ok(None);
        };
        // A small store, as a named graph may be, has few groups: a solution
        // for each costs less than a look at the queries.
        if self.store.triple_count() < worth_keeping() {
            return Ok(None);
        }
        let Some(of) = self.size_aggregate(q, filters, sub, layout) else {
            return Ok(None);
        };
        let weighed = self.weighed_solutions(&of, layout);
        self.check_cancel()?;
        let Some((solutions, weights)) = weighed else {
            return Ok(None);
        };
        self.bump(|s| s.size_aggregates += 1);
        let rows = self.eval_aggregation(&solutions, Some(&weights), layout, &HashSet::new(), q)?;
        self.check_cancel()?;
        Ok(Some(rows))
    }

    /// `q` over the rows of `sub`, as far as `filters` let them pass, if its
    /// answer is a matter of the sizes of the groups of `sub`. Looks at the
    /// queries only.
    fn size_aggregate<'q>(
        &self,
        q: &SelectQuery,
        filters: &'q [Expr],
        sub: &SelectQuery,
        layout: &VarLayout,
    ) -> Option<SizeAggregate<'q>> {
        if sub.distinct || q.values.is_some() {
            return None;
        }
        let mut read = variables_read(q)?;
        for f in filters {
            if !reads_only(f, &mut read) || !self.order_key_is_pure(f) {
                return None;
            }
        }
        let Projection::Items(items) = &q.projection else {
            return None;
        };
        let mut lifted = Vec::new();
        let selected = items.iter().filter_map(|it| match it {
            SelectItem::Var(_) => None,
            SelectItem::Expr(e, _) => Some(e),
        });
        let sorted = q.order_by.iter().map(|o| &o.expr);
        for e in selected.chain(&q.having).chain(sorted) {
            lift_aggregates(e, &mut lifted);
        }
        let mut sums = Vec::new();
        for aggregate in lifted {
            let Expr::Aggregate {
                func,
                distinct,
                arg,
                ..
            } = aggregate
            else {
                return None;
            };
            if arg.as_ref().is_some_and(|e| !self.order_key_is_pure(e)) {
                return None;
            }
            match func {
                AggFunc::Count | AggFunc::Min | AggFunc::Max => {}
                AggFunc::Sum | AggFunc::Avg if !distinct => sums.push(*arg?),
                AggFunc::Sum | AggFunc::Avg | AggFunc::Sample | AggFunc::GroupConcat => {
                    return None
                }
            }
        }
        if !q.group_by.iter().all(|e| self.order_key_is_pure(e)) {
            return None;
        }

        let inner = VarLayout::build(&sub.pattern);
        let plan = self.lone_pattern(&sub.pattern, &inner)?;
        let mut groups = self.group_query(sub, &sub.pattern, plan, &inner)?;
        let mut columns = Vec::new();
        for (name, &col) in sub.result_vars().iter().zip(&groups.items) {
            if read.contains(name.as_str()) {
                if col == groups.col {
                    return None;
                }
                columns.push((*layout.index.get(name)?, col));
            }
        }
        // (The query names the rows' columns as they name themselves.)
        if !sums.iter().all(|e| groups.is_integer(e)) {
            return None;
        }
        // Rows of which nothing is read are all the same: it matters neither
        // which of them are cut off nor how they are ordered.
        let read = !columns.is_empty();
        let ordered = read && (!q.group_by.is_empty() || !q.having.is_empty());
        let offset = sub.offset.unwrap_or(0);
        let cut = read && (offset > 0 || sub.limit.is_some());
        if !cut && !ordered {
            groups.keys.clear();
            groups.descending.clear();
        }
        let sizes_tell = groups.is_by_size() || !cut && groups.size_keys() == groups.keys.len();
        if !sizes_tell {
            return None;
        }
        let end = sub.limit.map_or(usize::MAX, |n| offset.saturating_add(n));
        Some(SizeAggregate {
            groups,
            shown: offset..end,
            ordered,
            columns,
            filters,
            sums,
        })
    }

    /// The solutions of a [`SizeAggregate`], over `layout`: one per size of
    /// the groups that are shown and pass the filters, and how many of them it
    /// stands for. `None` when cancelled, as
    /// [`index_groups`](Self::index_groups), or when the value of a sum's
    /// argument is not an integer of 64 bits.
    fn weighed_solutions(
        &self,
        of: &SizeAggregate<'_>,
        layout: &VarLayout,
    ) -> Option<(Vec<Binding>, Vec<u64>)> {
        let gq = &of.groups;
        let firsts = of.ordered && !gq.is_by_size();
        let (counts, _) = self.group_sizes(gq, firsts)?;
        if firsts && !counts.firsts() {
            return None;
        }
        let chosen = self.chosen_sizes(gq, &counts, of.shown.end)?;
        let class = |row: usize| counts.classes()[chosen.classes[row]];
        let mut solutions = Vec::with_capacity(chosen.rows.len());
        let mut weights = Vec::with_capacity(chosen.rows.len());
        let mut before = 0usize;
        let mut seen = 0usize;
        for run in &chosen.runs {
            let mut run: Vec<usize> = run.clone().collect();
            if of.ordered {
                run.sort_unstable_by_key(|&row| class(row).first);
            }
            for row in run {
                if seen.is_multiple_of(POLL) && self.cancelled() {
                    return None;
                }
                seen += 1;
                // Which groups of a size are cut off makes no difference.
                let start = before;
                before += class(row).groups as usize;
                let shown = start.max(of.shown.start)..before.min(of.shown.end);
                if shown.is_empty() {
                    continue;
                }
                let mut b = Binding::unbound(layout.len());
                for &(to, from) in &of.columns {
                    b[to] = chosen.rows[row][from];
                }
                let passes = |f: &Expr| self.eval_ebv(f, &b, layout) == Some(true);
                if !of.filters.iter().all(passes) {
                    continue;
                }
                for e in &of.sums {
                    let value = self.eval_value(e, &b, layout);
                    if value.is_some_and(|v| v.is_numeric() && !matches!(v, Value::Int(_))) {
                        return None;
                    }
                }
                solutions.push(b);
                weights.push(shown.len() as u64);
            }
        }
        Some((solutions, weights))
    }

    /// `COUNT`, `SUM` or `AVG` of `arg` over `sols`, each as many times as
    /// `weights` says: what `eval_aggregate` gives for them repeated, as long
    /// as the numbers among the values are `Value::Int`s. (No value when
    /// cancelled.)
    pub(super) fn weighed_aggregate(
        &self,
        func: AggFunc,
        arg: Option<&Expr>,
        sols: &[&Binding],
        weights: &[u64],
        layout: &VarLayout,
    ) -> Option<u32> {
        // How many solutions have a value, and how many of those a number.
        let (mut count, mut numbers) = (0u64, 0u64);
        // (2¹⁶ sizes of less than 2³¹ groups, times an integer of 64 bits.)
        let mut sum = 0i128;
        for (i, (b, &weight)) in sols.iter().zip(weights).enumerate() {
            if i.is_multiple_of(POLL) && self.cancelled() {
                return None;
            }
            let value = match arg {
                None => Some(None),
                Some(e) => self.eval_value(e, b, layout).map(Some),
            };
            let Some(value) = value else {
                continue;
            };
            count += weight;
            if let Some(Value::Int(n)) = value {
                numbers += weight;
                sum += i128::from(n) * i128::from(weight);
            }
        }
        // (Adding brings a sum of 64 bits back to one.)
        let sum = Value::BigInt(sum).arith(ArithOp::Add, &Value::Int(0))?;
        let value = match func {
            AggFunc::Count => return Some(self.int_id(count as i64)),
            AggFunc::Avg if numbers == 0 => Value::Int(0),
            AggFunc::Avg => {
                let by = Value::Int(numbers as i64);
                sum.arith_with(ArithOp::Div, &by, self.integer_division)?
            }
            AggFunc::Sum => sum,
            AggFunc::Min | AggFunc::Max | AggFunc::Sample | AggFunc::GroupConcat => return None,
        };
        Some(self.value_to_id(&value))
    }

    /// The groups of `gq`, in any order, and whether they know the smallest
    /// subjects they are ordered by, which a store may leave out unless they
    /// are asked for (`firsts`); `None` when a predicate has too many
    /// triples to be counted here, or the dictionary too many predicates
    /// ([`TRIPLES_PER_PREDICATE`]). A cancelled read gives some of them.
    fn index_groups(&self, gq: &GroupQuery, firsts: bool) -> Option<(Vec<Group>, bool)> {
        let counted = self.count_groups(gq, firsts)?;
        self.bump(|s| s.counted_groups += counted.0.len() as u64);
        Some(counted)
    }

    /// See [`index_groups`](Self::index_groups).
    fn count_groups(&self, gq: &GroupQuery, firsts: bool) -> Option<(Vec<Group>, bool)> {
        match gq.grouped_by {
            GroupedBy::Nothing => Some((Vec::new(), true)),
            GroupedBy::Predicate => {
                let predicates = self.dict.id_limit(Space::Predicate);
                let counts = u64::from(predicates).saturating_mul(TRIPLES_PER_PREDICATE);
                if counts > self.store.triple_count() {
                    return None;
                }
                let mut groups = Vec::new();
                for p in 0..predicates {
                    if (p as usize).is_multiple_of(POLL) && self.cancelled() {
                        break;
                    }
                    let n = self.store.count_so_by_p(p);
                    if n >= EXACT_COUNT_LIMIT {
                        return None;
                    }
                    if n > 0 {
                        groups.push(Group {
                            first: 0,
                            key: p,
                            n: n as u32,
                        });
                    }
                }
                Some((groups, true))
            }
            GroupedBy::Subject(p) => {
                if self.store.count_so_by_p(p) >= EXACT_COUNT_LIMIT {
                    return None;
                }
                let mut groups: Vec<Group> = Vec::new();
                self.store.with_so_by_p(p, &mut |pairs| {
                    for chunk in pairs.chunks(POLL) {
                        if self.cancelled() {
                            return;
                        }
                        for &(s, _) in chunk {
                            match groups.last_mut() {
                                Some(g) if g.key == s => g.n += 1,
                                _ => groups.push(Group {
                                    first: 0,
                                    key: s,
                                    n: 1,
                                }),
                            }
                        }
                    }
                });
                Some((groups, true))
            }
            GroupedBy::Object(p) => {
                let pairs = self.store.count_so_by_p(p);
                if pairs >= EXACT_COUNT_LIMIT {
                    return None;
                }
                let Some(ObjectCounts { runs, first_subs }) = self.store.object_counts(p, firsts)
                else {
                    return Some((self.count_objects(p, pairs), true));
                };
                let group = |r: ObjectRun| Group {
                    first: r.first_sub,
                    key: r.obj,
                    n: r.count,
                };
                Some((runs.into_iter().map(group).collect(), first_subs))
            }
        }
    }

    /// The objects of `p` (which has `pairs` triples) counted from its pair
    /// list, in the order they first appear in.
    fn count_objects(&self, p: u32, pairs: u64) -> Vec<Group> {
        let entities = self.dict.id_limit(Space::Entity);
        let literals = self.dict.id_limit(Space::Literal) - LITERAL_FIRST_ID;
        let dense =
            u64::from(entities) + u64::from(literals) <= pairs.saturating_mul(DENSE_IDS_PER_PAIR);
        let table = |ids: u32| vec![0u32; if dense { ids as usize } else { 0 }];
        let mut table = ObjectTable {
            entities: table(entities),
            literals: table(literals),
            rest: HashMap::default(),
        };
        let mut groups: Vec<Group> = Vec::new();
        self.store.with_so_by_p(p, &mut |pairs| {
            for chunk in pairs.chunks(POLL) {
                if self.cancelled() {
                    return;
                }
                for &(s, o) in chunk {
                    let n = table.count(o);
                    if *n == 0 {
                        groups.push(Group {
                            first: s,
                            key: o,
                            n: 0,
                        });
                    }
                    *n += 1;
                }
            }
        });
        for chunk in groups.chunks_mut(POLL) {
            if self.cancelled() {
                break;
            }
            for g in chunk {
                g.n = *table.count(g.key);
            }
        }
        groups
    }

    /// The group row of a group of `n` solutions, but for the grouping
    /// variable: as `eval_aggregation` computes it. `None` when `HAVING`
    /// drops it.
    fn size_row(&self, gq: &GroupQuery, n: u32) -> Option<Binding> {
        self.bump(|s| s.group_sizes += 1);
        let mut row = Binding::unbound(gq.glayout.len());
        for &(col, is_size) in &gq.aggs {
            row[col] = Some(self.int_id(if is_size { i64::from(n) } else { 1 }));
        }
        if !gq
            .having
            .iter()
            .all(|h| self.eval_ebv(h, &row, &gq.glayout) == Some(true))
        {
            return None;
        }
        for (col, e) in &gq.aliases {
            row[*col] = self.eval_id(e, &row, &gq.glayout);
        }
        Some(row)
    }

    /// The groups of `gq` that can be among its first `cut` rows, the first
    /// `cut` of them in order, and the group rows of their sizes, to which
    /// each group's `n` refers. `None` when cancelled, or as
    /// [`index_groups`](Self::index_groups).
    fn chosen_groups(&self, gq: &GroupQuery, cut: usize) -> Option<(Vec<Group>, Vec<Binding>)> {
        // Groups with the bare variable among their keys rarely tie.
        let firsts = !gq.keys.iter().any(|k| matches!(k, GroupKey::Term));
        let (counts, counted) = self.group_sizes(gq, firsts)?;
        let chosen = self.chosen_sizes(gq, &counts, cut)?;
        // The runs of groups that tie on the keys that depend on the size.
        let mut runs = Vec::with_capacity(chosen.runs.len());
        let mut len = 0;
        for run in &chosen.runs {
            let start = len;
            for &class in &chosen.classes[run.clone()] {
                len += counts.classes()[class].groups as usize;
            }
            runs.push(start..len);
        }
        // Most groups of one run, if they were counted just now, are better
        // left where they are: an index gave them in an order that is close to
        // the one they get, while the summary names them size by size.
        let in_place = runs.len() == 1
            && counted
                .as_ref()
                .is_some_and(|all| all.len().div_ceil(2) <= len);
        let named = match in_place {
            true => None,
            false => self.named_groups(&counts, &chosen, len),
        };
        let (mut groups, first_known) = match named {
            Some(groups) => (groups, counts.firsts()),
            None => {
                // When only the sizes were kept, the groups are counted again:
                // as this query needs them, whatever the summary knows.
                let (all, known) = match counted {
                    Some(all) => (all, counts.firsts()),
                    None => self.index_groups(gq, firsts)?,
                };
                (self.groups_of(all, &counts, &chosen, &runs)?, known)
            }
        };
        self.bump(|s| s.index_groups += 1);
        runs.retain(|run| run.len() > 1 && run.start < cut);
        let stop = || self.cancelled();
        let done = gq.size_keys();
        let runs = order_runs_by_keys(
            &mut groups,
            cut,
            runs,
            &gq.descending[done..],
            &stop,
            |level, tied| match &gq.keys[done + level] {
                GroupKey::Size(e) => self.size_keys(gq, e, tied, &chosen.rows),
                GroupKey::Term => self.term_keys(gq, tied),
                GroupKey::OfTerm(e) => self.of_term_keys(gq, e, tied),
            },
        )?;
        if let (GroupedBy::Object(p), false) = (gq.grouped_by, first_known) {
            self.find_first_subjects(p, &mut groups, &runs)?;
        }
        order_ties(&mut groups, cut, &runs, &stop, Group::position)?;
        Some((groups, chosen.rows))
    }

    /// The sizes of the groups of `gq`, from the store if it keeps them
    /// ([`TripleSource::group_counts`]); else the groups are counted for that,
    /// and given, too. With `firsts`, the sizes of objects' groups know the
    /// smallest subjects. `None` when cancelled, or as
    /// [`index_groups`](Self::index_groups).
    fn group_sizes(
        &self,
        gq: &GroupQuery,
        firsts: bool,
    ) -> Option<(Arc<GroupCounts>, Option<Vec<Group>>)> {
        let mut counted = None;
        let mut make = || {
            let (groups, known) = self.index_groups(gq, firsts)?;
            let counts = GroupCounts::of(&groups, known, &|| self.cancelled())?;
            counted = Some(groups);
            Some(counts)
        };
        let counts = match gq.grouped_by {
            GroupedBy::Object(p) => {
                self.store
                    .group_counts(p, GroupSide::Object, firsts, &mut make)
            }
            GroupedBy::Subject(p) => {
                self.store
                    .group_counts(p, GroupSide::Subject, false, &mut make)
            }
            GroupedBy::Predicate | GroupedBy::Nothing => make().map(Arc::new),
        }?;
        Some((counts, counted))
    }

    /// The sizes whose groups can be among the first `cut` rows of `gq`:
    /// those that `HAVING` leaves, in the order of the keys that depend on
    /// the size, up to the run of tied ones that reaches `cut` groups. `None`
    /// when cancelled.
    fn chosen_sizes(
        &self,
        gq: &GroupQuery,
        counts: &GroupCounts,
        cut: usize,
    ) -> Option<ChosenSizes> {
        let classes = counts.classes();
        let by_size = gq.is_by_size();
        let ascending = by_size && !gq.descending[0];
        let mut chosen = ChosenSizes::default();
        let mut groups = 0usize;
        for i in 0..classes.len() {
            // The sizes come in their final order: the others are not looked
            // at.
            if by_size && groups >= cut {
                break;
            }
            if i.is_multiple_of(POLL) && self.cancelled() {
                return None;
            }
            let class = if ascending { classes.len() - 1 - i } else { i };
            let Some(row) = self.size_row(gq, classes[class].size) else {
                continue;
            };
            groups += classes[class].groups as usize;
            chosen.classes.push(class);
            chosen.rows.push(row);
        }
        if by_size {
            chosen.runs = (0..chosen.classes.len()).map(|at| at..at + 1).collect();
            return Some(chosen);
        }
        if gq.size_keys() == 0 && groups > 0 && cut > 0 {
            // They all tie.
            chosen.runs.push(0..chosen.classes.len());
            return Some(chosen);
        }
        // Each size has a group at least, so its first `cut` are enough.
        let mut order: Vec<u32> = (0..chosen.classes.len() as u32).collect();
        let descending = &gq.descending[..gq.size_keys()];
        let stop = || self.cancelled();
        let ties = order_by_keys(&mut order, cut, descending, &stop, |level, tied| {
            let GroupKey::Size(e) = &gq.keys[level] else {
                return None;
            };
            let mut keys = RowKeys::default();
            for chunk in tied.chunks(POLL) {
                if self.cancelled() {
                    return None;
                }
                for &at in chunk {
                    keys.of_row.push(keys.of_row.len() as u32);
                    let row = &chosen.rows[at as usize];
                    keys.column.push(&self.eval_value(e, row, &gq.glayout));
                }
            }
            Some(keys)
        })?;
        let mut ties = ties.into_iter().peekable();
        let (mut at, mut groups) = (0, 0usize);
        let mut runs = Vec::new();
        while at < order.len() && groups < cut {
            let run = ties.next_if(|run| run.start == at).unwrap_or(at..at + 1);
            for &i in &order[run.clone()] {
                groups += classes[chosen.classes[i as usize]].groups as usize;
            }
            at = run.end;
            runs.push(run);
        }
        order.truncate(at);
        let place = |i: &u32| *i as usize;
        Some(ChosenSizes {
            classes: order.iter().map(|i| chosen.classes[place(i)]).collect(),
            rows: order
                .iter()
                .map(|i| std::mem::take(&mut chosen.rows[place(i)]))
                .collect(),
            runs,
        })
    }

    /// The `len` groups of the `chosen` sizes, in the order of those, if
    /// `counts` names them all.
    fn named_groups(
        &self,
        counts: &GroupCounts,
        chosen: &ChosenSizes,
        len: usize,
    ) -> Option<Vec<Group>> {
        let named = |&class: &usize| counts.groups(class);
        // (They are not many then.)
        if !chosen.classes.iter().all(|class| named(class).is_some()) {
            return None;
        }
        let mut groups = Vec::with_capacity(len);
        for (row, class) in chosen.classes.iter().enumerate() {
            let n = row as u32;
            groups.extend(
                named(class)?
                    .iter()
                    .map(|&(key, first)| Group { first, key, n }),
            );
        }
        Some(groups)
    }

    /// Those of `all` the groups that have one of the `chosen` sizes, run by
    /// run (`runs`: where each run of sizes has its groups, by `counts`).
    /// `None` when cancelled, or when `all` are not the groups that were
    /// summed up.
    fn groups_of(
        &self,
        mut all: Vec<Group>,
        counts: &GroupCounts,
        chosen: &ChosenSizes,
        runs: &[std::ops::Range<usize>],
    ) -> Option<Vec<Group>> {
        // The row of a size and its run.
        const NOT_CHOSEN: (u32, u32) = (u32::MAX, 0);
        let mut of_size = BySize::new(NOT_CHOSEN);
        for (number, run) in chosen.runs.iter().enumerate() {
            for row in run.clone() {
                let size = counts.classes()[chosen.classes[row]].size;
                *of_size.slot(size) = (row as u32, number as u32);
            }
        }
        if let [run] = runs {
            // They can stay where they are.
            let (mut seen, mut cancelled) = (0usize, false);
            all.retain_mut(|g| {
                if seen.is_multiple_of(POLL) {
                    cancelled = cancelled || self.cancelled();
                }
                seen += 1;
                g.n = of_size.get(g.n).0;
                !cancelled && g.n != NOT_CHOSEN.0
            });
            return (!cancelled && all.len() == run.len()).then_some(all);
        }
        let mut groups = vec![Group::default(); runs.last().map_or(0, |run| run.end)];
        let mut next: Vec<usize> = runs.iter().map(|run| run.start).collect();
        for chunk in all.chunks(POLL) {
            if self.cancelled() {
                return None;
            }
            for g in chunk {
                let (row, run) = of_size.get(g.n);
                if row == NOT_CHOSEN.0 {
                    continue;
                }
                let at = &mut next[run as usize];
                if *at == runs[run as usize].end {
                    return None;
                }
                groups[*at] = Group { n: row, ..*g };
                *at += 1;
            }
        }
        let full = next.iter().zip(runs).all(|(at, run)| *at == run.end);
        full.then_some(groups)
    }

    /// The key `e`, a function of the group's size, of each of `groups`.
    fn size_keys(
        &self,
        gq: &GroupQuery,
        e: &Expr,
        groups: &[Group],
        sizes: &[Binding],
    ) -> Option<RowKeys> {
        let mut keys = RowKeys::default();
        let mut of_size: Vec<Option<u32>> = vec![None; sizes.len()];
        keys.of_row.reserve_exact(groups.len());
        for chunk in groups.chunks(POLL) {
            if self.cancelled() {
                return None;
            }
            for g in chunk {
                let at = g.n as usize;
                let key = *of_size[at].get_or_insert_with(|| {
                    let next = keys.column.len() as u32;
                    keys.column
                        .push(&self.eval_value(e, &sizes[at], &gq.glayout));
                    next
                });
                keys.of_row.push(key);
            }
        }
        Some(keys)
    }

    /// The positions of `groups` ascending by the grouping variable's id
    /// (which differs from group to group).
    fn by_id(groups: &[Group]) -> Vec<u32> {
        let mut order: Vec<u32> = (0..groups.len() as u32).collect();
        // (Not the unstable sort: this one merges the ascending runs in which
        // an index or a summary gives the groups.)
        order.sort_by_key(|&i| groups[i as usize].key);
        order
    }

    /// The grouping variable as a key of each of `groups`.
    fn term_keys(&self, gq: &GroupQuery, groups: &[Group]) -> Option<RowKeys> {
        let mut keys = RowKeys {
            of_row: vec![0; groups.len()],
            ..RowKeys::default()
        };
        let mut ids = Vec::with_capacity(groups.len());
        for (key, i) in Self::by_id(groups).into_iter().enumerate() {
            keys.of_row[i as usize] = key as u32;
            ids.push(groups[i as usize].key);
        }
        self.push_terms(&ids, gq.glayout.is_pred[gq.col], &mut keys.column)?;
        Some(keys)
    }

    /// The key `e`, a function of the grouping variable, of each of `groups`,
    /// evaluated in id order.
    fn of_term_keys(&self, gq: &GroupQuery, e: &Expr, groups: &[Group]) -> Option<RowKeys> {
        let mut keys = RowKeys {
            of_row: vec![0; groups.len()],
            ..RowKeys::default()
        };
        let mut row = Binding::unbound(gq.glayout.len());
        for chunk in Self::by_id(groups).chunks(POLL) {
            if self.cancelled() {
                return None;
            }
            for &i in chunk {
                row[gq.col] = Some(groups[i as usize].key);
                keys.of_row[i as usize] = keys.column.len() as u32;
                keys.column.push(&self.eval_value(e, &row, &gq.glayout));
            }
        }
        Some(keys)
    }

    /// Fill in the smallest subject with predicate `p` of the groups in
    /// `runs`, objects of `p`. `None` when cancelled.
    fn find_first_subjects(
        &self,
        p: u32,
        groups: &mut [Group],
        runs: &[std::ops::Range<usize>],
    ) -> Option<()> {
        let tied: usize = runs.iter().map(|r| r.len()).sum();
        if tied == 0 {
            return Some(());
        }
        let few = (tied as u64).saturating_mul(PAIRS_PER_LOOKUP) < self.store.count_so_by_p(p);
        let counts = if few {
            None
        } else {
            self.store.object_counts(p, true).filter(|c| c.first_subs)
        };
        for run in runs {
            for g in &mut groups[run.clone()] {
                if self.cancelled() {
                    return None;
                }
                match &counts {
                    Some(c) => {
                        if let Ok(i) = c.runs.binary_search_by_key(&g.key, |r| r.obj) {
                            g.first = c.runs[i].first_sub;
                        }
                    }
                    None => {
                        let _ = self.store.for_each_s_by_po(p, g.key, &mut |s| {
                            g.first = s;
                            ControlFlow::Break(())
                        });
                    }
                }
            }
        }
        Some(())
    }
}

/// Counts of a subject star (source `src/query/star_count.rs`).
#[path = "star_count.rs"]
mod star_count;

#[cfg(test)]
#[path = "index_agg_tests.rs"]
mod tests;
