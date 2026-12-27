//! Steps from a pair list (module `list_step`): when the list is read and when
//! each row is looked up, on a store that says what its lists cost, and what a
//! step does about a cancel. That the rows are those of the look-ups, in their
//! order, is checked on every store by `tests/dt_step_lists.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::*;
use crate::dict::Dictionary;
use crate::model::IdTriple;
use crate::store::{PairListVisitor, TripleStore};

/// What the lists of a store cost, and what kind of store that is.
#[derive(Clone, Copy)]
struct Kind {
    /// It reads its triples by object, from an index.
    index: bool,
    cost: Option<u64>,
    exists: Option<u64>,
}

const MEMORY: Kind = Kind {
    index: false,
    cost: Some(0),
    exists: None,
};

/// A store of the given kind that counts what it is asked for.
struct Priced<'c> {
    store: &'c TripleStore,
    kind: Kind,
    lists: Cell<u64>,
    lookups: Cell<u64>,
    /// Costs and counts it was asked for.
    asked: Cell<u64>,
    /// What it heard the look-ups in place of a list cost.
    heard: Cell<u64>,
    /// Raised when a list is lent, and when a subject is looked up.
    flag: Option<Arc<AtomicBool>>,
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {$(
        fn $name(&self, $($arg: $t),*) -> $r {
            TripleSource::$name(self.store, $($arg),*)
        }
    )*};
}

fn add_one(n: &Cell<u64>) {
    n.set(n.get() + 1);
}

impl TripleSource for Priced<'_> {
    forward! {
        po_by_s(s: u32) -> Vec<(u32, u32)>;
        p_by_so(s: u32, o: u32) -> Vec<u32>;
        ps_by_o(o: u32) -> Vec<(u32, u32)>;
        s_by_po(p: u32, o: u32) -> Vec<u32>;
        so_by_p(p: u32) -> Vec<(u32, u32)>;
        subs_by_p(p: u32) -> Vec<u32>;
        objs_by_p(p: u32) -> Vec<u32>;
        subject_keys() -> Vec<u32>;
        object_keys() -> Vec<u32>;
        triple_count() -> u64;
        distinct_subjects() -> usize;
        distinct_objects() -> usize;
        num_predicates() -> usize;
        pred_card(p: u32) -> usize;
        pred_distinct_subj(p: u32) -> usize;
        pred_distinct_obj(p: u32) -> usize;
        iter_all() -> Vec<IdTriple>;
    }
    fn exists(&self, s: u32, p: u32, o: u32) -> bool {
        add_one(&self.lookups);
        TripleSource::exists(self.store, s, p, o)
    }
    fn o_by_sp(&self, s: u32, p: u32) -> Vec<u32> {
        add_one(&self.lookups);
        if let Some(flag) = &self.flag {
            flag.store(true, Ordering::SeqCst);
        }
        TripleSource::o_by_sp(self.store, s, p)
    }
    fn with_so_by_p(&self, p: u32, f: &mut PairListVisitor<'_>) {
        add_one(&self.lists);
        if let Some(flag) = &self.flag {
            flag.store(true, Ordering::SeqCst);
        }
        TripleSource::with_so_by_p(self.store, p, f)
    }
    fn pair_list_cost(&self, _: u32) -> Option<u64> {
        add_one(&self.asked);
        self.kind.cost
    }
    fn note_lookups(&self, _: u32, cost: u64, _: &dyn Fn() -> bool) {
        self.heard.set(self.heard.get() + cost);
    }
    fn exists_cost(&self) -> Option<u64> {
        self.kind.exists
    }
    fn count_so_by_p(&self, p: u32) -> u64 {
        add_one(&self.asked);
        TripleSource::count_so_by_p(self.store, p)
    }
    fn by_object(&self, _: u32) -> Option<Box<dyn ByObject + '_>> {
        self.kind.index.then(|| Box::new(Untouched) as _)
    }
}

/// A walk by object nobody takes: the steps of [`Priced`] bind the subject.
struct Untouched;

impl ByObject for Untouched {
    fn step_cost(&self) -> u64 {
        unreachable!("no step of a bound subject walks by object")
    }
    fn seek_cost(&self) -> u64 {
        self.step_cost()
    }
    fn seek(&mut self, _: (u32, u32)) -> Option<(u32, u32)> {
        unreachable!("no step of a bound subject walks by object")
    }
}

