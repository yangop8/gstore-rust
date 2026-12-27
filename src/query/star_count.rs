//! Counts of a subject star as a sum of products of run lengths.
//!
//! A child module of `index_agg`, whose module docs give the rule's place
//! among the others.
//!
//! # The rule
//!
//! `?c <p> ?a . ?c <q> ?b OPTIONAL { ?c <r> ?x }` joins its patterns on `?c`
//! alone, so for one subject the choices of `?a`, `?b` and `?x` are
//! independent: it has `|p| · |q| · max(1, |r|)` solutions, with `|p|` the
//! number of its triples of `<p>`, its *run* in the predicate's pair list
//! ([`TripleSource::with_so_by_p`], ascending by subject). A query whose only
//! results are counts needs those numbers and no solution:
//!
//! * `COUNT(*)`, `COUNT(?c)` and `COUNT(?v)` of a required object: the sum of
//!   the products over the subjects;
//! * `COUNT(?x)` of an `OPTIONAL`'s object: the same sum over the subjects
//!   that have a triple of it (its factor is the run itself there);
//! * `COUNT(DISTINCT ?c)`: the subjects whose product is not 0;
//! * `COUNT(DISTINCT ?v)` of an object: the different values in the runs of
//!   those subjects.
//!
//! **When.** The WHERE clause is one BGP, then any number of `OPTIONAL`s of
//! one triple pattern without a `FILTER`. Every pattern of the BGP has the
//! same variable `?c` as its subject and a constant predicate; its object is
//! a constant or another variable. Patterns that share their object's
//! variable are one factor: the size of the intersection of their runs
//! (`?m :director ?p ; :actor ?p`). An `OPTIONAL` is `{ ?c <r> ?x }` with an
//! `?x` that occurs nowhere else, or one that cannot change a count: all of
//! its variables bound by the BGP, at most one match by the statistics and
//! `?x` not counted, or — when every count is `DISTINCT` — any one whose own
//! variable is not counted. A constant that is not in the dictionary makes
//! every count 0 in the BGP, and an `OPTIONAL` with one matches nothing.
//!
//! Products and sums are checked; a count beyond `i64::MAX` is left to the
//! streamed evaluation.
//!
//! # Lists or lookups
//!
//! The subjects are walked in ascending order, from the candidate set of
//! `?c` or else from the shortest pair list of a required pattern. For each
//! one the other patterns say its run, or, when it has none and their list
//! is at hand, the next subject that has one: the walk goes on there (a
//! *leapfrog*: two predicates whose subjects hardly overlap cost a few
//! binary searches). Each pattern reads its runs in one of three ways:
//!
//! * from its **pair list**, moving forward by galloping. A store that holds
//!   the list lends it for nothing ([`TripleSource::pair_list_cost`] 0): in
//!   memory, or cached;
//! * from an index of the **subjects with their counts**, where the store
//!   has one ([`TripleSource::subject_runs`]) and the objects do not matter:
//!   it, too, says which subject comes next, and nothing is read whole;
//! * by a **lookup** per subject reached: its objects by `o_by_sp`, charged
//!   [`TripleSource::lookup_cost`], or an `exists` per value of a shared
//!   object, charged [`LOOKUP_COST`]. The first pattern asked hears of every
//!   subject of the walk, and the one after it of those the first one has.
//!   Where their number is known beforehand — the walk follows the first
//!   pattern, or a candidate set of the entities with every predicate — a list
//!   is read at once when the lookups would cost more than it. A pattern that hears
//!   only of the subjects the ones before it leave, or of the candidates of
//!   a constant object that have a triple of the first pattern, may hear of
//!   any part of them. Its list is read when its lookups *have* cost as much
//!   and, by the part of the walk they were made in, the rest would cost as
//!   much again: at most about twice the cheaper way whatever the data, and
//!   over evenly spread subjects no more than its lookups would cost.
//!
//! The patterns are asked from the shortest one on, with one exception: those
//! that share their object's variable come first where the shortest of them has
//! not many more triples than the shortest of all ([`NOT_MANY_MORE`]). Few
//! subjects may have an object in common under all of them, and the others hear
//! of these only.
//!
//! What lookups have cost at the end the store hears
//! ([`TripleSource::note_lookups`]), and may name less for the list the next
//! time if it will keep it, or have it made in return: counts that come again
//! and again pay for it once.
//!
//! A list at hand when the star is looked at may be gone when its turn comes:
//! a cache drops lists for the ones read since. It is priced once more then.
//!
//! The lists read this way for one count cost [`LIST_LIMIT`] at most: they
//! are memory, and reads nothing can cancel. One that others have paid for
//! counts at least [`PAIR_ROOM`] a pair. (The list the walk follows is read in
//! any case, when there is no candidate set: evaluating the star starts with it
//! too.)
//!
//! A store that offers neither (a store over shards, which would have to
//! gather the lists) counts the streamed solutions as before.
//!
//! **One shared object.** Where the patterns of the star all have the same
//! object variable and nothing else is joined (`?m :director ?p ; :actor ?p`),
//! its solutions are the triples `(?m, ?p)` that the predicates have in common,
//! and those can be counted in any order. A store that has each predicate in
//! the order of its objects ([`TripleSource::by_object`]) hands them out
//! without reading and sorting a list: the predicates are walked side by side,
//! each one skipping to the triple another one is at. It takes a step for each
//! triple of the shortest predicate and of each other one, or a search for each
//! of the shortest where that is less; what those cost, the store says
//! ([`ByObject`]). The star is counted so when that is not more than what the
//! walk over the subjects would take, whose lists or lookups are known
//! beforehand, and some list is not at hand. Nothing is held here but, for
//! `COUNT(DISTINCT ?m)`, the subjects seen; for `COUNT(DISTINCT ?p)` alone, the
//! rest of an object's triples is skipped once it has one.
//!
//! Where the store hands out many triples at once ([`ByObject::in_blocks`]), two
//! predicates are not walked triple by triple but merged, as two lists are (see
//! below), each time as far as both blocks go. It may keep what it has read for
//! that ([`BlocksByObject::end`]): the next count finds it in memory, and is
//! charged a merge in memory where that is all it needs, however far the triples
//! would lie apart in the store ([`ByObject::at_hand`]). Where one
//! triple of an object is as good as all, and the predicates have many in common
//! for each, the walk skips the rest of an object within the blocks; and it does
//! without them, to skip whole leaves, where an object has some hundred. Once both
//! predicates are in memory nothing is saved by their pair lists, as a rule: those
//! are as long. But where the subjects in common are neighbours a merge of the
//! lists goes through a part of them only (`Spread`); then the store hears how
//! much less that is.
//!
//! The walk ends where one of the predicates does. Two whose objects lie apart
//! — one points to literals, the other to entities — are at the end after a few
//! searches, however many triples they have and however many subjects in common.
//! So where the subjects are walked all the same, a store that has the
//! predicates by object may try that first, for at most a [`PROBE_SHARE`]th of
//! what the other way costs, and never more than [`PROBE_LIMIT`]; a merge of
//! the lists (next paragraph) tries it when it did not end soon itself.
//!
//! **Two lists at hand.** The pair lists of two predicates that a store holds
//! ([`TripleSource::with_pairs_at_hand`]) are merged as a whole
//! (`pair_merge::common_pairs`), which takes a few instructions for a pair, and
//! by far fewer than that where one list has nothing for long: the pairs they
//! have in common are the solutions. (A walk goes over them subject by subject,
//! and has to guess at each one which list goes on.) Where a small candidate set
//! is to be hoped for, see below, that waits for it: few candidates are sooner
//! looked up in both lists, many are not.
//!
//! The walk goes through every triple, also where hardly a subject has all of
//! the predicates; the candidate set (below) tells that sooner, but is not made
//! for a walk that needs none. So a few subjects of the shortest predicate are
//! looked up in the others first ([`SAMPLES`]): with none that has them all, the
//! star is counted as one that has no shared object, and walked by object, or
//! tried so, only where the candidates turn out to be many.
//!
//! **Candidate sets.** The star's BGP is prepared as for its evaluation
//! (`prepare_bgp`) where that may spare more than it costs: the VS-tree gives
//! the entities with every predicate of the star, and few of them cost few
//! lookups, and no list. That is so where a list has to be read first, and
//! where some predicate has few enough subjects for an in-memory tree to be
//! walked for them (`vs_policy::SEED_LIMIT`). Else, with the runs of all
//! required patterns at hand and no small seed to hope for, only the constant
//! objects are turned into a candidate set.
//!
//! The preparation has a second effect: the plan chosen for a BGP is kept,
//! and a later BGP of the same patterns in the same query takes it, even one
//! whose own candidate sets — cut by a `FILTER` — would have led to another
//! plan, and so to other solutions first. So a star counted without it is
//! noted (the evaluator's `unplanned`), and planned when a BGP of the same
//! patterns turns up: every plan, and with it the order of every query, is
//! the one it was.

