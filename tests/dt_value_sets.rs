//! Data test: value sets (`src/query/value_sets.rs`) — the values a FILTER
//! admits, handed to the plan of its BGP as candidate sets — change no
//! answer.
//!
//! Random queries over random data (fixed seeds): stars and chains of triple
//! patterns under comparisons of one variable with constants (`=`, `IN`,
//! `sameTerm`, `||`, ranges, substrings; IRIs, plain and tagged strings,
//! numbers in several datatypes and lexical forms, dateTimes in several time
//! zones, ill-typed and unknown datatypes), alone, below OPTIONAL, EXISTS,
//! MINUS, UNION, GRAPH and sub-SELECTs, with and without LIMIT, ORDER BY,
//! GROUP BY and ASK. Every query must give the same rows in the same order
//! with the sets off, by default ([`ValueSets::Auto`]) and wherever they can
//! be made ([`ValueSets::Always`]), by the materializing evaluator and by the
//! streaming executor, on every storage layout — in memory, a snapshot, the
//! on-disk store in Materialize and in Stream mode, and RocksDB with
//! `--features rocksdb` — also inside an open transaction and after rolling
//! it back, and over the shards of a [`ShardedStore`].
//!
//! The work they save, and may cost: `tests/dt_value_sets_work.rs`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::cluster::ShardedStore;
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, value_sets_on_this_thread, TopKOptions, ValueSets,
};
use gstore::query::Evaluator;
use gstore::store::TripleSource;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_value_sets_{}_{}_{tag}",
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
        Layout::Memory => Database::build_from_files("values", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("values", &[data])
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
            drop(Database::build_rocksdb_from_files("values", &dir, &[data]).unwrap());
            Database::open_rocksdb(&dir).unwrap()
        }
    };
    db.set_query_cache_size(0);
    db
}

/// SplitMix64: a small deterministic PRNG (no dependencies).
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
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'t>(&mut self, of: &[&'t str]) -> &'t str {
        of[self.below(of.len())]
    }
}

const PREFIXES: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";
const ITEMS: usize = 2400;
const MAKERS: usize = 150;

/// The marks of the items: equal and unequal values in many forms.
const MARKS: &[&str] = &[
    "\"1\"^^xsd:integer",
    "\"01\"^^xsd:integer",
    "\"1.0\"^^xsd:decimal",
    "\"1e0\"^^xsd:double",
    "\"2\"^^xsd:integer",
    "\"2.0\"^^xsd:float",
    "\"-3\"^^xsd:integer",
    "\"x\"^^xsd:decimal",
    "\"INF\"^^xsd:double",
    "\"true\"^^xsd:boolean",
    "\"1\"^^xsd:boolean",
    "\"1\"",
    "\"x\"",
    "\"x\"^^xsd:string",
    "\"x\"@en",
    "\"x\"@EN",
    "\"x\"@de",
    "\"\"",
    "\"x\"^^:unknown",
    "\"1\"^^:unknown",
    "\"2020-01-01T00:00:00Z\"^^xsd:dateTime",
    "\"2020-01-01T01:00:00+01:00\"^^xsd:dateTime",
    "\"2020-01-01T00:00:01Z\"^^xsd:dateTime",
    "\"never\"^^xsd:dateTime",
    ":i7",
    ":k1",
];

/// One item: a year (60 of them), its own title, a maker, a kind (most have
/// the first of nine), a mark, a link to another item and, sometimes, a blank
/// node.
fn item(rng: &mut Rng, i: usize) -> String {
    let kind = if rng.chance(70) { 0 } else { rng.below(9) };
    let mut t = format!(
        ":i{i} :year {} ; :title \"T{i}\" ; :maker :m{} ; :kind :k{kind} ; :mark {} ; :next :i{} .\n",
        1950 + rng.below(60),
        rng.below(MAKERS),
        rng.pick(MARKS),
        rng.below(ITEMS),
    );
    if rng.chance(10) {
        writeln!(t, ":i{i} :note _:b{} .", rng.below(20)).unwrap();
    }
    t
}

