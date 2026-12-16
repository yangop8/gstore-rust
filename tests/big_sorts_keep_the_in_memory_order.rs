//! Data test: a sort of many rows over the on-disk store in Stream mode
//! decodes its keys without caching them (K.9: the out-of-core dictionary
//! does not admit what such a sort reads, and the query's id memo is not
//! filled), so its keys must be the ones a dictionary in memory gives.
//! Every `ORDER BY` here, at a bulk size (4,096 rows or more) and below
//! it, must give in Stream mode the rows the same store gives in
//! Materialize mode (its dictionary loaded into memory: the same terms,
//! blank-node labels and ids), in the same order: over every kind of term
//! (IRIs, blank nodes, plain, language-tagged and `xsd:string` literals,
//! the numeric types with equal values in different terms, NaN, ±INF, ±0,
//! booleans, dates, unknown-datatype literals, escapes, an IRI's text as a
//! plain literal), with many ties (broken by the solutions' order), by
//! subject, object and predicate columns, ascending and descending, unbound
//! keys, group rows; on the store as built, inside an open transaction that
//! interned new terms and predicates (a store with a dictionary cache too
//! small to keep them reads them back from its pages) and after it rolled
//! back.

mod common;

use std::fmt::Write as _;
use std::path::Path;

use common::tmp::TempDir;
use gstore::query::TopKOptions;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// Subjects with a `:v` (bulk sorts) and with a `:w` (smaller ones).
const BULK: usize = 5_000;
const SMALL: usize = 700;

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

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

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A term of kind `kind` (any number) for value `v`, in N-Triples. Small
/// `v` repeat terms (ties); several kinds give equal values in different
/// terms (`"7"` and `"007"`, `"1.5"` and `"1.50"`, a double and a float).
fn term(kind: usize, v: usize) -> String {
    let typed = |lexical: String, dt: &str| format!("\"{lexical}\"^^<{XSD}{dt}>");
    let n = v as i64 - 30;
    match kind % 18 {
        0 => format!("<http://ex/o{v}>"),
        1 => format!("_:n{v}"),
        2 => format!("\"w{v}\""),
        3 => format!("\"w{v}\"@{}", ["en", "fr", "de-CH"][v % 3]),
        4 => typed(format!("w{v}"), "string"),
        5 => typed(format!("{n}"), "integer"),
        6 => typed(format!("{:03}", v), "integer"),
        7 => typed(format!("{}.5", n), "decimal"),
        8 => typed(format!("{}.50", n), "decimal"),
        9 => match v % 8 {
            0 => typed("NaN".into(), "double"),
            1 => typed("INF".into(), "double"),
            2 => typed("-INF".into(), "double"),
            3 => typed("0.0E0".into(), "double"),
            4 => typed("-0.0E0".into(), "double"),
            _ => typed(format!("{n}.5E0"), "double"),
        },
        10 => typed(format!("{n}.5"), "float"),
        11 => typed(["true", "false", "1", "0"][v % 4].into(), "boolean"),
        12 => typed(
            format!("20{:02}-0{}-01T00:00:00Z", v % 100, 1 + v % 9),
            "dateTime",
        ),
        13 => typed(format!("20{:02}-01-01", v % 100), "date"),
        14 => typed(
            format!("{}", v % 200),
            ["int", "long", "short", "unsignedByte", "nonNegativeInteger"][v % 5],
        ),
        15 => format!("\"{v}\"^^<http://ex/dt>"),
        16 => format!("\"\\u00e9q\\\"{v}\\n\""),
        _ => format!("\"http://ex/o{v}\""),
    }
}

/// `<s_i> :v o` for `i < BULK`, `<s_i> :w o` for `i < SMALL` (o of a
/// random kind and value), `<s_i> :t <o_k>` for every seventh subject.
fn dataset() -> String {
    let mut rng = Rng(0xB01D);
    let mut nt = String::new();
    for i in 0..BULK {
        let o = term(rng.below(18), rng.below(60));
        writeln!(nt, "<http://ex/s{i}> <http://ex/v> {o} .").unwrap();
        if i < SMALL {
            let o = term(rng.below(18), rng.below(60));
            writeln!(nt, "<http://ex/s{i}> <http://ex/w> {o} .").unwrap();
        }
        if i % 7 == 0 {
            writeln!(
                nt,
                "<http://ex/s{i}> <http://ex/t> <http://ex/o{}> .",
                i % 40
            )
            .unwrap();
        }
    }
    nt
}

/// Writes in the open transaction: subjects with terms of every kind
/// (no blank node, which an update labels afresh), mostly values the data
/// never has (new IRIs, strings, numbers, date-times; some of the doubles,
/// booleans, dates and small integers are ones it has), new predicates,
/// and some triples removed.
fn updates() -> Vec<String> {
    let mut insert = String::from("INSERT DATA {\n");
    for k in (0..90).filter(|k| k % 18 != 1) {
        let o = term(k, 1000 + k);
        writeln!(insert, "<http://ex/new{k}> <http://ex/v> {o} .").unwrap();
        writeln!(insert, "<http://ex/new{k}> <http://ex/u{}> {o} .", k % 3).unwrap();
        if k % 2 == 0 {
            writeln!(insert, "<http://ex/s{k}> <http://ex/w> {o} .").unwrap();
        }
    }
    insert.push('}');
    let gone: Vec<String> = (0..BULK)
        .step_by(97)
        .map(|i| format!("<http://ex/s{i}>"))
        .collect();
    let delete = format!(
        "DELETE {{ ?s <http://ex/v> ?o }} WHERE {{ ?s <http://ex/v> ?o FILTER(?s IN ({})) }}",
        gone.join(", ")
    );
    vec![insert, delete]
}

