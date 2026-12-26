//! The bound a full top-k heap puts on the evaluation of its own pattern.
//!
//! `ORDER BY … LIMIT` streams every solution of the WHERE clause through a
//! heap of the `k = OFFSET + LIMIT` best ones ([`topk`](super::topk)). Once
//! the heap is full, almost every solution of a large pattern is refused on
//! its first key — after all the pattern's joins were paid for. The first
//! key of the worst row kept is a bound: a partial solution that already
//! binds the variable the first key depends on, and whose key is *strictly*
//! worse, cannot reach the result, whatever the rest of the pattern binds.
//! So it is dropped at the step that binds the variable, as if the query had
//! a FILTER `?v >= (the k-th best value so far)`.
//!
//! # Why no row, no order and no tie changes
//!
//! * The variable's value, once bound by a BGP step or a row of a group's
//!   first operand, is final: joins and OPTIONAL extend a row, FILTER and
//!   MINUS drop it, BIND binds another variable. So every solution that
//!   descends from the dropped row has its first key.
//! * The heap's worst row only gets better, so each of those solutions would
//!   have been refused on its first key when it arrived. Leaving it out
//!   leaves the heap as it is.
//! * Ties are decided by the arrival number, which is only compared; the
//!   order of the arrivals that remain is the same. An *equal* first key is
//!   never dropped: the later keys decide there.
//! * With `DISTINCT` a solution whose first key is worse than that of the
//!   worst row kept neither enters nor improves a kept row's rank.
//!
//! No statistic and no order contract of the store is used, so this holds on
//! every [`TripleSource`].
//!
//! # When there is a bound
//!
//! The first key must depend on one variable of the WHERE clause
//! ([`Evaluator::heap_bound_root`]): it is the variable, or an expression
//! mentioning no other one, or it reaches it through SELECT aliases and
//! BINDs that each do. The variable must not hold predicate ids. Every key
//! must be free of effects besides its value
//! ([`expr_is_skippable`](Evaluator::expr_is_skippable)) — else each has to
//! run for every solution — and so must the expressions of the SELECT clause
//! that run for every solution.
//!
//! # Where it goes
//!
//! Down the pattern ([`Evaluator::stream_pattern`]) through the operators
//! that hand their operand's rows on: BGP, FILTER (none of whose conjuncts
//! gives a solution a value of its own, as `RAND()` or a user function
//! may), BIND of an effect-free expression, both branches of UNION, `GRAPH`,
//! the *left* side of OPTIONAL and MINUS, and the rows of the operand a
//! group of conjuncts starts with. Never into a right side, where a missing
//! row could turn a match into a non-match, nor into EXISTS, a sub-SELECT or
//! a property path. In a BGP it is checked at the step (bushy plan: the node
//! of the streamed path) that binds the variable, after the FILTER conjuncts
//! pushed there, so that a row they drop needs no key — unless that is the
//! last step of several and nothing above the BGP is left to do: the heap
//! refuses the row as cheaply.
//!
//! # What a dropped row no longer does
//!
//! Nothing above the check runs for it. The expressions are free of effects,
//! but work above the check can fail the whole query: the copies of a
//! property path walked from each left solution of an OPTIONAL are charged
//! to the path budget, and an `EXISTS` in a FILTER may contain a failing
//! `SERVICE`. Like a `LIMIT` that stops early, the bound can so let a query
//! succeed that would have failed on a row that cannot be in its answer.
//!
//! # Cost
//!
//! The verdict is remembered per value for the first [`SEEN_MAX`] values:
//! dropped ones as an id set (the bound never loosens, so a dropped value
//! stays dropped), admitted ones with their key, as long as the texts of
//! these keys take no more than [`SEEN_MAX_TEXT`] bytes. Further values are
//! decoded at each check, without being cached; over an out-of-core
//! dictionary, more of the dropped ones are remembered ([`GONE_MAX_DISK`]).
//!
//! An admitted row's key is computed twice, here and in the heap, so checks
//! that drop little — rows arriving in improving order, or a heap that keeps
//! a large share — do not pay: after each [`WINDOW`] checks of which fewer
//! than a quarter dropped they stop for a while, twice as long each time.
//! Leaving a check out only costs work.
//!
//! Without the bound, a key is computed for the rows that reach the heap
//! only. When the steps after the check lose most of the rows, the check
//! computes it for many more. For a variable's value that is one look into
//! the dictionary per row, about what the next step's look-up costs, which a
//! dropped row saves: less work or a little more. An expression (a `REPLACE`,
//! say) can cost any multiple of that. So a key that is one is not checked
//! when, by the time the heap was full, more than [`PASSED_PER_ARRIVAL`]
//! rows had passed the check's place for each that reached the heap.
//!
//! The bound follows the heap only when a check has read it since
//! ([`HeapBound::follow`]), so while they stop it costs nothing either.
//! [`EvalStats::bound_checked`] and [`EvalStats::bound_dropped`] count.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;