use std::cmp::Ordering;
use std::ops::Range;

use super::super::aggregate::IdSet;
use super::candidates::gallop;
use super::*;
use crate::query::pair_merge::{common_pairs, common_pairs_in, MergeWork};
use crate::store::{BlocksByObject, ByObject, PartByObject, SubjectRuns};

/// Predicates walked in the order of their objects.
type Walks<'a> = Vec<Box<dyn ByObject + 'a>>;

/// The most the lists read in place of lookups may cost together. (From an
/// on-disk store about 7 million pairs, or 54 MiB.)
const LIST_LIMIT: u64 = 1 << 27;

/// The least that a pair of a list that has to be read counts against
/// [`LIST_LIMIT`]: its bytes. What the store names for a list may be next to
/// nothing ([`TripleSource::note_lookups`]), and each of several such lists would
/// fit in where the store keeps them, but not all.
const PAIR_ROOM: u64 = 8;

/// The most patterns of a star this counts: a list is lent inside a call of
/// the store, so each one is a level of the stack.
const MAX_PATTERNS: usize = 64;

/// Patterns that share their object's variable are asked first when the shortest
/// of them has at most one in so many triples more than the shortest of all: so
/// little more is walked if they thin nothing out.
const NOT_MANY_MORE: u64 = 4;

/// What it takes to go to a candidate in two pair lists at hand, in steps of a merge
/// of the two. (Measured where nearly all subjects are candidates; where few are, each
/// is further from the last one, and takes longer.)
const CANDIDATE_COST: u64 = 16;

/// How many subjects of the shortest predicate are looked up in the others
/// before a walk by object, at most, and one for how many of its triples: where
/// one in ten has them all, some of 32 have in 97 of 100 cases.
const SAMPLES: u64 = 32;
const TRIPLES_PER_SAMPLE: u64 = 256;

/// A walk by object that is only tried ends after the steps that a
/// `PROBE_SHARE`th of the other way's cost pays as searches, and at this cost
/// in any case: 32 searches of the on-disk store's index, 8 of RocksDB's. (Two
/// predicates whose objects lie apart are at the end after 2 to 4. The limit is
/// what keeps the trial small beside lists in a cache: they cost far less than
/// their price then. Measured, 256 searches took 80 us, half as long as such a
/// count of 6,000 subjects took in all.)
const PROBE_SHARE: u64 = 10;
const PROBE_LIMIT: u64 = 1 << 11;
/// About as many triples as a leaf of an index holds. Those a walk needs are
/// searched for one by one where so many lie between them; and an object that has
/// more of them on average is one whose rest a walk that needs only one of each
/// had better skip.
const LEAF: u64 = 256;
/// Where one triple of an object is as good as all: the most triples of each walk
/// that are merged at once, how many of both it takes to decide how to go on, and
/// how many they have to have in common for each object to skip to the next one.
/// That goes on as long as a step comes past [`SKIPPED`] triples, else merging them
/// takes less time: measured, where the CPU cannot foresee how far a step goes one
/// took 20 ns, and merging a triple 1.2 to 1.5.
const ROUND: usize = 1 << 15;
const DECIDED_BY: usize = 1 << 12;
const MANY_IN_COMMON: u64 = 8;
const SKIPPED: usize = 14;
/// Two walks in blocks go on from triple to triple once so many blocks in a row
/// had no more triples next to each other than so many each on average: what a
/// block costs beside its triples is a fifth of a search.
const LONELY_ROUNDS: usize = 64;
const LONELY: usize = 2;
/// What an id costs that goes into a set, in the unit of
/// [`TripleSource::pair_list_cost`], as a step of a merge costs one.
const SET_COST: u64 = 1;
/// How many subjects of a predicate [`Spread`] looks at in all, and in one block.
const SPREAD: usize = 1024;
const SPREAD_OF_BLOCK: usize = 64;
/// The runs a merge hands out before the walk by object is tried: up to a
/// thousand leaps, or sixteen thousand steps, which take less time than that.
const BEFORE_PROBE: usize = 16;

/// How a count of the query is read off the star.
#[derive(Clone, Copy)]
enum StarCount {
    /// 0: a variable nothing binds.
    Zero,
    /// The solutions.
    Solutions,
    /// The solutions in which the `OPTIONAL` of this factor matched.
    Matched(usize),
    /// The different subjects.
    Subjects,
    /// The different objects of this factor.
    Objects(usize),
}

/// The patterns that share one object variable.
struct Factor {
    /// The variable's column.
    object: usize,
    /// Their predicates: one for an `OPTIONAL`.
    preds: Vec<PredId>,
    optional: bool,
    /// Whether its different objects are counted.
    distinct: bool,
}

/// A star whose solutions can be counted (see the module docs).
struct Star<'q> {
    /// The column of the common subject.
    subject: usize,
    bgp: &'q [TriplePattern],
    /// The compiled `bgp`.
    plans: Vec<PatPlan>,
    /// Whether some pattern of `bgp` has a constant object.
    anchored: bool,
    /// The patterns with a variable object, required ones first.
    factors: Vec<Factor>,
    counts: Vec<StarCount>,
}

impl Star<'_> {
    /// Whether the different subjects are counted.
    fn counts_subjects(&self) -> bool {
        let is_it = |c: &StarCount| matches!(c, StarCount::Subjects);
        self.counts.iter().any(is_it)
    }

    /// Whether the different objects are.
    fn counts_objects(&self) -> bool {
        let is_it = |c: &StarCount| matches!(c, StarCount::Objects(..));
        self.counts.iter().any(is_it)
    }

    /// Whether only the different objects are: one triple of an object is as good
    /// as all of them.
    fn first_only(&self) -> bool {
        let is_solution = |c: &StarCount| matches!(c, StarCount::Solutions);
        !self.counts_subjects() && !self.counts.iter().any(is_solution)
    }

    /// The counts asked for, of a star whose patterns have one object variable
    /// in common and nothing else.
    fn shared_counts(&self, solutions: u64, subjects: u64, objects: u64) -> Vec<u64> {
        let count = |c: &StarCount| match c {
            // (No pattern of such a star is an OPTIONAL.)
            StarCount::Zero | StarCount::Matched(_) => 0,
            StarCount::Solutions => solutions,
            StarCount::Subjects => subjects,
            StarCount::Objects(_) => objects,
        };
        self.counts.iter().map(count).collect()
    }
}

/// What a walk of such a star has counted, and where it goes on.
#[derive(Default)]
struct SharedCount {
    solutions: u64,
    objects: u64,
    subjects: u64,
    /// The subjects so far, where they are counted, and the last object.
    seen: IdSet,
    last: Option<u32>,
    /// The first triple, `(object, subject)`, that may be a solution besides.
    from: (u32, u32),
}

impl SharedCount {
    /// A solution with the object `o`, which come in order.
    fn note_object(&mut self, o: u32) {
        self.objects += u64::from(self.last != Some(o));
        self.last = Some(o);
    }

    /// The triples `pairs` are solutions; the subjects count if they are to be
    /// `distinct`.
    fn note(&mut self, pairs: &[(u32, u32)], distinct: bool) {
        let (Some(first), Some(end)) = (pairs.first(), pairs.last()) else {
            return;
        };
        self.solutions += pairs.len() as u64;
        // (Without a branch: a third of the time of a merge went into this.)
        let others = pairs.windows(2).map(|w| u64::from(w[0].0 != w[1].0));
        self.note_object(first.0);
        self.objects += others.sum::<u64>();
        self.last = Some(end.0);
        if distinct {
            let new = |p: &(u32, u32)| u64::from(self.seen.insert(p.1));
            self.subjects += pairs.iter().map(new).sum::<u64>();
        }
    }

    fn of(&self, star: &Star<'_>) -> Vec<u64> {
        star.shared_counts(self.solutions, self.subjects, self.objects)
    }
}

