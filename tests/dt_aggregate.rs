//! Data test (performance package `agg`): the aggregation fast paths of
//! `src/query/aggregate.rs` give the answers of the plain evaluation on every
//! storage layout, inside a transaction too, and the work counters show
//! that they run.
//!
//! * **Same answers everywhere.** A battery of aggregate and `ORDER BY`
//!   queries runs on every layout (in memory; saved as a snapshot and
//!   opened; the on-disk store in Materialize and in Stream mode; RocksDB
//!   with `--features rocksdb`), with the default executor options and with
//!   [`TopKOptions::NONE`]: the two must return the same rows in the same
//!   order. Where a second formulation of a query takes the other code path
//!   (`COUNT(?v)` and `COUNT(COALESCE(?v))`, `GROUP BY ?p` and
//!   `GROUP BY (COALESCE(?p) AS ?k)`, `ORDER BY ?x` and
//!   `ORDER BY (COALESCE(?x))`, `COUNT(*)` and `SUM(1)`) both must return
//!   the same rows. Every layout must return the rows of the in-memory
//!   database (in order where the query fixes the order), and `COUNT(*)`
//!   over one pattern must be the number of distinct triples the test wrote.
//! * **Inside a transaction.** The same, after the open transaction deleted
//!   every triple of one predicate and some of another and inserted triples
//!   of a predicate the database did not have (the stored per-predicate
//!   counts are stale until the commit), and again after the rollback.
//! * **The fast paths run.** On an in-memory database, through the
//!   evaluator's counters ([`EvalStats`]): `COUNT(*)` over one pattern reads
//!   the store's count (no binding produced), `COUNT(*)` over a join and
//!   a query whose only results are `COUNT(?v)` / `COUNT(DISTINCT ?v)` are
//!   streamed, and `ORDER BY … LIMIT` after `GROUP BY` keeps a bounded heap
//!   of group rows — unless `OFFSET + LIMIT` reaches the number of groups.
//!   These fail on the code before the package.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

use common::tmp::TempDir;
use gstore::parser::sparql::parse;
use gstore::query::engine::{EvalStats, Evaluator, TopKOptions};
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

const EX: &str = "http://ex/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

// ---- the data -------------------------------------------------------------

/// A small deterministic generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn iri(local: &str) -> String {
    format!("<{EX}{local}>")
}

/// The test's triples: `(subject, predicate, object)` in N-Triples syntax,
/// the default graph's and the named graph's.
struct Data {
    default: BTreeSet<(String, String, String)>,
    named: BTreeSet<(String, String, String)>,
}

impl Data {
    fn new(seed: u64) -> Data {
        let mut rng = Rng(seed);
        let numbers = [
            format!("\"1\"^^<{XSD}integer>"),
            format!("\"01\"^^<{XSD}integer>"),
            format!("\"2\"^^<{XSD}integer>"),
            format!("\"-3\"^^<{XSD}integer>"),
            format!("\"1.0\"^^<{XSD}decimal>"),
            format!("\"NaN\"^^<{XSD}double>"),
            format!("\"INF\"^^<{XSD}double>"),
            format!("\"-INF\"^^<{XSD}double>"),
            format!("\"0.0e0\"^^<{XSD}double>"),
            format!("\"-0.0e0\"^^<{XSD}double>"),
        ];
        let names = [
            "\"a\"".to_string(),
            "\"b\"".to_string(),
            "\"a\"@en".to_string(),
            format!("\"{EX}s1\""),
            "\"\"".to_string(),
        ];
        let mut default = BTreeSet::new();
        let subject = |rng: &mut Rng| {
            // Skewed: low numbers are frequent (many ties among the counts).
            let spread = 1 + rng.below(70);
            if rng.below(25) == 0 {
                format!("_:b{}", rng.below(3))
            } else {
                iri(&format!("s{}", rng.below(spread)))
            }
        };
        for _ in 0..420 {
            let s = subject(&mut rng);
            let spread = 1 + rng.below(70);
            let o = iri(&format!("s{}", rng.below(spread)));
            default.insert((s, iri("p"), o));
        }
        for _ in 0..120 {
            let s = subject(&mut rng);
            let o = iri(&format!("s{}", rng.below(40)));
            default.insert((s, iri("q"), o));
        }
        for _ in 0..60 {
            let s = subject(&mut rng);
            let o = names[rng.below(names.len())].clone();
            default.insert((s, iri("r"), o));
        }
        for i in 0..50 {
            let s = iri(&format!("s{}", i % 37));
            default.insert((s, iri("name"), names[rng.below(names.len())].clone()));
        }
        for _ in 0..70 {
            let s = subject(&mut rng);
            default.insert((s, iri("n"), numbers[rng.below(numbers.len())].clone()));
        }
        // The predicate as an object, and a subject equal to an object.
        default.insert((iri("s1"), iri("q"), iri("p")));
        default.insert((iri("s2"), iri("p"), iri("s2")));
        let mut named = BTreeSet::new();
        for _ in 0..25 {
            let s = subject(&mut rng);
            let o = iri(&format!("s{}", rng.below(10)));
            named.insert((s, iri("p"), o));
        }
        Data { default, named }
    }