use super::best_first::Seek;
use super::topk::BgpPlan;
use super::*;
use crate::query::value::{order_key_text, order_key_tuple, OrdF64, OrderKey};

/// How many values a [`KeyBound`] remembers its verdict for.
const SEEN_MAX: usize = 1 << 16;

/// How many dropped values it remembers over an out-of-core dictionary, where
/// reading a value again costs many times a look into the set (which has at
/// most 2²⁰ places of 5 bytes then).
const GONE_MAX_DISK: usize = 7 << 17;

/// The most bytes of text the keys a [`KeyBound`] remembers may hold: long
/// literals must not make it larger than the heap it belongs to.
const SEEN_MAX_TEXT: usize = 8 << 20;

/// After how many checks a [`KeyBound`] looks at what they dropped.
const WINDOW: u32 = 1024;

/// The least share of a window's checks that must drop: one in this many.
const WINDOW_SHARE: u32 = 4;

/// How many rows may pass the place of a check for each that reaches the
/// heap, for the check to compute an expression.
const PASSED_PER_ARRIVAL: u64 = 4;

/// How many rows are admitted unchecked after the first window that drops
/// too little.
const FIRST_PAUSE: u32 = 8 * WINDOW;

/// The first `ORDER BY` key of the worst row a full heap keeps; none while
/// the heap has room.
pub(super) struct HeapBound<'q> {
    /// The first `ORDER BY` key, over solutions of `layout`.
    key: &'q OrderCondition,
    layout: &'q VarLayout,
    worst: RefCell<Option<OrderKey>>,
    /// Whether the heap's worst row has changed since `worst` was taken, and
    /// whether `worst` has been read since.
    changed: Cell<bool>,
    read: Cell<bool>,
    /// The solutions that had gone to the heap when it was first full.
    arrived: Cell<u64>,
    checked: Cell<u64>,
    dropped: Cell<u64>,
    /// How often the heap has to be emptied and filled anew.
    restarts: Cell<u32>,
}

