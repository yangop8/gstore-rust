//! Exactness of [`VsPolicy::Auto`]: on a VS-tree consistent with the store it
//! computes, for every BGP, the very candidate sets [`VsPolicy::Tree`]
//! computes wherever it computes one, and on an out-of-core tree it never
//! reads a page of the tree. The seeds it declines leave a variable without
//! a set: one of a single pattern (*declined single*) never changes the plan
//! or a row — on every planner: the exact DPs and the greedy one, for BGPs
//! of up to 20 patterns and queries of more than 64 variables, also under
//! the filter estimates of pushed FILTER conjuncts — and one the
//! store bounds above the seed limit (*declined large*) never changes an
//! answer; an out-of-core tree lists such a seed (`Tree`'s set) where the
//! listing pays off. After deletes (the tree then holds stale bits) an
//! in-memory tree still gives equal sets and an out-of-core one gives
//! subsets of `Tree`'s that still hold every answer.
//!
//! A child module of the engine, so it can look at the candidate sets and
//! the plan `prepare_bgp` hands the executors.

use super::*;
use crate::dict::Dictionary;
use crate::model::IdTriple;
use crate::parser::sparql::ast::{GraphPattern, PatternTerm, TriplePattern};
use crate::query::vs_policy::{
    reset_vs_stats, scoped_seed_limit, vs_stats, VsPolicy, VsStats, SEED_LIMIT,
};
use crate::signature::{EdgeDir, Signature, VsTree};
use crate::store::TripleStore;

/// xorshift64*: deterministic test data.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

const ENTITIES: usize = 70;
const LITERALS: usize = 15;
/// Enough predicates that some share a signature bit: the encoding gives
/// ids below 100 distinct bits per direction, `p` and `p + 100` the same.
const PREDICATES: usize = 130;

fn entity(i: usize) -> Term {
    Term::iri(format!("http://ex/e{i}"))
}
fn literal(i: usize) -> Term {
    Term::plain_literal(format!("l{i}"))
}
fn predicate(i: usize) -> Term {
    Term::iri(format!("http://ex/p{i}"))
}

/// A random graph: skewed predicates (low ids common), a quarter literal
/// objects, a few entities and predicates without any triple.
fn graph(seed: u64) -> (Dictionary, TripleStore) {
    let mut rng = Rng(seed | 1);
    let mut d = Dictionary::new();
    let es: Vec<u32> = (0..ENTITIES).map(|i| d.intern_term(&entity(i))).collect();
    let ls: Vec<u32> = (0..LITERALS).map(|i| d.intern_term(&literal(i))).collect();
    let ps: Vec<u32> = (0..PREDICATES)
        .map(|i| d.intern_predicate(&predicate(i).dict_key()))
        .collect();
    let mut triples = Vec::new();
    for _ in 0..900 {
        // The last 5 entities and the last 2 predicates stay unused.
        let s = es[rng.below(ENTITIES - 5)];
        let p = if rng.chance(50) {
            ps[rng.below(PREDICATES - 2)]
        } else {
            ps[rng.below(12)]
        };
        let o = if rng.chance(25) {
            ls[rng.below(LITERALS)]
        } else {
            es[rng.below(ENTITIES - 5)]
        };
        triples.push(IdTriple::new(s, p, o));
    }
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    (d, store)
}

/// The VS-tree entries of `store`, as the database signs them.
fn entries(store: &TripleStore) -> Vec<(u32, Signature)> {
    let mut out = Vec::new();
    store.for_each_entity_adjacency(|e, outgoing, incoming| {
        let mut sig = Signature::new();
        for &(p, o) in outgoing {
            sig.encode_edge(p, o, EdgeDir::Out);
        }
        for &(p, s) in incoming {
            sig.encode_edge(p, s, EdgeDir::In);
        }
        out.push((e, sig));
    });
    out
}

