//! FILTER pushdown: the conjuncts of a FILTER over a BGP checked inside the
//! BGP's joins, as soon as their variables are bound — the same solutions,
//! in the same order, for less work.
//!
//! A FILTER used to be applied after its BGP had been joined in full: a
//! selective `FILTER(?y = 1975 && ?r >= 7)` over three patterns still paid
//! for extending every partial solution by every pattern. Here the FILTER is
//! split into its top-level `&&` conjuncts, and each conjunct that can move
//! is checked on the partial solutions of the first join step that binds
//! all its variables.
//!
//! # Which conjuncts move
//!
//! A conjunct is *pushed* when its value depends only on the variables it
//! mentions ([`Evaluator::expr_pushable`]: variables, constants, `&&`,
//! `||`, `!`, unary and arithmetic operators, comparisons, `IN`, XSD casts
//! and the pure built-ins of `PURE_BUILTINS` — never `EXISTS`, an
//! aggregate, `RAND`, `NOW`, `UUID`, `STRUUID`, `BNODE`, a graph built-in,
//! a user function, `PFN` or an advanced graph function) and every variable
//! it mentions is one the BGP's patterns bind. A BGP binds each of its
//! variables in every solution, so once a partial solution binds a
//! conjunct's variables, the conjunct has the value there it would have on
//! every complete solution extending it: dropping the partial solution
//! drops exactly the complete solutions the FILTER would drop, and the
//! others keep their order (the joins emit the extensions of each partial
//! solution in turn; the drop is a stable compaction).
//!
//! Nothing is pushed — the FILTER is evaluated after the BGP, exactly as
//! before — when the BGP has a mixed predicate variable
//! (`VarLayout::pred_alias`), when a conjunct that would stay behind is
//! volatile (`expr_is_volatile`: evaluated on fewer solutions, a `RAND()`
//! would give the survivors other values), or when pushdown is off
//! ([`filter_pushdown_on_this_thread`]). The conjuncts that do not move
//! stay at the end, per FILTER expression and in their order, each
//! expression's remaining conjuncts all evaluated as `&&` evaluates them —
//! on the solutions the pushed ones let through. So an error only such a
//! conjunct raises (an `EXISTS` whose pattern holds a failing `SERVICE`) is
//! no longer reported for a solution a pushed conjunct rejects, which
//! `&&`'s semantics allow (false `&&` error is false).
//!
//! # Where they are checked
//!
//! * **Left-deep plan** (both executors): after the first step whose
//!   patterns cover the conjunct's variables (a conjunct without variables:
//!   after the first step) — the materializing pipeline compacts the
//!   step's new rows a batch at a time, in order, the streaming executor
//!   checks a row before going deeper.
//! * **Bushy plan**: at every *lowest* node of the join tree covering the
//!   conjunct — a node covers it when its leaves' patterns bind all its
//!   variables, and a node is lowest when neither child covers it (a
//!   conjunct of one variable that two leaves bind is checked at both
//!   leaves). The materializing evaluator filters a node's rows before they
//!   are joined further; the streaming executor checks the rows of its
//!   streamed left operands and of the joins, and the materialized right
//!   operands are filtered as the materializing evaluator does.
//! * **FILTER over BIND** (`FILTER(...)` over `BIND(e AS ?k)` over a BGP,
//!   or a chain of BINDs over one): the pushed-to-be conjuncts that do not
//!   mention `?k` move below the BIND (and so into the BGP), when `e` is
//!   pushable itself and no conjunct is volatile; the BIND then extends
//!   only the solutions that pass them. The conjuncts mentioning `?k` stay
//!   above it.
//! * **Sideways information passing** (`sip`): a restricted BGP under a
//!   FILTER gets the same pushdown, with the same plan as its full
//!   evaluation.
//!
//! A pushed conjunct of one variable remembers its verdict per value of
//! the variable, for up to 4096 values (`Verdicts`): over millions of
//! partial solutions with a few hundred distinct years, `?y >= 1975` is
//! evaluated once per year. And one that tests variables against constants
//! is *compiled* (`Check`) once it has been evaluated a few times: its
//! operands are not looked up and parsed again for each solution. An equality
//! only terms known beforehand can satisfy (`= "x"`, `= <iri>`, `sameTerm`,
//! `IN` over such) compares ids and reads no string at all; a comparison, `IN`
//! and `NOT IN` over any constants (looked up, however many they are), and
//! `CONTAINS`, `STRSTARTS`, `STRENDS` and `REGEX`, alone or under `||`, are
//! decided on the dictionary's string, without building a term (module
//! `term_test`). Where the dictionary is on disk, the materializing pipeline
//! has these tested for the terms of a batch of rows together, one conjunct after
//! the other (module `term_batch`). The verdict is that of the expression in every
//! case.
//!
//! # Before the joins
//!
//! What the conjuncts of one variable admit is often known without reading a
//! triple: the ids an equality admits, or the few values the variable has at
//! all, each tested once. Module `value_sets` cuts the start of the plan to
//! them ([`Evaluator::cut_to_values`]) — after the plan is chosen, so that the
//! solutions keep their order — and where it found *all* values that pass,
//! membership stands for the variable's conjuncts here
//! ([`BgpFilter::schedule`]).
//!
//! # Filter estimates
//!
//! The pushed conjuncts that compare a BGP variable with a constant (`=`,
//! `sameTerm`, `IN`, `<`, `<=`, `>`, `>=`) are handed to the optimizer as
//! [`FilterEstimates`] (see the optimizer's module docs: a step costs its
//! unfiltered output and passes on the estimated survivors; a plan chosen
//! with them is kept only within a bound on the triples it scans in full).
//! They are part of the plan cache's key; the plan chosen without them is
//! cached under the plain key as before, so a BGP with the same patterns
//! elsewhere in the query reuses the same plan it would have reused before.
//! Both executors, DP-B's solution positions and the restricted evaluation
//! prepare the BGP with the same estimates, so they run the same plan.
//!
//! The estimates can change a BGP's plan, and so the order of its
//! solutions — the one order change of this module. It happens only where
//! all of these hold: the FILTER is directly over a BGP, or over a chain
//! of BINDs of pushable expressions over one (not an OPTIONAL's own
//! FILTER, its left-join condition), and none of its conjuncts is
//! volatile; the BGP has at least two patterns, is not a constant star of
//! up to three patterns and has no mixed predicate variable; a pushed
//! conjunct compares a BGP variable with a constant as above; and the
//! estimates pick another plan within the scan bound. The BGP's solutions
//! are then the same, in another order — and so is what follows from
//! their order: the order of the query's solutions where `ORDER BY` does
//! not fix it (all of them without `ORDER BY`, ties with it), the rows a
//! `LIMIT` / `OFFSET` slice keeps (also a sub-SELECT's), the order of
//! `GROUP BY` groups and the values of `GROUP_CONCAT` and `SAMPLE`, each
//! as valid under SPARQL as before.

use std::cell::{Cell, OnceCell, RefCell};

use super::key_bound::{Bound, Derived};
use super::term_test::{term_slot, TermTests};
use super::topk::{Flow, Sink};
use super::value_sets::Reader;
use super::*;

/// How FILTERs are pushed into BGPs on this thread
/// ([`filter_pushdown_on_this_thread`]). A test and benchmark hook, not an
/// API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterPushdown {
    /// Never: every FILTER runs after its pattern (the behaviour before).
    Off,
    /// Conjuncts pushed (into BGPs and below BINDs), no filter estimates:
    /// every plan is the one chosen without FILTERs.
    Push,
    /// Pushed, with filter estimates within the scan bound (the default).
    On,
    /// Pushed, with filter estimates and no scan bound (a plan chosen with
    /// the estimates is always kept).
    Unbounded,
}

thread_local! {
    /// See [`filter_pushdown_on_this_thread`].
    static PUSHDOWN: std::cell::Cell<FilterPushdown> =
        const { std::cell::Cell::new(FilterPushdown::On) };
}

