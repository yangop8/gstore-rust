//! One step of a left-deep plan in the materializing executor: every row of
//! the steps before is extended by one triple pattern, in row order.
//!
//! A step looks each row up: the objects of the row's subject under the
//! pattern's predicate, one store call per row. Where the subjects are known
//! and many, the predicate's pair list
//! ([`TripleSource::so_by_p`], ascending by subject, then object) says
//! the same for all of them: the run of a subject in it is that subject's
//! list ([`TripleSource::o_by_sp`]), entry by entry. The rows are taken in
//! the same order either way, so the step gives the same rows in the same
//! order, and the FILTER conjuncts checked after it see the same batches.
//!
//! # When
//!
//! The pattern is `?s <p> ?o` with `?s` bound by the steps before (in every
//! row or in none, as each step binds its pattern's variables) and `?o` free
//! or bound: a bound one is searched for in the subject's run. A list pays most
//! on stores that are out of core or remote; which one this is, the store tells:
//!
//! * [`TripleSource::pair_list_cost`] is above 0: the list has to be read (an
//!   on-disk store, RocksDB, a transaction that changed the predicate). It is
//!   where the look-ups of these rows ([`Evaluator::seeks_cost`]) cost more,
//!   and it costs [`LIST_LIMIT`] at most. Look-ups that cost less
//!   are reported ([`TripleSource::note_lookups`]): a store that keeps lists
//!   may name less for this one then, until the steps of one query after the
//!   other have paid for it, or have a part of it made each time.
//! * It is 0 and the store reads the predicate's index
//!   ([`TripleSource::by_object`]): an on-disk store has the list in its cache.
//!   It is used from [`MIN_ROWS`] rows on, as moving on in it is a few
//!   comparisons.
//! * It is 0 otherwise: the store is in memory, as every named graph is. A
//!   look-up is a search there, too, in an index smaller than the list, so the
//!   list is used from [`MIN_ROWS`] rows on that are not few for it: it has no
//!   more than [`IN_REACH`] pairs for each of them. (Rows that ascend by
//!   subject find the next one close by. Rows in any other order take a search
//!   of the whole list each, which starts with the same pairs every time and
//!   makes no call to the store.)
//! * There is none: the triples lie on shards, and a list is gathered from all
//!   of them. So is the answer to each look-up, over the network a request to
//!   every shard for each row anew. From [`MANY_ROWS`] rows on the length of
//!   the list is asked for, and it is weighed as one that has to be read.
//!
//! The list is held for the time of the step, in place of any pairs of its
//! own: nothing is collected from it, so what a step holds besides its rows is
//! known before it reads. A store that keeps lists decides whether this one is
//! worth the place of others.
//!
//! What a look-up costs depends on the one before it. A subject next to the
//! last one is found a few keys further on in the same page, while one far
//! from it takes a search from the root of the index and, out of core, a page
//! of its own: ten times as long and more ([`NEAR`], [`FAR`]). Where `?o` is
//! bound, too, the look-up is an `exists`, which a store may answer far sooner
//! ([`TripleSource::exists_cost`]: RocksDB, by a bloom filter).
//!
//! # By object
//!
//! Where `?o` is bound and `?s` is free, each row takes the subjects of its
//! object, and a store that hands a predicate's triples out in the order of
//! their objects ([`TripleSource::by_object`]) is walked: from one object to
//! the next one up it goes on from where it is, and needs no list. That is so
//! from [`MANY_ROWS`] rows on, for each row whose object is not before the one
//! of a row above; the others are looked up, and so are all where `?s` has a
//! candidate set, which may be shorter than an object's subjects.
//!
//! # Some thousand rows at a time
//!
//! Where a list would have to be read and the look-ups are cheaper, or are to pay
//! for it first, the subjects of [`BATCH`] rows are looked up in ascending order,
//! each once ([`TripleSource::for_each_pair_of`]): the next one is most often in
//! the page of the last one, or in one close to it, whatever order the rows have
//! them in. The pairs found are a short pair list, from which the rows are
//! extended in their own order. (What the look-ups are taken to cost is still
//! what they cost row by row: a store that keeps lists has the list no later for
//! it.) They are no more than [`MOST_PAIRS`]; the rows of the subjects that
//! exceed them are looked up one by one. So are those of a step that knows `?o`
//! as well, and those over shards and in memory.
//!
//! # Triples that are known
//!
//! The FILTER of a plan may have been turned into sets of values, and those into
//! sets of subjects (`value_sets`). The triples read for that are all of their
//! pattern that a solution can have, a pair list of the ones that pass: the step
//! takes them from there, and asks the store for nothing.
//!
//! The streaming executor (`topk`) goes depth first, one row at a time, and
//! keeps its look-ups; it gives the same sequence.

