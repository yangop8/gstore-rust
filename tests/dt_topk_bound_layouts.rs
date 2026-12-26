//! Data test: the bound a full top-k heap puts on its pattern
//! (`src/query/key_bound.rs`) on every storage layout — in memory, saved as
//! a snapshot and opened, the on-disk store in Materialize and in Stream
//! mode, and RocksDB with `--features rocksdb` — each also inside an open
//! transaction (whose new terms get ids after the others and whose writes a
//! Stream-mode store keeps in its overlay) and after rolling it back.
//!
//! The bound reads the values of the ids the store's scans hand out, and
//! drops rows in the middle of those scans: on each layout and in each state
//! every query must give the rows of the full evaluation, in its order.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::query::engine::TopKOptions;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_topk_bound_{}_{}_{tag}",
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
        Layout::Memory => Database::build_from_files("bound", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("bound", &[data])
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
            drop(Database::build_rocksdb_from_files("bound", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// 300 items with values of every kind in no particular order (ten that sort
/// before or after the integers, many ties), links, names and a named graph.
fn dataset() -> String {
    let mut t = String::from(
        "@prefix : <http://ex/> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..300u32 {
        let v = (i * 7919 + 13) % 101;
        let value = match i % 30 {
            0 => format!("\"s{v}\""),
            1 => format!("\"t{v}\"@en"),
            2 => format!("\"{v}.5\"^^xsd:decimal"),
            3 => format!("\"{v}e-1\"^^xsd:double"),
            4 => "\"NaN\"^^xsd:double".into(),
            5 => format!(":v{v}"),
            6 => format!("_:b{v}"),
            7 => "\"q\\\"uote\\\\\"".into(),
            _ => v.to_string(),
        };
        t.push_str(&format!(
            ":i{i} :val {value} ; :year \"{}\" ; :next :i{} .\n",
            1900 + v,
            (i * 13 + 5) % 300
        ));
        for j in 0..i % 4 {
            t.push_str(&format!(
                ":i{i} :link :n{i}_{j} . :n{i}_{j} :name \"N{}\" .\n",
                (i + j) % 17
            ));
        }
    }
    t.push_str("GRAPH :g1 {\n");
    for i in 0..80 {
        t.push_str(&format!(
            ":i{i} :val {} ; :link :i{}, :i{} .\n",
            (i * 37) % 80,
            i + 1,
            i + 2
        ));
    }
    t.push_str("}\n");
    t
}

/// Writes in the open transaction: values that sort first and last, on old
/// and on new items, and some of the best ones removed.
const UPDATES: &[&str] = &[
    "INSERT DATA { :i7 :val -5 . :new1 :val -7 ; :link :n1_0 ; :next :i1 . :new2 :val 1000 ; :link :n2_0 }",
    "DELETE WHERE { :i40 :val ?v }",
    "DELETE { ?i :val 13 } INSERT { ?i :val \"zz\" } WHERE { ?i :val 13 }",
    "INSERT DATA { :i8 :val _:fresh ; :year \"1800\" . :new1 :year \"2300\" }",
];

const PATTERNS: &[(&str, &[&str])] = &[
    ("?i :val ?v . ?i :link ?n", &["?v", "?i"]),
    ("?i :val ?v . ?i :link ?n . ?n :name ?m", &["?v", "?m"]),
    ("?i :year ?y . ?i :val ?v . ?i :link ?n", &["?y", "?v"]),
    (
        "?i :val ?v OPTIONAL { ?i :link ?n . ?n :name ?m }",
        &["?v", "?m"],
    ),
    ("?i :val ?v OPTIONAL { ?i :next/:next ?n }", &["?v"]),
    ("?i :val ?v MINUS { ?i :link ?n }", &["?v", "?i"]),
    (
        "{ ?i :val ?v . ?i :link ?n } UNION { ?i :year ?v . ?i :next ?n }",
        &["?v"],
    ),
    (
        "?i :val ?v . ?i :link ?n BIND(?v * 2 AS ?w) FILTER(?w != 4)",
        &["?w", "?v"],
    ),
    (
        "?i :val ?v . { { ?i :link ?n } UNION { ?i :next ?n } }",
        &["?v"],
    ),
    ("?i :val ?v . ?i :next/:next ?n", &["?v"]),
    ("GRAPH ?g { ?i :val ?v . ?i :link ?n }", &["?v", "?g"]),
    ("?i :val ?v . ?i ?p ?n FILTER(?n != :i5)", &["?v"]),
];

const KEYS: &[&str] = &[
    "?k",
    "DESC(?k)",
    "STR(?k)",
    "DESC(?k + 1)",
    "xsd:integer(?k)",
];

/// Every query with the heap (and so its bound) against the full evaluation.
/// Returns how many rows came out, so that a caller can see they are there.
fn check(db: &mut Database, layout: Layout, state: &str) -> usize {
    let mut rows = 0;
    for (pattern, vars) in PATTERNS {
        for var in *vars {
            for key in KEYS {
                let key = key.replace("?k", var);
                for select in ["SELECT *", "SELECT DISTINCT ?v ?i"] {
                    for limit in ["LIMIT 3", "LIMIT 20 OFFSET 5"] {
                        let q = format!(
                            "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
                             {select} WHERE {{ {pattern} }} ORDER BY {key} ?v {limit}"
                        );
                        db.set_topk_options(TopKOptions::NONE);
                        let full = db.query(&q).unwrap();
                        db.set_topk_options(TopKOptions::ALL);
                        let heap = db.query(&q).unwrap();
                        assert_eq!(heap, full, "{layout:?} {state}: {q}");
                        if let QueryResult::Select(rs) = heap {
                            rows += rs.rows.len();
                        }
                    }
                }
            }
        }
    }
    rows
}

#[test]
fn a_bounded_heap_gives_the_same_rows_on_every_layout() {
    let scratch = TempDir::new("all");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset()).unwrap();
    for layout in Layout::all() {
        let mut db = open_layout(layout, &data, scratch.path());
        let committed = check(&mut db, layout, "committed");
        assert!(committed > 3000, "{committed}");
        db.begin().unwrap();
        for u in UPDATES {
            db.query(&format!("PREFIX : <http://ex/> {u}")).unwrap();
        }
        check(&mut db, layout, "in a transaction");
        db.rollback().unwrap();
        assert_eq!(check(&mut db, layout, "rolled back"), committed);
    }
}
