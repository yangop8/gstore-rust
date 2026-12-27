//! `ORDER BY ?v LIMIT k` read from its best end.
//!
//! The heap of a top-k query keeps the `k` best solutions, but the pattern
//! gives them in the order of the subjects: every value of `?v` is looked at
//! to find the few that count, `FILTER(?v < 1000)` or not. When the store
//! keeps the values of `?x <p> ?v` in `ORDER BY` order
//! ([`TripleSource::value_order`]), the pattern is evaluated for the best
//! values first, and once the heap is full nothing else can enter it.
//!
//! # The same answer
//!
//! The values are taken from the best end in *batches* that end between two
//! values `ORDER BY` tells apart. For a batch, the prepared plan runs as it
//! is, with the candidate sets of `?x` and `?v` cut to the batch: an executor
//! reads each pattern in one order and drops what is not in the sets
//! ([`value_sets`](super::value_sets) relies on the same), so the solutions of
//! the batch come as they would have come in a full evaluation, in the same
//! order and as often. They go into the same heap. Two solutions with the
//! same first key are in one batch, so the ties of the `ORDER BY` are decided
//! as before; a solution of a later batch has a worse first key than all of
//! the earlier ones. When the heap is full after a batch, or no value is left,
//! it holds what a full evaluation would have left in it.
//!
//! # When it is tried
//!
//! The first key is a variable `?v`, ascending or descending, and the WHERE
//! clause one BGP under FILTERs whose conjuncts are all pushed into it
//! (`filter_push`), BINDs of other variables and `GRAPH <g>`: operators that
//! hand on each solution, or drop it, at a small cost ([`Bound::seek`]). The
//! BGP has `?x <p> ?v`, and its left-deep plan starts with a pattern of the
//! subject `?x` and a constant predicate, so that the candidates of `?x` are
//! all it reads, and its solutions come in their order.
//!
//! # What it may cost
//!
//! Costs are entries of a posting list handed out, as in
//! [`value_sets`](super::value_sets); the store says what a look-up costs. An
//! attempt that fails is paid on top of the full evaluation. So there is none
//! where the values it needs *at least* cost more than a [`SHARE`]th of the
//! plan's first scan, which the full evaluation cannot do without; and one
//! ends as soon as it has cost that much. (Triples of that scan that have no
//! candidate are passed over, which is next to nothing beside the look-ups of
//! an attempt: [`Evaluator::least_cost`].) Conjuncts on `?v` may spare the full
//! evaluation most of that scan, where few values are to be tested and few
//! subjects have one that passes: the share is one of that then ([`Rest`]).
//! Conjuncts on another variable may have cut that scan by now
//! (`value_sets`): the rows left are looked up in the next pattern, and the
//! share is one of these look-ups then ([`Evaluator::least_cost`]).
//!
//! Everything is counted before it is done: the values tested, the subjects of
//! a run of ties (which are not begun when there are too many), the look-ups
//! of the plan ([`Evaluator::overspent`]), the solutions that go to the heap.
//! The first batch is a small one: when the other solutions cost more than is
//! left, if they cost as much as the first ones, the attempt ends there. A
//! failed attempt leaves nothing behind: the heap starts over, the candidate
//! sets are put back, and the full evaluation runs as if there had been none.
//!
//! What makes an attempt fail is a FILTER, or a join, that drops the solutions
//! with the best values, which no statistic tells beforehand. The conjuncts on
//! `?v` itself are tested before a subject is looked up, and where they
//! compare it with a constant, only values in reach of that are looked at
//! ([`Reach`]): `FILTER(?v < 1000)` begins at 1000. So pages by key cost the
//! same however far down they are.
//!
//! An order is made for the queries to come, by one that finds that its
//! predecessors have paid for it (`store::value_order`): never by the first.

use std::cell::Cell;
use std::cmp::Ordering;
use std::ops::Range;

use super::key_bound::{Bound, StepBound};
use super::topk::{BgpPlan, Flow, Sink};
use super::value_sets::{constants, Of, Starts, DECODE, LATE_ROW, LEAST_START, PASSED, ROW, VISIT};
use super::*;
use crate::query::value::{datetime_instant, order_key_tuple, OrdF64, OrderKey};
use crate::store::read_scope::{note_read_error, ReadScope};
use crate::store::{KeptOrder, ValueOrder};

const GO: Flow = ControlFlow::Continue(());
const STOP: Flow = ControlFlow::Break(());

/// An attempt may cost one in this many of what the full evaluation costs at
/// least.
const SHARE: u64 = 8;
/// The cost of a subject read from a value's list, and looked for among the
/// candidates of its variable.
const SUBJECT: u64 = 4;
const CANDIDATE: u64 = 16;
/// The cost of a value looked for among those known to pass.
const KNOWN: u64 = 16;
/// The cost of putting one value in order: it is read about twice.
const ORDERED: u64 = 2 * DECODE;
/// The most subjects in the first batch: enough to see what a solution costs.
const FIRST_BATCH: usize = 64;
/// The least a subject costs the full evaluation that a value led it to: found
/// and looked up in the order of the subjects.
const FOUND: u64 = 2 * ROW;
/// How many values an attempt may count the subjects of to learn what it may
/// cost ([`Rest`]), whatever that is.
const FIRST_COUNTS: u64 = 8;
/// The most constants of a conjunct that are looked up to see whether it is an
/// equality.
const FEW_CONSTANTS: u64 = 8;
/// An order that costs more than this many times what the query costs without
/// it is not made during that query, whoever has paid for it.
const MOST_PRICE: u64 = 4;

