//! Data test: a join step that finds its rows' objects in the predicate's
//! pair list, read once, or their subjects in a walk through the predicate by
//! object, or that looks up the subjects of many rows together, in place of a
//! look-up per row (`src/query/list_step.rs`) changes no answer.
//!
//! Random queries over random data (fixed seeds): stars, chains and cycles of
//! triple patterns whose later steps start from many or few rows, with
//! subjects in ascending order or in none, no object, one or many (a hub), the
//! same variable at both ends, and FILTERs on the objects of a step; alone,
//! below OPTIONAL, UNION, MINUS, EXISTS, GRAPH and sub-SELECTs, with LIMIT,
//! ORDER BY and GROUP BY. Every query must give the same rows in the same order
//! with a look-up per row ([`StepLists::Off`]), by default and with a list or a
//! walk ([`StepLists::Always`]) or look-ups of many rows together
//! ([`StepLists::Batches`]) wherever the pattern allows it, and by the streaming
//! executor, on every storage layout — in memory, the on-disk store in
//! Materialize and in Stream mode, and RocksDB with `--features rocksdb` —
//! also inside an open transaction and after rolling it back, and over the
//! shards of a [`ShardedStore`].
//!
//! When a list is read, and what a step does about a cancel: the tests of
//! `list_step`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gstore::cluster::ShardedStore;
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, step_lists_on_this_thread, StepLists, TopKOptions,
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
            "gstore_step_lists_{}_{}_{tag}",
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

const LAYOUTS: &[&str] = &[
    "memory",
    "materialize",
    "stream",
    #[cfg(feature = "rocksdb")]
    "rocksdb",
];

