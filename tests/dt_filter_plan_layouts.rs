//! Data test: FILTER pushdown and filter estimates
//! (`src/query/filter_push.rs`) on every storage layout — in memory, saved
//! as a snapshot and opened, the on-disk store in Materialize and in Stream
//! mode, and RocksDB with `--features rocksdb` — each also inside an open
//! transaction (whose writes a Stream-mode store keeps in its overlay) and
//! after rolling it back.
//!
//! The plans and the filter estimates read the store's exact counts
//! (contract C1 of `TripleSource`), and the pushed conjuncts are checked on
//! partial solutions the store's indexes give: on each layout and in each
//! state, every query must give, with the conjuncts pushed and the plans
//! unchanged ([`FilterPushdown::Push`]), the rows it gives with pushdown off
//! in the same order — and with the filter estimates (the default, and
//! without the scan bound) the same solutions, by the materializing and by
//! the streaming executor in the same order. Value sets, forced here, leave
//! the plans alone and so the order (`tests/dt_value_sets.rs` has more of
//! them).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::db::LoadPolicy;
use gstore::query::engine::{
    filter_pushdown_on_this_thread, force_streaming_on_this_thread, value_sets_on_this_thread,
    FilterPushdown, TopKOptions, ValueSets,
};
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_filter_layouts_{}_{}_{tag}",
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
        Layout::Memory => Database::build_from_files("filter", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("filter", &[data])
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
            drop(Database::build_rocksdb_from_files("filter", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// The dataset: 240 films with directors (three films each), integer
/// ratings, years, two actors each out of 160 people with names, genres
/// for two films in three, and a named graph.
fn dataset() -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for f in 0..240 {
        t.push_str(&format!(
            ":f{f} :director :d{} ; :year \"Y{}\" ; :rating {} ; :actor :a{} , :a{} .\n",
            f / 3,
            f % 30,
            f % 10,
            (f * 2) % 160,
            (f * 2 + 1) % 160
        ));
        if f % 3 != 0 {
            t.push_str(&format!(":f{f} :genre :G{} .\n", f % 2));
        }
    }
    for a in 0..160 {
        t.push_str(&format!(":a{a} :name \"N{}\" .\n", a % 40));
    }
    t.push_str("GRAPH :g1 { :f1 :rating 9 . :f2 :director :d1 . :d1 :name \"N1\" . }\n");
    t
}

/// Writes in the open transaction: new films, names and ratings, and some
/// removed, so that the counts the plans and the estimates use change.
const UPDATES: &[&str] = &[
    "PREFIX : <http://ex/> INSERT DATA { :f300 :director :d1 ; :rating 8 ; :year \"Y7\" ; :genre :G1 ; :actor :a3 . :a3 :name \"N3\" . :a999 :name \"N3\" }",
    "PREFIX : <http://ex/> DELETE DATA { :f4 :rating 4 . :f5 :director :d1 . :f7 :genre :G1 . :a6 :name \"N6\" }",
];

const QUERIES: &[&str] = &[
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 6) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r . ?f :year ?y FILTER(?y = \"Y7\" && ?r != 3) }",
    "SELECT * WHERE { ?f :genre ?g . ?f :year ?y FILTER(?y = \"Y7\") }",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") }",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n IN (\"N3\", \"N6\")) } LIMIT 4",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } ORDER BY ?g LIMIT 3",
    "SELECT * WHERE { ?f :director :d1 . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") }",
    "SELECT * WHERE { ?f :genre ?g . ?f :rating ?r BIND(?r * 2 AS ?k) FILTER(?g = :G1 && ?k > 10) }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r . { ?f :genre ?g . ?f :year ?y FILTER(?y < \"Y2\") } } }",
    "SELECT * WHERE { ?f :director ?d FILTER NOT EXISTS { ?f :genre ?g . ?f :rating ?r FILTER(?r > 5) } }",
    "SELECT * WHERE { { ?f :rating ?r } UNION { ?f :genre ?g } . { ?f :director ?d . ?f :year ?y FILTER(?y = \"Y1\") } }",
    "SELECT * WHERE { GRAPH ?g { ?f :rating ?r . ?f ?p ?o FILTER(?r > 2) } }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d = :d1 && RAND() < 2) }",
    "SELECT ?g (COUNT(*) AS ?c) WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } GROUP BY ?g",
    "ASK { ?f :genre ?g . ?f :year ?y FILTER(?y = \"Y29\" && ?g = :G0) }",
];

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