/// When a top-k query is evaluated from its best values on, on this thread. A
/// test hook: the differential tests compare the modes.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BestFirst {
    /// Never.
    Off,
    /// Where it is expected to pay (the default).
    Auto,
    /// Wherever the conditions hold, at whatever cost, and the order is made at
    /// once.
    Always,
    /// The same, but an attempt may cost this much at most.
    Within(u64),
}

thread_local! {
    /// See [`best_first_on_this_thread`].
    static MODE: Cell<BestFirst> = const { Cell::new(BestFirst::Auto) };
}

/// Set the [`BestFirst`] mode of this thread until the returned guard is
/// dropped (the previous mode is then restored).
#[doc(hidden)]
pub fn best_first_on_this_thread(mode: BestFirst) -> BestFirstGuard {
    BestFirstGuard {
        previous: MODE.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`BestFirst`] mode of this thread when dropped
/// ([`best_first_on_this_thread`]). The guard is `!Send`: dropped on another
/// thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct BestFirstGuard {
    previous: BestFirst,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for BestFirstGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = MODE.try_with(|m| m.set(previous));
    }
}

/// The heap whose rows an operator hands on: how many it keeps, and in which
/// order.
pub(super) struct Seek {
    pub(super) k: usize,
    pub(super) descending: bool,
    /// The first key is the only one.
    pub(super) one_key: bool,
}

/// What an attempt has left to spend (`u64::MAX` outside of one), and what a
/// look-up costs it.
pub(super) struct Meter {
    left: Cell<u64>,
    lookup: Cell<u64>,
}

impl Default for Meter {
    fn default() -> Meter {
        Meter {
            left: Cell::new(u64::MAX),
            lookup: Cell::new(0),
        }
    }
}

/// Values that `ORDER BY` does not tell apart, those of them that can be a
/// solution's, and how many triples have them.
struct Tie {
    values: Vec<u32>,
    triples: u64,
}

/// The values of an order not taken yet, best first: a range of places in it,
/// taken from one end.
struct Walk<'o> {
    order: &'o ValueOrder,
    left: Range<usize>,
    descending: bool,
}

impl Walk<'_> {
    /// The places of the best values left that tie.
    fn next_tie(&mut self) -> Option<Range<usize>> {
        let Range { mut start, mut end } = self.left;
        if start >= end {
            return None;
        }
        if self.descending {
            start = end - 1;
            while start > self.left.start && self.order.ties_with_previous(start) {
                start -= 1;
            }
            self.left.end = start;
        } else {
            end = start + 1;
            while end < self.left.end && self.order.ties_with_previous(end) {
                end += 1;
            }
            self.left.start = end;
        }
        Some(start..end)
    }
}

/// Where the values a conjunct `?v op constant` may hold for lie in the
/// `ORDER BY` order: between two points of one group of keys. A value in reach
/// is still tested.
struct Reach {
    group: u8,
    low: Option<Point>,
    high: Option<Point>,
}

enum Point {
    Number(OrdF64),
    Text(String),
}

impl Point {
    /// Where `key`, of the point's group, stands to it.
    fn order(&self, key: &OrderKey) -> Ordering {
        match self {
            Point::Number(n) => key.1.cmp(n),
            Point::Text(t) => key.3.as_str().cmp(t),
        }
    }
}

impl Reach {
    /// The reach of `value` under `op`; `None` when there is none, or it is
    /// not known.
    fn of(op: CompareOp, value: &Value) -> Option<Reach> {
        let (group, low, high) = match value {
            Value::Bool(_) => (4, None, None),
            Value::Iri(text) => (2, Point::text(text), Point::text(text)),
            Value::Str { value, .. } => (5, Point::text(value), Point::text(value)),
            v if v.is_numeric() => {
                // Numbers are compared at the precision of the less precise
                // one, a float's at worst; the order has them as doubles. What
                // is further away than such a rounding compares as it is
                // ordered. (But not beyond the largest float, which are all
                // equal to its infinity.)
                let n = v.as_f64().filter(|n| n.abs() < f64::from(f32::MAX) / 2.0)?;
                let slack = n.abs() * f64::from(f32::EPSILON) * 4.0 + f64::from(f32::MIN_POSITIVE);
                let point = |n| Some(Point::Number(OrdF64(n)));
                (3, point(n - slack), point(n + slack))
            }
            v => {
                let at = || Some(Point::Number(OrdF64(datetime_instant(v)?)));
                (6, Some(at()?), at())
            }
        };
        let (low, high) = match op {
            CompareOp::Lt | CompareOp::Le => (None, high),
            CompareOp::Gt | CompareOp::Ge => (low, None),
            CompareOp::Eq => (low, high),
            CompareOp::Ne => return None,
        };
        Some(Reach { group, low, high })
    }

