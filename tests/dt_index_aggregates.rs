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
//! * The whole-predicate reads agree with the lists: `with_so_by_p` lends
//!   `so_by_p`, and `object_counts`, on the stores that answer it, is the
//!   predicate's pairs counted by object.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::cluster::ShardedStore;
use gstore::kvstore::{DiskSource, DiskStore};
use gstore::store::read_scope::ReadScope;
use gstore::store::{Backend, Overlay, TripleSource};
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