/// A store that has its triples by object, and counts the look-ups of an
/// object's subjects and the moves of its walks. Raises the flag, if there is
/// one, at the 100th move.
struct ByObjects<'c> {
    store: &'c TripleStore,
    lookups: Cell<u64>,
    moves: Cell<u64>,
    flag: Option<Arc<AtomicBool>>,
}

struct Walk<'c> {
    of: &'c ByObjects<'c>,
    triples: Vec<(u32, u32)>,
    from: (u32, u32),
}

impl ByObject for Walk<'_> {
    fn step_cost(&self) -> u64 {
        1
    }
    fn seek_cost(&self) -> u64 {
        1
    }
    fn seek(&mut self, from: (u32, u32)) -> Option<(u32, u32)> {
        assert!(
            from >= self.from,
            "backwards from {:?}: {from:?}",
            self.from
        );
        self.from = from;
        add_one(&self.of.moves);
        if let (100, Some(flag)) = (self.of.moves.get(), &self.of.flag) {
            flag.store(true, Ordering::SeqCst);
        }
        let at = self.triples.partition_point(|&t| t < from);
        self.triples.get(at).copied()
    }
}

impl TripleSource for ByObjects<'_> {
    forward! {
        exists(s: u32, p: u32, o: u32) -> bool;
        po_by_s(s: u32) -> Vec<(u32, u32)>;
        o_by_sp(s: u32, p: u32) -> Vec<u32>;
        p_by_so(s: u32, o: u32) -> Vec<u32>;
        ps_by_o(o: u32) -> Vec<(u32, u32)>;
        so_by_p(p: u32) -> Vec<(u32, u32)>;
        subs_by_p(p: u32) -> Vec<u32>;
        objs_by_p(p: u32) -> Vec<u32>;
        subject_keys() -> Vec<u32>;
        object_keys() -> Vec<u32>;
        triple_count() -> u64;
        distinct_subjects() -> usize;
        distinct_objects() -> usize;
        num_predicates() -> usize;
        pred_card(p: u32) -> usize;
        pred_distinct_subj(p: u32) -> usize;
        pred_distinct_obj(p: u32) -> usize;
        iter_all() -> Vec<IdTriple>;
    }
    fn s_by_po(&self, p: u32, o: u32) -> Vec<u32> {
        add_one(&self.lookups);
        TripleSource::s_by_po(self.store, p, o)
    }
    fn by_object(&self, p: u32) -> Option<Box<dyn ByObject + '_>> {
        let pairs = TripleSource::so_by_p(self.store, p);
        let mut triples: Vec<(u32, u32)> = pairs.into_iter().map(|(s, o)| (o, s)).collect();
        triples.sort_unstable();
        let (of, from) = (self, (0, 0));
        Some(Box::new(Walk { of, triples, from }))
    }
}

/// The predicate of all tests, and objects out of the way of the subjects.
const P: PredId = 3;
const OBJECTS: u32 = 1 << 20;

/// `pairs` as triples of [`P`].
fn store(pairs: impl IntoIterator<Item = (u32, u32)>) -> TripleStore {
    let mut store = TripleStore::new();
    let triples = pairs.into_iter();
    store.bulk_load(triples.map(|(s, o)| IdTriple::new(s, P, OBJECTS + o)));
    store
}

/// The rows of a step before that binds `?s` (column 0) to `subjects`.
fn rows(subjects: impl IntoIterator<Item = u32>) -> Vec<Binding> {
    subjects
        .into_iter()
        .map(|s| {
            let mut row = Binding::unbound(2);
            row[0] = Some(s);
            row
        })
        .collect()
}

/// What a step came to: its rows, and the lists, look-ups and questions about
/// costs it took.
struct Went {
    rows: Option<Vec<Binding>>,
    lists: u64,
    lookups: u64,
    asked: u64,
    heard: u64,
    batches: u64,
}