    fn nquads(&self) -> String {
        let mut out = String::new();
        for (s, p, o) in &self.default {
            out.push_str(&format!("{s} {p} {o} .\n"));
        }
        for (s, p, o) in &self.named {
            out.push_str(&format!("{s} {p} {o} {} .\n", iri("g")));
        }
        out
    }

    /// The number of default-graph triples whose predicate is `p`.
    fn count(&self, p: &str) -> u64 {
        self.default.iter().filter(|t| t.1 == iri(p)).count() as u64
    }
}

// ---- the layouts ------------------------------------------------------------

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

/// A fresh database of `layout` built from the file `data`, in its own
/// directory under `scratch`; its query cache off (the cache is keyed by the
/// query text only and would answer the second executor setting with the
/// first one's result).
fn open_layout(layout: Layout, data: &Path, scratch: &Path) -> Database {
    let dir = scratch.join(format!("{layout:?}"));
    let mut db = match layout {
        Layout::Memory => Database::build_from_files("agg", &[data]).unwrap(),
        Layout::Snapshot => {
            Database::build_from_files("agg", &[data])
                .unwrap()
                .save(&dir)
                .unwrap();
            Database::open(&dir).unwrap()
        }
        Layout::DiskMaterialize | Layout::DiskStream => {
            let mode = if layout == Layout::DiskStream {
                DiskQueryMode::Stream
            } else {
                DiskQueryMode::Materialize
            };
            Database::build_disk(&dir, &[data]).unwrap();
            Database::open_with(&dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
        }
        #[cfg(feature = "rocksdb")]
        Layout::RocksDb => {
            drop(Database::build_rocksdb_from_files("agg", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

// ---- the battery --------------------------------------------------------

const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// How a query's answer is compared across layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Across {
    /// The query fixes the order of its rows: the same rows in the same
    /// order on every layout.
    InOrder,
    /// The same rows, in any order (no `ORDER BY`, or ties the store's
    /// order breaks).
    AsBag,
    /// Not compared across layouts: a `LIMIT` cuts through ties, so which
    /// rows are kept depends on the store's order.
    No,
}

/// `(query, across layouts, a formulation taking the other code path)`.
const BATTERY: &[(&str, Across, Option<&str>)] = &[
    // COUNT(*) without the solutions.
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :p ?o }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s ?p ?o }"),
    ),
    (
        "SELECT (COUNT(*) AS ?a) (COUNT(*) AS ?b) WHERE { ?s :r ?o }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?a) (SUM(1) AS ?b) WHERE { ?s :r ?o }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :t ?o }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :t ?o }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :missing ?o }",
        Across::InOrder,
        None,
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?s }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :p ?s }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?s }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s ?p ?s }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { :s1 ?p ?o }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { :s1 ?p ?o }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o . ?o :q ?x }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :p ?o . ?o :q ?x }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { { SELECT ?s WHERE { ?s :p ?o } LIMIT 7 } }",
        Across::InOrder,
        None,
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o } OFFSET 1",
        Across::InOrder,
        None,
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o } LIMIT 0",
        Across::InOrder,
        None,
    ),
    // Review: inside GRAPH the named graph's own store counts; anonymous
    // variables; a trailing VALUES (joined after grouping, no shortcut).
    (
        "SELECT ?n WHERE { GRAPH :g { SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o } } }",
        Across::InOrder,
        Some("SELECT ?n WHERE { GRAPH :g { SELECT (SUM(1) AS ?n) WHERE { ?s :p ?o } } }"),
    ),
    (
        "SELECT ?g ?n WHERE { GRAPH ?g { SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o } } }",
        Across::InOrder,
        Some("SELECT ?g ?n WHERE { GRAPH ?g { SELECT (SUM(1) AS ?n) WHERE { ?s ?p ?o } } }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { [] :q [] }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { [] :q [] }"),
    ),
    (
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :q ?o } VALUES ?z { 1 2 }",
        Across::InOrder,
        Some("SELECT (SUM(1) AS ?n) WHERE { ?s :q ?o } VALUES ?z { 1 2 }"),
    ),
    // COUNT(?v) on ids.
    (
        "SELECT (COUNT(?nm) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }",
        Across::InOrder,
        Some("SELECT (COUNT(COALESCE(?nm)) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }"),
    ),
    (
        "SELECT (COUNT(DISTINCT ?o) AS ?n) WHERE { ?s :p ?o }",
        Across::InOrder,
        Some("SELECT (COUNT(DISTINCT COALESCE(?o)) AS ?n) WHERE { ?s :p ?o }"),
    ),
    (
        "SELECT (COUNT(DISTINCT ?p) AS ?n) (COUNT(?p) AS ?m) WHERE { ?s ?p ?o }",
        Across::InOrder,
        Some(
            "SELECT (COUNT(DISTINCT COALESCE(?p)) AS ?n) (COUNT(COALESCE(?p)) AS ?m) \
             WHERE { ?s ?p ?o }",
        ),
    ),
    (
        "SELECT (COUNT(DISTINCT ?x) AS ?n) WHERE { { ?s ?x ?o } UNION { ?x :q ?o } }",
        Across::InOrder,
        Some("SELECT (COUNT(DISTINCT COALESCE(?x)) AS ?n) WHERE { { ?s ?x ?o } UNION { ?x :q ?o } }"),
    ),
    (
        "SELECT (COUNT(DISTINCT ?v) AS ?n) (COUNT(?v) AS ?m) WHERE { ?s :n ?v }",
        Across::InOrder,
        None,
    ),
    // Review: a mixed predicate variable (entity-space ids) with VALUES
    // terms that are and are not predicates.
    (
        "SELECT (COUNT(DISTINCT ?x) AS ?n) (COUNT(?x) AS ?m) \
         WHERE { { ?s ?x ?o } UNION { VALUES ?x { :p :q :zz :s1 } } }",
        Across::InOrder,
        Some(
            "SELECT (COUNT(DISTINCT COALESCE(?x)) AS ?n) (COUNT(COALESCE(?x)) AS ?m) \
             WHERE { { ?s ?x ?o } UNION { VALUES ?x { :p :q :zz :s1 } } }",
        ),
    ),
    (
        "SELECT ?s (COUNT(DISTINCT ?nm) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?s :r ?nm } } \
         GROUP BY ?s ORDER BY ?s",
        Across::InOrder,
        Some(
            "SELECT ?s (COUNT(DISTINCT COALESCE(?nm)) AS ?n) \
             WHERE { ?s :p ?o OPTIONAL { ?s :r ?nm } } GROUP BY ?s ORDER BY ?s",
        ),
    ),
    // GROUP BY keys.
    (
        "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?p",
        Across::InOrder,
        Some(
            "SELECT ?k (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (COALESCE(?p) AS ?k) \
             ORDER BY ?k",
        ),
    ),
    (
        "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p",
        Across::AsBag,
        Some("SELECT ?k (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (COALESCE(?p) AS ?k)"),
    ),
    (
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :n ?o } GROUP BY ?o",
        Across::AsBag,
        None,
    ),
    (
        "SELECT ?s ?nm (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :name ?nm } } \
         GROUP BY ?s ?nm ORDER BY ?s ?nm",
        Across::InOrder,
        Some(
            "SELECT ?s ?k (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :name ?nm } } \
             GROUP BY ?s (COALESCE(?nm) AS ?k) ORDER BY ?s ?k",
        ),
    ),
    (
        "SELECT ?s ?p ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o . ?s :q ?x } \
         GROUP BY ?s ?p ?o HAVING (COUNT(*) > 1) ORDER BY ?s ?p ?o",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s HAVING (COUNT(*) > 6) \
         ORDER BY ?s",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?s (SUM(?v) AS ?t) (MIN(?v) AS ?lo) (MAX(?v) AS ?hi) WHERE { ?s :n ?v } \
         GROUP BY ?s ORDER BY ?s",
        Across::InOrder,
        None,
    ),
    (
        "SELECT (STR(?nm) AS ?k) (COUNT(*) AS ?c) WHERE { ?s :name ?nm } GROUP BY (STR(?nm)) \
         ORDER BY ?k",
        Across::InOrder,
        None,
    ),
    (
        "SELECT DISTINCT ?c WHERE { { SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s } } \
         ORDER BY ?c",
        Across::InOrder,
        None,
    ),
    // ORDER BY … LIMIT after GROUP BY: the group heap.
    (
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ORDER BY DESC(?c) ?s LIMIT 5",
        Across::InOrder,
        Some(
            "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s \
             ORDER BY DESC(?c) (COALESCE(?s)) LIMIT 5",
        ),
    ),
    (
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s \
         ORDER BY DESC(?c) ?s LIMIT 3 OFFSET 2",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s \
         ORDER BY DESC(?c) ?s LIMIT 1000",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ORDER BY DESC(?c) LIMIT 5",
        Across::No,
        None,
    ),
    (
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :n ?o } GROUP BY ?o ORDER BY DESC(?o) LIMIT 4",
        Across::No,
        None,
    ),
    (
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s \
         ORDER BY DESC(?c) ?s LIMIT 3 VALUES ?s { :s1 :s2 :s3 :s4 :s5 :s6 }",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?p (COUNT(DISTINCT ?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p \
         ORDER BY DESC(?c) ?p LIMIT 2",
        Across::InOrder,
        None,
    ),
    (
        "SELECT ?s (SAMPLE(?o) AS ?x) (COUNT(*) AS ?c) WHERE { ?s :q ?o } GROUP BY ?s \
         ORDER BY DESC(?c) ?s LIMIT 4",
        Across::No,
        None,
    ),
    // ORDER BY keys computed once (no GROUP BY).
    (
        "SELECT ?s ?o WHERE { ?s :p ?o } ORDER BY ?o DESC(?s)",
        Across::InOrder,
        Some("SELECT ?s ?o WHERE { ?s :p ?o } ORDER BY (COALESCE(?o)) DESC(COALESCE(?s))"),
    ),
    (
        "SELECT ?s ?nm WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } } ORDER BY ?nm ?s ?o",
        Across::InOrder,
        Some(
            "SELECT ?s ?nm WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } } \
             ORDER BY (COALESCE(?nm)) ?s ?o",
        ),
    ),
    (
        "SELECT ?s ?v WHERE { ?s :n ?v } ORDER BY DESC(?v)",
        Across::AsBag,
        Some("SELECT ?s ?v WHERE { ?s :n ?v } ORDER BY DESC(COALESCE(?v))"),
    ),
    (
        "SELECT ?p ?o WHERE { :s1 ?p ?o } ORDER BY ?p ?o",
        Across::InOrder,
        Some("SELECT ?p ?o WHERE { :s1 ?p ?o } ORDER BY (COALESCE(?p)) ?o"),
    ),
];

