//! Data test: the candidates of substring FILTERs found by reading the
//! dictionary (`src/query/substrings.rs`) give the answers, and the order of
//! them, that an index of the dictionary gives.
//!
//! Random queries over random data (fixed seeds): stars and chains of triple
//! patterns, often with the filtered variable in two of them, under
//! `CONTAINS`, `STRSTARTS`, `STRENDS` and `REGEX` with constants, of the bare
//! variable and of its `STR`; plain, tagged and typed literals (numbers in
//! odd lexical forms, escapes, an unknown datatype), IRIs and blank nodes;
//! alone, below OPTIONAL, EXISTS, MINUS, UNION, GRAPH and sub-SELECTs, with
//! and without LIMIT, ORDER BY, GROUP BY and ASK. Every query must give the
//! same rows in the same order when the first filter waits for an index, when
//! only the dictionary is read, and when an index follows after three
//! questions; by the materializing evaluator and by the streaming executor;
//! on every storage layout — in memory, a snapshot, the on-disk store in
//! Materialize and in Stream mode, and RocksDB with `--features rocksdb` —
//! also inside an open transaction and after rolling it back, after updates,
//! in the views of a [`ConcurrentDb`], and over the shards of a
//! [`ShardedStore`].
//!
//! Where nothing was read or indexed before (a dictionary on disk, one of
//! less than 64 terms), nothing is now.
//!
//! The work it takes: `tests/dt_substring_lists_work.rs`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::cluster::ShardedStore;
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, string_index_builds, substring_scans,
    substring_scans_on_this_thread, TopKOptions,
};
use gstore::query::Evaluator;
use gstore::store::TripleSource;
use gstore::{ConcurrentDb, Database, DiskQueryMode, OpenOptions, QueryResult};

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_substring_lists_{}_{}_{tag}",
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
        Layout::Memory => Database::build_from_files("lists", &[data]).unwrap(),
        Layout::Snapshot => {
            let dir = scratch.join("snapshot");
            Database::build_from_files("lists", &[data])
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
            drop(Database::build_rocksdb_from_files("lists", &dir, &[data]).unwrap());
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
const MAKERS: usize = 150;

/// Pieces of titles and names; a constant of a filter is one or two of them.
const PIECES: &[&str] = &[
    "sun", "moon", "river", "dark", "\\n", "\\\"", "été", "12.5", "true", "http", "stone",
];

/// Values in many forms, some of whose canonical text is not their own.
const MARKS: &[&str] = &[
    "\"0012.500\"^^xsd:decimal",
    "\"12.5\"^^xsd:decimal",
    "\"12.5\"",
    "\"1.25e1\"^^xsd:double",
    "\"1200\"^^xsd:integer",
    "\"0001200\"^^xsd:integer",
    "\"1.2e3\"^^xsd:float",
    "\"1\"^^xsd:boolean",
    "\"true\"^^xsd:boolean",
    "\"true\"",
    "\"INF\"^^xsd:double",
    "\"2020-01-12T00:00:00Z\"^^xsd:dateTime",
    "\"2020-01-12\"",
    "\"dark river\"@en",
    "\"dark river\"@de",
    "\"dark river\"^^xsd:string",
    "\"dark\\nriver\"",
    "\"dark river\"^^:unknown",
    "\"12.5x\"^^xsd:decimal",
    ":dark_river",
    "_:dark",
];

/// Constants for the marks.
const MARK_PIECES: &[&str] = &[
    "12.5",
    "1200",
    "001200",
    "true",
    "INF",
    "2020-01",
    "dark",
    "k\\nr",
    "river",
    "http://ex",
    "zzz",
];

fn title(rng: &mut Rng) -> String {
    let n = 1 + rng.below(3);
    let words: Vec<&str> = (0..n).map(|_| rng.pick(PIECES)).collect();
    words.join(rng.pick(&["", " "]))
}

/// One item: a title (some shared), two tags (more triples than are left to
/// a filter alone), a maker, a mark, an alias that is often its title too,
/// and a link.
fn item(rng: &mut Rng, items: usize, i: usize) -> String {
    let t = title(rng);
    let alias = if rng.chance(50) {
        t.clone()
    } else {
        title(rng)
    };
    format!(
        ":i{i} :title \"{t} {}\" ; :alias \"{alias} {}\" ; :tag \"{}\" , \"{}\" ; :maker :m{} ; \
         :mark {} ; :next :i{} .\n",
        i % 700,
        i % 700,
        title(rng),
        title(rng),
        rng.below(MAKERS),
        rng.pick(MARKS),
        rng.below(items),
    )
}

/// The default graph, and two named graphs of the same shape. Blank nodes get
/// other labels each time the text is loaded: [`without_blanks`] for a test
/// that compares two databases.
fn dataset(rng: &mut Rng, items: usize) -> String {
    let mut t = String::from(
        "@prefix : <http://ex/> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..items {
        t.push_str(&item(rng, items, i));
    }
    for m in 0..MAKERS {
        writeln!(
            t,
            ":m{m} :name \"{}\" ; :motto \"{}\" .",
            title(rng),
            title(rng)
        )
        .unwrap();
    }
    for g in 0..2 {
        writeln!(t, "GRAPH :g{g} {{").unwrap();
        for i in 0..items / 2 {
            t.push_str(&item(rng, items, i * 2 + g));
        }
        t.push_str("}\n");
    }
    t
}

fn without_blanks(data: &str) -> String {
    data.replace("_:dark", ":darkness")
}

/// Writes that add terms, free some, and use the ids of freed ones again.
fn updates(rng: &mut Rng, items: usize, round: usize) -> Vec<String> {
    let mut add = String::new();
    for i in 0..40 {
        add.push_str(&item(rng, items, items + round * 100 + i));
    }
    writeln!(add, "GRAPH :g1 {{ {} }}", item(rng, items, 3)).unwrap();
    let add = without_blanks(&add);
    let piece = rng.pick(PIECES);
    vec![
        format!("{PREFIXES}DELETE WHERE {{ ?i :maker :m{round} ; :title ?t ; :alias ?a }}"),
        format!(
            "{PREFIXES}DELETE {{ ?i :tag ?t }} WHERE {{ ?i :tag ?t ; :maker :m{} \
             FILTER(CONTAINS(?t, \"{piece}\")) }}",
            round + 5
        ),
        format!("{PREFIXES}INSERT DATA {{ {add} }}"),
        format!(
            "{PREFIXES}DELETE {{ ?m :motto ?t }} INSERT {{ ?m :motto \"new sunstone {round}\" }} \
             WHERE {{ ?m :motto ?t FILTER(STRENDS(STR(?t), \"{piece}\")) }}"
        ),
    ]
}

/// A conjunct that holds only for values of `var` with some constant text.
fn holds(rng: &mut Rng, var: &str) -> String {
    let constant = if var == "?k" {
        rng.pick(MARK_PIECES).to_string()
    } else {
        let mut c = rng.pick(PIECES).to_string();
        if rng.chance(30) {
            c.push_str(rng.pick(&[" ", ""]));
            c.push_str(rng.pick(PIECES));
        }
        c
    };
    let of = if rng.chance(50) {
        format!("STR({var})")
    } else {
        var.to_string()
    };
    match rng.below(5) {
        0 | 1 => format!("CONTAINS({of}, \"{constant}\")"),
        2 => format!("STRSTARTS({of}, \"{constant}\")"),
        3 => format!("STRENDS({of}, \"{constant}\")"),
        _ => format!("REGEX({of}, \"{constant}\")"),
    }
}

/// One to three patterns, many with the filtered variable in two of them,
/// under one or two substring filters.
fn filtered(rng: &mut Rng) -> String {
    let shape = rng.below(13);
    filtered_as(rng, shape)
}

/// The shapes of [`filtered_as`] whose filtered variable is in two patterns:
/// the plan reads its candidates.
const TWICE: &[usize] = &[3, 4, 5, 8];

fn filtered_as(rng: &mut Rng, shape: usize) -> String {
    let (patterns, vars): (&str, &[&str]) = match shape {
        0 => ("?i :title ?t .", &["?t"]),
        1 => ("?i :tag ?t .", &["?t"]),
        2 => ("?i :mark ?k .", &["?k"]),
        3 => ("?i :title ?t . ?i :alias ?t .", &["?t"]),
        4 => ("?i :title ?t . ?j :alias ?t . ?j :maker ?m .", &["?t"]),
        5 => ("?i :tag ?t . ?m :motto ?t .", &["?t"]),
        6 => ("?i :tag ?t ; :mark ?k ; :maker ?m .", &["?t", "?k"]),
        7 => ("?i :title ?t ; :maker ?m . ?m :name ?n .", &["?t", "?n"]),
        8 => ("?i :mark ?k . ?j :mark ?k . ?i :next ?j .", &["?k"]),
        9 => ("?i :next ?j . ?j :next ?h . ?h :title ?t .", &["?i", "?t"]),
        10 => ("?i ?p ?t ; :maker ?m .", &["?t"]),
        11 => (
            "?i :tag ?t . FILTER(?i != :i1) ?i :alias ?a .",
            &["?t", "?a"],
        ),
        _ => ("?m :name ?n ; :motto ?t .", &["?t", "?n"]),
    };
    let mut tests: Vec<String> = Vec::new();
    for _ in 0..1 + rng.below(3) / 2 {
        let var = rng.pick(vars);
        tests.push(holds(rng, var));
    }
    if rng.chance(15) {
        tests.push(format!("isLiteral({})", vars[0]));
    }
    format!("{patterns} FILTER({})", tests.join(" && "))
}

/// A random query around one or two filtered groups.
fn query(rng: &mut Rng) -> String {
    let maker = rng.below(MAKERS);
    let body = match rng.below(12) {
        0..=4 => filtered(rng),
        5 => format!("GRAPH ?g {{ {} }}", filtered(rng)),
        6 => format!("GRAPH :g{} {{ {} }}", rng.below(2), filtered(rng)),
        7 => format!("?i :maker :m{maker} OPTIONAL {{ {} }}", filtered(rng)),
        8 => format!("{{ {} }} UNION {{ {} }}", filtered(rng), filtered(rng)),
        9 => format!(
            "?i :maker :m{maker} FILTER {}EXISTS {{ {} }}",
            rng.pick(&["", "NOT "]),
            filtered(rng)
        ),
        10 => format!("{} MINUS {{ {} }}", filtered(rng), filtered(rng)),
        _ => format!("{{ SELECT * WHERE {{ {} }} LIMIT 5 }}", filtered(rng)),
    };
    let query = match rng.below(9) {
        0 => format!("ASK {{ {body} }}"),
        1 | 2 => format!("SELECT * WHERE {{ {body} }} LIMIT {}", 1 + rng.below(20)),
        3 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?t ?i LIMIT 7"),
        4 => format!("SELECT ?m (COUNT(*) AS ?c) WHERE {{ {body} }} GROUP BY ?m"),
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

/// Where the lists come from: the fewest terms of a dictionary that is read,
/// and how many times it is.
type When = (usize, usize);
/// The first filter builds the index.
const INDEX: When = (usize::MAX, usize::MAX);
/// There is never an index.
const SCANS: When = (0, usize::MAX);
/// An index follows after three questions.
const BOTH: When = (0, 3);

fn run(db: &mut Database, q: &str, when: When, streaming: bool) -> Result<QueryResult, String> {
    let _when = substring_scans_on_this_thread(when.0, when.1);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    db.set_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    db.query(q).map_err(|e| e.to_string())
}

/// Every query by both executors over `scanned`, whose filters go by `when`,
/// against the materializing evaluator over `indexed`, a database of the same
/// contents whose first filter builds the index. Returns how many had rows.
fn check(
    indexed: &mut Database,
    scanned: &mut Database,
    when: When,
    state: &str,
    queries: &[String],
) -> usize {
    let mut found = 0;
    for q in queries {
        let reference = run(indexed, q, INDEX, false);
        match &reference {
            Ok(QueryResult::Select(rs)) => found += usize::from(!rs.rows.is_empty()),
            Ok(_) => {}
            Err(e) => panic!("{state}: {e}: {q}"),
        }
        assert!(
            run(indexed, q, INDEX, true) == reference,
            "{state}: streaming with an index differs: {q}"
        );
        for streaming in [false, true] {
            assert!(
                run(scanned, q, when, streaming) == reference,
                "{state}: {when:?}, streaming {streaming} differs: {q}"
            );
        }
    }
    found
}

#[test]
fn reading_the_dictionary_gives_the_rows_an_index_gives_on_every_layout() {
    const ITEMS: usize = 1500;
    let mut rng = Rng(0x5b57_71e5);
    let scratch = TempDir::new("all");
    let data = scratch.path().join("data.trig");
    fs::write(&data, without_blanks(&dataset(&mut rng, ITEMS))).unwrap();
    let changes: Vec<Vec<String>> = (0..2).map(|r| updates(&mut rng, ITEMS, r)).collect();
    let queries: Vec<String> = (0..60).map(|_| query(&mut rng)).collect();
    for layout in Layout::all() {
        for when in [SCANS, BOTH] {
            if layout == Layout::Snapshot && when == BOTH {
                continue; // (The same store as in memory.)
            }
            let dir = |name: &str| {
                let dir = scratch
                    .path()
                    .join(format!("{layout:?}-{}-{name}", when.1 == 3));
                fs::create_dir_all(&dir).unwrap();
                dir
            };
            let mut indexed = open_layout(layout, &data, &dir("indexed"));
            let mut scanned = open_layout(layout, &data, &dir("scanned"));
            let (a, b) = (&mut indexed, &mut scanned);
            let on = |state: &str| format!("{layout:?} {state}");
            let before = substring_scans();
            let found = check(a, b, when, &on("committed"), &queries);
            assert!(found > queries.len() / 3, "{found} queries have rows");
            for db in [&mut *a, &mut *b] {
                db.begin().unwrap();
            }
            let write = |a: &mut Database, b: &mut Database, updates: &[String]| {
                for u in updates {
                    let reference = run(a, u, INDEX, false).unwrap();
                    assert!(run(b, u, when, false).unwrap() == reference, "{u}");
                }
            };
            write(a, b, &changes[0]);
            check(a, b, when, &on("in a transaction"), &queries[..30]);
            for db in [&mut *a, &mut *b] {
                db.rollback().unwrap();
            }
            check(a, b, when, &on("rolled back"), &queries[..15]);
            for (round, updates) in changes.iter().enumerate() {
                write(a, b, updates);
                let part = &queries[round * 15..][..15];
                check(a, b, when, &on("updated"), part);
            }
            let scans = substring_scans() - before;
            assert_eq!(scans == 0, layout == Layout::DiskStream, "{scans} scans");
        }
    }
}

/// Many more queries in memory, each over a dictionary nothing is known of;
/// all ways to a list are taken. Some of them over shards.
#[test]
fn many_queries_give_the_same_rows_in_the_same_order() {
    let mut rng = Rng(0x7e57_0f57);
    let scratch = TempDir::new("many");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng, 2500)).unwrap();
    // (Opened twice, not loaded twice: the blank nodes are the same.)
    let mut db = open_layout(Layout::Snapshot, &data, scratch.path());
    let mut scanned = Database::open(scratch.path().join("snapshot")).unwrap();
    let shard_dict = db.dict().clone();
    // Shards have an order of their own, and nowhere to keep a list.
    let shards = ShardedStore::from_triples(3, TripleSource::iter_all(db.store()));
    let sharded = |q: &str, when: When, streaming| {
        let _when = substring_scans_on_this_thread(when.0, when.1);
        let _unforce = Unforce;
        force_streaming_on_this_thread(streaming);
        let ev = Evaluator::new(&shard_dict, &shards);
        ev.evaluate(&parse(q).unwrap()).map_err(|e| e.to_string())
    };
    let (mut found, mut scans, mut members, mut neither) = (0, 0, 0, 0);
    for i in 0..500 {
        let q = query(&mut rng);
        if i % 5 == 0 {
            let reference = sharded(&q, INDEX, false);
            for (when, streaming) in [(SCANS, false), (SCANS, true), (BOTH, false)] {
                assert!(
                    sharded(&q, when, streaming) == reference,
                    "over shards: {when:?}, streaming {streaming} differs: {q}"
                );
            }
        }
        let reference = run(&mut db, &q, INDEX, false);
        if let Ok(QueryResult::Select(rs)) = &reference {
            found += usize::from(!rs.rows.is_empty());
        }
        if q.contains("GRAPH") {
            for streaming in [false, true] {
                let rows = run(&mut scanned, &q, SCANS, streaming);
                assert!(rows == reference, "streaming {streaming} differs: {q}");
            }
            continue;
        }
        for (when, streaming) in [
            (SCANS, false),
            (SCANS, true),
            ((0, 0), false),
            ((0, 1), true),
        ] {
            let _when = substring_scans_on_this_thread(when.0, when.1);
            let _unforce = Unforce;
            force_streaming_on_this_thread(streaming);
            let builds = string_index_builds();
            let ev = Evaluator::new(db.dict(), db.store());
            let rows = ev.evaluate(&parse(&q).unwrap()).map_err(|e| e.to_string());
            assert!(
                rows == reference,
                "{when:?}, streaming {streaming} differs: {q}"
            );
            let stats = ev.stats();
            if when == SCANS {
                assert_eq!(string_index_builds(), builds);
                scans += usize::from(stats.substring_scans > 0);
                members += usize::from(stats.substring_members > 0);
                neither += usize::from(stats.substring_scans == 0 && stats.substring_members == 0);
            }
        }
    }
    assert!(found > 170, "{found} queries have rows");
    assert!(
        scans > 200 && members > 30 && neither > 200,
        "{scans} with scans, {members} with members tested, {neither} with neither"
    );
}

/// A dictionary on disk and one of less than 64 terms are neither read nor
/// indexed, as ever: the plans, and so the order of the rows, are those of a
/// database without lists.
#[test]
fn where_no_index_was_none_is_read() {
    let mut rng = Rng(0x0ff_0ff);
    let scratch = TempDir::new("none");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng, 300)).unwrap();
    let mut stream = open_layout(Layout::DiskStream, &data, scratch.path());
    let mut tiny = String::from("@prefix : <http://ex/> .\n");
    for i in 0..20 {
        let (t, a) = (rng.pick(PIECES), rng.pick(PIECES));
        writeln!(
            tiny,
            ":i{i} :title \"{t}\" ; :alias \"{a}\" ; :tag \"{a}\" ; :maker :m{} ; :next :i{} .",
            i % 2,
            rng.below(20)
        )
        .unwrap();
    }
    writeln!(
        tiny,
        ":m0 :name \"sun\" ; :motto \"dark\" . :m1 :motto \"moon\" ."
    )
    .unwrap();
    let mut tiny = Database::build_from_str("tiny", &tiny).unwrap();
    tiny.set_query_cache_size(0);
    assert!(tiny.dict().entity_num() + tiny.dict().literal_num() < 64);
    for db in [&mut stream, &mut tiny] {
        let (scans, builds) = (substring_scans(), string_index_builds());
        let mut found = 0;
        for i in 0..260 {
            let q = if i < 200 {
                let bgp = filtered_as(&mut rng, TWICE[i % TWICE.len()]);
                format!("{PREFIXES}SELECT * WHERE {{ {bgp} }}")
            } else {
                query(&mut rng)
            };
            let reference = run(db, &q, INDEX, false).unwrap();
            if let QueryResult::Select(rs) = &reference {
                found += usize::from(!rs.rows.is_empty());
            }
            for streaming in [false, true] {
                let rows = run(db, &q, SCANS, streaming).unwrap();
                assert!(rows == reference, "streaming {streaming} differs: {q}");
            }
        }
        assert!(found > 20, "{found} queries have rows");
        assert_eq!((substring_scans(), string_index_builds()), (scans, builds));
    }
}