fn go(store: &TripleStore, kind: Kind, rows: &[Binding], mode: StepLists, cancel: bool) -> Went {
    let dict = Dictionary::new();
    let flag = Arc::new(AtomicBool::new(false));
    let priced = Priced {
        store,
        kind,
        lists: Cell::new(0),
        lookups: Cell::new(0),
        asked: Cell::new(0),
        heard: Cell::new(0),
        flag: cancel.then(|| Arc::clone(&flag)),
    };
    let ev = Evaluator::new(&dict, &priced).with_cancel(flag);
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(P),
        o: Slot::Var(1),
    };
    let _mode = step_lists_on_this_thread(mode);
    let rows = ev.extend_rows(rows, &plan, &Candidates::default(), None, None);
    assert_eq!(ev.stats().step_lists, priced.lists.get());
    assert_eq!(ev.stats().list_rent, priced.heard.get());
    Went {
        rows,
        lists: priced.lists.get(),
        lookups: priced.lookups.get(),
        asked: priced.asked.get(),
        heard: priced.heard.get(),
        batches: ev.stats().step_batches,
    }
}

/// How each kind of store answers steps of so many rows, one row fewer than
/// it takes and just as many: subjects far apart, and next to each other. What
/// the look-ups cost in place of a list that has to be read, it is told.
#[test]
fn a_list_is_read_where_it_costs_less_than_the_look_ups() {
    const PAIRS: u32 = 20_000;
    let store = store((0..PAIRS).map(|s| (s, s / 3)));
    let cost = u64::from(PAIRS) * 20;
    let disk = |cost| Kind {
        index: true,
        cost: Some(cost),
        exists: None,
    };
    let shards = Kind {
        index: false,
        cost: None,
        exists: None,
    };
    let never = usize::MAX;
    // (39 rows reach 19,968 pairs.)
    let in_reach = PAIRS.div_ceil(512) as usize;
    let scattered = |cost: u64| cost.div_ceil(FAR) as usize;
    // (The first row counts as far from the one before it.)
    let next = |cost: u64| (cost - FAR).div_ceil(NEAR) as usize + 1;
    let paid = cost / 5 * 2;
    let gathered = u64::from(PAIRS) * GATHERED_PAIR;
    for (what, kind, apart, neighbours) in [
        ("in memory", MEMORY, in_reach, in_reach),
        ("a cached list", disk(0), MIN_ROWS, MIN_ROWS),
        (
            "on disk, or RocksDB",
            disk(cost),
            scattered(cost),
            next(cost),
        ),
        (
            "on disk, partly paid for",
            disk(paid),
            scattered(paid),
            next(paid),
        ),
        ("a list too long", disk(LIST_LIMIT + 1), never, never),
        ("shards", shards, scattered(gathered), next(gathered)),
    ] {
        for (spread, least) in [(true, apart), (false, neighbours)] {
            // (7,919 is prime: every subject once, each far from the last.)
            let subject = |i: u32| if spread { i * 7919 % PAIRS } else { i };
            for n in [least.min(PAIRS as usize) - 1, least.min(PAIRS as usize)] {
                let rows = rows((0..n as u32).map(subject));
                let off = go(&store, kind, &rows, StepLists::Off, false);
                assert_eq!((off.lists, off.lookups), (0, n as u64), "{what}");
                assert_eq!(off.asked, 0, "{what}");
                assert_eq!(off.rows.as_ref().map(Vec::len), Some(n), "{what}");
                let auto = go(&store, kind, &rows, StepLists::Auto, false);
                let want = if n >= least { (1, 0) } else { (0, n as u64) };
                assert_eq!(
                    (auto.lists, auto.lookups),
                    want,
                    "{what}, {n} rows, far apart {spread}: lists and look-ups"
                );
                assert!(auto.asked <= 3, "{what}: asked {} times", auto.asked);
                let each = if spread { FAR } else { NEAR };
                let heard = match kind.cost {
                    Some(0) => 0,
                    _ if n >= least => 0,
                    _ => FAR + (n as u64 - 1) * each,
                };
                assert_eq!((off.heard, auto.heard), (0, heard), "{what}, {n} rows");
                assert!(auto.rows == off.rows, "{what}, {n} rows");
            }
        }
        // Few rows: the store is not even asked.
        let few = rows(0..MIN_ROWS as u32 - 1);
        let auto = go(&store, kind, &few, StepLists::Auto, false);
        assert_eq!((auto.asked, auto.lists, auto.heard), (0, 0, 0), "{what}");
    }
}