    /// Where `key` stands to the reach: before it, in it, or behind it.
    fn place(&self, key: &OrderKey) -> Ordering {
        key.0.cmp(&self.group).then_with(|| {
            let beyond = |p: &Option<Point>, side| p.as_ref().is_some_and(|p| p.order(key) == side);
            if beyond(&self.low, Ordering::Less) {
                Ordering::Less
            } else if beyond(&self.high, Ordering::Greater) {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
    }
}

impl Point {
    fn text(text: &str) -> Option<Point> {
        Some(Point::Text(text.to_owned()))
    }
}

/// `value op term` as `term op value`.
fn flipped(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Lt => CompareOp::Gt,
        CompareOp::Le => CompareOp::Ge,
        CompareOp::Gt => CompareOp::Lt,
        CompareOp::Ge => CompareOp::Le,
        CompareOp::Eq | CompareOp::Ne => op,
    }
}

/// What the full evaluation costs at least when it does not have to read all of
/// its first scan: conjuncts on `?v` may tell it the subjects beforehand. It
/// tests every value then (`value_sets`), in the order of the dictionary, and
/// looks up the subjects of those that pass. How many these are the values in
/// reach tell, the best one and a few spread evenly over it, and more as an
/// attempt needs to spend more.
struct Rest<'o> {
    /// What is known of that cost, and the cost of the whole scan.
    least: u64,
    scan: u64,
    /// The values in reach that were not counted yet.
    uncounted: Box<dyn Iterator<Item = u32> + 'o>,
}

/// The numbers below `n`, each once: the first of them are spread evenly, and
/// so are the first two, the first four, ….
fn spread(n: usize) -> impl Iterator<Item = usize> {
    let halves = |step: &usize| (*step > 1).then_some(step / 2);
    let steps = std::iter::successors(Some(n.next_power_of_two()), halves);
    let places = steps.flat_map(move |step| (step..n).step_by(2 * step));
    places.chain((n > 0).then_some(0))
}

/// Why an attempt ended without an answer.
enum Failed {
    /// It has cost what it may.
    TooDear,
    /// The query was cancelled.
    Stopped,
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Whether the attempt that is running, if one is, cannot pay for `units`
    /// more.
    #[inline]
    pub(super) fn overspent(&self, units: u64) -> bool {
        let left = self.meter.left.get();
        if left == u64::MAX {
            return false;
        }
        self.meter.left.set(left.saturating_sub(units));
        left < units
    }

    /// [`overspent`](Self::overspent) with the cost of one more look-up.
    #[inline]
    pub(super) fn overspent_by_lookup(&self) -> bool {
        self.overspent(self.meter.lookup.get())
    }

    /// Whether every conjunct `filter` pushes that mentions one variable
    /// mentions that of `bound`, there is one, and none is an equality that
    /// leads to its values at once: an attempt needs no sets of the values they
    /// admit, and may do better without. Not where the variable is in several
    /// patterns of `plan`: from the values that pass, any of them may lead to
    /// far fewer subjects than the one an attempt goes by.
    pub(super) fn seeks_tested_values(
        &self,
        plan: &BgpPlan,
        filter: &BgpFilter<'_>,
        bound: Option<Bound<'_>>,
        layout: &VarLayout,
    ) -> bool {
        let Some(bound) = bound.filter(|b| b.seek().is_some()) else {
            return false;
        };
        let is_key = |slot: &Slot| slot.var() == Some(bound.var());
        let of_key = plan.plans.iter().filter(|p| is_key(&p.s) || is_key(&p.o));
        if of_key.count() > 1 {
            return false;
        }
        let tests = filter.tests_of_one_variable(layout);
        let is_equality = |test: &&Expr| match constants(test) {
            0 => false,
            n => n > FEW_CONSTANTS || self.equal_ids(test, layout).is_some(),
        };
        let [(v, tests)] = tests.as_slice() else {
            return false;
        };
        *v == bound.var() && !tests.iter().any(is_equality)
    }

    /// What `bound` seeks in the BGP `plan` under `filter`, with the variable and
    /// the predicate of its values and their order, where the conditions for an
    /// attempt hold (see the [module docs](self)), whatever that may cost.
    fn sought<'b>(
        &self,
        plan: &BgpPlan,
        layout: &VarLayout,
        filter: Option<&BgpFilter<'_>>,
        bound: Bound<'b>,
    ) -> Option<(&'b Seek, usize, PredId, KeptOrder<'a>)> {
        let seek = bound.seek()?;
        let mode = MODE.try_with(Cell::get).unwrap_or(BestFirst::Off);
        if mode == BestFirst::Off || plain_plans() || filter.is_some_and(BgpFilter::has_rest) {
            return None;
        }
        let (x, pred) = start_of(plan, bound.var(), layout)?;
        Some((seek, x, pred, self.store.value_order(pred)?))
    }

    /// Whether [`best_first`](Self::best_first) may evaluate the BGP `plan`
    /// under `filter`.
    pub(super) fn may_seek(
        &self,
        plan: &BgpPlan,
        layout: &VarLayout,
        filter: &BgpFilter<'_>,
        bound: Option<Bound<'_>>,
    ) -> bool {
        bound.is_some_and(|b| self.sought(plan, layout, Some(filter), b).is_some())
    }

