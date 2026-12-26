//! Aggregates answered from the indexes and the statistics of a store, on
//! every store.
//!
//! * The statistics of `TripleSource` are exact: the number of triples, of
//!   different subjects, objects and predicates, and per predicate of
//!   different subjects and objects equal the ones counted from `iter_all` —
//!   in memory, sharded, on disk (Stream and Materialize) and in RocksDB
//!   (with `--features rocksdb`), after deletes that empty a subject, an
//!   object and a predicate, inside a transaction, after its rollback and
//!   its commit, and in the reopened store.
//! * Random aggregate queries return the same rows in the same order with
//!   the rules that read indexes and statistics and without them.
//! * So they do with the group sizes that a store keeps between queries, while
//!   triples are written, committed and rolled back in between, in the default
//!   graph and in named ones; and equal queries count the groups only once.
//! * The whole-predicate reads agree with the lists: `with_so_by_p` lends
//!   `so_by_p`, `object_counts` and `subject_runs`, on the stores that answer
//!   them, are the predicate's pairs counted by object and by subject, and
//!   `by_object` hands them out in the order of their objects.
//! * Counts over the triples that long predicates have in common are those of
//!   the evaluation, whatever earlier walks by object have left in memory.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use gstore::cluster::ShardedStore;
use gstore::kvstore::{DiskSource, DiskStore};
use gstore::parser::sparql;
use gstore::query::engine::{EvalStats, Evaluator, TopKOptions};
use gstore::store::read_scope::ReadScope;
use gstore::store::{
    keep_group_counts_from, Backend, ByObject, DistinctStat, GroupCounts, GroupSide, IdVisitor,
    ObjectCounts, Overlay, PairListVisitor, SubjectRuns, TripleSource,
};
use gstore::{Database, DiskQueryMode, IdTriple, OpenOptions};

// ---- helpers -----------------------------------------------------------------

/// SplitMix64.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }
}

/// A scratch directory, removed when dropped (also when the test fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "gstore_index_agg_{tag}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The stores keep the group sizes of every predicate, however small, for the
/// queries of this thread, until this is dropped.
struct KeepAll(u64);

impl KeepAll {
    fn new() -> KeepAll {
        KeepAll(keep_group_counts_from(0))
    }
}

impl Drop for KeepAll {
    fn drop(&mut self) {
        keep_group_counts_from(self.0);
    }
}

fn iri(name: &str) -> String {
    format!("<http://ex/{name}>")
}

/// The test data (N-Triples): random triples over 60 subjects and the
/// predicates `p0`…`p3`, objects of every kind (IRIs, literals with equal
/// values and different terms); `one` with one object and `key` with one
/// subject each; `wide`, whose objects' runs cross index leaves (three
/// objects with 1500 subjects each); and `solo`, a predicate, subject and
/// object of one triple.
fn data(seed: u64) -> String {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    let mut rng = Rng(seed);
    let mut out = String::new();
    let mut add = |s: String, p: &str, o: String| {
        out.push_str(&format!("{s} {} {o} .\n", iri(p)));
    };
    for _ in 0..900 {
        let s = iri(&format!("s{}", rng.below(60)));
        let p = format!("p{}", rng.below(4));
        let n = rng.below(12);
        let o = match rng.below(7) {
            0 => format!("\"{n}\"^^<{XSD}integer>"),
            1 => format!("\"0{n}\"^^<{XSD}integer>"),
            2 => format!("\"{n}.0\"^^<{XSD}decimal>"),
            3 => format!("\"w{n}\""),
            4 => format!("\"w{n}\"@en"),
            _ => iri(&format!("s{}", rng.below(80))),
        };
        add(s, &p, o);
    }
    for i in 0..40 {
        add(
            iri(&format!("s{i}")),
            "one",
            iri(&format!("s{}", rng.below(9))),
        );
        add(
            iri(&format!("s{}", rng.below(9))),
            "key",
            iri(&format!("k{i}")),
        );
    }
    for i in 0..1500 {
        for o in ["hub0", "hub1", "\"hub2\""] {
            let o = if o.starts_with('"') {
                o.to_string()
            } else {
                iri(o)
            };
            add(iri(&format!("w{}", rng.below(4000) + i)), "wide", o);
        }
    }
    add(iri("lone"), "solo", iri("only"));
    out
}

/// Updates of a transaction: a predicate, a subject and an object lose
/// their last triple, a predicate, a subject and objects are new, half of a
/// predicate goes, and a triple goes and comes back.
const UPDATES: &[&str] = &[
    "DELETE WHERE { ?s <http://ex/solo> ?o }",
    "DELETE WHERE { <http://ex/s3> ?p ?o }",
    "DELETE { ?s ?p <http://ex/hub1> } WHERE { ?s ?p <http://ex/hub1> }",
    "INSERT DATA { <http://ex/new> <http://ex/fresh> <http://ex/s1> , \"n\" , <http://ex/new> . \
     <http://ex/s1> <http://ex/p0> \"n\" . <http://ex/s2> <http://ex/one> \"n\" }",
    "DELETE { ?s <http://ex/p1> ?o } WHERE { ?s <http://ex/p1> ?o FILTER(isLiteral(?o)) }",
    "DELETE DATA { <http://ex/new> <http://ex/fresh> \"n\" }",
    "INSERT DATA { <http://ex/new> <http://ex/fresh> \"n\" }",
];

/// The data on disk, opened in `mode` (built on first use).
fn open_disk(dir: &Path, nt: &Path, mode: DiskQueryMode) -> Database {
    if !Database::is_disk(dir) {
        Database::build_disk(dir, &[nt]).unwrap();
    }
    Database::open_with(dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
}

/// Call `check` with every kind of store holding the data of `seed`, before,
/// inside and after transactions, and reopened; each with its label and the
/// database it belongs to.
fn on_every_store(tag: &str, seed: u64, check: &dyn Fn(&str, &Database, &dyn TripleSource)) {
    let tmp = TempDir::new(tag);
    let nt = tmp.path().join("data.nt");
    fs::write(&nt, data(seed)).unwrap();
    // A database through a rolled back and a committed transaction.
    let transactions = |name: &str, db: &mut Database| {
        check(name, db, db.backend());
        db.begin().unwrap();
        for u in UPDATES {
            db.query(u).unwrap();
        }
        check(&format!("{name}, in a transaction"), db, db.backend());
        db.rollback().unwrap();
        check(&format!("{name}, rolled back"), db, db.backend());
        db.begin().unwrap();
        for u in UPDATES {
            db.query(u).unwrap();
        }
        db.commit().unwrap();
        check(&format!("{name}, committed"), db, db.backend());
    };

    // In memory: the store, sharded, an overlay, the database.
    let mut db = Database::build_from_files("agg", &[&nt]).unwrap();
    check("TripleStore", &db, db.store());
    for shards in [1, 3] {
        let sharded = ShardedStore::from_store(shards, db.store());
        check(&format!("{shards} shards"), &db, &sharded);
    }
    let mut overlay = Overlay::new();
    churn(&mut overlay, db.store(), seed);
    check("overlay over memory", &db, &overlay.view(db.store()));
    transactions("memory", &mut db);
    drop(db);

    // On disk, in both modes; then the stores without a database over them.
    for (mode, name) in [
        (DiskQueryMode::Stream, "disk/stream"),
        (DiskQueryMode::Materialize, "disk/materialize"),
    ] {
        let dir = tmp.path().join(name.replace('/', "_"));
        let mut db = open_disk(&dir, &nt, mode);
        assert_eq!(
            matches!(db.backend(), Backend::Disk(_)),
            mode == DiskQueryMode::Stream
        );
        transactions(name, &mut db);
        drop(db);
        let db = open_disk(&dir, &nt, mode);
        check(&format!("{name}, reopened"), &db, db.backend());
    }
    let dir = tmp.path().join("disk_stream");
    let db = open_disk(&dir, &nt, DiskQueryMode::Materialize);
    let kv = tmp.path().join("copy.kv");
    drop(DiskStore::build_str(&kv, 256, &fs::read_to_string(&nt).unwrap()).unwrap());
    let store = DiskStore::open(&kv, 64).unwrap();
    check("DiskStore", &db, &store);
    let source = DiskSource::new(&store);
    check("DiskSource", &db, &source);
    let mut overlay = Overlay::new();
    churn(&mut overlay, &source, seed + 1);
    check("overlay over disk", &db, &overlay.view(&source));
    drop(db);

    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.path().join("rocks");
        drop(Database::build_rocksdb_from_files("agg", &dir, &[&nt]).unwrap());
        let mut db = Database::open_rocksdb(&dir).unwrap();
        assert!(matches!(db.backend(), Backend::Rocks(_)));
        let mut overlay = Overlay::new();
        churn(&mut overlay, db.backend(), seed + 2);
        check("overlay over rocksdb", &db, &overlay.view(db.backend()));
        transactions("rocksdb", &mut db);
        drop(db);
        let db = Database::open_rocksdb(&dir).unwrap();
        check("rocksdb, reopened", &db, db.backend());
    }
}

