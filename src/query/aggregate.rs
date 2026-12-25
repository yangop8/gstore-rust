//! Aggregation and sorting without full-materialization costs (the IMDb
//! benchmark follow-up).
//!
//! The evaluator in [`engine`](super) answers an aggregate query by
//! materializing every WHERE solution, grouping them, computing each
//! group's aggregates and sorting the group rows. This module, a child
//! module of the evaluator like `topk` (source `src/query/aggregate.rs`),
//! takes work out of those steps. Like `topk`, it changes the work a query
//! does, never its answer: every query returns exactly the rows the plain
//! evaluation returns, in the same order — ties included — so switching the
//! [`TopKOptions`] off changes no result.
//!
//! # Counts without the solutions
//!
//! A SELECT whose only results are counts — every projection is
//! `(COUNT(*) AS ?x)` (without `DISTINCT`) or `(COUNT([DISTINCT] ?v) AS
//! ?x)` over a variable, and the query has no `GROUP BY`, `HAVING`,
//! `ORDER BY`, trailing `VALUES` or projected graph function — shows no
//! solution, only how many there are. It is counted without storing a
//! solution:
//!
//! * from the store's exact statistics, when the WHERE clause is one triple
//!   pattern they answer every one of the counts for (`index_agg`); so is an
//!   `OPTIONAL` at the end of the WHERE clause that cannot change a count
//!   left out first;
//! * from the lengths of the subjects' runs in the predicates' pair lists,
//!   when it is a star of patterns around one subject variable (`index_agg`);
//! * anything else: the WHERE solutions are streamed one at a time
//!   (`stream_pattern`, the executor of `LIMIT` / `ASK` / `EXISTS`) and
//!   counted — the same solutions as the full evaluation, never stored;
//!   `COUNT(?v)` and `COUNT(DISTINCT ?v)` count them as below (a
//!   `DISTINCT` count keeps the set of the distinct ids it saw, dictionary
//!   ids in a bitmap per id range — an `IdSet`). The
//!   count polls the cancel flag every 1024 solutions, and the streaming
//!   executor at every BGP step; property paths hand out their copies, each
//!   charged to the path budget, as in the full evaluation.
//!
//! All are governed by [`TopKOptions::early_termination`]; with it off
//! (and under [`TopKOptions::NONE`]) the solutions are materialized and
//! counted as before. What the two executors do differently and the answer
//! does not show cannot be observed here: the memory the solutions would
//! take, or which blank-node labels `BNODE()` mints for them.
//!
//! # `COUNT(?v)` on ids
//!
//! `COUNT(?v)` and `COUNT(DISTINCT ?v)` over a variable count the ids the
//! variable is bound to instead of decoding each into a value, on entity /
//! literal columns and on predicate columns alike. A solution counts when
//! the variable is bound to an id that names a term: every dictionary id a
//! solution holds does (a failed dictionary read fails the whole query,
//! contract C2), a synthetic id (a computed term) when the query's interner
//! holds it — what decoding it would find. `DISTINCT` compares terms as the
//! plain evaluation does: entity/literal ids as they are (one id per term),
//! predicate-column ids by the term they name, a synthetic predicate-column
//! id mapped to the dictionary's predicate id of its term when there is
//! one. The count's own id is memoized per value for the evaluator
//! (`Extras::ints`), so groups with equal counts intern one term.
//!
//! # `GROUP BY` keys
//!
//! Solutions are numbered by group in one pass, with a key of plain ids —
//! one `Option<u32>` per `GROUP BY` expression, the variable's id or the id
//! of the expression's value, as before — hashed by `FxHasher` without
//! building a key vector per solution for one or two keys; the groups keep
//! the order in which their first solutions appear and each its solutions
//! in solution order, so every aggregate sees what it saw before.
//!
//! # `ORDER BY` keys computed once
//!
//! `sort_solutions` (the solutions of a query without grouping, and group
//! rows) computes each row's keys at most once and compares them a level at
//! a time (`key_order`): a later key is computed for the rows that tie on
//! the earlier ones only, and where the caller keeps the first rows alone
//! (group rows under a LIMIT and without DISTINCT), not for a row that is
//! behind them already. A key that is a bare variable depends only on the
//! variable's id: it is computed once per distinct id of the level. Rows
//! that tie on every key are ordered by their position, which gives exactly
//! the stable sort's order. When a key has effects (`BNODE()`, see
//! `order_key_is_pure`), the expressions are evaluated for every row, row
//! after row and key after key, before anything is sorted. The sort polls
//! the cancel flag.
//!
//! A sort of [`BULK_SORT_ROWS`] rows or more over an out-of-core dictionary
//! decodes those per-id keys in id order and without caching what it reads:
//! the dictionary does not admit the strings to its term cache
//! ([`Dictionary::visit_sorted`]) and the query's id memo is neither read
//! nor filled. Such a sort decodes each distinct id once per key, so caching
//! its reads saved the sort nothing, while it left one small block per term
//! in the cache, between the blocks the query frees: what fragmented the
//! heap behind K.9's case B. The decoded value is the same, and so is the
//! order.
//!
//! The cost is a second read where the sorted rows are then written out
//! with the key's column (a result that projects it): the result's strings
//! are read again (in id order, through the cache) and cached then, as
//! before, so those terms are decoded twice and stay cached all the same (a
//! repeated sort finds them there). A sort whose keys are not written out
//! reads them from the pages each time it runs, where the cache could have
//! kept them (within its budget). Measured on the benchmark kit's Stream
//! layout, neither made a big sort slower: sorts without `LIMIT` of about a
//! million rows, by a projected and by an unprojected key, and of about
//! 940,000 group rows written out, ran about 10 to 30 % faster than with
//! the cached decode, on a fresh server and when repeated.
//!
//! # `ORDER BY` keys of a sub-`SELECT` that nobody can see
//!
//! `SELECT (SUM(?n) AS ?all) { SELECT ?s (COUNT(*) AS ?n) … GROUP BY ?s
//! ORDER BY DESC(?n) ?s LIMIT 1000 }` shows which subjects are counted
//! nowhere: whichever of the ones that tie on `?n` the `LIMIT` keeps, the
//! outer query sees the same numbers in the same order. So when the whole
//! WHERE clause is one sub-`SELECT`, only the first of its `ORDER BY` keys
//! are kept, up to where they decide every column the outer query uses; the
//! rest are not computed (`without_unseen_keys`).
//!
//! A column is decided by a kept key when the key is the column itself and
//! the column the alias of a `COUNT`: equal keys are then one integer, one
//! term. A column that holds other terms is not (`1` and `01` are equal
//! keys), and keeps all keys. The rows sorted by all keys and by the kept
//! ones list the same classes of equal kept keys in the same order and
//! sizes, and within a class the used columns are equal; so the outer query
//! reads the same sequence of used columns, whatever `OFFSET` and `LIMIT`
//! cut from it. With no used column only the number of rows is left, and no
//! key is kept; neither is one when nothing is cut and the outer query is
//! only counts (`count_items`), which do not depend on the order.
//!
//! Every key left out must be pure (as for the group heap below), and
//! everything that is not plainly "uses these variables" keeps all keys:
//! `SELECT *`, `EXISTS`, `COUNT(DISTINCT *)`, graph functions and PFN calls,
//! `DISTINCT` in the sub-`SELECT`, a trailing `VALUES` of either query.
//!
//! # The best group rows in a heap
//!
//! An aggregate query with `ORDER BY` and `LIMIT` (and no `DISTINCT`) keeps
//! only the best `OFFSET + LIMIT` group rows in a bounded heap, ranked by
//! their keys and then by their position among the group rows — the first
//! `OFFSET + LIMIT` rows of the full sort. Every group row is still
//! computed (aggregates, `HAVING`, SELECT expressions, a trailing `VALUES`),
//! but the keys are computed lazily: a row is compared with the worst row
//! kept one key at a time, and a later key is only computed while the
//! earlier ones tie — so a row that loses on its first key never computes
//! the others (a bare variable's key comes from a `KeyMemo`). Only keys
//! whose evaluation has no effect besides their value may be skipped like
//! that (`order_key_is_pure`): a query with a key that contains `EXISTS`,
//! an IRI call (an XSD cast such as `xsd:integer(?x)`, a user function or a
//! legacy `rs:` function), a bare legacy graph built-in, a registered user
//! function, `BNODE`, `RAND`, `UUID`, `STRUUID`, an aggregate, a graph
//! function or a PFN call sorts all rows.
//! Since every group row is computed anyway, the heap only pays when it
//! keeps few of them (round-1 review: it was 2–3.5× slower than the sort
//! when it kept a large share): it is not used when `OFFSET + LIMIT` keeps
//! every possible row (the groups times the trailing `VALUES` rows, if any),
//! nor above 1024 rows unless it keeps at most an eighth of the possible
//! rows (`group_heap_pays`). [`TopKOptions::bounded_heap`] governs it, and
//! [`EvalStats::heap_topk`] counts it.
//!
//! Without the heap, a query with `LIMIT` and no `DISTINCT` projects only
//! the first `OFFSET + LIMIT` group rows, once they are in their final
//! order: one group row gives one result row, so `LIMIT` would cut the
//! rows after them. With `DISTINCT` every group row is projected, since
//! which rows are duplicates depends on all of them.
//!
//! The streaming executor's heap for `ORDER BY … LIMIT` without grouping
//! (`topk`) keeps its best solutions in the same structure when every key
//! is pure, so a solution that loses on its first key is never asked for
//! the others (`ORDER BY DESC(?votes) ?title LIMIT k` decodes a title only
//! for a solution tied on the votes). It keeps no `KeyMemo` there: the
//! solutions are not stored, and a memo would grow with the distinct ids
//! instead of with `k`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::Hash;
use std::ops::ControlFlow;

