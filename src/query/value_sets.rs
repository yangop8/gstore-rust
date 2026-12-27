//! Value sets: what a FILTER says about one variable of a BGP, known before
//! the BGP runs and handed to the plan as candidate sets.
//!
//! `?m :year ?y . ?m :title ?t FILTER(?y = 1975)` reads every `:year` to find
//! the few that pass, although the values that pass are known first: the ids
//! of the terms an equality admits, or those of the predicate's distinct
//! objects (a few hundred years) on which the FILTER holds. From there the
//! store's lists lead to the subjects that have such a value. Module
//! `filter_push` checks the conjuncts where their variables are bound; this
//! one cuts the *start* of the plan to the rows that can pass them.
//!
//! # Answers and order
//!
//! The plan is chosen before, without a look at the sets, and is not touched:
//! only candidate sets ([`cands`](super::topk::BgpPlan::cands)) are cut, as
//! `sip` cuts them. Each set put there holds every value its variable has in a
//! solution that passes the FILTER:
//!
//! * the ids of the terms an equality admits ([`Evaluator::equal_ids`]);
//! * the values that pass the variable's conjuncts out of a superset of its
//!   values: its candidate set, or the distinct objects of a predicate `q`
//!   it is an object of (`?s q ?v`; the store's list is complete);
//! * for the variable at the other end of a pattern, all neighbours of a set's
//!   members (`(w, q, v)` is stored in a solution, and `v` is in the set).
//!
//! The executors read each pattern's triples in one order and drop those
//! outside the sets, so a set that lacks only values of dropped solutions
//! gives the same solutions, with the same multiplicity, in the same order. A
//! set is used only when it is finished: a cancelled query leaves the ones it
//! was making.
//!
//! # The triples of a set
//!
//! A set of subjects is made of the triples that lead from the values that pass to
//! them. These are all triples of the pattern that a solution can have, so they
//! are kept for the plan ([`KnownPairs`]), up to [`MOST_KEPT`] of them: whichever
//! step runs the pattern finds them in memory, ascending by subject and object as
//! the store has them, and looks nothing up a second time. What the step leaves
//! out then are rows that a conjunct of the FILTER would drop.
//!
//! # What it may cost
//!
//! Costs are counted in entries of a posting list handed out (a store lookup
//! is [`LOOKUP_COST`] of them). What sets can save is the scans the plan
//! starts with ([`Starts::cost`]): their rows, and for a variable bound later
//! the lookups of those rows, too. Preparing the sets of either may cost half of
//! that, and one step of it a part of what is still to save then, less the share
//! of the rows that the step lets pass. A plan that starts with few rows is left
//! alone, and so are the values of variables bound later when a set of the scan's
//! own values is known to leave it few ([`StartScan::left`]). Before the
//! neighbours of a set are read they are counted with a limit
//! ([`TripleSource::count_s_by_po_within`]): a value most subjects have costs no
//! more than one few have. Stores over shards decline these counts, and list no
//! objects: there only an equality with one value is used, at the end of a
//! pattern the plan starts with.
//!
//! Where the index is out of core, the triples of a set can be worth more than the
//! set: a further conjunct may leave most of the subjects that others have left,
//! and yet spare a look-up for each of them, which takes as long as reading some
//! hundred neighbours. For a reader of all rows half of what these look-ups are
//! taken to cost may be spent on its set, too ([`Reduction::spared_by_pairs`]; not
//! over shards, which have no price for a list). The store is told of that as it
//! would have been of the look-ups ([`TripleSource::note_lookups`]): with the
//! predicate's pair list at hand there is no need of either.
//!
//! The subjects of many objects are read off the predicate's pair list where the
//! store has it at hand ([`TripleSource::with_pairs_at_hand`]), in one pass that
//! tests each pair's object, if that costs less than counting each object's
//! subjects and reading them. (Not where each test would be a search, as for
//! objects that are entities and literals: `members::are_quick`.) They come
//! ascending then. How many there are shows on the way: past half of the triples
//! the pass ends, and the set is not used. A store that keeps lists but has not
//! got this one is told what the look-ups cost ([`TripleSource::note_lookups`]);
//! once they have paid for the list, it is read for the pass.
//!
//! One set is made at any size. A text test (`CONTAINS`, `REGEX`, …) of a
//! whole predicate reads the string of every object, row by row in the order of
//! the subjects: out of core that is a page of the dictionary for nearly each
//! of them. Where the plan is about to test at least as many rows as a
//! predicate has objects, the objects are tested first, in the order the
//! dictionary holds their strings, and a row is then only looked up in the set
//! ([`Reduction::objects_passing`]). Objects of whose texts such a dictionary
//! remembers that they do not pass are left out at once
//! ([`Evaluator::not_spared`]). That replaces the tests of the rows, so it
//! is not counted against what the scans cost; but to list the objects a store
//! may have to read all triples of the predicate, which must cost no more than
//! the rows do. It is done last, when all other sets have cut the rows, for a
//! reader of all of them only, and not where another conjunct may drop rows as
//! early. A variable the plan binds after its first scan may see fewer rows
//! too: it must be bound by the next look-up, a sample of the objects must show
//! that most of them have a row there, and the reader must not be a top-k heap
//! that drops the scan's rows by their key once it is full.
//!
//! A bushy plan runs the right operand of a join only when the left one has a
//! solution, and is over when either has none. So left operands whose scans are
//! a small part of the plan ([`OPERANDS_PART`]) are asked for their first solution
//! before any set is made: without one the scans that the sets would have cut
//! are never run.
//!
//! A reader that may stop early (`LIMIT`, `ASK`, `EXISTS`) may need a few rows
//! of the start only: what sets cost for all such readers of a query together
//! is bounded ([`EARLY_WORK`], and a start row for every solution wanted), so
//! that an `EXISTS` asked for each solution cannot add up; and where a good
//! share of the values tested passes, the first rows will do, and the sets are
//! left there ([`EARLY_ROW`]). A FILTER whose sets did not help is not tried
//! again in the query. A top-k heap that may be filled from the best values
//! (`best_first`) needs few rows as well, but not the first ones: a set is made for
//! it only where it would pay without its triples being kept ([`Reader::seeks`]).

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use super::filter_push::{BgpFilter, Schedule};
use super::term_test::TermTests;
use super::topk::{BgpPlan, PreparedBgp, Sink};
use super::*;
use crate::kvstore::ivarray::SLOTS_PER_DIR;

/// Whether FILTERs are turned into value sets on this thread
/// ([`value_sets_on_this_thread`]). A test and benchmark hook, not an API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueSets {
    /// Never (the behaviour before).
    Off,
    /// Where they are cheap for what they can save (the default).
    Auto,
    /// Wherever a set can be made, at any cost.
    Always,
}

thread_local! {
    /// See [`value_sets_on_this_thread`].
    static MODE: Cell<ValueSets> = const { Cell::new(ValueSets::Auto) };
}

/// Set the [`ValueSets`] mode of this thread until the returned guard is
/// dropped (the previous mode is then restored). A test hook: the
/// differential tests compare the modes.
#[doc(hidden)]
pub fn value_sets_on_this_thread(mode: ValueSets) -> ValueSetsGuard {
    ValueSetsGuard {
        previous: MODE.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`ValueSets`] mode of this thread when dropped
/// ([`value_sets_on_this_thread`]). The guard is `!Send`: dropped on another
/// thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct ValueSetsGuard {
    previous: ValueSets,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ValueSetsGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = MODE.try_with(|m| m.set(previous));
    }
}

/// The [`ValueSets`] mode of this thread.
fn mode() -> ValueSets {
    MODE.try_with(Cell::get).unwrap_or(ValueSets::Auto)
}

