//! Data test: sideways information passing (`src/query/sip.rs`) on every
//! storage layout — in memory, saved as a snapshot and opened, the on-disk
//! store in Materialize and in Stream mode, and RocksDB with
//! `--features rocksdb` — each also inside an open transaction (whose
//! writes a Stream-mode store keeps in its overlay) and after rolling it
//! back.
//!
//! A group's counted conjuncts are ordered by the store's exact counts
//! (contract C1 of `TripleSource`), and restricted operands read the
//! store's indexes by candidate: on each layout and in each state, every
//! query must give, with sideways information passing where it pays and
//! wherever it applies, by the materializing and by the streaming
//! executor, the rows the materializing evaluator gives without it — in
//! the same order.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::db::LoadPolicy;
use gstore::query::engine::{
    force_streaming_on_this_thread, sip_mode_on_this_thread, SipMode, TopKOptions,
};
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_sip_layouts_{}_{}_{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create a temp dir");
        TempDir(dir)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Memory,
    Snapshot,
    DiskMaterialize,
    DiskStream,
    #[cfg(feature = "rocksdb")]
    RocksDb,
}

impl Layout {
    fn all() -> Vec<Layout> {
        #[allow(unused_mut)]
        let mut v = vec![
            Layout::Memory,
            Layout::Snapshot,
            Layout::DiskMaterialize,
            Layout::DiskStream,
        ];
        #[cfg(feature = "rocksdb")]
        v.push(Layout::RocksDb);
        v
    }
}