type Rows = Vec<Vec<Option<String>>>;

fn select(db: &mut Database, q: &str) -> Rows {
    match db.query(q) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        other => panic!("{q}: {other:?}"),
    }
}

/// The integer in an `xsd:integer` result cell.
fn integer(cell: &Option<String>) -> u64 {
    let s = cell.as_deref().unwrap_or_else(|| panic!("unbound count"));
    let digits: String = s
        .trim_start_matches('"')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("not a count: {s}"))
}

/// Run the battery on `db`: the default options against
/// [`TopKOptions::NONE`] (same rows, same order) and each query against its
/// other formulation. Returns the answers, in battery order.
fn run_battery(db: &mut Database, what: &str) -> Vec<Rows> {
    let mut out = Vec::new();
    for &(q, _, other) in BATTERY {
        let q = format!("{PREFIX}{q}");
        db.set_topk_options(TopKOptions::NONE);
        let plain = select(db, &q);
        db.set_topk_options(TopKOptions::default());
        let fast = select(db, &q);
        assert_eq!(fast, plain, "{what}: default options vs NONE: {q}");
        if let Some(other) = other {
            let other = format!("{PREFIX}{other}");
            assert_eq!(select(db, &other), fast, "{what}: {q}\n  vs {other}");
        }
        out.push(fast);
    }
    out
}