/// Set the [`FilterPushdown`] of this thread until the returned guard is
/// dropped (the previous mode is then restored). A test hook: the
/// differential tests compare the modes.
#[doc(hidden)]
pub fn filter_pushdown_on_this_thread(mode: FilterPushdown) -> FilterPushdownGuard {
    FilterPushdownGuard {
        previous: PUSHDOWN.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`FilterPushdown`] of this thread when dropped
/// ([`filter_pushdown_on_this_thread`]). The guard is `!Send`: dropped on
/// another thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct FilterPushdownGuard {
    previous: FilterPushdown,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for FilterPushdownGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = PUSHDOWN.try_with(|m| m.set(previous));
    }
}

/// The [`FilterPushdown`] of this thread.
fn mode() -> FilterPushdown {
    PUSHDOWN
        .try_with(std::cell::Cell::get)
        .unwrap_or(FilterPushdown::On)
}

/// The bound on a plan chosen with filter estimates
/// ([`ESTIMATE_SCAN_LIMIT`](optimizer::ESTIMATE_SCAN_LIMIT)); `None` under
/// [`FilterPushdown::Unbounded`].
pub(super) fn estimate_scan_limit() -> Option<f64> {
    (mode() != FilterPushdown::Unbounded).then_some(optimizer::ESTIMATE_SCAN_LIMIT)
}

/// The built-ins whose value depends on their arguments only (sorted, for a
/// binary search): no per-query or per-call state (`NOW`, `RAND`, `BNODE`,
/// `UUID`, `STRUUID`) and no graph computation (the graph built-ins).
const PURE_BUILTINS: &[&str] = &[
    "ABS",
    "BOUND",
    "CEIL",
    "COALESCE",
    "CONCAT",
    "CONTAINALL",
    "CONTAINANY",
    "CONTAINS",
    "DATATYPE",
    "DAY",
    "ENCODE_FOR_URI",
    "FLOOR",
    "HOURS",
    "IF",
    "IRI",
    "ISBLANK",
    "ISIRI",
    "ISLITERAL",
    "ISNUMERIC",
    "ISURI",
    "LANG",
    "LANGMATCHES",
    "LCASE",
    "MD5",
    "MINUTES",
    "MONTH",
    "REGEX",
    "REPLACE",
    "ROUND",
    "SAMETERM",
    "SECONDS",
    "SHA1",
    "SHA256",
    "SHA384",
    "SHA512",
    "SIMILARITY",
    "STR",
    "STRAFTER",
    "STRBEFORE",
    "STRDT",
    "STRENDS",
    "STRLANG",
    "STRLEN",
    "STRSTARTS",
    "SUBSTR",
    "TIMEZONE",
    "TZ",
    "UCASE",
    "URI",
    "YEAR",
];

/// The FILTER conjuncts of one pattern, by the FILTER expression they come
/// from: each inner list is one expression's top-level `&&` operands, left
/// to right (evaluating them all and requiring each to be true is
/// evaluating the expression).
type Groups<'f> = Vec<Vec<&'f Expr>>;

/// The top-level `&&` operands of `e`, left to right.
fn conjuncts<'f>(e: &'f Expr, out: &mut Vec<&'f Expr>) {
    match e {
        Expr::And(a, b) => {
            conjuncts(a, out);
            conjuncts(b, out);
        }
        _ => out.push(e),
    }
}

/// The conjuncts of the FILTER expressions `filters` (see [`Groups`]).
fn groups_of(filters: &[Expr]) -> Groups<'_> {
    filters
        .iter()
        .map(|f| {
            let mut c = Vec::new();
            conjuncts(f, &mut c);
            c
        })
        .collect()
}

/// The variable indices `e` mentions (`None` when one is not in the
/// layout).
fn expr_var_indices(e: &Expr, layout: &VarLayout) -> Option<Vec<usize>> {
    let mut vars = Vec::new();
    let mut known = true;
    each_expr_var(e, &mut |name| match layout.index.get(name) {
        Some(&v) if !vars.contains(&v) => vars.push(v),
        Some(_) => {}
        None => known = false,
    });
    known.then_some(vars)
}

/// Whether `e` mentions variable `name` (outside nested patterns).
fn mentions(e: &Expr, name: &str) -> bool {
    let mut found = false;
    each_expr_var(e, &mut |n| found |= n == name);
    found
}

/// What the FILTER conjuncts left at the end of a BGP are.
enum Rest<'f> {
    /// The FILTER expressions as written (nothing was pushed).
    Whole(&'f [Expr]),
    /// Per FILTER expression, its conjuncts not pushed (see [`Groups`]).
    Groups(Groups<'f>),
}

/// A FILTER over a BGP split for pushdown (see the [module docs](self)).
pub(super) struct BgpFilter<'f> {
    /// The pushed conjuncts, each with the variables it mentions.
    pushed: Vec<(&'f Expr, Vec<usize>)>,
    /// What is checked on the BGP's complete solutions.
    rest: Rest<'f>,
    /// The pushed conjuncts the optimizer can estimate.
    pub(super) estimates: FilterEstimates,
}

impl BgpFilter<'_> {
    /// Whether no conjunct is pushed.
    pub(super) fn is_inert(&self) -> bool {
        self.pushed.is_empty()
    }

    /// Whether a conjunct is left for the complete solutions.
    pub(super) fn has_rest(&self) -> bool {
        match &self.rest {
            Rest::Whole(filters) => !filters.is_empty(),
            Rest::Groups(groups) => !groups.is_empty(),
        }
    }

    /// The variables of entities and literals that a pushed conjunct mentions
    /// alone, by slot, each with those conjuncts.
    pub(super) fn tests_of_one_variable(&self, layout: &VarLayout) -> Vec<(usize, Vec<&Expr>)> {
        let mut tests: Vec<(usize, Vec<&Expr>)> = Vec::new();
        for (c, vars) in &self.pushed {
            let &[v] = vars.as_slice() else { continue };
            if layout.is_pred[v] {
                continue;
            }
            match tests.iter_mut().find(|(w, _)| *w == v) {
                Some((_, of_v)) => of_v.push(c),
                None => tests.push((v, vec![c])),
            }
        }
        tests.sort_by_key(|(v, _)| *v);
        tests
    }

    /// The variables of each pushed conjunct, by slot.
    pub(super) fn pushed_vars(&self) -> impl Iterator<Item = &[usize]> {
        self.pushed.iter().map(|(_, vars)| vars.as_slice())
    }

    /// Where each pushed conjunct is checked under the plan `exec` of the
    /// compiled patterns `plans` (see the [module docs](self)). Where the
    /// values that pass all conjuncts of a variable are `known`, membership
    /// stands for those conjuncts, checked once.
    pub(super) fn schedule<'b>(
        &'b self,
        plans: &[PatPlan],
        exec: &ExecPlan,
        known: &[(usize, Vec<u32>)],
        layout: &'b VarLayout,
    ) -> Schedule<'b> {
        let checks: Vec<LazyCheck> = self.pushed.iter().map(|_| LazyCheck::default()).collect();
        // The conjuncts of a known variable after the first need no check.
        let mut settled = vec![false; self.pushed.len()];
        for (v, ids) in known {
            let of_v = (0..self.pushed.len()).filter(|&c| self.pushed[c].1 == [*v]);
            for (i, c) in of_v.enumerate() {
                if i == 0 {
                    let _ = checks[c].check.set(Check::Is(*v, IdSet::new(ids)));
                } else {
                    settled[c] = true;
                }
            }
        }
        let verdicts = self
            .pushed
            .iter()
            .map(|(_, vars)| match vars.as_slice() {
                &[v] => Verdicts::By(v, HashMap::default()),
                _ => Verdicts::None,
            })
            .collect();
        let mut sched = Schedule {
            filter: self,
            layout,
            steps: Vec::new(),
            nodes: Vec::new(),
            verdicts: RefCell::new(verdicts),
            checks,
        };
        if self.pushed.is_empty() {
            return sched;
        }
        match &exec.tree {
            Some(tree) => {
                for (c, (_, vars)) in self.pushed.iter().enumerate() {
                    if !settled[c] {
                        place_in_tree(tree, plans, vars, c, &mut sched.nodes);
                    }
                }
                sched.nodes.sort_unstable();
            }
            None => {
                sched.steps = vec![Vec::new(); exec.order.len()];
                let mut bound: Vec<usize> = Vec::new();
                let mut placed = settled;
                for (k, &pi) in exec.order.iter().enumerate() {
                    for v in optimizer::plan_vars(&plans[pi]) {
                        if !bound.contains(&v) {
                            bound.push(v);
                        }
                    }
                    for (c, (_, vars)) in self.pushed.iter().enumerate() {
                        if !placed[c] && vars.iter().all(|v| bound.contains(v)) {
                            placed[c] = true;
                            sched.steps[k].push(c);
                        }
                    }
                }
                // Every variable of a pushed conjunct is the BGP's: covered
                // by the last step at the latest.
                if let Some(last) = sched.steps.last_mut() {
                    for (c, done) in placed.iter().enumerate() {
                        if !done {
                            last.push(c);
                        }
                    }
                }
            }
        }
        sched
    }
}