/// Where a step before has bound the object, too, each row asks for one triple.
/// A store that answers that by a filter reads the list for more rows than one
/// that looks the subject up.
#[test]
fn a_list_is_read_for_bound_objects_where_it_costs_less_than_asking() {
    const PAIRS: u32 = 20_000;
    let store = store((0..PAIRS).map(|s| (s, s / 3)));
    let cost = u64::from(PAIRS) * 24;
    let kind = |exists| Kind {
        index: true,
        cost: Some(cost),
        exists,
    };
    for (exists, least) in [(None, cost.div_ceil(FAR)), (Some(72), cost.div_ceil(72))] {
        for n in [least - 1, least] {
            let mut rows = rows((0..n as u32).map(|i| i * 7919 % PAIRS));
            for (i, row) in rows.iter_mut().enumerate() {
                let subject = row[0].unwrap();
                row[1] = Some(OBJECTS + subject / 3 + u32::from(i % 2 == 0));
            }
            let off = go(&store, kind(exists), &rows, StepLists::Off, false);
            assert_eq!((off.lists, off.lookups), (0, n), "{exists:?}");
            assert_eq!(off.rows.as_ref().map(Vec::len), Some(n as usize / 2));
            let auto = go(&store, kind(exists), &rows, StepLists::Auto, false);
            let want = if n >= least { (1, 0) } else { (0, n) };
            assert_eq!((auto.lists, auto.lookups), want, "{exists:?}, {n} rows");
            assert!(auto.rows == off.rows, "{exists:?}, {n} rows");
        }
        // Free objects are looked up by subject, whatever an `exists` costs.
        let free = rows((0..cost.div_ceil(FAR) as u32).map(|i| i * 7919 % PAIRS));
        let auto = go(&store, kind(exists), &free, StepLists::Auto, false);
        assert_eq!((auto.lists, auto.lookups), (1, 0), "{exists:?}");
    }
}

/// A step from a list polls the cancel flag, raised here when the list is
/// lent, among the rows (whose subjects have no triples) and among the pairs
/// (few rows with many objects each).
#[test]
fn a_step_from_a_list_stops_when_cancelled() {
    let cached = Kind {
        index: true,
        ..MEMORY
    };
    let hubs = store((0..16u32).flat_map(|s| (0..200).map(move |o| (s, o))));
    for (rows, what) in [
        (rows((0..POLL as u32 + 1).map(|i| i + 100)), "rows"),
        (rows(0..16), "pairs"),
    ] {
        let whole = go(&hubs, cached, &rows, StepLists::Auto, false);
        assert_eq!((whole.lists, whole.lookups), (1, 0), "{what}");
        assert!(whole.rows.is_some(), "{what}");
        let cut = go(&hubs, cached, &rows, StepLists::Auto, true);
        assert_eq!(cut.lists, 1, "{what}");
        assert!(cut.rows.is_none(), "{what}: the step ran to its end");
    }
}

/// Rows in any order, some with the same subject, whose store would have to read a
/// list that is too dear: each subject is looked up once for some thousand of
/// them, and the rows are those of a look-up for each, in the same order. A
/// subject with very many objects is left to its rows.
#[test]
fn rows_are_looked_up_in_batches() {
    let dear = Kind {
        index: true,
        cost: Some(LIST_LIMIT + 1),
        exists: None,
    };
    let of = |s: u32| (0..s % 4).map(move |o| (s, o * 5));
    let some = store((0..3_000).flat_map(of));
    let hub = (0..MOST_PAIRS as u32 + 7).map(|o| (1_500, o));
    let with_hub = store((0..3_000).filter(|&s| s != 1_500).flat_map(of).chain(hub));
    let mixed = |n: u32| (0..n).map(|i| i * 7_919 % 3_100);
    let near_hub = |n: u32| (0..n).map(|i| 1_500 - 3 + i * 3 % 7);
    for (what, store, rows, lookups) in [
        ("mixed", &some, rows(mixed(3_100)), 3_100),
        (
            "each twice",
            &some,
            rows(mixed(2_000).flat_map(|s| [s, s])),
            2_000,
        ),
        (
            "two batches",
            &some,
            rows((0..5_000).map(|i| i % 500)),
            1_000,
        ),
        ("just enough", &some, rows(mixed(MIN_ROWS as u32)), 8),
        // Four subjects, three of them again for the rows from the hub on.
        ("a hub", &with_hub, rows(near_hub(14)), 4 + 2 * 4),
    ] {
        let off = go(store, dear, &rows, StepLists::Off, false);
        assert_eq!((off.batches, off.lookups), (0, rows.len() as u64), "{what}");
        let auto = go(store, dear, &rows, StepLists::Auto, false);
        assert_eq!((auto.batches, auto.lists), (1, 0), "{what}");
        assert_eq!(auto.lookups, lookups, "{what}");
        assert!(auto.rows.is_some() && auto.rows == off.rows, "{what}");
        // The first look-up raises the flag: seen before the next ones, and among
        // the many pairs of one.
        if lookups > LOOKUP_POLL as u64 || what == "a hub" {
            let cut = go(store, dear, &rows, StepLists::Auto, true);
            assert!(cut.rows.is_none(), "{what}: the step ran to its end");
            assert!(cut.lookups <= LOOKUP_POLL as u64, "{what}: {}", cut.lookups);
        }
    }
    let few = rows(mixed(MIN_ROWS as u32 - 1));
    assert_eq!(go(&some, dear, &few, StepLists::Auto, false).batches, 0);
    // A store in memory finds each at once.
    let rows = rows(mixed(3_000));
    let rare = store([(1, 1)]);
    for kind in [MEMORY, Kind { cost: None, ..dear }] {
        assert_eq!(go(&rare, kind, &rows, StepLists::Auto, false).batches, 0);
    }
}