/// A row set with every blank node's label reduced to the label the data
/// gave it: a database scopes the labels it hands out (`_:<scope>_b0`), and
/// the scope differs from one database to the next.
fn data_labels(rows: &Rows) -> Rows {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|cell| {
                    cell.as_ref().map(|c| match c.strip_prefix("_:") {
                        Some(label) => format!("_:{}", label.rsplit('_').next().unwrap_or(label)),
                        None => c.clone(),
                    })
                })
                .collect()
        })
        .collect()
}

/// The answers of two layouts agree as [`Across`] says.
fn compare_layouts(what: &str, got: &[Rows], want: &[Rows]) {
    for ((&(q, across, _), got), want) in BATTERY.iter().zip(got).zip(want) {
        let (got, want) = (&data_labels(got), &data_labels(want));
        match across {
            Across::InOrder => assert_eq!(got, want, "{what}: {q}"),
            Across::AsBag => {
                let (mut got, mut want) = (got.clone(), want.clone());
                got.sort();
                want.sort();
                assert_eq!(got, want, "{what}: {q}");
            }
            Across::No => assert_eq!(got.len(), want.len(), "{what}: {q}"),
        }
    }
}

/// `COUNT(*)` over one pattern is the number of triples the test wrote.
fn check_counts(db: &mut Database, data: &Data, what: &str) {
    for p in ["p", "q", "r", "name", "n", "t", "missing"] {
        let q = format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?s <{EX}{p}> ?o }}");
        assert_eq!(integer(&select(db, &q)[0][0]), data.count(p), "{what}: {q}");
    }
    let q = "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }";
    assert_eq!(
        integer(&select(db, q)[0][0]),
        data.default.len() as u64,
        "{what}: {q}"
    );
}

