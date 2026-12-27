//! Top-K, bounded-heap `ORDER BY` and early termination for `LIMIT`, `ASK`
//! and `EXISTS` (docs/GAP_PLAN.md §3.4).
//!
//! The evaluator in [`engine`](super) materializes every solution of a WHERE
//! clause, then sorts, de-duplicates and cuts. This module adds three ways to
//! do less work, each returning **exactly** the rows the full evaluation
//! returns — same rows, same order, including the order among ties — so
//! switching them off ([`TopKOptions`]) never changes a result
//! (`tests/dt_topk.rs` checks that over randomized data and queries).
//!
//! # Early termination (streaming)
//!
//! A SELECT with `LIMIT` and no `ORDER BY` (and no GROUP BY, aggregate,
//! HAVING or projected graph function), a CONSTRUCT with `LIMIT` and no
//! `ORDER BY`, `ASK`, and `EXISTS` / `NOT EXISTS` pull their WHERE solutions
//! one at a time and stop after OFFSET+LIMIT projected rows (distinct rows
//! for `SELECT DISTINCT`, counted in a seen-set) or after the first
//! solution. Solutions arrive in the order the full evaluation produces them,
//! so the rows are the same. How far each pattern streams:
//!
//! * **BGP** — fully: the left-deep plan runs depth first (each pattern's
//!   triples read through the store's lazy scans, `TripleSource::for_each_*`,
//!   only as far as solutions are taken; no intermediate result), a bushy
//!   plan streams its left operand and probes the materialized right one.
//!   Both use the plan the full evaluation would use (same candidates, same
//!   plan cache). `ASK` / `EXISTS` of a lone all-variable pattern
//!   `{ ?s ?p ?o }` reads no triple at all: it holds exactly when the
//!   store's triple count is not zero.
//!   A BGP with a *mixed* variable (a predicate variable also bound as a
//!   subject/object, see `VarLayout::pred_alias`) runs its left-deep order
//!   depth first with the same id translation as `eval_mixed_pipeline`.
//! * **FILTER, BIND, UNION, `GRAPH`** — fully (`UNION` streams its left
//!   branch, then its right one; `GRAPH ?g` each named graph in turn; the
//!   conjuncts of a FILTER over a BGP are checked inside it before going
//!   deeper, as the materializing executor checks them, module
//!   `filter_push`).
//! * **OPTIONAL, MINUS** — the left side streams; the right side is
//!   evaluated in full once, on the first left solution — except an
//!   OPTIONAL property path whose end point the left side binds: it is
//!   walked from each left solution's value, once per distinct value (the
//!   materializing executor does the same, so the rows come in the same
//!   order; round-3 review of sparqlconf#9); and an OPTIONAL right side
//!   that is a left-deep BGP starting with a pattern on a variable the left
//!   side binds: its plan, prepared once, runs depth first from each left
//!   solution, which yields the right solutions compatible with it in the
//!   full evaluation's order, until these lookups have cost about one full
//!   evaluation (what its first two steps surely cost) — then the right
//!   side is evaluated in full after all (sideways information passing,
//!   see `sip`).
//! * **A group of several conjuncts** (`{ … } { … }`, a BGP next to
//!   `VALUES`, a sub-SELECT, a path, …) — each conjunct is evaluated in full,
//!   because their sizes decide the join order, except one the store counts
//!   exactly (`?s <p> ?o`, `?s ?p ?o`, a UNION of such): its count is its
//!   size, and it is evaluated at its turn, restricted to the values of the
//!   conjuncts before it (`sip`); the join itself then streams (depth first
//!   over hash-indexed conjuncts, no intermediate result). A property path
//!   whose end point another conjunct binds is the exception: it is walked
//!   from the value each streamed solution binds, once per distinct value,
//!   in the order the full evaluation uses (`PathJoin`, review
//!   sparqlconf#9).
//! * **Property path** — its `(start, end)` pairs are walked in full, as
//!   counts of routes, but the copies a pair reached by several routes
//!   stands for are handed out one at a time, each past the first charged
//!   to the query's path budget (`Evaluator::with_path_max_duplicates`),
//!   so `ASK`, `EXISTS` and `LIMIT` stop after the copies they take
//!   (round-3 review).
//! * **VALUES, sub-SELECT, SERVICE** — evaluated in full (a sub-SELECT
//!   applies these optimizations to itself).
//!
//! # Top-K with a bounded heap
//!
//! A SELECT (or CONSTRUCT) with `ORDER BY` and `LIMIT` streams its solutions
//! through a max-heap of the OFFSET+LIMIT best ones — `O(n log k)` time,
//! `O(k)` memory instead of a full sort. The keys are the full path's keys
//! (SPARQL §15.1 order: unbound < blank nodes < IRIs < literals, ASC/DESC,
//! several keys, SELECT aliases) and ties are broken by the position of the
//! solution in the WHERE solution sequence, which is what the full path's
//! stable sort does. With `DISTINCT`, the heap holds the best distinct
//! projected rows, each ranked by its best occurrence. Without `DISTINCT`,
//! when no key has an effect besides its value (no `EXISTS`, user function,
//! `BNODE`, `RAND`, … — see the `aggregate` module), a solution's keys are
//! computed lazily: a later key only while the earlier ones tie with the
//! worst solution kept.
//!
//! Once the heap is full, the first key of the worst row it keeps bounds the
//! pattern below it: a partial solution whose first key is already strictly
//! worse is dropped where the plan binds the key's variable, before the rest
//! of the pattern is evaluated for it (module `key_bound`, which says when
//! and why no row and no tie changes).
//!
//! Where the store has the values of the first key in order, the pattern is
//! evaluated for the best of them only, if they are enough (module
//! `best_first`).
//!
//! # DP-B
//!
//! For `ORDER BY [ASC|DESC](linear expression)` + `LIMIT k` over a
//! tree-shaped BGP, a port of upstream's DP-B Top-K
//! (`src/Query/topk/`: `DPBTopKUtil`, `TopKSearchPlan`, `DPB/OrderedList`)
//! enumerates the complete matches in key order instead of computing all of
//! them. As upstream, the BGP's variables form a tree; each variable value
//! `v` gets an `FQ` list (the matches of its subtree in increasing score,
//! combining its children's lists lazily) and each parent value / child
//! variable pair an `FR` list (merging the `FQ` lists of the children).
//! Upstream's `OW` lists (leaf children) are `FR` lists of single-element
//! `FQ`s here. Only as many list elements as needed are computed.
//!
//! Supported shapes (anything else falls back to the bounded heap):
//!
//! * the WHERE clause is one BGP, optionally under `FILTER`s (filtered
//!   matches do not count towards `k`), without a trailing `VALUES`;
//! * the subject/object variables and the triple patterns joining two of
//!   them form a tree (several patterns between the same two variables are
//!   one tree edge); a pattern with one variable (and constants), or the
//!   same variable twice, restricts that variable; a predicate variable
//!   must occur in exactly one pattern, between two different variables,
//!   and not also as a subject or object (a mixed variable);
//! * the first `ORDER BY` key is `Σ cᵢ·?vᵢ + c₀` built from variables,
//!   integer constants, `+`, `-`, unary `-`/`+` and `*` by a constant (the
//!   later keys, if any, may be anything);
//! * every value any match gives those variables is an integer (`xsd:integer`
//!   and its derived types within `i64`), and the coefficients stay small
//!   (`Σ|cᵢ| ≤ 2³²`). Then the scores are exact, so the match order is the
//!   key order SPARQL defines. Upstream instead parses any lexical form as a
//!   `double` and drops matches whose values are not numbers, which SPARQL
//!   sorts first (ASC) or last (DESC); here such data takes the heap path.
//!
//! DP-B reads every candidate value of the tree once (the semi-join
//! reduction), at about the cost the heap path pays per match, so it pays
//! off when there are more matches than values — a star or a one-to-many
//! edge — not on a chain of one-to-one edges, where the heap is cheaper
//! (`examples/topk_bench.rs`: 3× slower there, 12× faster on a star with
//! fan-out 5, 100× with fan-out 20). Upstream runs DP-B on every such query;
//! here the default [`DpbMode::Auto`] estimates the matches (root values
//! times each tree edge's average fan-out, from the store's per-predicate
//! statistics) and runs DP-B only when they outnumber the values it reads
//! at least twice. That is decided before any value is listed, and so is,
//! where a list would be long, whether the key can be an integer at all: the
//! first few values of its variables are looked at (`ORDER BY` of a text,
//! the most frequent case, reads eight of them, not all).
//! [`DpbMode::Always`] skips the estimate and the look.
//!
//! Upstream's entry point (`Optimizer::ChooseStrategy` / `ExecutionTopK`)
//! takes DP-B for a LIMIT with exactly one `ORDER BY` expression that is not
//! a bare variable; here a bare variable is a linear key too, and later keys
//! are allowed. Two upstream behaviours are deliberately not copied: ties
//! come out in DP-B's internal order there (here in the full path's order),
//! and `FQIterator::TryGetNext` leaves a scored node's own score out of its
//! list's first element but adds it to every later one as it enters the
//! pool, while the frontier mixes costs with and without it — misranking
//! matches when a scored variable has children in the tree; here every
//! element's score includes it exactly once.
//!
//! Cycles, which upstream cuts and re-checks, also take the heap path. DP-B
//! enumerates until it has `k` matches and all matches tied with the `k`-th
//! — a prefix of the sorted solution sequence — and orders those by the full
//! keys and by their position in the BGP's own solution order, computed from
//! the executor's plan; past `8k + 10000` matches (many ties, or a selective
//! FILTER) it gives up and the heap path runs instead.
//!
//! # Cancellation and memory
//!
//! The streaming executor polls the cancel flag at every BGP step, after
//! every 1024th triple a pattern's scan reads, at every filtered solution,
//! after every 1024th row of an operand that a join or an `OPTIONAL` meets and
//! after every 1024th row a heap's bound drops outside a scan, DP-B before
//! every match; a cancelled query still reports
//! [`GStoreError::Cancelled`](crate::error::GStoreError::Cancelled).
//! Streaming a BGP holds no candidate list (a backend's lazy scan holds what
//! it reads at once: the on-disk store one predicate's pairs, or a run of
//! small predicates' up to 2048 triples, for a full scan; a predicate scan
//! restricted to few object candidates collects their triples to sort
//! them), except with a mixed variable, which keeps one candidate list per
//! BGP depth; the heap `O(k)` solutions; DP-B the semi-join-reduced edges
//! of the tree plus the list elements it computed.

use std::cell::OnceCell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ops::ControlFlow;

use super::best_first::Seek;
use super::key_bound::{Bound, Derived, HeapBound, KeyBound, StepBound};
use super::*;
use crate::query::value::{order_key_tuple, OrderKey};

/// Which of the `LIMIT` / `ORDER BY` / `ASK` optimizations an
/// [`Evaluator`] may use ([`Evaluator::with_topk_options`]). All are on by
/// default. Each returns exactly the rows the full evaluation returns, in
/// the same order, so switching one off only changes how much work a query
/// does — the switch exists for testing and benchmarking.
///
/// Two of them also govern aggregate queries: `early_termination` lets a
/// query whose only projections are `COUNT(*)`, `COUNT(?v)` or
/// `COUNT(DISTINCT ?v)` (no `GROUP BY`, `HAVING`, `ORDER BY` or trailing
/// `VALUES`) take the counts from the store or from the streamed WHERE
/// solutions instead of materializing them, and a query that counts per
/// value of one variable of a single triple pattern reads the groups from
/// an index, or takes them from the summary the store keeps of their sizes;
/// so does an aggregate query over a sub-SELECT of that kind that reads only
/// its counts. `bounded_heap` lets `ORDER BY … LIMIT` after `GROUP BY` keep
/// (or, for groups read from an index, sort) only the best OFFSET+LIMIT
/// group rows. The other aggregate savings (counting ids instead of decoded
/// terms, grouping on ids, computing each sort key once) change no answer
/// and are not switchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopKOptions {
    /// Stream the WHERE solutions and stop once they are enough: SELECT /
    /// CONSTRUCT with `LIMIT` and no `ORDER BY`, `ASK`, `EXISTS`. Also: a
    /// SELECT whose only projections are counts (`COUNT(*)`, `COUNT(?v)`,
    /// `COUNT(DISTINCT ?v)`) counts the streamed solutions — or, over a
    /// single triple pattern, reads the store's exact statistics, and with
    /// `GROUP BY` one of its variables the runs of an index or the sizes the
    /// store keeps; aggregates over the counts of such a sub-SELECT are
    /// computed from the sizes; and a SELECT over nothing but a sub-SELECT
    /// does not compute the `ORDER BY` keys of that one it cannot see.
    pub early_termination: bool,
    /// `ORDER BY` + `LIMIT`: keep the best OFFSET+LIMIT solutions in a
    /// bounded heap instead of sorting all of them — after `GROUP BY` too
    /// (the best group rows), when the heap keeps few of them.
    pub bounded_heap: bool,
    /// `ORDER BY` linear expression + `LIMIT` over a tree-shaped BGP:
    /// enumerate the matches in key order (DP-B).
    pub dpb: DpbMode,
}

/// When DP-B answers an `ORDER BY … LIMIT` query whose shape it handles
/// ([`TopKOptions::dpb`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpbMode {
    /// Never: the bounded heap (or the full sort) answers.
    Off,
    /// When the store's statistics predict clearly more matches than DP-B
    /// reads (the default): DP-B touches every candidate value of the tree
    /// once, so on a query with about as many matches as values (a chain of
    /// one-to-one edges) the heap is cheaper.
    Auto,
    /// Whenever the shape allows (for tests and benchmarks).
    Always,
}

impl TopKOptions {
    /// Every optimization on (the default).
    pub const ALL: TopKOptions = TopKOptions {
        early_termination: true,
        bounded_heap: true,
        dpb: DpbMode::Auto,
    };
    /// Every optimization off: always evaluate in full, then sort and cut
    /// (a count-only SELECT counts the materialized solutions; every group
    /// row is sorted).
    pub const NONE: TopKOptions = TopKOptions {
        early_termination: false,
        bounded_heap: false,
        dpb: DpbMode::Off,
    };
}

impl Default for TopKOptions {
    fn default() -> TopKOptions {
        TopKOptions::ALL
    }
}