/// The cost of a row of the plan's first scan: read, bound, checked.
pub(super) const ROW: u64 = 8;
/// What a row of the first scan costs that a set of a variable bound later
/// spares: it is looked up in the next pattern as well.
pub(super) const LATE_ROW: u64 = ROW + LOOKUP_COST;
/// A step for a variable bound later may cost a quarter of what looking up all
/// rows of the first scan costs ([`Reduction::step`]), but no more than looking
/// up those that are [left](StartScan::left): these count so many times.
const LEFT_COUNTS: f64 = 4.0;
/// The cost of one distinct value read from the dictionary and tested.
pub(super) const DECODE: u64 = 128;
/// The cost of comparing it with one of the members of a list that is not
/// compiled ([`compiles`]).
const COMPARED: u64 = 16;
/// The cost of using one member of a set: its neighbours counted, then read.
const MEMBER: u64 = 2 * LOOKUP_COST;
/// A plan whose first scans cost less is left alone.
pub(super) const LEAST_START: u64 = 1024 * ROW;
/// What preparing sets may cost for all the readers of a query together that
/// may stop early.
const EARLY_WORK: u64 = 65_536;
/// The cost of a row of the first scan for a reader that may stop early, with
/// the lookups of the other patterns; what sets save it is a part of the rows
/// that hold the solutions it wants.
const EARLY_ROW: u64 = 32;
/// The cost of one neighbour read into a set, where one list gives them all;
/// those of more are sorted ([`Reduction::per_neighbour`]).
const NEIGHBOUR: u64 = 3;
/// The cost of sorting a triple that is kept ([`candidates::sort_by_subject`]).
const SORTED: u64 = 2;
/// What a cost of [`NEIGHBOUR`] is in the unit of
/// [`TripleSource::pair_list_cost`], which stores out of core have.
const READ: u64 = 6;
/// How many times fewer subjects than an average value each of those that pass is
/// thought to have.
const UNEVEN: u64 = 4;
/// How many pairs of a list at hand are passed over at the cost of one entry.
pub(super) const PASSED: u64 = 2;
/// The most neighbours, or values, read for one set (64 MiB of ids).
const MOST_NEIGHBOURS: u64 = 1 << 24;
/// The most triples kept for the patterns of a plan ([`KnownPairs`]; 8 MiB).
const MOST_KEPT: usize = 1 << 20;
/// The cost of testing one of many values in the order of the dictionary.
pub(super) const VISIT: u64 = 16;
/// The most members of an `IN` list that is compiled before the values it is to
/// test are listed.
const SHORT_LIST: usize = 16;
/// How many objects are looked at to see whether the rows of the first scan
/// lead to most of them, and how many objects or subjects of each at most.
const REACH_SAMPLE: usize = 32;
const REACH_DEPTH: usize = 64;
/// How many ids a page of an out-of-core dictionary must give to be read for
/// them rather than each string from the cache.
const DENSE: usize = 4;
/// About how many strings that cache holds at least (64 MiB as a default).
const CACHED_STRINGS: usize = 1 << 18;
/// Left operands in a bushy plan are asked for their first solution as long as
/// their scans together cost at most one in so many of what all of the plan do:
/// one that has a solution is run twice, with the joins in it.
const OPERANDS_PART: u64 = 10;
/// "No limit" ([`ValueSets::Always`]), with room for sums.
const NO_LIMIT: u64 = u64::MAX / 16;
/// The most FILTERs remembered as not worth another try; past them nothing
/// new is tried.
const GIVEN_UP: usize = 1024;
/// The most members of a list that are part of the key such a FILTER is
/// remembered by ([`attempt`]).
const KEY_MEMBERS: usize = 8;

/// The ids of the values a variable can have in the solutions a FILTER keeps,
/// ascending, by the variable's slot: a solution with any other value fails
/// one of the variable's conjuncts, or a pattern.
pub(super) type KnownValues = Vec<(usize, Vec<u32>)>;

/// The triples that value sets were made of, by the number of their pattern in
/// the plan: all those that have one of the pattern's values that a FILTER keeps,
/// as pairs ascending by subject, then object. Whoever runs the pattern takes
/// them from here ([`EndSets::among`]). They are read once then, and of all
/// triples only those that pass; from an index out of core or remote that spares
/// a look-up for each row.
#[derive(Default)]
pub(super) struct KnownPairs(Vec<(usize, Vec<(u32, u32)>)>);

impl KnownPairs {
    /// The triples of pattern `at`, if they are known.
    #[inline]
    pub(super) fn of(&self, at: usize) -> Option<&[(u32, u32)]> {
        let known = self.0.iter().find(|(i, _)| *i == at);
        known.map(|(_, pairs)| pairs.as_slice())
    }

    /// For how many triples of pattern `at` there is room: none if they are
    /// known.
    fn room(&self, at: usize) -> usize {
        let kept: usize = self.0.iter().map(|(_, pairs)| pairs.len()).sum();
        match self.of(at) {
            Some(_) => 0,
            None => MOST_KEPT.saturating_sub(kept),
        }
    }
}

/// What value sets have cost a query, and where they did not help. Shared with
/// `GRAPH` sub-evaluators.
#[derive(Default)]
pub(super) struct ValueSetAccount {
    /// Units spent for readers that may stop early.
    early: Cell<u64>,
    /// The FILTERs over BGPs ([`attempt`]) whose sets cut nothing.
    given_up: RefCell<HashSet<u64, FxBuildHasher>>,
}

impl ValueSetAccount {
    /// A new query starts.
    pub(super) fn begin_execution(&self) {
        self.early.set(0);
        self.given_up.borrow_mut().clear();
    }

    /// What is left for a reader that wants `solutions` before it may stop.
    fn early_left(&self, solutions: usize) -> u64 {
        EARLY_WORK
            .saturating_add((solutions as u64).saturating_mul(ROW))
            .saturating_sub(self.early.get())
    }

    /// (The key `attempt` is made once there is one to compare it with.)
    fn gave_up(&self, attempt: impl Fn() -> u64) -> bool {
        let given_up = self.given_up.borrow();
        given_up.len() >= GIVEN_UP || (!given_up.is_empty() && given_up.contains(&attempt()))
    }
}

/// Who reads the solutions of the BGP whose candidate sets are cut
/// ([`Evaluator::cut_to_values`]). The default reads all of them.
#[derive(Clone, Copy, Default)]
pub(super) struct Reader {
    /// After how many solutions it may stop ([`Evaluator::wanting`]), if it may.
    pub(super) wanted: Option<usize>,
    /// The variable whose values its top-k heap bounds once that is full.
    pub(super) bound: Option<usize>,
    /// Whether that heap may get what it needs from the best values of the
    /// variable, for next to nothing ([`Evaluator::may_seek`]).
    pub(super) seeks: bool,
}

/// Why the making of value sets ended before its end.
enum Stop {
    /// A variable has no value left: the BGP has no solution the FILTER keeps.
    Empty,
    /// The query was cancelled.
    Cancelled,
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The prepared BGP with its candidate sets cut to the values that the
    /// conjuncts `bf` pushes admit (see the [module docs](self)); its plan is
    /// the same. `reader`: what is known of who reads the solutions.
    pub(super) fn cut_to_values(
        &self,
        prepared: PreparedBgp,
        bf: &BgpFilter<'_>,
        layout: &VarLayout,
        reader: Reader,
    ) -> PreparedBgp {
        let PreparedBgp::Plan(mut plan) = prepared else {
            return prepared;
        };
        let mode = mode();
        if mode == ValueSets::Off || plain_plans() {
            return PreparedBgp::Plan(plan);
        }
        let always = mode == ValueSets::Always;
        let most = match reader.wanted {
            Some(solutions) if !always => self.value_sets.early_left(solutions),
            _ => NO_LIMIT,
        };
        if most < MEMBER {
            return PreparedBgp::Plan(plan);
        }
        let tested = bf.tests_of_one_variable(layout);
        if tested.is_empty() {
            return PreparedBgp::Plan(plan);
        }
        let attempt = || attempt(&plan.plans, &tested, reader);
        if !always && self.value_sets.gave_up(attempt) {
            return PreparedBgp::Plan(plan);
        }
        // (The store is asked last, and only for the size of the start: an
        // `EXISTS` comes here for each solution, a `GRAPH ?g` for each graph,
        // and a store over shards asks all of them.)
        let starts = Starts::of(&plan.plans, &plan.exec, self.store);
        let cost = starts.cost(Of::Start, &plan.cands);
        if cost < LEAST_START && !always {
            return PreparedBgp::Plan(plan);
        }

        if let (Some(tree), false) = (&plan.exec.tree, always) {
            let sched = bf.schedule(&plan.plans, &plan.exec, &plan.known, layout);
            let mut left = cost / OPERANDS_PART;
            if self.has_empty_operand(tree, &plan, &starts, &mut left, &sched, layout) {
                return PreparedBgp::Empty;
            }
        }
        let whole = [Of::Start, Of::Later].map(|of| starts.cost(of, &plan.cands));
        let left_deep = plan.exec.tree.is_none();
        let mut r = Reduction {
            ev: self,
            layout,
            distance: starts.distances(&plan.plans, layout.len()),
            plans: &plan.plans,
            cands: &mut plan.cands,
            known: &mut plan.known,
            pairs: &mut plan.pairs,
            whole,
            most,
            spent: [0; 2],
            visited: 0,
            weighed: Vec::new(),
            starts,
            reader: Reader {
                wanted: reader.wanted.filter(|_| !always),
                ..reader
            },
            always,
            filter: bf,
            second: plan.exec.order.get(1).filter(|_| left_deep).copied(),
        };
        let stop = r.run(&tested).err();
        let (spent, cut) = (r.spent(), r.starts.cost(Of::Start, r.cands) < cost);
        let visited = r.visited;
        self.bump(|s| {
            let work = spent.saturating_add(visited.saturating_mul(VISIT));
            s.value_set_work = s.value_set_work.saturating_add(work);
            s.value_sets += u64::from(cut);
            s.values_visited = s.values_visited.saturating_add(visited);
        });
        if reader.wanted.is_some() {
            let early = &self.value_sets.early;
            early.set(early.get().saturating_add(spent));
        }
        match stop {
            Some(Stop::Empty) => return PreparedBgp::Empty,
            // (The caller reports it.)
            Some(Stop::Cancelled) => {}
            None if !cut && visited == 0 => {
                self.value_sets.given_up.borrow_mut().insert(attempt());
            }
            None => {}
        }
        PreparedBgp::Plan(plan)
    }