use std::cell::Cell;
use std::hint::select_unpredictable;
use std::ops::Range;

use super::*;
use crate::store::ByObject;

/// The fewest rows a list is asked for: fewer are looked up before the store
/// has said what the list would cost.
pub(super) const MIN_ROWS: usize = 8;

/// How many pairs of a list in memory may lie between a subject and the next
/// one, on average, for going on to that one to be faster than looking it up.
/// (Measured with ascending subjects: at 130 to 850 it was as fast or faster,
/// at 2,000 a seventh slower. With subjects in no order it was faster all the
/// way up to 500: by a quarter to a third at 100 and less, and by a fifth or, in
/// Materialize mode, as little as 3 % near 500.)
const IN_REACH: usize = 512;

/// What looking up the subject after the last one costs, in the unit of
/// [`TripleSource::pair_list_cost`], and what each further id between the two
/// adds, whose triples lie between theirs.
const NEAR: u64 = 48;
const PER_ID: u64 = 32;

/// What looking up a subject far from the last one costs in that unit. Measured,
/// one took as long as 50 to 100 pairs of a list (at 20 each) on an on-disk
/// store, and several hundred where its page was not in memory; on RocksDB as
/// long as 24 to 56 (at 24).
pub(super) const FAR: u64 = 512;

/// The most a list read for one step may cost. (From an on-disk store about 7
/// million pairs, or 54 MiB. One that others have paid for costs less, but the
/// store has room to keep it then, which is 64 MiB.)
const LIST_LIMIT: u64 = 1 << 27;

/// The fewest rows for which a store over shards is asked how long the list
/// is (a question to every shard, as each look-up is), and for which a walk by
/// object is opened.
const MANY_ROWS: usize = 64;

/// What a pair gathered from shards costs in the unit of
/// [`TripleSource::pair_list_cost`]: it is copied from its shard and sorted.
/// Measured with 2 to 8 shards in one process, where a look-up of a subject far
/// from the last one took as long as 8 to 18 pairs. Over the network it takes
/// much longer; nothing tells the two apart.
const GATHERED_PAIR: u64 = 64;

/// The rows between two polls of the cancel flag where each row is a look-up,
/// and the rows and pairs between two where none is.
const LOOKUP_POLL: usize = 64;
const POLL: usize = 1024;

/// How many rows are looked up at a time, their subjects in ascending order, and
/// the most pairs that are read for them (512 KiB).
const BATCH: usize = 4096;
const MOST_PAIRS: usize = 1 << 16;

/// How many subjects in no order are searched for at once ([`firsts`]).
const GROUP: usize = 32;

/// How far ahead a [`ListCursor`] looks by doubling steps before it searches
/// the whole list.
const STEPS: usize = 32;

/// Whether steps read pair lists, or walk a predicate by object, on this thread
/// ([`step_lists_on_this_thread`]). A test and benchmark hook, not an API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepLists {
    /// Never: each row is looked up.
    Off,
    /// Where that costs less than the look-ups (the default).
    Auto,
    /// Wherever the pattern allows it, on any store, at any cost.
    Always,
    /// Never, but the subjects of many rows are looked up together wherever the
    /// pattern allows it, whatever the store.
    Batches,
}

thread_local! {
    /// See [`step_lists_on_this_thread`].
    static MODE: Cell<StepLists> = const { Cell::new(StepLists::Auto) };
}

/// Set the [`StepLists`] mode of this thread until the returned guard is
/// dropped (the previous mode is then restored). A test hook: the
/// differential tests compare the modes.
#[doc(hidden)]
pub fn step_lists_on_this_thread(mode: StepLists) -> StepListsGuard {
    StepListsGuard {
        previous: MODE.with(|m| m.replace(mode)),
        _not_send: std::marker::PhantomData,
    }
}