/// Record conjunct `c` (variables `vars`) at the lowest nodes of `tree`
/// covering it (see the [module docs](self)), keyed by each node's leaf
/// mask.
fn place_in_tree(
    tree: &JoinTree,
    plans: &[PatPlan],
    vars: &[usize],
    c: usize,
    out: &mut Vec<(u64, usize)>,
) {
    if let JoinTree::Join(l, r) = tree {
        let (cl, cr) = (covers(l, plans, vars), covers(r, plans, vars));
        if cl {
            place_in_tree(l, plans, vars, c, out);
        }
        if cr {
            place_in_tree(r, plans, vars, c, out);
        }
        if cl || cr {
            return;
        }
    }
    out.push((tree_mask(tree), c));
}

/// Whether the patterns of `tree`'s leaves bind every variable of `vars`.
fn covers(tree: &JoinTree, plans: &[PatPlan], vars: &[usize]) -> bool {
    let mut leaves = Vec::new();
    tree_leaf_list(tree, &mut leaves);
    vars.iter().all(|v| {
        leaves
            .iter()
            .any(|&i| optimizer::plan_vars(&plans[i]).contains(v))
    })
}

/// The leaves of `tree`, left to right.
pub(super) fn tree_leaf_list(tree: &JoinTree, out: &mut Vec<usize>) {
    match tree {
        JoinTree::Leaf(i) => out.push(*i),
        JoinTree::Join(l, r) => {
            tree_leaf_list(l, out);
            tree_leaf_list(r, out);
        }
    }
}

/// The patterns under a join-tree node, as a bit mask (a bushy plan has at
/// most a few patterns).
pub(super) fn tree_mask(tree: &JoinTree) -> u64 {
    match tree {
        JoinTree::Leaf(i) => 1u64.checked_shl(*i as u32).unwrap_or(0),
        JoinTree::Join(l, r) => tree_mask(l) | tree_mask(r),
    }
}

/// Where the pushed conjuncts of a [`BgpFilter`] are checked under one plan
/// ([`BgpFilter::schedule`]).
pub(super) struct Schedule<'b> {
    filter: &'b BgpFilter<'b>,
    /// The layout of the solutions the conjuncts are checked on.
    layout: &'b VarLayout,
    /// Left-deep: per step of the order, the conjuncts checked on the rows
    /// it produces.
    steps: Vec<Vec<usize>>,
    /// Bushy: `(node's leaf mask, conjunct)`, sorted.
    nodes: Vec<(u64, usize)>,
    /// Per pushed conjunct, its verdicts by value when it mentions one
    /// variable (see [`Verdicts`]).
    pub(super) verdicts: RefCell<Vec<Verdicts>>,
    /// Per pushed conjunct, its compiled form.
    checks: Vec<LazyCheck>,
}

/// A pushed conjunct compiled for its check on many partial solutions
/// ([`Evaluator::compile_check`]). Each form holds on a solution exactly when
/// evaluating the conjunct gives true.
enum Check {
    /// Any other conjunct: evaluated as it is.
    General,
    /// The variable of this slot has one of these ids.
    Is(usize, IdSet),
    /// One of the terms its variables are bound to passes its test.
    Terms(TermTests),
}

/// Ids to look for once per solution. (A binary search takes a jump that the
/// CPU cannot foresee for each halving: from a few ids on, a hash probe is
/// cheaper.)
enum IdSet {
    /// At most [`FEW_IDS`].
    Few(Vec<u32>),
    Many(HashSet<u32, FxBuildHasher>),
    /// A bit for each id from the first one on, where that takes no more room
    /// than a list of the ids: most values of a predicate.
    Dense {
        first: u32,
        bits: Vec<u64>,
    },
}

const FEW_IDS: usize = 8;

impl IdSet {
    /// The set of `ids`, ascending.
    fn new(ids: &[u32]) -> IdSet {
        let (&[first, .., last], true) = (ids, ids.len() > FEW_IDS) else {
            return IdSet::Few(ids.to_vec());
        };
        let words = (last - first) as usize / 64 + 1;
        if words > ids.len() / 2 {
            return IdSet::Many(ids.iter().copied().collect());
        }
        let mut bits = vec![0u64; words];
        for id in ids {
            let at = id - first;
            bits[at as usize / 64] |= 1 << (at % 64);
        }
        IdSet::Dense { first, bits }
    }

    #[inline]
    fn contains(&self, id: u32) -> bool {
        match self {
            IdSet::Few(ids) => ids.contains(&id),
            IdSet::Many(ids) => ids.contains(&id),
            IdSet::Dense { first, bits } => id.checked_sub(*first).is_some_and(|at| {
                let word = bits.get(at as usize / 64);
                word.is_some_and(|word| word >> (at % 64) & 1 != 0)
            }),
        }
    }
}

/// After how many evaluations a pushed conjunct is compiled: a schedule that
/// sees a few solutions only (a BGP run once per solution of an `EXISTS`)
/// must not pay for it — [`Check::Is`] looks its constants up in the
/// dictionary. (And see [`compile_after`] and [`READ_WHOLE`].)
const COMPILE_AFTER: u32 = 8;

/// After how many evaluations that compared with every constant of a conjunct it
/// is compiled, however long it is. An evaluation compares with a constant in a
/// tenth of the time it takes to look that up or to sort it in, so a conjunct
/// that is evaluated no more often than this costs a third more for it at most.
/// (The solutions may be those of one small named graph out of many.)
const READ_WHOLE: u32 = 32;

/// After how many evaluations the compiled form of `conjunct` pays: more than
/// [`COMPILE_AFTER`] for a long `IN` list, each constant of which is looked up
/// or sorted for it. An evaluation compares with a constant in a tenth of the
/// time that takes, and `n` values found in the list are at `n` different places
/// of it, `n / 2` from its start on average. (Values that are not in it:
/// [`READ_WHOLE`].)
fn compile_after(conjunct: &Expr) -> u32 {
    fn listed(e: &Expr) -> usize {
        match e {
            Expr::In { list, .. } => list.len(),
            Expr::And(a, b) | Expr::Or(a, b) => listed(a) + listed(b),
            _ => 0,
        }
    }
    COMPILE_AFTER.max(4 * listed(conjunct).isqrt() as u32)
}

/// For more values than this, known to come, `conjunct` is compiled before it is
/// evaluated on the first: whether they are in its lists is not known.
fn compile_for(conjunct: &Expr) -> usize {
    compile_after(conjunct).min(READ_WHOLE) as usize
}

/// The [`Check`] of a pushed conjunct, made once it was evaluated so often that
/// it pays ([`compile_after`], [`READ_WHOLE`]).
#[derive(Default)]
struct LazyCheck {
    evaluated: Cell<u32>,
    /// The evaluations that compared with every constant.
    read_whole: Cell<u32>,
    check: OnceCell<Check>,
}

impl LazyCheck {
    /// Whether the check of `conjunct` is to be made now.
    fn is_due(&self, conjunct: &Expr) -> bool {
        self.evaluated.get() >= COMPILE_AFTER
            && (self.read_whole.get() >= READ_WHOLE
                || self.evaluated.get() >= compile_after(conjunct))
    }