thread_local! {
    /// See [`force_streaming_on_this_thread`].
    static FORCE_STREAMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make every SELECT and CONSTRUCT (sub-SELECTs included) evaluated on this
/// thread take the streaming fast paths as if it had an unbounded `LIMIT`
/// (`true`), or only those with a `LIMIT` (`false`, the default) — under
/// [`TopKOptions`] that allow them; [`TopKOptions::NONE`] still evaluates
/// in full. A test hook for the executor differential suite
/// (`tests/executor_differential.rs`, review query#17 / design#10): it runs
/// the streaming executor on queries as written, without appending a
/// `LIMIT` to their text. Returns the previous setting.
#[doc(hidden)]
pub fn force_streaming_on_this_thread(on: bool) -> bool {
    FORCE_STREAMING.with(|f| f.replace(on))
}

/// The `LIMIT` a query without one streams under
/// [`force_streaming_on_this_thread`]: unbounded.
fn forced_limit() -> Option<usize> {
    FORCE_STREAMING
        .try_with(std::cell::Cell::get)
        .unwrap_or(false)
        .then_some(usize::MAX)
}

/// Work counters of an [`Evaluator`] ([`Evaluator::stats`]), summed over
/// every query it evaluated (and the `GRAPH` blocks inside them).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvalStats {
    /// BGP solutions produced, partial or complete: one per successful
    /// extension of a solution by a triple pattern, and one per solution a
    /// bushy plan's join produces.
    pub bgp_bindings: u64,
    /// Evaluations (SELECT, sub-SELECT, CONSTRUCT, ASK, EXISTS) that streamed
    /// their WHERE solutions, able to stop early — and count-only SELECTs
    /// (`COUNT(*)`, `COUNT(?v)`, `COUNT(DISTINCT ?v)`) that counted the
    /// streamed solutions without storing them.
    pub streamed: u64,
    /// Count-only SELECTs over one triple pattern answered from the store's
    /// exact statistics, without producing a solution.
    pub index_counts: u64,
    /// Count-only SELECTs over a star of triple patterns around one subject
    /// variable, counted from the lengths of the subjects' runs in the
    /// predicates' pair lists, without producing a solution.
    pub star_counts: u64,
    /// The lookups of single subjects (or triples) those made where they did
    /// not read a predicate's list.
    pub star_lookups: u64,
    /// The predicates' pair lists those asked the store for.
    pub star_lists: u64,
    /// Those counted from the triples their predicates share, walked in the
    /// order of the objects.
    pub star_walks: u64,
    /// Those counted from the triples two predicates share, found by merging
    /// their pair lists, which were at hand.
    pub star_merges: u64,
    /// The steps and leaps of those merges.
    pub star_merge_steps: u64,
    /// `GROUP BY` evaluations over one triple pattern that read their groups
    /// from an index, without producing a solution. (They cut their order at
    /// `OFFSET + LIMIT` without a heap: [`heap_topk`](Self::heap_topk) does
    /// not count them.)
    pub index_groups: u64,
    /// The group sizes for which those computed `HAVING` and the SELECT
    /// expressions: once per size, whatever the number of groups.
    pub group_sizes: u64,
    /// The groups those counted, in an index or a pair list: none when the
    /// store kept the sizes of an earlier query and with them the groups that
    /// are shown.
    pub counted_groups: u64,
    /// Aggregate queries over a sub-SELECT that counts such groups, computed
    /// from the sizes of the groups instead of its solutions.
    pub size_aggregates: u64,
    /// `OPTIONAL`s of count-only SELECTs left unevaluated because they could
    /// not change a count.
    pub skipped_optionals: u64,
    /// `ORDER BY` keys of sub-SELECTs left out because the query around them
    /// cannot see the difference.
    pub unseen_keys: u64,
    /// `ORDER BY` + `LIMIT` evaluations that kept the best solutions in a
    /// bounded heap — the best group rows, after `GROUP BY`, included.
    pub heap_topk: u64,
    /// `ORDER BY` + `LIMIT` evaluations answered by DP-B.
    pub dpb_topk: u64,
    /// Complete BGP matches DP-B enumerated (in score order).
    pub dpb_matches: u64,
    /// Property-path steps: one per adjacency lookup a path's predicate or
    /// negated property set makes from one node (a closure makes one per
    /// node it expands, per step of its inner path) — the work a path
    /// pattern costs.
    pub path_steps: u64,
    /// Rows of the hashed operand of an OPTIONAL, MINUS or join (its
    /// `RowIndex`) looked at for left solutions: one per candidate handed
    /// out, plus the rows a lookup on part of the shared variables scanned
    /// or indexed — about the operators' output, where comparing every
    /// left solution with every right one would count |left| × |right|.
    /// A streamed OPTIONAL that looks its right side up per left solution
    /// counts the right solutions each lookup hands out. Counted for the
    /// evaluation calls ([`Evaluator::evaluate`],
    /// [`Evaluator::eval_update_modify`]) that ran them.
    pub join_probe_rows: u64,
    /// Partial solutions whose first `ORDER BY` key was compared with that of
    /// the worst solution a full top-k heap keeps, before the rest of the
    /// pattern was evaluated for them.
    pub bound_checked: u64,
    /// The [`bound_checked`](EvalStats::bound_checked) ones that were dropped
    /// there: strictly worse, so no solution extending them can be among the
    /// OFFSET+LIMIT best.
    pub bound_dropped: u64,
    /// Triples the scans of triple patterns read from the store's lists, and
    /// members of candidate sets they looked up or handed out — whether or
    /// not a solution came of them.
    pub scanned: u64,
    /// Steps of left-deep plans that found their rows' objects in the
    /// predicate's pair list, read once, in place of a look-up per row.
    pub step_lists: u64,
    /// Steps of left-deep plans that found their rows' subjects in a walk
    /// through the predicate in the order of its objects.
    pub step_walks: u64,
    /// Steps of plans that took their triples from those that a value set of a
    /// FILTER had been made of, and read none.
    pub step_pairs: u64,
    /// Steps of left-deep plans that looked their rows' subjects up in ascending
    /// order, whatever the order of the rows.
    pub step_batches: u64,
    /// What look-ups and walks cost that could have been spared by a pair list
    /// the store has not at hand, in the unit of
    /// [`TripleSource::pair_list_cost`]: what it was told
    /// ([`TripleSource::note_lookups`]), and what a cancelled query did not tell
    /// it.
    pub list_rent: u64,
    /// BGPs under a FILTER whose first scans were cut to the values the
    /// FILTER admits, found beforehand.
    pub value_sets: u64,
    /// What finding such values cost, whether or not they were used, in
    /// entries of a posting list (a lookup counts as 64).
    pub value_set_work: u64,
    /// Scans of the whole dictionary (or of its literals) for the candidates
    /// of substring FILTERs, made while there is no index of it.
    pub substring_scans: u64,
    /// Members of candidate sets whose text was tested for the constants of
    /// such FILTERs, in place of a list for the whole dictionary.
    pub substring_members: u64,
    /// Checks of a FILTER conjunct (or an `||` of several) against constants
    /// decided on the dictionary's string of a term, for a solution or for a
    /// value a variable may have: comparisons, `IN`, `CONTAINS`, `STRSTARTS`,
    /// `STRENDS` and `REGEX`. The others were evaluated as expressions.
    pub term_checks: u64,
    /// Those of them that were decided for a batch of terms at once, whose
    /// strings an out-of-core dictionary handed out together.
    pub batched_checks: u64,
    /// Those of them in batches that such a dictionary decided without looking
    /// the string up or reading it: by what it remembered of the text from
    /// before.
    pub texts_spared: u64,
    /// The objects of predicates that were tested by a FILTER's text functions
    /// in the order of the dictionary, before the BGP ran and in place of its
    /// rows.
    pub values_visited: u64,
    /// Passes over a pair list at hand that found the subjects of such values,
    /// in place of a list for each value.
    pub value_set_passes: u64,
    /// Left operands in bushy plans that were asked for their first solution
    /// before such sets were made: without one the plan has no solution.
    pub operand_probes: u64,
    /// `ORDER BY ?v … LIMIT` evaluations answered from the best values of `?v`
    /// on, without a look at the others.
    pub best_first_runs: u64,
    /// The subjects those values have, as the store listed them — also in
    /// attempts at such an evaluation that were given up.
    pub best_first_subjects: u64,
    /// What the attempts cost, in entries of a posting list. (One that was
    /// given up is counted here only.)
    pub best_first_work: u64,
    /// Predicates whose values were put in `ORDER BY` order for that.
    pub value_orders_made: u64,
}

/// Adds the rows the `RowIndex`es of this thread looked at while it lived
/// to an evaluator's [`EvalStats::join_probe_rows`]
/// ([`Evaluator::count_join_probes`]).
pub(super) struct JoinProbeCount {
    stats: Rc<std::cell::Cell<EvalStats>>,
    start: u64,
}

impl Drop for JoinProbeCount {
    fn drop(&mut self) {
        let n = probe::rows_visited_on_this_thread().wrapping_sub(self.start);
        let mut s = self.stats.get();
        s.join_probe_rows = s.join_probe_rows.wrapping_add(n);
        self.stats.set(s);
    }
}

/// What a streaming consumer tells the producer: go on, or stop.
pub(super) type Flow = ControlFlow<()>;
const GO: Flow = ControlFlow::Continue(());
const STOP: Flow = ControlFlow::Break(());

/// What [`Evaluator::stream_bounded`] hands to a heap.
enum ToHeap<'h> {
    /// A solution, and the bound to tell when the heap has taken it or not, if
    /// there is one.
    Row(Binding, Option<&'h HeapBound<'h>>),
    /// Those so far are void: they come again.
    StartOver,
}

/// A consumer of streamed solutions.
pub(super) type Sink<'s> = dyn FnMut(Binding) -> Flow + 's;

/// A BGP ready to run ([`Evaluator::prepare_bgp`]).
pub(super) enum PreparedBgp {
    /// A constant is not in the dictionary: no solution.
    Empty,
    /// No triple pattern: the one empty solution.
    Identity,
    /// Compiled patterns, their candidate sets and the execution plan.
    Plan(BgpPlan),
}

/// The compiled form of a non-empty BGP (see [`PreparedBgp`]).
pub(super) struct BgpPlan {
    pub(super) plans: Vec<PatPlan>,
    pub(super) cands: Candidates,
    pub(super) exec: ExecPlan,
    /// The values the pushed FILTER conjuncts of a variable admit, where they
    /// were found beforehand (`value_sets`).
    pub(super) known: value_sets::KnownValues,
    /// The triples of some patterns that have such a value, where they were read
    /// on the way (`value_sets`).
    pub(super) pairs: value_sets::KnownPairs,
    /// Per pattern what the tests of its objects against their candidate set
    /// have in common ([`BgpPlan::end_sets`]), once there was one.
    pub(super) members: OnceCell<Vec<Members>>,
}

