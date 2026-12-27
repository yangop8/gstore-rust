//! BGP evaluation, joins, FILTER, and solution modifiers.
//!
//! Corresponds to gStore's `GeneralEvaluation` + `Database/Executor`/`Join`.
//! The pipeline:
//!
//! 1. Resolve each triple pattern's constants to ids (a missing constant makes
//!    the whole conjunctive BGP empty).
//! 2. (Optional) use the VS-tree to pre-compute candidate id sets for entity
//!    variables — a sound superset filter pushed into the join.
//! 3. Cost-based join ordering (see [`crate::query::optimizer`]), with the
//!    selectivity of the FILTER conjuncts pushed into the BGP.
//! 4. Iteratively extend partial bindings by indexed lookups + unification,
//!    checking the conjuncts of a FILTER over the BGP as soon as their
//!    variables are bound (module `filter_push`).
//! 5. Apply the remaining FILTERs, ORDER BY, DISTINCT, OFFSET/LIMIT, and
//!    projection.
//!
//! # Advanced graph functions (gStore 1.4)
//!
//! Upstream's advanced functions — `shortestPath(?x, <b>, true, {<p>})`,
//! `PR(true, {}, 10, alpha=0.85, maxIter=100, tol=0.001)`, `WCC({})`, … (the
//! parser's [`Expr::GraphFn`]) — are evaluated as upstream's
//! `GeneralEvaluation::getFinalResult` does, by the engine-independent library
//! [`crate::analytics::gfun`] over the per-predicate
//! [`CsrGraph`]:
//!
//! * **Where.** Only as the whole expression of a SELECT projection,
//!   `(f(…) AS ?v)`. Upstream also *parses* `simpleCycleBoolean`,
//!   `cycleBoolean`, `shortestPathLen` and `kHopReachable` inside FILTER but
//!   never evaluates them there (no case in `TempResult::doComp`); here any
//!   nested use is a query error that points to the legacy `rs:` function.
//! * **Arguments.** A variable vertex argument contributes the *distinct*
//!   values it is bound to across the WHERE solutions, in first-appearance
//!   order (rows where it is unbound are skipped; a variable bound only by
//!   `BIND` has no usable value at all, whatever it computes, because
//!   upstream keeps BIND results in string columns and skips them; another
//!   computed value that is not a stored term is skipped too; a stored
//!   literal is passed as an edge-less vertex, as upstream passes its literal
//!   id); a constant IRI is one vertex (unknown → upstream's `INVALID` id,
//!   [`GNode::MISSING`]). Two vertex arguments are evaluated over the
//!   cross product of their distinct values; a vertex variable without any
//!   usable value gives no entry (`{"paths":[]}`, `false` for
//!   `cycleBoolean`), as upstream's loop never runs. The `predSet` resolves
//!   against the dictionary (`{}` = every predicate, `!<p>` = every
//!   predicate but these, unknown IRIs dropped).
//! * **Row shape** (GE:1508-2050, GE:2546-3108). A lone projected function
//!   yields exactly one row computed over all solutions; next to other
//!   projections there is one row per solution and the function's value is
//!   on the *last* one only (WHERE order, before ORDER BY), the other rows
//!   leave it unbound; with GROUP BY it is computed once per group. ORDER BY
//!   variables that are not projected count as projections, because upstream
//!   appends them to its projection list. With no solutions — including
//!   `WHERE {}`, which upstream evaluates to an empty table — a lone function
//!   is evaluated once with its variables read as IRIs (so they are missing
//!   vertices; `kHopNeighbor` then names its list `"dst"`, as upstream's
//!   separate code path does) and anything else yields no row. DISTINCT,
//!   OFFSET and LIMIT apply to the rows as usual. Next to standard aggregates
//!   (`COUNT` …) without GROUP BY the query keeps SPARQL's one-row aggregate
//!   semantics (upstream would emit one mostly empty row per solution).
//! * **LIMIT pushdown.** When the WHERE clause is a single BGP (triple
//!   patterns only) with a LIMIT and no ORDER BY, upstream stops the BGP
//!   after LIMIT rows (`singleBGP` + the `limitK` strategy; OFFSET is not
//!   added), so the functions — and GROUP BY, aggregates and the row shape
//!   above — see only the first LIMIT solutions (in this engine's solution
//!   order; upstream's depends on its join order). OFFSET and LIMIT then
//!   apply to the rows as usual.
//! * **HAVING.** Upstream treats a projected function as an aggregate, so
//!   without GROUP BY the solutions form one group and a failing HAVING
//!   leaves every function value unbound (the rows stay).
//! * **Values.** The `{"paths":[…]}` JSON text is a plain literal, exactly as
//!   upstream emits it; `cycleBoolean` is an `xsd:boolean`;
//!   `confidenceDegree`'s JSON array (upstream's `pfn_type`, which replaces
//!   the whole upstream response) is a plain literal too.
//! * **CSR.** [`Database`](crate::Database) hands its cached CSR to the
//!   evaluator ([`Evaluator::with_csr_provider`]): it is built on the first
//!   graph-function query after a data change and shared by later queries.
//! * **Cancellation.** The library polls the evaluator's cancel flag.
//!
//!
//! # PFN calls
//!
//! `PFN.name({…})` — a user's personalized function ([`crate::pfn`]) — is
//! evaluated with upstream's projection shape (whole SELECT projection only;
//! over solutions one row per solution with the value on the last — also
//! when it is the lone projection, where a graph function gives one row —
//! per group with GROUP BY, once with its argument as written when there is
//! no solution). A failing call inside a sub-SELECT fails the query. Its
//! arguments follow upstream's `pfnQueryByVar` (see [`crate::pfn::call`]);
//! the value is a plain literal with the function's output (no solutions) or
//! the JSON array of its outputs. The function comes from the caller set
//! with [`Evaluator::with_pfn`] — a query reaches only its own user's
//! functions — and runs over the shared CSR under the cancel flag and the
//! graph-function output bound.
//!
//! # IRI function calls
//!
//! `<iri>(…)` / `pfx:name(…)` ([`Expr::IriCall`]) is, in order: a legacy
//! gstore-rust graph built-in in the predeclared `rs:` namespace
//! (`<urn:gstore-rust:fn:NAME>`, e.g. `rs:SSSPLEN(<a>, <b>)`, unchanged
//! semantics, usable anywhere); a SPARQL 1.1 XSD constructor cast
//! (`xsd:string`, `xsd:integer`, `xsd:decimal`, `xsd:double`, `xsd:float`,
//! `xsd:boolean`, `xsd:dateTime`, and `xsd:date`; a cast the §17.5 table
//! forbids or an invalid lexical form is an expression error, i.e. unbound);
//! or a user function registered on the [`Database`](crate::Database) under
//! the full IRI or its local name. Any other IRI call is a query error.
//!
//! # SPARQL 1.1 details
//!
//! * `IN` / `NOT IN` follow §17.4.1.9-10: `=` on each member, where two
//!   terms that are not both literals are simply unequal (RDFterm-equal) and
//!   two incomparable literals are a type error; an error only counts when
//!   no member is equal (see `eval_in`).
//! * A trailing `VALUES` block ([`SelectQuery::values`]) joins the WHERE
//!   solutions of a query without grouping; after GROUP BY / aggregation it
//!   joins the aggregated rows on their projected names (a VALUES variable
//!   that is not a result column only multiplies the rows), before ORDER BY.
//! * A hidden blank-node variable ([`ANON_VAR_PREFIX`], from `[ … ]` /
//!   `( … )`) never shows in `SELECT *` / `DESCRIBE *`; in a CONSTRUCT or
//!   INSERT template, one the solution does not bind is a fresh blank node per
//!   solution.
//! * gStore's `CONTAINALL` / `CONTAINANY` test `xsd:list` literals (see
//!   `eval_contain`).
//!
//! # Aggregate queries
//!
//! A SELECT is an aggregate query when it has `GROUP BY`, an aggregate in a
//! SELECT expression, `HAVING`, or an aggregate in `ORDER BY` (the last two
//! form one implicit group). As SPARQL 1.1 §18.2.4.1 specifies, every
//! aggregate in the SELECT expressions, `HAVING` and `ORDER BY` is computed
//! once per group into a hidden column of the group's row, and the
//! expressions are then evaluated over that row like any other expression —
//! so built-ins, casts, arithmetic, `IF` and `COALESCE` wrap aggregates
//! freely (`ROUND(AVG(?x))`, `(SUM(?a)/COUNT(?a) AS ?avg)`,
//! `HAVING (STR(COUNT(*)) = "2")`, `ORDER BY DESC(SUM(?x))`). SELECT
//! expressions are evaluated left to right, so a later one may use an earlier
//! alias, and `ORDER BY` may use any alias. `GROUP BY ?v` groups by the term
//! `?v` is bound to (two different terms with equal values, such as
//! `"1"^^xsd:integer` and `"01"^^xsd:integer`, are different groups). A
//! variable that is neither grouped nor aggregated reads its value in the
//! group's first solution (SPARQL would reject the query).
//!
//! The groups come in the order of their first solutions, each group's
//! solutions in WHERE order. What the evaluator does to aggregate faster
//! (module `aggregate`, source `src/query/aggregate.rs`) changes neither the
//! rows nor their order: a SELECT whose only results are `COUNT(*)`,
//! `COUNT(?v)` or `COUNT(DISTINCT ?v)` counts the streamed solutions
//! without storing them, or over a single triple pattern reads the store's
//! exact statistics (module `index_agg`); counts per value of one variable
//! of a single triple pattern are read as the runs of an index, and sorted
//! as far as `LIMIT` shows them (the same module); `COUNT(?v)` and
//! `COUNT(DISTINCT ?v)` count the bound ids without decoding a term;
//! `GROUP BY` keys on ids; `ORDER BY` computes each row's sort keys once —
//! those of a sub-SELECT only if the query around it can see them; and
//! `ORDER BY … LIMIT` after `GROUP BY` keeps only the best group rows in a
//! bounded heap.
//!
//! # Arithmetic
//!
//! Numbers follow XPath type promotion (see [`Value`]). Dividing two integers
//! gives an `xsd:decimal` by default (`7/2` = `3.5`); upstream gStore's
//! truncating integer division (`7/2` = `3`, also inside `AVG`) is an opt-in
//! mode, [`Evaluator::with_integer_division`] /
//! [`Database::set_integer_division`](crate::Database::set_integer_division).
//!
//! # LIMIT, ORDER BY … LIMIT, ASK and EXISTS
//!
//! Step 5 above does not always materialize everything (module `topk`,
//! source `src/query/topk.rs`): a SELECT or CONSTRUCT with `LIMIT` and no
//! `ORDER BY`, `ASK` and `EXISTS` stream their solutions and stop early —
//! each pattern's triples are read through the store's lazy scans
//! ([`TripleSource::for_each_triple`] and the other `for_each_*`), so a scan
//! stops where the solutions stop;
//! `ORDER BY … LIMIT k` keeps the best `OFFSET + k` solutions in a bounded
//! heap; and `ORDER BY` of an integer linear expression over a tree-shaped
//! BGP enumerates matches in key order (upstream's DP-B). Each returns the
//! exact rows, in the exact order, of the full evaluation — ties keep their
//! WHERE order — and [`TopKOptions`] switches them off
//! ([`Evaluator::with_topk_options`] /
//! [`Database::set_topk_options`](crate::Database::set_topk_options));
//! [`EvalStats`] counts the work. The same switches govern the counts
//! without the solutions and the group-row heap of aggregate queries (see
//! "Aggregate queries").
//!
//! # SPARQL Update templates
//!
//! [`Evaluator::eval_update_modify`] instantiates `DELETE`/`INSERT` quad
//! templates (`GRAPH <g> { … }` / `GRAPH ?g { … }` blocks included) per WHERE
//! solution; the [`Database`](crate::Database) chooses the WHERE dataset
//! (`WITH`, `USING`, `USING NAMED`) and applies the quads.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::analytics::csr::CsrGraph;
use crate::analytics::gfun::{self, GCall, GFnKind, GFunCtx, GFunValue, GNode};
use crate::analytics::{GraphView, Interrupt};
use crate::dict::{Dictionary, Space, TermStr};
use crate::error::{GStoreError, Result};
use crate::kvstore::{string_index, StringIndex};
use crate::model::id::is_entity_id;
use crate::model::id::{PredId, LITERAL_FIRST_ID};
use crate::model::{Term, Triple};
use crate::parser::sparql::ast::*;
use crate::parser::sparql::{builtins, rs_function_name, RS_NAMESPACE};
use crate::signature::{EdgeDir, Signature, VsTree};
use crate::store::read_scope::{self, note_read_error};
use crate::store::{
    EarlyReader, GroupSide, IdVisitor, LentIds, PairVisitor, TripleSource, TripleStore,
    TripleVisitor,
};

use super::candidates::{self, Candidates, MergeCursor, SubstringConstraints};
use super::count_memo::CountMemo;
use super::functions::FunctionRegistry;
use super::hash;
use super::members::{self, Members, Tests};
use super::optimizer::{self, ExecPlan, FilterEstimates, JoinMethod, JoinTree};
use super::results::{QueryResult, ResultSet};
use super::value::{
    format_xsd_datetime_utc, is_decimal_lexical, is_integer_lexical, key_term, order_key,
    parse_datetime_parts, parse_xsd_double, to_f32_precision, xsd_float_lexical, DateTimeParts,
    IntegerDivision, NumericFn, Value, XSD_FLOAT,
};
use super::vs_policy::{self, VsPolicy};

// Top-K, bounded-heap ORDER BY and early termination for LIMIT / ASK /
// EXISTS (docs/GAP_PLAN.md §3.4). A child module so it can drive the private
// BGP/join machinery below.
#[path = "topk.rs"]
mod topk;

// The bound a full top-k heap puts on the evaluation of its pattern: partial
// solutions whose first ORDER BY key is already too bad are dropped where the
// plan binds it. A child module for the same reason as `topk`.
#[path = "key_bound.rs"]
mod key_bound;

// A top-k query evaluated from the best values of its first ORDER BY key on,
// where the store keeps them in order. A child module for the same reason.
#[path = "best_first.rs"]
mod best_first;
#[doc(hidden)]
pub use best_first::{best_first_on_this_thread, BestFirst, BestFirstGuard};

// The making of such an order. A child module for the same reason.
#[path = "value_order.rs"]
mod value_order;

// Aggregation and sorting without full-materialization costs: counts from
// the store or streamed, COUNT(?v) on ids, cheap GROUP BY keys, the best
// group rows in a heap, ORDER BY keys computed once. A child module for the
// same reason as `topk`.
#[path = "aggregate.rs"]
mod aggregate;
use topk::PreparedBgp;
pub use topk::{force_streaming_on_this_thread, DpbMode, EvalStats, TopKOptions};

// Aggregates answered from the store's indexes and statistics, without
// producing the solutions. A child module for the same reason.
#[path = "index_agg.rs"]
mod index_agg;

// Rows ordered by several ORDER BY keys, one key at a time. A child module
// for the same reason.
#[path = "key_order.rs"]
mod key_order;

// The hash index of OPTIONAL, MINUS and the joins over maybe-unbound
// variables, shared by both executors (review sparqlconf#2 / query#10).
#[path = "probe.rs"]
mod probe;
use probe::RowIndex;

// The row type: a solution's slots inline up to `row::INLINE` variables,
// in a `Vec` above that (K.9).
#[path = "row.rs"]
mod row;
use row::Binding;

// Sideways information passing: an OPTIONAL's right side and a group's
// counted operands evaluated restricted to the values the solutions before
// them bind, in the order of their full evaluation. A child module so it
// can drive the private BGP machinery.
#[path = "sip.rs"]
mod sip;
use sip::Restriction;
#[doc(hidden)]
pub use sip::{sip_mode_on_this_thread, SipMode, SipModeGuard};

// FILTER pushdown: the conjuncts of a FILTER over a BGP checked inside its
// joins as soon as their variables are bound, and their selectivity handed
// to the optimizer. A child module so it can drive the private BGP
// machinery.
#[path = "filter_push.rs"]
mod filter_push;
#[doc(hidden)]
pub use filter_push::{filter_pushdown_on_this_thread, FilterPushdown, FilterPushdownGuard};
use filter_push::{BgpFilter, Schedule};

// Tests of a variable against constants, decided on the dictionary's string of
// the term it is bound to. A child module for the same reason.
#[path = "term_test.rs"]
mod term_test;

// The same tests on the terms of an out-of-core dictionary, a batch at a time.
// A child module for the same reason.
#[path = "term_batch.rs"]
mod term_batch;
#[doc(hidden)]
pub use term_batch::{term_batches_on_this_thread, TermBatches, TermBatchesGuard};

// Value sets: the values a pushed FILTER admits for a variable, found before
// the BGP runs, cut the candidate sets its plan starts from. A child module so
// it can drive the private BGP machinery.
#[path = "value_sets.rs"]
mod value_sets;
#[doc(hidden)]
pub use value_sets::{value_sets_on_this_thread, ValueSets, ValueSetsGuard};

// The candidates of substring FILTERs: from an index of the dictionary, or
// from reading it. A child module so it can drive the private BGP machinery.
#[path = "substrings.rs"]
mod substrings;
#[doc(hidden)]
pub use substrings::{substring_scans, substring_scans_on_this_thread, SubstringScansGuard};
pub(crate) use substrings::{IdList, ListKey, ScannedLists, SubstringSource};

// One step of a left-deep plan: a look-up per row, or the predicate's pair
// list read once for all of them. A child module for the same reason.
#[path = "list_step.rs"]
mod list_step;
#[doc(hidden)]
pub use list_step::{step_lists_on_this_thread, StepLists, StepListsGuard};

/// `xsd:dateTime`, the datatype produced by `NOW()`.
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
/// `xsd:dayTimeDuration`, the datatype produced by `TIMEZONE()`.
const XSD_DAYTIMEDURATION: &str = "http://www.w3.org/2001/XMLSchema#dayTimeDuration";

/// Variable bookkeeping shared across a query evaluation.
struct VarLayout {
    /// Variable name → dense index.
    index: HashMap<String, usize>,
    /// Index → name, in first-appearance order (drives `SELECT *`).
    names: Vec<String>,
    /// Whether each variable's ids are *predicate*-dictionary ids (→ resolve
    /// them via the predicate dictionary rather than the entity/literal one):
    /// true for a variable that appears only in predicate position.
    is_pred: Vec<bool>,
    /// Mixed variables: a variable in predicate position that is also bound
    /// some other way (subject/object, BIND, VALUES, sub-SELECT, GRAPH, …).
    /// Its own slot holds entity/literal-space ids (`is_pred` false) and its
    /// predicate-position occurrences bind the hidden predicate-space slot
    /// it maps to here; [`Evaluator::eval_bgp_constrained`] keeps the two
    /// in step (same RDF term), so joins never compare a predicate id with
    /// an entity id.
    pred_alias: HashMap<usize, usize>,
}

/// Name prefix of the hidden predicate-space slot of a mixed variable (see
/// [`VarLayout::pred_alias`]); a SPARQL variable name cannot contain NUL.
const PRED_ALIAS_PREFIX: &str = "\u{0}pred:";

/// A variable's exact candidate set is refined by probing the in-memory
/// VS-tree entry by entry, instead of walking the tree, when it holds at most
/// `max(PROBE_MIN_CANDIDATES, indexed entities / 32)` ids (see
/// `refine_candidates_with_vstree`).
const PROBE_MIN_CANDIDATES: usize = 1024;

// The cost of one store lookup in posting-list entries (see
// `candidates::LOOKUP_COST`), for the choice between looking candidates up
// and merging posting lists when the VS-tree's predicate bits are tested
// against the store (`retain_with_classes`).
use candidates::LOOKUP_COST;

/// One predicate bit of a query signature, in one direction, with the
/// store's predicates (those with a triple) whose edges set it: an entity's
/// signature has the bit iff the entity has an edge in `dir` with one of
/// `preds` (several predicates can share a bit).
struct BitClass {
    dir: EdgeDir,
    preds: Vec<PredId>,
    /// The triples of `preds`: the length of their posting lists.
    card: u64,
}

/// Where the subject/object variables of a BGP occur, for `Auto`'s seed
/// decisions (`refine_candidates_with_vstree`): whether the plan can read a
/// variable's candidate set at all ([`optimizer::plan_reads_candidates`]).
struct SeedOccurrences {
    /// Per variable index (of the query's layout).
    vars: Vec<optimizer::Occurrence>,
    /// Some variable occupies two or more subject/object slots.
    join_node: bool,
    /// The BGP's patterns.
    patterns: usize,
    /// The query's variables (the planner's `num_vars`).
    num_vars: usize,
}

impl SeedOccurrences {
    /// The occurrences in `tps`, whose plan is chosen with the filter
    /// `estimates` of the FILTER conjuncts pushed into it (none: empty).
    fn new(
        tps: &[TriplePattern],
        layout: &VarLayout,
        estimates: &FilterEstimates,
    ) -> SeedOccurrences {
        let mut vars: Vec<optimizer::Occurrence> = (0..layout.len())
            .map(|v| optimizer::Occurrence {
                patterns: 0,
                slots: 0,
                filter_eq: estimates.has_equality(v),
            })
            .collect();
        for tp in tps {
            // The subject/object slots `compile_node_slot` gives this
            // variable (a mixed variable's predicate slot is another one).
            let slot = |t: &PatternTerm| match t {
                PatternTerm::Var(v) => Some(layout.index[v]),
                PatternTerm::Term(_) => None,
            };
            let (s, o) = (slot(&tp.subject), slot(&tp.object));
            for v in [s, o].into_iter().flatten() {
                vars[v].slots += 1;
            }
            for v in [s, o.filter(|&o| Some(o) != s)].into_iter().flatten() {
                vars[v].patterns += 1;
            }
        }
        let join_node = vars.iter().any(|o| o.slots >= 2);
        SeedOccurrences {
            vars,
            join_node,
            patterns: tps.len(),
            num_vars: layout.len(),
        }
    }

    /// Whether the plan of the BGP can read the candidate set of `var`.
    fn plan_reads(&self, var: usize) -> bool {
        optimizer::plan_reads_candidates(
            self.patterns,
            self.num_vars,
            self.vars[var],
            self.join_node,
        )
    }
}

/// Keep the members of `set` that `members` holds (both sorted, distinct):
/// a binary search per member of the one that is much smaller than the other,
/// else one merge pass over both.
fn retain_sorted(set: &mut Vec<u32>, members: &[u32]) {
    let (n, m) = (set.len(), members.len());
    let searches = |of: usize, among: usize| {
        let depth = (usize::BITS - among.leading_zeros()) as usize;
        of < among && of.saturating_mul(depth) < n + m
    };
    if searches(n, m) {
        set.retain(|x| members.binary_search(x).is_ok());
        return;
    }
    if searches(m, n) {
        // The members found so far take the places before `kept`; what may
        // still be found lies behind them, in order.
        let mut kept = 0;
        for &x in members {
            if set[kept..].binary_search(&x).is_ok() {
                set[kept] = x;
                kept += 1;
            }
        }
        set.truncate(kept);
        return;
    }
    let mut j = 0;
    set.retain(|&x| {
        while j < m && members[j] < x {
            j += 1;
        }
        j < m && members[j] == x
    });
}

/// The ids in both lists (sorted, distinct), in the room of one of them that is
/// not the store's, if there is one.
fn in_both(a: LentIds, b: LentIds) -> LentIds {
    let (mut own, other) = match (a.try_into_vec(), b) {
        (Ok(a), b) => (a, b),
        (Err(a), b) => match b.try_into_vec() {
            Ok(b) => (b, a),
            Err(b) => return candidates::sorted_intersect(&a, &b).into(),
        },
    };
    retain_sorted(&mut own, &other);
    own.into()
}

/// [`retain_sorted`] for a candidate set. One the store keeps is left as it
/// is; the variable gets the members in both as a set of its own.
fn narrow(set: &mut Arc<Vec<u32>>, members: &[u32]) {
    match Arc::get_mut(set) {
        Some(own) => retain_sorted(own, members),
        None => *set = Arc::new(candidates::sorted_intersect(set, members)),
    }
}

/// The cost, in posting-list entries, of testing `members` entities for
/// `class` by looking each up (`retain_with_classes`): one `po_by_s` of
/// `out_degree` entries per member for an out-direction class (one covers
/// every such class), one `count_s_by_po` per member and predicate of an
/// in-direction one.
fn class_lookups(class: &BitClass, members: u64, out_degree: u64) -> u64 {
    match class.dir {
        EdgeDir::Out => members.saturating_mul(LOOKUP_COST + out_degree),
        EdgeDir::In => members.saturating_mul(LOOKUP_COST * class.preds.len() as u64),
    }
}

/// The least work a plan of the BGP `plans` starts with: a full scan of one
/// pattern (the index range it reads, contract C1) and one lookup per
/// triple scanned for the next step — `card × (1 + LOOKUP_COST)`, least over
/// the patterns. What `Auto` weighs an out-of-core seed's listing against
/// (`refine_candidates_with_vstree`): a listing within it at most doubles
/// that start, and spares the scan of a variable whose populations barely
/// overlap.
fn cheapest_start(plans: &[PatPlan], counts: &impl TripleSource) -> u64 {
    plans
        .iter()
        .map(|p| (optimizer::pattern_card(p, counts) as u64).saturating_mul(1 + LOOKUP_COST))
        .min()
        .unwrap_or(u64::MAX)
}

/// Whether to merge a bit class's posting lists (`true`) rather than look
/// the candidates up, given the two estimated costs (both give the same set).
fn prefer_lists(lists: u64, lookups: u64) -> bool {
    #[cfg(test)]
    if let Some(forced) = FORCE_LISTS.with(std::cell::Cell::get) {
        return forced;
    }
    lists <= lookups
}

#[cfg(test)]
thread_local! {
    /// Tests force either way of [`prefer_lists`] on this thread.
    static FORCE_LISTS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

impl VarLayout {
    fn build(pattern: &GraphPattern) -> VarLayout {
        // All variables the pattern can bind (BGP, BIND, VALUES, sub-SELECT, …).
        let mut names = Vec::new();
        pattern.collect_vars(&mut names);
        let mut index: HashMap<String, usize> = names
            .iter()
            .enumerate()
            .map(|(i, v)| (v.clone(), i))
            .collect();
        let mut is_pred = vec![false; names.len()];
        // Mark variables that appear in predicate position of any triple.
        let mut tps = Vec::new();
        pattern.collect_triples(&mut tps);
        for tp in tps {
            if let PatternTerm::Var(v) = &tp.predicate {
                is_pred[index[v]] = true;
            }
        }
        // A predicate variable bound any other way too is mixed: it keeps
        // entity-space ids and gets a hidden predicate-space slot.
        let mut node_bound = HashSet::new();
        node_bound_vars(pattern, &mut node_bound);
        let mut pred_alias = HashMap::new();
        for i in 0..names.len() {
            if is_pred[i] && node_bound.contains(&names[i]) {
                is_pred[i] = false;
                let hidden = format!("{PRED_ALIAS_PREFIX}{}", names[i]);
                let h = names.len();
                index.insert(hidden.clone(), h);
                names.push(hidden);
                is_pred.push(true);
                pred_alias.insert(i, h);
            }
        }
        VarLayout {
            index,
            names,
            is_pred,
            pred_alias,
        }
    }

    /// Build a layout directly from a known variable list (for result rows).
    fn from_vars(names: Vec<String>, is_pred: Vec<bool>) -> VarLayout {
        let index = names
            .iter()
            .enumerate()
            .map(|(i, v)| (v.clone(), i))
            .collect();
        VarLayout {
            index,
            names,
            is_pred,
            pred_alias: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.names.len()
    }
}

/// A pattern position resolved to either a constant id or a variable slot.
#[derive(Clone, Copy)]
pub(crate) enum Slot {
    Const(u32),
    Var(usize),
}

impl Slot {
    /// The variable index, if this slot is a variable.
    pub(crate) fn var(&self) -> Option<usize> {
        match self {
            Slot::Var(v) => Some(*v),
            Slot::Const(_) => None,
        }
    }
}

/// A triple pattern compiled to slots.
pub(crate) struct PatPlan {
    pub(crate) s: Slot,
    pub(crate) p: Slot,
    pub(crate) o: Slot,
}

/// Synthetic-id base for *computed* terms (BIND/VALUES/aggregate results) that
/// are not in the dictionary. Bindings stay `u32` ids — keeping the join engine
/// fast — and computed terms are interned here, above the entity/literal ranges.
const SYNTH_BASE: u32 = 4_200_000_000;

/// Is `id` a synthetic (computed) term id rather than a dictionary id?
fn is_synth(id: u32) -> bool {
    id >= SYNTH_BASE
}

/// Per-query interner for computed terms, mapping them to synthetic ids so they
/// flow through the id-based join/binding machinery like any other term.
#[derive(Default)]
struct Extras {
    terms: Vec<Term>,
    index: HashMap<Term, u32>,
    /// The id of each integer value an aggregate counted so far (see
    /// [`Evaluator::int_id`]): the dictionary's id of its `xsd:integer`
    /// term, or the synthetic one interned here.
    ints: HashMap<i64, u32>,
}

impl Extras {
    fn intern(&mut self, t: &Term) -> u32 {
        if let Some(&id) = self.index.get(t) {
            return id;
        }
        // The synthetic range is `[SYNTH_BASE, u32::MAX)`. Once it is full (~95M
        // distinct computed terms in one query) further terms get the
        // unresolvable sentinel `u32::MAX` — they read back as unbound — rather
        // than overflowing the id arithmetic.
        let Some(id) = u32::try_from(self.terms.len())
            .ok()
            .and_then(|n| SYNTH_BASE.checked_add(n))
            .filter(|&id| id != u32::MAX)
        else {
            return u32::MAX;
        };
        self.terms.push(t.clone());
        self.index.insert(t.clone(), id);
        id
    }
    fn term(&self, id: u32) -> Option<&Term> {
        self.terms.get((id - SYNTH_BASE) as usize)
    }
}

/// What identifies one `BNODE(str)` node: the solution mapping (see
/// [`QueryCtx::solution_key`]: its bindings and its identity) and the
/// string.
type BnodeKey = (SolutionKey, String);

/// A solution mapping as `BNODE(str)` tells it from the others
/// ([`QueryCtx::solution_key`]): its bindings (without the blank nodes
/// `BNODE` minted, without trailing unbound slots) and the identity of the
/// solution among equal ones (a [`QueryCtx::solution_scope`]; `0` outside
/// any).
type SolutionKey = (Rc<[Option<u32>]>, u64);

/// Per-query state of the built-ins whose answer belongs to the query
/// execution rather than to their arguments — `NOW`, `BNODE`, `RAND`,
/// `UUID` / `STRUUID` (SPARQL 1.1 §17.4) — and the compiled patterns of
/// `REGEX` / `REPLACE`. One value per evaluator, shared (`Rc`) with its
/// `GRAPH` sub-evaluators, so a `GRAPH` block sees the same `NOW()`, the
/// same `BNODE(str)` nodes and the same pattern cache as the rest of the
/// query. The execution-bound part (`NOW()`'s instant, the `BNODE` nodes)
/// starts afresh with every [`Evaluator::evaluate`] /
/// [`Evaluator::eval_update_modify`] call (see
/// [`begin_execution`](Self::begin_execution)), so an evaluator a caller
/// reuses for another query does not hand that query the first one's
/// instant or nodes.
#[derive(Default)]
struct QueryCtx {
    /// `NOW()`: the instant of the first call (Unix seconds), returned by
    /// every later call of the query (§17.4.5.1; review query#16).
    now: std::cell::Cell<Option<i64>>,
    /// `BNODE(str)`: the blank node minted for a string within one solution
    /// mapping, keyed by the solution (see [`QueryCtx::solution_key`]) and
    /// the string (§17.4.2.9; review query#5).
    bnode_by_str: std::cell::RefCell<HashMap<BnodeKey, String>>,
    /// The (synthetic) ids of the blank nodes `BNODE` minted in this query,
    /// with the identity of the solution each was minted for. They are left
    /// out of a solution's bindings in its key, so `BIND(BNODE("x") AS ?a)
    /// BIND(BNODE("x") AS ?b)` — where the second call sees `?a` bound —
    /// still gives one node per solution; the identity they carry tells
    /// that solution from an equal one (see [`solution_key`](Self::solution_key)).
    minted: std::cell::RefCell<HashMap<u32, u64>>,
    /// The bindings (as in a [`SolutionKey`]) of the solution each identity
    /// minted a node for.
    minted_for: std::cell::RefCell<HashMap<u64, Rc<[Option<u32>]>>>,
    /// The identity of the solution whose expressions are being evaluated
    /// ([`solution_scope`](Self::solution_scope)); `0` outside any.
    scope: std::cell::Cell<u64>,
    /// The last identity handed out.
    scopes: std::cell::Cell<u64>,
    /// `RAND()`: xoshiro256** state, seeded from OS randomness at the first
    /// call. Per query, so concurrent queries never share (and race on) a
    /// generator (review conc#1).
    rng: std::cell::Cell<Option<[u64; 4]>>,
    /// `UUID()` / `STRUUID()`: OS randomness read ahead in blocks (see
    /// [`QueryCtx::uuid_bytes`]); the bytes not yet used and where they start.
    entropy: std::cell::RefCell<(Vec<u8>, usize)>,
    /// `REGEX` / `REPLACE` patterns compiled for this query, so a pattern
    /// is compiled once per query rather than once per solution (review
    /// query#11).
    regex: std::cell::RefCell<super::xpath_regex::RegexCache>,
}

impl QueryCtx {
    /// How many random bytes [`uuid_bytes`](Self::uuid_bytes) reads at once.
    const ENTROPY_BLOCK: usize = 512;

    /// A new query execution starts: forget the previous one's `NOW()`
    /// instant and `BNODE` nodes. The generators and the pattern cache
    /// carry over (they hold no answer of the previous query).
    fn begin_execution(&self) {
        self.now.set(None);
        self.bnode_by_str.borrow_mut().clear();
        self.minted.borrow_mut().clear();
        self.minted_for.borrow_mut().clear();
        self.scope.set(0);
    }

    /// Give the solution whose expressions are evaluated while the returned
    /// guard lives an identity of its own, so `BNODE(str)` tells it from an
    /// equal solution — a solution sequence is a multiset (§18.1.7: a
    /// `VALUES` block with a repeated row, a path reached by two routes),
    /// and `BNODE(str)` gives each solution its own node (§17.4.2.9;
    /// round-3 review of query#5: equal solutions shared one). Taken per
    /// solution by every pass that binds an expression's value — `BIND`,
    /// the SELECT expressions — in both executors; dropping the guard
    /// restores the enclosing identity (an `EXISTS` evaluated inside an
    /// expression runs passes of its own).
    fn solution_scope(&self) -> SolutionScope<'_> {
        let id = self.scopes.get() + 1;
        self.scopes.set(id);
        SolutionScope {
            ctx: self,
            prev: self.scope.replace(id),
        }
    }

    /// `NOW()`'s instant for this query.
    fn now(&self) -> i64 {
        match self.now.get() {
            Some(t) => t,
            None => {
                let t = now_unix_secs();
                self.now.set(Some(t));
                t
            }
        }
    }

    /// The next `RAND()` draw: 64 bits of the query's generator.
    fn next_u64(&self) -> u64 {
        let mut s = self.rng.get().unwrap_or_else(|| {
            let mut s = [0u64; 4];
            for w in &mut s {
                let mut bytes = [0u8; 8];
                os_random(&mut bytes);
                *w = u64::from_le_bytes(bytes);
            }
            if s == [0; 4] {
                s[0] = 0x9E37_79B9_7F4A_7C15; // xoshiro's state must not be all zero
            }
            s
        });
        let out = xoshiro256starstar(&mut s);
        self.rng.set(Some(s));
        out
    }

    /// 16 bytes of OS randomness for a `UUID()` / `STRUUID()`: every call
    /// gets bytes no other call got. Read [`ENTROPY_BLOCK`](Self::ENTROPY_BLOCK)
    /// bytes at a time so a query minting many UUIDs does not pay a system
    /// call for each.
    fn uuid_bytes(&self) -> [u8; 16] {
        let mut pool = self.entropy.borrow_mut();
        let (buf, at) = &mut *pool;
        if buf.len() < *at + 16 {
            buf.resize(Self::ENTROPY_BLOCK, 0);
            os_random(buf);
            *at = 0;
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(&buf[*at..*at + 16]);
        // Used bytes are wiped, so they cannot be handed out twice.
        buf[*at..*at + 16].fill(0);
        *at += 16;
        out
    }

    /// `pattern` compiled under the XPath `flags` (from the query's cache);
    /// `None` for an invalid pattern or flags.
    fn regex(&self, pattern: &str, flags: &str) -> Option<Rc<super::xpath_regex::Compiled>> {
        self.regex.borrow_mut().get(pattern, flags)
    }

    /// The key identifying the solution mapping `b` for `BNODE(str)`: its
    /// bindings, without the blank nodes `BNODE` itself minted (see
    /// [`minted`](Self::minted)) and without trailing unbound slots, and its
    /// identity. A solution's columns only grow at the end while it is
    /// evaluated — the SELECT expressions extend it left to right, each
    /// alias appended unbound before its expression runs (§18.2.4.4) — and
    /// an unbound column is no part of the mapping, so `(BNODE(?v) AS ?a)
    /// (BNODE(?v) AS ?b)` sees one solution in both calls.
    ///
    /// The identity: the solution's own ([`solution_scope`](Self::solution_scope))
    /// — unless it holds nodes `BNODE` minted for one solution whose
    /// bindings were these (and for no other such solution): then it is
    /// that solution, extended since only by `BNODE`'s nodes (a later
    /// `BIND` or SELECT expression of it, a join with a solution holding
    /// nothing else), and keeps its identity. A solution whose bindings
    /// changed since — joined with another, say, which may repeat it — is a
    /// new one.
    fn solution_key(&self, b: &Binding) -> SolutionKey {
        let minted = self.minted.borrow();
        let mut scopes: Vec<u64> = Vec::new();
        let mut key: Vec<Option<u32>> = b
            .iter()
            .map(|slot| match slot.and_then(|id| minted.get(&id)) {
                Some(&scope) => {
                    if scope != 0 && !scopes.contains(&scope) {
                        scopes.push(scope);
                    }
                    None
                }
                None => *slot,
            })
            .collect();
        while key.last() == Some(&None) {
            key.pop();
        }
        let key: Rc<[Option<u32>]> = key.into();
        let minted_for = self.minted_for.borrow();
        let mut same = scopes
            .into_iter()
            .filter(|s| minted_for.get(s).is_some_and(|k| *k == key));
        let identity = match (same.next(), same.next()) {
            (Some(scope), None) => scope,
            _ => self.scope.get(),
        };
        (key, identity)
    }

    /// Record `id` as a node `BNODE` minted for the solution `key`.
    fn note_minted(&self, id: u32, key: &SolutionKey) {
        self.minted.borrow_mut().insert(id, key.1);
        if key.1 != 0 {
            self.minted_for
                .borrow_mut()
                .entry(key.1)
                .or_insert_with(|| Rc::clone(&key.0));
        }
    }
}

/// The identity of the solution being evaluated, while it lives (see
/// [`QueryCtx::solution_scope`]).
struct SolutionScope<'c> {
    ctx: &'c QueryCtx,
    prev: u64,
}

impl Drop for SolutionScope<'_> {
    fn drop(&mut self) {
        self.ctx.scope.set(self.prev);
    }
}

/// One step of xoshiro256** (Blackman and Vigna): a fast, statistically
/// strong non-cryptographic generator, for `RAND()`.
fn xoshiro256starstar(s: &mut [u64; 4]) -> u64 {
    let result = s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
    let t = s[1] << 17;
    s[2] ^= s[0];
    s[3] ^= s[1];
    s[1] ^= s[2];
    s[0] ^= s[3];
    s[2] ^= t;
    s[3] = s[3].rotate_left(45);
    result
}

/// Fill `buf` with randomness from the operating system: `/dev/urandom`
/// (one handle for the process) where it exists; elsewhere, or if it cannot
/// be read, the standard library's hasher keys, which it draws from the
/// operating system's generator once per thread, run over a process-wide
/// counter (SipHash keyed with secret random keys, a pseudo-random function).
fn os_random(buf: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        static URANDOM: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
        if let Some(mut f) = URANDOM
            .get_or_init(|| std::fs::File::open("/dev/urandom").ok())
            .as_ref()
        {
            if f.read_exact(buf).is_ok() {
                return;
            }
        }
    }
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for chunk in buf.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, AtomicOrdering::Relaxed));
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
}

/// The query evaluator binds a dictionary and a store for the duration of a
/// query. It is generic over the [`TripleSource`] so the same optimizer and
/// executor run against the in-memory [`TripleStore`] or the on-disk store,
/// streaming index ranges from disk in the latter case.
pub struct Evaluator<'a, S: TripleSource = TripleStore> {
    dict: &'a Dictionary,
    store: &'a S,
    /// Optional VS-tree for entity-candidate pre-filtering.
    vstree: Option<&'a VsTree>,
    /// How `vstree` is used ([`with_vs_policy`](Self::with_vs_policy));
    /// `None` = the thread's / process's policy
    /// ([`current_vs_policy`](super::vs_policy::current_vs_policy)).
    vs_policy: Option<VsPolicy>,
    /// Named graphs (graph-IRI entity id → its store), for `GRAPH` patterns.
    named: Option<&'a BTreeMap<u32, TripleStore>>,
    /// Interner for computed terms produced during evaluation. Shared (`Rc`) with
    /// `GRAPH` sub-evaluators so synthetic ids minted inside a `GRAPH { … }` block
    /// resolve back in the outer evaluator.
    extras: Rc<std::cell::RefCell<Extras>>,
    /// Cost-based plan cache (gStore `plan_cache`): structurally-identical BGPs —
    /// e.g. a BGP repeated across sub-SELECTs — reuse the DP-optimized plan
    /// instead of re-running plan enumeration. Keyed by the compiled patterns
    /// (a hash already, so the table's own hasher only needs to be fast).
    plan_cache: std::cell::RefCell<HashMap<u64, ExecPlan, FxBuildHasher>>,
    /// The BGPs whose solutions were counted without preparing them, by
    /// their plan-cache keys: planned when a BGP of the same patterns is
    /// prepared, which then finds the plan the counted one's evaluation would
    /// have left in the cache (see `index_agg`).
    unplanned: std::cell::RefCell<HashMap<u64, UnplannedBgp, FxBuildHasher>>,
    /// Lazily-built full adjacency view (literal objects as nodes), shared
    /// across rows so the legacy graph built-ins that need it (`rs:WCC`,
    /// `rs:BFSCOUNT`, …) pay the O(E) build cost once per query rather than
    /// once per solution; the literal-independent ones use the entity view
    /// of the query's CSR instead (see [`graph_view`](Self::graph_view)).
    graph_cache: std::cell::RefCell<Option<Rc<GraphView>>>,
    /// User-defined scalar functions (gStore's `pfnQuery`, but a safe in-process
    /// closure registry rather than dlopen/.so plugins). Consulted by the
    /// expression evaluator for names that are not SPARQL built-ins. Shared
    /// (`Rc`) with `GRAPH` sub-evaluators so they see the same functions.
    functions: Rc<FunctionRegistry>,
    /// Optional cooperative-cancellation flag (gStore's task-cancel). When set to
    /// `true`, a running read aborts at the next pattern/phase boundary with
    /// [`GStoreError::Cancelled`] (see [`with_cancel`](Self::with_cancel)).
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Memoized whole-graph analytics results (WCC/Louvain/betweenness/…), so a
    /// graph built-in used in a per-row `FILTER`/projection computes its
    /// full-graph pass **once per query** instead of once per row. Keyed only by
    /// algorithm (the graph is fixed for the query's lifetime); PPR is keyed by
    /// source node. Shared with `GRAPH` sub-evaluators is NOT desired (they run
    /// over a different store), so each evaluator gets its own.
    algo_cache: std::cell::RefCell<AlgoCache>,
    /// Substring index over the (in-memory) dictionary, used to prune candidate
    /// sets for mandatory-substring `FILTER`s (`CONTAINS`/`STRSTARTS`/
    /// `STRENDS`/plain `REGEX`): one the caller gave
    /// ([`with_string_index`](Self::with_string_index)), or got the first time
    /// such a filter is seen, from the provider or built. Stays `None`
    /// (disabled) for a disk-backed dictionary (no in-memory strings) or a
    /// dictionary too small for indexing to beat a scan;
    /// [`string_index_tried`](Self::string_index) guards against rebuilding.
    /// Over a large dictionary the lists come from
    /// [`substrings`](Self::substrings) instead, unless the caller gave an
    /// index or its own provider.
    string_index: std::cell::RefCell<Option<Arc<StringIndex>>>,
    string_index_tried: std::cell::Cell<bool>,
    /// Where the substring index comes from when the caller keeps one across
    /// queries ([`with_string_index_provider`](Self::with_string_index_provider));
    /// without one the evaluator builds its own on first use.
    string_index_provider: Option<&'a StringIndexProvider<'a>>,
    /// Where the lists of substring filters over a large dictionary are kept
    /// across queries (module `substrings`): the database, or the read
    /// snapshot's cell.
    substrings: Option<&'a dyn SubstringSource>,
    /// The same for this query alone, where there is no such place. Shared with
    /// `GRAPH` sub-evaluators (same dictionary).
    own_substrings: Rc<StringIndexCell>,
    /// The lists this query was given, and what it spent on doing without.
    /// Shared with `GRAPH` sub-evaluators.
    substring_memo: Rc<substrings::SubstringMemo>,
    /// Per-query memo of dictionary id → parsed term and → value, for an
    /// out-of-core dictionary only (see [`IdMemo`]): FILTER, BIND and ORDER BY
    /// see the same ids on many rows, and each look-up there costs a cache
    /// probe or a page read. Shared with `GRAPH` sub-evaluators (same
    /// dictionary), so one byte budget bounds the whole query.
    memo: Rc<std::cell::RefCell<IdMemo>>,
    /// What `SERVICE` may contact (see
    /// [`with_service_policy`](Self::with_service_policy)).
    service_policy: crate::db::ServicePolicy,
    /// Set when a `SERVICE` was refused; like a cancel, it cuts evaluation
    /// short and is reported as an error. Shared with `GRAPH` sub-evaluators.
    service_denied: Rc<std::cell::Cell<bool>>,
    /// The first error of a sub-`SELECT` (a failing `PFN` or graph-function
    /// call, …): a pattern has no way to return one, so — like a refused
    /// `SERVICE` — it cuts evaluation short and is reported as the query's
    /// error instead of reading as "no solution". Shared with `GRAPH`
    /// sub-evaluators.
    failed: Rc<std::cell::RefCell<Option<GStoreError>>>,
    /// Where gStore's advanced graph functions get their per-predicate CSR
    /// ([`with_csr_provider`](Self::with_csr_provider)): the
    /// [`Database`](crate::Database)'s cached [`Database::csr`](crate::Database::csr),
    /// shared across queries. Without one the evaluator builds a CSR of its
    /// own store on first use (once per query).
    csr_provider: Option<&'a CsrProvider<'a>>,
    /// The CSR obtained for this query (from the provider or built), kept so
    /// several graph functions / groups in one query share it.
    gfun_csr: std::cell::RefCell<Option<Arc<CsrGraph>>>,
    /// How `/` divides two integers ([`with_integer_division`](Self::with_integer_division)).
    integer_division: IntegerDivision,
    /// Which LIMIT / ORDER BY / ASK optimizations may run
    /// ([`with_topk_options`](Self::with_topk_options); all on by default).
    topk: TopKOptions,
    /// Work counters ([`stats`](Self::stats)), shared with `GRAPH`
    /// sub-evaluators so their work counts too.
    stats: Rc<std::cell::Cell<EvalStats>>,
    /// The most bytes of JSON the graph-function and PFN calls of one query
    /// may produce together
    /// ([`with_gfun_max_output_bytes`](Self::with_gfun_max_output_bytes)).
    gfun_max_output: usize,
    /// The graph-function output this query produced so far (bytes): every
    /// graph-function and PFN call charges its text against
    /// `gfun_max_output` — each GROUP BY group, and calls inside `GRAPH`
    /// sub-evaluators (shared `Rc`) — so the bound is a per-query budget
    /// (review gap-gfun-fuzz#5).
    gfun_spent: Rc<std::cell::Cell<usize>>,
    /// Who calls `PFN.name(…)` functions, from which registry
    /// ([`with_pfn`](Self::with_pfn)); `None` = PFN calls fail.
    pfn: Option<crate::pfn::PfnCaller>,
    /// The query's `NOW()` instant, `BNODE` nodes, `RAND()` generator,
    /// `UUID()` randomness and compiled `REGEX` patterns (see [`QueryCtx`]).
    /// Shared with `GRAPH` sub-evaluators: one query, one state.
    ctx: Rc<QueryCtx>,
    /// The most repeated property-path solutions one query may hand out
    /// ([`with_path_max_duplicates`](Self::with_path_max_duplicates)).
    path_max_duplicates: u64,
    /// The repeated property-path solutions this query handed out so far
    /// (shared with `GRAPH` sub-evaluators): every copy of a `(start, end)`
    /// pair past its first, which a `/` or `|` path reaching the pair by
    /// several routes produces (round-3 review).
    path_duplicates: Rc<std::cell::Cell<u64>>,
    /// Whether only existence or distinctness of the solutions being
    /// computed matters (`ASK`, `EXISTS`, a qualifying `SELECT DISTINCT`):
    /// then a property path hands each `(start, end)` pair out once,
    /// whatever its number of routes. Shared with `GRAPH` sub-evaluators;
    /// a sub-`SELECT` decides for itself (see [`ModeGuard`]).
    path_sets: Rc<std::cell::Cell<bool>>,
    /// The caller of the streaming executor may stop early: after how many
    /// solutions at the soonest (`ASK`, `EXISTS`: the first; `LIMIT` without
    /// `ORDER BY`: the last it returns). `None`: it reads every solution.
    /// Work that pays only when all of them are read — reading a whole list
    /// where lookups would do, preparing a restriction — is kept small for
    /// a caller that may stop. Set with [`wanting`](Self::wanting) by whoever
    /// consumes the solutions; what is evaluated in full before the first
    /// solution goes out (the materializing operators) does not look at it,
    /// and a sub-`SELECT` decides for itself. Shared with `GRAPH`
    /// sub-evaluators.
    wanted: Rc<std::cell::Cell<Option<usize>>>,
    /// What turning FILTERs into value sets has cost this query (module
    /// `value_sets`). Shared with `GRAPH` sub-evaluators.
    value_sets: Rc<value_sets::ValueSetAccount>,
    /// What the attempt to answer a top-k query from its best values has left
    /// to spend, while there is one (module `best_first`).
    meter: best_first::Meter,
}

/// A BGP and the layout of its query (see [`Evaluator`]'s `unplanned`).
type UnplannedBgp = (Vec<TriplePattern>, VarLayout);

/// The default of [`Evaluator::with_path_max_duplicates`]: 4,194,304
/// repeated property-path solutions per query.
pub const PATH_MAX_DUPLICATES: u64 = 1 << 22;

/// A source of the per-predicate CSR the advanced graph functions run on
/// (see [`Evaluator::with_csr_provider`]).
pub type CsrProvider<'a> = dyn Fn() -> Result<Arc<CsrGraph>> + 'a;

/// A source of the dictionary substring index (see
/// [`Evaluator::with_string_index_provider`]): `None` when there is none
/// (an out-of-core dictionary, or one too small to index).
pub type StringIndexProvider<'a> = dyn Fn() -> Option<Arc<StringIndex>> + 'a;

/// The evaluation settings of a database — or of a read snapshot taken
/// from it — that every [`Evaluator`] it builds must carry: captured once
/// ([`Database::eval_settings`](crate::Database::eval_settings)), stored
/// by every snapshot (transaction reads, [`ConcurrentDb`](crate::ConcurrentDb)
/// snapshots), and applied by one call,
/// [`Evaluator::with_settings`], at every construction site. A new
/// per-database setting is one field here — it cannot be forgotten at one
/// of the sites (review design#9: the chain of `with_*` calls was copied at
/// six places, and a transaction read once missed the `SERVICE` policy).
///
/// The data (dictionary, store, named graphs) and the per-request inputs
/// (cancel flag, the requesting user's PFN caller) are not settings; the
/// CSR and substring-index caches are borrowed per evaluation
/// ([`EvalProviders`]). [`Default`] is what [`Evaluator::new`] starts with.
#[derive(Clone)]
pub struct EvalSettings {
    /// What `SERVICE` may contact
    /// ([`with_service_policy`](Evaluator::with_service_policy); a
    /// database's [`LoadPolicy::service_policy`](crate::db::LoadPolicy::service_policy)).
    pub service_policy: crate::db::ServicePolicy,
    /// How `/` divides two integers
    /// ([`with_integer_division`](Evaluator::with_integer_division)).
    pub integer_division: IntegerDivision,
    /// The `LIMIT` / `ORDER BY` / `ASK` optimizations
    /// ([`with_topk_options`](Evaluator::with_topk_options)).
    pub topk: TopKOptions,
    /// The graph-function / PFN output budget of one query
    /// ([`with_gfun_max_output_bytes`](Evaluator::with_gfun_max_output_bytes)).
    pub gfun_max_output_bytes: usize,
    /// The repeated property-path solutions one query may hand out
    /// ([`with_path_max_duplicates`](Evaluator::with_path_max_duplicates)).
    pub path_max_duplicates: u64,
    /// The sandbox limits every PFN call runs under, whoever the caller.
    pub pfn_limits: crate::pfn::PfnLimits,
    /// The database's own PFN caller ([`Database::set_pfn_caller`](crate::Database::set_pfn_caller)):
    /// used when a request brings none.
    pub pfn: Option<crate::pfn::PfnCaller>,
    /// User-defined scalar functions ([`with_functions`](Evaluator::with_functions)).
    pub functions: FunctionRegistry,
    /// How a VS-tree is used ([`with_vs_policy`](Evaluator::with_vs_policy));
    /// `None` = the thread's / process's policy.
    pub vs_policy: Option<VsPolicy>,
}

impl Default for EvalSettings {
    fn default() -> EvalSettings {
        EvalSettings {
            service_policy: crate::db::ServicePolicy::AnyHost,
            integer_division: IntegerDivision::default(),
            topk: TopKOptions::default(),
            gfun_max_output_bytes: crate::analytics::gfun::paths::MAX_OUTPUT_BYTES,
            path_max_duplicates: PATH_MAX_DUPLICATES,
            pfn_limits: crate::pfn::PfnLimits::default(),
            pfn: None,
            functions: FunctionRegistry::new(),
            vs_policy: None,
        }
    }
}

impl std::fmt::Debug for EvalSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalSettings")
            .field("service_policy", &self.service_policy)
            .field("integer_division", &self.integer_division)
            .field("topk", &self.topk)
            .field("gfun_max_output_bytes", &self.gfun_max_output_bytes)
            .field("path_max_duplicates", &self.path_max_duplicates)
            .field("pfn_limits", &self.pfn_limits)
            .field("pfn", &self.pfn)
            .field("functions", &self.functions.len())
            .field("vs_policy", &self.vs_policy)
            .finish()
    }
}

/// The caches an evaluation borrows from whoever builds it
/// ([`Evaluator::with_settings`]): the per-predicate CSR of the graph
/// functions and the dictionary substring index. Both fields must be
/// given, so every construction site decides about both: `None` makes the
/// evaluator build its own on first use (the right choice when the store
/// is not the one a cache covers — a `WITH` graph, a `USING` merge).
#[derive(Clone, Copy)]
pub struct EvalProviders<'a> {
    /// See [`Evaluator::with_csr_provider`].
    pub csr: Option<&'a CsrProvider<'a>>,
    /// See [`Evaluator::with_string_index_provider`].
    pub string_index: Option<&'a StringIndexProvider<'a>>,
}

impl EvalProviders<'_> {
    /// No cache: the evaluator builds what it needs per query.
    pub const NONE: EvalProviders<'static> = EvalProviders {
        csr: None,
        string_index: None,
    };
}

/// The dictionary substring index of a read snapshot, kept across its
/// queries: seeded with the database's cached index when the snapshot is
/// taken ([`seeded`](Self::seeded)), else built on first use and kept —
/// unless the build was cancelled. It serves only the dictionary state it
/// was made for (equal [`Dictionary::generation`]); a query over another
/// state (a [`ConcurrentDb`](crate::ConcurrentDb) version that interned
/// new terms) gets an index built for it and not kept (review design#9:
/// transaction and `ConcurrentDb` reads rebuilt the index on every
/// substring query). As the database's own cache does, a query that finds
/// the first build still running goes on without the index (exact all the
/// same) instead of waiting for it.
///
/// The first substring filters over a large dictionary read it instead of
/// asking for the index (module `substrings`): what they found is kept here
/// too, until the index is there, and a snapshot starts with what its
/// database has.
#[derive(Default)]
pub struct StringIndexCell {
    slot: std::sync::Mutex<IndexSlot>,
}

/// The state of a [`StringIndexCell`].
#[derive(Default)]
struct IndexSlot {
    /// The generation it serves and its index (`None` inside: no index
    /// helps, a small or out-of-core dictionary).
    entry: Option<(u64, Option<Arc<StringIndex>>)>,
    /// A first build is running.
    building: bool,
    /// What was found by reading the dictionary while there is no index.
    scanned: ScannedLists,
}

impl StringIndexCell {
    /// An empty cell (built on first use).
    pub fn new() -> StringIndexCell {
        StringIndexCell::default()
    }

    /// A cell holding `index`, built for a dictionary at `generation`.
    pub fn seeded(generation: u64, index: Arc<StringIndex>) -> StringIndexCell {
        StringIndexCell {
            slot: std::sync::Mutex::new(IndexSlot {
                entry: Some((generation, Some(index))),
                ..IndexSlot::default()
            }),
        }
    }

    /// A cell without an index, holding what was `scanned` of the dictionary.
    pub(crate) fn with_scanned(scanned: ScannedLists) -> StringIndexCell {
        StringIndexCell {
            slot: std::sync::Mutex::new(IndexSlot {
                scanned,
                ..IndexSlot::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, IndexSlot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The index for `dict` as it is now (see the type docs); a raised
    /// `cancel` stops a build, which gives `None` and keeps nothing.
    pub fn get(&self, dict: &Dictionary, cancel: Option<&AtomicBool>) -> Option<Arc<StringIndex>> {
        let generation = dict.generation();
        {
            let mut slot = self.lock();
            match &slot.entry {
                Some((g, index)) if *g == generation => return index.clone(),
                // Another state: an index of its own, not kept.
                Some(_) => {}
                None if slot.building => return None,
                None => {
                    slot.building = true;
                    drop(slot);
                    /// Ends the first build — also when it panics.
                    struct Building<'c>(&'c StringIndexCell);
                    impl Drop for Building<'_> {
                        fn drop(&mut self) {
                            self.0.lock().building = false;
                        }
                    }
                    let _building = Building(self);
                    let built = dictionary_string_index_cancellable(dict, cancel).ok()?;
                    let mut slot = self.lock();
                    slot.scanned.clear();
                    slot.entry = Some((generation, built.clone()));
                    drop(slot);
                    return built;
                }
            }
        }
        dictionary_string_index_cancellable(dict, cancel)
            .ok()
            .flatten()
    }
}

/// What an evaluator was configured with, as [`watch_evaluator_settings`]
/// reports it for every evaluation (a test hook, review design#9: every
/// read and UPDATE construction site must apply the database's
/// [`EvalSettings`]).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub struct SeenSettings {
    pub service_policy: crate::db::ServicePolicy,
    pub integer_division: IntegerDivision,
    pub topk: TopKOptions,
    pub gfun_max_output_bytes: usize,
    pub path_max_duplicates: u64,
    /// The limits of the PFN caller (`None`: no caller).
    pub pfn_limits: Option<crate::pfn::PfnLimits>,
    /// How many user-defined functions it sees.
    pub functions: usize,
    pub vs_policy: Option<VsPolicy>,
    pub csr_provider: bool,
    pub string_index_provider: bool,
    /// It keeps the lists of its substring filters where that index is kept
    /// (whoever provides the index does).
    pub substring_lists: bool,
}

impl SeenSettings {
    /// What an evaluator configured with `settings` (and a PFN caller iff
    /// `settings.pfn` is set) and providers `csr` / `string_index` reports.
    pub fn of(settings: &EvalSettings, csr: bool, string_index: bool) -> SeenSettings {
        SeenSettings {
            service_policy: settings.service_policy,
            integer_division: settings.integer_division,
            topk: settings.topk,
            gfun_max_output_bytes: settings.gfun_max_output_bytes,
            path_max_duplicates: settings.path_max_duplicates,
            pfn_limits: settings.pfn.as_ref().map(|_| settings.pfn_limits),
            functions: settings.functions.len(),
            vs_policy: settings.vs_policy,
            csr_provider: csr,
            string_index_provider: string_index,
            substring_lists: string_index,
        }
    }
}

static WATCHING: AtomicBool = AtomicBool::new(false);
static WATCHED: std::sync::Mutex<Vec<SeenSettings>> = std::sync::Mutex::new(Vec::new());
/// One watch at a time (a second waits for the first to end).
static WATCH_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// While the returned guard lives, every evaluation of the process — each
/// [`Evaluator::evaluate`] and [`Evaluator::eval_update_modify`] call, on
/// any thread — records the settings its evaluator was configured with
/// ([`EvalWatch::take`]). A test hook (review design#9); off, it costs one
/// relaxed atomic load per evaluation. Watches do not overlap: a second
/// waits until the first guard is dropped.
#[doc(hidden)]
pub fn watch_evaluator_settings() -> EvalWatch {
    let turn = WATCH_TURN.lock().unwrap_or_else(|e| e.into_inner());
    WATCHED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    WATCHING.store(true, AtomicOrdering::SeqCst);
    EvalWatch { _turn: turn }
}

/// A running [`watch_evaluator_settings`].
#[doc(hidden)]
pub struct EvalWatch {
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl EvalWatch {
    /// The settings recorded since the watch began (or since the last
    /// `take`), in evaluation order.
    pub fn take(&self) -> Vec<SeenSettings> {
        std::mem::take(&mut *WATCHED.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for EvalWatch {
    fn drop(&mut self) {
        WATCHING.store(false, AtomicOrdering::SeqCst);
        WATCHED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Per-query memoization of whole-graph analytics results (see
/// [`Evaluator::algo_cache`]). All maps are keyed by dense node id
/// ([`EntityLiteralId`](crate::model::id::EntityLiteralId) = `u32`).
#[derive(Default)]
struct AlgoCache {
    /// The entity view of the query's CSR ([`Evaluator::entity_view`]).
    entity_view: Option<Rc<GraphView>>,
    has_cycle: Option<bool>,
    wcc: Option<Rc<HashMap<u32, u32>>>,
    louvain: Option<Rc<HashMap<u32, usize>>>,
    labelprop: Option<Rc<HashMap<u32, usize>>>,
    betweenness: Option<Rc<HashMap<u32, f64>>>,
    /// Per node (one BFS each; `None`: not a node).
    closeness: HashMap<u32, Option<f64>>,
    ppr: HashMap<u32, Rc<HashMap<u32, f64>>>,
    degree_assortativity: Option<f64>,
    diameter: Option<u32>,
    global_clustering: Option<f64>,
    triangle_count: Option<u64>,
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    pub fn new(dict: &'a Dictionary, store: &'a S) -> Evaluator<'a, S> {
        Evaluator {
            dict,
            store,
            vstree: None,
            vs_policy: None,
            named: None,
            extras: Rc::new(std::cell::RefCell::new(Extras::default())),
            plan_cache: std::cell::RefCell::new(HashMap::default()),
            unplanned: std::cell::RefCell::default(),
            graph_cache: std::cell::RefCell::new(None),
            functions: Rc::new(FunctionRegistry::new()),
            cancel: None,
            algo_cache: std::cell::RefCell::new(AlgoCache::default()),
            string_index: std::cell::RefCell::new(None),
            string_index_tried: std::cell::Cell::new(false),
            string_index_provider: None,
            substrings: None,
            own_substrings: Rc::default(),
            substring_memo: Rc::default(),
            memo: Rc::default(),
            service_policy: crate::db::ServicePolicy::AnyHost,
            service_denied: Rc::new(std::cell::Cell::new(false)),
            failed: Rc::default(),
            csr_provider: None,
            gfun_csr: std::cell::RefCell::new(None),
            integer_division: IntegerDivision::default(),
            topk: TopKOptions::default(),
            stats: Rc::default(),
            gfun_max_output: crate::analytics::gfun::paths::MAX_OUTPUT_BYTES,
            gfun_spent: Rc::default(),
            pfn: None,
            ctx: Rc::default(),
            path_max_duplicates: PATH_MAX_DUPLICATES,
            path_duplicates: Rc::default(),
            path_sets: Rc::default(),
            wanted: Rc::default(),
            value_sets: Rc::default(),
            meter: Default::default(),
        }
    }

    /// Build an evaluator that uses `vstree` to prune entity-variable bindings.
    pub fn with_vstree(dict: &'a Dictionary, store: &'a S, vstree: &'a VsTree) -> Evaluator<'a, S> {
        Evaluator {
            vstree: Some(vstree),
            ..Evaluator::new(dict, store)
        }
    }

    /// Apply a database's (or snapshot's) evaluation settings in one call
    /// (see [`EvalSettings`]): the `SERVICE` policy, integer division,
    /// Top-K options, graph-function budget, path budget, user-defined
    /// functions, VS-tree policy and the PFN caller — `request_pfn` (the
    /// requesting user's) if given, else the settings' own, under the
    /// settings' PFN limits either way; `request_pfn` keeps its
    /// [fuel count](crate::pfn::PfnLimits::fuel_per_query), which the
    /// request's evaluators share, while the settings' own caller starts a
    /// new one — plus the CSR and substring-index
    /// caches of `providers`. Every database read and UPDATE path and
    /// every read snapshot builds its evaluator with this (review
    /// design#9); the per-request cancel flag and named graphs are set
    /// apart ([`with_cancel`](Self::with_cancel), [`with_named`](Self::with_named)).
    pub fn with_settings(
        mut self,
        settings: EvalSettings,
        providers: EvalProviders<'a>,
        request_pfn: Option<&crate::pfn::PfnCaller>,
    ) -> Evaluator<'a, S> {
        let EvalSettings {
            service_policy,
            integer_division,
            topk,
            gfun_max_output_bytes,
            path_max_duplicates,
            pfn_limits,
            pfn,
            functions,
            vs_policy,
        } = settings;
        self.service_policy = service_policy;
        self.integer_division = integer_division;
        self.topk = topk;
        self.gfun_max_output = gfun_max_output_bytes;
        self.path_max_duplicates = path_max_duplicates;
        // The request's caller keeps its fuel count, the request's, which
        // every evaluator of the request shares — each operation of an
        // UPDATE included (round-4 review of ext#1: each started from
        // zero); the request's entry started it. The database's installed
        // caller gets a count of its own for this evaluation.
        self.pfn = match request_pfn {
            Some(caller) => Some(caller.limited(pfn_limits)),
            None => pfn.map(|caller| caller.with_limits(pfn_limits)),
        };
        self.functions = Rc::new(functions);
        if vs_policy.is_some() {
            self.vs_policy = vs_policy;
        }
        self.csr_provider = providers.csr;
        self.string_index_provider = providers.string_index;
        self
    }

    /// Record this evaluator's settings for a running
    /// [`watch_evaluator_settings`] (a test hook).
    fn note_settings(&self) {
        if !WATCHING.load(AtomicOrdering::Relaxed) {
            return;
        }
        let seen = SeenSettings {
            service_policy: self.service_policy,
            integer_division: self.integer_division,
            topk: self.topk,
            gfun_max_output_bytes: self.gfun_max_output,
            path_max_duplicates: self.path_max_duplicates,
            pfn_limits: self.pfn.as_ref().map(crate::pfn::PfnCaller::limits),
            functions: self.functions.len(),
            vs_policy: self.vs_policy,
            csr_provider: self.csr_provider.is_some(),
            string_index_provider: self.string_index_provider.is_some(),
            substring_lists: self.substrings.is_some(),
        };
        WATCHED.lock().unwrap_or_else(|e| e.into_inner()).push(seen);
    }

    /// Use the VS-tree under `policy` (see [`VsPolicy`]) instead of the
    /// thread's / process's policy
    /// ([`current_vs_policy`](super::vs_policy::current_vs_policy)).
    pub fn with_vs_policy(mut self, policy: VsPolicy) -> Evaluator<'a, S> {
        self.vs_policy = Some(policy);
        self
    }

    /// Attach named graphs so `GRAPH` patterns can be evaluated.
    pub fn with_named(mut self, named: &'a BTreeMap<u32, TripleStore>) -> Evaluator<'a, S> {
        self.named = Some(named);
        self
    }

    /// Attach a registry of user-defined scalar functions (gStore `pfnQuery`,
    /// implemented as safe in-process closures instead of dlopen plugins). The
    /// expression evaluator consults it for any name that is not a SPARQL
    /// built-in. Built-ins always take precedence. Builder-style; chainable with
    /// [`with_named`](Self::with_named) / [`with_function`](Self::with_function).
    pub fn with_functions(mut self, functions: FunctionRegistry) -> Evaluator<'a, S> {
        self.functions = Rc::new(functions);
        self
    }

    /// Attach a cooperative-cancellation flag (gStore's task cancel). Setting the
    /// flag to `true` from another thread aborts an in-progress read at the next
    /// pattern/phase boundary with [`GStoreError::Cancelled`]. Checked at query
    /// entry, between BGP join patterns, after pattern evaluation, and inside a
    /// pattern's scan after every 1024th triple it hands out — so a large
    /// multi-pattern join is cancellable, and so is a single unbounded scan
    /// (`?s ?p ?o`): it is preempted mid-scan, at the next poll. (A backend
    /// may still read a piece of the store at once before handing its
    /// triples out — the on-disk store a predicate's list or a run of small
    /// predicates, RocksDB the rest of the store once a full scan runs past
    /// its first seeks (at most 64 subjects); see
    /// [`TripleSource::for_each_triple`].)
    pub fn with_cancel(
        mut self,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Evaluator<'a, S> {
        self.cancel = Some(flag);
        self
    }

    /// Allow or forbid federated `SERVICE` patterns (allowed by default). A
    /// server that must not make outbound requests on a client's behalf
    /// forbids them: a query using `SERVICE` then fails with an error — no
    /// connection is attempted, `SILENT` or not. `true` allows any endpoint
    /// (host-local addresses included, [`ServicePolicy::AnyHost`](crate::db::ServicePolicy::AnyHost));
    /// see [`with_service_policy`](Self::with_service_policy) for the
    /// policy [`Database`](crate::Database) applies.
    pub fn with_service_allowed(mut self, allowed: bool) -> Evaluator<'a, S> {
        self.service_policy = if allowed {
            crate::db::ServicePolicy::AnyHost
        } else {
            crate::db::ServicePolicy::Denied
        };
        self
    }

    /// What federated `SERVICE` patterns may contact (default
    /// [`AnyHost`](crate::db::ServicePolicy::AnyHost)).
    /// [`Database`](crate::Database) sets this from its
    /// [`LoadPolicy`](crate::db::LoadPolicy)
    /// ([`LoadPolicy::service_policy`](crate::db::LoadPolicy::service_policy)):
    /// a server on the restricted policy denies `SERVICE`, and
    /// `gserver --allow-service` allows it except to host-local addresses.
    pub fn with_service_policy(mut self, policy: crate::db::ServicePolicy) -> Evaluator<'a, S> {
        self.service_policy = policy;
        self
    }

    /// Supply the per-predicate CSR that gStore's advanced graph functions
    /// (`shortestPath(…)`, `PR(…)`, …) run on. [`Database`](crate::Database)
    /// passes its cached [`Database::csr`](crate::Database::csr), so the CSR
    /// is built once per data version and shared across queries; the provider
    /// is only called when a query actually projects a graph function.
    /// Without a provider the evaluator builds a CSR of its own store the
    /// first time a query needs one.
    pub fn with_csr_provider(mut self, provider: &'a CsrProvider<'a>) -> Evaluator<'a, S> {
        self.csr_provider = Some(provider);
        self
    }

    /// Use `index` as the dictionary substring index for `CONTAINS` /
    /// `STRSTARTS` / `STRENDS` / plain `REGEX` candidate pruning instead of
    /// building one for this query. It must have been built from this
    /// evaluator's dictionary as it is now ([`dictionary_string_index`]).
    pub fn with_string_index(self, index: Arc<StringIndex>) -> Evaluator<'a, S> {
        *self.string_index.borrow_mut() = Some(index);
        self.string_index_tried.set(true);
        self
    }

    /// Ask `provider` for the substring index on first use (e.g. a database
    /// that caches it per dictionary generation) instead of building one per
    /// query. Its index must come from this evaluator's dictionary as it is now.
    pub fn with_string_index_provider(
        mut self,
        provider: &'a StringIndexProvider<'a>,
    ) -> Evaluator<'a, S> {
        self.string_index_provider = Some(provider);
        self
    }

    /// Choose how `/` divides two integers: SPARQL 1.1's decimal quotient
    /// ([`IntegerDivision::Decimal`], the default: `7/2` = `3.5`) or upstream
    /// gStore's truncation ([`IntegerDivision::Truncate`]: `7/2` = `3`, and
    /// `AVG` over integers truncates too). See [`Value::arith_with`].
    pub fn with_integer_division(mut self, mode: IntegerDivision) -> Evaluator<'a, S> {
        self.integer_division = mode;
        self
    }

    /// Bound the JSON the gStore advanced graph functions (and `PFN.name`
    /// calls) of one query may produce together (default
    /// [`paths::MAX_OUTPUT_BYTES`](crate::analytics::gfun::paths::MAX_OUTPUT_BYTES)):
    /// a per-query budget that every call is charged against — each GROUP
    /// BY group and every call inside a `GRAPH` block — and that each call
    /// also checks while it builds its text (see
    /// [`GFunCtx::with_max_output_bytes`]). A query that would exceed it
    /// fails.
    pub fn with_gfun_max_output_bytes(mut self, bytes: usize) -> Evaluator<'a, S> {
        self.gfun_max_output = bytes;
        self
    }

    /// Bound the repeated solutions the property paths of one query may hand
    /// out (default [`PATH_MAX_DUPLICATES`]). A `/` or `|` path is a
    /// multiset (SPARQL 1.1 §18.4): a pair of nodes reached by `k` routes is
    /// `k` solutions, and `k` grows as the product of the steps' fan-outs —
    /// `<a> (:p|:p)/…/(:p|:p) ?x` with 30 steps over one triple is 2³⁰
    /// solutions. The walk keeps `k` as a count; the copies past the first
    /// of each pair are charged here as they are handed out, so `ASK`,
    /// `EXISTS` and `LIMIT` stop after the copies they take, and a query
    /// that would hand out more fails with a query error instead of
    /// exhausting the memory. Where only existence or distinctness matters
    /// (`ASK`, `EXISTS`, `SELECT DISTINCT` without aggregates or
    /// per-solution functions such as `BNODE`/`RAND`), each pair is handed
    /// out once and nothing is charged.
    pub fn with_path_max_duplicates(mut self, max: u64) -> Evaluator<'a, S> {
        self.path_max_duplicates = max;
        self
    }

    /// Let `PFN.name({…})` projections call `caller`'s functions (gStore's
    /// personalized functions, see [`crate::pfn`]). They run over this
    /// query's CSR (see [`with_csr_provider`](Self::with_csr_provider)),
    /// under the caller's limits, this evaluator's cancel flag and
    /// [`with_gfun_max_output_bytes`](Self::with_gfun_max_output_bytes)
    /// bound. Without a caller a PFN call is a query error.
    pub fn with_pfn(mut self, caller: crate::pfn::PfnCaller) -> Evaluator<'a, S> {
        self.pfn = Some(caller);
        self
    }

    /// How many `REGEX` / `REPLACE` patterns this evaluator compiled so far:
    /// each distinct (pattern, flags) of the query once, however many
    /// solutions call it (a work counter, like [`stats`](Self::stats)).
    pub fn regex_compilations(&self) -> u64 {
        self.ctx.regex.borrow().compiled()
    }

    /// The CSR for the advanced graph functions of this query (see
    /// [`with_csr_provider`](Self::with_csr_provider)).
    fn gfun_csr(&self) -> Result<Arc<CsrGraph>> {
        if let Some(csr) = self.gfun_csr.borrow().as_ref() {
            return Ok(Arc::clone(csr));
        }
        let csr = match self.csr_provider {
            Some(provider) => provider()?,
            // This query's own CSR, read one predicate at a time; the
            // query's cancel flag stops the build (review conc#5).
            None => {
                let never = std::sync::atomic::AtomicBool::new(false);
                let cancel = self.cancel.as_deref().unwrap_or(&never);
                let preds = Space::Predicate.first_id()..self.dict.id_limit(Space::Predicate);
                Arc::new(CsrGraph::build_cancellable(self.store, preds, cancel)?)
            }
        };
        *self.gfun_csr.borrow_mut() = Some(Arc::clone(&csr));
        Ok(csr)
    }

    /// Whether evaluation must stop early: cancellation was requested, or a
    /// refused `SERVICE` or a failed sub-`SELECT` already doomed the query.
    fn cancelled(&self) -> bool {
        self.service_denied.get()
            || self.failed.borrow().is_some()
            || self
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// `Err` if evaluation was cut short — [`GStoreError::Cancelled`] when
    /// cancellation was requested, a query error when a `SERVICE` was refused,
    /// a sub-`SELECT`'s error when one failed — else `Ok(())`.
    pub(crate) fn check_cancel(&self) -> Result<()> {
        if self.service_denied.get() {
            Err(GStoreError::Query(
                "SERVICE is disabled: this server does not contact remote endpoints on a \
                 client's behalf (its load policy does not allow remote sources)"
                    .into(),
            ))
        } else if let Some(e) = self.failed.borrow().as_ref() {
            Err(e.duplicate())
        } else if self.cancelled() {
            Err(GStoreError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Register a single user-defined scalar function (builder-style). See
    /// [`with_functions`](Self::with_functions). Equivalent to building a
    /// [`FunctionRegistry`], calling [`FunctionRegistry::register`], and passing
    /// it to `with_functions`.
    pub fn with_function<F>(mut self, name: &str, f: F) -> Evaluator<'a, S>
    where
        F: Fn(&[Value]) -> Option<Value> + Send + Sync + 'static,
    {
        self.register_function(name, f);
        self
    }

    /// Register a single user-defined scalar function on this evaluator
    /// in place. The name is case-insensitive (folded to upper case to match the
    /// SPARQL parser). See [`FunctionRegistry`] for the calling convention.
    pub fn register_function<F>(&mut self, name: &str, f: F) -> &mut Self
    where
        F: Fn(&[Value]) -> Option<Value> + Send + Sync + 'static,
    {
        Rc::make_mut(&mut self.functions).register(name, f);
        self
    }

    /// Convert a term to an id: its dictionary id if present, else a synthetic
    /// id (so computed/unknown terms still join and render consistently).
    fn term_to_id(&self, t: &Term) -> u32 {
        self.dict
            .term_id(t)
            .unwrap_or_else(|| self.extras.borrow_mut().intern(t))
    }

    /// Intern a runtime [`Value`] as an id (via its term form).
    fn value_to_id(&self, v: &Value) -> u32 {
        self.term_to_id(&value_to_term(v))
    }

    /// Evaluate a read query (SELECT / ASK / CONSTRUCT). Updates are handled in
    /// the db layer.
    pub fn evaluate(&self, query: &Query) -> Result<QueryResult> {
        self.note_settings();
        let _probes = self.count_join_probes();
        self.ctx.begin_execution();
        self.value_sets.begin_execution();
        self.check_cancel()?;
        self.check_calls(query)?;
        let result = match query {
            Query::Select(s) => QueryResult::Select(self.eval_select(s)?),
            Query::Ask(a) => {
                let layout = VarLayout::build(&a.pattern);
                // Stops at the first solution (see `topk`).
                QueryResult::Ask(self.pattern_has_solution(&a.pattern, &layout))
            }
            Query::Construct(c) => QueryResult::Construct(self.eval_construct(c)?),
            Query::Describe(d) => QueryResult::Construct(self.eval_describe(d)?),
            Query::Update(_) => {
                return Err(GStoreError::Query(
                    "updates must be applied through Database, not the read evaluator".into(),
                ))
            }
        };
        // A cancel (or a refused `SERVICE`) cuts every later pattern short to
        // "no solution" — also one met after the WHERE clause, in a
        // projected / ORDER BY / HAVING `EXISTS` — so a result computed while
        // it was up may be wrong. Report it instead of answering (a cached
        // wrong answer would outlive the request). The flag only ever goes
        // up: if it is down here, it was down throughout.
        self.check_cancel()?;
        Ok(result)
    }

    /// Evaluate CONSTRUCT: instantiate the template once per solution, skipping
    /// any template triple with an unbound variable. Returns de-duplicated triples.
    fn eval_construct(&self, c: &ConstructQuery) -> Result<Vec<Triple>> {
        let layout = VarLayout::build(&c.pattern);
        // With a LIMIT, only the first (or, with ORDER BY, the best)
        // OFFSET+LIMIT solutions are needed (see `topk`): already in order.
        let (mut solutions, sorted) = match self.construct_fast_path(c, &layout)? {
            Some(prefix) => (prefix, true),
            None => (self.eval_pattern(&c.pattern, &layout), false),
        };
        // A mid-run cancel short-circuits eval_pattern to empty; surface it as an
        // error rather than a bogus empty CONSTRUCT (which would also poison the
        // query cache). Mirrors eval_select_solutions / the ASK path.
        self.check_cancel()?;
        if !c.order_by.is_empty() && !sorted {
            self.sort_solutions(&mut solutions, usize::MAX, &c.order_by, &layout)?;
        }
        let offset = c.offset.unwrap_or(0);
        if offset > 0 {
            solutions.drain(0..offset.min(solutions.len()));
        }
        if let Some(limit) = c.limit {
            solutions.truncate(limit);
        }

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for b in &solutions {
            let mut fresh = HashMap::new();
            for tp in &c.template {
                // A triple with a literal subject or a non-IRI predicate is
                // not RDF and is left out (§16.2).
                if let Some(t) = self
                    .instantiate_template(tp, b, &layout, &mut fresh, true)
                    .filter(|t| !t.subject.is_literal() && matches!(t.predicate, Term::Iri(_)))
                {
                    if seen.insert(t.to_string()) {
                        out.push(t);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Evaluate DESCRIBE: collect the resource ids (explicit terms + variable
    /// targets bound by the WHERE pattern) and return every triple having one of
    /// them as subject (the outgoing description), de-duplicated.
    ///
    /// SPARQL 1.1 §16.4 leaves the form of a description to the service;
    /// this one is not a Concise Bounded Description: blank-node objects
    /// are not followed, so `DESCRIBE :f` over `:f :p _:b . _:b :q "x"`
    /// returns `:f :p _:b` only, and since a blank-node label cannot be
    /// named in a later query, `_:b`'s own triples are reachable only
    /// through a pattern (`SELECT … { :f :p ?b . ?b ?q ?o }`). Incoming
    /// triples and named graphs are not described either (review
    /// sparqlconf#19; CBD is in docs/REFACTOR_BACKLOG.md). A request's
    /// syntax tree is bounded too ([`MAX_TREE_HEIGHT`](crate::parser::sparql::MAX_TREE_HEIGHT)
    /// links, counting every `UNION` branch or `||` operand of a chain), so
    /// a generated DESCRIBE — or any query — with more than about a
    /// thousand chained alternatives is refused as nested too deeply.
    fn eval_describe(&self, d: &DescribeQuery) -> Result<Vec<Triple>> {
        // The resources in first-seen order, de-duplicated through a hash
        // set (a linear `contains` per solution was quadratic in the number
        // of resources — review sparqlconf#10 / query#12).
        let mut ids: Vec<u32> = Vec::new();
        let mut seen_ids: HashSet<u32> = HashSet::new();
        let mut add = |id: u32, ids: &mut Vec<u32>| {
            if seen_ids.insert(id) {
                ids.push(id);
            }
        };

        // Explicit term targets resolve directly through the dictionary.
        for t in &d.targets {
            if let PatternTerm::Term(term) = t {
                if let Some(id) = self.dict.term_id(term) {
                    add(id, &mut ids);
                }
            }
        }

        // `DESCRIBE *` or variable targets need the WHERE solutions.
        let needs_vars = d.all || d.targets.iter().any(|t| matches!(t, PatternTerm::Var(_)));
        if needs_vars {
            if let Some(pat) = &d.pattern {
                let layout = VarLayout::build(pat);
                let sols = self.eval_pattern(pat, &layout);
                self.check_cancel()?; // convert a mid-run cancel into Cancelled, not an empty describe
                                      // Only describe resource-valued columns: predicate-typed columns
                                      // hold predicate ids (a different id space), and synthetic ids are
                                      // computed values, not stored resources.
                let want: Vec<usize> = if d.all {
                    (0..layout.len())
                        .filter(|&i| !layout.is_pred[i] && !is_anon_var(&layout.names[i]))
                        .collect()
                } else {
                    d.targets
                        .iter()
                        .filter_map(|t| match t {
                            PatternTerm::Var(v) => layout.index.get(v).copied(),
                            _ => None,
                        })
                        .filter(|&i| !layout.is_pred[i])
                        .collect()
                };
                for s in &sols {
                    for &i in &want {
                        if let Some(id) = s[i] {
                            if !is_synth(id) {
                                add(id, &mut ids);
                            }
                        }
                    }
                }
            }
        }

        // Gather outgoing triples for each resource.
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for id in ids {
            let Some(subj) = self
                .resolve_string(Some(id), false)
                .and_then(|s| key_term(&s))
            else {
                continue;
            };
            for (p, o) in self.store.po_by_s(id) {
                let (Some(pred), Some(obj)) = (
                    self.resolve_string(Some(p), true)
                        .and_then(|s| key_term(&s)),
                    self.resolve_string(Some(o), false)
                        .and_then(|s| key_term(&s)),
                ) else {
                    continue;
                };
                let triple = Triple::new(subj.clone(), pred, obj);
                if seen.insert(triple.to_string()) {
                    out.push(triple);
                }
            }
        }
        Ok(out)
    }

    /// Compute the ground quads a `DELETE … INSERT … WHERE` modify would
    /// remove and add: evaluate the WHERE pattern over this evaluator's
    /// dataset (its store is the default graph, [`with_named`](Self::with_named)
    /// the named graphs), then instantiate each template against every
    /// solution, de-duplicated. Each quad comes with its target graph IRI —
    /// the template's `GRAPH <iri>`, or the IRI `GRAPH ?g` is bound to — or
    /// `None` for a template outside any `GRAPH` block (the caller's default
    /// graph, i.e. the `WITH` graph if there is one). A template quad is
    /// skipped for a solution that leaves one of its variables unbound or
    /// would make an illegal triple (a literal or blank-node predicate, a
    /// literal subject, a graph name that is not an IRI) — SPARQL 1.1 Update
    /// §3.1.3. The caller (Database) applies deletes before inserts.
    /// Read-only — does not mutate the store. Fails, like
    /// [`Evaluator::evaluate`], when the WHERE pattern calls an advanced
    /// graph function or `PFN` that the engine cannot evaluate yet.
    #[allow(clippy::type_complexity)]
    pub fn eval_update_modify(
        &self,
        delete: &[QuadPattern],
        insert: &[QuadPattern],
        pattern: &GraphPattern,
    ) -> Result<(Vec<(Option<String>, Triple)>, Vec<(Option<String>, Triple)>)> {
        self.note_settings();
        let _probes = self.count_join_probes();
        self.ctx.begin_execution();
        self.value_sets.begin_execution();
        self.check_pattern_calls(pattern)?;
        let layout = VarLayout::build(pattern);
        let sols = self.eval_pattern(pattern, &layout);
        self.check_cancel()?;
        let mut dels = Vec::new();
        let mut ins = Vec::new();
        let mut seen_d = HashSet::new();
        let mut seen_i = HashSet::new();
        for b in &sols {
            // One map per solution: a `[ … ]` / `( … )` node of the
            // templates is the same fresh blank node across this solution's
            // quads, and a new one for the next solution. A labelled `_:v`
            // is fresh in the INSERT template only. SPARQL forbids blank
            // nodes in a DELETE template, `DELETE WHERE` and `DELETE DATA`,
            // and the parser refuses them there (review sparqlconf#16 /
            // parser#13), so only an operation built in code reaches this
            // with one: in its DELETE template a labelled `_:v` names the
            // stored node, as in the WHERE pattern.
            let mut fresh = HashMap::new();
            for (templates, out, seen, fresh_labels) in [
                (delete, &mut dels, &mut seen_d, false),
                (insert, &mut ins, &mut seen_i, true),
            ] {
                for q in templates {
                    let Some(quad) = self.instantiate_quad(q, b, &layout, &mut fresh, fresh_labels)
                    else {
                        continue;
                    };
                    if seen.insert((quad.0.clone(), quad.1.to_string())) {
                        out.push(quad);
                    }
                }
            }
        }
        Ok((dels, ins))
    }

    /// Fill a quad template from a solution (see
    /// [`eval_update_modify`](Self::eval_update_modify)); `None` if a
    /// variable is unbound or the result is not a legal quad. `fresh` and
    /// `fresh_labels` are as for
    /// [`instantiate_template`](Self::instantiate_template).
    fn instantiate_quad(
        &self,
        q: &QuadPattern,
        b: &Binding,
        layout: &VarLayout,
        fresh: &mut HashMap<String, Term>,
        fresh_labels: bool,
    ) -> Option<(Option<String>, Triple)> {
        let graph = match &q.graph {
            None => None,
            Some(GraphTerm::Iri(iri)) => Some(iri.clone()),
            Some(GraphTerm::Var(v)) => match self.binding_term(v, b, layout)? {
                Term::Iri(iri) => Some(iri),
                _ => return None,
            },
        };
        let t = self.instantiate_template(&q.triple, b, layout, fresh, fresh_labels)?;
        if t.subject.is_literal() || !matches!(t.predicate, Term::Iri(_)) {
            return None;
        }
        Some((graph, t))
    }

    /// The term variable `v` is bound to in `b`, resolved in the variable's
    /// own id space (a predicate-position variable holds predicate ids).
    fn binding_term(&self, v: &str, b: &Binding, layout: &VarLayout) -> Option<Term> {
        let idx = *layout.index.get(v)?;
        let s = self.resolve_string(b[idx], layout.is_pred[idx])?;
        key_term(&s)
    }

    /// Fill a template triple from a solution; `None` if any position is
    /// unbound. A hidden blank-node variable (`[ … ]` / `( … )` in the
    /// template, see [`ANON_VAR_PREFIX`]) the solution does not bind, and —
    /// with `fresh_labels`, in a CONSTRUCT or INSERT template — a labelled
    /// blank node `_:v` of the template, become a fresh blank node, the
    /// same one for every template triple of this solution (SPARQL 1.1
    /// Query §16.2.1, Update §3.1.3; a labelled node was copied verbatim,
    /// so every solution and every request wrote the same stored node —
    /// review query#5): `fresh` holds them, and the caller starts a new map
    /// per solution. Without `fresh_labels` (a DELETE template) `_:v` is
    /// the stored node of that label.
    fn instantiate_template(
        &self,
        tp: &TriplePattern,
        b: &Binding,
        layout: &VarLayout,
        fresh: &mut HashMap<String, Term>,
        fresh_labels: bool,
    ) -> Option<Triple> {
        let mut resolve = |pt: &PatternTerm| -> Option<Term> {
            match pt {
                // Keyed apart from the hidden variables (named `_:…`).
                PatternTerm::Term(Term::Blank(label)) if fresh_labels => Some(
                    fresh
                        .entry(format!("label {label}"))
                        .or_insert_with(|| Term::Blank(fresh_bnode_label()))
                        .clone(),
                ),
                PatternTerm::Term(t) => Some(t.clone()),
                PatternTerm::Var(v) => match self.binding_term(v, b, layout) {
                    None if is_anon_var(v) => Some(
                        fresh
                            .entry(v.clone())
                            .or_insert_with(|| Term::Blank(fresh_bnode_label()))
                            .clone(),
                    ),
                    other => other,
                },
            }
        };
        Some(Triple::new(
            resolve(&tp.subject)?,
            resolve(&tp.predicate)?,
            resolve(&tp.object)?,
        ))
    }

    fn eval_select(&self, q: &SelectQuery) -> Result<ResultSet> {
        let (vars, is_pred, rows) = self.eval_select_solutions(q)?;
        // Materialize in chunks, each prepared by one sorted dictionary
        // prefetch (an out-of-core dictionary then reads its pages in id
        // order; an in-memory one has nothing to prepare).
        let mut str_rows: Vec<Vec<Option<String>>> = Vec::with_capacity(rows.len());
        for chunk in rows.chunks(MATERIALIZE_CHUNK_ROWS) {
            if self.dict.is_disk_backed() {
                self.materialize_chunk(chunk, &is_pred, &mut str_rows);
                continue;
            }
            str_rows.extend(chunk.iter().map(|r| {
                r.iter()
                    .enumerate()
                    .map(|(i, &id)| self.resolve_string(id, is_pred[i]))
                    .collect::<Vec<_>>()
            }));
        }
        Ok(ResultSet {
            vars,
            rows: str_rows,
        })
    }

    /// Materialize `rows` over an out-of-core dictionary: every distinct id
    /// of the chunk is resolved in one sorted batch per space (the backend
    /// reads what its cache lacks in id order), then each cell is copied
    /// from the batch. Same strings as [`resolve_string`](Self::resolve_string);
    /// a backend read error is noted (C2) and leaves the cells unbound.
    fn materialize_chunk(
        &self,
        rows: &[Binding],
        is_pred: &[bool],
        out: &mut Vec<Vec<Option<String>>>,
    ) {
        let width = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        // The ids, each with the number of its cell.
        let (mut ids, mut pids) = (Vec::new(), Vec::new());
        for (k, r) in rows.iter().enumerate() {
            for (i, id) in r.iter().enumerate() {
                match *id {
                    Some(id) if !is_synth(id) => {
                        let cell = (id, (k * width + i) as u32);
                        if is_pred.get(i).copied().unwrap_or(false) {
                            pids.push(cell);
                        } else {
                            ids.push(cell);
                        }
                    }
                    _ => {}
                }
            }
        }
        // Per cell, which of the distinct ids of its space it has.
        let mut places = vec![0u32; rows.len() * width];
        let mut distinct = |mut cells: Vec<(u32, u32)>| {
            candidates::sort_by_subject(&mut cells);
            let mut ids: Vec<u32> = Vec::new();
            for (id, cell) in cells {
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
                places[cell as usize] = ids.len() as u32 - 1;
            }
            ids
        };
        let (ids, pids) = (distinct(ids), distinct(pids));
        let resolve = |space: Space, ids: &[u32]| match self.dict.resolve_sorted(space, ids) {
            Ok(v) => v,
            Err(e) => {
                note_read_error(format_args!("dictionary {} batch: {e}", space.name()));
                vec![None; ids.len()]
            }
        };
        // Entity ids sort before literal ids.
        let split = ids.partition_point(|&id| id < LITERAL_FIRST_ID);
        let mut terms = resolve(Space::Entity, &ids[..split]);
        terms.extend(resolve(Space::Literal, &ids[split..]));
        let preds = resolve(Space::Predicate, &pids);
        out.extend(rows.iter().enumerate().map(|(k, r)| {
            r.iter()
                .enumerate()
                .map(|(i, &id)| {
                    let id = id?;
                    if is_synth(id) {
                        return self.resolve_string(Some(id), false);
                    }
                    let found = match is_pred.get(i) {
                        Some(true) => &preds,
                        _ => &terms,
                    };
                    let place = places[k * width + i] as usize;
                    found[place].as_deref().map(str::to_owned)
                })
                .collect::<Vec<_>>()
        }));
    }

    /// Evaluate a SELECT into id-space result rows over its result variables.
    /// Returns `(result vars, per-column is_pred, rows)`. Used both for the
    /// top-level result and for sub-`SELECT`s (shared dictionary + extras).
    fn eval_select_solutions(
        &self,
        q: &SelectQuery,
    ) -> Result<(Vec<String>, Vec<bool>, Vec<Binding>)> {
        // gStore's advanced graph functions, `(shortestPath(…) AS ?v)`: each is
        // computed once over the distinct bindings of its vertex arguments
        // across all solutions (per group with GROUP BY) and placed with
        // upstream's row shape — see the module docs, "Advanced graph
        // functions".
        let gfns = graph_fn_items(q)?;
        // An aggregate query: GROUP BY, an aggregate in a SELECT expression,
        // or HAVING / an aggregate in ORDER BY (one implicit group). Next to
        // a projected graph function, HAVING keeps upstream's row shape
        // instead (see the module docs).
        let has_agg = !q.group_by.is_empty()
            || projection_has_aggregate(&q.projection)
            || (gfns.is_empty()
                && (!q.having.is_empty()
                    || q.order_by.iter().any(|o| expr_has_aggregate(&o.expr))));
        // Whether its property paths may hand each pair out once (a
        // sub-SELECT decides for itself, whatever the enclosing pattern
        // does; the guard restores the enclosing mode).
        let _path_sets =
            self.path_set_mode(self.select_wants_path_sets(q, has_agg, !gfns.is_empty()));
        // Its solutions are read to the end unless a fast path below says
        // otherwise, wherever a sub-SELECT stands.
        let _all = self.wanting(None);
        // A trailing `VALUES` block joins the solutions before the SELECT
        // expressions, ORDER BY and projection (§18.2.4.3): without grouping
        // that is a join with the WHERE pattern; after grouping it joins the
        // group rows after HAVING (in `eval_aggregation`).
        let with_values;
        let pattern = match &q.values {
            Some((vars, rows)) if !has_agg => {
                let values = GraphPattern::Values(vars.clone(), rows.clone());
                with_values = match &q.pattern {
                    GraphPattern::Empty => values,
                    p => GraphPattern::Join(Box::new(p.clone()), Box::new(values)),
                };
                &with_values
            }
            _ => &q.pattern,
        };
        let mut layout = VarLayout::build(pattern);
        // ORDER BY keys of a sub-SELECT that is the whole WHERE clause and
        // that change nothing this query reads are not computed (see
        // `aggregate`).
        let fewer_keys;
        let pattern = match self.without_unseen_keys(q, pattern, &layout) {
            Some(p) => {
                fewer_keys = p;
                &fewer_keys
            }
            None => pattern,
        };
        let result_vars = q.result_vars();
        // A result column is predicate-typed only if it is a plain pattern
        // variable that occurs in predicate position.
        let is_pred: Vec<bool> = result_vars
            .iter()
            .map(|v| layout.index.get(v).is_some_and(|&i| layout.is_pred[i]))
            .collect();

        // LIMIT without ORDER BY streams and stops early; ORDER BY + LIMIT
        // keeps only the best OFFSET+LIMIT solutions (bounded heap, DP-B).
        // Both return a long enough prefix of the rows the full evaluation
        // below would produce (see `topk`).
        if gfns.is_empty() && !has_agg {
            if let Some(rows) = self.select_fast_path(q, pattern, &layout, &result_vars)? {
                return Ok((result_vars, is_pred, apply_row_modifiers(q, rows)));
            }
        }
        // A query whose only results are counts (`COUNT(*)`, `COUNT(?v)`,
        // `COUNT(DISTINCT ?v)`) takes them from the store's statistics or
        // from the streamed solutions, without storing one (see `aggregate`).
        if gfns.is_empty() && has_agg {
            // Aggregates over the counts of a sub-SELECT need how many groups
            // there are of each size, not the groups (see `index_agg`).
            if let Some(rows) = self.size_aggregate_rows(q, pattern, &layout)? {
                return Ok((result_vars, is_pred, apply_row_modifiers(q, rows)));
            }
            if let Some(row) = self.count_only_row(q, pattern, &layout)? {
                return Ok((result_vars, is_pred, apply_row_modifiers(q, vec![row])));
            }
            // Counts per value of one variable of one triple pattern are the
            // runs of an index (see `index_agg`).
            if let Some(rows) = self.index_group_rows(q, pattern, &layout)? {
                return Ok((result_vars, is_pred, apply_row_modifiers(q, rows)));
            }
        }

        // Upstream's LIMIT pushdown: a WHERE clause that is one BGP, with a
        // LIMIT and no ORDER BY, stops its BGP after LIMIT rows (OFFSET is not
        // added), so the functions only see those rows.
        let gfn_limit = match q.limit {
            Some(limit)
                if !gfns.is_empty() && q.order_by.is_empty() && pattern_is_single_bgp(pattern) =>
            {
                Some(limit)
            }
            _ => None,
        };
        let mut solutions = match gfn_limit {
            Some(limit) => self.first_solutions(pattern, &layout, limit),
            None => self.eval_pattern(pattern, &layout),
        };
        // A cancelled join short-circuits to empty bindings; surface it as an
        // error rather than a spurious empty result set.
        self.check_cancel()?;
        if let Some(limit) = gfn_limit {
            solutions.truncate(limit);
        }
        let bind_only = if gfns.is_empty() {
            HashSet::new()
        } else {
            bind_only_vars(pattern)
        };
        let only_gfn = !gfns.is_empty() && upstream_projection_len(q) == 1;
        // Upstream reserves one row for a lone graph function but not for a
        // lone PFN call (GE:2043-2050 excludes `PFN_type`): over solutions
        // that one keeps a row per solution, its value on the last, as next
        // to other projections (GE:2526-2530).
        let one_row = only_gfn && !matches!(gfns[0].call, ProjCall::Pfn { .. });
        let rows =
            if !gfns.is_empty() && (solutions.is_empty() || pattern_is_trivially_empty(pattern)) {
                // Upstream's "result0_size == 0" (GE:1508-2033): a lone graph
                // function is evaluated once with its arguments read as constants
                // (a variable is looked up as an IRI and is missing); next to
                // other projections there is no row at all.
                if only_gfn {
                    vec![Binding::from(vec![self.eval_proj_call(
                        &gfns[0].call,
                        &[],
                        &layout,
                        &bind_only,
                        true,
                    )?])]
                } else {
                    Vec::new()
                }
            } else if one_row && !has_agg {
                // A lone graph function over the solutions: exactly one row
                // (upstream reserves `resultSz = 1`, GE:2041-2050). The solutions
                // form one group: a failing HAVING leaves the value unset
                // (GE:2071-2075).
                let all: Vec<&Binding> = solutions.iter().collect();
                let value = if self.having_holds(q, &all, &layout) {
                    self.eval_proj_call(&gfns[0].call, &all, &layout, &bind_only, false)?
                } else {
                    None
                };
                vec![Binding::from(vec![value])]
            } else if has_agg {
                // Grouped, filtered by HAVING, joined with a trailing VALUES and
                // ordered by ORDER BY there.
                self.eval_aggregation(&solutions, None, &layout, &bind_only, q)?
            } else {
                // Graph functions next to other projections: one row per
                // solution, each function's value on the *last* solution only
                // (upstream writes it to `result.back()`, GE:3100-3108; "last" is
                // in WHERE order, before ORDER BY), or on none when HAVING fails
                // over the solutions as one group. The value becomes a column
                // under its alias so ORDER BY can refer to it.
                if !gfns.is_empty() {
                    let all: Vec<&Binding> = solutions.iter().collect();
                    let keep = self.having_holds(q, &all, &layout);
                    let mut values = Vec::with_capacity(gfns.len());
                    for g in &gfns {
                        values.push(if keep {
                            self.eval_proj_call(&g.call, &all, &layout, &bind_only, false)?
                        } else {
                            None
                        });
                    }
                    for (g, v) in gfns.iter().zip(values) {
                        if layout.index.contains_key(&g.alias) {
                            return Err(GStoreError::Query(format!(
                                "?{} is already bound by the WHERE clause; ({}(…) AS ?v) needs a \
                             fresh variable",
                                g.alias,
                                g.call.label()
                            )));
                        }
                        layout.index.insert(g.alias.clone(), layout.names.len());
                        layout.names.push(g.alias.clone());
                        layout.is_pred.push(false);
                        let last = solutions.len().saturating_sub(1);
                        for (i, b) in solutions.iter_mut().enumerate() {
                            b.push(if i == last { v } else { None });
                        }
                    }
                }
                // The SELECT expressions extend the solutions left to right
                // (SPARQL 1.1 §18.2.4.4): each becomes a column under its
                // alias, evaluated once, seeing the aliases before it and
                // only those — with or without ORDER BY (review query#6 /
                // sparqlconf#6: without ORDER BY an expression could not see
                // an earlier alias, with it every expression was evaluated
                // again at projection, seeing later aliases too). An alias
                // that is already a WHERE variable gets no column and is
                // evaluated at projection, as before.
                let where_len = layout.names.len();
                if let Projection::Items(items) = &q.projection {
                    for it in items {
                        if let SelectItem::Expr(e, alias) = it {
                            if !layout.index.contains_key(alias) {
                                let idx = layout.names.len();
                                layout.index.insert(alias.clone(), idx);
                                layout.names.push(alias.clone());
                                layout.is_pred.push(false);
                                for b in solutions.iter_mut() {
                                    // The column exists (unbound) while its
                                    // expression is evaluated, so a reference
                                    // to the alias itself reads unbound
                                    // instead of indexing past the end — as
                                    // the Top-K path (`order_extend`) does.
                                    b.push(None);
                                    let _solution = self.ctx.solution_scope();
                                    b[idx] = self.eval_id(e, b, &layout);
                                }
                            }
                        }
                    }
                }
                // SPARQL evaluates ORDER BY over the *pre-projection* solution
                // sequence, so it may sort by a pattern variable that is not selected
                // (e.g. `SELECT ?x … ORDER BY DESC(?sal)`), or by a SELECT-clause
                // alias: sort the extended solutions, then project — a stable
                // sort preserves the resulting order.
                if !q.order_by.is_empty() {
                    self.sort_solutions(&mut solutions, usize::MAX, &q.order_by, &layout)?;
                }
                solutions
                    .iter()
                    .map(|b| self.project_items(b, &layout, where_len, q, &result_vars))
                    .collect::<Result<Vec<_>>>()?
            };

        // DISTINCT / OFFSET / LIMIT over the projected result rows (ORDER BY was
        // applied above — before projection for the non-aggregate path).
        Ok((result_vars, is_pred, apply_row_modifiers(q, rows)))
    }

    /// Where each variable of an aggregate query's trailing `VALUES` block
    /// meets the group rows (see [`eval_aggregation`](Self::eval_aggregation)),
    /// adding a column to `glayout` for a variable it does not have.
    fn values_columns(
        &self,
        vars: &[String],
        q: &SelectQuery,
        items: &[SelectItem],
        alias_cols: &[Option<usize>],
        glayout: &mut VarLayout,
    ) -> Vec<ValuesCol> {
        vars.iter()
            .map(|v| {
                let alias = items.iter().zip(alias_cols).find_map(|(it, col)| match it {
                    SelectItem::Expr(_, a) if a == v => *col,
                    _ => None,
                });
                if let Some(col) = alias {
                    return ValuesCol::Alias(col);
                }
                if let Some(&i) = glayout.index.get(v) {
                    let grouped = q
                        .group_by
                        .iter()
                        .any(|e| matches!(e, Expr::Var(g) if g == v))
                        || items
                            .iter()
                            .any(|it| matches!(it, SelectItem::Var(x) if x == v));
                    return if grouped {
                        ValuesCol::Match(i)
                    } else {
                        ValuesCol::Bind(i)
                    };
                }
                let i = glayout.names.len();
                glayout.index.insert(v.clone(), i);
                glayout.names.push(v.clone());
                glayout.is_pred.push(false);
                ValuesCol::Bind(i)
            })
            .collect()
    }

    /// Join one group row with one row of a trailing `VALUES` block over the
    /// [`ValuesCol::Match`] / [`ValuesCol::Bind`] columns: `None` when a
    /// matched column holds a different term, else the row with the VALUES
    /// terms bound (an `UNDEF` cell leaves the column as it is). Alias
    /// columns are checked later, by [`values_alias_join`](Self::values_alias_join).
    fn values_join_row(
        &self,
        gb: &Binding,
        vrow: &[Option<Term>],
        cols: &[ValuesCol],
        glayout: &VarLayout,
    ) -> Option<Binding> {
        let mut merged = gb.clone();
        for (cell, col) in vrow.iter().zip(cols) {
            let Some(term) = cell else { continue };
            match *col {
                ValuesCol::Match(c) => match gb[c] {
                    Some(id) if self.id_to_term(id, glayout.is_pred[c]).as_ref() != Some(term) => {
                        return None
                    }
                    Some(_) => {}
                    None => merged[c] = Some(self.values_cell_id(term, glayout.is_pred[c])),
                },
                ValuesCol::Bind(c) => {
                    merged[c] = Some(self.values_cell_id(term, glayout.is_pred[c]))
                }
                ValuesCol::Alias(_) => {}
            }
        }
        Some(merged)
    }

    /// The [`ValuesCol::Alias`] half of the VALUES join, once the SELECT
    /// expressions are in `gb`: `false` when an alias holds a different term
    /// than the VALUES row; an unbound alias takes the VALUES term.
    fn values_alias_join(
        &self,
        gb: &mut Binding,
        vrow: &[Option<Term>],
        cols: &[ValuesCol],
    ) -> bool {
        for (cell, col) in vrow.iter().zip(cols) {
            let (Some(term), ValuesCol::Alias(c)) = (cell, *col) else {
                continue;
            };
            match gb[c] {
                Some(id) if self.id_to_term(id, false).as_ref() != Some(term) => return false,
                Some(_) => {}
                None => gb[c] = Some(self.term_to_id(term)),
            }
        }
        true
    }

    /// The id a VALUES term takes in a column: a predicate-typed column
    /// resolves its ids through the predicate dictionary, so a term goes
    /// there as a synthetic id (which resolves anywhere).
    fn values_cell_id(&self, term: &Term, is_pred: bool) -> u32 {
        if is_pred {
            self.extras.borrow_mut().intern(term)
        } else {
            self.term_to_id(term)
        }
    }

    /// Project a single solution into result-variable order (no aggregation).
    ///
    /// `b` / `layout` hold the WHERE variables in their first `where_len`
    /// columns, then the SELECT-expression columns the caller added (see
    /// `eval_select_solutions`, and `OrderCtx` / `order_extend` in the
    /// streaming executor): an expression item reads its column — so each
    /// expression is evaluated once per solution, left to right — and only
    /// one whose alias is a WHERE variable (no column of its own) is
    /// evaluated here.
    fn project_items(
        &self,
        b: &Binding,
        layout: &VarLayout,
        where_len: usize,
        q: &SelectQuery,
        result_vars: &[String],
    ) -> Result<Binding> {
        match &q.projection {
            Projection::All => Ok(result_vars
                .iter()
                .map(|v| layout.index.get(v).and_then(|&i| b[i]))
                .collect()),
            Projection::Items(items) => items
                .iter()
                .map(|it| match it {
                    SelectItem::Var(v) => Ok(layout.index.get(v).and_then(|&i| b[i])),
                    // Computed up front into the alias column (see
                    // `eval_select_solutions`).
                    SelectItem::Expr(Expr::GraphFn { .. } | Expr::Pfn { .. }, alias) => {
                        Ok(layout.index.get(alias).and_then(|&i| b[i]))
                    }
                    SelectItem::Expr(e, alias) => match layout.index.get(alias) {
                        Some(&i) if i >= where_len && i < b.len() => Ok(b[i]),
                        _ => Ok(self.eval_id(e, b, layout)),
                    },
                })
                .collect(),
        }
    }

    /// Evaluate a projected advanced graph function over `sols` (all the
    /// WHERE solutions, or one GROUP BY group): resolve each vertex argument
    /// to its distinct bindings across `sols` (a constant IRI to its one
    /// node), the `predSet` against the dictionary, and run the gfun library
    /// on the shared CSR. `constant` is upstream's no-solution path, where a
    /// variable argument is looked up as if it were an IRI and so is a
    /// missing vertex. A variable in `bind_only` ([`bind_only_vars`]) has no
    /// usable binding: upstream keeps BIND results in string columns and
    /// rejects them as vertices ("src must be an entity", GE:2583-2606),
    /// whatever their value. Returns the value's id (a plain-literal JSON
    /// text, an `xsd:boolean` for `cycleBoolean`, …).
    fn eval_graph_fn(
        &self,
        call: &GCall,
        sols: &[&Binding],
        layout: &VarLayout,
        bind_only: &HashSet<String>,
        constant: bool,
    ) -> Result<Option<u32>> {
        let csr = self.gfun_csr()?;
        let nodes = |arg: &Option<VarOrIri>| -> Vec<GNode> {
            match arg {
                None => Vec::new(),
                Some(VarOrIri::Iri(iri)) => vec![gfun::iri_node(&csr, self.dict, iri)],
                Some(VarOrIri::Var(_)) if constant => vec![GNode::MISSING],
                Some(VarOrIri::Var(v)) if bind_only.contains(v) => Vec::new(),
                Some(VarOrIri::Var(v)) => self.distinct_gfn_nodes(v, sols, layout, &csr),
            }
        };
        let (srcs, dsts) = (nodes(&call.src), nodes(&call.dst));
        // A vertex argument whose variable has no usable binding: upstream's
        // `for uid … for vid …` loop never runs, leaving `{"paths":[]}`
        // (`false` for cycleBoolean). Decided here because the library reads
        // an empty `srcs` as "no source given" (clusterCoeff's global form).
        if (call.src.is_some() && srcs.is_empty()) || (call.dst.is_some() && dsts.is_empty()) {
            let value = match call.kind {
                GFnKind::CycleBoolean => Value::Bool(false),
                _ => Value::Str {
                    value: r#"{"paths":[]}"#.into(),
                    lang: None,
                },
            };
            self.charge_gfun_output(call.kind.name(), value.lexical().len())?;
            return Ok(Some(self.value_to_id(&value)));
        }
        let mut args = call.to_gargs(srcs, dsts, self.dict);
        args.where_empty = constant;
        // The call is bounded by what is left of the query's budget.
        let left = self.gfun_output_left();
        let mut ctx = GFunCtx::new(&csr, self.dict).with_max_output_bytes(left);
        if let Some(flag) = &self.cancel {
            ctx = ctx.with_cancel(flag);
        }
        let out = gfun::eval(call.kind, &ctx, &args).map_err(|e| {
            // The call's own bound error, once earlier calls of the query
            // spent part of the budget, is the query's budget error.
            let at_budget = matches!(&e, GStoreError::Query(m)
                if m.starts_with(&format!("{}: more than ", call.kind.name()))
                    && m.contains(&format!(" {left} bytes of output"))
                    && !m.contains(" paths or "));
            if left < self.gfun_max_output && at_budget {
                gfun::query_output_budget_exceeded(call.kind.name(), self.gfun_max_output)
            } else {
                e
            }
        })?;
        let value = match out {
            // Upstream stores the JSON text as a plain literal (GE:1578,
            // GE:2019). `confidenceDegree`'s `pfn_type` result replaces the
            // whole upstream response with `{"results": …}`; this engine has
            // no such response mode and returns its JSON as a plain literal.
            GFunValue::Json(text) | GFunValue::ResultsJson(text) => Value::Str {
                value: text,
                lang: None,
            },
            GFunValue::Bool(v) => Value::Bool(v),
            GFunValue::Int(v) => Value::Int(v),
            GFunValue::Num(v) => Value::Double(v),
        };
        let bytes = match &value {
            Value::Str { value, .. } => value.len(),
            v => v.lexical().len(),
        };
        self.charge_gfun_output(call.kind.name(), bytes)?;
        Ok(Some(self.value_to_id(&value)))
    }

    /// The graph-function output this query may still produce (see
    /// [`with_gfun_max_output_bytes`](Self::with_gfun_max_output_bytes)).
    fn gfun_output_left(&self) -> usize {
        self.gfun_max_output.saturating_sub(self.gfun_spent.get())
    }

    /// Charge `bytes` of graph-function / PFN output (by the call `label`)
    /// to the query's budget; an error once the query's output passes it.
    fn charge_gfun_output(&self, label: &str, bytes: usize) -> Result<()> {
        let spent = self.gfun_spent.get().saturating_add(bytes);
        if spent > self.gfun_max_output {
            return Err(gfun::query_output_budget_exceeded(
                label,
                self.gfun_max_output,
            ));
        }
        self.gfun_spent.set(spent);
        Ok(())
    }

    /// Evaluate a projected graph function or PFN call (see
    /// [`eval_graph_fn`](Self::eval_graph_fn) / [`eval_pfn`](Self::eval_pfn)).
    fn eval_proj_call(
        &self,
        call: &ProjCall,
        sols: &[&Binding],
        layout: &VarLayout,
        bind_only: &HashSet<String>,
        constant: bool,
    ) -> Result<Option<u32>> {
        match call {
            ProjCall::Graph(c) => self.eval_graph_fn(c, sols, layout, bind_only, constant),
            ProjCall::Pfn { name, json } => {
                self.eval_pfn(name, json, sols, layout, bind_only, constant)
            }
        }
    }

    /// Evaluate a projected `PFN.name({…})` over `sols` as upstream's
    /// `pfnQuery` / `pfnQueryByVar` do ([`crate::pfn::call`]): with
    /// `constant` (no solutions) the function runs once on the argument as
    /// written and its output is the value; otherwise every `"?v"` argument
    /// value takes each distinct term `?v` is bound to across `sols` (a
    /// variable bound only by BIND, or to a computed value, has no usable
    /// binding, as for graph functions) and the value is the JSON array of
    /// the outputs. The value is a plain literal holding that text; the
    /// `/api` layer answers it as upstream's `{"results": …}`. The calls run
    /// with [`with_pfn`](Self::with_pfn)'s caller over this query's CSR.
    fn eval_pfn(
        &self,
        name: &str,
        json: &str,
        sols: &[&Binding],
        layout: &VarLayout,
        bind_only: &HashSet<String>,
        constant: bool,
    ) -> Result<Option<u32>> {
        let args = crate::pfn::call::parse_args(name, json)?;
        let Some(caller) = &self.pfn else {
            let mut msg = format!(
                "PFN.{name}(…): no PFN function registry is attached to this query (functions \
                 are managed per user with the server's funcudb / funquery operations; an \
                 embedded database attaches one with Database::set_pfn_caller)"
            );
            if !crate::pfn::RUNTIME_AVAILABLE {
                msg.push_str(&format!("; besides, {}", crate::pfn::FEATURE_HINT));
            }
            return Err(GStoreError::Query(msg));
        };
        // Looked up once (upstream `getPfnSoFile`, before any call — so a
        // missing or uncompiled function fails even when nothing would run).
        let func = caller.resolve(name).map_err(|e| {
            if constant {
                e
            } else {
                crate::pfn::call::by_var_error(e)
            }
        })?;
        let csr = self.gfun_csr()?;
        let graph = crate::pfn::CsrGraphCtx::new(&csr, self.dict);
        // Bounded by what is left of the query's graph-function budget.
        let left = self.gfun_output_left();
        let var_values = |var: &str| -> Option<Vec<String>> {
            let &idx = layout.index.get(var)?;
            if bind_only.contains(var) {
                return Some(Vec::new());
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for b in sols {
                let Some(id) = b[idx] else { continue };
                if is_synth(id) || !seen.insert(id) {
                    continue;
                }
                if let Some(s) = self.resolve_string(Some(id), layout.is_pred[idx]) {
                    out.push(s);
                }
            }
            Some(out)
        };
        let run = |params: &str| -> Result<String> {
            self.check_cancel()?;
            // Upstream logs each call (`SLOG_CORE`) and a failed one
            // (`SLOG_ERROR("run dynamic function fail: …")`).
            crate::gs_debug!("PFN.{name}: calling with {params}");
            caller
                .run(&func, params, &graph, self.cancel.as_deref(), left)
                .inspect_err(|e| {
                    if !matches!(e, GStoreError::Cancelled) {
                        crate::gs_warn!("PFN.{name}: the call failed: {e}");
                    }
                })
        };
        let text = crate::pfn::call::evaluate(name, &args, constant, var_values, run, left)?;
        self.charge_gfun_output(&format!("PFN.{name}"), text.len())?;
        Ok(Some(self.value_to_id(&Value::Str {
            value: text,
            lang: None,
        })))
    }

    /// The distinct vertices a graph-function variable is bound to across
    /// `sols`, in first-appearance order. Unbound rows are skipped (GE:2582
    /// `!= INVALID`); a computed value that is not a stored term (e.g. a
    /// VALUES result outside the dictionary, like upstream's string columns,
    /// "src must be an entity", GE:2577) is skipped (variables bound only by
    /// BIND never get here, see `eval_graph_fn`); a stored literal is
    /// passed with its dictionary id and no CSR vertex, as upstream passes
    /// its literal id (it has no edges and prints as its literal text); a
    /// predicate-position binding is the entity with the same IRI, if any.
    /// A variable the WHERE clause never binds has no bindings.
    fn distinct_gfn_nodes(
        &self,
        var: &str,
        sols: &[&Binding],
        layout: &VarLayout,
        csr: &CsrGraph,
    ) -> Vec<GNode> {
        let Some(&idx) = layout.index.get(var) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for b in sols {
            let Some(id) = b[idx] else { continue };
            if is_synth(id) {
                continue;
            }
            let entity = if layout.is_pred[idx] {
                match self.dict.pred(id).and_then(|key| self.dict.entity_id(&key)) {
                    Some(e) => e,
                    None => continue,
                }
            } else {
                id
            };
            if seen.insert(entity) {
                out.push(GNode::resolve(csr, Some(entity)));
            }
        }
        out
    }

    /// Group solutions and compute the projected rows of an aggregate query
    /// (one per group that passes HAVING, sorted by ORDER BY), following
    /// SPARQL 1.1 §18.2.4.1: every aggregate in the SELECT expressions,
    /// HAVING and ORDER BY is computed once per group into a hidden column
    /// of the group's row, and the expressions — with the aggregates replaced
    /// by those columns — are then ordinary expressions over the row. So
    /// builtins wrapping aggregates (`ROUND(AVG(?x))`, `STR(COUNT(*))`,
    /// `SUM(?a)/COUNT(?a)`, `COALESCE(MIN(?x), 0)`, `IF(COUNT(*) > 1, …)`)
    /// evaluate like any other expression. SELECT expressions are evaluated
    /// in order (a later one may use an earlier alias) and ORDER BY sees the
    /// aliases. A group row binds each GROUP BY variable to the group's key
    /// and, as before, every other WHERE variable to its value in the group's
    /// first solution — which the projection cannot show: projecting a
    /// non-grouped variable, or using one in a SELECT expression outside an
    /// aggregate, is a query error (§11.4, review sparqlconf#15; HAVING and
    /// ORDER BY still see the first solution's value). `bind_only` is
    /// [`bind_only_vars`] of the pattern, for the projected graph functions.
    /// With `weights`, each solution stands for as many equal ones as its
    /// weight says; the aggregates must be ones
    /// [`size_aggregate_rows`](Self::size_aggregate_rows) takes.
    fn eval_aggregation(
        &self,
        solutions: &[Binding],
        weights: Option<&[u64]>,
        layout: &VarLayout,
        bind_only: &HashSet<String>,
        q: &SelectQuery,
    ) -> Result<Vec<Binding>> {
        let items = match &q.projection {
            Projection::Items(items) => items,
            Projection::All => {
                return Err(GStoreError::Query(
                    "SELECT * with aggregation is not allowed".into(),
                ))
            }
        };
        // SPARQL 1.1 §11.4 (Aggregate Projection Restrictions): a variable
        // of the WHERE pattern may be projected — or used in a SELECT
        // expression outside an aggregate — only when it is a GROUP BY key.
        // Anything else would show the value of an arbitrary solution of
        // its group (the first one), so it is a query error (review
        // sparqlconf#15). Allowed besides the keys: a variable of a
        // trailing VALUES block (joined after grouping, §18.2.4.3), an
        // earlier SELECT alias, a sub-expression equal to a GROUP BY
        // expression (`(STR(?o) AS ?k) … GROUP BY STR(?o)`), and what the
        // pattern never binds (unbound in every group). Graph-function and
        // PFN projections and EXISTS are not looked into.
        fn ungrouped<'e>(
            e: &'e Expr,
            keys: &[Expr],
            allowed: &HashSet<&str>,
            layout: &VarLayout,
        ) -> Option<&'e str> {
            if keys.contains(e) {
                return None;
            }
            let free = |x: &'e Expr| ungrouped(x, keys, allowed, layout);
            match e {
                Expr::Var(v) => (layout.index.contains_key(v) && !allowed.contains(v.as_str()))
                    .then_some(v.as_str()),
                Expr::Const(_)
                | Expr::Aggregate { .. }
                | Expr::GraphFn { .. }
                | Expr::Pfn { .. }
                | Expr::Exists(..) => None,
                Expr::Or(a, b)
                | Expr::And(a, b)
                | Expr::Compare(_, a, b)
                | Expr::Arith(_, a, b) => free(a).or_else(|| free(b)),
                Expr::Not(a) | Expr::Unary(_, a) => free(a),
                Expr::Builtin(_, args) | Expr::IriCall { args, .. } => args.iter().find_map(free),
                Expr::In { expr, list, .. } => free(expr).or_else(|| list.iter().find_map(free)),
            }
        }
        let mut allowed: HashSet<&str> = q
            .group_by
            .iter()
            .filter_map(|e| match e {
                Expr::Var(v) => Some(v.as_str()),
                _ => None,
            })
            .collect();
        if let Some((vars, _)) = &q.values {
            allowed.extend(vars.iter().map(String::as_str));
        }
        for it in items {
            let bad = match it {
                SelectItem::Var(v) => (layout.index.contains_key(v)
                    && !allowed.contains(v.as_str()))
                .then_some(v.as_str()),
                SelectItem::Expr(e, _) => ungrouped(e, &q.group_by, &allowed, layout),
            };
            if let Some(v) = bad {
                let what = if q.group_by.is_empty() {
                    "an aggregate query without GROUP BY (one group)"
                } else {
                    "a GROUP BY query"
                };
                return Err(GStoreError::Query(format!(
                    "?{v} is not grouped: {what} may project a variable of the WHERE \
                     pattern, or use it in a SELECT expression, only as a GROUP BY key or \
                     inside an aggregate (SPARQL 1.1 §11.4); group by ?{v} or project \
                     (SAMPLE(?{v}) AS ?…)"
                )));
            }
            if let SelectItem::Expr(_, alias) = it {
                allowed.insert(alias);
            }
        }

        // Group key = the GROUP BY expression values (empty ⇒ one group,
        // also over zero rows): a plain variable keys by its bound term
        // itself (RDF term identity, in the variable's own id space), an
        // expression by its computed value. The groups come in the order of
        // their first solutions (see `aggregate`).
        let groups = self.group_solutions(solutions, &q.group_by, layout);

        // §18.2.4.1: lift every aggregate into a hidden group-row column.
        let mut aggs: Vec<Expr> = Vec::new();
        let lifted_items: Vec<Option<Expr>> = items
            .iter()
            .map(|it| match it {
                SelectItem::Expr(Expr::GraphFn { .. } | Expr::Pfn { .. }, _)
                | SelectItem::Var(_) => None,
                SelectItem::Expr(e, _) => Some(lift_aggregates(e, &mut aggs)),
            })
            .collect();
        let having: Vec<Expr> = q
            .having
            .iter()
            .map(|h| lift_aggregates(h, &mut aggs))
            .collect();
        let order_by: Vec<OrderCondition> = q
            .order_by
            .iter()
            .map(|o| OrderCondition {
                expr: lift_aggregates(&o.expr, &mut aggs),
                descending: o.descending,
            })
            .collect();
        let mut glayout = group_layout(layout, aggs.len());
        // One column per SELECT expression alias.
        let mut alias_cols = Vec::with_capacity(items.len());
        for it in items {
            alias_cols.push(match it {
                SelectItem::Var(_) => None,
                SelectItem::Expr(_, alias) => Some(match glayout.index.get(alias) {
                    Some(&i) => {
                        glayout.is_pred[i] = false;
                        i
                    }
                    None => {
                        let i = glayout.names.len();
                        glayout.index.insert(alias.clone(), i);
                        glayout.names.push(alias.clone());
                        glayout.is_pred.push(false);
                        i
                    }
                }),
            });
        }

        // A trailing VALUES block (§18.2.4.3) joins the group rows after
        // HAVING: on the GROUP BY and projected variables, and on the SELECT
        // aliases once they are computed (as the join of the projected rows
        // would); any other VALUES variable is not in scope after grouping,
        // so the VALUES row binds it, visible to the SELECT expressions.
        let values_cols = match &q.values {
            Some((vars, _)) => self.values_columns(vars, q, items, &alias_cols, &mut glayout),
            None => Vec::new(),
        };

        // The group rows, or with ORDER BY … LIMIT only the best ones (see
        // `aggregate`).
        let mut grows = self.group_rows(q, &order_by, &glayout, groups.len());
        // Variable-free graph-function values: item index → (id, bytes).
        let mut fixed_gfn: HashMap<usize, (Option<u32>, usize)> = HashMap::new();
        let mut sols: Vec<&Binding> = Vec::new();
        for g in 0..groups.len() {
            sols.clear();
            sols.extend(groups.members(g).iter().map(|&i| &solutions[i]));
            let weights: Option<Vec<u64>> =
                weights.map(|w| groups.members(g).iter().map(|&i| w[i]).collect());
            let gb = self.group_row(&sols, weights.as_deref(), layout, &glayout, &aggs);
            // HAVING: drop groups failing any constraint.
            if !having
                .iter()
                .all(|h| self.eval_ebv(h, &gb, &glayout) == Some(true))
            {
                continue;
            }
            // An advanced graph function over the group's solutions
            // (upstream: once per GROUP BY group, GE:2546-2620). One whose
            // vertex arguments name no variable has the same value in every
            // group: it is computed once, and its output is charged to the
            // query's budget for every group that shows it (review
            // gap-gfun-fuzz#5).
            let mut gfn_values: Vec<Option<Option<u32>>> = Vec::with_capacity(items.len());
            for (idx, it) in items.iter().enumerate() {
                gfn_values.push(match it {
                    SelectItem::Expr(Expr::GraphFn { func, args }, _) => {
                        let call = GCall::from_ast(*func, args)?;
                        let fixed = !matches!(call.src, Some(VarOrIri::Var(_)))
                            && !matches!(call.dst, Some(VarOrIri::Var(_)));
                        match fixed_gfn.get(&idx) {
                            Some(&(id, bytes)) if fixed => {
                                self.check_cancel()?;
                                self.charge_gfun_output(call.kind.name(), bytes)?;
                                Some(id)
                            }
                            _ => {
                                let before = self.gfun_spent.get();
                                let id =
                                    self.eval_graph_fn(&call, &sols, layout, bind_only, false)?;
                                if fixed {
                                    fixed_gfn.insert(idx, (id, self.gfun_spent.get() - before));
                                }
                                Some(id)
                            }
                        }
                    }
                    SelectItem::Expr(Expr::Pfn { name, json }, _) => {
                        Some(self.eval_pfn(name, json, &sols, layout, bind_only, false)?)
                    }
                    _ => None,
                });
            }
            let joined: Vec<(Binding, Option<&Vec<Option<Term>>>)> = match &q.values {
                None => vec![(gb, None)],
                Some((_, vrows)) => vrows
                    .iter()
                    .filter_map(|vrow| {
                        self.values_join_row(&gb, vrow, &values_cols, &glayout)
                            .map(|row| (row, Some(vrow)))
                    })
                    .collect(),
            };
            for (mut gb, vrow) in joined {
                // One grouped solution, one identity for `BNODE(str)`.
                let _solution = self.ctx.solution_scope();
                for ((lifted, gfn), col) in lifted_items.iter().zip(&gfn_values).zip(&alias_cols) {
                    let Some(col) = *col else { continue };
                    gb[col] = match (gfn, lifted) {
                        (Some(v), _) => *v,
                        (None, Some(e)) => self.eval_id(e, &gb, &glayout),
                        (None, None) => None,
                    };
                }
                if let Some(vrow) = vrow {
                    if !self.values_alias_join(&mut gb, vrow, &values_cols) {
                        continue;
                    }
                }
                self.push_group_row(&mut grows, gb, &glayout);
            }
        }
        // In their final order, and without DISTINCT, only the first
        // OFFSET + LIMIT group rows can reach the result
        // (`apply_row_modifiers` skips OFFSET rows, then keeps LIMIT): the
        // rest are neither sorted nor projected (K.9). With DISTINCT two
        // group rows may project to the same row, so every one is.
        let cut = match q.limit {
            Some(limit) if !q.distinct => q.offset.unwrap_or(0).saturating_add(limit),
            _ => usize::MAX,
        };
        let mut grows = self.finish_group_rows(grows, cut, &order_by, &glayout)?;
        grows.truncate(cut);
        Ok(grows
            .iter()
            .map(|gb| {
                items
                    .iter()
                    .zip(&alias_cols)
                    .map(|(it, col)| match (it, col) {
                        (SelectItem::Var(v), _) => glayout.index.get(v).and_then(|&i| gb[i]),
                        (_, Some(col)) => gb[*col],
                        (_, None) => None,
                    })
                    .collect()
            })
            .collect())
    }

    /// A group's row (see [`eval_aggregation`](Self::eval_aggregation)) over
    /// `glayout` (the WHERE `layout` extended by [`group_layout`] and maybe
    /// alias columns): the group's first solution, then the value of each
    /// lifted aggregate of `aggs` (an error leaves its column unbound).
    fn group_row(
        &self,
        sols: &[&Binding],
        weights: Option<&[u64]>,
        layout: &VarLayout,
        glayout: &VarLayout,
        aggs: &[Expr],
    ) -> Binding {
        let mut gb: Binding = match sols.first() {
            Some(b) => (*b).clone(),
            None => Binding::unbound(layout.len()),
        };
        gb.resize(glayout.len(), None);
        for (i, a) in aggs.iter().enumerate() {
            if let Expr::Aggregate {
                func,
                distinct,
                arg,
                sep,
            } = a
            {
                // (How often a solution is there matters to these three only.)
                let weights = weights.filter(|_| {
                    !distinct && matches!(func, AggFunc::Count | AggFunc::Sum | AggFunc::Avg)
                });
                if let Some(weights) = weights {
                    gb[layout.len() + i] =
                        self.weighed_aggregate(*func, arg.as_deref(), sols, weights, layout);
                    continue;
                }
                gb[layout.len() + i] = self.eval_aggregate(
                    *func,
                    *distinct,
                    arg.as_deref(),
                    sep.as_deref(),
                    sols,
                    layout,
                );
            }
        }
        gb
    }

    /// HAVING over all of `sols` as one group (no GROUP BY) — upstream treats
    /// a projected graph function as an aggregate, so its HAVING applies.
    fn having_holds(&self, q: &SelectQuery, sols: &[&Binding], layout: &VarLayout) -> bool {
        if q.having.is_empty() {
            return true;
        }
        let mut aggs = Vec::new();
        let having: Vec<Expr> = q
            .having
            .iter()
            .map(|h| lift_aggregates(h, &mut aggs))
            .collect();
        let glayout = group_layout(layout, aggs.len());
        let gb = self.group_row(sols, None, layout, &glayout, &aggs);
        having
            .iter()
            .all(|h| self.eval_ebv(h, &gb, &glayout) == Some(true))
    }

    /// Compute one aggregate over a group's solutions, as the id of its
    /// value (`None`: an error, which leaves the column unbound).
    ///
    /// `DISTINCT` drops repeated RDF terms (hash-based; it compared values
    /// pairwise, which was quadratic and counted `"01"` and `"1"` as one —
    /// review query#12, sparqlconf#10). `MIN` / `MAX` pick by the `ORDER BY`
    /// order (§18.5.1.7 / §18.5.1.8: blank nodes < IRIs < literals, then
    /// by value, ties by the term), so the answer no longer depends on the
    /// order of the input (review query#8, sparqlconf#7); they, `SAMPLE` and
    /// `GROUP_CONCAT` keep the terms as stored (`"5"^^xsd:int` stays an
    /// `xsd:int`, `"01"` stays `"01"`). `SUM` / `AVG` skip non-numeric
    /// values — an extension: SPARQL makes the aggregate an error there —
    /// and `AVG` divides by the number of values it summed (review query#7).
    fn eval_aggregate(
        &self,
        func: AggFunc,
        distinct: bool,
        arg: Option<&Expr>,
        sep: Option<&str>,
        sols: &[&Binding],
        layout: &VarLayout,
    ) -> Option<u32> {
        // COUNT(*) counts solutions; COUNT(DISTINCT *) counts the distinct
        // solution mappings (SPARQL 1.1 §18.5.1.1), so dedup bindings before
        // counting when the DISTINCT modifier is present. A mapping holds
        // only the query's own variables: the hidden variables of `[]` /
        // `( … )` (existential blank nodes, which `SELECT DISTINCT *` leaves
        // out too) and a mixed predicate variable's predicate-space twin are
        // not part of it. The mappings seen are rows: inline up to six
        // visible variables, so the set is one table, not a block per
        // distinct solution (K.9).
        if func == AggFunc::Count && arg.is_none() {
            if distinct {
                let visible: Vec<usize> = (0..layout.len())
                    .filter(|&i| {
                        let name = &layout.names[i];
                        !is_anon_var(name) && !name.starts_with(PRED_ALIAS_PREFIX)
                    })
                    .collect();
                let mut seen: HashSet<Binding> = HashSet::new();
                let n = sols
                    .iter()
                    .filter(|b| {
                        seen.insert(
                            visible
                                .iter()
                                .map(|&i| b.get(i).copied().flatten())
                                .collect(),
                        )
                    })
                    .count();
                return Some(self.int_id(n as i64));
            }
            return Some(self.int_id(sols.len() as i64));
        }
        let arg = arg?;
        // COUNT([DISTINCT] ?v) counts the ids ?v is bound to, without
        // decoding them (see `aggregate`).
        if let (AggFunc::Count, Expr::Var(v)) = (func, arg) {
            if let Some(id) = self.count_var(v, distinct, sols, layout) {
                return Some(id);
            }
        }
        // COUNT / SUM / AVG over every value need only the values.
        if !distinct && matches!(func, AggFunc::Count | AggFunc::Sum | AggFunc::Avg) {
            let vals: Vec<Value> = sols
                .iter()
                .filter_map(|b| self.eval_value(arg, b, layout))
                .collect();
            return self
                .numeric_aggregate(func, &vals)
                .map(|v| self.value_to_id(&v));
        }
        let items = self.aggregate_terms(arg, sols, layout);
        let items: Vec<&AggTerm> = if distinct {
            let mut seen: HashSet<&AggTerm> = HashSet::with_capacity(items.len());
            items.iter().filter(|it| seen.insert(*it)).collect()
        } else {
            items.iter().collect()
        };
        match func {
            AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                let vals: Vec<Value> = items.iter().filter_map(|it| self.agg_value(it)).collect();
                self.numeric_aggregate(func, &vals)
                    .map(|v| self.value_to_id(&v))
            }
            AggFunc::Min | AggFunc::Max => {
                let want = if func == AggFunc::Min {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                let mut best: Option<(_, &AggTerm)> = None;
                for it in items {
                    let Some(v) = self.agg_value(it) else {
                        continue;
                    };
                    let key = order_key(&Some(v));
                    let replace = match &best {
                        None => true,
                        Some((best_key, best_it)) => {
                            key.cmp(best_key).then_with(|| {
                                if it == *best_it {
                                    std::cmp::Ordering::Equal
                                } else {
                                    self.agg_term(it).cmp(&self.agg_term(best_it))
                                }
                            }) == want
                        }
                    };
                    if replace {
                        best = Some((key, it));
                    }
                }
                best.map(|(_, it)| self.agg_id(it))
            }
            AggFunc::Sample => items.first().map(|it| self.agg_id(it)),
            // The lexical forms (`STR`) of the terms, as a simple literal.
            AggFunc::GroupConcat => {
                let parts: Vec<String> = items
                    .iter()
                    .filter_map(|it| self.agg_term(it))
                    .map(|t| match t {
                        Term::Literal { value, .. } => value,
                        Term::Iri(s) | Term::Blank(s) => s,
                    })
                    .collect();
                Some(self.value_to_id(&Value::Str {
                    value: parts.join(sep.unwrap_or(" ")),
                    lang: None,
                }))
            }
        }
    }

    /// `COUNT` / `SUM` / `AVG` of `vals` (`None` for another function, or
    /// an arithmetic error). `AVG` is the sum of the numeric values divided
    /// by how many there are, with the query's division (so an integer
    /// average is a decimal, or truncated in upstream mode); 0 when there
    /// are none (§18.5.1.4).
    fn numeric_aggregate(&self, func: AggFunc, vals: &[Value]) -> Option<Value> {
        match func {
            AggFunc::Count => Some(Value::Int(vals.len() as i64)),
            AggFunc::Sum => Some(sum_values(vals)),
            AggFunc::Avg => {
                let (sum, n) = sum_numeric(vals);
                if n == 0 {
                    Some(Value::Int(0))
                } else {
                    sum.arith_with(ArithOp::Div, &Value::Int(n as i64), self.integer_division)
                }
            }
            _ => None,
        }
    }

    /// What an aggregate collects from each solution (errors skipped): the
    /// ids a variable is bound to, or the terms an expression evaluates to.
    fn aggregate_terms(&self, arg: &Expr, sols: &[&Binding], layout: &VarLayout) -> Vec<AggTerm> {
        let column = match arg {
            Expr::Var(v) => layout.index.get(v).copied().filter(|&i| !layout.is_pred[i]),
            _ => None,
        };
        match column {
            Some(i) => sols
                .iter()
                .filter_map(|b| b.get(i).copied().flatten())
                .map(AggTerm::Id)
                .collect(),
            None => sols
                .iter()
                .filter_map(|b| self.eval_term(arg, b, layout))
                .map(AggTerm::Term)
                .collect(),
        }
    }

    fn agg_value(&self, it: &AggTerm) -> Option<Value> {
        match it {
            AggTerm::Id(id) => self.id_to_value(*id, false),
            AggTerm::Term(t) => Some(Value::from_term(t)),
        }
    }

    fn agg_term(&self, it: &AggTerm) -> Option<Term> {
        match it {
            AggTerm::Id(id) => self.id_to_term(*id, false),
            AggTerm::Term(t) => Some(t.clone()),
        }
    }

    fn agg_id(&self, it: &AggTerm) -> u32 {
        match it {
            AggTerm::Id(id) => *id,
            AggTerm::Term(t) => self.term_to_id(t),
        }
    }

    // ---- property paths --------------------------------------------------
    //
    // SPARQL 1.1 §18.4 defines a path pattern's solutions as a multiset:
    // a predicate step is a triple pattern, `inv(P)` swaps the end points,
    // `seq(P, Q)` is a join through a fresh variable and `alt(P, Q)` a union
    // (so both keep every route: review query#9 / sparqlconf#4), while the
    // closures (`*`, `+`, ALP) and `?` and a negated property set produce
    // each solution once. A walk keeps the multiset as counts ([`Reached`]:
    // each node once, with the number of routes to it), so `/` and `|` cost
    // the distinct nodes of each step, not the routes — which grow as
    // degree^length, inside a closure too. The `(start, end)` pairs keep
    // their counts too ([`CountedPairs`]) until a consumer takes their
    // copies one at a time: the streaming executor hands each copy to its
    // sink, so `ASK`, `EXISTS` and `LIMIT` stop after the copies they take;
    // the materializing one pushes them. Every copy past a pair's first is
    // charged to the query's budget ([`with_path_max_duplicates`](Self::with_path_max_duplicates)),
    // and where only existence or distinctness matters each pair is handed
    // out once (round-3 review: the pairs were expanded eagerly, so a short
    // `ASK` over one triple used exponential memory). Reached nodes come out
    // in a fixed order — the stores' sorted lists, followed breadth first —
    // never in a hash set's iteration order, so `LIMIT` / `OFFSET` pages
    // and `ORDER BY` ties are the same on every run (review
    // gap-accel-soundness#1).

    /// Evaluate a single property-path pattern into bindings over the layout
    /// (each pair's copies, see [`path_copies`](Self::path_copies)).
    fn eval_path_pattern(&self, p: &PathPattern, layout: &VarLayout) -> Vec<Binding> {
        let mut out = Vec::new();
        for ((s, o), k) in self.path_pattern_pairs(p) {
            let mut b = Binding::unbound(layout.len());
            if !bind_node(&mut b, &p.subject, s, layout) || !bind_node(&mut b, &p.object, o, layout)
            {
                continue;
            }
            let n = self.path_copies(k);
            if !self.charge_path_duplicates(n - 1) {
                return Vec::new();
            }
            for _ in 1..n {
                out.push(b.clone());
            }
            out.push(b);
        }
        out
    }

    /// The `(start, end)` pairs of a path pattern, with their numbers of
    /// routes and its constant end points fixed. A constant that is not in
    /// the dictionary still matches itself at length zero (`<unknown> :p*
    /// ?x` binds `?x` to `<unknown>`, §18.4 ZeroLengthPath / ALP): it gets a
    /// synthetic id, which has no edges, so only the zero-length matches
    /// reach it (review sparqlconf#13).
    fn path_pattern_pairs(&self, p: &PathPattern) -> CountedPairs {
        let end = |t: &PatternTerm| match t {
            PatternTerm::Term(t) => Some(self.term_to_id(t)),
            PatternTerm::Var(_) => None,
        };
        self.path_pairs(&p.path, end(&p.subject), end(&p.object))
    }

    /// All `(start, end)` pairs matching `path`, constrained by known
    /// endpoints — a multiset kept as counts (each pair once, with its
    /// number of routes), in a deterministic order.
    fn path_pairs(&self, path: &PathExpr, subj: Option<u32>, obj: Option<u32>) -> CountedPairs {
        let mut out = Vec::new();
        match (subj, obj) {
            (Some(s), _) => {
                for (e, k) in self.path_reach_counted(path, s, false).nodes {
                    if obj.is_none_or(|o| o == e) {
                        out.push(((s, e), k));
                    }
                }
            }
            (None, Some(o)) => {
                // Walk the path backwards from the object.
                for (s, k) in self.path_reach_counted(path, o, true).nodes {
                    out.push(((s, o), k));
                }
            }
            (None, None) => {
                // Both ends free: enumerate from every node of the graph
                // (§18.4: the zero-length matches are `nodes(G)`).
                let mut nodes: Vec<u32> = self.store.subject_keys();
                nodes.extend(self.store.object_keys());
                nodes.sort_unstable();
                nodes.dedup();
                for s in nodes {
                    if self.cancelled() {
                        break;
                    }
                    for (e, k) in self.path_reach_counted(path, s, false).nodes {
                        out.push(((s, e), k));
                    }
                }
            }
        }
        out
    }

    /// How many copies of a path solution reached by `k` routes are handed
    /// out: `k` — a multiset (§18.4) — or one where only existence or
    /// distinctness matters ([`path_sets`](Self::path_sets)).
    fn path_copies(&self, k: u64) -> u64 {
        if self.path_sets.get() {
            1
        } else {
            k.max(1)
        }
    }

    /// Charge `extra` repeated path solutions to the query's budget
    /// ([`with_path_max_duplicates`](Self::with_path_max_duplicates)):
    /// `false` — and the query fails with a query error — once it is spent.
    fn charge_path_duplicates(&self, extra: u64) -> bool {
        if extra == 0 {
            return true;
        }
        let spent = self.path_duplicates.get().saturating_add(extra);
        self.path_duplicates.set(spent);
        if spent <= self.path_max_duplicates {
            return true;
        }
        let mut failed = self.failed.borrow_mut();
        if failed.is_none() {
            *failed = Some(GStoreError::Query(format!(
                "a property path of this query has more than {} repeated solutions: a `/` or \
                 `|` path reaches the same pair of nodes by that many routes, each a solution \
                 of its own (SPARQL 1.1 §18.4); ask for distinct solutions (DISTINCT, ASK, \
                 EXISTS), a LIMIT, or a closure (`*`, `+`) instead",
                self.path_max_duplicates
            )));
        }
        false
    }

    /// Make the solutions computed while the returned guard lives handed
    /// out by path pair (`sets`) or by route (see [`PathSetMode`]).
    fn path_set_mode(&self, sets: bool) -> ModeGuard<bool> {
        ModeGuard::set(&self.path_sets, sets)
    }

    /// Say how many of the solutions streamed while the returned guard lives
    /// are wanted before their reader may stop, `None` for all of them (the
    /// one flag "the caller may stop early", see the field `wanted`).
    fn wanting(&self, solutions: Option<usize>) -> ModeGuard<Option<usize>> {
        ModeGuard::set(&self.wanted, solutions)
    }

    /// After how many solutions the reader of the streamed solutions may
    /// stop; `None`: it reads all of them ([`wanting`](Self::wanting)).
    fn wanted(&self) -> Option<usize> {
        self.wanted.get()
    }

    /// Whether the solutions of SELECT `q` only matter as distinct rows, so
    /// its property paths may hand each pair out once: `DISTINCT` without
    /// aggregation or projected graph function, and no function anywhere in
    /// the query that gives each solution a value of its own (`BNODE`,
    /// `RAND`, `UUID`, `STRUUID`, a user or PFN function) — every other
    /// operator keeps the set of distinct solutions whatever their
    /// multiplicities. Sub-`SELECT`s decide for themselves.
    fn select_wants_path_sets(&self, q: &SelectQuery, has_agg: bool, gfns: bool) -> bool {
        if !q.distinct || has_agg || gfns {
            return false;
        }
        let items = match &q.projection {
            Projection::All => Vec::new(),
            Projection::Items(items) => items
                .iter()
                .filter_map(|it| match it {
                    SelectItem::Expr(e, _) => Some(e),
                    SelectItem::Var(_) => None,
                })
                .collect(),
        };
        !(items.into_iter().any(|e| self.expr_is_volatile(e))
            || q.having
                .iter()
                .chain(q.order_by.iter().map(|o| &o.expr))
                .any(|e| self.expr_is_volatile(e))
            || self.pattern_is_volatile(&q.pattern))
    }

    /// Whether `gp` evaluates an expression that gives each solution a
    /// value of its own (see [`select_wants_path_sets`](Self::select_wants_path_sets)).
    fn pattern_is_volatile(&self, gp: &GraphPattern) -> bool {
        match gp {
            GraphPattern::Empty
            | GraphPattern::Bgp(_)
            | GraphPattern::Path(_)
            | GraphPattern::Values(_, _) => false,
            GraphPattern::Join(a, b) | GraphPattern::Union(a, b) | GraphPattern::Minus(a, b) => {
                self.pattern_is_volatile(a) || self.pattern_is_volatile(b)
            }
            GraphPattern::LeftJoin(a, b, fs) => {
                self.pattern_is_volatile(a)
                    || self.pattern_is_volatile(b)
                    || fs.iter().any(|e| self.expr_is_volatile(e))
            }
            GraphPattern::Filter(fs, inner) => {
                fs.iter().any(|e| self.expr_is_volatile(e)) || self.pattern_is_volatile(inner)
            }
            GraphPattern::Extend(inner, _, e) => {
                self.pattern_is_volatile(inner) || self.expr_is_volatile(e)
            }
            GraphPattern::SubSelect(sq) => {
                let items = match &sq.projection {
                    Projection::All => false,
                    Projection::Items(items) => items.iter().any(|it| match it {
                        SelectItem::Expr(e, _) => self.expr_is_volatile(e),
                        SelectItem::Var(_) => false,
                    }),
                };
                items
                    || sq
                        .group_by
                        .iter()
                        .chain(&sq.having)
                        .chain(sq.order_by.iter().map(|o| &o.expr))
                        .any(|e| self.expr_is_volatile(e))
                    || self.pattern_is_volatile(&sq.pattern)
            }
            GraphPattern::Graph(_, inner) => self.pattern_is_volatile(inner),
            GraphPattern::Service { pattern, .. } => self.pattern_is_volatile(pattern),
        }
    }

    /// Whether expression `e` gives each solution a value of its own.
    fn expr_is_volatile(&self, e: &Expr) -> bool {
        match e {
            Expr::Var(_) | Expr::Const(_) => false,
            Expr::Or(a, b) | Expr::And(a, b) | Expr::Arith(_, a, b) | Expr::Compare(_, a, b) => {
                self.expr_is_volatile(a) || self.expr_is_volatile(b)
            }
            Expr::Not(a) | Expr::Unary(_, a) => self.expr_is_volatile(a),
            Expr::In { expr, list, .. } => {
                self.expr_is_volatile(expr) || list.iter().any(|x| self.expr_is_volatile(x))
            }
            Expr::Builtin(name, args) => {
                matches!(
                    name.to_ascii_uppercase().as_str(),
                    "BNODE" | "RAND" | "UUID" | "STRUUID"
                ) || self.functions.get(name).is_some()
                    || args.iter().any(|x| self.expr_is_volatile(x))
            }
            Expr::Exists(_, gp) => self.pattern_is_volatile(gp),
            Expr::Aggregate { arg, .. } => arg.as_deref().is_some_and(|a| self.expr_is_volatile(a)),
            // User, PFN and graph functions: whatever they compute.
            Expr::IriCall { .. } | Expr::Pfn { .. } | Expr::GraphFn { .. } => true,
        }
    }

    /// The nodes reached from `start` by following `path` (or, if `reverse`,
    /// the nodes from which `start` is reached via `path`), each once, with
    /// the number of routes to it for `/` and `|` (see the section comment),
    /// in a deterministic order.
    fn path_reach_counted(&self, path: &PathExpr, start: u32, reverse: bool) -> Reached {
        let mut out = Reached::default();
        self.path_reach_into(path, start, reverse, 1, &mut out);
        out
    }

    /// [`path_reach_counted`](Self::path_reach_counted), adding every node
    /// reached to `out` `k` times (the routes that led to `start`).
    fn path_reach_into(
        &self,
        path: &PathExpr,
        start: u32,
        reverse: bool,
        k: u64,
        out: &mut Reached,
    ) {
        // Cooperative cancellation (a deadline or `/cancel`): a path over
        // every node, or a closure, can run long (review robust#5); the
        // Result-returning caller turns the cut-short result into Cancelled.
        if self.cancelled() {
            return;
        }
        match path {
            PathExpr::Pred(iri) => {
                self.note_path_step();
                if let Some(pid) = self.path_pred_id(iri) {
                    // A triple pattern: each node once (the triples are a set).
                    if reverse {
                        out.add_distinct(self.store.s_by_po(pid, start), k);
                    } else {
                        out.add_distinct(self.store.o_by_sp(start, pid), k);
                    }
                }
            }
            PathExpr::Inverse(inner) => self.path_reach_into(inner, start, !reverse, k, out),
            PathExpr::Seq(a, b) => {
                // forward: a then b; reverse: b then a (with reverse
                // traversal). A join through a fresh variable: every route
                // to an intermediate node continues along every route from
                // it, so their numbers multiply — counted once per distinct
                // intermediate node, not walked once per route.
                let (first, second) = if reverse { (b, a) } else { (a, b) };
                for (mid, m) in self.path_reach_counted(first, start, reverse).nodes {
                    if self.cancelled() {
                        break;
                    }
                    self.path_reach_into(second, mid, reverse, k.saturating_mul(m), out);
                }
            }
            PathExpr::Alt(a, b) => {
                // A union: a node reached by both branches comes twice.
                self.path_reach_into(a, start, reverse, k, out);
                self.path_reach_into(b, start, reverse, k, out);
            }
            PathExpr::ZeroOrOne(inner) => {
                // A set (§18.4 ZeroOrOnePath): `start` itself, then every
                // other node one step away, each once.
                let mut seen = PathSeen::default();
                seen.insert(start);
                let mut nodes = vec![start];
                for (n, _) in self.path_reach_counted(inner, start, reverse).nodes {
                    if seen.insert(n) {
                        nodes.push(n);
                    }
                }
                out.add_distinct(nodes, k);
            }
            PathExpr::ZeroOrMore(inner) => {
                out.add_distinct(self.path_closure(inner, start, reverse, true), k);
            }
            PathExpr::OneOrMore(inner) => {
                out.add_distinct(self.path_closure(inner, start, reverse, false), k);
            }
            PathExpr::NegatedSet(members) => {
                // §18.2.2.3: `!(p₁|…|pᵢ|^pᵢ₊₁|…|^pₘ)` is
                // `alt(NPS({p₁…pᵢ}), inv(NPS({pᵢ₊₁…pₘ})))`: the forward
                // members are excluded from one step in the walk's own
                // direction, the inverse members from one step against it.
                // `!^p` alone has no forward branch, `!p` and `!()` no
                // inverse one (review query#2 / sparqlconf#3).
                let forward: Vec<&str> = members
                    .iter()
                    .filter(|(_, inv)| !*inv)
                    .map(|(iri, _)| iri.as_str())
                    .collect();
                let inverse: Vec<&str> = members
                    .iter()
                    .filter(|(_, inv)| *inv)
                    .map(|(iri, _)| iri.as_str())
                    .collect();
                if !forward.is_empty() || inverse.is_empty() {
                    out.add_distinct(self.negated_step(&forward, start, reverse), k);
                }
                if !inverse.is_empty() {
                    out.add_distinct(self.negated_step(&inverse, start, !reverse), k);
                }
            }
        }
    }

    /// One step of `NPS(banned)` from `start` — forward along a triple, or
    /// backward when `reverse` — over every predicate not in `banned`. The
    /// step is a set (§18.4: `{ μ | ∃ triple(x, p, y), p ∉ S }`), so a node
    /// linked through several such predicates comes once.
    fn negated_step(&self, banned: &[&str], start: u32, reverse: bool) -> Vec<u32> {
        self.note_path_step();
        let banned: Vec<PredId> = banned
            .iter()
            .filter_map(|iri| self.path_pred_id(iri))
            .collect();
        let edges = if reverse {
            self.store.ps_by_o(start)
        } else {
            self.store.po_by_s(start)
        };
        let mut seen = PathSeen::default();
        edges
            .into_iter()
            .filter(|&(p, n)| !banned.contains(&p) && seen.insert(n))
            .map(|(_, n)| n)
            .collect()
    }

    /// Transitive closure for `*`/`+` (§18.4 ALP): every node reached from
    /// `start` in one or more steps of `inner` (plus `start` itself when
    /// `reflexive`), each once, breadth first in discovery order.
    fn path_closure(
        &self,
        inner: &PathExpr,
        start: u32,
        reverse: bool,
        reflexive: bool,
    ) -> Vec<u32> {
        let mut out = Vec::new();
        let mut frontier = std::collections::VecDeque::from([start]);
        let mut visited = PathSeen::default();
        if reflexive {
            out.push(start);
            visited.insert(start);
        }
        while let Some(n) = frontier.pop_front() {
            // One cancellation check per frontier step (review robust#5).
            if self.cancelled() {
                break;
            }
            // The inner path's multiplicities do not matter here: only
            // which nodes it reaches.
            for (next, _) in self.path_reach_counted(inner, n, reverse).nodes {
                if visited.insert(next) {
                    out.push(next);
                    frontier.push_back(next);
                }
            }
        }
        out
    }

    fn path_pred_id(&self, iri: &str) -> Option<PredId> {
        self.dict
            .predicate_id(&Term::iri(iri.to_string()).dict_key())
    }

    /// Count one property-path step ([`EvalStats::path_steps`]).
    fn note_path_step(&self) {
        let mut s = self.stats.get();
        s.path_steps += 1;
        self.stats.set(s);
    }

    // ---- graph-pattern algebra -------------------------------------------

    /// Evaluate a graph pattern to its full set of solution bindings.
    ///
    /// Patterns are evaluated bottom-up and combined: a `Bgp` runs as one
    /// index-pushed unit, a `Union` concatenates branches, and a `Join` is
    /// reordered (most selective first) and combined with hash joins — which
    /// avoids the cartesian blow-up of naive left-to-right evaluation. An
    /// OPTIONAL's right side and a group's operands the store counts exactly
    /// are evaluated restricted to the values the solutions before them bind
    /// (module `sip`, source `src/query/sip.rs`): the same solutions, in the
    /// same order, for less work. The conjuncts of a FILTER over a BGP (or
    /// over BINDs over one) are checked inside the BGP's joins as soon as
    /// their variables are bound (module `filter_push`, source
    /// `src/query/filter_push.rs`).
    fn eval_pattern(&self, gp: &GraphPattern, layout: &VarLayout) -> Vec<Binding> {
        match gp {
            GraphPattern::Empty => vec![Binding::unbound(layout.len())],
            GraphPattern::Bgp(tps) => self.eval_bgp(tps, layout),
            GraphPattern::Union(a, b) => {
                let mut left = self.eval_pattern(a, layout);
                left.extend(self.eval_pattern(b, layout));
                left
            }
            // Over a plain BGP, mandatory-substring constraints (CONTAINS/
            // STRSTARTS/…) also prune candidates by the dictionary's texts
            // before the join; the exact filters still run, so both are
            // purely accelerations.
            GraphPattern::Filter(filters, inner) => self.eval_filter(filters, inner, layout),
            GraphPattern::Join(_, _) => {
                let mut conjuncts = Vec::new();
                flatten_join(gp, &mut conjuncts);
                self.eval_join(&conjuncts, layout)
            }
            GraphPattern::LeftJoin(a, b, filters) => {
                let left = self.eval_pattern(a, layout);
                self.eval_optional(left, a, b, filters, layout)
            }
            GraphPattern::Minus(a, b) => {
                let left = self.eval_pattern(a, layout);
                self.eval_minus_of(left, a, b, layout)
            }
            GraphPattern::Extend(inner, var, expr) => {
                let mut sols = self.eval_pattern(inner, layout);
                // Each solution is one of its own for `BNODE(str)`, also when
                // another one is equal to it; a BIND error/unbound leaves the
                // variable unbound (no row drop).
                self.apply_bind(&mut sols, var, expr, layout);
                sols
            }
            GraphPattern::Values(vars, rows) => self.eval_values(vars, rows, layout),
            GraphPattern::SubSelect(sq) => self.eval_subselect(sq, layout),
            GraphPattern::Path(p) => self.eval_path_pattern(p, layout),
            GraphPattern::Graph(g, inner) => self.eval_graph(g, inner, layout),
            GraphPattern::Service {
                endpoint,
                silent,
                pattern,
            } => self.eval_service(endpoint, *silent, pattern, layout),
        }
    }

    /// Evaluate a `SERVICE [SILENT] <iri> { inner }` federated pattern.
    ///
    /// The inner pattern is serialized as a `SELECT * WHERE { … }` query, POSTed
    /// to the remote endpoint over HTTP, and the returned SPARQL-results JSON is
    /// decoded into bindings over this query's [`VarLayout`] (each returned term
    /// interned via the shared dictionary/extras so it joins with outer
    /// solutions). On any failure (variable endpoint, unserializable inner
    /// pattern, connection, HTTP or parse error) a non-`SILENT` service is
    /// the query's error, naming the endpoint and the cause (SPARQL 1.1
    /// Federated Query §4; review robust#6 / tests-b#2 / sec#17: it used to
    /// yield no solutions, so the query answered as if the endpoint had no
    /// data), while a `SILENT` one yields the single identity solution so the
    /// outer query still returns. A refusal by policy is the query's error
    /// too, `SILENT` or not: `SERVICE` denied altogether, or an endpoint
    /// at a host-local address under [`ServicePolicy::RemoteHosts`](crate::db::ServicePolicy::RemoteHosts).
    fn eval_service(
        &self,
        endpoint: &ServiceRef,
        silent: bool,
        inner: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        // A failure: under SILENT the identity solution, one all-unbound row
        // (preserves outer bindings under a join); otherwise the query's
        // error (see `failed`, reported by `check_cancel`), carrying `why`.
        let fail = |silent: bool, why: String| -> Vec<Binding> {
            if silent {
                return vec![Binding::unbound(layout.len())];
            }
            let mut failed = self.failed.borrow_mut();
            if failed.is_none() {
                *failed = Some(GStoreError::Query(why));
            }
            Vec::new()
        };

        // A query that an earlier failure (or a cancel) already doomed
        // contacts no further endpoint: an `EXISTS` evaluated per solution
        // (in a projection, BIND or ORDER BY, where no FILTER loop polls the
        // failure) would otherwise repeat a request already known to fail
        // once per solution, each up to the client's timeouts.
        if self.cancelled() {
            return Vec::new();
        }

        // Refused outright when this evaluator may not contact remote
        // endpoints (reported as an error by `check_cancel`).
        let refuse_local = match self.service_policy {
            crate::db::ServicePolicy::Denied => {
                self.service_denied.set(true);
                return Vec::new();
            }
            crate::db::ServicePolicy::RemoteHosts => true,
            crate::db::ServicePolicy::AnyHost => false,
        };

        // Only constant-IRI endpoints are supported; a variable endpoint can't
        // be resolved without per-solution evaluation (uncommon — see backlog).
        let url = match endpoint {
            ServiceRef::Iri(iri) => iri.as_str(),
            ServiceRef::Var(v) => {
                return fail(
                    silent,
                    format!(
                        "SERVICE ?{v}: a variable endpoint is not supported (name the endpoint's \
                         IRI, or use SERVICE SILENT to skip it)"
                    ),
                )
            }
        };

        // Serialize the inner pattern to a remote SELECT query.
        let Some(query) = serialize_service_query(inner) else {
            return fail(
                silent,
                format!(
                    "SERVICE <{url}>: the pattern cannot be sent to the endpoint (only triple \
                     patterns, groups and UNION can; use SERVICE SILENT to skip it)"
                ),
            );
        };

        // Fetch + parse the remote SPARQL-results JSON (depth-limited: a
        // hostile reply is an error, not a stack overflow).
        let opts = crate::http_client::PostOptions {
            refuse_local,
            ..crate::http_client::PostOptions::default()
        };
        let solutions = match crate::http_client::sparql_post_opts(url, &query, &opts)
            .and_then(|body| crate::http_client::parse_sparql_json(&body))
        {
            Ok(sols) => sols,
            Err(e) if crate::http_client::is_host_local_refusal(&e) => {
                // A policy refusal, reported as the query's error (see
                // `failed`) like a denied `SERVICE`, not as "no solution".
                let mut failed = self.failed.borrow_mut();
                if failed.is_none() {
                    *failed = Some(GStoreError::Query(format!(
                        "SERVICE <{url}>: {e} (this server does not contact loopback, \
                         link-local or other host-local addresses on a client's behalf: its \
                         load policy does not allow host-local hosts)"
                    )));
                }
                return Vec::new();
            }
            Err(e) => return fail(silent, format!("SERVICE <{url}>: {e}")),
        };

        // Map each returned solution into this query's layout. Variables the
        // outer layout doesn't know about are ignored; the rest are interned to
        // ids so they join with outer solutions exactly like local bindings.
        solutions
            .into_iter()
            .map(|row| {
                let mut b = Binding::unbound(layout.len());
                for (var, term) in row {
                    if let Some(&idx) = layout.index.get(&var) {
                        b[idx] = Some(self.term_to_id(&term));
                    }
                }
                b
            })
            .collect()
    }

    /// Build a sub-evaluator over a named graph's store that shares this
    /// evaluator's `extras` interner, so computed terms (BIND/VALUES/aggregates)
    /// produced inside the `GRAPH` block resolve back here.
    fn graph_sub_evaluator<'b>(
        &'b self,
        gstore: &'a TripleStore,
        named: &'a BTreeMap<u32, TripleStore>,
    ) -> Evaluator<'a, TripleStore> {
        Evaluator {
            dict: self.dict,
            store: gstore,
            vstree: None,
            vs_policy: self.vs_policy,
            named: Some(named),
            extras: Rc::clone(&self.extras),
            plan_cache: std::cell::RefCell::new(HashMap::default()),
            unplanned: std::cell::RefCell::default(),
            graph_cache: std::cell::RefCell::new(None),
            functions: Rc::clone(&self.functions),
            cancel: self.cancel.clone(), // cancellation propagates into GRAPH blocks
            algo_cache: std::cell::RefCell::new(AlgoCache::default()), // per-graph, not shared
            // The index covers the dictionary, which the named graphs share.
            string_index: std::cell::RefCell::new(self.string_index.borrow().clone()),
            string_index_tried: std::cell::Cell::new(self.string_index_tried.get()),
            string_index_provider: self.string_index_provider,
            substrings: self.substrings,
            own_substrings: Rc::clone(&self.own_substrings),
            substring_memo: Rc::clone(&self.substring_memo),
            memo: Rc::clone(&self.memo),
            service_policy: self.service_policy,
            service_denied: Rc::clone(&self.service_denied),
            failed: Rc::clone(&self.failed),
            // Graph functions inside a GRAPH block run over that named graph:
            // its CSR is built from the sub-evaluator's own store.
            csr_provider: None,
            gfun_csr: std::cell::RefCell::new(None),
            integer_division: self.integer_division,
            topk: self.topk,
            stats: Rc::clone(&self.stats),
            gfun_max_output: self.gfun_max_output,
            gfun_spent: Rc::clone(&self.gfun_spent),
            pfn: self.pfn.clone(),
            // Same NOW(), BNODE(str) nodes and pattern cache as the outer query.
            ctx: Rc::clone(&self.ctx),
            path_max_duplicates: self.path_max_duplicates,
            path_duplicates: Rc::clone(&self.path_duplicates),
            path_sets: Rc::clone(&self.path_sets),
            wanted: Rc::clone(&self.wanted),
            value_sets: Rc::clone(&self.value_sets),
            meter: Default::default(),
        }
    }

    /// Evaluate a `GRAPH (<iri> | ?g) { inner }` pattern. A constant graph runs
    /// `inner` against that named graph's store; a variable graph runs it against
    /// every named graph, binding the variable to each. The default graph is not
    /// visited (per SPARQL, `GRAPH ?g` ranges over named graphs only).
    fn eval_graph(&self, g: &GraphTerm, inner: &GraphPattern, layout: &VarLayout) -> Vec<Binding> {
        let Some(named) = self.named else {
            return Vec::new();
        };
        match g {
            GraphTerm::Iri(iri) => {
                let Some(gid) = self.dict.entity_id(&Term::iri(iri.clone()).dict_key()) else {
                    return Vec::new();
                };
                match named.get(&gid) {
                    Some(gstore) => self
                        .graph_sub_evaluator(gstore, named)
                        .eval_pattern(inner, layout),
                    None => Vec::new(),
                }
            }
            GraphTerm::Var(v) => {
                let vi = layout.index[v];
                let mut out = Vec::new();
                for (&gid, gstore) in named {
                    let sub = self.graph_sub_evaluator(gstore, named);
                    for mut b in sub.eval_pattern(inner, layout) {
                        if self.graph_name_agrees(b[vi], gid, layout.is_pred[vi]) {
                            b[vi] = Some(gid);
                            out.push(b);
                        }
                    }
                }
                out
            }
        }
    }

    /// `Graph(?g, P)` joins the graph name with P's solutions (SPARQL 1.1
    /// §18.5): a solution of P that binds `?g` itself — `?g` used inside the
    /// graph pattern — is kept only when it binds it to this graph, `gid`
    /// (review query#3 / sparqlconf#1: the binding was overwritten, so
    /// `GRAPH ?g { ?g :created ?t }` returned every subject's row and an
    /// `INSERT … WHERE` wrote them). Compared in the entity space: equal
    /// dictionary ids are the same term; a computed (synthetic) id or a
    /// predicate-space slot is compared by its term.
    fn graph_name_agrees(&self, bound: Option<u32>, gid: u32, is_pred: bool) -> bool {
        match bound {
            None => true,
            Some(id) if id == gid && !is_pred => true,
            Some(id) if is_pred || is_synth(id) => match self.id_to_term(id, is_pred) {
                Some(t) => self.id_to_term(gid, false).as_ref() == Some(&t),
                None => false,
            },
            Some(_) => false,
        }
    }

    /// Keep the solutions of `rows` every filter of `filters` holds on.
    fn retain_filtered(&self, rows: &mut Vec<Binding>, filters: &[Expr], layout: &VarLayout) {
        rows.retain(|b| {
            // Cooperative cancellation between rows: once requested, drop
            // remaining rows instead of evaluating (possibly expensive)
            // filters; the Result-returning caller turns the truncated
            // result into GStoreError::Cancelled via check_cancel().
            if self.cancelled() {
                return false;
            }
            filters
                .iter()
                .all(|f| self.eval_ebv(f, b, layout) == Some(true))
        });
    }

    /// OPTIONAL: the solutions `left` of `a` left-joined with the solutions
    /// of `b` under `filters` (see [`eval_left_join`](Self::eval_left_join)).
    ///
    /// A property path of the right side whose end point the left side binds
    /// is walked from each left solution's value (round-3 review of
    /// sparqlconf#9): evaluated on its own it ran from every node of the
    /// graph. Any other right side is evaluated restricted to the values
    /// every left solution gives the variables it shares, when that pays
    /// (`sip`): it then holds every right solution compatible with a left
    /// one, in its own order, so the output is the same. Without a left
    /// solution no right side is evaluated (as the streaming executor does).
    fn eval_optional(
        &self,
        left: Vec<Binding>,
        a: &GraphPattern,
        b: &GraphPattern,
        filters: &[Expr],
        layout: &VarLayout,
    ) -> Vec<Binding> {
        let avars = pattern_vars(a, layout);
        if let Some(group) = self.bound_right(b, &avars, layout) {
            if left.is_empty() {
                return left;
            }
            let probes = self.path_join_probes(&group, &avars, layout);
            return self.eval_left_join_bound(left, &probes, filters, layout);
        }
        if left.is_empty() && sip::active() {
            return left;
        }
        let right = self.eval_optional_right(&left, b, layout);
        self.eval_left_join(left, b, right, filters, layout)
    }

    /// MINUS: the solutions `left` of `a` without those that have a
    /// compatible solution of `b` (see [`eval_minus`]).
    fn eval_minus_of(
        &self,
        left: Vec<Binding>,
        a: &GraphPattern,
        b: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        let right = self.eval_pattern(b, layout);
        let lvars = pattern_vars(a, layout);
        let rvars = pattern_vars(b, layout);
        eval_minus(left, &lvars, right, &rvars)
    }

    /// OPTIONAL (left outer join). For each left solution, keep all compatible
    /// right solutions (after applying the OPTIONAL's inner FILTERs to the
    /// merged binding); if none, keep the left solution unextended. `right`
    /// may lack right solutions no left solution is compatible with (a
    /// restricted evaluation, see [`eval_optional`](Self::eval_optional)):
    /// the output is the same.
    ///
    /// A hash join: the right solutions are indexed on the variables the
    /// right pattern shares with what the left solutions bind ([`RowIndex`],
    /// also when some solutions leave them unbound), so each left solution
    /// meets only its compatible right solutions — not every one of them
    /// (review sparqlconf#2: quadratic, 12-16 s for 20,000 x 10,000 rows).
    /// Cancellation is polled between left solutions. The output order is
    /// unchanged: left-major, right-minor.
    fn eval_left_join(
        &self,
        left: Vec<Binding>,
        b_pat: &GraphPattern,
        right: Vec<Binding>,
        filters: &[Expr],
        layout: &VarLayout,
    ) -> Vec<Binding> {
        // The right pattern's variables some left solution binds (any other
        // one is compatible with every left solution).
        let shared: Vec<usize> = pattern_vars(b_pat, layout)
            .into_iter()
            .filter(|&v| left.iter().any(|l| l[v].is_some()))
            .collect();
        let index = RowIndex::new(&right, &shared);
        let mut out = Vec::new();
        for l in &left {
            if self.cancelled() {
                // Reported by the caller's `check_cancel`.
                return Vec::new();
            }
            let mut matched = false;
            let _ = index.for_each_candidate(&right, l, |ri| {
                if let Some(m) = merge_bindings(l, &right[ri]) {
                    if filters
                        .iter()
                        .all(|f| self.eval_ebv(f, &m, layout) == Some(true))
                    {
                        out.push(m);
                        matched = true;
                    }
                }
                ControlFlow::<()>::Continue(())
            });
            if !matched {
                out.push(l.clone());
            }
        }
        out
    }

    /// The right side `b` of an OPTIONAL as a [`PathJoin`] seeded by the
    /// left side's variables `seed`, when one of its property paths has an
    /// end point among them; `None` otherwise (it is then evaluated on its
    /// own, as before).
    fn bound_right<'g>(
        &self,
        b: &'g GraphPattern,
        seed: &[usize],
        layout: &VarLayout,
    ) -> Option<PathJoin<'g>> {
        let mut conjuncts = Vec::new();
        flatten_join(b, &mut conjuncts);
        PathJoin::new_seeded(&conjuncts, layout, seed)
    }

    /// [`eval_left_join`](Self::eval_left_join) with a right side whose
    /// path is walked from each left solution ([`bound_right`](Self::bound_right),
    /// `probes` from [`path_join_probes`](Self::path_join_probes)): each
    /// left solution is joined with the right side's parts depth first —
    /// the solutions of `{ l } ⋈ right`, left-major, as the streaming
    /// executor produces them — and kept as it is when none passes the
    /// filters.
    fn eval_left_join_bound(
        &self,
        left: Vec<Binding>,
        probes: &[topk::JoinProbe<'_>],
        filters: &[Expr],
        layout: &VarLayout,
    ) -> Vec<Binding> {
        let mut out = Vec::new();
        for l in left {
            if self.cancelled() {
                // Reported by the caller's `check_cancel`.
                return Vec::new();
            }
            let mut matched = false;
            let flow = self.path_join_dfs(probes, layout, l.clone(), &mut |m| {
                if filters
                    .iter()
                    .all(|f| self.eval_ebv(f, &m, layout) == Some(true))
                {
                    out.push(m);
                    matched = true;
                }
                ControlFlow::Continue(())
            });
            if flow.is_break() {
                // Cancelled, or the path budget is spent (reported).
                return Vec::new();
            }
            if !matched {
                out.push(l);
            }
        }
        out
    }

    /// Evaluate an inline VALUES block into bindings over the query layout.
    fn eval_values(
        &self,
        vars: &[String],
        rows: &[Vec<Option<Term>>],
        layout: &VarLayout,
    ) -> Vec<Binding> {
        rows.iter()
            .map(|row| {
                let mut b = Binding::unbound(layout.len());
                for (vi, cell) in vars.iter().zip(row.iter()) {
                    if let (Some(&idx), Some(term)) = (layout.index.get(vi), cell.as_ref()) {
                        b[idx] = Some(self.term_to_id(term));
                    }
                }
                b
            })
            .collect()
    }

    /// Evaluate a sub-SELECT and lift its result rows into the outer layout.
    fn eval_subselect(&self, sq: &SelectQuery, layout: &VarLayout) -> Vec<Binding> {
        let (vars, is_pred, rows) = match self.eval_select_solutions(sq) {
            Ok(t) => t,
            Err(e) => {
                // Reported as the query's error (see `failed`), never as
                // "no solution" — which would invert a `NOT EXISTS`.
                let mut failed = self.failed.borrow_mut();
                if failed.is_none() {
                    *failed = Some(e);
                }
                return Vec::new();
            }
        };
        // Map each sub-query result column to an outer layout slot (by name).
        let slots: Vec<Option<usize>> = vars.iter().map(|v| layout.index.get(v).copied()).collect();
        rows.into_iter()
            .map(|r| {
                let mut b = Binding::unbound(layout.len());
                for (col, &id) in r.iter().enumerate() {
                    if let Some(idx) = slots[col] {
                        // A predicate-typed inner column carries a *predicate*-
                        // dictionary id, but a variable a sub-SELECT binds is
                        // never predicate-typed in the outer layout (it is
                        // entity-space, or mixed, see `VarLayout::build`).
                        // Re-mint such a value in the entity space with
                        // `term_to_id`: the term's dictionary id when it has
                        // one — so it joins with the same IRI bound elsewhere
                        // — else a synthetic id (idempotent per term).
                        b[idx] = match id {
                            Some(pid) if is_pred[col] && !is_synth(pid) => {
                                self.id_to_term(pid, true).map(|t| self.term_to_id(&t))
                            }
                            other => other,
                        };
                    }
                }
                b
            })
            .collect()
    }

    /// Evaluate a conjunction of patterns, joining smallest/connected first.
    fn eval_join(&self, conjuncts: &[&GraphPattern], layout: &VarLayout) -> Vec<Binding> {
        self.eval_join_restricted(conjuncts, layout, None)
    }

    /// [`eval_join`](Self::eval_join), its solutions cut to those `outer`
    /// admits where that pays (see [`eval_restricted`](Self::eval_restricted);
    /// `None`: no restriction from outside the group).
    ///
    /// The conjuncts are joined in the order [`join_plan`](Self::join_plan)
    /// gives — the smallest first, then the smallest connected one, sizes
    /// being the solution counts of the full evaluations (a lightweight join
    /// optimizer). A conjunct the store counts exactly is evaluated only at
    /// its turn, restricted to the values the solutions joined so far (and
    /// `outer`) give its variables when that pays (`sip`): it then holds
    /// every solution those can join with, in its own order, so the joins
    /// give what they give with its full evaluation.
    fn eval_join_restricted(
        &self,
        conjuncts: &[&GraphPattern],
        layout: &VarLayout,
        outer: Option<&Restriction>,
    ) -> Vec<Binding> {
        // A property path whose end point another conjunct binds runs from
        // the bound values instead of from every node (review sparqlconf#9).
        if let Some(group) = PathJoin::new(conjuncts, layout) {
            return self.eval_path_join(&group, layout);
        }
        let mut plan = self.join_plan(conjuncts, layout);
        let mut acc: Vec<Binding> = Vec::new();
        let mut acc_vars: Vec<usize> = Vec::new();
        for (k, &pick) in plan.order.iter().enumerate() {
            // Cooperative cancellation between the joins (review robust#5).
            if k > 0 && self.cancelled() {
                return Vec::new();
            }
            let sources: &[&[Binding]] = if k == 0 { &[] } else { &[&acc] };
            let part = plan.parts[pick].take();
            let vars = &plan.vars[pick];
            let rows = self.join_part_rows(part, conjuncts[pick], vars, sources, outer, layout);
            acc = if k == 0 {
                rows
            } else {
                join_sets(&acc, &acc_vars, &rows, vars)
            };
            for &v in vars {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
            if acc.is_empty() {
                break;
            }
        }
        acc
    }

    /// [`eval_join`](Self::eval_join) for a group with a property path
    /// whose end point another conjunct binds (see [`PathJoin`]): the parts
    /// are joined in [`PathJoin::order_from`]; a [`PathJoinStep::Bound`] path
    /// extends each solution so far from the value it gives the end point.
    fn eval_path_join(&self, group: &PathJoin<'_>, layout: &VarLayout) -> Vec<Binding> {
        let (mut rows, steps) = self.path_join_plan(group, layout);
        let mut acc: Vec<Binding> = Vec::new();
        let mut acc_vars: Vec<usize> = Vec::new();
        for (k, step) in steps.into_iter().enumerate() {
            // Cooperative cancellation between the joins (review robust#5).
            if self.cancelled() {
                return Vec::new();
            }
            match step {
                PathJoinStep::Rows(i) => {
                    let rb = rows[i]
                        .take()
                        .unwrap_or_else(|| self.eval_pattern(&group.parts[i], layout));
                    acc = if k == 0 {
                        rb
                    } else {
                        join_sets(&acc, &acc_vars, &rb, &group.vars[i])
                    };
                }
                PathJoinStep::Bound(i) => {
                    let GraphPattern::Path(p) = group.parts[i].as_ref() else {
                        unreachable!("only a path is joined from its bound end point");
                    };
                    let mut cache = BoundPathCache::default();
                    let mut next = Vec::new();
                    for (n, l) in acc.iter().enumerate() {
                        if n % 64 == 63 && self.cancelled() {
                            return Vec::new();
                        }
                        for &(pair, k) in self.bound_path_pairs(p, l, layout, &mut cache).iter() {
                            if let Some(m) = extend_by_path(l, p, pair, layout) {
                                let copies = self.path_copies(k);
                                if !self.charge_path_duplicates(copies - 1) {
                                    return Vec::new();
                                }
                                for _ in 1..copies {
                                    next.push(m.clone());
                                }
                                next.push(m);
                            }
                        }
                    }
                    acc = next;
                }
            }
            for &v in &group.vars[step.part()] {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
            if acc.is_empty() {
                break;
            }
        }
        acc
    }

    /// The solutions of every part of `group` that is evaluated on its own
    /// (`None` for the paths joined from a bound end point, see
    /// [`PathJoin`]) and the order the parts are joined in — shared by both
    /// executors, so they produce the same solutions in the same order.
    fn path_join_plan(
        &self,
        group: &PathJoin<'_>,
        layout: &VarLayout,
    ) -> (Vec<Option<Vec<Binding>>>, Vec<PathJoinStep>) {
        self.path_join_plan_from(group, &[], layout)
    }

    /// [`path_join_plan`](Self::path_join_plan) for joining solutions that
    /// already bind `seed` ([`PathJoin::order_from`]).
    fn path_join_plan_from(
        &self,
        group: &PathJoin<'_>,
        seed: &[usize],
        layout: &VarLayout,
    ) -> (Vec<Option<Vec<Binding>>>, Vec<PathJoinStep>) {
        let rows: Vec<Option<Vec<Binding>>> = group
            .parts
            .iter()
            .zip(&group.ends)
            .map(|(part, ends)| ends.is_empty().then(|| self.eval_pattern(part, layout)))
            .collect();
        let sizes: Vec<Option<usize>> = rows.iter().map(|r| r.as_ref().map(Vec::len)).collect();
        let steps = group.order_from(&sizes, seed);
        (rows, steps)
    }

    /// The `(start, end)` pairs of path pattern `p` that may extend the
    /// solution `l` of a bind join: walked from the subject when `l` binds
    /// it, else backwards from the object when `l` binds that, else (an
    /// end point left unbound, e.g. by OPTIONAL) with both ends free —
    /// each computed once per value in `cache`. Together with
    /// [`extend_by_path`] this is exactly the join of `l` with the path's
    /// own solutions.
    fn bound_path_pairs(
        &self,
        p: &PathPattern,
        l: &Binding,
        layout: &VarLayout,
        cache: &mut BoundPathCache,
    ) -> PathPairs {
        let bound = |t: &PatternTerm| match t {
            PatternTerm::Var(v) => l[layout.index[v]],
            PatternTerm::Term(_) => None,
        };
        let from = match (bound(&p.subject), bound(&p.object)) {
            (Some(s), _) => (false, s),
            (None, Some(o)) => (true, o),
            (None, None) => {
                return Rc::clone(
                    cache
                        .free
                        .get_or_insert_with(|| Rc::new(self.path_pattern_pairs(p))),
                )
            }
        };
        Rc::clone(cache.from.entry(from).or_insert_with(|| {
            let (backwards, v) = from;
            // The path's own solutions over a variable end point start at
            // the graph's nodes (§18.4: the zero-length matches are
            // `nodes(G)`), so a value bound elsewhere that is no node of
            // the graph — a VALUES or BIND term, a node of another graph —
            // matches nothing, not even itself.
            if !self.is_graph_node(v) {
                return Rc::new(Vec::new());
            }
            Rc::new(if backwards {
                self.path_pairs(&p.path, None, Some(v))
            } else {
                self.path_pairs(&p.path, Some(v), None)
            })
        }))
    }

    /// Whether `id` is a node of the active graph: the subject or object of
    /// one of its triples.
    fn is_graph_node(&self, id: u32) -> bool {
        !is_synth(id) && (self.store.has_subject(id) || self.store.has_object(id))
    }

    /// Evaluate a basic graph pattern from scratch (index-pushed, ordered).
    fn eval_bgp(&self, tps: &[TriplePattern], layout: &VarLayout) -> Vec<Binding> {
        self.eval_bgp_constrained(tps, layout, &HashMap::new())
    }

    /// [`eval_bgp`](Self::eval_bgp) with mandatory-substring `FILTER` constraints
    /// (variable index → substrings its value must contain) pushed down into
    /// candidate generation, so `FILTER(CONTAINS(?v, "…"))` prunes/seeds `?v`'s
    /// candidates by the text of the dictionary's terms before the join (module
    /// `substrings`). The exact filter still runs afterwards, so this only
    /// reduces work, never results.
    fn eval_bgp_constrained(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
    ) -> Vec<Binding> {
        self.run_bgp(self.prepare_bgp(tps, layout, str_constraints), layout)
    }

    /// Run a prepared BGP ([`prepare_bgp`](Self::prepare_bgp)): its
    /// solutions, in the order of its plan.
    fn run_bgp(&self, prepared: PreparedBgp, layout: &VarLayout) -> Vec<Binding> {
        self.run_bgp_with(prepared, layout, None)
    }

    /// [`run_bgp`](Self::run_bgp) checking the conjuncts `filter` pushes
    /// into the BGP as soon as their variables are bound (module
    /// `filter_push`): the solutions of the plain run they hold on, in the
    /// same order. What `filter` leaves for the end is the caller's.
    fn run_bgp_with(
        &self,
        prepared: PreparedBgp,
        layout: &VarLayout,
        filter: Option<&BgpFilter<'_>>,
    ) -> Vec<Binding> {
        let p = match prepared {
            PreparedBgp::Empty => return Vec::new(),
            PreparedBgp::Identity => {
                let identity = Binding::unbound(layout.len());
                // Only a conjunct without variables can be pushed here.
                if filter.is_some_and(|f| !self.all_pushed_hold(f, &identity, layout)) {
                    return Vec::new();
                }
                return vec![identity];
            }
            PreparedBgp::Plan(p) => p,
        };
        let (plans, plan) = (&p.plans, &p.exec);

        // A mixed variable in predicate position (see `VarLayout::pred_alias`)
        // joins across id spaces: run the left-deep order with translation.
        // (The streaming executor in `topk` does the same, depth first.)
        // Nothing is pushed into such a BGP (`filter_push` leaves a FILTER
        // over it whole); were a conjunct pushed, it is checked here.
        let mixed = mixed_slots(plans, layout);
        if !mixed.is_empty() {
            let mut rows = self.eval_mixed_pipeline(plans, &plan.order, &p.cands, layout, &mixed);
            if let Some(f) = filter.filter(|f| !f.is_inert()) {
                rows.retain(|b| self.all_pushed_hold(f, b, layout));
            }
            return rows;
        }

        let sched = filter
            .filter(|f| !f.is_inert())
            .map(|f| f.schedule(plans, plan, &p.known, layout));
        if let Some(tree) = &plan.tree {
            // Bushy execution: build each side independently, then hash-join.
            let (sols, _vars) = self.eval_join_tree(tree, &p, layout, sched.as_ref());
            return sols;
        }

        // Left-deep pipeline: extend partial bindings one pattern at a time.
        let mut solutions: Vec<Binding> = vec![Binding::unbound(layout.len())];
        for (k, &pi) in plan.order.iter().enumerate() {
            // Cooperative cancellation: bail between join patterns (short-circuit
            // to empty; the Result-returning caller turns this into Cancelled).
            if self.cancelled() {
                return Vec::new();
            }
            // The pushed conjuncts this step binds the last variable of are
            // checked on its rows.
            let checks = sched.as_ref().map(|s| (s, s.at_step(k)));
            match self.extend_rows(&solutions, &plans[pi], &p.cands, p.pairs.of(pi), checks) {
                Some(next) => solutions = next,
                None => return Vec::new(),
            }
            if solutions.is_empty() {
                break;
            }
        }
        solutions
    }

    /// Compile a BGP and choose its execution plan — everything
    /// [`eval_bgp_constrained`](Self::eval_bgp_constrained) does before it
    /// runs the joins, shared with the streaming executor (`topk`) so both
    /// enumerate the solutions in the same order.
    fn prepare_bgp(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
    ) -> PreparedBgp {
        self.prepare_bgp_for(tps, layout, str_constraints, false)
    }

    /// [`prepare_bgp`](Self::prepare_bgp); for a BGP whose solutions will be
    /// `restricted` (cut by candidate sets added afterwards, see
    /// `sip::Evaluator::prepare_bgp_restricted`), the VS-tree refinement is
    /// skipped when the plan cannot depend on the candidate sets — one
    /// pattern, a constant star, or a plan already in the plan cache. The
    /// refinement only drops values no solution has (the tree holds a
    /// superset of each entity's signature), so without it the same plan
    /// yields the same solutions in the same order.
    fn prepare_bgp_for(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        restricted: bool,
    ) -> PreparedBgp {
        self.prepare_bgp_est(
            tps,
            layout,
            str_constraints,
            &FilterEstimates::default(),
            restricted,
        )
    }

    /// [`prepare_bgp_for`](Self::prepare_bgp_for) for a BGP into which a
    /// FILTER is pushed (module `filter_push`): its plan is chosen with the
    /// filter `estimates` (see the optimizer's filter estimates) and cached
    /// under a key of the patterns and the estimates; the plan the patterns
    /// get without estimates is still chosen first and cached under their
    /// plain key, as before. With no estimates this is `prepare_bgp_for`.
    fn prepare_bgp_est(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        estimates: &FilterEstimates,
        restricted: bool,
    ) -> PreparedBgp {
        // Compile patterns; a missing constant ⇒ the conjunction is empty.
        let mut plans = Vec::with_capacity(tps.len());
        for tp in tps {
            match self.compile_pattern(tp, layout) {
                Some(plan) => plans.push(plan),
                None => return PreparedBgp::Empty,
            }
        }
        if plans.is_empty() {
            return PreparedBgp::Identity;
        }
        // A star of constant edges: its solutions are the variable's
        // candidates in ascending order whatever the join order (see
        // `constant_star`), so it needs no plan search — nor the counts the
        // search asks for. Any other plan is memoised (gStore `plan_cache`).
        let star = plans.len() <= 3 && constant_star(&plans) && !plain_plans();
        let plain_key = plans_key(&plans);
        self.plan_unplanned(plain_key);
        let key = if estimates.is_empty() {
            plain_key
        } else {
            estimated_plans_key(plain_key, estimates)
        };
        let cached = if star {
            None
        } else {
            self.plan_cache.borrow().get(&key).cloned()
        };
        let fixed_plan = star || plans.len() == 1 || cached.is_some();

        // Exact per-variable candidate sets from constant edges (gStore's
        // FilterPlan/CompleteCandidate), optionally refined by the VS-tree.
        // Counts the optimizer asks for again come from one memo.
        let counts = CountMemo::new(self.store);
        let mut candidates =
            candidates::generate_noting(&plans, &counts, &mut |edge, len| counts.note(edge, len));
        if !(restricted && fixed_plan) {
            self.refine_candidates_with_vstree(
                &mut candidates,
                tps,
                layout,
                estimates,
                &plans,
                &counts,
            );
        }
        // Mandatory-substring filters (CONTAINS/STRSTARTS/STRENDS/plain REGEX)
        // prune or seed candidate sets — a sound superset, so only the join
        // shrinks (the exact FILTER still verifies each row).
        self.refine_with_substring_filters(
            &mut candidates,
            str_constraints,
            tps,
            layout,
            estimates,
            &plans,
            fixed_plan,
        );

        // Cost-based plan: optimal left-deep order, plus a binary-join (bushy)
        // tree when one is strictly cheaper. Memoised so a structurally-identical
        // BGP reuses the enumeration (gStore `plan_cache`).
        let plan = if star {
            ExecPlan {
                order: (0..plans.len()).collect(),
                tree: None,
            }
        } else if let Some(plan) = cached {
            plan
        } else {
            // The search of a large BGP is bounded and polls the cancel
            // check (review query#13); a plan it cut short is not cached —
            // the caller reports the cancel.
            let stop = || self.cancelled();
            if estimates.is_empty() {
                let plan =
                    optimizer::optimize_until(&plans, &counts, &candidates, layout.len(), &stop);
                if !self.cancelled() {
                    self.plan_cache.borrow_mut().insert(key, plan.clone());
                }
                plan
            } else {
                // The plan chosen without the estimates (cached under the
                // plain key), and a second search with them kept within the
                // scan bound (`FilterPushdown::Unbounded` drops it); one
                // cost model serves both.
                let cached_plain = self.plan_cache.borrow().get(&plain_key).cloned();
                let searched = cached_plain.is_none();
                let limit = filter_push::estimate_scan_limit().unwrap_or(f64::INFINITY);
                let (plain, plan) = optimizer::optimize_estimated_until(
                    &plans,
                    &counts,
                    &candidates,
                    layout.len(),
                    estimates,
                    limit,
                    cached_plain,
                    &stop,
                );
                if !self.cancelled() {
                    let mut cache = self.plan_cache.borrow_mut();
                    if searched {
                        cache.insert(plain_key, plain);
                    }
                    cache.insert(key, plan.clone());
                }
                plan
            }
        };
        PreparedBgp::Plan(topk::BgpPlan {
            plans,
            cands: candidates,
            exec: plan,
            known: Vec::new(),
            pairs: Default::default(),
            members: Default::default(),
        })
    }

    /// Note that `tps`, compiled to `plans`, were counted without preparing
    /// them ([`unplanned`](Self::unplanned)).
    fn note_unplanned(&self, tps: &[TriplePattern], plans: &[PatPlan], layout: &VarLayout) {
        if plans.len() < 2 {
            // One pattern has one plan.
            return;
        }
        let key = plans_key(plans);
        if !self.plan_cache.borrow().contains_key(&key) {
            self.unplanned
                .borrow_mut()
                .entry(key)
                .or_insert_with(|| (tps.to_vec(), topk::clone_layout(layout)));
        }
    }

    /// Prepare the BGP noted under the plan-cache key `key`, if there is one:
    /// the first BGP of a key decides the plan of all of them, although
    /// their candidate sets, which steer the choice, can differ.
    fn plan_unplanned(&self, key: u64) {
        let noted = self.unplanned.borrow_mut().remove(&key);
        if let Some((tps, layout)) = noted {
            self.prepare_bgp(&tps, &layout, &HashMap::new());
        }
    }

    /// The left-deep pipeline of a BGP in which a *mixed* variable `x` (bound
    /// in predicate position and some other way, e.g. `?x ?p ?o . ?s ?x ?y`)
    /// occurs in predicate position; `mixed` lists its `(x, hidden)` slot
    /// pairs ([`VarLayout::pred_alias`]). Predicate positions bind the hidden
    /// slot with predicate-dictionary ids, every other position binds `x`
    /// with entity/literal ids, and the two must name the same RDF term:
    ///
    /// * before a pattern binds the hidden slot, a bound `x` is translated
    ///   into it (no predicate with that IRI ⇒ the row cannot match);
    /// * after each pattern, a bound hidden slot is translated back into `x`
    ///   (bound if unbound, else it must agree).
    ///
    /// The hidden slots are cleared at the end, so the solutions carry `x`
    /// only, in the entity space its layout entry says. Joins thus stay
    /// index-driven instead of a cross product filtered afterwards.
    fn eval_mixed_pipeline(
        &self,
        plans: &[PatPlan],
        order: &[usize],
        cands: &Candidates,
        layout: &VarLayout,
        mixed: &[(usize, usize)],
    ) -> Vec<Binding> {
        let mut caches = MixedCaches::default();
        let mut solutions: Vec<Binding> = vec![Binding::unbound(layout.len())];
        let mut fresh = Vec::new();
        for &pi in order {
            if self.cancelled() {
                return Vec::new();
            }
            let plan = &plans[pi];
            let members = Members::default();
            let mut next = Vec::new();
            for binding in &solutions {
                let mut b = binding.clone();
                if !self.mixed_enter(&mut b, plan, mixed, &mut caches) {
                    continue;
                }
                self.extend(&b, plan, cands, &members, &mut fresh);
                for mut nb in fresh.drain(..) {
                    if self.mixed_leave(&mut nb, mixed, &mut caches) {
                        next.push(nb);
                    }
                }
            }
            solutions = next;
            if solutions.is_empty() {
                break;
            }
        }
        for b in &mut solutions {
            mixed_clear(b, mixed);
        }
        solutions
    }

    /// Before `plan` extends `b` in a mixed pipeline
    /// ([`eval_mixed_pipeline`](Self::eval_mixed_pipeline)): translate each
    /// bound mixed variable whose hidden slot `plan` binds into that slot.
    /// `false` when its IRI names no predicate (the row cannot match).
    fn mixed_enter(
        &self,
        b: &mut Binding,
        plan: &PatPlan,
        mixed: &[(usize, usize)],
        caches: &mut MixedCaches,
    ) -> bool {
        for &(x, h) in mixed {
            let (Some(id), None, Slot::Var(p)) = (b[x], b[h], plan.p) else {
                continue;
            };
            if p != h {
                continue;
            }
            let pid = *caches
                .to_pred
                .entry(id)
                .or_insert_with(|| self.iri_predicate_id(id));
            match pid {
                Some(pid) => b[h] = Some(pid),
                None => return false,
            }
        }
        true
    }

    /// After a pattern extended a row of a mixed pipeline: translate each
    /// bound hidden slot back into its mixed variable (bound if unbound,
    /// else it must agree). `false` when they disagree (drop the row).
    fn mixed_leave(
        &self,
        nb: &mut Binding,
        mixed: &[(usize, usize)],
        caches: &mut MixedCaches,
    ) -> bool {
        for &(x, h) in mixed {
            let Some(pid) = nb[h] else { continue };
            let node = *caches
                .to_node
                .entry(pid)
                .or_insert_with(|| self.id_to_term(pid, true).map(|t| self.term_to_id(&t)));
            match (node, nb[x]) {
                (Some(n), None) => nb[x] = Some(n),
                (Some(n), Some(cur)) if n == cur => {}
                _ => return false,
            }
        }
        true
    }

    /// The predicate-dictionary id of the IRI an entity-space `id` names, if
    /// that IRI is a predicate (for [`eval_mixed_pipeline`](Self::eval_mixed_pipeline)).
    fn iri_predicate_id(&self, id: u32) -> Option<u32> {
        match self.id_to_term(id, false)? {
            t @ Term::Iri(_) => self.dict.predicate_id(&t.dict_key()),
            _ => None,
        }
    }

    /// Execute a binary-join tree: each `Leaf` scans its pattern from scratch and
    /// each `Join` hash-joins the two sub-results on their shared variables.
    /// Returns the bindings and the set of variable indices they bind. The
    /// FILTER conjuncts `sched` places at a node (module `filter_push`) are
    /// checked on its rows before they are joined further.
    fn eval_join_tree(
        &self,
        tree: &JoinTree,
        p: &topk::BgpPlan,
        layout: &VarLayout,
        sched: Option<&Schedule<'_>>,
    ) -> (Vec<Binding>, Vec<usize>) {
        match tree {
            JoinTree::Leaf(i) => {
                let plan = &p.plans[*i];
                let empty = Binding::unbound(layout.len());
                let mut out = Vec::new();
                self.extend_within(&empty, plan, &p.end_sets(*i), &mut out);
                if let Some(sched) = sched {
                    self.retain_at_node(&mut out, sched, filter_push::tree_mask(tree));
                }
                (out, optimizer::plan_vars(plan))
            }
            JoinTree::Join(l, r) => {
                let (lb, lv) = self.eval_join_tree(l, p, layout, sched);
                if lb.is_empty() {
                    return (Vec::new(), lv);
                }
                let (rb, rv) = self.eval_join_tree(r, p, layout, sched);
                let mut joined = join_sets(&lb, &lv, &rb, &rv);
                self.note_bindings(joined.len());
                if let Some(sched) = sched {
                    self.retain_at_node(&mut joined, sched, filter_push::tree_mask(tree));
                }
                let mut vars = lv;
                for v in rv {
                    if !vars.contains(&v) {
                        vars.push(v);
                    }
                }
                (joined, vars)
            }
        }
    }

    /// The dictionary substring index, looked up once per query on first use
    /// (see the [`string_index`](Self#structfield.string_index) field): the
    /// caller's ([`with_string_index`](Self::with_string_index) /
    /// [`with_string_index_provider`](Self::with_string_index_provider)), else
    /// built here by [`dictionary_string_index`]. `None` when it would not
    /// help (see there).
    fn string_index(&self) -> Option<Arc<StringIndex>> {
        if !self.string_index_tried.get() {
            self.string_index_tried.set(true);
            let idx = match self.string_index_provider {
                Some(provider) => provider(),
                // A cancelled build gives none: the query's own next check
                // stops it (review conc#5).
                None => dictionary_string_index_cancellable(self.dict, self.cancel.as_deref())
                    .ok()
                    .flatten(),
            };
            *self.string_index.borrow_mut() = idx;
        }
        self.string_index.borrow().clone()
    }

    /// Extract mandatory-substring constraints (variable index → substrings) from
    /// `FILTER` expressions, for candidate pruning (module `substrings`).
    /// Only conjuncts whose truth *requires* the variable's string value to hold a
    /// fixed ≥3-byte substring are collected — `CONTAINS`/`STRSTARTS`/`STRENDS` of
    /// `?v` or `STR(?v)` against a literal, and metacharacter-free `REGEX(?v,
    /// "lit")` — so the index candidates stay a sound superset.
    fn filter_string_constraints(
        &self,
        filters: &[Expr],
        layout: &VarLayout,
    ) -> SubstringConstraints {
        let mut out = SubstringConstraints::new();
        for f in filters {
            collect_substr_constraints(f, layout, &mut out);
        }
        out
    }

    /// Intersect the VS-tree's signature candidates into the exact candidate
    /// sets (both are sound supersets, so the intersection stays sound and only
    /// tightens), or seed a variable without a set with them. Applies to
    /// subject variables (always entities). How the tree is consulted follows
    /// the [`VsPolicy`]: `Auto` computes the very sets `Tree` computes, more
    /// cheaply where that is provably exact, and declines the seeds that
    /// cannot pay off (see [`vs_policy`]); `Off` leaves the sets alone.
    /// `estimates` are the filter estimates the BGP's plan is chosen with
    /// (an equality estimate reads a variable's set wherever it occurs);
    /// `plans` are its compiled patterns, `counts` the memo of the counts
    /// its plan search asks for (an out-of-core seed above the limit is
    /// priced with them).
    fn refine_candidates_with_vstree(
        &self,
        candidates: &mut Candidates,
        tps: &[TriplePattern],
        layout: &VarLayout,
        estimates: &FilterEstimates,
        plans: &[PatPlan],
        counts: &CountMemo<'_, S>,
    ) {
        let Some(vstree) = self.vstree else {
            return;
        };
        let policy = self.vs_policy.unwrap_or_else(vs_policy::current_vs_policy);
        // Ascending, so the decisions (and their counts) come in a fixed order;
        // each variable's refinement only reads and writes its own set.
        let mut subj_vars: BTreeSet<usize> = BTreeSet::new();
        for tp in tps {
            if let PatternTerm::Var(v) = &tp.subject {
                subj_vars.insert(layout.index[v]);
            }
        }
        // Where the variables occur, for `Auto`'s seed decisions only: built
        // on the first one (review vs-seed round 1).
        let mut occurrences: Option<SeedOccurrences> = None;
        for &vidx in &subj_vars {
            // The query signature, and `cut`: the bits of the edges with a
            // known neighbour. `candidates::generate` cut the variable's set
            // from exactly those edges (its pass 1 intersects the store's list
            // of every one of them), so every candidate has those edges — and,
            // the tree holding a superset of each entity's current signature,
            // its entry has their bits. A variable without such an edge has no
            // set after pass 1 (pass 2 only narrows existing sets).
            let mut sig = Signature::new();
            let mut cut = Signature::new();
            for tp in tps {
                if matches!(&tp.subject, PatternTerm::Var(v) if layout.index[v] == vidx) {
                    let (p, n) = (
                        self.pred_id_of(&tp.predicate),
                        self.neighbor_id_of(&tp.object),
                    );
                    sig.encode_query_edge(p, n, EdgeDir::Out);
                    if n.is_some() {
                        cut.encode_query_edge(p, n, EdgeDir::Out);
                    }
                }
                if matches!(&tp.object, PatternTerm::Var(v) if layout.index[v] == vidx) {
                    let (p, n) = (
                        self.pred_id_of(&tp.predicate),
                        self.neighbor_id_of(&tp.subject),
                    );
                    sig.encode_query_edge(p, n, EdgeDir::In);
                    if n.is_some() {
                        cut.encode_query_edge(p, n, EdgeDir::In);
                    }
                }
            }
            if sig.is_empty() {
                continue;
            }
            if policy == VsPolicy::Off {
                vs_policy::count(|s| s.off += 1);
                continue;
            }
            if policy == VsPolicy::Auto {
                // The bits a candidate's entry may lack: predicate bits of the
                // edges whose neighbour is a variable (`cut` holds every
                // neighbour and combined bit of the query).
                let residual = sig.and_not(&cut);
                debug_assert!(residual.only_predicate_bits());
                match candidates.get_mut(&vidx) {
                    Some(existing) if residual.is_empty() => {
                        // Every entity candidate's entry contains the query; a
                        // non-entity (a literal object) has no entry. An empty
                        // tree filters nothing (as a walk of it).
                        if !vstree.is_empty() {
                            Arc::make_mut(existing).retain(|&x| is_entity_id(x));
                        }
                        vs_policy::count(|s| s.skipped += 1);
                        continue;
                    }
                    Some(existing) if !vstree.can_probe() => {
                        // An out-of-core tree cannot probe, and its walk reads
                        // every page whose union holds the query: test the
                        // predicate bits against the store instead.
                        if !vstree.is_empty() {
                            let existing = Arc::make_mut(existing);
                            existing.retain(|&x| is_entity_id(x));
                            self.retain_with_predicate_bits(existing, &residual);
                        }
                        vs_policy::count(|s| s.store_checked += 1);
                        continue;
                    }
                    None => {
                        // No set, so a seed: `sig` holds predicate bits only
                        // (no edge has a known neighbour, see above). Declined
                        // where it cannot pay off (see `vs_policy`): the plan
                        // cannot read the set (every value of the variable's
                        // one pattern has the bits, so the set filters
                        // nothing) ...
                        debug_assert!(cut.is_empty());
                        let occurrences = occurrences
                            .get_or_insert_with(|| SeedOccurrences::new(tps, layout, estimates));
                        if !occurrences.plan_reads(vidx) {
                            vs_policy::count(|s| s.declined_single += 1);
                            continue;
                        }
                        // ... or the store's bound on its size is too large
                        // — unless the tree is out of core, where the seed is
                        // a listing the store's exact counts price, and that
                        // price is no more than the cheapest start of the
                        // BGP without it (inside an existence check too: a
                        // walk that stops at its first solution may still
                        // scan a whole population before it finds one, or
                        // finds none).
                        let bound = self.seed_bound(&sig);
                        if bound > vs_policy::seed_limit()
                            && (vstree.can_probe()
                                || self.listing_price(&sig, bound) > cheapest_start(plans, counts))
                        {
                            vs_policy::count(|s| s.declined_large += 1);
                            continue;
                        }
                        if !vstree.can_probe() {
                            // An out-of-core tree: the entities with those
                            // bits come from the posting lists, or from the
                            // store that kept them when a query listed them
                            // before.
                            if !vstree.is_empty() {
                                let list = &mut || self.entities_with_predicate_bits(&sig);
                                let set = self.store.listed_entities(&sig, list);
                                candidates.insert(vidx, set);
                            }
                            vs_policy::count(|s| s.listed += 1);
                            continue;
                        }
                        // An in-memory tree is walked below (*seeded*).
                    }
                    _ => {}
                }
            }
            // Probe refinement: when the variable already has a small exact
            // candidate set and the tree is in memory, test each candidate's
            // stored signature (O(1) each through the tree's locator) instead
            // of walking the tree. The result is exactly walk ∩ existing: a
            // walk reports precisely the entries whose signature contains the
            // query (every ancestor contains its descendants' signatures).
            let probe_limit = PROBE_MIN_CANDIDATES.max(vstree.entity_count() / 32);
            if let Some(existing) = candidates.get_mut(&vidx) {
                if vstree.can_probe() && existing.len() <= probe_limit {
                    if !vstree.is_empty() {
                        Arc::make_mut(existing).retain(|&x| vstree.probe(x, &sig));
                    }
                    vs_policy::count(|s| s.probed += 1);
                    continue;
                }
            }
            let seeded = !candidates.contains_key(&vidx);
            vs_policy::count(|s| {
                if seeded {
                    s.seeded += 1;
                } else {
                    s.walked += 1;
                }
            });
            if let Some(mut vs) = vstree.candidates(&sig) {
                vs.sort_unstable();
                vs.dedup();
                match candidates.get_mut(&vidx) {
                    Some(existing) => narrow(existing, &vs),
                    None => {
                        candidates.insert(vidx, Arc::new(vs));
                    }
                }
            }
        }
    }

    /// The bit classes of the predicate bits in `bits` (see
    /// [`BitClass`]), with the store's predicates behind each; `None` when
    /// some bit has no predicate with a triple, so no entity has it.
    ///
    /// A per-predicate count is a statistic: the disk layout keeps it in a
    /// `u32` that saturates at `u32::MAX` (review gap-accel-soundness#4,
    /// bulkcli#14; it used to wrap, and a count wrapped to 0 dropped the
    /// predicate here, so `Auto` answered no rows). Only a count of 0 decides
    /// absence; a saturated count is an unknown, at least that large one,
    /// and orders its class last.
    fn predicate_bit_classes(&self, bits: &Signature) -> Option<Vec<BitClass>> {
        let limit = self.dict.id_limit(Space::Predicate);
        let mut classes = Vec::new();
        for dir in [EdgeDir::Out, EdgeDir::In] {
            for bit in bits.predicate_bits(dir).set_bits() {
                let mut preds = Vec::new();
                let mut card = 0u64;
                for p in Signature::predicates_with_bit(bit, dir, limit) {
                    let c = self.store.pred_card(p);
                    if c > 0 {
                        preds.push(p);
                        let c = if c >= u32::MAX as usize {
                            u64::MAX
                        } else {
                            c as u64
                        };
                        card = card.saturating_add(c);
                    }
                }
                if preds.is_empty() {
                    return None;
                }
                classes.push(BitClass { dir, preds, card });
            }
        }
        // Cheapest lists first (ties in the fixed bit order above).
        classes.sort_by_key(|c| c.card);
        Some(classes)
    }

    /// The store's bound on the entities a seed for the query signature
    /// `bits` (predicate bits only) holds, from its exact statistics: the
    /// least, over the bits, of the distinct subjects (an out-edge bit) or
    /// objects (an in-edge bit) of the predicates behind the bit, summed. An
    /// entity has a bit iff it is such a subject (object), so a seed from a
    /// tree consistent with the store — or from the store's posting lists —
    /// holds at most that many (a walk of a tree with stale bits after
    /// deletes may hold more; declining it is sound all the same). A
    /// saturated statistic (the disk layout's `u32`, see
    /// [`predicate_bit_classes`](Self::predicate_bit_classes)) makes the
    /// bit's sum unbounded. Deterministic: statistics only, no list read.
    fn seed_bound(&self, bits: &Signature) -> u64 {
        let limit = self.dict.id_limit(Space::Predicate);
        let mut bound = u64::MAX;
        for dir in [EdgeDir::Out, EdgeDir::In] {
            for bit in bits.predicate_bits(dir).set_bits() {
                let mut sum = 0u64;
                for p in Signature::predicates_with_bit(bit, dir, limit) {
                    let d = match dir {
                        EdgeDir::Out => self.store.pred_distinct_subj(p),
                        EdgeDir::In => self.store.pred_distinct_obj(p),
                    };
                    let d = if d >= u32::MAX as usize {
                        u64::MAX
                    } else {
                        d as u64
                    };
                    sum = sum.saturating_add(d);
                }
                bound = bound.min(sum);
            }
        }
        bound
    }

    /// The members of one bit class: the entities with an edge in the
    /// class's direction whose predicate is one of the class's (sorted,
    /// distinct).
    fn bit_class_members(&self, class: &BitClass) -> LentIds {
        let side = match class.dir {
            EdgeDir::Out => GroupSide::Subject,
            EdgeDir::In => GroupSide::Object,
        };
        // The entities of one predicate's list. The list is ascending and
        // duplicate-free (TripleSource's ordering contract) and the entities
        // are exactly the ids below LITERAL_FIRST_ID, so they are a prefix:
        // cut the list there instead of testing every id (a subject list has
        // nothing to drop).
        let entities = |p: PredId| {
            let mut list = self.store.ids_by_p(p, side);
            debug_assert!(list.windows(2).all(|w| w[0] < w[1]));
            list.truncate(list.partition_point(|&x| is_entity_id(x)));
            list
        };
        match class.preds.as_slice() {
            // The store's list itself, without a copy.
            [p] => entities(*p),
            // Only the entities of each list are merged and sorted.
            preds => {
                let mut members: Vec<u32> = Vec::new();
                for &p in preds {
                    members.extend_from_slice(&entities(p));
                }
                members.sort_unstable();
                members.dedup();
                members.into()
            }
        }
    }

    /// The entities whose signature, as the store's edges give it, has every
    /// bit of `bits` — predicate bits only. On a VS-tree consistent with the
    /// store that is exactly what a walk of the tree reports for `bits` (a
    /// predicate bit is set in an entry iff its entity has an edge in that
    /// direction whose predicate encodes to the bit; the tree holds an entry
    /// for every entity with an edge). Sorted, distinct.
    fn entities_with_predicate_bits(&self, bits: &Signature) -> Vec<u32> {
        let Some(classes) = self.predicate_bit_classes(bits) else {
            return Vec::new();
        };
        let Some((first, rest)) = classes.split_first() else {
            return Vec::new();
        };
        self.retain_with_classes(self.bit_class_members(first), rest)
    }

    /// What [`entities_with_predicate_bits`](Self::entities_with_predicate_bits)
    /// costs for `bits`, in posting-list entries, from the exact counts it
    /// runs on, for a seed the store bounds by `bound`: the cheapest class's
    /// lists, then per further class the cheaper of its lists and the
    /// lookups of the members left ([`retain_with_classes`](Self::retain_with_classes)),
    /// with at most `min(first class's entries, bound)` members. An upper
    /// bound: members only drop, and the out-direction lookups are shared.
    fn listing_price(&self, bits: &Signature, bound: u64) -> u64 {
        let Some(classes) = self.predicate_bit_classes(bits) else {
            return 0;
        };
        let Some((first, rest)) = classes.split_first() else {
            return 0;
        };
        let members = first.card.min(bound);
        let out_degree = self.out_degree();
        rest.iter().fold(first.card, |price, class| {
            price.saturating_add(class.card.min(class_lookups(class, members, out_degree)))
        })
    }

    /// The store's average out-degree: the entries one `po_by_s` reads.
    fn out_degree(&self) -> u64 {
        let subjects = (self.store.distinct_subjects() as u64).max(1);
        self.store.triple_count() / subjects
    }

    /// Keep the entity candidates whose signature holds every bit of
    /// `residual` — predicate bits only (see
    /// [`Signature::predicate_bits`]): an entity's signature holds the bit of
    /// predicate `p` in direction `d` iff the entity has an edge in direction
    /// `d` whose predicate encodes to the same bit. The store answers that
    /// exactly, so on a VS-tree consistent with the store this keeps exactly
    /// the candidates a walk keeps (after deletes the tree's entries can hold
    /// stale bits; this then keeps a subset of the walk's, still a superset
    /// of the true matches). `existing` holds entities only.
    fn retain_with_predicate_bits(&self, existing: &mut Vec<u32>, residual: &Signature) {
        if existing.is_empty() {
            return;
        }
        match self.predicate_bit_classes(residual) {
            Some(classes) => {
                let set = std::mem::take(existing).into();
                *existing = self.retain_with_classes(set, &classes);
            }
            None => existing.clear(),
        }
    }

    /// The members of `set` (sorted entity ids) that belong to every class of
    /// `classes`. Per class it either looks each member's edges up
    /// or merges the class's posting lists, whichever the store's exact
    /// counts make cheaper; both give the same set, so the choice only
    /// changes the work. The out-direction classes left for lookups are
    /// tested together, one `po_by_s` per member.
    fn retain_with_classes(&self, mut set: LentIds, classes: &[BitClass]) -> Vec<u32> {
        // Out-direction bits still to be tested by looking members up.
        let mut out_bits = Signature::new();
        let out_degree = self.out_degree();
        for class in classes {
            if set.is_empty() {
                return Vec::new();
            }
            let lookups = class_lookups(class, set.len() as u64, out_degree);
            if prefer_lists(class.card, lookups) {
                set = in_both(set, self.bit_class_members(class));
                continue;
            }
            match class.dir {
                EdgeDir::Out => {
                    let mut bit = Signature::new();
                    bit.encode_query_edge(Some(class.preds[0]), None, EdgeDir::Out);
                    out_bits.union_with(&bit);
                }
                EdgeDir::In => {
                    let mut own = set.into_vec();
                    own.retain(|&x| {
                        class
                            .preds
                            .iter()
                            .any(|&p| self.store.count_s_by_po(p, x) > 0)
                    });
                    set = own.into();
                }
            }
        }
        let mut set = set.into_vec();
        if !out_bits.is_empty() && !set.is_empty() {
            set.retain(|&x| {
                let mut have = Signature::new();
                for (p, _) in self.store.po_by_s(x) {
                    have.encode_query_edge(Some(p), None, EdgeDir::Out);
                }
                have.contains(&out_bits)
            });
        }
        set
    }

    /// The predicate id of a constant-IRI predicate position, if resolvable.
    fn pred_id_of(&self, pt: &PatternTerm) -> Option<PredId> {
        match pt {
            PatternTerm::Term(Term::Iri(iri)) => {
                self.dict.predicate_id(&Term::iri(iri.clone()).dict_key())
            }
            _ => None,
        }
    }

    /// The id of a constant neighbour (subject/object) position, if resolvable.
    fn neighbor_id_of(&self, pt: &PatternTerm) -> Option<u32> {
        match pt {
            PatternTerm::Term(t) => self.dict.term_id(t),
            PatternTerm::Var(_) => None,
        }
    }

    /// Resolve a pattern's constants to ids. Returns `None` if a constant is
    /// absent from the dictionary (no triple can match).
    fn compile_pattern(&self, tp: &TriplePattern, layout: &VarLayout) -> Option<PatPlan> {
        let s = self.compile_node_slot(&tp.subject, layout)?;
        let p = self.compile_pred_slot(&tp.predicate, layout)?;
        let o = self.compile_node_slot(&tp.object, layout)?;
        Some(PatPlan { s, p, o })
    }

    fn compile_node_slot(&self, pt: &PatternTerm, layout: &VarLayout) -> Option<Slot> {
        match pt {
            PatternTerm::Var(v) => Some(Slot::Var(layout.index[v])),
            PatternTerm::Term(t) => self.dict.term_id(t).map(Slot::Const),
        }
    }

    fn compile_pred_slot(&self, pt: &PatternTerm, layout: &VarLayout) -> Option<Slot> {
        match pt {
            // A mixed variable binds its hidden predicate-space slot here.
            PatternTerm::Var(v) => {
                let i = layout.index[v];
                Some(Slot::Var(layout.pred_alias.get(&i).copied().unwrap_or(i)))
            }
            PatternTerm::Term(Term::Iri(iri)) => self
                .dict
                .predicate_id(&Term::iri(iri.clone()).dict_key())
                .map(Slot::Const),
            // A non-IRI predicate constant can never match.
            PatternTerm::Term(_) => None,
        }
    }

    /// Extend a partial binding by one pattern, appending results to `out`.
    /// `cands` (possibly empty) restricts entity variables to VS-tree
    /// candidates; `members` is kept for all rows extended by the pattern.
    fn extend(
        &self,
        binding: &Binding,
        plan: &PatPlan,
        cands: &Candidates,
        members: &Members,
        out: &mut Vec<Binding>,
    ) {
        // The subject's / object's candidate sets, looked up once per call.
        let sets = EndSets::of(plan, cands, || members);
        self.extend_within(binding, plan, &sets, out);
    }

    /// [`extend`](Self::extend) with the candidate `sets` of the pattern's ends.
    pub(super) fn extend_within(
        &self,
        binding: &Binding,
        plan: &PatPlan,
        sets: &EndSets<'_>,
        out: &mut Vec<Binding>,
    ) {
        let before = out.len();
        // The scan polls the cancel flag (review robust#5): the caller turns
        // the cut-short output into Cancelled. It hands out candidates only,
        // and is read to its end here.
        let _ = self.scan_candidates(binding, plan, sets, None, &mut |s, p, o| {
            let mut nb = binding.clone();
            if unify(&mut nb, &plan.s, s)
                && unify(&mut nb, &plan.p, p)
                && unify(&mut nb, &plan.o, o)
            {
                out.push(nb);
            }
            ControlFlow::Continue(())
        });
        self.note_bindings(out.len() - before);
    }

    /// The triples of [`candidate_triples`](Self::candidate_triples) whose
    /// subject and object are in their `sets` (`None` = unconstrained), in the
    /// same order, handed to `f` one at a time until it breaks (`Break` then).
    /// How they are found depends on the sets (ascending, as the store's lists
    /// are); what is handed out does not:
    ///
    /// * The variable of a pattern whose other two positions are constants
    ///   (`?v p o`, `s p ?v`) had its set cut by that very list
    ///   (`candidates::generate_noting`; whatever refines a set afterwards
    ///   only removes members), so the set's members are the matches: no
    ///   list is read and no triple looked up. Only such a set may be passed
    ///   with such a pattern.
    /// * A predicate scan (`? p ?`) is answered by looking each candidate up
    ///   when they are few against the predicate's triples, and so is an
    ///   all-variable scan (`? ? ?`) against the whole store. For subjects of
    ///   a predicate "few" depends on `wanted`: a caller that reads the scan
    ///   to its end (`None`) looks up at most one subject per
    ///   [`scan_per_lookup`](TripleSource::scan_per_lookup) triples (beyond
    ///   that, merging the predicate's list with the set costs less), one that
    ///   may stop after fewer solutions than the predicate has triples up to
    ///   one per [`CANDIDATE_LOOKUP_FACTOR`]: a store may have to read a whole
    ///   predicate before its first triple. Where few subjects and few objects
    ///   are candidates, a caller of the first kind gets the objects' lists if
    ///   these are short ([`lists_are_short`](Self::lists_are_short)): the
    ///   subjects may well have been made of them (`query::value_sets`).
    /// * A caller that reads a predicate scan to its end gets it from the
    ///   predicate's pair list where the store has that at hand
    ///   ([`TripleSource::with_pairs_at_hand`]): the runs of the candidate
    ///   subjects, each found by galloping on from the one before, or else all
    ///   of it ([`scan_pairs`](Self::scan_pairs)). That is so in place of a
    ///   scan of the predicate through the store, and in place of the look-ups
    ///   of few subjects ([`in_reach`](Self::in_reach)), or the lists of few
    ///   objects ([`PAIRS_PER_LIST`]), where these take longer.
    /// * Where the triples of the pattern that a pushed FILTER can keep are known
    ///   ([`EndSets::among`]), they are taken from there for a pattern whose
    ///   subject is known, or neither end; what the FILTER would drop is not
    ///   handed out then.
    /// * A list ascending in a variable with a set is merged with the set,
    ///   and left at the set's last member.
    /// * Any other triple is tested against the sets.
    ///
    /// The store is read through its lazy scans
    /// ([`TripleSource::for_each_triple`] and the other `for_each_*`), so a
    /// caller that stops early (the streaming executor of `ASK`, `EXISTS`,
    /// `LIMIT`) reads only as far as it went — and `wanted` tells the store
    /// that it may, for a predicate it would read whole before the first
    /// triple ([`TripleSource::for_each_so_by_p_early`]); and the cancel flag
    /// is polled at every [`SCAN_POLL`]-th triple or candidate looked at,
    /// handed out or not, so even one unbounded scan stops soon after a
    /// cancel (`Break`; the caller reports it).
    pub(super) fn scan_candidates(
        &self,
        binding: &Binding,
        plan: &PatPlan,
        sets: &EndSets<'_>,
        wanted: Option<usize>,
        f: &mut dyn FnMut(u32, PredId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let looked_at = std::cell::Cell::new(0usize);
        let step = || {
            looked_at.set(looked_at.get() + 1);
            if looked_at.get().is_multiple_of(SCAN_POLL)
                && (self.cancelled() || self.overspent(SCAN_POLL as u64))
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        };
        let flow = self.scan_candidates_with(binding, plan, sets, wanted, &step, f);
        self.note_scanned(looked_at.get());
        flow
    }

    /// Whether reading the subjects of `objects` under `p` costs less than
    /// looking `subjects` subjects up: few lists, of few entries together. The
    /// store counts no further than that; one that does not count within a
    /// bound (over shards) says no. `Break`: `step` did.
    fn lists_are_short(
        &self,
        p: PredId,
        objects: &[u32],
        subjects: usize,
        step: &dyn Fn() -> ControlFlow<()>,
    ) -> ControlFlow<(), bool> {
        /// Entries read and sorted, or a fraction of a count and a list, in
        /// the time of a lookup.
        const PER_LOOKUP: usize = 4;
        if objects.len().saturating_mul(PER_LOOKUP) > subjects {
            return ControlFlow::Continue(false);
        }
        let mut left = subjects.saturating_mul(PER_LOOKUP) as u64;
        for &o in objects {
            step()?;
            match self.store.count_s_by_po_within(p, o, left) {
                Some(n) if n <= left => left -= n,
                _ => return ControlFlow::Continue(false),
            }
        }
        ControlFlow::Continue(true)
    }

    /// The triples `(s, p, o)` of `pairs`, the list of `p`, whose subject and
    /// object are in their `sets`, handed to `f` until it breaks.
    ///
    /// (On its own, so the compiler makes one loop of it, and still inlines
    /// the closures of [`scan_candidates_with`](Self::scan_candidates_with).)
    #[inline(never)]
    fn scan_pairs(
        &self,
        p: PredId,
        pairs: &[(u32, u32)],
        sets: &EndSets<'_>,
        f: &mut dyn FnMut(u32, PredId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut scan = SliceScan::new(self, sets.objects);
        let flow = match sets.subjects {
            Some(subjects) => scan.runs(pairs, subjects, &mut |s, o| f(s, p, o)),
            None => scan.pass(pairs, &mut |s, o| f(s, p, o)),
        };
        scan.note_tests();
        self.note_scanned(scan.looked_at);
        flow
    }

    /// [`scan_candidates`](Self::scan_candidates), calling `step` before each
    /// triple and each candidate it looks at.
    fn scan_candidates_with(
        &self,
        binding: &Binding,
        plan: &PatPlan,
        sets: &EndSets<'_>,
        wanted: Option<usize>,
        step: &dyn Fn() -> ControlFlow<()>,
        f: &mut dyn FnMut(u32, PredId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        const DONE: ControlFlow<()> = ControlFlow::Continue(());
        let (s_cands, o_cands) = (sets.subjects, sets.objects.map(|(set, _)| set));
        if let (Some(pairs), &Slot::Const(p), false) = (sets.pairs, &plan.p, plain_plans()) {
            match (slot_known(&plan.s, binding), slot_known(&plan.o, binding)) {
                (None, None) => {
                    self.bump(|s| s.step_pairs += 1);
                    return self.scan_pairs(p, pairs, sets, f);
                }
                (Some(s), known) => {
                    let first = (s, known.unwrap_or(0));
                    let start = pairs.partition_point(|&pair| pair < first);
                    let run = pairs[start..]
                        .iter()
                        .take_while(|pair| pair.0 == s && known.is_none_or(|o| pair.1 == o));
                    let list =
                        |visit: &mut IdVisitor<'_>| run.copied().try_for_each(|(_, o)| visit(o));
                    return merge_list((s, s_cands), o_cands, list, step, &mut |o| f(s, p, o));
                }
                (None, Some(_)) => {}
            }
        }
        if (s_cands.is_none() && o_cands.is_none()) || plain_plans() {
            return self.scan_triples(binding, plan, wanted, &mut |s, p, o| {
                step()?;
                if in_candidates(s_cands, s) && in_candidates(o_cands, o) {
                    f(s, p, o)?;
                }
                DONE
            });
        }
        // The set's members are the matches of a constant edge.
        let edge = |s: u32, p: PredId, o: u32| {
            debug_assert!(
                read_scope::true_on_read_error(|| self.store.exists(s, p, o)),
                "a candidate that a constant edge of its variable does not allow"
            );
            (s, p, o)
        };
        match (&plan.s, &plan.p, &plan.o) {
            (Slot::Var(v), &Slot::Const(p), &Slot::Const(o)) => {
                if let Some(set) = s_cands {
                    let Some(s) = binding[*v] else {
                        for &s in set {
                            step()?;
                            let (s, p, o) = edge(s, p, o);
                            f(s, p, o)?;
                        }
                        return DONE;
                    };
                    if !in_candidates(s_cands, s) {
                        return DONE;
                    }
                    let (s, p, o) = edge(s, p, o);
                    return f(s, p, o);
                }
            }
            (&Slot::Const(s), &Slot::Const(p), Slot::Var(v)) => {
                if let Some(set) = o_cands {
                    let Some(o) = binding[*v] else {
                        for &o in set {
                            step()?;
                            let (s, p, o) = edge(s, p, o);
                            f(s, p, o)?;
                        }
                        return DONE;
                    };
                    if !in_candidates(o_cands, o) {
                        return DONE;
                    }
                    let (s, p, o) = edge(s, p, o);
                    return f(s, p, o);
                }
            }
            _ => {}
        }
        let known = (
            slot_known(&plan.s, binding),
            slot_known(&plan.p, binding),
            slot_known(&plan.o, binding),
        );
        match known {
            // One end is known: the other's list, ascending. With a constant
            // end (and a predicate the outer rows bind, else it was answered
            // above) few candidates are looked up instead: they are the same
            // for every row, and each row would read a list.
            (None, Some(p), Some(o)) => {
                // (The statistics are not asked for each outer row: a store over
                // shards gathers the predicate's objects for them.)
                let few = |c: &&[u32]| {
                    matches!(plan.o, Slot::Const(_)) && {
                        let avg = self.store.pred_card(p) / self.store.pred_distinct_obj(p).max(1);
                        few_candidates(c.len(), avg)
                    }
                };
                if let Some(subjects) = s_cands.filter(few) {
                    for &s in subjects {
                        step()?;
                        if self.store.exists(s, p, o) {
                            f(s, p, o)?;
                        }
                    }
                    return DONE;
                }
                let list = |visit: &mut IdVisitor<'_>| self.store.for_each_s_by_po(p, o, visit);
                merge_list((o, o_cands), s_cands, list, step, &mut |s| f(s, p, o))
            }
            (Some(s), Some(p), None) => {
                let few = |c: &&[u32]| {
                    matches!(plan.s, Slot::Const(_)) && {
                        let avg = self.store.pred_card(p) / self.store.pred_distinct_subj(p).max(1);
                        few_candidates(c.len(), avg)
                    }
                };
                if let Some(objects) = o_cands.filter(few) {
                    for &o in objects {
                        step()?;
                        if self.store.exists(s, p, o) {
                            f(s, p, o)?;
                        }
                    }
                    return DONE;
                }
                let list = |visit: &mut IdVisitor<'_>| self.store.for_each_o_by_sp(s, p, visit);
                merge_list((s, s_cands), o_cands, list, step, &mut |o| f(s, p, o))
            }
            (None, Some(p), None) => {
                let card = self.store.pred_card(p);
                let reads_all = !wanted.is_some_and(|n| n < card);
                let per_subject = if reads_all {
                    self.store.scan_per_lookup()
                } else {
                    CANDIDATE_LOOKUP_FACTOR
                };
                let few = |c: &[u32], factor: usize| c.len().saturating_mul(factor) < card;
                let few_objects = o_cands.filter(|c| few(c, CANDIDATE_LOOKUP_FACTOR));
                let mut few_subjects = s_cands.filter(|c| few(c, per_subject));
                if let (true, Some(subjects), Some(objects)) =
                    (reads_all, few_subjects, few_objects)
                {
                    if self.lists_are_short(p, objects, subjects.len(), step)? {
                        few_subjects = None;
                    }
                }
                // Whether the pair list is read if it is at hand: also in place of
                // the look-ups of some subjects, if they are more than a handful
                // and in its reach, and of the lists of some objects, if finding
                // those takes longer than testing every pair's object, which must
                // take no search then.
                let asks = reads_all
                    && match (few_subjects, few_objects) {
                        (Some(subjects), _) => subjects.len() >= list_step::MIN_ROWS,
                        (None, Some(objects)) => {
                            card <= objects.len().saturating_mul(PAIRS_PER_LIST)
                                && members::are_quick(objects, card)
                        }
                        (None, None) => true,
                    };
                if asks {
                    let mut read = None;
                    self.store.with_pairs_at_hand(p, &mut |pairs| {
                        if few_subjects.is_none_or(|c| self.in_reach(p, pairs.len(), c.len())) {
                            read = Some(self.scan_pairs(p, pairs, sets, f));
                        }
                    });
                    if read.is_none() && self.buys_list(p, few_subjects, few_objects) {
                        self.store.with_so_by_p(p, &mut |pairs| {
                            read = Some(self.scan_pairs(p, pairs, sets, f));
                        });
                    }
                    if let Some(flow) = read {
                        return flow;
                    }
                }
                if let Some(subjects) = few_subjects {
                    // Ascending subjects, each with its ascending objects: the
                    // `(s, o)` order of `so_by_p`.
                    let at_once = if wanted.is_none() {
                        SUBJECTS_AT_ONCE
                    } else {
                        1
                    };
                    for some in subjects.chunks(at_once) {
                        some.iter().try_for_each(|_| step())?;
                        self.store.for_each_pair_of(some, p, &mut |s, o| {
                            step()?;
                            if in_candidates(o_cands, o) {
                                f(s, p, o)?;
                            }
                            DONE
                        })?;
                    }
                    return DONE;
                }
                if let Some(objects) = few_objects {
                    let mut out = Vec::new();
                    for &o in objects {
                        step()?;
                        let list =
                            |visit: &mut IdVisitor<'_>| self.store.for_each_s_by_po(p, o, visit);
                        merge_list((o, None), s_cands, list, step, &mut |s| {
                            out.push((s, o));
                            DONE
                        })?;
                    }
                    // Back into `so_by_p`'s `(s, o)` order.
                    out.sort_unstable();
                    for (s, o) in out {
                        step()?;
                        f(s, p, o)?;
                    }
                    return DONE;
                }
                let mut subjects = s_cands.map(MergeCursor::new);
                let mut past_last = false;
                let flow = self.scan_predicate(p, wanted, &mut |s, o| {
                    step()?;
                    match subjects.as_mut().map_or(Some(true), |c| c.seek(s)) {
                        Some(true) if in_candidates(o_cands, o) => f(s, p, o)?,
                        Some(_) => {}
                        None => {
                            past_last = true;
                            return ControlFlow::Break(());
                        }
                    }
                    DONE
                });
                if past_last {
                    DONE
                } else {
                    flow
                }
            }
            (None, None, None) => {
                // `?s ?p ?o` with few subject (or object) candidates — a
                // restricted all-variable pattern such as `OPTIONAL { ?m ?p ?o }`:
                // each candidate's triples, sorted back into `iter_all`'s
                // `(p, s, o)` order, instead of reading every triple of the store
                // and filtering them (round-1 review of sip-join: 260 ms and
                // 317 MiB for one candidate on 27.7 M triples). Without candidates
                // the store's `triple_count` is not asked for: on a cluster it is
                // a call to every shard.
                let total = usize::try_from(self.store.triple_count()).unwrap_or(usize::MAX);
                let few = |c: &&[u32]| c.len().saturating_mul(CANDIDATE_LOOKUP_FACTOR) < total;
                let mut out = Vec::new();
                if let Some(subjects) = s_cands.filter(few) {
                    for &s in subjects {
                        step()?;
                        for (p, o) in self.store.po_by_s(s) {
                            step()?;
                            if in_candidates(o_cands, o) {
                                out.push((s, p, o));
                            }
                        }
                    }
                } else if let Some(objects) = o_cands.filter(few) {
                    for &o in objects {
                        step()?;
                        for (p, s) in self.store.ps_by_o(o) {
                            step()?;
                            if in_candidates(s_cands, s) {
                                out.push((s, p, o));
                            }
                        }
                    }
                } else {
                    return self.scan_store(wanted, &mut |t| {
                        step()?;
                        if in_candidates(s_cands, t.sub) && in_candidates(o_cands, t.obj) {
                            f(t.sub, t.pred, t.obj)?;
                        }
                        DONE
                    });
                }
                out.sort_unstable_by_key(|&(s, p, o)| (p, s, o));
                for (s, p, o) in out {
                    step()?;
                    f(s, p, o)?;
                }
                DONE
            }
            _ => self.scan_triples(binding, plan, wanted, &mut |s, p, o| {
                step()?;
                if in_candidates(s_cands, s) && in_candidates(o_cands, o) {
                    f(s, p, o)?;
                }
                DONE
            }),
        }
    }

    /// Whether a scan of `p`, whose pair list is not at hand, reads it in place
    /// of the look-ups of `subjects` or the lists of `objects`, the few that it
    /// would read else: because these cost as much, or the scans before have
    /// paid for it ([`reads_list`](Self::reads_list)).
    fn buys_list(&self, p: PredId, subjects: Option<&[u32]>, objects: Option<&[u32]>) -> bool {
        let Some(cost) = self.store.pair_list_cost(p).filter(|&cost| cost > 0) else {
            return false;
        };
        let lookups = match (subjects, objects) {
            (Some(subjects), _) => self.seeks_cost(subjects.iter().map(|&s| Some(s)), cost),
            (None, Some(objects)) => (objects.len() as u64).saturating_mul(list_step::FAR),
            // (It is read anyway, as the store thinks best.)
            (None, None) => return false,
        };
        self.reads_list(p, cost, lookups)
    }

    /// The `(s, p, o)` triples that may extend `binding` by `plan`, in the
    /// order of the tightest index for the positions `binding` already fixes.
    /// This order is what makes the executor's solution order deterministic.
    /// (The executors read them lazily: [`scan_triples`](Self::scan_triples).)
    fn candidate_triples(&self, binding: &Binding, plan: &PatPlan) -> Vec<(u32, PredId, u32)> {
        let mut out = Vec::new();
        let _ = self.scan_triples(binding, plan, None, &mut |s, p, o| {
            out.push((s, p, o));
            ControlFlow::Continue(())
        });
        out
    }

    /// [`candidate_triples`](Self::candidate_triples), handed to `f` one at a
    /// time from the tightest index's lazy scan until it breaks (`Break`
    /// then). `wanted`: after how many solutions the caller may stop (see the
    /// field).
    fn scan_triples(
        &self,
        binding: &Binding,
        plan: &PatPlan,
        wanted: Option<usize>,
        f: &mut dyn FnMut(u32, PredId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let ks = slot_known(&plan.s, binding);
        let kp = slot_known(&plan.p, binding);
        let ko = slot_known(&plan.o, binding);

        // Enumerate candidate (s, p, o) triples from the tightest index.
        match (ks, kp, ko) {
            (Some(s), Some(p), Some(o)) => {
                if self.store.exists(s, p, o) {
                    f(s, p, o)
                } else {
                    ControlFlow::Continue(())
                }
            }
            (Some(s), Some(p), None) => self.store.for_each_o_by_sp(s, p, &mut |o| f(s, p, o)),
            (Some(s), None, Some(o)) => {
                for p in self.store.p_by_so(s, o) {
                    f(s, p, o)?;
                }
                ControlFlow::Continue(())
            }
            (None, Some(p), Some(o)) => self.store.for_each_s_by_po(p, o, &mut |s| f(s, p, o)),
            (Some(s), None, None) => self.store.for_each_po_by_s(s, &mut |p, o| f(s, p, o)),
            (None, Some(p), None) => self.scan_predicate(p, wanted, &mut |s, o| f(s, p, o)),
            (None, None, Some(o)) => self.store.for_each_ps_by_o(o, &mut |p, s| f(s, p, o)),
            (None, None, None) => self.scan_store(wanted, &mut |t| f(t.sub, t.pred, t.obj)),
        }
    }

    /// The pairs of predicate `p`: as a store hands them out that expects its
    /// reader to stop early, if `wanted` says that it may.
    fn scan_predicate(
        &self,
        p: PredId,
        wanted: Option<usize>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let Some(after) = wanted else {
            return self.store.for_each_so_by_p(p, f);
        };
        let cancelled = &|| self.cancelled();
        let reader = EarlyReader { after, cancelled };
        self.store.for_each_so_by_p_early(p, &reader, f)
    }

    /// [`scan_predicate`](Self::scan_predicate) for every triple.
    fn scan_store(&self, wanted: Option<usize>, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        let Some(after) = wanted else {
            return self.store.for_each_triple(f);
        };
        let cancelled = &|| self.cancelled();
        let reader = EarlyReader { after, cancelled };
        self.store.for_each_triple_early(&reader, f)
    }

    // ---- value resolution -------------------------------------------------

    /// Resolve a bound id to its surface string for output.
    fn resolve_string(&self, id: Option<u32>, is_pred: bool) -> Option<String> {
        let id = id?;
        if is_synth(id) {
            return self.extras.borrow().term(id).map(Term::to_string);
        }
        if is_pred {
            self.dict.pred(id).map(TermStr::into_string)
        } else {
            self.dict.term(id).map(TermStr::into_string)
        }
    }

    /// Resolve a variable to a runtime [`Value`] for expression evaluation.
    fn resolve_value(&self, idx: usize, binding: &Binding, layout: &VarLayout) -> Option<Value> {
        self.id_to_value(binding[idx]?, layout.is_pred[idx])
    }

    /// Resolve any id (dictionary or synthetic) to a runtime [`Value`].
    /// Over an out-of-core dictionary, dictionary ids are memoized for the
    /// query (see [`IdMemo`]); an in-memory one borrows its strings, so there
    /// the value is parsed and dropped.
    fn id_to_value(&self, id: u32, is_pred: bool) -> Option<Value> {
        if is_synth(id) {
            return self.extras.borrow().term(id).map(Value::from_term);
        }
        let memo = self.dict.is_disk_backed();
        if memo {
            if let Some(v) = self.memo.borrow().values.get(&(id, is_pred)) {
                return v.clone();
            }
        }
        let (v, len) = match self.lookup_key(id, is_pred) {
            Some(s) => (Value::from_dict_key(&s), s.len()),
            None => (None, 0),
        };
        if memo {
            let mut m = self.memo.borrow_mut();
            if m.charge(len) {
                m.values.insert((id, is_pred), v.clone());
            }
        }
        v
    }

    /// [`id_to_value`](Self::id_to_value) for a one-off decode of many ids
    /// (computed terms among the keys of a big sort, see `key_order`, which
    /// reads the dictionary's terms in one pass): the same value, but it
    /// only reads the query's [`IdMemo`], and an out-of-core dictionary
    /// does not cache the strings it reads for it
    /// ([`Dictionary::term_uncached`]). So such a decode keeps nothing per
    /// id beyond what its caller keeps.
    fn id_to_value_bulk(&self, id: u32, is_pred: bool) -> Option<Value> {
        if is_synth(id) {
            return self.extras.borrow().term(id).map(Value::from_term);
        }
        if self.dict.is_disk_backed() {
            if let Some(v) = self.memo.borrow().values.get(&(id, is_pred)) {
                return v.clone();
            }
        }
        let s = if is_pred {
            self.dict.pred_uncached(id)
        } else {
            self.dict.term_uncached(id)
        };
        s.and_then(|s| Value::from_dict_key(&s))
    }

    /// Evaluate an expression to the RDF term it denotes, for what sees
    /// terms rather than values — `STR`, `DATATYPE`, `sameTerm` and the copy
    /// `BIND(… AS ?v)` / `(… AS ?v)` binds. A variable denotes the term it is
    /// bound to and a constant itself (so `"05"^^xsd:unsignedByte` keeps its
    /// lexical form and datatype, which its [`Value`], an integer, does
    /// not), as does the `COALESCE` / `IF` argument chosen; anything else
    /// the term of its computed value.
    fn eval_term(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<Term> {
        match e {
            Expr::Var(name) => {
                let idx = *l.index.get(name)?;
                self.id_to_term((*b.get(idx)?)?, l.is_pred[idx])
            }
            Expr::Const(t) => Some(t.clone()),
            Expr::Builtin(name, args) if name == "COALESCE" => {
                args.iter().find_map(|a| self.eval_term(a, b, l))
            }
            Expr::Builtin(name, args) if name == "IF" => match args.as_slice() {
                [c, then, other] => {
                    if self.eval_ebv(c, b, l)? {
                        self.eval_term(then, b, l)
                    } else {
                        self.eval_term(other, b, l)
                    }
                }
                _ => None,
            },
            _ => self.eval_value(e, b, l).map(|v| value_to_term(&v)),
        }
    }

    /// The id of the term [`eval_term`](Self::eval_term) gives, for a column
    /// that holds entity/literal-space ids: a variable's own id when it is
    /// in that space (so a copy is the very same term), else the term's.
    fn eval_id(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<u32> {
        if let Expr::Var(name) = e {
            let idx = *l.index.get(name)?;
            if !l.is_pred[idx] {
                return *b.get(idx)?;
            }
        }
        self.eval_term(e, b, l).map(|t| self.term_to_id(&t))
    }

    // ---- expression evaluation -------------------------------------------

    /// Effective boolean value of an expression (error-tolerant for AND/OR).
    fn eval_ebv(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<bool> {
        match e {
            Expr::And(x, y) => {
                let ex = self.eval_ebv(x, b, l);
                let ey = self.eval_ebv(y, b, l);
                if ex == Some(false) || ey == Some(false) {
                    Some(false)
                } else if ex == Some(true) && ey == Some(true) {
                    Some(true)
                } else {
                    None
                }
            }
            Expr::Or(x, y) => {
                let ex = self.eval_ebv(x, b, l);
                let ey = self.eval_ebv(y, b, l);
                if ex == Some(true) || ey == Some(true) {
                    Some(true)
                } else if ex == Some(false) && ey == Some(false) {
                    Some(false)
                } else {
                    None
                }
            }
            Expr::Not(x) => self.eval_ebv(x, b, l).map(|v| !v),
            _ => self.eval_value(e, b, l)?.ebv(),
        }
    }

    /// Evaluate an expression to a value (or `None` on error / unbound).
    fn eval_value(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<Value> {
        match e {
            Expr::Var(name) => {
                let idx = *l.index.get(name)?;
                self.resolve_value(idx, b, l)
            }
            Expr::Const(t) => Some(Value::from_term(t)),
            Expr::Not(_) | Expr::And(_, _) | Expr::Or(_, _) => {
                self.eval_ebv(e, b, l).map(Value::Bool)
            }
            Expr::Compare(op, x, y) => self.eval_compare(*op, x, y, b, l).map(Value::Bool),
            Expr::In {
                expr,
                list,
                negated,
            } => eval_in(expr, list, *negated, |e| self.eval_value(e, b, l)),
            Expr::Arith(op, x, y) => {
                let a = self.eval_value(x, b, l)?;
                let c = self.eval_value(y, b, l)?;
                a.arith_with(*op, &c, self.integer_division)
            }
            Expr::Unary(op, x) => {
                let v = self.eval_value(x, b, l)?;
                match op {
                    // op:numeric-unary-plus: a type error for a non-number.
                    UnaryOp::Plus => v.is_numeric().then_some(v),
                    UnaryOp::Neg => v.negate(),
                }
            }
            Expr::Builtin(name, args) => self.eval_builtin(name, args, b, l),
            // `rs:NAME(…)` is the legacy gstore-rust built-in NAME (unchanged
            // semantics); `xsd:T(x)` is a SPARQL 1.1 cast; any other IRI is a
            // user-defined function (checked before evaluation, see
            // `check_iri_call`). The bare `SIMILARITY` is upstream's string
            // similarity, so the legacy node/string SIMILARITY is only
            // reachable as `rs:SIMILARITY`.
            Expr::IriCall { iri, args } => match rs_function_name(iri) {
                Some("SIMILARITY") => self.eval_legacy_similarity(args, b, l),
                Some(name) => self.eval_builtin(name, args, b, l),
                None => match XsdCast::from_iri(iri) {
                    Some(target) => match args.as_slice() {
                        [arg] => xsd_cast(target, &self.eval_value(arg, b, l)?),
                        _ => None,
                    },
                    None => self.eval_iri_function(iri, args, b, l),
                },
            },
            // An advanced graph function only evaluates as a whole SELECT
            // projection (`eval_graph_fn`); elsewhere, and PFN anywhere, the
            // query is rejected before evaluation starts (`check_calls`).
            Expr::GraphFn { .. } | Expr::Pfn { .. } => None,
            Expr::Exists(neg, pat) => Some(Value::Bool(self.eval_exists(*neg, pat, b, l))),
            // Aggregates only have meaning in group context (handled elsewhere).
            Expr::Aggregate { .. } => None,
        }
    }

    /// `rs:SIMILARITY(a, b)`, the legacy gstore-rust SIMILARITY. Polymorphic,
    /// but dispatched on IRI-ness (NOT mere dictionary membership): node
    /// similarity (neighbour-set cosine overlap) only when BOTH arguments are
    /// IRIs naming graph nodes; otherwise Jaro string similarity of the
    /// lexical forms. This keeps string similarity working for literals — a
    /// stored literal must never be silently reinterpreted as a graph node
    /// (which would make SIMILARITY on data-bound strings data-dependent and
    /// non-compositional).
    fn eval_legacy_similarity(&self, args: &[Expr], b: &Binding, l: &VarLayout) -> Option<Value> {
        let av = self.eval_value(args.first()?, b, l)?;
        let cv = self.eval_value(args.get(1)?, b, l)?;
        if let (Value::Iri(_), Value::Iri(_)) = (&av, &cv) {
            if let (Some(a), Some(c)) = (
                self.dict.term_id(&value_to_term(&av)),
                self.dict.term_id(&value_to_term(&cv)),
            ) {
                if let Some(sim) = self
                    .legacy_ok(self.graph_view())?
                    .neighbor_cosine_similarity(a, c)
                {
                    return Some(Value::Double(sim));
                }
            }
        }
        Some(Value::Double(jaro_similarity(&av.lexical(), &cv.lexical())))
    }

    /// `EXISTS { pat }` / `NOT EXISTS { pat }`: true iff `pat` has at least one
    /// solution compatible with the current binding `b` (SPARQL 1.1 §18.6).
    /// `b`'s bound variables are substituted into `pat` as constants, so
    /// inner triple patterns, paths, FILTERs and BINDs see their values. A
    /// variable the substituted pattern still binds — a `VALUES` block's, a
    /// sub-SELECT's projected one, a BIND target, a graph name bound to a
    /// blank node — is joined with `b` instead: only a solution that binds it
    /// to `b`'s value (or leaves it unbound) counts (review query#4: such
    /// solutions counted whatever they bound, so `FILTER EXISTS { VALUES ?s
    /// { :a } }` held for every ?s). A sub-SELECT's own variables stay its
    /// own; only its projection meets `b`.
    fn eval_exists(
        &self,
        negated: bool,
        pat: &GraphPattern,
        b: &Binding,
        outer: &VarLayout,
    ) -> bool {
        let bound = self.subst_pattern(pat, b, outer);
        let layout = VarLayout::build(&bound);
        // (inner slot, outer slot) of each variable `b` binds that the
        // substituted pattern can still bind.
        let shared: Vec<(usize, usize)> = layout
            .names
            .iter()
            .enumerate()
            .filter(|(_, name)| !name.starts_with(PRED_ALIAS_PREFIX))
            .filter_map(|(i, name)| {
                let &o = outer.index.get(name)?;
                b[o].map(|_| (i, o))
            })
            .collect();
        let found = if shared.is_empty() {
            self.pattern_has_solution(&bound, &layout)
        } else {
            self.pattern_has_solution_where(&bound, &layout, &|sol: &Binding| {
                shared.iter().all(|&(i, o)| {
                    self.same_term_or_unbound(sol[i], layout.is_pred[i], b[o], outer.is_pred[o])
                })
            })
        };
        found ^ negated
    }

    /// Whether two slots are compatible: either unbound, or the same RDF
    /// term — equal ids in one id space are (the dictionary is a bijection,
    /// a computed term has one synthetic id per query); otherwise the terms
    /// are compared.
    fn same_term_or_unbound(
        &self,
        a: Option<u32>,
        a_pred: bool,
        b: Option<u32>,
        b_pred: bool,
    ) -> bool {
        let (Some(x), Some(y)) = (a, b) else {
            return true;
        };
        if a_pred == b_pred && (x == y || (!is_synth(x) && !is_synth(y))) {
            return x == y;
        }
        match self.id_to_term(x, a_pred) {
            Some(t) => self.id_to_term(y, b_pred).as_ref() == Some(&t),
            None => false,
        }
    }

    /// An id resolved back to its RDF term (synthetic, predicate, or
    /// entity/literal — routed by `is_pred` exactly as [`resolve_string`]).
    /// Over an out-of-core dictionary, dictionary ids are memoized for the
    /// query (see [`IdMemo`]).
    fn id_to_term(&self, id: u32, is_pred: bool) -> Option<Term> {
        if is_synth(id) {
            return self.extras.borrow().term(id).cloned();
        }
        let memo = self.dict.is_disk_backed();
        if memo {
            if let Some(t) = self.memo.borrow().terms.get(&(id, is_pred)) {
                return t.clone();
            }
        }
        let (t, len) = match self.lookup_key(id, is_pred) {
            Some(s) => (key_term(&s), s.len()),
            None => (None, 0),
        };
        if memo {
            let mut m = self.memo.borrow_mut();
            if m.charge(len) {
                m.terms.insert((id, is_pred), t.clone());
            }
        }
        t
    }

    /// The dictionary key of a dictionary id (its length is what
    /// [`IdMemo::charge`] charges for the parsed term or value).
    fn lookup_key(&self, id: u32, is_pred: bool) -> Option<TermStr<'a>> {
        if is_pred {
            self.dict.pred(id)
        } else {
            self.dict.term(id)
        }
    }

    /// Clone `gp` with each variable bound by `b` replaced by its constant term
    /// (resolved in the variable's binding id-space via `layout.is_pred`). Used
    /// to inject the current solution into an EXISTS sub-pattern.
    fn subst_pattern(&self, gp: &GraphPattern, b: &Binding, layout: &VarLayout) -> GraphPattern {
        match gp {
            GraphPattern::Empty => GraphPattern::Empty,
            GraphPattern::Bgp(tps) => GraphPattern::Bgp(
                tps.iter()
                    .map(|tp| TriplePattern {
                        subject: self.subst_node(&tp.subject, b, layout),
                        predicate: self.subst_node(&tp.predicate, b, layout),
                        object: self.subst_node(&tp.object, b, layout),
                    })
                    .collect(),
            ),
            GraphPattern::Path(p) => GraphPattern::Path(PathPattern {
                subject: self.subst_node(&p.subject, b, layout),
                path: p.path.clone(),
                object: self.subst_node(&p.object, b, layout),
            }),
            GraphPattern::Join(a, c) => GraphPattern::Join(
                Box::new(self.subst_pattern(a, b, layout)),
                Box::new(self.subst_pattern(c, b, layout)),
            ),
            GraphPattern::Union(a, c) => GraphPattern::Union(
                Box::new(self.subst_pattern(a, b, layout)),
                Box::new(self.subst_pattern(c, b, layout)),
            ),
            GraphPattern::Minus(a, c) => GraphPattern::Minus(
                Box::new(self.subst_pattern(a, b, layout)),
                Box::new(self.subst_pattern(c, b, layout)),
            ),
            GraphPattern::LeftJoin(a, c, fs) => GraphPattern::LeftJoin(
                Box::new(self.subst_pattern(a, b, layout)),
                Box::new(self.subst_pattern(c, b, layout)),
                fs.iter().map(|e| self.subst_expr(e, b, layout)).collect(),
            ),
            GraphPattern::Filter(fs, inner) => GraphPattern::Filter(
                fs.iter().map(|e| self.subst_expr(e, b, layout)).collect(),
                Box::new(self.subst_pattern(inner, b, layout)),
            ),
            GraphPattern::Extend(inner, var, e) => GraphPattern::Extend(
                Box::new(self.subst_pattern(inner, b, layout)),
                var.clone(),
                self.subst_expr(e, b, layout),
            ),
            GraphPattern::Graph(g, inner) => {
                // Substitute a bound graph variable into a constant graph IRI.
                let g2 = match g {
                    GraphTerm::Var(name) => match layout
                        .index
                        .get(name)
                        .and_then(|&i| b[i].map(|id| (id, layout.is_pred[i])))
                        .and_then(|(id, p)| self.id_to_term(id, p))
                    {
                        Some(Term::Iri(s)) => GraphTerm::Iri(s),
                        // A literal names no graph: no solution (review
                        // sparqlconf#1 — the variable was left free, so the
                        // pattern ranged over every named graph).
                        Some(Term::Literal { .. }) => {
                            return GraphPattern::Values(Vec::new(), Vec::new())
                        }
                        // A blank node stays a variable; `eval_exists`
                        // requires the solutions to agree with its value.
                        _ => g.clone(),
                    },
                    GraphTerm::Iri(_) => g.clone(),
                };
                GraphPattern::Graph(g2, Box::new(self.subst_pattern(inner, b, layout)))
            }
            // Inline VALUES and sub-SELECT are kept intact (rare inside EXISTS).
            GraphPattern::Values(v, r) => GraphPattern::Values(v.clone(), r.clone()),
            GraphPattern::SubSelect(sq) => GraphPattern::SubSelect(sq.clone()),
            // SERVICE substitutes outer bindings into its inner pattern so the
            // remote query sees them as constants (its endpoint is unchanged).
            GraphPattern::Service {
                endpoint,
                silent,
                pattern,
            } => GraphPattern::Service {
                endpoint: endpoint.clone(),
                silent: *silent,
                pattern: Box::new(self.subst_pattern(pattern, b, layout)),
            },
        }
    }

    /// Replace a bound variable position with its constant term.
    fn subst_node(&self, pt: &PatternTerm, b: &Binding, layout: &VarLayout) -> PatternTerm {
        if let PatternTerm::Var(name) = pt {
            if let Some(&i) = layout.index.get(name) {
                if let Some(id) = b[i] {
                    if let Some(t) = self.id_to_term(id, layout.is_pred[i]) {
                        return PatternTerm::Term(t);
                    }
                }
            }
        }
        pt.clone()
    }

    /// Replace bound variable references inside an expression with constants.
    fn subst_expr(&self, e: &Expr, b: &Binding, layout: &VarLayout) -> Expr {
        match e {
            Expr::Var(name) => {
                if let Some(&i) = layout.index.get(name) {
                    if let Some(id) = b[i] {
                        if let Some(t) = self.id_to_term(id, layout.is_pred[i]) {
                            return Expr::Const(t);
                        }
                    }
                }
                e.clone()
            }
            Expr::Const(_) => e.clone(),
            Expr::Or(x, y) => Expr::Or(
                Box::new(self.subst_expr(x, b, layout)),
                Box::new(self.subst_expr(y, b, layout)),
            ),
            Expr::And(x, y) => Expr::And(
                Box::new(self.subst_expr(x, b, layout)),
                Box::new(self.subst_expr(y, b, layout)),
            ),
            Expr::Not(x) => Expr::Not(Box::new(self.subst_expr(x, b, layout))),
            Expr::Unary(op, x) => Expr::Unary(*op, Box::new(self.subst_expr(x, b, layout))),
            Expr::Compare(op, x, y) => Expr::Compare(
                *op,
                Box::new(self.subst_expr(x, b, layout)),
                Box::new(self.subst_expr(y, b, layout)),
            ),
            Expr::In {
                expr,
                list,
                negated,
            } => Expr::In {
                expr: Box::new(self.subst_expr(expr, b, layout)),
                list: list.iter().map(|a| self.subst_expr(a, b, layout)).collect(),
                negated: *negated,
            },
            Expr::Arith(op, x, y) => Expr::Arith(
                *op,
                Box::new(self.subst_expr(x, b, layout)),
                Box::new(self.subst_expr(y, b, layout)),
            ),
            Expr::Builtin(n, args) => Expr::Builtin(
                n.clone(),
                args.iter().map(|a| self.subst_expr(a, b, layout)).collect(),
            ),
            Expr::IriCall { iri, args } => Expr::IriCall {
                iri: iri.clone(),
                args: args.iter().map(|a| self.subst_expr(a, b, layout)).collect(),
            },
            Expr::GraphFn { .. } | Expr::Pfn { .. } => e.clone(),
            Expr::Exists(neg, pat) => {
                Expr::Exists(*neg, Box::new(self.subst_pattern(pat, b, layout)))
            }
            Expr::Aggregate {
                func,
                distinct,
                arg,
                sep,
            } => Expr::Aggregate {
                func: *func,
                distinct: *distinct,
                arg: arg
                    .as_ref()
                    .map(|a| Box::new(self.subst_expr(a, b, layout))),
                sep: sep.clone(),
            },
        }
    }

    fn eval_compare(
        &self,
        op: CompareOp,
        x: &Expr,
        y: &Expr,
        b: &Binding,
        l: &VarLayout,
    ) -> Option<bool> {
        let a = self.eval_value(x, b, l)?;
        let c = self.eval_value(y, b, l)?;
        compare_values(op, &a, &c)
    }

    fn eval_builtin(&self, name: &str, args: &[Expr], b: &Binding, l: &VarLayout) -> Option<Value> {
        // Names outside the built-in table are user-defined functions.
        let Some(spec) = builtins::lookup(name) else {
            return self.eval_custom_function(name, args, b, l);
        };
        // The parser rejects wrong-arity built-in calls; an AST built some other
        // way gets an evaluation error (solution dropped), never an index panic.
        if !spec.arity.accepts(args.len()) {
            return None;
        }
        // BOUND inspects binding state directly (its arg may be unbound).
        // §17.4.1.1: a variable the pattern never binds has no value, so
        // BOUND is false, not an error; inside EXISTS a variable the outer
        // solution binds was substituted by its term, which is bound
        // (review query#14).
        if name == "BOUND" {
            return match args {
                [Expr::Var(v)] => Some(Value::Bool(
                    l.index
                        .get(v)
                        .is_some_and(|&idx| b.get(idx).is_some_and(Option::is_some)),
                )),
                [Expr::Const(_)] => Some(Value::Bool(true)),
                _ => None,
            };
        }
        match name {
            // The term's own lexical form ("05"^^xsd:unsignedByte is "05").
            "STR" => Some(Value::Str {
                value: match self.eval_term(args.first()?, b, l)? {
                    Term::Literal { value, .. } => value,
                    Term::Iri(s) | Term::Blank(s) => s,
                },
                lang: None,
            }),
            // The string functions take string literals (simple,
            // xsd:string or language-tagged) where §17.4.3 says so — an IRI,
            // a number or another typed literal is an error (review
            // sparqlconf#17; see `string_literal`).
            "STRLEN" => {
                let (s, _) = string_literal(self.eval_value(args.first()?, b, l)?)?;
                Some(Value::Int(s.chars().count() as i64))
            }
            "UCASE" => self.str1(args, b, l, |s| s.to_uppercase()),
            "LCASE" => self.str1(args, b, l, |s| s.to_lowercase()),
            // Type-preserving (an integer stays an integer, a decimal a
            // decimal, a float a float); `ROUND` rounds halves upward.
            "ABS" => self
                .eval_value(args.first()?, b, l)?
                .numeric_fn(NumericFn::Abs),
            "CEIL" => self
                .eval_value(args.first()?, b, l)?
                .numeric_fn(NumericFn::Ceil),
            "FLOOR" => self
                .eval_value(args.first()?, b, l)?
                .numeric_fn(NumericFn::Floor),
            "ROUND" => self
                .eval_value(args.first()?, b, l)?
                .numeric_fn(NumericFn::Round),
            "ISNUMERIC" => Some(Value::Bool(
                self.eval_value(args.first()?, b, l)?.is_numeric(),
            )),
            "ISIRI" | "ISURI" => Some(Value::Bool(matches!(
                self.eval_value(args.first()?, b, l)?,
                Value::Iri(_)
            ))),
            "ISBLANK" => Some(Value::Bool(matches!(
                self.eval_value(args.first()?, b, l)?,
                Value::Blank(_)
            ))),
            "ISLITERAL" => Some(Value::Bool(matches!(
                self.eval_value(args.first()?, b, l)?,
                Value::Int(_)
                    | Value::BigInt(_)
                    | Value::Decimal(_)
                    | Value::Float(_)
                    | Value::Double(_)
                    | Value::Bool(_)
                    | Value::Str { .. }
                    | Value::Typed { .. }
            ))),
            "LANG" => {
                let v = self.eval_value(args.first()?, b, l)?;
                let lang = match v {
                    Value::Str { lang, .. } => lang.unwrap_or_default(),
                    _ => String::new(),
                };
                Some(Value::Str {
                    value: lang,
                    lang: None,
                })
            }
            // The term's own datatype ("5"^^xsd:unsignedByte is
            // xsd:unsignedByte); IRIs and blank nodes have none.
            "DATATYPE" => match self.eval_term(args.first()?, b, l)? {
                Term::Literal { lang: Some(_), .. } => Some(Value::Iri(RDF_LANG_STRING.into())),
                Term::Literal { datatype, .. } => Some(Value::Iri(
                    datatype.unwrap_or_else(|| xsd::STRING.to_owned()),
                )),
                Term::Iri(_) | Term::Blank(_) => None,
            },
            "CONTAINS" => self.str2_bool(args, b, l, |a, c| a.contains(&c)),
            "STRSTARTS" => self.str2_bool(args, b, l, |a, c| a.starts_with(&c)),
            "STRENDS" => self.str2_bool(args, b, l, |a, c| a.ends_with(&c)),
            "STRBEFORE" => self.str_split(args, b, l, true),
            "STRAFTER" => self.str_split(args, b, l, false),
            // §17.4.3.12: the language tag survives when every argument
            // carries the same one; otherwise the result is a simple literal.
            "CONCAT" => {
                let mut out = String::new();
                let mut common: Option<Option<String>> = None;
                for a in args {
                    let (s, lang) = string_literal(self.eval_value(a, b, l)?)?;
                    out.push_str(&s);
                    common = match common {
                        None => Some(lang),
                        Some(c) if c == lang => Some(c),
                        Some(_) => Some(None),
                    };
                }
                Some(Value::Str {
                    value: out,
                    lang: common.flatten(),
                })
            }
            "SAMETERM" => {
                let a = self.eval_term(args.first()?, b, l)?;
                let c = self.eval_term(args.get(1)?, b, l)?;
                Some(Value::Bool(same_term(&a, &c)))
            }
            "COALESCE" => args.iter().find_map(|a| self.eval_value(a, b, l)),
            // XPath fn:matches: the s / m / i / x / q flags, any other flag
            // an error; the pattern compiled once per query (review
            // query#11, sparqlconf#8; see `xpath_regex`).
            // §17.4.3.14: the text a string literal, the pattern and the
            // flags simple literals (review sparqlconf#17).
            "REGEX" => {
                let (text, _) = string_literal(self.eval_value(args.first()?, b, l)?)?;
                let pat = simple_literal(self.eval_value(args.get(1)?, b, l)?)?;
                let flags = match args.get(2) {
                    Some(a) => simple_literal(self.eval_value(a, b, l)?)?,
                    None => String::new(),
                };
                let re = self.ctx.regex(&pat, &flags)?;
                Some(Value::Bool(re.re.is_match(&text)))
            }

            // ---- strings (SPARQL 1.1) ------------------------------------
            "SUBSTR" => {
                let (s, lang) = string_literal(self.eval_value(args.first()?, b, l)?)?;
                let chars: Vec<char> = s.chars().collect();
                let total = chars.len() as i64;
                let start = self.eval_value(args.get(1)?, b, l)?.as_f64()?.round() as i64;
                // XPath fn:substring semantics: keep 1-based positions `p` with
                // start <= p < start+length (length defaults to the rest).
                // `as i64` saturates (NaN ⇒ 0), and the sum saturates too, so
                // huge positions such as SUBSTR(?s, 9e18, 9e18) cannot overflow.
                let end = match args.get(2) {
                    Some(e) => {
                        start.saturating_add(self.eval_value(e, b, l)?.as_f64()?.round() as i64)
                    }
                    None => total + 1,
                };
                let from = (start.max(1) - 1).min(total) as usize;
                let to = (end.max(1) - 1).clamp(0, total) as usize;
                let value = if to > from {
                    chars[from..to].iter().collect()
                } else {
                    String::new()
                };
                Some(Value::Str { value, lang })
            }
            // XPath fn:replace: the REGEX flags, the replacement string's
            // `$N` / `\$` / `\\` syntax (`$1x` is group 1 then "x"), and a
            // pattern matching the empty string is an error (review
            // query#11, sparqlconf#8; see `xpath_regex`).
            // §17.4.3.15: the input a string literal, the pattern, the
            // replacement and the flags simple literals (review
            // sparqlconf#17).
            "REPLACE" => {
                let (text, lang) = string_literal(self.eval_value(args.first()?, b, l)?)?;
                let pat = simple_literal(self.eval_value(args.get(1)?, b, l)?)?;
                let rep = simple_literal(self.eval_value(args.get(2)?, b, l)?)?;
                let flags = match args.get(3) {
                    Some(a) => simple_literal(self.eval_value(a, b, l)?)?,
                    None => String::new(),
                };
                let re = self.ctx.regex(&pat, &flags)?;
                if re.matches_empty {
                    return None; // FORX0003
                }
                let rep = super::xpath_regex::Replacement::parse(
                    &rep,
                    re.re.captures_len() - 1,
                    re.literal,
                )?;
                Some(Value::Str {
                    value: rep.replace_all(&re.re, &text),
                    lang,
                })
            }
            "ENCODE_FOR_URI" => {
                let s = self.eval_value(args.first()?, b, l)?.lexical();
                Some(Value::Str {
                    value: encode_for_uri(&s),
                    lang: None,
                })
            }
            // §17.4.2.11: both arguments simple literals — `STRLANG("a"@fr,
            // "en")` is an error, not a retagging (review sparqlconf#17).
            "STRLANG" => {
                let s = simple_literal(self.eval_value(args.first()?, b, l)?)?;
                let lang = simple_literal(self.eval_value(args.get(1)?, b, l)?)?;
                // A language tag by the shared LANGTAG rule, else an error:
                // `STRLANG("x", "en> bad")` or `STRLANG("x", "")` would
                // store a literal no reader reads back (review sparqlconf#11).
                if !crate::model::term::is_valid_lang_tag(&lang) {
                    return None;
                }
                Some(Value::Str {
                    value: s,
                    lang: Some(lang),
                })
            }
            "STRDT" => {
                let s = self.eval_value(args.first()?, b, l)?.lexical();
                let dt = match self.eval_value(args.get(1)?, b, l)? {
                    Value::Iri(iri) => iri,
                    // A datatype written as a string must be IRIREF text
                    // (review sparqlconf#11).
                    other => {
                        Some(other.lexical()).filter(|t| crate::model::term::is_valid_iriref(t))?
                    }
                };
                Some(Value::from_term(&Term::Literal {
                    value: s,
                    datatype: Some(dt),
                    lang: None,
                }))
            }
            "LANGMATCHES" => {
                let tag = self.eval_value(args.first()?, b, l)?.lexical();
                let range = self.eval_value(args.get(1)?, b, l)?.lexical();
                Some(Value::Bool(lang_matches(&tag, &range)))
            }
            "SIMILARITY" => {
                // Upstream gStore's SIMILARITY (TempResult.cpp:1278-1288):
                // `doSimilarity(x.term_value, y.term_value)`, its Jaro variant,
                // over the arguments' *term strings* — `<iri>`, `"lit"`,
                // `"lit"@en`, `"1"^^<…#integer>` (the dictionary key form that
                // upstream's `getStringByID` / constant `getText()` yield), so
                // the quotes and brackets take part in the comparison. The
                // legacy gstore-rust node/string similarity is `rs:SIMILARITY`.
                let av = self.eval_value(args.first()?, b, l)?;
                let cv = self.eval_value(args.get(1)?, b, l)?;
                // Two long literals cost O(|a|·|b|) per row: cancellable
                // (review analytics#5).
                Some(Value::Double(self.legacy_ok(
                    crate::analytics::gfun::metrics::jaro_similarity_cancellable(
                        &value_to_term(&av).dict_key(),
                        &value_to_term(&cv).dict_key(),
                        self.cancel.as_deref(),
                    ),
                )?))
            }

            // ---- numeric -------------------------------------------------
            "RAND" => Some(Value::Double(unit_interval(self.ctx.next_u64()))),

            // ---- date / time ---------------------------------------------
            // One instant per query (§17.4.5.1), GRAPH blocks included.
            "NOW" => Some(Value::Typed {
                value: format_xsd_datetime_utc(self.ctx.now()),
                datatype: XSD_DATETIME.to_string(),
            }),
            "YEAR" => self.datetime_field(args, b, l, |p| p.year),
            "MONTH" => self.datetime_field(args, b, l, |p| p.month),
            "DAY" => self.datetime_field(args, b, l, |p| p.day),
            "HOURS" => self.datetime_field(args, b, l, |p| p.hour),
            "MINUTES" => self.datetime_field(args, b, l, |p| p.minute),
            // `xsd:decimal SECONDS(xsd:dateTime)` (§17.4.5.7): exactly the
            // seconds of the lexical form (`13.815` stays `13.815`, never a
            // binary double; `07` is `7`) — review sparqlconf#16. A value
            // without a time (an `xsd:date`) has no seconds: an error.
            "SECONDS" => {
                let lexical = self.eval_value(args.first()?, b, l)?.lexical();
                parse_datetime_parts(&lexical)?;
                // Validated: `…Thh:mm:` is followed by `ss(.s+)?`.
                let (_, time) = lexical.trim().split_once('T')?;
                let secs = time.get(6..)?;
                let end = secs
                    .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .unwrap_or(secs.len());
                let secs = secs[..end].trim_start_matches('0');
                let secs = if secs.is_empty() || secs.starts_with('.') {
                    format!("0{secs}")
                } else {
                    secs.to_string()
                };
                Some(Value::from_term(&Term::typed_literal(secs, xsd::DECIMAL)))
            }
            "TIMEZONE" => {
                let p = parse_datetime_parts(&self.eval_value(args.first()?, b, l)?.lexical())?;
                // No timezone ⇒ error (per SPARQL); excludes the solution.
                let off = p.tz_offset_secs?;
                Some(Value::Typed {
                    value: day_time_duration(off),
                    datatype: XSD_DAYTIMEDURATION.to_string(),
                })
            }
            "TZ" => {
                let p = parse_datetime_parts(&self.eval_value(args.first()?, b, l)?.lexical())?;
                let value = match p.tz_offset_secs {
                    None => String::new(),
                    Some(0) => "Z".to_string(),
                    Some(off) => format_tz(off),
                };
                Some(Value::Str { value, lang: None })
            }

            // ---- constructors / terms ------------------------------------
            // An IRI unchanged; a string only when it is IRIREF text (no
            // space, control character or `<>"{}|^`\`), else an error — an
            // IRI holding `>` and a newline would forge statements in
            // N-Triples output, and no reader reads it back (review
            // sparqlconf#11).
            "IRI" | "URI" => match self.eval_value(args.first()?, b, l)? {
                Value::Iri(s) => Some(Value::Iri(s)),
                other => Some(other.lexical())
                    .filter(|t| crate::model::term::is_valid_iriref(t))
                    .map(Value::Iri),
            },
            // A blank node distinct from every node of the store and of
            // other queries (§17.4.2.9): `BNODE()` a fresh one per call;
            // `BNODE(str)` one per string within a solution mapping, the
            // same for every call there and a different one in the next
            // solution (review query#5).
            "BNODE" => {
                let solution = self.ctx.solution_key(b);
                let label = match args.first() {
                    None => fresh_bnode_label(),
                    Some(a) => {
                        let s = self.eval_value(a, b, l)?.lexical();
                        self.ctx
                            .bnode_by_str
                            .borrow_mut()
                            .entry((solution.clone(), s))
                            .or_insert_with(fresh_bnode_label)
                            .clone()
                    }
                };
                // Interned now, so a later call of this query can tell the
                // node is BNODE's own, minted for this solution (see
                // `QueryCtx::minted`).
                let id = self.term_to_id(&Term::Blank(label.clone()));
                self.ctx.note_minted(id, &solution);
                Some(Value::Blank(label))
            }
            // Version-4 UUIDs from OS randomness: unique across threads,
            // queries and processes (review conc#1).
            "UUID" => Some(Value::Iri(format!(
                "urn:uuid:{}",
                format_uuid(self.ctx.uuid_bytes())
            ))),
            "STRUUID" => Some(Value::Str {
                value: format_uuid(self.ctx.uuid_bytes()),
                lang: None,
            }),
            "CONTAINALL" | "CONTAINANY" => self.eval_contain(name == "CONTAINANY", args, b, l),
            "IF" => {
                if self.eval_ebv(args.first()?, b, l)? {
                    self.eval_value(args.get(1)?, b, l)
                } else {
                    self.eval_value(args.get(2)?, b, l)
                }
            }

            // ---- hashing -------------------------------------------------
            "MD5" => self.hash1(args, b, l, hash::md5_hex),
            "SHA1" => self.hash1(args, b, l, hash::sha1_hex),
            "SHA256" => self.hash1(args, b, l, hash::sha256_hex),
            "SHA384" => self.hash1(args, b, l, hash::sha384_hex),
            "SHA512" => self.hash1(args, b, l, hash::sha512_hex),

            // ---- gStore graph built-ins ----------------------------------
            // The legacy gstore-rust analytics (`rs:` namespace, review
            // analytics#4). Those whose answer cannot involve a literal —
            // cycles, and paths between two entities — run on the entity
            // view built from the query's CSR (`entity_view`, shared with
            // the advanced graph functions: no store scan with a CSR
            // provider); the others count literal objects as nodes and run
            // on the full view built from the store once per query
            // (`graph_view`). Both builds and every algorithm poll the
            // cancel flag: a cancel leaves the built-in unbound and fails
            // the query (`legacy_ok`).
            "CYCLEBOOLEAN" | "SIMPLECYCLEBOOLEAN" => {
                Some(Value::Bool(self.legacy_ok(self.has_cycle_cached())?))
            }
            // SHORTESTPATHLEN(a, b) / SSSPLEN(a, b): #edges of a shortest
            // directed path a⇝b, -1 when unreachable (documented sentinel).
            "SHORTESTPATHLEN" | "SSSPLEN" => {
                let a = self.node_id(args.first()?, b, l)?;
                let c = self.node_id(args.get(1)?, b, l)?;
                let path = self.legacy_ok(self.legacy_shortest_path(a, c))?;
                Some(Value::Int(path.map_or(-1, |p| p.len() as i64 - 1)))
            }
            "KHOPREACHABLE" => {
                let a = self.node_id(args.first()?, b, l)?;
                let c = self.node_id(args.get(1)?, b, l)?;
                let kf = self.eval_value(args.get(2)?, b, l)?.as_f64()?;
                let k = if kf < 0.0 { u32::MAX } else { kf as u32 };
                Some(Value::Bool(
                    self.legacy_ok(self.legacy_khop_reachable(a, c, k))?,
                ))
            }

            // ---- extended graph-analytics built-ins ----------------------
            // Every node-valued argument resolves to a dictionary entity id;
            // scalar results are xsd-typed literals (Int/Double/Bool) and
            // set/path results are space-serialised term strings (a bound "" when
            // empty), matching the SHORTESTPATHLEN return convention.

            // SSSP(a, b): shortest directed path a⇝b as space-joined terms;
            // "" when unreachable.
            "SSSP" => {
                let a = self.node_id(args.first()?, b, l)?;
                let c = self.node_id(args.get(1)?, b, l)?;
                let path = self.legacy_ok(self.legacy_shortest_path(a, c))?;
                Some(Value::Str {
                    value: self.serialize_nodes(&path.unwrap_or_default()),
                    lang: None,
                })
            }
            // SHORTESTPATHS(a, b): number of distinct shortest paths a⇝b.
            "SHORTESTPATHS" => {
                let a = self.node_id(args.first()?, b, l)?;
                let c = self.node_id(args.get(1)?, b, l)?;
                let n = self.legacy_ok(self.legacy_count_shortest_paths(a, c))??;
                // The number of distinct shortest paths grows combinatorially and
                // can exceed i64::MAX; saturate rather than wrap to a negative.
                Some(Value::Int(n.min(i64::MAX as u64) as i64))
            }
            // KHOPCOUNT(a, k): #nodes at exactly k out-hops of a.
            "KHOPCOUNT" => {
                let a = self.node_id(args.first()?, b, l)?;
                let k = self.hop_arg(args.get(1)?, b, l)?;
                let ids = self.with_full_view(|g, it| g.khop_neighbors_cancellable(a, k, it))?;
                Some(Value::Int(ids.len() as i64))
            }
            // KHOPNEIGHBOR(a, k): nodes at exactly k out-hops, serialised.
            "KHOPNEIGHBOR" => {
                let a = self.node_id(args.first()?, b, l)?;
                let k = self.hop_arg(args.get(1)?, b, l)?;
                let ids = self.with_full_view(|g, it| g.khop_neighbors_cancellable(a, k, it))?;
                Some(Value::Str {
                    value: self.serialize_nodes(&ids),
                    lang: None,
                })
            }
            // KHOPALLNEIGHBORS(a, k): nodes within ≤ k out-hops (excl. a).
            "KHOPALLNEIGHBORS" => {
                let a = self.node_id(args.first()?, b, l)?;
                let k = self.hop_arg(args.get(1)?, b, l)?;
                let ids =
                    self.with_full_view(|g, it| g.khop_all_neighbors_cancellable(a, k, it))?;
                Some(Value::Str {
                    value: self.serialize_nodes(&ids),
                    lang: None,
                })
            }
            // KHOPENUMERATEPATH(a, k): simple paths of ≤ k edges from a; paths
            // separated by " ; ", nodes by " " (bounded to 1024 paths).
            "KHOPENUMERATEPATH" => {
                let a = self.node_id(args.first()?, b, l)?;
                let k = self.hop_arg(args.get(1)?, b, l)?;
                let paths = self
                    .with_full_view(|g, it| g.khop_enumerate_paths_cancellable(a, k, 1024, it))?;
                let s = paths
                    .iter()
                    .map(|p| self.serialize_nodes(p))
                    .collect::<Vec<_>>()
                    .join(" ; ");
                Some(Value::Str {
                    value: s,
                    lang: None,
                })
            }
            // BFSCOUNT(a [, k]): #nodes within ≤ k out-hops (excl. a); no k or
            // k < 0 ⇒ all reachable.
            "BFSCOUNT" => {
                let a = self.node_id(args.first()?, b, l)?;
                let k = match args.get(1) {
                    Some(e) => self.hop_arg(e, b, l)?,
                    None => u32::MAX,
                };
                let n = self.with_full_view(|g, it| g.bfs_count_cancellable(a, k, it))?;
                Some(Value::Int(n as i64))
            }
            // WCC(a, b) ⇒ same weakly-connected component (bool);
            // WCC(a) ⇒ size of a's weakly-connected component (int).
            "WCC" => {
                let a = self.node_id(args.first()?, b, l)?;
                let comp = self.legacy_ok(self.wcc_cached())?;
                match args.get(1) {
                    Some(e) => {
                        let c = self.node_id(e, b, l)?;
                        Some(Value::Bool(matches!(
                            (comp.get(&a), comp.get(&c)),
                            (Some(x), Some(y)) if x == y
                        )))
                    }
                    None => {
                        let rep = comp.get(&a)?;
                        Some(Value::Int(
                            comp.values().filter(|&r| r == rep).count() as i64
                        ))
                    }
                }
            }
            // LOUVAIN(a, b) ⇒ same Louvain community (bool);
            // LOUVAIN(a) ⇒ size of a's community (int).
            "LOUVAIN" => {
                let a = self.node_id(args.first()?, b, l)?;
                let comm = self.legacy_ok(self.louvain_cached())?;
                match args.get(1) {
                    Some(e) => {
                        let c = self.node_id(e, b, l)?;
                        Some(Value::Bool(matches!(
                            (comm.get(&a), comm.get(&c)),
                            (Some(x), Some(y)) if x == y
                        )))
                    }
                    None => {
                        let cid = comm.get(&a)?;
                        Some(Value::Int(
                            comm.values().filter(|&x| x == cid).count() as i64
                        ))
                    }
                }
            }
            // LABELPROP(a, b) ⇒ same label-propagation community (bool);
            // LABELPROP(a) ⇒ size of a's community (int).
            "LABELPROP" => {
                let a = self.node_id(args.first()?, b, l)?;
                let comm = self.legacy_ok(self.labelprop_cached())?;
                match args.get(1) {
                    Some(e) => {
                        let c = self.node_id(e, b, l)?;
                        Some(Value::Bool(matches!(
                            (comm.get(&a), comm.get(&c)),
                            (Some(x), Some(y)) if x == y
                        )))
                    }
                    None => {
                        let cid = comm.get(&a)?;
                        Some(Value::Int(
                            comm.values().filter(|&x| x == cid).count() as i64
                        ))
                    }
                }
            }
            // BETWEENNESSCENTRALITY(a): Brandes betweenness of node a
            // (inherently O(V·(V+E)) for the first call of a query, then
            // memoized for every node).
            "BETWEENNESSCENTRALITY" => {
                let a = self.node_id(args.first()?, b, l)?;
                let bc = self.legacy_ok(self.betweenness_cached())?;
                Some(Value::Double(bc.get(&a).copied().unwrap_or(0.0)))
            }
            // CLOSENESSCENTRALITY(a): Wasserman–Faust closeness of node a (one
            // BFS from a, memoized per node).
            "CLOSENESSCENTRALITY" => {
                let a = self.node_id(args.first()?, b, l)?;
                let cc = self.legacy_ok(self.closeness_cached(a))?;
                Some(Value::Double(cc.unwrap_or(0.0)))
            }
            // TRIANGLECOUNTING(): global triangle count;
            // TRIANGLECOUNTING(a): triangles through node a.
            "TRIANGLECOUNTING" => match args.first() {
                None => Some(Value::Int(
                    self.legacy_ok(self.triangle_count_cached())? as i64
                )),
                Some(e) => {
                    let a = self.node_id(e, b, l)?;
                    let t =
                        self.with_full_view(|g, it| g.node_triangle_count_cancellable(a, it))?;
                    Some(Value::Int(t.unwrap_or(0) as i64))
                }
            },
            // CLUSTERINGCOEFF(): global transitivity;
            // CLUSTERINGCOEFF(a): local clustering coefficient of node a.
            "CLUSTERINGCOEFF" => match args.first() {
                None => Some(Value::Double(
                    self.legacy_ok(self.global_clustering_cached())?,
                )),
                Some(e) => {
                    let a = self.node_id(e, b, l)?;
                    let x = self.with_full_view(|g, it| {
                        g.local_clustering_coefficient_cancellable(a, it)
                    })?;
                    Some(Value::Double(x.unwrap_or(0.0)))
                }
            },
            // PPR(src, target): personalized-PageRank score of `target` when the
            // random walk restarts at `src`.
            "PPR" => {
                let src = self.node_id(args.first()?, b, l)?;
                let target = self.node_id(args.get(1)?, b, l)?;
                let ppr = self.legacy_ok(self.ppr_cached(src))?;
                Some(Value::Double(ppr.get(&target).copied().unwrap_or(0.0)))
            }
            // JACCARDSIMILARITY(a, b): Jaccard index of the two neighbour sets.
            "JACCARDSIMILARITY" => {
                let a = self.node_id(args.first()?, b, l)?;
                let c = self.node_id(args.get(1)?, b, l)?;
                let g = self.legacy_ok(self.graph_view())?;
                Some(Value::Double(g.jaccard_similarity(a, c).unwrap_or(0.0)))
            }
            // DEGREECORRELATION(): Newman degree assortativity of the graph.
            "DEGREECORRELATION" => Some(Value::Double(
                self.legacy_ok(self.degree_assortativity_cached())?,
            )),
            // DIAMETERESTIMATION(): double-sweep BFS diameter estimate.
            "DIAMETERESTIMATION" => {
                Some(Value::Int(self.legacy_ok(self.diameter_cached())? as i64))
            }

            // Every name in `builtins::BUILTINS` has an arm above (pinned by
            // the `every_table_builtin_has_an_engine_arm` test); this arm only
            // guards against the table and the dispatcher drifting apart.
            _ => None,
        }
    }

    /// gStore's `CONTAINALL(items, list [, sep])` / `CONTAINANY(items, list
    /// [, sep])` (upstream `TempResult::doComp`). A *list* is a literal typed
    /// `xsd:list` (`<http://www.w3.org/2001/XMLSchema#list>`) whose lexical
    /// form holds items separated by `sep` (default `","`); items are trimmed
    /// of spaces, and an empty last item is dropped (upstream `Util::split`).
    /// `items` is such a list, or any other term standing for the one item
    /// that is its lexical form (an IRI's IRI string). `list` must be a list.
    ///
    /// CONTAINALL is true iff every item of `items` occurs in `list`;
    /// CONTAINANY iff some item of `list` occurs in `items`. Items compare as
    /// strings. The result is an error (unbound) when `list` is not an
    /// `xsd:list`, or `sep` is not a non-empty simple string.
    ///
    /// Divergences from upstream, whose behaviour here is accidental:
    /// upstream only honours a one-character separator *literal* (any other
    /// third argument silently means `","`), and turns a non-list `items`
    /// term into an item by cutting the first and last character off its
    /// N-Triples form, which mangles language-tagged and typed literals
    /// (`"5"^^xsd:integer` becomes `5"^^<…#integer`); here the separator may
    /// be any non-empty string expression and the item is the lexical form.
    fn eval_contain(&self, any: bool, args: &[Expr], b: &Binding, l: &VarLayout) -> Option<Value> {
        let sep = match args.get(2) {
            None => ",".to_string(),
            Some(e) => match self.eval_value(e, b, l)? {
                Value::Str { value, lang: None } if !value.is_empty() => value,
                _ => return None,
            },
        };
        let first = self.eval_value(args.first()?, b, l)?;
        let items = match xsd_list_text(&first) {
            Some(text) => split_xsd_list(text, &sep),
            None => vec![first.lexical()],
        };
        let list_value = self.eval_value(args.get(1)?, b, l)?;
        let list = split_xsd_list(xsd_list_text(&list_value)?, &sep);
        Some(Value::Bool(if any {
            list.iter().any(|y| items.contains(y))
        } else {
            items.iter().all(|x| list.contains(x))
        }))
    }

    /// User-defined function fallback (gStore `pfnQuery`): a name that is not a
    /// SPARQL built-in is looked up in the registry before erroring. Arguments
    /// are evaluated to values first; if any errors/unbound the call yields
    /// `None`, like a built-in with a bad argument.
    fn eval_custom_function(
        &self,
        name: &str,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
    ) -> Option<Value> {
        let f = self.functions.get(name)?;
        let mut argv = Vec::with_capacity(args.len());
        for a in args {
            argv.push(self.eval_value(a, b, l)?);
        }
        f(&argv)
    }

    /// A user function called through its IRI: registered under the full IRI,
    /// else under the IRI's local name (`ex:double(…)` reaches a function
    /// registered as `"double"`).
    fn eval_iri_function(
        &self,
        iri: &str,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
    ) -> Option<Value> {
        let f = self.user_iri_function(iri)?;
        let mut argv = Vec::with_capacity(args.len());
        for a in args {
            argv.push(self.eval_value(a, b, l)?);
        }
        // A user function's term obeys the term rules of the built-ins:
        // an IRI with a character IRIREF excludes, or a language tag that
        // is no LANGTAG, is an error (review sparqlconf#11).
        f(&argv).filter(|v| match v {
            Value::Iri(s) => crate::model::term::is_valid_iriref(s),
            Value::Str { lang: Some(t), .. } => crate::model::term::is_valid_lang_tag(t),
            _ => true,
        })
    }

    /// Resolve a graph built-in node argument to its dictionary entity id.
    /// `None` when the term is not in the store (so it cannot be a graph node).
    fn node_id(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<u32> {
        let v = self.eval_value(e, b, l)?;
        self.dict.term_id(&value_to_term(&v))
    }

    /// The legacy GraphView algorithms' cancellation: this evaluator's flag.
    fn legacy_interrupt(&self) -> Interrupt<'_> {
        Interrupt::new(self.cancel.as_deref())
    }

    /// A legacy graph built-in's outcome: on an error (a cancel during the
    /// computation) the built-in is unbound and the error becomes the
    /// query's ([`check_cancel`](Self::check_cancel) reports it).
    fn legacy_ok<T>(&self, r: Result<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                let mut failed = self.failed.borrow_mut();
                if failed.is_none() {
                    *failed = Some(e);
                }
                None
            }
        }
    }

    /// Run `f` on the full view ([`graph_view`](Self::graph_view)) under
    /// this evaluator's cancellation (see [`legacy_ok`](Self::legacy_ok)).
    fn with_full_view<T>(
        &self,
        f: impl FnOnce(&GraphView, &mut Interrupt<'_>) -> Result<T>,
    ) -> Option<T> {
        let r = self
            .graph_view()
            .and_then(|g| f(&g, &mut self.legacy_interrupt()));
        self.legacy_ok(r)
    }

    /// The lazily-built, query-scoped *full* view backing the legacy graph
    /// built-ins that count literal objects as nodes: every triple of this
    /// evaluator's store, read one predicate at a time under the cancel
    /// flag. The CSR has no literal objects, so these keep their own
    /// per-query build (review analytics#4).
    fn graph_view(&self) -> Result<Rc<GraphView>> {
        if let Some(g) = self.graph_cache.borrow().as_ref() {
            return Ok(Rc::clone(g));
        }
        let preds = crate::dict::Space::Predicate.first_id()
            ..self.dict.id_limit(crate::dict::Space::Predicate);
        let g = Rc::new(GraphView::from_source_cancellable(
            self.store,
            preds,
            &mut self.legacy_interrupt(),
        )?);
        *self.graph_cache.borrow_mut() = Some(Rc::clone(&g));
        Ok(g)
    }

    /// The query-scoped *entity* view: [`GraphView::from_csr`] of the CSR the
    /// advanced graph functions use ([`gfun_csr`](Self::gfun_csr) — with a
    /// CSR provider the database's, cached per data version), so the
    /// literal-independent legacy built-ins never rescan the store.
    fn entity_view(&self) -> Result<Rc<GraphView>> {
        if let Some(g) = self.algo_cache.borrow().entity_view.clone() {
            return Ok(g);
        }
        let csr = self.gfun_csr()?;
        let g = Rc::new(GraphView::from_csr_cancellable(
            &csr,
            &mut self.legacy_interrupt(),
        )?);
        self.algo_cache.borrow_mut().entity_view = Some(Rc::clone(&g));
        Ok(g)
    }

    /// Whether `id` is a node of the full view — it is the subject or object
    /// of some triple — told from the entity view `ev` and two index probes,
    /// without building the full view.
    fn legacy_node_exists(&self, ev: &GraphView, id: u32) -> bool {
        ev.contains(id) || self.store.has_subject(id) || self.store.has_object(id)
    }

    /// The legacy shortest directed path `a ⇝ c` (`GraphView::shortest_path`
    /// of the full view). Between two entities on the entity view: a literal
    /// object has no out-edges, so it is never inside a path, and an entity
    /// without entity edges reaches nothing but itself — a node of the full
    /// view iff some triple names it.
    fn legacy_shortest_path(&self, a: u32, c: u32) -> Result<Option<Vec<u32>>> {
        let mut it = self.legacy_interrupt();
        if !(is_entity_id(a) && is_entity_id(c)) {
            return self.graph_view()?.shortest_path_cancellable(a, c, &mut it);
        }
        let ev = self.entity_view()?;
        if a == c {
            return Ok(self.legacy_node_exists(&ev, a).then(|| vec![a]));
        }
        ev.shortest_path_cancellable(a, c, &mut it)
    }

    /// The legacy `GraphView::khop_reachable(a, c, k)` (absent nodes →
    /// `false`), on the entity view between two entities (see
    /// [`legacy_shortest_path`](Self::legacy_shortest_path)).
    fn legacy_khop_reachable(&self, a: u32, c: u32, k: u32) -> Result<bool> {
        let mut it = self.legacy_interrupt();
        if !(is_entity_id(a) && is_entity_id(c)) {
            let g = self.graph_view()?;
            return Ok(g
                .khop_reachable_cancellable(a, c, k, &mut it)?
                .unwrap_or(false));
        }
        let ev = self.entity_view()?;
        if a == c {
            return Ok(self.legacy_node_exists(&ev, a));
        }
        Ok(ev
            .khop_reachable_cancellable(a, c, k, &mut it)?
            .unwrap_or(false))
    }

    /// The legacy `GraphView::count_shortest_paths(a, c)` (`None` when either
    /// is not a node of the full view), on the entity view between two
    /// entities (see [`legacy_shortest_path`](Self::legacy_shortest_path)).
    fn legacy_count_shortest_paths(&self, a: u32, c: u32) -> Result<Option<u64>> {
        let mut it = self.legacy_interrupt();
        if !(is_entity_id(a) && is_entity_id(c)) {
            return self
                .graph_view()?
                .count_shortest_paths_cancellable(a, c, &mut it);
        }
        let ev = self.entity_view()?;
        Ok(match ev.count_shortest_paths_cancellable(a, c, &mut it)? {
            Some(n) => Some(n),
            None => (self.legacy_node_exists(&ev, a) && self.legacy_node_exists(&ev, c))
                .then_some(u64::from(a == c)),
        })
    }

    // ---- memoized whole-graph analytics (computed once per query) ------------
    // Each computes its full-graph pass on first use and caches the result, so a
    // graph built-in inside a per-row FILTER/projection doesn't rerun it per row.

    /// Whether the graph has a cycle, once per query (literal objects are
    /// sinks, so the entity view decides it).
    fn has_cycle_cached(&self) -> Result<bool> {
        if let Some(v) = self.algo_cache.borrow().has_cycle {
            return Ok(v);
        }
        let v = self
            .entity_view()?
            .has_cycle_cancellable(&mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().has_cycle = Some(v);
        Ok(v)
    }
    fn wcc_cached(&self) -> Result<Rc<HashMap<u32, u32>>> {
        if let Some(r) = self.algo_cache.borrow().wcc.clone() {
            return Ok(r);
        }
        let r = Rc::new(
            self.graph_view()?
                .weakly_connected_components_cancellable(&mut self.legacy_interrupt())?
                .0,
        );
        self.algo_cache.borrow_mut().wcc = Some(Rc::clone(&r));
        Ok(r)
    }
    fn louvain_cached(&self) -> Result<Rc<HashMap<u32, usize>>> {
        if let Some(r) = self.algo_cache.borrow().louvain.clone() {
            return Ok(r);
        }
        let r = Rc::new(
            self.graph_view()?
                .louvain_cancellable(&mut self.legacy_interrupt())?,
        );
        self.algo_cache.borrow_mut().louvain = Some(Rc::clone(&r));
        Ok(r)
    }
    fn labelprop_cached(&self) -> Result<Rc<HashMap<u32, usize>>> {
        if let Some(r) = self.algo_cache.borrow().labelprop.clone() {
            return Ok(r);
        }
        let r = Rc::new(
            self.graph_view()?
                .label_propagation_cancellable(&mut self.legacy_interrupt())?,
        );
        self.algo_cache.borrow_mut().labelprop = Some(Rc::clone(&r));
        Ok(r)
    }
    fn betweenness_cached(&self) -> Result<Rc<HashMap<u32, f64>>> {
        if let Some(r) = self.algo_cache.borrow().betweenness.clone() {
            return Ok(r);
        }
        let r = Rc::new(
            self.graph_view()?
                .betweenness_centrality_cancellable(&mut self.legacy_interrupt())?,
        );
        self.algo_cache.borrow_mut().betweenness = Some(Rc::clone(&r));
        Ok(r)
    }
    /// One node's closeness (one BFS), memoized per node.
    fn closeness_cached(&self, id: u32) -> Result<Option<f64>> {
        if let Some(v) = self.algo_cache.borrow().closeness.get(&id) {
            return Ok(*v);
        }
        let v = self
            .graph_view()?
            .closeness_of_cancellable(id, &mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().closeness.insert(id, v);
        Ok(v)
    }
    fn ppr_cached(&self, src: u32) -> Result<Rc<HashMap<u32, f64>>> {
        if let Some(r) = self.algo_cache.borrow().ppr.get(&src).cloned() {
            return Ok(r);
        }
        let r = Rc::new(self.graph_view()?.personalized_pagerank_cancellable(
            &[src],
            0.85,
            100,
            1e-9,
            &mut self.legacy_interrupt(),
        )?);
        self.algo_cache.borrow_mut().ppr.insert(src, Rc::clone(&r));
        Ok(r)
    }
    fn degree_assortativity_cached(&self) -> Result<f64> {
        if let Some(v) = self.algo_cache.borrow().degree_assortativity {
            return Ok(v);
        }
        let v = self
            .graph_view()?
            .degree_assortativity_cancellable(&mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().degree_assortativity = Some(v);
        Ok(v)
    }
    fn diameter_cached(&self) -> Result<u32> {
        if let Some(v) = self.algo_cache.borrow().diameter {
            return Ok(v);
        }
        let v = self
            .graph_view()?
            .diameter_estimate_cancellable(&mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().diameter = Some(v);
        Ok(v)
    }
    fn global_clustering_cached(&self) -> Result<f64> {
        if let Some(v) = self.algo_cache.borrow().global_clustering {
            return Ok(v);
        }
        let v = self
            .graph_view()?
            .global_clustering_coefficient_cancellable(&mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().global_clustering = Some(v);
        Ok(v)
    }
    fn triangle_count_cached(&self) -> Result<u64> {
        if let Some(v) = self.algo_cache.borrow().triangle_count {
            return Ok(v);
        }
        let v = self
            .graph_view()?
            .triangle_count_cancellable(&mut self.legacy_interrupt())?;
        self.algo_cache.borrow_mut().triangle_count = Some(v);
        Ok(v)
    }

    /// Render a graph node's entity id back to its dictionary term string
    /// (`<iri>` / `"literal"`) for serialised set/path built-in results.
    fn node_label(&self, id: u32) -> String {
        self.resolve_string(Some(id), false).unwrap_or_default()
    }

    /// Serialise an entity-id list as space-separated term strings.
    fn serialize_nodes(&self, ids: &[u32]) -> String {
        ids.iter()
            .map(|&id| self.node_label(id))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Evaluate a SPARQL numeric argument into a hop budget: a negative value
    /// (e.g. `-1`) means "unbounded" (`u32::MAX`), mirroring `KHOPREACHABLE`.
    fn hop_arg(&self, e: &Expr, b: &Binding, l: &VarLayout) -> Option<u32> {
        let kf = self.eval_value(e, b, l)?.as_f64()?;
        Some(if kf < 0.0 { u32::MAX } else { kf as u32 })
    }

    /// Extract an integer field from an `xsd:dateTime` argument.
    fn datetime_field(
        &self,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
        f: impl Fn(&DateTimeParts) -> i64,
    ) -> Option<Value> {
        let p = parse_datetime_parts(&self.eval_value(args.first()?, b, l)?.lexical())?;
        Some(Value::Int(f(&p)))
    }

    /// Hash a simple literal (or xsd:string) to a lowercase-hex string
    /// literal; anything else — a language-tagged literal, a number, an IRI
    /// — is an error (§17.4.6, review sparqlconf#17).
    fn hash1(
        &self,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
        f: impl Fn(&str) -> String,
    ) -> Option<Value> {
        let s = simple_literal(self.eval_value(args.first()?, b, l)?)?;
        Some(Value::Str {
            value: f(&s),
            lang: None,
        })
    }

    /// `UCASE` / `LCASE`: map the lexical form, keeping a language tag
    /// (§17.4.3.5-6: `UCASE("foo"@en)` is `"FOO"@en`); the argument must
    /// be a string literal (review sparqlconf#17).
    fn str1(
        &self,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
        f: impl Fn(&str) -> String,
    ) -> Option<Value> {
        let (s, lang) = string_literal(self.eval_value(args.first()?, b, l)?)?;
        Some(Value::Str { value: f(&s), lang })
    }

    /// `STRBEFORE` / `STRAFTER` (§17.4.3.7-8): the part of the first
    /// argument before / after the first occurrence of the second, with the
    /// first argument's language tag; no occurrence gives the empty simple
    /// literal. Both must be string literals, argument-compatible
    /// (§17.4.3.1.2, review sparqlconf#17).
    fn str_split(&self, args: &[Expr], b: &Binding, l: &VarLayout, before: bool) -> Option<Value> {
        let (a, lang) = string_literal(self.eval_value(args.first()?, b, l)?)?;
        let (c, c_lang) = string_literal(self.eval_value(args.get(1)?, b, l)?)?;
        if !argument_compatible(lang.as_deref(), c_lang.as_deref()) {
            return None;
        }
        Some(match a.split_once(&c) {
            Some((head, tail)) => Value::Str {
                value: if before { head } else { tail }.to_string(),
                lang,
            },
            None => Value::Str {
                value: String::new(),
                lang: None,
            },
        })
    }

    /// `CONTAINS` / `STRSTARTS` / `STRENDS` (§17.4.3.9-11): two
    /// argument-compatible string literals (§17.4.3.1.2), else an error
    /// (review sparqlconf#17).
    fn str2_bool(
        &self,
        args: &[Expr],
        b: &Binding,
        l: &VarLayout,
        f: impl Fn(String, String) -> bool,
    ) -> Option<Value> {
        let (a, a_lang) = string_literal(self.eval_value(args.first()?, b, l)?)?;
        let (c, c_lang) = string_literal(self.eval_value(args.get(1)?, b, l)?)?;
        if !argument_compatible(a_lang.as_deref(), c_lang.as_deref()) {
            return None;
        }
        Some(Value::Bool(f(a, c)))
    }
}

/// Materialize a runtime [`Value`] as an RDF [`Term`].
fn value_to_term(v: &Value) -> Term {
    match v {
        Value::Iri(s) => Term::Iri(s.clone()),
        Value::Blank(s) => Term::Blank(s.clone()),
        Value::Int(i) => Term::typed_literal(i.to_string(), xsd::INTEGER),
        Value::BigInt(_) => Term::typed_literal(v.lexical(), xsd::INTEGER),
        Value::Decimal(_) => Term::typed_literal(v.lexical(), xsd::DECIMAL),
        Value::Float(_) => Term::typed_literal(v.lexical(), XSD_FLOAT),
        Value::Double(_) => Term::typed_literal(v.lexical(), xsd::DOUBLE),
        Value::Bool(bool_v) => Term::typed_literal(bool_v.to_string(), xsd::BOOLEAN),
        Value::Str { value, lang } => Term::Literal {
            value: value.clone(),
            datatype: None,
            lang: lang.clone(),
        },
        Value::Typed { value, datatype } => Term::Literal {
            value: value.clone(),
            datatype: Some(datatype.clone()),
            lang: None,
        },
    }
}

/// `xsd:date`, produced by the `xsd:date(…)` cast.
const XSD_DATE: &str = "http://www.w3.org/2001/XMLSchema#date";

/// An integer from an `xsd:integer` lexical (`i64`, else `i128`).
fn integer_value(lexical: &str) -> Option<Value> {
    match Value::from_term(&Term::typed_literal(lexical, xsd::INTEGER)) {
        v @ (Value::Int(_) | Value::BigInt(_)) => Some(v),
        _ => None,
    }
}

/// A decimal from an `xsd:decimal` lexical (`None` beyond its `i128` range).
fn decimal_value(lexical: &str) -> Option<Value> {
    match Value::from_term(&Term::typed_literal(lexical, xsd::DECIMAL)) {
        v @ Value::Decimal(_) => Some(v),
        _ => None,
    }
}

/// The integer part of a finite double (`None` for NaN / ±INF or beyond `i128`).
fn integer_from_f64(x: f64) -> Option<Value> {
    if !x.is_finite() {
        return None;
    }
    let t = x.trunc();
    if t.abs() < 9.0e18 {
        return Some(Value::Int(t as i64));
    }
    if t.abs() < 1.7e38 {
        return Some(Value::BigInt(t as i128));
    }
    None
}

/// What an XSD cast reads its argument as (SPARQL 1.1 §17.5, the rows of the
/// casting table).
enum CastSource<'v> {
    Iri(&'v str),
    Str(&'v str),
    Number(&'v Value),
    Float(f64),
    Bool(bool),
    DateTime(&'v str),
    Date(&'v str),
    /// A literal of another datatype: castable to `xsd:string` only.
    Other(&'v str),
}

/// The SPARQL 1.1 XSD constructor functions (§17.5): `xsd:string(?x)`,
/// `xsd:integer(?x)`, `xsd:decimal`, `xsd:double`, `xsd:float`,
/// `xsd:boolean`, `xsd:dateTime`, plus `xsd:date` (XPath casting rules).
/// `None` (an expression error: FILTER false, BIND/projection unbound) for a
/// cast the table forbids — blank nodes, language-tagged strings, IRIs to
/// anything but `xsd:string`, ill-typed literals, NaN/INF to an integer or
/// decimal, … — and for a string whose lexical form is invalid for the
/// target type.
fn xsd_cast(target: XsdCast, v: &Value) -> Option<Value> {
    // An ill-typed literal ("abc"^^xsd:integer, "300"^^xsd:byte,
    // "2020-13-01"^^xsd:date) has no value to cast.
    if v.is_ill_typed() {
        return None;
    }
    let src = match v {
        Value::Iri(s) => CastSource::Iri(s),
        Value::Blank(_) => return None,
        Value::Str { lang: Some(_), .. } => return None,
        Value::Str { value, lang: None } => CastSource::Str(value),
        Value::Int(_) | Value::BigInt(_) | Value::Decimal(_) | Value::Double(_) => {
            CastSource::Number(v)
        }
        Value::Float(x) => CastSource::Float(*x),
        Value::Bool(b) => CastSource::Bool(*b),
        Value::Typed { value, datatype } => match datatype.as_str() {
            XSD_DATETIME => CastSource::DateTime(value),
            XSD_DATE => CastSource::Date(value),
            _ => CastSource::Other(value),
        },
    };
    let string = |s: String| Value::Str {
        value: s,
        lang: None,
    };
    match target {
        XsdCast::String => Some(match src {
            CastSource::Iri(s) | CastSource::Str(s) | CastSource::Other(s) => string(s.into()),
            CastSource::DateTime(s) | CastSource::Date(s) => string(s.into()),
            CastSource::Number(n) => string(n.lexical()),
            CastSource::Float(x) => string(xsd_float_lexical(x)),
            CastSource::Bool(b) => string(b.to_string()),
        }),
        XsdCast::Integer => match src {
            CastSource::Str(s) => {
                let s = s.trim();
                is_integer_lexical(s).then(|| integer_value(s)).flatten()
            }
            CastSource::Number(n @ (Value::Int(_) | Value::BigInt(_))) => Some(n.clone()),
            CastSource::Number(Value::Decimal(d)) => {
                // Truncate toward zero: the integer part of the lexical form.
                let lex = Value::Decimal(*d).lexical();
                let int = lex.split('.').next().unwrap_or("0");
                integer_value(if int == "-0" || int == "-" { "0" } else { int })
            }
            CastSource::Number(n) => integer_from_f64(n.as_f64()?),
            CastSource::Float(x) => integer_from_f64(x),
            CastSource::Bool(b) => Some(Value::Int(b as i64)),
            _ => None,
        },
        XsdCast::Decimal => match src {
            CastSource::Str(s) => {
                let s = s.trim();
                is_decimal_lexical(s).then(|| decimal_value(s)).flatten()
            }
            CastSource::Number(Value::Decimal(d)) => Some(Value::Decimal(*d)),
            CastSource::Number(n @ (Value::Int(_) | Value::BigInt(_))) => {
                decimal_value(&n.lexical())
            }
            CastSource::Number(n) => {
                let x = n.as_f64()?;
                // Rust prints a finite f64 positionally (never with an
                // exponent), the shortest digits that round-trip.
                x.is_finite()
                    .then(|| decimal_value(&x.to_string()))
                    .flatten()
            }
            CastSource::Float(x) => {
                let f = x as f32;
                f.is_finite()
                    .then(|| decimal_value(&f.to_string()))
                    .flatten()
            }
            CastSource::Bool(b) => decimal_value(if b { "1.0" } else { "0.0" }),
            _ => None,
        },
        XsdCast::Double | XsdCast::Float => {
            let x = match src {
                CastSource::Str(s) => parse_xsd_double(s)?,
                CastSource::Number(n) => n.as_f64()?,
                CastSource::Float(x) => x,
                CastSource::Bool(b) => f64::from(u8::from(b)),
                _ => return None,
            };
            Some(match target {
                XsdCast::Float => Value::Float(to_f32_precision(x)),
                _ => Value::Double(x),
            })
        }
        XsdCast::Boolean => match src {
            CastSource::Str(s) => match s.trim() {
                "true" | "1" => Some(Value::Bool(true)),
                "false" | "0" => Some(Value::Bool(false)),
                _ => None,
            },
            CastSource::Number(n) => {
                let x = n.as_f64()?;
                Some(Value::Bool(x != 0.0 && !x.is_nan()))
            }
            CastSource::Float(x) => Some(Value::Bool(x != 0.0 && !x.is_nan())),
            CastSource::Bool(b) => Some(Value::Bool(b)),
            _ => None,
        },
        XsdCast::DateTime => {
            let lexical = match src {
                CastSource::Str(s) | CastSource::DateTime(s) => {
                    let s = s.trim();
                    (s.contains('T') && parse_datetime_parts(s).is_some()).then(|| s.to_string())?
                }
                // xs:date → xs:dateTime: midnight, same timezone (XPath).
                CastSource::Date(s) => {
                    let s = s.trim();
                    if s.contains('T') || parse_datetime_parts(s).is_none() {
                        return None;
                    }
                    let (date, tz) = split_date_tz(s);
                    format!("{date}T00:00:00{tz}")
                }
                _ => return None,
            };
            Some(Value::Typed {
                value: lexical,
                datatype: XSD_DATETIME.into(),
            })
        }
        XsdCast::Date => {
            let lexical = match src {
                CastSource::Str(s) | CastSource::Date(s) => {
                    let s = s.trim();
                    (!s.contains('T') && parse_datetime_parts(s).is_some())
                        .then(|| s.to_string())?
                }
                // xs:dateTime → xs:date: the date part, same timezone.
                CastSource::DateTime(s) => {
                    let s = s.trim();
                    parse_datetime_parts(s)?;
                    let (date_time, tz) = split_date_tz(s);
                    let date = date_time.split('T').next()?;
                    format!("{date}{tz}")
                }
                _ => return None,
            };
            Some(Value::Typed {
                value: lexical,
                datatype: XSD_DATE.into(),
            })
        }
    }
}

/// Split a valid `xsd:date` / `xsd:dateTime` lexical into the part before
/// its timezone and the timezone (`Z`, `±hh:mm`, or empty).
fn split_date_tz(s: &str) -> (&str, &str) {
    if let Some(body) = s.strip_suffix('Z') {
        return (body, "Z");
    }
    // A `±hh:mm` zone is the last six characters. Without a zone those end
    // in `-MM-DD` (a date: `:` missing) or `mm:ss` / fractional digits (a
    // dateTime: no leading sign), so the shape test cannot misfire.
    if let Some(at) = s.len().checked_sub(6).filter(|&at| s.is_char_boundary(at)) {
        let (body, tz) = s.split_at(at);
        if tz.starts_with(['+', '-']) && tz.as_bytes()[3] == b':' {
            return (body, tz);
        }
    }
    (s, "")
}

/// A string-literal argument of a string function — SPARQL 1.1 §17.4.3.1.1:
/// a simple literal, an `xsd:string` (the same term under RDF 1.1) or a
/// language-tagged literal — as its lexical form and language tag. Any
/// other term (an IRI, a blank node, a number, another typed literal) is
/// `None`: an error, which leaves a SELECT expression unbound and fails a
/// FILTER (review sparqlconf#17: `STRLEN(1)`, `CONCAT("a", 1)` and
/// `REGEX(<iri>, "x")` used to read the term's lexical form).
///
/// The one check `STRLEN`, `SUBSTR`, `UCASE`, `LCASE`, `STRSTARTS`,
/// `STRENDS`, `CONTAINS`, `STRBEFORE`, `STRAFTER`, `CONCAT`, `REGEX` and
/// `REPLACE` apply to their string arguments ([`simple_literal`] for the
/// ones the spec types as simple literals). Still lenient, documented:
/// `ENCODE_FOR_URI`, `LANGMATCHES`, `STRDT` and the gStore extensions
/// (`CONTAINALL`, `CONTAINANY`, `SIMILARITY`) read any term's lexical
/// form, and `SUBSTR`'s positions take any numeric, not only `xsd:integer`.
fn string_literal(v: Value) -> Option<(String, Option<String>)> {
    match v {
        Value::Str { value, lang } => Some((value, lang)),
        _ => None,
    }
}

/// A simple-literal argument (or `xsd:string`, the same term): the regular
/// expression, flags and replacement of `REGEX` / `REPLACE`, both arguments
/// of `STRLANG` and the input of the hash functions (SPARQL 1.1 §17.4.2.11,
/// §17.4.3.14-15, §17.4.6). A language-tagged literal or any other term is
/// `None`, an error (review sparqlconf#17).
fn simple_literal(v: Value) -> Option<String> {
    match v {
        Value::Str { value, lang: None } => Some(value),
        _ => None,
    }
}

/// SPARQL 1.1 §17.4.3.1.2 Argument Compatibility Rules, on the language
/// tags of two string literals: both untagged, both tagged with the same
/// tag (compared case-insensitively, as RDF 1.1 does), or the first tagged
/// and the second untagged — `CONTAINS("abc"@en, "b"@cy)` and
/// `STRBEFORE("abc", "b"@en)` are errors.
fn argument_compatible(first: Option<&str>, second: Option<&str>) -> bool {
    match (first, second) {
        (_, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, Some(_)) => false,
    }
}

/// Percent-encode a string for `ENCODE_FOR_URI`: every byte except the URI
/// unreserved set (`A-Z a-z 0-9 - _ . ~`) becomes `%XX` (uppercase hex).
fn encode_for_uri(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &byte in s.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// RFC 4647 basic language-range matching for `LANGMATCHES`. Range `"*"` matches
/// any non-empty tag; otherwise a case-insensitive equality or `range-` prefix.
fn lang_matches(tag: &str, range: &str) -> bool {
    if range == "*" {
        return !tag.is_empty();
    }
    if tag.eq_ignore_ascii_case(range) {
        return true;
    }
    let tag = tag.to_ascii_lowercase();
    let range = range.to_ascii_lowercase();
    tag.starts_with(&format!("{range}-"))
}

/// Format a timezone offset (seconds east of UTC) as `±HH:MM` for `TZ`.
fn format_tz(off: i64) -> String {
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    format!("{}{:02}:{:02}", sign, a / 3600, (a % 3600) / 60)
}

/// Format a timezone offset (seconds east of UTC) as an `xsd:dayTimeDuration`
/// lexical (`PT0S`, `-PT5H`, `PT1H30M`, …) for `TIMEZONE`.
fn day_time_duration(off: i64) -> String {
    if off == 0 {
        return "PT0S".to_string();
    }
    let sign = if off < 0 { "-" } else { "" };
    let a = off.abs();
    let (h, m) = (a / 3600, (a % 3600) / 60);
    let mut s = format!("{sign}PT");
    if h > 0 {
        s.push_str(&format!("{h}H"));
    }
    if m > 0 {
        s.push_str(&format!("{m}M"));
    }
    s
}

/// Current wall-clock time as whole seconds since the Unix epoch (UTC).
fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A double in `[0, 1)` from 64 random bits, for `RAND()`: the top 53 bits
/// as the significand, so every value is equally likely.
fn unit_interval(bits: u64) -> f64 {
    (bits >> 11) as f64 / ((1u64 << 53) as f64)
}

/// A version-4 UUID (RFC 9562 §5.4) from 16 random bytes, in its canonical
/// lower-case text form, for `UUID()` / `STRUUID()`.
fn format_uuid(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    let mut out = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Jaro string similarity in `[0, 1]` over Unicode scalar values, with
/// `TempResult::doSimilarity`'s equal/empty/substring short-cuts but textbook
/// transposition counting, in `f64`: the string mode of the legacy
/// `rs:SIMILARITY`. The bare `SIMILARITY` uses the exact upstream port,
/// [`crate::analytics::gfun::metrics::jaro_similarity`].
fn jaro_similarity(s: &str, t: &str) -> f64 {
    if s == t {
        return 1.0;
    }
    let sb: Vec<char> = s.chars().collect();
    let tb: Vec<char> = t.chars().collect();
    let (s_len, t_len) = (sb.len(), tb.len());
    if s_len == 0 || t_len == 0 {
        return 0.0;
    }
    if s_len < t_len {
        return jaro_similarity(t, s); // keep `s` the longer string
    }
    if s.contains(t) {
        return (t_len as f64 / s_len as f64 + 2.0) / 3.0;
    }
    let match_dist = t_len as i64 / 2 - 1; // gStore's window: floor(t_len/2) - 1
    let mut s_match = vec![false; s_len];
    let mut t_match = vec![false; t_len];
    let mut m = 0usize;
    for (i, &sc) in sb.iter().enumerate() {
        let lo = (i as i64 - match_dist).max(0) as usize;
        let hi = ((i as i64 + match_dist).min(t_len as i64 - 1)).max(-1);
        if hi < 0 {
            continue;
        }
        for j in lo..=(hi as usize) {
            if !t_match[j] && sc == tb[j] {
                s_match[i] = true;
                t_match[j] = true;
                m += 1;
                break;
            }
        }
    }
    if m == 0 {
        return 0.0;
    }
    let mut k = 0usize;
    let mut trans = 0usize;
    for (i, &matched) in s_match.iter().enumerate() {
        if matched {
            while k < t_len && !t_match[k] {
                k += 1;
            }
            if k < t_len {
                if sb[i] != tb[k] {
                    trans += 1;
                }
                k += 1;
            }
        }
    }
    let trans = (trans / 2) as f64;
    let m = m as f64;
    (m / s_len as f64 + m / t_len as f64 + (m - trans) / m) / 3.0
}

/// Compare two values with a SPARQL relational operator.
fn compare_values(op: CompareOp, a: &Value, b: &Value) -> Option<bool> {
    match op {
        CompareOp::Eq => a.sparql_eq(b),
        CompareOp::Ne => a.sparql_eq(b).map(|v| !v),
        CompareOp::Lt => a.sparql_cmp(b).map(|o| o.is_lt()),
        CompareOp::Gt => a.sparql_cmp(b).map(|o| o.is_gt()),
        CompareOp::Le => a.sparql_cmp(b).map(|o| o.is_le()),
        CompareOp::Ge => a.sparql_cmp(b).map(|o| o.is_ge()),
    }
}

/// gStore's list datatype, used by `CONTAINALL` / `CONTAINANY`.
const XSD_LIST: &str = "http://www.w3.org/2001/XMLSchema#list";

/// The lexical form of an `xsd:list` literal, if `v` is one.
fn xsd_list_text(v: &Value) -> Option<&str> {
    match v {
        Value::Typed { value, datatype } if datatype == XSD_LIST => Some(value),
        _ => None,
    }
}

/// Split an `xsd:list` lexical form as upstream's `Util::split` does: items
/// are separated by `sep` and trimmed of spaces; an empty last item (so also
/// the only item of an empty list) is dropped, empty inner items are kept.
fn split_xsd_list(text: &str, sep: &str) -> Vec<String> {
    let mut items: Vec<String> = text
        .split(sep)
        .map(|t| t.trim_matches(' ').to_string())
        .collect();
    if items.last().is_some_and(String::is_empty) {
        items.pop();
    }
    items
}

/// `lhs IN (list…)` / `lhs NOT IN (list…)` (SPARQL 1.1 §17.4.1.9-10), with
/// `eval` evaluating an operand (`None` = error/unbound). The test is `=`
/// ([`Value::sparql_eq`]: value equality where the operator mapping defines
/// it, else RDFterm-equal, so `2 IN (<http://ex/iri>, 2.0)` is true and
/// `2 IN ("2")` a type error) on each list member in turn: IN is true as soon as one member is equal; an
/// error in some comparison makes the result an error unless a later or
/// earlier member is equal (`2 IN (1/0, 2)` is true, `2 IN (3, 1/0)` an
/// error); otherwise it is false. NOT IN is the negation under the same error
/// rule. An empty list gives false (true for NOT IN) whatever the left-hand
/// side, as the spec's expansion into a `||`/`&&` chain of zero comparisons
/// does; otherwise an error in the left-hand side is an error. Members are
/// evaluated lazily, left to right, stopping at the first equal one.
fn eval_in(
    lhs: &Expr,
    list: &[Expr],
    negated: bool,
    eval: impl Fn(&Expr) -> Option<Value>,
) -> Option<Value> {
    if list.is_empty() {
        return Some(Value::Bool(negated));
    }
    let x = eval(lhs)?;
    let mut error = false;
    for e in list {
        match eval(e).and_then(|y| x.sparql_eq(&y)) {
            Some(true) => return Some(Value::Bool(!negated)),
            Some(false) => {}
            None => error = true,
        }
    }
    if error {
        None
    } else {
        Some(Value::Bool(negated))
    }
}

/// Sum numeric values (integer-preserving until a double appears).
fn sum_values(vals: &[Value]) -> Value {
    sum_numeric(vals).0
}

/// The sum of the numeric values of `vals` and how many were added.
/// Accumulates through the numeric tower so decimals and big integers are
/// summed exactly (not silently skipped) and any double promotes the result.
/// Non-numeric values are not summable and are skipped (an extension:
/// SPARQL makes `SUM` / `AVG` an error there), and so is a value whose
/// addition fails; `AVG` divides by the count (review query#7: it divided
/// by the number of all values, skipped ones included).
fn sum_numeric(vals: &[Value]) -> (Value, usize) {
    let mut acc = Value::Int(0);
    let mut n = 0;
    for v in vals {
        if v.is_numeric() {
            if let Some(next) = acc.arith(ArithOp::Add, v) {
                acc = next;
                n += 1;
            }
        }
    }
    (acc, n)
}

/// One value an aggregate collects (see [`Evaluator::eval_aggregate`]): the
/// id a variable is bound to, or the term an expression evaluates to. Two
/// are equal when they are the same RDF term (`DISTINCT`).
#[derive(Debug, PartialEq, Eq, Hash)]
enum AggTerm {
    Id(u32),
    Term(Term),
}

/// How a variable of a trailing `VALUES` block meets an aggregate query's
/// group rows ([`Evaluator::eval_aggregation`]).
#[derive(Debug, Clone, Copy)]
enum ValuesCol {
    /// A GROUP BY or projected variable: the VALUES term must equal the
    /// row's (an unbound column takes it).
    Match(usize),
    /// A SELECT expression alias: matched like `Match`, once the expressions
    /// are computed.
    Alias(usize),
    /// Out of scope after grouping: the VALUES term binds the column.
    Bind(usize),
}

/// The hidden group-row variable holding the `i`-th lifted aggregate of an
/// aggregate query (`.` cannot occur in a SPARQL variable name, so it never
/// clashes with a query variable).
fn agg_var(i: usize) -> String {
    format!(".agg{i}")
}

/// SPARQL 1.1 §18.2.4.1: `e` with every aggregate replaced by the variable
/// of its group-row column ([`agg_var`]); new aggregates are appended to
/// `aggs` (an aggregate already there — the same call written twice — reuses
/// its column). An aggregate's own argument is left as is.
fn lift_aggregates(e: &Expr, aggs: &mut Vec<Expr>) -> Expr {
    let mut lift = |x: &Expr| lift_aggregates(x, aggs);
    match e {
        Expr::Aggregate { .. } => {
            let i = match aggs.iter().position(|a| a == e) {
                Some(i) => i,
                None => {
                    aggs.push(e.clone());
                    aggs.len() - 1
                }
            };
            Expr::Var(agg_var(i))
        }
        Expr::Or(a, b) => Expr::Or(Box::new(lift(a)), Box::new(lift(b))),
        Expr::And(a, b) => Expr::And(Box::new(lift(a)), Box::new(lift(b))),
        Expr::Compare(op, a, b) => Expr::Compare(*op, Box::new(lift(a)), Box::new(lift(b))),
        Expr::Arith(op, a, b) => Expr::Arith(*op, Box::new(lift(a)), Box::new(lift(b))),
        Expr::Not(a) => Expr::Not(Box::new(lift(a))),
        Expr::Unary(op, a) => Expr::Unary(*op, Box::new(lift(a))),
        Expr::Builtin(name, args) => Expr::Builtin(name.clone(), args.iter().map(lift).collect()),
        Expr::IriCall { iri, args } => Expr::IriCall {
            iri: iri.clone(),
            args: args.iter().map(lift).collect(),
        },
        Expr::In {
            expr,
            list,
            negated,
        } => Expr::In {
            expr: Box::new(lift(expr)),
            list: list.iter().map(lift).collect(),
            negated: *negated,
        },
        Expr::Var(_)
        | Expr::Const(_)
        | Expr::Exists(_, _)
        | Expr::GraphFn { .. }
        | Expr::Pfn { .. } => e.clone(),
    }
}

/// The layout of an aggregate query's group rows: the WHERE `layout` plus
/// one hidden column per lifted aggregate ([`agg_var`]).
fn group_layout(layout: &VarLayout, n_aggs: usize) -> VarLayout {
    let mut names = layout.names.clone();
    let mut is_pred = layout.is_pred.clone();
    for i in 0..n_aggs {
        names.push(agg_var(i));
        is_pred.push(false);
    }
    VarLayout::from_vars(names, is_pred)
}

/// Does a projection contain any aggregate (⇒ grouping evaluation)?
fn projection_has_aggregate(p: &Projection) -> bool {
    match p {
        Projection::All => false,
        Projection::Items(items) => items
            .iter()
            .any(|it| matches!(it, SelectItem::Expr(e, _) if expr_has_aggregate(e))),
    }
}

fn expr_has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Or(a, b) | Expr::And(a, b) | Expr::Arith(_, a, b) | Expr::Compare(_, a, b) => {
            expr_has_aggregate(a) || expr_has_aggregate(b)
        }
        Expr::Not(a) | Expr::Unary(_, a) => expr_has_aggregate(a),
        Expr::Builtin(_, args) | Expr::IriCall { args, .. } => args.iter().any(expr_has_aggregate),
        Expr::In { expr, list, .. } => {
            expr_has_aggregate(expr) || list.iter().any(expr_has_aggregate)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// advanced graph functions: projection shape
// ---------------------------------------------------------------------------

/// A function only evaluated as a whole SELECT projection: an upstream
/// advanced graph function, or a `PFN.name({…})` call, which upstream
/// evaluates the same way (one row per the shape rules, its arguments
/// gathered over all solutions — see the module docs).
enum ProjCall {
    Graph(GCall),
    Pfn { name: String, json: String },
}

impl ProjCall {
    /// The call's name, for messages.
    fn label(&self) -> String {
        match self {
            ProjCall::Graph(c) => c.kind.name().to_string(),
            ProjCall::Pfn { name, .. } => format!("PFN.{name}"),
        }
    }
}

/// A SELECT projection item `(f(…) AS ?alias)` whose expression is an
/// upstream advanced graph function or a PFN call.
struct GraphFnItem {
    call: ProjCall,
    alias: String,
}

/// The advanced graph functions and PFN calls projected by `q`, in
/// projection order.
fn graph_fn_items(q: &SelectQuery) -> Result<Vec<GraphFnItem>> {
    let Projection::Items(items) = &q.projection else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .filter_map(|it| match it {
            SelectItem::Expr(Expr::GraphFn { func, args }, alias) => {
                Some(GCall::from_ast(*func, args).map(|call| GraphFnItem {
                    call: ProjCall::Graph(call),
                    alias: alias.clone(),
                }))
            }
            SelectItem::Expr(Expr::Pfn { name, json }, alias) => Some(Ok(GraphFnItem {
                call: ProjCall::Pfn {
                    name: name.clone(),
                    json: json.clone(),
                },
                alias: alias.clone(),
            })),
            _ => None,
        })
        .collect()
}

/// The size of upstream's projection list for `q`: the projected items plus
/// every ORDER BY variable that is not projected (upstream appends those to
/// `proj`, GE:1418-1437, and the row shape of a graph function depends on
/// whether `proj` has a single entry).
fn upstream_projection_len(q: &SelectQuery) -> usize {
    let projected = q.result_vars();
    let mut extra: Vec<String> = Vec::new();
    for o in &q.order_by {
        let mut vars = Vec::new();
        expr_vars(&o.expr, &mut vars);
        for v in vars {
            if !projected.contains(&v) && !extra.contains(&v) {
                extra.push(v);
            }
        }
    }
    projected.len() + extra.len()
}

/// The variables an expression mentions (not those of nested patterns).
fn expr_vars(e: &Expr, out: &mut Vec<String>) {
    each_expr_var(e, &mut |v| out.push(v.to_owned()));
}

/// Calls `f` with each variable [`expr_vars`] collects, in its order,
/// without copying the names.
fn each_expr_var(e: &Expr, f: &mut dyn FnMut(&str)) {
    match e {
        Expr::Var(v) => f(v),
        Expr::Const(_) | Expr::Exists(_, _) | Expr::Pfn { .. } => {}
        Expr::Or(a, b) | Expr::And(a, b) | Expr::Compare(_, a, b) | Expr::Arith(_, a, b) => {
            each_expr_var(a, f);
            each_expr_var(b, f);
        }
        Expr::Not(a) | Expr::Unary(_, a) => each_expr_var(a, f),
        Expr::Builtin(_, args) | Expr::IriCall { args, .. } => {
            args.iter().for_each(|a| each_expr_var(a, f))
        }
        Expr::In { expr, list, .. } => {
            each_expr_var(expr, f);
            list.iter().for_each(|a| each_expr_var(a, f));
        }
        Expr::Aggregate { arg, .. } => {
            if let Some(a) = arg {
                each_expr_var(a, f);
            }
        }
        Expr::GraphFn { args, .. } => {
            for a in args {
                if let GArg::Node(VarOrIri::Var(v)) = a {
                    f(v);
                }
            }
        }
    }
}

/// `WHERE {}`: upstream evaluates it to no rows at all (its result table is
/// created empty, GE:1390-1394), where SPARQL has one empty solution.
fn pattern_is_trivially_empty(gp: &GraphPattern) -> bool {
    match gp {
        GraphPattern::Empty => true,
        GraphPattern::Bgp(tps) => tps.is_empty(),
        _ => false,
    }
}

/// Upstream's `singleBGP` (QueryParser.cpp:1033-1034): the WHERE clause is
/// triple patterns only — no FILTER, OPTIONAL, UNION, BIND, VALUES, MINUS,
/// property path, … — which enables its LIMIT pushdown. (The parser folds
/// a bare nested group `{ { … } }` of triple patterns into one BGP, so that
/// counts here too; upstream would not push its LIMIT down.)
fn pattern_is_single_bgp(gp: &GraphPattern) -> bool {
    matches!(gp, GraphPattern::Bgp(tps) if !tps.is_empty())
}

/// The variables `gp` binds only through `BIND` (no triple, path, VALUES,
/// sub-SELECT or `GRAPH ?g` binds them too). Upstream always stores a BIND
/// result in a string column (`TempResult::doBind`, TempResult.cpp:1566),
/// which a graph function rejects as a vertex, whether or not the value is
/// a stored term.
fn bind_only_vars(gp: &GraphPattern) -> HashSet<String> {
    fn walk(gp: &GraphPattern, binds: &mut Vec<String>, other: &mut Vec<String>) {
        match gp {
            GraphPattern::Extend(inner, v, _) => {
                walk(inner, binds, other);
                binds.push(v.clone());
            }
            GraphPattern::Join(a, b)
            | GraphPattern::Union(a, b)
            | GraphPattern::Minus(a, b)
            | GraphPattern::LeftJoin(a, b, _) => {
                walk(a, binds, other);
                walk(b, binds, other);
            }
            GraphPattern::Filter(_, inner) | GraphPattern::Service { pattern: inner, .. } => {
                walk(inner, binds, other)
            }
            GraphPattern::Graph(g, inner) => {
                if let GraphTerm::Var(v) = g {
                    other.push(v.clone());
                }
                walk(inner, binds, other);
            }
            GraphPattern::Empty
            | GraphPattern::Bgp(_)
            | GraphPattern::Path(_)
            | GraphPattern::Values(_, _)
            | GraphPattern::SubSelect(_) => gp.collect_vars(other),
        }
    }
    let (mut binds, mut other) = (Vec::new(), Vec::new());
    walk(gp, &mut binds, &mut other);
    binds.into_iter().filter(|v| !other.contains(v)).collect()
}

// ---------------------------------------------------------------------------
// call validation (before evaluation)
// ---------------------------------------------------------------------------

/// The `xsd:` namespace of the SPARQL 1.1 constructor (cast) functions.
const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";

/// The target of an XSD constructor function call, `xsd:integer(?x)` & co.
/// (SPARQL 1.1 §17.5, plus `xsd:date`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum XsdCast {
    String,
    Integer,
    Decimal,
    Double,
    Float,
    Boolean,
    DateTime,
    Date,
}

impl XsdCast {
    /// The cast an IRI function call names, if any (XSD local names are
    /// case-sensitive).
    fn from_iri(iri: &str) -> Option<XsdCast> {
        Some(match iri.strip_prefix(XSD_NS)? {
            "string" => XsdCast::String,
            "integer" => XsdCast::Integer,
            "decimal" => XsdCast::Decimal,
            "double" => XsdCast::Double,
            "float" => XsdCast::Float,
            "boolean" => XsdCast::Boolean,
            "dateTime" => XsdCast::DateTime,
            "date" => XsdCast::Date,
            _ => return None,
        })
    }
}

/// The local name of a function IRI (after the last `#`, `/` or `:`), for
/// looking up user functions registered under a bare name.
fn iri_local_name(iri: &str) -> &str {
    iri.rsplit(['#', '/', ':']).next().unwrap_or(iri)
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Reject, before evaluation, the calls this engine cannot evaluate, so
    /// the query fails with a clear message instead of silently yielding
    /// unbound values:
    ///
    /// * an upstream advanced graph function anywhere but as the whole
    ///   expression of a SELECT projection (upstream gStore parses
    ///   `simpleCycleBoolean`/`cycleBoolean`/`shortestPathLen`/`kHopReachable`
    ///   inside FILTER — QueryParser.cpp:866-930 — but `TempResult::doComp`
    ///   has no case for them, so they never evaluate there);
    /// * an advanced function whose arguments do not fit its signature (the
    ///   parser never produces one, but an AST may be built by hand);
    /// * `PFN.name({…})` (personalised functions arrive in a later phase);
    /// * an IRI function call that is neither an XSD cast, nor a legacy `rs:`
    ///   function, nor a user function registered under its IRI or its local
    ///   name.
    fn check_calls(&self, q: &Query) -> Result<()> {
        match q {
            Query::Select(s) => self.check_select_calls(s),
            Query::Ask(a) => self.check_pattern_calls(&a.pattern),
            Query::Construct(c) => {
                self.check_pattern_calls(&c.pattern)?;
                c.order_by
                    .iter()
                    .try_for_each(|o| self.check_expr_calls(&o.expr))
            }
            Query::Describe(d) => match &d.pattern {
                Some(p) => self.check_pattern_calls(p),
                None => Ok(()),
            },
            Query::Update(ops) => self.check_update_calls(ops),
        }
    }

    /// The same checks for every `WHERE` clause of an UPDATE request. They
    /// only read the request and the function registry, so
    /// [`Database`](crate::Database) runs them before the first operation:
    /// a statically invalid request is rejected as a whole, with nothing
    /// applied.
    pub fn check_update_calls(&self, ops: &[UpdateOp]) -> Result<()> {
        ops.iter().try_for_each(|op| match op {
            UpdateOp::Modify { pattern, .. } => self.check_pattern_calls(pattern),
            _ => Ok(()),
        })
    }

    fn check_select_calls(&self, s: &SelectQuery) -> Result<()> {
        if let Projection::Items(items) = &s.projection {
            for it in items {
                match it {
                    // The one place an advanced function evaluates.
                    SelectItem::Expr(Expr::GraphFn { func, args }, _) => {
                        GCall::from_ast(*func, args)?;
                    }
                    // So does a PFN call; its argument must be a JSON object.
                    SelectItem::Expr(Expr::Pfn { name, json }, _) => {
                        crate::pfn::call::parse_args(name, json)?;
                    }
                    SelectItem::Expr(e, _) => self.check_expr_calls(e)?,
                    SelectItem::Var(_) => {}
                }
            }
        }
        self.check_pattern_calls(&s.pattern)?;
        for e in s.group_by.iter().chain(&s.having) {
            self.check_expr_calls(e)?;
        }
        s.order_by
            .iter()
            .try_for_each(|o| self.check_expr_calls(&o.expr))
    }

    fn check_pattern_calls(&self, gp: &GraphPattern) -> Result<()> {
        match gp {
            GraphPattern::Empty
            | GraphPattern::Bgp(_)
            | GraphPattern::Path(_)
            | GraphPattern::Values(_, _) => Ok(()),
            GraphPattern::Join(a, b) | GraphPattern::Union(a, b) | GraphPattern::Minus(a, b) => {
                self.check_pattern_calls(a)?;
                self.check_pattern_calls(b)
            }
            GraphPattern::LeftJoin(a, b, fs) => {
                self.check_pattern_calls(a)?;
                self.check_pattern_calls(b)?;
                fs.iter().try_for_each(|e| self.check_expr_calls(e))
            }
            GraphPattern::Filter(fs, inner) => {
                fs.iter().try_for_each(|e| self.check_expr_calls(e))?;
                self.check_pattern_calls(inner)
            }
            GraphPattern::Extend(inner, _, e) => {
                self.check_pattern_calls(inner)?;
                self.check_expr_calls(e)
            }
            GraphPattern::SubSelect(sq) => self.check_select_calls(sq),
            GraphPattern::Graph(_, inner) => self.check_pattern_calls(inner),
            GraphPattern::Service { pattern, .. } => self.check_pattern_calls(pattern),
        }
    }

    fn check_expr_calls(&self, e: &Expr) -> Result<()> {
        match e {
            Expr::GraphFn { func, .. } => {
                let name = func.name();
                let mut msg = format!(
                    "{name}(…) is only evaluated as the whole expression of a SELECT \
                     projection, e.g. SELECT ({name}(…) AS ?v); upstream gStore parses it \
                     inside FILTER but never evaluates it there"
                );
                if rs_function_name(&format!("{RS_NAMESPACE}{}", func.keyword())).is_some() {
                    msg.push_str(&format!(
                        "; the legacy gstore-rust function rs:{}(…) works anywhere",
                        func.keyword()
                    ));
                }
                Err(GStoreError::Query(msg))
            }
            Expr::Pfn { name, .. } => Err(GStoreError::Query(format!(
                "PFN.{name}(…) is only evaluated as the whole expression of a SELECT \
                 projection, e.g. SELECT (PFN.{name}({{…}}) AS ?v)"
            ))),
            Expr::IriCall { iri, args } => {
                self.check_iri_call(iri, args.len())?;
                args.iter().try_for_each(|a| self.check_expr_calls(a))
            }
            Expr::Var(_) | Expr::Const(_) => Ok(()),
            Expr::Or(a, b) | Expr::And(a, b) | Expr::Compare(_, a, b) | Expr::Arith(_, a, b) => {
                self.check_expr_calls(a)?;
                self.check_expr_calls(b)
            }
            Expr::Not(a) | Expr::Unary(_, a) => self.check_expr_calls(a),
            Expr::Builtin(_, args) => args.iter().try_for_each(|a| self.check_expr_calls(a)),
            Expr::In { expr, list, .. } => {
                self.check_expr_calls(expr)?;
                list.iter().try_for_each(|a| self.check_expr_calls(a))
            }
            Expr::Exists(_, p) => self.check_pattern_calls(p),
            Expr::Aggregate { arg, .. } => match arg {
                Some(a) => self.check_expr_calls(a),
                None => Ok(()),
            },
        }
    }

    /// An IRI function call must name an `rs:` legacy function (the parser
    /// checked name and arity), a one-argument XSD cast, or a registered user
    /// function (by full IRI, else by local name).
    fn check_iri_call(&self, iri: &str, nargs: usize) -> Result<()> {
        if rs_function_name(iri).is_some() {
            return Ok(());
        }
        if XsdCast::from_iri(iri).is_some() {
            if nargs != 1 {
                return Err(GStoreError::Query(format!(
                    "the cast <{iri}>(…) takes exactly one argument, got {nargs}"
                )));
            }
            return Ok(());
        }
        if self.user_iri_function(iri).is_some() {
            return Ok(());
        }
        Err(GStoreError::Query(format!(
            "unknown function <{iri}>: it is not an XSD cast (xsd:string, xsd:integer, \
             xsd:decimal, xsd:double, xsd:float, xsd:boolean, xsd:dateTime, xsd:date), not a \
             legacy gstore-rust function (<{RS_NAMESPACE}NAME>, rs:NAME), and no user function \
             is registered under this IRI or its local name \"{}\"",
            iri_local_name(iri)
        )))
    }

    /// The user function an IRI call reaches: registered under the full IRI,
    /// else under its local name.
    fn user_iri_function(&self, iri: &str) -> Option<&super::functions::CustomFn> {
        self.functions
            .get(iri)
            .or_else(|| self.functions.get(iri_local_name(iri)))
    }
}

/// The nodes a property-path walk has met: membership only, never iterated
/// (results keep their discovery order, review gap-accel-soundness#1).
type PathSeen = HashSet<u32, FxBuildHasher>;

/// The nodes a property-path walk reaches from one node, as a multiset:
/// each distinct node once, in the order it was first reached, with its
/// multiplicity — the number of routes to it, saturating (see the property
/// path section of [`Evaluator`]).
#[derive(Default)]
struct Reached {
    nodes: Vec<(u32, u64)>,
    /// The position of each node in `nodes`, built when a second batch
    /// arrives (a single batch of distinct nodes needs none).
    index: Option<HashMap<u32, usize, FxBuildHasher>>,
}

impl Reached {
    /// Add every node of `batch` — distinct nodes — `k` times.
    fn add_distinct(&mut self, batch: impl IntoIterator<Item = u32>, k: u64) {
        let Reached { nodes, index } = self;
        if nodes.is_empty() {
            nodes.extend(batch.into_iter().map(|n| (n, k)));
            *index = None;
            return;
        }
        let index = index.get_or_insert_with(|| {
            nodes
                .iter()
                .enumerate()
                .map(|(i, &(n, _))| (n, i))
                .collect()
        });
        for n in batch {
            match index.entry(n) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    let count = &mut nodes[*e.get()].1;
                    *count = count.saturating_add(k);
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(nodes.len());
                    nodes.push((n, k));
                }
            }
        }
    }
}

/// Bind a path endpoint (variable or constant) into a binding; false on conflict.
fn bind_node(b: &mut Binding, pt: &PatternTerm, id: u32, layout: &VarLayout) -> bool {
    match pt {
        PatternTerm::Var(v) => {
            let i = layout.index[v];
            match b[i] {
                Some(x) => x == id,
                None => {
                    b[i] = Some(id);
                    true
                }
            }
        }
        // Constant endpoints are pre-filtered to match in `path_pairs`.
        PatternTerm::Term(_) => true,
    }
}

/// MINUS: drop left solutions that have a compatible right solution sharing at
/// least one bound variable (SPARQL `MINUS` semantics).
///
/// The right solutions are indexed on the shared variables ([`RowIndex`]), so
/// each left solution costs a few hash lookups, not a scan of the right side
/// (review sparqlconf#2: MINUS was a nested loop in both executors).
fn eval_minus(
    left: Vec<Binding>,
    lvars: &[usize],
    right: Vec<Binding>,
    rvars: &[usize],
) -> Vec<Binding> {
    let shared: Vec<usize> = lvars
        .iter()
        .copied()
        .filter(|v| rvars.contains(v))
        .collect();
    if shared.is_empty() {
        return left; // no shared variables ⇒ MINUS removes nothing
    }
    let index = RowIndex::new(&right, &shared);
    left.into_iter()
        .filter(|l| !index.removes(&right, l))
        .collect()
}

/// DISTINCT, OFFSET and LIMIT over a SELECT's projected rows, in that order.
fn apply_row_modifiers(q: &SelectQuery, mut rows: Vec<Binding>) -> Vec<Binding> {
    if q.distinct {
        let mut seen = std::collections::HashSet::new();
        rows.retain(|r| seen.insert(r.clone()));
    }
    let offset = q.offset.unwrap_or(0);
    if offset > 0 {
        rows.drain(0..offset.min(rows.len()));
    }
    if let Some(limit) = q.limit {
        rows.truncate(limit);
    }
    rows
}

/// The order in which [`Evaluator::eval_join`] joins its conjuncts, given
/// each one's `(solution count, variables)`: the smallest first, then
/// repeatedly the smallest one connected to what is joined so far (any
/// smallest one when none is connected); ties go to the conjunct the
/// `swap_remove`-based selection meets first. The counts are those of the
/// full evaluations — for a conjunct the store counts exactly, the store's
/// count, without evaluating it (`Evaluator::join_plan`). The streaming
/// join (`topk`) uses the same order, so both produce the solutions in the
/// same order.
fn greedy_join_order(parts: &[(usize, &[usize])]) -> Vec<usize> {
    let mut rest: Vec<usize> = (0..parts.len()).collect();
    let mut order = Vec::with_capacity(parts.len());
    let Some(start) = (0..rest.len()).min_by_key(|&i| parts[rest[i]].0) else {
        return order;
    };
    let first = rest.swap_remove(start);
    let mut acc_vars: Vec<usize> = parts[first].1.to_vec();
    order.push(first);
    while !rest.is_empty() {
        let pick = (0..rest.len())
            .min_by_key(|&i| {
                let (len, vars) = parts[rest[i]];
                let connected = vars.iter().any(|v| acc_vars.contains(v));
                (!connected as u8, len)
            })
            .unwrap_or(0);
        let next = rest.swap_remove(pick);
        for &v in parts[next].1 {
            if !acc_vars.contains(&v) {
                acc_vars.push(v);
            }
        }
        order.push(next);
    }
    order
}

/// Flatten a (possibly nested) `Join` tree into its conjuncts.
fn flatten_join<'a>(gp: &'a GraphPattern, out: &mut Vec<&'a GraphPattern>) {
    match gp {
        GraphPattern::Join(a, b) => {
            flatten_join(a, out);
            flatten_join(b, out);
        }
        other => out.push(other),
    }
}

/// A group of conjuncts in which a property path with two variable end
/// points shares an end point with another conjunct (review sparqlconf#9).
///
/// Evaluated on its own, such a path runs from every node of the graph
/// (both ends free) and is joined afterwards: `O(nodes × reach)` work for a
/// group like `?s :id 2990 . ?s :next* ?x`. Here the path is a *bind join*:
/// the conjuncts that bind its end point come first, and each of their
/// solutions is extended by the path walked from the value it binds
/// ([`Evaluator::bound_path_pairs`], once per distinct value) — the same
/// solutions as the join of the path's own ones (§18.5), at the cost of the
/// bound side. Both executors run the parts in [`order_from`](Self::order_from): the
/// materializing one level by level ([`Evaluator::eval_path_join`]), the
/// streaming one depth first (`topk`), so they agree on the solution order.
struct PathJoin<'g> {
    /// The conjuncts, each BGP split into its connected components: the
    /// path, not a cross product inside the BGP, is what links them.
    parts: Vec<Cow<'g, GraphPattern>>,
    /// The variables each part binds.
    vars: Vec<Vec<usize>>,
    /// The end-point variables of each path joined from a bound end point;
    /// empty for every other part (those are evaluated on their own).
    ends: Vec<Vec<usize>>,
}

/// One step of a [`PathJoin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathJoinStep {
    /// Join part `i`'s own solutions (a path among them evaluated with both
    /// ends free, when nothing before it binds an end point).
    Rows(usize),
    /// Extend every solution so far by path part `i`, walked from the end
    /// point the solution binds.
    Bound(usize),
}

impl PathJoinStep {
    /// The part this step joins.
    fn part(self) -> usize {
        match self {
            PathJoinStep::Rows(i) | PathJoinStep::Bound(i) => i,
        }
    }
}

impl<'g> PathJoin<'g> {
    /// The group's parts, or `None` when no path qualifies (then the group
    /// joins as before, by [`greedy_join_order`]).
    fn new(conjuncts: &[&'g GraphPattern], layout: &VarLayout) -> Option<PathJoin<'g>> {
        PathJoin::new_seeded(conjuncts, layout, &[])
    }

    /// [`new`](Self::new) for conjuncts joined to solutions that already
    /// bind (some of) `seed` — the right side of an OPTIONAL, `seed` the
    /// left side's variables: `None` unless a path's end point is among
    /// them.
    fn new_seeded(
        conjuncts: &[&'g GraphPattern],
        layout: &VarLayout,
        seed: &[usize],
    ) -> Option<PathJoin<'g>> {
        let vars: Vec<Vec<usize>> = conjuncts.iter().map(|c| pattern_vars(c, layout)).collect();
        let bound_elsewhere = |i: usize, v: usize| {
            seed.contains(&v)
                || vars
                    .iter()
                    .enumerate()
                    .any(|(j, vs)| j != i && vs.contains(&v))
        };
        let ends: Vec<Vec<usize>> = conjuncts
            .iter()
            .enumerate()
            .map(|(i, c)| match c {
                GraphPattern::Path(p) => match (&p.subject, &p.object) {
                    (PatternTerm::Var(s), PatternTerm::Var(o)) => {
                        let (s, o) = (layout.index[s], layout.index[o]);
                        if bound_elsewhere(i, s) || bound_elsewhere(i, o) {
                            if s == o {
                                vec![s]
                            } else {
                                vec![s, o]
                            }
                        } else {
                            Vec::new()
                        }
                    }
                    // A constant end point already fixes where the walk
                    // starts.
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            })
            .collect();
        if ends.iter().all(Vec::is_empty)
            || (!seed.is_empty() && !ends.iter().flatten().any(|v| seed.contains(v)))
        {
            return None;
        }
        let mut group = PathJoin {
            parts: Vec::new(),
            vars: Vec::new(),
            ends: Vec::new(),
        };
        for (i, &c) in conjuncts.iter().enumerate() {
            match c {
                GraphPattern::Bgp(tps) => {
                    let components = bgp_components(tps);
                    if components.len() == 1 {
                        group.push(Cow::Borrowed(c), vars[i].clone(), Vec::new());
                    } else {
                        for tps in components {
                            let part = GraphPattern::Bgp(tps);
                            let part_vars = pattern_vars(&part, layout);
                            group.push(Cow::Owned(part), part_vars, Vec::new());
                        }
                    }
                }
                _ => group.push(Cow::Borrowed(c), vars[i].clone(), ends[i].clone()),
            }
        }
        Some(group)
    }

    fn push(&mut self, part: Cow<'g, GraphPattern>, vars: Vec<usize>, ends: Vec<usize>) {
        self.parts.push(part);
        self.vars.push(vars);
        self.ends.push(ends);
    }

    /// The join order, given the solution count of every part evaluated on
    /// its own (`None` for the bind-joined paths): the smallest part first;
    /// then repeatedly the smallest part connected to what is joined so far,
    /// else a bind-joined path one of whose end points is bound by now (the
    /// first in the group), else the smallest unconnected part, else the
    /// first remaining path, evaluated with both ends free. Ties go to the
    /// earlier part.
    ///
    /// For joining solutions that already bind `seed` (an OPTIONAL's left
    /// side), those variables count as joined before the first part, so the
    /// first step is already a connected part or a bind-joined path.
    fn order_from(&self, sizes: &[Option<usize>], seed: &[usize]) -> Vec<PathJoinStep> {
        let mut left: Vec<usize> = (0..self.parts.len()).collect();
        let mut acc_vars: Vec<usize> = seed.to_vec();
        let mut steps = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let connected = |i: usize| self.vars[i].iter().any(|v| acc_vars.contains(v));
            let smallest = |want_connected: bool| {
                left.iter()
                    .copied()
                    .filter(|&i| sizes[i].is_some() && (!want_connected || connected(i)))
                    .min_by_key(|&i| sizes[i])
            };
            let step = if steps.is_empty() && seed.is_empty() {
                smallest(false).map(PathJoinStep::Rows)
            } else {
                smallest(true).map(PathJoinStep::Rows).or_else(|| {
                    left.iter()
                        .copied()
                        .find(|&i| {
                            sizes[i].is_none() && self.ends[i].iter().any(|v| acc_vars.contains(v))
                        })
                        .map(PathJoinStep::Bound)
                })
            };
            let step = step
                .or_else(|| smallest(false).map(PathJoinStep::Rows))
                .unwrap_or(PathJoinStep::Rows(left[0]));
            let i = step.part();
            left.retain(|&j| j != i);
            for &v in &self.vars[i] {
                if !acc_vars.contains(&v) {
                    acc_vars.push(v);
                }
            }
            steps.push(step);
        }
        steps
    }
}

/// The `(start, end)` pairs of a path pattern, each once with its number
/// of routes (see the property path section of [`Evaluator`]).
type CountedPairs = Vec<((u32, u32), u64)>;

/// [`CountedPairs`] shared by a memo's users.
type PathPairs = Rc<CountedPairs>;

/// While it lives, an evaluator computes solutions in the mode it set
/// ([`Evaluator::path_set_mode`], [`Evaluator::wanting`]); dropping it
/// restores the previous mode (a sub-`SELECT` inside an `EXISTS`, say).
struct ModeGuard<T: Copy> {
    cell: Rc<std::cell::Cell<T>>,
    prev: T,
}

impl<T: Copy> ModeGuard<T> {
    fn set(cell: &Rc<std::cell::Cell<T>>, mode: T) -> ModeGuard<T> {
        ModeGuard {
            prev: cell.replace(mode),
            cell: Rc::clone(cell),
        }
    }
}

impl<T: Copy> Drop for ModeGuard<T> {
    fn drop(&mut self) {
        self.cell.set(self.prev);
    }
}

/// The memo of one bind-joined path ([`Evaluator::bound_path_pairs`]): its
/// `(start, end)` pairs per bound value and side (walked backwards from the
/// object?, value), and with both ends free.
#[derive(Default)]
struct BoundPathCache {
    from: HashMap<(bool, u32), PathPairs, FxBuildHasher>,
    free: Option<PathPairs>,
}

/// The solution `l` extended by the path solution `(s, o)`; `None` when
/// they disagree on an end point.
fn extend_by_path(
    l: &Binding,
    p: &PathPattern,
    (s, o): (u32, u32),
    layout: &VarLayout,
) -> Option<Binding> {
    let mut b = l.clone();
    (bind_node(&mut b, &p.subject, s, layout) && bind_node(&mut b, &p.object, o, layout))
        .then_some(b)
}

/// The connected components of a BGP — triple patterns linked through a
/// shared variable, in any position — each in the BGP's order, ordered by
/// their first pattern.
fn bgp_components(tps: &[TriplePattern]) -> Vec<Vec<TriplePattern>> {
    fn vars_of(tp: &TriplePattern) -> Vec<&str> {
        [&tp.subject, &tp.predicate, &tp.object]
            .into_iter()
            .filter_map(|t| match t {
                PatternTerm::Var(v) => Some(v.as_str()),
                PatternTerm::Term(_) => None,
            })
            .collect()
    }
    let vars: Vec<Vec<&str>> = tps.iter().map(vars_of).collect();
    // Union-find over the patterns (the root is the smallest index).
    let mut parent: Vec<usize> = (0..tps.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..tps.len() {
        for j in 0..i {
            if vars[i].iter().any(|v| vars[j].contains(v)) {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut components: Vec<(usize, Vec<TriplePattern>)> = Vec::new();
    for (i, tp) in tps.iter().enumerate() {
        let r = root(&mut parent, i);
        match components.iter_mut().find(|(cr, _)| *cr == r) {
            Some((_, c)) => c.push(tp.clone()),
            None => components.push((r, vec![tp.clone()])),
        }
    }
    components.into_iter().map(|(_, c)| c).collect()
}

/// Per-BGP translation caches of a mixed pipeline (both directions):
/// entity-space id → predicate id, predicate id → entity-space id
/// ([`Evaluator::mixed_enter`] / [`Evaluator::mixed_leave`]).
#[derive(Default)]
struct MixedCaches {
    to_pred: HashMap<u32, Option<u32>>,
    to_node: HashMap<u32, Option<u32>>,
}

/// The `(x, hidden)` slot pairs of the mixed variables whose hidden
/// predicate slot some pattern of a compiled BGP binds
/// ([`VarLayout::pred_alias`]); non-empty ⇒ the BGP runs as a mixed
/// pipeline. Sorted, so every executor translates in the same order.
fn mixed_slots(plans: &[PatPlan], layout: &VarLayout) -> Vec<(usize, usize)> {
    let mut mixed: Vec<(usize, usize)> = layout
        .pred_alias
        .iter()
        .filter(|&(_, &h)| plans.iter().any(|p| matches!(p.p, Slot::Var(v) if v == h)))
        .map(|(&x, &h)| (x, h))
        .collect();
    mixed.sort_unstable();
    mixed
}

/// Clear the hidden predicate slots of a finished mixed-pipeline row, so it
/// carries each mixed variable in its own (entity-space) slot only.
fn mixed_clear(b: &mut Binding, mixed: &[(usize, usize)]) {
    for &(_, h) in mixed {
        b[h] = None;
    }
}

/// The variables `gp` binds other than in a triple's predicate position:
/// subjects and objects of triple and path patterns, BIND targets, VALUES
/// columns, sub-SELECT results and GRAPH / SERVICE variables — the ids such
/// a binding carries are entity/literal (or synthetic) ids. A variable both
/// here and in predicate position is *mixed* ([`VarLayout::pred_alias`]).
fn node_bound_vars(gp: &GraphPattern, out: &mut HashSet<String>) {
    let mut add = |t: &PatternTerm| {
        if let PatternTerm::Var(v) = t {
            out.insert(v.clone());
        }
    };
    match gp {
        GraphPattern::Empty => {}
        GraphPattern::Bgp(tps) => {
            for tp in tps {
                add(&tp.subject);
                add(&tp.object);
            }
        }
        GraphPattern::Path(p) => {
            add(&p.subject);
            add(&p.object);
        }
        GraphPattern::Join(a, b)
        | GraphPattern::Union(a, b)
        | GraphPattern::Minus(a, b)
        | GraphPattern::LeftJoin(a, b, _) => {
            node_bound_vars(a, out);
            node_bound_vars(b, out);
        }
        GraphPattern::Filter(_, inner) => node_bound_vars(inner, out),
        GraphPattern::Extend(inner, v, _) => {
            node_bound_vars(inner, out);
            out.insert(v.clone());
        }
        GraphPattern::Values(_, _) | GraphPattern::SubSelect(_) => {
            let mut vars = Vec::new();
            gp.collect_vars(&mut vars);
            out.extend(vars);
        }
        GraphPattern::Graph(g, inner) => {
            if let GraphTerm::Var(v) = g {
                out.insert(v.clone());
            }
            node_bound_vars(inner, out);
        }
        GraphPattern::Service {
            endpoint, pattern, ..
        } => {
            if let ServiceRef::Var(v) = endpoint {
                out.insert(v.clone());
            }
            node_bound_vars(pattern, out);
        }
    }
}

/// The variable indices a pattern structurally binds (incl. BIND/VALUES/sub-SELECT).
fn pattern_vars(gp: &GraphPattern, layout: &VarLayout) -> Vec<usize> {
    let mut names = Vec::new();
    gp.collect_vars(&mut names);
    let mut vars = Vec::new();
    for name in names {
        if let Some(&idx) = layout.index.get(&name) {
            if !vars.contains(&idx) {
                vars.push(idx);
            }
        }
    }
    vars
}

/// Merge two compatible bindings; `None` if they conflict on a shared variable.
fn merge_bindings(l: &Binding, r: &Binding) -> Option<Binding> {
    let mut out = l.clone();
    for (i, &rv) in r.iter().enumerate() {
        if let Some(rv) = rv {
            match out[i] {
                Some(lv) if lv != rv => return None,
                _ => out[i] = Some(rv),
            }
        }
    }
    Some(out)
}

/// Join two solution sets on their shared variables (SPARQL compatible-merge).
///
/// The physical method is chosen *per pair of operands* by [`optimizer::judge`]
/// (a port of gStore `Join::judge`): a [`JoinMethod::NestedLoop`] when one side
/// is tiny / highly selective, otherwise a [`JoinMethod::Hash`]. Both methods
/// emit solutions in the same order (left-major, right-minor), so the choice
/// never changes the result — only the cost. A cross product is used when there
/// is no usable shared key.
fn join_sets(
    left: &[Binding],
    left_vars: &[usize],
    right: &[Binding],
    right_vars: &[usize],
) -> Vec<Binding> {
    let shared: Vec<usize> = left_vars
        .iter()
        .copied()
        .filter(|v| right_vars.contains(v))
        .collect();

    // Cross product when there is no shared variable.
    if shared.is_empty() {
        let mut out = Vec::new();
        for l in left {
            for r in right {
                if let Some(m) = merge_bindings(l, r) {
                    out.push(m);
                }
            }
        }
        return out;
    }
    // A shared variable *unbound* (None) on some row: SPARQL compatibility
    // treats an unbound value as a wildcard that matches anything, which the
    // hash key below (keyed on `Option<u32>`, where `None` is a distinct key)
    // cannot express. This arises with OPTIONAL results re-joined later and
    // with a SILENT SERVICE's identity solution. The [`RowIndex`] hashes the
    // right rows on the shared variables each one binds, so a left row meets
    // only the rows compatible with it — in the same left-major, right-minor
    // order the cross product had (review query#10: this used to be the
    // whole cross product, quadratic).
    let unbound_shared = shared
        .iter()
        .any(|&i| left.iter().chain(right.iter()).any(|b| b[i].is_none()));
    if unbound_shared {
        let index = RowIndex::new(right, &shared);
        let mut out = Vec::new();
        for l in left {
            let _ = index.for_each_candidate(right, l, |ri| {
                if let Some(m) = merge_bindings(l, &right[ri]) {
                    out.push(m);
                }
                ControlFlow::<()>::Continue(())
            });
        }
        return out;
    }

    match optimizer::judge(left.len(), right.len()) {
        JoinMethod::Hash => join_sets_hash(left, right, &shared),
        JoinMethod::NestedLoop => join_sets_nested(left, right, &shared),
    }
}

/// A fast, deterministic, std-only hasher for the hash join's key table: the
/// FxHash mixing step (rotate, xor, multiply) over each written word. The
/// join keys are small tuples of ids, for which SipHash's per-call setup and
/// rounds dominate. Not DoS-resistant, which is fine for keys made of the
/// database's own ids. The join's output order never depends on the hasher
/// (see [`join_sets_hash`]).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FxHasher {
    hash: u64,
}

/// The FxHash multiplier.
const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FxHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

/// The [`BuildHasher`](std::hash::BuildHasher) of [`FxHasher`].
pub(crate) type FxBuildHasher = std::hash::BuildHasherDefault<FxHasher>;

/// Hash join on the shared-variable key (gStore `multi_join`): build a hash
/// table on the smaller side, then probe it with the other one.
///
/// The output is left-major, right-minor — each left row in order, joined with
/// its matching right rows in their original order — whatever the hasher and
/// whichever side the table is built on. A key of up to
/// [`INLINE_KEY_VARS`] shared variables is a fixed array (no allocation per
/// row).
fn join_sets_hash(left: &[Binding], right: &[Binding], shared: &[usize]) -> Vec<Binding> {
    join_sets_hash_with::<FxBuildHasher>(left, right, shared)
}

/// The most shared variables a hash-join key holds inline
/// ([`join_sets_hash`]).
const INLINE_KEY_VARS: usize = 4;

/// [`join_sets_hash`] with the key table hashed by `H`.
fn join_sets_hash_with<H: std::hash::BuildHasher + Default>(
    left: &[Binding],
    right: &[Binding],
    shared: &[usize],
) -> Vec<Binding> {
    if shared.len() <= INLINE_KEY_VARS {
        hash_join_keyed::<H, _>(left, right, |b: &Binding| {
            let mut key = [None; INLINE_KEY_VARS];
            for (k, &i) in key.iter_mut().zip(shared) {
                *k = b[i];
            }
            key
        })
    } else {
        hash_join_keyed::<H, _>(left, right, |b: &Binding| {
            shared.iter().map(|&i| b[i]).collect::<Vec<Option<u32>>>()
        })
    }
}

/// The hash join of [`join_sets_hash`] over the key `key_of` gives a row.
///
/// The rows of each key are chained in a table built on the smaller side:
/// keyed on the left rows, every right row is appended to its key's chain
/// (in right order) and each left row then walks its key's chain; keyed on
/// the right rows, each left row walks the chain of its own key. Either way
/// each left row meets its matching right rows in their order.
fn hash_join_keyed<H, K>(
    left: &[Binding],
    right: &[Binding],
    key_of: impl Fn(&Binding) -> K,
) -> Vec<Binding>
where
    H: std::hash::BuildHasher + Default,
    K: std::hash::Hash + Eq,
{
    /// The end of a chain.
    const END: usize = usize::MAX;
    let mut groups: HashMap<K, usize, H> = HashMap::default();
    // Per group: its first and last right row; per right row: the next one.
    let mut first: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = Vec::new();
    let mut next: Vec<usize> = vec![END; right.len()];
    let mut append = |g: usize, ri: usize, first: &mut Vec<usize>, last: &mut Vec<usize>| {
        if first[g] == END {
            first[g] = ri;
        } else {
            next[last[g]] = ri;
        }
        last[g] = ri;
    };
    // The group of each left row (`END`: no right row can match it).
    let left_groups: Vec<usize> = if left.len() <= right.len() {
        let groups_of_left: Vec<usize> = left
            .iter()
            .map(|l| {
                let n = groups.len();
                let g = *groups.entry(key_of(l)).or_insert(n);
                if g == n {
                    first.push(END);
                    last.push(END);
                }
                g
            })
            .collect();
        for (ri, r) in right.iter().enumerate() {
            if let Some(&g) = groups.get(&key_of(r)) {
                append(g, ri, &mut first, &mut last);
            }
        }
        groups_of_left
    } else {
        for (ri, r) in right.iter().enumerate() {
            let n = groups.len();
            let g = *groups.entry(key_of(r)).or_insert(n);
            if g == n {
                first.push(END);
                last.push(END);
            }
            append(g, ri, &mut first, &mut last);
        }
        left.iter()
            .map(|l| groups.get(&key_of(l)).copied().unwrap_or(END))
            .collect()
    };
    let mut out = Vec::new();
    for (l, &g) in left.iter().zip(&left_groups) {
        let mut ri = if g == END { END } else { first[g] };
        while ri != END {
            if let Some(m) = merge_bindings(l, &right[ri]) {
                out.push(m);
            }
            ri = next[ri];
        }
    }
    out
}

/// Nested-loop join (gStore `index_join`): for each left row, scan the right
/// side directly, relying on `merge_bindings` to reject incompatible pairs. No
/// hash table is built, which is cheapest when one side is tiny. Emits in the
/// same left-major, right-minor order as [`join_sets_hash`].
fn join_sets_nested(left: &[Binding], right: &[Binding], shared: &[usize]) -> Vec<Binding> {
    let mut out = Vec::new();
    for l in left {
        for r in right {
            // Fast reject on the shared key before the full compatible-merge.
            if shared.iter().all(|&i| l[i] == r[i]) {
                if let Some(m) = merge_bindings(l, r) {
                    out.push(m);
                }
            }
        }
    }
    out
}

/// A structural hash of compiled patterns, used as the plan-cache key. Two BGPs
/// with the same slot shape (same constants and same variable indices, in the
/// same order) optimize to the same plan, so they share a cache entry.
fn plans_key(plans: &[PatPlan]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    plans.len().hash(&mut h);
    for p in plans {
        for (tag, slot) in [(0u8, p.s), (1u8, p.p), (2u8, p.o)] {
            tag.hash(&mut h);
            match slot {
                Slot::Const(id) => {
                    0u8.hash(&mut h);
                    id.hash(&mut h);
                }
                Slot::Var(v) => {
                    1u8.hash(&mut h);
                    v.hash(&mut h);
                }
            }
        }
    }
    h.finish()
}

/// The plan-cache key of compiled patterns of plain key `plain`
/// ([`plans_key`]) whose plan is chosen with filter `estimates`: a hash of
/// both under a tag of its own, apart from the plain keys, so such a plan
/// is reused only for the same patterns under the same estimates.
fn estimated_plans_key(plain: u64, estimates: &FilterEstimates) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    0xF1u8.hash(&mut h);
    plain.hash(&mut h);
    estimates.hash(&mut h);
    h.finish()
}

/// The known id at a slot given the current binding (const, or bound var).
fn slot_known(slot: &Slot, binding: &Binding) -> Option<u32> {
    match slot {
        Slot::Const(id) => Some(*id),
        Slot::Var(v) => binding[*v],
    }
}

/// The candidate set of a variable slot, if it has one.
fn slot_candidates<'c>(slot: &Slot, cands: &'c Candidates) -> Option<&'c [u32]> {
    match slot {
        Slot::Var(v) => cands.get(v).map(|set| set.as_slice()),
        Slot::Const(_) => None,
    }
}

/// The candidate sets of a pattern's ends, looked up once for a scan (`None`:
/// any value).
#[derive(Clone, Copy)]
pub(super) struct EndSets<'c> {
    subjects: Option<&'c [u32]>,
    /// The objects' set, with what the tests against it have in common in all
    /// scans by the pattern.
    objects: Option<(&'c [u32], &'c Members)>,
    /// See [`among`](Self::among).
    pairs: Option<&'c [(u32, u32)]>,
}

impl<'c> EndSets<'c> {
    /// The sets for a scan by `plan`. (Once for each row of the steps before,
    /// most of which have none: `members` is asked for only where it is used.)
    #[inline(always)]
    fn of(
        plan: &PatPlan,
        cands: &'c Candidates,
        members: impl FnOnce() -> &'c Members,
    ) -> EndSets<'c> {
        EndSets {
            subjects: slot_candidates(&plan.s, cands),
            objects: slot_candidates(&plan.o, cands).map(|set| (set, members())),
            pairs: None,
        }
    }

    /// The same for a pattern all of whose triples that a solution can have, the
    /// ones that a FILTER over it drops left out, are among `pairs`, ascending by
    /// subject, then object (`None`: they are not known).
    #[inline(always)]
    pub(super) fn among(self, pairs: Option<&'c [(u32, u32)]>) -> EndSets<'c> {
        EndSets { pairs, ..self }
    }
}

/// Whether `value` passes a (sorted) candidate set; `None` admits anything.
/// `cand_ok` with the set looked up beforehand.
fn in_candidates(set: Option<&[u32]>, value: u32) -> bool {
    set.is_none_or(|list| list.binary_search(&value).is_ok())
}

/// The members of an ascending `list` of a pattern with one end known that
/// are in `set` (`None` = all), handed to `f` until it breaks (`Break`
/// then). The list is left at the set's last member, and read not at all
/// past its first entry when the known end, `end.0`, is not in its own set
/// `end.1`. `step` is called for each entry (see
/// [`Evaluator::scan_candidates`]).
fn merge_list(
    end: (u32, Option<&[u32]>),
    set: Option<&[u32]>,
    list: impl FnOnce(&mut IdVisitor<'_>) -> ControlFlow<()>,
    step: &dyn Fn() -> ControlFlow<()>,
    f: &mut dyn FnMut(u32) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut members = set.map(MergeCursor::new);
    let mut first = true;
    let mut left = false;
    let flow = list(&mut |v| {
        step()?;
        if std::mem::take(&mut first) && !in_candidates(end.1, end.0) {
            left = true;
            return ControlFlow::Break(());
        }
        match members.as_mut().map_or(Some(true), |m| m.seek(v)) {
            Some(true) => f(v)?,
            Some(false) => {}
            None => {
                left = true;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if left {
        ControlFlow::Continue(())
    } else {
        flow
    }
}

#[cfg(test)]
thread_local! {
    /// Tests turn the constant-star plan and everything `scan_candidates`
    /// does with candidate sets but testing each triple off on this thread,
    /// to compare with the plain optimizer and scans.
    static PLAIN_PLANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests make `scan_candidates` look every candidate up.
    static ALWAYS_LOOK_UP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether `n` candidates are few enough to be looked up one by one rather
/// than reading a list of about `avg` entries (see `scan_candidates`).
/// The average misjudges skewed predicates (a small class of `rdf:type`
/// has a far shorter list), and a backend's lookups can cost more than
/// `LOOKUP_COST` list entries (a RocksDB point read), so at most
/// [`MAX_CANDIDATE_LOOKUPS`] lookups are traded for a list.
fn few_candidates(n: usize, avg: usize) -> bool {
    #[cfg(test)]
    if PLAIN_PLANS.with(std::cell::Cell::get) {
        return false;
    }
    #[cfg(test)]
    if ALWAYS_LOOK_UP.with(std::cell::Cell::get) {
        return true;
    }
    n <= MAX_CANDIDATE_LOOKUPS && (n as u64).saturating_mul(LOOKUP_COST) < avg as u64
}

/// See [`few_candidates`].
const MAX_CANDIDATE_LOOKUPS: usize = 64;

#[inline]
fn plain_plans() -> bool {
    #[cfg(test)]
    {
        PLAIN_PLANS.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Whether every pattern binds the same single variable, at its subject or
/// its object, with the other two positions constant (`?x p o`, `s p ?x`): a
/// star of constant edges. Candidate generation intersects all of them into
/// the variable's set, so in a left-deep pipeline the first pattern yields
/// the set's members (its list in ascending order, filtered by the set) and
/// every later one keeps them all (an `exists` test): the solutions are the
/// set in ascending order whichever pattern comes first. (From four patterns
/// on the optimizer may choose a bushy hash-join tree, whose output order
/// differs; callers apply this to at most three.)
fn constant_star(plans: &[PatPlan]) -> bool {
    let mut var = None;
    for plan in plans {
        let v = match (&plan.s, &plan.p, &plan.o) {
            (Slot::Var(v), Slot::Const(_), Slot::Const(_))
            | (Slot::Const(_), Slot::Const(_), Slot::Var(v)) => *v,
            _ => return false,
        };
        if *var.get_or_insert(v) != v {
            return false;
        }
    }
    var.is_some()
}

/// A predicate scan is replaced by candidate lookups when the candidates
/// number less than `1 / CANDIDATE_LOOKUP_FACTOR` of the predicate's triples
/// — for subject candidates and a caller that reads the whole scan, what the
/// store says ([`TripleSource::scan_per_lookup`]; see
/// [`Evaluator::scan_candidates`]).
const CANDIDATE_LOOKUP_FACTOR: usize = 8;

/// A scan of a slice of pairs: what it has looked at, and how it tests their
/// objects.
struct SliceScan<'e, 'a, 'c, S: TripleSource> {
    of: &'e Evaluator<'a, S>,
    objects: Option<(&'c [u32], &'c Members)>,
    /// The tests in the set of `objects`, until the next poll.
    tests: Option<Tests<'c>>,
    /// The subjects and pairs looked at: until now, until the last poll of the
    /// cancel flag, and when the next one is due.
    looked_at: usize,
    polled: usize,
    due: usize,
}

impl<'e, 'a, 'c, S: TripleSource> SliceScan<'e, 'a, 'c, S> {
    fn new(of: &'e Evaluator<'a, S>, objects: Option<(&'c [u32], &'c Members)>) -> Self {
        SliceScan {
            of,
            objects,
            tests: objects.map(|(set, members)| members.tests(set)),
            looked_at: 0,
            polled: 0,
            due: SCAN_POLL,
        }
    }

    /// Before `n` more are looked at, [`SCAN_POLL`] at most: `Break` once the
    /// query is cancelled. (Fewer than that many are looked at from one poll to
    /// the next.)
    #[inline(always)]
    fn before(&mut self, n: usize) -> ControlFlow<()> {
        self.looked_at += n;
        if self.looked_at < self.due {
            return ControlFlow::Continue(());
        }
        self.poll(n)
    }

    #[cold]
    fn poll(&mut self, n: usize) -> ControlFlow<()> {
        self.due = self.looked_at - n + SCAN_POLL;
        if self.of.cancelled() {
            return ControlFlow::Break(());
        }
        // (The tests made since the last time may be worth a bitmap now.)
        self.note_tests();
        self.tests = self.objects.map(|(set, members)| members.tests(set));
        ControlFlow::Continue(())
    }

    /// Count the tests since the last poll: one for each looked at, at most.
    fn note_tests(&mut self) {
        if let Some((_, members)) = self.objects {
            members.note(self.looked_at - self.polled);
        }
        self.polled = self.looked_at;
    }

    /// All `pairs`, those with a candidate for their object handed to `f`.
    #[inline(always)]
    fn pass(
        &mut self,
        pairs: &[(u32, u32)],
        f: &mut impl FnMut(u32, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        for part in pairs.chunks(SCAN_POLL) {
            self.before(part.len())?;
            match self.tests {
                None => part.iter().try_for_each(|&(s, o)| f(s, o))?,
                Some(Tests::Bitmap(bits)) => {
                    let mut found = part.iter().filter(|q| bits.has(q.1));
                    found.try_for_each(|&(s, o)| f(s, o))?;
                }
                Some(tests) => {
                    let mut found = part.iter().filter(|q| tests.has(q.1));
                    found.try_for_each(|&(s, o)| f(s, o))?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// The same for the `pairs` of `subjects`, both ascending: from each of the
    /// two on to the first one that is not before the other's, by galloping.
    /// (Most often that is the next one, and a subject has one pair: so what
    /// comes next is looked at before anything is searched.)
    #[inline(always)]
    fn runs(
        &mut self,
        pairs: &[(u32, u32)],
        subjects: &[u32],
        f: &mut impl FnMut(u32, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let (mut next, mut at) = (0, 0);
        while let (Some(&s), Some(&(mut found, _))) = (subjects.get(next), pairs.get(at)) {
            self.before(1)?;
            if found < s {
                at = candidates::gallop(pairs, at + 1, |q| q.0 < s);
                match pairs.get(at) {
                    Some(q) => found = q.0,
                    None => break,
                }
            }
            next += 1;
            if found > s {
                next = candidates::gallop(subjects, next, |&s| s < found);
                continue;
            }
            while let Some(&(_, o)) = pairs.get(at).filter(|q| q.0 == s) {
                self.before(1)?;
                if self.tests.is_none_or(|tests| tests.has(o)) {
                    f(s, o)?;
                }
                at += 1;
            }
        }
        ControlFlow::Continue(())
    }
}

/// How many pairs of a list at hand are passed over, with a test of each
/// object, in the time it takes to find the subjects of one object and to begin
/// to read them; reading and sorting them comes on top.
const PAIRS_PER_LIST: usize = 128;

/// How many candidate subjects a scan that is read to its end looks up at once.
const SUBJECTS_AT_ONCE: usize = 64;

/// A pattern's scan ([`Evaluator::scan_candidates`]) polls the cancel flag
/// at every `SCAN_POLL`-th triple or candidate it looks at.
const SCAN_POLL: usize = 1024;

/// Result rows materialized per dictionary prefetch (see `eval_select`).
const MATERIALIZE_CHUNK_ROWS: usize = 4096;

/// The bytes one query's [`IdMemo`] may hold (charged per entry: the
/// dictionary key's length plus [`MEMO_ENTRY_OVERHEAD`]); later ids are
/// resolved without memoizing.
const MEMO_MAX_BYTES: usize = 8 << 20;

/// What one memo entry costs beyond its key's bytes (the map slot, the
/// `Term`/`Value` and their heap headers).
const MEMO_ENTRY_OVERHEAD: usize = 96;

/// A key longer than this is never memoized: one such string would crowd out
/// thousands of short ones, and its parse is cheap next to its page reads.
const MEMO_MAX_KEY_BYTES: usize = 16 << 10;

/// The per-query memo of dictionary id → parsed [`Term`] (`id_to_term`) and
/// id → [`Value`] (`id_to_value`), used over an out-of-core dictionary only.
/// Bounded by bytes ([`MEMO_MAX_BYTES`]), not entries: each entry is charged
/// its key's length, so large literals cannot grow it past the budget. Each
/// map holds an id once; an id needed both as a term and as a value is
/// charged twice.
#[derive(Debug, Default)]
struct IdMemo {
    terms: HashMap<(u32, bool), Option<Term>, FxBuildHasher>,
    values: HashMap<(u32, bool), Option<Value>, FxBuildHasher>,
    bytes: usize,
}

impl IdMemo {
    /// Charge an entry for a key of `key_len` bytes: `false` (nothing charged)
    /// when it is too long to memoize or the budget is spent.
    fn charge(&mut self, key_len: usize) -> bool {
        let cost = key_len + MEMO_ENTRY_OVERHEAD;
        if key_len > MEMO_MAX_KEY_BYTES || self.bytes + cost > MEMO_MAX_BYTES {
            return false;
        }
        self.bytes += cost;
        true
    }
}

/// Is `value` an allowed binding for `slot` under the VS-tree candidate sets?
/// Constants and variables without a candidate set are always allowed. The
/// executor uses [`slot_candidates`] + [`in_candidates`]; this per-triple
/// lookup is the tests' reference filter.
#[cfg(test)]
fn cand_ok(slot: &Slot, value: u32, cands: &Candidates) -> bool {
    match slot {
        // Candidate lists are sorted; membership is a binary search.
        Slot::Var(v) => cands
            .get(v)
            .is_none_or(|list| list.binary_search(&value).is_ok()),
        Slot::Const(_) => true,
    }
}

/// Minimum dictionary size (entities + literals) below which the substring index
/// is not built — a linear scan beats indexing for a tiny dictionary.
const STRING_INDEX_MIN_ENTRIES: usize = 64;

/// The substring index of `dict`'s entity and literal strings that the
/// evaluator prunes `CONTAINS` / `STRSTARTS` / `STRENDS` / plain `REGEX`
/// candidates with — what [`Evaluator::with_string_index`] expects. `None`
/// when it would not help: an out-of-core dictionary (substring filters then
/// run without the prefilter, which is still exact) or one too small for
/// indexing to beat a linear scan.
///
/// The index is keyed by the strings a substring `FILTER` compares — NOT the
/// raw N-Triples dict key, whose escaped/quoted form would miss a needle
/// holding an escaped character (`"`, `\`, a newline). A filter compares one
/// of two strings: through `STR(?v)` the term's
/// own lexical form (`"0012"^^xsd:integer` is `"0012"`, an IRI its text), and
/// through a bare `?v` its value's canonical form (`12`). The two differ for
/// numbers and booleans with a non-canonical lexical form (leading zeros, a
/// sign, an exponent, padding, a derived integer type, `"1"` for `true`), so
/// such a term is indexed under both — the candidates of either target stay
/// a sound superset (review query#1, gap-accel-soundness#2). A term whose dict
/// string somehow fails to re-parse falls back to its raw form (a term the
/// dictionary stored always re-parses, so this is only a safety net).
pub fn dictionary_string_index(dict: &Dictionary) -> Option<Arc<StringIndex>> {
    dictionary_string_index_cancellable(dict, None)
        .ok()
        .flatten()
}

/// How many dictionary terms a substring-index build or refresh walks
/// between two cancellation checks.
const STRING_INDEX_POLL: usize = 1024;

std::thread_local! {
    /// See [`string_index_builds`].
    static STRING_INDEX_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many dictionary substring indexes
/// [`dictionary_string_index_cancellable`] started to build on this thread
/// so far (a dictionary too small or out of core for one does not count). A
/// work counter for tests (round-4 review of design#9's fix: a
/// [`ConcurrentDb`](crate::ConcurrentDb) base snapshot's cached index), not
/// an API.
#[doc(hidden)]
pub fn string_index_builds() -> u64 {
    STRING_INDEX_BUILDS.with(std::cell::Cell::get)
}

/// [`dictionary_string_index`] for a request with a cancel flag: a raised
/// `cancel` stops the build — checked every 1,024 terms, and every 1,024
/// lists while the index is put together from them — with
/// [`GStoreError::Cancelled`] (review conc#5). `Ok(None)` when no index would
/// help (see there).
pub fn dictionary_string_index_cancellable(
    dict: &Dictionary,
    cancel: Option<&AtomicBool>,
) -> Result<Option<Arc<StringIndex>>> {
    if dict.is_disk_backed() || dict.entity_num() + dict.literal_num() < STRING_INDEX_MIN_ENTRIES {
        return Ok(None);
    }
    STRING_INDEX_BUILDS.with(|c| c.set(c.get().saturating_add(1)));
    string_index::poll(cancel)?;
    // A candidates-only index (the FILTER checks every candidate): each form
    // is posted as it is computed, and no copy of it is kept.
    let mut postings = string_index::Postings::new();
    let mut ids: Vec<u32> = Vec::with_capacity(dict.entity_num() + dict.literal_num());
    let mut walked = 0usize;
    let mut stopped = None;
    // Ascending ids over both spaces: the literals' follow the entities'.
    for space in [Space::Entity, Space::Literal] {
        // In memory: cannot fail.
        let _ = dict.for_each_term(space, space.first_id(), |id, s| {
            walked += 1;
            if walked.is_multiple_of(STRING_INDEX_POLL) {
                if let Err(e) = string_index::poll(cancel) {
                    stopped = Some(e);
                    return ControlFlow::Break(());
                }
            }
            let (canonical, raw) = substring_forms(s);
            postings.post(id, &canonical);
            if let Some(raw) = raw {
                postings.post(id, &raw);
            }
            ids.push(id);
            ControlFlow::Continue(())
        });
        if let Some(e) = stopped {
            return Err(e);
        }
    }
    let idx = postings.into_index(ids, || string_index::poll(cancel))?;
    string_index::poll(cancel)?;
    Ok(Some(Arc::new(idx)))
}

/// Bring `idx` — the substring index of `base`, an earlier state of the
/// in-memory dictionary `dict` (an O(1) copy-on-write clone of it) — up to
/// date with `dict`: post every term whose string is new or changed since
/// `base` (a new id, or a freed id reused for another term), counting them
/// in `posted`. An unchanged term shares its string with `base`, so the
/// comparison is by identity (`base` keeps every string it had alive: an
/// address cannot be reused for another term meanwhile), one look-up per
/// term — no trigram work for what did not change. The postings of a
/// term freed since `base` stay: a superset (the FILTER checks every
/// candidate). Review db#5.
///
/// `Ok(false)` as soon as `posted` passes `limit` (a full build is cheaper
/// then: `idx` holds part of the change, still a superset for `base`);
/// [`GStoreError::Cancelled`] when `cancel` is raised (checked every
/// [`STRING_INDEX_POLL`] terms; the same holds for `idx`).
pub(crate) fn refresh_string_index(
    idx: &mut StringIndex,
    base: &Dictionary,
    dict: &Dictionary,
    posted: &mut usize,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<bool> {
    string_index::poll(cancel)?;
    let mut walked = 0usize;
    let mut stopped = None;
    let mut over = false;
    let mut ids: Vec<u32> = Vec::new();
    for space in [Space::Entity, Space::Literal] {
        let _ = dict.for_each_term(space, space.first_id(), |id, s| {
            walked += 1;
            if walked.is_multiple_of(STRING_INDEX_POLL) {
                if let Err(e) = string_index::poll(cancel) {
                    stopped = Some(e);
                    return ControlFlow::Break(());
                }
            }
            let same = base
                .resolve(space, id)
                .is_some_and(|old| old.as_ptr() == s.as_ptr() && old.len() == s.len());
            if !same {
                index_substring_forms(idx, id, s);
                ids.push(id);
                *posted += 1;
                if *posted > limit {
                    over = true;
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        if stopped.is_some() || over {
            break;
        }
    }
    idx.add_ids(ids);
    match stopped {
        Some(e) => Err(e),
        None => Ok(!over),
    }
}

/// Post `id` (dict key `s`) under the strings a substring filter may compare
/// for it (see [`substring_forms`]).
fn index_substring_forms(idx: &mut StringIndex, id: u32, s: &str) {
    let (canonical, raw) = substring_forms(s);
    idx.post(id, &canonical);
    if let Some(raw) = raw {
        idx.post(id, &raw);
    }
}

/// The strings a substring filter may compare for the term of dict key `s`:
/// its value's canonical form (a bare `?v`), and — only when it differs —
/// its own lexical form (`STR(?v)`; see [`dictionary_string_index`]).
fn substring_forms(s: &str) -> (Cow<'_, str>, Option<String>) {
    if let Some(text) = written_out_text(s) {
        return (Cow::Borrowed(text), None);
    }
    let Some(t) = key_term(s) else {
        return (Cow::Borrowed(s), None);
    };
    let canonical = Value::from_term(&t).lexical();
    let raw = match t {
        Term::Literal { value, .. } => value,
        Term::Iri(v) | Term::Blank(v) => v,
    };
    let raw = (raw != canonical).then_some(raw);
    (Cow::Owned(canonical), raw)
}

/// The text of the term of dict key `s`, when the key holds it as it is and
/// it is the canonical form too: an IRI, a blank node, a literal without a
/// datatype and without escapes. That is nearly every term, and reading it
/// takes no copy. `None` for the others.
fn written_out_text(s: &str) -> Option<&str> {
    if let Some(label) = s.strip_prefix("_:") {
        return Some(label);
    }
    if let Some(iri) = s.strip_prefix('<') {
        return iri.strip_suffix('>');
    }
    let body = s.strip_prefix('"')?;
    let end = body.bytes().position(|b| matches!(b, b'"' | b'\\'))?;
    let rest = &body[end..];
    (rest == "\"" || rest.starts_with("\"@")).then(|| &body[..end])
}

/// Walk a `FILTER` expression collecting mandatory-substring constraints for
/// candidate pruning (see [`Evaluator::filter_string_constraints`]). Recurses
/// through top-level `AND`; a disjunction (`OR`) is not mandatory, so skipped.
fn collect_substr_constraints(e: &Expr, layout: &VarLayout, out: &mut SubstringConstraints) {
    match e {
        Expr::And(a, b) => {
            collect_substr_constraints(a, layout, out);
            collect_substr_constraints(b, layout, out);
        }
        Expr::Builtin(name, args) => {
            // Only the exact two-argument shapes qualify; matching on the slice
            // pattern (rather than indexing `args[0]`) keeps a zero-argument
            // call such as `FILTER(STR())` from panicking here.
            let (target, needle) = match (name.as_str(), args.as_slice()) {
                ("CONTAINS" | "STRSTARTS" | "STRENDS", [target, pat]) => {
                    (target, const_string(pat))
                }
                // A metacharacter-free regex pattern is just a literal substring.
                // Only the plain two-arg form: a flags arg (e.g. "i") could break
                // byte-substring soundness.
                ("REGEX", [target, pat]) => (
                    target,
                    const_string(pat).filter(|p| is_plain_literal_regex(p)),
                ),
                _ => return,
            };
            if let (Some(vi), Some(n)) = (substr_target_var(target, layout), needle) {
                if n.len() >= 3 {
                    let needles = out.entry(vi).or_default();
                    needles.texts.push(n);
                    needles.literal |= matches!(target, Expr::Var(_));
                }
            }
        }
        _ => {}
    }
}

/// The variable index a substring builtin's first argument denotes, if it is a
/// bare variable or `STR(?v)`. The two compare different strings (a bare
/// variable its value's canonical form, `STR` the term's lexical form); the
/// index holds both wherever they differ (see [`dictionary_string_index`]).
/// Case-folding wrappers (`LCASE`/`UCASE`) yield `None`: their substring is
/// not either form's bytes, so index pruning would be unsound.
fn substr_target_var(e: &Expr, layout: &VarLayout) -> Option<usize> {
    match e {
        Expr::Var(v) => layout.index.get(v).copied(),
        Expr::Builtin(name, args) if name == "STR" => match args.as_slice() {
            [inner] => substr_target_var(inner, layout),
            _ => None,
        },
        _ => None,
    }
}

/// The lexical value of a constant expression, for use as a substring needle.
fn const_string(e: &Expr) -> Option<String> {
    match e {
        Expr::Const(t) => Some(Value::from_term(t).lexical()),
        _ => None,
    }
}

/// Whether `p` is a plain literal (no regex metacharacters), so it can be treated
/// as a mandatory substring for candidate pruning.
fn is_plain_literal_regex(p: &str) -> bool {
    !p.is_empty() && !p.bytes().any(|b| b".^$*+?()[]{}|\\".contains(&b))
}

/// Unify a slot against a concrete id, mutating the binding. Returns false on
/// conflict (a variable already bound to a different id).
fn unify(binding: &mut Binding, slot: &Slot, value: u32) -> bool {
    match slot {
        Slot::Const(id) => *id == value,
        Slot::Var(v) => match binding[*v] {
            Some(existing) => existing == value,
            None => {
                binding[*v] = Some(value);
                true
            }
        },
    }
}

/// `rdf:langString`, the datatype of a language-tagged literal.
const RDF_LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";

/// RDF term equality, for `sameTerm`: the store's own term identity — the
/// one BGP matching, joins, `DISTINCT` and `GROUP BY` use — so `sameTerm`
/// never contradicts them. The store keeps a term as written: `"v"` and
/// `"v"^^xsd:string` are two terms, and so are `"x"@en` and `"x"@EN`
/// (language tags compare character by character, as RDF 1.1's term
/// equality does; review sparqlconf#14). Folding them into one term would
/// take a canonical encoding of stored keys (docs/REFACTOR_BACKLOG.md).
fn same_term(a: &Term, b: &Term) -> bool {
    a == b
}

/// Render a `SERVICE` inner pattern as a remote `SELECT * WHERE { … }` query
/// string. Supports the BGP subset shipped over federation — basic triple
/// patterns, conjunctions (`Join`), `UNION`, and empty groups. Returns `None`
/// for shapes a simple serializer can't faithfully reproduce (paths, OPTIONAL,
/// FILTER, BIND, VALUES, sub-SELECT, GRAPH, nested SERVICE), so the caller can
/// fall back gracefully.
fn serialize_service_query(inner: &GraphPattern) -> Option<String> {
    let mut body = String::new();
    serialize_pattern_body(inner, &mut body)?;
    Some(format!("SELECT * WHERE {{ {body}}}"))
}

/// Append a graph pattern's surface syntax to `out`; `None` if unsupported.
fn serialize_pattern_body(gp: &GraphPattern, out: &mut String) -> Option<()> {
    match gp {
        GraphPattern::Empty => Some(()),
        GraphPattern::Bgp(tps) => {
            for tp in tps {
                out.push_str(&render_pattern_term(&tp.subject));
                out.push(' ');
                out.push_str(&render_pattern_term(&tp.predicate));
                out.push(' ');
                out.push_str(&render_pattern_term(&tp.object));
                out.push_str(" . ");
            }
            Some(())
        }
        GraphPattern::Join(a, b) => {
            serialize_pattern_body(a, out)?;
            serialize_pattern_body(b, out)
        }
        GraphPattern::Union(a, b) => {
            out.push_str("{ ");
            serialize_pattern_body(a, out)?;
            out.push_str("} UNION { ");
            serialize_pattern_body(b, out)?;
            out.push_str("} ");
            Some(())
        }
        _ => None,
    }
}

/// Render a triple-pattern position as SPARQL: `?var` or its N-Triples term form
/// (which is itself valid SPARQL for IRIs/literals/blank nodes).
fn render_pattern_term(pt: &PatternTerm) -> String {
    match pt {
        // A hidden blank-node variable goes out as a blank node, which the
        // remote reads as a non-distinguished variable.
        PatternTerm::Var(v) if is_anon_var(v) => {
            format!("_:anon{}", &v[ANON_VAR_PREFIX.len()..])
        }
        PatternTerm::Var(v) => format!("?{v}"),
        PatternTerm::Term(t) => t.to_string(),
    }
}

#[cfg(test)]
mod builtin_tests {
    use super::*;
    use crate::model::IdTriple;
    use crate::parser::sparql::parse;

    #[test]
    fn sum_values_includes_decimal_and_bigint() {
        // #6: SUM must fold decimals and big integers through the numeric tower,
        // not silently skip them (which returned 0 for an all-decimal group).
        let decimals = vec![
            Value::from_term(&Term::typed_literal("1.5", xsd::DECIMAL)),
            Value::from_term(&Term::typed_literal("2.25", xsd::DECIMAL)),
        ];
        assert_eq!(sum_values(&decimals).lexical(), "3.75");
        // Mixed int/bigint stays exact.
        assert_eq!(
            sum_values(&[Value::BigInt(5), Value::Int(2)]).lexical(),
            "7"
        );
        // Empty group is still 0.
        assert_eq!(sum_values(&[]), Value::Int(0));
    }

    #[test]
    fn substring_filter_constraints_are_sound() {
        // #4: only filters whose truth *requires* a fixed ≥3-byte substring of a
        // subject/object variable's value are extracted (sound supersets); every
        // other shape is ignored so the exact FILTER remains the source of truth.
        let layout = VarLayout {
            index: HashMap::from([("s".to_string(), 0usize), ("o".to_string(), 1usize)]),
            names: vec!["s".into(), "o".into()],
            is_pred: vec![false, false],
            pred_alias: HashMap::new(),
        };
        let lit = |s: &str| Expr::Const(Term::plain_literal(s));

        // CONTAINS(?o, "marker") → constraint on ?o (index 1).
        let mut out = HashMap::new();
        collect_substr_constraints(
            &Expr::Builtin(
                "CONTAINS".into(),
                vec![Expr::Var("o".into()), lit("marker")],
            ),
            &layout,
            &mut out,
        );
        let needles = |text: &str, literal| candidates::Needles {
            texts: vec![text.to_string()],
            literal,
        };
        assert_eq!(out.get(&1), Some(&needles("marker", true)));

        // STR(?s) wrapper + STRSTARTS, and a metacharacter-free REGEX, both extract.
        let mut out2 = HashMap::new();
        collect_substr_constraints(
            &Expr::And(
                Box::new(Expr::Builtin(
                    "STRSTARTS".into(),
                    vec![
                        Expr::Builtin("STR".into(), vec![Expr::Var("s".into())]),
                        lit("http://ex/"),
                    ],
                )),
                Box::new(Expr::Builtin(
                    "REGEX".into(),
                    vec![Expr::Var("o".into()), lit("plain")],
                )),
            ),
            &layout,
            &mut out2,
        );
        assert_eq!(out2.get(&0), Some(&needles("http://ex/", false)));
        assert_eq!(out2.get(&1), Some(&needles("plain", true)));

        // Skipped: metachar REGEX, case-folding wrapper, <3B needle, disjunction.
        let mut out3 = HashMap::new();
        for e in [
            Expr::Builtin("REGEX".into(), vec![Expr::Var("o".into()), lit("a.c")]),
            Expr::Builtin(
                "CONTAINS".into(),
                vec![
                    Expr::Builtin("LCASE".into(), vec![Expr::Var("o".into())]),
                    lit("marker"),
                ],
            ),
            Expr::Builtin("CONTAINS".into(), vec![Expr::Var("o".into()), lit("ab")]),
            Expr::Or(
                Box::new(Expr::Builtin(
                    "CONTAINS".into(),
                    vec![Expr::Var("o".into()), lit("marker")],
                )),
                Box::new(Expr::Builtin(
                    "CONTAINS".into(),
                    vec![Expr::Var("s".into()), lit("other")],
                )),
            ),
        ] {
            collect_substr_constraints(&e, &layout, &mut out3);
        }
        assert!(
            out3.is_empty(),
            "unsound/unhelpful filters extract nothing: {out3:?}"
        );
    }

    /// Reading a term's text in its dictionary key is a shortcut: the forms
    /// are those of the parsed term, for keys that are damaged, too.
    #[test]
    fn the_strings_indexed_for_a_key_are_those_of_its_term() {
        let keys = [
            "<http://e/a>",
            "<>",
            "<a>b>",
            "<http://e/a",
            "<",
            "_:b0",
            "_:",
            "\"\"",
            "\"plain é\"",
            "\"a \\\"quoted\\\" one\"",
            "\"back\\\\slash\"",
            "\"x\"@en",
            "\"x\"@",
            "\"0012\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            "\"12\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            "\"x\"^^<http://e/dt>",
            "\"x\"^^",
            "\"x\"y",
            "\"open",
            "\"",
            "",
            "bare",
        ];
        let mut read = 0;
        for key in keys {
            let want = match key_term(key) {
                None => (key.to_string(), None),
                Some(t) => {
                    let own = match &t {
                        Term::Literal { value, .. } => value.clone(),
                        Term::Iri(v) | Term::Blank(v) => v.clone(),
                    };
                    let canonical = Value::from_term(&t).lexical();
                    let own = (own != canonical).then_some(own);
                    (canonical, own)
                }
            };
            let (canonical, own) = substring_forms(key);
            assert_eq!((canonical.to_string(), own), want, "{key}");
            read += usize::from(matches!(canonical, Cow::Borrowed(_)));
        }
        assert!(read >= 10, "{read} keys read in place");
    }

    /// Regression: `FILTER(STR())` reached `collect_substr_constraints`, which
    /// indexed `args[0]` of every built-in call and panicked on an empty list.
    #[test]
    fn substring_constraints_tolerate_zero_arg_calls() {
        let layout = VarLayout::from_vars(vec!["v".into()], vec![false]);
        let mut out = HashMap::new();
        for name in ["STR", "CONTAINS", "STRSTARTS", "STRENDS", "REGEX", "LCASE"] {
            collect_substr_constraints(&Expr::Builtin(name.into(), vec![]), &layout, &mut out);
            let nested = Expr::Builtin(
                "CONTAINS".into(),
                vec![
                    Expr::Builtin("STR".into(), vec![]),
                    Expr::Const(Term::plain_literal("abc")),
                ],
            );
            collect_substr_constraints(&nested, &layout, &mut out);
        }
        assert!(out.is_empty());
    }

    /// The engine's built-in dispatcher and the shared arity table
    /// (`parser::sparql::builtins::BUILTINS`) must name exactly the same
    /// functions: a table entry without an engine arm would silently evaluate to
    /// an error, and an arm missing from the table would be unreachable (its
    /// name would be routed to the user-function registry instead).
    #[test]
    fn every_table_builtin_has_an_engine_arm() {
        let src = include_str!("engine.rs");
        let start = src.find("fn eval_builtin(").expect("eval_builtin present");
        let end = src[start..]
            .find("fn eval_custom_function(")
            .map(|i| start + i)
            .expect("eval_custom_function follows eval_builtin");
        let body = &src[start..end];
        let re =
            regex::Regex::new(r#""([A-Z][A-Z0-9_]*)"\s*(?:=>|\|)|name == "([A-Z][A-Z0-9_]*)""#)
                .unwrap();
        let handled: HashSet<&str> = re
            .captures_iter(body)
            .filter_map(|c| c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()))
            .collect();
        let table: HashSet<&str> = builtins::BUILTINS.iter().map(|b| b.name).collect();
        let missing_arm: Vec<_> = table.difference(&handled).collect();
        let missing_entry: Vec<_> = handled.difference(&table).collect();
        assert!(
            missing_arm.is_empty(),
            "table names without an engine arm: {missing_arm:?}"
        );
        assert!(
            missing_entry.is_empty(),
            "engine arms missing from the table: {missing_entry:?}"
        );
    }

    /// Every built-in evaluated with 0–4 arguments, as an AST the parser would
    /// have rejected, yields a value or an evaluation error — never a panic.
    #[test]
    fn builtins_with_any_arity_never_panic_in_the_evaluator() {
        let (d, s) = fixture(true);
        let ev = Evaluator::new(&d, &s);
        let layout = VarLayout::from_vars(vec!["n".into()], vec![false]);
        let name_id = d.term_id(&Term::plain_literal("Hello World")).unwrap();
        let binding: Binding = vec![Some(name_id)].into();
        let arg_pool = [
            Expr::Var("n".into()),
            Expr::Const(Term::iri("http://ex/a")),
            Expr::Const(Term::typed_literal("2", xsd::INTEGER)),
            Expr::Var("unbound_var".into()),
        ];
        for spec in builtins::BUILTINS {
            for n in 0..=4 {
                let args: Vec<Expr> = arg_pool.iter().cycle().take(n).cloned().collect();
                let e = Expr::Builtin(spec.name.to_string(), args);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ev.eval_value(&e, &binding, &layout)
                }));
                let v = r.unwrap_or_else(|_| panic!("{}({n} args) panicked", spec.name));
                if !spec.arity.accepts(n) {
                    assert!(
                        v.is_none(),
                        "{}({n} args) must be an evaluation error",
                        spec.name
                    );
                }
            }
        }
    }

    /// `ORDER BY RAND()` used to re-evaluate the key inside the comparator,
    /// handing `sort_by` an inconsistent order (which it may answer with a
    /// panic). Keys are now computed once per row.
    #[test]
    fn order_by_rand_is_stable_and_panic_free() {
        let mut d = Dictionary::new();
        let p = d.intern_predicate(&Term::iri("http://ex/p").dict_key());
        let o = d.intern_term(&Term::iri("http://ex/o"));
        let mut triples = Vec::new();
        for i in 0..400 {
            let s = d.intern_term(&Term::iri(format!("http://ex/s{i}")));
            triples.push(IdTriple::new(s, p, o));
        }
        let mut s = TripleStore::new();
        s.bulk_load(triples);
        for q in [
            "SELECT ?s WHERE { ?s <http://ex/p> ?o } ORDER BY (RAND())",
            "SELECT ?s WHERE { ?s <http://ex/p> ?o } ORDER BY DESC(RAND()) ?s",
            "SELECT ?s (RAND() AS ?r) WHERE { ?s <http://ex/p> ?o } ORDER BY ?r",
        ] {
            let parsed = parse(q).unwrap();
            for _ in 0..5 {
                match Evaluator::new(&d, &s).evaluate(&parsed).unwrap() {
                    QueryResult::Select(rs) => assert_eq!(rs.row_count(), 400, "{q}"),
                    other => panic!("expected SELECT, got {other:?}"),
                }
            }
        }
        // A deterministic key still sorts correctly through the cached keys.
        let parsed =
            parse("SELECT ?s WHERE { ?s <http://ex/p> ?o } ORDER BY DESC(?s) LIMIT 2").unwrap();
        let QueryResult::Select(rs) = Evaluator::new(&d, &s).evaluate(&parsed).unwrap() else {
            panic!("expected SELECT")
        };
        assert_eq!(
            rs.rows,
            vec![
                vec![Some("<http://ex/s99>".into())],
                vec![Some("<http://ex/s98>".into())]
            ]
        );
    }

    #[test]
    fn substr_with_huge_positions_does_not_overflow() {
        assert_eq!(scalar(r#"SUBSTR("abc", 9e18, 9e18)"#), r#""""#);
        assert_eq!(scalar(r#"SUBSTR("abc", -9e18, 9e18)"#), r#""""#);
        assert_eq!(scalar(r#"SUBSTR("abc", 2, 9e18)"#), r#""bc""#);
        assert_eq!(scalar(r#"SUBSTR("abc", 1e300, 1e300)"#), r#""""#);
    }

    #[test]
    fn datetime_with_huge_year_compares_without_overflow() {
        let huge =
            "\"999999999999999999-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime>";
        let neg =
            "\"-9223372036854775807-01-01T00:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime>";
        assert!(scalar(&format!("({huge} > {DTL})")).contains("true"));
        assert!(scalar(&format!("({neg} < {DTL})")).contains("true"));
        assert!(scalar(&format!("YEAR({huge})")).contains("999999999999999999"));
    }

    const DT: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
    /// An `xsd:dateTime` literal in SPARQL surface syntax, used as a constant in
    /// the date-accessor tests (2011-01-10 14:45:13.815, UTC-5).
    const DTL: &str =
        "\"2011-01-10T14:45:13.815-05:00\"^^<http://www.w3.org/2001/XMLSchema#dateTime>";

    /// Path `a→b→c→d` (acyclic) with `a name "Hello World"` and `a born <dt>`;
    /// when `cyclic`, add `d→a` to close the loop.
    fn fixture(cyclic: bool) -> (Dictionary, TripleStore) {
        let mut d = Dictionary::new();
        let a = d.intern_term(&Term::iri("http://ex/a"));
        let b = d.intern_term(&Term::iri("http://ex/b"));
        let c = d.intern_term(&Term::iri("http://ex/c"));
        let dd = d.intern_term(&Term::iri("http://ex/d"));
        let p = d.intern_predicate(&Term::iri("http://ex/p").dict_key());
        let name = d.intern_predicate(&Term::iri("http://ex/name").dict_key());
        let born = d.intern_predicate(&Term::iri("http://ex/born").dict_key());
        let hello = d.intern_term(&Term::plain_literal("Hello World"));
        let dtv = d.intern_term(&Term::typed_literal("2011-01-10T14:45:13.815-05:00", DT));
        let mut s = TripleStore::new();
        let mut triples = vec![
            IdTriple::new(a, p, b),
            IdTriple::new(b, p, c),
            IdTriple::new(c, p, dd),
            IdTriple::new(a, name, hello),
            IdTriple::new(a, born, dtv),
        ];
        if cyclic {
            triples.push(IdTriple::new(dd, p, a));
        }
        s.bulk_load(triples);
        (d, s)
    }

    /// Evaluate `(expr AS ?r)` over a one-row pattern; return the rendered cell.
    fn scalar(expr: &str) -> String {
        scalar_on(false, expr)
    }

    fn scalar_on(cyclic: bool, expr: &str) -> String {
        let (d, s) = fixture(cyclic);
        let q = format!("SELECT ({expr} AS ?r) WHERE {{ <http://ex/a> <http://ex/name> ?n }}");
        let parsed = parse(&q).unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&parsed).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 1, "expected one row evaluating `{expr}`");
        rs.rows[0][0]
            .clone()
            .unwrap_or_else(|| panic!("`{expr}` produced an unbound result"))
    }

    /// The lexical value inside a rendered literal `"value"^^<dt>` / `"value"@l`.
    fn lit(rendered: &str) -> String {
        let body = rendered.strip_prefix('"').unwrap_or(rendered);
        match body.find('"') {
            Some(i) => body[..i].to_string(),
            None => body.to_string(),
        }
    }

    #[test]
    fn cancel_flag_aborts_read_with_cancelled_error() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let (d, s) = fixture(false);
        let q = parse("SELECT ?s ?p ?o WHERE { ?s ?p ?o }").unwrap();
        // A pre-set cancel flag aborts the read with Cancelled.
        let flag = Arc::new(AtomicBool::new(true));
        let err = Evaluator::new(&d, &s)
            .with_cancel(flag)
            .evaluate(&q)
            .unwrap_err();
        assert!(
            matches!(err, GStoreError::Cancelled),
            "expected Cancelled, got {err:?}"
        );
        // An unset flag runs to completion.
        let ok = Arc::new(AtomicBool::new(false));
        assert!(Evaluator::new(&d, &s).with_cancel(ok).evaluate(&q).is_ok());
    }

    /// How many solutions a WHERE pattern (with FILTERs) yields.
    fn count(where_clause: &str) -> usize {
        let (d, s) = fixture(false);
        let q = format!("SELECT * WHERE {{ {where_clause} }}");
        let parsed = parse(&q).unwrap();
        match Evaluator::new(&d, &s).evaluate(&parsed).unwrap() {
            QueryResult::Select(rs) => rs.row_count(),
            other => panic!("expected SELECT, got {other:?}"),
        }
    }

    // ---- string functions -------------------------------------------------

    #[test]
    fn substr_one_and_two_arg() {
        assert_eq!(scalar(r#"SUBSTR("foobar", 4)"#), r#""bar""#);
        assert_eq!(scalar(r#"SUBSTR("foobar", 4, 2)"#), r#""ba""#);
        // XPath edge cases: start < 1 and over-long length clamp.
        assert_eq!(scalar(r#"SUBSTR("metadata", 4, 3)"#), r#""ada""#);
        assert_eq!(scalar(r#"SUBSTR("abc", -2, 4)"#), r#""a""#);
        // language tag is preserved.
        assert_eq!(scalar(r#"SUBSTR("chat"@fr, 1, 2)"#), r#""ch"@fr"#);
    }

    #[test]
    fn replace_plain_and_regex() {
        assert_eq!(scalar(r#"REPLACE("abcabc", "b", "X")"#), r#""aXcaXc""#);
        assert_eq!(
            scalar(r#"REPLACE("Hello", "[aeiou]", "_", "i")"#),
            r#""H_ll_""#
        );
        // group reference $1.
        assert_eq!(
            scalar(r#"REPLACE("2024-06-30", "(\\d+)-(\\d+)-(\\d+)", "$3/$2/$1")"#),
            r#""30/06/2024""#
        );
    }

    #[test]
    fn encode_for_uri_percent_encodes() {
        assert_eq!(scalar(r#"ENCODE_FOR_URI("a b/c?")"#), r#""a%20b%2Fc%3F""#);
        assert_eq!(scalar(r#"ENCODE_FOR_URI("keep-_.~")"#), r#""keep-_.~""#);
    }

    #[test]
    fn strlang_and_strdt() {
        assert_eq!(scalar(r#"STRLANG("chat", "en")"#), r#""chat"@en"#);
        assert_eq!(
            scalar(r#"STRDT("42", <http://www.w3.org/2001/XMLSchema#integer>)"#),
            r#""42"^^<http://www.w3.org/2001/XMLSchema#integer>"#
        );
    }

    #[test]
    fn langmatches_basic_ranges() {
        assert_eq!(lit(&scalar(r#"LANGMATCHES("en-US", "en")"#)), "true");
        assert_eq!(lit(&scalar(r#"LANGMATCHES("EN", "en")"#)), "true");
        assert_eq!(lit(&scalar(r#"LANGMATCHES("fr", "en")"#)), "false");
        assert_eq!(lit(&scalar(r#"LANGMATCHES("en", "*")"#)), "true");
        assert_eq!(lit(&scalar(r#"LANGMATCHES("", "*")"#)), "false");
    }

    #[test]
    fn similarity_jaro() {
        // Bare SIMILARITY is upstream's `doSimilarity` over the *term
        // strings*, so quotes and brackets take part in the comparison.
        let sim = |e: &str| -> f64 { lit(&scalar(e)).parse().unwrap() };
        let upstream = crate::analytics::gfun::metrics::jaro_similarity;
        assert_eq!(lit(&scalar(r#"SIMILARITY("abc", "abc")"#)), "1.0");
        // `"abc"` vs `"xyz"`: only the two quotes match: (2/5 + 2/5 + 2/2)/3.
        let v = sim(r#"SIMILARITY("abc", "xyz")"#);
        assert!((v - 0.6).abs() < 1e-6, "got {v}");
        // `"abc"` is no substring of `"abcdef"` (the closing quote differs):
        // four matches, no transposition: (4/8 + 4/5 + 4/4)/3.
        let v = sim(r#"SIMILARITY("abcdef", "abc")"#);
        assert!((v - 2.3 / 3.0).abs() < 1e-6, "got {v}");
        // Exactly the upstream port (f32 arithmetic, byte-wise), on term strings.
        assert_eq!(
            sim(r#"SIMILARITY("MARTHA", "MARHTA")"#),
            upstream("\"MARTHA\"", "\"MARHTA\"")
        );
        assert_eq!(
            sim("SIMILARITY(<http://ex/a>, <http://ex/c>)"),
            upstream("<http://ex/a>", "<http://ex/c>")
        );
        assert_eq!(
            sim(r#"SIMILARITY(?n, "Hello")"#),
            upstream("\"Hello World\"", "\"Hello\"")
        );
        assert_eq!(
            lit(&scalar("SIMILARITY(<http://ex/a>, <http://ex/a>)")),
            "1.0"
        );
        // The legacy gstore-rust SIMILARITY (lexical forms, textbook Jaro)
        // stays reachable as rs:SIMILARITY: "abc" is a substring of "abcdef"
        // there, (3/6 + 2)/3.
        let v = sim(r#"rs:SIMILARITY("abcdef", "abc")"#);
        assert!((v - 2.5 / 3.0).abs() < 1e-9, "got {v}");
        assert_eq!(lit(&scalar(r#"rs:SIMILARITY("abc", "xyz")"#)), "0.0");
    }

    // ---- numeric ----------------------------------------------------------

    #[test]
    fn rand_in_unit_interval() {
        for _ in 0..20 {
            let r: f64 = lit(&scalar("RAND()")).parse().unwrap();
            assert!((0.0..1.0).contains(&r), "RAND() out of range: {r}");
        }
    }

    // ---- date / time ------------------------------------------------------

    #[test]
    fn datetime_accessors() {
        assert_eq!(
            scalar(&format!("YEAR({DTL})")),
            r#""2011"^^<http://www.w3.org/2001/XMLSchema#integer>"#
        );
        assert_eq!(lit(&scalar(&format!("MONTH({DTL})"))), "1");
        assert_eq!(lit(&scalar(&format!("DAY({DTL})"))), "10");
        assert_eq!(lit(&scalar(&format!("HOURS({DTL})"))), "14");
        assert_eq!(lit(&scalar(&format!("MINUTES({DTL})"))), "45");
        // fractional seconds → xsd:double
        assert_eq!(lit(&scalar(&format!("SECONDS({DTL})"))), "13.815");
    }

    #[test]
    fn timezone_and_tz() {
        assert_eq!(
            scalar(&format!("TIMEZONE({DTL})")),
            r#""-PT5H"^^<http://www.w3.org/2001/XMLSchema#dayTimeDuration>"#
        );
        assert_eq!(scalar(&format!("TZ({DTL})")), r#""-05:00""#);
        // A zoneless dateTime has an empty TZ.
        assert_eq!(
            scalar(r#"TZ("2020-01-01T00:00:00"^^<http://www.w3.org/2001/XMLSchema#dateTime>)"#),
            r#""""#
        );
    }

    #[test]
    fn now_returns_a_recent_datetime() {
        let year: i64 = lit(&scalar("YEAR(NOW())")).parse().unwrap();
        assert!(year >= 2020, "NOW() year looks wrong: {year}");
    }

    // ---- constructors / terms --------------------------------------------

    #[test]
    fn iri_and_uri_constructors() {
        assert_eq!(scalar(r#"IRI("http://ex/z")"#), "<http://ex/z>");
        assert_eq!(scalar(r#"URI("http://ex/z")"#), "<http://ex/z>");
        // IRI of an IRI is the IRI unchanged.
        assert_eq!(scalar("IRI(<http://ex/q>)"), "<http://ex/q>");
    }

    #[test]
    fn bnode_uuid_struuid_shapes() {
        assert!(scalar("BNODE()").starts_with("_:"));
        // review query#5: BNODE(str) is a fresh node per solution now, not
        // "b" followed by a hash of the string, so only the kind is fixed.
        assert!(scalar(r#"BNODE("seed")"#).starts_with("_:"));
        let uuid = scalar("UUID()");
        assert!(
            uuid.starts_with("<urn:uuid:") && uuid.ends_with('>'),
            "{uuid}"
        );
        let struuid = lit(&scalar("STRUUID()"));
        assert_eq!(struuid.len(), 36);
        assert_eq!(struuid.matches('-').count(), 4);
        // version-4 nibble.
        assert_eq!(&struuid[14..15], "4");
    }

    // ---- hashing ----------------------------------------------------------

    #[test]
    fn hash_builtins_match_known_vectors() {
        assert_eq!(
            lit(&scalar(r#"MD5("abc")"#)),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            lit(&scalar(r#"SHA1("abc")"#)),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            lit(&scalar(r#"SHA256("abc")"#)),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(lit(&scalar(r#"SHA384("abc")"#)).len(), 96);
        assert_eq!(lit(&scalar(r#"SHA512("abc")"#)).len(), 128);
    }

    // ---- IF ---------------------------------------------------------------

    #[test]
    fn if_selects_branch_lazily() {
        assert_eq!(scalar(r#"IF(2 > 1, "yes", "no")"#), r#""yes""#);
        assert_eq!(scalar(r#"IF(2 < 1, "yes", "no")"#), r#""no""#);
        // The untaken branch is not evaluated, so its error does not propagate.
        assert_eq!(scalar(r#"IF(2 > 1, "ok", 1/0)"#), r#""ok""#);
    }

    // ---- FILTER integration ----------------------------------------------

    #[test]
    fn new_builtins_work_inside_filter() {
        assert_eq!(
            count(
                r#"<http://ex/a> <http://ex/name> ?n FILTER(STRSTARTS(SUBSTR(?n,1,5), "Hello"))"#
            ),
            1
        );
        assert_eq!(
            count(
                r#"<http://ex/a> <http://ex/name> ?n FILTER(LANGMATCHES("en", "*") && IF(1>0, true, false))"#
            ),
            1
        );
        assert_eq!(
            count(r#"<http://ex/a> <http://ex/name> ?n FILTER(SIMILARITY(?n, "zzz") > 0.9)"#),
            0
        );
    }

    // ---- gStore graph built-ins ------------------------------------------

    #[test]
    fn cycleboolean_detects_directed_cycle() {
        assert_eq!(lit(&scalar_on(false, "rs:CYCLEBOOLEAN()")), "false");
        assert_eq!(lit(&scalar_on(true, "rs:CYCLEBOOLEAN()")), "true");
        assert_eq!(lit(&scalar_on(true, "rs:SIMPLECYCLEBOOLEAN()")), "true");
    }

    #[test]
    fn shortestpathlen_counts_edges() {
        assert_eq!(
            lit(&scalar("rs:SHORTESTPATHLEN(<http://ex/a>, <http://ex/d>)")),
            "3"
        );
        assert_eq!(
            lit(&scalar("rs:SHORTESTPATHLEN(<http://ex/a>, <http://ex/a>)")),
            "0"
        );
        // d→a is unreachable in the acyclic graph ⇒ -1 sentinel.
        assert_eq!(
            lit(&scalar("rs:SHORTESTPATHLEN(<http://ex/d>, <http://ex/a>)")),
            "-1"
        );
    }

    #[test]
    fn khopreachable_respects_budget() {
        assert_eq!(
            lit(&scalar("rs:KHOPREACHABLE(<http://ex/a>, <http://ex/d>, 3)")),
            "true"
        );
        assert_eq!(
            lit(&scalar("rs:KHOPREACHABLE(<http://ex/a>, <http://ex/d>, 2)")),
            "false"
        );
        assert_eq!(
            lit(&scalar("rs:KHOPREACHABLE(<http://ex/a>, <http://ex/a>, 0)")),
            "true"
        );
    }

    // ---- extended graph-analytics built-ins ------------------------------

    #[test]
    fn sssp_serializes_the_path() {
        assert_eq!(
            lit(&scalar("rs:SSSP(<http://ex/a>, <http://ex/d>)")),
            "<http://ex/a> <http://ex/b> <http://ex/c> <http://ex/d>"
        );
        // Unreachable ⇒ empty (but bound) string.
        assert_eq!(lit(&scalar("rs:SSSP(<http://ex/d>, <http://ex/a>)")), "");
    }

    #[test]
    fn sssplen_aliases_shortestpathlen() {
        assert_eq!(
            lit(&scalar("rs:SSSPLEN(<http://ex/a>, <http://ex/d>)")),
            "3"
        );
        assert_eq!(
            lit(&scalar("rs:SSSPLEN(<http://ex/d>, <http://ex/a>)")),
            "-1"
        );
    }

    #[test]
    fn shortestpaths_counts_distinct_paths() {
        assert_eq!(
            lit(&scalar("rs:SHORTESTPATHS(<http://ex/a>, <http://ex/d>)")),
            "1"
        );
        assert_eq!(
            lit(&scalar("rs:SHORTESTPATHS(<http://ex/a>, <http://ex/a>)")),
            "1"
        );
    }

    #[test]
    fn khop_count_and_neighbor_and_all() {
        // a's out-edges: b, "Hello World", <dt> ⇒ 3 nodes at exactly 1 hop.
        assert_eq!(lit(&scalar("rs:KHOPCOUNT(<http://ex/a>, 1)")), "3");
        // Exactly 2 hops from a is just {c}.
        assert_eq!(lit(&scalar("rs:KHOPCOUNT(<http://ex/a>, 2)")), "1");
        assert_eq!(
            lit(&scalar("rs:KHOPNEIGHBOR(<http://ex/a>, 2)")),
            "<http://ex/c>"
        );
        assert_eq!(
            lit(&scalar("rs:KHOPNEIGHBOR(<http://ex/b>, 1)")),
            "<http://ex/c>"
        );
    }

    #[test]
    fn bfscount_counts_reachable() {
        // All reachable from a (excl. a): b, c, d, "Hello World", <dt> ⇒ 5.
        assert_eq!(lit(&scalar("rs:BFSCOUNT(<http://ex/a>)")), "5");
        assert_eq!(lit(&scalar("rs:BFSCOUNT(<http://ex/a>, 1)")), "3");
        assert_eq!(lit(&scalar("rs:BFSCOUNT(<http://ex/a>, 2)")), "4");
    }

    #[test]
    fn khop_enumerate_paths_serializes() {
        // From b: b→c and b→c→d.
        assert_eq!(
            lit(&scalar("KHOPENUMERATEPATH(<http://ex/b>, 2)")),
            "<http://ex/b> <http://ex/c> ; <http://ex/b> <http://ex/c> <http://ex/d>"
        );
    }

    #[test]
    fn wcc_membership_and_size() {
        // Every node hangs off a ⇒ one weakly-connected component of 6 nodes.
        assert_eq!(lit(&scalar("rs:WCC(<http://ex/a>, <http://ex/d>)")), "true");
        assert_eq!(lit(&scalar("rs:WCC(<http://ex/a>)")), "6");
    }

    #[test]
    fn community_builtins_group_the_graph() {
        // The whole graph is one connected blob ⇒ same label-prop community.
        assert_eq!(
            lit(&scalar("rs:LABELPROP(<http://ex/a>, <http://ex/d>)")),
            "true"
        );
        // Louvain returns a community size (≥ 1) for a known node.
        let sz: usize = lit(&scalar("rs:LOUVAIN(<http://ex/a>)")).parse().unwrap();
        assert!(sz >= 1);
    }

    #[test]
    fn triangle_and_clustering_are_zero_on_a_tree() {
        assert_eq!(lit(&scalar("rs:TRIANGLECOUNTING()")), "0");
        assert_eq!(lit(&scalar("rs:TRIANGLECOUNTING(<http://ex/a>)")), "0");
        // Acyclic fan/path ⇒ no closed triples ⇒ transitivity 0.0.
        assert_eq!(lit(&scalar("CLUSTERINGCOEFF()")), "0.0");
        assert_eq!(lit(&scalar("CLUSTERINGCOEFF(<http://ex/a>)")), "0.0");
    }

    #[test]
    fn centrality_builtins_rank_intermediate_nodes() {
        // A source node is never an intermediary ⇒ betweenness 0.
        let bc_a: f64 = lit(&scalar("rs:BETWEENNESSCENTRALITY(<http://ex/a>)"))
            .parse()
            .unwrap();
        let bc_b: f64 = lit(&scalar("rs:BETWEENNESSCENTRALITY(<http://ex/b>)"))
            .parse()
            .unwrap();
        assert_eq!(bc_a, 0.0);
        assert!(bc_b > 0.0);
        // a reaches five nodes ⇒ positive closeness.
        let cc_a: f64 = lit(&scalar("rs:CLOSENESSCENTRALITY(<http://ex/a>)"))
            .parse()
            .unwrap();
        assert!(cc_a > 0.0);
    }

    #[test]
    fn jaccard_and_node_similarity() {
        // JACCARDSIMILARITY is a dedicated graph function (literal-as-node is fine):
        // N(b) = {a, c}, N("Hello World") = {a}: intersection {a}, union {a, c}.
        assert_eq!(
            lit(&scalar(
                r#"rs:JACCARDSIMILARITY(<http://ex/b>, "Hello World")"#
            )),
            "0.5"
        );
        // Node-mode SIMILARITY requires BOTH args to be IRIs naming graph nodes;
        // a node vs itself has an identical neighbour set ⇒ 1.0. (Node mode
        // is the legacy gstore-rust SIMILARITY, rs:SIMILARITY; upstream's bare
        // SIMILARITY is string similarity.)
        assert_eq!(
            lit(&scalar("rs:SIMILARITY(<http://ex/a>, <http://ex/a>)")),
            "1.0"
        );
        // Regression (#3): two STORED LITERALS must use STRING similarity, not
        // node cosine. Both are objects of <a>, so node mode would wrongly report
        // a cosine of 1.0; string (Jaro) similarity of these very different
        // lexical forms is low.
        let s: f64 = lit(&scalar(
            r#"SIMILARITY("Hello World", "2011-01-10T14:45:13.815-05:00"^^<http://www.w3.org/2001/XMLSchema#dateTime>)"#
        ))
        .parse()
        .unwrap();
        assert!(
            s < 0.7,
            "stored literals must use string similarity, got {s}"
        );
        // String-mode SIMILARITY still works for non-node arguments.
        assert_eq!(lit(&scalar(r#"SIMILARITY("abc", "abc")"#)), "1.0");
    }

    #[test]
    fn degree_correlation_and_diameter() {
        let r: f64 = lit(&scalar("rs:DEGREECORRELATION()")).parse().unwrap();
        assert!(r.is_finite() && (-1.0..=1.0).contains(&r));
        // Undirected longest shortest path: leaf → a → b → c → d = 4.
        assert_eq!(lit(&scalar("rs:DIAMETERESTIMATION()")), "4");
    }

    #[test]
    fn ppr_prefers_the_source() {
        let self_score: f64 = lit(&scalar("rs:PPR(<http://ex/a>, <http://ex/a>)"))
            .parse()
            .unwrap();
        let far_score: f64 = lit(&scalar("rs:PPR(<http://ex/a>, <http://ex/d>)"))
            .parse()
            .unwrap();
        assert!(self_score > far_score);
        assert!(far_score >= 0.0);
    }

    #[test]
    fn graph_builtin_inside_filter() {
        // Keep only rows where a can reach d within 3 hops (it can).
        assert_eq!(
            count("<http://ex/a> <http://ex/name> ?n FILTER(rs:SSSPLEN(<http://ex/a>, <http://ex/d>) = 3)"),
            1
        );
    }

    /// The id → term / value memo serves an out-of-core dictionary only and
    /// is bounded by bytes, not entries: a FILTER and an ORDER BY … LIMIT 1
    /// (the bounded heap) that decode more large literals than the budget
    /// holds answer right while the memo stays within `MEMO_MAX_BYTES`; the
    /// sort of all 6,000 rows (a bulk sort, see `aggregate`) leaves it as it
    /// is, empty or full; over an in-memory dictionary nothing is memoized (its
    /// strings are borrowed).
    #[test]
    fn id_memo_is_byte_bounded_and_out_of_core_only() {
        use crate::kvstore::DiskStore;
        let path =
            std::env::temp_dir().join(format!("gstore_engine_id_memo_{}.kv", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("kv.wal"));
        let n = 6000usize;
        let tail = "x".repeat(1500);
        let mut text = String::new();
        for i in 0..n {
            text.push_str(&format!(
                "<http://ex/s{i}> <http://ex/d> \"{i} {tail}\" .\n"
            ));
        }
        let ds = DiskStore::build_str(&path, 256, &text).unwrap();
        let rows = |ev: &Evaluator<'_, DiskStore>, q: &str| match ev.evaluate(&parse(q).unwrap()) {
            Ok(QueryResult::Select(rs)) => rs.rows.len(),
            other => panic!("{other:?}"),
        };
        let filter = "SELECT ?s WHERE { ?s <http://ex/d> ?d FILTER(STRLEN(?d) > 0) }";
        let order = "SELECT ?s WHERE { ?s <http://ex/d> ?d } ORDER BY DESC(?d) LIMIT 1";
        let sort = "SELECT ?s WHERE { ?s <http://ex/d> ?d } ORDER BY DESC(?d)";
        let memo = |ev: &Evaluator<'_, DiskStore>| {
            let m = ev.memo.borrow();
            (m.bytes, m.terms.len(), m.values.len())
        };

        let lazy = ds.lazy_dictionary();
        let ev = Evaluator::new(&lazy, &ds);
        assert_eq!(rows(&ev, sort), n);
        assert_eq!(memo(&ev), (0, 0, 0), "a bulk sort memoizes nothing");
        assert_eq!(rows(&ev, filter), n);
        assert_eq!(rows(&ev, order), 1);
        let filled = memo(&ev);
        assert_eq!(rows(&ev, sort), n);
        assert_eq!(memo(&ev), filled, "a bulk sort leaves the memo alone");
        {
            let m = ev.memo.borrow();
            assert!(
                m.bytes > 0 && m.bytes <= MEMO_MAX_BYTES,
                "{} bytes",
                m.bytes
            );
            assert!(
                m.values.len() < n,
                "the byte budget stopped memoizing ({} values)",
                m.values.len()
            );
            let held: usize = m.values.values().flatten().map(|v| v.lexical().len()).sum();
            assert!(held <= MEMO_MAX_BYTES, "{held} bytes of values");
        }

        let mem = ds.dictionary().unwrap();
        let ev = Evaluator::new(&mem, &ds);
        assert_eq!(rows(&ev, filter), n);
        assert_eq!(rows(&ev, order), 1);
        assert_eq!(rows(&ev, sort), n);
        assert_eq!(memo(&ev), (0, 0, 0));
        drop(ev);
        drop(ds);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("kv.wal"));
    }
}

/// Per-pair join-method selection (gStore `Join::judge`): nested-loop vs hash.
#[cfg(test)]
mod join_method_tests {
    use super::*;
    use crate::model::IdTriple;
    use crate::query::optimizer::{judge, JoinMethod};

    /// A tiny side (highly selective) picks nested-loop; two sizeable sides pick
    /// the general hash join.
    #[test]
    fn judge_picks_per_pair_method() {
        // One row joined against many ⇒ nested-loop (min·max ≤ |L|+|R|).
        assert_eq!(judge(1, 100), JoinMethod::NestedLoop);
        assert_eq!(judge(100, 1), JoinMethod::NestedLoop);
        assert_eq!(judge(2, 2), JoinMethod::NestedLoop);
        // Two sizeable sides ⇒ hash (quadratic cost dominates the linear hash).
        assert_eq!(judge(50, 50), JoinMethod::Hash);
        assert_eq!(judge(10, 1000), JoinMethod::Hash);
        // Empty side: either way the result is empty; nested-loop is fine.
        assert_eq!(judge(0, 1000), JoinMethod::NestedLoop);
    }

    fn b(vals: &[(usize, u32)], width: usize) -> Binding {
        let mut row = Binding::unbound(width);
        for &(i, v) in vals {
            row[i] = Some(v);
        }
        row
    }

    /// The hash join's output order does not depend on the hasher: the fast
    /// deterministic one, randomly keyed SipHash and the nested loop agree
    /// row for row, with repeated keys on both sides and unbound slots.
    #[test]
    fn candidate_lookups_equal_the_filtered_predicate_scan() {
        // `extend` answers a `?s p ?o` scan from small candidate sets by
        // lookups: the same solutions, in the same order, as scanning the
        // predicate and filtering by the candidates.
        let mut state = 0xC0FFEE_u64;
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
        for round in 0..60 {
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
            let binding = Binding::unbound(2);
            let mut fast = Vec::new();
            ev.extend(&binding, &plan, &cands, &Members::default(), &mut fast);
            let mut slow = Vec::new();
            for (s, pr, o) in ev.candidate_triples(&binding, &plan) {
                if !cand_ok(&plan.s, s, &cands) || !cand_ok(&plan.o, o, &cands) {
                    continue;
                }
                let mut nb = binding.clone();
                if unify(&mut nb, &plan.s, s)
                    && unify(&mut nb, &plan.p, pr)
                    && unify(&mut nb, &plan.o, o)
                {
                    slow.push(nb);
                }
            }
            assert_eq!(fast, slow, "round {round}");
        }
    }

    #[test]
    fn all_variable_candidate_lookups_equal_the_filtered_scan() {
        // A `?s ?p ?o` pattern with few subject (or object) candidates — a
        // restricted all-variable pattern (round-1 review of sip-join) —
        // looks each candidate up: the same solutions, in the same
        // `(p, s, o)` order, as scanning the whole store and filtering.
        let mut state = 0x5EED_u64;
        let mut next = move |n: u32| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % u64::from(n)) as u32
        };
        let mut store = TripleStore::new();
        store.bulk_load((0..6000).map(|_| IdTriple::new(next(400), next(5), next(450))));
        let dict = Dictionary::new();
        let ev = Evaluator::new(&dict, &store);
        for round in 0..48 {
            let plan = PatPlan {
                s: Slot::Var(0),
                p: Slot::Var(1),
                o: Slot::Var(if round % 8 == 0 { 0 } else { 2 }),
            };
            let mut set = |n: u32, range: u32| -> Vec<u32> {
                let mut v: Vec<u32> = (0..n).map(|_| next(range)).collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            let mut cands = Candidates::default();
            match round % 4 {
                0 => {
                    cands.insert(0, set(12, 450).into());
                }
                1 => {
                    cands.insert(2, set(9, 450).into());
                }
                2 => {
                    cands.insert(0, set(30, 450).into());
                    cands.insert(2, set(300, 450).into());
                }
                _ => {
                    // Too many candidates to look up: the scan.
                    cands.insert(0, set(4000, 450).into());
                }
            }
            let binding = Binding::unbound(3);
            let mut fast = Vec::new();
            ev.extend(&binding, &plan, &cands, &Members::default(), &mut fast);
            let mut slow = Vec::new();
            for (s, pr, o) in ev.candidate_triples(&binding, &plan) {
                if !cand_ok(&plan.s, s, &cands) || !cand_ok(&plan.o, o, &cands) {
                    continue;
                }
                let mut nb = binding.clone();
                if unify(&mut nb, &plan.s, s)
                    && unify(&mut nb, &plan.p, pr)
                    && unify(&mut nb, &plan.o, o)
                {
                    slow.push(nb);
                }
            }
            assert!(round % 8 == 0 || !slow.is_empty(), "round {round}");
            assert_eq!(fast, slow, "round {round}");
        }
    }

    #[test]
    fn hash_join_builds_on_either_side_in_the_same_order() {
        // The table is built on the smaller side, the key is inline for up
        // to `INLINE_KEY_VARS` shared variables: every combination gives
        // the nested loop's left-major, right-minor rows, whatever the
        // hasher — with repeated keys on both sides and unbound slots.
        let mut state = 0x9ABC_u64;
        let mut next = move |n: u32| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % u64::from(n)) as u32
        };
        for (nl, nr) in [(40, 500), (500, 40), (250, 250), (0, 30), (30, 0)] {
            for k in [1usize, 2, INLINE_KEY_VARS, INLINE_KEY_VARS + 1] {
                let shared: Vec<usize> = (0..k).collect();
                // Each side binds a variable of its own (slot 6 or 7).
                let mut row = |own: usize| -> Binding {
                    let mut r = Binding::unbound(8);
                    for slot in r.iter_mut().take(k) {
                        *slot = (next(10) != 0).then(|| next(3));
                    }
                    r[own] = Some(next(1000));
                    r
                };
                let left: Vec<Binding> = (0..nl).map(|_| row(6)).collect();
                let right: Vec<Binding> = (0..nr).map(|_| row(7)).collect();
                let fx = join_sets_hash(&left, &right, &shared);
                let sip = join_sets_hash_with::<std::collections::hash_map::RandomState>(
                    &left, &right, &shared,
                );
                let nested = join_sets_nested(&left, &right, &shared);
                assert_eq!(fx, nested, "{nl} x {nr} on {k}");
                assert_eq!(sip, nested, "{nl} x {nr} on {k}");
                assert_eq!(fx.is_empty(), nl == 0 || nr == 0, "{nl} x {nr} on {k}");
            }
        }
    }

    #[test]
    fn hash_join_order_does_not_depend_on_the_hasher() {
        let mut state = 0x1234_5678_u64;
        let mut next = move |n: u32| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % u64::from(n)) as u32
        };
        for shared in [vec![0usize], vec![0, 1]] {
            let mut row = |n: u32| -> Binding {
                let mut r = Binding::unbound(4);
                r[0] = Some(next(n));
                r[1] = (next(4) != 0).then(|| next(3));
                r[2 + next(2) as usize] = Some(next(1000));
                r
            };
            let left: Vec<Binding> = (0..400).map(|_| row(25)).collect();
            let right: Vec<Binding> = (0..300).map(|_| row(25)).collect();
            let fx = join_sets_hash(&left, &right, &shared);
            let sip = join_sets_hash_with::<std::collections::hash_map::RandomState>(
                &left, &right, &shared,
            );
            let nested = join_sets_nested(&left, &right, &shared);
            assert!(!fx.is_empty());
            assert_eq!(fx, sip);
            assert_eq!(fx, nested);
        }
    }

    /// Both physical methods produce byte-for-byte identical output on the same
    /// inputs — selection only changes cost, never the result.
    #[test]
    fn hash_and_nested_agree() {
        // width-3 bindings, join on shared variable index 0.
        let left: Vec<Binding> = (0..40u32).map(|x| b(&[(0, x), (1, x + 1000)], 3)).collect();
        let right: Vec<Binding> = (0..40u32)
            .filter(|x| x % 2 == 0)
            .map(|x| b(&[(0, x), (2, x + 5000)], 3))
            .collect();
        let shared = vec![0usize];
        let via_hash = join_sets_hash(&left, &right, &shared);
        let via_nested = join_sets_nested(&left, &right, &shared);
        assert_eq!(via_hash, via_nested);
        // And both equal what the dispatcher returns (whichever method it chose).
        let via_dispatch = join_sets(&left, &[0, 1], &right, &[0, 2]);
        assert_eq!(via_dispatch, via_hash);
        // Sanity: 20 even subjects matched ⇒ 20 joined rows, fully bound.
        assert_eq!(via_hash.len(), 20);
        for row in &via_hash {
            assert!(row[0].is_some() && row[1].is_some() && row[2].is_some());
        }
    }

    /// End-to-end query whose join binds a 1-row selective pattern to a larger
    /// one. After the per-pair `judge` wiring the engine still produces the
    /// correct answer (the method choice is invisible to results).
    #[test]
    fn query_join_with_tiny_selective_side() {
        use crate::parser::sparql::parse;
        let mut d = Dictionary::new();
        let knows = d.intern_predicate(&Term::iri("http://ex/knows").dict_key());
        let age = d.intern_predicate(&Term::iri("http://ex/age").dict_key());
        let alice = d.intern_term(&Term::iri("http://ex/alice"));
        let xsdint = "http://www.w3.org/2001/XMLSchema#integer";
        // alice knows exactly one person, p7; 50 people have ages.
        let mut people = Vec::new();
        for i in 0..50u32 {
            people.push(d.intern_term(&Term::iri(format!("http://ex/p{i}"))));
        }
        let mut triples = vec![IdTriple::new(alice, knows, people[7])];
        for (i, &pid) in people.iter().enumerate() {
            let a = d.intern_term(&Term::typed_literal(format!("{i}"), xsdint));
            triples.push(IdTriple::new(pid, age, a));
        }
        let mut s = TripleStore::new();
        s.bulk_load(triples);

        let q = parse(
            "SELECT ?f ?a WHERE { <http://ex/alice> <http://ex/knows> ?f . ?f <http://ex/age> ?a }",
        )
        .unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 1);
        assert_eq!(rs.rows[0][0], Some("<http://ex/p7>".into()));
        assert_eq!(
            rs.rows[0][1],
            Some("\"7\"^^<http://www.w3.org/2001/XMLSchema#integer>".into())
        );
    }

    /// Drive the bushy binary-join executor (which routes through `join_sets`,
    /// hence `judge`) and confirm the result matches the left-deep pipeline on
    /// the same data — proving the method dispatch is wired into execution
    /// without changing results.
    #[test]
    fn bushy_execution_matches_left_deep() {
        use crate::parser::sparql::parse;
        // Two 2-stars joined by a bridge ⇒ the optimizer may pick a bushy tree,
        // executed via join_sets. Build entities so everything renders.
        let mut d = Dictionary::new();
        let ta = d.intern_predicate(&Term::iri("http://ex/ta").dict_key());
        let tb = d.intern_predicate(&Term::iri("http://ex/tb").dict_key());
        let tc = d.intern_predicate(&Term::iri("http://ex/tc").dict_key());
        let td = d.intern_predicate(&Term::iri("http://ex/td").dict_key());
        let bridge = d.intern_predicate(&Term::iri("http://ex/bridge").dict_key());
        let c900 = d.intern_term(&Term::iri("http://ex/c900"));
        let c901 = d.intern_term(&Term::iri("http://ex/c901"));
        let c902 = d.intern_term(&Term::iri("http://ex/c902"));
        let c903 = d.intern_term(&Term::iri("http://ex/c903"));
        let mut xs = Vec::new();
        for i in 0..30u32 {
            xs.push(d.intern_term(&Term::iri(format!("http://ex/x{i}"))));
        }
        let mut ys = Vec::new();
        for i in 0..30u32 {
            ys.push(d.intern_term(&Term::iri(format!("http://ex/y{i}"))));
        }
        let mut triples = Vec::new();
        for &x in &xs {
            triples.push(IdTriple::new(x, ta, c900));
            triples.push(IdTriple::new(x, tb, c901));
        }
        for &y in &ys {
            triples.push(IdTriple::new(y, tc, c902));
            triples.push(IdTriple::new(y, td, c903));
        }
        // one bridge edge x5 -> y9
        triples.push(IdTriple::new(xs[5], bridge, ys[9]));
        let mut s = TripleStore::new();
        s.bulk_load(triples);

        let q = parse(
            "SELECT ?x ?y WHERE {
                ?x <http://ex/ta> <http://ex/c900> .
                ?x <http://ex/tb> <http://ex/c901> .
                ?y <http://ex/tc> <http://ex/c902> .
                ?y <http://ex/td> <http://ex/c903> .
                ?x <http://ex/bridge> ?y .
             }",
        )
        .unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        // Exactly the bridged pair survives all five patterns.
        assert_eq!(rs.row_count(), 1);
        assert_eq!(rs.rows[0][0], Some("<http://ex/x5>".into()));
        assert_eq!(rs.rows[0][1], Some("<http://ex/y9>".into()));
    }
}

/// User-defined scalar functions (gStore `pfnQuery`, in-process registry).
#[cfg(test)]
mod pfn_tests {
    use super::*;
    use crate::model::IdTriple;
    use crate::parser::sparql::parse;
    use crate::query::FunctionRegistry;

    /// alice salary 2500 ; bob salary 3000.
    fn fixture() -> (Dictionary, TripleStore) {
        let mut d = Dictionary::new();
        let alice = d.intern_term(&Term::iri("http://ex/alice"));
        let bob = d.intern_term(&Term::iri("http://ex/bob"));
        let salary = d.intern_predicate(&Term::iri("http://ex/salary").dict_key());
        let xsdint = "http://www.w3.org/2001/XMLSchema#integer";
        let s2500 = d.intern_term(&Term::typed_literal("2500", xsdint));
        let s3000 = d.intern_term(&Term::typed_literal("3000", xsdint));
        let mut s = TripleStore::new();
        s.bulk_load(vec![
            IdTriple::new(alice, salary, s2500),
            IdTriple::new(bob, salary, s3000),
        ]);
        (d, s)
    }

    /// Register `myDouble(?x)` and use it in a SELECT projection.
    #[test]
    fn custom_function_in_select() {
        let (d, s) = fixture();
        let q = parse(
            "SELECT ?x (myDouble(?sal) AS ?d) WHERE { ?x <http://ex/salary> ?sal } ORDER BY ?sal",
        )
        .unwrap();
        let eval = Evaluator::new(&d, &s).with_function("myDouble", |args| {
            Some(Value::Double(args.first()?.as_f64()? * 2.0))
        });
        let rs = match eval.evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 2);
        // alice 2500 → 5000, bob 3000 → 6000 (rendered as xsd:double).
        assert!(rs.rows[0][1].as_ref().unwrap().contains("5000"));
        assert!(rs.rows[1][1].as_ref().unwrap().contains("6000"));
    }

    /// ORDER BY may sort by a variable that is *not* in the projection; the
    /// sort must happen before projection so LIMIT keeps the right row.
    #[test]
    fn order_by_non_projected_var_with_limit() {
        let (d, s) = fixture();
        let q = parse("SELECT ?x WHERE { ?x <http://ex/salary> ?sal } ORDER BY DESC(?sal) LIMIT 1")
            .unwrap();
        let eval = Evaluator::new(&d, &s);
        let rs = match eval.evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 1);
        // bob (3000) sorts above alice (2500) on ?sal, even though ?sal is not
        // selected — so the single kept row must be bob.
        assert!(rs.rows[0][0].as_ref().unwrap().contains("bob"));
    }

    /// ABS(i64::MIN) must widen instead of panicking (debug) / wrapping (release).
    #[test]
    fn abs_of_i64_min_widens_without_panic() {
        let mut d = Dictionary::new();
        let n = d.intern_term(&Term::iri("http://ex/n"));
        let p = d.intern_predicate(&Term::iri("http://ex/v").dict_key());
        let xsdint = "http://www.w3.org/2001/XMLSchema#integer";
        let min = d.intern_term(&Term::typed_literal("-9223372036854775808", xsdint));
        let mut s = TripleStore::new();
        s.bulk_load(vec![IdTriple::new(n, p, min)]);
        let q = parse("SELECT (ABS(?x) AS ?a) WHERE { ?s <http://ex/v> ?x }").unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 1);
        assert!(rs.rows[0][0]
            .as_ref()
            .unwrap()
            .contains("9223372036854775808"));
    }

    /// Use a custom predicate function inside a FILTER (case-insensitive name).
    #[test]
    fn custom_function_in_filter() {
        let (d, s) = fixture();
        let q =
            parse("SELECT ?x WHERE { ?x <http://ex/salary> ?sal . FILTER(isHigh(?sal)) }").unwrap();
        let mut reg = FunctionRegistry::new();
        reg.register("isHigh", |args| {
            Some(Value::Bool(args.first()?.as_f64()? > 2800.0))
        });
        let rs = match Evaluator::new(&d, &s)
            .with_functions(reg)
            .evaluate(&q)
            .unwrap()
        {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        // Only bob (3000) passes.
        assert_eq!(rs.row_count(), 1);
        assert_eq!(rs.rows[0][0], Some("<http://ex/bob>".into()));
    }

    /// An unregistered function name still errors (the solution is dropped),
    /// matching the pre-registry behaviour for unknown built-ins.
    #[test]
    fn unknown_function_excludes_solution() {
        let (d, s) = fixture();
        let q =
            parse("SELECT ?x (noSuchFn(?sal) AS ?d) WHERE { ?x <http://ex/salary> ?sal }").unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        // Rows still appear (the BGP matches) but ?d is unbound everywhere.
        assert_eq!(rs.row_count(), 2);
        assert!(rs.rows.iter().all(|r| r[1].is_none()));
    }

    /// Large conjunctive query (20 patterns) exercises the greedy+2-opt planner
    /// path (n > the exact-DP cap) and still returns the correct unique answer.
    #[test]
    fn large_bgp_20_patterns_correct() {
        use crate::parser::sparql::parse;
        let mut d = Dictionary::new();
        // 21 chain nodes n0..n20 and 20 predicates p0..p19.
        let mut nodes = Vec::new();
        for i in 0..=20u32 {
            nodes.push(d.intern_term(&Term::iri(format!("http://ex/n{i}"))));
        }
        let mut preds = Vec::new();
        for i in 0..20u32 {
            preds.push(d.intern_predicate(&Term::iri(format!("http://ex/p{i}")).dict_key()));
        }
        let mut triples = Vec::new();
        // the unique satisfying chain n0 -p0-> n1 -p1-> ... -p19-> n20
        for i in 0..20usize {
            triples.push(IdTriple::new(nodes[i], preds[i], nodes[i + 1]));
        }
        // distractors: dead-end edges under each predicate that cannot chain.
        for i in 0..20u32 {
            let dead = d.intern_term(&Term::iri(format!("http://ex/dead{i}")));
            for j in 0..5u32 {
                let src = d.intern_term(&Term::iri(format!("http://ex/junk{i}_{j}")));
                triples.push(IdTriple::new(src, preds[i as usize], dead));
            }
        }
        let mut s = TripleStore::new();
        s.bulk_load(triples);

        // Build the 20-pattern chain query.
        let mut where_clause = String::new();
        for i in 0..20 {
            where_clause.push_str(&format!("?a{i} <http://ex/p{i}> ?a{} . ", i + 1));
        }
        let q = parse(&format!("SELECT ?a0 ?a20 WHERE {{ {where_clause} }}")).unwrap();
        let rs = match Evaluator::new(&d, &s).evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        assert_eq!(rs.row_count(), 1, "exactly one chain should match");
        assert_eq!(rs.rows[0][0], Some("<http://ex/n0>".into()));
        assert_eq!(rs.rows[0][1], Some("<http://ex/n20>".into()));
    }

    /// A registered name never shadows a real built-in (built-ins win).
    #[test]
    fn builtin_takes_precedence() {
        let (d, s) = fixture();
        let q =
            parse("SELECT (ABS(-5) AS ?r) WHERE { ?x <http://ex/salary> ?sal } LIMIT 1").unwrap();
        let eval = Evaluator::new(&d, &s).with_function("ABS", |_| Some(Value::Int(999)));
        let rs = match eval.evaluate(&q).unwrap() {
            QueryResult::Select(rs) => rs,
            other => panic!("expected SELECT, got {other:?}"),
        };
        // Real ABS(-5)=5, not the custom 999.
        assert!(rs.rows[0][0].as_ref().unwrap().contains('5'));
        assert!(!rs.rows[0][0].as_ref().unwrap().contains("999"));
    }
}

/// Advanced graph functions inside the evaluator: CSR sourcing, cancellation
/// and the cast helpers (end-to-end behaviour: `tests/dt_gfun_e2e.rs`).
#[cfg(test)]
mod gfun_engine_tests {
    use super::*;
    use crate::model::IdTriple;
    use crate::parser::sparql::parse;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;

    /// `a -p-> b -p-> c`.
    fn fixture() -> (Dictionary, TripleStore) {
        let mut d = Dictionary::new();
        let a = d.intern_term(&Term::iri("http://ex/a"));
        let b = d.intern_term(&Term::iri("http://ex/b"));
        let c = d.intern_term(&Term::iri("http://ex/c"));
        let p = d.intern_predicate(&Term::iri("http://ex/p").dict_key());
        let mut s = TripleStore::new();
        s.bulk_load(vec![IdTriple::new(a, p, b), IdTriple::new(b, p, c)]);
        (d, s)
    }

    fn cells(r: QueryResult) -> Vec<Vec<Option<String>>> {
        match r {
            QueryResult::Select(rs) => rs.rows,
            other => panic!("expected SELECT, got {other:?}"),
        }
    }

    const TWO_FNS: &str = "SELECT (kHopCount(<http://ex/a>, true, 2, {}) AS ?k) \
                           (bfsCount(?x, true, {}) AS ?b) WHERE { ?x <http://ex/p> ?y }";

    #[test]
    fn without_a_provider_the_evaluator_builds_its_own_csr() {
        let (d, s) = fixture();
        let q = parse("SELECT (SSSPLen(<http://ex/a>, true, {}) AS ?r) WHERE {}").unwrap();
        let rows = cells(Evaluator::new(&d, &s).evaluate(&q).unwrap());
        assert_eq!(rows.len(), 1);
        let cell = rows[0][0].clone().unwrap();
        let Ok(Term::Literal {
            value,
            datatype: None,
            lang: None,
        }) = crate::parser::ntriples::parse_term(&cell)
        else {
            panic!("not a plain literal: {cell}")
        };
        assert_eq!(
            value,
            // Upstream's order (an `unordered_map` walk), see gfun::paths.
            r#"{"paths":[{"src":"<http://ex/a>","dst":"<http://ex/c>","length":2},{"src":"<http://ex/a>","dst":"<http://ex/b>","length":1},{"src":"<http://ex/a>","dst":"<http://ex/a>","length":0}]}"#
        );
    }

    #[test]
    fn the_provider_is_asked_once_per_query_and_only_when_needed() {
        let (d, s) = fixture();
        let calls = Cell::new(0);
        let shared = Arc::new(CsrGraph::build(&s).unwrap());
        let provider = || {
            calls.set(calls.get() + 1);
            Ok(Arc::clone(&shared))
        };
        let ev = Evaluator::new(&d, &s).with_csr_provider(&provider);
        // Two functions (the second over two rows) share one CSR.
        let rows = cells(ev.evaluate(&parse(TWO_FNS).unwrap()).unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(calls.get(), 1);
        // No graph function, no CSR.
        let ev = Evaluator::new(&d, &s).with_csr_provider(&provider);
        ev.evaluate(&parse("SELECT ?x WHERE { ?x <http://ex/p> ?y }").unwrap())
            .unwrap();
        assert_eq!(calls.get(), 1);
        // A failing provider fails the query.
        let failing = || Err(GStoreError::Database("no CSR".into()));
        let ev = Evaluator::new(&d, &s).with_csr_provider(&failing);
        let e = ev.evaluate(&parse(TWO_FNS).unwrap()).unwrap_err();
        assert!(e.to_string().contains("no CSR"), "{e}");
    }

    #[test]
    fn graph_functions_run_under_the_evaluators_cancel_flag() {
        let (d, s) = fixture();
        let flag = Arc::new(AtomicBool::new(true));
        let ev = Evaluator::new(&d, &s).with_cancel(Arc::clone(&flag));
        let Query::Select(q) = parse(TWO_FNS).unwrap() else {
            unreachable!()
        };
        let items = graph_fn_items(&q).unwrap();
        let layout = VarLayout::build(&q.pattern);
        // `eval_graph_fn` (behind `eval_proj_call`) does not check the flag
        // itself: the library does, through the context the evaluator hands it.
        let r = ev.eval_proj_call(&items[0].call, &[], &layout, &HashSet::new(), true);
        assert!(matches!(r, Err(GStoreError::Cancelled)), "{r:?}");
        flag.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(ev
            .eval_proj_call(&items[0].call, &[], &layout, &HashSet::new(), true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn upstream_projection_length_counts_unprojected_order_by_variables() {
        let len = |q: &str| match parse(q).unwrap() {
            Query::Select(s) => upstream_projection_len(&s),
            _ => unreachable!(),
        };
        let f = "(WCC({}) AS ?w)";
        assert_eq!(len(&format!("SELECT {f} WHERE {{ ?x ?p ?y }}")), 1);
        assert_eq!(
            len(&format!("SELECT {f} WHERE {{ ?x ?p ?y }} ORDER BY ?w")),
            1
        );
        assert_eq!(
            len(&format!(
                "SELECT {f} WHERE {{ ?x ?p ?y }} ORDER BY ?x DESC(?y)"
            )),
            3
        );
        assert_eq!(
            len(&format!(
                "SELECT ?x {f} WHERE {{ ?x ?p ?y }} ORDER BY (STR(?x))"
            )),
            2
        );
        assert!(pattern_is_trivially_empty(&GraphPattern::Empty));
        assert!(pattern_is_trivially_empty(&GraphPattern::Bgp(Vec::new())));
    }

    #[test]
    fn cast_helpers() {
        assert_eq!(parse_xsd_double("1e3"), Some(1000.0));
        assert_eq!(parse_xsd_double(" -.5E-1 "), Some(-0.05));
        assert_eq!(parse_xsd_double("+INF"), Some(f64::INFINITY));
        assert!(parse_xsd_double("NaN").unwrap().is_nan());
        for bad in [
            "inf", "Infinity", "nan", "1e", "e3", "1.2.3", "", "0x10", "1_000",
        ] {
            assert_eq!(parse_xsd_double(bad), None, "{bad}");
        }
        assert!(is_integer_lexical("+12"));
        assert!(!is_integer_lexical("-") && !is_integer_lexical("1.0"));
        assert!(is_decimal_lexical(".5") && is_decimal_lexical("5."));
        assert!(!is_decimal_lexical("."));
        assert_eq!(xsd_float_lexical(0.1), "0.1");
        assert_eq!(xsd_float_lexical(f64::NEG_INFINITY), "-INF");
        assert_eq!(xsd_float_lexical(1e40), "INF");
        assert_eq!(split_date_tz("2020-01-01"), ("2020-01-01", ""));
        assert_eq!(split_date_tz("-0044-03-15"), ("-0044-03-15", ""));
        assert_eq!(split_date_tz("2020-01-01Z"), ("2020-01-01", "Z"));
        assert_eq!(split_date_tz("2020-01-01-05:00"), ("2020-01-01", "-05:00"));
        assert_eq!(
            split_date_tz("2020-01-01T10:00:00"),
            ("2020-01-01T10:00:00", "")
        );
        assert_eq!(
            split_date_tz("2020-01-01T10:00:00.5+01:30"),
            ("2020-01-01T10:00:00.5", "+01:30")
        );
        assert_eq!(iri_local_name("http://ex/fn#double"), "double");
        assert_eq!(iri_local_name("http://ex/fn/double"), "double");
        assert_eq!(iri_local_name("urn:x:double"), "double");
        assert_eq!(
            XsdCast::from_iri(&format!("{XSD_NS}integer")),
            Some(XsdCast::Integer)
        );
        assert_eq!(XsdCast::from_iri(&format!("{XSD_NS}Integer")), None);
    }
}

#[cfg(test)]
#[path = "candidate_scan_tests.rs"]
mod candidate_scan_tests;

#[cfg(test)]
#[path = "vs_policy_tests.rs"]
mod vs_policy_tests;