/// The database of `layout` built from `data` under `scratch`, its query
/// cache off (it is keyed by the query text only).
fn open_layout(layout: Layout, data: &Path, scratch: &Path) -> Database {
    let mut db = match layout {
        Layout::Memory => Database::build_from_files("sip", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("sip", &[data])
                .unwrap()
                .save(&dir)
                .unwrap();
            Database::open(&dir).unwrap()
        }
        Layout::DiskMaterialize | Layout::DiskStream => {
            let (dir, mode) = if layout == Layout::DiskStream {
                (scratch.join("stream"), DiskQueryMode::Stream)
            } else {
                (scratch.join("materialize"), DiskQueryMode::Materialize)
            };
            Database::build_disk(&dir, &[data]).unwrap();
            Database::open_with(&dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
        }
        #[cfg(feature = "rocksdb")]
        Layout::RocksDb => {
            let dir = scratch.join("rocks");
            drop(Database::build_rocksdb_from_files("sip", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// The dataset: 120 films with directors (three films each), ratings for
/// two films in three, genres, titles for some, years, and a named graph.
fn dataset() -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for f in 0..120 {
        t.push_str(&format!(
            ":f{f} :director :d{} ; :year \"{}\" .\n",
            f / 3,
            2000 + f % 4
        ));
        if f % 3 != 0 {
            t.push_str(&format!(
                ":f{f} :rating \"r{}\" ; :genre :G{} .\n",
                f % 7,
                f % 3
            ));
        }
        if f % 5 == 1 {
            t.push_str(&format!(":f{f} :title \"T{}\" .\n", f % 4));
        }
    }
    for d in 0..40 {
        t.push_str(&format!(":d{d} :name \"N{}\" ; :in :g1 .\n", d % 6));
    }
    t.push_str(":g1 :name \"N0\" .\n");
    t.push_str("GRAPH :g1 { :f1 :rating \"r9\" . :d1 :name \"N1\" . :d2 :knows :d3 . }\n");
    t
}

/// Writes in the open transaction: new ratings and directors, and some
/// removed, so that the counts the join order uses change.
const UPDATES: &[&str] = &[
    "PREFIX : <http://ex/> INSERT DATA { :f0 :rating \"r1\" . :f3 :rating \"r2\" . :f300 :director :d1 . :f300 :rating \"r5\" . :d1 :name \"M\" }",
    "PREFIX : <http://ex/> DELETE DATA { :f4 :rating \"r4\" . :f5 :director :d1 . :f7 :genre :G1 }",
];

const QUERIES: &[&str] = &[
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r . ?f :genre ?g } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f ?p ?o } }",
    "SELECT * WHERE { ?f :director :d1 . { ?f ?p ?o } }",
    "SELECT * WHERE { ?f :director :d2 . { ?f :rating ?r } UNION { ?f :genre ?r } }",
    "SELECT * WHERE { { ?f :rating ?r } { ?f :genre ?g } { ?f :director :d1 } }",
    "SELECT * WHERE { { ?f :genre ?g } { ?f :rating ?r } }",
    "SELECT * WHERE { ?d :name \"N1\" OPTIONAL { ?f :director ?d } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :title ?t OPTIONAL { ?f :rating ?r } } }",
    "SELECT * WHERE { ?f :year \"2001\" OPTIONAL { ?f :rating ?r } OPTIONAL { ?f :genre ?g FILTER(?r != \"r1\") } }",
    "SELECT * WHERE { VALUES ?f { :f1 :f2 :f300 :nope } OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { GRAPH ?g { ?s :rating ?r } OPTIONAL { ?g :name ?n } }",
    "SELECT * WHERE { ?f :director :d3 OPTIONAL { { ?f :rating ?r } { ?f :genre ?g } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } LIMIT 7",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } ORDER BY ?d OFFSET 2 LIMIT 5",
    "ASK { ?f :director :d1 OPTIONAL { ?f :rating ?r } FILTER(!BOUND(?r)) }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :genre :G1 . ?f :rating ?r } } LIMIT 20",
    "SELECT * WHERE { VALUES (?f ?d) { (:f1 UNDEF) (UNDEF :d1) (:f300 :d1) } OPTIONAL { ?f :director ?d } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { SELECT ?f ?r WHERE { ?f :rating ?r } LIMIT 2 } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { GRAPH ?g { ?f :rating ?r } } }",
    "SELECT * WHERE { ?x :name \"N1\" OPTIONAL { ?s ?p ?x } }",
];

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

/// Run `q` on `db` under `sip`, streamed (every SELECT) or materialized.
fn run(db: &mut Database, q: &str, sip: SipMode, streaming: bool) -> Result<QueryResult, String> {
    let _sip = sip_mode_on_this_thread(sip);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    db.set_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    db.query(q).map_err(|e| e.to_string())
}

/// Every query, every way, against the materializing evaluator without
/// sideways information passing.
fn check(db: &mut Database, layout: Layout, state: &str) {
    for q in QUERIES {
        let q = &format!("PREFIX : <http://ex/> {q}");
        let reference = run(db, q, SipMode::Off, false);
        assert!(reference.is_ok(), "{layout:?} {state}: {q}: {reference:?}");
        for sip in [SipMode::Off, SipMode::Auto, SipMode::Always] {
            for streaming in [false, true] {
                assert_eq!(
                    run(db, q, sip, streaming),
                    reference,
                    "{layout:?} {state}: {sip:?}, streaming {streaming}: {q}"
                );
            }
        }
    }
}

#[test]
fn every_layout_gives_the_same_rows_in_the_same_order() {
    let scratch = TempDir::new("all");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset()).unwrap();
    for layout in Layout::all() {
        let mut db = open_layout(layout, &data, scratch.path());
        check(&mut db, layout, "committed");
        db.begin().unwrap();
        for u in UPDATES {
            db.query(u).unwrap();
        }
        check(&mut db, layout, "in a transaction");
        db.rollback().unwrap();
        check(&mut db, layout, "rolled back");
    }
}

#[test]
fn the_mode_reaches_the_evaluator_on_every_layout() {
    // An OPTIONAL without a left solution evaluates no right side — so a
    // right side's error (here a SERVICE the policy denies) is reported
    // only without sideways information passing.
    let q = "SELECT * WHERE { ?s <http://ex/nothing> ?o \
             OPTIONAL { SERVICE <http://example.invalid/sparql> { ?s ?p ?x } } }";
    let scratch = TempDir::new("mode");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset()).unwrap();
    for layout in Layout::all() {
        let mut db = open_layout(layout, &data, scratch.path());
        db.set_load_policy(LoadPolicy::restricted());
        assert!(run(&mut db, q, SipMode::Off, false).is_err(), "{layout:?}");
        let on = run(&mut db, q, SipMode::Auto, false);
        assert!(
            matches!(&on, Ok(QueryResult::Select(rs)) if rs.rows.is_empty()),
            "{layout:?}: {on:?}"
        );
    }
}