/// A temporary directory, removed on drop (also when a test panics).
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("gstore_vs_policy_{tag}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A random BGP over the variables `?a`–`?d` (predicate variables are
/// separate): constants are drawn from the whole dictionary, unused terms
/// included, and now and then a term the dictionary lacks.
fn bgp(rng: &mut Rng) -> Vec<TriplePattern> {
    let node_var = |rng: &mut Rng| PatternTerm::Var(["a", "b", "c", "d"][rng.below(4)].into());
    let n = 1 + rng.below(4);
    (0..n)
        .map(|_| {
            let subject = if rng.chance(75) {
                node_var(rng)
            } else {
                PatternTerm::Term(entity(rng.below(ENTITIES)))
            };
            let predicate = if rng.chance(80) {
                PatternTerm::Term(predicate(rng.below(PREDICATES)))
            } else if rng.chance(3) {
                PatternTerm::Term(predicate(PREDICATES + 1)) // not in the dictionary
            } else {
                PatternTerm::Var(["p", "q"][rng.below(2)].into())
            };
            let object = match rng.below(20) {
                0..=9 => node_var(rng),
                10..=16 => PatternTerm::Term(entity(rng.below(ENTITIES))),
                _ => PatternTerm::Term(literal(rng.below(LITERALS))),
            };
            TriplePattern {
                subject,
                predicate,
                object,
            }
        })
        .collect()
}

/// The candidate sets `prepare_bgp` hands the planner under `policy` (`None`
/// when the BGP is empty or trivial), with the decisions it counted.
fn candidates_under(
    d: &Dictionary,
    store: &TripleStore,
    tree: &VsTree,
    tps: &[TriplePattern],
    policy: VsPolicy,
) -> (Option<Candidates>, VsStats) {
    let (prepared, st) = prepared_under(d, store, tree, tps, &bgp_layout(tps), policy);
    (prepared.map(|p| p.0), st)
}

/// The layout of `SELECT * WHERE { tps }`.
fn bgp_layout(tps: &[TriplePattern]) -> VarLayout {
    VarLayout::build(&GraphPattern::Bgp(tps.to_vec()))
}

/// A plan as `prepare_bgp` chose it: the left-deep order and the bushy
/// tree, if any.
type Plan = (Vec<usize>, Option<JoinTree>);

/// The candidate sets and the plan `prepare_bgp` hands the executors under
/// `policy` for `tps` in `layout` (`None` when the BGP is empty or
/// trivial), with the decisions it counted.
fn prepared_under<S: TripleSource>(
    d: &Dictionary,
    store: &S,
    tree: &VsTree,
    tps: &[TriplePattern],
    layout: &VarLayout,
    policy: VsPolicy,
) -> (Option<(Candidates, Plan)>, VsStats) {
    let none = FilterEstimates::default();
    prepared_est_under(d, store, tree, tps, layout, &none, policy)
}

/// [`prepared_under`] for a BGP into which FILTER conjuncts with the filter
/// `estimates` are pushed (`prepare_bgp_est`, as module `filter_push`
/// calls it).
fn prepared_est_under<S: TripleSource>(
    d: &Dictionary,
    store: &S,
    tree: &VsTree,
    tps: &[TriplePattern],
    layout: &VarLayout,
    estimates: &FilterEstimates,
    policy: VsPolicy,
) -> (Option<(Candidates, Plan)>, VsStats) {
    let ev = Evaluator::with_vstree(d, store, tree).with_vs_policy(policy);
    reset_vs_stats();
    let prepared = match ev.prepare_bgp_est(tps, layout, &HashMap::new(), estimates, false) {
        PreparedBgp::Plan(p) => Some((p.cands, (p.exec.order, p.exec.tree))),
        _ => None,
    };
    (prepared, vs_stats())
}

/// `Auto`'s sets (`got`) are `Tree`'s (`want`) wherever `Auto` computes
/// one, and it computes all of them but the seeds it declined (`st`).
fn assert_same_where_computed(
    got: &Option<Candidates>,
    want: &Option<Candidates>,
    st: VsStats,
    what: &str,
) {
    match (got, want) {
        (Some(got), Some(want)) => {
            for (v, set) in got {
                assert_eq!(Some(set), want.get(v), "{what}: var {v}");
            }
            assert_eq!(
                (want.len() - got.len()) as u64,
                st.declined(),
                "{what}: only the declined seeds are missing"
            );
            assert!(got.keys().all(|v| want.contains_key(v)), "{what}");
        }
        (got, want) => assert_eq!(got.is_none(), want.is_none(), "{what}"),
    }
}

/// The rows of `SELECT * WHERE { tps }` under `policy`, in solution order.
fn rows_under(
    d: &Dictionary,
    store: &TripleStore,
    tree: &VsTree,
    tps: &[TriplePattern],
    policy: VsPolicy,
) -> Vec<Vec<Option<String>>> {
    let q = crate::parser::sparql::parse(&select_text(tps)).unwrap();
    let ev = Evaluator::with_vstree(d, store, tree).with_vs_policy(policy);
    match ev.evaluate(&q).unwrap() {
        QueryResult::Select(rs) => rs.rows,
        other => panic!("not a SELECT result: {other:?}"),
    }
}

fn select_text(tps: &[TriplePattern]) -> String {
    let term = |t: &PatternTerm| match t {
        PatternTerm::Var(v) => format!("?{v}"),
        PatternTerm::Term(t) => t.to_string(),
    };
    let body: Vec<String> = tps
        .iter()
        .map(|tp| {
            format!(
                "{} {} {} .",
                term(&tp.subject),
                term(&tp.predicate),
                term(&tp.object)
            )
        })
        .collect();
    format!("SELECT * WHERE {{ {} }}", body.join(" "))
}

fn sorted(mut rows: Vec<Vec<Option<String>>>) -> Vec<Vec<Option<String>>> {
    rows.sort();
    rows
}

#[test]
fn the_data_has_predicates_sharing_a_bit() {
    // Otherwise the bit classes below would all be single predicates.
    let (d, _) = graph(1);
    let ids: Vec<u32> = (0..PREDICATES)
        .map(|i| d.predicate_id(&predicate(i).dict_key()).unwrap())
        .collect();
    let shared = ids.iter().any(|&p| {
        ids.iter().any(|&q| {
            q != p
                && Signature::predicate_bit(p, EdgeDir::Out)
                    == Signature::predicate_bit(q, EdgeDir::Out)
        })
    });
    assert!(shared);
}

#[test]
fn auto_computes_the_trees_sets_and_never_reads_a_disk_tree() {
    for seed in 1..=4u64 {
        let (d, store) = graph(seed);
        let tmp = TempDir::new("exact");
        let mem = VsTree::build(entries(&store));
        let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
        let mut rng = Rng(seed * 7919 + 13);
        let mut decisions = VsStats::default();
        for i in 0..150 {
            let tps = bgp(&mut rng);
            for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
                let (want, _) = candidates_under(&d, &store, tree, &tps, VsPolicy::Tree);
                // Both ways of testing a bit class give the same sets.
                for forced in [Some(true), Some(false)] {
                    FORCE_LISTS.with(|f| f.set(forced));
                    let (got, st) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
                    FORCE_LISTS.with(|f| f.set(None));
                    let what = format!("seed {seed} bgp {i} ({kind}, lists {forced:?})");
                    assert_same_where_computed(&got, &want, st, &what);
                }
                let pages = tree.disk_pages_read();
                let (got, st) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
                let what = format!("seed {seed} bgp {i} ({kind}): {}", select_text(&tps));
                assert_same_where_computed(&got, &want, st, &what);
                // The graph is far below the seed limit: one-pattern
                // declines only.
                assert_eq!(st.declined_large, 0, "{what}");
                decisions.declined_single += st.declined_single;
                if kind == "disk" {
                    assert_eq!(tree.disk_pages_read(), pages, "Auto read the disk tree");
                    assert_eq!(st.tree_reads(), 0);
                    decisions.skipped += st.skipped;
                    decisions.store_checked += st.store_checked;
                    decisions.listed += st.listed;
                }
                // Deterministic: the same decisions again.
                let (again, st2) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
                assert_eq!((again, st2), (got, st));
            }
            if i % 5 == 0 {
                // Same plans, so the same solutions in the same order; and
                // the same answers without the tree.
                for tree in [&mem, &disk] {
                    let want = rows_under(&d, &store, tree, &tps, VsPolicy::Tree);
                    assert_eq!(rows_under(&d, &store, tree, &tps, VsPolicy::Auto), want);
                    assert_eq!(
                        sorted(rows_under(&d, &store, tree, &tps, VsPolicy::Off)),
                        sorted(want)
                    );
                }
            }
        }
        // Every kind of decision was exercised.
        assert!(decisions.skipped > 0 && decisions.store_checked > 0 && decisions.listed > 0);
        assert!(decisions.declined_single > 0);
    }
}

#[test]
fn after_deletes_auto_stays_sound_and_never_looser_than_the_tree() {
    for seed in 5..=7u64 {
        let (d, mut store) = graph(seed);
        let tmp = TempDir::new("stale");
        // Trees of the data before the deletes: a superset of every entity's
        // signature afterwards (as a database keeps its tree on a delete).
        let mem = VsTree::build(entries(&store));
        let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
        let mut rng = Rng(seed * 104_729 + 3);
        let all: Vec<IdTriple> = TripleSource::iter_all(&store);
        for t in all {
            if rng.chance(30) {
                store.remove(t);
            }
        }
        for i in 0..150 {
            let tps = bgp(&mut rng);
            // In memory, Auto only skips exact refinements: equal sets
            // (wherever it computes one).
            let (want, _) = candidates_under(&d, &store, &mem, &tps, VsPolicy::Tree);
            let (got, st) = candidates_under(&d, &store, &mem, &tps, VsPolicy::Auto);
            let what = format!("seed {seed} bgp {i} (memory)");
            assert_same_where_computed(&got, &want, st, &what);
            // On disk, Auto tests the current store: the walk's sets minus
            // the stale entries.
            let (want, _) = candidates_under(&d, &store, &disk, &tps, VsPolicy::Tree);
            let (got, st) = candidates_under(&d, &store, &disk, &tps, VsPolicy::Auto);
            match (&got, &want) {
                (Some(got), Some(want)) => {
                    // A variable the walk seeds is seeded by Auto too, unless
                    // Auto declined its seed.
                    assert!(got.keys().all(|v| want.contains_key(v)));
                    assert_eq!((want.len() - got.len()) as u64, st.declined());
                    for (v, set) in got {
                        let tree_set = &want[v];
                        assert!(
                            set.iter().all(|x| tree_set.binary_search(x).is_ok()),
                            "seed {seed} bgp {i}: var {v} not a subset"
                        );
                    }
                }
                (a, b) => assert_eq!(a.is_none(), b.is_none()),
            }
            // Same answers under every policy.
            let want = sorted(rows_under(&d, &store, &disk, &tps, VsPolicy::Off));
            for p in [VsPolicy::Tree, VsPolicy::Auto] {
                assert_eq!(sorted(rows_under(&d, &store, &disk, &tps, p)), want);
                assert_eq!(sorted(rows_under(&d, &store, &mem, &tps, p)), want);
            }
        }
    }
}

#[test]
fn an_empty_tree_filters_nothing_under_any_policy() {
    let (d, store) = graph(9);
    let tmp = TempDir::new("empty");
    let mem = VsTree::new();
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), Vec::new()).unwrap();
    let mut rng = Rng(77);
    for _ in 0..60 {
        let tps = bgp(&mut rng);
        for tree in [&mem, &disk] {
            let (off, _) = candidates_under(&d, &store, tree, &tps, VsPolicy::Off);
            let (auto, _) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
            let (walk, _) = candidates_under(&d, &store, tree, &tps, VsPolicy::Tree);
            assert_eq!(auto, off);
            assert_eq!(walk, off);
        }
    }
}

