//! Unit tests of [`Evaluator::scan_candidates`]: whatever the shape of the
//! pattern and its candidate sets, it hands out the triples of the plain scan
//! that pass the sets, in the plain scan's order, and stops where its caller
//! or a cancel stops it; and work counters ([`EvalStats::scanned`]) show
//! which of its ways it took.

use std::cell::Cell;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::super::members::bitmaps_built;
use super::topk::EvalStats;
use super::*;
use crate::cluster::ShardedStore;
use crate::model::IdTriple;
use crate::parser::sparql::parse;
use crate::store::{ByObject, PairListVisitor};

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % u64::from(n)) as u32
    }

    /// An ascending set of up to `n` ids below `range`.
    fn set(&mut self, n: u32, range: u32) -> Vec<u32> {
        let set: BTreeSet<u32> = (0..n).map(|_| self.below(range)).collect();
        set.into_iter().collect()
    }
}

type Triples = Vec<(u32, PredId, u32)>;

/// The triples `scan_candidates` hands to a caller that breaks at the
/// `stop`-th one (`None`: never), and how it ended.
#[allow(clippy::too_many_arguments)]
fn scan<S: TripleSource>(
    ev: &Evaluator<'_, S>,
    binding: &Binding,
    plan: &PatPlan,
    s: Option<&[u32]>,
    o: Option<&[u32]>,
    wanted: Option<usize>,
    stop: Option<usize>,
) -> (Triples, ControlFlow<()>) {
    let mut got = Vec::new();
    let members = Members::default();
    let sets = EndSets {
        subjects: s,
        objects: o.map(|set| (set, &members)),
        pairs: None,
    };
    let flow = ev.scan_candidates(binding, plan, &sets, wanted, &mut |s, p, o| {
        got.push((s, p, o));
        if Some(got.len()) == stop {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    (got, flow)
}

/// `n` random triples over 300 subjects, four predicates and 200 objects,
/// the first predicate with a hub object and a hub subject.
fn store(rng: &mut Rng, n: u32) -> TripleStore {
    let mut st = TripleStore::new();
    st.bulk_load((0..n).map(|i| match i % 8 {
        0 => IdTriple::new(rng.below(300), 0, 7),
        1 => IdTriple::new(7, 0, rng.below(200)),
        _ => IdTriple::new(rng.below(300), rng.below(4), rng.below(200)),
    }));
    st
}

#[test]
fn every_shape_and_set_hands_out_the_filtered_scan() {
    let mut rng = Rng(0x5CA7);
    let st = store(&mut rng, 5000);
    // One store with its lists at hand, and one without.
    check_every_shape(&st, &mut rng, 6000);
    check_every_shape(&ShardedStore::from_store(1, &st), &mut rng, 3000);
}

fn check_every_shape<S: TripleSource>(st: &S, rng: &mut Rng, rounds: u32) {
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, st);
    let all = TripleSource::iter_all(st);
    let (mut found, mut cut) = (0, 0);
    for round in 0..rounds {
        // Each position: a constant, a variable bound before, a free one.
        let t = all[rng.below(all.len() as u32) as usize];
        let mut binding = Binding::unbound(3);
        let mut slot = |rng: &mut Rng, v: usize, id: u32| match rng.below(3) {
            0 => Slot::Const(id),
            1 => {
                binding[v] = Some(id);
                Slot::Var(v)
            }
            _ => Slot::Var(v),
        };
        let plan = PatPlan {
            s: slot(rng, 0, t.sub),
            p: slot(rng, 1, t.pred),
            o: slot(rng, 2, t.obj),
        };
        // A set for the subject, the object, both: from a single member to
        // more than there are, also past the ids of the store.
        let set = |rng: &mut Rng, range: u32| {
            let n = [1, 4, 30, 200, 2000][rng.below(5) as usize];
            rng.set(n, range)
        };
        let mut s_cands = matches!(plan.s, Slot::Var(_))
            .then(|| set(rng, 330))
            .filter(|_| round % 4 != 0);
        let mut o_cands = matches!(plan.o, Slot::Var(_))
            .then(|| set(rng, 230))
            .filter(|_| round % 4 != 1);
        // The bound value is usually, but not always, a candidate.
        for (cands, v) in [(&mut s_cands, 0), (&mut o_cands, 2)] {
            if let (Some(c), Some(id)) = (cands.as_mut(), binding[v]) {
                if rng.below(4) != 0 && !c.contains(&id) {
                    c.push(id);
                    c.sort_unstable();
                }
            }
        }
        // What candidate generation guarantees of a constant edge's variable.
        match (&plan.s, &plan.p, &plan.o) {
            (Slot::Var(_), &Slot::Const(p), &Slot::Const(o)) => {
                if let Some(c) = &mut s_cands {
                    c.retain(|&s| st.exists(s, p, o));
                }
            }
            (&Slot::Const(s), &Slot::Const(p), Slot::Var(_)) => {
                if let Some(c) = &mut o_cands {
                    c.retain(|&o| st.exists(s, p, o));
                }
            }
            _ => {}
        }
        let (s_cands, o_cands) = (s_cands.as_deref(), o_cands.as_deref());
        let want: Triples = ev
            .candidate_triples(&binding, &plan)
            .into_iter()
            .filter(|&(s, _, o)| in_candidates(s_cands, s) && in_candidates(o_cands, o))
            .collect();
        for wanted in [None, Some(1)] {
            let (got, flow) = scan(&ev, &binding, &plan, s_cands, o_cands, wanted, None);
            assert_eq!(got, want, "round {round}, wanted {wanted:?}");
            assert_eq!(flow, ControlFlow::Continue(()), "round {round}");
            found += got.len();
            if !want.is_empty() {
                let k = 1 + rng.below(want.len() as u32) as usize;
                let (got, flow) = scan(&ev, &binding, &plan, s_cands, o_cands, wanted, Some(k));
                assert_eq!(got, want[..k], "round {round}, stopped at {k}");
                assert_eq!(flow, ControlFlow::Break(()), "round {round}");
                cut += 1;
            }
        }
    }
    assert!(
        found > 50_000 && cut > rounds / 2,
        "{found} triples, {cut} cuts"
    );
}

/// 6400 subjects, each with one triple of predicate 0 and object 1, the
/// even ones with one of predicate 1 and object 2 too.
fn wide() -> TripleStore {
    let mut st = TripleStore::new();
    st.bulk_load((0..6400).flat_map(|s| {
        [
            Some(IdTriple::new(s, 0, 1)),
            (s % 2 == 0).then(|| IdTriple::new(s, 1, 2)),
        ]
        .into_iter()
        .flatten()
    }));
    st
}

/// The triples handed out and the work of one whole scan.
fn work<S: TripleSource>(
    ev: &Evaluator<'_, S>,
    plan: &PatPlan,
    s: Option<&[u32]>,
    o: Option<&[u32]>,
    wanted: Option<usize>,
) -> (usize, u64) {
    ev.reset_stats();
    let binding = Binding::unbound(3);
    let (got, _) = scan(ev, &binding, plan, s, o, wanted, None);
    let EvalStats { scanned, .. } = ev.stats();
    (got.len(), scanned)
}

#[test]
fn sets_bound_what_a_scan_looks_at() {
    let st = wide();
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, &st);
    let (s, o) = (Slot::Var(0), Slot::Var(2));
    let (c, p) = (Slot::Const, Slot::Const(0));
    let pat = |s: &Slot, p: &Slot, o: &Slot| PatPlan {
        s: *s,
        p: *p,
        o: *o,
    };
    // The members of a constant edge's set are handed out: no list is read.
    let evens: Vec<u32> = (0..6400).step_by(400).collect();
    assert_eq!(
        work(&ev, &pat(&s, &p, &c(1)), Some(&evens), None, None),
        (16, 16)
    );
    // With the list at hand, the runs of the set's members are read. Else a
    // merge leaves the list after the last one (subjects 0 to 1000, and the
    // triple past them).
    let sharded = ShardedStore::from_store(1, &st);
    let merging = Evaluator::new(&dict, &sharded);
    let low: Vec<u32> = (1..=1000).collect();
    let scan = pat(&s, &p, &o);
    assert_eq!(work(&ev, &scan, Some(&low), None, None), (1000, 2000));
    assert_eq!(work(&merging, &scan, Some(&low), None, None), (1000, 1002));
    // 400 candidates of 6400 triples: a caller that may stop looks each up,
    // one that reads everything merges.
    let some: Vec<u32> = (0..400).map(|i| i * 16 + 15).collect();
    assert_eq!(work(&ev, &scan, Some(&some), None, Some(1)), (400, 800));
    assert_eq!(work(&ev, &scan, Some(&some), None, None), (400, 800));
    assert_eq!(work(&merging, &scan, Some(&some), None, None), (400, 6400));
    // Fewer than one per 64 triples are looked up by both.
    let few: Vec<u32> = some.iter().step_by(5).copied().collect();
    for wanted in [None, Some(1)] {
        assert_eq!(work(&ev, &scan, Some(&few), None, wanted), (80, 160));
    }
    // Objects are looked up from an eighth on, whoever reads.
    for wanted in [None, Some(1)] {
        let (n, scanned) = work(&ev, &scan, None, Some(&[1]), wanted);
        assert_eq!((n, scanned), (6400, 6401 + 6400));
    }
}

/// With few candidates at both ends of a predicate, what is read are the lists
/// of the objects — if they are short, which is counted no further than the
/// lookups of the subjects would cost.
#[test]
fn few_objects_with_short_lists_are_read() {
    // Subject `s` has the object 20,000 + s / 40, and every other one 30,000.
    let mut st = TripleStore::new();
    st.bulk_load((0..12_800).flat_map(|s| {
        let hub = (s % 2 == 0).then(|| IdTriple::new(s, 0, 30_000));
        [Some(IdTriple::new(s, 0, 20_000 + s / 40)), hub]
            .into_iter()
            .flatten()
    }));
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, &st);
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(0),
        o: Slot::Var(2),
    };
    let subjects: Vec<u32> = (400..480).collect();
    let work = |o: &[u32], wanted| work(&ev, &plan, Some(&subjects), Some(o), wanted);
    // Two objects: a count, a list of 40 entries and the object for each, and
    // the 80 triples in their order.
    let two = [20_010, 20_011];
    assert_eq!(work(&two, None), (80, 2 + 2 + 80 + 80));
    // A caller that may stop looks up the 80 subjects, with 120 triples.
    assert_eq!(work(&two, Some(1)), (80, 80 + 120));
    // So does any for the object of half of the subjects, counted once; and
    // for objects that are not few against the subjects.
    assert_eq!(work(&[20_010, 30_000], None), (80, 2 + 80 + 120));
    let many: Vec<u32> = (20_000..20_021).collect();
    assert_eq!(work(&many, None), (80, 80 + 120));
}