/// Every layout answers the battery like the in-memory database, with and
/// without the fast paths, before, inside and after a transaction.
#[test]
fn every_layout_gives_the_plain_answers_also_inside_a_transaction() {
    let scratch = TempDir::new("dt_agg");
    let data = Data::new(7);
    let file = scratch.join("data.nq");
    std::fs::write(&file, data.nquads()).unwrap();

    // The transaction's changes: every `:r` triple (`DELETE WHERE`) and
    // every third `:p` triple without a blank node (`DELETE DATA`) deleted,
    // `:t` (a predicate the database does not have) and some `:p` triples
    // with new terms inserted.
    let mut changed = Data {
        default: data.default.clone(),
        named: data.named.clone(),
    };
    changed.default.retain(|t| t.1 != iri("r"));
    let deleted: Vec<(String, String, String)> = data
        .default
        .iter()
        .filter(|t| t.1 == iri("p") && !t.0.starts_with("_:"))
        .step_by(3)
        .cloned()
        .collect();
    let inserted: Vec<(String, String, String)> = (0..30)
        .map(|i| {
            (
                iri(&format!("s{}", i % 9)),
                iri("t"),
                iri(&format!("new{i}")),
            )
        })
        .chain((0..20).map(|i| {
            (
                iri(&format!("new{i}")),
                iri("p"),
                iri(&format!("s{}", i % 4)),
            )
        }))
        .collect();
    for t in &deleted {
        changed.default.remove(t);
    }
    for t in &inserted {
        changed.default.insert(t.clone());
    }
    let triples = |ts: &[(String, String, String)]| -> String {
        ts.iter()
            .map(|(s, p, o)| format!("{s} {p} {o} ."))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let delete = format!("DELETE DATA {{ {} }}", triples(&deleted));
    let insert = format!("INSERT DATA {{ {} }}", triples(&inserted));

    let mut reference: Option<(Vec<Rows>, Vec<Rows>)> = None;
    for layout in Layout::all() {
        let what = format!("{layout:?}");
        let mut db = open_layout(layout, &file, scratch.path());
        check_counts(&mut db, &data, &what);
        let before = run_battery(&mut db, &what);

        db.begin().unwrap();
        db.query(&format!("{PREFIX}DELETE WHERE {{ ?s :r ?o }}"))
            .unwrap();
        db.query(&delete).unwrap();
        db.query(&insert).unwrap();
        let in_txn = format!("{what} (in a transaction)");
        check_counts(&mut db, &changed, &in_txn);
        let during = run_battery(&mut db, &in_txn);
        db.rollback().unwrap();

        let after_what = format!("{what} (after the rollback)");
        check_counts(&mut db, &data, &after_what);
        let after = run_battery(&mut db, &after_what);
        compare_layouts(&after_what, &after, &before);

        match &reference {
            None => reference = Some((before, during)),
            Some((mem_before, mem_during)) => {
                compare_layouts(&what, &before, mem_before);
                compare_layouts(&in_txn, &during, mem_during);
            }
        }
    }
}

// ---- the fast paths run ---------------------------------------------------

fn evaluate(db: &Database, q: &str, options: TopKOptions) -> (Rows, EvalStats) {
    let query = parse(&format!("{PREFIX}{q}")).unwrap_or_else(|e| panic!("{q}: {e}"));
    let ev = Evaluator::new(db.dict(), db.store()).with_topk_options(options);
    let rows = match ev.evaluate(&query) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        other => panic!("{q}: {other:?}"),
    };
    (rows, ev.stats())
}