#[test]
fn retain_sorted_equals_a_binary_search_filter() {
    let mut rng = Rng(4242);
    for round in 0..600 {
        // (As many of both, few members, a small set.)
        let most = [(400, 400), (8, 400), (400, 8)][round % 3];
        let mut members: Vec<u32> = (0..rng.below(most.0))
            .map(|_| rng.below(1000) as u32)
            .collect();
        members.sort_unstable();
        members.dedup();
        let mut set: Vec<u32> = (0..rng.below(most.1))
            .map(|_| rng.below(1000) as u32)
            .collect();
        set.sort_unstable();
        set.dedup();
        let want: Vec<u32> = set
            .iter()
            .copied()
            .filter(|x| members.binary_search(x).is_ok())
            .collect();
        // A candidate set of the query's own, and one the store has lent.
        let lent = Arc::new(set.clone());
        for mut cands in [Arc::new(set.clone()), Arc::clone(&lent)] {
            narrow(&mut cands, &members);
            assert_eq!(*cands, want);
        }
        assert_eq!(*lent, set, "the store's is as it was");
        retain_sorted(&mut set, &members);
        assert_eq!(set, want);
    }
}

/// The bits of a long list tell its members as a search does: close together
/// and far apart, in clusters, up to the last id, and for lists that begin or
/// end elsewhere.
#[test]
fn long_lists_are_intersected_by_their_bits() {
    let mut rng = Rng(77);
    let mut by_bits = [0, 0];
    for round in 0..240 {
        // (The ids lie so far apart at most, in runs of so many.)
        let (gap, run) = [(1, 1), (3, 1), (40, 1), (400, 1), (200, 60)][round % 5];
        let mut list = |most: usize| -> Vec<u32> {
            let len = rng.below(most);
            let first = [0, 5000, u32::MAX - 100_000][round % 3] + rng.below(3000) as u32;
            let mut ids: Vec<u32> = Vec::new();
            let mut at = first;
            while ids.len() < len {
                ids.push(at);
                let far = rng.below(run) == 0;
                let step = 1 + if far { rng.below(gap) as u32 } else { 0 };
                match at.checked_add(step) {
                    Some(next) => at = next,
                    None => break,
                }
            }
            ids
        };
        let (set, members) = (list(6000), list([6000, 300][round / 3 % 2]));
        let want: Vec<u32> = set
            .iter()
            .copied()
            .filter(|x| members.binary_search(x).is_ok())
            .collect();
        assert_eq!(in_both(&set, &members), want, "round {round}");
        assert_eq!(in_both(&members, &set), want, "round {round}");
        let bits = IdBits::of(&members, &set);
        by_bits[usize::from(bits.is_some())] += 1;
        if let Some(bits) = bits {
            assert!(set
                .iter()
                .all(|&x| bits.holds(x) == members.binary_search(&x).is_ok()));
            assert!(bits.words.len() <= (set.len() + members.len()) / 2);
        }
        let mut kept = set;
        retain_sorted(&mut kept, &members);
        assert_eq!(kept, want, "round {round}");
    }
    assert!(by_bits.iter().all(|&n| n > 40), "{by_bits:?}");
    assert_eq!(in_both(&[], &[1]), vec![]);
}

/// What [`Evaluator::with_class_members`] lends for `class`.
fn class_members<S: TripleSource>(ev: &Evaluator<'_, S>, class: &BitClass) -> Vec<u32> {
    let mut lent = Vec::new();
    ev.with_class_members(class, &mut |members| lent.push(members.to_vec()));
    assert_eq!(lent.len(), 1, "lent once");
    lent.remove(0)
}

/// Check [`Evaluator::with_class_members`] (each of the store's sorted lists
/// cut at its first literal id) against a filter of every id of the lists,
/// then a sort. Returns whether the filter dropped an id and whether the
/// class has several predicates.
fn check_class_members<S: TripleSource>(
    ev: &Evaluator<'_, S>,
    class: &BitClass,
    what: &str,
) -> (bool, bool) {
    let mut listed: Vec<u32> = Vec::new();
    for &p in &class.preds {
        listed.extend(match class.dir {
            EdgeDir::Out => ev.store.subs_by_p(p),
            EdgeDir::In => ev.store.objs_by_p(p),
        });
    }
    let mut want = listed.clone();
    want.retain(|&x| is_entity_id(x));
    want.sort_unstable();
    want.dedup();
    let what = format!("{what} {:?} {:?}", class.dir, class.preds);
    assert_eq!(class_members(ev, class), want, "{what}");
    (want.len() < listed.len(), class.preds.len() > 1)
}

/// The members of every predicate bit's class, in both directions, are the
/// entities of the class's lists, sorted and distinct: on one store, on
/// shards (lists gathered and re-sorted), on the on-disk store (Stream
/// mode's backend and its committed store) and through a transaction's
/// overlay (lists merged; in memory and on disk), with literal objects and
/// predicates sharing a bit.
#[test]
fn bit_class_members_are_the_entities_of_the_lists() {
    let (mut cut, mut multi, mut multi_cut) = (0, 0, 0);
    for seed in 1..=6u64 {
        let (d, store) = graph(seed);
        let triples: Vec<IdTriple> = TripleSource::iter_all(&store);
        let sharded = crate::cluster::ShardedStore::from_triples(3, triples.iter().copied());
        let tmp = TempDir::new("members");
        let ds = crate::kvstore::DiskStore::open(tmp.0.join("kvstore.kv"), 64).unwrap();
        let mut disk = crate::kvstore::DiskTriples::new(ds).unwrap();
        disk.insert_many(triples.iter().copied()).unwrap();
        // A transaction's view: some triples removed, some added.
        let id = |t: &Term| d.term_id(t).unwrap();
        let pred = |i: usize| d.predicate_id(&predicate(i).dict_key()).unwrap();
        let mut rng = Rng(seed * 6151 + 1);
        let mut changes = Vec::new();
        for &t in &triples {
            if rng.chance(30) {
                changes.push((false, t));
            }
        }
        for _ in 0..300 {
            let s = id(&entity(rng.below(ENTITIES)));
            let o = if rng.chance(25) {
                id(&literal(rng.below(LITERALS)))
            } else {
                id(&entity(rng.below(ENTITIES)))
            };
            changes.push((true, IdTriple::new(s, pred(rng.below(PREDICATES)), o)));
        }
        let mut overlay = crate::store::Overlay::new();
        for &(add, t) in &changes {
            if add {
                overlay.insert(&store, t);
            } else {
                overlay.remove(&store, t);
            }
        }
        let view = overlay.view(&store);
        let one = Evaluator::new(&d, &store);
        let shards = Evaluator::new(&d, &sharded);
        let txn = Evaluator::new(&d, &view);
        let mut tally = |(c, m): (bool, bool)| {
            cut += usize::from(c);
            multi += usize::from(m);
            multi_cut += usize::from(c && m);
        };
        // The classes of every predicate bit in both directions, of the
        // store and of the transaction's view.
        let (mut classes, mut txn_classes) = (Vec::new(), Vec::new());
        for i in 0..PREDICATES {
            for dir in [EdgeDir::Out, EdgeDir::In] {
                let mut bit = Signature::new();
                bit.encode_query_edge(Some(pred(i)), None, dir);
                let what = format!("seed {seed} p{i}");
                for class in one.predicate_bit_classes(&bit).into_iter().flatten() {
                    classes.push((what.clone(), class));
                }
                for class in txn.predicate_bit_classes(&bit).into_iter().flatten() {
                    txn_classes.push((what.clone(), class));
                }
            }
        }
        let committed = Evaluator::new(&d, disk.disk_store().unwrap());
        let stream = Evaluator::new(&d, &disk);
        for (what, class) in &classes {
            tally(check_class_members(&one, class, what));
            tally(check_class_members(&shards, class, what));
            tally(check_class_members(
                &committed,
                class,
                &format!("{what} (disk store)"),
            ));
            tally(check_class_members(
                &stream,
                class,
                &format!("{what} (disk)"),
            ));
        }
        for (what, class) in &txn_classes {
            tally(check_class_members(&txn, class, &format!("{what} (txn)")));
        }
        // The same transaction on the disk store.
        disk.begin().unwrap();
        for &(add, t) in &changes {
            if add {
                disk.insert_triple(t).unwrap();
            } else {
                disk.remove_triple(t).unwrap();
            }
        }
        let disk_txn = Evaluator::new(&d, &disk);
        for (what, class) in &txn_classes {
            tally(check_class_members(
                &disk_txn,
                class,
                &format!("{what} (disk txn)"),
            ));
        }
        assert!(disk.rollback());
    }
    // Lists with literals cut, classes of several predicates, and both.
    assert!(
        cut > 100 && multi > 100 && multi_cut > 20,
        "{cut} cut, {multi} multi, {multi_cut} both"
    );
}

