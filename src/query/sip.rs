//! Sideways information passing: an operand evaluated restricted to the
//! values the solutions before it bind — the same solutions, in the same
//! order, for less work.
//!
//! An OPTIONAL's right side, and a group's conjuncts, used to be evaluated
//! in full and joined afterwards: a selective left side (one director's
//! films) still paid for the whole right side (every rating). Here such an
//! operand is evaluated *restricted*: its variables that every solution
//! before it binds may only take the values those solutions give them.
//!
//! # The restriction contract
//!
//! [`Evaluator::eval_restricted`] evaluates a pattern under a
//! [`Restriction`] (per variable, a sorted set of admitted ids) and returns
//! a *subsequence* of what [`Evaluator::eval_pattern`] returns that holds
//! every solution the restriction admits (each restricted variable unbound,
//! or bound to an admitted value). The joins that consume it only ever pair
//! a solution before it with the solutions compatible with that one —
//! left-major, in the operand's own order (`eval_left_join`, `join_sets`,
//! the streaming `Probe`) — and every compatible solution is admitted, so
//! they produce exactly the rows, in exactly the order, of the full
//! evaluation.
//!
//! A BGP takes the restriction as candidate sets added *after* its plan has
//! been chosen (`prepare_bgp_restricted`): the plan, the plan cache and so
//! the order of its solutions are those of the full evaluation, and the
//! executor's candidate filters (and the candidate lookups of
//! `scan_candidates`, which hand out the scanned triples that pass, in
//! the scan's order) leave the subsequence the sets admit. The restriction
//! passes through UNION (each branch), FILTER (the filters keep or drop
//! each solution on its own; not one with a volatile function or EXISTS,
//! whose evaluations would then differ), nested groups (see below) and the
//! left side of a nested OPTIONAL or MINUS. It never reaches BIND, VALUES,
//! a sub-SELECT, EXISTS, GRAPH, SERVICE, a property path, the right side of
//! a MINUS or OPTIONAL (a right solution the restriction drops could have
//! removed, or extended, an admitted one), or a BGP with a mixed predicate
//! variable (`VarLayout::pred_alias`); those are evaluated in full. Only
//! variables every solution before the operand binds are restricted, never
//! a predicate variable (its ids are predicate-dictionary ids), and the
//! sets hold dictionary ids only: a synthetic id (a VALUES or BIND term not
//! in the dictionary) never matches a stored triple. A FILTER directly over
//! a restricted BGP is pushed into it as in its full evaluation (module
//! `filter_push`), whose plan it keeps.
//!
//! # Where it applies
//!
//! * **OPTIONAL** ([`Evaluator::eval_optional_right`]): the right side,
//!   restricted to the values every left solution gives the variables it
//!   shares with them. Without a left solution no right side is evaluated
//!   at all (as the streaming executor already did) — so an error only the
//!   right side would raise (a failing SERVICE) is then not reported.
//! * **Groups** ([`Evaluator::join_plan`], shared by both executors): a
//!   conjunct the store counts exactly — one pattern `?s <p> ?o` or
//!   `?s ?p ?o` with distinct variables, none of them mixed, or a UNION of
//!   such — is not evaluated up front. Its exact count (`count_so_by_p`,
//!   `triple_count`; contract C1 of
//!   [`TripleSource`](crate::store::TripleSource)) is the size the greedy
//!   join order (`greedy_join_order`) needs, so the order is the one the
//!   full evaluation gives. It is evaluated at its turn, restricted to the
//!   values the conjuncts joined before it bind (and those the group itself
//!   is restricted to, inside an OPTIONAL). Other conjuncts are evaluated in
//!   full, as their sizes decide the order. The join order therefore relies
//!   on the counts being exact: a backend whose count differs from its list
//!   would join in another order (and break contract C1 anyway). A
//!   predicate's count of 2³¹ or more is not taken (the bound a `COUNT(*)`
//!   trusts too): the on-disk store keeps it in 32 bits that saturate, and
//!   a transaction's overlay adjusts a saturated count by its own writes, so
//!   such a conjunct is evaluated up front like an uncounted one.
//!
//! # When it pays
//!
//! Restricting costs one pass over the solutions before the operand (to
//! collect the values) and then one lookup per value instead of a scan.
//! For an operand the store counts exactly the restriction is used only
//! when fewer solutions pass than half that count (`restriction_pays`);
//! an operand the store does not count is always restricted (its full
//! evaluation's cost is unknown — the known slow shape is an uncounted
//! OPTIONAL right side under a huge left side, which pays the value sets
//! for no gain) — unless the restriction cannot reach a BGP of it at all
//! (an OPTIONAL right side that is a BIND, VALUES, sub-SELECT, GRAPH,
//! SERVICE or path: `restriction_reaches`), when no value set is built.
//! Leaving a restriction out never changes a result.
//!
//! # Streaming
//!
//! The streaming executor (`topk`) cannot see its left solutions up front.
//! An OPTIONAL whose right side is a left-deep BGP (no mixed variable)
//! whose first pattern has a subject or object the left side binds is
//! looked up per left solution instead, with one plan prepared once (as a
//! restricted BGP, see above): the plan's depth-first run seeded with the
//! left solution yields the right solutions compatible with it, in the
//! order of the full evaluation — each index lists the triples of a fixed
//! key in the order of the wider scan it narrows (`(s, o)` of a predicate
//! narrowed to one subject is that subject's objects, ascending). Once the
//! lookups have cost about one full evaluation (each store lookup they
//! make counted as `LOOKUP_COST` posting-list entries, each solution as
//! one), the right side is evaluated in full with the same plan and probed
//! for the remaining left solutions. The estimate counts what the full
//! evaluation surely does: its first step reads the triples the first
//! pattern matches with its own constants (its predicate's count, the
//! count of a constant end, or the store's count), and its second step
//! looks up each solution of the first (counted only where the candidate
//! sets tell how many there are). Later steps are not counted, so the
//! lookups seldom cost much more than one full evaluation before the
//! switch. A group's counted conjunct is restricted to the values of the
//! conjuncts materialized before it.
//!
//! [`sip_mode_on_this_thread`] switches all of it off (or makes it ignore
//! the payoff rule) for tests and benchmarks.