    /// `conjunct` was evaluated, and `holds` or not.
    fn note(&self, conjunct: &Expr, holds: bool) {
        self.evaluated.set(self.evaluated.get() + 1);
        // (`IN` ends at the constant it finds.)
        let found = match conjunct {
            Expr::In { negated, .. } => holds != *negated,
            _ => holds,
        };
        self.read_whole
            .set(self.read_whole.get() + u32::from(!found));
    }
}

/// How many new rows of a left-deep step the materializing pipeline
/// collects before it checks them against the step's pushed conjuncts.
pub(super) const CHECK_BATCH: usize = 4096;

/// The most values a conjunct of one variable remembers its verdict for.
pub(super) const VERDICTS_MAX: usize = 4096;

/// The verdicts of a pushed conjunct of one variable, by the variable's
/// value. A pushed conjunct is pure (see [`Evaluator::expr_pushable`]), so
/// its verdict on a solution depends only on that value: a selective
/// `FILTER(?y >= 1975)` over millions of partial solutions with a few
/// hundred years evaluates the comparison once per year. Once the
/// variable has shown more than [`VERDICTS_MAX`] values, the conjunct is
/// evaluated on each solution again (most values are then seen once).
pub(super) enum Verdicts {
    /// A conjunct of no variable, or of more than one.
    None,
    /// The verdicts so far, by the slot of the variable.
    By(usize, HashMap<u32, bool, FxBuildHasher>),
    /// Too many values: evaluated each time.
    Off,
}

impl Schedule<'_> {
    /// The conjuncts checked after step `k` of a left-deep plan.
    pub(super) fn at_step(&self, k: usize) -> &[usize] {
        self.steps.get(k).map_or(&[], Vec::as_slice)
    }

    /// Whether any conjunct is checked at the bushy node of leaf mask
    /// `mask`.
    pub(super) fn checks_node(&self, mask: u64) -> bool {
        let at = self.nodes.partition_point(|&(m, _)| m < mask);
        self.nodes.get(at).is_some_and(|&(m, _)| m == mask)
    }

    /// The conjuncts checked at the bushy node of leaf mask `mask`.
    fn at_node(&self, mask: u64) -> impl Iterator<Item = usize> + '_ {
        let at = self.nodes.partition_point(|&(m, _)| m < mask);
        self.nodes[at..]
            .iter()
            .take_while(move |&&(m, _)| m == mask)
            .map(|&(_, c)| c)
    }
}