/// The database of `layout` built from `data` under `scratch`, its query
/// cache off (it is keyed by the query text only).
fn open_layout(layout: &str, data: &Path, scratch: &Path) -> Database {
    let dir = scratch.join(layout);
    let mut db = match layout {
        "memory" => Database::build_from_files("steps", &[data]).unwrap(),
        #[cfg(feature = "rocksdb")]
        "rocksdb" => {
            drop(Database::build_rocksdb_from_files("steps", &dir, &[data]).unwrap());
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

const PREFIXES: &str = "PREFIX : <http://ex/> ";
const ITEMS: usize = 3000;
const MAKERS: usize = 120;

/// One item: a title, a year (most items have one, out of 60), a maker, up to
/// four tags, a link to another item (one in ten to itself), and for one in
/// ten a note. The 40th item has every tag.
fn item(rng: &mut Rng, i: usize) -> String {
    let mut t = format!(":i{i} :title \"T{i}\" ; :maker :m{} .\n", rng.below(MAKERS));
    if rng.chance(85) {
        writeln!(t, ":i{i} :year {} .", 1950 + rng.below(60)).unwrap();
    }
    let tags = if i % ITEMS == 40 { 2500 } else { rng.below(5) };
    for k in 0..tags {
        let tag = if tags > 4 { k } else { rng.below(2500) };
        writeln!(t, ":i{i} :tag :t{tag} .").unwrap();
    }
    let next = if rng.chance(10) { i } else { rng.below(ITEMS) };
    writeln!(t, ":i{i} :next :i{next} .").unwrap();
    if rng.chance(10) {
        writeln!(t, ":i{i} :note \"n{}\" .", rng.below(30)).unwrap();
    }
    t
}

/// The default graph, and a named graph of the same shape.
fn dataset(rng: &mut Rng) -> String {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    // (In an order of their own: ids do not ascend with the numbers.)
    for i in 0..ITEMS {
        t.push_str(&item(rng, i * 7 % ITEMS));
    }
    for m in 0..MAKERS {
        writeln!(t, ":m{m} :name \"N{}\" ; :next :m{} .", m % 50, m / 2).unwrap();
    }
    for g in 0..500 {
        writeln!(t, ":t{} :label \"L{g}\" .", g * 5).unwrap();
    }
    t.push_str("GRAPH :g {\n");
    for i in 0..1200 {
        t.push_str(&item(rng, i * 2));
    }
    t.push_str("}\n");
    t
}

/// Writes for the open transaction: objects added to subjects that have some,
/// new subjects, and triples removed.
fn updates(rng: &mut Rng) -> Vec<String> {
    let mut add = String::new();
    for i in 0..50 {
        add.push_str(&item(rng, ITEMS + 1 + i));
        writeln!(add, ":i{} :title \"again {i}\" .", i * 11).unwrap();
    }
    writeln!(add, "GRAPH :g {{ {} }}", item(rng, 3)).unwrap();
    vec![
        format!("{PREFIXES}INSERT DATA {{ {add} }}"),
        format!("{PREFIXES}DELETE WHERE {{ ?i :year 1960 ; :title ?t ; :tag ?g }}"),
        format!("{PREFIXES}DELETE WHERE {{ :i40 :title ?t }}"),
    ]
}

/// A pattern `?s <p> ?o` of a step, with a test of its object.
const STEPS: &[(&str, &str, &str)] = &[
    (":title", "?t", "CONTAINS(?t, \"1\")"),
    (":year", "?y", "?y > 1979"),
    (":maker", "?a", "?a != :m3"),
    (":tag", "?g", "?g != :t7"),
    (":note", "?n", "?n < \"n2\""),
    (":next", "?j", "?j != :i5"),
    // The subject itself, and an object bound before.
    (":next", "?i", "isIRI(?i)"),
    (":next", "?a", "isIRI(?a)"),
];

/// A basic graph pattern of two to four steps around `?i`, and one beyond;
/// one in five is entered from the far end, so that a step finds subjects.
fn patterns(rng: &mut Rng) -> String {
    let mut out = Vec::new();
    let mut tests = Vec::new();
    if rng.chance(20) {
        let ends = [
            "?a :name ?m . ?i :maker ?a .",
            "?g :label ?l . ?i :tag ?g .",
            "?n0 :note ?n . ?i :next ?n0 .",
            "?i :next ?i . ?h :next ?i .",
        ];
        out.push(rng.pick(&ends).to_string());
        if rng.chance(50) {
            let (p, o, _) = STEPS[rng.below(4)];
            out.push(format!("?i {p} {o} ."));
        }
        return out.join(" ");
    }
    match rng.below(6) {
        0 => out.push("?i :year 1975 .".to_string()),
        1 => out.push(format!("?i :maker :m{} .", rng.below(MAKERS))),
        2 => out.push("?h :next ?i .".to_string()),
        3 => out.push("?i :tag ?z . ?i2 :tag ?z .".to_string()),
        _ => {}
    }
    if out.len() == 1 && out[0].contains(":tag") {
        // (A join of the tags with themselves is large enough.)
        tests.push("?i2 = :i14".to_string());
    }
    for _ in 0..1 + rng.below(3) {
        let (p, o, test) = STEPS[rng.below(STEPS.len())];
        out.push(format!("?i {p} {o} ."));
        if rng.chance(25) {
            tests.push(test.to_string());
        }
    }
    match rng.below(6) {
        0 => out.push("?i :maker ?a . ?a :name ?m .".to_string()),
        1 => out.push("?i :next ?j . ?j :title ?u .".to_string()),
        2 => out.push("?i :next ?j . ?j :tag ?v .".to_string()),
        3 => out.push("?i :tag ?g . ?g :label ?l .".to_string()),
        _ => {}
    }
    if !tests.is_empty() {
        write!(out[0], " FILTER({})", tests.join(" && ")).unwrap();
    }
    out.join(" ")
}

/// A random query around one or two groups.
fn query(rng: &mut Rng) -> String {
    let body = match rng.below(10) {
        0..=4 => patterns(rng),
        5 => format!("GRAPH {} {{ {} }}", rng.pick(&["?w", ":g"]), patterns(rng)),
        6 => format!("?i :year 1980 OPTIONAL {{ {} }}", patterns(rng)),
        7 => format!("{{ {} }} UNION {{ {} }}", patterns(rng), patterns(rng)),
        8 => format!(
            "?i :year 1980 FILTER {}EXISTS {{ {} }}",
            rng.pick(&["", "NOT "]),
            patterns(rng)
        ),
        _ => format!("{} MINUS {{ {} }}", patterns(rng), patterns(rng)),
    };
    let query = match rng.below(8) {
        0 => format!("SELECT * WHERE {{ {body} }} LIMIT {}", 1 + rng.below(20)),
        1 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?y ?t LIMIT 7"),
        2 => format!("SELECT ?a (COUNT(*) AS ?c) WHERE {{ {body} }} GROUP BY ?a"),
        3 => format!("SELECT DISTINCT ?t ?g WHERE {{ {body} }}"),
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

/// `q` over `store`, and in how many of its steps a list was read, a predicate
/// walked by object, and many rows looked up together.
fn run<S: TripleSource>(
    db: &Database,
    store: &S,
    q: &str,
    mode: StepLists,
    streaming: bool,
) -> (Result<QueryResult, String>, [u64; 3]) {
    let _mode = step_lists_on_this_thread(mode);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    let ev = Evaluator::new(db.dict(), store)
        .with_named(db.named_graphs())
        .with_topk_options(if streaming {
            TopKOptions::ALL
        } else {
            TopKOptions::NONE
        });
    let rows = ev.evaluate(&parse(q).unwrap()).map_err(|e| e.to_string());
    let stats = ev.stats();
    (
        rows,
        [stats.step_lists, stats.step_walks, stats.step_batches],
    )
}

/// Every query in every mode, over `store`, against the look-ups. Returns how
/// many had rows and read a list, walked a predicate by object, and looked many
/// rows up together, wherever that is possible, and by default.
fn check<S: TripleSource>(
    db: &Database,
    store: &S,
    state: &str,
    queries: &[String],
) -> [[usize; 3]; 2] {
    let mut counts = [[0; 3]; 2];
    for q in queries {
        let (reference, none) = run(db, store, q, StepLists::Off, false);
        assert_eq!(none, [0; 3], "{q}");
        let some = match &reference {
            Ok(QueryResult::Select(rs)) => !rs.rows.is_empty(),
            other => panic!("{state}: {other:?}: {q}"),
        };
        for (mode, streaming) in [
            (StepLists::Auto, false),
            (StepLists::Always, false),
            (StepLists::Batches, false),
            (StepLists::Always, true),
        ] {
            let (rows, used) = run(db, store, q, mode, streaming);
            assert!(
                rows == reference,
                "{state}: {mode:?}, streaming {streaming} differs: {q}"
            );
            if !streaming && some {
                let of_mode = &mut counts[usize::from(mode == StepLists::Auto)];
                for (count, n) in of_mode.iter_mut().zip(used) {
                    *count += usize::from(n > 0);
                }
            }
        }
    }
    eprintln!("{state}: queries with [lists, walks, batches]: {counts:?} (always, by default)");
    counts
}

#[test]
fn pair_lists_give_the_rows_of_the_look_ups_on_every_layout() {
    let mut rng = Rng(0x0b5e_55ed);
    let scratch = TempDir::new("all");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let updates = updates(&mut rng);
    let queries: Vec<String> = (0..120).map(|_| query(&mut rng)).collect();
    for &layout in LAYOUTS {
        let mut db = open_layout(layout, &data, scratch.path());
        let see = |db: &Database, state: &str, queries: &[String]| {
            check(db, db.backend(), &format!("{layout}, {state}"), queries)
        };
        let [[listed, walked, looked_up], by_default] = see(&db, "committed", &queries);
        assert!(listed > queries.len() / 3, "{listed} queries read a list");
        assert!(
            looked_up > queries.len() / 3,
            "{looked_up} queries in batches"
        );
        let [lists, walks, batches] = by_default;
        assert!(lists > queries.len() / 10, "{lists} lists by default");
        // (Nothing is walked in memory.)
        if matches!(layout, "stream" | "rocksdb") {
            assert!(walked > queries.len() / 10, "{walked} queries walked");
            assert!(walks > queries.len() / 20, "{walks} walks by default");
            assert!(batches > 0, "no batches by default");
        } else {
            assert_eq!((walked, walks, batches), (0, 0, 0), "{layout}: in memory");
        }
        db.begin().unwrap();
        for u in &updates {
            db.query(u).unwrap();
        }
        see(&db, "in a transaction", &queries);
        db.rollback().unwrap();
        see(&db, "rolled back", &queries[..20]);
        if layout == "memory" {
            let shards = ShardedStore::from_triples(3, TripleSource::iter_all(db.backend()));
            let [[listed, ..], by_default] = check(&db, &shards, "over shards", &queries);
            assert!(listed > queries.len() / 4, "{listed} queries read a list");
            assert!(by_default[0] > queries.len() / 10, "{by_default:?}");
            assert_eq!(by_default[1..], [0, 0], "no walk by object, no batches");
        }
    }
}

/// Named graphs are held in memory whatever the layout of the database, also
/// where its dictionary is on disk: their steps read a list for as many rows as
/// those of a store in memory do, in whatever order these are.
#[test]
fn steps_in_a_named_graph_are_those_of_a_store_in_memory() {
    let mut rng = Rng(0x6e61_6d65);
    let scratch = TempDir::new("named");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let of = |step: &str| {
        [step.to_string(), format!("GRAPH :g {{ {step} }}")]
            .map(|body| format!("{PREFIXES}SELECT * WHERE {{ {body} }}"))
    };
    // From the items to their titles; and to the ones they lead to, which are
    // in no order, and from there to titles.
    let [own, named] = of("?i :maker ?a ; :title ?t");
    let [own_next, named_next] = of("?i :note ?n ; :next ?j . ?j :title ?t");
    for &layout in LAYOUTS {
        let db = open_layout(layout, &data, scratch.path());
        for (q, listed) in [(&own, 1), (&named, 1), (&own_next, 2), (&named_next, 2)] {
            let (want, _) = run(&db, db.backend(), q, StepLists::Off, false);
            match &want {
                Ok(QueryResult::Select(rs)) => assert!(rs.rows.len() > 8, "{layout}: {q}"),
                other => panic!("{layout}: {other:?}: {q}"),
            }
            // (Asked twice: a store may have a list in its cache by then.)
            for _ in 0..2 {
                let (got, used) = run(&db, db.backend(), q, StepLists::Auto, false);
                assert!(got == want, "{layout}: {q}");
                assert_eq!(used, [listed, 0, 0], "{layout}: {q}");
            }
        }
    }
}