/// The positions of `needle` in `hay`.
fn find_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    hay.windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| i)
        .collect()
}

/// A group's conjunct `?s <p> ?o` whose predicate count the on-disk store
/// holds saturated (`u32::MAX`, an unknown count) and an open
/// transaction's delete adjusts below `u32::MAX` is not ordered by that
/// count (only a count below 2³¹ is taken, the bound a `COUNT(*)` trusts):
/// it is evaluated up front, as without sideways information passing, so
/// the group joins in the same order and gives its rows in the same order;
/// and a `COUNT(*)` of the pattern counts its solutions. Fails with every
/// count below `u32::MAX` taken as exact.
#[test]
fn a_saturated_disk_count_a_transaction_adjusts_does_not_order_a_group() {
    const SAT: &str = "<http://ex/sat>";
    let scratch = TempDir::new("saturated");
    // 77 subjects of <sat> with one object, so its statistics record is
    // (77, 77, 1); <q> links three subjects to each of them (231 triples).
    let mut text = String::new();
    for i in 0..77 {
        text.push_str(&format!("<http://ex/m{i}> {SAT} <http://ex/hub> .\n"));
        for x in 0..3 {
            text.push_str(&format!(
                "<http://ex/x{x}> <http://ex/q> <http://ex/m{i}> .\n"
            ));
        }
    }
    let data = scratch.path().join("data.nt");
    fs::write(&data, &text).unwrap();
    let dir = scratch.path().join("stream");
    Database::build_disk(&dir, &[&data]).unwrap();
    // Saturate <sat>'s count in the file.
    let kv = dir.join("kvstore.kv");
    let mut bytes = fs::read(&kv).unwrap();
    let record: Vec<u8> = [77u32, 77, 1]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let at = find_all(&bytes, &record);
    assert_eq!(at.len(), 1, "one statistics record (77, 77, 1): {at:?}");
    bytes[at[0]..at[0] + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&kv, &bytes).unwrap();

    let mut db = Database::open_with(
        &dir,
        &OpenOptions::new().with_disk_query_mode(DiskQueryMode::Stream),
    )
    .unwrap();
    db.set_query_cache_size(0);
    // In the transaction <sat> has 76 triples and its count reads
    // u32::MAX - 1; <q> has 231. Joined by their sizes, <sat>'s conjunct
    // comes first (rows by ?s, then ?x); ordered by that count, <q>'s
    // would (rows by ?x, then ?s).
    db.begin().unwrap();
    db.query(&format!(
        "DELETE DATA {{ <http://ex/m0> {SAT} <http://ex/hub> }}"
    ))
    .unwrap();
    let q = format!("SELECT ?s ?x WHERE {{ {{ ?s {SAT} ?o }} {{ ?x <http://ex/q> ?s }} }}");
    let reference = run(&mut db, &q, SipMode::Off, false).unwrap();
    let QueryResult::Select(rs) = &reference else {
        panic!("{reference:?}");
    };
    assert_eq!(rs.rows.len(), 76 * 3);
    assert_eq!(
        rs.rows[0][0],
        rs.rows[1][0],
        "by ?s first: {:?}",
        &rs.rows[..3]
    );
    for sip in [SipMode::Auto, SipMode::Always] {
        for streaming in [false, true] {
            assert_eq!(
                run(&mut db, &q, sip, streaming).as_ref(),
                Ok(&reference),
                "{sip:?}, streaming {streaming}"
            );
        }
    }
    let count = format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?s {SAT} ?o }}");
    for streaming in [false, true] {
        let QueryResult::Select(rs) = run(&mut db, &count, SipMode::Auto, streaming).unwrap()
        else {
            panic!("not a SELECT result");
        };
        assert_eq!(
            rs.rows,
            vec![vec![Some(
                "\"76\"^^<http://www.w3.org/2001/XMLSchema#integer>".to_string()
            )]],
            "streaming {streaming}"
        );
    }
    db.rollback().unwrap();
}