/// Restores the previous [`StepLists`] mode of this thread when dropped
/// ([`step_lists_on_this_thread`]). The guard is `!Send`: dropped on another
/// thread it would restore that thread's mode.
#[doc(hidden)]
#[must_use = "the mode is restored when the guard is dropped"]
pub struct StepListsGuard {
    previous: StepLists,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for StepListsGuard {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = MODE.try_with(|m| m.set(previous));
    }
}

/// The conjuncts of a FILTER checked on the rows of a step.
type Checks<'c> = (&'c Schedule<'c>, &'c [usize]);

/// A predicate's pair list, read subject by subject.
struct ListCursor<'l> {
    pairs: &'l [(u32, u32)],
    /// The subject sought last, and its run.
    subject: Option<u32>,
    run: Range<usize>,
    /// The rows whose subjects were searched for together last, and where the
    /// run of each starts; none while the subjects ascend
    /// ([`run_of_row`](Self::run_of_row)).
    group: Range<usize>,
    starts: [usize; GROUP],
}

impl<'l> ListCursor<'l> {
    fn new(pairs: &'l [(u32, u32)]) -> ListCursor<'l> {
        ListCursor {
            pairs,
            subject: None,
            run: 0..0,
            group: 0..0,
            starts: [0; GROUP],
        }
    }

    /// The pairs of subject `s`. The next subject up is close by when the
    /// subjects come in ascending order and there are many of them; any other
    /// one takes a binary search.
    #[inline(always)]
    fn run_of(&mut self, s: u32) -> &'l [(u32, u32)] {
        if self.subject != Some(s) {
            let ahead = self.subject.is_some_and(|last| last < s);
            let near = if ahead { self.near(s) } else { None };
            // (Of the whole list: its first probes are the same pairs each
            // time, which stay in the CPU's caches.)
            let start = near.unwrap_or_else(|| self.pairs.partition_point(|p| p.0 < s));
            self.run = start..candidates::gallop(self.pairs, start, |p| p.0 == s);
            self.subject = Some(s);
        }
        &self.pairs[self.run.clone()]
    }

    /// [`run_of`](Self::run_of) the subject `s` of row `i`, the rows being taken
    /// in their order. From a subject that is before the one above it on, those of
    /// [`GROUP`] rows (`subject_of`) are searched for together, and so on until
    /// they ascend.
    #[inline(always)]
    fn run_of_row(
        &mut self,
        i: usize,
        s: u32,
        subject_of: impl Fn(usize) -> Option<u32>,
    ) -> &'l [(u32, u32)] {
        if self.group.is_empty() && self.subject.is_none_or(|last| last <= s) {
            return self.run_of(s);
        }
        self.run_in_group(i, s, subject_of)
    }

    /// [`run_of_row`](Self::run_of_row) where the subjects do not ascend, or did
    /// not up to this row.
    #[inline(never)]
    fn run_in_group(
        &mut self,
        i: usize,
        s: u32,
        subject_of: impl Fn(usize) -> Option<u32>,
    ) -> &'l [(u32, u32)] {
        if !self.group.contains(&i) {
            let mut subjects = [0; GROUP];
            let (mut n, mut ascend, mut last) = (0, true, self.subject);
            for (subject, s) in subjects.iter_mut().zip((i..).map_while(subject_of)) {
                *subject = s;
                ascend &= last <= Some(s);
                last = Some(s);
                n += 1;
            }
            if ascend {
                self.group = i..i;
                return self.run_of(s);
            }
            self.group = i..i + n;
            firsts(self.pairs, &subjects[..n], &mut self.starts);
        }
        let start = self.starts[i - self.group.start];
        self.run = start..candidates::gallop(self.pairs, start, |p| p.0 == s);
        self.subject = Some(s);
        &self.pairs[self.run.clone()]
    }

    /// The first pair from the current run's end on whose subject is not
    /// before `s`, if a few steps come past it.
    #[inline]
    fn near(&self, s: u32) -> Option<usize> {
        let mut from = self.run.end;
        let mut step = 1;
        while step <= STEPS {
            match self.pairs.get(from + step - 1) {
                Some(p) if p.0 < s => {
                    from += step;
                    step *= 2;
                }
                _ => {
                    let to = (from + step - 1).min(self.pairs.len());
                    return Some(from + self.pairs[from..to].partition_point(|p| p.0 < s));
                }
            }
        }
        None
    }
}