impl Factor {
    fn new(object: usize, optional: bool) -> Factor {
        Factor {
            object,
            preds: Vec::new(),
            optional,
            distinct: false,
        }
    }
}

/// How a pattern's runs are read.
enum Access<'l> {
    /// From the index of the predicate's subjects.
    Index(Box<dyn SubjectRuns + 'l>),
    /// From its pair list; `run` is the last run found.
    List {
        pairs: &'l [(u32, u32)],
        run: Range<usize>,
    },
    /// Subject by subject; `spent` is what the lookups have cost, `each` what
    /// one does. The list may become due when they cost more than `budget`.
    Lookup { spent: u64, budget: u64, each: u64 },
}

impl Access<'_> {
    /// Lookups that cost `each` in place of a list that costs `list`, when
    /// `asked` subjects are known to be looked up: the list is due at the first
    /// of them where they would cost as much, else when they have.
    fn lookups(asked: u64, each: u64, list: u64) -> Self {
        let at_once = asked.saturating_mul(each) >= list;
        Access::Lookup {
            spent: 0,
            each,
            budget: if at_once { 0 } else { list },
        }
    }
}

/// One predicate of a factor while the star is counted.
struct Arm<'l> {
    pred: PredId,
    /// What the predicate's list costs.
    cost: u64,
    /// How many subjects it will be asked about, as far as is known, and what
    /// one lookup costs: of a subject's objects for the first predicate of a
    /// factor, of a triple with one of them for the others.
    asked: u64,
    each: u64,
    access: Access<'l>,
}

/// What a factor has for a subject.
enum Runs {
    /// This many of its triples (of their values), at least one.
    Some(u64),
    /// Nothing, and neither has any subject before this one (`None`: nor any
    /// later one).
    Missing(Option<u32>),
    /// Not known yet: the list of this arm has to be read first.
    Due(usize),
}

/// The state of a count.
struct Tally<'s> {
    star: &'s Star<'s>,
    /// The factors in the order they are asked in.
    order: Vec<usize>,
    /// Per factor its arms.
    arms: Vec<Range<usize>>,
    /// The candidate set of the subject (sorted), and the walk's position in
    /// it. Without one the walk follows the first arm.
    candidates: Option<Arc<Vec<u32>>>,
    at: usize,
    /// The walk goes on at the first subject from here on.
    from: u32,
    /// The subjects the walk came to, and about how many it may come to.
    visited: u64,
    to_visit: u64,
    subjects: u64,
    solutions: u64,
    /// Per factor: its count for the current subject; the current subject's
    /// values, where no list has them in one piece; the solutions in which it
    /// matched; and its different objects.
    now: Vec<u64>,
    values: Vec<Vec<u32>>,
    matched: Vec<u64>,
    objects: Vec<IdSet>,
    different: Vec<u64>,
    /// Loop iterations, for the polls of the cancel flag.
    steps: usize,
    cancelled: bool,
    /// The number of solutions is too large.
    overflow: bool,
    /// What the lists that are still to be read may cost.
    room: u64,
    lookups: u64,
    lists: u64,
}

/// The run of subject `c` in the list `pairs`, from the last `run` on.
#[inline]
fn seek(pairs: &[(u32, u32)], run: &mut Range<usize>, c: u32) -> Runs {
    run.start = gallop(pairs, run.start, |p| p.0 < c);
    match pairs.get(run.start) {
        Some(p) if p.0 == c => {
            run.end = gallop(pairs, run.start, |p| p.0 == c);
            Runs::Some(run.len() as u64)
        }
        next => Runs::Missing(next.map(|p| p.0)),
    }
}

/// Move `i` and `j` on to the first subject that the lists `a` and `b` both
/// have, by `most` steps at most; how many it took. No subject passed over is
/// in both lists.
#[inline]
fn leap(a: &[(u32, u32)], i: &mut usize, b: &[(u32, u32)], j: &mut usize, most: usize) -> usize {
    for steps in 0..most {
        let (Some(x), Some(y)) = (a.get(*i), b.get(*j)) else {
            return steps;
        };
        match x.0.cmp(&y.0) {
            Ordering::Less => *i = gallop(a, *i + 1, |p| p.0 < y.0),
            Ordering::Greater => *j = gallop(b, *j + 1, |p| p.0 < x.0),
            Ordering::Equal => return steps,
        }
    }
    most
}

/// Charge lookups that cost `step`, or refuse them (`false`) when reading the
/// list is the better way to go on: they would go beyond the `budget`, which
/// is what the list costs, and either cost more than it at once, or did so
/// up to here — `done` of the walk — that the part `left` will, too.
#[inline]
fn charge(spent: &mut u64, budget: u64, step: u64, (done, left): (u64, u64)) -> bool {
    let after = spent.saturating_add(step);
    if after > budget {
        let ahead = u128::from(*spent) * u128::from(left);
        if step >= budget || ahead >= u128::from(budget) * u128::from(done) {
            return false;
        }
    }
    *spent = after;
    true
}

/// What the store offers for one predicate.
struct Offer<'s> {
    pred: PredId,
    triples: u64,
    /// Its subjects with their counts, where that is enough.
    index: Option<Box<dyn SubjectRuns + 's>>,
    /// What it takes to have its runs at hand.
    cost: u64,
}

/// A predicate of one shared object: its triples, what its pair list costs,
/// and what a step and a search in the order of its objects do.
struct Walked {
    pred: PredId,
    triples: u64,
    list: u64,
    step: u64,
    seek: u64,
    /// What of them is in memory in that order.
    part: Option<PartByObject>,
}

impl Walked {
    /// What it costs to go to so many triples one by one: by searches, or, where
    /// these are close to each other, from one triple to the next.
    fn stepped(&self, steps: usize) -> u64 {
        let walked = self.triples.saturating_mul(self.step);
        walked.min((steps as u64).saturating_mul(self.seek))
    }
}

/// What a merge of two predicates by object costs if it will find all it asks for
/// in memory: it asks for the first one from its start on, for the other one from
/// there on, and for no more once one is at its end.
fn merged_in_memory(preds: &[Walked]) -> Option<u64> {
    let [a, b] = preds else {
        return None;
    };
    let (a, b) = (a.part?, b.part?);
    let starts = a.from == (0, 0) && b.from <= a.first;
    let ends = match a.to_end {
        true => b.to_end || b.last >= a.last,
        false => b.to_end && b.last < a.last,
    };
    (starts && ends).then(|| MergeWork::expected(a.triples, b.triples).cost())
}

/// Whether walking `preds`, the shortest first, in the order of their objects
/// costs no more than walking their subjects, of which `candidates` may be
/// known, at `lookup` for the objects of one. (Not when every list is at hand.)
fn walk_pays(preds: &[Walked], candidates: Option<u64>, lookup: u64) -> bool {
    let [first, rest @ ..] = preds else {
        return false;
    };
    let by_object = rest
        .iter()
        .map(|p| {
            let (steps, seeks) = (p.triples.saturating_mul(p.step), p.seek);
            steps.min(first.triples.saturating_mul(seeks))
        })
        .fold(
            first.triples.saturating_mul(first.step),
            u64::saturating_add,
        );
    let by_object = merged_in_memory(preds).unwrap_or(by_object);
    preds.iter().any(|p| p.list > 0) && by_object <= by_subject(preds, candidates, lookup)
}

/// Whether a merge of two pair lists at hand, so many `triples` long, takes no longer
/// than going to each of the `candidates` in both; all subjects are, if none are known.
fn merge_pays(triples: (u64, u64), candidates: Option<u64>) -> bool {
    let merge = MergeWork::expected(triples.0, triples.1).cost();
    candidates.is_none_or(|n| merge <= n.saturating_mul(CANDIDATE_COST))
}

/// What walking the subjects of `preds` costs, the shortest first, of which
/// `candidates` may be known: the lists or the lookups, at `lookup` for the
/// objects of one subject.
fn by_subject(preds: &[Walked], candidates: Option<u64>, lookup: u64) -> u64 {
    let [first, rest @ ..] = preds else {
        return 0;
    };
    let asked = candidates.unwrap_or(first.triples);
    let start = candidates
        .map_or(u64::MAX, |n| n.saturating_mul(lookup))
        .min(first.list);
    rest.iter()
        .map(|p| p.list.min(asked.saturating_mul(LOOKUP_COST)))
        .fold(start, u64::saturating_add)
}