impl BgpPlan {
    /// The candidate sets of the ends of pattern `i`, for its scans, and its
    /// triples if they are known.
    #[inline]
    pub(super) fn end_sets(&self, i: usize) -> EndSets<'_> {
        EndSets::of(&self.plans[i], &self.cands, || self.members_of(i)).among(self.pairs.of(i))
    }

    /// What the tests of pattern `i`'s objects have in common.
    fn members_of(&self, i: usize) -> &Members {
        let members = self.members.get_or_init(|| {
            let mut all = Vec::new();
            all.resize_with(self.plans.len(), Members::default);
            all
        });
        &members[i]
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Choose which `LIMIT` / `ORDER BY` / `ASK` optimizations may run (see
    /// [`TopKOptions`]; all are on by default). Builder-style.
    pub fn with_topk_options(mut self, options: TopKOptions) -> Evaluator<'a, S> {
        self.topk = options;
        self
    }

    /// The optimizations this evaluator may use.
    pub fn topk_options(&self) -> TopKOptions {
        self.topk
    }

    /// The work counters so far (see [`EvalStats`]).
    pub fn stats(&self) -> EvalStats {
        self.stats.get()
    }

    /// Reset the work counters to zero.
    pub fn reset_stats(&self) {
        self.stats.set(EvalStats::default());
    }

    pub(super) fn bump(&self, f: impl FnOnce(&mut EvalStats)) {
        let mut s = self.stats.get();
        f(&mut s);
        self.stats.set(s);
    }

    /// Count the rows the operators' `RowIndex`es look at while the
    /// returned guard lives into [`EvalStats::join_probe_rows`] (they are
    /// counted per thread, when each index is dropped).
    pub(super) fn count_join_probes(&self) -> JoinProbeCount {
        JoinProbeCount {
            stats: Rc::clone(&self.stats),
            start: probe::rows_visited_on_this_thread(),
        }
    }

    /// Count `n` BGP solutions produced by a triple-pattern extension.
    pub(super) fn note_bindings(&self, n: usize) {
        if n > 0 {
            self.bump(|s| s.bgp_bindings += n as u64);
        }
    }

    /// Count `n` triples and candidates a pattern's scan looked at.
    pub(super) fn note_scanned(&self, n: usize) {
        if n > 0 {
            self.bump(|s| s.scanned += n as u64);
        }
    }

    // ---- early termination ---------------------------------------------

    /// Whether `gp` has a solution — for `ASK` and `EXISTS`: stops at the
    /// first one when early termination is on. With it on, a lone
    /// all-variable pattern `{ ?s ?p ?o }` (three distinct variables, after
    /// `EXISTS` substituted the outer solution's values) is answered by the
    /// store's exact triple count, without a scan.
    pub(super) fn pattern_has_solution(&self, gp: &GraphPattern, layout: &VarLayout) -> bool {
        // Only existence matters: a property path hands each pair out once.
        let _sets = self.path_set_mode(true);
        let _first = self.wanting(Some(1));
        if !self.topk.early_termination {
            return !self.eval_pattern(gp, layout).is_empty();
        }
        self.bump(|s| s.streamed += 1);
        if all_variable_triple(gp) {
            return self.store.triple_count() > 0;
        }
        let mut found = false;
        let _ = self.stream_pattern(gp, layout, None, &mut |_| {
            found = true;
            STOP
        });
        found
    }

    /// Whether `gp` has a solution that `accept` takes — as
    /// [`pattern_has_solution`](Self::pattern_has_solution), stopping at the
    /// first one taken (`EXISTS` whose pattern still binds a variable the
    /// current solution binds, see [`eval_exists`](Self::eval_exists)).
    pub(super) fn pattern_has_solution_where(
        &self,
        gp: &GraphPattern,
        layout: &VarLayout,
        accept: &dyn Fn(&Binding) -> bool,
    ) -> bool {
        let _sets = self.path_set_mode(true);
        let _first = self.wanting(Some(1));
        if !self.topk.early_termination {
            return self.eval_pattern(gp, layout).iter().any(accept);
        }
        self.bump(|s| s.streamed += 1);
        let mut found = false;
        let _ = self.stream_pattern(gp, layout, None, &mut |b| {
            if accept(&b) {
                found = true;
                STOP
            } else {
                GO
            }
        });
        found
    }

    /// The first `n` solutions of `gp`, in the full evaluation's order. With
    /// early termination off, all of them (the caller cuts).
    pub(super) fn first_solutions(
        &self,
        gp: &GraphPattern,
        layout: &VarLayout,
        n: usize,
    ) -> Vec<Binding> {
        if !self.topk.early_termination {
            return self.eval_pattern(gp, layout);
        }
        self.bump(|s| s.streamed += 1);
        let _first = self.wanting(Some(n));
        let mut out = Vec::new();
        if n > 0 {
            let _ = self.stream_pattern(gp, layout, None, &mut |b| {
                out.push(b);
                if out.len() >= n {
                    STOP
                } else {
                    GO
                }
            });
        }
        out
    }

    /// Feed the solutions of `gp` to `sink` one at a time, in exactly the
    /// order [`eval_pattern`](Self::eval_pattern) returns them, until `sink`
    /// stops (or cancellation, which the caller reports). See the module docs
    /// for how far each kind of pattern streams.
    ///
    /// `bound`: the solutions go to a top-k heap, and those its bound
    /// excludes may be left out ([`key_bound`](super::key_bound) says which
    /// operators pass it on). Any other caller passes `None`.
    pub(super) fn stream_pattern(
        &self,
        gp: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        match gp {
            GraphPattern::Empty => sink(Binding::unbound(layout.len())),
            GraphPattern::Bgp(tps) => self.stream_bgp(tps, layout, &HashMap::new(), bound, sink),
            GraphPattern::Union(a, b) => {
                let bound = bound.map(Bound::in_full);
                self.stream_pattern(a, layout, bound, sink)?;
                self.stream_pattern(b, layout, bound, sink)
            }
            // The conjuncts of a FILTER over a BGP (or over BINDs over one)
            // are checked inside the BGP, as the materializing executor
            // does (`filter_push`).
            GraphPattern::Filter(filters, inner) => {
                self.stream_filter(filters, inner, layout, bound, sink)
            }
            GraphPattern::Join(_, _) => {
                let mut conjuncts = Vec::new();
                flatten_join(gp, &mut conjuncts);
                self.stream_join(&conjuncts, layout, bound, sink)
            }
            GraphPattern::LeftJoin(a, b, filters) => {
                let avars = pattern_vars(a, layout);
                // The heap's bound for the left side only: a right solution
                // left out would leave its left solution unmatched.
                let bound = bound
                    .filter(|_| self.filters_are_skippable(filters))
                    .map(Bound::below_work);
                // A property path of the right side whose end point the
                // left side binds: walked from each left solution's value
                // (as the materializing executor does, in the same order).
                if let Some(group) = self.bound_right(b, &avars, layout) {
                    let mut probes: Option<Vec<JoinProbe<'_>>> = None;
                    return self.stream_pattern(a, layout, bound, &mut |l| {
                        let probes = probes
                            .get_or_insert_with(|| self.path_join_probes(&group, &avars, layout));
                        let mut matched = false;
                        self.path_join_dfs(probes, layout, l.clone(), &mut |m| {
                            if filters
                                .iter()
                                .all(|f| self.eval_ebv(f, &m, layout) == Some(true))
                            {
                                matched = true;
                                sink(m)
                            } else {
                                GO
                            }
                        })?;
                        if matched {
                            GO
                        } else {
                            sink(l)
                        }
                    });
                }
                let hint: Vec<usize> = pattern_vars(b, layout)
                    .into_iter()
                    .filter(|v| avars.contains(v))
                    .collect();
                let mut right = OptionalRight::Unset;
                self.stream_pattern(a, layout, bound, &mut |l| {
                    if let OptionalRight::Unset = right {
                        right = self.optional_right(b, &avars, &hint, layout);
                    }
                    let mut matched = false;
                    let mut keep = |m: Binding| -> Flow {
                        if filters
                            .iter()
                            .all(|f| self.eval_ebv(f, &m, layout) == Some(true))
                        {
                            matched = true;
                            sink(m)
                        } else {
                            GO
                        }
                    };
                    let mut exhausted = false;
                    match &mut right {
                        OptionalRight::Lookup {
                            plan,
                            spent,
                            budget,
                        } => {
                            // The right solutions compatible with `l`, in
                            // the order of the full evaluation: the plan run
                            // depth first from `l` (see `sip`).
                            let before = self.stats().bgp_bindings;
                            let mut found = Vec::new();
                            self.stream_left_deep(plan, None, None, 0, l.clone(), &mut |m| {
                                found.push(m);
                                GO
                            })?;
                            let work = self.stats().bgp_bindings.wrapping_sub(before);
                            let handed = found.len() as u64;
                            // The store lookups it made: one for the first
                            // pattern, one for each solution of a step
                            // before the last (all but the `handed` ones).
                            let lookups = work.saturating_sub(handed).saturating_add(1);
                            *spent = spent
                                .saturating_add(lookups.saturating_mul(LOOKUP_COST))
                                .saturating_add(work);
                            self.bump(|s| {
                                s.join_probe_rows = s.join_probe_rows.wrapping_add(handed)
                            });
                            exhausted = *spent > *budget;
                            for m in found {
                                keep(m)?;
                            }
                        }
                        OptionalRight::Probe(probe) => {
                            probe.for_each_compatible(&l, &|| self.cancelled(), &mut keep)?
                        }
                        OptionalRight::Unset => {}
                    }
                    if exhausted {
                        // About one full evaluation spent on lookups:
                        // evaluate the right side with the same plan and
                        // probe it from now on.
                        if let OptionalRight::Lookup { plan, .. } =
                            std::mem::replace(&mut right, OptionalRight::Unset)
                        {
                            let rows = self.run_bgp(PreparedBgp::Plan(plan), layout);
                            right = OptionalRight::Probe(Probe::new(rows, &hint));
                        }
                    }
                    if matched {
                        GO
                    } else {
                        sink(l)
                    }
                })
            }
            GraphPattern::Minus(a, b) => {
                let lvars = pattern_vars(a, layout);
                let rvars = pattern_vars(b, layout);
                let shared: Vec<usize> = lvars
                    .iter()
                    .copied()
                    .filter(|v| rvars.contains(v))
                    .collect();
                if shared.is_empty() {
                    // No shared variable: MINUS removes nothing.
                    let bound = bound.map(Bound::in_full);
                    return self.stream_pattern(a, layout, bound, sink);
                }
                // The right side, hashed on the shared variables (review
                // sparqlconf#2: this was a scan of it per left solution).
                let mut right: Option<(Vec<Binding>, RowIndex)> = None;
                // As for OPTIONAL, the left side only.
                let bound = bound.map(Bound::below_work);
                self.stream_pattern(a, layout, bound, &mut |l| {
                    let (rows, index) = right.get_or_insert_with(|| {
                        let rows = self.eval_pattern(b, layout);
                        let index = RowIndex::new(&rows, &shared);
                        (rows, index)
                    });
                    if index.removes(rows, &l) {
                        GO
                    } else {
                        sink(l)
                    }
                })
            }
            GraphPattern::Extend(inner, var, expr) => {
                let vi = layout.index[var];
                let bind = Derived {
                    col: vi,
                    expr,
                    layout,
                };
                let mut below = None;
                let bound = self.bound_below_bind(bound, bind, inner, &mut below);
                self.stream_pattern(inner, layout, bound, &mut |mut b| {
                    // As the materializing executor's `BIND`.
                    self.bind_one(&mut b, vi, expr, layout);
                    sink(b)
                })
            }
            GraphPattern::Graph(g, inner) => self.stream_graph(g, inner, layout, bound, sink),
            // A path's pairs are walked in full (their counts), but their
            // copies are handed out one at a time.
            GraphPattern::Path(p) => {
                for ((s, o), k) in self.path_pattern_pairs(p) {
                    let mut b = Binding::unbound(layout.len());
                    if !bind_node(&mut b, &p.subject, s, layout)
                        || !bind_node(&mut b, &p.object, o, layout)
                    {
                        continue;
                    }
                    self.emit_path_copies(b, self.path_copies(k), &mut |m| sink(m))?;
                }
                GO
            }
            GraphPattern::Values(..)
            | GraphPattern::SubSelect(_)
            | GraphPattern::Service { .. } => {
                for b in self.eval_pattern(gp, layout) {
                    sink(b)?;
                }
                GO
            }
        }
    }

    /// Stream a `GRAPH` pattern (see [`eval_graph`](Self::eval_graph)).
    fn stream_graph(
        &self,
        g: &GraphTerm,
        inner: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let Some(named) = self.named else {
            return GO;
        };
        // (The sub-evaluators share the dictionary and the computed terms, all
        // the bound's keys are read from.)
        match g {
            GraphTerm::Iri(iri) => {
                let Some(gid) = self.dict.entity_id(&Term::iri(iri.clone()).dict_key()) else {
                    return GO;
                };
                match named.get(&gid) {
                    Some(gstore) => self
                        .graph_sub_evaluator(gstore, named)
                        .stream_pattern(inner, layout, bound, sink),
                    None => GO,
                }
            }
            GraphTerm::Var(v) => {
                let vi = layout.index[v];
                let bound = bound.map(Bound::in_full);
                for (&gid, gstore) in named {
                    let sub = self.graph_sub_evaluator(gstore, named);
                    sub.stream_pattern(inner, layout, bound, &mut |mut b| {
                        // A solution binding ?g itself must bind it to this
                        // graph (review query#3 / sparqlconf#1).
                        if !self.graph_name_agrees(b[vi], gid, layout.is_pred[vi]) {
                            return GO;
                        }
                        b[vi] = Some(gid);
                        sink(b)
                    })?;
                }
                GO
            }
        }
    }

    /// Stream a group of conjuncts (see [`eval_join`](Self::eval_join)):
    /// the conjuncts are taken in [`join_plan`](Self::join_plan)'s order —
    /// each one evaluated in full, as their sizes decide the order, except
    /// one the store counts exactly, which is evaluated at its turn,
    /// restricted to the values of the conjuncts before it (`sip`) — and
    /// the join then runs depth first. A property path whose end point
    /// another conjunct binds is not evaluated in full but walked from each
    /// bound value (see [`PathJoin`], review sparqlconf#9).
    fn stream_join(
        &self,
        conjuncts: &[&GraphPattern],
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        if let Some(group) = PathJoin::new(conjuncts, layout) {
            return self.stream_path_join(&group, layout, bound, sink);
        }
        let mut plan = self.join_plan(conjuncts, layout);
        let Some((&first, rest)) = plan.order.split_first() else {
            return GO;
        };
        let part = plan.parts[first].take();
        let start =
            self.join_part_rows(part, conjuncts[first], &plan.vars[first], &[], None, layout);
        let mut acc_vars = plan.vars[first].clone();
        let mut probes: Vec<Probe> = Vec::with_capacity(rest.len());
        for &i in rest {
            // A conjunct without a solution: so is the group.
            if start.is_empty() || probes.last().is_some_and(|p| p.rows.is_empty()) {
                return GO;
            }
            let vars = &plan.vars[i];
            let rows = {
                let sources: Vec<&[Binding]> = std::iter::once(start.as_slice())
                    .chain(probes.iter().map(|p| p.rows.as_slice()))
                    .collect();
                let part = plan.parts[i].take();
                self.join_part_rows(part, conjuncts[i], vars, &sources, None, layout)
            };
            let shared: Vec<usize> = acc_vars
                .iter()
                .copied()
                .filter(|v| vars.contains(v))
                .collect();
            probes.push(Probe::new(rows, &shared));
            for &v in vars {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
        }
        self.join_start(start, bound, &mut |b| {
            join_dfs(&probes, b, &|| self.cancelled(), sink)
        })
    }

    /// Join the rows `start` a group of conjuncts starts with, in turn, by
    /// `join`, without those `bound` excludes.
    fn join_start(
        &self,
        start: Vec<Binding>,
        bound: Option<Bound<'_>>,
        join: &mut dyn FnMut(Binding) -> Flow,
    ) -> Flow {
        // Rows left out poll the cancellation check themselves.
        let mut dropped = 0usize;
        for b in start {
            if let Some((bound, id)) = bound.and_then(|x| Some((x, b[x.var()]?))) {
                if !self.bound_admits(bound.key(), id) {
                    dropped += 1;
                    if dropped.is_multiple_of(1024) && self.cancelled() {
                        return STOP;
                    }
                    continue;
                }
            }
            join(b)?;
        }
        GO
    }

    /// Set up the right side `b` of a streamed OPTIONAL whose left side
    /// binds `avars` (`hint`: the variables they share): a BGP whose plan
    /// is left-deep, without a mixed variable, and starts with a pattern
    /// whose subject or object is in `avars` is looked up per left
    /// solution (`sip`), until the lookups have cost about one full
    /// evaluation ([`lookup_budget`](Self::lookup_budget)); any other right
    /// side is evaluated in full.
    fn optional_right(
        &self,
        b: &GraphPattern,
        avars: &[usize],
        hint: &[usize],
        layout: &VarLayout,
    ) -> OptionalRight {
        let GraphPattern::Bgp(tps) = b else {
            return OptionalRight::Probe(Probe::new(self.eval_pattern(b, layout), hint));
        };
        if !sip::active() {
            return OptionalRight::Probe(Probe::new(self.eval_pattern(b, layout), hint));
        }
        // Prepared as a restricted BGP: a plan that cannot depend on the
        // candidate sets skips the VS-tree refinement, which only drops
        // values no solution has.
        let prepared = self.prepare_bgp_for(tps, layout, &HashMap::new(), true);
        let first = match &prepared {
            PreparedBgp::Plan(p)
                if p.exec.tree.is_none() && mixed_slots(&p.plans, layout).is_empty() =>
            {
                p.exec.order.first().map(|&i| (p, &p.plans[i]))
            }
            _ => None,
        };
        let seeded = |slot: &Slot| matches!(slot, Slot::Var(v) if avars.contains(v));
        let budget = match first {
            Some((p, first)) if seeded(&first.s) || seeded(&first.o) => match sip::mode() {
                sip::SipMode::Always => u64::MAX,
                _ => self.lookup_budget(first, &p.cands, p.exec.order.len()),
            },
            _ => return OptionalRight::Probe(Probe::new(self.run_bgp(prepared, layout), hint)),
        };
        match prepared {
            PreparedBgp::Plan(plan) => OptionalRight::Lookup {
                plan,
                spent: 0,
                budget,
            },
            prepared => OptionalRight::Probe(Probe::new(self.run_bgp(prepared, layout), hint)),
        }
    }

    /// About the work of one full evaluation of a right side whose
    /// left-deep plan of `patterns` patterns starts with `first` (an end of
    /// it bound by the left side; `cands`: the plan's candidate sets), in
    /// the units the lookups are charged in (posting-list entries, a lookup
    /// `LOOKUP_COST`), counting only what that evaluation surely does:
    ///
    /// - its first step reads the triples `first` matches with its own
    ///   constants (exact counts, contract C1 of [`TripleSource`]; the
    ///   predicate's count when only the predicate is constant, the store's
    ///   count when nothing is). A constant end counts: the full evaluation
    ///   of `?m :kind :rare` reads the subjects of `:rare`, not every
    ///   `:kind` triple;
    /// - its second step looks up each solution of the first
    ///   ([`first_step_solutions`]).
    ///
    /// Later steps are not counted, so this stays below the full
    /// evaluation's work (unless candidate sets from the other patterns let
    /// its first step read fewer triples): the per-solution lookups stop
    /// before they cost much more than evaluating in full.
    fn lookup_budget(&self, first: &PatPlan, cands: &Candidates, patterns: usize) -> u64 {
        let reads = match (&first.s, &first.p, &first.o) {
            (Slot::Const(s), Slot::Const(p), _) => self.store.count_o_by_sp(*s, *p),
            (_, Slot::Const(p), Slot::Const(o)) => self.store.count_s_by_po(*p, *o),
            (_, Slot::Const(p), _) => self.store.pred_card(*p) as u64,
            (Slot::Const(s), _, _) => self.store.count_po_by_s(*s),
            (_, _, Slot::Const(o)) => self.store.count_ps_by_o(*o),
            _ => self.store.triple_count(),
        };
        if patterns < 2 {
            return reads;
        }
        let lookups = first_step_solutions(first, cands, reads);
        reads.saturating_add(lookups.saturating_mul(LOOKUP_COST))
    }

    /// [`eval_path_join`](Self::eval_path_join), depth first: the first
    /// part's solutions stream through the other parts in the same
    /// [`PathJoin::order_from`] — a part evaluated on its own as a hash-indexed
    /// [`Probe`], a bind-joined path walked from the end point each solution
    /// binds — so the solutions come in the materializing executor's order.
    fn stream_path_join(
        &self,
        group: &PathJoin<'_>,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let (mut rows, steps) = self.path_join_plan(group, layout);
        let Some((&first, rest)) = steps.split_first() else {
            return GO;
        };
        let mut part_rows = |i: usize| {
            rows[i]
                .take()
                .unwrap_or_else(|| self.eval_pattern(&group.parts[i], layout))
        };
        let start = part_rows(first.part());
        let mut acc_vars = group.vars[first.part()].clone();
        let mut probes = Vec::with_capacity(rest.len());
        for &step in rest {
            let i = step.part();
            probes.push(match step {
                PathJoinStep::Rows(_) => {
                    let shared: Vec<usize> = acc_vars
                        .iter()
                        .copied()
                        .filter(|v| group.vars[i].contains(v))
                        .collect();
                    JoinProbe::Rows(Probe::new(part_rows(i), &shared))
                }
                PathJoinStep::Bound(_) => {
                    let GraphPattern::Path(p) = group.parts[i].as_ref() else {
                        unreachable!("only a path is joined from its bound end point");
                    };
                    JoinProbe::Path(p, std::cell::RefCell::default())
                }
            });
            for &v in &group.vars[i] {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
        }
        self.join_start(start, bound, &mut |b| {
            self.path_join_dfs(&probes, layout, b, sink)
        })
    }

    /// Join `b` with each step of a [`PathJoin`] in turn, depth first (as
    /// [`join_dfs`] does for plain probes); a path pair reached by several
    /// routes continues once per copy ([`path_copies`](Self::path_copies)).
    pub(super) fn path_join_dfs(
        &self,
        probes: &[JoinProbe<'_>],
        layout: &VarLayout,
        b: Binding,
        sink: &mut Sink<'_>,
    ) -> Flow {
        match probes.split_first() {
            None => sink(b),
            Some((JoinProbe::Rows(probe), rest)) => {
                probe.for_each_compatible(&b, &|| self.cancelled(), &mut |m| {
                    self.path_join_dfs(rest, layout, m, sink)
                })
            }
            Some((JoinProbe::Path(p, cache), rest)) => {
                if self.cancelled() {
                    return STOP;
                }
                let pairs = self.bound_path_pairs(p, &b, layout, &mut cache.borrow_mut());
                for &(pair, k) in pairs.iter() {
                    if let Some(m) = extend_by_path(&b, p, pair, layout) {
                        self.emit_path_copies(m, self.path_copies(k), &mut |m| {
                            self.path_join_dfs(rest, layout, m, sink)
                        })?;
                    }
                }
                GO
            }
        }
    }

    /// Hand `n` copies of path solution `b` to `next`, one at a time: each
    /// past the first is charged to the query's budget
    /// ([`charge_path_duplicates`](Self::charge_path_duplicates)) just
    /// before it is handed out, so a consumer that stops early pays for
    /// what it took. `STOP` once the budget is spent or the query is
    /// cancelled.
    fn emit_path_copies(&self, b: Binding, n: u64, next: &mut dyn FnMut(Binding) -> Flow) -> Flow {
        for i in 1..n {
            next(b.clone())?;
            if (i % 4096 == 0 && self.cancelled()) || !self.charge_path_duplicates(1) {
                return STOP;
            }
        }
        next(b)
    }

    /// The probes of `group`, the right side of an OPTIONAL
    /// ([`bound_right`](Self::bound_right)), for joining solutions that bind
    /// (some of) `seed`: the parts evaluated on their own as hash-indexed
    /// [`Probe`]s, the paths walked from the end point each solution binds,
    /// in [`PathJoin::order_from`] — the same for both executors.
    pub(super) fn path_join_probes<'g>(
        &self,
        group: &'g PathJoin<'_>,
        seed: &[usize],
        layout: &VarLayout,
    ) -> Vec<JoinProbe<'g>> {
        let (mut rows, steps) = self.path_join_plan_from(group, seed, layout);
        let mut acc_vars = seed.to_vec();
        let mut probes = Vec::with_capacity(steps.len());
        for step in steps {
            let i = step.part();
            probes.push(match step {
                PathJoinStep::Rows(_) => {
                    let shared: Vec<usize> = acc_vars
                        .iter()
                        .copied()
                        .filter(|v| group.vars[i].contains(v))
                        .collect();
                    let part = rows[i]
                        .take()
                        .unwrap_or_else(|| self.eval_pattern(&group.parts[i], layout));
                    JoinProbe::Rows(Probe::new(part, &shared))
                }
                PathJoinStep::Bound(_) => {
                    let GraphPattern::Path(p) = group.parts[i].as_ref() else {
                        unreachable!("only a path is joined from its bound end point");
                    };
                    JoinProbe::Path(p, std::cell::RefCell::default())
                }
            });
            for &v in &group.vars[i] {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
        }
        probes
    }

    /// Stream a BGP with the plan [`eval_bgp_constrained`](Self::eval_bgp_constrained)
    /// would use.
    fn stream_bgp(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        self.stream_prepared_bgp(
            self.prepare_bgp(tps, layout, str_constraints),
            layout,
            None,
            bound,
            sink,
        )
    }

    /// Stream a prepared BGP as [`run_bgp_with`](Self::run_bgp_with) runs
    /// it: the conjuncts `filter` pushes into it are checked as soon as
    /// their variables are bound, before going deeper (`filter_push`), and so
    /// is `bound` ([`key_bound`](super::key_bound)).
    pub(super) fn stream_prepared_bgp(
        &self,
        prepared: PreparedBgp,
        layout: &VarLayout,
        filter: Option<&BgpFilter<'_>>,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        match prepared {
            PreparedBgp::Empty => GO,
            PreparedBgp::Identity => {
                let identity = Binding::unbound(layout.len());
                if filter.is_some_and(|f| !self.all_pushed_hold(f, &identity, layout)) {
                    return GO;
                }
                sink(identity)
            }
            PreparedBgp::Plan(mut p) => {
                // A mixed variable in predicate position: the left-deep order
                // with id translation, as `eval_bgp_constrained` runs it.
                // Nothing is pushed into such a BGP, and no bound checked.
                let mixed = mixed_slots(&p.plans, layout);
                if !mixed.is_empty() {
                    let mut caches = MixedCaches::default();
                    let start = Binding::unbound(layout.len());
                    // (`filter_push` leaves a FILTER over such a BGP whole;
                    // were a conjunct pushed, it is checked here.)
                    if let Some(f) = filter.filter(|f| !f.is_inert()) {
                        return self.stream_mixed(&p, &mixed, &mut caches, 0, start, &mut |b| {
                            if self.all_pushed_hold(f, &b, layout) {
                                sink(b)
                            } else {
                                GO
                            }
                        });
                    }
                    return self.stream_mixed(&p, &mixed, &mut caches, 0, start, sink);
                }
                let sched = filter
                    .filter(|f| !f.is_inert())
                    .map(|f| f.schedule(&p.plans, &p.exec, &p.known, layout));
                match &p.exec.tree {
                    Some(tree) => {
                        self.stream_join_tree(tree, &p, sched.as_ref(), bound, layout, sink)
                    }
                    None => {
                        let sched = sched.as_ref();
                        let tried = self.best_first(&mut p, layout, filter, sched, bound, sink);
                        if let ControlFlow::Break(flow) = tried {
                            return flow;
                        }
                        let bound = bound.and_then(|b| b.in_steps(&p));
                        let start = Binding::unbound(layout.len());
                        self.stream_left_deep(&p, sched, bound, 0, start, sink)
                    }
                }
            }
        }
    }

    /// [`eval_mixed_pipeline`](Self::eval_mixed_pipeline), depth first:
    /// extend `binding` by the `depth`-th pattern of the left-deep order,
    /// translating the mixed variables' ids between the two dictionaries.
    fn stream_mixed(
        &self,
        p: &BgpPlan,
        mixed: &[(usize, usize)],
        caches: &mut MixedCaches,
        depth: usize,
        mut binding: Binding,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let Some(&pi) = p.exec.order.get(depth) else {
            mixed_clear(&mut binding, mixed);
            return sink(binding);
        };
        if self.cancelled() {
            return STOP;
        }
        let plan = &p.plans[pi];
        if !self.mixed_enter(&mut binding, plan, mixed, caches) {
            return GO;
        }
        let mut fresh = Vec::new();
        self.extend(&binding, plan, &p.cands, p.members_of(pi), &mut fresh);
        for mut nb in fresh {
            if self.mixed_leave(&mut nb, mixed, caches) {
                self.stream_mixed(p, mixed, caches, depth + 1, nb, sink)?;
            }
        }
        GO
    }

    /// The left-deep pipeline, depth first: extend `binding` by the
    /// `depth`-th pattern of the plan, one candidate at a time, checking
    /// the FILTER conjuncts `sched` places after that step before going
    /// deeper, and `bound` on the triples of the step it names.
    pub(super) fn stream_left_deep(
        &self,
        p: &BgpPlan,
        sched: Option<&Schedule<'_>>,
        bound: Option<StepBound<'_>>,
        depth: usize,
        binding: Binding,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let Some(&pi) = p.exec.order.get(depth) else {
            return sink(binding);
        };
        // (An attempt of `best_first` pays for a look-up here, and for each row
        // below; for the first step's it has.)
        if self.cancelled() || (depth > 0 && self.overspent_by_lookup()) {
            return STOP;
        }
        let plan = &p.plans[pi];
        // As `extend`: the candidate sets are looked up once, and the scan
        // hands out candidates only. It is lazy: it stops where the sink
        // stops (or a cancel).
        let sets = p.end_sets(pi);
        let checks = sched.map_or(&[][..], |s| s.at_step(depth));
        // The bound is checked after the conjuncts of the same step: those cost
        // no more than without a bound, and a row they drop needs no key.
        // (A triple it excludes is one the scan handed out: the scan's own
        // poll sees it.)
        let here = bound.filter(|b| b.depth == depth);
        let excluded = |s, o| here.is_some_and(|b| !self.bound_admits(b.key, b.value(s, o)));
        // Rows a pushed conjunct drops do not reach the next step's
        // cancellation check: they poll it themselves (as the scan does
        // at every `SCAN_POLL`-th triple it looks at).
        let mut dropped = 0usize;
        // `STOP` when the sink stopped or a cancel cut the scan short.
        let wanted = self.wanted();
        self.scan_candidates(&binding, plan, &sets, wanted, &mut |s, pr, o| {
            if checks.is_empty() && excluded(s, o) {
                return GO;
            }
            let mut nb = binding.clone();
            if unify(&mut nb, &plan.s, s)
                && unify(&mut nb, &plan.p, pr)
                && unify(&mut nb, &plan.o, o)
            {
                self.note_bindings(1);
                if self.overspent(value_sets::ROW) {
                    return STOP;
                }
                if let Some(sched) = sched.filter(|_| !checks.is_empty()) {
                    if !self.pushed_hold(sched, checks.iter().copied(), &nb) {
                        dropped += 1;
                        if dropped.is_multiple_of(1024) && self.cancelled() {
                            return STOP;
                        }
                        return GO;
                    }
                    if excluded(s, o) {
                        return GO;
                    }
                }
                self.stream_left_deep(p, sched, bound, depth + 1, nb, sink)?;
            }
            GO
        })
    }

    /// A bushy plan (see [`eval_join_tree`](Self::eval_join_tree)): stream
    /// the left operand, probe the right one, materialized on first use.
    /// The FILTER conjuncts `sched` places at a node are checked on its
    /// rows before they go on (`filter_push`), as `eval_join_tree` does;
    /// `bound` is checked at the leaf or the join of the streamed path that
    /// brings its variable.
    pub(super) fn stream_join_tree(
        &self,
        tree: &JoinTree,
        p: &BgpPlan,
        sched: Option<&Schedule<'_>>,
        bound: Option<Bound<'_>>,
        layout: &VarLayout,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let mask = filter_push::tree_mask(tree);
        let checks = sched.filter(|s| s.checks_node(mask));
        match tree {
            JoinTree::Leaf(i) => {
                if self.cancelled() {
                    return STOP;
                }
                let plan = &p.plans[*i];
                let empty = Binding::unbound(layout.len());
                let sets = p.end_sets(*i);
                // (After the conjuncts, as in `stream_left_deep`.)
                let here = bound.and_then(|b| b.at_leaf(plan));
                let excluded =
                    |s, o| here.is_some_and(|b| !self.bound_admits(b.key, b.value(s, o)));
                // Rows a pushed conjunct drops poll the cancellation
                // check themselves (the sink polls the others).
                let mut dropped = 0usize;
                let wanted = self.wanted();
                self.scan_candidates(&empty, plan, &sets, wanted, &mut |s, pr, o| {
                    if checks.is_none() && excluded(s, o) {
                        return GO;
                    }
                    let mut nb = empty.clone();
                    if unify(&mut nb, &plan.s, s)
                        && unify(&mut nb, &plan.p, pr)
                        && unify(&mut nb, &plan.o, o)
                    {
                        self.note_bindings(1);
                        if let Some(sched) = checks {
                            if !self.node_holds(sched, mask, &nb) {
                                dropped += 1;
                                if dropped.is_multiple_of(1024) && self.cancelled() {
                                    return STOP;
                                }
                                return GO;
                            }
                            if excluded(s, o) {
                                return GO;
                            }
                        }
                        sink(nb)?;
                    }
                    GO
                })
            }
            JoinTree::Join(l, r) => {
                let lv = tree_vars(l, &p.plans);
                let shared: Vec<usize> = tree_vars(r, &p.plans)
                    .into_iter()
                    .filter(|v| lv.contains(v))
                    .collect();
                let (below, here) = match bound {
                    Some(b) if lv.contains(&b.var()) => (Some(b.below_work()), None),
                    Some(b) => (None, b.at_join().map(|key| (key, b.var()))),
                    None => (None, None),
                };
                let mut right: Option<Probe> = None;
                self.stream_join_tree(l, p, sched, below, layout, &mut |lb| {
                    let probe = right.get_or_insert_with(|| {
                        Probe::new(self.eval_join_tree(r, p, layout, sched).0, &shared)
                    });
                    probe.for_each_compatible(&lb, &|| self.cancelled(), &mut |m| {
                        self.note_bindings(1);
                        let within = |(key, var): (_, usize)| {
                            m[var].is_none_or(|id| self.bound_admits(key, id))
                        };
                        if checks.is_none_or(|s| self.node_holds(s, mask, &m))
                            && here.is_none_or(within)
                        {
                            return sink(m);
                        }
                        GO
                    })
                })
            }
        }
    }

    // ---- SELECT / CONSTRUCT with LIMIT -----------------------------------

    /// The fast paths of a SELECT without grouping, aggregates or graph
    /// functions: with `LIMIT` and no `ORDER BY`, stream and stop after
    /// OFFSET+LIMIT (distinct) rows; with `ORDER BY` and `LIMIT`, DP-B or the
    /// bounded heap. Returns a prefix of the projected rows the full path
    /// would produce (before DISTINCT/OFFSET/LIMIT), long enough for them —
    /// or `None` when no fast path applies.
    pub(super) fn select_fast_path(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
        result_vars: &[String],
    ) -> Result<Option<Vec<Binding>>> {
        let Some(limit) = q.limit.or_else(forced_limit) else {
            return Ok(None);
        };
        let k = q.offset.unwrap_or(0).saturating_add(limit);
        if q.order_by.is_empty() {
            if !self.topk.early_termination {
                return Ok(None);
            }
            self.bump(|s| s.streamed += 1);
            let _first = self.wanting(Some(k));
            let mut rows = Vec::new();
            let mut seen = HashSet::new();
            let mut failed = None;
            // The SELECT expressions extend each solution left to right, as
            // in the full path (review query#6 / sparqlconf#6).
            let exprs = OrderCtx::new(layout, &q.order_by, Some(&q.projection));
            if k > 0 {
                let _ = self.stream_pattern(pattern, layout, None, &mut |mut b| {
                    self.order_extend(&exprs, &mut b);
                    match self.project_items(&b, &exprs.full, layout.len(), q, result_vars) {
                        Ok(row) => {
                            if !q.distinct || seen.insert(row.clone()) {
                                rows.push(row);
                            }
                            if rows.len() >= k {
                                STOP
                            } else {
                                GO
                            }
                        }
                        Err(e) => {
                            failed = Some(e);
                            STOP
                        }
                    }
                });
            }
            self.check_cancel()?;
            return match failed {
                Some(e) => Err(e),
                None => Ok(Some(rows)),
            };
        }
        if !self.topk.bounded_heap && self.topk.dpb == DpbMode::Off {
            return Ok(None);
        }
        let ctx = OrderCtx::new(layout, &q.order_by, Some(&q.projection));
        if k == 0 {
            return Ok(Some(Vec::new()));
        }
        if self.topk.dpb != DpbMode::Off {
            if let Some(sols) = self.dpb_top_k(q, pattern, layout, &ctx, result_vars, k)? {
                self.bump(|s| s.dpb_topk += 1);
                return sols
                    .iter()
                    .map(|b| self.project_items(b, &ctx.full, layout.len(), q, result_vars))
                    .collect::<Result<Vec<_>>>()
                    .map(Some);
            }
        }
        if !self.topk.bounded_heap {
            return Ok(None);
        }
        self.bump(|s| s.heap_topk += 1);
        let rows = if q.distinct {
            self.heap_top_k_distinct(q, pattern, layout, &ctx, result_vars, k)?
        } else {
            let best = self.heap_top_k(pattern, layout, &ctx, k, true);
            self.check_cancel()?;
            best.iter()
                .map(|b| self.project_items(b, &ctx.full, layout.len(), q, result_vars))
                .collect::<Result<Vec<_>>>()?
        };
        Ok(Some(rows))
    }

    /// The CONSTRUCT counterpart of [`select_fast_path`](Self::select_fast_path):
    /// the first (or, with `ORDER BY`, the best) OFFSET+LIMIT solutions, in
    /// order, or `None` when no fast path applies.
    pub(super) fn construct_fast_path(
        &self,
        c: &ConstructQuery,
        layout: &VarLayout,
    ) -> Result<Option<Vec<Binding>>> {
        let Some(limit) = c.limit.or_else(forced_limit) else {
            return Ok(None);
        };
        let k = c.offset.unwrap_or(0).saturating_add(limit);
        if c.order_by.is_empty() {
            if !self.topk.early_termination {
                return Ok(None);
            }
            return Ok(Some(self.first_solutions(&c.pattern, layout, k)));
        }
        if !self.topk.bounded_heap {
            return Ok(None);
        }
        if k == 0 {
            return Ok(Some(Vec::new()));
        }
        self.bump(|s| s.heap_topk += 1);
        let ctx = OrderCtx::new(layout, &c.order_by, None);
        Ok(Some(self.heap_top_k(&c.pattern, layout, &ctx, k, false)))
    }

    /// Extend a WHERE solution with the SELECT-expression columns the full
    /// path adds before sorting (see [`OrderCtx`]).
    fn order_extend(&self, ctx: &OrderCtx<'_>, b: &mut Binding) {
        // One solution, one identity for `BNODE(str)` (as the full path
        // gives each solution in its SELECT-expression passes).
        let _solution = self.ctx.solution_scope();
        for (e, lay) in &ctx.aliases {
            // The full path evaluates the expression before its column
            // exists; an unbound column reads the same (and a reference to
            // the alias itself cannot index past the end).
            b.push(None);
            let v = self.eval_id(e, b, lay);
            if let Some(slot) = b.last_mut() {
                *slot = v;
            }
        }
    }

    /// The sort key of an (extended) solution: one [`order_key_tuple`] per
    /// `ORDER BY` condition, descending ones reversed — compared
    /// lexicographically, as [`sort_solutions`](Self::sort_solutions) does.
    fn sort_key(
        &self,
        order_by: &[OrderCondition],
        b: &Binding,
        layout: &VarLayout,
    ) -> Vec<Dir<OrderKey>> {
        order_by
            .iter()
            .map(|cond| {
                let k = order_key_tuple(&self.eval_value(&cond.expr, b, layout));
                if cond.descending {
                    Dir::Desc(Reverse(k))
                } else {
                    Dir::Asc(k)
                }
            })
            .collect()
    }

    /// The `k` best solutions of `pattern` by `ctx`'s keys, ties in solution
    /// order, best first — the first `k` of the full path's stable sort.
    /// `best_first`: the pattern may be evaluated from the best values of the
    /// first key on (module `best_first`).
    fn heap_top_k(
        &self,
        pattern: &GraphPattern,
        layout: &VarLayout,
        ctx: &OrderCtx<'_>,
        k: usize,
        best_first: bool,
    ) -> Vec<Binding> {
        // Keys without effects are computed lazily: a later key only while
        // the earlier ones tie with the worst solution kept (module
        // `aggregate`), and bound the pattern once the heap is full (module
        // `key_bound`). Any other key is computed for every solution.
        if ctx.order_by.iter().all(|o| self.expr_is_skippable(&o.expr)) {
            let mut top = self.top_rows(k, ctx.order_by, &ctx.full, false);
            let seek = Seek {
                k,
                descending: ctx.order_by.first().is_some_and(|o| o.descending),
                one_key: ctx.order_by.len() == 1,
            };
            let seek = best_first.then_some(&seek);
            self.stream_bounded(pattern, layout, ctx, true, seek, &mut |row| {
                let (mut b, worst) = match row {
                    ToHeap::Row(b, worst) => (b, worst),
                    ToHeap::StartOver => {
                        top.clear();
                        return GO;
                    }
                };
                self.order_extend(ctx, &mut b);
                let kept = self.push_top(&mut top, b, &ctx.full);
                if let Some(worst) = worst {
                    worst.follow(kept, || top.worst_first_key());
                }
                GO
            });
            return top.into_rows();
        }
        let mut heap = BinaryHeap::with_capacity(k.min(1024) + 1);
        let mut seq = 0u64;
        let _ = self.stream_pattern(pattern, layout, None, &mut |mut b| {
            self.order_extend(ctx, &mut b);
            let entry = Ranked {
                key: self.sort_key(ctx.order_by, &b, &ctx.full),
                seq,
                item: b,
            };
            seq += 1;
            if heap.len() < k {
                heap.push(entry);
            } else if let Some(mut worst) = heap.peek_mut() {
                if entry < *worst {
                    *worst = entry;
                }
            }
            GO
        });
        heap.into_sorted_vec().into_iter().map(|r| r.item).collect()
    }

    /// Stream the solutions of `pattern` to `sink`, the filling of a heap
    /// ordered by `ctx`'s keys, with the bound that follows the heap `sink`
    /// fills ([`key_bound`](super::key_bound)): solutions it excludes are left
    /// out. No bound — every solution arrives — where that module's
    /// conditions do not hold or, without `allowed`, a condition of the caller.
    /// With `seek`, what the heap keeps, the solutions may come from the best
    /// ones on (module `best_first`).
    fn stream_bounded(
        &self,
        pattern: &GraphPattern,
        layout: &VarLayout,
        ctx: &OrderCtx<'_>,
        allowed: bool,
        seek: Option<&Seek>,
        sink: &mut dyn FnMut(ToHeap<'_>) -> Flow,
    ) {
        let root = allowed
            .then(|| self.heap_bound_root(ctx.order_by, &ctx.aliases, &ctx.full, layout.len()))
            .flatten();
        let (Some((var, derived)), Some(first)) = (root, ctx.order_by.first()) else {
            let _ = self.stream_pattern(pattern, layout, None, &mut |b| sink(ToHeap::Row(b, None)));
            return;
        };
        let worst = HeapBound::new(first, &ctx.full);
        let key = KeyBound::new(&worst, var, derived);
        let mut bound = Bound::new(&key);
        if let Some(seek) = seek {
            bound = bound.seeking(seek);
        }
        let mut restarts = 0;
        let _ = self.stream_pattern(pattern, layout, Some(bound), &mut |b| {
            if worst.starts_over(&mut restarts) {
                sink(ToHeap::StartOver)?;
            }
            sink(ToHeap::Row(b, Some(&worst)))
        });
        if worst.starts_over(&mut restarts) {
            let _ = sink(ToHeap::StartOver);
        }
        let (checked, dropped) = worst.counts();
        self.bump(|s| {
            s.bound_checked = s.bound_checked.wrapping_add(checked);
            s.bound_dropped = s.bound_dropped.wrapping_add(dropped);
        });
    }

    /// `SELECT DISTINCT … ORDER BY … LIMIT`: the `k` best distinct projected
    /// rows, each ranked by its best occurrence (key, then solution order),
    /// best first — what sorting, projecting and de-duplicating every
    /// solution and keeping `k` rows gives.
    fn heap_top_k_distinct(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
        ctx: &OrderCtx<'_>,
        result_vars: &[String],
        k: usize,
    ) -> Result<Vec<Binding>> {
        // best: (key, seq) → row, at most k entries; rank: row → its entry.
        let mut best = BTreeMap::new();
        let mut rank = HashMap::new();
        let mut seq = 0u64;
        let mut failed = None;
        // Every solution is projected here, so what the projection evaluates
        // must be skippable too for the heap to bound the pattern.
        let skippable = match &q.projection {
            Projection::All => true,
            Projection::Items(items) => items.iter().all(|it| match it {
                SelectItem::Expr(e, _) => self.expr_is_skippable(e),
                SelectItem::Var(_) => true,
            }),
        };
        self.stream_bounded(pattern, layout, ctx, skippable, None, &mut |row| {
            // (Nothing is void without a `seek`.)
            let ToHeap::Row(mut b, worst) = row else {
                return GO;
            };
            self.order_extend(ctx, &mut b);
            let key = std::rc::Rc::new(self.sort_key(ctx.order_by, &b, &ctx.full));
            let row = match self.project_items(&b, &ctx.full, layout.len(), q, result_vars) {
                Ok(row) => row,
                Err(e) => {
                    failed = Some(e);
                    return STOP;
                }
            };
            let this = (key, seq);
            seq += 1;
            let better = match rank.get(&row) {
                // A later occurrence only matters with a strictly better key.
                Some(old) if this < *old => {
                    best.remove(old);
                    true
                }
                Some(_) => false,
                None if best.len() < k => true,
                None => match best.last_entry() {
                    Some(entry) if this < *entry.key() => {
                        let evicted = entry.remove();
                        rank.remove(&evicted);
                        true
                    }
                    _ => false,
                },
            };
            if better {
                best.insert(this.clone(), row.clone());
                rank.insert(row, this);
            }
            if let Some(worst) = worst {
                worst.follow(better, || {
                    let ((key, _), _) = best.last_key_value().filter(|_| best.len() >= k)?;
                    let (Dir::Asc(first) | Dir::Desc(Reverse(first))) = key.first()?;
                    Some(first)
                });
            }
            GO
        });
        self.check_cancel()?;
        if let Some(e) = failed {
            return Err(e);
        }
        Ok(best.into_values().collect())
    }

    // ---- DP-B ------------------------------------------------------------

    /// DP-B Top-K (see the module docs): the matches of a tree-shaped BGP
    /// with the best first `ORDER BY` key — all those tied with the `k`-th —
    /// extended and sorted as the full path sorts. `None` when the query is
    /// outside what DP-B handles (the caller falls back to the heap).
    fn dpb_top_k(
        &self,
        q: &SelectQuery,
        pattern: &GraphPattern,
        layout: &VarLayout,
        ctx: &OrderCtx<'_>,
        result_vars: &[String],
        k: usize,
    ) -> Result<Option<Vec<Binding>>> {
        let (filters, tps): (&[Expr], &[TriplePattern]) = match pattern {
            GraphPattern::Bgp(tps) => (&[], tps),
            GraphPattern::Filter(fs, inner) => match inner.as_ref() {
                GraphPattern::Bgp(tps) => (fs, tps),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(cond) = ctx.order_by.first() else {
            return Ok(None);
        };
        let Some(lin) = linear_key(&cond.expr, layout) else {
            return Ok(None);
        };
        if lin.coef.values().all(|&c| c == 0) {
            return Ok(None); // a constant key: every match ties
        }
        let sign: i128 = if cond.descending { -1 } else { 1 };
        let mut plans = Vec::with_capacity(tps.len());
        for tp in tps {
            match self.compile_pattern(tp, layout) {
                Some(p) => plans.push(p),
                None => return Ok(None),
            }
        }
        // A mixed variable (predicate and subject/object, see
        // `VarLayout::pred_alias`) links two slots in different id spaces,
        // which the DP-B tree cannot express: take the heap path.
        if !mixed_slots(&plans, layout).is_empty() {
            return Ok(None);
        }
        let Some(shape) = DpbShape::analyze(&plans, &lin) else {
            return Ok(None);
        };
        let Some(tree) = self.dpb_build(&plans, &shape, &lin, sign, layout.len()) else {
            return Ok(None);
        };
        self.check_cancel()?;

        // Pull matches in score order until k (distinct) rows are in, then
        // all matches tied with the k-th: a prefix of the sorted sequence.
        let cap = k.saturating_mul(8).saturating_add(10_000);
        let mut en = DpbEnum::new(&tree, self.cancel.as_deref());
        let mut out: Vec<Binding> = Vec::new();
        let mut counted = 0usize;
        let mut theta: Option<i128> = None;
        let mut seen = HashSet::new();
        let mut pulled = 0usize;
        let root = en.root();
        while !self.cancelled() {
            let Some(cost) = en.fr_get(root, pulled) else {
                break;
            };
            if theta.is_some_and(|t| cost > t) {
                break;
            }
            pulled += 1;
            if pulled > cap {
                self.bump(|s| s.dpb_matches += pulled as u64);
                return Ok(None);
            }
            let mut b = Binding::unbound(layout.len());
            en.fill_fr(root, pulled - 1, &mut b);
            if !filters
                .iter()
                .all(|f| self.eval_ebv(f, &b, layout) == Some(true))
            {
                continue;
            }
            self.order_extend(ctx, &mut b);
            if q.distinct {
                if seen.insert(self.project_items(&b, &ctx.full, layout.len(), q, result_vars)?) {
                    counted += 1;
                }
            } else {
                counted += 1;
            }
            out.push(b);
            if theta.is_none() && counted >= k {
                theta = Some(cost);
            }
        }
        self.bump(|s| s.dpb_matches += pulled as u64);
        self.check_cancel()?;

        // Order as the full path: by the keys, ties by the position of the
        // match in the BGP's solution sequence.
        // The plan the executors run: with the estimates of the FILTER
        // conjuncts pushed into the BGP (`filter_push`). Not cut to the
        // FILTER's values (`value_sets`): the positions count in the lists of
        // the whole patterns.
        let (bf, cons) = self.direct_bgp_filter(filters, tps, layout);
        let PreparedBgp::Plan(bgp) = self.prepare_bgp_est(tps, layout, &cons, &bf.estimates, false)
        else {
            return Ok(None);
        };
        let Some(positions) = self.solution_positions(&bgp, &out, layout.len()) else {
            return Ok(None);
        };
        let keys: Vec<_> = out
            .iter()
            .map(|b| self.sort_key(ctx.order_by, b, &ctx.full))
            .collect();
        let mut perm: Vec<usize> = (0..out.len()).collect();
        perm.sort_by(|&x, &y| {
            keys[x]
                .cmp(&keys[y])
                .then_with(|| positions[x].cmp(&positions[y]))
        });
        let mut slots: Vec<Option<Binding>> = out.into_iter().map(Some).collect();
        Ok(Some(perm.iter().filter_map(|&i| slots[i].take()).collect()))
    }

    /// The position of each BGP solution in the order the executor produces
    /// them, as a vector compared lexicographically: per left-deep step (or
    /// per leaf of a bushy plan, in tree order) the index of the solution's
    /// triple in that step's candidate list. `None` if a triple is missing
    /// from its list (not a solution of the plan).
    fn solution_positions(
        &self,
        bgp: &BgpPlan,
        sols: &[Binding],
        width: usize,
    ) -> Option<Vec<Vec<u32>>> {
        // The steps, each with the variables bound before it.
        let steps: Vec<(usize, HashSet<usize>)> = match &bgp.exec.tree {
            Some(tree) => {
                let mut leaves = Vec::new();
                tree_leaves(tree, &mut leaves);
                leaves.into_iter().map(|i| (i, HashSet::new())).collect()
            }
            None => {
                let mut bound = HashSet::new();
                let mut steps = Vec::new();
                for &i in &bgp.exec.order {
                    steps.push((i, bound.clone()));
                    bound.extend(optimizer::plan_vars(&bgp.plans[i]));
                }
                steps
            }
        };
        type Lookup = (usize, Option<u32>, Option<u32>, Option<u32>);
        let known = |slot: &Slot, b: &Binding, bound: &HashSet<usize>| match slot {
            Slot::Const(c) => Some(*c),
            Slot::Var(v) if bound.contains(v) => b[*v],
            Slot::Var(_) => None,
        };
        let value = |slot: &Slot, b: &Binding| match slot {
            Slot::Const(c) => Some(*c),
            Slot::Var(v) => b[*v],
        };
        // Which triples each candidate list must place.
        let mut needs: HashMap<Lookup, HashMap<IdTriple3, u32>> = HashMap::new();
        let mut per_sol: Vec<Vec<(Lookup, IdTriple3)>> = Vec::with_capacity(sols.len());
        for b in sols {
            let mut keys = Vec::with_capacity(steps.len());
            for (t, (pi, bound)) in steps.iter().enumerate() {
                let plan = &bgp.plans[*pi];
                let triple = (value(&plan.s, b)?, value(&plan.p, b)?, value(&plan.o, b)?);
                let lookup = (
                    t,
                    known(&plan.s, b, bound),
                    known(&plan.p, b, bound),
                    known(&plan.o, b, bound),
                );
                needs.entry(lookup).or_default().insert(triple, u32::MAX);
                keys.push((lookup, triple));
            }
            per_sol.push(keys);
        }
        for (lookup, wanted) in needs.iter_mut() {
            let (t, ks, kp, ko) = *lookup;
            let plan = &bgp.plans[steps[t].0];
            let mut probe = Binding::unbound(width);
            for (slot, known) in [(&plan.s, ks), (&plan.p, kp), (&plan.o, ko)] {
                if let (Slot::Var(v), Some(id)) = (slot, known) {
                    probe[*v] = Some(id);
                }
            }
            for (i, triple) in self.candidate_triples(&probe, plan).into_iter().enumerate() {
                if let Some(pos) = wanted.get_mut(&triple) {
                    if *pos == u32::MAX {
                        *pos = u32::try_from(i).unwrap_or(u32::MAX - 1);
                    }
                }
            }
        }
        per_sol
            .into_iter()
            .map(|keys| {
                keys.into_iter()
                    .map(|(lookup, triple)| {
                        let pos = needs[&lookup][&triple];
                        (pos != u32::MAX).then_some(pos)
                    })
                    .collect()
            })
            .collect()
    }

    /// Build the DP-B search tree: candidate values per variable (top down
    /// from the root, through the tree edges), the semi-join reduction
    /// bottom up, then the scores of the values a match can use. `None` when
    /// a scored variable can take a non-integer value, and under
    /// [`DpbMode::Auto`] when DP-B is not expected to pay: the estimate, and
    /// before a long list is read a look at the first values of the key
    /// ([`dpb_key_may_be_integer`](Self::dpb_key_may_be_integer)), read no
    /// more than a few triples.
    fn dpb_build(
        &self,
        plans: &[PatPlan],
        shape: &DpbShape,
        lin: &LinearKey,
        sign: i128,
        width: usize,
    ) -> Option<DpbTree> {
        // A long list of a restriction's subjects is worth a look at the key
        // first (see below).
        let auto = self.topk.dpb == DpbMode::Auto;
        let long = |plan: &PatPlan| match (plan.s, plan.p, plan.o) {
            (Slot::Var(_), Slot::Const(p), Slot::Const(o)) => {
                let most = DPB_SHORT_LIST as u64;
                let n = self.store.count_s_by_po_within(p, o, most);
                n.is_some_and(|n| n > most)
            }
            _ => false,
        };
        let mut look = auto;
        if look && shape.unary.values().flatten().any(|&pi| long(&plans[pi])) {
            if !self.dpb_key_may_be_integer(plans, lin) {
                return None;
            }
            look = false;
        }

        // Unary restrictions.
        let mut unary: HashMap<usize, Vec<u32>> = HashMap::new();
        for (&v, pats) in &shape.unary {
            let mut acc: Option<Vec<u32>> = None;
            for &pi in pats {
                let plan = &plans[pi];
                let Slot::Const(p) = plan.p else {
                    return None;
                };
                let mut vals: Vec<u32> = match (plan.s, plan.o) {
                    (Slot::Var(_), Slot::Const(o)) => self.store.s_by_po(p, o),
                    (Slot::Const(s), Slot::Var(_)) => self.store.o_by_sp(s, p),
                    (Slot::Var(_), Slot::Var(_)) => self
                        .store
                        .so_by_p(p)
                        .into_iter()
                        .filter(|(s, o)| s == o)
                        .map(|(s, _)| s)
                        .collect(),
                    _ => return None,
                };
                vals.sort_unstable();
                vals.dedup();
                acc = Some(match acc {
                    None => vals,
                    Some(prev) => prev
                        .into_iter()
                        .filter(|x| vals.binary_search(x).is_ok())
                        .collect(),
                });
            }
            unary.insert(v, acc.unwrap_or_default());
        }

        // Root: the most selective variable.
        let mut best: Option<(usize, usize)> = None; // (estimate, var)
        for &v in &shape.nodes {
            let est = match unary.get(&v) {
                Some(vals) => vals.len(),
                None => shape
                    .incident(v, plans)
                    .map(|(pi, subject)| match plans[pi].p {
                        Slot::Const(p) if subject => self.store.pred_distinct_subj(p),
                        Slot::Const(p) => self.store.pred_distinct_obj(p),
                        Slot::Var(_) if subject => self.store.distinct_subjects(),
                        Slot::Var(_) => self.store.distinct_objects(),
                    })
                    .min()
                    .unwrap_or(usize::MAX),
            };
            if best.is_none_or(|(e, _)| est < e) {
                best = Some((est, v));
            }
        }
        let (roots, root) = best?;

        // Orient the tree from the root (breadth first).
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); width];
        let mut edge_pats: Vec<Vec<(usize, bool)>> = vec![Vec::new(); width];
        let mut edge_pred_vars: Vec<Vec<usize>> = vec![Vec::new(); width];
        let mut bfs = vec![root];
        let mut seen: HashSet<usize> = HashSet::from([root]);
        let mut at = 0;
        while let Some(&p) = bfs.get(at) {
            at += 1;
            for (&(a, b), pats) in &shape.edges {
                let c = match (a == p, b == p) {
                    (true, false) => b,
                    (false, true) => a,
                    _ => continue,
                };
                if !seen.insert(c) {
                    continue;
                }
                children[p].push(c);
                // Constant predicates first: they narrow the children.
                let mut oriented: Vec<(usize, bool)> = pats
                    .iter()
                    .map(|&pi| (pi, plans[pi].s.var() == Some(p)))
                    .collect();
                oriented.sort_by_key(|&(pi, _)| (matches!(plans[pi].p, Slot::Var(_)), pi));
                edge_pred_vars[c] = oriented
                    .iter()
                    .filter_map(|&(pi, _)| plans[pi].p.var())
                    .collect();
                edge_pats[c] = oriented;
                bfs.push(c);
            }
        }
        for ch in &mut children {
            ch.sort_unstable();
        }

        // Worth it? Estimate the matches (root values times each tree
        // edge's average fan-out) against the values DP-B reads.
        if auto {
            let mut fanout_cache = HashMap::new();
            let mut values: HashMap<usize, f64> = HashMap::from([(root, roots as f64)]);
            let (mut matches, mut input) = (roots as f64, roots as f64);
            for &p in &bfs {
                for &c in &children[p] {
                    let f = self.dpb_fanout(&edge_pats[c], plans, unary.get(&c), &mut fanout_cache);
                    let n = values[&p] * f;
                    values.insert(c, n);
                    matches *= f;
                    input += n;
                }
            }
            if matches < DPB_MIN_GAIN * input {
                return None;
            }
            // All of a text's values would be read, sorted and joined before
            // the first of them says that DP-B cannot rank them.
            let look = look && roots > DPB_SHORT_LIST;
            if look && !self.dpb_key_may_be_integer(plans, lin) {
                return None;
            }
        }

        // The root's values.
        let mut root_vals: Vec<u32> = match unary.get(&root) {
            Some(vals) => vals.clone(),
            None => {
                let (pi, subject) =
                    shape
                        .incident(root, plans)
                        .min_by_key(|&(pi, subject)| match plans[pi].p {
                            Slot::Const(p) if subject => self.store.pred_distinct_subj(p),
                            Slot::Const(p) => self.store.pred_distinct_obj(p),
                            Slot::Var(_) if subject => self.store.distinct_subjects(),
                            Slot::Var(_) => self.store.distinct_objects(),
                        })?;
                match plans[pi].p {
                    Slot::Const(p) if subject => self.store.subs_by_p(p),
                    Slot::Const(p) => self.store.objs_by_p(p),
                    Slot::Var(_) if subject => self.store.subject_keys(),
                    Slot::Var(_) => self.store.object_keys(),
                }
            }
        };
        root_vals.sort_unstable();
        root_vals.dedup();

        // Top down: each parent value's children along each tree edge.
        let mut cand: HashMap<usize, Vec<u32>> = HashMap::from([(root, root_vals)]);
        let mut lists: EdgeLists = vec![HashMap::new(); width];
        for &p in &bfs {
            for &c in &children[p] {
                let mut child_vals = BTreeSet::new();
                let mut list = HashMap::new();
                for (n, &u) in cand
                    .get(&p)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                    .iter()
                    .enumerate()
                {
                    if n % 1024 == 0 && self.cancelled() {
                        return None;
                    }
                    let entries = self.dpb_edge_entries(u, &edge_pats[c], plans, unary.get(&c));
                    if !entries.is_empty() {
                        child_vals.extend(entries.iter().map(|(w, _)| *w));
                        list.insert(u, entries);
                    }
                }
                cand.insert(c, child_vals.into_iter().collect());
                lists[c] = list;
            }
        }

        // Bottom up: a value is valid when every child edge keeps a valid
        // child.
        let mut valid: HashMap<usize, HashSet<u32>> = HashMap::new();
        for &v in bfs.iter().rev() {
            let mut ok = HashSet::new();
            'value: for &w in cand.get(&v).map(Vec::as_slice).unwrap_or(&[]) {
                for &c in &children[v] {
                    let vc = &valid[&c];
                    match lists[c].get_mut(&w) {
                        Some(list) => {
                            list.retain(|(x, _)| vc.contains(x));
                            if list.is_empty() {
                                continue 'value;
                            }
                        }
                        None => continue 'value,
                    }
                }
                ok.insert(w);
            }
            valid.insert(v, ok);
        }
        let mut roots: Vec<u32> = valid[&root].iter().copied().collect();
        roots.sort_unstable();

        // Top down again: the values some match uses, and their scores.
        let mut reach: HashMap<usize, BTreeSet<u32>> =
            HashMap::from([(root, roots.iter().copied().collect())]);
        for &p in &bfs {
            for &c in &children[p] {
                let mut r = BTreeSet::new();
                for u in &reach[&p] {
                    if let Some(list) = lists[c].get(u) {
                        r.extend(list.iter().map(|(x, _)| *x));
                    }
                }
                reach.insert(c, r);
            }
        }
        let mut score: Vec<HashMap<u32, i128>> = vec![HashMap::new(); width];
        for &v in &lin.vars {
            let c = sign * lin.coef.get(&v).copied().unwrap_or(0);
            for &x in reach.get(&v).into_iter().flatten() {
                match self.id_to_value(x, false) {
                    Some(Value::Int(i)) => {
                        score[v].insert(x, c * i as i128);
                    }
                    _ => return None,
                }
            }
        }

        // Bottom up: the best score of each value's subtree — the first
        // element of its FQ list, known before the list exists.
        let mut best: Vec<HashMap<u32, i128>> = vec![HashMap::new(); width];
        for &v in bfs.iter().rev() {
            let mut b = HashMap::new();
            for &x in reach.get(&v).into_iter().flatten() {
                let mut total = score[v].get(&x).copied().unwrap_or(0);
                for &c in &children[v] {
                    let entries = lists[c].get(&x).map(Vec::as_slice).unwrap_or(&[]);
                    total += entries
                        .iter()
                        .filter_map(|(y, _)| best[c].get(y).copied())
                        .min()?;
                }
                b.insert(x, total);
            }
            best[v] = b;
        }
        Some(DpbTree {
            root,
            roots,
            children,
            lists,
            edge_pred_vars,
            score,
            best,
        })
    }

    /// Whether each variable of the key `lin` may have the integers DP-B
    /// ranks: `false` when of the first few values a pattern gives one none is
    /// an integer. Those need not be values of a match, so `false` may be
    /// wrong — for a predicate with integers and other values, where only
    /// the integers match — and then the heap answers. A store over shards is
    /// not asked: it would gather a whole list for its first entry.
    fn dpb_key_may_be_integer(&self, plans: &[PatPlan], lin: &LinearKey) -> bool {
        lin.vars.iter().all(|&v| {
            let binds = |p: &&PatPlan| {
                matches!(p.p, Slot::Const(_)) && (p.s.var() == Some(v) || p.o.var() == Some(v))
            };
            let Some(plan) = plans.iter().find(binds) else {
                return true;
            };
            let (mut seen, mut integer) = (0, false);
            let _ = self.dpb_first_values(plan, v, &mut |id| {
                seen += 1;
                integer = matches!(self.id_to_value(id, false), Some(Value::Int(_)));
                if integer || seen == DPB_SAMPLE {
                    return STOP;
                }
                GO
            });
            integer || seen == 0
        })
    }

    /// Some of the values the variable of slot `v` has in the triples of
    /// `plan`, which has a constant predicate, until `f` breaks; none from a
    /// store that would read a long list for them.
    fn dpb_first_values(&self, plan: &PatPlan, v: usize, f: &mut IdVisitor<'_>) -> Flow {
        let Slot::Const(p) = plan.p else {
            return GO;
        };
        // (How a store over shards is told, see `TripleSource`.)
        if self.store.count_s_by_po_within(p, 0, 0).is_none() {
            return GO;
        }
        let object = plan.o.var() == Some(v);
        match (plan.s, plan.o) {
            (Slot::Var(_), Slot::Const(o)) => self.store.for_each_s_by_po(p, o, f),
            (Slot::Const(s), Slot::Var(_)) => self.store.for_each_o_by_sp(s, p, f),
            (Slot::Var(_), Slot::Var(_)) => {
                if let Some(mut triples) = self.store.by_object(p) {
                    // Literals first: only they can be integers, so one other
                    // object is enough where there are none.
                    let mut next = triples.seek((LITERAL_FIRST_ID, 0));
                    if next.is_none() {
                        next = self.store.by_object(p).and_then(|mut t| t.seek((0, 0)));
                    }
                    while let Some((o, s)) = next {
                        f(if object { o } else { s })?;
                        let Some(after) = o.checked_add(1) else { break };
                        next = triples.seek((after, 0));
                    }
                    return GO;
                }
                let reader = EarlyReader {
                    after: DPB_SAMPLE,
                    cancelled: &|| self.cancelled(),
                };
                let visit: &mut PairVisitor<'_> = &mut |s, o| f(if object { o } else { s });
                self.store.for_each_so_by_p_early(p, &reader, visit)
            }
            _ => GO,
        }
    }

    /// The average number of children a parent value has along one tree
    /// edge, from the store's statistics: the most selective of its
    /// patterns, scaled down by the child's restrictions.
    fn dpb_fanout(
        &self,
        pats: &[(usize, bool)],
        plans: &[PatPlan],
        unary: Option<&Vec<u32>>,
        cache: &mut HashMap<Option<u32>, (f64, f64, f64)>,
    ) -> f64 {
        let mut fanout = f64::INFINITY;
        let mut child_domain = f64::INFINITY;
        for &(pi, fwd) in pats {
            // (triples, distinct subjects, distinct objects) of the predicate
            // (`None`: a predicate variable — the whole store).
            let pred = match plans[pi].p {
                Slot::Const(p) => Some(p),
                Slot::Var(_) => None,
            };
            let (card, subj, obj) = *cache.entry(pred).or_insert_with(|| match pred {
                Some(p) => (
                    self.store.pred_card(p) as f64,
                    self.store.pred_distinct_subj(p) as f64,
                    self.store.pred_distinct_obj(p) as f64,
                ),
                None => (
                    self.store.triple_count() as f64,
                    self.store.distinct_subjects() as f64,
                    self.store.distinct_objects() as f64,
                ),
            });
            let (parents, children) = if fwd { (subj, obj) } else { (obj, subj) };
            fanout = fanout.min(card / parents.max(1.0));
            child_domain = child_domain.min(children.max(1.0));
        }
        if let Some(un) = unary {
            fanout *= (un.len() as f64 / child_domain).min(1.0);
        }
        if fanout.is_finite() {
            fanout
        } else {
            1.0
        }
    }

    /// The children of parent value `u` along one tree edge (`pats`: the
    /// edge's patterns, constant predicates first, each with whether the
    /// parent is its subject): each child value with one entry per
    /// combination of the edge's predicate-variable values.
    fn dpb_edge_entries(
        &self,
        u: u32,
        pats: &[(usize, bool)],
        plans: &[PatPlan],
        unary: Option<&Vec<u32>>,
    ) -> Vec<EdgeEntry> {
        let mut base: Option<Vec<u32>> = None;
        let mut var_pats = Vec::new();
        for &(pi, fwd) in pats {
            let Slot::Const(p) = plans[pi].p else {
                var_pats.push((pi, fwd));
                continue;
            };
            let next = match base {
                None => {
                    let mut ws = if fwd {
                        self.store.o_by_sp(u, p)
                    } else {
                        self.store.s_by_po(p, u)
                    };
                    ws.sort_unstable();
                    ws.dedup();
                    ws
                }
                Some(ws) => ws
                    .into_iter()
                    .filter(|&w| {
                        if fwd {
                            self.store.exists(u, p, w)
                        } else {
                            self.store.exists(w, p, u)
                        }
                    })
                    .collect(),
            };
            if next.is_empty() {
                return Vec::new();
            }
            base = Some(next);
        }
        let ws = match base {
            Some(ws) => ws,
            None => {
                let Some(&(_, fwd)) = var_pats.first() else {
                    return Vec::new();
                };
                let mut ws: Vec<u32> = if fwd {
                    self.store.po_by_s(u).into_iter().map(|(_, o)| o).collect()
                } else {
                    self.store.ps_by_o(u).into_iter().map(|(_, s)| s).collect()
                };
                ws.sort_unstable();
                ws.dedup();
                ws
            }
        };
        let mut out = Vec::new();
        for w in ws {
            if unary.is_some_and(|un| un.binary_search(&w).is_err()) {
                continue;
            }
            let mut combos: Vec<Vec<u32>> = vec![Vec::new()];
            for &(_, fwd) in &var_pats {
                let mut ps = if fwd {
                    self.store.p_by_so(u, w)
                } else {
                    self.store.p_by_so(w, u)
                };
                ps.sort_unstable();
                ps.dedup();
                combos = combos
                    .into_iter()
                    .flat_map(|c| {
                        ps.iter().map(move |&p| {
                            let mut c = c.clone();
                            c.push(p);
                            c
                        })
                    })
                    .collect();
            }
            out.extend(combos.into_iter().map(|c| (w, c)));
        }
        out
    }
}

/// Whether `gp` is a single triple pattern of three distinct variables —
/// `{ ?s ?p ?o }`, which has a solution exactly when the store holds a
/// triple (no constant, no repeated variable, no candidate set to meet).
fn all_variable_triple(gp: &GraphPattern) -> bool {
    let GraphPattern::Bgp(tps) = gp else {
        return false;
    };
    let [tp] = tps.as_slice() else {
        return false;
    };
    match (&tp.subject, &tp.predicate, &tp.object) {
        (PatternTerm::Var(s), PatternTerm::Var(p), PatternTerm::Var(o)) => {
            s != p && s != o && p != o
        }
        _ => false,
    }
}

/// Clone a [`VarLayout`].
pub(super) fn clone_layout(l: &VarLayout) -> VarLayout {
    VarLayout {
        index: l.index.clone(),
        names: l.names.clone(),
        is_pred: l.is_pred.clone(),
        pred_alias: l.pred_alias.clone(),
    }
}

/// The variables a bushy-plan subtree binds (as
/// [`Evaluator::eval_join_tree`] accumulates them).
fn tree_vars(tree: &JoinTree, plans: &[PatPlan]) -> Vec<usize> {
    match tree {
        JoinTree::Leaf(i) => optimizer::plan_vars(&plans[*i]),
        JoinTree::Join(l, r) => {
            let mut vars = tree_vars(l, plans);
            for v in tree_vars(r, plans) {
                if !vars.contains(&v) {
                    vars.push(v);
                }
            }
            vars
        }
    }
}

/// The leaves of a bushy plan, left to right.
fn tree_leaves(tree: &JoinTree, out: &mut Vec<usize>) {
    match tree {
        JoinTree::Leaf(i) => out.push(*i),
        JoinTree::Join(l, r) => {
            tree_leaves(l, out);
            tree_leaves(r, out);
        }
    }
}

/// At most the number of solutions the first step of a plan yields whose
/// first pattern is `first` and matches `reads` triples with its own
/// constants (`cands`: the plan's candidate sets): all of them when no
/// variable of `first` has a candidate set; the candidates of its one
/// variable when its other two positions are constant (every constant
/// edge of a variable is intersected into its set, so each candidate is
/// one of those triples); else 0 (not known without reading).
fn first_step_solutions(first: &PatPlan, cands: &Candidates, reads: u64) -> u64 {
    let var = |slot: &Slot| match slot {
        Slot::Var(v) => Some(*v),
        Slot::Const(_) => None,
    };
    let (s, p, o) = (var(&first.s), var(&first.p), var(&first.o));
    if (s.is_some() && (s == o || s == p)) || (p.is_some() && p == o) {
        // A repeated variable keeps only some of the triples.
        return 0;
    }
    let constrained: Vec<usize> = [s, p, o]
        .into_iter()
        .flatten()
        .filter(|v| cands.contains_key(v))
        .collect();
    match (constrained.as_slice(), s, p, o) {
        ([], ..) => reads,
        ([v], Some(_), None, None) | ([v], None, None, Some(_)) => {
            cands.get(v).map_or(0, |set| set.len() as u64)
        }
        _ => 0,
    }
}

/// The right side of a streamed OPTIONAL, set up on its first left
/// solution ([`Evaluator::optional_right`]).
enum OptionalRight {
    /// Not set up yet.
    Unset,
    /// Looked up per left solution with one prepared plan (`sip`): the work
    /// spent on the lookups so far (in posting-list entries: each store
    /// lookup they make costs `LOOKUP_COST` — one for the first pattern and
    /// one per solution of each step before the last — and each solution
    /// they extend one) and about the work of one full evaluation
    /// (`lookup_budget`), after which the right side is evaluated in full.
    Lookup {
        plan: BgpPlan,
        spent: u64,
        budget: u64,
    },
    /// Evaluated in full, hash-indexed on the shared variables.
    Probe(Probe),
}

/// One materialized join operand, indexed for probing: yields, for a left
/// solution, every compatible right solution merged with it, in the right
/// operand's order — what [`join_sets`] pairs it with. The index is the
/// shared [`RowIndex`]: hashed on the shared variables each row binds, so a
/// left solution or right rows that leave a shared variable unbound cost no
/// scan of the operand (review query#10).
pub(super) struct Probe {
    rows: Vec<Binding>,
    index: RowIndex,
    /// The candidates met by all solutions so far: a poll of the cancellation
    /// is due every 1024.
    met: std::cell::Cell<u32>,
}

impl Probe {
    /// Index `rows` on the variables of `hint` (the shared variables).
    /// Which variables are used only affects speed: every candidate is
    /// still checked by the full compatible-merge.
    fn new(rows: Vec<Binding>, hint: &[usize]) -> Probe {
        let index = RowIndex::new(&rows, hint);
        Probe {
            rows,
            index,
            met: Default::default(),
        }
    }

    /// Hand `f` every row compatible with `l`, merged with it. `STOP` also
    /// once the query is `cancelled`: operands that share no variable make a
    /// solution of every pair of their rows, and nothing else looks meanwhile.
    fn for_each_compatible(
        &self,
        l: &Binding,
        cancelled: &dyn Fn() -> bool,
        f: &mut Sink<'_>,
    ) -> Flow {
        self.index.for_each_candidate(&self.rows, l, |ri| {
            if let Some(m) = merge_bindings(l, &self.rows[ri]) {
                f(m)?;
            }
            let met = self.met.get().wrapping_add(1);
            self.met.set(met);
            if met.is_multiple_of(1024) && cancelled() {
                return STOP;
            }
            GO
        })
    }
}

/// Join `b` with each probe in turn, depth first.
fn join_dfs(
    probes: &[Probe],
    b: Binding,
    cancelled: &dyn Fn() -> bool,
    sink: &mut Sink<'_>,
) -> Flow {
    match probes.split_first() {
        None => sink(b),
        Some((p, rest)) => {
            p.for_each_compatible(&b, cancelled, &mut |m| join_dfs(rest, m, cancelled, sink))
        }
    }
}

/// One step of a streamed [`PathJoin`] after its first part.
pub(super) enum JoinProbe<'g> {
    /// A part evaluated on its own.
    Rows(Probe),
    /// A path walked from the end point each solution binds, with its memo.
    Path(&'g PathPattern, std::cell::RefCell<BoundPathCache>),
}

/// The columns and layouts the full path's `ORDER BY` uses: SELECT
/// expressions whose alias is not a pattern variable become columns, added
/// one at a time — each evaluated in the layout that has the aliases up to
/// its own — then the keys are evaluated in the layout with all of them.
struct OrderCtx<'q> {
    order_by: &'q [OrderCondition],
    aliases: Vec<(&'q Expr, VarLayout)>,
    full: VarLayout,
}

impl<'q> OrderCtx<'q> {
    fn new(
        layout: &VarLayout,
        order_by: &'q [OrderCondition],
        projection: Option<&'q Projection>,
    ) -> OrderCtx<'q> {
        let mut full = clone_layout(layout);
        let mut aliases = Vec::new();
        if let Some(Projection::Items(items)) = projection {
            for it in items {
                if let SelectItem::Expr(e, alias) = it {
                    if !full.index.contains_key(alias) {
                        full.index.insert(alias.clone(), full.names.len());
                        full.names.push(alias.clone());
                        full.is_pred.push(false);
                        aliases.push((e, clone_layout(&full)));
                    }
                }
            }
        }
        OrderCtx {
            order_by,
            aliases,
            full,
        }
    }
}