    /// Evaluate the BGP `plan` for the best values of the first `ORDER BY` key
    /// only, where that is expected to be enough (see the
    /// [module docs](self)): `Break` when it was, or the query was cancelled;
    /// `Continue` when it has to be evaluated in full, and is as it was.
    /// `sched`: the schedule of `filter` for the plan, if there is one yet.
    pub(super) fn best_first(
        &self,
        plan: &mut BgpPlan,
        layout: &VarLayout,
        filter: Option<&BgpFilter<'_>>,
        sched: Option<&Schedule<'_>>,
        bound: Option<Bound<'_>>,
        sink: &mut Sink<'_>,
    ) -> ControlFlow<Flow> {
        const FULL: ControlFlow<Flow> = ControlFlow::Continue(());
        let Some(bound) = bound else {
            return FULL;
        };
        let Some((seek, x, pred, kept)) = self.sought(plan, layout, filter, bound) else {
            return FULL;
        };
        let mode = MODE.try_with(Cell::get).unwrap_or(BestFirst::Off);
        let v = bound.var();

        let (full, row) = self.least_cost(plan, v, filter);
        let (budget, at_any_cost) = match mode {
            BestFirst::Always => (u64::MAX - 1, true),
            BestFirst::Within(units) => (units, true),
            _ => (full / SHARE, false),
        };
        let tests = filter.map_or_else(Vec::new, |f| f.tests_of_one_variable(layout));
        let tests = tests.into_iter().find(|(w, _)| *w == v);
        let tests = tests.map_or_else(Vec::new, |(_, tests)| tests);
        let values = self.store.pred_distinct_obj(pred);
        let searches = tests.len() as u64 * probes(values) * DECODE;
        let need = self.least_need(plan, (x, pred), values, seek.k, kept.lookup());
        if !at_any_cost && (full < LEAST_START || need.saturating_add(searches) > budget) {
            return FULL;
        }
        // What the evaluation costs without an order: the first scan, and a look
        // at each value.
        let looks = |full: u64| (full / row).min(values as u64).saturating_mul(DECODE);
        let without = full.saturating_add(looks(full));
        let Some(order) = self.order_for(&kept, values, without, need, at_any_cost) else {
            return FULL;
        };

        let before = self.stats.get();
        let made = filter.filter(|f| sched.is_none() && !f.is_inert());
        let made = made.map(|f| f.schedule(&plan.plans, &plan.exec, &plan.known, layout));
        let mut attempt = Attempt {
            ev: self,
            layout,
            pred,
            lookup: kept.lookup(),
            allowed: budget,
            spent: 0,
            need,
            triples: self.store.pred_card(pred) as u64 / values.max(1) as u64,
            // (Without a schedule, the sets of the values that pass are still to
            // be made.)
            rest: (!at_any_cost && sched.is_none() && !tests.is_empty()).then(|| Rest {
                least: 0,
                scan: full,
                uncounted: Box::new(std::iter::empty()),
            }),
            tests,
            x: (x, plan.cands.remove(&x)),
            v: (v, plan.cands.remove(&v)),
            known: std::mem::take(&mut plan.known),
            sched: sched.or(made.as_ref()),
            step: bound.in_every_step(plan),
            bound,
            seek,
            looked: 0,
            before: 0,
            found: 0,
        };
        let members = std::mem::take(&mut plan.members);
        let end = attempt.run(plan, &order, sink);
        plan.members = members;
        plan.known = std::mem::take(&mut attempt.known);
        for (slot, set) in [&mut attempt.x, &mut attempt.v] {
            match set.take() {
                Some(set) => plan.cands.insert(*slot, set),
                None => plan.cands.remove(slot),
            };
        }
        let spent = attempt.spent;
        let full = attempt.rest.as_ref().map_or(full, |rest| rest.least);
        drop(attempt);
        drop(made);

        let now = self.stats.get();
        if matches!(end, Err(Failed::TooDear)) {
            // The full evaluation counts what it counts without an attempt
            // before it.
            self.stats.set(EvalStats {
                best_first_subjects: now.best_first_subjects,
                ..before
            });
            bound.key().start_over();
        }
        self.bump(|s| {
            s.best_first_runs += u64::from(end.is_ok());
            s.best_first_work = s.best_first_work.saturating_add(spent);
        });
        match end {
            Ok(()) => {
                kept.credit(full.saturating_add(looks(full)).saturating_sub(spent));
                ControlFlow::Break(GO)
            }
            Err(Failed::Stopped) => ControlFlow::Break(STOP),
            Err(Failed::TooDear) => FULL,
        }
    }

    /// What the full evaluation of `plan` costs at least: its first scan, where
    /// the triples without a candidate at an end are only passed over, or the
    /// candidates looked up in ascending order, whichever is less. (A look-up of
    /// an attempt costs several times that of the next subject: these lie apart.)
    /// Or, where sets of values have cut that scan, what it costs to
    /// [look up](Self::next_looked_up) the rows left. And what a row of it costs
    /// then.
    fn least_cost(&self, plan: &BgpPlan, v: usize, filter: Option<&BgpFilter<'_>>) -> (u64, u64) {
        let scan = Starts::of(&plan.plans, &plan.exec, self.store).cost(Of::Start, &plan.cands);
        let first = plan.exec.order.first().map(|&i| &plan.plans[i]);
        let Some(&PatPlan {
            s: Slot::Var(s),
            p: Slot::Const(p),
            o: Slot::Var(o),
        }) = first
        else {
            return (scan, ROW);
        };
        let card = self.store.pred_card(p) as u64;
        let distinct = [
            (s, self.store.pred_distinct_subj(p)),
            (o, self.store.pred_distinct_obj(p)),
        ];
        let mut rows_left = card;
        let least = distinct.into_iter().filter_map(|(end, distinct)| {
            let members = plan.cands.get(&end)?.len() as u64;
            let rows = members.saturating_mul(card) / (distinct as u64).max(1);
            rows_left = rows_left.min(rows);
            let found = members.saturating_mul(ROW).min(card / PASSED);
            Some(rows.saturating_mul(ROW).saturating_add(found))
        });
        let least = least.fold(scan, u64::min);
        let next = match self.next_looked_up(plan, v, filter) {
            Some(next) => next.min(card).saturating_mul(ROW),
            None => 0,
        };
        match next.min(rows_left.saturating_mul(LATE_ROW)) {
            looked_up if looked_up > least => (looked_up, LATE_ROW),
            _ => (least, ROW),
        }
    }

