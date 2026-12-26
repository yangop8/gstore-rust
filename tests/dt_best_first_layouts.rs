//! Data test: the `ORDER BY` order of a predicate's values
//! (`src/store/value_order.rs`) on every storage layout — in memory, the
//! on-disk store in Materialize and in Stream mode, and RocksDB with
//! `--features rocksdb` — while the values change.
//!
//! An order names values by their ids. After an insert or a delete, in a
//! transaction, when it is rolled back or committed, and when the id of a
//! literal nobody uses any more is given to another one, a query answered from
//! the best values on (`src/query/best_first.rs`) must give the rows of the
//! full evaluation; and between two changes the order is made once.

mod common;

use std::fs;
use std::path::Path;

use common::tmp::TempDir;
use gstore::parser::sparql::parse;
use gstore::query::engine::{best_first_on_this_thread, BestFirst, EvalStats, TopKOptions};
use gstore::query::{Evaluator, QueryResult};
use gstore::{Database, DiskQueryMode, OpenOptions};

const LAYOUTS: &[&str] = &[
    "memory",
    "materialize",
    "stream",
    #[cfg(feature = "rocksdb")]
    "rocksdb",
];

const PREFIXES: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The database of `layout` built from `data` under `scratch`, its query
/// cache off.
fn open_layout(layout: &str, data: &Path, scratch: &Path) -> Database {
    let dir = scratch.join(layout);
    let mut db = match layout {
        "memory" => Database::build_from_files("best", &[data]).unwrap(),
        #[cfg(feature = "rocksdb")]
        "rocksdb" => {
            drop(Database::build_rocksdb_from_files("best", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
        _ => {
            let mode = if layout == "stream" {
                DiskQueryMode::Stream
            } else {
                DiskQueryMode::Materialize
            };
            Database::build_disk(&dir, &[data]).unwrap();
            Database::open_with(&dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// The rows of `q`, by the full evaluation or under `mode`, and the work.
fn run(db: &Database, q: &str, mode: Option<BestFirst>) -> (QueryResult, EvalStats) {
    let _mode = best_first_on_this_thread(mode.unwrap_or(BestFirst::Off));
    let ev = Evaluator::new(db.dict(), db.backend())
        .with_named(db.named_graphs())
        .with_topk_options(match mode {
            Some(_) => TopKOptions::ALL,
            None => TopKOptions::NONE,
        });
    let rows = ev.evaluate(&parse(&format!("{PREFIXES}{q}")).unwrap());
    (rows.unwrap_or_else(|e| panic!("{e}: {q}")), ev.stats())
}

/// SplitMix64: a small deterministic PRNG (no dependencies).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// A value: of several kinds, many of them used once or twice, so that one
/// goes with its last triple, and its id to a new one.
fn value(rng: &mut Rng) -> String {
    let n = rng.below(400);
    match rng.below(8) {
        0 => format!("\"s{n}\""),
        1 => format!("\"s{}\"@en", n / 4),
        2 => format!("{}.50", n / 4),
        3 => format!("\"{}\"^^xsd:double", n / 4),
        4 => format!(":x{}", n / 8),
        5 => format!("\"20{:02}-01-01T00:00:00Z\"^^xsd:dateTime", n % 90),
        _ => format!("{n}"),
    }
}

fn dataset(rng: &mut Rng) -> String {
    let mut t = format!("@prefix : <http://ex/> . {}\n", {
        "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> ."
    });
    let mut item = |i: usize| {
        let (v, w) = (value(rng), value(rng));
        format!(":x{i} :val {v} ; :other {w} ; :name \"n{}\" .\n", i % 7)
    };
    for i in 0..60 {
        t.push_str(&item(i));
    }
    let graph: String = (0..40).map(&mut item).collect();
    format!("{t}GRAPH :g {{\n{graph}}}\n")
}

/// Queries that can be answered from the best values: of the changing
/// predicates, and of one that stays as it is.
fn queries() -> Vec<String> {
    let mut out = Vec::new();
    for body in [
        "?x :val ?v",
        "?x :val ?v ; :name ?n FILTER(?n != \"n3\")",
        "?x :other ?w ; :val ?v FILTER(?v < 300)",
        "?x :other ?v ; :val ?w",
        "?x :name ?v",
        "GRAPH :g { ?x :val ?v ; :name ?n }",
    ] {
        for (key, limit) in [("?v", 5), ("DESC(?v)", 3), ("DESC(?v) ?x", 12)] {
            out.push(format!(
                "SELECT * WHERE {{ {body} }} ORDER BY {key} LIMIT {limit}"
            ));
        }
    }
    out
}

/// An update of a few triples, in one graph or the other.
fn update(rng: &mut Rng) -> String {
    let (x, p) = (rng.below(70), ["val", "val", "other"][rng.below(3)]);
    let v = value(rng);
    let (open, close) = [("", ""), ("", ""), ("GRAPH :g {", "}")][rng.below(3)];
    match rng.below(7) {
        // The best one, from both ends.
        0 => format!("INSERT DATA {{ {open} :x{x} :{p} _:first{x}, \"2100-01-01T00:00:00Z\"^^xsd:dateTime {close} }}"),
        1 => format!(
            "DELETE {{ {open} ?x :{p} ?v {close} }} WHERE {{ SELECT ?x ?v WHERE {{ {open} ?x :{p} ?v {close} }} \
             ORDER BY {}(?v) LIMIT 1 }}",
            ["DESC", "ASC"][rng.below(2)]
        ),
        2 | 3 => format!("INSERT DATA {{ {open} :x{x} :{p} {v} . :x{} :{p} {} {close} }}", rng.below(70), value(rng)),
        4 => format!("DELETE WHERE {{ {open} :x{x} :{p} ?v {close} }}"),
        // A value of its own goes and another one comes.
        5 => format!(
            "DELETE {{ {open} :x{x} :{p} ?v {close} }} INSERT {{ {open} :x{x} :{p} \"new{}\" {close} }} \
             WHERE {{ {open} :x{x} :{p} ?v {close} }}",
            rng.below(1000)
        ),
        _ => format!("DELETE DATA {{ {open} :x{x} :{p} {v} {close} }}"),
    }
}

/// Every query in each mode against the full evaluation, twice: what the first
/// round made is there for the second. Returns how often there was an order,
/// and how many were made in either round.
fn check(db: &Database, queries: &[String], state: &str) -> [u64; 3] {
    let mut counts = [0; 3];
    for round in [1, 2] {
        for q in queries {
            let (full, _) = run(db, q, None);
            for mode in [BestFirst::Always, BestFirst::Within(3000), BestFirst::Auto] {
                let (rows, work) = run(db, q, Some(mode));
                assert_eq!(rows, full, "{state}, {mode:?}: {q}");
                counts[0] += work.best_first_runs;
                counts[round] += work.value_orders_made;
            }
        }
    }
    counts
}

#[test]
fn an_order_follows_the_values_on_every_layout() {
    let scratch = TempDir::new("best_first_layouts");
    let queries = queries();
    for &layout in LAYOUTS {
        let mut rng = Rng(0x006f_7264_6572);
        let data = scratch.path().join("data.trig");
        fs::write(&data, dataset(&mut rng)).unwrap();
        let mut db = open_layout(layout, &data, scratch.path());
        // Three predicates and one in the named graph, each made once.
        let [runs, made, again] = check(&db, &queries, layout);
        assert_eq!((made, again), (4, 0), "{layout}");
        assert!(runs >= 36, "{layout}: {runs}");

        let mut open = false;
        let mut in_transaction = 0;
        for step in 0..60 {
            let mut state = format!("{layout}, step {step}, in a transaction: {open}");
            match rng.below(6) {
                0 if !open => {
                    db.begin().unwrap();
                    open = true;
                }
                0 if step % 2 == 0 => {
                    db.commit().unwrap();
                    open = false;
                }
                0 => {
                    db.rollback().unwrap();
                    open = false;
                }
                _ => {
                    let u = update(&mut rng);
                    db.query(&format!("{PREFIXES}{u}"))
                        .unwrap_or_else(|e| panic!("{state}: {e}: {u}"));
                    state = format!("{state}, after {u}");
                }
            }
            let some = &queries[rng.below(6)..];
            let some: Vec<String> = some.iter().step_by(1 + rng.below(4)).cloned().collect();
            let [runs, _, again] = check(&db, &some, &state);
            assert_eq!(again, 0, "{state}: made twice");
            if open {
                in_transaction += runs;
            }
        }
        assert!(in_transaction > 20, "{layout}: {in_transaction}");
    }
}