use super::key_order::{order_by_keys, order_ties, KeyColumn, RowKeys};
use super::*;
use crate::parser::sparql::RS_FUNCTIONS;
use crate::query::value::{order_key_tuple, OrderKey};

/// Above this many rows, the group heap is used only when it keeps at most
/// `1 / HEAP_SHARE` of the possible rows ([`group_heap_pays`]).
const HEAP_SMALL: usize = 1024;

/// See [`HEAP_SMALL`].
const HEAP_SHARE: usize = 8;

/// How often (in solutions) a streamed count polls the cancel flag.
const COUNT_POLL: u64 = 1024;

/// From this many rows on, a sort over an out-of-core dictionary decodes
/// its bare variables' keys without caching them (see the module docs).
const BULK_SORT_ROWS: usize = 4096;

/// How often (in rows) a sort polls the cancel flag.
const SORT_POLL: usize = 1024;

/// How many ids of each dictionary range an [`IdSet`] keeps in its bitmap
/// (at most 32 MiB each); larger ones go to its hash set.
const ID_BITMAP_LIMIT: u32 = 1 << 28;

/// The distinct ids a streamed `COUNT(DISTINCT ?v)` has seen. The
/// dictionary numbers its entity (and predicate) ids from 0 and its literal
/// ids from `LITERAL_FIRST_ID`, densely: each range is a bitmap, indexed by
/// the id's offset in it, so an insert touches one bit of a compact map —
/// a hash set of millions of ids misses the cache on almost every insert,
/// as a scan hands a column's ids out of order. Other ids (synthetic ones,
/// and offsets from [`ID_BITMAP_LIMIT`] on) are kept in a hash set.
#[derive(Default)]
pub(super) struct IdSet {
    maps: [Vec<u64>; 2],
    others: HashSet<u32, FxBuildHasher>,
}