/// One `ORDER BY` key, in its direction.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Dir<K> {
    Asc(K),
    Desc(Reverse<K>),
}

/// A heap entry: ordered by key, then by arrival (solution order).
struct Ranked<K, T> {
    key: K,
    seq: u64,
    item: T,
}

impl<K: Ord, T> PartialEq for Ranked<K, T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl<K: Ord, T> Eq for Ranked<K, T> {}
impl<K: Ord, T> PartialOrd for Ranked<K, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<K: Ord, T> Ord for Ranked<K, T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

// ---- DP-B ----------------------------------------------------------------

/// An `(s, p, o)` triple of ids.
type IdTriple3 = (u32, u32, u32);
/// A tree-edge entry: a child value and the values of the edge's predicate
/// variables.
type EdgeEntry = (u32, Vec<u32>);
/// Child variable → parent value → its entries along the tree edge.
type EdgeLists = Vec<HashMap<u32, Vec<EdgeEntry>>>;

/// Largest `Σ|cᵢ|` of a linear key (and of each of its subexpressions):
/// with `i64` values every intermediate result stays far inside `i128`, so
/// SPARQL's exact integer arithmetic and the scores agree.
const MAX_COEF_SUM: i128 = 1 << 32;
/// Largest constant term.
const MAX_CONST: i128 = 1 << 62;
/// [`DpbMode::Auto`] runs DP-B when it expects at least this many matches
/// per value it reads.
const DPB_MIN_GAIN: f64 = 2.0;