/// The sorts: bulk ones (over `:v`, or every triple) and smaller ones
/// (over `:w`, the other predicates, or few groups).
const QUERIES: &[&str] = &[
    "SELECT ?s ?o WHERE { ?s :v ?o } ORDER BY ?o",
    "SELECT ?s ?o WHERE { ?s :v ?o } ORDER BY DESC(?o) ?s",
    "SELECT ?s ?o WHERE { ?s :w ?o } ORDER BY ?o",
    "SELECT ?s ?o WHERE { ?s :w ?o } ORDER BY DESC(?o) DESC(?s)",
    "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY ?p DESC(?o) ?s",
    "SELECT ?s ?p WHERE { ?s ?p ?o FILTER(?p != :v) } ORDER BY DESC(?p) ?s",
    "SELECT ?p ?o WHERE { ?s ?p ?o FILTER(?p != :v) } ORDER BY ?o ?p",
    "SELECT ?s ?o ?x WHERE { ?s :v ?o OPTIONAL { ?s :w ?x } } ORDER BY ?x DESC(?o) ?s",
    "SELECT ?s ?o WHERE { ?s :v ?o } ORDER BY STR(?o) ?o",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s :v ?o } GROUP BY ?o ORDER BY DESC(?c) ?o",
    "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?c DESC(?s)",
    "SELECT ?p (COUNT(?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?c ?p",
    "SELECT ?o WHERE { ?s :v ?o } ORDER BY DESC(?o) LIMIT 25",
    "SELECT ?s ?o WHERE { ?s :v ?o } ORDER BY ?o OFFSET 4000 LIMIT 30",
];

/// The ways the store is opened: the first is the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The dictionary in memory: no sort decodes out of core.
    Materialize,
    /// The dictionary out of core, with its default cache.
    Stream,
    /// The dictionary out of core, with a cache of 16 KiB: the terms a
    /// sort reads come from the pages.
    StreamSmallCache,
}

const MODES: [Mode; 3] = [Mode::Materialize, Mode::Stream, Mode::StreamSmallCache];

/// The store built in `dir`, opened in `mode`, its query cache off.
fn open(dir: &Path, mode: Mode) -> Database {
    let options = OpenOptions::new();
    let options = match mode {
        Mode::Materialize => options.with_disk_query_mode(DiskQueryMode::Materialize),
        Mode::Stream => options.with_disk_query_mode(DiskQueryMode::Stream),
        Mode::StreamSmallCache => options
            .with_disk_query_mode(DiskQueryMode::Stream)
            .with_dict_cache_bytes(16 << 10),
    };
    let mut db = Database::open_with(dir, &options).unwrap();
    db.set_query_cache_size(0);
    db
}

/// Each query (under both executors) with its rows.
type Answers = Vec<(String, Vec<String>)>;

/// Every query's answer under both executors.
fn answers(db: &mut Database, mode: Mode, state: &str) -> Answers {
    let mut out = Vec::new();
    for q in QUERIES {
        let q = format!("PREFIX : <http://ex/> {q}");
        for options in [TopKOptions::ALL, TopKOptions::NONE] {
            db.set_topk_options(options);
            match db.query(&q) {
                Ok(QueryResult::Select(rs)) => {
                    let rows = rs.rows.iter().map(|r| format!("{r:?}")).collect();
                    out.push((format!("{options:?}: {q}"), rows));
                }
                other => panic!("{mode:?} {state}: {q}: {other:?}"),
            }
        }
    }
    out
}

/// `got` is `expected`, row by row (the first difference reported).
fn same(expected: &Answers, got: &Answers, what: &str) {
    assert_eq!(expected.len(), got.len(), "{what}");
    for ((q, want), (_, rows)) in expected.iter().zip(got) {
        if let Some(i) = (0..want.len().max(rows.len())).find(|&i| want.get(i) != rows.get(i)) {
            panic!(
                "{what}: {q}: {} rows, expected {}; row {i}: {:?}, expected {:?}",
                rows.len(),
                want.len(),
                rows.get(i),
                want.get(i)
            );
        }
    }
}

#[test]
fn big_and_small_sorts_give_the_in_memory_order_in_stream_mode() {
    let scratch = TempDir::new("big_sorts");
    let data = scratch.path().join("data.nt");
    std::fs::write(&data, dataset()).unwrap();
    let dir = scratch.path().join("store");
    Database::build_disk(&dir, &[&data]).unwrap();
    let updates = updates();
    // The reference: Materialize mode, as built, in the transaction and
    // after its rollback.
    let mut reference = Vec::new();
    for mode in MODES {
        let mut db = open(&dir, mode);
        // Only Stream mode reads its dictionary out of core.
        assert_eq!(db.dict().is_disk_backed(), mode != Mode::Materialize);
        let mut states = vec![answers(&mut db, mode, "as built")];
        db.begin().unwrap();
        for u in &updates {
            db.query(u).unwrap();
        }
        states.push(answers(&mut db, mode, "in a transaction"));
        db.rollback().unwrap();
        states.push(answers(&mut db, mode, "rolled back"));
        drop(db);
        if mode == Mode::Materialize {
            // Both sizes are sorted: the bulk sorts have 4,096 rows or more,
            // the smaller ones fewer; the transaction changed the answers.
            let built = &states[0];
            assert!(built.iter().any(|(_, rows)| rows.len() >= BULK));
            assert!(built
                .iter()
                .any(|(_, rows)| (100..4096).contains(&rows.len())));
            assert!(states[1] != states[0] && states[2] == states[0]);
            reference = states;
            continue;
        }
        for (state, (want, got)) in ["as built", "in a transaction", "rolled back"]
            .iter()
            .zip(reference.iter().zip(&states))
        {
            same(want, got, &format!("{mode:?} {state}"));
        }
    }
}