    /// Where sets of values have cut the first scan of `plan`, `?s <p> ?o`: how
    /// many triples the next pattern's predicate has, if every row left is looked
    /// up in it. Nothing may drop one before that: no conjunct of `filter`, but
    /// for those whose values its candidates are, nor the bound of the heap, which
    /// needs `?v`. (An attempt spares nearly all of these look-ups, which are most
    /// of what the evaluation costs: that few rows are left is no reason against
    /// one. Reading the next pattern through may be less, though.)
    fn next_looked_up(
        &self,
        plan: &BgpPlan,
        v: usize,
        filter: Option<&BgpFilter<'_>>,
    ) -> Option<u64> {
        let [first, next, ..] = plan.exec.order.as_slice() else {
            return None;
        };
        let (first, next) = (&plan.plans[*first], &plan.plans[*next]);
        let ends = [first.s.var()?, first.o.var()?];
        let is_cut =
            |w: &usize| plan.known.iter().any(|(k, _)| k == w) && plan.cands.contains_key(w);
        let may_drop = |vars: &[usize]| {
            vars.iter().all(|w| ends.contains(w)) && !matches!(vars, [w] if is_cut(w))
        };
        if plan.known.is_empty()
            || ends[0] == ends[1]
            || ends[1] == v
            || filter.is_some_and(|f| f.pushed_vars().any(may_drop))
        {
            return None;
        }
        Some(match next.p {
            Slot::Const(p) => self.store.pred_card(p) as u64,
            _ => u64::MAX,
        })
    }

    /// The least an attempt has to cost once it is known where to begin: `k`
    /// solutions, one of each subject, with the candidates of `?x` spread evenly
    /// over the values.
    fn least_need(
        &self,
        plan: &BgpPlan,
        (x, pred): (usize, PredId),
        values: usize,
        k: usize,
        lookup: u64,
    ) -> u64 {
        let card = (self.store.pred_card(pred) as u64).max(1);
        let (k, values) = (k as u64, (values as u64).max(1));
        let candidates = plan.cands.get(&x).map(|c| c.len() as u64);
        // One in `share` triples of the predicate has a candidate.
        let share = card / candidates.unwrap_or(card).clamp(1, card);
        let subjects = k.saturating_mul(share).min(card);
        let read = subjects.div_ceil(card.div_ceil(values)).min(values);
        let each = SUBJECT + candidates.map_or(0, |_| CANDIDATE);
        let steps = plan.exec.order.len() as u64;
        read.saturating_mul(2 * lookup)
            .saturating_add(subjects.saturating_mul(each))
            .saturating_add(k.saturating_mul(steps * lookup + DECODE))
    }

    /// The order of the values of `kept`'s predicate: the one kept, or one made
    /// now if it is due (or `at_once`). `None` when there is none yet; the
    /// query then pays what it costs `without`, less the `need` it would have
    /// had.
    fn order_for(
        &self,
        kept: &KeptOrder<'_>,
        values: usize,
        without: u64,
        need: u64,
        at_once: bool,
    ) -> Option<Arc<ValueOrder>> {
        if let Some(order) = kept.get() {
            return Some(order);
        }
        if !value_order::can_be_ordered(values) {
            return None;
        }
        let price = (values as u64).saturating_mul(ORDERED);
        let affordable = price <= without.saturating_mul(MOST_PRICE);
        if !at_once && !(affordable && kept.is_due(values, price)) {
            kept.pay(without.saturating_sub(need));
            return None;
        }
        let scope = ReadScope::enter();
        let order = self.order_of_values(kept.objects());
        let failed = scope.take_error();
        drop(scope);
        if let Some(e) = failed {
            note_read_error(e);
            return None;
        }
        let order = Arc::new(order?);
        self.bump(|s| s.value_orders_made += 1);
        kept.put(&order, price);
        Some(order)
    }
}

/// How many values are looked at to find both ends of a reach among `values`.
fn probes(values: usize) -> u64 {
    2 * u64::from(values.max(1).ilog2() + 1)
}

/// An evaluation from the best values on.
struct Attempt<'t, 'a, S: TripleSource> {
    ev: &'t Evaluator<'a, S>,
    layout: &'t VarLayout,
    /// `<p>`.
    pred: PredId,
    /// The cost of a look-up, what may be spent, and what was.
    lookup: u64,
    allowed: u64,
    spent: u64,
    /// What it takes at least ([`Evaluator::least_need`]).
    need: u64,
    /// How many triples a value has on average: they are read all or none.
    triples: u64,
    /// While more may be allowed, by what the values tell.
    rest: Option<Rest<'t>>,
    /// The conjuncts on `?v` alone.
    tests: Vec<&'t Expr>,
    /// The slots of `?x` and `?v`, and the candidates the plan has for them.
    x: (usize, Option<Arc<Vec<u32>>>),
    v: (usize, Option<Arc<Vec<u32>>>),
    known: super::value_sets::KnownValues,
    sched: Option<&'t Schedule<'t>>,
    bound: Bound<'t>,
    step: StepBound<'t>,
    seek: &'t Seek,
    /// How many values and subjects were looked at, for the polls.
    looked: usize,
    /// What was spent before the first batch, and how many solutions were handed
    /// on to the heap since.
    before: u64,
    found: usize,
}

type Tried<T> = std::result::Result<T, Failed>;

/// Whether a value passes the conjuncts on `?v`, and what it cost to see that.
type Passes<'p> = dyn FnMut(u32) -> (u64, bool) + 'p;