impl<'q> HeapBound<'q> {
    /// The bound of a heap ordered by `key` first, whose rows have the
    /// columns of `layout`.
    pub(super) fn new(key: &'q OrderCondition, layout: &'q VarLayout) -> HeapBound<'q> {
        HeapBound {
            key,
            layout,
            worst: RefCell::new(None),
            changed: Cell::new(false),
            read: Cell::new(true),
            arrived: Cell::new(0),
            checked: Cell::new(0),
            dropped: Cell::new(0),
            restarts: Cell::new(0),
        }
    }

    /// Whether the solutions the heap has taken are void: `seen` is how often
    /// that was so when its reader last asked.
    pub(super) fn starts_over(&self, seen: &mut u32) -> bool {
        let restarts = self.restarts.get();
        std::mem::replace(seen, restarts) != restarts
    }

    /// A solution went to the heap, which `kept` it or not; `worst` gives the
    /// first key of the heap's worst row, once it is full. The key is only
    /// taken when a check has read the last one: an older bound admits more,
    /// never less.
    pub(super) fn follow<'k>(&self, kept: bool, worst: impl FnOnce() -> Option<&'k OrderKey>) {
        if kept {
            self.changed.set(true);
        }
        if !self.changed.get() || !self.read.get() {
            return;
        }
        if self.worst.borrow().is_none() {
            self.arrived.set(self.arrived.get() + 1);
        }
        if let Some(key) = worst() {
            *self.worst.borrow_mut() = Some(key.clone());
            self.changed.set(false);
            self.read.set(false);
        }
    }

    /// Whether a first key `key` ([`OrderKey`], or the parts of one that
    /// decide) is strictly worse than `worst`. (`Ord`, not `==`: a NaN key
    /// equals itself only there.)
    fn excludes<K: Ord>(&self, key: &K, worst: &K) -> bool {
        let beyond = if self.key.descending {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        key.cmp(worst) == beyond
    }

    /// Checks made and rows dropped so far.
    pub(super) fn counts(&self) -> (u64, u64) {
        (self.checked.get(), self.dropped.get())
    }
}

/// `expr` evaluated into column `col` — a BIND, or a SELECT expression under
/// its alias.
#[derive(Clone, Copy)]
pub(super) struct Derived<'b> {
    pub(super) col: usize,
    pub(super) expr: &'b Expr,
    pub(super) layout: &'b VarLayout,
}

/// The verdicts of a [`KeyBound`] by value.
#[derive(Default)]
struct Seen {
    /// Admitted when last asked, with their keys.
    keys: HashMap<u32, OrderKey, FxBuildHasher>,
    /// Dropped: for good, as the bound never loosens.
    gone: HashSet<u32, FxBuildHasher>,
    /// The bytes of text in `keys`.
    text: usize,
}

/// A [`HeapBound`] checked on the values of one variable (see the
/// [module docs](self)).
pub(super) struct KeyBound<'b> {
    heap: &'b HeapBound<'b>,
    var: usize,
    /// How the columns the key reads follow from `var`, in evaluation order;
    /// empty when the key reads `var` itself.
    derived: Vec<Derived<'b>>,
    seen: RefCell<Seen>,
    /// The rows admitted before the heap was full, until the first check.
    passed: Cell<u64>,
    /// Checks and drops of the current window.
    window: Cell<(u32, u32)>,
    /// How many of the next rows are admitted unchecked, and how many after
    /// the next window that drops too little.
    pause: Cell<u32>,
    next_pause: Cell<u32>,
}