/// Random changes to `base` in `overlay`: removals of its triples, and
/// inserts that combine its subjects, predicates and objects.
fn churn<B: TripleSource + ?Sized>(overlay: &mut Overlay, base: &B, seed: u64) {
    let mut rng = Rng(seed);
    let all = base.iter_all();
    for _ in 0..500 {
        let mut any = || all[rng.below(all.len() as u32) as usize];
        let (a, b, c) = (any(), any(), any());
        if rng.below(3) > 0 {
            overlay.remove(base, a);
        } else {
            overlay.insert(base, IdTriple::new(a.sub, b.pred, c.obj));
        }
    }
}

// ---- the statistics are exact ---------------------------------------------------

fn distinct(ids: impl Iterator<Item = u32>) -> usize {
    ids.collect::<BTreeSet<u32>>().len()
}

/// Every statistic of `st` is the one counted from its triples.
fn check_statistics(ctx: &str, st: &dyn TripleSource) {
    let scope = ReadScope::enter();
    let all = st.iter_all();
    assert!(!all.is_empty(), "{ctx}: the store is empty");
    // Twice: an overlay memoizes what the first round computes.
    for round in 1..=2 {
        let ctx = format!("{ctx}, round {round}");
        assert_eq!(st.triple_count(), all.len() as u64, "{ctx}: triple_count");
        assert_eq!(
            st.distinct_subjects(),
            distinct(all.iter().map(|t| t.sub)),
            "{ctx}: distinct_subjects"
        );
        assert_eq!(
            st.distinct_objects(),
            distinct(all.iter().map(|t| t.obj)),
            "{ctx}: distinct_objects"
        );
        assert_eq!(
            st.num_predicates(),
            distinct(all.iter().map(|t| t.pred)),
            "{ctx}: num_predicates"
        );
        // Past the last predicate too: ids no triple has.
        let last = all.iter().map(|t| t.pred).max().unwrap();
        for p in 0..=last + 3 {
            let of_p = || all.iter().filter(move |t| t.pred == p);
            let ctx = format!("{ctx}, predicate {p}");
            assert_eq!(st.pred_card(p), of_p().count(), "{ctx}: pred_card");
            assert_eq!(st.count_so_by_p(p), of_p().count() as u64, "{ctx}: count");
            assert_eq!(
                st.pred_distinct_subj(p),
                distinct(of_p().map(|t| t.sub)),
                "{ctx}: pred_distinct_subj"
            );
            assert_eq!(
                st.pred_distinct_obj(p),
                distinct(of_p().map(|t| t.obj)),
                "{ctx}: pred_distinct_obj"
            );
        }
    }
    assert_eq!(scope.take_error(), None, "{ctx}: a read error was noted");
}

#[test]
fn the_statistics_are_exact_on_every_store() {
    on_every_store("statistics", 0xA66, &|ctx, _, st| check_statistics(ctx, st));
}

// ---- the whole-predicate reads -----------------------------------------------------

/// `subject_runs`, where the store has them, are the subjects of `pairs`, the
/// list of `p`, with their numbers of pairs, from any subject on: next to the
/// one before, or far from it.
fn check_subject_runs(ctx: &str, st: &dyn TripleSource, p: u32, pairs: &[(u32, u32)]) {
    let mut rng = Rng(u64::from(p) + 1);
    let last = pairs.last().map_or(0, |l| l.0);
    for far in [1, 4, last / 8 + 2, last + 2] {
        let Some(mut runs) = st.subject_runs(p) else {
            assert!(!ctx.starts_with("rocksdb"), "{ctx}: it has counters");
            return;
        };
        let mut from = 0;
        loop {
            let rest = &pairs[pairs.partition_point(|x| x.0 < from)..];
            let want = rest.first().map(|&(s, _)| {
                let n = rest.iter().take_while(|x| x.0 == s).count();
                (s, n as u64)
            });
            // Asked again it gives the same.
            for _ in 0..2 {
                assert_eq!(runs.seek(from), want, "{ctx}: subject_runs from {from}");
            }
            let Some((s, n)) = want else {
                break;
            };
            assert_eq!(st.count_o_by_sp(s, p), n, "{ctx}: count_o_by_sp");
            from = s + 1 + rng.below(far);
        }
    }
}

/// `by_object`, where the store has it, hands out `pairs`, the list of `p`, by
/// object and then subject, from any triple on: the next one, one of an object
/// near by or far off, or past the last.
fn check_by_object(ctx: &str, st: &dyn TripleSource, p: u32, pairs: &[(u32, u32)]) {
    let mut rng = Rng(u64::from(p) + 9);
    let mut want: Vec<(u32, u32)> = pairs.iter().map(|&(s, o)| (o, s)).collect();
    want.sort_unstable();
    let last = want.last().map_or(0, |l| l.0);
    for far in [0, 1, 4, last / 8 + 2, last + 2] {
        let Some(mut walk) = st.by_object(p) else {
            let has = ["rocksdb", "disk/stream", "DiskSource"];
            let has = has.iter().any(|name| ctx.starts_with(name));
            assert!(!has || ctx.contains("in a transaction"), "{ctx}: by_object");
            return;
        };
        let mut from = (0, 0);
        loop {
            let next = want[want.partition_point(|&t| t < from)..].first();
            // Asked again it gives the same.
            for _ in 0..2 {
                assert_eq!(walk.seek(from), next.copied(), "{ctx}: from {from:?}");
            }
            let Some(&(o, s)) = next else {
                break;
            };
            from = match rng.below(far + 1) {
                0 => (o, s + 1),
                by => (o + by, rng.below(last + 2)),
            };
        }
    }
}