/// Where the subjects lie of two predicates that are merged by object: samples of
/// each, and the range of those in common.
struct Spread {
    of_a: Vec<u32>,
    of_b: Vec<u32>,
    low: u32,
    high: u32,
}

impl Spread {
    fn new() -> Spread {
        Spread {
            of_a: Vec::new(),
            of_b: Vec::new(),
            low: u32::MAX,
            high: 0,
        }
    }

    /// Take samples of the triples `a` and `b`, `(object, subject)`, that are
    /// merged next.
    fn sample(&mut self, a: &[(u32, u32)], b: &[(u32, u32)]) {
        for (samples, pairs) in [(&mut self.of_a, a), (&mut self.of_b, b)] {
            if samples.len() < SPREAD {
                let each = pairs.len().div_ceil(SPREAD_OF_BLOCK).max(1);
                samples.extend(pairs.iter().step_by(each).map(|p| p.1));
            }
        }
    }

    /// The triples `pairs` are in common. (Some of them say as much as all.)
    fn found(&mut self, pairs: &[(u32, u32)]) {
        let each = pairs.len().div_ceil(SPREAD_OF_BLOCK).max(1);
        for &(_, s) in pairs.iter().step_by(each) {
            (self.low, self.high) = (self.low.min(s), self.high.max(s));
        }
    }

    /// About what a merge of the lists of the two, which have so many pairs, has to
    /// do: it goes from the first subject that both lists reach to the last one,
    /// however few of those between they have in common. The samples may miss the
    /// ends of that, but those in common are part of it.
    fn merged_by_subject(&self, a: u64, b: u64) -> MergeWork {
        let ends = |samples: &[u32]| {
            let (low, high) = (samples.iter().min(), samples.iter().max());
            (low.map_or(u32::MAX, |&s| s), high.map_or(0, |&s| s))
        };
        let (of_a, of_b) = (ends(&self.of_a), ends(&self.of_b));
        let low = self.low.min(of_a.0.max(of_b.0));
        let high = self.high.max(of_a.1.min(of_b.1));
        let share = |samples: &[u32], pairs: u64| {
            let n = samples.iter().filter(|s| (low..=high).contains(s)).count();
            (pairs as f64 * n as f64 / samples.len().max(1) as f64) as u64
        };
        MergeWork::expected(share(&self.of_a, a), share(&self.of_b, b))
    }
}

/// Hand the first triple of each object that `a` and `b`, triples in the order of
/// their objects, have in common to `found`, and skip the rest of the object. How
/// many steps that took. (After a cancel it ends, whatever was found.)
fn objects_in_common(
    a: &[(u32, u32)],
    b: &[(u32, u32)],
    cancelled: &dyn Fn() -> bool,
    found: &mut dyn FnMut((u32, u32)),
) -> usize {
    let (mut i, mut j, mut steps) = (0, 0, 0);
    while let (Some(&p), Some(&q)) = (a.get(i), b.get(j)) {
        steps += 1;
        if steps % POLL == 0 && cancelled() {
            break;
        }
        match p.cmp(&q) {
            Ordering::Less => i = gallop(a, i + 1, |&p| p < q),
            Ordering::Greater => j = gallop(b, j + 1, |&q| q < p),
            Ordering::Equal => {
                found(p);
                i = gallop(a, i + 1, |&(o, _)| o == p.0);
                j = gallop(b, j + 1, |&(o, _)| o == p.0);
            }
        }
    }
    steps
}