/// How many values of a key variable DP-B looks at before it lists them all.
const DPB_SAMPLE: usize = 8;

/// A list of at most so many values is read without that look.
const DPB_SHORT_LIST: usize = 1024;

/// `Σ coef[v]·?v + constant` with integer coefficients; `vars` are all the
/// variables it reads (a zero coefficient still needs an integer value, or
/// SPARQL's evaluation errs).
#[derive(Debug, Clone, Default)]
struct LinearKey {
    coef: BTreeMap<usize, i128>,
    vars: BTreeSet<usize>,
    constant: i128,
}

impl LinearKey {
    fn scaled(mut self, by: i128) -> Option<LinearKey> {
        for c in self.coef.values_mut() {
            *c = c.checked_mul(by)?;
        }
        self.constant = self.constant.checked_mul(by)?;
        Some(self)
    }

    fn plus(mut self, other: LinearKey) -> Option<LinearKey> {
        for (v, c) in other.coef {
            let e = self.coef.entry(v).or_insert(0);
            *e = e.checked_add(c)?;
        }
        self.vars.extend(other.vars);
        self.constant = self.constant.checked_add(other.constant)?;
        Some(self)
    }

    fn in_bounds(&self) -> bool {
        let sum = self
            .coef
            .values()
            .try_fold(0i128, |acc, c| acc.checked_add(c.checked_abs()?));
        sum.is_some_and(|s| s <= MAX_COEF_SUM) && self.constant.abs() <= MAX_CONST
    }
}