/// The cut falls exactly between `LITERAL_FIRST_ID - 1` (an entity) and
/// `LITERAL_FIRST_ID` (a literal), in both directions (a list is ids, a
/// subject list included) and with several predicates.
#[test]
fn bit_class_members_cut_at_the_first_literal_id() {
    let lf = LITERAL_FIRST_ID;
    let edge = [lf - 2, lf - 1, lf, lf + 1, 2 * lf - 1];
    let mut triples = Vec::new();
    for (i, &x) in (0u32..).zip(&edge) {
        triples.push(IdTriple::new(i, 1, x)); // objects across the edge
        triples.push(IdTriple::new(x, 2, 10 + i)); // subjects across it
    }
    triples.extend([
        IdTriple::new(5, 3, lf - 1),
        IdTriple::new(6, 3, lf),
        IdTriple::new(7, 3, 3),
    ]);
    let mut store = TripleStore::new();
    store.bulk_load(triples.iter().copied());
    let sharded = crate::cluster::ShardedStore::from_triples(2, triples);
    let d = Dictionary::new();
    let one = Evaluator::new(&d, &store);
    let shards = Evaluator::new(&d, &sharded);
    let cases: [(EdgeDir, &[PredId], Vec<u32>); 6] = [
        (EdgeDir::In, &[1], vec![lf - 2, lf - 1]),
        (EdgeDir::In, &[1, 3], vec![3, lf - 2, lf - 1]),
        (EdgeDir::In, &[2, 3], vec![3, 10, 11, 12, 13, 14, lf - 1]),
        (EdgeDir::Out, &[2], vec![lf - 2, lf - 1]),
        (EdgeDir::Out, &[1, 2], vec![0, 1, 2, 3, 4, lf - 2, lf - 1]),
        (EdgeDir::Out, &[3], vec![5, 6, 7]),
    ];
    for (dir, preds, want) in cases {
        let class = BitClass {
            dir,
            preds: preds.to_vec(),
            card: 0,
        };
        let what = format!("{dir:?} {preds:?}");
        assert_eq!(class_members(&one, &class), want, "{what}");
        assert_eq!(class_members(&shards, &class), want, "{what}");
        check_class_members(&one, &class, &what);
    }
}

/// A star of constant edges on `?a` (`?a p o` / `s p ?a`), its constants
/// taken from triples of the store so that it often has solutions.
fn star(rng: &mut Rng, triples: &[IdTriple], d: &Dictionary) -> Vec<TriplePattern> {
    let term = |id: u32| d.term(id).map(|t| t.to_string()).unwrap();
    let parse_term = |s: String| crate::parser::ntriples::parse_term(&s).unwrap();
    let pred = |id: u32| d.pred(id).map(|t| t.to_string()).unwrap();
    let n = 1 + rng.below(3);
    let anchor = triples[rng.below(triples.len())];
    (0..n)
        .map(|_| {
            // Mostly edges of the anchor's subject (non-empty stars).
            let t = if rng.chance(70) {
                let own: Vec<&IdTriple> = triples.iter().filter(|t| t.sub == anchor.sub).collect();
                *own[rng.below(own.len())]
            } else {
                triples[rng.below(triples.len())]
            };
            let p = PatternTerm::Term(Term::iri(pred(t.pred).trim_matches(['<', '>']).to_string()));
            if rng.chance(75) {
                TriplePattern {
                    subject: PatternTerm::Var("a".into()),
                    predicate: p,
                    object: PatternTerm::Term(parse_term(term(t.obj))),
                }
            } else {
                TriplePattern {
                    subject: PatternTerm::Term(parse_term(term(t.sub))),
                    predicate: p,
                    object: PatternTerm::Var("a".into()),
                }
            }
        })
        .collect()
}

#[test]
fn shortcuts_give_the_plain_plans_rows_in_order() {
    for seed in 11..=14u64 {
        let (d, store) = graph(seed);
        let triples: Vec<IdTriple> = TripleSource::iter_all(&store);
        let tmp = TempDir::new("plain");
        let mem = VsTree::build(entries(&store));
        let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
        let mut rng = Rng(seed * 31 + 7);
        let mut stars = 0;
        for i in 0..200 {
            let tps = if i % 2 == 0 {
                star(&mut rng, &triples, &d)
            } else {
                bgp(&mut rng)
            };
            for tree in [&mem, &disk] {
                for policy in [VsPolicy::Auto, VsPolicy::Tree, VsPolicy::Off] {
                    PLAIN_PLANS.with(|f| f.set(true));
                    let want = rows_under(&d, &store, tree, &tps, policy);
                    PLAIN_PLANS.with(|f| f.set(false));
                    let got = rows_under(&d, &store, tree, &tps, policy);
                    assert_eq!(got, want, "seed {seed} query {i}: {}", select_text(&tps));
                    // Candidate lookups wherever a candidate set exists.
                    ALWAYS_LOOK_UP.with(|f| f.set(true));
                    let looked_up = rows_under(&d, &store, tree, &tps, policy);
                    ALWAYS_LOOK_UP.with(|f| f.set(false));
                    assert_eq!(looked_up, want, "seed {seed} query {i} (lookups)");
                    if i % 2 == 0 && !got.is_empty() {
                        stars += 1;
                    }
                }
            }
        }
        assert!(stars > 50, "too few stars with solutions: {stars}");
    }
}

// ---- declined seeds (vs-seed) --------------------------------------------

/// A random BGP of 1–`max` patterns over the variables `?a`–`?h`, mostly
/// constant predicates between variables (so many variables have no set
/// and are seeds), some constant neighbours, now and then a predicate
/// variable (`?p`, `?q`, `?r`).
fn wide_bgp(rng: &mut Rng, max: usize) -> Vec<TriplePattern> {
    let node_var = |rng: &mut Rng| {
        PatternTerm::Var(["a", "b", "c", "d", "e", "f", "g", "h"][rng.below(8)].into())
    };
    let n = 1 + rng.below(max);
    (0..n)
        .map(|_| {
            let subject = if rng.chance(92) {
                node_var(rng)
            } else {
                PatternTerm::Term(entity(rng.below(ENTITIES)))
            };
            let predicate = if rng.chance(90) {
                let bound = if rng.chance(60) { 12 } else { PREDICATES };
                PatternTerm::Term(predicate(rng.below(bound)))
            } else {
                PatternTerm::Var(["p", "q", "r"][rng.below(3)].into())
            };
            let object = match rng.below(20) {
                0..=15 => node_var(rng),
                16..=18 => PatternTerm::Term(entity(rng.below(ENTITIES))),
                _ => PatternTerm::Term(literal(rng.below(LITERALS))),
            };
            TriplePattern {
                subject,
                predicate,
                object,
            }
        })
        .collect()
}

/// `tps` plus 22 all-variable patterns over 66 other variables: a layout of
/// more than 64 variables, which makes the optimizer plan `tps` greedily
/// however few patterns it has.
fn wide_layout(tps: &[TriplePattern]) -> VarLayout {
    let mut all = tps.to_vec();
    for i in 0..22 {
        let v = |c: &str| PatternTerm::Var(format!("{c}{i}"));
        all.push(TriplePattern {
            subject: v("x"),
            predicate: v("y"),
            object: v("z"),
        });
    }
    let layout = VarLayout::build(&GraphPattern::Bgp(all));
    assert!(layout.len() > 64);
    layout
}

/// The planner `optimize_until` runs for `n` patterns in `layout`.
fn planner_of(n: usize, layout: &VarLayout) -> &'static str {
    if n <= 1 {
        "none"
    } else if n <= 14 && layout.len() <= 64 {
        "dp"
    } else {
        "greedy"
    }
}