/// How many steps a walk of `preds` by object may take to see whether it ends
/// at once, before another way that costs `cost`.
fn probe_steps(preds: &[Walked], cost: u64) -> usize {
    let search = preds.iter().map(|p| p.seek).max().unwrap_or(0).max(1);
    ((cost / PROBE_SHARE).min(PROBE_LIMIT) / search) as usize
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// Every count of `items` over the solutions of `pattern`, a star of
    /// patterns around one subject variable, from the runs of its predicates
    /// (see the module docs); `None` when the solutions have to be streamed.
    /// After a cancel the numbers mean nothing.
    pub(in super::super) fn star_counts(
        &self,
        items: &[CountItem],
        pattern: &GraphPattern,
        layout: &VarLayout,
    ) -> Option<Vec<u64>> {
        let mut optionals = Vec::new();
        let mut required = pattern;
        while let GraphPattern::LeftJoin(left, right, filters) = required {
            match &**right {
                GraphPattern::Bgp(tps) if tps.len() == 1 && filters.is_empty() => {
                    optionals.push(&tps[0]);
                }
                _ => return None,
            }
            required = left;
        }
        let GraphPattern::Bgp(bgp) = required else {
            return None;
        };
        if !(2..=MAX_PATTERNS).contains(&(bgp.len() + optionals.len())) {
            return None;
        }
        let star = self.star(items, required, bgp, &optionals, layout)?;
        let counts = match star {
            Some(star) if star.counts.iter().all(|c| matches!(c, StarCount::Zero)) => {
                self.note_unplanned(star.bgp, &star.plans, layout);
                vec![0; items.len()]
            }
            Some(star) => self.count_star(&star, layout)?,
            // A BGP without a solution.
            None => vec![0; items.len()],
        };
        self.bump(|s| s.star_counts += 1);
        Some(counts)
    }

    /// The star `bgp` (as a pattern: `required`) with its `optionals`, and
    /// how `items` are read off it. `None` when the rule does not take it;
    /// `Some(None)` when a constant of `bgp` is not in the dictionary, so
    /// there is no solution.
    fn star<'q>(
        &self,
        items: &[CountItem],
        required: &GraphPattern,
        bgp: &'q [TriplePattern],
        optionals: &[&TriplePattern],
        layout: &VarLayout,
    ) -> Option<Option<Star<'q>>> {
        // The query first: nothing is looked up for one that is no star.
        if !layout.pred_alias.is_empty() {
            return None;
        }
        let subject = bgp.first()?.subject.as_var()?;
        let mut anchored = false;
        let mut factors: Vec<Factor> = Vec::new();
        for tp in bgp {
            if tp.subject.as_var() != Some(subject) || tp.predicate.as_var().is_some() {
                return None;
            }
            match tp.object.as_var() {
                None => anchored = true,
                Some(v) if v == subject => return None,
                Some(v) => {
                    let object = *layout.index.get(v)?;
                    if !factors.iter().any(|f| f.object == object) {
                        factors.push(Factor::new(object, false));
                    }
                }
            }
        }
        // The OPTIONALs with a variable of their own: the pattern, the
        // variable's column, and whether it is the object. (The others match
        // once or not at all.)
        let mut own = Vec::new();
        for tp in optionals {
            if tp.predicate.as_var().is_some() {
                return None;
            }
            let end = |t| End::of(t, required, layout);
            let (free, is_object) = match (end(&tp.subject)?, end(&tp.object)?) {
                (End::Constant | End::Given, End::Constant | End::Given) => continue,
                (End::Given, End::Free(v)) => (v, true),
                (End::Free(v), End::Given) => (v, false),
                _ => return None,
            };
            let names = |t: &PatternTerm| t.as_var() == Some(free);
            let mut of_free = optionals
                .iter()
                .filter(|o| names(&o.subject) || names(&o.object));
            if of_free.nth(1).is_some() {
                return None;
            }
            own.push((*tp, *layout.index.get(free)?, is_object));
        }

        let mut plans = Vec::with_capacity(bgp.len());
        for tp in bgp {
            let Some(plan) = self.compile_pattern(tp, layout) else {
                return Some(None);
            };
            if let (Slot::Const(p), Slot::Var(object)) = (plan.p, plan.o) {
                let f = factors.iter_mut().find(|f| f.object == object)?;
                // A pattern that is there twice adds nothing.
                if !f.preds.contains(&p) {
                    f.preds.push(p);
                }
            }
            plans.push(plan);
        }
        let mut unmatched = Vec::new();
        for (tp, object, is_object) in own {
            let Some(p) = self.pred_id_of(&tp.predicate) else {
                unmatched.push(object);
                continue;
            };
            if !counts_column(items, object)
                && (!counts_solutions(items) || self.matches_at_most_once(p, is_object))
            {
                continue;
            }
            if !is_object || tp.subject.as_var() != Some(subject) {
                return None;
            }
            let mut f = Factor::new(object, true);
            f.preds.push(p);
            factors.push(f);
        }

        let center = *layout.index.get(subject)?;
        let counts = items
            .iter()
            .map(|item| {
                let CountItem::Var { col, distinct } = *item else {
                    return Some(StarCount::Solutions);
                };
                let Some(col) = col.filter(|col| !unmatched.contains(col)) else {
                    return Some(StarCount::Zero);
                };
                if col == center {
                    return Some(if distinct {
                        StarCount::Subjects
                    } else {
                        StarCount::Solutions
                    });
                }
                let f = factors.iter().position(|f| f.object == col)?;
                factors[f].distinct |= distinct;
                Some(match (distinct, factors[f].optional) {
                    (true, _) => StarCount::Objects(f),
                    (false, true) => StarCount::Matched(f),
                    (false, false) => StarCount::Solutions,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Some(Star {
            subject: center,
            bgp,
            plans,
            anchored,
            factors,
            counts,
        }))
    }

    /// The counts of `star`; `None` when the store does not offer the runs of
    /// a predicate, or there are too many solutions.
    fn count_star(&self, star: &Star<'_>, layout: &VarLayout) -> Option<Vec<u64>> {
        // Per factor its predicates, the shortest first; the required factors
        // before the OPTIONALs, the one with the shortest predicate first, or
        // one of a shared object that is hardly longer.
        let mut factors: Vec<(usize, Vec<Offer<'_>>)> = Vec::new();
        for (f, factor) in star.factors.iter().enumerate() {
            let only_counted = factor.preds.len() == 1 && !factor.distinct;
            let mut offers = Vec::with_capacity(factor.preds.len());
            for &pred in &factor.preds {
                let cost = self.store.pair_list_cost(pred);
                let index = (only_counted && cost != Some(0))
                    .then(|| self.store.subject_runs(pred))
                    .flatten();
                offers.push(Offer {
                    pred,
                    triples: self.store.count_so_by_p(pred),
                    cost: if index.is_some() { 0 } else { cost? },
                    index,
                });
            }
            offers.sort_unstable_by_key(|o| (o.triples, o.cost, o.pred));
            factors.push((f, offers));
        }
        factors.sort_by_key(|(f, offers)| {
            let shortest = &offers[0];
            let optional = star.factors[*f].optional;
            (optional, shortest.triples, shortest.cost, shortest.pred)
        });
        let least = factors.first().map_or(0, |(_, offers)| offers[0].triples);
        let near = least.saturating_add(least / NOT_MANY_MORE);
        let shared_first = factors.iter().position(|(f, offers)| {
            offers.len() > 1 && !star.factors[*f].optional && offers[0].triples <= near
        });
        if let Some(at) = shared_first {
            factors[..=at].rotate_right(1);
        }

        // The number of subjects of a predicate, if the store can tell; at
        // most the number of its triples.
        let known_subjects = |offer: &Offer<'_>| {
            let stat = DistinctStat::SubjectsOf(offer.pred);
            self.stats_are_cheap(&[stat])
                .then(|| self.distinct_stat(stat).min(offer.triples))
        };
        let subjects_of = |offer: &Offer<'_>| known_subjects(offer).unwrap_or(offer.triples);
        let required = || {
            let factors = factors.iter();
            let required = factors.filter(|(f, _)| !star.factors[*f].optional);
            required.flat_map(|(_, offers)| offers)
        };
        // Where the VS-tree is asked for the entities with every predicate,
        // they may be far fewer than the subjects of the rarest one.
        let seeded = self.vstree.is_some()
            && required()
                .map(subjects_of)
                .min()
                .is_some_and(|n| n <= vs_policy::seed_limit());
        let at_hand = !seeded && required().all(|o| o.cost == 0);
        // The predicates of the one shared object, if the star is no more.
        let shared = match &factors[..] {
            [(f, offers)] if offers.len() > 1 && !star.factors[*f].optional && !star.anchored => {
                &offers[..]
            }
            _ => &[],
        };
        let lists_at_hand = shared.iter().all(|o| o.cost == 0);
        if let ([a, b], true, false) = (shared, lists_at_hand, seeded) {
            if let Some(counts) = self.count_merged(star, a, b) {
                self.note_unplanned(star.bgp, &star.plans, layout);
                return Some(counts);
            }
        }
        // By object, where the store has them so and may have to read a list
        // otherwise.
        let mut by_object = (!lists_at_hand)
            .then(|| self.by_shared_object(shared))
            .flatten();
        let mut probed = false;
        let lookup = self.store.lookup_cost();
        let mut walk = |candidates: Option<u64>| {
            let (preds, walks) = by_object.as_mut()?;
            if candidates.is_none() && !self.subjects_meet(preds) {
                return None;
            }
            if walk_pays(preds, candidates, lookup) {
                if probed {
                    // They only go forward.
                    (*preds, *walks) = self.by_shared_object(shared)?;
                }
                return self.count_shared(star, (preds, walks), usize::MAX);
            }
            if std::mem::replace(&mut probed, true) {
                return None;
            }
            let steps = probe_steps(preds, by_subject(preds, candidates, lookup));
            self.count_shared(star, (preds, walks), steps)
        };
        if !seeded {
            if let Some(counts) = walk(None) {
                self.note_unplanned(star.bgp, &star.plans, layout);
                return Some(counts);
            }
        }
        let candidates = if at_hand {
            self.note_unplanned(star.bgp, &star.plans, layout);
            star.anchored.then(|| {
                let counts = CountMemo::new(self.store);
                let note = &mut |edge, len| counts.note(edge, len);
                candidates::generate_noting(&star.plans, &counts, note)
                    .remove(&star.subject)
                    .unwrap_or_default()
            })
        } else {
            match self.prepare_bgp(star.bgp, layout, &HashMap::new()) {
                PreparedBgp::Plan(mut p) => p.cands.remove(&star.subject),
                _ => return None,
            }
        };

        if star.anchored && candidates.is_none() {
            return None;
        }
        // (Without candidates the answer above stands.)
        if seeded || candidates.is_some() {
            let known = candidates.as_ref().map(|set| set.len() as u64);
            if let ([a, b], true) = (shared, lists_at_hand) {
                if merge_pays((a.triples, b.triples), known) {
                    if let Some(counts) = self.count_merged(star, a, b) {
                        return Some(counts);
                    }
                }
            }
            if let Some(counts) = walk(known) {
                return Some(counts);
            }
        }

        // The walk asks arm 0 about every candidate, or follows it, and arm 1
        // about the subjects (or, in the same factor, the triples) arm 0 has:
        // all of them when the walk follows it, and about every candidate when
        // the set is the entities with every predicate (it is, but for a few,
        // where no constant object made it). How many of the subjects with
        // the constant objects arm 0 has, perhaps hardly any, shows on the way.
        let follows_arm = candidates.is_none();
        let first = factors.first().map(|(_, offers)| &offers[0]);
        let subjects = first.and_then(known_subjects);
        let asked_first = match (&candidates, first) {
            (Some(set), _) => set.len() as u64,
            (None, Some(first)) => subjects.unwrap_or(first.triples),
            (None, None) => 0,
        };
        let mut arms: Vec<Arm<'_>> = Vec::new();
        let mut ranges = vec![0..0; star.factors.len()];
        for (f, offers) in factors.iter_mut() {
            let start = arms.len();
            let triples = offers[0].triples;
            for offer in offers.drain(..) {
                let at = arms.len();
                let asked = match at {
                    0 => asked_first,
                    1 if at > start && follows_arm => triples,
                    1 if follows_arm || !star.anchored => {
                        subjects.map_or(0, |n| n.min(asked_first))
                    }
                    _ => 0,
                };
                let each = if at == start { lookup } else { LOOKUP_COST };
                arms.push(Arm {
                    pred: offer.pred,
                    cost: offer.cost,
                    asked,
                    each,
                    access: match offer.index {
                        Some(index) => Access::Index(index),
                        None => Access::lookups(asked, each, offer.cost),
                    },
                });
            }
            ranges[*f] = start..arms.len();
        }

        let n = star.factors.len();
        let mut tally = Tally {
            star,
            order: factors.iter().map(|&(f, _)| f).collect(),
            arms: ranges,
            candidates,
            at: 0,
            from: 0,
            visited: 0,
            to_visit: asked_first,
            subjects: 0,
            solutions: 0,
            now: vec![0; n],
            values: vec![Vec::new(); n],
            matched: vec![0; n],
            objects: (0..n).map(|_| IdSet::default()).collect(),
            different: vec![0; n],
            steps: 0,
            cancelled: false,
            overflow: false,
            room: LIST_LIMIT,
            lookups: 0,
            lists: 0,
        };
        self.walk_star(&mut tally, arms);
        self.bump(|s| {
            s.star_lookups += tally.lookups;
            s.star_lists += tally.lists;
        });
        if tally.overflow || tally.solutions > i64::MAX as u64 {
            return None;
        }
        Some(
            star.counts
                .iter()
                .map(|c| match *c {
                    StarCount::Zero => 0,
                    StarCount::Solutions => tally.solutions,
                    StarCount::Matched(f) => tally.matched[f],
                    StarCount::Subjects => tally.subjects,
                    StarCount::Objects(f) => tally.different[f],
                })
                .collect(),
        )
    }

    /// The counts of a `star` of two patterns that have their object variable
    /// in common, too, from the pairs both `a` and `b` have in their lists;
    /// `None` when the store has not both at hand (any more).
    fn count_merged(&self, star: &Star<'_>, a: &Offer<'_>, b: &Offer<'_>) -> Option<Vec<u64>> {
        let mut counts = None;
        self.store.with_pairs_at_hand(a.pred, &mut |x| {
            self.store.with_pairs_at_hand(b.pred, &mut |y| {
                // The walk by object, where there is one.
                let probe = &|| {
                    let (preds, mut walks) = self.by_shared_object([a, b])?;
                    let steps = probe_steps(&preds, (x.len() + y.len()) as u64);
                    self.count_shared(star, (&preds, &mut walks), steps)
                };
                counts = Some(self.count_common(star, x, y, probe));
            });
        });
        counts
    }

    /// The counts of `star` when its solutions are the pairs that `a` and `b`
    /// have in common; from `probe`, which is asked once, if the merge is not
    /// at its end soon ([`BEFORE_PROBE`]) and that knows them.
    fn count_common(
        &self,
        star: &Star<'_>,
        a: &[(u32, u32)],
        b: &[(u32, u32)],
        probe: &dyn Fn() -> Option<Vec<u64>>,
    ) -> Vec<u64> {
        let counted = |of: fn(&StarCount) -> bool| star.counts.iter().any(of);
        let subjects_too = counted(|c| matches!(c, StarCount::Subjects));
        let objects_too = counted(|c| matches!(c, StarCount::Objects(_)));
        let (mut solutions, mut subjects, mut objects) = (0u64, 0u64, 0u64);
        let (mut last, mut seen) = (None, IdSet::default());
        let mut work = MergeWork::default();
        let (mut runs, mut probed) = (0, None);
        let _ = common_pairs(a, b, &mut work, &mut |pairs| {
            if self.cancelled() {
                return ControlFlow::Break(());
            }
            runs += 1;
            if runs == BEFORE_PROBE {
                probed = probe();
                if probed.is_some() {
                    return ControlFlow::Break(());
                }
            }
            solutions += pairs.len() as u64;
            if subjects_too {
                for &(c, _) in pairs {
                    subjects += u64::from(last != Some(c));
                    last = Some(c);
                }
            }
            if objects_too {
                let new = pairs.iter().filter(|&&(_, o)| seen.insert(o));
                objects += new.count() as u64;
            }
            ControlFlow::Continue(())
        });
        self.bump(|s| {
            s.star_merges += u64::from(probed.is_none());
            s.star_merge_steps += work.steps + work.leaps;
        });
        probed.unwrap_or_else(|| star.shared_counts(solutions, subjects, objects))
    }

    /// The predicates of `offers` to be walked in the order of their objects,
    /// with what that costs; `None` when the store has not each of them so.
    fn by_shared_object<'o>(
        &self,
        offers: impl IntoIterator<Item = &'o Offer<'o>>,
    ) -> Option<(Vec<Walked>, Walks<'_>)> {
        let (mut preds, mut walks) = (Vec::new(), Vec::new());
        for offer in offers {
            let walk = self.store.by_object(offer.pred)?;
            preds.push(Walked {
                pred: offer.pred,
                triples: offer.triples,
                list: offer.cost,
                step: walk.step_cost(),
                seek: walk.seek_cost(),
                part: walk.at_hand(),
            });
            walks.push(walk);
        }
        Some((preds, walks))
    }

    /// Whether some of a few subjects of the first of `preds`, the shortest,
    /// have the others, too; no answer (`true`) for a short one. The subjects
    /// are those of objects further and further from the first one.
    fn subjects_meet(&self, preds: &[Walked]) -> bool {
        let [first, rest @ ..] = preds else {
            return true;
        };
        let samples = (first.triples / TRIPLES_PER_SAMPLE).min(SAMPLES);
        let Some(mut walk) = (samples > 0)
            .then(|| self.store.by_object(first.pred))
            .flatten()
        else {
            return true;
        };
        let mut from = Some((0, 0));
        for i in 0..samples {
            let Some((o, s)) = from.and_then(|from| walk.seek(from)) else {
                break;
            };
            // (One that is not counted within a bound may have some.)
            let has = |p: &Walked| self.store.count_o_by_sp_within(s, p.pred, 0) != Some(0);
            if rest.iter().all(has) {
                return true;
            }
            // Not always the least subject of an object: it may be the same.
            from = o.checked_add(1 << (i * 32 / samples)).map(|o| (o, s));
        }
        false
    }

    /// The counts of a `star` whose patterns, one for each of `walks` (the
    /// shortest first), have one object variable in common and nothing else,
    /// from the triples the predicates share: each walk skips to the triple
    /// another one is at. `None` when that takes more than `most` steps. (The
    /// store hears what they cost.)
    fn count_shared(
        &self,
        star: &Star<'_>,
        (preds, walks): (&[Walked], &mut Walks<'_>),
        most: usize,
    ) -> Option<Vec<u64>> {
        let to_the_end = most == usize::MAX && !self.skips_much(star, preds);
        if let ([a, b], true) = (&mut walks[..], to_the_end) {
            if let (Some(a), Some(b)) = (a.in_blocks(), b.in_blocks()) {
                let mut count = SharedCount::default();
                let spared = self.count_in_blocks(star, preds, a, b, &mut count);
                let mut steps = 0;
                if spared.is_none() {
                    self.count_in_step(star, walks, most, &mut steps, &mut count);
                }
                let ends = walks.iter_mut().filter_map(|w| Some(w.in_blocks()?.end()));
                let ends: Vec<(u64, bool)> = ends.collect();
                let missing = preds.iter().zip(&ends).filter(|(p, _)| p.list > 0);
                if ends.iter().all(|&(_, is_kept)| is_kept) {
                    // Both lists have to be there for that: the longest one first.
                    if let Some((p, _)) = missing.max_by_key(|(p, _)| p.list) {
                        self.pay_rent(p.pred, spared.unwrap_or(0));
                    }
                } else {
                    missing.for_each(|(p, &(cost, _))| {
                        self.pay_rent(p.pred, cost.max(p.stepped(steps / 2)));
                    });
                }
                return Some(count.of(star));
            }
        }
        let (mut steps, mut count) = (0, SharedCount::default());
        let is_done = self.count_in_step(star, walks, most, &mut steps, &mut count);
        // They all went to about the same objects.
        let each = steps / walks.len().max(1);
        for p in preds.iter().filter(|p| p.list > 0) {
            self.pay_rent(p.pred, p.stepped(each));
        }
        is_done.then(|| count.of(star))
    }

    /// Whether one triple of an object is as good as all, and some of `preds` has
    /// so many of one that the rest is better not read.
    fn skips_much(&self, star: &Star<'_>, preds: &[Walked]) -> bool {
        star.first_only()
            && preds.iter().any(|p| {
                let objects = DistinctStat::ObjectsOf(p.pred);
                self.stats_are_cheap(&[objects])
                    && p.triples / LEAF >= self.distinct_stat(objects).max(1)
            })
    }

    /// The walk of [`count_shared`](Self::count_shared), from where `count` is on;
    /// how far it went is left in `steps`. Whether that is to the end.
    fn count_in_step(
        &self,
        star: &Star<'_>,
        walks: &mut Walks<'_>,
        most: usize,
        steps: &mut usize,
        count: &mut SharedCount,
    ) -> bool {
        let (first_only, distinct) = (star.first_only(), star.counts_subjects());
        let (mut from, mut at, mut agree) = (count.from, 0, 0);
        // `agree`: how many walks, those before `at`, have the triple `from`.
        loop {
            if *steps == most {
                return false;
            }
            *steps += 1;
            let Some(next) = walks[at].seek(from) else {
                break;
            };
            if steps.is_multiple_of(POLL) && self.cancelled() {
                break;
            }
            agree = if next == from { agree + 1 } else { 1 };
            from = next;
            // (Not a remainder, which takes as long as the rest of the step.)
            at = if at + 1 < walks.len() { at + 1 } else { 0 };
            if agree < walks.len() {
                continue;
            }
            count.note(&[from], distinct);
            let (o, s) = from;
            let after = if first_only { None } else { s.checked_add(1) };
            let Some(next) = after
                .map(|s| (o, s))
                .or_else(|| Some((o.checked_add(1)?, 0)))
            else {
                break;
            };
            (from, at, agree) = (next, 0, 0);
        }
        self.bump(|s| s.star_walks += 1);
        true
    }

    /// [`count_in_step`](Self::count_in_step) to the end, of two walks that hand
    /// out many triples at once: those are merged ([`common_pairs`]) as far as
    /// both walks have come. How much less a merge of the pair lists of the
    /// `preds` would cost than one of their triples in memory; or `None`, and it is
    /// for [`count_in_step`](Self::count_in_step) to go on, where hardly any triple
    /// has one near it, so that there is nothing to be merged.
    fn count_in_blocks(
        &self,
        star: &Star<'_>,
        preds: &[Walked],
        a: &mut dyn BlocksByObject,
        b: &mut dyn BlocksByObject,
        count: &mut SharedCount,
    ) -> Option<u64> {
        let (first_only, distinct) = (star.first_only(), star.counts_subjects());
        let (mut rounds, mut near) = (0, 0);
        let (mut work, mut room) = (MergeWork::default(), Vec::new());
        let (mut from_a, mut from_b) = ((0, 0), (0, 0));
        let most = if first_only { ROUND } else { usize::MAX };
        let (mut used_a, mut used_b) = (0, 0);
        let (mut skips, mut many) = (false, MANY_IN_COMMON);
        // Since that was decided: triples, those in common, their objects, and steps.
        let mut since = (0, 0, 0, 0);
        let mut spread = Spread::new();
        let cancelled = &|| self.cancelled();
        let mut to_the_end = true;
        while !self.cancelled() {
            let x = a.block(from_a, used_a, cancelled);
            let x = &x[..x.len().min(most)];
            let (Some(&first), Some(&x_end)) = (x.first(), x.last()) else {
                break;
            };
            let y = b.block(first.max(from_b), used_b, cancelled);
            let y = &y[..y.len().min(most)];
            let Some(&y_end) = y.last() else {
                break;
            };
            // What comes behind the end of the shorter one is not known yet.
            let end = x_end.min(y_end);
            let (x, x_rest) = x.split_at(gallop(x, 0, |&p| p <= end));
            let (y, y_rest) = y.split_at(gallop(y, 0, |&p| p <= end));
            // (A triple is of use where the other predicate has one near it.)
            (used_a, used_b) = (y.len(), x.len());
            spread.sample(x, y);
            let mut flow = ControlFlow::Continue(());
            if skips {
                let steps = objects_in_common(x, y, cancelled, &mut |pair| {
                    count.note_object(pair.0);
                    spread.found(&[pair]);
                });
                work.leaps += steps as u64;
                work.leapt += (x.len() + y.len()) as u64;
                since.3 += steps;
            } else {
                let before = (count.solutions, count.objects);
                flow = common_pairs_in(&mut room, x, y, &mut work, &mut |pairs| {
                    spread.found(pairs);
                    count.note(pairs, distinct);
                    match self.cancelled() {
                        true => ControlFlow::Break(()),
                        false => ControlFlow::Continue(()),
                    }
                });
                since.1 += count.solutions - before.0;
                since.2 += count.objects - before.1;
            }
            since.0 += x.len() + y.len();
            if first_only && since.0 >= DECIDED_BY {
                let (triples, found, objects, steps) = std::mem::take(&mut since);
                if !skips {
                    skips = found > 0 && found / many >= objects;
                } else if triples < steps * SKIPPED {
                    // (Some objects have many and the others few.)
                    (skips, many) = (false, 2 * many);
                }
            }
            // The rest of an object that has one triple in common is of no use
            // where only the objects are counted.
            let subject = end
                .1
                .checked_add(1)
                .filter(|_| !first_only || count.last != Some(end.0));
            let next = match subject {
                Some(s) => Some((end.0, s)),
                None => end.0.checked_add(1).map(|o| (o, 0)),
            };
            let (Some(next), true) = (next, flow.is_continue()) else {
                break;
            };
            let from = |rest: &[(u32, u32)]| rest.first().map_or(next, |&p| next.max(p));
            (from_a, from_b) = (from(y_rest), from(x_rest));
            (rounds, near) = (rounds + 1, near + x.len().min(y.len()));
            if rounds == LONELY_ROUNDS {
                if near <= LONELY * rounds {
                    count.from = from_a.max(from_b);
                    to_the_end = false;
                    break;
                }
                (rounds, near) = (0, 0);
            }
        }
        self.bump(|s| {
            s.star_walks += u64::from(to_the_end);
            s.star_merge_steps += work.steps + work.leaps;
        });
        if !to_the_end {
            return None;
        }
        // By object the subjects have to be remembered to be counted, by subject
        // the objects.
        let set = |is_counted| {
            if is_counted {
                SET_COST * count.solutions
            } else {
                0
            }
        };
        let triples = |i: usize| preds.get(i).map_or(0, |p| p.triples);
        let merge = spread.merged_by_subject(triples(0), triples(1));
        let by_subject = merge.time().saturating_add(set(star.counts_objects()));
        let by_object = work.time().saturating_add(set(distinct));
        // (An estimate: a little is nothing.)
        let spared = by_object.saturating_sub(by_subject);
        Some(if spared > by_object / 8 { spared } else { 0 })
    }

    /// Walk the subjects to the end. When the list of an arm is due the walk
    /// stops there, and goes on inside the call that lends the list.
    fn walk_star(&self, tally: &mut Tally<'_>, mut arms: Vec<Arm<'_>>) {
        while let Some(due) = self.step_star(tally, &mut arms) {
            let arm = &mut arms[due];
            let pred = arm.pred;
            if tally.candidates.is_some() || due > 0 {
                if arm.cost == 0 {
                    // A cache that held the list when the star was looked at
                    // may have dropped it for one the walk has read since.
                    arm.cost = self.store.pair_list_cost(pred).unwrap_or(u64::MAX);
                    if arm.cost > 0 {
                        arm.access = Access::lookups(arm.asked, arm.each, arm.cost);
                        continue;
                    }
                }
                let takes = match arm.cost {
                    0 => 0,
                    cost => {
                        let pairs = self.store.count_so_by_p(pred);
                        cost.max(pairs.saturating_mul(PAIR_ROOM))
                    }
                };
                let Some(room) = tally.room.checked_sub(takes) else {
                    if let Access::Lookup { budget, .. } = &mut arm.access {
                        *budget = u64::MAX;
                    }
                    continue;
                };
                tally.room = room;
            }
            tally.lists += 1;
            let mut arms = Some(arms);
            return self.store.with_so_by_p(pred, &mut |pairs| {
                let Some(mut arms) = arms.take() else {
                    return;
                };
                // In place of lookups only: an index of the same predicate
                // stays where it is, for the walk may follow it, and a list
                // starts from its beginning.
                for arm in arms.iter_mut().filter(|arm| arm.pred == pred) {
                    if matches!(arm.access, Access::Lookup { .. }) {
                        arm.access = Access::List { pairs, run: 0..0 };
                    }
                }
                self.walk_star(tally, arms);
            });
        }
        for arm in &arms {
            if let Access::Lookup { spent, .. } = arm.access {
                self.pay_rent(arm.pred, spent);
            }
        }
    }

    /// Count the subjects from the walk's position on, until there is none
    /// (`None`) or the list of the arm returned is due.
    fn step_star(&self, tally: &mut Tally<'_>, arms: &mut [Arm<'_>]) -> Option<usize> {
        let star = tally.star;
        let multiplied = star
            .counts
            .iter()
            .any(|c| matches!(c, StarCount::Solutions | StarCount::Matched(_)));
        // Whether every subject needs the second arm, too.
        let both = arms.len() > 1
            && match tally.order[..] {
                [f, ..] if tally.arms[f].len() > 1 => true,
                [_, f, ..] => !star.factors[f].optional,
                _ => false,
            };
        'subjects: while !self.star_cancelled(tally, 1) {
            let from = tally.from;
            let c = match (&tally.candidates, &mut arms[..]) {
                (Some(set), _) => {
                    tally.at = gallop(set, tally.at, |&x| x < from);
                    *set.get(tally.at)?
                }
                (None, [first, rest @ ..]) => match &mut first.access {
                    Access::Index(runs) => runs.seek(from)?.0,
                    Access::List { pairs, run } => {
                        run.start = gallop(pairs, run.start, |p| p.0 < from);
                        if let (true, [second, ..]) = (both, rest) {
                            if let Access::List { pairs: b, run: at } = &mut second.access {
                                let most = POLL.saturating_sub(tally.steps);
                                let (i, j) = (&mut run.start, &mut at.start);
                                tally.steps += leap(pairs, i, b, j, most);
                            }
                        }
                        pairs.get(run.start)?.0
                    }
                    Access::Lookup { .. } => return Some(0),
                },
                (None, []) => return None,
            };
            tally.visited += 1;
            for i in 0..tally.order.len() {
                let f = tally.order[i];
                tally.now[f] = match self.runs_of(tally, f, c, arms) {
                    Runs::Some(n) => n,
                    Runs::Due(arm) => return Some(arm),
                    Runs::Missing(_) if star.factors[f].optional => 0,
                    Runs::Missing(next) => {
                        tally.from = next?;
                        continue 'subjects;
                    }
                };
            }
            tally.subjects += 1;
            if multiplied {
                // (An OPTIONAL without a match: once.)
                let solutions = tally
                    .now
                    .iter()
                    .try_fold(1u64, |product, &n| product.checked_mul(n.max(1)));
                let Some((n, sum)) =
                    solutions.and_then(|n| Some((n, tally.solutions.checked_add(n)?)))
                else {
                    tally.overflow = true;
                    return None;
                };
                tally.solutions = sum;
                for (matched, &now) in tally.matched.iter_mut().zip(&tally.now) {
                    if now > 0 {
                        *matched += n;
                    }
                }
            }
            for (f, factor) in star.factors.iter().enumerate() {
                if factor.distinct && tally.now[f] > 0 {
                    self.note_objects(tally, f, arms);
                }
            }
            tally.from = c.checked_add(1)?;
        }
        None
    }

    /// Count `steps` steps of a loop; whether the evaluation is to stop,
    /// which is looked up every [`POLL`] steps.
    #[inline]
    fn star_cancelled(&self, tally: &mut Tally<'_>, steps: usize) -> bool {
        tally.steps += steps;
        if tally.steps >= POLL {
            tally.steps = 0;
            tally.cancelled = tally.cancelled || self.cancelled();
        }
        tally.cancelled
    }

    /// What factor `f` has for subject `c`, which is not before any subject
    /// it was asked for. Leaves the values in `tally.values` where there is
    /// more than one arm, or the values are counted and come from lookups.
    fn runs_of(&self, tally: &mut Tally<'_>, f: usize, c: u32, arms: &mut [Arm<'_>]) -> Runs {
        // How much of the walk is done, and how much is left.
        let walked = match (&tally.candidates, arms.first().map(|arm| &arm.access)) {
            (Some(set), _) => (tally.at as u64, (set.len() - tally.at) as u64),
            (None, Some(Access::List { pairs, run })) => {
                (run.start as u64, (pairs.len() - run.start) as u64)
            }
            _ => (tally.visited, tally.to_visit.saturating_sub(tally.visited)),
        };
        let Range { start, end } = tally.arms[f];
        let alone = end - start == 1;
        let factor = &tally.star.factors[f];
        // A lookup says nothing about the subjects after `c`.
        let none = Runs::Missing(c.checked_add(1));
        let arm = &mut arms[start];
        match &mut arm.access {
            Access::Index(runs) => {
                return match runs.seek(c) {
                    Some((s, n)) if s == c => Runs::Some(n),
                    next => Runs::Missing(next.map(|(s, _)| s)),
                };
            }
            Access::List { pairs, run } => {
                let runs = seek(pairs, run, c);
                if alone || !matches!(runs, Runs::Some(_)) {
                    return runs;
                }
                tally.values[f].clear();
                tally.values[f].extend(pairs[run.clone()].iter().map(|p| p.1));
            }
            Access::Lookup {
                spent,
                budget,
                each,
            } => {
                if !charge(spent, *budget, *each, walked) {
                    return Runs::Due(start);
                }
                tally.lookups += 1;
                if alone && !factor.distinct {
                    // As the evaluation reads them: a store may go on from
                    // the subject before, where a count starts afresh.
                    let mut n = 0;
                    let _ = self.store.for_each_o_by_sp(c, arm.pred, &mut |_| {
                        n += 1;
                        if self.star_cancelled(tally, 1) {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    });
                    return if n == 0 { none } else { Runs::Some(n) };
                }
                tally.values[f] = self.store.o_by_sp(c, arm.pred);
            }
        }
        let mut values = std::mem::take(&mut tally.values[f]);
        for (i, arm) in arms.iter_mut().enumerate().take(end).skip(start + 1) {
            if values.is_empty() {
                break;
            }
            match &mut arm.access {
                Access::Index(_) => unreachable!("an index has no objects to compare"),
                Access::List { pairs, run } => match seek(pairs, run, c) {
                    Runs::Some(_) => self.keep_common(tally, &mut values, &pairs[run.clone()]),
                    runs => return runs,
                },
                Access::Lookup {
                    spent,
                    budget,
                    each,
                } => {
                    let step = each.saturating_mul(values.len() as u64);
                    if !charge(spent, *budget, step, walked) {
                        return Runs::Due(i);
                    }
                    tally.lookups += values.len() as u64;
                    values.retain(|&o| {
                        !self.star_cancelled(tally, 1) && self.store.exists(c, arm.pred, o)
                    });
                }
            }
        }
        let n = values.len() as u64;
        tally.values[f] = values;
        if n == 0 {
            none
        } else {
            Runs::Some(n)
        }
    }

    /// Keep the `values` that `run`, one subject's pairs, has as objects
    /// (both ascending).
    fn keep_common(&self, tally: &mut Tally<'_>, values: &mut Vec<u32>, run: &[(u32, u32)]) {
        let (mut i, mut j, mut kept) = (0, 0, 0);
        while i < values.len() && j < run.len() && !self.star_cancelled(tally, 1) {
            let (a, b) = (values[i], run[j].1);
            if a < b {
                i = gallop(values, i + 1, |&x| x < b);
            } else if a > b {
                j = gallop(run, j + 1, |p| p.1 < a);
            } else {
                values[kept] = a;
                kept += 1;
                i += 1;
                j += 1;
            }
        }
        values.truncate(kept);
    }

    /// Count the current subject's values of factor `f` that were not seen
    /// before.
    fn note_objects(&self, tally: &mut Tally<'_>, f: usize, arms: &[Arm<'_>]) {
        let Range { start, end } = tally.arms[f];
        let mut objects = std::mem::take(&mut tally.objects[f]);
        let mut new = 0;
        let mut note = |id: u32| new += u64::from(objects.insert(id));
        match &arms[start].access {
            Access::List { pairs, run } if end - start == 1 => {
                for chunk in pairs[run.clone()].chunks(POLL) {
                    if self.star_cancelled(tally, chunk.len()) {
                        break;
                    }
                    chunk.iter().for_each(|p| note(p.1));
                }
            }
            _ => {
                let values = std::mem::take(&mut tally.values[f]);
                for chunk in values.chunks(POLL) {
                    if self.star_cancelled(tally, chunk.len()) {
                        break;
                    }
                    chunk.iter().for_each(|&o| note(o));
                }
            }
        }
        tally.different[f] += new;
        tally.objects[f] = objects;
    }
}

#[cfg(test)]
#[path = "star_count_tests.rs"]
mod tests;