/// The store says from when on reading a predicate costs less than looking
/// its subjects up: with RocksDB, an iterator step and a share of a sort for
/// each triple, that is later than for the other stores.
#[cfg(feature = "rocksdb")]
#[test]
fn rocksdb_looks_more_subjects_up() {
    use crate::backend::rocks::{RocksStore, RocksTuning};
    use crate::store::MutableStore;
    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let name = format!("gstore_ut_candidate_scan_{}", std::process::id());
    let dir = Dir(std::env::temp_dir().join(name));
    let _ = std::fs::remove_dir_all(&dir.0);
    let mut st = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
    for s in 0..2000 {
        assert!(st.insert(IdTriple::new(s, 0, 1)));
    }
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, &st);
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(0),
        o: Slot::Var(2),
    };
    let work = |c: &[u32]| {
        ev.reset_stats();
        let (got, _) = scan(&ev, &Binding::unbound(3), &plan, Some(c), None, None, None);
        (got.len(), ev.stats().scanned)
    };
    let one_in = |n: usize| -> Vec<u32> { (0..2000).step_by(n).collect() };
    assert_eq!(work(&one_in(20)), (100, 200));
    // The last member, 1990, is passed.
    assert_eq!(work(&one_in(10)), (200, 1992));
}

#[test]
fn a_scan_that_finds_nothing_polls_the_cancel_flag() {
    let st = wide();
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, &st).with_cancel(Arc::new(AtomicBool::new(true)));
    let odd: Vec<u32> = (0..6400).filter(|s| s % 2 == 1).collect();
    let past: Vec<u32> = (10_000..13_000).collect();
    let mut bound = Binding::unbound(3);
    bound[1] = Some(1);
    bound[2] = Some(2);
    let free = Binding::unbound(3);
    let (s, p, o) = (Slot::Var(0), Slot::Var(1), Slot::Var(2));
    let pat = |p: Slot, o: Slot| PatPlan { s, p, o };
    type Case<'c> = (&'c str, &'c Binding, PatPlan, Set<'c>, Set<'c>);
    type Set<'c> = Option<&'c [u32]>;
    let cases: [Case<'_>; 6] = [
        // A merge over a predicate's pairs, over a list of subjects.
        ("pairs", &free, pat(Slot::Const(1), o), Some(&odd), None),
        ("list", &bound, pat(p, o), Some(&odd), None),
        // Every pair tested against a set of objects.
        ("objects", &free, pat(Slot::Const(0), o), None, Some(&past)),
        // Every triple of the store tested against a set.
        ("all", &free, pat(p, o), Some(&odd), Some(&past)),
        // Candidates handed out, one by one.
        (
            "edge",
            &free,
            pat(Slot::Const(0), Slot::Const(1)),
            Some(&odd),
            None,
        ),
        // Candidates looked up that have no triple.
        (
            "lookups",
            &free,
            pat(Slot::Const(0), o),
            Some(&past[..500]),
            None,
        ),
    ];
    for (name, binding, plan, s_cands, o_cands) in cases {
        for wanted in [None, Some(1)] {
            ev.reset_stats();
            let (got, flow) = scan(&ev, binding, &plan, s_cands, o_cands, wanted, None);
            let scanned = ev.stats().scanned as usize;
            if name == "lookups" {
                // (Too few to reach a poll when they are looked up.)
                assert!(got.is_empty() && scanned <= 1024, "{name}: {scanned}");
                continue;
            }
            assert_eq!(flow, ControlFlow::Break(()), "{name}, {wanted:?}");
            assert_eq!(scanned, 1024, "{name}, {wanted:?}");
        }
    }
    // Enough candidates without a triple for a poll among the lookups, or
    // among the leaps through a list; and one subject's objects.
    let many = {
        let mut st = TripleStore::new();
        let even = (0..100_000).map(|o| IdTriple::new(2 * (o % 1500), 0, o));
        st.bulk_load(even.chain((0..5000).map(|o| IdTriple::new(7, 1, o))));
        st
    };
    let ev = Evaluator::new(&dict, &many).with_cancel(Arc::new(AtomicBool::new(true)));
    let odd: Vec<u32> = (0..1500).map(|i| 2 * i + 1).collect();
    let cases: [(PredId, Set<'_>, Set<'_>); 2] =
        [(0, Some(&odd), None), (1, Some(&[7]), Some(&past))];
    for (p, s_cands, o_cands) in cases {
        let plan = pat(Slot::Const(p), o);
        for wanted in [None, Some(1)] {
            ev.reset_stats();
            let (got, flow) = scan(&ev, &free, &plan, s_cands, o_cands, wanted, None);
            assert_eq!((got.len(), flow), (0, ControlFlow::Break(())));
            assert_eq!(ev.stats().scanned, 1024);
        }
    }
}