    /// Whether the bushy plan `tree`, or an operand in one, is known to have no
    /// solution that passes the conjuncts pushed (`sched`), as a left operand in
    /// it has none. In the order the plan runs them, each one whose own scans
    /// cost no more than what is `left` to spend is asked for its first
    /// solution, or else the left operands in it are. (Not one of a single
    /// pattern: the scan of that is what the join does first.) A join runs its
    /// right operand after its left one has a solution, and as a whole.
    fn has_empty_operand(
        &self,
        tree: &JoinTree,
        plan: &BgpPlan,
        starts: &Starts<'_>,
        left: &mut u64,
        sched: &Schedule<'_>,
        layout: &VarLayout,
    ) -> bool {
        let JoinTree::Join(first, second) = tree else {
            return false;
        };
        let mut leaves = Vec::new();
        filter_push::tree_leaf_list(first, &mut leaves);
        let scans = starts.cost_of(|s| leaves.contains(&s.at), Of::Start, &plan.cands);
        let empty = if leaves.len() == 1 {
            false
        } else if let Some(rest) = left.checked_sub(scans) {
            *left = rest;
            self.bump(|s| s.operand_probes += 1);
            let _first = self.wanting(Some(1));
            let sink: &mut Sink<'_> = &mut |_| ControlFlow::Break(());
            let found = self.stream_join_tree(first, plan, Some(sched), None, layout, sink);
            found.is_continue() && !self.cancelled()
        } else {
            self.has_empty_operand(first, plan, starts, left, sched, layout)
        };
        empty || self.has_empty_operand(second, plan, starts, left, sched, layout)
    }
}

/// The scans a plan starts with: its first pattern, or every leaf of a bushy
/// plan.
pub(super) struct Starts<'p> {
    scans: Vec<StartScan<'p>>,
}

/// Of which variable a set of values spares rows of the scans a plan starts
/// with ([`StartScan::cost`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Of {
    /// One that they bind.
    Start,
    /// One that is bound later.
    Later,
    /// One that is bound later and has an equality: few values are left of it,
    /// so where few are of the scan's own, too, the plan starts with those rows
    /// that have both.
    LaterEqual,
}

struct StartScan<'p> {
    /// Which pattern of the plan it is.
    at: usize,
    pattern: &'p PatPlan,
    /// The triples of its predicate, or of the store; `None` for a pattern
    /// with a constant end.
    card: Option<u64>,
    /// The triples that have a candidate as their object, once counted.
    counted: Option<u64>,
    /// Which part of its rows is left to look up in the next pattern, about,
    /// once the values of its object variable were tested on the conjuncts of
    /// that: the part of the rows that have one that passes, if these were
    /// counted, else the part of the values that pass; all of the rows if those
    /// are too many to start from.
    left: f64,
}

impl StartScan<'_> {
    /// What the scan costs at least under the candidates `cands`, for a conjunct
    /// of its own variables ([`ROW`]) or of a later one: a row per triple, or a
    /// lookup and a row per candidate where that is less. A pattern with a
    /// constant end hands out the candidates of its variable; one without a
    /// variable end is not counted.
    fn cost(&self, of: Of, cands: &Candidates) -> u64 {
        let members = |slot: &Slot| slot_candidates(slot, cands).map(|c| c.len() as u64);
        let (s, o) = (members(&self.pattern.s), members(&self.pattern.o));
        // (With candidates of its object the rows are fewer already.)
        let (row, part) = match (of, o) {
            (Of::Start, _) => (ROW, 1.0),
            (Of::LaterEqual, _) | (_, Some(_)) => (LATE_ROW, 1.0),
            (Of::Later, None) => (LATE_ROW, (LEFT_COUNTS * self.left).min(1.0)),
        };
        let rows = |n: u64| (n.saturating_mul(row) as f64 * part).ceil() as u64;
        let Some(card) = self.card else {
            return rows(s.or(o).unwrap_or(0));
        };
        if let Some(counted) = self.counted {
            return rows(counted.min(s.unwrap_or(card)));
        }
        [s, o]
            .into_iter()
            .flatten()
            .map(|n| n.saturating_mul(LOOKUP_COST + row))
            .fold(rows(card), u64::min)
    }

    fn binds(&self, v: usize) -> bool {
        [&self.pattern.s, &self.pattern.o]
            .iter()
            .any(|slot| matches!(slot, Slot::Var(x) if *x == v))
    }

    /// About how many rows it gives under the candidates `cands`.
    fn rows(&self, cands: &Candidates) -> u64 {
        let members = |slot: &Slot| slot_candidates(slot, cands).map(|c| c.len() as u64);
        let ends = [&self.pattern.s, &self.pattern.o].into_iter();
        let known = [self.card, self.counted].into_iter().flatten();
        known.chain(ends.filter_map(members)).min().unwrap_or(0)
    }

    /// Whether a set of the values of `v` always helps the scan: `v` is its
    /// subject, or its only variable. (The subjects of a set of objects may be
    /// as many as the predicate has.)
    fn starts_from(&self, v: usize) -> bool {
        matches!(self.pattern.s, Slot::Var(x) if x == v) || (self.card.is_none() && self.binds(v))
    }
}

impl<'p> Starts<'p> {
    pub(super) fn of<S: TripleSource>(
        plans: &'p [PatPlan],
        exec: &ExecPlan,
        store: &S,
    ) -> Starts<'p> {
        let mut leaves = Vec::new();
        match &exec.tree {
            Some(tree) => filter_push::tree_leaf_list(tree, &mut leaves),
            None => leaves.extend(exec.order.first()),
        }
        let scan = |at: usize| {
            let pattern = &plans[at];
            let card = match (pattern.s, pattern.p, pattern.o) {
                (Slot::Var(_), Slot::Const(p), Slot::Var(_)) => Some(store.pred_card(p) as u64),
                (Slot::Var(_), Slot::Var(_), Slot::Var(_)) => Some(store.triple_count()),
                _ => None,
            };
            StartScan {
                at,
                pattern,
                card,
                counted: None,
                left: 1.0,
            }
        };
        Starts {
            scans: leaves.into_iter().map(scan).collect(),
        }
    }

    /// Of `all` values of the variable of slot `v`, `passing` pass its
    /// conjuncts.
    fn note_passing(&mut self, v: usize, passing: usize, all: usize) {
        for scan in &mut self.scans {
            if matches!(scan.pattern.o, Slot::Var(o) if o == v) {
                scan.left = passing as f64 / all.max(1) as f64;
            }
        }
    }

    /// Of the `all` rows of the scan of pattern `at`, `rows` have a value that
    /// passes.
    fn note_rows(&mut self, at: usize, rows: u64, all: u64) {
        for scan in self.scans.iter_mut().filter(|s| s.at == at) {
            scan.left = rows as f64 / all.max(1) as f64;
        }
    }

    /// What the scans cost at least under the candidates `cands`
    /// ([`StartScan::cost`]).
    pub(super) fn cost(&self, of: Of, cands: &Candidates) -> u64 {
        self.cost_of(|_| true, of, cands)
    }

    /// [`cost`](Self::cost) of the scans `which` picks.
    fn cost_of(&self, which: impl Fn(&StartScan<'_>) -> bool, of: Of, cands: &Candidates) -> u64 {
        let scans = self.scans.iter().filter(|s| which(s));
        scans.fold(0, |sum, s| sum.saturating_add(s.cost(of, cands)))
    }

    /// Per slot, how many patterns with a constant predicate lie between the
    /// variable and the start of the plan (`usize::MAX`: no way there).
    fn distances(&self, plans: &[PatPlan], slots: usize) -> Vec<usize> {
        let mut distance = vec![usize::MAX; slots];
        let mut reached = VecDeque::new();
        for scan in &self.scans {
            for slot in [scan.pattern.s, scan.pattern.o] {
                if let Slot::Var(v) = slot {
                    if distance[v] != 0 {
                        distance[v] = 0;
                        reached.push_back(v);
                    }
                }
            }
        }
        while let Some(v) = reached.pop_front() {
            for link in plans.iter().filter_map(|p| Link::from(v, p)) {
                if distance[link.to] == usize::MAX {
                    distance[link.to] = distance[v] + 1;
                    reached.push_back(link.to);
                }
            }
        }
        distance
    }
}

/// A pattern with a constant predicate between two variables, seen from one.
#[derive(Clone, Copy)]
struct Link {
    pred: PredId,
    /// The variable it is seen from.
    from: usize,
    /// The variable at the other end.
    to: usize,
    /// `from` is the object.
    from_object: bool,
}

impl Link {
    fn from(v: usize, pattern: &PatPlan) -> Option<Link> {
        let (Slot::Var(s), Slot::Const(pred), Slot::Var(o)) = (pattern.s, pattern.p, pattern.o)
        else {
            return None;
        };
        let (to, from_object) = match (s == v, o == v) {
            (false, true) => (s, true),
            (true, false) => (o, false),
            _ => return None,
        };
        Some(Link {
            pred,
            from: v,
            to,
            from_object,
        })
    }
}