/// review vs-seed round 1: a seed `Auto` declines because the variable
/// occurs in one pattern only changes neither the plan nor a row, on every
/// planner — the left-deep and bushy DPs (≤ 14 patterns), the greedy
/// planner with 2-opt (15–20 patterns, and any BGP of a query with more
/// than 64 variables) — for both kinds of tree; the rows, in order, of both
/// executors for the BGPs small enough to evaluate quickly (up to 8
/// patterns; the greedy planner through the wide layout). (With no seed
/// declined as large, which the limit here rules out.)
#[test]
fn one_pattern_declines_keep_the_plan_and_the_rows_on_every_planner() {
    let _no_large = scoped_seed_limit(u64::MAX);
    for seed in 21..=23u64 {
        let (d, store) = graph(seed);
        let tmp = TempDir::new("single");
        let mem = VsTree::build(entries(&store));
        let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
        let mut rng = Rng(seed * 6007 + 1);
        // Declines per planner.
        let mut declined: BTreeMap<&str, u64> = BTreeMap::new();
        for i in 0..120 {
            let tps = wide_bgp(&mut rng, 20);
            let small = tps.len() <= 8;
            for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
                for layout in [bgp_layout(&tps), wide_layout(&tps)] {
                    let what = format!(
                        "seed {seed} bgp {i} ({kind}, {} vars): {}",
                        layout.len(),
                        select_text(&tps)
                    );
                    let (want, st_tree) =
                        prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Tree);
                    let (got, st) = prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Auto);
                    assert_eq!(st.declined_large, 0, "{what}");
                    assert_eq!(st.total(), st_tree.total(), "{what}");
                    assert_same_where_computed(
                        &got.as_ref().map(|g| g.0.clone()),
                        &want.as_ref().map(|w| w.0.clone()),
                        st,
                        &what,
                    );
                    assert_eq!(
                        got.as_ref().map(|g| &g.1),
                        want.as_ref().map(|w| &w.1),
                        "the plan differs: {what}"
                    );
                    *declined.entry(planner_of(tps.len(), &layout)).or_default() +=
                        st.declined_single;
                    // The materializing executor's rows, in order.
                    if small {
                        let rows = |policy| {
                            let ev =
                                Evaluator::with_vstree(&d, &store, tree).with_vs_policy(policy);
                            ev.eval_bgp(&tps, &layout)
                        };
                        assert_eq!(rows(VsPolicy::Auto), rows(VsPolicy::Tree), "{what}");
                    }
                }
                if small && i % 2 == 0 {
                    // Whole queries, both executors, rows in order.
                    for streaming in [false, true] {
                        let prev = force_streaming_on_this_thread(streaming);
                        let want = rows_under(&d, &store, tree, &tps, VsPolicy::Tree);
                        let got = rows_under(&d, &store, tree, &tps, VsPolicy::Auto);
                        force_streaming_on_this_thread(prev);
                        assert_eq!(got, want, "seed {seed} bgp {i} streaming {streaming}");
                    }
                }
            }
        }
        // Each planner met one-pattern variables, and declined them.
        for planner in ["dp", "greedy"] {
            assert!(
                declined.get(planner).copied().unwrap_or(0) > 0,
                "seed {seed}: no decline on the {planner} planner: {declined:?}"
            );
        }
    }
}

/// Random filter estimates for the node variables of a [`wide_bgp`] in
/// `layout`, with the FILTER text that pushes conjuncts of those kinds
/// (`= c`, `IN (…)`, a range comparison) into `SELECT * WHERE { tps }`.
fn random_filters(rng: &mut Rng, layout: &VarLayout) -> (FilterEstimates, Vec<String>) {
    let mut est = FilterEstimates::default();
    let mut text = Vec::new();
    for v in ["a", "b", "c", "d", "e", "f", "g", "h"] {
        let Some(&i) = layout.index.get(v) else {
            continue;
        };
        match rng.below(6) {
            0 => {
                est.note_eq(i, 1);
                text.push(format!("?{v} = {}", entity(rng.below(ENTITIES))));
            }
            1 => {
                let list: Vec<String> = (0..2 + rng.below(3))
                    .map(|_| entity(rng.below(ENTITIES)).to_string())
                    .collect();
                est.note_eq(i, list.len() as u32);
                text.push(format!("?{v} IN ({})", list.join(", ")));
            }
            2 => {
                est.note_range(i);
                text.push(format!("?{v} > {}", literal(rng.below(LITERALS))));
            }
            _ => {}
        }
    }
    (est, text)
}

/// The rows of `query` under `policy`, in solution order.
fn query_rows_under(
    d: &Dictionary,
    store: &TripleStore,
    tree: &VsTree,
    query: &str,
    policy: VsPolicy,
) -> Vec<Vec<Option<String>>> {
    let q = crate::parser::sparql::parse(query).unwrap();
    let ev = Evaluator::with_vstree(d, store, tree).with_vs_policy(policy);
    match ev.evaluate(&q).unwrap() {
        QueryResult::Select(rs) => rs.rows,
        other => panic!("not a SELECT result: {other:?}"),
    }
}

/// Integration of perf/vs-seed with perf/filter-plan: a FILTER conjunct
/// pushed into a BGP gives the optimizer filter estimates, and an equality
/// estimate's selectivity `k / NDV` reads the variable's distinct-value
/// estimate — which its candidate set caps — even where the variable
/// occurs in one pattern. So `Auto` declines no seed of a variable with an
/// equality estimate as single (`plan_reads_candidates`), and with random
/// estimates of every kind the plan stays `Tree`'s on every planner, its
/// sets `Tree`'s wherever computed, and the rows of whole queries with
/// those FILTERs `Tree`'s in order under both executors. Fails with the
/// equality rule removed (an estimated plan differs).
#[test]
fn pushed_filter_estimates_keep_the_plan_on_every_planner() {
    let _no_large = scoped_seed_limit(u64::MAX);
    for seed in 81..=83u64 {
        let (d, store) = graph(seed);
        let tmp = TempDir::new("estimates");
        let mem = VsTree::build(entries(&store));
        let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
        let mut rng = Rng(seed * 7919 + 3);
        // Seeds kept only because of an equality estimate, per planner;
        // one-pattern declines under estimates.
        let mut kept: BTreeMap<&str, u64> = BTreeMap::new();
        let mut declined = 0;
        for i in 0..120 {
            let tps = wide_bgp(&mut rng, 20);
            for layout in [bgp_layout(&tps), wide_layout(&tps)] {
                let (est, _) = random_filters(&mut rng, &layout);
                let unfiltered = SeedOccurrences::new(&tps, &layout, &FilterEstimates::default());
                for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
                    let what = format!(
                        "seed {seed} bgp {i} ({kind}, {} vars): {} {est:?}",
                        layout.len(),
                        select_text(&tps)
                    );
                    let (want, st_tree) =
                        prepared_est_under(&d, &store, tree, &tps, &layout, &est, VsPolicy::Tree);
                    let (got, st) =
                        prepared_est_under(&d, &store, tree, &tps, &layout, &est, VsPolicy::Auto);
                    assert_eq!(st.declined_large, 0, "{what}");
                    assert_eq!(st.total(), st_tree.total(), "{what}");
                    assert_same_where_computed(
                        &got.as_ref().map(|g| g.0.clone()),
                        &want.as_ref().map(|w| w.0.clone()),
                        st,
                        &what,
                    );
                    assert_eq!(
                        got.as_ref().map(|g| &g.1),
                        want.as_ref().map(|w| &w.1),
                        "the plan differs: {what}"
                    );
                    declined += st.declined_single;
                    if let Some((sets, _)) = &got {
                        let planner = planner_of(tps.len(), &layout);
                        for &v in sets.keys() {
                            if est.has_equality(v)
                                && !unfiltered.plan_reads(v)
                                && candidates_from_pass1(&d, &store, &tps, &layout, v).is_none()
                            {
                                *kept.entry(planner).or_default() += 1;
                            }
                        }
                    }
                }
            }
            if tps.len() <= 6 && i % 2 == 0 {
                // Whole queries with those FILTERs, both executors, rows in
                // order.
                let layout = bgp_layout(&tps);
                let (_, filters) = random_filters(&mut rng, &layout);
                if filters.is_empty() {
                    continue;
                }
                let text = select_text(&tps);
                let query = format!(
                    "{} FILTER({}) }}",
                    text.strip_suffix(" }").unwrap(),
                    filters.join(" && ")
                );
                for tree in [&mem, &disk] {
                    for streaming in [false, true] {
                        let prev = force_streaming_on_this_thread(streaming);
                        let want = query_rows_under(&d, &store, tree, &query, VsPolicy::Tree);
                        let got = query_rows_under(&d, &store, tree, &query, VsPolicy::Auto);
                        force_streaming_on_this_thread(prev);
                        assert_eq!(got, want, "{query} streaming {streaming}");
                    }
                }
            }
        }
        for planner in ["dp", "greedy"] {
            assert!(
                kept.get(planner).copied().unwrap_or(0) > 0,
                "seed {seed}: no seed kept for an equality estimate on the {planner} planner: \
                 {kept:?}"
            );
        }
        assert!(declined > 0, "seed {seed}: no one-pattern decline");
    }
}