/// The many searches of [`firsts`] find what one search each does.
#[test]
fn subjects_searched_for_at_once_are_found() {
    let mut x = 0x9e37_79b9u32;
    let mut random = move |n: u32| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x % n
    };
    for len in (0..40).chain([1023, 1024, 1025, 5000]) {
        let mut pairs: Vec<(u32, u32)> = (0..len).map(|o| (random(len), o)).collect();
        pairs.sort_unstable();
        for n in [0, 1, 7, GROUP] {
            let subjects: Vec<u32> = (0..n).map(|_| random(len + 2)).collect();
            let mut starts = [7; GROUP];
            firsts(&pairs, &subjects, &mut starts);
            for (&s, &start) in subjects.iter().zip(&starts) {
                assert_eq!(start, pairs.partition_point(|p| p.0 < s), "{s} of {len}");
            }
        }
    }
}

/// A store may work on a list in return for what it is told; so it is not told
/// what a query has spent that is cancelled.
#[test]
fn a_cancelled_query_is_not_put_to_work() {
    let store = store([(1, 1)]);
    let priced = Priced {
        store: &store,
        kind: MEMORY,
        lists: Cell::new(0),
        lookups: Cell::new(0),
        asked: Cell::new(0),
        heard: Cell::new(0),
        flag: None,
    };
    let (dict, flag) = (Dictionary::new(), Arc::new(AtomicBool::new(false)));
    let ev = Evaluator::new(&dict, &priced).with_cancel(Arc::clone(&flag));
    ev.pay_rent(P, 5);
    assert_eq!((ev.stats().list_rent, priced.heard.get()), (5, 5));
    flag.store(true, Ordering::SeqCst);
    ev.pay_rent(P, 7);
    assert_eq!((ev.stats().list_rent, priced.heard.get()), (12, 5));
}