use std::collections::hash_map::Entry;

use super::*;
use crate::store::EXACT_COUNT_LIMIT;

/// Whether the evaluations of this thread pass information sideways
/// ([`sip_mode_on_this_thread`]). A test and benchmark hook, not an API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SipMode {
    /// Never: every operand is evaluated in full (the behaviour before).
    Off,
    /// Where it pays (the default).
    Auto,
    /// Wherever it applies, whatever it costs.
    Always,
}

thread_local! {
    /// See [`sip_mode_on_this_thread`].
    static SIP_MODE: std::cell::Cell<SipMode> = const { std::cell::Cell::new(SipMode::Auto) };
}

/// Set the [`SipMode`] of this thread until the returned guard is dropped
/// (the previous mode is then restored). A test hook: the differential
/// tests compare every mode, row for row.
#[doc(hidden)]
pub fn sip_mode_on_this_thread(mode: SipMode) -> SipModeGuard {
    SipModeGuard {
        previous: SIP_MODE.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`SipMode`] of this thread when dropped
/// ([`sip_mode_on_this_thread`]). The guard is `!Send`: dropped on another
/// thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct SipModeGuard {
    previous: SipMode,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for SipModeGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = SIP_MODE.try_with(|m| m.set(previous));
    }
}

/// The [`SipMode`] of this thread.
pub(super) fn mode() -> SipMode {
    SIP_MODE
        .try_with(std::cell::Cell::get)
        .unwrap_or(SipMode::Auto)
}

/// Whether information passes sideways on this thread at all.
pub(super) fn active() -> bool {
    mode() != SipMode::Off
}

/// Whether restricting an operand pays: one the store counts exactly
/// (`count`) only when fewer than half that many solutions pass (`passing`);
/// one it does not count always. Under [`SipMode::Always`], always.
pub(super) fn restriction_pays(count: Option<u64>, passing: usize) -> bool {
    match (mode(), count) {
        (SipMode::Off, _) => false,
        (SipMode::Always, _) | (SipMode::Auto, None) => true,
        (SipMode::Auto, Some(count)) => (passing as u64).saturating_mul(2) < count,
    }
}

/// The values an operand's variables may take (see the
/// [module docs](self)): per restricted variable, the sorted, distinct
/// dictionary ids the solutions before the operand give it.
pub(super) struct Restriction {
    sets: Vec<(usize, Vec<u32>)>,
    /// How many solutions the sets were taken from (the fewest of the
    /// sources').
    rows: usize,
}