/// Keep the rows of `rows[from..]` that `keep` accepts, in their order
/// (the rows before `from` stay).
fn retain_tail(rows: &mut Vec<Binding>, from: usize, mut keep: impl FnMut(&Binding) -> bool) {
    let mut w = from;
    for r in from..rows.len() {
        if keep(&rows[r]) {
            rows.swap(w, r);
            w += 1;
        }
    }
    rows.truncate(w);
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Whether the value of `e` depends only on the values of the variables
    /// it mentions, so it may be evaluated earlier, on fewer solutions,
    /// without changing any result (see the [module docs](self)).
    pub(super) fn expr_pushable(&self, e: &Expr) -> bool {
        match e {
            Expr::Var(_) | Expr::Const(_) => true,
            Expr::Or(a, b) | Expr::And(a, b) | Expr::Arith(_, a, b) | Expr::Compare(_, a, b) => {
                self.expr_pushable(a) && self.expr_pushable(b)
            }
            Expr::Not(a) | Expr::Unary(_, a) => self.expr_pushable(a),
            Expr::In { expr, list, .. } => {
                self.expr_pushable(expr) && list.iter().all(|x| self.expr_pushable(x))
            }
            Expr::Builtin(name, args) => {
                PURE_BUILTINS.binary_search(&name.as_str()).is_ok()
                    && args.iter().all(|x| self.expr_pushable(x))
            }
            // XSD casts; any other IRI names a legacy graph built-in or a
            // user function.
            Expr::IriCall { iri, args } => {
                rs_function_name(iri).is_none()
                    && XsdCast::from_iri(iri).is_some()
                    && args.iter().all(|x| self.expr_pushable(x))
            }
            Expr::Exists(..) | Expr::Aggregate { .. } | Expr::GraphFn { .. } | Expr::Pfn { .. } => {
                false
            }
        }
    }

    /// The pushdown of FILTER `groups` over the BGP `tps` (see the
    /// [module docs](self)); `whole`: the FILTER expressions `groups` were
    /// taken from, when they are directly over the BGP.
    fn bgp_filter<'f>(
        &self,
        whole: Option<&'f [Expr]>,
        groups: Groups<'f>,
        tps: &[TriplePattern],
        layout: &VarLayout,
    ) -> BgpFilter<'f> {
        let inert = |groups: Groups<'f>| BgpFilter {
            pushed: Vec::new(),
            rest: match whole {
                Some(filters) => Rest::Whole(filters),
                None => Rest::Groups(groups),
            },
            estimates: FilterEstimates::default(),
        };
        let mode = mode();
        if mode == FilterPushdown::Off {
            return inert(groups);
        }
        // The BGP's variables; a mixed predicate variable runs the mixed
        // pipeline, which checks nothing early.
        let mut bgp_vars = Vec::new();
        for tp in tps {
            for (pt, pred) in [
                (&tp.subject, false),
                (&tp.predicate, true),
                (&tp.object, false),
            ] {
                let Some(name) = pt.as_var() else { continue };
                let Some(&v) = layout.index.get(name) else {
                    continue;
                };
                if pred && layout.pred_alias.contains_key(&v) {
                    return inert(groups);
                }
                if !bgp_vars.contains(&v) {
                    bgp_vars.push(v);
                }
            }
        }
        let mut pushed = Vec::new();
        let mut rest: Groups<'f> = Vec::with_capacity(groups.len());
        for group in &groups {
            let mut stays = Vec::new();
            for &c in group {
                let vars = self
                    .expr_pushable(c)
                    .then(|| expr_var_indices(c, layout))
                    .flatten()
                    .filter(|vars| vars.iter().all(|v| bgp_vars.contains(v)));
                match vars {
                    Some(vars) => pushed.push((c, vars)),
                    None => stays.push(c),
                }
            }
            if !stays.is_empty() {
                rest.push(stays);
            }
        }
        // A volatile conjunct left behind would run on fewer solutions.
        if pushed.is_empty() || rest.iter().flatten().any(|c| self.expr_is_volatile(c)) {
            return inert(groups);
        }
        let mut estimates = FilterEstimates::default();
        if mode != FilterPushdown::Push {
            for (c, _) in &pushed {
                note_estimate(c, layout, &mut estimates);
            }
        }
        BgpFilter {
            pushed,
            rest: Rest::Groups(rest),
            estimates,
        }
    }

    /// Whether every conjunct `bf` pushes holds on `b`.
    pub(super) fn all_pushed_hold(
        &self,
        bf: &BgpFilter<'_>,
        b: &Binding,
        layout: &VarLayout,
    ) -> bool {
        bf.pushed
            .iter()
            .all(|(c, _)| self.eval_ebv(c, b, layout) == Some(true))
    }

    /// Whether the conjuncts `which` of `sched` hold on `b`.
    pub(super) fn pushed_hold(
        &self,
        sched: &Schedule<'_>,
        which: impl IntoIterator<Item = usize>,
        b: &Binding,
    ) -> bool {
        which.into_iter().all(|c| self.pushed_holds(sched, c, b))
    }

    /// Whether pushed conjunct `c` of `sched` holds on `b`, from its
    /// remembered verdict when it has one ([`Verdicts`]), else by its
    /// compiled form ([`Check`]).
    fn pushed_holds(&self, sched: &Schedule<'_>, c: usize, b: &Binding) -> bool {
        // (Not worth remembering: the test is as cheap.)
        if let Some(Check::Is(v, ids)) = sched.checks[c].check.get() {
            return b[*v].is_some_and(|id| ids.contains(id));
        }
        let key = match &sched.verdicts.borrow()[c] {
            Verdicts::By(v, seen) => match b.get(*v).copied().flatten() {
                Some(id) => match seen.get(&id) {
                    Some(&holds) => return holds,
                    None => Some(id),
                },
                None => None,
            },
            Verdicts::None | Verdicts::Off => None,
        };
        let holds = self.check_holds(sched, c, b);
        if let Some(id) = key {
            let mut verdicts = sched.verdicts.borrow_mut();
            if let Verdicts::By(_, seen) = &mut verdicts[c] {
                if seen.len() < VERDICTS_MAX {
                    seen.insert(id, holds);
                } else {
                    verdicts[c] = Verdicts::Off;
                }
            }
        }
        holds
    }

    /// Whether pushed conjunct `c` of `sched` holds on `b`, evaluated.
    fn check_holds(&self, sched: &Schedule<'_>, c: usize, b: &Binding) -> bool {
        let conjunct = sched.filter.pushed[c].0;
        let lazy = &sched.checks[c];
        if lazy.check.get().is_none() && lazy.is_due(conjunct) {
            let _ = lazy.check.set(self.compile_check(conjunct, sched.layout));
        }
        if let Some(check) = lazy.check.get() {
            return self.holds_by(check, conjunct, b, sched.layout);
        }
        let holds = self.holds_by(&Check::General, conjunct, b, sched.layout);
        lazy.note(conjunct, holds);
        holds
    }

    /// Compile the first conjunct of `which` before it is evaluated on any of
    /// `rows`, if they have so many values that it would be after some of them.
    /// (The others see only the rows that pass it.)
    fn compile_first(&self, rows: &[Binding], sched: &Schedule<'_>, which: &[usize]) {
        let Some(&c) = which.first() else {
            return;
        };
        let (lazy, conjunct) = (&sched.checks[c], sched.filter.pushed[c].0);
        let enough = compile_for(conjunct);
        if lazy.evaluated.get() > 0 || rows.len() <= enough || lazy.check.get().is_some() {
            return;
        }
        let Verdicts::By(v, _) = sched.verdicts.borrow()[c] else {
            return;
        };
        let mut values: HashSet<u32, FxBuildHasher> = HashSet::default();
        // (Many rows of few values: not counted to the end.)
        let sampled = rows.iter().take(8 * enough).filter_map(|b| b[v]);
        if sampled
            .map(|id| values.insert(id))
            .filter(|&new| new)
            .nth(enough)
            .is_some()
        {
            let _ = lazy.check.set(self.compile_check(conjunct, sched.layout));
        }
    }

    /// Whether `conjunct` holds on `b`, by its `check`.
    fn holds_by(&self, check: &Check, conjunct: &Expr, b: &Binding, layout: &VarLayout) -> bool {
        match check {
            Check::General => self.eval_ebv(conjunct, b, layout) == Some(true),
            Check::Is(v, ids) => b[*v].is_some_and(|id| ids.contains(id)),
            Check::Terms(tests) => tests.hold(|v| b[v].and_then(|id| self.text_key(id, tests))),
        }
    }

    /// The compiled tests that conjunct `c` of `sched` is, with the slot of their
    /// variable, if they are asked of the terms of `n` rows a batch at a time.
    fn batched<'t>(
        &self,
        sched: &'t Schedule<'_>,
        c: usize,
        n: usize,
    ) -> Option<(usize, &'t TermTests)> {
        let Some(Check::Terms(tests)) = sched.checks[c].check.get() else {
            return None;
        };
        Some((self.batched_slot(tests, n)?, tests))
    }

    /// The compiled forms of `conjuncts`, pushed ones, for a caller with about
    /// `n` solutions of `layout` to test, each with a value of its own.
    fn checks_of_values<'t>(
        &self,
        conjuncts: &[&'t Expr],
        n: usize,
        layout: &VarLayout,
    ) -> Vec<(&'t Expr, Check)> {
        let compiled = |&c: &&'t Expr| {
            let pays = n > compile_for(c);
            let is = pays.then(|| self.is_check(c, layout)).flatten();
            let check = is.or_else(|| {
                let tests = pays.then(|| self.term_tests(c, layout));
                tests.flatten().map(Check::Terms)
            });
            (c, check.unwrap_or(Check::General))
        };
        conjuncts.iter().map(compiled).collect()
    }

    /// Whether all of `conjuncts`, pushed ones, hold on a solution of
    /// `layout`, for a caller with about `n` solutions to test, each with a
    /// value of its own.
    pub(super) fn test_of_values<'t>(
        &'t self,
        conjuncts: &[&'t Expr],
        n: usize,
        layout: &'t VarLayout,
    ) -> impl Fn(&Binding) -> bool + 't {
        let checks = self.checks_of_values(conjuncts, n, layout);
        move |b| {
            let mut checks = checks.iter();
            checks.all(|(c, check)| self.holds_by(check, c, b, layout))
        }
    }

    /// The members of `ids` on which all of `conjuncts`, pushed ones of the
    /// variable of slot `v` alone, hold; `None` once the query is cancelled.
    /// (Each is asked of those only that the ones before it left, whether it is
    /// asked of a batch of them or of one after the other: the first may be the
    /// one that saves the reading of the texts.)
    pub(super) fn values_passing(
        &self,
        ids: Vec<u32>,
        v: usize,
        conjuncts: &[&Expr],
        layout: &VarLayout,
    ) -> Option<Vec<u32>> {
        let mut ids = ids;
        let checks = self.checks_of_values(conjuncts, ids.len(), layout);
        let batched = |check: &Check, n: usize| match check {
            Check::Terms(tests) => self.batched_slot(tests, n).is_some(),
            Check::Is(..) | Check::General => false,
        };
        let mut row = Binding::unbound(layout.len());
        let mut checks = checks.as_slice();
        while let Some(((_, check), rest)) = checks.split_first() {
            match check {
                Check::Terms(tests) if batched(check, ids.len()) => {
                    ids = self.terms_passing(tests, &ids)?;
                    checks = rest;
                    continue;
                }
                _ => {}
            }
            let more = rest.iter().take_while(|(_, c)| !batched(c, ids.len()));
            let (these, rest) = checks.split_at(1 + more.count());
            let (mut seen, mut stopped) = (0usize, false);
            ids.retain(|&id| {
                seen += 1;
                stopped = stopped || (seen.is_multiple_of(SCAN_POLL) && self.cancelled());
                row[v] = Some(id);
                let mut these = these.iter();
                !stopped && these.all(|(c, check)| self.holds_by(check, c, &row, layout))
            });
            if stopped {
                return None;
            }
            checks = rest;
        }
        Some(ids)
    }

    /// The compiled form of a pushed conjunct over solutions of `layout`.
    fn compile_check(&self, conjunct: &Expr, layout: &VarLayout) -> Check {
        if let Some(check) = self.is_check(conjunct, layout) {
            return check;
        }
        // (The query keeps the values it reads of an out-of-core dictionary for
        // the next time they are compared.)
        let kept = |tests: &TermTests| self.dict.is_disk_backed() && tests.few_numbers();
        let tests = self.term_tests(conjunct, layout).filter(|t| !kept(t));
        tests.map_or(Check::General, Check::Terms)
    }

    /// [`Check::Is`] of a pushed conjunct over solutions of `layout`, if it is
    /// one. The variables of a pushed conjunct are bound by a scan before it is
    /// checked: their ids are the dictionary's, never a computed term's.
    fn is_check(&self, conjunct: &Expr, layout: &VarLayout) -> Option<Check> {
        let (v, ids) = self.equal_ids(conjunct, layout)?;
        Some(Check::Is(v, IdSet::new(&ids)))
    }

    /// The slot of the one variable of `e` and the ids of the terms that make
    /// `e` true (ascending), when `e` tests it for equality with constants
    /// that only listed terms are equal to ([`Value::equal_terms`]): `=`,
    /// `sameTerm`, `IN`, and `||` of such tests of the same variable. A term
    /// the dictionary does not hold is no triple's, so it has no id here.
    pub(super) fn equal_ids(&self, e: &Expr, layout: &VarLayout) -> Option<(usize, Vec<u32>)> {
        // The ids of the terms equal to a constant.
        let equal_to = |e: &Expr| match e {
            Expr::Const(t) => {
                let terms = Value::from_term(t).equal_terms()?;
                let ids = terms.iter().filter_map(|t| self.dict.term_id(t));
                Some(ids.collect::<Vec<u32>>())
            }
            _ => None,
        };
        let (v, mut found) = match e {
            Expr::Compare(CompareOp::Eq, a, b) => match term_slot(a, layout) {
                Some(v) => (v, equal_to(b)?),
                None => (term_slot(b, layout)?, equal_to(a)?),
            },
            Expr::Builtin(name, args) if name == "SAMETERM" => match args.as_slice() {
                [x, Expr::Const(t)] | [Expr::Const(t), x] => (
                    term_slot(x, layout)?,
                    self.dict.term_id(t).into_iter().collect(),
                ),
                _ => return None,
            },
            Expr::In {
                expr,
                list,
                negated: false,
            } => {
                let v = term_slot(expr, layout)?;
                let mut found = Vec::new();
                for e in list {
                    found.extend(equal_to(e)?);
                }
                (v, found)
            }
            Expr::Or(a, b) => {
                let (v, mut found) = self.equal_ids(a, layout)?;
                let (w, more) = self.equal_ids(b, layout)?;
                if v != w {
                    return None;
                }
                found.extend(more);
                (v, found)
            }
            _ => return None,
        };
        found.sort_unstable();
        found.dedup();
        Some((v, found))
    }

    /// Whether the conjuncts `sched` checks at the bushy node of leaf mask
    /// `mask` hold on `b`.
    pub(super) fn node_holds(&self, sched: &Schedule<'_>, mask: u64, b: &Binding) -> bool {
        self.pushed_hold(sched, sched.at_node(mask), b)
    }

    /// Keep the rows of `rows[from..]` the conjuncts `which` of `sched`
    /// hold on, in order — none once the query is cancelled (polled every
    /// 1024 rows; the caller reports it).
    pub(super) fn retain_pushed(
        &self,
        rows: &mut Vec<Binding>,
        from: usize,
        sched: &Schedule<'_>,
        which: &[usize],
    ) {
        if which.is_empty() {
            return;
        }
        self.compile_first(&rows[from..], sched, which);
        let n = rows.len() - from;
        if which.iter().any(|&c| self.batched(sched, c, n).is_some()) {
            // One conjunct after the other, on all rows the ones before it left.
            for c in which {
                self.compile_first(&rows[from..], sched, std::slice::from_ref(c));
                match self.batched(sched, *c, rows.len() - from) {
                    Some((v, tests)) => self.retain_tested(rows, from, sched, (*c, v), tests),
                    None => self.retain_holding(rows, from, sched, std::slice::from_ref(c)),
                }
            }
            return;
        }
        self.retain_holding(rows, from, sched, which);
    }

    /// [`retain_pushed`](Self::retain_pushed), row by row.
    fn retain_holding(
        &self,
        rows: &mut Vec<Binding>,
        from: usize,
        sched: &Schedule<'_>,
        which: &[usize],
    ) {
        let mut seen = 0usize;
        let mut stopped = false;
        retain_tail(rows, from, |b| {
            seen += 1;
            if stopped || (seen.is_multiple_of(1024) && self.cancelled()) {
                stopped = true;
                return false;
            }
            self.pushed_hold(sched, which.iter().copied(), b)
        });
    }

    /// [`retain_pushed`](Self::retain_pushed) at the bushy node of leaf
    /// mask `mask`.
    pub(super) fn retain_at_node(&self, rows: &mut Vec<Binding>, sched: &Schedule<'_>, mask: u64) {
        if !sched.checks_node(mask) {
            return;
        }
        let which: Vec<usize> = sched.at_node(mask).collect();
        self.retain_pushed(rows, 0, sched, &which);
    }

    /// Whether the conjuncts of FILTER `groups` hold on `b`: each
    /// expression's conjuncts all evaluated (as `&&` evaluates them), the
    /// expressions in turn until one fails.
    fn groups_hold(&self, groups: &[Vec<&Expr>], b: &Binding, layout: &VarLayout) -> bool {
        groups.iter().all(|group| {
            let mut holds = true;
            for c in group {
                if self.eval_ebv(c, b, layout) != Some(true) {
                    holds = false;
                }
            }
            holds
        })
    }

    /// Whether what `bf` leaves for the end holds on the complete solution
    /// `b`.
    pub(super) fn rest_holds(&self, bf: &BgpFilter<'_>, b: &Binding, layout: &VarLayout) -> bool {
        match &bf.rest {
            Rest::Whole(filters) => filters
                .iter()
                .all(|f| self.eval_ebv(f, b, layout) == Some(true)),
            Rest::Groups(groups) => self.groups_hold(groups, b, layout),
        }
    }

    /// Keep the solutions of `rows` FILTER `groups` holds on (cooperative
    /// cancellation as [`retain_filtered`](Self::retain_filtered)).
    fn retain_groups(&self, rows: &mut Vec<Binding>, groups: &[Vec<&Expr>], layout: &VarLayout) {
        if groups.is_empty() {
            return;
        }
        rows.retain(|b| !self.cancelled() && self.groups_hold(groups, b, layout));
    }

    /// Keep the complete solutions `rows` of a BGP what `bf` leaves for the
    /// end holds on.
    fn retain_rest(&self, rows: &mut Vec<Binding>, bf: &BgpFilter<'_>, layout: &VarLayout) {
        match &bf.rest {
            Rest::Whole(filters) => self.retain_filtered(rows, filters, layout),
            Rest::Groups(groups) => self.retain_groups(rows, groups, layout),
        }
    }

    /// BIND `expr AS var` on each solution of `rows` (the `Extend`
    /// evaluation).
    pub(super) fn apply_bind(
        &self,
        rows: &mut [Binding],
        var: &str,
        expr: &Expr,
        layout: &VarLayout,
    ) {
        let vi = layout.index[var];
        for b in rows {
            self.bind_one(b, vi, expr, layout);
        }
    }

    /// BIND `expr` into slot `vi` of one solution: each solution is one of
    /// its own for `BNODE(str)`; an error or unbound value leaves the
    /// variable unbound (no row drop).
    pub(super) fn bind_one(&self, b: &mut Binding, vi: usize, expr: &Expr, layout: &VarLayout) {
        let _solution = self.ctx.solution_scope();
        if let Some(id) = self.eval_id(expr, b, layout) {
            b[vi] = Some(id);
        }
    }

    /// The FILTER `groups` over `BIND(expr AS var)` split into the
    /// conjuncts that move below the BIND and those that stay above it
    /// (see the [module docs](self)) — `None` when none moves.
    fn below_bind<'f>(
        &self,
        groups: &Groups<'f>,
        var: &str,
        expr: &Expr,
    ) -> Option<(Groups<'f>, Groups<'f>)> {
        if mode() == FilterPushdown::Off
            || !self.expr_pushable(expr)
            || groups.iter().flatten().any(|c| self.expr_is_volatile(c))
        {
            return None;
        }
        let mut below = Vec::new();
        let mut above = Vec::with_capacity(groups.len());
        for group in groups {
            let (down, up): (Vec<&Expr>, Vec<&Expr>) = group
                .iter()
                .partition(|c| self.expr_pushable(c) && !mentions(c, var));
            if !down.is_empty() {
                below.push(down);
            }
            if !up.is_empty() {
                above.push(up);
            }
        }
        (!below.is_empty()).then_some((below, above))
    }

    /// Prepare the BGP `tps` under the pushdown `bf`: with its estimates, and
    /// its candidates cut to the values it admits (module `value_sets`), for
    /// a reader of all solutions.
    fn prepare_filtered_bgp(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        bf: &BgpFilter<'_>,
    ) -> PreparedBgp {
        let prepared = self.prepare_bgp_est(tps, layout, str_constraints, &bf.estimates, false);
        self.cut_to_values(prepared, bf, layout, Reader::default())
    }

    /// [`prepare_filtered_bgp`](Self::prepare_filtered_bgp) for the reader of
    /// the streamed solutions, one that may stop early
    /// ([`wanted`](Self::wanted)) or drops solutions by `bound`, and stream
    /// them; what `bf` leaves for the complete ones is `sink`'s to check.
    fn stream_filtered_bgp(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        bf: &BgpFilter<'_>,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let mut prepared = self.prepare_bgp_est(tps, layout, str_constraints, &bf.estimates, false);
        let mut below = below_rest(bound, bf);
        // Where the heap may get what it needs from the best values, which are
        // tested one by one, no set of all that pass is made before.
        if let PreparedBgp::Plan(plan) = &mut prepared {
            if self.seeks_tested_values(plan, bf, below, layout) {
                let tried = self.best_first(plan, layout, Some(bf), None, below, sink);
                if let ControlFlow::Break(flow) = tried {
                    return flow;
                }
                below = below.map(Bound::in_full);
            }
        }
        let reader = Reader {
            wanted: self.wanted(),
            bound: bound.map(|b| b.var()),
            seeks: match &prepared {
                PreparedBgp::Plan(plan) => self.may_seek(plan, layout, bf, below),
                _ => false,
            },
        };
        let prepared = self.cut_to_values(prepared, bf, layout, reader);
        self.stream_prepared_bgp(prepared, layout, Some(bf), below, sink)
    }

    /// The pushdown of the FILTER expressions `filters` directly over the
    /// BGP `tps`, and the string constraints its full evaluation uses.
    pub(super) fn direct_bgp_filter<'f>(
        &self,
        filters: &'f [Expr],
        tps: &[TriplePattern],
        layout: &VarLayout,
    ) -> (BgpFilter<'f>, SubstringConstraints) {
        let bf = self.bgp_filter(Some(filters), groups_of(filters), tps, layout);
        let cons = self.filter_string_constraints(filters, layout);
        (bf, cons)
    }

    /// `FILTER(filters)` over `inner`: its solutions, as
    /// [`eval_pattern`](Self::eval_pattern) returns them (see the
    /// [module docs](self)).
    pub(super) fn eval_filter(
        &self,
        filters: &[Expr],
        inner: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        match inner {
            GraphPattern::Bgp(tps) => {
                // Mandatory-substring constraints (CONTAINS/STRSTARTS/…)
                // prune candidates by the dictionary's texts before the join.
                let (bf, cons) = self.direct_bgp_filter(filters, tps, layout);
                let prepared = self.prepare_filtered_bgp(tps, layout, &cons, &bf);
                let mut rows = self.run_bgp_with(prepared, layout, Some(&bf));
                self.retain_rest(&mut rows, &bf, layout);
                rows
            }
            GraphPattern::Extend(x, var, expr) => {
                let groups = groups_of(filters);
                match self.below_bind(&groups, var, expr) {
                    Some((below, above)) => {
                        let mut rows = self.eval_filtered_groups(below, x, layout);
                        self.apply_bind(&mut rows, var, expr, layout);
                        self.retain_groups(&mut rows, &above, layout);
                        rows
                    }
                    None => {
                        let mut rows = self.eval_pattern(inner, layout);
                        self.retain_filtered(&mut rows, filters, layout);
                        rows
                    }
                }
            }
            _ => {
                let mut rows = self.eval_pattern(inner, layout);
                self.retain_filtered(&mut rows, filters, layout);
                rows
            }
        }
    }

    /// FILTER `groups` moved below a BIND, over `inner` (a BGP or another
    /// BIND): its solutions, as `eval_pattern` of `inner` filtered by them.
    /// No string constraints reach the BGP (as before, when the FILTER
    /// stayed above the BIND).
    fn eval_filtered_groups(
        &self,
        groups: Groups<'_>,
        inner: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        match inner {
            GraphPattern::Bgp(tps) => {
                let bf = self.bgp_filter(None, groups, tps, layout);
                let prepared = self.prepare_filtered_bgp(tps, layout, &HashMap::new(), &bf);
                let mut rows = self.run_bgp_with(prepared, layout, Some(&bf));
                self.retain_rest(&mut rows, &bf, layout);
                rows
            }
            GraphPattern::Extend(x, var, expr) => match self.below_bind(&groups, var, expr) {
                Some((below, above)) => {
                    let mut rows = self.eval_filtered_groups(below, x, layout);
                    self.apply_bind(&mut rows, var, expr, layout);
                    self.retain_groups(&mut rows, &above, layout);
                    rows
                }
                None => {
                    let mut rows = self.eval_pattern(inner, layout);
                    self.retain_groups(&mut rows, &groups, layout);
                    rows
                }
            },
            _ => {
                let mut rows = self.eval_pattern(inner, layout);
                self.retain_groups(&mut rows, &groups, layout);
                rows
            }
        }
    }

    /// The streaming counterpart of [`eval_filter`](Self::eval_filter):
    /// the solutions of `FILTER(filters)` over `inner`, in the same order —
    /// without some that `bound` excludes, when there is one
    /// ([`stream_pattern`](Self::stream_pattern)).
    pub(super) fn stream_filter(
        &self,
        filters: &[Expr],
        inner: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let bound = bound.filter(|_| self.filters_are_skippable(filters));
        match inner {
            GraphPattern::Bgp(tps) => {
                let (bf, cons) = self.direct_bgp_filter(filters, tps, layout);
                self.stream_filtered_bgp(tps, layout, &cons, &bf, bound, &mut |b| {
                    if self.cancelled() {
                        return ControlFlow::Break(());
                    }
                    if self.rest_holds(&bf, &b, layout) {
                        sink(b)
                    } else {
                        ControlFlow::Continue(())
                    }
                })
            }
            GraphPattern::Extend(x, var, expr) => {
                let groups = groups_of(filters);
                match self.below_bind(&groups, var, expr) {
                    Some((below, above)) => {
                        self.stream_below_bind(below, above, x, var, expr, layout, bound, sink)
                    }
                    None => self.stream_filter_plain(filters, inner, layout, bound, sink),
                }
            }
            _ => self.stream_filter_plain(filters, inner, layout, bound, sink),
        }
    }

    /// `FILTER(filters)` over `inner` streamed as before: `inner`'s
    /// solutions, each checked.
    fn stream_filter_plain(
        &self,
        filters: &[Expr],
        inner: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let bound = bound.map(Bound::below_work);
        self.stream_pattern(inner, layout, bound, &mut |b| {
            if self.cancelled() {
                return ControlFlow::Break(());
            }
            if filters
                .iter()
                .all(|f| self.eval_ebv(f, &b, layout) == Some(true))
            {
                sink(b)
            } else {
                ControlFlow::Continue(())
            }
        })
    }

    /// Stream `BIND(expr AS var)` over `x` with the FILTER conjuncts
    /// `below` moved below it and `above` checked after it.
    #[allow(clippy::too_many_arguments)]
    fn stream_below_bind(
        &self,
        below: Groups<'_>,
        above: Groups<'_>,
        x: &GraphPattern,
        var: &str,
        expr: &Expr,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let vi = layout.index[var];
        let bind = Derived {
            col: vi,
            expr,
            layout,
        };
        let mut below_bind = None;
        let bound = self.bound_below_bind(bound, bind, x, &mut below_bind);
        self.stream_filtered_groups(below, x, layout, bound, &mut |mut b| {
            self.bind_one(&mut b, vi, expr, layout);
            if above.is_empty() {
                return sink(b);
            }
            if self.cancelled() {
                return ControlFlow::Break(());
            }
            if self.groups_hold(&above, &b, layout) {
                sink(b)
            } else {
                ControlFlow::Continue(())
            }
        })
    }

    /// The streaming counterpart of
    /// [`eval_filtered_groups`](Self::eval_filtered_groups).
    fn stream_filtered_groups(
        &self,
        groups: Groups<'_>,
        inner: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        match inner {
            GraphPattern::Bgp(tps) => {
                let bf = self.bgp_filter(None, groups, tps, layout);
                self.stream_filtered_bgp(tps, layout, &HashMap::new(), &bf, bound, &mut |b| {
                    if self.cancelled() {
                        return ControlFlow::Break(());
                    }
                    if self.rest_holds(&bf, &b, layout) {
                        sink(b)
                    } else {
                        ControlFlow::Continue(())
                    }
                })
            }
            GraphPattern::Extend(x, var, expr) => match self.below_bind(&groups, var, expr) {
                Some((below, above)) => {
                    self.stream_below_bind(below, above, x, var, expr, layout, bound, sink)
                }
                None => self.stream_groups_plain(&groups, inner, layout, bound, sink),
            },
            _ => self.stream_groups_plain(&groups, inner, layout, bound, sink),
        }
    }

    /// `inner`'s solutions streamed, each checked against FILTER `groups`.
    fn stream_groups_plain(
        &self,
        groups: &[Vec<&Expr>],
        inner: &GraphPattern,
        layout: &VarLayout,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> Flow {
        let bound = bound.map(Bound::below_work);
        self.stream_pattern(inner, layout, bound, &mut |b| {
            if self.cancelled() {
                return ControlFlow::Break(());
            }
            if self.groups_hold(groups, &b, layout) {
                sink(b)
            } else {
                ControlFlow::Continue(())
            }
        })
    }

    /// `FILTER(filters)` directly over the BGP `tps`, restricted by `r`
    /// (sideways information passing): the same pushdown and plan as its
    /// full evaluation, the candidates cut by `r` afterwards.
    pub(super) fn eval_filter_restricted(
        &self,
        filters: &[Expr],
        tps: &[TriplePattern],
        layout: &VarLayout,
        r: &Restriction,
    ) -> Vec<Binding> {
        let (bf, cons) = self.direct_bgp_filter(filters, tps, layout);
        let prepared = self.prepare_bgp_restricted(tps, layout, &cons, &bf.estimates, r);
        // (After `r`: a small set of it leaves nothing to save.)
        let prepared = self.cut_to_values(prepared, &bf, layout, Reader::default());
        let mut rows = self.run_bgp_with(prepared, layout, Some(&bf));
        self.retain_rest(&mut rows, &bf, layout);
        rows
    }
}