/// A store that counts how the triples of a predicate are read.
#[derive(Default)]
struct Watched {
    store: TripleStore,
    /// Whether it has its lists at hand, and an index by object.
    lends: bool,
    on_disk: bool,
    /// How often the index by object was asked for.
    asked: Cell<usize>,
    /// The lists lent, the passes over a predicate, and the subjects looked up.
    lent: Cell<usize>,
    passes: Cell<usize>,
    lookups: Cell<usize>,
}

fn count(n: &Cell<usize>) {
    n.set(n.get() + 1);
}

struct NoOrder;

impl ByObject for NoOrder {
    fn step_cost(&self) -> u64 {
        1
    }
    fn seek_cost(&self) -> u64 {
        1
    }
    fn seek(&mut self, _: (u32, u32)) -> Option<(u32, u32)> {
        unreachable!("no triple is asked for by object")
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {$(
        fn $name(&self, $($arg: $t),*) -> $r {
            TripleSource::$name(&self.store, $($arg),*)
        }
    )*};
}

impl TripleSource for Watched {
    forward! {
        exists(s: u32, p: u32, o: u32) -> bool;
        po_by_s(s: u32) -> Vec<(u32, u32)>;
        o_by_sp(s: u32, p: u32) -> Vec<u32>;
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
    fn for_each_o_by_sp(&self, s: u32, p: u32, f: &mut IdVisitor<'_>) -> ControlFlow<()> {
        count(&self.lookups);
        TripleSource::for_each_o_by_sp(&self.store, s, p, f)
    }
    fn for_each_so_by_p(&self, p: u32, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        count(&self.passes);
        TripleSource::for_each_so_by_p(&self.store, p, f)
    }
    fn with_pairs_at_hand(&self, p: u32, f: &mut PairListVisitor<'_>) -> bool {
        self.lent.set(self.lent.get() + usize::from(self.lends));
        self.lends && TripleSource::with_pairs_at_hand(&self.store, p, f)
    }
    fn by_object(&self, _: u32) -> Option<Box<dyn ByObject + '_>> {
        count(&self.asked);
        self.on_disk.then(|| Box::new(NoOrder) as _)
    }
}

/// When the pair list a store has at hand is read: by a caller that reads the
/// scan to its end, for enough subjects, and in memory where they are not too
/// far apart to be reached; for a pass, always.
#[test]
fn a_list_at_hand_is_read_where_it_pays() {
    let dict = Dictionary::new();
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(0),
        o: Slot::Var(2),
    };
    // One triple for each of `triples` subjects.
    let ways = |triples: u32, (lends, on_disk), subjects: Option<&[u32]>, wanted| {
        let mut st = Watched {
            lends,
            on_disk,
            ..Default::default()
        };
        let object = |s| if s % 5 == 0 { 1 } else { 10 + s };
        let all = (0..triples).map(|s| IdTriple::new(s, 0, object(s)));
        st.store.bulk_load(all.clone());
        let ev = Evaluator::new(&dict, &st);
        let objects: Vec<u32> = (0..triples).collect();
        let free = Binding::unbound(3);
        let (got, _) = scan(&ev, &free, &plan, subjects, Some(&objects), wanted, None);
        let in_set = |t: &IdTriple| {
            t.obj < triples && subjects.is_none_or(|set| set.binary_search(&t.sub).is_ok())
        };
        let want = all.filter(in_set).map(|t| (t.sub, 0, t.obj));
        assert_eq!(got, want.collect::<Triples>());
        // (RocksDB, which has no list at hand, opens an iterator for that.)
        assert!(lends || st.asked.get() == 0);
        let (passes, lookups) = (st.passes.get(), st.lookups.get());
        let read = usize::from(passes + lookups == 0);
        // (A list lent for nothing stays in the cache of an on-disk store.)
        assert!(!on_disk || !lends || st.lent.get() == read);
        (read, passes, lookups)
    };
    let every = |n: u32, apart: u32| -> Vec<u32> { (0..n).map(|i| i * apart).collect() };
    const IN_MEMORY: (bool, bool) = (true, false);
    const ON_DISK: (bool, bool) = (true, true);
    const NOT_AT_HAND: (bool, bool) = (false, true);
    // Eight subjects in as many pairs as they reach, and in one more.
    let eight = every(8, 500);
    assert_eq!(ways(4096, IN_MEMORY, Some(&eight), None), (1, 0, 0));
    assert_eq!(ways(4097, IN_MEMORY, Some(&eight), None), (0, 0, 8));
    assert_eq!(ways(4097, ON_DISK, Some(&eight), None), (1, 0, 0));
    assert_eq!(ways(4097, NOT_AT_HAND, Some(&eight), None), (0, 0, 8));
    // Fewer, and a caller that may stop.
    for store in [IN_MEMORY, ON_DISK] {
        assert_eq!(ways(4000, store, Some(&every(7, 500)), None), (0, 0, 7));
        assert_eq!(ways(4000, store, Some(&eight), Some(1)), (0, 0, 8));
        // One subject in four, and any.
        assert_eq!(ways(4000, store, Some(&every(1000, 4)), None), (1, 0, 0));
        assert_eq!(ways(4000, store, None, None), (1, 0, 0));
        assert_eq!(ways(4000, store, None, Some(4000)), (1, 0, 0));
    }
    assert_eq!(ways(4000, NOT_AT_HAND, None, None), (0, 1, 0));
    let some = every(1000, 4);
    assert_eq!(ways(4000, NOT_AT_HAND, Some(&some), None), (0, 1, 0));
}