/// The first of `pairs` that is not before each of `subjects`: a binary search
/// for each, all of them at once, so that the memory accesses of one do not wait
/// for those of another. In a list that is not in the CPU's caches nearly every
/// step is one.
fn firsts(pairs: &[(u32, u32)], subjects: &[u32], starts: &mut [usize; GROUP]) {
    let starts = &mut starts[..subjects.len()];
    starts.fill(0);
    let mut left = pairs.len();
    while left > 0 {
        // All before `start` are before the subject, and none from `start + left`
        // on is.
        let half = left.div_ceil(2);
        for (start, &s) in starts.iter_mut().zip(subjects) {
            let next = *start + half;
            // (Without a jump: a CPU that has to guess which way every other step
            // goes takes three times as long, also where all pairs are in its
            // caches.)
            *start = select_unpredictable(pairs[next - 1].0 < s, next, *start);
        }
        left -= half;
    }
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Extend each of `rows` by the pattern `plan`, in their order, and keep
    /// the new rows on which the conjuncts of `checks` hold; `None` once the
    /// query is cancelled. `known`: all triples of the pattern that a solution
    /// can have, if they are ([`EndSets::among`]).
    pub(super) fn extend_rows(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
        known: Option<&[(u32, u32)]>,
        checks: Option<Checks<'_>>,
    ) -> Option<Vec<Binding>> {
        if let Some(pairs) = known.filter(|_| !plain_plans()) {
            if rows
                .first()
                .and_then(|row| slot_known(&plan.s, row))
                .is_some()
            {
                self.bump(|s| s.step_pairs += 1);
                return self.extend_from_list(rows, plan, cands, checks, pairs);
            }
        }
        if let Some(p) = self.list_to_read(rows, plan) {
            self.bump(|s| s.step_lists += 1);
            let mut done = None;
            self.store.with_so_by_p_for_lookups(p, &mut |pairs| {
                done = Some(self.extend_from_list(rows, plan, cands, checks, pairs));
            });
            if let Some(next) = done {
                return next;
            }
        }
        if let Some(walk) = self.walk_by_object(rows, plan, cands) {
            self.bump(|s| s.step_walks += 1);
            return self.extend_by_object(rows, plan, cands, checks, walk);
        }
        if let Some(p) = self.in_batches(rows, plan) {
            self.bump(|s| s.step_batches += 1);
            return self.extend_in_batches(rows, plan, cands, checks, p);
        }
        let mut next = NewRows::new(self, checks);
        let members = Members::default();
        let sets = EndSets::of(plan, cands, || &members).among(known);
        for (i, row) in rows.iter().enumerate() {
            // Once per batch of rows, so one huge step (a cross product)
            // stops too (review robust#5).
            if i % LOOKUP_POLL == LOOKUP_POLL - 1 && self.cancelled() {
                return None;
            }
            self.extend_within(row, plan, &sets, &mut next.rows);
            next.check();
        }
        Some(next.finish())
    }

    /// [`extend_rows`](Self::extend_rows) by `?s <p> ?o`, whose `?s` every row
    /// binds, from the pair list of `<p>`, or from those of its pairs that a
    /// solution can have.
    ///
    /// A subject is not tested against its candidate set again: it passed when
    /// it was bound.
    fn extend_from_list(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
        checks: Option<Checks<'_>>,
        pairs: &[(u32, u32)],
    ) -> Option<Vec<Binding>> {
        let mut next = NewRows::new(self, checks);
        self.extend_from_pairs(rows, plan, cands, pairs, &mut next)?;
        Some(next.finish())
    }

    /// The same for some of the rows of a step, the new ones added to `next`.
    fn extend_from_pairs(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
        pairs: &[(u32, u32)],
        next: &mut NewRows<'_, 'a, '_, S>,
    ) -> Option<()> {
        let objects = slot_candidates(&plan.o, cands);
        let mut cursor = ListCursor::new(pairs);
        // Rows and pairs looked at.
        let (mut seen, mut scanned) = (0usize, 0usize);
        let mut stopped = false;
        let mut poll = || {
            seen += 1;
            stopped = stopped || (seen.is_multiple_of(POLL) && self.cancelled());
            stopped
        };
        let subject_of = |i: usize| rows.get(i).and_then(|row| slot_known(&plan.s, row));
        for (i, row) in rows.iter().enumerate() {
            if poll() {
                return None;
            }
            let Some(s) = slot_known(&plan.s, row) else {
                debug_assert!(false, "a row that does not bind the subject");
                continue;
            };
            let run = cursor.run_of_row(i, s, subject_of);
            let before = next.rows.len();
            match slot_known(&plan.o, row) {
                Some(o) => {
                    let found = run.binary_search_by_key(&o, |p| p.1).is_ok();
                    scanned += usize::from(found);
                    if found && in_candidates(objects, o) {
                        next.rows.push(row.clone());
                    }
                }
                None => {
                    let mut members = objects.map(MergeCursor::new);
                    for &(_, o) in run {
                        if poll() {
                            return None;
                        }
                        scanned += 1;
                        match members.as_mut().map_or(Some(true), |m| m.seek(o)) {
                            Some(true) => {
                                let mut new = row.clone();
                                if unify(&mut new, &plan.o, o) {
                                    next.rows.push(new);
                                }
                            }
                            Some(false) => {}
                            // Past the set's last member.
                            None => break,
                        }
                    }
                }
            }
            self.note_bindings(next.rows.len() - before);
            next.check();
        }
        self.note_scanned(scanned);
        Some(())
    }

    /// The predicate, if the step `plan` of `rows` is to look its rows' subjects
    /// up some thousand at a time (see the module docs).
    fn in_batches(&self, rows: &[Binding], plan: &PatPlan) -> Option<PredId> {
        let (Slot::Var(s), &Slot::Const(p), Slot::Var(o)) = (&plan.s, &plan.p, &plan.o) else {
            return None;
        };
        let first = rows.first()?;
        let bound = first[*s].is_some() && first[*o].is_none();
        let mode = MODE.try_with(Cell::get).unwrap_or(StepLists::Auto);
        if !bound || mode == StepLists::Off || plain_plans() {
            return None;
        }
        let pays = || rows.len() >= MIN_ROWS && self.store.pair_list_cost(p) > Some(0);
        (mode == StepLists::Batches || pays()).then_some(p)
    }

    /// [`extend_rows`](Self::extend_rows) by `?s <p> ?o`, whose `?s` alone every
    /// row binds: the pairs of the subjects of [`BATCH`] rows are read in
    /// ascending order, and the rows are extended from those, in theirs.
    fn extend_in_batches(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
        checks: Option<Checks<'_>>,
        p: PredId,
    ) -> Option<Vec<Binding>> {
        let mut next = NewRows::new(self, checks);
        let mut subjects = Vec::new();
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for rows in rows.chunks(BATCH) {
            subjects.clear();
            subjects.extend(rows.iter().filter_map(|row| slot_known(&plan.s, row)));
            if !subjects.is_sorted() {
                subjects.sort_unstable();
            }
            subjects.dedup();
            pairs.clear();
            let mut stopped = false;
            for some in subjects.chunks(LOOKUP_POLL) {
                if stopped || self.cancelled() {
                    return None;
                }
                let flow = self.store.for_each_pair_of(some, p, &mut |s, o| {
                    pairs.push((s, o));
                    stopped = pairs.len().is_multiple_of(POLL) && self.cancelled();
                    if stopped || pairs.len() == MOST_PAIRS {
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                });
                if flow.is_break() {
                    break;
                }
            }
            if stopped {
                return None;
            }
            if pairs.len() < MOST_PAIRS {
                self.extend_from_pairs(rows, plan, cands, &pairs, &mut next)?;
                continue;
            }
            // Too many: the last subject that was read, and those after it, are
            // looked up row by row.
            let rest = pairs.last().map(|&(s, _)| s);
            let members = Members::default();
            for (i, row) in rows.iter().enumerate() {
                if i % LOOKUP_POLL == LOOKUP_POLL - 1 && self.cancelled() {
                    return None;
                }
                if slot_known(&plan.s, row) < rest {
                    let row = std::slice::from_ref(row);
                    self.extend_from_pairs(row, plan, cands, &pairs, &mut next)?;
                } else {
                    self.extend(row, plan, cands, &members, &mut next.rows);
                    next.check();
                }
            }
        }
        Some(next.finish())
    }

    /// [`extend_rows`](Self::extend_rows) by `?s <p> ?o`, whose `?o` every row
    /// binds and whose `?s` is free and has no candidate set, through `walk`,
    /// the triples of `<p>` by object.
    fn extend_by_object(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
        checks: Option<Checks<'_>>,
        mut walk: Box<dyn ByObject + '_>,
    ) -> Option<Vec<Binding>> {
        let mut next = NewRows::new(self, checks);
        // The object the walk came to last, and its subjects: as many as the
        // new rows of the first row that has it.
        let (mut last, mut subjects) = (None, Vec::new());
        let members = Members::default();
        let mut scanned = 0usize;
        for (i, row) in rows.iter().enumerate() {
            if i % LOOKUP_POLL == LOOKUP_POLL - 1 && self.cancelled() {
                return None;
            }
            let object = slot_known(&plan.o, row);
            let Some(o) = object.filter(|_| object >= last) else {
                // Behind the walk.
                self.extend(row, plan, cands, &members, &mut next.rows);
                next.check();
                continue;
            };
            if object != last {
                last = object;
                subjects.clear();
                let mut from = Some((o, 0));
                while let Some((found, s)) = from.and_then(|from| walk.seek(from)) {
                    if found != o {
                        break;
                    }
                    subjects.push(s);
                    if subjects.len().is_multiple_of(POLL) && self.cancelled() {
                        return None;
                    }
                    from = s.checked_add(1).map(|s| (o, s));
                }
            }
            let before = next.rows.len();
            for (i, &s) in subjects.iter().enumerate() {
                if i % POLL == POLL - 1 && self.cancelled() {
                    return None;
                }
                let mut new = row.clone();
                if unify(&mut new, &plan.s, s) {
                    next.rows.push(new);
                }
            }
            scanned += subjects.len();
            self.note_bindings(next.rows.len() - before);
            next.check();
        }
        self.note_scanned(scanned);
        Some(next.finish())
    }

    /// The triples of the predicate by object, if the step `plan` of `rows` is
    /// to walk through them (see the module docs).
    fn walk_by_object(
        &self,
        rows: &[Binding],
        plan: &PatPlan,
        cands: &Candidates,
    ) -> Option<Box<dyn ByObject + '_>> {
        let (Slot::Var(s), &Slot::Const(p), Slot::Var(o)) = (&plan.s, &plan.p, &plan.o) else {
            return None;
        };
        let few = match MODE.try_with(Cell::get).unwrap_or(StepLists::Auto) {
            StepLists::Off | StepLists::Batches => return None,
            StepLists::Auto => MANY_ROWS,
            StepLists::Always => 1,
        };
        let first = rows.first()?;
        let mirrored = first[*o].is_some() && first[*s].is_none();
        if !mirrored
            || rows.len() < few
            || plain_plans()
            || slot_candidates(&plan.s, cands).is_some()
        {
            return None;
        }
        self.store.by_object(p)
    }

    /// The predicate whose pair list is to be read for the step `plan` of
    /// `rows`; `None`: each row is looked up (see the module docs).
    fn list_to_read(&self, rows: &[Binding], plan: &PatPlan) -> Option<PredId> {
        let (Slot::Var(s), &Slot::Const(p), Slot::Var(o)) = (&plan.s, &plan.p, &plan.o) else {
            return None;
        };
        let mode = MODE.try_with(Cell::get).unwrap_or(StepLists::Auto);
        let first = rows.first()?;
        first[*s]?;
        if matches!(mode, StepLists::Off | StepLists::Batches) || plain_plans() {
            return None;
        }
        if mode == StepLists::Always {
            return Some(p);
        }
        if rows.len() < MIN_ROWS {
            return None;
        }
        let cost = match self.store.pair_list_cost(p) {
            Some(0) => {
                let pairs = self.store.pred_card(p);
                return self.in_reach(p, pairs, rows.len()).then_some(p);
            }
            Some(cost) => cost,
            None if rows.len() < MANY_ROWS => return None,
            None => self.store.count_so_by_p(p).saturating_mul(GATHERED_PAIR),
        };
        let exists = first[*o].and_then(|_| self.store.exists_cost());
        let lookups = match exists {
            Some(each) => each.saturating_mul(rows.len() as u64),
            None => self.seeks_cost(rows.iter().map(|row| row[*s]), cost),
        };
        self.reads_list(p, cost, lookups).then_some(p)
    }

    /// Whether the pair list of `p`, which costs `cost`, is read rather than
    /// looked up in for `lookups`; if not, the store hears of those.
    pub(super) fn reads_list(&self, p: PredId, cost: u64, lookups: u64) -> bool {
        if cost <= lookups.min(LIST_LIMIT) {
            return true;
        }
        self.pay_rent(p, lookups);
        false
    }

    /// The store hears that `cost` is spent on `pred` for want of its list,
    /// unless the query is cancelled: it may do a part of that much work on a
    /// list in return, until it is.
    pub(super) fn pay_rent(&self, pred: PredId, cost: u64) {
        if cost > 0 {
            self.bump(|s| s.list_rent = s.list_rent.saturating_add(cost));
            if !self.cancelled() {
                self.store.note_lookups(pred, cost, &|| self.cancelled());
            }
        }
    }

    /// Whether `subjects` subjects are found faster by going from one to the
    /// next in the list of `p`, with `pairs` entries and at hand, than by a
    /// look-up each: in memory, where a look-up is a search, too, in an index
    /// smaller than the list, only if they are not few for it ([`IN_REACH`]).
    pub(super) fn in_reach(&self, p: PredId, pairs: usize, subjects: usize) -> bool {
        pairs <= subjects.saturating_mul(IN_REACH) || self.store.by_object(p).is_some()
    }

    /// About what looking up `subjects` one after the other costs in the unit
    /// of [`TripleSource::pair_list_cost`]; counted up to `enough` (and no
    /// further once the query is cancelled).
    pub(super) fn seeks_cost(
        &self,
        subjects: impl Iterator<Item = Option<u32>>,
        enough: u64,
    ) -> u64 {
        let mut cost = 0u64;
        let mut last = None;
        for (i, subject) in subjects.enumerate() {
            if cost >= enough || (i % POLL == POLL - 1 && self.cancelled()) {
                break;
            }
            let ids = match (last, subject) {
                (Some(last), Some(s)) if s >= last => u64::from(s - last),
                _ => u64::from(u32::MAX),
            };
            cost += (NEAR + PER_ID * ids.saturating_sub(1)).min(FAR);
            last = subject;
        }
        cost
    }
}