/// An in-memory database of a dataset's default graph.
fn memory_db() -> Database {
    let data = Data::new(11);
    let nt: String = data
        .default
        .iter()
        .map(|(s, p, o)| format!("{s} {p} {o} .\n"))
        .collect();
    Database::build_from_str("agg", &nt).unwrap()
}

/// Failing before: `COUNT(*)` over one triple pattern produced (and kept)
/// every solution to count them; it now reads the store's count.
#[test]
fn count_star_over_one_pattern_produces_no_binding() {
    let db = memory_db();
    for q in [
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o }",
        "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
    ] {
        let (plain, plain_stats) = evaluate(&db, q, TopKOptions::NONE);
        let (fast, stats) = evaluate(&db, q, TopKOptions::ALL);
        assert_eq!(fast, plain, "{q}");
        assert!(plain_stats.bgp_bindings > 100, "{q}: {plain_stats:?}");
        assert_eq!(stats.bgp_bindings, 0, "{q}: {stats:?}");
    }
}

/// Failing before: `COUNT(*)` over a join or an OPTIONAL materialized every
/// solution; it is now counted as the streaming executor produces them.
#[test]
fn count_star_over_a_join_is_streamed() {
    let db = memory_db();
    for q in [
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o . ?o :q ?x }",
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }",
    ] {
        let (plain, plain_stats) = evaluate(&db, q, TopKOptions::NONE);
        let (fast, stats) = evaluate(&db, q, TopKOptions::ALL);
        assert_eq!(fast, plain, "{q}");
        assert_eq!(plain_stats.streamed, 0, "{q}: {plain_stats:?}");
        assert_eq!(stats.streamed, 1, "{q}: {stats:?}");
    }
}