/// So many objects that finding their lists takes longer than passing over the
/// predicate's list are found in the latter; the lists of fewer are read, and
/// those of entities and literals, which every pair's object is searched for in.
#[test]
fn a_list_at_hand_replaces_the_lists_of_many_objects() {
    let dict = Dictionary::new();
    // 12,800 pairs, eight for each object.
    let all: Vec<_> = (0..12_800).map(|s| IdTriple::new(s, 0, s % 1600)).collect();
    let mut st = Watched {
        lends: true,
        ..Default::default()
    };
    st.store.bulk_load(all.clone());
    let plan = PatPlan {
        s: Slot::Var(0),
        p: Slot::Const(0),
        o: Slot::Var(1),
    };
    let ev = Evaluator::new(&dict, &st);
    let literal = Some(crate::model::LITERAL_FIRST_ID);
    for (objects, other, lent) in [(99, None, 0), (100, None, 1), (1000, literal, 0)] {
        let set: Vec<u32> = (0..objects).chain(other).collect();
        let free = Binding::unbound(2);
        let before = st.lent.get();
        let (got, _) = scan(&ev, &free, &plan, None, Some(&set), None, None);
        let want = all.iter().filter(|t| t.obj < objects);
        assert_eq!(got, want.map(|t| (t.sub, 0, t.obj)).collect::<Triples>());
        assert_eq!(st.lent.get() - before, lent, "{objects} objects");
    }
}