/// The set pass 1 (`candidates::generate`) gives variable `v` of `tps`.
fn candidates_from_pass1(
    d: &Dictionary,
    store: &TripleStore,
    tps: &[TriplePattern],
    layout: &VarLayout,
    v: usize,
) -> Option<Vec<u32>> {
    let tree = VsTree::build(Vec::new());
    let ev = Evaluator::with_vstree(d, store, &tree);
    let plans: Option<Vec<PatPlan>> = tps
        .iter()
        .map(|tp| ev.compile_pattern(tp, layout))
        .collect();
    candidates::generate(&plans?, store)
        .remove(&v)
        .map(Arc::unwrap_or_clone)
}

/// The greedy planner reads the sets of its nodes: a variable of one
/// subject/object slot is not one while another variable has two — but when
/// none has two, every variable is a node, and its seed is not declined as
/// single. `?x p ?x` (two slots, one pattern) is a node too.
#[test]
fn the_greedy_planner_keeps_the_seeds_of_its_nodes() {
    let _no_large = scoped_seed_limit(u64::MAX);
    let (d, store) = graph(31);
    let mem = VsTree::build(entries(&store));
    let var = |v: &str| PatternTerm::Var(v.into());
    let pat = |s: &str, p: usize, o: &str| TriplePattern {
        subject: var(s),
        predicate: PatternTerm::Term(predicate(p)),
        object: var(o),
    };
    // Disconnected one-slot variables only: all nodes on the greedy path.
    let lonely = vec![pat("a", 1, "b"), pat("c", 2, "e")];
    // One pattern, two slots of one variable, plus a one-slot variable.
    let self_loop = vec![pat("a", 1, "a"), pat("c", 2, "e")];
    for (tps, dp_declines, greedy_declines) in [(lonely, 2, 0), (self_loop, 2, 1)] {
        for (layout, want) in [
            (bgp_layout(&tps), dp_declines),
            (wide_layout(&tps), greedy_declines),
        ] {
            let what = format!("{} ({} vars)", select_text(&tps), layout.len());
            let (_, st) = prepared_under(&d, &store, &mem, &tps, &layout, VsPolicy::Auto);
            assert_eq!(st.declined_single, want, "{what}");
            assert_eq!(st.seeded, 2 - want, "{what}");
        }
    }
}

/// [`wide_bgp`] with node variables in predicate position too (*mixed*
/// variables: there they bind a hidden predicate-space slot, see
/// `VarLayout::pred_alias`) and now and then a pattern repeated.
fn mixed_bgp(rng: &mut Rng, max: usize) -> Vec<TriplePattern> {
    let mut tps = wide_bgp(rng, max);
    for tp in &mut tps {
        if rng.chance(25) {
            let v = ["a", "b", "c", "d", "e", "f", "g", "h"][rng.below(8)];
            tp.predicate = PatternTerm::Var(v.into());
        }
    }
    if rng.chance(30) {
        let again = tps[rng.below(tps.len())].clone();
        tps.push(again);
    }
    tps
}

/// review vs-seed round 2: `Auto` counts a variable's subject/object slots
/// only — its predicate-position occurrences are another (hidden) variable
/// for the planners — so with mixed variables and repeated patterns too the
/// one-pattern declines keep `Tree`'s plan on every planner, and its rows
/// in order under both executors.
#[test]
fn mixed_and_repeated_variables_keep_the_plan() {
    let _no_large = scoped_seed_limit(u64::MAX);
    let (d, store) = graph(71);
    let tmp = TempDir::new("mixed");
    let mem = VsTree::build(entries(&store));
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    let mut rng = Rng(7171);
    let (mut mixed, mut declined) = (0, 0);
    for i in 0..150 {
        let tps = mixed_bgp(&mut rng, 18);
        for layout in [bgp_layout(&tps), wide_layout(&tps)] {
            if !layout.pred_alias.is_empty() {
                mixed += 1;
            }
            for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
                let what = format!(
                    "bgp {i} ({kind}, {} vars): {}",
                    layout.len(),
                    select_text(&tps)
                );
                let (want, _) = prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Tree);
                let (got, st) = prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Auto);
                assert_eq!(st.declined_large, 0, "{what}");
                assert_same_where_computed(
                    &got.as_ref().map(|g| g.0.clone()),
                    &want.as_ref().map(|w| w.0.clone()),
                    st,
                    &what,
                );
                assert_eq!(
                    got.as_ref().map(|g| &g.1),
                    want.as_ref().map(|w| &w.1),
                    "the plan differs: {what}"
                );
                declined += st.declined_single;
                if tps.len() <= 8 {
                    let rows = |policy| {
                        let ev = Evaluator::with_vstree(&d, &store, tree).with_vs_policy(policy);
                        ev.eval_bgp(&tps, &layout)
                    };
                    assert_eq!(rows(VsPolicy::Auto), rows(VsPolicy::Tree), "{what}");
                }
            }
        }
        if tps.len() <= 6 {
            for streaming in [false, true] {
                let prev = force_streaming_on_this_thread(streaming);
                let want = rows_under(&d, &store, &mem, &tps, VsPolicy::Tree);
                let got = rows_under(&d, &store, &mem, &tps, VsPolicy::Auto);
                force_streaming_on_this_thread(prev);
                assert_eq!(got, want, "bgp {i} streaming {streaming}");
            }
        }
    }
    assert!(
        mixed > 20 && declined > 50,
        "{mixed} mixed, {declined} declined"
    );
}

/// review vs-seed round 1 (trigger): `Auto` neither walks an in-memory
/// tree nor lists posting lists for a variable of one pattern; `Tree` still
/// walks. Fails with the decline removed (the seed was walked / listed).
#[test]
fn auto_does_not_seed_a_one_pattern_variable() {
    let (d, store) = graph(41);
    let tmp = TempDir::new("trigger");
    let mem = VsTree::build(entries(&store));
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    // ?a in two patterns (a seed), ?b and ?c in one each.
    let q = |s: &str, p: usize, o: &str| TriplePattern {
        subject: PatternTerm::Var(s.into()),
        predicate: PatternTerm::Term(predicate(p)),
        object: PatternTerm::Var(o.into()),
    };
    let tps = vec![q("b", 1, "a"), q("a", 2, "x"), q("c", 3, "y")];
    let layout = bgp_layout(&tps);
    let (b, c) = (layout.index["b"], layout.index["c"]);
    for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
        let (got, st) = prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Auto);
        let (cands, _) = got.unwrap();
        assert_eq!(st.declined_single, 2, "{kind}");
        assert!(!cands.contains_key(&b) && !cands.contains_key(&c), "{kind}");
        if kind == "memory" {
            assert_eq!((st.seeded, st.tree_reads()), (1, 1), "{kind}");
        } else {
            assert_eq!((st.listed, st.tree_reads()), (1, 0), "{kind}");
        }
        let (got, st) = prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Tree);
        let (cands, _) = got.unwrap();
        assert_eq!((st.seeded, st.declined()), (3, 0), "{kind}");
        assert!(cands.contains_key(&b) && cands.contains_key(&c), "{kind}");
    }
}