/// The linear form of an `ORDER BY` key, if it is one DP-B can rank
/// exactly (see the module docs).
fn linear_key(e: &Expr, layout: &VarLayout) -> Option<LinearKey> {
    let lk = match e {
        Expr::Var(v) => {
            let i = *layout.index.get(v)?;
            LinearKey {
                coef: BTreeMap::from([(i, 1)]),
                vars: BTreeSet::from([i]),
                constant: 0,
            }
        }
        Expr::Const(t) => match Value::from_term(t) {
            Value::Int(i) => LinearKey {
                constant: i as i128,
                ..LinearKey::default()
            },
            _ => return None,
        },
        Expr::Unary(UnaryOp::Plus, x) => linear_key(x, layout)?,
        Expr::Unary(UnaryOp::Neg, x) => linear_key(x, layout)?.scaled(-1)?,
        Expr::Arith(ArithOp::Add, x, y) => linear_key(x, layout)?.plus(linear_key(y, layout)?)?,
        Expr::Arith(ArithOp::Sub, x, y) => {
            linear_key(x, layout)?.plus(linear_key(y, layout)?.scaled(-1)?)?
        }
        Expr::Arith(ArithOp::Mul, x, y) => {
            let (a, b) = (linear_key(x, layout)?, linear_key(y, layout)?);
            if a.vars.is_empty() {
                let mut r = b.scaled(a.constant)?;
                r.vars.extend(a.vars);
                r
            } else if b.vars.is_empty() {
                a.scaled(b.constant)?
            } else {
                return None;
            }
        }
        _ => return None,
    };
    lk.in_bounds().then_some(lk)
}