impl<'t, S: TripleSource> Attempt<'t, '_, S> {
    fn left(&self) -> u64 {
        self.allowed.saturating_sub(self.spent)
    }

    /// Spend `units`, if they are left.
    fn spend(&mut self, units: u64) -> Tried<()> {
        let enough = units <= self.left();
        self.spent = self.spent.saturating_add(units.min(self.left()));
        enough.then_some(()).ok_or(Failed::TooDear)
    }

    /// See that `units` are left to spend, or all there is to allow
    /// ([`Rest`]).
    fn allow(&mut self, units: u64, passes: &mut Passes<'_>) -> Tried<()> {
        while self.left() < units {
            let Some(rest) = self.rest.as_mut().filter(|r| r.least < r.scan) else {
                break;
            };
            let Some(id) = rest.uncounted.next() else {
                break;
            };
            // (Counted for four times as much as is missing: more will be soon, and
            // there may be no other value.)
            let wanted = self.spent.saturating_add(units).saturating_mul(SHARE);
            let missing = wanted.saturating_sub(rest.least).saturating_mul(4);
            let most = missing.min(rest.scan - rest.least).div_ceil(FOUND);
            self.poll()?;
            let (cost, passes) = passes(id);
            self.spend(cost)?;
            if passes {
                self.spend(2 * self.lookup)?;
                let n = self.ev.store.count_s_by_po_within(self.pred, id, most);
                let cost = n.unwrap_or(0).min(most).saturating_mul(FOUND);
                if let Some(rest) = &mut self.rest {
                    rest.least = rest.least.saturating_add(cost);
                    self.allowed = self.allowed.max(rest.least / SHARE);
                }
            }
        }
        Ok(())
    }

    /// Look at one more value or subject.
    fn poll(&mut self) -> Tried<()> {
        self.looked += 1;
        if self.looked.is_multiple_of(SCAN_POLL) && self.ev.cancelled() {
            return Err(Failed::Stopped);
        }
        Ok(())
    }

    /// Whether the solutions still missing cost more than is left, if they cost
    /// as much each as those there are.
    fn is_hopeless(&mut self, passes: &mut Passes<'_>) -> Tried<bool> {
        let spent = self.spent - self.before;
        let Some(each) = spent.checked_div(self.found as u64) else {
            return Ok(false);
        };
        let missing = self.seek.k.saturating_sub(self.found) as u64;
        let units = each.saturating_mul(missing);
        self.allow(units, passes)?;
        Ok(units > self.left())
    }

    /// Run `plan` for one batch of values after the other, from the best end of
    /// `order`, until the heap is full or no value is left.
    fn run(&mut self, plan: &mut BgpPlan, order: &'t ValueOrder, sink: &mut Sink<'_>) -> Tried<()> {
        let (ev, v) = (self.ev, self.v.0);
        let mut walk = Walk {
            order,
            left: self.in_reach(order)?,
            descending: self.seek.descending,
        };
        // The values that pass the conjuncts on `?v`: those found beforehand, or
        // the ones they hold for.
        let known = std::mem::take(&mut self.known);
        let passing = known.iter().find(|(w, _)| *w == v);
        let passing = passing.map(|(_, ids)| ids.as_slice());
        let tests = std::mem::take(&mut self.tests);
        let many = usize::try_from(self.left() / DECODE).unwrap_or(usize::MAX);
        let test = ev.test_of_values(&tests, many.min(walk.left.len()), self.layout);
        let cost = match (passing, tests.as_slice(), &self.v.1) {
            (None, [_, ..], _) => DECODE,
            (None, [], None) => 1,
            _ => KNOWN,
        };
        let candidates = self.v.1.clone();
        let candidates = candidates.as_deref().map(Vec::as_slice);
        let mut row = Binding::unbound(self.layout.len());
        let mut passes = |id: u32| {
            row[v] = Some(id);
            in_candidates(candidates, id)
                && passing.map_or_else(|| test(&row), |ids| ids.binary_search(&id).is_ok())
        };
        if let Some(rest) = &mut self.rest {
            let reach = &order.ids()[walk.left.clone()];
            let values = self.v.1.as_ref().map_or(order.ids().len(), |c| c.len());
            rest.least = (values as u64).saturating_mul(VISIT).min(rest.scan);
            let best = match self.seek.descending {
                true => reach.len().saturating_sub(1),
                false => 0,
            };
            let others = spread(reach.len()).filter(move |&i| i != best);
            let first = (!reach.is_empty()).then_some(best).into_iter();
            rest.uncounted = Box::new(first.chain(others).map(|i| reach[i]));
            // (What it took to come here is little in any case.)
            let counts = FIRST_COUNTS * (cost + 2 * self.lookup);
            self.allowed = (rest.least / SHARE).max(self.spent + counts);
        }
        let end = self.batches(plan, &mut walk, &mut |id| (cost, passes(id)), sink);
        self.known = known;
        end
    }

    /// [`run`](Self::run) with the `walk` through the order and the test of a
    /// value, which says what it cost.
    fn batches(
        &mut self,
        plan: &mut BgpPlan,
        walk: &mut Walk<'_>,
        passes: &mut Passes<'_>,
        sink: &mut Sink<'_>,
    ) -> Tried<()> {
        // At least so many subjects are taken at a time; those taken so far.
        let mut target = self.seek.k.clamp(1, FIRST_BATCH);
        let mut taken = 0;
        self.allow(self.need.saturating_mul(2), passes)?;
        if self.left() < self.need && !walk.left.is_empty() {
            return Err(Failed::TooDear);
        }
        self.before = self.spent;
        let mut waiting: Option<Tie> = None;
        // (What it takes at least, for a batch; it often takes more.)
        let each = self.need.div_ceil(self.seek.k.max(1) as u64);
        loop {
            let value = self.triples.saturating_mul(self.per_subject());
            let batch = each.saturating_mul(2 * target as u64);
            self.allow(batch.saturating_add(value), passes)?;
            let (mut values, mut subjects) = (Vec::new(), Vec::new());
            let (mut ties, mut dear) = (0, false);
            while subjects.len() < target {
                let next = match waiting.take() {
                    Some(tie) => Ok(Some(tie)),
                    None => self.next_tie(walk, passes),
                };
                let tie = match next {
                    Ok(Some(tie)) => tie,
                    Ok(None) => break,
                    Err(Failed::Stopped) => return Err(Failed::Stopped),
                    // What was found before may be enough.
                    Err(Failed::TooDear) => {
                        dear = true;
                        break;
                    }
                };
                // Where the first solutions of a tie are the best ones, a tie of
                // many is a batch of its own.
                if self.seek.one_key && ties > 0 && tie.triples > target as u64 {
                    waiting = Some(tie);
                    break;
                }
                // Without candidates, and unless the first solutions will do, the
                // plan looks up every subject of the batch.
                let to_come = if self.x.1.is_some() || (self.seek.one_key && ties == 0) {
                    0
                } else {
                    let all = tie.triples.saturating_add(subjects.len() as u64);
                    all.saturating_mul(self.lookup)
                };
                let units = tie.triples.saturating_mul(self.per_subject());
                if units.saturating_add(to_come) > self.left() {
                    dear = true;
                    break;
                }
                self.spend(units)?;
                let before = subjects.len();
                self.read_subjects(&tie, &mut subjects)?;
                if subjects.len() > before {
                    values.extend(tie.values);
                    ties += 1;
                }
            }
            if subjects.is_empty() {
                return if dear { Err(Failed::TooDear) } else { Ok(()) };
            }
            values.sort_unstable();
            subjects.sort_unstable();
            subjects.dedup();
            plan.cands.insert(self.v.0, Arc::new(values));
            taken += subjects.len();
            let first = (ties == 1 && self.seek.one_key).then_some(target);
            // (Where no value is left, the solutions are few, but all there are.)
            let last = waiting.is_none() && walk.left.is_empty();
            let before = self.found;
            self.run_batch(plan, &subjects, first, last, passes, sink)?;
            if self.bound.key().is_full() {
                return Ok(());
            }
            if dear {
                return Err(Failed::TooDear);
            }
            if last {
                return Ok(());
            }
            if self.is_hopeless(passes)? {
                return Err(Failed::TooDear);
            }
            // What the solutions still missing take, going by those there are, and
            // some more if not every subject had one; twice as many as before where
            // there are none (or enough, but not all of them came to the heap).
            let twice = target.saturating_mul(2);
            target = match self.seek.k.checked_sub(self.found) {
                Some(missing @ 1..) if self.found > before => {
                    let more = missing.saturating_mul(taken).div_ceil(self.found);
                    let spare = if self.found < taken { more / 4 + 4 } else { 0 };
                    more.saturating_add(spare).min(twice)
                }
                _ => twice,
            };
        }
    }

    /// The cost of a subject of a value.
    fn per_subject(&self) -> u64 {
        SUBJECT + self.x.1.as_ref().map_or(0, |_| CANDIDATE)
    }

    /// The next values that tie, of which one passes, and have no more triples
    /// than can be paid for; `None` when no value is left.
    fn next_tie(&mut self, walk: &mut Walk<'_>, passes: &mut Passes<'_>) -> Tried<Option<Tie>> {
        while let Some(places) = walk.next_tie() {
            let (mut values, mut triples) = (Vec::new(), 0u64);
            for &id in &walk.order.ids()[places] {
                self.poll()?;
                let (cost, passes) = passes(id);
                self.spend(cost)?;
                if !passes {
                    continue;
                }
                self.spend(2 * self.lookup)?;
                let most = (self.left() / self.per_subject()).saturating_sub(triples);
                let n = self.ev.store.count_s_by_po_within(self.pred, id, most);
                triples += n.filter(|n| *n <= most).ok_or(Failed::TooDear)?;
                values.push(id);
            }
            if !values.is_empty() {
                return Ok(Some(Tie { values, triples }));
            }
        }
        Ok(None)
    }

    /// Append the subjects of `tie` that are candidates.
    fn read_subjects(&mut self, tie: &Tie, subjects: &mut Vec<u32>) -> Tried<()> {
        let (ev, pred) = (self.ev, self.pred);
        let candidates = self.x.1.clone();
        let candidates = candidates.as_deref().map(Vec::as_slice);
        for &value in &tie.values {
            let mut read = Ok(());
            let _ = ev.store.for_each_s_by_po(pred, value, &mut |s| {
                read = self.poll();
                if read.is_err() {
                    return STOP;
                }
                if in_candidates(candidates, s) {
                    subjects.push(s);
                }
                GO
            });
            read?;
        }
        ev.bump(|s| s.best_first_subjects += tie.triples);
        Ok(())
    }

    /// Run `plan` for the candidates `subjects` of `?x`, ascending. With
    /// `first` the solutions all tie: once the heap is full it takes no more of
    /// them, so they are evaluated a piece at a time, at first for that many
    /// subjects. (The plan starts with `?x`: the pieces give their solutions one
    /// after the other in the order of the whole.) `last`: no batch follows.
    fn run_batch(
        &mut self,
        plan: &mut BgpPlan,
        subjects: &[u32],
        first: Option<usize>,
        last: bool,
        passes: &mut Passes<'_>,
        sink: &mut Sink<'_>,
    ) -> Tried<()> {
        let (ev, key) = (self.ev, self.bound.key());
        let mut rest = subjects;
        let mut size = first.unwrap_or(rest.len());
        while !rest.is_empty() {
            let (piece, others) = rest.split_at(size.min(rest.len()));
            rest = others;
            size = size.saturating_mul(2);
            self.spend((piece.len() as u64).saturating_mul(self.lookup))?;
            plan.cands.insert(self.x.0, Arc::new(piece.to_vec()));
            // (They belong to the sets.)
            plan.members = Default::default();
            ev.meter.left.set(self.left());
            ev.meter.lookup.set(self.lookup);
            let start = Binding::unbound(self.layout.len());
            let step = Some(self.step);
            let found = &mut self.found;
            let flow = ev.stream_left_deep(plan, self.sched, step, 0, start, &mut |b| {
                // (The heap reads its keys.)
                if ev.overspent(DECODE) {
                    return STOP;
                }
                *found += 1;
                sink(b)?;
                if first.is_some() && key.is_full() {
                    return STOP;
                }
                GO
            });
            self.spent = self.allowed - ev.meter.left.replace(u64::MAX);
            if ev.cancelled() {
                return Err(Failed::Stopped);
            }
            if first.is_some() && key.is_full() {
                return Ok(());
            }
            if flow.is_break() {
                return Err(Failed::TooDear);
            }
            if !last && !rest.is_empty() && self.is_hopeless(passes)? {
                return Err(Failed::TooDear);
            }
        }
        Ok(())
    }

    /// The places of `order` that the conjuncts on `?v` leave which compare it
    /// with a constant: no value outside of them passes.
    fn in_reach(&mut self, order: &ValueOrder) -> Tried<Range<usize>> {
        let ev = self.ev;
        let ids = order.ids();
        let mut left = 0..ids.len();
        for i in 0..self.tests.len() {
            let Expr::Compare(op, a, b) = self.tests[i] else {
                continue;
            };
            // (`10 < ?v + 3` compares another value than `?v`.)
            let is_key = |e| term_test::term_slot(e, self.layout) == Some(self.v.0);
            let (op, value) = match (is_key(a), is_key(b)) {
                (true, _) => (*op, b),
                (_, true) => (flipped(*op), a),
                _ => continue,
            };
            let value = ev.constant(value, self.layout);
            let Some(reach) = value.and_then(|value| Reach::of(op, &value)) else {
                continue;
            };
            self.spend(probes(left.len()).saturating_mul(DECODE))?;
            let place = |id: u32| reach.place(&order_key_tuple(&ev.id_to_value(id, false)));
            let within = &ids[left.clone()];
            let start = within.partition_point(|&id| place(id) == Ordering::Less);
            let len = within[start..].partition_point(|&id| place(id) == Ordering::Equal);
            left = left.start + start..left.start + start + len;
        }
        Ok(left)
    }
}