impl<'b> KeyBound<'b> {
    /// `heap`'s bound checked on `var`, from which `derived` leads to the
    /// first key ([`Evaluator::heap_bound_root`]).
    pub(super) fn new(
        heap: &'b HeapBound<'b>,
        var: usize,
        derived: Vec<Derived<'b>>,
    ) -> KeyBound<'b> {
        KeyBound {
            heap,
            var,
            derived,
            seen: RefCell::default(),
            passed: Cell::new(0),
            window: Cell::new((0, 0)),
            pause: Cell::new(0),
            next_pause: Cell::new(FIRST_PAUSE),
        }
    }

    /// Whether the heap is full.
    pub(super) fn is_full(&self) -> bool {
        self.heap.worst.borrow().is_some()
    }

    /// The solutions that went to the heap are void: it starts over, and so
    /// does the bound.
    pub(super) fn start_over(&self) {
        let heap = self.heap;
        *heap.worst.borrow_mut() = None;
        heap.changed.set(false);
        heap.read.set(true);
        heap.arrived.set(0);
        heap.checked.set(0);
        heap.dropped.set(0);
        heap.restarts.set(heap.restarts.get() + 1);
        *self.seen.borrow_mut() = Seen::default();
        self.passed.set(0);
        self.window.set((0, 0));
        self.pause.set(0);
        self.next_pause.set(FIRST_PAUSE);
    }

    /// Whether the key is the value of `var` itself, not an expression.
    fn is_value(&self) -> bool {
        self.derived.is_empty() && matches!(self.heap.key.expr, Expr::Var(_))
    }

    /// Whether the checks would compute an expression for many rows that do
    /// not reach the heap (see the module docs, "Cost"): decided at the first
    /// check, and then there are none.
    fn is_dear(&self) -> bool {
        let passed = self.passed.take();
        let dear = passed > PASSED_PER_ARRIVAL * self.heap.arrived.get() && !self.is_value();
        if dear {
            self.pause.set(u32::MAX);
        }
        dear
    }

    /// Whether the next row is admitted without a check.
    #[inline]
    fn paused(&self) -> bool {
        let left = self.pause.get();
        if left == 0 {
            return false;
        }
        self.pause.set(left - 1);
        true
    }

    /// Count one check (see the module docs, "Cost").
    fn note(&self, admitted: bool) {
        let (checked, dropped) = self.window.get();
        let (checked, dropped) = (checked + 1, dropped + u32::from(!admitted));
        self.heap.checked.set(self.heap.checked.get() + 1);
        self.heap
            .dropped
            .set(self.heap.dropped.get() + u64::from(!admitted));
        if checked < WINDOW {
            self.window.set((checked, dropped));
            return;
        }
        self.window.set((0, 0));
        if dropped < WINDOW / WINDOW_SHARE {
            let pause = self.next_pause.get();
            self.pause.set(pause);
            self.next_pause.set(pause.saturating_mul(2));
        }
    }
}

/// A [`KeyBound`] as an operator passes it to its operand.
#[derive(Clone, Copy)]
pub(super) struct Bound<'b> {
    key: &'b KeyBound<'b>,
    /// Whether an operator above has work to do for each row, besides
    /// handing it on.
    work_above: bool,
    /// Set while every solution of the pattern goes to the heap or is dropped,
    /// at a small cost: the pattern may leave out what `best_first` finds that
    /// the heap does not need.
    seek: Option<&'b Seek>,
}

/// The step of a left-deep plan that checks a bound ([`Bound::in_steps`]).
#[derive(Clone, Copy)]
pub(super) struct StepBound<'b> {
    pub(super) key: &'b KeyBound<'b>,
    pub(super) depth: usize,
    /// Whether the variable is the pattern's object (else its subject).
    object: bool,
}

impl StepBound<'_> {
    /// The variable's value in a triple with this subject and object.
    pub(super) fn value(&self, s: u32, o: u32) -> u32 {
        if self.object {
            o
        } else {
            s
        }
    }
}

/// The end of `plan` that is `var`: `Some(true)` for the object, `Some(false)`
/// for the subject.
fn end_of(plan: &PatPlan, var: usize) -> Option<bool> {
    if plan.o.var() == Some(var) {
        Some(true)
    } else {
        (plan.s.var() == Some(var)).then_some(false)
    }
}