/// The rows a step has made so far, checked against its conjuncts a batch at a
/// time: a stable compaction, so few rows wait unchecked.
struct NewRows<'e, 'a, 'c, S: TripleSource> {
    of: &'e Evaluator<'a, S>,
    checks: Option<Checks<'c>>,
    rows: Vec<Binding>,
    /// The first row not checked yet.
    unchecked: usize,
}

impl<'e, 'a, 'c, S: TripleSource> NewRows<'e, 'a, 'c, S> {
    fn new(of: &'e Evaluator<'a, S>, checks: Option<Checks<'c>>) -> Self {
        NewRows {
            of,
            checks: checks.filter(|(_, which)| !which.is_empty()),
            rows: Vec::new(),
            unchecked: 0,
        }
    }

    /// Check the new rows if they are a batch.
    #[inline]
    fn check(&mut self) {
        if self.checks.is_some() && self.rows.len() - self.unchecked >= filter_push::CHECK_BATCH {
            self.check_all();
        }
    }

    fn check_all(&mut self) {
        if let Some((sched, which)) = self.checks {
            let from = self.unchecked;
            self.of.retain_pushed(&mut self.rows, from, sched, which);
            self.unchecked = self.rows.len();
        }
    }

    /// All rows that passed.
    fn finish(mut self) -> Vec<Binding> {
        self.check_all();
        self.rows
    }
}

#[cfg(test)]
#[path = "list_step_tests.rs"]
mod tests;