/// `bound` for the BGP `bf` is over: what `bf` leaves for the complete
/// solutions is work above it.
fn below_rest<'b>(bound: Option<Bound<'b>>, bf: &BgpFilter<'_>) -> Option<Bound<'b>> {
    if bf.has_rest() {
        bound.map(Bound::below_work)
    } else {
        bound
    }
}

/// Record what the pushed conjunct `c` says about one variable's value, if
/// it compares the variable with a constant (see the [module docs](self)).
fn note_estimate(c: &Expr, layout: &VarLayout, est: &mut FilterEstimates) {
    let var = |e: &Expr| match e {
        Expr::Var(name) => layout.index.get(name).copied(),
        _ => None,
    };
    let is_const = |e: &Expr| matches!(e, Expr::Const(_));
    match c {
        Expr::Compare(op, a, b) => {
            let v = match (var(a), var(b)) {
                (Some(v), None) if is_const(b) => v,
                (None, Some(v)) if is_const(a) => v,
                _ => return,
            };
            match op {
                CompareOp::Eq => est.note_eq(v, 1),
                CompareOp::Lt | CompareOp::Le | CompareOp::Gt | CompareOp::Ge => est.note_range(v),
                CompareOp::Ne => {}
            }
        }
        Expr::Builtin(name, args) if name == "SAMETERM" => {
            if let [a, b] = args.as_slice() {
                match (var(a), var(b)) {
                    (Some(v), None) if is_const(b) => est.note_eq(v, 1),
                    (None, Some(v)) if is_const(a) => est.note_eq(v, 1),
                    _ => {}
                }
            }
        }
        Expr::In {
            expr,
            list,
            negated: false,
        } if !list.is_empty() && list.iter().all(is_const) => {
            if let Some(v) = var(expr) {
                est.note_eq(v, u32::try_from(list.len()).unwrap_or(u32::MAX));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::Dictionary;
    use crate::parser::sparql::ast::Query;
    use crate::parser::sparql::parse;
    use crate::store::TripleStore;

    /// After how many of `values`, one to a solution, the FILTER `filter` of a
    /// variable `?v` is compiled (`None`: it is not), for solutions that come
    /// one by one and for all of them at once; each verdict is that of the
    /// expression.
    fn compiled_after(filter: &str, values: &[&str]) -> [Option<usize>; 2] {
        let mut dict = Dictionary::new();
        let ids: Vec<u32> = (values.iter())
            .map(|v| dict.intern_term(&Term::plain_literal(*v)))
            .collect();
        let store = TripleStore::new();
        let ev = Evaluator::new(&dict, &store);
        let query = format!("SELECT * {{ ?s <p> ?v FILTER({filter}) }}");
        let Query::Select(query) = parse(&query).unwrap() else {
            panic!("a SELECT");
        };
        let GraphPattern::Filter(filters, _) = &query.pattern else {
            panic!("a FILTER: {:?}", query.pattern);
        };
        let [filter] = &filters[..] else {
            panic!("one conjunct: {filters:?}");
        };
        let layout = VarLayout::from_vars(vec!["v".into()], vec![false]);
        let bf = BgpFilter {
            pushed: vec![(filter, vec![0])],
            rest: Rest::Groups(Vec::new()),
            estimates: FilterEstimates::default(),
        };
        let order = vec![0];
        let exec = ExecPlan { order, tree: None };
        let plans = [PatPlan {
            s: Slot::Const(0),
            p: Slot::Const(0),
            o: Slot::Var(0),
        }];
        let row = |&id: &u32| {
            let mut row = Binding::unbound(1);
            row[0] = Some(id);
            row
        };
        let rows: Vec<Binding> = ids.iter().map(row).collect();
        let holds = |b: &Binding| ev.eval_ebv(filter, b, &layout) == Some(true);
        [false, true].map(|at_once| {
            let sched = bf.schedule(&plans, &exec, &Vec::new(), &layout);
            let mut passed = rows.clone();
            if at_once {
                ev.retain_pushed(&mut passed, 0, &sched, &[0]);
            } else {
                passed.retain(|b| ev.pushed_holds(&sched, 0, b));
            }
            let passing: Vec<Binding> = rows.iter().filter(|b| holds(b)).cloned().collect();
            assert_eq!(passed, passing);
            let lazy = &sched.checks[0];
            (lazy.check.get()).map(|_| lazy.evaluated.get() as usize)
        })
    }

    /// The constants of a long `IN` list are looked up (or sorted) once the
    /// solutions tested have cost as much: a small step — that of one small
    /// named graph out of many — evaluates the list, and where the values are
    /// found soon it does so for more of them. Not one is evaluated where the
    /// solutions at hand have more values than that.
    #[test]
    fn a_long_list_is_compiled_when_its_evaluations_cost_as_much() {
        let names: Vec<String> = (0..2000).map(|i| format!("n{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let list = |n: usize| {
            let quoted: Vec<String> = names[..n].iter().map(|v| format!("\"{v}\"")).collect();
            quoted.join(", ")
        };
        let (short, long) = (list(4), list(900));
        for (filter, others, listed) in [
            // One constant, and a short list: as early as any conjunct.
            ("?v = \"n1\"".to_owned(), Some(8), Some(8)),
            (format!("?v IN ({short})"), Some(8), Some(8)),
            (format!("?v NOT IN ({short})"), Some(8), Some(8)),
            // Values that are not in it are compared with all 900 constants.
            (format!("?v IN ({long})"), Some(32), Some(120)),
            (format!("?v NOT IN ({long})"), Some(32), Some(120)),
        ] {
            let what = &filter[..filter.len().min(30)];
            let at_once = Some(0);
            assert_eq!(
                compiled_after(&filter, &names[1000..]),
                [others, at_once],
                "{what}"
            );
            assert_eq!(
                compiled_after(&filter, &names[..900]),
                [listed, at_once],
                "{what}"
            );
            // Few solutions, or many of few values, are no reason to compile it
            // early. (Whether the values are in the list is not known then.)
            let few = &names[1000..1000 + others.unwrap_or(0)];
            let [one_by_one, at_once] = compiled_after(&filter, few);
            assert_eq!(one_by_one, at_once, "{what}");
            let same = few[..5].repeat(200);
            assert_eq!(compiled_after(&filter, &same), [None, None], "{what}");
        }
    }
}