impl<'b> Bound<'b> {
    /// The bound `key` for a pattern whose rows go to the heap.
    pub(super) fn new(key: &'b KeyBound<'b>) -> Bound<'b> {
        Bound {
            key,
            work_above: false,
            seek: None,
        }
    }

    /// The same bound for the rows of a heap that is `seek`, if its first key
    /// is the variable itself.
    pub(super) fn seeking(self, seek: &'b Seek) -> Bound<'b> {
        Bound {
            seek: self.key.is_value().then_some(seek),
            ..self
        }
    }

    /// See [`Bound::seeking`]; none below an operator that may do more than to
    /// hand on or drop each row.
    pub(super) fn seek(&self) -> Option<&'b Seek> {
        self.seek
    }

    /// The same bound for a pattern that is evaluated in full.
    pub(super) fn in_full(self) -> Bound<'b> {
        Bound { seek: None, ..self }
    }

    /// The same bound below an operator that does work for each row.
    pub(super) fn below_work(self) -> Bound<'b> {
        Bound {
            work_above: true,
            seek: None,
            ..self
        }
    }

    /// The bound itself, to check a value.
    pub(super) fn key(&self) -> &'b KeyBound<'b> {
        self.key
    }

    /// The bound's variable.
    pub(super) fn var(&self) -> usize {
        self.key.var
    }

    /// The step of the left-deep plan `p` that binds the variable, if a check
    /// there saves work (see the module docs).
    pub(super) fn in_steps(self, p: &BgpPlan) -> Option<StepBound<'b>> {
        let steps = &p.exec.order;
        let (depth, object) = steps
            .iter()
            .enumerate()
            .find_map(|(depth, &i)| Some((depth, end_of(&p.plans[i], self.var())?)))?;
        let last = depth > 0 && depth + 1 == steps.len();
        (self.work_above || !last).then_some(StepBound {
            key: self.key,
            depth,
            object,
        })
    }

    /// [`in_steps`](Self::in_steps); where no step checks the bound, one that
    /// is no step of the plan's.
    pub(super) fn in_every_step(self, p: &BgpPlan) -> StepBound<'b> {
        self.in_steps(p).unwrap_or(StepBound {
            key: self.key,
            depth: usize::MAX,
            object: false,
        })
    }

    /// The check on the triples of `plan`, a leaf of a bushy plan, if it binds
    /// the variable.
    pub(super) fn at_leaf(self, plan: &PatPlan) -> Option<StepBound<'b>> {
        end_of(plan, self.var()).map(|object| StepBound {
            key: self.key,
            depth: 0,
            object,
        })
    }

    /// The check on the rows of the root join of a bushy plan (or of a join
    /// below it), when its right side brings the variable; saves nothing
    /// where the rows go to the heap directly.
    pub(super) fn at_join(self) -> Option<&'b KeyBound<'b>> {
        self.work_above.then_some(self.key)
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Whether evaluating `e` has no effect besides its value, and its value
    /// depends on the variables it mentions only (within one query): so it
    /// need not run for a solution whose value nobody asks for.
    pub(super) fn expr_is_skippable(&self, e: &Expr) -> bool {
        self.expr_pushable(e) || self.order_key_is_pure(e)
    }

    /// Whether the FILTER expressions `filters` may run on fewer solutions: no
    /// conjunct gives a solution a value of its own (as the pushdown of
    /// `filter_push` asks of the conjuncts it leaves behind).
    pub(super) fn filters_are_skippable(&self, filters: &[Expr]) -> bool {
        fn holds(e: &Expr, conjunct: &dyn Fn(&Expr) -> bool) -> bool {
            match e {
                Expr::And(a, b) => holds(a, conjunct) && holds(b, conjunct),
                _ => conjunct(e),
            }
        }
        filters
            .iter()
            .all(|f| holds(f, &|e| self.expr_pushable(e) || !self.expr_is_volatile(e)))
    }

    /// The variable of the WHERE clause (its columns are those before
    /// `where_len`) that alone decides the first of the keys `order_by`, and
    /// how the key follows from it: through the SELECT expressions `aliases`,
    /// which fill the columns from `where_len` on. `None` when there is no
    /// such variable, or a key or a SELECT expression has effects (see the
    /// [module docs](self)).
    pub(super) fn heap_bound_root<'q>(
        &self,
        order_by: &'q [OrderCondition],
        aliases: &'q [(&'q Expr, VarLayout)],
        full: &'q VarLayout,
        where_len: usize,
    ) -> Option<(usize, Vec<Derived<'q>>)> {
        if !order_by.iter().all(|o| self.expr_is_skippable(&o.expr))
            || !aliases.iter().all(|(e, _)| self.expr_is_skippable(e))
        {
            return None;
        }
        let mut var = only_variable(&order_by.first()?.expr, full)?;
        let mut derived = Vec::new();
        while let Some(i) = var.checked_sub(where_len) {
            let (expr, layout) = aliases.get(i)?;
            derived.push(Derived {
                col: var,
                expr,
                layout,
            });
            // An alias sees the columns before its own.
            var = only_variable(expr, layout).filter(|&from| from < var)?;
        }
        derived.reverse();
        (!full.is_pred[var]).then_some((var, derived))
    }

    /// The bound `bound` below `BIND(expr AS …)` into column `col` over
    /// `inner`: on the variable `expr` depends on when `col` is the bound's
    /// variable — then in `derived`, which the caller keeps — else unchanged.
    /// `None` when `expr` has effects, or decides the key from several
    /// variables, a predicate variable or a constant.
    pub(super) fn bound_below_bind<'b>(
        &self,
        bound: Option<Bound<'b>>,
        bind: Derived<'b>,
        inner: &GraphPattern,
        derived: &'b mut Option<KeyBound<'b>>,
    ) -> Option<Bound<'b>> {
        let above = bound.filter(|_| self.expr_is_skippable(bind.expr))?;
        let bound = above.below_work();
        if bind.col != bound.var() {
            // (An expression that is pushed into a BGP costs little.)
            let seek = above.seek.filter(|_| self.expr_pushable(bind.expr));
            return Some(Bound { seek, ..bound });
        }
        let vars = pattern_vars(inner, bind.layout);
        // The operand binds the variable already (no query says so): the
        // BIND would overwrite some of its values.
        if vars.contains(&bind.col) {
            return None;
        }
        let var = only_variable(bind.expr, bind.layout)
            .filter(|&v| vars.contains(&v) && !bind.layout.is_pred[v])?;
        let mut steps = vec![bind];
        steps.extend_from_slice(&bound.key.derived);
        *derived = Some(KeyBound::new(bound.key.heap, var, steps));
        derived.as_ref().map(|key| Bound { key, ..bound })
    }

    /// Whether a row that binds the bound's variable to `id` may still reach
    /// the heap.
    #[inline]
    pub(super) fn bound_admits(&self, bound: &KeyBound<'_>, id: u32) -> bool {
        bound.paused() || self.check_bound(bound, id)
    }

    /// [`bound_admits`](Self::bound_admits) outside a pause.
    fn check_bound(&self, bound: &KeyBound<'_>, id: u32) -> bool {
        let worst = bound.heap.worst.borrow();
        let Some(worst) = worst.as_ref() else {
            bound.passed.set(bound.passed.get() + 1);
            return true;
        };
        if bound.is_dear() {
            return true;
        }
        bound.heap.read.set(true);
        let admitted = self.key_is_within(bound, id, worst);
        bound.note(admitted);
        admitted
    }

    /// Whether the first key of a row with value `id` is not strictly worse
    /// than `worst`, from the remembered verdict or key when there is one.
    fn key_is_within(&self, bound: &KeyBound<'_>, id: u32, worst: &OrderKey) -> bool {
        let mut seen = bound.seen.borrow_mut();
        let Seen { keys, gone, text } = &mut *seen;
        if gone.contains(&id) {
            return false;
        }
        if let Some(key) = keys.get(&id) {
            if !bound.heap.excludes(key, worst) {
                return true;
            }
            *text -= key.3.len();
            keys.remove(&id);
            gone.insert(id);
            return false;
        }
        let remember = keys.len() + gone.len() < SEEN_MAX;
        let string = if !bound.is_value() || is_synth(id) {
            None
        } else if remember {
            self.lookup_key(id, false)
        } else {
            self.dict.term_uncached(id)
        };
        let (key, within) = match string.as_deref().map(|s| (s, order_key_text(s))) {
            // Most values are dropped, most often for their text: it is
            // compared where the dictionary has it. (The number and the
            // integer of such a key are 0, also in a worst key of its group.)
            Some((_, Some((group, text)))) => {
                let within = !bound
                    .heap
                    .excludes(&(group, text), &(worst.0, worst.3.as_str()));
                let key = (within && remember).then(|| (group, OrdF64(0.0), 0, text.to_owned()));
                (key, within)
            }
            other => {
                let key = match other {
                    Some((s, _)) => order_key_tuple(&Value::from_dict_key(s)),
                    None => self.first_key(bound, id),
                };
                let within = !bound.heap.excludes(&key, worst);
                (remember.then_some(key), within)
            }
        };
        if !within {
            if remember || (gone.len() < GONE_MAX_DISK && self.dict.is_disk_backed()) {
                gone.insert(id);
            }
        } else if let Some(key) = key.filter(|k| *text + k.3.len() <= SEEN_MAX_TEXT) {
            *text += key.3.len();
            keys.insert(id, key);
        }
        within
    }

    /// The first `ORDER BY` key of a row with value `id`, as the heap computes
    /// it.
    fn first_key(&self, bound: &KeyBound<'_>, id: u32) -> OrderKey {
        if bound.is_value() {
            return order_key_tuple(&self.id_to_value(id, false));
        }
        let (expr, layout) = (&bound.heap.key.expr, bound.heap.layout);
        let mut row = Binding::unbound(layout.len());
        row[bound.var] = Some(id);
        for d in &bound.derived {
            row[d.col] = self.eval_id(d.expr, &row, d.layout);
        }
        order_key_tuple(&self.eval_value(expr, &row, layout))
    }
}