/// The query graph of a BGP, if DP-B handles it: subject/object variables
/// (`nodes`) joined by tree edges, plus per-variable restrictions.
struct DpbShape {
    nodes: BTreeSet<usize>,
    /// `(a, b)` with `a < b` → the patterns between those two variables.
    edges: BTreeMap<(usize, usize), Vec<usize>>,
    /// Variable → patterns that only restrict it.
    unary: BTreeMap<usize, Vec<usize>>,
}

impl DpbShape {
    fn analyze(plans: &[PatPlan], lin: &LinearKey) -> Option<DpbShape> {
        let mut nodes = BTreeSet::new();
        for p in plans {
            nodes.extend(p.s.var());
            nodes.extend(p.o.var());
        }
        let mut pred_vars = HashSet::new();
        let mut edges: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
        let mut unary: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (i, p) in plans.iter().enumerate() {
            if let Some(pv) = p.p.var() {
                // A predicate variable: in one pattern only, never a node.
                if nodes.contains(&pv) || !pred_vars.insert(pv) {
                    return None;
                }
            }
            match (p.s.var(), p.o.var()) {
                (Some(a), Some(b)) if a != b => {
                    edges.entry((a.min(b), a.max(b))).or_default().push(i);
                }
                (Some(a), Some(_)) | (Some(a), None) | (None, Some(a)) => {
                    if p.p.var().is_some() {
                        return None;
                    }
                    unary.entry(a).or_default().push(i);
                }
                // A ground pattern: let the general path check it.
                (None, None) => return None,
            }
        }
        // Every key variable is a node; the nodes form one tree.
        if nodes.is_empty() || !lin.vars.iter().all(|v| nodes.contains(v)) {
            return None;
        }
        if edges.len() + 1 != nodes.len() {
            return None;
        }
        let first = *nodes.first()?;
        let mut reached = BTreeSet::from([first]);
        let mut stack = vec![first];
        while let Some(v) = stack.pop() {
            for &(a, b) in edges.keys() {
                let other = if a == v {
                    b
                } else if b == v {
                    a
                } else {
                    continue;
                };
                if reached.insert(other) {
                    stack.push(other);
                }
            }
        }
        (reached.len() == nodes.len()).then_some(DpbShape {
            nodes,
            edges,
            unary,
        })
    }

    /// The patterns of the tree edges at `v`, each with whether `v` is the
    /// subject.
    fn incident<'s>(
        &'s self,
        v: usize,
        plans: &'s [PatPlan],
    ) -> impl Iterator<Item = (usize, bool)> + 's {
        self.edges
            .iter()
            .filter(move |((a, b), _)| *a == v || *b == v)
            .flat_map(|(_, pats)| pats.iter().copied())
            .map(move |pi| (pi, plans[pi].s.var() == Some(v)))
    }
}

/// The reduced DP-B search tree ([`Evaluator::dpb_build`]).
struct DpbTree {
    root: usize,
    /// Valid root values.
    roots: Vec<u32>,
    /// Variable → its child variables.
    children: Vec<Vec<usize>>,
    /// Child variable → parent value → (child value, predicate-variable
    /// values) entries, reduced to valid children.
    lists: EdgeLists,
    /// Child variable → the predicate variables of its tree edge.
    edge_pred_vars: Vec<Vec<usize>>,
    /// Variable → value → its share of the score (absent: 0).
    score: Vec<HashMap<u32, i128>>,
    /// Variable → value → the best score of its subtree's matches.
    best: Vec<HashMap<u32, i128>>,
}

/// An `FQ` list: the matches of the subtree at one variable value, by score.
struct Fq {
    var: usize,
    value: u32,
    state: FqState,
    /// One `FR` list per child variable.
    children: Vec<usize>,
    /// The computed elements: score and an index into each child list.
    pool: Vec<(i128, Vec<u32>)>,
    /// Frontier: score, child indices, first coordinate it may increment.
    heap: BinaryHeap<Reverse<(i128, Vec<u32>, usize)>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FqState {
    New,
    Running,
    Done,
}

/// An `FR` list: the `FQ` lists of the children of one parent value along
/// one tree edge (or of every root value), merged by score.
struct Fr {
    child_var: usize,
    /// `None` for the root list.
    parent: Option<u32>,
    /// The child values whose `FQ` lists are merged; an `FQ` list is only
    /// created once its first element is taken (until then its best score
    /// stands in for it).
    members: Vec<u32>,
    started: bool,
    /// The computed elements: score, member, index into the member's list.
    pool: Vec<(i128, u32, u32)>,
    heap: BinaryHeap<Reverse<(i128, u32, u32)>>,
}

/// Lazy best-first enumeration over a [`DpbTree`].
struct DpbEnum<'t> {
    t: &'t DpbTree,
    cancel: Option<&'t std::sync::atomic::AtomicBool>,
    fq_ids: HashMap<(usize, u32), usize>,
    fqs: Vec<Fq>,
    frs: Vec<Fr>,
}

impl<'t> DpbEnum<'t> {
    fn new(t: &'t DpbTree, cancel: Option<&'t std::sync::atomic::AtomicBool>) -> DpbEnum<'t> {
        DpbEnum {
            t,
            cancel,
            fq_ids: HashMap::new(),
            fqs: Vec::new(),
            frs: Vec::new(),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The root `FR` list (every valid root value).
    fn root(&mut self) -> usize {
        self.frs.push(Fr {
            child_var: self.t.root,
            parent: None,
            members: self.t.roots.clone(),
            started: false,
            pool: Vec::new(),
            heap: BinaryHeap::new(),
        });
        self.frs.len() - 1
    }

    fn fq_id(&mut self, var: usize, value: u32) -> usize {
        if let Some(&id) = self.fq_ids.get(&(var, value)) {
            return id;
        }
        self.fqs.push(Fq {
            var,
            value,
            state: FqState::New,
            children: Vec::new(),
            pool: Vec::new(),
            heap: BinaryHeap::new(),
        });
        let id = self.fqs.len() - 1;
        self.fq_ids.insert((var, value), id);
        id
    }

    /// The `FR` list of parent value `parent` along the edge to `child_var`.
    fn new_fr(&mut self, child_var: usize, parent: u32) -> usize {
        let members = self.t.lists[child_var]
            .get(&parent)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|&(x, _)| x)
            .collect();
        self.frs.push(Fr {
            child_var,
            parent: Some(parent),
            members,
            started: false,
            pool: Vec::new(),
            heap: BinaryHeap::new(),
        });
        self.frs.len() - 1
    }

    /// The score of the `i`-th best element of an `FR` list; `None` past its end,
    /// and once the query is cancelled if it was not computed before.
    fn fr_get(&mut self, id: usize, i: usize) -> Option<i128> {
        loop {
            if let Some(&(c, _, _)) = self.frs[id].pool.get(i) {
                return Some(c);
            }
            if !self.fr_step(id) {
                return None;
            }
        }
    }

    fn fr_step(&mut self, id: usize) -> bool {
        if !self.frs[id].started {
            if self.cancelled() {
                return false;
            }
            let fr = &mut self.frs[id];
            fr.started = true;
            let best = &self.t.best[fr.child_var];
            let first: Vec<Reverse<(i128, u32, u32)>> = fr
                .members
                .iter()
                .enumerate()
                .filter_map(|(m, x)| Some(Reverse((*best.get(x)?, m as u32, 0))))
                .collect();
            fr.heap = BinaryHeap::from(first);
        }
        let Some(Reverse((c, m, s))) = self.frs[id].heap.pop() else {
            return false;
        };
        let (var, x) = (self.frs[id].child_var, self.frs[id].members[m as usize]);
        let fq = self.fq_id(var, x);
        let next = self.fq_get(fq, s as usize + 1);
        // (The member's list may lack the element then that this one stands for.)
        if self.cancelled() {
            return false;
        }
        self.frs[id].pool.push((c, m, s));
        if let Some(next) = next {
            self.frs[id].heap.push(Reverse((next, m, s + 1)));
        }
        true
    }

    /// The score of the `i`-th best element of an `FQ` list.
    fn fq_get(&mut self, id: usize, i: usize) -> Option<i128> {
        loop {
            if let Some((c, _)) = self.fqs[id].pool.get(i) {
                return Some(*c);
            }
            if !self.fq_step(id) {
                return None;
            }
        }
    }

    fn fq_step(&mut self, id: usize) -> bool {
        match self.fqs[id].state {
            FqState::Done => return false,
            FqState::Running => {}
            FqState::New => {
                let (var, value) = (self.fqs[id].var, self.fqs[id].value);
                let mut cost = self.t.score[var].get(&value).copied().unwrap_or(0);
                let mut frs = Vec::with_capacity(self.t.children[var].len());
                for &c in &self.t.children[var] {
                    frs.push(self.new_fr(c, value));
                }
                for &fr in &frs {
                    match self.fr_get(fr, 0) {
                        Some(c) => cost += c,
                        None => {
                            self.fqs[id].state = FqState::Done;
                            return false;
                        }
                    }
                }
                let n = frs.len();
                self.fqs[id].children = frs;
                self.fqs[id].heap.push(Reverse((cost, vec![0; n], 0)));
                self.fqs[id].state = FqState::Running;
            }
        }
        let Some(Reverse((cost, idx, last))) = self.fqs[id].heap.pop() else {
            self.fqs[id].state = FqState::Done;
            return false;
        };
        // Successors: increment one coordinate at or after the last one
        // incremented, so every index vector is reached exactly once.
        for j in last..idx.len() {
            let fr = self.fqs[id].children[j];
            let cur = self.frs[fr].pool[idx[j] as usize].0;
            if let Some(next) = self.fr_get(fr, idx[j] as usize + 1) {
                let mut succ = idx.clone();
                succ[j] += 1;
                self.fqs[id]
                    .heap
                    .push(Reverse((cost - cur + next, succ, j)));
            }
        }
        self.fqs[id].pool.push((cost, idx));
        true
    }

    /// Write the `i`-th element of an `FR` list into `b`.
    fn fill_fr(&self, id: usize, i: usize, b: &mut Binding) {
        let fr = &self.frs[id];
        let (_, m, s) = fr.pool[i];
        if let Some(parent) = fr.parent {
            if let Some((_, preds)) = self.t.lists[fr.child_var]
                .get(&parent)
                .and_then(|l| l.get(m as usize))
            {
                for (&pv, &pid) in self.t.edge_pred_vars[fr.child_var].iter().zip(preds) {
                    b[pv] = Some(pid);
                }
            }
        }
        if let Some(&fq) = self.fq_ids.get(&(fr.child_var, fr.members[m as usize])) {
            self.fill_fq(fq, s as usize, b);
        }
    }