/// A step that finds the subjects of its rows' objects walks from object to
/// object where they ascend, and looks up the ones behind it: the rows are the
/// ones of the look-ups. Not for few rows, and not where the subjects have a
/// candidate set. It polls the cancel flag, among many rows and in one object.
#[test]
fn a_walk_by_object_follows_the_rows_that_ascend() {
    // Object o has o % 4 subjects; the last one has many.
    let (last, hub) = (OBJECTS + 1000, 5000);
    let store = store(
        (0..1000)
            .flat_map(|o| (0..o % 4).map(move |s| (s * 7 + o, o)))
            .chain((0..hub).map(|s| (s, 1000))),
    );
    let dict = Dictionary::new();
    let plan = PatPlan {
        s: Slot::Var(1),
        p: Slot::Const(P),
        o: Slot::Var(0),
    };
    let go = |objects: &[u32], cands: &Candidates, mode: StepLists, cancel: bool| {
        let flag = Arc::new(AtomicBool::new(false));
        let priced = ByObjects {
            store: &store,
            lookups: Cell::new(0),
            moves: Cell::new(0),
            flag: cancel.then(|| Arc::clone(&flag)),
        };
        let ev = Evaluator::new(&dict, &priced).with_cancel(flag);
        let _mode = step_lists_on_this_thread(mode);
        let rows = ev.extend_rows(&rows(objects.iter().copied()), &plan, cands, None, None);
        let walks = ev.stats().step_walks;
        (rows, walks, priced.lookups.get(), priced.moves.get())
    };
    let free = Candidates::default();
    let few: Candidates = [(1, Arc::new(vec![3, 10, 24]))].into_iter().collect();
    let up: Vec<u32> = (0..200).map(|i| OBJECTS + i * 3).collect();
    let twice: Vec<u32> = up.iter().flat_map(|&o| [o, o]).collect();
    let down: Vec<u32> = up.iter().rev().copied().collect();
    let mut dips = up.clone();
    dips[50] = OBJECTS + 7;
    dips[199] = OBJECTS + 7;
    let n = up.len() as u64;
    for (what, objects, cands, walks, lookups) in [
        ("up", &up[..], &free, 1, 0),
        ("each twice", &twice, &free, 1, 0),
        ("two go back", &dips, &free, 1, 2),
        ("down", &down, &free, 1, n - 1),
        ("up, just enough", &up[..MANY_ROWS], &free, 1, 0),
        (
            "too few",
            &up[..MANY_ROWS - 1],
            &free,
            0,
            MANY_ROWS as u64 - 1,
        ),
        ("candidates", &up, &few, 0, n),
    ] {
        let off = go(objects, cands, StepLists::Off, false);
        assert_eq!((off.1, off.2), (0, objects.len() as u64), "{what}");
        let auto = go(objects, cands, StepLists::Auto, false);
        assert_eq!((auto.1, auto.2), (walks, lookups), "{what}");
        assert!(auto.0.is_some() && auto.0 == off.0, "{what}");
    }
    // The flag goes up at the 100th move.
    let long: Vec<u32> = (0..1000).map(|o| OBJECTS + o).collect();
    let hubs = vec![last; MANY_ROWS];
    for (what, objects, most) in [("rows", &long, 400), ("one object", &hubs, 1200)] {
        let whole = go(objects, &free, StepLists::Auto, false);
        assert!(whole.0.is_some() && whole.3 > 2000, "{what}: {}", whole.3);
        let cut = go(objects, &free, StepLists::Auto, true);
        assert!(cut.0.is_none(), "{what}: the step ran to its end");
        assert!(cut.3 < most, "{what}: {} moves", cut.3);
    }
}

/// The cursor finds every subject's pairs whatever the order they are sought
/// in: ascending, close by and far ahead, descending, repeated, absent; and so
/// where those of some rows are searched for together.
#[test]
fn the_cursor_finds_each_subjects_run() {
    let mut x = 0x9e37_79b9u32;
    let mut random = move |n: u32| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x % n
    };
    let (mut absent, mut present) = (0, 0);
    for len in [0u32, 1, 2, 31, 200, 5000] {
        let mut pairs: Vec<(u32, u32)> = (0..len)
            .map(|_| (random(len * 2) * (1 + random(2)), random(50)))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        let mut runs: HashMap<u32, usize> = HashMap::new();
        for p in &pairs {
            *runs.entry(p.0).or_default() += 1;
        }
        let most = len * 4 + 3;
        let ascending: Vec<u32> = (0..most).collect();
        let strides: Vec<u32> = (0..most).step_by(97).collect();
        let descending: Vec<u32> = (0..most).rev().collect();
        let mixed: Vec<u32> = (0..2000).map(|_| random(most)).collect();
        // Stretches that ascend, shorter than a group and longer.
        let stretches: Vec<u32> = (0..2000)
            .map(|i| i * 3 % [7, 90, 400][i as usize / 700] % most)
            .collect();
        for order in [ascending, strides, descending, mixed, stretches] {
            let mut cursor = ListCursor::new(&pairs);
            let rows: Vec<u32> = order.into_iter().flat_map(|s| [s, s]).collect();
            for &s in &rows {
                let run = cursor.run_of(s);
                assert!(run.iter().all(|p| p.0 == s));
                let want = runs.get(&s).copied().unwrap_or(0);
                assert_eq!(run.len(), want, "subject {s} of {len}");
                *(if want == 0 { &mut absent } else { &mut present }) += 1;
            }
            let mut by_row = ListCursor::new(&pairs);
            for (i, &s) in rows.iter().enumerate() {
                let run = by_row.run_of_row(i, s, |i| rows.get(i).copied());
                assert_eq!(run, cursor.run_of(s), "subject {s} of {len}, row {i}");
            }
        }
    }
    assert!(absent > 1000 && present > 1000, "{absent}, {present}");
}