impl IdSet {
    /// Add `id`; whether it was not in the set yet.
    pub(super) fn insert(&mut self, id: u32) -> bool {
        let (range, offset) = (id / LITERAL_FIRST_ID, id % LITERAL_FIRST_ID);
        if range > 1 || offset >= ID_BITMAP_LIMIT {
            return self.others.insert(id);
        }
        let map = &mut self.maps[range as usize];
        let (word, bit) = ((offset / 64) as usize, 1u64 << (offset % 64));
        if word >= map.len() {
            map.resize((word + 1).next_power_of_two(), 0);
        }
        let new = map[word] & bit == 0;
        map[word] |= bit;
        new
    }
}

#[cfg(test)]
thread_local! {
    /// Unit tests evaluate on this thread with the plain algorithms this
    /// module replaces (kept in `aggregate_tests.rs`): the reference of the
    /// equivalence tests.
    static PLAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread evaluates with the plain algorithms (tests only).
pub(super) fn plain() -> bool {
    #[cfg(test)]
    if PLAIN.with(std::cell::Cell::get) {
        return true;
    }
    false
}

/// One projection of a query whose only results are counts (see
/// [`count_items`]).
#[derive(Clone, Copy)]
pub(super) enum CountItem {
    /// `COUNT(*)`: every solution.
    Star,
    /// `COUNT([DISTINCT] ?v)` over the variable in column `col` (`None`: a
    /// variable the pattern never binds, which counts nothing).
    Var { col: Option<usize>, distinct: bool },
}

/// The projections of `q` when its only results are counts — every
/// projection is `(COUNT(*) AS ?x)` (without `DISTINCT`) or
/// `(COUNT([DISTINCT] ?v) AS ?x)` over a variable, each under an alias of
/// its own, and the query has no `GROUP BY`, `HAVING`, `ORDER BY` or
/// trailing `VALUES` (see the module docs); `None` for any other query.
/// (Two projections under one alias share its column in the plain
/// evaluation, which shows the last one's value twice.)
pub(super) fn count_items(q: &SelectQuery, layout: &VarLayout) -> Option<Vec<CountItem>> {
    let Projection::Items(items) = &q.projection else {
        return None;
    };
    if items.is_empty()
        || !q.group_by.is_empty()
        || !q.having.is_empty()
        || !q.order_by.is_empty()
        || q.values.is_some()
    {
        return None;
    }
    let mut aliases = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let SelectItem::Expr(
            Expr::Aggregate {
                func: AggFunc::Count,
                distinct,
                arg,
                ..
            },
            alias,
        ) = it
        else {
            return None;
        };
        if !aliases.insert(alias) {
            return None;
        }
        out.push(match arg.as_deref() {
            None if !*distinct => CountItem::Star,
            Some(Expr::Var(v)) => CountItem::Var {
                col: layout.index.get(v).copied(),
                distinct: *distinct,
            },
            _ => return None,
        });
    }
    Some(out)
}

/// Whether the best `k` of at most `possible` group rows are worth a heap
/// (see the module docs).
fn group_heap_pays(k: usize, possible: usize) -> bool {
    k < possible && (k <= HEAP_SMALL || k <= possible / HEAP_SHARE)
}

/// The groups of an aggregate query's solutions
/// ([`Evaluator::group_solutions`]), in the order their first solutions
/// appear: group `g` holds the solutions `members[starts[g]..starts[g + 1]]`
/// (indices, ascending).
pub(super) struct Groups {
    members: Vec<usize>,
    starts: Vec<usize>,
}

impl Groups {
    /// The number of groups.
    pub(super) fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// The solutions of group `g`, in solution order.
    pub(super) fn members(&self, g: usize) -> &[usize] {
        &self.members[self.starts[g]..self.starts[g + 1]]
    }
}

/// Number the keys `keys` yields by group (first appearance first) into
/// `gid`; returns the number of groups.
fn number_groups<K: Hash + Eq>(keys: impl Iterator<Item = K>, gid: &mut Vec<usize>) -> usize {
    let mut seen: HashMap<K, usize, FxBuildHasher> = HashMap::default();
    for key in keys {
        let next = seen.len();
        gid.push(*seen.entry(key).or_insert(next));
    }
    seen.len()
}

/// How one `ORDER BY` key of a row is found.
enum KeySource<'e> {
    /// A bare variable: its key depends only on the id in column `col`
    /// (memoized per id, see [`KeyMemo`]).
    Column { col: usize, is_pred: bool },
    /// Anything else: evaluated per row.
    Expr(&'e Expr),
}