impl Restriction {
    /// The restriction of `vars` by the solutions of every source: a
    /// variable each solution of a source binds may only take the values
    /// that source gives it (all sources' values, intersected). Predicate
    /// variables and synthetic ids are left out (see the module docs).
    pub(super) fn from_sources(
        sources: &[&[Binding]],
        vars: &[usize],
        layout: &VarLayout,
    ) -> Restriction {
        let mut sets: Vec<(usize, Vec<u32>)> = Vec::new();
        for &v in vars {
            if layout.is_pred[v] {
                continue;
            }
            let mut set: Option<Vec<u32>> = None;
            for rows in sources {
                let Some(mut values) = rows.iter().map(|b| b[v]).collect::<Option<Vec<u32>>>()
                else {
                    // A solution leaves `v` unbound: it is compatible with
                    // any value.
                    continue;
                };
                values.retain(|&id| !is_synth(id));
                values.sort_unstable();
                values.dedup();
                match &mut set {
                    Some(set) => retain_sorted(set, &values),
                    None => set = Some(values),
                }
            }
            if let Some(set) = set {
                sets.push((v, set));
            }
        }
        Restriction {
            sets,
            rows: sources.iter().map(|s| s.len()).min().unwrap_or(0),
        }
    }

    /// This restriction narrowed by `outer`'s sets of `vars`.
    fn meet(mut self, outer: &Restriction, vars: &[usize]) -> Restriction {
        for (v, values) in &outer.sets {
            if !vars.contains(v) {
                continue;
            }
            match self.sets.iter_mut().find(|(w, _)| w == v) {
                Some((_, set)) => retain_sorted(set, values),
                None => self.sets.push((*v, values.clone())),
            }
        }
        self.rows = self.rows.min(outer.rows);
        self
    }

    /// Whether no variable is restricted.
    pub(super) fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

/// One conjunct of a group, as [`Evaluator::join_plan`] leaves it.
pub(super) enum JoinPart {
    /// Evaluated in full: its solutions.
    Rows(Vec<Binding>),
    /// Counted exactly by the store, not evaluated yet: its solution count.
    Counted(u64),
    /// Handed out already ([`take`](Self::take)).
    Taken,
}

impl JoinPart {
    /// This part, leaving [`JoinPart::Taken`] in its place.
    pub(super) fn take(&mut self) -> JoinPart {
        std::mem::replace(self, JoinPart::Taken)
    }