/// The one variable `e` mentions; `None` when it mentions none, several, or
/// one `layout` does not have.
fn only_variable(e: &Expr, layout: &VarLayout) -> Option<usize> {
    let mut only = None;
    let mut one = true;
    each_expr_var(e, &mut |name| match (layout.index.get(name), only) {
        (Some(&v), None) => only = Some(v),
        (Some(&v), Some(seen)) if v == seen => {}
        _ => one = false,
    });
    only.filter(|_| one)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::sparql::parse;

    /// The keys remembered for admitted values hold a bounded amount of text,
    /// however long the literals are; the verdicts do not depend on it.
    #[test]
    fn remembered_keys_hold_a_bounded_amount_of_text() {
        let mut dict = Dictionary::new();
        let long = |c: char| Term::plain_literal(c.to_string().repeat(1 << 20));
        let ids: Vec<u32> = ('a'..='z').map(|c| dict.intern_term(&long(c))).collect();
        let store = TripleStore::new();
        let ev = Evaluator::new(&dict, &store);
        let Query::Select(q) = parse("SELECT * WHERE { ?s ?p ?v } ORDER BY ?v").unwrap() else {
            panic!("not a SELECT")
        };
        let layout = VarLayout::build(&q.pattern);
        let heap = HeapBound::new(&q.order_by[0], &layout);
        let key = KeyBound::new(&heap, layout.index["v"], Vec::new());
        let set_worst = |text: &str| {
            let key = order_key_tuple(&Some(Value::from_term(&Term::plain_literal(text))));
            heap.follow(true, || Some(&key));
        };
        let admitted = || ids.iter().filter(|&&id| ev.bound_admits(&key, id)).count();

        set_worst("zz");
        for _ in 0..2 {
            // All but the last ("zzz…"), of which 8 are remembered.
            assert_eq!(admitted(), 25);
            let seen = key.seen.borrow();
            assert_eq!((seen.keys.len(), seen.gone.len()), (8, 1));
            assert_eq!(seen.text, SEEN_MAX_TEXT);
        }
        // A dropped value's key gives its room back.
        set_worst("d");
        assert_eq!(admitted(), 3);
        let seen = key.seen.borrow();
        assert_eq!((seen.keys.len(), seen.gone.len()), (3, 23));
        assert_eq!(seen.text, 3 << 20);
    }
}