/// The views of a `ConcurrentDb`: of its base, of later states, and what an
/// open transaction reads.
#[test]
fn versions_and_transactions_of_a_concurrent_database_agree() {
    const ITEMS: usize = 400;
    let mut rng = Rng(0xc0c0_c0c0);
    let scratch = TempDir::new("concurrent");
    let data = scratch.path().join("data.trig");
    fs::write(&data, without_blanks(&dataset(&mut rng, ITEMS))).unwrap();
    let open = || {
        let db = open_layout(Layout::Memory, &data, scratch.path());
        ConcurrentDb::new(db)
    };
    let (indexed, scanned) = (open(), open());
    let queries: Vec<String> = (0..40).map(|_| query(&mut rng)).collect();
    let agree = |state: &str| {
        let (a, b) = (indexed.version_view(), scanned.version_view());
        for q in &queries {
            let reference = {
                let _when = substring_scans_on_this_thread(INDEX.0, INDEX.1);
                a.query(q).unwrap()
            };
            for when in [SCANS, BOTH] {
                let _when = substring_scans_on_this_thread(when.0, when.1);
                assert!(b.query(q).unwrap() == reference, "{state}: {when:?}: {q}");
            }
        }
    };
    agree("base");
    let scans = substring_scans();
    for round in 0..2 {
        for db in [&indexed, &scanned] {
            db.run_txn(4, |t| {
                for i in 0..30 {
                    let s = gstore::Term::iri(format!("http://ex/i{}", round * 1000 + i));
                    t.insert(gstore::Triple::new(
                        s,
                        gstore::Term::iri("http://ex/title"),
                        gstore::Term::plain_literal(format!("dark sunstone {round} {i}")),
                    ));
                }
                Ok(())
            })
            .unwrap();
        }
        agree("later state");
    }
    assert!(substring_scans() > scans);
}