/// Run `q` on `db` under `push`, streamed (every SELECT) or materialized.
fn run(
    db: &mut Database,
    q: &str,
    push: FilterPushdown,
    streaming: bool,
) -> Result<QueryResult, String> {
    let _push = filter_pushdown_on_this_thread(push);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    db.set_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    db.query(q).map_err(|e| e.to_string())
}

/// The rows of a result as a sorted multiset (other results as they are).
fn sorted(r: &Result<QueryResult, String>) -> Result<QueryResult, String> {
    match r {
        Ok(QueryResult::Select(rs)) => {
            let mut rs = rs.clone();
            rs.rows.sort();
            Ok(QueryResult::Select(rs))
        }
        other => other.clone(),
    }
}

/// Every query, every way, against the materializing evaluator without
/// pushdown.
fn check(db: &mut Database, layout: Layout, state: &str) {
    for q in QUERIES {
        let q = &format!("PREFIX : <http://ex/> {q}");
        let reference = run(db, q, FilterPushdown::Off, false);
        assert!(reference.is_ok(), "{layout:?} {state}: {q}: {reference:?}");
        for streaming in [false, true] {
            for push in [FilterPushdown::Off, FilterPushdown::Push] {
                assert_eq!(
                    run(db, q, push, streaming),
                    reference,
                    "{layout:?} {state}: {push:?}, streaming {streaming}: {q}"
                );
            }
            // (These data are too small for value sets by themselves.)
            let _values = value_sets_on_this_thread(ValueSets::Always);
            assert_eq!(
                run(db, q, FilterPushdown::Push, streaming),
                reference,
                "{layout:?} {state}: value sets, streaming {streaming}: {q}"
            );
        }
        let sliced = q.contains("LIMIT");
        for push in [FilterPushdown::On, FilterPushdown::Unbounded] {
            let first = run(db, q, push, false);
            if !sliced {
                assert_eq!(
                    sorted(&first),
                    sorted(&reference),
                    "{layout:?} {state}: {push:?}: {q}"
                );
            }
            assert_eq!(
                run(db, q, push, true),
                first,
                "{layout:?} {state}: {push:?}, streamed: {q}"
            );
        }
    }
}

#[test]
fn every_layout_gives_the_same_rows() {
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
    // A conjunct that stays at the end of the BGP (an EXISTS) runs on the
    // solutions the pushed conjuncts let through only — so its error (here
    // a SERVICE the policy denies) is reported only without pushdown, where
    // it runs on every solution (`&&` evaluates both operands).
    let q = "PREFIX : <http://ex/> SELECT * WHERE { ?f :director ?d . ?f :rating ?r \
             FILTER(?d = :nobody && EXISTS { SERVICE <http://example.invalid/sparql> { ?s ?p ?x } }) }";
    let scratch = TempDir::new("mode");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset()).unwrap();
    for layout in Layout::all() {
        let mut db = open_layout(layout, &data, scratch.path());
        db.set_load_policy(LoadPolicy::restricted());
        for streaming in [false, true] {
            assert!(
                run(&mut db, q, FilterPushdown::Off, streaming).is_err(),
                "{layout:?}, streaming {streaming}"
            );
            for push in [FilterPushdown::Push, FilterPushdown::On] {
                let on = run(&mut db, q, push, streaming);
                assert!(
                    matches!(&on, Ok(QueryResult::Select(rs)) if rs.rows.is_empty()),
                    "{layout:?}, {push:?}, streaming {streaming}: {on:?}"
                );
            }
        }
    }
}