/// `with_so_by_p` lends the list of `so_by_p`, once, and `object_counts`
/// counts it by object; returns whether the store answered every predicate.
fn check_predicate_reads(ctx: &str, st: &dyn TripleSource) -> bool {
    let scope = ReadScope::enter();
    let last = st.iter_all().iter().map(|t| t.pred).max().unwrap();
    let mut answered = true;
    // Past the last predicate too: ids no triple has.
    for p in 0..=last + 3 {
        let ctx = format!("{ctx}, predicate {p}");
        let list = st.so_by_p(p);
        let mut lent = Vec::new();
        st.with_so_by_p(p, &mut |l| {
            // The visitor may read the store.
            assert_eq!(st.count_so_by_p(p), l.len() as u64, "{ctx}: nested read");
            lent.push(l.to_vec());
        });
        assert!(lent == [list.clone()], "{ctx}: with_so_by_p");
        // At hand or not, it is the same list, and lent once.
        let at_hand = st.with_pairs_at_hand(p, &mut |l| {
            assert_eq!(st.count_so_by_p(p), l.len() as u64, "{ctx}: nested read");
            lent.push(l.to_vec());
        });
        assert_eq!(at_hand, lent.len() == 2, "{ctx}: with_pairs_at_hand");
        assert!(lent.iter().all(|l| *l == list), "{ctx}: with_pairs_at_hand");
        check_subject_runs(&ctx, st, p, &list);
        check_by_object(&ctx, st, p, &list);
        let mut want: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
        for &(s, o) in &list {
            let run = want.entry(o).or_insert((0, s));
            run.0 += 1;
            run.1 = run.1.min(s);
        }
        for ask in [false, true] {
            let Some(got) = st.object_counts(p, ask) else {
                answered = false;
                continue;
            };
            assert!(got.first_subs || !ask, "{ctx}: the subjects asked for");
            let want: Vec<(u32, u32, u32)> = want
                .iter()
                .map(|(&o, &(n, s))| (o, n, if got.first_subs { s } else { 0 }))
                .collect();
            let got: Vec<(u32, u32, u32)> = got
                .runs
                .iter()
                .map(|r| (r.obj, r.count, r.first_sub))
                .collect();
            assert!(
                got == want,
                "{ctx}: object_counts, subjects asked for: {ask}"
            );
        }
    }
    assert_eq!(scope.take_error(), None, "{ctx}: a read error was noted");
    answered
}

#[test]
fn whole_predicate_reads_equal_the_lists_on_every_store() {
    on_every_store("reads", 0xB0B, &|ctx, db, st| {
        let answered = check_predicate_reads(ctx, st);
        // The stores with an index by object count it, through every wrapper;
        // an overlay answers only for the predicates it does not change.
        let expected = ctx.starts_with("Disk")
            || ((ctx.starts_with("disk/stream") || ctx.starts_with("rocksdb"))
                && ctx != "disk/stream, in a transaction");
        assert_eq!(answered, expected, "{ctx}");
        if let Backend::Memory(store) = db.backend() {
            // The database's own list is lent, not a copy.
            for p in 0..store.num_predicates() as u32 {
                db.backend().with_so_by_p(p, &mut |l| {
                    assert!(std::ptr::eq(l, store.so_by_p(p)), "{ctx}: a copy was lent");
                });
            }
        }
    });
}

// ---- the same answers as without the rules ------------------------------------------

/// A store behind a reference, for an [`Evaluator`]; with `prices`, the lists
/// of predicate `p` cost `prices[p % 3]` where the store names a price, so
/// that a walk begins with lookups and goes on in a list, or never does.
struct Any<'a>(&'a dyn TripleSource, Option<[u64; 3]>);

macro_rules! forward {
    ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {$(
        fn $name(&self, $($arg: $t),*) -> $r {
            self.0.$name($($arg),*)
        }
    )*};
}

impl TripleSource for Any<'_> {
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
        count_so_by_p(p: u32) -> u64;
        count_s_by_po(p: u32, o: u32) -> u64;
        count_o_by_sp(s: u32, p: u32) -> u64;
        distinct_stat_probes(stat: DistinctStat) -> u64;
        object_counts(p: u32, first_subs: bool) -> Option<ObjectCounts>;
    }
    fn group_counts(
        &self,
        p: u32,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        self.0.group_counts(p, side, firsts, make)
    }
    fn pair_list_cost(&self, p: u32) -> Option<u64> {
        let cost = self.0.pair_list_cost(p)?;
        Some(self.1.map_or(cost, |prices| prices[p as usize % 3]))
    }
    fn with_so_by_p(&self, p: u32, f: &mut PairListVisitor<'_>) {
        self.0.with_so_by_p(p, f)
    }
    fn with_pairs_at_hand(&self, p: u32, f: &mut PairListVisitor<'_>) -> bool {
        self.0.with_pairs_at_hand(p, f)
    }
    fn for_each_s_by_po(&self, p: u32, o: u32, f: &mut IdVisitor<'_>) -> ControlFlow<()> {
        self.0.for_each_s_by_po(p, o, f)
    }
    fn subject_runs(&self, p: u32) -> Option<Box<dyn SubjectRuns + '_>> {
        self.0.subject_runs(p)
    }
    fn by_object(&self, p: u32) -> Option<Box<dyn ByObject + '_>> {
        self.0.by_object(p)
    }
}

/// The predicates of the test data (see [`data`] and [`UPDATES`]), and one
/// there is not.
const PREDICATES: &[&str] = &[
    "p0", "p1", "p2", "p3", "one", "key", "wide", "wide", "solo", "fresh", "nope",
];

/// A random query of the kinds the rules are for, and of kinds just outside.
fn random_query(rng: &mut Rng) -> String {
    let mut pick = |from: &[&str]| from[rng.below(from.len() as u32) as usize].to_string();
    let p = format!("<http://ex/{}>", pick(PREDICATES));
    let q = format!("<http://ex/{}>", pick(PREDICATES));
    let r = format!("<http://ex/{}>", pick(PREDICATES));
    if pick(&["count", "group", "group"]) == "count" {
        let mut wanted = Vec::new();
        for i in 0..1 + pick(&["", "a", "aa"]).len() {
            let c = pick(&[
                "*",
                "?s",
                "?o",
                "DISTINCT ?s",
                "DISTINCT ?o",
                "DISTINCT ?p",
                "?x",
                "DISTINCT ?x",
            ]);
            wanted.push(format!("(COUNT({c}) AS ?c{i})"));
        }
        let mut body = match pick(&["sp", "sp", "sp", "all", "s", "o", "join"]).as_str() {
            "sp" => format!("?s {p} ?o"),
            "all" => "?s ?p ?o".to_string(),
            "s" => format!("<http://ex/s4> {p} ?o"),
            "o" => format!("?s {p} <http://ex/s5>"),
            _ => format!("?s {p} ?o . ?s {q} ?o"),
        };
        for pred in [&q, &r] {
            match pick(&["", "", "s", "o", "c", "b"]).as_str() {
                "s" => body += &format!(" OPTIONAL {{ ?s {pred} ?x }}"),
                "o" => body += &format!(" OPTIONAL {{ ?y {pred} ?o }}"),
                "c" => body += &format!(" OPTIONAL {{ ?s {pred} <http://ex/s5> }}"),
                "b" => body += &format!(" OPTIONAL {{ ?s {pred} ?o }}"),
                _ => {}
            }
        }
        return format!("SELECT {} WHERE {{ {body} }}", wanted.join(" "));
    }
    let (g, body) = match pick(&["o", "o", "o", "s", "p"]).as_str() {
        "p" => ("?p", "?s ?p ?o".to_string()),
        "s" => ("?s", format!("?s {p} ?o")),
        _ => ("?o", format!("?s {p} ?o")),
    };
    let items = pick(&[
        "?g (COUNT(*) AS ?n)",
        "?g (COUNT(?s) AS ?n) (COUNT(DISTINCT ?g) AS ?m)",
        "(COUNT(DISTINCT ?o) AS ?n) ?g",
        "?g (COUNT(?o) * -1 AS ?n) (STR(?n) AS ?m)",
        "?g (IF(COUNT(*) > 3, 3, COUNT(*)) AS ?n)",
        "DISTINCT (COUNT(*) AS ?n)",
        "?g (COUNT(?s) + COUNT(*) AS ?n) (?n / 4 AS ?m)",
    ]);
    let having = pick(&[
        "",
        "",
        "HAVING (COUNT(*) > 1)",
        "HAVING (COUNT(?s) < 4 || COUNT(*) > 900)",
        "HAVING (?n > 1)",
        "HAVING (isIRI(?g))",
    ]);
    let mut order = String::new();
    for _ in 0..pick(&["", "a", "a", "aa", "aaa"]).len() {
        order += &pick(&[
            " ?n",
            " DESC(?n)",
            " ?g",
            " DESC(?g)",
            " (STR(?g))",
            " (?g + 1)",
            " (COUNT(*) > 2)",
            " DESC(isLiteral(?g))",
            " ?m",
            " ?s",
        ]);
    }
    if !order.is_empty() {
        order.insert_str(0, "ORDER BY");
    }
    let cut = pick(&[
        "",
        "",
        "LIMIT 1",
        "LIMIT 7",
        "LIMIT 5 OFFSET 3",
        "LIMIT 400",
        "OFFSET 2",
    ]);
    let q = format!("SELECT {items} WHERE {{ {body} }} GROUP BY ?g {having} {order} {cut}")
        .replace("?g", g);
    // As it is, or read by another query.
    match pick(&["", "", "sum", "n", "count", "all", "groups"]).as_str() {
        "sum" => format!("SELECT (SUM(?n) AS ?t) (COUNT(*) AS ?k) WHERE {{ {{ {q} }} }}"),
        "n" => format!("SELECT ?n WHERE {{ {{ {q} }} }}"),
        "count" => format!("SELECT (COUNT(?o) AS ?t) WHERE {{ {{ {q} }} }}"),
        "all" => format!("SELECT * WHERE {{ {{ {q} }} }}"),
        "groups" => format!("SELECT ?n (COUNT(*) AS ?k) WHERE {{ {{ {q} }} }} GROUP BY ?n"),
        _ => q,
    }
}