/// The default graph, and two named graphs of the same shape.
fn dataset(rng: &mut Rng) -> String {
    let mut t = String::from(
        "@prefix : <http://ex/> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..ITEMS {
        t.push_str(&item(rng, i));
    }
    for m in 0..MAKERS {
        writeln!(
            t,
            ":m{m} :name \"N{}\" ; :born {} .",
            m % 50,
            1900 + rng.below(40)
        )
        .unwrap();
    }
    for g in 0..2 {
        writeln!(t, "GRAPH :g{g} {{").unwrap();
        for i in 0..1400 {
            t.push_str(&item(rng, i * 2 + g));
        }
        t.push_str("}\n");
    }
    t
}

/// Writes for the open transaction: items added (also with values that were
/// not there) and removed, so that lists of objects gain and lose members.
fn updates(rng: &mut Rng) -> Vec<String> {
    let mut add = String::new();
    for i in 0..60 {
        add.push_str(&item(rng, ITEMS + i));
    }
    writeln!(add, ":i1 :year 2020 . :m1 :name \"New\" .").unwrap();
    writeln!(add, "GRAPH :g1 {{ {} }}", item(rng, 3)).unwrap();
    let add = add.replace("_:b", ":b");
    vec![
        format!("{PREFIXES}INSERT DATA {{ {add} }}"),
        format!("{PREFIXES}DELETE WHERE {{ ?i :year 1960 ; :kind ?k }}"),
        format!("{PREFIXES}DELETE WHERE {{ ?i :maker :m3 ; :title ?t ; :mark ?m }}"),
        format!("{PREFIXES}DELETE WHERE {{ :m4 :name ?n }}"),
    ]
}

/// A conjunct over the values of `:year` (`?y`).
fn year(rng: &mut Rng) -> String {
    let y = 1945 + rng.below(70);
    match rng.below(7) {
        0 => format!("?y = {y}"),
        1 => format!("?y = {y}.0"),
        2 => format!("?y IN ({y}, {}, \"{y}\")", y + 3),
        3 => format!("?y >= {y} && ?y < {}", y + 1 + rng.below(6)),
        4 => format!("{y} > ?y"),
        5 => format!("(?y = {y} || {} = ?y)", y + 1),
        _ => format!("?y - {y} = 2"),
    }
}

/// A conjunct over the marks (`?m`).
fn mark(rng: &mut Rng) -> String {
    let (a, b) = (rng.pick(MARKS), rng.pick(MARKS));
    match rng.below(9) {
        0 | 1 => format!("?m = {a}"),
        2 => format!("sameTerm({a}, ?m)"),
        3 => format!("?m IN ({a}, {b})"),
        4 => format!("(?m = {a} || sameTerm(?m, {b}))"),
        5 => format!("?m {} {a}", rng.pick(&["<", "<=", ">", ">=", "!="])),
        6 => format!("(?m = {a} || ?m > {b})"),
        7 => "LANG(?m) = \"en\"".to_string(),
        _ => format!("?m = {a} && isLiteral(?m)"),
    }
}