/// The bitmap of a set of objects is built once for all rows a pattern
/// extends, by both executors, and not at all for a few tests.
#[test]
fn a_nested_scan_builds_one_bitmap() {
    let mut st = TripleStore::new();
    st.bulk_load((0..6000).map(|i| IdTriple::new(i % 600, i / 3000, i)));
    let dict = Dictionary::new();
    let ev = Evaluator::new(&dict, &st);
    // The 1,000 rows by predicate 0, each with every pair of predicate 1.
    let plan = |s: usize, p: PredId, o: usize| PatPlan {
        s: Slot::Var(s),
        p: Slot::Const(p),
        o: Slot::Var(o),
    };
    let plans = vec![plan(0, 0, 1), plan(2, 1, 3)];
    let set = |every: usize| Arc::new((3000..6000).step_by(every).collect::<Vec<u32>>());
    let cands: Candidates = [(1, Arc::new((0..1000).collect::<Vec<u32>>())), (3, set(2))]
        .into_iter()
        .collect();
    let p = topk::BgpPlan {
        plans,
        cands,
        exec: ExecPlan {
            order: vec![0, 1],
            tree: None,
        },
        known: Vec::new(),
        pairs: Default::default(),
        members: Default::default(),
    };
    let start = bitmaps_built();
    let mut streamed = Vec::new();
    let _ = ev.stream_left_deep(&p, None, None, 0, Binding::unbound(4), &mut |row| {
        streamed.push(row);
        ControlFlow::Continue(())
    });
    assert_eq!(streamed.len(), 1000 * 1500);
    // (One for the objects of the first pattern, too.)
    assert_eq!(bitmaps_built() - start, 2);
    let mut rows = vec![Binding::unbound(4)];
    for (plan, built) in p.plans.iter().zip([3, 4]) {
        rows = ev.extend_rows(&rows, plan, &p.cands, None, None).unwrap();
        assert_eq!(bitmaps_built() - start, built);
    }
    assert!(rows == streamed);
    // A dozen tests of 1,500 members.
    let free = Binding::unbound(4);
    let few = [Some(&[0, 1, 2, 3][..]), Some(&set(2)[..])];
    let (got, _) = scan(&ev, &free, &p.plans[1], few[0], few[1], None, None);
    assert_eq!((got.len(), bitmaps_built() - start), (10, 4));
}