/// An aggregate over the counts of a random grouping.
fn random_size_query(rng: &mut Rng) -> String {
    let mut pick = |from: &[&str]| from[rng.below(from.len() as u32) as usize].to_string();
    let p = pick(PREDICATES);
    let g = pick(&["?o", "?o", "?s"]);
    let having = pick(&["", "", "HAVING (COUNT(*) > 1)", "HAVING (COUNT(*) < 4)"]);
    let n = pick(&[
        "COUNT(*)",
        "COUNT(*)",
        "COUNT(*)",
        "COUNT(*)",
        "COUNT(?s) * -1",
        "IF(COUNT(*) > 3, 3, COUNT(*))",
        "COUNT(*) / 2",
        "STR(COUNT(*))",
        "IF(COUNT(*) > 2, 1/0, COUNT(*))",
        "9223372036854775807",
    ]);
    let order = pick(&[
        "",
        "ORDER BY ?n",
        "ORDER BY DESC(?n)",
        "ORDER BY DESC(?n) ?g",
        "ORDER BY (COUNT(*) > 2) ?g",
        "ORDER BY (COUNT(*) > 2)",
        "ORDER BY ?g",
        // (The sizes that tie on the first key are not neighbours.)
        "ORDER BY (COUNT(*) = 3)",
        "ORDER BY (COUNT(*) / 3 > 1) (COUNT(*) < 9)",
    ]);
    let cut = pick(&[
        "",
        "",
        "LIMIT 1",
        "LIMIT 7",
        "LIMIT 5 OFFSET 3",
        "LIMIT 40",
        "OFFSET 2",
        "LIMIT 0",
    ]);
    let inner = format!(
        "SELECT ?g ({n} AS ?n) (COUNT(?o) AS ?m) WHERE {{ ?s <http://ex/{p}> ?o }} GROUP BY ?g {having} {order} {cut}"
    )
    .replace("?g", &g);
    let outer = pick(&[
        "(COUNT(*) AS ?k) (SUM(?n) AS ?t)",
        "(COUNT(*) AS ?k) (SUM(?m * 2 - 1) AS ?t)",
        "(COUNT(*) AS ?k) (MAX(?n) AS ?t)",
        "(AVG(?n) AS ?t) (AVG(?m) AS ?u)",
        "(MIN(?n) AS ?t) (MAX(?m) AS ?u)",
        "(SAMPLE(?n) AS ?t) (SAMPLE(?m) AS ?u)",
        "(COUNT(DISTINCT ?n) AS ?t) (SUM(DISTINCT ?m) AS ?u)",
        "(GROUP_CONCAT(DISTINCT ?n; SEPARATOR=\",\") AS ?t)",
        "(GROUP_CONCAT(?n; SEPARATOR=\",\") AS ?t)",
        "(SUM(?n * ?m) AS ?t) (SUM(?n) / COUNT(?m) AS ?u)",
        "(SUM(IF(?m > 1, ?m, 0)) AS ?t)",
        "(COUNT(?o) AS ?t)",
        "(COUNT(?zz) AS ?t) (SUM(?zz) AS ?u) (AVG(?zz) AS ?v)",
    ]);
    let (key, by) = match pick(&["", "", "?n", "?m", "is", "expr"]).as_str() {
        "" => ("", ""),
        "?n" => ("?n", "GROUP BY ?n"),
        "?m" => ("?m", "GROUP BY ?m"),
        "is" => ("", "GROUP BY (?m > 2)"),
        _ => ("?x", "GROUP BY (?m > 2 AS ?x)"),
    };
    // (Outside an aggregate, `HAVING` sees the first solution of a group.)
    let tail = if by.is_empty() {
        pick(&[
            "",
            "",
            "HAVING (COUNT(*) > 3)",
            "HAVING (?m > 2)",
            "HAVING (?n < 3)",
            "HAVING (?n != 1 && COUNT(*) > 3)",
            "HAVING (?m > SUM(?m) / COUNT(*))",
            "LIMIT 1",
            "LIMIT 0",
        ])
    } else {
        pick(&[
            "",
            "",
            "HAVING (COUNT(*) > 1)",
            "HAVING (?m > 2)",
            "HAVING (?n < 3) LIMIT 2",
            "ORDER BY DESC(COUNT(*))",
            "LIMIT 2",
            "ORDER BY DESC(?t) LIMIT 3",
        ])
    };
    let filter = pick(&[
        "",
        "",
        "",
        "FILTER(?m > 1)",
        "FILTER(?n < 3)",
        "FILTER(?n < 3 || BOUND(?m)) FILTER(?m != 2)",
        "FILTER(isIRI(?o))",
    ]);
    format!("SELECT {key} {outer} WHERE {{ {{ {inner} }} {filter} }} {by} {tail}")
}