/// The seed bound by brute force: per predicate bit of the query, the
/// distinct subjects (out) / objects (in) of every predicate with that bit,
/// summed; the least of those sums.
fn brute_force_bound(d: &Dictionary, store: &TripleStore, sig: &Signature) -> u64 {
    let triples: Vec<IdTriple> = TripleSource::iter_all(store);
    let limit = d.id_limit(Space::Predicate);
    let mut bound = u64::MAX;
    for dir in [EdgeDir::Out, EdgeDir::In] {
        for bit in sig.predicate_bits(dir).set_bits() {
            let mut sum = 0u64;
            for p in Space::Predicate.first_id()..limit {
                if Signature::predicate_bit(p, dir) != bit {
                    continue;
                }
                let ends: BTreeSet<u32> = triples
                    .iter()
                    .filter(|t| t.pred == p)
                    .map(|t| if dir == EdgeDir::Out { t.sub } else { t.obj })
                    .collect();
                sum += ends.len() as u64;
            }
            bound = bound.min(sum);
        }
    }
    bound
}

/// The predicate-bit signature of variable `v` in `tps` (its edges with a
/// constant predicate), as `refine_candidates_with_vstree` encodes a
/// variable without constant neighbours.
fn predicate_signature(d: &Dictionary, tps: &[TriplePattern], v: &str) -> Signature {
    let mut sig = Signature::new();
    for tp in tps {
        let PatternTerm::Term(Term::Iri(iri)) = &tp.predicate else {
            continue;
        };
        let Some(p) = d.predicate_id(&Term::iri(iri.clone()).dict_key()) else {
            continue;
        };
        if matches!(&tp.subject, PatternTerm::Var(x) if x == v) {
            sig.encode_query_edge(Some(p), None, EdgeDir::Out);
        }
        if matches!(&tp.object, PatternTerm::Var(x) if x == v) {
            sig.encode_query_edge(Some(p), None, EdgeDir::In);
        }
    }
    sig
}

/// `seed_bound` is the brute-force bound, never below the seed `Tree`
/// computes on a consistent tree, and `Auto` declines a seed exactly when
/// it exceeds the limit: at the bound it seeds (the same set as `Tree`),
/// one below it declines — and the answers stay `Tree`'s. On an
/// out-of-core tree one below the limit is listed after all (`Tree`'s set)
/// exactly when its listing price is within the BGP's cheapest start.
#[test]
fn a_seed_is_declined_exactly_above_the_limit() {
    let (d, store) = graph(51);
    let tmp = TempDir::new("large");
    let mem = VsTree::build(entries(&store));
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    let mut rng = Rng(5151);
    let (mut seeded, mut declined, mut priced) = (0, 0, 0);
    for i in 0..150 {
        let tps = wide_bgp(&mut rng, 6);
        let layout = bgp_layout(&tps);
        let (Some((tree_sets, _)), _) =
            prepared_under(&d, &store, &mem, &tps, &layout, VsPolicy::Tree)
        else {
            continue;
        };
        // The seeds: subject variables without a set from pass 1 whose plan
        // reads their set.
        let ev = Evaluator::with_vstree(&d, &store, &mem);
        let plans: Vec<PatPlan> = tps
            .iter()
            .map(|tp| ev.compile_pattern(tp, &layout).unwrap())
            .collect();
        let pass1 = candidates::generate(&plans, &store);
        let occurrences = SeedOccurrences::new(&tps, &layout, &FilterEstimates::default());
        let subjects: BTreeSet<&str> = tps
            .iter()
            .filter_map(|tp| match &tp.subject {
                PatternTerm::Var(v) => Some(v.as_str()),
                PatternTerm::Term(_) => None,
            })
            .collect();
        for v in subjects {
            let vidx = layout.index[v];
            let sig = predicate_signature(&d, &tps, v);
            if pass1.contains_key(&vidx) || sig.is_empty() || !occurrences.plan_reads(vidx) {
                continue;
            }
            let bound = ev.seed_bound(&sig);
            assert_eq!(bound, brute_force_bound(&d, &store, &sig), "bgp {i} ?{v}");
            assert!(bound >= tree_sets[&vidx].len() as u64, "bgp {i} ?{v}");
            // An out-of-core tree lists a seed above the limit after all
            // when the listing costs no more than the cheapest start.
            let pays_off = ev.listing_price(&sig, bound) <= cheapest_start(&plans, &store);
            for tree in [&mem, &disk] {
                let at = {
                    let _limit = scoped_seed_limit(bound);
                    prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Auto).0
                };
                assert_eq!(
                    at.unwrap().0.get(&vidx),
                    tree_sets.get(&vidx),
                    "bgp {i} ?{v}"
                );
                seeded += 1;
                if bound > 0 {
                    let _limit = scoped_seed_limit(bound - 1);
                    let (below, st) =
                        prepared_under(&d, &store, tree, &tps, &layout, VsPolicy::Auto);
                    if std::ptr::eq(tree, &disk) && pays_off {
                        assert_eq!(
                            below.unwrap().0.get(&vidx),
                            tree_sets.get(&vidx),
                            "bgp {i} ?{v}: listed"
                        );
                        priced += 1;
                        continue;
                    }
                    assert!(!below.unwrap().0.contains_key(&vidx), "bgp {i} ?{v}");
                    assert!(st.declined_large > 0, "bgp {i} ?{v}");
                    assert_eq!(
                        sorted(rows_under(&d, &store, tree, &tps, VsPolicy::Auto)),
                        sorted(rows_under(&d, &store, tree, &tps, VsPolicy::Tree)),
                        "bgp {i}: {}",
                        select_text(&tps)
                    );
                    declined += 1;
                }
            }
        }
    }
    assert!(
        seeded > 20 && declined > 20 && priced > 5,
        "{seeded} seeded, {declined} declined, {priced} listed above the limit"
    );
}

/// The store of the two shapes `Auto` treats apart on an out-of-core tree:
/// `A` and `B` give two populations of subjects that barely overlap (200
/// and 120, 20 shared); `K` links every subject of `A` to one of 50 films
/// `m`, two of which have the genre `G` (`<c>`).
fn two_populations() -> (Dictionary, TripleStore) {
    let mut d = Dictionary::new();
    let x: Vec<u32> = (0..300).map(|i| d.intern_term(&entity(i))).collect();
    let m: Vec<u32> = (0..50).map(|i| d.intern_term(&entity(1000 + i))).collect();
    let c = d.intern_term(&entity(2000));
    let l = d.intern_term(&literal(0));
    let [a, b, k, g] = [1, 2, 3, 4].map(|i| d.intern_predicate(&predicate(i).dict_key()));
    let mut triples = Vec::new();
    for (i, &s) in x.iter().enumerate() {
        if i < 200 {
            triples.push(IdTriple::new(s, a, l));
            triples.push(IdTriple::new(s, k, m[i % 50]));
        }
        if i >= 180 {
            triples.push(IdTriple::new(s, b, l));
        }
    }
    triples.push(IdTriple::new(m[0], g, c));
    triples.push(IdTriple::new(m[1], g, c));
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    (d, store)
}