/// The variable `?x` of a pattern `?x <p> ?v` of `plan`, `v` being the slot of
/// `?v`, and `<p>` — when the plan is left-deep and starts with a pattern of
/// the subject `?x` and one predicate. (`?x ?q <C>` and `?x ?q ?o` come in the
/// order of `?q`: the solutions of the first subjects are not the first ones.)
fn start_of(plan: &BgpPlan, v: usize, layout: &VarLayout) -> Option<(usize, PredId)> {
    if plan.exec.tree.is_some() || !mixed_slots(&plan.plans, layout).is_empty() {
        return None;
    }
    let first = &plan.plans[*plan.exec.order.first()?];
    let (Slot::Var(x), Slot::Const(_)) = (first.s, first.p) else {
        return None;
    };
    let binds = |p: &PatPlan| match (p.s, p.p, p.o) {
        (Slot::Var(s), Slot::Const(pred), Slot::Var(o)) => (s == x && o == v).then_some(pred),
        _ => None,
    };
    let pred = plan.plans.iter().find_map(binds)?;
    (x != v).then_some((x, pred))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::value_order::ValueOrders;

    /// A read that fails while the values are listed makes no order, neither
    /// for this query nor for the next ones; and the statement learns of it.
    #[test]
    fn an_order_of_values_that_were_not_all_read_is_not_kept() {
        let mut dict = Dictionary::new();
        let mut ids: Vec<u32> = ["b", "c", "a"]
            .iter()
            .map(|v| dict.intern_term(&Term::plain_literal(*v)))
            .collect();
        ids.sort_unstable();
        let (store, orders) = (TripleStore::new(), ValueOrders::default());
        let ev = Evaluator::new(&dict, &store);
        let fails = Cell::new(true);
        let kept = || {
            KeptOrder::new(&orders, 0, 1, 1, || {
                if fails.get() {
                    note_read_error("no page 7");
                    return ids[..2].to_vec();
                }
                ids.clone()
            })
        };
        let scope = ReadScope::enter();
        assert!(ev.order_for(&kept(), 3, 1000, 0, true).is_none());
        assert_eq!(scope.take_error().as_deref(), Some("no page 7"));
        assert!(kept().get().is_none());
        fails.set(false);
        let made = ev.order_for(&kept(), 3, 1000, 0, true).unwrap();
        assert_eq!(made.ids().len(), 3);
        assert!(kept().get().is_some() && !scope.has_error());
        assert_eq!(ev.stats().value_orders_made, 1);
    }

    #[test]
    fn places_are_spread_and_each_is_there_once() {
        for n in 0..70 {
            let places: Vec<usize> = spread(n).collect();
            let mut each = places.clone();
            each.sort_unstable();
            assert_eq!(each, (0..n).collect::<Vec<_>>());
        }
        assert_eq!(spread(100).take(3).collect::<Vec<_>>(), [64, 32, 96]);
    }
}