    /// Its solution count, the size the join order is chosen by.
    fn len(&self) -> usize {
        match self {
            JoinPart::Rows(rows) => rows.len(),
            JoinPart::Counted(count) => usize::try_from(*count).unwrap_or(usize::MAX),
            JoinPart::Taken => 0,
        }
    }
}

/// A group's conjuncts ready to be joined ([`Evaluator::join_plan`]).
pub(super) struct JoinPlan {
    /// Per conjunct: its solutions, or its exact count.
    pub(super) parts: Vec<JoinPart>,
    /// Per conjunct: the variables it binds (`pattern_vars`).
    pub(super) vars: Vec<Vec<usize>>,
    /// The conjuncts in join order (`greedy_join_order`).
    pub(super) order: Vec<usize>,
}

/// Whether `e` holds an `EXISTS` / `NOT EXISTS`.
fn expr_has_exists(e: &Expr) -> bool {
    match e {
        Expr::Exists(..) => true,
        Expr::Var(_) | Expr::Const(_) | Expr::GraphFn { .. } | Expr::Pfn { .. } => false,
        Expr::Or(a, b) | Expr::And(a, b) | Expr::Arith(_, a, b) | Expr::Compare(_, a, b) => {
            expr_has_exists(a) || expr_has_exists(b)
        }
        Expr::Not(a) | Expr::Unary(_, a) => expr_has_exists(a),
        Expr::In { expr, list, .. } => expr_has_exists(expr) || list.iter().any(expr_has_exists),
        Expr::Builtin(_, args) | Expr::IriCall { args, .. } => args.iter().any(expr_has_exists),
        Expr::Aggregate { arg, .. } => arg.as_deref().is_some_and(expr_has_exists),
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The exact number of solutions of `gp` when the store counts it
    /// without evaluating it: one triple pattern with a variable subject
    /// and object (distinct) and a constant predicate (`count_so_by_p`,
    /// when below 2³¹ — `EXACT_COUNT_LIMIT`, the bound a `COUNT(*)` trusts
    /// too: the on-disk store's 32-bit counts saturate, and a transaction's
    /// overlay adjusts a saturated count to below `u32::MAX`) or a third
    /// distinct, pure predicate variable (`triple_count`, exact in every
    /// store), or a UNION of such. `None` for anything else, a mixed
    /// variable, or a predicate count not below that bound.
    pub(super) fn exact_count(&self, gp: &GraphPattern, layout: &VarLayout) -> Option<u64> {
        match gp {
            GraphPattern::Union(a, b) => self
                .exact_count(a, layout)?
                .checked_add(self.exact_count(b, layout)?),
            GraphPattern::Bgp(tps) => {
                let [tp] = tps.as_slice() else {
                    return None;
                };
                let var = |pt: &PatternTerm| -> Option<usize> {
                    let i = *layout.index.get(pt.as_var()?)?;
                    (!layout.pred_alias.contains_key(&i)).then_some(i)
                };
                let (s, o) = (var(&tp.subject)?, var(&tp.object)?);
                if s == o {
                    return None;
                }
                match &tp.predicate {
                    PatternTerm::Var(_) => {
                        let p = var(&tp.predicate)?;
                        if p == s || p == o || !layout.is_pred[p] {
                            return None;
                        }
                        Some(self.store.triple_count())
                    }
                    // A predicate not in the dictionary (or not an IRI)
                    // matches nothing.
                    PatternTerm::Term(_) => match self.compile_pattern(tp, layout) {
                        Some(PatPlan {
                            p: Slot::Const(p), ..
                        }) => {
                            let count = self.store.count_so_by_p(p);
                            (count < EXACT_COUNT_LIMIT).then_some(count)
                        }
                        Some(_) => None,
                        None => Some(0),
                    },
                }
            }
            _ => None,
        }
    }

    /// The conjuncts of a group ready to be joined, in the order
    /// [`eval_join`](Self::eval_join) joins them: the smallest first, then
    /// the smallest one connected to those before it (`greedy_join_order`),
    /// sizes being the solution counts of the full evaluations. A conjunct
    /// the store counts exactly ([`exact_count`](Self::exact_count)) is
    /// left [`JoinPart::Counted`] for its turn; any other one is evaluated
    /// (in the group's order). With sideways information passing off, every
    /// conjunct is evaluated.
    pub(super) fn join_plan(&self, conjuncts: &[&GraphPattern], layout: &VarLayout) -> JoinPlan {
        let sip = active();
        let mut parts = Vec::with_capacity(conjuncts.len());
        let mut vars = Vec::with_capacity(conjuncts.len());
        for c in conjuncts {
            vars.push(pattern_vars(c, layout));
            parts.push(match sip.then(|| self.exact_count(c, layout)).flatten() {
                Some(count) => JoinPart::Counted(count),
                None => JoinPart::Rows(self.eval_pattern(c, layout)),
            });
        }
        let order = {
            let meta: Vec<(usize, &[usize])> = parts
                .iter()
                .zip(&vars)
                .map(|(p, v)| (p.len(), v.as_slice()))
                .collect();
            greedy_join_order(&meta)
        };
        JoinPlan { parts, vars, order }
    }

    /// The solutions of a group's conjunct `c` (variables `vars`) taken
    /// from its [`JoinPlan`]: those of a [`JoinPart::Rows`], or, for a
    /// [`JoinPart::Counted`] one, its evaluation restricted by the
    /// solutions of `sources` joined before it and by `outer`
    /// ([`counted_restriction`](Self::counted_restriction)) — every
    /// solution those can join with, in the order of its full evaluation.
    pub(super) fn join_part_rows(
        &self,
        part: JoinPart,
        c: &GraphPattern,
        vars: &[usize],
        sources: &[&[Binding]],
        outer: Option<&Restriction>,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        match part {
            JoinPart::Rows(rows) => rows,
            JoinPart::Counted(count) => {
                match self.counted_restriction(count, vars, sources, outer, layout) {
                    Some(r) => self.eval_restricted(c, layout, &r),
                    None => self.eval_pattern(c, layout),
                }
            }
            // `JoinPlan::order` names each conjunct once.
            JoinPart::Taken => Vec::new(),
        }
    }

    /// The restriction of a counted conjunct (`count` solutions, variables
    /// `vars`) by the solutions of `sources` joined before it and by the
    /// group's own restriction `outer` — `None` when nothing restricts it
    /// or restricting does not pay ([`restriction_pays`]).
    fn counted_restriction(
        &self,
        count: u64,
        vars: &[usize],
        sources: &[&[Binding]],
        outer: Option<&Restriction>,
        layout: &VarLayout,
    ) -> Option<Restriction> {
        let passing = sources
            .iter()
            .map(|s| s.len())
            .chain(outer.map(|r| r.rows))
            .min()?;
        if !restriction_pays(Some(count), passing) {
            return None;
        }
        let mut r = Restriction::from_sources(sources, vars, layout);
        if sources.is_empty() {
            r.rows = usize::MAX;
        }
        if let Some(outer) = outer {
            r = r.meet(outer, vars);
        }
        (!r.is_empty()).then_some(r)
    }

    /// The solutions of an OPTIONAL's right side `b` that the left
    /// solutions `left` need: restricted to the values every left solution
    /// gives the variables `b` shares with them when the restriction can
    /// reach a BGP of `b` ([`restriction_reaches`](Self::restriction_reaches))
    /// and pays ([`restriction_pays`]), else all of them.
    pub(super) fn eval_optional_right(
        &self,
        left: &[Binding],
        b: &GraphPattern,
        layout: &VarLayout,
    ) -> Vec<Binding> {
        if !self.restriction_reaches(b)
            || !restriction_pays(self.exact_count(b, layout), left.len())
        {
            return self.eval_pattern(b, layout);
        }
        let r = Restriction::from_sources(&[left], &pattern_vars(b, layout), layout);
        if r.is_empty() {
            return self.eval_pattern(b, layout);
        }
        self.eval_restricted(b, layout, &r)
    }

    /// A subsequence of [`eval_pattern`](Self::eval_pattern)`(gp)` holding
    /// every solution `r` admits (see the [module docs](self) for how far
    /// the restriction reaches).
    pub(super) fn eval_restricted(
        &self,
        gp: &GraphPattern,
        layout: &VarLayout,
        r: &Restriction,
    ) -> Vec<Binding> {
        match gp {
            GraphPattern::Bgp(tps) => self.eval_bgp_restricted(tps, layout, &HashMap::new(), r),
            GraphPattern::Union(a, b) => {
                let mut rows = self.eval_restricted(a, layout, r);
                rows.extend(self.eval_restricted(b, layout, r));
                rows
            }
            GraphPattern::Filter(filters, inner) if self.filters_pass_restriction(filters) => {
                match inner.as_ref() {
                    // The FILTER pushed into the BGP as in its full
                    // evaluation, with the same plan (`filter_push`).
                    GraphPattern::Bgp(tps) => self.eval_filter_restricted(filters, tps, layout, r),
                    // The restriction does not pass a BIND; the FILTER over
                    // it is evaluated as in the full evaluation (which may
                    // push some conjuncts below the BIND).
                    GraphPattern::Extend(..) => self.eval_pattern(gp, layout),
                    _ => {
                        let mut rows = self.eval_restricted(inner, layout, r);
                        self.retain_filtered(&mut rows, filters, layout);
                        rows
                    }
                }
            }
            GraphPattern::Join(_, _) => {
                let mut conjuncts = Vec::new();
                flatten_join(gp, &mut conjuncts);
                self.eval_join_restricted(&conjuncts, layout, Some(r))
            }
            GraphPattern::LeftJoin(a, b, filters) => {
                let left = self.eval_restricted(a, layout, r);
                self.eval_optional(left, a, b, filters, layout)
            }
            GraphPattern::Minus(a, b) => {
                let left = self.eval_restricted(a, layout, r);
                self.eval_minus_of(left, a, b, layout)
            }
            _ => self.eval_pattern(gp, layout),
        }
    }

    /// Whether [`eval_restricted`](Self::eval_restricted) can hand a
    /// restriction down to a BGP of `gp` (a group counts: its counted
    /// conjuncts take it). Building the value sets for a right side it
    /// cannot reach — a BIND, VALUES, sub-SELECT, GRAPH, SERVICE or path —
    /// would only cost a sort of the left side's values.
    fn restriction_reaches(&self, gp: &GraphPattern) -> bool {
        match gp {
            GraphPattern::Bgp(_) | GraphPattern::Join(_, _) => true,
            GraphPattern::Union(a, b) => self.restriction_reaches(a) || self.restriction_reaches(b),
            GraphPattern::Filter(filters, inner) => {
                self.filters_pass_restriction(filters) && self.restriction_reaches(inner)
            }
            GraphPattern::LeftJoin(a, _, _) | GraphPattern::Minus(a, _) => {
                self.restriction_reaches(a)
            }
            _ => false,
        }
    }

    /// Whether a restriction passes through FILTER `filters`: each keeps or
    /// drops a solution on its own, unless it calls a volatile function or
    /// holds an EXISTS, whose evaluations would then differ.
    fn filters_pass_restriction(&self, filters: &[Expr]) -> bool {
        !filters
            .iter()
            .any(|f| self.expr_is_volatile(f) || expr_has_exists(f))
    }

    /// [`eval_bgp_constrained`](Self::eval_bgp_constrained) restricted by
    /// `r` ([`prepare_bgp_restricted`](Self::prepare_bgp_restricted)).
    fn eval_bgp_restricted(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        r: &Restriction,
    ) -> Vec<Binding> {
        let none = FilterEstimates::default();
        self.run_bgp(
            self.prepare_bgp_restricted(tps, layout, str_constraints, &none, r),
            layout,
        )
    }

    /// [`prepare_bgp`](Self::prepare_bgp) (with the filter `estimates` of
    /// a FILTER pushed into the BGP, as its full evaluation has them), then
    /// `r`'s sets added to the candidate sets of the variables in a subject
    /// or object position: the plan is the full evaluation's, the
    /// candidates only cut its solutions to a subsequence. A BGP with a
    /// mixed predicate variable is left unrestricted. A plan that cannot
    /// depend on the candidate sets is prepared without the VS-tree
    /// refinement ([`prepare_bgp_for`](Self::prepare_bgp_for)).
    pub(super) fn prepare_bgp_restricted(
        &self,
        tps: &[TriplePattern],
        layout: &VarLayout,
        str_constraints: &SubstringConstraints,
        estimates: &FilterEstimates,
        r: &Restriction,
    ) -> PreparedBgp {
        let mut prepared = self.prepare_bgp_est(tps, layout, str_constraints, estimates, true);
        if let PreparedBgp::Plan(p) = &mut prepared {
            if !mixed_slots(&p.plans, layout).is_empty() {
                return prepared;
            }
            for (v, values) in &r.sets {
                let at = |slot: &Slot| matches!(slot, Slot::Var(x) if x == v);
                if !p.plans.iter().any(|pl| at(&pl.s) || at(&pl.o)) {
                    continue;
                }
                match p.cands.entry(*v) {
                    Entry::Occupied(mut e) => narrow(e.get_mut(), values),
                    Entry::Vacant(e) => {
                        e.insert(Arc::new(values.clone()));
                    }
                }
            }
        }
        prepared
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::marker::PhantomData;

    /// `IsSend::<T>::SEND`: whether `T` is `Send`, decided at compile time.
    /// The inherent constant exists only for a `Send` type and takes
    /// precedence over the trait's default.
    struct IsSend<T>(PhantomData<T>);

    trait NotSend {
        const SEND: bool = false;
    }

    impl<T> NotSend for IsSend<T> {}

    impl<T: Send> IsSend<T> {
        const SEND: bool = true;
    }

    /// The guards of the thread-local test hooks cannot be moved to another
    /// thread, whose mode they would restore when dropped there (leaving
    /// their own thread in the mode they set). Fails with a guard `Send`.
    #[test]
    fn the_mode_guards_stay_on_their_thread() {
        assert_eq!(
            [
                IsSend::<SipMode>::SEND,
                IsSend::<SipModeGuard>::SEND,
                IsSend::<FilterPushdownGuard>::SEND,
                IsSend::<vs_policy::SeedLimitGuard>::SEND,
                IsSend::<ValueSetsGuard>::SEND,
                IsSend::<TermBatchesGuard>::SEND,
            ],
            [true, false, false, false, false, false],
            "SipMode (the check itself), SipModeGuard, FilterPushdownGuard, SeedLimitGuard, \
             ValueSetsGuard, TermBatchesGuard"
        );
    }
}