    fn fill_fq(&self, id: usize, i: usize, b: &mut Binding) {
        let fq = &self.fqs[id];
        b[fq.var] = Some(fq.value);
        let idx = &fq.pool[i].1;
        for (j, &fr) in fq.children.iter().enumerate() {
            self.fill_fr(fr, idx[j] as usize, b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::IdTriple;
    use crate::parser::sparql::parse;

    /// SplitMix64.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Random `:p0`..`:p2` edges over `n` entities.
    fn graph(n: usize, edges: usize, seed: u64) -> (Dictionary, TripleStore) {
        let mut rng = Rng(seed);
        let mut d = Dictionary::new();
        let ents: Vec<u32> = (0..n)
            .map(|i| d.intern_term(&Term::iri(format!("http://ex/e{i}"))))
            .collect();
        let preds: Vec<u32> = (0..3)
            .map(|i| d.intern_predicate(&Term::iri(format!("http://ex/p{i}")).dict_key()))
            .collect();
        let mut triples = Vec::new();
        for _ in 0..edges {
            triples.push(IdTriple::new(
                ents[rng.below(n)],
                preds[rng.below(3)],
                ents[rng.below(n)],
            ));
        }
        for &p in &preds {
            triples.push(IdTriple::new(ents[0], p, ents[1]));
        }
        let mut s = TripleStore::new();
        s.bulk_load(triples);
        (d, s)
    }

    fn bgp(body: &str) -> GraphPattern {
        let q = parse(&format!(
            "PREFIX : <http://ex/> SELECT * WHERE {{ {body} }}"
        ))
        .unwrap();
        match q {
            Query::Select(s) => s.pattern,
            other => panic!("{other:?}"),
        }
    }

    fn compiled<S: TripleSource>(
        ev: &Evaluator<'_, S>,
        gp: &GraphPattern,
        layout: &VarLayout,
    ) -> (Vec<PatPlan>, Candidates) {
        let GraphPattern::Bgp(tps) = gp else {
            panic!("not a BGP")
        };
        let plans: Vec<PatPlan> = tps
            .iter()
            .map(|tp| ev.compile_pattern(tp, layout).unwrap())
            .collect();
        let cands = candidates::generate(&plans, ev.store);
        (plans, cands)
    }

    fn leaf(i: usize) -> JoinTree {
        JoinTree::Leaf(i)
    }
    fn join(l: JoinTree, r: JoinTree) -> JoinTree {
        JoinTree::Join(Box::new(l), Box::new(r))
    }

    fn copy_plans(plans: &[PatPlan]) -> Vec<PatPlan> {
        plans
            .iter()
            .map(|p| PatPlan {
                s: p.s,
                p: p.p,
                o: p.o,
            })
            .collect()
    }

    fn collect(f: impl FnOnce(&mut Sink<'_>) -> Flow) -> Vec<Binding> {
        let mut out = Vec::new();
        let _ = f(&mut |b| {
            out.push(b);
            GO
        });
        out
    }

    /// Run `stream` with a bound on `?var` that excludes every value, and
    /// return how many it checked. With `cancel`, the first key is a function
    /// that raises the evaluator's cancel flag when the first value is
    /// checked.
    fn all_excluded(
        (d, s): &(Dictionary, TripleStore),
        layout: &VarLayout,
        var: &str,
        cancel: bool,
        stream: &dyn Fn(&Evaluator<'_, TripleStore>, Bound<'_>) -> Flow,
    ) -> u64 {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let raise = std::sync::Arc::clone(&flag);
        let mut functions = crate::query::FunctionRegistry::new();
        functions.register("STOP", move |_| {
            raise.store(true, std::sync::atomic::Ordering::Relaxed);
            Some(Value::Bool(true))
        });
        let ev = Evaluator::new(d, s)
            .with_functions(functions)
            .with_cancel(flag);
        let key = if cancel { "STOP(?v)" } else { "?v" }.replace("?v", &format!("?{var}"));
        let q = format!("SELECT * WHERE {{ ?s ?p ?o }} ORDER BY {key}");
        let Query::Select(q) = parse(&q).unwrap() else {
            panic!("{q}")
        };
        let heap = HeapBound::new(&q.order_by[0], layout);
        // No value, which sorts before any.
        let unbound = order_key_tuple(&None);
        heap.follow(true, || Some(&unbound));
        let key = KeyBound::new(&heap, layout.index[var], Vec::new());
        let flow = stream(&ev, Bound::new(&key).below_work());
        assert_eq!(flow.is_break(), cancel);
        let (checked, dropped) = heap.counts();
        assert_eq!(dropped, checked);
        checked
    }

    /// A cancellation that comes while the next best match is looked for ends the
    /// enumeration: no match is handed out whose elements further down were not
    /// computed any more, whatever the number of variables below the root.
    #[test]
    fn a_cancelled_enumeration_hands_out_whole_matches_only() {
        // Variable 0 is the root, and each other one the child of the one before:
        // `id * 10 + v` is a value of `v`, and leads to that of the next one.
        for depth in 1..4usize {
            let value = |id: u32, v: usize| id * 10 + v as u32;
            let ids = 1..=3u32;
            let costs = |v: usize| {
                ids.clone()
                    .map(|id| (value(id, v), i128::from(id)))
                    .collect()
            };
            let edges = |v: usize| match v.checked_sub(1) {
                Some(parent) => {
                    let edge = |id| (value(id, parent), vec![(value(id, v), Vec::new())]);
                    ids.clone().map(edge).collect()
                }
                None => HashMap::new(),
            };
            let vars = 0..=depth;
            let tree = DpbTree {
                root: 0,
                roots: ids.clone().map(|id| value(id, 0)).collect(),
                children: vars
                    .clone()
                    .map(|v| (v + 1..=depth).take(1).collect())
                    .collect(),
                lists: vars.clone().map(edges).collect(),
                edge_pred_vars: vec![Vec::new(); depth + 1],
                // (Only the last one counts.)
                score: vars
                    .clone()
                    .map(|v| if v == depth { costs(v) } else { HashMap::new() })
                    .collect(),
                best: vars.clone().map(costs).collect(),
            };
            for before in 0..=3 {
                let flag = std::sync::atomic::AtomicBool::new(false);
                let mut all = DpbEnum::new(&tree, Some(&flag));
                let root = all.root();
                let mut matches = Vec::new();
                for i in 0..4 {
                    if i == before {
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    let Some(cost) = all.fr_get(root, i) else {
                        break;
                    };
                    let mut b = Binding::unbound(depth + 1);
                    all.fill_fr(root, i, &mut b);
                    matches.push((cost, b.iter().copied().collect::<Vec<_>>()));
                }
                let whole = |id: u32| {
                    let row = vars.clone().map(|v| Some(value(id, v))).collect::<Vec<_>>();
                    (i128::from(id), row)
                };
                let want: Vec<_> = ids.clone().take(before).map(whole).collect();
                assert_eq!(matches, want, "{depth} below the root");
            }
        }
    }

    /// The loops that drop rows without handing any on see a cancellation
    /// soon: over the start rows of a group, and over the rows a join of a
    /// bushy plan brings the bound's variable to.
    #[test]
    fn rows_the_bound_drops_poll_the_cancellation() {
        let gp = bgp("?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?d . ?d :p0 ?e");
        let layout = VarLayout::build(&gp);
        let data = graph(12, 300, 3);

        let mut row = Binding::unbound(layout.len());
        row[layout.index["a"]] = Some(1);
        let start = |ev: &Evaluator<'_, TripleStore>, bound: Bound<'_>| {
            ev.join_start(vec![row.clone(); 5000], Some(bound), &mut |b| {
                panic!("joined {b:?}")
            })
        };
        assert_eq!(all_excluded(&data, &layout, "a", false, &start), 5000);
        assert_eq!(all_excluded(&data, &layout, "a", true, &start), 1024);

        // ?e comes from the right side of the last join.
        let bushy = |ev: &Evaluator<'_, TripleStore>, bound: Bound<'_>| {
            let (plans, cands) = compiled(ev, &gp, &layout);
            let tree = join(join(leaf(0), leaf(1)), join(leaf(2), leaf(3)));
            let p = BgpPlan {
                plans,
                cands,
                exec: ExecPlan {
                    order: vec![0, 1, 2, 3],
                    tree: Some(tree.clone()),
                },
                known: Vec::new(),
                pairs: Default::default(),
                members: Default::default(),
            };
            ev.stream_join_tree(&tree, &p, None, Some(bound), &layout, &mut |b| {
                panic!("joined {b:?}")
            })
        };
        assert!(all_excluded(&data, &layout, "e", false, &bushy) > 5000);
        assert_eq!(all_excluded(&data, &layout, "e", true, &bushy), 1024);
    }

    /// A product of operands sees a cancellation within 1024 of its rows,
    /// though none of the operands is read any more and the consumer (the
    /// heap of an `ORDER BY … LIMIT`) does not look.
    #[test]
    fn products_of_operands_poll_the_cancellation() {
        let (d, s) = graph(100, 1500, 4);
        for body in [
            "?a :p0 ?b . { SELECT ?c ?d WHERE { ?c :p1 ?d } }",
            "?a :p0 ?b . OPTIONAL { ?c :p1 ?d }",
            "?a :p0 ?b . ?c :p1+ ?d",
        ] {
            let gp = bgp(body);
            let layout = VarLayout::build(&gp);
            let solutions = |cancel: bool| {
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let ev = Evaluator::new(&d, &s).with_cancel(std::sync::Arc::clone(&flag));
                let mut n = 0;
                let flow = ev.stream_pattern(&gp, &layout, None, &mut |_| {
                    n += 1;
                    flag.store(cancel, std::sync::atomic::Ordering::Relaxed);
                    GO
                });
                assert_eq!(flow.is_break(), cancel, "{body}");
                n
            };
            assert!(solutions(false) > 100_000, "{body}");
            assert!(solutions(true) <= 1024, "{body}");
        }
    }

    /// In a bushy plan the bound is checked at the leaf or the join of the
    /// streamed path that brings its variable, wherever that is: exactly the
    /// rows whose key is not worse remain, in order.
    #[test]
    fn bushy_plans_drop_the_excluded_rows_only() {
        let gp = bgp("?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?d . ?d :p0 ?e");
        let layout = VarLayout::build(&gp);
        let trees = [
            join(join(leaf(0), leaf(1)), join(leaf(2), leaf(3))),
            join(leaf(2), join(leaf(0), join(leaf(3), leaf(1)))),
            join(join(leaf(3), leaf(2)), join(leaf(1), leaf(0))),
        ];
        for seed in 0..4 {
            let (d, s) = graph(9, 60, seed);
            let ev = Evaluator::new(&d, &s);
            let worst = order_key_tuple(&Some(Value::Iri("http://ex/e4".into())));
            for tree in &trees {
                let (plans, cands) = compiled(&ev, &gp, &layout);
                let p = BgpPlan {
                    plans,
                    cands,
                    exec: ExecPlan {
                        order: vec![0, 1, 2, 3],
                        tree: Some(tree.clone()),
                    },
                    known: Vec::new(),
                    pairs: Default::default(),
                    members: Default::default(),
                };
                let full = ev.eval_join_tree(tree, &p, &layout, None).0;
                for var in ["a", "b", "c", "d", "e"] {
                    let v = layout.index[var];
                    let q = format!("SELECT * WHERE {{ ?s ?p ?o }} ORDER BY ?{var}");
                    let Query::Select(q) = parse(&q).unwrap() else {
                        panic!("{q}")
                    };
                    let heap = HeapBound::new(&q.order_by[0], &layout);
                    heap.follow(true, || Some(&worst));
                    let key = KeyBound::new(&heap, v, Vec::new());
                    let kept: Vec<Binding> = full
                        .iter()
                        .filter(|b| {
                            let value = b[v].and_then(|id| ev.id_to_value(id, false));
                            order_key_tuple(&value) <= worst
                        })
                        .cloned()
                        .collect();
                    assert!(kept.len() < full.len());
                    let bound = Bound::new(&key).below_work();
                    let streamed = collect(|sink| {
                        ev.stream_join_tree(tree, &p, None, Some(bound), &layout, sink)
                    });
                    assert_eq!(streamed, kept, "?{var}, {tree:?}");
                    assert!(heap.counts().1 > 0);
                }
            }
        }
    }

    #[test]
    fn plans_stream_in_the_materialized_order_and_positions_agree() {
        let gp = bgp("?a :p0 ?b . ?b :p1 ?c . ?c :p2 ?d . ?d :p0 ?e");
        for seed in 0..6 {
            let (d, s) = graph(9, 40, seed);
            let ev = Evaluator::new(&d, &s);
            let layout = VarLayout::build(&gp);
            let (plans, cands) = compiled(&ev, &gp, &layout);
            let trees = [
                join(join(leaf(0), leaf(1)), join(leaf(2), leaf(3))),
                join(leaf(2), join(leaf(0), join(leaf(3), leaf(1)))),
                join(join(leaf(3), leaf(2)), join(leaf(1), leaf(0))),
            ];
            for tree in trees {
                let p = BgpPlan {
                    plans: copy_plans(&plans),
                    cands: cands.clone(),
                    exec: ExecPlan {
                        order: vec![0, 1, 2, 3],
                        tree: Some(tree.clone()),
                    },
                    known: Vec::new(),
                    pairs: Default::default(),
                    members: Default::default(),
                };
                let full = ev.eval_join_tree(&tree, &p, &layout, None).0;
                let streamed =
                    collect(|sink| ev.stream_join_tree(&tree, &p, None, None, &layout, sink));
                assert_eq!(streamed, full, "{tree:?}");
                let pos = ev.solution_positions(&p, &full, layout.len()).unwrap();
                assert!(pos.windows(2).all(|w| w[0] < w[1]), "{tree:?}");
            }
            for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2], [2, 0, 3, 1]] {
                let mut full = vec![Binding::unbound(layout.len())];
                for &pi in &order {
                    let mut next = Vec::new();
                    for b in &full {
                        ev.extend(b, &plans[pi], &cands, &Members::default(), &mut next);
                    }
                    full = next;
                }
                let p = BgpPlan {
                    plans: copy_plans(&plans),
                    cands: cands.clone(),
                    exec: ExecPlan {
                        order: order.to_vec(),
                        tree: None,
                    },
                    known: Vec::new(),
                    pairs: Default::default(),
                    members: Default::default(),
                };
                let streamed = collect(|sink| {
                    ev.stream_left_deep(&p, None, None, 0, Binding::unbound(layout.len()), sink)
                });
                assert_eq!(streamed, full, "{order:?}");
                let pos = ev.solution_positions(&p, &full, layout.len()).unwrap();
                assert!(pos.windows(2).all(|w| w[0] < w[1]), "{order:?}");
            }
        }
    }

    /// The streaming paths answer a `?s p ?o` scan from small candidate sets
    /// by lookups (as `extend` does): the same solutions, in the same order,
    /// as scanning the predicate and filtering each triple by the candidates.
    #[test]
    fn streaming_candidate_lookups_equal_the_filtered_scan() {
        let mut state = 0x7095_u64;
        let mut next = move |n: u32| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % u64::from(n)) as u32
        };
        let mut store = TripleStore::new();
        store.bulk_load((0..6000).map(|_| IdTriple::new(next(400), next(3), next(500))));
        let dict = Dictionary::new();
        let ev = Evaluator::new(&dict, &store);
        let layout = VarLayout::build(&bgp("?a :p0 ?b"));
        assert_eq!(layout.len(), 2);
        for round in 0..45 {
            let p = next(3);
            let plan = PatPlan {
                s: Slot::Var(0),
                p: Slot::Const(p),
                o: Slot::Var(if round % 7 == 0 { 0 } else { 1 }),
            };
            let mut set = |n: u32, range: u32| -> Vec<u32> {
                let mut v: Vec<u32> = (0..n).map(|_| next(range)).collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            let mut cands = Candidates::default();
            match round % 3 {
                0 => {
                    cands.insert(0, set(20, 400).into());
                }
                1 => {
                    cands.insert(1, set(15, 500).into());
                }
                _ => {
                    cands.insert(0, set(30, 400).into());
                    cands.insert(1, set(200, 500).into());
                }
            }
            let empty = Binding::unbound(2);
            let mut want = Vec::new();
            for (s, pr, o) in ev.candidate_triples(&empty, &plan) {
                if !cand_ok(&plan.s, s, &cands) || !cand_ok(&plan.o, o, &cands) {
                    continue;
                }
                let mut nb = empty.clone();
                if unify(&mut nb, &plan.s, s)
                    && unify(&mut nb, &plan.p, pr)
                    && unify(&mut nb, &plan.o, o)
                {
                    want.push(nb);
                }
            }
            let bp = BgpPlan {
                plans: copy_plans(std::slice::from_ref(&plan)),
                cands,
                exec: ExecPlan {
                    order: vec![0],
                    tree: None,
                },
                known: Vec::new(),
                pairs: Default::default(),
                members: Default::default(),
            };
            let left_deep =
                collect(|sink| ev.stream_left_deep(&bp, None, None, 0, empty.clone(), sink));
            assert_eq!(left_deep, want, "left-deep, round {round}");
            let tree =
                collect(|sink| ev.stream_join_tree(&leaf(0), &bp, None, None, &layout, sink));
            assert_eq!(tree, want, "join-tree leaf, round {round}");
        }
    }

    /// The join order `eval_join` used before it was factored out.
    fn original_join_order(parts: &[(usize, Vec<usize>)]) -> Vec<usize> {
        let mut parts: Vec<(usize, Vec<usize>, usize)> = parts
            .iter()
            .enumerate()
            .map(|(i, (n, v))| (*n, v.clone(), i))
            .collect();
        let start = (0..parts.len()).min_by_key(|&i| parts[i].0).unwrap_or(0);
        let (_, mut acc_vars, first) = parts.swap_remove(start);
        let mut order = vec![first];
        while !parts.is_empty() {
            let pick = (0..parts.len())
                .min_by_key(|&i| {
                    let connected = parts[i].1.iter().any(|v| acc_vars.contains(v));
                    (!connected as u8, parts[i].0)
                })
                .unwrap();
            let (_, rv, idx) = parts.swap_remove(pick);
            for v in rv {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
            order.push(idx);
        }
        order
    }

    #[test]
    fn greedy_join_order_is_the_original_order() {
        let mut rng = Rng(5);
        for _ in 0..2000 {
            let n = 1 + rng.below(7);
            let parts: Vec<(usize, Vec<usize>)> = (0..n)
                .map(|_| {
                    let vars = (0..rng.below(3)).map(|_| rng.below(6)).collect();
                    (rng.below(4), vars)
                })
                .collect();
            let meta: Vec<(usize, &[usize])> =
                parts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
            assert_eq!(
                greedy_join_order(&meta),
                original_join_order(&parts),
                "{parts:?}"
            );
        }
    }

    #[test]
    fn probe_pairs_like_join_sets() {
        let mut rng = Rng(9);
        let width = 5;
        let rows = |vars: &[usize], rng: &mut Rng| -> Vec<Binding> {
            (0..rng.below(8))
                .map(|_| {
                    let mut b = Binding::unbound(width);
                    for &v in vars {
                        if rng.below(5) != 0 {
                            b[v] = Some(rng.below(3) as u32);
                        }
                    }
                    b
                })
                .collect()
        };
        for _ in 0..500 {
            let lvars: Vec<usize> = (0..width).filter(|_| rng.below(2) == 0).collect();
            let rvars: Vec<usize> = (0..width).filter(|_| rng.below(2) == 0).collect();
            let left = rows(&lvars, &mut rng);
            let right = rows(&rvars, &mut rng);
            let shared: Vec<usize> = lvars
                .iter()
                .copied()
                .filter(|v| rvars.contains(v))
                .collect();
            let expected = join_sets(&left, &lvars, &right, &rvars);
            let probe = Probe::new(right.clone(), &shared);
            let mut got = Vec::new();
            for l in &left {
                let _ = probe.for_each_compatible(l, &|| false, &mut |m| {
                    got.push(m);
                    GO
                });
            }
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn linear_keys() {
        let order = |e: &str| {
            let q = parse(&format!(
                "SELECT * WHERE {{ ?x ?p ?y . ?y ?q ?z }} ORDER BY ({e})"
            ))
            .unwrap();
            let Query::Select(s) = q else { panic!() };
            let layout = VarLayout::build(&s.pattern);
            let key = linear_key(&s.order_by[0].expr, &layout);
            key.map(|k| {
                let coef: Vec<(String, i128)> = k
                    .coef
                    .iter()
                    .map(|(&v, &c)| (layout.names[v].clone(), c))
                    .collect();
                (coef, k.vars.len(), k.constant)
            })
        };
        let x = |c| ("x".to_string(), c);
        let y = |c| ("y".to_string(), c);
        let z = |c| ("z".to_string(), c);
        assert_eq!(order("?x"), Some((vec![x(1)], 1, 0)));
        assert_eq!(order("2*?x - 3*?y + 5"), Some((vec![x(2), y(-3)], 2, 5)));
        assert_eq!(order("(?x - ?y) * -2"), Some((vec![x(-2), y(2)], 2, 0)));
        assert_eq!(order("-(?x + ?z) + +?x"), Some((vec![x(0), z(-1)], 2, 0)));
        assert_eq!(order("0 * ?y"), Some((vec![y(0)], 1, 0)));
        assert_eq!(order("?x * ?y"), None);
        assert_eq!(order("?x + 0.5"), None);
        assert_eq!(order("?x / 2"), None);
        assert_eq!(order("ABS(?x)"), None);
        assert_eq!(order("?nope + 1"), None);
        assert_eq!(order("?x * 4294967297"), None, "coefficient bound");
    }

    #[test]
    fn first_step_solutions_never_exceed_what_the_first_pattern_yields() {
        let v = Slot::Var;
        let c = Slot::Const;
        let pat = |s, p, o| PatPlan { s, p, o };
        let mut cands = Candidates::default();
        cands.insert(0, vec![3, 5, 9].into());
        // No candidate set on its variables: every triple it matches.
        assert_eq!(first_step_solutions(&pat(v(1), c(2), v(2)), &cands, 40), 40);
        assert_eq!(first_step_solutions(&pat(v(1), c(2), c(7)), &cands, 40), 40);
        // One variable, the others constant: its candidates, each one of the
        // matched triples.
        assert_eq!(first_step_solutions(&pat(v(0), c(2), c(7)), &cands, 40), 3);
        assert_eq!(first_step_solutions(&pat(c(7), c(2), v(0)), &cands, 40), 3);
        // A candidate set on one of two variables, or a repeated variable:
        // not known.
        assert_eq!(first_step_solutions(&pat(v(0), c(2), v(1)), &cands, 40), 0);
        assert_eq!(first_step_solutions(&pat(v(1), c(2), v(0)), &cands, 40), 0);
        assert_eq!(first_step_solutions(&pat(v(1), c(2), v(1)), &cands, 40), 0);
        assert_eq!(first_step_solutions(&pat(v(1), v(1), c(7)), &cands, 40), 0);
    }
}