/// A star over the item `?i` or a chain from it, with a FILTER of one to
/// three of its variables.
fn filtered(rng: &mut Rng) -> String {
    let mut patterns = Vec::new();
    let mut tests = Vec::new();
    let mut parts = [0, 1, 2, 3, 4, 5];
    for i in (1..parts.len()).rev() {
        parts.swap(i, rng.below(i + 1));
    }
    for part in &parts[..1 + rng.below(3)] {
        let test = rng.chance(75);
        let (pattern, conjunct) = match part {
            0 => ("?i :year ?y .", year(rng)),
            1 => ("?i :mark ?m .", mark(rng)),
            2 => {
                let t = rng.below(ITEMS + 100);
                let conjunct = match rng.below(4) {
                    0 | 1 => format!("?t = \"T{t}\""),
                    2 => format!("?t IN (\"T{t}\", \"T{}\", \"no\")", t / 2),
                    _ => format!("CONTAINS(?t, \"{}\")", t % 100),
                };
                ("?i :title ?t .", conjunct)
            }
            3 => {
                let k = rng.below(10);
                let conjunct = match rng.below(3) {
                    0 => format!("?k = :k{k}"),
                    1 => format!("?k != :k{k}"),
                    _ => format!("?k IN (:k{k}, :k8)"),
                };
                ("?i :kind ?k .", conjunct)
            }
            4 => {
                let n = rng.below(52);
                let conjunct = match rng.below(4) {
                    0 | 1 => format!("?n = \"N{n}\""),
                    2 => format!("?b < {}", 1901 + n / 6),
                    _ => format!("?a = :m{n}"),
                };
                ("?i :maker ?a . ?a :name ?n ; :born ?b .", conjunct)
            }
            _ => {
                let conjunct = match rng.below(3) {
                    0 => format!("?j = :i{}", rng.below(ITEMS)),
                    1 => format!("?z = {}", 1950 + rng.below(60)),
                    _ => "?j != ?i".to_string(),
                };
                ("?i :next ?j . ?j :year ?z .", conjunct)
            }
        };
        patterns.push(pattern);
        if test {
            tests.push(conjunct);
        }
    }
    if tests.is_empty() {
        patterns.push("?i :year ?y .");
        tests.push(year(rng));
    }
    if rng.chance(15) {
        patterns.push("?i :note ?o .");
        tests.push(rng.pick(&["isBlank(?o)", "!isBlank(?o)"]).to_string());
    }
    format!("{} FILTER({})", patterns.join(" "), tests.join(" && "))
}

/// A random query around one or two filtered groups.
fn query(rng: &mut Rng) -> String {
    let body = match rng.below(12) {
        0..=4 => filtered(rng),
        5 => format!("GRAPH ?g {{ {} }}", filtered(rng)),
        6 => format!("GRAPH :g{} {{ {} }}", rng.below(2), filtered(rng)),
        7 => format!(
            "?i :maker :m{} OPTIONAL {{ {} }}",
            rng.below(MAKERS),
            filtered(rng)
        ),
        8 => format!("{{ {} }} UNION {{ {} }}", filtered(rng), filtered(rng)),
        9 => format!(
            "?i :maker :m{} FILTER {}EXISTS {{ {} }}",
            rng.below(MAKERS),
            rng.pick(&["", "NOT "]),
            filtered(rng)
        ),
        10 => format!("{} MINUS {{ {} }}", filtered(rng), filtered(rng)),
        _ => format!("{{ SELECT * WHERE {{ {} }} LIMIT 5 }}", filtered(rng)),
    };
    let query = match rng.below(9) {
        0 => format!("ASK {{ {body} }}"),
        1 | 2 => format!("SELECT * WHERE {{ {body} }} LIMIT {}", 1 + rng.below(20)),
        3 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?y ?m LIMIT 7"),
        4 => format!("SELECT ?k (COUNT(*) AS ?c) WHERE {{ {body} }} GROUP BY ?k"),
        _ => format!("SELECT * WHERE {{ {body} }}"),
    };
    format!("{PREFIXES}{query}")
}

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

fn run(
    db: &mut Database,
    q: &str,
    mode: ValueSets,
    streaming: bool,
) -> Result<QueryResult, String> {
    let _mode = value_sets_on_this_thread(mode);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    db.set_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    db.query(q).map_err(|e| e.to_string())
}