/// The making of value sets for one plan.
struct Reduction<'r, 'a, S: TripleSource> {
    ev: &'r Evaluator<'a, S>,
    layout: &'r VarLayout,
    plans: &'r [PatPlan],
    starts: Starts<'r>,
    /// Per slot, its distance from the start ([`Starts::distances`]).
    distance: Vec<usize>,
    /// The plan's candidate sets: only finished sets are put there.
    cands: &'r mut Candidates,
    known: &'r mut KnownValues,
    /// The triples read for the sets, if they are finished as well.
    pairs: &'r mut KnownPairs,
    /// What the start of the plan cost before: for a conjunct of a variable that
    /// it binds, and for a late one.
    whole: [u64; 2],
    /// What may be spent at most, whatever there is to save.
    most: u64,
    /// What was spent of either.
    spent: [u64; 2],
    /// The values tested in place of the rows ([`Self::objects_passing`]).
    visited: u64,
    /// The sets that were weighed before they are carried, each with its
    /// variable and the pattern ([`Self::count_rows`]).
    weighed: Vec<(usize, usize, Weighed)>,
    /// (One that reads all in [`ValueSets::Always`].)
    reader: Reader,
    /// [`ValueSets::Always`].
    always: bool,
    filter: &'r BgpFilter<'r>,
    /// The pattern looked up for each row of the only first scan, if that is
    /// how the plan goes on.
    second: Option<usize>,
}

type Made<T> = std::result::Result<T, Stop>;

/// The neighbours that a step was after, and the triples they are in where these
/// are kept ([`KnownPairs`]).
type Neighbours = (Vec<u32>, Option<Vec<(u32, u32)>>);