/// Where each `ORDER BY` key of a row in `layout` comes from.
fn key_sources<'e>(order_by: &'e [OrderCondition], layout: &VarLayout) -> Vec<KeySource<'e>> {
    order_by
        .iter()
        .map(|cond| match &cond.expr {
            Expr::Var(v) => match layout.index.get(v) {
                Some(&col) => KeySource::Column {
                    col,
                    is_pred: layout.is_pred[col],
                },
                None => KeySource::Expr(&cond.expr),
            },
            e => KeySource::Expr(e),
        })
        .collect()
}

/// The keys of one variable column, computed once per id: id (or unbound)
/// → position in `keys`.
#[derive(Default)]
struct KeyMemo {
    index: HashMap<Option<u32>, usize, FxBuildHasher>,
    keys: Vec<OrderKey>,
}

/// One `ORDER BY` key, in its direction.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Dir {
    Asc(OrderKey),
    Desc(Reverse<OrderKey>),
}

impl Dir {
    fn new(key: OrderKey, descending: bool) -> Dir {
        if descending {
            Dir::Desc(Reverse(key))
        } else {
            Dir::Asc(key)
        }
    }

    /// How a row whose key is `key` (in the same direction) compares with
    /// the row holding `self`, reversed: `Less` when it comes first.
    fn compare(&self, key: &OrderKey) -> Ordering {
        match self {
            Dir::Asc(k) => key.cmp(k),
            Dir::Desc(Reverse(k)) => k.cmp(key),
        }
    }
}

/// A row kept by a [`TopRows`] heap: ordered by its keys, then by arrival.
struct Ranked {
    key: Vec<Dir>,
    seq: u64,
    row: Binding,
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

/// The best `k` rows by pure `ORDER BY` keys, ties in arrival order, with
/// the keys computed lazily (see the module docs).
pub(super) struct TopRows<'q> {
    k: usize,
    order_by: &'q [OrderCondition],
    sources: Vec<KeySource<'q>>,
    /// One per key when a bare variable's keys are memoized per id (group
    /// rows), none when they are computed per row (streamed solutions).
    memos: Option<Vec<KeyMemo>>,
    heap: BinaryHeap<Ranked>,
    seq: u64,
}

impl TopRows<'_> {
    /// The first key of the worst row kept, once the heap is full.
    pub(super) fn worst_first_key(&self) -> Option<&OrderKey> {
        let worst = self.heap.peek().filter(|_| self.heap.len() >= self.k)?;
        worst
            .key
            .first()
            .map(|(Dir::Asc(k) | Dir::Desc(Reverse(k)))| k)
    }

    /// Forget the rows.
    pub(super) fn clear(&mut self) {
        self.heap.clear();
        self.seq = 0;
    }

    /// The rows kept, best first.
    pub(super) fn into_rows(self) -> Vec<Binding> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|r| r.row)
            .collect()
    }
}

/// A key of a candidate row, as computed so far: memoized or its own.
enum Got {
    Memo(usize),
    Own(OrderKey),
}

/// Where [`Evaluator::eval_aggregation`] puts its group rows (see
/// [`Evaluator::group_rows`]).
pub(super) enum GroupRows<'q> {
    /// Every row, sorted at the end when the query has an `ORDER BY`.
    All(Vec<Binding>),
    /// The best `OFFSET + LIMIT` rows.
    Best(Box<TopRows<'q>>),
}

/// Add the variables `e` reads to `used`; `false` when it may read others,
/// too: a pattern inside it, or `COUNT(DISTINCT *)`.
pub(super) fn reads_only<'e>(e: &'e Expr, used: &mut HashSet<&'e str>) -> bool {
    match e {
        Expr::Var(v) => {
            used.insert(v);
            true
        }
        Expr::Const(_) => true,
        Expr::Or(a, b) | Expr::And(a, b) | Expr::Compare(_, a, b) | Expr::Arith(_, a, b) => {
            reads_only(a, used) && reads_only(b, used)
        }
        Expr::Not(a) | Expr::Unary(_, a) => reads_only(a, used),
        Expr::Builtin(_, args) | Expr::IriCall { args, .. } => {
            args.iter().all(|a| reads_only(a, used))
        }
        Expr::In { expr, list, .. } => {
            reads_only(expr, used) && list.iter().all(|x| reads_only(x, used))
        }
        Expr::Aggregate { distinct, arg, .. } => match arg {
            Some(a) => reads_only(a, used),
            None => !distinct,
        },
        Expr::Exists(..) | Expr::Pfn { .. } | Expr::GraphFn { .. } => false,
    }
}

/// The variables of its solutions `q` reads; `None` when that may be all of
/// them (see [`reads_only`]).
pub(super) fn variables_read(q: &SelectQuery) -> Option<HashSet<&str>> {
    let Projection::Items(items) = &q.projection else {
        return None;
    };
    let mut used = HashSet::new();
    let known = items.iter().all(|it| match it {
        SelectItem::Var(v) => {
            used.insert(v.as_str());
            true
        }
        SelectItem::Expr(e, _) => reads_only(e, &mut used),
    }) && q
        .group_by
        .iter()
        .chain(&q.having)
        .chain(q.order_by.iter().map(|o| &o.expr))
        .all(|e| reads_only(e, &mut used));
    known.then_some(used)
}