/// A random query that only counts the solutions of patterns around one
/// subject variable — mostly a star whose counts are sums of products, also
/// ones just outside — and a query of the star's own solutions with a
/// `FILTER` that steers their order.
fn random_star(rng: &mut Rng) -> [String; 2] {
    const PREDICATES: &[&str] = &[
        "p0", "p1", "p2", "p3", "p0", "p1", "one", "key", "wide", "solo", "fresh", "nope",
    ];
    const OBJECTS: &[&str] = &["?a", "?b", "?a", "?b", "?d", "K"];
    const CONSTANTS: &[&str] = &[
        "<http://ex/s5>",
        "<http://ex/s1>",
        "\"w3\"",
        "<http://ex/hub0>",
        "<http://ex/absent>",
    ];
    let mut pick = |from: &[&'static str]| from[rng.below(from.len() as u32) as usize];
    let mut wanted = String::new();
    for i in 0..pick(&["1", "2", "4"]).parse().unwrap() {
        let of = match pick(&["*", "v"]) {
            "*" => "*".to_string(),
            _ => {
                let distinct = pick(&["", "", "DISTINCT "]);
                let of = pick(&["?c", "?a", "?b", "?x", "?x", "?y", "?unbound"]);
                format!("{distinct}{of}")
            }
        };
        wanted += &format!(" (COUNT({of}) AS ?n{i})");
    }
    let patterns = pick(&["1", "2", "2", "3"]).parse().unwrap();
    let optionals = pick(&["0", "1", "2"]).parse().unwrap();
    let mut pattern = |subjects: &[&'static str], objects: &[&'static str]| {
        let object = match pick(objects) {
            "K" => pick(CONSTANTS),
            var => var,
        };
        let p = pick(PREDICATES);
        format!("{} <http://ex/{p}> {object}", pick(subjects))
    };
    let bgp: Vec<String> = (0..patterns).map(|_| pattern(&["?c"], OBJECTS)).collect();
    let bgp = bgp.join(" . ");
    let mut body = bgp.clone();
    for _ in 0..optionals {
        // The last two are not around `?c`.
        let subjects = &["?c", "?c", "?c", "?c", "?c", "?c", "?c", "?a", "?x"];
        let objects = &["?x", "?x", "?y", "?y", "?a", "K", "?c"];
        body += &format!(" OPTIONAL {{ {} }}", pattern(subjects, objects));
    }
    [
        format!("SELECT{wanted} WHERE {{ {body} }}"),
        format!("SELECT * WHERE {{ {bgp} FILTER(CONTAINS(STR(?a), \"3\")) }}"),
    ]
}

/// A random query that counts the triples several predicates have in common:
/// patterns with one subject and one object variable, sometimes with an
/// `OPTIONAL`, a further pattern or a constant beside them.
fn random_shared(rng: &mut Rng) -> String {
    const PREDICATES: &[&str] = &[
        "p0", "p1", "p2", "p3", "p0", "p1", "p2", "wide", "one", "fresh", "nope",
    ];
    let mut pick = |from: &[&'static str]| from[rng.below(from.len() as u32) as usize];
    let mut wanted = String::new();
    for i in 0..pick(&["1", "1", "2", "3"]).parse().unwrap() {
        let of = pick(&[
            "*",
            "?a",
            "?c",
            "DISTINCT ?a",
            "DISTINCT ?a",
            "DISTINCT ?c",
            "?unbound",
        ]);
        wanted += &format!(" (COUNT({of}) AS ?n{i})");
    }
    let mut body = String::new();
    for _ in 0..pick(&["2", "2", "3"]).parse().unwrap() {
        body += &format!("?c <http://ex/{}> ?a . ", pick(PREDICATES));
    }
    body += pick(&[
        "",
        "",
        "",
        "",
        "OPTIONAL { ?c <http://ex/p1> ?x }",
        "OPTIONAL { ?a <http://ex/one> ?x }",
        "?c <http://ex/p3> ?b",
        "?c <http://ex/p2> \"w3\"",
        "FILTER(isIRI(?a))",
    ]);
    format!("SELECT{wanted} WHERE {{ {body} }}")
}

/// The answer of `q` over `st` (an error as its text) and the work done.
fn answer(
    db: &Database,
    st: &dyn TripleSource,
    q: &str,
    options: TopKOptions,
) -> (String, EvalStats) {
    let query = sparql::parse(q).unwrap_or_else(|e| panic!("{e}: {q}"));
    let store = Any(st, None);
    let ev = Evaluator::new(db.dict(), &store).with_topk_options(options);
    let r = ev.evaluate(&query).map_err(|e| e.to_string());
    (format!("{r:?}"), ev.stats())
}

#[test]
fn random_aggregates_answer_as_without_the_rules_on_every_store() {
    let seed = Cell::new(0xC0FFEE);
    let (groups, counts) = (Cell::new(0), Cell::new(0));
    let (optionals, unseen) = (Cell::new(0), Cell::new(0));
    let kept = Cell::new(0);
    let _keep = KeepAll::new();
    on_every_store("queries", 0xD1FF, &|ctx, db, st| {
        // Other queries for every store.
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        for _ in 0..90 {
            let q = random_query(&mut rng);
            let (full, _) = answer(db, st, &q, TopKOptions::NONE);
            let (got, stats) = answer(db, st, &q, TopKOptions::ALL);
            assert!(got == full, "{ctx}: {q}\n got {got}\nwant {full}");
            groups.set(groups.get() + stats.index_groups);
            counts.set(counts.get() + stats.index_counts);
            optionals.set(optionals.get() + stats.skipped_optionals);
            unseen.set(unseen.get() + stats.unseen_keys);
            // And again, from the group sizes the store may have kept.
            let (again, stats) = answer(db, st, &q, TopKOptions::ALL);
            assert!(
                again == full,
                "{ctx}, again: {q}\n got {again}\nwant {full}"
            );
            kept.set(kept.get() + u64::from(stats.group_sizes > 0 && stats.counted_groups == 0));
        }
    });
    // Each rule was at work many times.
    for (rule, n) in [
        ("groups", &groups),
        ("counts", &counts),
        ("optionals", &optionals),
        ("unseen keys", &unseen),
        ("kept sizes", &kept),
    ] {
        assert!(n.get() > 100, "{rule}: {} times", n.get());
    }
}

/// Aggregates over the counts of a sub-`SELECT` are those of the evaluation,
/// whether the store has to count or has kept the sizes.
#[test]
fn random_aggregates_of_group_counts_answer_as_without_the_rule_on_every_store() {
    let _keep = KeepAll::new();
    let seed = Cell::new(0x512E);
    let (taken, kept, by_groups) = (Cell::new(0), Cell::new(0), Cell::new(0));
    on_every_store("sizes", 0xD1FE, &|ctx, db, st| {
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        for _ in 0..200 {
            let q = random_size_query(&mut rng);
            let (full, _) = answer(db, st, &q, TopKOptions::NONE);
            for _ in 0..2 {
                let (got, stats) = answer(db, st, &q, TopKOptions::ALL);
                assert!(got == full, "{ctx}: {q}\n got {got}\nwant {full}");
                taken.set(taken.get() + stats.size_aggregates);
                by_groups.set(by_groups.get() + stats.index_groups);
                if stats.counted_groups == 0 {
                    kept.set(kept.get() + stats.size_aggregates);
                }
            }
        }
    });
    for (what, n) in [
        ("from the sizes", &taken),
        ("kept ones", &kept),
        ("from the groups", &by_groups),
    ] {
        assert!(n.get() > 500, "{what}: {} times", n.get());
    }
}

/// Counts of stars are the ones of the evaluation, and a later query of the
/// same evaluator, which takes the plan an earlier one left, gives its rows
/// in the same order.
#[test]
fn random_star_counts_answer_as_without_the_rule_on_every_store() {
    let seed = Cell::new(0x57A2);
    let (counts, lists) = (Cell::new(0), Cell::new(0));
    let (lookups, streamed) = (Cell::new(0), Cell::new(0));
    on_every_store("stars", 0x57AA, &|ctx, db, st| {
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        for _ in 0..120 {
            let queries = random_star(&mut rng);
            // Two queries in three with prices made up: a list is worth 4, 16
            // or 64 lookups, or not to be had.
            let mut price = || 64 * [4, 16, 64, 1 << 40][rng.below(4) as usize];
            let prices = [price(), price(), price()];
            let store = Any(st, (rng.below(3) > 0).then_some(prices));
            let [full, got] = [TopKOptions::NONE, TopKOptions::ALL].map(|options| {
                let ev = Evaluator::new(db.dict(), &store).with_topk_options(options);
                let rows = queries.each_ref().map(|q| {
                    let query = sparql::parse(q).unwrap_or_else(|e| panic!("{e}: {q}"));
                    format!("{:?}", ev.evaluate(&query).map_err(|e| e.to_string()))
                });
                (rows, ev.stats())
            });
            assert!(
                got.0 == full.0,
                "{ctx}: {queries:?}\n got {:?}\nwant {:?}",
                got.0,
                full.0
            );
            assert_eq!(full.1.star_counts, 0, "{ctx}: {queries:?}");
            let stats = got.1;
            counts.set(counts.get() + stats.star_counts);
            lists.set(lists.get() + stats.star_lists);
            lookups.set(lookups.get() + stats.star_lookups);
            streamed.set(streamed.get() + u64::from(stats.star_counts == 0));
            if ctx.contains("shards") {
                assert_eq!(stats.star_lists, 0, "{ctx}: {queries:?}");
            }
        }
    });
    for (what, n) in [
        ("counted stars", &counts),
        ("lists", &lists),
        ("lookups", &lookups),
        ("streamed ones", &streamed),
    ] {
        assert!(n.get() > 200, "{what}: {} times", n.get());
    }
}

/// Counts of the triples that predicates have in common are the ones of the
/// evaluation, on the stores that walk them by object, on those that have the
/// lists at hand and on the others, with the prices the store names and with
/// others.
#[test]
fn random_counts_of_shared_objects_answer_as_without_the_rule_on_every_store() {
    let seed = Cell::new(0x5A4ED);
    let (walks, subjects, merges) = (Cell::new(0), Cell::new(0), Cell::new(0));
    on_every_store("shared", 0x5AA5, &|ctx, db, st| {
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        for _ in 0..80 {
            let q = random_shared(&mut rng);
            let mut price = || 64 * [1, 16, 1 << 40][rng.below(3) as usize];
            let prices = [price(), price(), price()];
            let store = Any(st, (rng.below(2) > 0).then_some(prices));
            let query = sparql::parse(&q).unwrap_or_else(|e| panic!("{e}: {q}"));
            let [full, got] = [TopKOptions::NONE, TopKOptions::ALL].map(|options| {
                let ev = Evaluator::new(db.dict(), &store).with_topk_options(options);
                let rows = ev.evaluate(&query).map_err(|e| e.to_string());
                (format!("{rows:?}"), ev.stats())
            });
            assert!(
                got.0 == full.0,
                "{ctx}: {q}\n got {:?}\nwant {:?}",
                got.0,
                full.0
            );
            assert_eq!(full.1.star_counts, 0, "{ctx}: {q}");
            let stats = got.1;
            let walked = stats.star_walks > 0;
            if walked {
                assert_eq!((stats.star_lists, stats.star_lookups), (0, 0), "{ctx}: {q}");
            }
            let merged = stats.star_merges > 0;
            if merged {
                assert_eq!((stats.star_lists, stats.star_lookups), (0, 0), "{ctx}: {q}");
                assert!(!walked && !ctx.contains("shards"), "{ctx}: {q}");
            }
            let by = match (walked, merged) {
                (true, _) => &walks,
                (_, true) => &merges,
                _ => &subjects,
            };
            by.set(by.get() + stats.star_counts);
            let has = ["rocksdb", "disk/stream", "DiskSource", "overlay"];
            let has = has.iter().any(|name| ctx.starts_with(name));
            assert!(has || !walked, "{ctx}: {q}");
        }
    });
    for (what, n) in [
        ("by object", &walks),
        ("by subject", &subjects),
        ("in a merge", &merges),
    ] {
        assert!(n.get() > 50, "counted {what}: {} times", n.get());
    }
}

/// Predicates long enough for a store to keep them, whose triples lie by object
/// in many ways: `b0` and `b1` close together, `b2` from the middle of those on,
/// `b3` at their start only, `b4` with five objects, `b5` far apart. Each has some
/// triples of `b0`.
fn by_object_data(seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut of_b0: Vec<(u32, u32)> = Vec::new();
    let mut out = String::new();
    // (The first object, how many there are, and the triples.)
    let shapes = [
        (0, 4000, 9000),
        (0, 4000, 9000),
        (2000, 6000, 7000),
        (0, 700, 5000),
        (0, 5, 5000),
        (0, 9000, 200),
    ];
    // The objects' ids ascend, and so do the subjects'.
    for i in 0..9000 {
        let (s, p, o) = (iri(&format!("b{i}")), iri("own"), iri(&format!("o{i}")));
        out += &format!("{s} {p} {o} .\n");
    }
    for (p, (first, objects, triples)) in shapes.into_iter().enumerate() {
        for i in 0..triples {
            let own = (rng.below(3000), first + rng.below(objects));
            let (s, o) = match i % 7 {
                0 if p > 0 => of_b0[rng.below(of_b0.len() as u32) as usize],
                _ => own,
            };
            if p == 0 {
                of_b0.push((s, o));
            }
            let (s, o) = (iri(&format!("b{s}")), iri(&format!("o{o}")));
            out += &format!("{s} {} {o} .\n", iri(&format!("b{p}")));
        }
    }
    out
}

/// Once two predicates are in memory by object the counts come from there, also
/// after the pair list of the short one is at hand, for which each of its
/// subjects would have to be looked up in the store.
#[test]
fn predicates_in_memory_by_object_are_not_looked_up() {
    let mut nt = String::new();
    for i in 0..4000 {
        nt += &format!(
            "{} {} {} .\n",
            iri(&format!("s{}", i * 7 % 4001)),
            iri("few"),
            iri(&format!("o{i}"))
        );
    }
    let mut rng = Rng(0x57A6);
    for i in 0..90_000 {
        let (s, o) = match i % 45 {
            0 => (i / 45 * 7 % 4001, i / 45),
            _ => (rng.below(9000), rng.below(30_000)),
        };
        nt += &format!(
            "{} {} {} .\n",
            iri(&format!("s{s}")),
            iri("many"),
            iri(&format!("o{o}"))
        );
    }
    each_layout("hand", &nt, &|name, db, _| {
        for of in ["*", "DISTINCT ?a", "DISTINCT ?c"] {
            let q = format!(
                "SELECT (COUNT({of}) AS ?n) {{ ?c <http://ex/few> ?a ; <http://ex/many> ?a }}"
            );
            let (first, _) = answer(&db, db.backend(), &q, TopKOptions::ALL);
            // (As a query does that asks for its subjects.)
            let few = db.dict().predicate_id("<http://ex/few>").unwrap();
            assert_eq!(db.backend().so_by_p(few).len(), 4000);
            let (got, stats) = answer(&db, db.backend(), &q, TopKOptions::ALL);
            assert_eq!(got, first, "{name}: {q}");
            if name == "disk/stream" {
                let did = (stats.star_walks, stats.star_lookups);
                assert_eq!(did, (1, 0), "{q}");
            }
        }
    });
}

/// Counts of the triples that long predicates have in common are those of the
/// evaluation, whatever the walks before them have left in memory: of other
/// predicates and of the same ones, while triples are written, committed and
/// rolled back in between. A store that walks by object keeps what it has read.
#[test]
fn counts_of_long_predicates_by_object_answer_as_without_the_rule_between_writes() {
    let seed = Cell::new(0xB10C);
    let walks = Cell::new(0);
    let nt = by_object_data(0x0B);
    let tmp = TempDir::new("twin");
    let file = tmp.path().join("data.nt");
    fs::write(&file, &nt).unwrap();
    each_layout("long", &nt, &|name, mut db, _| {
        // The evaluation asks another store: it would leave its lists in this one.
        let mut twin = Database::build_from_files("twin", &[&file]).unwrap();
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        let (mut left, mut again) = (0, 0);
        for step in 0..60 {
            match rng.below(10) {
                0 if !db.in_transaction() => {
                    db.begin().unwrap();
                    twin.begin().unwrap();
                }
                0 | 1 if db.in_transaction() => {
                    db.rollback().unwrap();
                    twin.rollback().unwrap();
                }
                2 if db.in_transaction() => {
                    db.commit().unwrap();
                    twin.commit().unwrap();
                }
                3 | 4 => {
                    let what = ["INSERT", "DELETE"][rng.below(2) as usize];
                    let (s, o, p) = (rng.below(3000), rng.below(4000), rng.below(6));
                    let triple = format!("<http://ex/b{s}> <http://ex/b{p}> <http://ex/o{o}>");
                    let change = format!("{what} DATA {{ {triple} }}");
                    db.query(&change).unwrap();
                    twin.query(&change).unwrap();
                }
                _ => {}
            }
            let of = ["*", "DISTINCT ?a", "DISTINCT ?c"];
            let mut wanted = String::new();
            for i in 0..1 + rng.below(2) {
                wanted += &format!(" (COUNT({}) AS ?n{i})", of[rng.below(3) as usize]);
            }
            let mut body = String::new();
            for _ in 0..2 + rng.below(5) / 4 {
                body += &format!("?c <http://ex/b{}> ?a . ", rng.below(6));
            }
            let q = format!("SELECT{wanted} WHERE {{ {body} }}");
            let (full, _) = answer(&twin, twin.backend(), &q, TopKOptions::NONE);
            let gathered = |db: &Database| match db.backend() {
                Backend::Disk(disk) => disk.kept_list_counts().gathered,
                _ => 0,
            };
            for round in 1..=3 {
                let before = gathered(&db);
                let (got, stats) = answer(&db, db.backend(), &q, TopKOptions::ALL);
                let ctx = format!("{name}, step {step}, round {round}: {q}");
                assert!(got == full, "{ctx}\n got {got}\nwant {full}");
                walks.set(walks.get() + stats.star_walks);
                left += gathered(&db) - before;
                again += u64::from(round == 3 && gathered(&db) > before);
            }
        }
        if name == "disk/stream" {
            assert!(left > 10, "{name}: {left} times");
            assert_eq!(again, 0, "{name}: what was read is there");
        }
    });
    assert!(walks.get() > 50, "{} times", walks.get());
}

// ---- the group sizes a store keeps ---------------------------------------------------

/// The data of a predicate `many` with more groups than a summary of their
/// sizes names: 4000 objects with three subjects each, 6000 with two and 9000
/// with one.
fn many() -> String {
    let mut out = String::new();
    for i in 0..19_000 {
        let n = match i {
            0..4000 => 3,
            4000..10_000 => 2,
            _ => 1,
        };
        for j in 0..n {
            // (No object's subjects are the same, nor in their order.)
            let s = iri(&format!("s{}", (i * 7 + j * 13) % 60));
            // Objects of equal size alternate between ids of either half.
            let o = iri(&format!("m{}", i * 6007 % 19_000));
            out.push_str(&format!("{s} {} {o} .\n", iri("many")));
        }
    }
    out
}

/// The databases that keep group sizes, over the data `nt`, each with its name
/// and whether a transaction's changes are in the store itself.
fn each_layout(tag: &str, nt: &str, run: &dyn Fn(&str, Database, bool)) {
    let tmp = TempDir::new(tag);
    let file = tmp.path().join("data.nt");
    fs::write(&file, nt).unwrap();
    let db = Database::build_from_files("agg", &[&file]).unwrap();
    run("memory", db, true);
    for (mode, name) in [
        (DiskQueryMode::Stream, "disk/stream"),
        (DiskQueryMode::Materialize, "disk/materialize"),
    ] {
        let dir = tmp.path().join(name.replace('/', "_"));
        let in_store = mode == DiskQueryMode::Materialize;
        run(name, open_disk(&dir, &file, mode), in_store);
    }
    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.path().join("rocks");
        drop(Database::build_rocksdb_from_files("agg", &dir, &[&file]).unwrap());
        run("rocksdb", Database::open_rocksdb(&dir).unwrap(), true);
    }
}

/// The groups of a predicate are counted by the first query that asks for
/// them, not by the next ones, until the predicate changes: through the
/// database's store, and through an overlay that changes another predicate. A
/// transaction's changes are counted once if the store has them, each time if
/// they lie over it; after a rollback the old sizes are there again.
#[test]
fn groups_are_counted_once_until_their_predicate_changes() {
    let _keep = KeepAll::new();
    each_layout("kept", &(data(7) + &many()), &|name, mut db, in_store| {
        // (groups, whether the summary names those that are shown)
        let queries = [
            (
                "?o (COUNT(*) AS ?n) { ?s :many ?o } GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 9",
                true,
            ),
            (
                "?o (COUNT(*) AS ?n) { ?s :many ?o } GROUP BY ?o ORDER BY DESC(?n) LIMIT 5000",
                true,
            ),
            (
                "?o (COUNT(*) AS ?n) { ?s :many ?o } GROUP BY ?o ORDER BY ?n ?o LIMIT 9",
                false,
            ),
            (
                "(COUNT(*) AS ?n) { ?s :many ?o } GROUP BY ?s HAVING(COUNT(*) > 500) ORDER BY ?n",
                true,
            ),
        ];
        // Whether the groups were counted; the answer is the evaluation's.
        let ask = |db: &Database, st: &dyn TripleSource, q: &str| {
            let q = format!("PREFIX : <http://ex/> SELECT {q}");
            let (full, _) = answer(db, st, &q, TopKOptions::NONE);
            let (got, stats) = answer(db, st, &q, TopKOptions::ALL);
            assert!(got == full, "{name}: {q}\n got {got}\nwant {full}");
            assert_eq!(stats.index_groups, 1, "{name}: {q}");
            stats.counted_groups > 0
        };
        let [first, tied, unnamed, by_subject] = queries.map(|q| q.0);
        assert!(ask(&db, db.backend(), first), "{name}: the first");
        // Groups that tie need their smallest subjects, which RocksDB does not
        // read before a query asks for them.
        let again = ask(&db, db.backend(), tied);
        assert_eq!(again, name == "rocksdb", "{name}: with ties");
        assert!(ask(&db, db.backend(), by_subject), "{name}: by subject");
        let mut other = Overlay::new();
        let one = db.dict().predicate_id("<http://ex/one>").unwrap();
        let s1 = db.dict().entity_id("<http://ex/s1>").unwrap();
        assert!(other.insert(db.backend(), IdTriple::new(s1, one, s1)));
        for (q, named) in queries {
            for _ in 0..2 {
                assert_eq!(ask(&db, db.backend(), q), !named, "{name}: {q}");
                let over = other.view(db.backend());
                assert_eq!(ask(&db, &over, q), !named, "{name}, overlay: {q}");
            }
        }

        // Known terms only: an id that a rollback frees is a change, too.
        let changes = [
            "DELETE DATA { <http://ex/s7> <http://ex/many> <http://ex/m6007> }",
            "INSERT DATA { <http://ex/s1> <http://ex/many> <http://ex/m1> , <http://ex/m2> }",
        ];
        for commit in [false, true] {
            db.begin().unwrap();
            assert!(!ask(&db, db.backend(), first), "{name}: nothing changed");
            for change in changes {
                db.query(change).unwrap();
                assert!(ask(&db, db.backend(), first), "{name}: after a change");
                assert_eq!(ask(&db, db.backend(), first), !in_store, "{name}: again");
            }
            if commit {
                db.commit().unwrap();
                // What the store had already is still right, but RocksDB
                // deletes its undo journal now: a write like any other.
                assert_eq!(
                    ask(&db, db.backend(), first),
                    !in_store || name == "rocksdb",
                    "{name}: committed"
                );
            } else {
                db.rollback().unwrap();
                // The changes are undone in the store, or never came there.
                assert_eq!(
                    ask(&db, db.backend(), first),
                    in_store,
                    "{name}: rolled back"
                );
            }
            assert!(
                !ask(&db, db.backend(), first),
                "{name}: after the transaction"
            );
        }
        // By itself, a change of the predicate or of another one: a store that
        // knows no more than that it was changed drops everything.
        db.query(changes[0].replace("DELETE", "INSERT").as_str())
            .unwrap();
        assert!(ask(&db, db.backend(), first), "{name}: inserted");
        assert!(ask(&db, db.backend(), unnamed), "{name}: not named");
        db.query("INSERT DATA { <http://ex/s1> <http://ex/one> <http://ex/s1> }")
            .unwrap();
        let tells = matches!(db.backend(), Backend::Memory(_));
        assert_eq!(
            ask(&db, db.backend(), first),
            !tells,
            "{name}: another predicate"
        );
    });
}

/// Random queries over groups between random writes, commits and rollbacks —
/// each asked twice, of stores that keep every predicate's sizes — answer as
/// the evaluation does; so do the named graphs.
#[test]
fn kept_group_sizes_answer_like_the_evaluation_between_writes() {
    let _keep = KeepAll::new();
    let seed = Cell::new(0x6E0);
    let (kept, unnamed, graphs) = (Cell::new(0), Cell::new(0), Cell::new(0));
    each_layout("writes", &(data(0x17) + &many()), &|name, mut db, _| {
        seed.set(seed.get() + 1);
        let mut rng = Rng(seed.get());
        for g in 0..3 {
            for i in 0..40 {
                let (s, o) = (rng.below(9), rng.below(5) + g);
                let p = i % 2;
                db.query(&format!(
                    "INSERT DATA {{ GRAPH <http://ex/g{g}> \
                     {{ <http://ex/s{s}> <http://ex/p{p}> <http://ex/s{o}> }} }}"
                ))
                .unwrap();
            }
        }
        for step in 0..150 {
            let change = |rng: &mut Rng| {
                let p = ["p0", "p1", "p2", "one", "many", "many"][rng.below(6) as usize];
                let o = match p {
                    "many" => format!("m{}", rng.below(19_000)),
                    _ => format!("s{}", rng.below(80)),
                };
                let s = rng.below(60);
                let triple = format!("<http://ex/s{s}> <http://ex/{p}> <http://ex/{o}>");
                let (what, graph) = (["INSERT", "DELETE"][rng.below(2) as usize], rng.below(8));
                match graph {
                    0..3 => format!("{what} DATA {{ GRAPH <http://ex/g{graph}> {{ {triple} }} }}"),
                    3 if p != "many" => {
                        format!("DELETE WHERE {{ <http://ex/s{s}> <http://ex/{p}> ?o }}")
                    }
                    _ => format!("{what} DATA {{ {triple} }}"),
                }
            };
            match rng.below(12) {
                0..3 => {
                    for _ in 0..1 + rng.below(3) {
                        db.query(&change(&mut rng)).unwrap();
                    }
                }
                3 if !db.in_transaction() => db.begin().unwrap(),
                3 | 4 if db.in_transaction() => db.rollback().unwrap(),
                5 if db.in_transaction() => db.commit().unwrap(),
                _ => {}
            }
            let mut q = match rng.below(3) {
                0 => random_size_query(&mut rng),
                _ => random_query(&mut rng),
            };
            if rng.below(3) == 0 {
                let p = PREDICATES[rng.below(4) as usize];
                q = q.replace(&format!("<http://ex/{p}>"), "<http://ex/many>");
            }
            // In every named graph, or in the default one.
            let named = q.starts_with("SELECT") && rng.below(4) == 0;
            if named {
                q = format!("SELECT * WHERE {{ GRAPH ?in {{ {{ {q} }} }} }}");
            }
            let query = sparql::parse(&q).unwrap_or_else(|e| panic!("{e}: {q}"));
            let ask = |options| {
                let store = Any(db.backend(), None);
                let ev = Evaluator::new(db.dict(), &store)
                    .with_named(db.named_graphs())
                    .with_topk_options(options);
                let r = ev.evaluate(&query).map_err(|e| e.to_string());
                (format!("{r:?}"), ev.stats())
            };
            let (full, _) = ask(TopKOptions::NONE);
            for round in 1..=2 {
                let (got, stats) = ask(TopKOptions::ALL);
                assert!(
                    got == full,
                    "{name}, step {step}, round {round}: {q}\n got {got}\nwant {full}"
                );
                if round == 2 && stats.index_groups > 0 {
                    let of = match (named, stats.counted_groups) {
                        (true, _) => &graphs,
                        (_, 0) => &kept,
                        _ => &unnamed,
                    };
                    of.set(of.get() + 1);
                }
            }
        }
    });
    for (what, n) in [
        ("kept", &kept),
        ("counted again", &unnamed),
        ("in named graphs", &graphs),
    ] {
        assert!(n.get() > 10, "{what}: {} times", n.get());
    }
}

/// Two predicates that share their subjects, but no object, have nothing in
/// common, which a walk by object sees at once: a store that has one never
/// reads a list for it, however often it is asked, and does not merge the ones
/// it happens to hold.
#[test]
fn predicates_whose_objects_lie_apart_read_no_list() {
    let tmp = TempDir::new("apart");
    let nt = tmp.path().join("data.nt");
    let mut triples = String::new();
    for i in 0..2100 {
        let s = iri(&format!("s{i}"));
        triples += &format!("{s} {} \"w{}\" .\n", iri("literal"), i % 50);
        for j in 0..10 {
            let o = iri(&format!("s{}", i * j % 1000));
            triples += &format!("{s} {} {o} .\n", iri("entity"));
        }
    }
    fs::write(&nt, triples).unwrap();
    let dir = tmp.path().join("disk");
    let check = |ctx: &str, db: &Database| {
        let q = "SELECT (COUNT(*) AS ?n) (COUNT(DISTINCT ?c) AS ?m) (COUNT(DISTINCT ?a) AS ?k) \
                 { ?c <http://ex/entity> ?a ; <http://ex/literal> ?a }";
        let st = db.backend();
        let (want, _) = answer(db, st, q, TopKOptions::NONE);
        for request in 0..20 {
            if request == 10 {
                // From now on it may hold the lists.
                (0..2).for_each(|p| st.with_so_by_p(p, &mut |_| ()));
            }
            let (got, stats) = answer(db, st, q, TopKOptions::ALL);
            assert_eq!(got, want, "{ctx}, request {request}");
            let ways = (stats.star_walks, stats.star_merges, stats.star_lists);
            let in_memory = st.by_object(0).is_none();
            let expected = if in_memory { (0, 1, 0) } else { (1, 0, 0) };
            assert_eq!(ways, expected, "{ctx}, request {request}");
        }
    };
    check("stream", &open_disk(&dir, &nt, DiskQueryMode::Stream));
    let db = open_disk(&dir, &nt, DiskQueryMode::Materialize);
    check("materialize", &db);
    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.path().join("rocks");
        drop(Database::build_rocksdb_from_files("apart", &dir, &[&nt]).unwrap());
        check("rocksdb", &Database::open_rocksdb(&dir).unwrap());
    }
}