/// Whether one of the first [`REACH_DEPTH`] ids that `list` visits is `right`.
fn any_soon(
    list: impl FnOnce(&mut IdVisitor<'_>) -> ControlFlow<()>,
    right: impl Fn(u32) -> bool,
) -> bool {
    let mut looked = 0;
    let mut found = false;
    let _ = list(&mut |id| {
        looked += 1;
        found = right(id);
        if found || looked == REACH_DEPTH {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

/// Whether the strings of `ids`, ascending, lie apart in an out-of-core
/// dictionary, so that it reads a page for nearly each, and are few enough for
/// its cache: they are read through that then, as for the rows, and the next
/// query finds them there.
fn are_apart(ids: &[u32]) -> bool {
    let page = |id: &u32| id / SLOTS_PER_DIR as u32;
    let pages = ids.chunk_by(|a, b| page(a) == page(b)).count();
    ids.len() <= CACHED_STRINGS && ids.len() < DENSE * pages
}

/// How many neighbours a set has along a [`Link`].
#[derive(Clone, Copy)]
struct Weight {
    /// With duplicates: the triples of the predicate that have a member.
    found: u64,
    /// All triples of the predicate.
    all: u64,
    /// They were not counted, and will be found in a pass over the predicate's
    /// pair list. (`found` is a guess: one of each member, but no more than the
    /// pass goes on for.)
    by_pass: bool,
}

/// What [`Reduction::weigh`] finds.
#[derive(Clone, Copy)]
enum Weighed {
    /// The neighbours may be worth reading.
    Few(Weight),
    /// They are not: they were counted past what that is worth.
    Many,
    /// They were not counted: the members are too many for that.
    Uncounted,
}

impl<S: TripleSource> Reduction<'_, '_, S> {
    /// Make the sets of the variables `tested` (each with its conjuncts) and
    /// carry them towards the start of the plan.
    fn run(&mut self, tested: &[(usize, Vec<&Expr>)]) -> Made<()> {
        // Equalities first: they cost a few lookups, and where they leave the
        // plan few rows to start with, the values of the other variables are
        // not worth testing.
        let mut sets = Vec::new();
        let mut others = Vec::new();
        for (v, tests) in tested {
            match self.equal_values(*v, tests)? {
                Some(ids) => sets.push((*v, ids)),
                None => others.push((*v, tests)),
            }
        }
        self.carry(sets)?;
        // The values that the first scans bind themselves come first: where few
        // of them pass, few rows are looked up for the others. (Not for a reader
        // that may stop early: once many values of one variable pass, the others
        // are not tested for it, though none of theirs may.)
        if self.reader.wanted.is_none() {
            others.sort_by_key(|&(v, _)| self.distance[v] != 0);
        }
        let (mut sets, mut many) = (Vec::new(), Vec::new());
        for (v, tests) in others {
            if !self.always && self.starts.cost(Of::Start, self.cands) < LEAST_START {
                return Ok(());
            }
            if self.distance[v] != 0 {
                self.count_rows(&sets)?;
            }
            match self.tested_values(v, tests)? {
                Some(ids) => sets.push((v, ids)),
                None => many.push((v, tests)),
            }
        }
        self.carry(sets)?;
        many.sort_by_key(|&(v, _)| self.distance[v]);
        for (v, tests) in many {
            if let Some(ids) = self.objects_passing(v, tests)? {
                self.carry(vec![(v, ids)])?;
            }
        }
        Ok(())
    }

    /// Count the rows of the first scans that have one of the values `sets`
    /// leaves their objects: a few values may be those of most rows. What a set
    /// of a later variable is worth goes by the rows ([`StartScan::left`]).
    fn count_rows(&mut self, sets: &[(usize, Vec<u32>)]) -> Made<()> {
        if self.always || !self.weighed.is_empty() {
            return Ok(());
        }
        let plans = self.plans;
        for (v, ids) in sets {
            for (at, pattern) in plans.iter().enumerate() {
                let link = Link::from(*v, pattern).filter(|link| link.from_object);
                let Some(link) = link.filter(|_| self.starts_at(at)) else {
                    continue;
                };
                let weighed = self.weigh(ids, at, link)?;
                self.weighed.push((*v, at, weighed));
                match weighed {
                    Weighed::Few(w) if !w.by_pass => self.starts.note_rows(at, w.found, w.all),
                    // (The first values may be those of the fewest rows.)
                    Weighed::Many => self.starts.note_rows(at, 1, 1),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Cut the scans the plan starts with to `sets`, and to what they lead to.
    fn carry(&mut self, mut sets: Vec<(usize, Vec<u32>)>) -> Made<()> {
        for (v, ids) in &sets {
            self.cut_starts_from(*v, ids)?;
        }
        let plans = self.plans;
        while !sets.is_empty() {
            let mut steps = Vec::new();
            for (v, ids) in &sets {
                for (at, pattern) in plans.iter().enumerate() {
                    let Some(link) = Link::from(*v, pattern) else {
                        continue;
                    };
                    // To the start, or closer to it each time, so this ends.
                    let to = self.distance[link.to];
                    if to != 0 && to >= self.distance[*v] {
                        continue;
                    }
                    let before = self.weighed.iter().position(|w| (w.0, w.1) == (*v, at));
                    let weighed = match before {
                        Some(i) => self.weighed.swap_remove(i).2,
                        None => self.weigh(ids, at, link)?,
                    };
                    if let Weighed::Few(weight) = weighed {
                        steps.push((weight, at, link, ids.as_slice()));
                    }
                }
            }
            // The fewest triples first: what they leave makes the others
            // cheaper to use, or not worth it.
            steps.sort_by_key(|&(weight, at, link, _)| (weight.found, at, link.from));
            let mut reached = Vec::new();
            for (weight, at, link, ids) in steps {
                if let Some(found) = self.follow(ids, weight, at, link)? {
                    if self.distance[link.to] != 0 {
                        reached.push((link.to, found));
                    }
                }
            }
            sets = reached;
        }
        Ok(())
    }

    /// Note `units` spent for sets of the variable of slot `v`.
    fn charge(&mut self, v: usize, units: u64) {
        let spent = &mut self.spent[usize::from(self.distance[v] != 0)];
        *spent = spent.saturating_add(units);
    }

    fn spent(&self) -> u64 {
        self.spent[0].saturating_add(self.spent[1])
    }

    /// Whether the reader has less to spend than there is for one of all rows: it
    /// may stop early, and is likely to.
    fn is_early(&self) -> bool {
        let [start, late] = self.whole;
        self.most < (start / 2).saturating_add(late / 2)
    }

    /// What a step along `link`, pattern `at`, may cost at most ([`Self::step`]).
    /// The scan of a pattern the plan starts with is sure to be spared what the
    /// other end's set lacks, so half of that; else it is a guess, and a
    /// quarter.
    fn worth(&self, at: usize, link: Link) -> u64 {
        let part = if self.starts_at(at) { 2 } else { 4 };
        self.step(link.from, link.to, part)
    }

    /// What a step along `link`, pattern `at`, may cost for the sake of its
    /// triples alone, which the plan has then ([`KnownPairs`]): half of what it
    /// takes to look up the candidates of the subject with which the plan starts,
    /// in an index that is not in memory. (Counted up to `enough`.) Nothing for a
    /// reader that is likely to need a few of the rows only.
    fn spared_by_pairs(&self, at: usize, link: Link, enough: u64) -> u64 {
        let asked = link.from_object && !self.reader.seeks && !self.is_early();
        let Some(subjects) = self.cands.get(&link.to).filter(|_| asked) else {
            return 0;
        };
        let store = self.ev.store;
        let looked_up = self.starts_at(at) && self.pairs.room(at) > 0;
        if !looked_up || store.pair_list_cost(link.pred).is_none_or(|cost| cost == 0) {
            return 0;
        }
        let few = subjects.len().saturating_mul(store.scan_per_lookup());
        if few >= store.pred_card(link.pred) {
            return 0;
        }
        let subjects = subjects.iter().map(|&s| Some(s));
        let enough = enough.min(self.most.saturating_sub(self.spent()));
        let part = 2 * READ / NEIGHBOUR;
        let cost = self.ev.seeks_cost(subjects, enough.saturating_mul(part));
        (cost / part).min(enough)
    }

    /// What the next step for the sets of the variable of slot `v` may cost:
    /// one in `part` of what cutting the scans the plan starts with to them can
    /// save — those that bind `to`, if that is a variable they bind — while all
    /// steps together stay below half of what there was to save.
    fn step(&self, v: usize, to: usize, part: u64) -> u64 {
        if self.always {
            return NO_LIMIT;
        }
        let of = self.kind(v);
        let save = if self.distance[to] == 0 {
            let binds = |s: &StartScan<'_>| s.binds(to);
            self.starts.cost_of(binds, of, self.cands)
        } else {
            self.starts.cost(of, self.cands)
        };
        (save / part).min(self.left(of))
    }

    /// What the variable of slot `v` is to the first scans.
    fn kind(&self, v: usize) -> Of {
        if self.distance[v] == 0 {
            Of::Start
        } else if self.filter.estimates.has_equality(v) {
            Of::LaterEqual
        } else {
            Of::Later
        }
    }

    /// What all further steps for sets of a variable that is `of` this kind may
    /// cost together.
    fn left(&self, of: Of) -> u64 {
        let late = usize::from(of != Of::Start);
        let most = (self.whole[late] / 2).saturating_sub(self.spent[late]);
        most.min(self.most.saturating_sub(self.spent()))
    }

    /// The values of the variable of slot `v` that all of `tests`, its
    /// conjuncts, admit, if one of them is an equality (or a choice of them).
    fn equal_values(&mut self, v: usize, tests: &[&Expr]) -> Made<Option<Vec<u32>>> {
        let mut equal: Option<Vec<u32>> = None;
        let mut untested = Vec::new();
        for &test in tests {
            let lookups = constants(test).saturating_mul(MEMBER);
            let ids = if lookups <= self.step(v, v, 4) {
                self.ev.equal_ids(test, self.layout)
            } else {
                None
            };
            match ids {
                Some((_, ids)) => {
                    self.charge(v, lookups);
                    match &mut equal {
                        Some(both) => retain_sorted(both, &ids),
                        None => equal = Some(ids),
                    }
                }
                None => untested.push(test),
            }
        }
        let Some(mut ids) = equal else {
            return Ok(None);
        };
        if let Some(cands) = self.cands.get(&v) {
            retain_sorted(&mut ids, cands);
        }
        self.keep_passing(v, ids, &untested).map(Some)
    }

    /// The values of the variable of slot `v` on which all of `tests`, its
    /// conjuncts, hold — or, when there are too many to test, the candidates
    /// it has, if they are few enough to look up. `None` when no such set is
    /// known.
    fn tested_values(&mut self, v: usize, tests: &[&Expr]) -> Made<Option<Vec<u32>>> {
        let Some(ids) = self.values_to_test(v, tests) else {
            // (Candidates of a substring index, or of other patterns. Those of a
            // later variable are weighed against the rows left, or against one
            // pass over all pairs, before their neighbours are read.)
            let most = match self.kind(v) {
                Of::Start => self.step(v, v, 4),
                of => self.left(of),
            };
            let most = most / MEMBER;
            let few = self.cands.get(&v).filter(|c| c.len() as u64 <= most);
            return Ok(few.map(|c| c.to_vec()));
        };
        let all = ids.len();
        let ids = self.keep_passing(v, ids, tests)?;
        self.starts.note_passing(v, ids.len(), all);
        let enough = self.early_reads(all as u64, ids.len() as u64);
        self.most = self.most.min(self.spent().saturating_add(enough));
        Ok(Some(ids))
    }

    /// What testing one of all values of the variable of slot `v` on `tests`,
    /// conjuncts of it, costs: a list that has no compiled form is walked for
    /// each. (It is walked no less often without a set where the reader takes all
    /// rows and the first scan binds the variable: every value is one of some
    /// row's, and its verdict is remembered there.)
    fn test_cost(&self, v: usize, tests: &[&Expr]) -> u64 {
        if self.reader.wanted.is_none() && self.distance[v] == 0 {
            return DECODE;
        }
        let walked = |test: &&Expr| if compiles(test) { 0 } else { listed(test) };
        DECODE + COMPARED * tests.iter().map(walked).sum::<u64>()
    }

    /// What a reader that may stop early is likely to pay without sets where
    /// one row in `all / passing` passes; no limit for one that reads all.
    fn early_reads(&self, all: u64, passing: u64) -> u64 {
        self.reader.wanted.map_or(NO_LIMIT, |solutions| {
            let rows = (solutions as u64).saturating_mul(all / passing.max(1));
            rows.saturating_mul(EARLY_ROW)
        })
    }

    /// Those of `ids`, values of the variable of slot `v`, that pass its
    /// conjuncts `untested`; all its other conjuncts hold on them.
    fn keep_passing(&mut self, v: usize, ids: Vec<u32>, untested: &[&Expr]) -> Made<Vec<u32>> {
        let ids = if untested.is_empty() {
            ids
        } else {
            let cost = self.test_cost(v, untested);
            self.charge(v, (ids.len() as u64).saturating_mul(cost));
            self.ev
                .values_passing(ids, v, untested, self.layout)
                .ok_or(Stop::Cancelled)?
        };
        if ids.is_empty() {
            return Err(Stop::Empty);
        }
        self.known.push((v, ids.clone()));
        Ok(ids)
    }

    /// Every value of the variable of slot `v`, if testing them all on `tests`,
    /// its conjuncts, is cheap: its candidates, or the objects of a predicate it
    /// is an object of. (Walking a list for each is not cheap, but must fit into
    /// what is left to spend.)
    fn values_to_test(&mut self, v: usize, tests: &[&Expr]) -> Option<Vec<u32>> {
        let store = self.ev.store;
        let worth = self.step(v, v, 4);
        let left = if self.always {
            NO_LIMIT
        } else {
            self.left(self.kind(v))
        };
        let affordable = (worth / DECODE).min(left / self.test_cost(v, tests));
        let affordable = usize::try_from(affordable).unwrap_or(usize::MAX);
        let candidates = self.cands.get(&v).map(|c| c.len());
        // (The statistic is not asked for: a store over shards would gather
        // the list for it, and list nothing.)
        let mut most = candidates.map_or(affordable, |n| affordable.min(n.saturating_sub(1)));
        let mut fewest = None;
        for link in self.plans.iter().filter_map(|p| Link::from(v, p)) {
            if !link.from_object {
                continue;
            }
            let budget = worth / 2;
            if let Some(objects) = store.objs_by_p_within(link.pred, most, budget) {
                self.charge(v, (store.pred_card(link.pred) as u64).min(budget) / 4);
                most = objects.len().saturating_sub(1);
                fewest = Some(objects);
            }
        }
        match (fewest, self.cands.get(&v)) {
            (Some(mut objects), cands) => {
                if let Some(cands) = cands {
                    retain_sorted(&mut objects, cands);
                }
                Some(objects)
            }
            (None, Some(cands)) if cands.len() <= affordable => Some(cands.to_vec()),
            _ => None,
        }
    }

    /// The values of the variable of slot `v` that pass its conjuncts `tests`,
    /// text tests among them, out of all objects of a predicate — where the plan
    /// would test at least as many rows, for a reader that wants no fewer
    /// solutions. (A store over shards lists no objects.)
    fn objects_passing(&mut self, v: usize, tests: &[&Expr]) -> Made<Option<Vec<u32>>> {
        let (ev, always) = (self.ev, self.always);
        if self.cands.contains_key(&v) {
            return Ok(None);
        }
        // The scans that bind it, and the pattern looked up next if that does.
        let late = self.distance[v] != 0;
        let second = self
            .second
            .filter(|&at| late && self.binds_from_start(at, v));
        if late && second.is_none() && !always {
            return Ok(None);
        }
        let scans = self.starts.scans.iter().filter(|s| late || s.binds(v));
        // A heap that is full drops rows of the first scan by their key, before
        // the texts they lead to are looked up.
        let bounded = |b: usize| scans.clone().any(|s| s.binds(b));
        if late && self.reader.bound.is_some_and(bounded) && !always {
            return Ok(None);
        }
        let rows = scans.clone().map(|s| s.rows(self.cands));
        let rows = rows.fold(0, u64::saturating_add);
        let few_wanted = self.reader.wanted.is_some_and(|n| (n as u64) < rows);
        let patterns = scans.map(|s| s.at).chain(second);
        let bound: Vec<usize> = patterns
            .flat_map(|at| optimizer::plan_vars(&self.plans[at]))
            .collect();
        if few_wanted || (self.others_test(v, &bound) && !always) {
            return Ok(None);
        }
        // (The other conjuncts are left for the values that pass these, and so
        // is a long list: whether there will be any is not known yet.)
        let mut compiled = Vec::new();
        let mut untested = Vec::new();
        for &test in tests {
            let long = matches!(test, Expr::In { list, .. } if list.len() > SHORT_LIST);
            let compile = (always || !long).then(|| ev.term_tests(test, self.layout));
            match compile.flatten() {
                Some(test) => compiled.push(test),
                None => untested.push(test),
            }
        }
        if !compiled.iter().any(TermTests::look_for_text) {
            return Ok(None);
        }
        // (A store may read all triples of a predicate to list its objects.)
        let (most, budget) = if always {
            (NO_LIMIT, NO_LIMIT)
        } else {
            (rows, rows.saturating_mul(ROW))
        };
        let mut most = most.min(MOST_NEIGHBOURS) as usize;
        let mut fewest = None;
        for link in self.plans.iter().filter_map(|p| Link::from(v, p)) {
            if link.from_object {
                if let Some(objects) = ev.store.objs_by_p_within(link.pred, most, budget) {
                    most = objects.len().saturating_sub(1);
                    fewest = Some(objects);
                }
            }
        }
        let Some(objects) = fewest else {
            return Ok(None);
        };
        if late && !always && !self.reached(&objects) {
            return Ok(None);
        }
        self.visited += objects.len() as u64;
        let mut sieve = ev.pass_sieve(&compiled, &objects);
        let objects = match &sieve {
            Some(all) => {
                let left = ev.not_spared(objects, all, &compiled);
                let (objects, to_note) = left.ok_or(Stop::Cancelled)?;
                sieve = sieve.filter(|_| to_note);
                objects
            }
            None => objects,
        };
        let mut passing = Vec::new();
        let mut test = |id, key: &str| {
            if compiled.iter().all(|test| test.hold_for(key)) {
                passing.push(id);
            }
        };
        let keep = ev.dict.is_disk_backed() && are_apart(&objects);
        let literals = objects.partition_point(|&id| id < LITERAL_FIRST_ID);
        let (entities, literals) = objects.split_at(literals);
        for (space, ids) in [(Space::Entity, entities), (Space::Literal, literals)] {
            // (A backend may hold a lock during a visit.)
            for piece in ids.chunks(SCAN_POLL) {
                if ev.cancelled() {
                    return Err(Stop::Cancelled);
                }
                // (A pass past the cache without marks needs no batches.)
                if ev.batches_terms() && (keep || sieve.is_some()) {
                    let mut tested = 0;
                    let test = &mut |i: usize, key: &str| {
                        tested += 1;
                        test(piece[i], key);
                    };
                    let spared = ev.dict.visit_texts(piece, sieve.as_ref(), keep, test);
                    ev.note_batch(&compiled[0], piece.len(), tested, spared);
                    continue;
                }
                if !keep {
                    ev.dict.visit_sorted(space, piece, &mut test);
                    continue;
                }
                ev.dict.prefetch(piece, &[]);
                for &id in piece {
                    if let Some(key) = ev.lookup_key(id, false) {
                        test(id, &key);
                    }
                }
            }
        }
        // (The dictionary has its own order for the strings in its cache.)
        passing.sort_unstable();
        if !untested.is_empty() {
            passing = ev
                .values_passing(passing, v, &untested, self.layout)
                .ok_or(Stop::Cancelled)?;
        }
        if passing.is_empty() {
            return Err(Stop::Empty);
        }
        self.known.push((v, passing.clone()));
        Ok(Some(passing))
    }

    /// Whether another conjunct than those of the variable of slot `v` alone may
    /// drop rows that bind the variables `bound` and no more: one of them,
    /// except of a variable whose passing values are known.
    fn others_test(&self, v: usize, bound: &[usize]) -> bool {
        let settled = |w: usize| w == v || self.known.iter().any(|&(k, _)| k == w);
        self.filter.pushed_vars().any(|vars| {
            let done = matches!(vars, &[w] if settled(w));
            !done && vars.iter().all(|w| bound.contains(w))
        })
    }

    /// Whether pattern `at` binds the variable of slot `v` as the object of one
    /// that the plan's first scan binds.
    fn binds_from_start(&self, at: usize, v: usize) -> bool {
        let link = Link::from(v, &self.plans[at]);
        link.is_some_and(|link| link.from_object && self.distance[link.to] == 0)
    }

    /// Whether the rows of the plan's first scan lead by its second pattern to
    /// most of the triples that have one of `objects`: seen from some of them,
    /// spread evenly.
    fn reached(&self, objects: &[u32]) -> bool {
        let store = self.ev.store;
        let (Some(at), [scan]) = (self.second, self.starts.scans.as_slice()) else {
            return false;
        };
        let (Slot::Var(w), Slot::Const(pred)) = (self.plans[at].s, self.plans[at].p) else {
            return false;
        };
        let admits = |slot: usize, id: u32| {
            let known = self.known.iter().filter(|(v, _)| *v == slot);
            let sets = self.cands.get(&slot).map(|c| c.as_slice()).into_iter();
            let mut sets = sets.chain(known.map(|(_, ids)| ids.as_slice()));
            sets.all(|set| set.binary_search(&id).is_ok())
        };
        let starts = |id: u32| {
            admits(w, id)
                && match (scan.pattern.s, scan.pattern.p, scan.pattern.o) {
                    (Slot::Var(s), Slot::Const(p), Slot::Var(o)) if s == w && o != w => {
                        any_soon(|f| store.for_each_o_by_sp(id, p, f), |x| admits(o, x))
                    }
                    (Slot::Var(s), Slot::Const(p), Slot::Var(o)) if o == w && s != w => {
                        any_soon(|f| store.for_each_s_by_po(p, id, f), |x| admits(s, x))
                    }
                    // (A pattern with a constant end: the variable's candidates.)
                    _ => self.cands.contains_key(&w),
                }
        };
        let apart = objects.len().div_ceil(REACH_SAMPLE).max(1);
        let sample = objects.iter().step_by(apart);
        let seen = sample.len();
        let from = |&&object: &&u32| {
            let mut first = None;
            let _ = store.for_each_s_by_po(pred, object, &mut |id| {
                first = Some(id);
                ControlFlow::Break(())
            });
            first.is_some_and(starts)
        };
        let reached = sample.filter(from).count();
        // (A text several subjects have is tested for each.)
        let triples = (store.pred_card(pred) as u64).max(objects.len() as u64);
        let rows = (reached as u64).saturating_mul(triples);
        rows.saturating_mul(4) >= (seen as u64).saturating_mul(objects.len() as u64 * 3)
    }

    /// Cut the candidates of the variable of slot `v` to `ids`.
    fn cut(&mut self, v: usize, ids: &[u32]) -> Made<()> {
        let set = match self.cands.entry(v) {
            Entry::Occupied(e) => {
                let set = e.into_mut();
                narrow(set, ids);
                set
            }
            Entry::Vacant(e) => e.insert(Arc::new(ids.to_vec())),
        };
        if set.is_empty() {
            return Err(Stop::Empty);
        }
        Ok(())
    }

    /// Cut the scans that start from the variable of slot `v` to `ids`.
    fn cut_starts_from(&mut self, v: usize, ids: &[u32]) -> Made<()> {
        if self.starts.scans.iter().any(|s| s.starts_from(v)) {
            self.cut(v, ids)?;
        }
        Ok(())
    }

    /// How many neighbours `ids` have along `link`, pattern `at`, with
    /// duplicates: counted no further than reading them is worth.
    fn weigh(&mut self, ids: &[u32], at: usize, link: Link) -> Made<Weighed> {
        let members = (ids.len() as u64).saturating_mul(MEMBER);
        let mut worth = self.worth(at, link);
        let spared = self.spared_by_pairs(at, link, NO_LIMIT);
        if spared > worth {
            // Not counted up to there in vain where values with an average number
            // of subjects have far more.
            let store = self.ev.store;
            let (all, objects) = (
                store.pred_card(link.pred),
                store.pred_distinct_obj(link.pred),
            );
            let average = (all / objects.max(1)) as u64;
            let about = (ids.len() as u64).saturating_mul(average) / UNEVEN;
            if about <= spared / self.per_neighbour(ids.len(), about, at) {
                worth = spared;
            }
        }
        let passes = |&all: &u64| pass_is_quicker(ids, all);
        if let Some(all) = self.pairs_at_hand(link).filter(passes) {
            if all / PASSED > worth {
                return Ok(Weighed::Uncounted);
            }
            return Ok(Weighed::Few(Weight {
                found: (ids.len() as u64).min(all / 2),
                all,
                by_pass: true,
            }));
        }
        if members > worth {
            return Ok(Weighed::Uncounted);
        }
        let (weighed, counted) = self.count(ids, at, link, worth - members)?;
        self.note_lookups(ids, link, counted);
        Ok(weighed)
    }

    /// [`weigh`](Self::weigh) by counting the neighbours of each of `ids`, which
    /// leaves `worth` for what is done with them. With how many it has counted.
    fn count(&mut self, ids: &[u32], at: usize, link: Link, worth: u64) -> Made<(Weighed, usize)> {
        let store = self.ev.store;
        let start = self.starts.scans.iter().find(|s| s.at == at);
        let all = start.and_then(|s| s.card);
        let all = all.unwrap_or_else(|| store.pred_card(link.pred) as u64);
        let most = if self.always {
            MOST_NEIGHBOURS
        } else {
            // As far as reading what is counted can pay ([`Self::follow`]), and
            // no further than half of the predicate: that is no selection. (An
            // early reader has little to spend. The neighbours of a poor set,
            // counted further for being cheap, would use up what a good one is to
            // be made of.)
            let all = all.max(1);
            let members = (ids.len() as u64).saturating_mul(MEMBER);
            let each = if self.is_early() {
                self.per_neighbour_dropped(ids.len(), all, at)
            } else {
                self.per_neighbour(ids.len(), all, at)
            };
            let each = each + (worth + members) / all;
            (worth / each).min(all / 2).min(MOST_NEIGHBOURS)
        };
        let mut total = 0u64;
        for (i, &id) in ids.iter().enumerate() {
            if i % SCAN_POLL == SCAN_POLL - 1 && self.ev.cancelled() {
                return Err(Stop::Cancelled);
            }
            self.charge(link.from, LOOKUP_COST);
            let limit = most - total;
            let n = if link.from_object {
                store.count_s_by_po_within(link.pred, id, limit)
            } else {
                store.count_o_by_sp_within(id, link.pred, limit)
            };
            let Some(n) = n else {
                // A store that does not count within a limit: one list of the
                // predicate stands for the scan that would read it whole.
                if let (true, true, &[_]) = (link.from_object, self.starts_at(at), ids) {
                    self.cut(link.from, ids)?;
                }
                return Ok((Weighed::Uncounted, i + 1));
            };
            self.charge(link.from, n);
            if n > limit {
                return Ok((Weighed::Many, i + 1));
            }
            total += n;
        }
        let weight = Weight {
            found: total,
            all,
            by_pass: false,
        };
        Ok((Weighed::Few(weight), ids.len()))
    }

    /// The subjects of `looked_up` of `ids`, objects, along `link` were counted:
    /// the store hears of it if it could have spared that by having the pair
    /// list at hand.
    fn note_lookups(&self, ids: &[u32], link: Link, looked_up: usize) {
        let all = self.ev.store.pred_card(link.pred) as u64;
        if link.from_object && pass_is_quicker(ids, all) {
            let cost = (looked_up as u64).saturating_mul(list_step::FAR);
            self.ev.pay_rent(link.pred, cost);
        }
    }

    /// Whether to read the pair list of the predicate of `link` for a pass over
    /// it, rather than to look up the subjects of `ids`, objects, for `cost`:
    /// because it costs no more, or the look-ups of the sets before have paid
    /// for it ([`TripleSource::note_lookups`]). A set that is made `instead` of
    /// look-ups in this list, and would not be with the list at hand, pays for it
    /// as well: they would have, and the plan is quicker with the list.
    fn buys_list(&self, ids: &[u32], link: Link, cost: u64, instead: bool) -> bool {
        let store = self.ev.store;
        link.from_object
            && (instead || pass_is_quicker(ids, store.pred_card(link.pred) as u64))
            && store
                .pair_list_cost(link.pred)
                .is_some_and(|list| self.ev.reads_list(link.pred, list, cost))
    }

    /// The length of the pair list of the predicate of `link`, from an object to
    /// its subjects, if the store has it at hand.
    fn pairs_at_hand(&self, link: Link) -> Option<u64> {
        let mut len = None;
        if link.from_object {
            let note = &mut |pairs: &[(u32, u32)]| len = Some(pairs.len() as u64);
            self.ev.store.with_pairs_at_hand(link.pred, note);
        }
        len
    }

    /// The subjects of `ids`, objects, along `link`, ascending and distinct, and
    /// how many triples they have: from one pass over the predicate's pair list.
    /// `None` once these are more than half of the list, which is no selection,
    /// or more than [`MOST_NEIGHBOURS`].
    /// The list is one the store has at hand, or `bought`: read for this.
    /// With them the triples, if these are no more than `room`.
    fn pass(
        &self,
        ids: &[u32],
        link: Link,
        bought: bool,
        room: usize,
    ) -> Made<Option<(Neighbours, u64)>> {
        let members = Members::default();
        let (mut found, mut triples) = (Vec::new(), 0u64);
        let mut kept = (room > 0).then(Vec::new);
        // (`None` for a list that is not at hand any more.)
        let mut end = Ok(None);
        let mut over = |pairs: &[(u32, u32)]| {
            members.note(pairs.len());
            let tests = members.tests(ids);
            let half = if self.always {
                u64::MAX
            } else {
                pairs.len() as u64 / 2
            };
            let most = half.min(MOST_NEIGHBOURS);
            end = Ok(Some(()));
            for part in pairs.chunks(SCAN_POLL) {
                if self.ev.cancelled() {
                    end = Err(Stop::Cancelled);
                    return;
                }
                for &(s, o) in part {
                    if tests.has(o) {
                        triples += 1;
                        if found.last() != Some(&s) {
                            found.push(s);
                        }
                        if let Some(kept) = &mut kept {
                            kept.push((s, o));
                        }
                    }
                }
                if triples > room as u64 {
                    kept = None;
                }
                if triples > most {
                    end = Ok(None);
                    return;
                }
            }
        };
        if bought {
            self.ev.store.with_so_by_p(link.pred, &mut over);
        } else {
            self.ev.store.with_pairs_at_hand(link.pred, &mut over);
        }
        Ok(end?.map(|()| ((found, kept), triples)))
    }

    /// Cut the candidates of the variable at the other end of `link`, pattern
    /// `at`, to the neighbours of `ids`, which [`weigh`](Self::weigh) counted
    /// or left to a pass, if that is still worth it. Whether it got smaller, and
    /// then the set, unless the plan starts from it.
    fn follow(
        &mut self,
        ids: &[u32],
        weight: Weight,
        at: usize,
        link: Link,
    ) -> Made<Option<Vec<u32>>> {
        let to = link.to;
        let Weight { found: n, all, .. } = weight;
        let cost = if weight.by_pass {
            all / PASSED
        } else {
            let members = (ids.len() as u64).saturating_mul(LOOKUP_COST);
            members.saturating_add(n.saturating_mul(self.per_neighbour(ids.len(), n, at)))
        };
        let worth = self.worth(at, link);
        // Of the rows that could be saved, the share that is not in the set.
        let kept = u128::from(worth) * u128::from(n) / u128::from(all.max(1));
        let saved = worth.saturating_sub(u64::try_from(kept).unwrap_or(u64::MAX));
        // Made in place of look-ups only, which pay for the pair list.
        let instead = cost > saved && !self.always;
        let saved = saved.max(self.spared_by_pairs(at, link, cost));
        if cost > saved.min(self.early_reads(all, n)) && !self.always {
            return Ok(None);
        }
        self.charge(link.from, cost);
        let bought = !weight.by_pass && {
            // (As the steps of a plan count look-ups, which is what they take
            // out of core.)
            let lookups = (ids.len() as u64).saturating_mul(list_step::FAR);
            let cost = if instead {
                cost.saturating_mul(READ / NEIGHBOUR)
            } else {
                cost.max(lookups)
            };
            self.buys_list(ids, link, cost, instead)
        };
        let room = self.pairs.room(at);
        let before = self.cands.get(&to).map(|set| set.as_slice());
        let ((mut found, pairs), n) = if weight.by_pass || bought {
            self.ev.bump(|s| s.value_set_passes += 1);
            let Some(((mut found, pairs), n)) = self.pass(ids, link, bought, room)? else {
                return Ok(None);
            };
            if let Some(before) = before {
                retain_sorted(&mut found, before);
            }
            ((found, pairs), n)
        } else {
            (self.read(ids, link, n, before, n <= room as u64)?, n)
        };
        let smaller = before.is_none_or(|before| found.len() < before.len());
        if let Some(pairs) = pairs {
            self.pairs.0.push((at, pairs));
        }
        if smaller {
            if found.is_empty() {
                return Err(Stop::Empty);
            }
            // (The set of a start is not carried any further.)
            let set = if self.distance[to] == 0 {
                std::mem::take(&mut found)
            } else {
                found.clone()
            };
            self.cands.insert(to, Arc::new(set));
        }
        if link.from_object {
            if let Some(scan) = self.starts.scans.iter_mut().find(|s| s.at == at) {
                // Now known to have few subjects: the scan may start from them.
                scan.counted = Some(n);
                self.cut(link.from, ids)?;
            }
        }
        Ok(smaller.then_some(found))
    }

    /// The cost of each of up to `n` neighbours that a set of `lists` members
    /// has in pattern `at`: read, and sorted when they come from more than one
    /// list — both once more by the scan, if the plan starts with that pattern.
    fn per_neighbour_dropped(&self, lists: usize, n: u64, at: usize) -> u64 {
        let sorted = if lists > 1 {
            u64::from(n.max(1).ilog2()) / 2
        } else {
            0
        };
        (1 + u64::from(self.starts_at(at))) * (NEIGHBOUR + sorted)
    }

    /// The same where they may be few enough to be kept for the plan
    /// ([`KnownPairs`]). Then they take the place of rows of the scan, so they cost
    /// what reading one takes in this store ([`TripleSource::scan_per_lookup`]),
    /// and are read once; but no more than if they were not kept, or a set would
    /// be missing that pays for itself. (Not for a heap that may be filled from the
    /// best values: that needs a set only where it is worth it at any rate.)
    fn per_neighbour(&self, lists: usize, n: u64, at: usize) -> u64 {
        let each = self.per_neighbour_dropped(lists, n, at);
        if self.reader.seeks || n > self.pairs.room(at) as u64 {
            return each;
        }
        let rows = self.ev.store.scan_per_lookup().max(1) as u64;
        let sorted = if lists > 1 { SORTED } else { 0 };
        each.min(NEIGHBOUR * (LOOKUP_COST / rows).max(1) + sorted)
    }

    /// Whether the plan starts with a scan of pattern `at`.
    fn starts_at(&self, at: usize) -> bool {
        self.starts.scans.iter().any(|s| s.at == at)
    }

    /// The neighbours of `ids` along `link`, about `n` with duplicates, that are
    /// `among` a set, if there is one: ascending and distinct. With `keep`, their
    /// triples as well, as [`KnownPairs`] has them, perhaps with some that are
    /// not among the set.
    fn read(
        &self,
        ids: &[u32],
        link: Link,
        n: u64,
        among: Option<&[u32]>,
        keep: bool,
    ) -> Made<Neighbours> {
        let (ev, store) = (self.ev, self.ev.store);
        // Those outside are dropped before the others are sorted, where the test
        // takes no search.
        let members = Members::default();
        members.note(usize::try_from(n).unwrap_or(usize::MAX));
        let (among, bits) = match among.map(|set| members.tests(set)) {
            Some(Tests::Bitmap(bits)) => (None, Some(bits)),
            _ => (among, None),
        };
        let (mut found, mut kept) = (Vec::new(), Vec::new());
        let mut looked_at = 0usize;
        let mut step = || {
            looked_at += 1;
            if looked_at.is_multiple_of(SCAN_POLL) && ev.cancelled() {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        };
        for &id in ids {
            let visit: &mut IdVisitor<'_> = &mut |x| {
                step()?;
                if bits.is_none_or(|bits| bits.has(x)) {
                    match keep {
                        true if link.from_object => kept.push((x, id)),
                        true => kept.push((id, x)),
                        false => found.push(x),
                    }
                }
                ControlFlow::Continue(())
            };
            let flow = if link.from_object {
                store.for_each_s_by_po(link.pred, id, visit)
            } else {
                store.for_each_o_by_sp(id, link.pred, visit)
            };
            if flow.is_break() || step().is_break() {
                return Err(Stop::Cancelled);
            }
        }
        if keep && link.from_object {
            // (Those of one subject ascend: they were read in that order.)
            if ids.len() > 1 {
                candidates::sort_by_subject(&mut kept);
            }
            found = kept.iter().map(|&(s, _)| s).collect();
            found.dedup();
        } else {
            found.extend(kept.iter().map(|&(_, o)| o));
            if ids.len() > 1 {
                found.sort_unstable();
                found.dedup();
            }
        }
        if let Some(set) = among {
            retain_sorted(&mut found, set);
        }
        Ok((found, keep.then_some(kept)))
    }
}

/// Whether the subjects of `ids`, objects, are found sooner in one pass over
/// the `pairs` of their predicate, at hand, than by a look-up for each.
fn pass_is_quicker(ids: &[u32], pairs: u64) -> bool {
    pairs / PASSED < (ids.len() as u64).saturating_mul(MEMBER)
        && members::are_quick(ids, usize::try_from(pairs).unwrap_or(0))
}

/// Whether a conjunct with lists in it has a compiled form (see
/// [`Evaluator::term_tests`]), which does not walk them.
fn compiles(e: &Expr) -> bool {
    match e {
        Expr::And(a, b) | Expr::Or(a, b) => compiles(a) && compiles(b),
        Expr::In { list, .. } => list.iter().all(|e| matches!(e, Expr::Const(_))),
        e => listed(e) == 0,
    }
}

/// How many members the `IN` lists of `e` have.
fn listed(e: &Expr) -> u64 {
    match e {
        Expr::In { expr, list, .. } => listed(expr) + list.len() as u64,
        Expr::Not(a) | Expr::Unary(_, a) => listed(a),
        Expr::And(a, b) | Expr::Or(a, b) | Expr::Compare(_, a, b) | Expr::Arith(_, a, b) => {
            listed(a) + listed(b)
        }
        Expr::Builtin(_, args) => args.iter().map(listed).sum(),
        _ => 0,
    }
}

/// How many constants `e` holds where [`Evaluator::equal_ids`] looks them up.
pub(super) fn constants(e: &Expr) -> u64 {
    match e {
        Expr::Const(_) => 1,
        Expr::Compare(_, a, b) | Expr::Or(a, b) => constants(a) + constants(b),
        Expr::In { list, .. } => list.len() as u64,
        Expr::Builtin(_, args) => args.iter().map(constants).sum(),
        _ => 0,
    }
}

/// A key for trying the FILTER conjuncts `tested` over the patterns `plans`.
/// For a `reader` that may stop early the constants do not count: an `EXISTS`
/// asked for each solution has that solution's values in its patterns and
/// conjuncts. A `GRAPH ?g` makes the key for each graph, so a long list is told
/// by its length and its first [`KEY_MEMBERS`]: FILTERs that differ only
/// further on share what was learned of one of them.
fn attempt(plans: &[PatPlan], tested: &[(usize, Vec<&Expr>)], reader: Reader) -> u64 {
    let mut h = FxHasher::default();
    let early = reader.wanted.is_some();
    (early, reader.seeks).hash(&mut h);
    for p in plans {
        for (slot, counts) in [(p.s, !early), (p.p, true), (p.o, !early)] {
            match slot {
                Slot::Const(id) if counts => (0u8, id).hash(&mut h),
                Slot::Const(_) => 1u8.hash(&mut h),
                Slot::Var(v) => (2u8, v).hash(&mut h),
            }
        }
    }
    for (v, tests) in tested {
        (*v, tests.len()).hash(&mut h);
        for test in tests {
            hash_expr(test, !early, &mut h);
        }
    }
    h.finish()
}

/// Hash the structure of a pushed conjunct, with its `constants` or without.
fn hash_expr(e: &Expr, constants: bool, h: &mut FxHasher) {
    std::mem::discriminant(e).hash(h);
    match e {
        Expr::Var(name) => name.hash(h),
        Expr::Const(t) if constants => t.hash(h),
        Expr::Or(a, b) | Expr::And(a, b) => {
            hash_expr(a, constants, h);
            hash_expr(b, constants, h);
        }
        Expr::Not(a) => hash_expr(a, constants, h),
        Expr::Unary(op, a) => {
            std::mem::discriminant(op).hash(h);
            hash_expr(a, constants, h);
        }
        Expr::Compare(op, a, b) => {
            std::mem::discriminant(op).hash(h);
            hash_expr(a, constants, h);
            hash_expr(b, constants, h);
        }
        Expr::Arith(op, a, b) => {
            std::mem::discriminant(op).hash(h);
            hash_expr(a, constants, h);
            hash_expr(b, constants, h);
        }
        Expr::In {
            expr,
            list,
            negated,
        } => {
            negated.hash(h);
            hash_expr(expr, constants, h);
            list.len().hash(h);
            for e in list.iter().take(KEY_MEMBERS) {
                hash_expr(e, constants, h);
            }
        }
        Expr::Builtin(name, args) | Expr::IriCall { iri: name, args } => {
            name.hash(h);
            args.len().hash(h);
            for e in args {
                hash_expr(e, constants, h);
            }
        }
        // (Not pushed, but for a constant left out above.)
        Expr::Const(_)
        | Expr::Exists(..)
        | Expr::Aggregate { .. }
        | Expr::GraphFn { .. }
        | Expr::Pfn { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key of a FILTER takes no longer for a longer list: it is made once
    /// for each named graph.
    #[test]
    fn a_long_list_is_told_by_its_first_members() {
        let key = |n: usize, changed: usize| {
            let member = |i| Term::plain_literal(format!("m{}", if i == changed { n } else { i }));
            let list = Expr::In {
                expr: Box::new(Expr::Var("v".into())),
                list: (0..n).map(|i| Expr::Const(member(i))).collect(),
                negated: false,
            };
            attempt(&[], &[(0, vec![&list])], Reader::default())
        };
        let same = |n: usize, at: usize| key(n, at) == key(n, usize::MAX);
        assert!(!same(5, 0) && !same(5, 4), "every member of a short one");
        assert!(!same(900, 0) && !same(900, KEY_MEMBERS - 1));
        assert!(same(900, KEY_MEMBERS) && same(900, 899));
        assert_ne!(key(900, usize::MAX), key(901, usize::MAX), "the length");
    }
}