/// Failing before: a query whose only results are `COUNT(?v)` /
/// `COUNT(DISTINCT ?v)` materialized every solution; it now counts them as
/// the streaming executor produces them, unless one pattern is all there is
/// to count: then the store's statistics answer.
#[test]
fn count_only_queries_are_streamed() {
    let db = memory_db();
    for q in [
        "SELECT (COUNT(DISTINCT ?p) AS ?n) WHERE { ?s ?p ?o }",
        "SELECT (COUNT(?o) AS ?n) (COUNT(DISTINCT ?s) AS ?d) WHERE { ?s :p ?o }",
    ] {
        let (plain, plain_stats) = evaluate(&db, q, TopKOptions::NONE);
        let (fast, stats) = evaluate(&db, q, TopKOptions::ALL);
        assert_eq!(fast, plain, "{q}");
        assert_eq!(plain_stats.index_counts, 0, "{q}: {plain_stats:?}");
        assert_eq!(
            (stats.index_counts, stats.streamed, stats.bgp_bindings),
            (1, 0, 0),
            "{q}: {stats:?}"
        );
    }
    for q in [
        "SELECT (COUNT(DISTINCT ?p) AS ?n) WHERE { ?s ?p ?o . ?s :name ?nm }",
        "SELECT (COUNT(?nm) AS ?n) (COUNT(DISTINCT ?nm) AS ?d) (COUNT(*) AS ?m) \
         WHERE { ?s :p ?o OPTIONAL { ?o :name ?nm } }",
    ] {
        let (plain, plain_stats) = evaluate(&db, q, TopKOptions::NONE);
        let (fast, stats) = evaluate(&db, q, TopKOptions::ALL);
        assert_eq!(fast, plain, "{q}");
        assert_eq!(plain_stats.streamed, 0, "{q}: {plain_stats:?}");
        assert_eq!(stats.streamed, 1, "{q}: {stats:?}");
    }
}

/// Failing before: `ORDER BY … LIMIT` after `GROUP BY` sorted every group
/// row; it now keeps the best `OFFSET + LIMIT` in a bounded heap. Not when
/// `OFFSET + LIMIT` reaches the number of groups (the heap would keep them
/// all), nor without the bounded heap. (The FILTER keeps the groups from
/// being read from an index, which needs no heap; without it they are.)
#[test]
fn order_by_limit_after_group_by_keeps_a_heap_of_group_rows() {
    let db = memory_db();
    let groups = "SELECT ?s WHERE { ?s :p ?o } GROUP BY ?s";
    let n = evaluate(&db, groups, TopKOptions::NONE).0.len();
    assert!(n > 20, "{n} groups");
    let top = |limit: usize| {
        format!(
            "SELECT ?s (COUNT(?o) AS ?c) WHERE {{ ?s :p ?o FILTER(BOUND(?o)) }} GROUP BY ?s \
             ORDER BY DESC(?c) ?s LIMIT {limit}"
        )
    };
    let (plain, plain_stats) = evaluate(&db, &top(5), TopKOptions::NONE);
    let (fast, stats) = evaluate(&db, &top(5), TopKOptions::ALL);
    assert_eq!(fast, plain);
    assert_eq!(plain_stats.heap_topk, 0, "{plain_stats:?}");
    assert_eq!(stats.heap_topk, 1, "{stats:?}");
    for limit in [n, n + 10] {
        let (plain, _) = evaluate(&db, &top(limit), TopKOptions::NONE);
        let (fast, stats) = evaluate(&db, &top(limit), TopKOptions::ALL);
        assert_eq!(fast, plain);
        assert_eq!(fast.len(), n);
        assert_eq!(stats.heap_topk, 0, "LIMIT {limit} of {n} groups: {stats:?}");
    }
    let indexed = top(5).replace("FILTER(BOUND(?o))", "");
    let (rows, stats) = evaluate(&db, &indexed, TopKOptions::ALL);
    assert_eq!(rows, plain);
    assert_eq!(
        (stats.index_groups, stats.heap_topk, stats.bgp_bindings),
        (1, 0, 0),
        "{stats:?}"
    );
}