/// Whoever reads the solutions says whether it may stop: `LIMIT` without
/// `ORDER BY`, `ASK` and `EXISTS` do; a heap, an aggregate and a sub-SELECT
/// under one of the former do not.
#[test]
fn the_reader_of_the_solutions_decides_about_lookups() {
    // 6400 subjects with a value, the last 400 of them of a class.
    let mut nt = String::new();
    for i in 0..6400 {
        nt.push_str(&format!("<http://ex/s{i}> <http://ex/v> \"{i:04}\" .\n"));
        if i >= 6000 {
            nt.push_str(&format!(
                "<http://ex/s{i}> <http://ex/in> <http://ex/C> .\n"
            ));
        }
    }
    let db = crate::Database::build_from_str("reader", &nt).unwrap();
    let ev = Evaluator::new(db.dict(), db.store());
    // The plan that scans the values first, for the 400 members of the class.
    let values = "?s <http://ex/v> ?v . ?s <http://ex/in> <http://ex/C>";
    let Query::Ask(ask) = parse(&format!("ASK {{ {values} }}")).unwrap() else {
        panic!("an ASK")
    };
    let GraphPattern::Bgp(tps) = &ask.pattern else {
        panic!("one BGP: {:?}", ask.pattern)
    };
    let layout = VarLayout::build(&ask.pattern);
    let plans: Vec<PatPlan> = tps
        .iter()
        .map(|tp| ev.compile_pattern(tp, &layout).unwrap())
        .collect();
    let values_first = ExecPlan {
        order: vec![0, 1],
        tree: None,
    };
    ev.plan_cache
        .borrow_mut()
        .insert(plans_key(&plans), values_first);
    let scanned = |q: &str| {
        ev.reset_stats();
        ev.evaluate(&parse(q).unwrap()).unwrap();
        assert_eq!(ev.wanted(), None, "the mode is back after {q}");
        ev.stats().scanned
    };
    // Looked up: the first member has a value.
    for q in [
        format!("SELECT ?s WHERE {{ {values} }} LIMIT 1"),
        format!("ASK {{ {values} }}"),
        format!("CONSTRUCT WHERE {{ {values} }} LIMIT 1"),
        format!("SELECT ?x WHERE {{ VALUES ?x {{ 1 2 }} FILTER EXISTS {{ {values} }} }}"),
        // An EXISTS under a reader of everything.
        format!(
            "SELECT ?x WHERE {{ VALUES ?x {{ 1 2 }} FILTER EXISTS {{ {values} }} }} \
             ORDER BY ?x LIMIT 1"
        ),
        format!("SELECT ?s WHERE {{ {{ SELECT ?s WHERE {{ {values} }} LIMIT 1 }} }}"),
    ] {
        let n = scanned(&q);
        assert!((1..20).contains(&n), "{n} scanned by {q}");
    }
    // Every solution is read: the members' pairs from the list.
    let sum = format!("SELECT (SUM(?v) AS ?n) WHERE {{ {values} }}");
    let best = format!("SELECT ?s WHERE {{ {values} }} ORDER BY DESC(?v) LIMIT 5");
    for q in [
        sum.clone(),
        best.clone(),
        // (The FILTER keeps the count from being read off the runs of the
        // subjects, which scans nothing.)
        format!("SELECT (COUNT(DISTINCT ?v) AS ?n) WHERE {{ {values} FILTER(1 = 1) }}"),
        // More solutions wanted than there are values.
        format!("SELECT ?s WHERE {{ {values} }} LIMIT 6400"),
        // Sub-SELECTs that read everything, under a reader that stops.
        format!("ASK {{ {{ {sum} }} }}"),
        format!("SELECT * WHERE {{ {{ {best} }} }} LIMIT 1"),
    ] {
        let n = scanned(&q);
        assert!((800..1700).contains(&n), "{n} scanned by {q}");
    }
}