/// How many of the `ORDER BY` keys of `sq` decide the columns `used`: the
/// shortest prefix that holds each of them as a bare key, if they are all
/// aliases of counts (see the module docs); `None` when no prefix does.
fn deciding_keys(sq: &SelectQuery, used: &HashSet<&str>) -> Option<usize> {
    let names = sq.result_vars();
    let layout = VarLayout::build(&sq.pattern);
    let mut keep = 0;
    for name in names.iter().filter(|n| used.contains(n.as_str())) {
        let Projection::Items(items) = &sq.projection else {
            return None;
        };
        let is_count = items.iter().any(|it| {
            matches!(it, SelectItem::Expr(Expr::Aggregate { func: AggFunc::Count, .. }, alias)
                if alias == name)
        });
        // One column of that name, and not a variable of its WHERE clause.
        if !is_count
            || names.iter().filter(|n| *n == name).count() > 1
            || layout.index.contains_key(name)
        {
            return None;
        }
        let at = sq
            .order_by
            .iter()
            .position(|o| matches!(&o.expr, Expr::Var(v) if v == name))?;
        keep = keep.max(at + 1);
    }
    Some(keep)
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    // ---- ORDER BY keys nobody can see -------------------------------------

    /// `pattern`, the whole WHERE clause of `q` (with `layout`), without the
    /// `ORDER BY` keys of its sub-`SELECT` that change nothing `q` reads
    /// (see the module docs); `None` when there is none.
    pub(super) fn without_unseen_keys(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Option<GraphPattern> {
        let GraphPattern::SubSelect(sq) = pattern else {
            return None;
        };
        if !self.topk.early_termination
            || plain()
            || sq.order_by.is_empty()
            || sq.distinct
            || sq.values.is_some()
            || q.values.is_some()
            || !graph_fn_items(sq).is_ok_and(|items| items.is_empty())
        {
            return None;
        }
        let used = variables_read(q)?;
        let uncut = sq.limit.is_none() && sq.offset.is_none();
        let keep = if uncut && count_items(q, layout).is_some() {
            0
        } else {
            deciding_keys(sq, &used)?
        };
        let unseen = sq.order_by.get(keep..).filter(|keys| !keys.is_empty())?;
        if !unseen.iter().all(|o| self.order_key_is_pure(&o.expr)) {
            return None;
        }
        self.bump(|s| s.unseen_keys += unseen.len() as u64);
        let mut sq = sq.clone();
        sq.order_by.truncate(keep);
        Some(GraphPattern::SubSelect(sq))
    }

    // ---- counts without the solutions ------------------------------------

    /// The one result row of a query whose only results are counts
    /// ([`count_items`]): every count from the store, from a star's runs or
    /// from the streamed solutions (see the module docs); `None` when `q` is
    /// not such a query or early termination is off.
    pub(super) fn count_only_row(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Result<Option<Binding>> {
        if !self.topk.early_termination || plain() {
            return Ok(None);
        }
        let Some(items) = count_items(q, layout) else {
            return Ok(None);
        };
        let pattern = self.without_idle_optionals(&items, pattern, layout);
        let counts = self
            .store_counts(&items, pattern, layout)
            .or_else(|| self.star_counts(&items, pattern, layout))
            .unwrap_or_else(|| self.stream_counts(&items, pattern, layout));
        // A cancelled stream stops early: report it, never a short count.
        self.check_cancel()?;
        Ok(Some(
            counts
                .into_iter()
                .map(|n| Some(self.int_id(n as i64)))
                .collect(),
        ))
    }

    /// Count the solutions of `pattern` for each of `items` as the
    /// streaming executor hands them out, storing none: `COUNT(*)` every
    /// solution, `COUNT(?v)` those binding `?v` to an id that names a term,
    /// `COUNT(DISTINCT ?v)` the distinct terms — as
    /// [`count_var`](Self::count_var) counts a group's solutions.
    fn stream_counts(
        &self,
        items: &[CountItem],
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<u64> {
        self.bump(|s| s.streamed += 1);
        let mut counts = vec![0u64; items.len()];
        let mut seen: Vec<IdSet> = items.iter().map(|_| IdSet::default()).collect();
        let mut n = 0u64;
        let _ = self.stream_pattern(pattern, layout, None, &mut |b| {
            for (i, item) in items.iter().enumerate() {
                match *item {
                    CountItem::Star => counts[i] += 1,
                    CountItem::Var { col: None, .. } => {}
                    CountItem::Var {
                        col: Some(col),
                        distinct,
                    } => {
                        let Some(id) = b.get(col).copied().flatten() else {
                            continue;
                        };
                        if !self.id_names_a_term(id) {
                            continue;
                        }
                        if !distinct {
                            counts[i] += 1;
                            continue;
                        }
                        let key = if layout.is_pred[col] {
                            self.predicate_term_id(id)
                        } else {
                            id
                        };
                        if seen[i].insert(key) {
                            counts[i] += 1;
                        }
                    }
                }
            }
            n += 1;
            if n.is_multiple_of(COUNT_POLL) && self.cancelled() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        counts
    }

    /// The id of the integer `n` (`xsd:integer`), memoized for the
    /// evaluator: what [`value_to_id`](Self::value_to_id) gives, without
    /// building and looking up the term again for a value seen before.
    pub(super) fn int_id(&self, n: i64) -> u32 {
        if plain() {
            return self.value_to_id(&Value::Int(n));
        }
        if let Some(&id) = self.extras.borrow().ints.get(&n) {
            return id;
        }
        let id = self.value_to_id(&Value::Int(n));
        self.extras.borrow_mut().ints.insert(n, id);
        id
    }

    // ---- COUNT(?v) --------------------------------------------------------

    /// `COUNT(?v)` / `COUNT(DISTINCT ?v)` over a group's solutions, counted
    /// on ids (see the module docs): the id of the count (`None` only in the
    /// tests' plain evaluation, which decodes).
    pub(super) fn count_var(
        &self,
        var: &str,
        distinct: bool,
        sols: &[&Binding],
        layout: &VarLayout,
    ) -> Option<u32> {
        if plain() {
            return None;
        }
        let n = match layout.index.get(var) {
            None => 0,
            Some(&col) => {
                let ids = sols
                    .iter()
                    .filter_map(|b| b.get(col).copied().flatten())
                    .filter(|&id| self.id_names_a_term(id));
                if !distinct {
                    ids.count()
                } else if !layout.is_pred[col] {
                    let mut seen: HashSet<u32, FxBuildHasher> = HashSet::default();
                    ids.filter(|&id| seen.insert(id)).count()
                } else {
                    let mut seen: HashSet<u32, FxBuildHasher> = HashSet::default();
                    ids.filter(|&id| seen.insert(self.predicate_term_id(id)))
                        .count()
                }
            }
        };
        Some(self.int_id(n as i64))
    }

    /// Whether a bound id names a term (decoding it would find one): every
    /// dictionary id a solution holds, a synthetic id when the interner
    /// holds it (see the module docs).
    fn id_names_a_term(&self, id: u32) -> bool {
        !is_synth(id) || self.extras.borrow().term(id).is_some()
    }

    /// One id per term for a predicate column's id: a dictionary predicate
    /// id as it is, a synthetic one as the dictionary's predicate id of its
    /// term when there is one.
    fn predicate_term_id(&self, id: u32) -> u32 {
        if !is_synth(id) {
            return id;
        }
        let term = self.extras.borrow().term(id).cloned();
        match term {
            Some(t @ Term::Iri(_)) => self.dict.predicate_id(&t.dict_key()).unwrap_or(id),
            _ => id,
        }
    }

    // ---- GROUP BY -----------------------------------------------------------

    /// Group `solutions` by the values of `group_by` (see the module docs):
    /// one group of every solution — also of none — without `GROUP BY`.
    pub(super) fn group_solutions(
        &self,
        solutions: &[Binding],
        group_by: &[Expr],
        layout: &VarLayout,
    ) -> Groups {
        #[cfg(test)]
        if plain() {
            return self.plain_group_solutions(solutions, group_by, layout);
        }
        let n = solutions.len();
        if group_by.is_empty() {
            return Groups {
                members: (0..n).collect(),
                starts: vec![0, n],
            };
        }
        // A plain variable keys by its bound term itself (RDF term
        // identity, in the variable's own id space); an expression by its
        // computed value.
        let cols: Vec<Option<Option<usize>>> = group_by
            .iter()
            .map(|e| match e {
                Expr::Var(v) => Some(layout.index.get(v).copied()),
                _ => None,
            })
            .collect();
        let key = |b: &Binding, j: usize| -> Option<u32> {
            match cols[j] {
                Some(col) => col.and_then(|c| b[c]),
                None => self
                    .eval_value(&group_by[j], b, layout)
                    .map(|v| self.value_to_id(&v)),
            }
        };
        let mut gid = Vec::with_capacity(n);
        let groups = match group_by.len() {
            1 => number_groups(solutions.iter().map(|b| key(b, 0)), &mut gid),
            2 => number_groups(solutions.iter().map(|b| (key(b, 0), key(b, 1))), &mut gid),
            k => number_groups(
                solutions
                    .iter()
                    .map(|b| (0..k).map(|j| key(b, j)).collect::<Vec<_>>()),
                &mut gid,
            ),
        };
        let mut starts = vec![0usize; groups + 1];
        for &g in &gid {
            starts[g + 1] += 1;
        }
        for g in 0..groups {
            starts[g + 1] += starts[g];
        }
        let mut next = starts.clone();
        let mut members = vec![0usize; n];
        for (i, &g) in gid.iter().enumerate() {
            members[next[g]] = i;
            next[g] += 1;
        }
        Groups { members, starts }
    }

    // ---- ORDER BY ------------------------------------------------------------

    /// Whether evaluating `e` has no effect besides its value, so that a
    /// key may be computed later or not at all (the group heap's lazy
    /// keys): variables, constants, the operators and the built-ins — not
    /// `EXISTS` (it evaluates a pattern, which can fail the query), an IRI
    /// call (a user function or a legacy `rs:` function; an XSD cast has no
    /// effect either, which `Evaluator::expr_is_skippable` knows), a
    /// bare legacy graph built-in, a user function, `BNODE`, `RAND`, `UUID`
    /// or `STRUUID`, an aggregate, a graph function or a PFN call.
    pub(super) fn order_key_is_pure(&self, e: &Expr) -> bool {
        match e {
            Expr::Var(_) | Expr::Const(_) => true,
            Expr::Or(a, b) | Expr::And(a, b) | Expr::Arith(_, a, b) | Expr::Compare(_, a, b) => {
                self.order_key_is_pure(a) && self.order_key_is_pure(b)
            }
            Expr::Not(a) | Expr::Unary(_, a) => self.order_key_is_pure(a),
            Expr::In { expr, list, .. } => {
                self.order_key_is_pure(expr) && list.iter().all(|x| self.order_key_is_pure(x))
            }
            Expr::Builtin(name, args) => {
                let upper = name.to_ascii_uppercase();
                !matches!(upper.as_str(), "BNODE" | "RAND" | "UUID" | "STRUUID")
                    && !RS_FUNCTIONS.contains(&upper.as_str())
                    && self.functions.get(name).is_none()
                    && args.iter().all(|x| self.order_key_is_pure(x))
            }
            Expr::Exists(..)
            | Expr::Aggregate { .. }
            | Expr::IriCall { .. }
            | Expr::Pfn { .. }
            | Expr::GraphFn { .. } => false,
        }
    }

    /// The key of `id` (unbound: `None`) in a memoized column: its
    /// position in `memo`.
    fn memo_key(&self, memo: &mut KeyMemo, id: Option<u32>, is_pred: bool) -> usize {
        if let Some(&i) = memo.index.get(&id) {
            return i;
        }
        let value = id.and_then(|id| self.id_to_value(id, is_pred));
        let key = order_key_tuple(&value);
        let i = memo.keys.len();
        memo.keys.push(key);
        memo.index.insert(id, i);
        i
    }

    /// Sort `solutions` by `order_by` (stable: ties keep their order) as far
    /// as the first `cut` need it: the ones after them are the others, in no
    /// particular order. Each key is computed at most once (see the module
    /// docs) — never inside the comparator: re-evaluating there would cost
    /// `O(n log n)` evaluations and, for a non-deterministic key such as
    /// `ORDER BY RAND()`, make the comparator inconsistent, which the
    /// standard sorts may answer with a panic.
    pub(super) fn sort_solutions(
        &self,
        solutions: &mut [Binding],
        cut: usize,
        order_by: &[OrderCondition],
        layout: &VarLayout,
    ) -> Result<()> {
        #[cfg(test)]
        if plain() {
            self.plain_sort_solutions(solutions, order_by, layout);
            return Ok(());
        }
        let n = solutions.len();
        // Rows are numbered in 32 bits. (That many take more than 64 GiB.)
        if u32::try_from(n).is_err() {
            return Err(GStoreError::Query("more than 2^32 rows to sort".into()));
        }
        let sources = key_sources(order_by, layout);
        let mut rows: Vec<u32> = (0..n as u32).collect();
        // Expressions with effects are evaluated for every row, row after
        // row and key after key, which matters for `BNODE()`.
        let mut computed: Vec<Option<KeyColumn>> = Vec::new();
        if !order_by.iter().all(|o| self.order_key_is_pure(&o.expr)) {
            computed = sources
                .iter()
                .map(|s| matches!(s, KeySource::Expr(_)).then(KeyColumn::default))
                .collect();
            for (i, b) in solutions.iter().enumerate() {
                if i.is_multiple_of(SORT_POLL) {
                    self.check_cancel()?;
                }
                for (src, column) in sources.iter().zip(&mut computed) {
                    if let (KeySource::Expr(e), Some(column)) = (src, column) {
                        column.push(&self.eval_value(e, b, layout));
                    }
                }
            }
        }
        let descending: Vec<bool> = order_by.iter().map(|o| o.descending).collect();
        let stop = || self.cancelled();
        let cached = n < BULK_SORT_ROWS && self.dict.is_disk_backed();
        let runs = order_by_keys(&mut rows, cut, &descending, &stop, |level, tied| {
            let solution = |&row: &u32| &solutions[row as usize];
            if let Some(column) = computed.get_mut(level).and_then(Option::take) {
                return Some(RowKeys {
                    column,
                    of_row: tied.to_vec(),
                });
            }
            match sources[level] {
                KeySource::Column { col, is_pred } => {
                    let ids = tied.iter().map(|r| solution(r).get(col).copied().flatten());
                    self.id_keys(ids, is_pred, cached)
                }
                KeySource::Expr(e) => {
                    let mut keys = RowKeys::default();
                    for (i, row) in tied.iter().enumerate() {
                        if i.is_multiple_of(SORT_POLL) && self.cancelled() {
                            return None;
                        }
                        keys.of_row.push(i as u32);
                        keys.column.push(&self.eval_value(e, solution(row), layout));
                    }
                    Some(keys)
                }
            }
        });
        let ordered =
            runs.and_then(|runs| order_ties(&mut rows, cut, &runs, &stop, |&row| u64::from(row)));
        if ordered.is_none() {
            self.check_cancel()?;
            return Err(GStoreError::Cancelled);
        }
        let sorted: Vec<Binding> = rows
            .iter()
            .map(|&row| std::mem::take(&mut solutions[row as usize]))
            .collect();
        for (slot, b) in solutions.iter_mut().zip(sorted) {
            *slot = b;
        }
        Ok(())
    }

    // ---- group rows -------------------------------------------------------------

    /// Where an aggregate query's group rows go: the best `OFFSET + LIMIT`
    /// rows in a heap when the module docs' conditions hold — `groups` is the
    /// number of groups, so the query has at most `groups` × its trailing
    /// `VALUES` rows — else all of them.
    pub(super) fn group_rows<'q>(
        &self,
        q: &SelectQuery,
        order_by: &'q [OrderCondition],
        glayout: &VarLayout,
        groups: usize,
    ) -> GroupRows<'q> {
        let heap = match q.limit {
            Some(limit)
                if !order_by.is_empty() && !q.distinct && self.topk.bounded_heap && !plain() =>
            {
                let k = q.offset.unwrap_or(0).saturating_add(limit);
                let values = q.values.as_ref().map_or(1, |(_, rows)| rows.len());
                let possible = groups.saturating_mul(values);
                (group_heap_pays(k, possible)
                    && order_by.iter().all(|o| self.order_key_is_pure(&o.expr)))
                .then_some(k)
            }
            _ => None,
        };
        match heap {
            Some(k) => {
                self.bump(|s| s.heap_topk += 1);
                GroupRows::Best(Box::new(self.top_rows(k, order_by, glayout, true)))
            }
            None => GroupRows::All(Vec::new()),
        }
    }

    /// An empty heap of the best `k` rows of `layout` by `order_by`, whose
    /// keys must all be free of effects
    /// ([`expr_is_skippable`](Self::expr_is_skippable));
    /// `memoize`: compute a bare variable's key once per id.
    pub(super) fn top_rows<'q>(
        &self,
        k: usize,
        order_by: &'q [OrderCondition],
        layout: &VarLayout,
        memoize: bool,
    ) -> TopRows<'q> {
        TopRows {
            k,
            order_by,
            sources: key_sources(order_by, layout),
            memos: memoize.then(|| order_by.iter().map(|_| KeyMemo::default()).collect()),
            heap: BinaryHeap::with_capacity(k.min(HEAP_SMALL) + 1),
            seq: 0,
        }
    }

    /// Add the next group row.
    pub(super) fn push_group_row(
        &self,
        rows: &mut GroupRows<'_>,
        row: Binding,
        glayout: &VarLayout,
    ) {
        match rows {
            GroupRows::All(all) => all.push(row),
            GroupRows::Best(top) => {
                self.push_top(top, row, glayout);
            }
        }
    }

    /// The group rows in their final order: sorted by `order_by` (all of
    /// them, or the best ones the heap kept).
    pub(super) fn finish_group_rows(
        &self,
        rows: GroupRows<'_>,
        cut: usize,
        order_by: &[OrderCondition],
        glayout: &VarLayout,
    ) -> Result<Vec<Binding>> {
        Ok(match rows {
            GroupRows::All(mut all) => {
                if !order_by.is_empty() {
                    let cut = if self.topk.bounded_heap {
                        cut
                    } else {
                        usize::MAX
                    };
                    self.sort_solutions(&mut all, cut, order_by, glayout)?;
                }
                all
            }
            GroupRows::Best(top) => top.into_rows(),
        })
    }

    /// The `j`-th key of `row`, computed (or found in its memo).
    fn top_key(
        &self,
        sources: &[KeySource<'_>],
        memos: &mut Option<Vec<KeyMemo>>,
        j: usize,
        row: &Binding,
        layout: &VarLayout,
    ) -> Got {
        let id = |col: usize| row.get(col).copied().flatten();
        match (&sources[j], memos) {
            (&KeySource::Column { col, is_pred }, Some(memos)) => {
                Got::Memo(self.memo_key(&mut memos[j], id(col), is_pred))
            }
            (&KeySource::Column { col, is_pred }, None) => Got::Own(order_key_tuple(
                &id(col).and_then(|id| self.id_to_value(id, is_pred)),
            )),
            (KeySource::Expr(e), _) => Got::Own(order_key_tuple(&self.eval_value(e, row, layout))),
        }
    }

    /// The key a [`top_key`](Self::top_key) result stands for.
    fn got_key<'k>(memos: &'k Option<Vec<KeyMemo>>, j: usize, got: &'k Got) -> &'k OrderKey {
        match (got, memos) {
            (Got::Own(k), _) => k,
            (Got::Memo(i), Some(memos)) => &memos[j].keys[*i],
            (Got::Memo(_), None) => unreachable!("a memoized key without memos"),
        }
    }

    /// Offer `row` to the heap: kept if it is among the best `k` so far,
    /// its keys computed only as far as the comparison with the worst row
    /// kept needs them (see the module docs). Returns whether it is kept.
    pub(super) fn push_top(&self, top: &mut TopRows<'_>, row: Binding, layout: &VarLayout) -> bool {
        let TopRows {
            k,
            order_by,
            sources,
            memos,
            heap,
            seq,
        } = top;
        let this = *seq;
        *seq += 1;
        if *k == 0 {
            return false;
        }
        let mut got: Vec<Got> = Vec::with_capacity(order_by.len());
        if heap.len() >= *k {
            let Some(worst) = heap.peek() else {
                return false;
            };
            let mut ord = Ordering::Equal;
            for j in 0..order_by.len() {
                let key = self.top_key(sources, memos, j, &row, layout);
                ord = worst.key[j].compare(Self::got_key(memos, j, &key));
                got.push(key);
                if ord != Ordering::Equal {
                    break;
                }
            }
            // A tie on every key loses: it arrived later.
            if ord != Ordering::Less {
                return false;
            }
        }
        for j in got.len()..order_by.len() {
            let key = self.top_key(sources, memos, j, &row, layout);
            got.push(key);
        }
        let key: Vec<Dir> = got
            .into_iter()
            .zip(order_by.iter())
            .enumerate()
            .map(|(j, (g, cond))| {
                let k = match g {
                    Got::Own(k) => k,
                    memoized => Self::got_key(memos, j, &memoized).clone(),
                };
                Dir::new(k, cond.descending)
            })
            .collect();
        let entry = Ranked {
            key,
            seq: this,
            row,
        };
        if heap.len() < *k {
            heap.push(entry);
        } else if let Some(mut worst) = heap.peek_mut() {
            *worst = entry;
        }
        true
    }
}

#[cfg(test)]
#[path = "aggregate_tests.rs"]
mod tests;
