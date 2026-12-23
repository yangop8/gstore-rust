//! Steps from a pair list (module `list_step`): when the list is read and when
//! each row is looked up, on a store that says what its lists cost, and what a
//! step does about a cancel. That the rows are those of the look-ups, in their
//! order, is checked on every store by `tests/dt_step_lists.rs`.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::*;
use crate::dict::{Dictionary, DiskTermSource, Space};
use crate::error::Result;
use crate::model::IdTriple;
use crate::store::{PairListVisitor, TripleStore};

/// A dictionary that is out of core, and empty.
#[derive(Debug)]
struct NoTerms;

impl DiskTermSource for NoTerms {
    fn lookup(&self, _: Space, _: &str) -> Result<Option<u32>> {
        Ok(None)
    }
    fn resolve(&self, _: Space, _: u32) -> Result<Option<Arc<str>>> {
        Ok(None)
    }
    fn for_each(
        &self,
        _: Space,
        _: u32,
        _: &mut dyn FnMut(u32, &str) -> ControlFlow<()>,
    ) -> Result<()> {
        Ok(())
    }
    fn count(&self, _: Space) -> usize {
        0
    }
    fn id_limit(&self, space: Space) -> u32 {
        space.first_id()
    }
}

/// What the lists of a store cost, and what kind of store that is.
#[derive(Clone, Copy)]
struct Kind {
    /// The dictionary is on disk.
    disk: bool,
    cost: Option<u64>,
    scan_per_lookup: usize,
}

const MEMORY: Kind = Kind {
    disk: false,
    cost: Some(0),
    scan_per_lookup: 64,
};

/// A store of the given kind that counts what it is asked for.
struct Priced<'c> {
    store: &'c TripleStore,
    kind: Kind,
    lists: Cell<u64>,
    lookups: Cell<u64>,
    /// Costs and counts it was asked for.
    asked: Cell<u64>,
    /// Raised when a list is lent.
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
    fn count_so_by_p(&self, p: u32) -> u64 {
        add_one(&self.asked);
        TripleSource::count_so_by_p(self.store, p)
    }
    fn scan_per_lookup(&self) -> usize {
        self.kind.scan_per_lookup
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
}

fn go(store: &TripleStore, kind: Kind, rows: &[Binding], mode: StepLists, cancel: bool) -> Went {
    let dict = if kind.disk {
        Dictionary::from_backing(Arc::new(NoTerms))
    } else {
        Dictionary::new()
    };
    let flag = Arc::new(AtomicBool::new(false));
    let priced = Priced {
        store,
        kind,
        lists: Cell::new(0),
        lookups: Cell::new(0),
        asked: Cell::new(0),
        flag: cancel.then(|| Arc::clone(&flag)),
    };
    let ev = Evaluator::new(&dict, &priced).with_cancel(flag);
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(P),
        o: Slot::Var(1),
    };
    let _mode = step_lists_on_this_thread(mode);
    let rows = ev.extend_rows(rows, &plan, &Candidates::default(), None);
    assert_eq!(ev.stats().step_lists, priced.lists.get());
    Went {
        rows,
        lists: priced.lists.get(),
        lookups: priced.lookups.get(),
        asked: priced.asked.get(),
    }
}

/// How each kind of store answers steps of so many rows, one row fewer than
/// it takes and just as many: subjects far apart, and next to each other.
#[test]
fn a_list_is_read_where_it_costs_less_than_the_look_ups() {
    const PAIRS: u32 = 20_000;
    let store = store((0..PAIRS).map(|s| (s, s / 3)));
    let cost = u64::from(PAIRS) * 20;
    let disk = |cost| Kind {
        disk: true,
        cost: Some(cost),
        ..MEMORY
    };
    let rocks = Kind {
        cost: Some(cost),
        scan_per_lookup: 16,
        ..MEMORY
    };
    let shards = Kind {
        cost: None,
        ..MEMORY
    };
    let never = usize::MAX;
    let scattered = |cost: u64, far: u64| cost.div_ceil(far) as usize;
    // (The first row counts as far from the one before it.)
    let next = |cost: u64, far: u64| (cost - far).div_ceil(NEAR) as usize + 1;
    let (far, again) = (FAR * 64, cost / 5 * 2);
    for (what, kind, apart, neighbours) in [
        ("in memory", MEMORY, never, never),
        ("a cached list", disk(0), MIN_ROWS, MIN_ROWS),
        ("on disk", disk(cost), scattered(cost, far), next(cost, far)),
        (
            "on disk, asked again",
            disk(again),
            scattered(again, far),
            next(again, far),
        ),
        (
            "RocksDB",
            rocks,
            scattered(cost, FAR * 16),
            next(cost, FAR * 16),
        ),
        ("a list too long", disk(LIST_LIMIT + 1), never, never),
        ("shards", shards, scattered(cost, far), next(cost, far)),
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
                assert!(auto.asked <= 2, "{what}: asked {} times", auto.asked);
                assert!(auto.rows == off.rows, "{what}, {n} rows");
            }
        }
        // Few rows: the store is not even asked.
        let few = rows(0..MIN_ROWS as u32 - 1);
        let auto = go(&store, kind, &few, StepLists::Auto, false);
        assert_eq!((auto.asked, auto.lists), (0, 0), "{what}");
    }
}

/// A step from a list polls the cancel flag, raised here when the list is
/// lent, among the rows (whose subjects have no triples) and among the pairs
/// (few rows with many objects each).
#[test]
fn a_step_from_a_list_stops_when_cancelled() {
    let cached = Kind {
        disk: true,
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

/// The cursor finds every subject's pairs whatever the order they are sought
/// in: ascending, close by and far ahead, descending, repeated, absent.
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
        for order in [ascending, strides, descending, mixed] {
            let mut cursor = ListCursor::new(&pairs);
            for s in order.into_iter().flat_map(|s| [s, s]) {
                let run = cursor.run_of(s);
                assert!(run.iter().all(|p| p.0 == s));
                let want = runs.get(&s).copied().unwrap_or(0);
                assert_eq!(run.len(), want, "subject {s} of {len}");
                *(if want == 0 { &mut absent } else { &mut present }) += 1;
            }
        }
    }
    assert!(absent > 1000 && present > 1000, "{absent}, {present}");
}