/// Every query, in every mode, by both executors, against the materializing
/// evaluator without value sets. Returns how many had rows.
fn check(db: &mut Database, layout: Layout, state: &str, queries: &[String]) -> usize {
    let mut found = 0;
    for q in queries {
        let reference = run(db, q, ValueSets::Off, false);
        match &reference {
            Ok(QueryResult::Select(rs)) => found += usize::from(!rs.rows.is_empty()),
            Ok(_) => {}
            Err(e) => panic!("{layout:?} {state}: {e}: {q}"),
        }
        for mode in [ValueSets::Off, ValueSets::Auto, ValueSets::Always] {
            for streaming in [false, true] {
                if (mode, streaming) != (ValueSets::Off, false) {
                    assert!(
                        run(db, q, mode, streaming) == reference,
                        "{layout:?} {state}: {mode:?}, streaming {streaming} differs: {q}"
                    );
                }
            }
        }
    }
    found
}

#[test]
fn every_mode_gives_the_same_rows_on_every_layout() {
    let mut rng = Rng(0x7a1e_5e75);
    let scratch = TempDir::new("all");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let updates = updates(&mut rng);
    let queries: Vec<String> = (0..60).map(|_| query(&mut rng)).collect();
    for layout in Layout::all() {
        let mut db = open_layout(layout, &data, scratch.path());
        let found = check(&mut db, layout, "committed", &queries);
        assert!(found > queries.len() / 3, "{found} queries have rows");
        if layout == Layout::Snapshot {
            // (The same store as in memory.)
            continue;
        }
        db.begin().unwrap();
        for u in &updates {
            db.query(u).unwrap();
        }
        check(&mut db, layout, "in a transaction", &queries);
        db.rollback().unwrap();
        check(&mut db, layout, "rolled back", &queries[..20]);
    }
}

/// Many more queries, in memory; by default a good part of them has sets.
/// The same over shards.
#[test]
fn many_queries_give_the_same_rows_in_every_mode() {
    let mut rng = Rng(0x5e70_f1d5);
    let scratch = TempDir::new("many");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let mut db = open_layout(Layout::Memory, &data, scratch.path());
    let queries: Vec<String> = (0..400).map(|_| query(&mut rng)).collect();
    let found = check(&mut db, Layout::Memory, "many", &queries);
    assert!(found > queries.len() / 3, "{found} queries have rows");
    // How many use sets by default, and take a pattern's triples from those of
    // a set, and how many find one in a pass over a pair list wherever sets are
    // possible (as `check` compared them).
    let used = |mode| {
        let _mode = value_sets_on_this_thread(mode);
        let mut of = [0; 3];
        for q in &queries {
            let ev = Evaluator::new(db.dict(), db.store());
            ev.evaluate(&parse(q).unwrap()).unwrap();
            of[0] += usize::from(ev.stats().value_sets > 0);
            of[1] += usize::from(ev.stats().value_set_passes > 0);
            of[2] += usize::from(ev.stats().step_pairs > 0);
        }
        of
    };
    let [cut, _, kept] = used(ValueSets::Auto);
    assert!(
        kept > queries.len() / 10,
        "{kept} queries used their triples"
    );
    assert!(cut > queries.len() / 7, "{cut} queries used value sets");
    let [_, passed, _] = used(ValueSets::Always);
    assert!(
        passed > queries.len() / 7,
        "{passed} queries passed over a list"
    );
    // Over shards, which count and list nothing for the sets.
    let shards = ShardedStore::from_triples(3, TripleSource::iter_all(db.store()));
    for q in &queries {
        let run = |mode, streaming| {
            let _mode = value_sets_on_this_thread(mode);
            let _unforce = Unforce;
            force_streaming_on_this_thread(streaming);
            let ev = Evaluator::new(db.dict(), &shards);
            ev.evaluate(&parse(q).unwrap()).map_err(|e| e.to_string())
        };
        let reference = run(ValueSets::Off, false);
        for mode in [ValueSets::Off, ValueSets::Auto, ValueSets::Always] {
            for streaming in [false, true] {
                assert!(
                    run(mode, streaming) == reference,
                    "over shards: {mode:?}, streaming {streaming} differs: {q}"
                );
            }
        }
    }
}