/// Integration decision on perf/vs-seed (trigger): on an out-of-core tree
/// a seed above the limit is a listing, kept where its exact price is
/// within the BGP's cheapest start: `?x A ?a . ?x B ?b` (two populations,
/// no other start) is listed — `Tree`'s set, plan and rows in order under
/// both executors; with an anchored start (`?m G <c>`, two triples) it is
/// declined; inside `ASK` the same rule lists it (a walk that stops at its
/// first solution may still scan a whole population first); an in-memory
/// tree declines it as reviewed. Fails with the listing rule removed
/// (declined), applied to every tree, or not applied inside `ASK`.
#[test]
fn a_disk_seed_above_the_limit_is_listed_where_the_listing_pays_off() {
    let (d, store) = two_populations();
    let tmp = TempDir::new("populations");
    let mem = VsTree::build(entries(&store));
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    let ds = crate::kvstore::DiskStore::open(tmp.0.join("kvstore.kv"), 64).unwrap();
    let mut on_disk = crate::kvstore::DiskTriples::new(ds).unwrap();
    on_disk.insert_many(TripleSource::iter_all(&store)).unwrap();
    let _limit = scoped_seed_limit(10);
    let pat = |s: &str, p: usize, o: PatternTerm| TriplePattern {
        subject: PatternTerm::Var(s.into()),
        predicate: PatternTerm::Term(predicate(p)),
        object: o,
    };
    let var = |v: &str| PatternTerm::Var(v.into());
    let populations = vec![pat("x", 1, var("a")), pat("x", 2, var("b"))];
    let anchored = vec![
        pat("x", 1, var("a")),
        pat("x", 3, var("m")),
        pat("m", 4, PatternTerm::Term(entity(2000))),
    ];
    for (tps, disk_lists) in [(&populations, true), (&anchored, false)] {
        let layout = bgp_layout(tps);
        let x = layout.index["x"];
        for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
            let what = format!("{kind}: {}", select_text(tps));
            let (want, _) = prepared_under(&d, &store, tree, tps, &layout, VsPolicy::Tree);
            let (got, st) = prepared_under(&d, &store, tree, tps, &layout, VsPolicy::Auto);
            let (want, got) = (want.unwrap(), got.unwrap());
            if kind == "disk" && disk_lists {
                assert_eq!((st.listed, st.declined_large), (1, 0), "{what}");
                assert_eq!(got.0.get(&x), want.0.get(&x), "{what}");
                assert_eq!(got.0.get(&x).map(|set| set.len()), Some(20), "{what}");
                assert_eq!(got.1, want.1, "the plan differs: {what}");
                // A store lends the set it was listed to the next query.
                let (again, _) = prepared_under(&d, &store, tree, tps, &layout, VsPolicy::Auto);
                assert!(Arc::ptr_eq(&again.unwrap().0[&x], &got.0[&x]), "{what}");
                let [first, again] = [(); 2]
                    .map(|()| prepared_under(&d, &on_disk, tree, tps, &layout, VsPolicy::Auto));
                assert_eq!((first.1, again.1), (st, st), "{what}");
                let (first, again) = (first.0.unwrap(), again.0.unwrap());
                assert_eq!((&first.0, &first.1), (&got.0, &got.1), "{what}");
                assert_eq!((&again.0, &again.1), (&got.0, &got.1), "{what}");
                assert!(Arc::ptr_eq(&first.0[&x], &again.0[&x]), "{what}");
            } else {
                assert_eq!(st.declined_large, 1, "{what}");
                assert!(!got.0.contains_key(&x), "{what}");
            }
            for streaming in [false, true] {
                let prev = force_streaming_on_this_thread(streaming);
                let tree_rows = rows_under(&d, &store, tree, tps, VsPolicy::Tree);
                let auto_rows = rows_under(&d, &store, tree, tps, VsPolicy::Auto);
                force_streaming_on_this_thread(prev);
                if kind == "disk" && disk_lists {
                    assert_eq!(auto_rows, tree_rows, "{what} streaming {streaming}");
                } else {
                    assert_eq!(sorted(auto_rows), sorted(tree_rows), "{what}");
                }
            }
        }
    }
    // Inside ASK the same rule: listed on the out-of-core tree, declined on
    // the in-memory one, by both executors.
    let ask = crate::parser::sparql::parse(&format!(
        "ASK {{ ?x {} ?a . ?x {} ?b }}",
        predicate(1),
        predicate(2)
    ))
    .unwrap();
    for (kind, tree) in [("memory", &mem), ("disk", &disk)] {
        for streaming in [false, true] {
            let prev = force_streaming_on_this_thread(streaming);
            let ev = Evaluator::with_vstree(&d, &store, tree).with_vs_policy(VsPolicy::Auto);
            reset_vs_stats();
            let answer = ev.evaluate(&ask).unwrap();
            let st = vs_stats();
            force_streaming_on_this_thread(prev);
            assert!(matches!(answer, QueryResult::Ask(true)), "{answer:?}");
            assert_eq!(
                (st.listed, st.declined_large),
                if kind == "disk" { (1, 0) } else { (0, 1) },
                "ASK, {kind}, streaming {streaming}"
            );
        }
    }
}

/// With every seed above the limit (limit 0), random BGPs on an
/// out-of-core tree: every seed `Auto` lists is `Tree`'s, and where none is
/// declined the plan and the rows in order are `Tree`'s too — the listing
/// restores the plans of the policy before the large decline existed.
#[test]
fn disk_listings_above_the_limit_keep_the_trees_sets_and_plans() {
    let _limit = scoped_seed_limit(0);
    let (d, store) = graph(91);
    let tmp = TempDir::new("listings");
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    let mut rng = Rng(9191);
    let (mut listed, mut declined, mut equal_plans) = (0, 0, 0);
    for i in 0..300 {
        let tps = wide_bgp(&mut rng, 8);
        let layout = bgp_layout(&tps);
        let what = format!("bgp {i}: {}", select_text(&tps));
        let (want, _) = prepared_under(&d, &store, &disk, &tps, &layout, VsPolicy::Tree);
        let (got, st) = prepared_under(&d, &store, &disk, &tps, &layout, VsPolicy::Auto);
        assert_same_where_computed(
            &got.as_ref().map(|g| g.0.clone()),
            &want.as_ref().map(|w| w.0.clone()),
            st,
            &what,
        );
        listed += st.listed;
        declined += st.declined_large;
        if st.declined() == 0 {
            assert_eq!(
                got.as_ref().map(|g| &g.1),
                want.as_ref().map(|w| &w.1),
                "the plan differs: {what}"
            );
            if st.listed > 0 && tps.len() <= 6 {
                for streaming in [false, true] {
                    let prev = force_streaming_on_this_thread(streaming);
                    let want = rows_under(&d, &store, &disk, &tps, VsPolicy::Tree);
                    let got = rows_under(&d, &store, &disk, &tps, VsPolicy::Auto);
                    force_streaming_on_this_thread(prev);
                    assert_eq!(got, want, "{what} streaming {streaming}");
                }
                equal_plans += 1;
            }
        }
    }
    assert!(
        listed > 20 && declined > 20 && equal_plans > 10,
        "{listed} listed, {declined} declined, {equal_plans} compared in order"
    );
}

/// With every seed declined (limit 0: all but those the store bounds by 0,
/// which are empty) the answers are `Tree`'s under both executors; the
/// default limit is far above this graph's bounds (nothing declined as
/// large).
#[test]
fn declining_every_seed_keeps_the_answers() {
    let (d, store) = graph(61);
    let tmp = TempDir::new("all");
    let mem = VsTree::build(entries(&store));
    let disk = VsTree::build_disk(tmp.0.join("vstree.kv"), entries(&store)).unwrap();
    let mut rng = Rng(6161);
    let mut large = 0;
    for i in 0..80 {
        let tps = wide_bgp(&mut rng, 8);
        for tree in [&mem, &disk] {
            let (_, st) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
            assert_eq!(st.declined_large, 0, "default limit {SEED_LIMIT}");
            for streaming in [false, true] {
                let prev = force_streaming_on_this_thread(streaming);
                let want = sorted(rows_under(&d, &store, tree, &tps, VsPolicy::Tree));
                let (got, st) = {
                    let _all = scoped_seed_limit(0);
                    let (_, st) = candidates_under(&d, &store, tree, &tps, VsPolicy::Auto);
                    (rows_under(&d, &store, tree, &tps, VsPolicy::Auto), st)
                };
                force_streaming_on_this_thread(prev);
                assert_eq!(sorted(got), want, "bgp {i}: {}", select_text(&tps));
                large += st.declined_large;
            }
        }
    }
    assert!(large > 50, "{large} declined as large");
}
