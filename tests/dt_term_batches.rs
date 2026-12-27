//! Data test: FILTERs over the terms of a dictionary on disk that are tested a
//! batch at a time (`src/query/term_batch.rs`), many of them without their
//! strings, by what the dictionary remembers of the texts it has read
//! (`src/dict/text_marks.rs`).
//!
//! Random queries over random data (a fixed seed): `CONTAINS`, `STRSTARTS`,
//! `STRENDS`, `REGEX`, comparisons and `IN`, of plain, tagged and typed literals,
//! IRIs and blank nodes, in ASCII and beyond, with escapes, short and long;
//! alone, under `||`, `&&` and `!`, with conditions on other variables, over
//! named graphs, below OPTIONAL and EXISTS, with and without LIMIT and ORDER BY.
//! Every query must give the rows, in the order, that tests of one term after the
//! other give, by both executors, before and after the texts were read, with a
//! cache for all of the strings and for a small part of them, inside a
//! transaction and after it; and the rows a database in memory gives. So it must
//! be after updates that free the ids of terms and give them to others.
//!
//! `EvalStats` and the counters of the dictionary's caches tell what a batch
//! saves, and that nobody pays for one that is not worth it.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use gstore::dict::{Dictionary, DiskTermSource, Space, TextMarks, TextSieve};
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, term_batches_on_this_thread, EvalStats, TermBatches,
    TopKOptions,
};
use gstore::query::Evaluator;
use gstore::store::TripleStore;
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

mod common;
use common::tmp::TempDir;

const PREFIXES: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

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
    fn pick<'t, T: ?Sized>(&mut self, of: &[&'t T]) -> &'t T {
        of[self.below(of.len())]
    }
}

// ---- data and queries --------------------------------------------------------

/// Words of titles, as Turtle writes them: some differ in case only, some
/// letters have another case that is ASCII, or longer.
const WORDS: &[&str] = &[
    "river",
    "River",
    "RIVER",
    "stone",
    "Stone",
    "night",
    "nights",
    "king",
    "King",
    "task",
    "\u{c9}t\u{e9}",
    "\u{e9}t\u{e9}",
    "stra\u{df}e",
    "\u{212a}ing",
    "\u{17f}tone",
    "the \\\"end\\\"",
    "two\\nlines",
    "no. 7",
    "a",
    "",
];

/// What is looked for: whole words, parts of them, what spans two, what is
/// nowhere, and single letters.
const NEEDLES: &[&str] = &[
    "river", "River", "iver", "stone", "ight", "nights", "king ", " King", "k", "s", "\u{c9}t",
    "\u{df}e", "SS", "the \\\"", "\\n", "\\\\", "no. ", "zebra", "r s", "", "7",
];

/// An item with a title of up to four words (some with a tag, some very long), a
/// note of any kind, a year and a link to another item.
fn item(rng: &mut Rng, i: usize, items: usize) -> String {
    let words = if rng.chance(2) { 150 } else { rng.below(5) };
    let title: Vec<&str> = (0..words).map(|_| rng.pick(WORDS)).collect();
    let mut title = title.join(" ");
    if rng.chance(60) {
        let _ = write!(title, " {i}");
    }
    let tag = if rng.chance(10) { "@en" } else { "" };
    let note = match rng.below(7) {
        0 => format!(":river{}", rng.below(60)),
        1 => rng.below(300).to_string(),
        2 => format!("\"{}\"^^:unknown", rng.pick(WORDS)),
        3 => format!("_:king{}", rng.below(50)),
        4 => format!("\"{} {i}\"^^xsd:string", rng.pick(WORDS)),
        _ => format!("\"{} {i}\"", rng.pick(WORDS)),
    };
    format!(
        ":i{i} :title \"{title}\"{tag} ; :note {note} ; :year {} ; :next :i{} .\n",
        1950 + rng.below(60),
        rng.below(items)
    )
}

/// The default graph and a named one.
fn dataset(rng: &mut Rng) -> String {
    let mut t = String::from(
        "@prefix : <http://ex/> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..2500 {
        t.push_str(&item(rng, i, 2500));
    }
    t.push_str("GRAPH :g {\n");
    for i in 0..700 {
        t.push_str(&item(rng, i, 700));
    }
    t.push_str("}\n");
    t
}

/// A test of `v`, a title or a note.
fn text_test(rng: &mut Rng, v: &str) -> String {
    let x = rng
        .pick(&["?", "?", "STR(?)", "LCASE(?)", "UCASE(STR(?))"])
        .replace('?', v);
    let needle = rng.pick(NEEDLES);
    match rng.below(12) {
        0..=3 => format!("CONTAINS({x}, \"{needle}\")"),
        4 => format!("STRSTARTS({x}, \"{needle}\")"),
        5 => format!("STRENDS({x}, \"{needle}\")"),
        6..=7 => {
            let pattern = rng.pick(&[
                "^river",
                "king$",
                "^the .*end",
                "sto?ne",
                "niu*ght",
                "ri.er",
                "^a+$",
                "k?ing",
                "two.lines",
                "^no\\\\. ",
                "(river|king) s",
                "^$",
                "st+one *$",
            ]);
            format!(
                "REGEX({x}, \"{pattern}\"{})",
                rng.pick(&["", ", \"i\"", ", \"ms\""])
            )
        }
        8 => format!("!CONTAINS({x}, \"{needle}\")"),
        9 => format!("{v} {} \"{needle}\"", rng.pick(&["<", ">=", "!="])),
        10 => format!(
            "{v} {}IN (\"river\", 7, :river7, \"king\"@en, \"a\", 1, 2, 3, 4)",
            rng.pick(&["", "NOT "])
        ),
        _ => format!("({}) && ({})", text_test(rng, v), text_test(rng, v)),
    }
}

fn random_query(rng: &mut Rng) -> String {
    let mut pattern = "?i :title ?t".to_owned();
    let mut tests = vec![text_test(rng, "?t")];
    if rng.chance(30) {
        let more = text_test(rng, "?t");
        tests[0] = format!("{} || {more}", tests[0]);
    }
    if rng.chance(20) {
        tests.push(text_test(rng, "?t"));
    }
    if rng.chance(50) {
        pattern += " ; :note ?n";
        tests.push(text_test(rng, "?n"));
    }
    if rng.chance(50) {
        pattern += " ; :year ?y";
        tests.push(format!("?y > {}", 1950 + rng.below(50)));
    }
    if rng.chance(30) {
        pattern += " . ?j :next ?i ; :title ?u";
        let (u, t) = (text_test(rng, "?u"), text_test(rng, "?t"));
        tests.push(if rng.chance(50) {
            u
        } else {
            format!("{u} || {t}")
        });
    }
    let mut group = format!("{pattern} FILTER(({}))", tests.join(") && ("));
    group = match rng.below(7) {
        0 => format!("GRAPH :g {{ {group} }}"),
        1 => format!("GRAPH ?g {{ {group} }}"),
        2 => format!("?i :year ?z OPTIONAL {{ {group} }}"),
        3 => format!("?i :year ?z FILTER EXISTS {{ {group} }}"),
        _ => group,
    };
    match rng.below(7) {
        0 => format!("{PREFIXES}SELECT (COUNT(*) AS ?c) WHERE {{ {group} }}"),
        1 => format!(
            "{PREFIXES}SELECT * WHERE {{ {group} }} LIMIT {}",
            1 + rng.below(40)
        ),
        2 => format!("{PREFIXES}SELECT * WHERE {{ {group} }} ORDER BY ?t LIMIT 9"),
        3 => format!("{PREFIXES}ASK {{ {group} }}"),
        _ => format!("{PREFIXES}SELECT * WHERE {{ {group} }}"),
    }
}

// ---- answers -----------------------------------------------------------------

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

fn run(db: &Database, q: &str, mode: TermBatches, streaming: bool) -> (QueryResult, EvalStats) {
    let _mode = term_batches_on_this_thread(mode);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    let options = match streaming {
        true => TopKOptions::ALL,
        false => TopKOptions::NONE,
    };
    let ev = Evaluator::new(db.dict(), db.backend())
        .with_named(db.named_graphs())
        .with_topk_options(options);
    let query = parse(q).unwrap_or_else(|e| panic!("{e}: {q}"));
    let rows = ev.evaluate(&query).unwrap_or_else(|e| panic!("{e}: {q}"));
    (rows, ev.stats())
}

/// The rows of an answer in an order of their own. (A LIMIT without ORDER BY may
/// give others elsewhere: how many, then.)
fn unordered(q: &str, answer: &QueryResult) -> Vec<String> {
    match answer {
        QueryResult::Select(rows) if q.contains("LIMIT") => vec![rows.rows.len().to_string()],
        QueryResult::Select(rows) => {
            let mut names: Vec<usize> = (0..rows.vars.len()).collect();
            names.sort_by_key(|&i| &rows.vars[i]);
            let row = |r: &Vec<Option<String>>| {
                // (A blank node has another label in each database.)
                let term = |&i: &usize| match &r[i] {
                    Some(term) if term.starts_with("_:") => "a blank node".to_owned(),
                    term => format!("{term:?}"),
                };
                names.iter().map(term).collect::<Vec<_>>().join(" ")
            };
            let mut rows: Vec<String> = rows.rows.iter().map(row).collect();
            rows.sort();
            rows
        }
        other => vec![format!("{other:?}")],
    }
}

/// Every query, in batches and not, twice, by both executors; and against the
/// answer in memory. Returns how many had rows, were tested in batches, had
/// texts that were not read, and were tested in batches on the solutions of a
/// named graph.
fn check(db: &Database, memory: &Database, state: &str, queries: &[String]) -> [usize; 4] {
    let mut counts = [0; 4];
    for q in queries {
        let (want, stats) = run(db, q, TermBatches::Off, false);
        assert_eq!((stats.batched_checks, stats.texts_spared), (0, 0), "{q}");
        let (streamed, _) = run(db, q, TermBatches::Off, true);
        assert!(streamed == want, "{state}: the executors differ: {q}");
        for time in 0..2 {
            let (got, stats) = run(db, q, TermBatches::Auto, false);
            assert!(
                got == want,
                "{state}, time {time}: {q}\n{got:?}\nis not\n{want:?}"
            );
            counts[1] += usize::from(stats.batched_checks > 0);
            counts[2] += usize::from(stats.texts_spared > 0);
            counts[3] += usize::from(stats.batched_checks > 0 && q.contains("GRAPH"));
            let (got, _) = run(db, q, TermBatches::Auto, true);
            assert!(got == want, "{state}, time {time}, streaming: {q}");
        }
        let (in_memory, stats) = run(memory, q, TermBatches::Auto, false);
        assert_eq!((stats.batched_checks, stats.texts_spared), (0, 0), "{q}");
        // (Each database has labels of its own for its blank nodes, which some
        // notes are, with digits that are never the same: what they hold differs.)
        if !q.contains("STR(?n)") {
            assert_eq!(
                unordered(q, &in_memory),
                unordered(q, &want),
                "{state}: {q}"
            );
        }
        counts[0] += usize::from(match &want {
            QueryResult::Select(rows) => !rows.rows.is_empty(),
            _ => false,
        });
    }
    counts
}

fn stream(data: &Path, dir: &Path, options: OpenOptions) -> Database {
    Database::build_disk(dir, &[data]).unwrap();
    Database::open_with(dir, &options.with_disk_query_mode(DiskQueryMode::Stream)).unwrap()
}

#[test]
fn batches_give_the_rows_that_single_tests_give() {
    let mut rng = Rng(0x7e27_ba7c);
    let scratch = TempDir::new("term_batches");
    let data = scratch.path().join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let queries: Vec<String> = (0..110).map(|_| random_query(&mut rng)).collect();
    let add: String = (0..60).map(|i| item(&mut rng, 2500 + i, 2500)).collect();
    let updates = [
        format!(
            "{PREFIXES}INSERT DATA {{ {add} GRAPH :g {{ {} }} }}",
            item(&mut rng, 701, 700)
        ),
        format!("{PREFIXES}DELETE WHERE {{ ?i :year 1960 ; :title ?t }}"),
    ];
    let mut memory = Database::build_from_files("texts", &[&data]).unwrap();
    // (A cache of 64 KiB has no room for marks.)
    let all = stream(&data, &scratch.path().join("all"), OpenOptions::new());
    let few = OpenOptions::new().with_dict_cache_bytes(80 << 10);
    let few = stream(&data, &scratch.path().join("few"), few);
    for (name, mut db, spares) in [("all cached", all, true), ("few cached", few, false)] {
        let [found, batched, spared, named] = check(&db, &memory, name, &queries);
        assert!(found > 40, "{found} have rows");
        assert!(batched > 100, "{batched} were tested in batches");
        assert!(named > 20, "{named} of them in a named graph");
        assert!(
            (spared > 40) == spares && (spared > 0) == spares,
            "{name}: {spared} spared"
        );
        db.begin().unwrap();
        memory.begin().unwrap();
        for u in &updates {
            db.query(u).unwrap();
            memory.query(u).unwrap();
        }
        check(
            &db,
            &memory,
            &format!("{name}, in a transaction"),
            &queries[..50],
        );
        db.rollback().unwrap();
        memory.rollback().unwrap();
        check(
            &db,
            &memory,
            &format!("{name}, rolled back"),
            &queries[50..],
        );
    }
}

#[test]
fn an_id_that_stands_for_another_term_later_has_no_mark_of_the_first() {
    let mut rng = Rng(0x1d5);
    let scratch = TempDir::new("term_batches_ids");
    let data = scratch.path().join("data.trig");
    let title = |rng: &mut Rng, i: usize, round: usize| {
        format!(
            ":i{i} :title \"{} {} {round} {i}\" ; :round {round} .\n",
            rng.pick(WORDS),
            rng.pick(WORDS)
        )
    };
    let first: String = (0..400).map(|i| title(&mut rng, i, 0)).collect();
    fs::write(&data, format!("@prefix : <http://ex/> .\n{first}")).unwrap();
    let mut memory = Database::build_from_files("texts", &[&data]).unwrap();
    let mut db = stream(&data, &scratch.path().join("db"), OpenOptions::new());
    let queries: Vec<String> = ["river", "ing ", "night", "tone", " 1 ", " 2 "]
        .iter()
        .flat_map(|needle| {
            let filter = format!("FILTER(CONTAINS(?t, \"{needle}\"))");
            [
                format!("{PREFIXES}SELECT * WHERE {{ ?i :title ?t {filter} }}"),
                format!("{PREFIXES}SELECT * WHERE {{ ?i :round ?r ; :title ?t {filter} }}"),
            ]
        })
        .collect();
    let limit = |db: &Database| db.dict().id_limit(Space::Literal);
    let before = limit(&db);
    let mut spared = 0;
    for round in 1..5 {
        spared += check(&db, &memory, &format!("round {round}"), &queries)[2];
        let old = round - 1;
        let new: String = (0..400).map(|i| title(&mut rng, i, round)).collect();
        for u in [
            format!("{PREFIXES}DELETE WHERE {{ ?i :title ?t ; :round {old} }}"),
            format!("{PREFIXES}INSERT DATA {{ {new} }}"),
        ] {
            db.query(&u).unwrap();
            memory.query(&u).unwrap();
        }
    }
    check(&db, &memory, "at the end", &queries);
    assert!(spared > 20, "{spared} queries spared texts");
    assert!(limit(&db) < before + 400, "ids were used again");

    // The ids of terms that a transaction made and took back, whose texts were
    // read before it did.
    let mut insert = |db: &mut Database, memory: &mut Database, round: usize| {
        let new: String = (400..900).map(|i| title(&mut rng, i, round)).collect();
        let u = format!("{PREFIXES}INSERT DATA {{ {new} }}");
        db.query(&u).unwrap();
        memory.query(&u).unwrap();
        limit(db)
    };
    db.begin().unwrap();
    memory.begin().unwrap();
    let in_transaction = insert(&mut db, &mut memory, 5);
    check(&db, &memory, "in a transaction", &queries);
    db.rollback().unwrap();
    memory.rollback().unwrap();
    let after = insert(&mut db, &mut memory, 6);
    assert!(
        after <= in_transaction,
        "{after}, {in_transaction}: ids again"
    );
    check(&db, &memory, "after the rollback", &queries);
}

// ---- work ----------------------------------------------------------------------

/// The words of the titles, in turn.
const WORK_WORDS: [&str; 6] = ["river", "stone", "night", "forest", "valley", "winter"];

/// `n` items with a title of their own and one of `values` years.
fn titles(dir: &TempDir, n: usize, values: usize) -> Database {
    let mut t = String::from("@prefix : <http://ex/> .\n");
    for i in 0..n {
        let word = WORK_WORDS[i % 6];
        let _ = writeln!(
            t,
            ":i{i} :year {} ; :title \"the {word} number {i}\" ; :kind \"kind {}\" .",
            1900 + i % values,
            i % 9
        );
    }
    let data = dir.path().join("data.ttl");
    fs::write(&data, t).unwrap();
    stream(&data, &dir.path().join("db"), OpenOptions::new())
}

/// How many rows a query has, and how many strings were asked of the dictionary's
/// cache of them.
fn asked(db: &Database, q: &str, mode: TermBatches) -> (EvalStats, usize, u64) {
    asked_by(db, q, mode, false)
}

fn asked_by(db: &Database, q: &str, mode: TermBatches, streaming: bool) -> (EvalStats, usize, u64) {
    let looked_up = || {
        let stats = db.dict().cache_stats();
        stats.hits + stats.misses
    };
    let before = looked_up();
    let (rows, stats) = run(db, q, mode, streaming);
    let QueryResult::Select(rows) = rows else {
        panic!("a SELECT: {q}");
    };
    (stats, rows.rows.len(), looked_up() - before)
}

/// The items of [`titles`] (6000 of them, of 50 years) that `wanted` holds for, of
/// `(number, word, year)`.
fn items(wanted: impl Fn(usize, &str, usize) -> bool) -> usize {
    (0..6000)
        .filter(|&i| wanted(i, WORK_WORDS[i % 6], 1900 + i % 50))
        .count()
}

#[test]
fn a_text_that_was_read_once_is_not_read_for_another_constant() {
    let dir = TempDir::new("term_batches_work");
    let db = titles(&dir, 6000, 50);
    // (Half of the items; the titles are tested on the rows.)
    let rows = items(|_, _, year| year < 1925) as u64;
    let of = |test: &str| {
        format!(
            "{PREFIXES}SELECT * WHERE {{ ?i :year ?y ; :title ?t FILTER(?y < 1925 && {test}) }}"
        )
    };
    // Each of the 50 years is tested once, and the title of each row.
    let tests = 50 + rows;
    let first = of("CONTAINS(?t, \"river\")");
    let (stats, found, _) = asked(&db, &first, TermBatches::Auto);
    assert_eq!(found, items(|_, word, year| year < 1925 && word == "river"));
    assert_eq!(stats.batched_checks, tests, "{stats:?}");
    assert_eq!(stats.term_checks, tests, "{stats:?}");
    assert_eq!(stats.texts_spared, 0, "nothing was read before: {stats:?}");
    type Holds = fn(usize, &str) -> bool;
    let of_text: [(&str, Holds); 8] = [
        ("CONTAINS(?t, \"river\")", |_, word| word == "river"),
        ("CONTAINS(?t, \"forest\")", |_, word| word == "forest"),
        ("STRSTARTS(?t, \"stone\")", |_, _| false),
        ("STRENDS(?t, \"17\")", |i, _| i % 100 == 17),
        ("CONTAINS(LCASE(STR(?t)), \"valley\")", |_, word| {
            word == "valley"
        }),
        ("REGEX(?t, \"^the w.*7$\")", |i, word| {
            word == "winter" && i % 10 == 7
        }),
        (
            "(CONTAINS(?t, \"river\") || CONTAINS(?t, \"zebra\"))",
            |_, word| word == "river",
        ),
        (
            "(CONTAINS(?t, \"night\") && STRENDS(?t, \"8\"))",
            |i, word| word == "night" && i % 10 == 8,
        ),
    ];
    for (test, holds) in of_text {
        let q = of(test);
        let want = items(|i, word, year| year < 1925 && holds(i, word));
        let (stats, found, looked_up) = asked(&db, &q, TermBatches::Auto);
        assert_eq!(found, want, "{test}");
        let (without, found, without_looked_up) = asked(&db, &q, TermBatches::Off);
        assert_eq!(found, want, "{test}");
        assert_eq!(
            (without.batched_checks, without.texts_spared),
            (0, 0),
            "{test}"
        );
        // Most of the titles that do not pass are known not to, and no string is
        // asked for them. (Of a short constant fewer: it has two or three pairs of
        // letters, and other pairs in the titles share their bits.)
        let fail = rows - want as u64;
        assert!(
            stats.texts_spared <= stats.batched_checks,
            "{test}: {stats:?}"
        );
        assert!(stats.texts_spared * 2 >= fail, "{test}: {fail}, {stats:?}");
        assert!(
            looked_up + stats.texts_spared <= without_looked_up,
            "{test}: {looked_up}, {without_looked_up}: {stats:?}"
        );
    }
}

/// A reader that takes one row after the other tests one text at a time, and is
/// not given one that is known not to hold the constant either.
#[test]
fn a_streaming_reader_is_spared_texts_too() {
    let dir = TempDir::new("term_batches_stream");
    let db = titles(&dir, 6000, 50);
    let ask = |needle: &str, mode: TermBatches| {
        let q = format!(
            "{PREFIXES}SELECT * WHERE {{ ?i :year ?y ; :title ?t \
             FILTER(?y < 1925 && CONTAINS(?t, \"{needle}\")) }} LIMIT 5000"
        );
        let (stats, found, looked_up) = asked_by(&db, &q, mode, true);
        assert_eq!(stats.streamed, 1, "{stats:?}");
        let holds = |_, word: &str, year| year < 1925 && word == needle;
        assert_eq!(found, items(holds), "{needle}");
        looked_up
    };
    ask("river", TermBatches::Auto);
    let (with, without) = ["stone", "zebra"]
        .map(|needle| {
            (
                ask(needle, TermBatches::Auto),
                ask(needle, TermBatches::Off),
            )
        })
        .iter()
        .fold((0, 0), |all, of| (all.0 + of.0, all.1 + of.1));
    assert!(with * 3 < without, "{with}, {without}");
    // All pairs of its letters are in each title, but it is in none: every title is
    // read, as before.
    let nowhere = "the number";
    let with = ask(nowhere, TermBatches::Auto);
    assert_eq!(with, ask(nowhere, TermBatches::Off));
}

/// After 64 texts in a row whose marks ruled nothing out, a streaming reader does
/// not ask for the marks of the others.
#[test]
fn a_streaming_reader_stops_asking_marks_that_tell_nothing() {
    const TITLES: usize = 300;
    let dir = TempDir::new("term_batches_tell");
    // The first `rivers` titles have the constant. Returns how many titles were
    // spared, and how many were tested before the FILTER was compiled: those ask
    // for no mark.
    let spared = |rivers: usize| {
        let mut t = String::from("@prefix : <http://ex/> .\n");
        for i in 0..TITLES {
            let word = if i < rivers { "river" } else { "stone" };
            let _ = writeln!(t, ":i{i} :year 1900 ; :title \"the {word} number {i}\" .");
        }
        let data = dir.path().join(format!("{rivers}.ttl"));
        fs::write(&data, t).unwrap();
        let db = stream(
            &data,
            &dir.path().join(format!("{rivers}")),
            OpenOptions::new(),
        );
        let ask = |needle: &str, mode: TermBatches| {
            let q = format!(
                "{PREFIXES}SELECT * WHERE {{ ?i :year ?y ; :title ?t \
                 FILTER(CONTAINS(?t, \"{needle}\")) }} LIMIT 5000"
            );
            let (stats, found, looked_up) = asked_by(&db, &q, mode, true);
            assert_eq!(stats.streamed, 1, "{stats:?}");
            assert_eq!(found, if needle == "river" { rivers } else { 0 });
            (looked_up, TITLES - stats.term_checks as usize)
        };
        // Each title is read, and marked if it was tested by the compiled FILTER.
        ask("zebra", TermBatches::Auto);
        let (without, _) = ask("river", TermBatches::Off);
        let (with, before) = ask("river", TermBatches::Auto);
        ((without - with) as usize, before)
    };
    let (all, before) = spared(0);
    assert!(before < 100 && all == TITLES - before, "{all}, {before}");
    let rivers = before + 63;
    assert_eq!(spared(rivers), (TITLES - rivers, before));
    assert_eq!(spared(rivers + 1), (0, before));
}

/// The first pass over all texts of a predicate is as it was: only one that comes
/// after another notes what the texts hold, and the next has the use of it. So it
/// is again once a term was freed.
#[test]
fn the_objects_of_a_predicate_are_not_read_again_for_another_constant() {
    let dir = TempDir::new("term_batches_objects");
    let mut db = titles(&dir, 6000, 50);
    let pass = |db: &Database, needle: &str| {
        let q = format!(
            "{PREFIXES}SELECT ?i WHERE {{ ?i :title ?t FILTER(CONTAINS(?t, \"{needle}\")) }}"
        );
        let want = items(|_, word, _| word == needle);
        let (stats, found, _) = asked(db, &q, TermBatches::Auto);
        assert_eq!(found, want, "{needle}");
        // (One title less after the first round.)
        assert!(stats.values_visited >= 5999, "{needle}: {stats:?}");
        assert_eq!(
            stats.term_checks, stats.values_visited,
            "{needle}: {stats:?}"
        );
        let (without, found, _) = asked(db, &q, TermBatches::Off);
        assert_eq!(
            (found, without.term_checks),
            (want, stats.term_checks),
            "{needle}"
        );
        (stats, stats.term_checks - want as u64)
    };
    for round in 0..2 {
        let (first, _) = pass(&db, "river");
        assert_eq!(
            (first.batched_checks, first.texts_spared),
            (0, 0),
            "{round}: {first:?}"
        );
        let (second, _) = pass(&db, "stone");
        assert_eq!(
            second.batched_checks, second.term_checks,
            "{round}: {second:?}"
        );
        assert_eq!(second.texts_spared, 0, "{round}: {second:?}");
        for needle in ["night", "zebra"] {
            let (later, fail) = pass(&db, needle);
            let spared = later.texts_spared;
            assert!(
                spared <= fail && spared * 10 >= fail * 8,
                "{needle}: {later:?}"
            );
        }
        // A constant of all titles: the marks say nothing of any, and the strings are
        // read as if there were none.
        let q =
            format!("{PREFIXES}SELECT ?i WHERE {{ ?i :title ?t FILTER(CONTAINS(?t, \"the\")) }}");
        let (stats, found, _) = asked(&db, &q, TermBatches::Auto);
        assert_eq!(found, 6000 - round, "{stats:?}");
        assert_eq!(stats.term_checks, stats.values_visited, "{stats:?}");
        assert_eq!(
            (stats.batched_checks, stats.texts_spared),
            (0, 0),
            "{round}: {stats:?}"
        );
        // The last title, of winter, which none of these looks for.
        db.query(&format!("{PREFIXES}DELETE WHERE {{ :i5999 :title ?t }}"))
            .unwrap();
    }
}

/// Most texts pass the `!` of a text function: the texts of the rows are tested,
/// not first all that the predicate has.
#[test]
fn a_test_that_most_texts_pass_is_left_to_the_rows() {
    let dir = TempDir::new("term_batches_not");
    let db = titles(&dir, 6000, 50);
    for (test, all_first, want) in [
        ("CONTAINS(?t, \"river\")", true, 1000),
        ("!CONTAINS(?t, \"river\")", false, 5000),
        (
            "(CONTAINS(?t, \"river\") || !CONTAINS(?t, \"stone\"))",
            false,
            5000,
        ),
        (
            "(CONTAINS(?t, \"the\") && !STRSTARTS(?t, \"no\"))",
            true,
            6000,
        ),
    ] {
        let q = format!("{PREFIXES}SELECT * WHERE {{ ?i :title ?t FILTER({test}) }}");
        let (stats, found, _) = asked(&db, &q, TermBatches::Auto);
        assert_eq!(found, want, "{test}");
        assert_eq!(stats.values_visited > 0, all_first, "{test}: {stats:?}");
        assert!(stats.term_checks >= 6000 - 8, "{test}: compiled: {stats:?}");
    }
}

/// A conjunct is evaluated once for each of a few values, a few rows are tested
/// one by one, and what needs no string is not asked for one, nor what a conjunct
/// before has dropped.
#[test]
fn small_and_repeated_values_are_tested_as_before() {
    let dir = TempDir::new("term_batches_small");
    let db = titles(&dir, 6000, 50);
    // Nine kinds and 50 years.
    let kinds = "?i :year ?y ; :kind ?k FILTER(CONTAINS(?k, \"3\") && ?y < 1990)";
    let few = "?i :title ?t ; :year ?y FILTER(CONTAINS(?t, \"river\")) VALUES ?i { :i1 :i2 :i6 }";
    // The 50 years; the title is known by its id.
    let equal = "?i :year ?y ; :title ?t FILTER(?y < 1925 && ?t = \"the river number 6\")";
    // No year is an IRI.
    let dropped = "?i :year ?y FILTER(isIRI(?y) && !CONTAINS(STR(?y), \"7\"))";
    for (pattern, want, most) in [
        (kinds, items(|i, _, year| i % 9 == 3 && year < 1990), 9 + 50),
        (few, 1, 3),
        (equal, 1, 50),
        (dropped, 0, 0),
    ] {
        let q = format!("{PREFIXES}SELECT * WHERE {{ {pattern} }}");
        for _ in 0..2 {
            let (stats, found, looked_up) = asked(&db, &q, TermBatches::Auto);
            assert_eq!(found, want, "{q}");
            assert!(stats.term_checks <= most, "{stats:?}: {q}");
            let (without, _, without_looked_up) = asked(&db, &q, TermBatches::Off);
            assert_eq!(
                stats.term_checks, without.term_checks,
                "{stats:?}, {without:?}: {q}"
            );
            assert!(
                looked_up <= without_looked_up,
                "{looked_up}, {without_looked_up}: {q}"
            );
        }
    }
}

/// A dictionary in memory has each string at hand: whatever the database is
/// stored in, no batches and no marks.
#[test]
fn a_dictionary_in_memory_is_asked_as_before() {
    let dir = TempDir::new("term_batches_layouts");
    let on_disk = titles(&dir, 6000, 50);
    let data = dir.path().join("data.ttl");
    let materialize = OpenOptions::new().with_disk_query_mode(DiskQueryMode::Materialize);
    #[allow(unused_mut)]
    let mut others = vec![
        ("memory", Database::build_from_files("t", &[&data]).unwrap()),
        (
            "materialize",
            Database::open_with(dir.path().join("db"), &materialize).unwrap(),
        ),
    ];
    #[cfg(feature = "rocksdb")]
    {
        let rocks = dir.path().join("rocks");
        drop(Database::build_rocksdb_from_files("t", &rocks, &[&data]).unwrap());
        others.push(("rocksdb", Database::open_rocksdb(&rocks).unwrap()));
    }
    for pattern in [
        "?i :title ?t FILTER(CONTAINS(?t, \"river\"))",
        "?i :year ?y ; :title ?t FILTER(?y < 1925 && STRENDS(?t, \"7\"))",
    ] {
        let q = format!("{PREFIXES}SELECT * WHERE {{ {pattern} }}");
        for _ in 0..3 {
            let (stats, want, _) = asked(&on_disk, &q, TermBatches::Auto);
            assert!(stats.term_checks > 0, "{q}");
            for (layout, db) in &others {
                let (stats, found, _) = asked(db, &q, TermBatches::Auto);
                assert_eq!(found, want, "{layout}: {q}");
                let of_batches = (stats.batched_checks, stats.texts_spared);
                assert_eq!(of_batches, (0, 0), "{layout}: {q}");
            }
        }
    }
}

// ---- cancellation ----------------------------------------------------------------

/// A dictionary that has the query cancelled when it is asked for the first
/// batch, and counts the batches.
#[derive(Debug)]
struct Cancels {
    dict: Dictionary,
    flag: Arc<AtomicBool>,
    batches: AtomicUsize,
}

impl DiskTermSource for Cancels {
    fn lookup(&self, space: Space, key: &str) -> gstore::Result<Option<u32>> {
        assert_ne!(space, Space::Predicate, "{key}");
        Ok(self.dict.id_of(space, key))
    }

    fn resolve(&self, space: Space, id: u32) -> gstore::Result<Option<Arc<str>>> {
        let term = match space {
            Space::Predicate => self.dict.pred(id),
            _ => self.dict.term(id),
        };
        Ok(term.map(|t| t.into_shared()))
    }

    fn visit_texts(
        &self,
        space: Space,
        ids: &[u32],
        _: Option<&TextSieve>,
        _: bool,
        f: &mut dyn FnMut(usize, &str),
    ) -> gstore::Result<usize> {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.flag.store(true, Ordering::Relaxed);
        assert!(ids.len() <= 1024, "{} at once", ids.len());
        for (i, &id) in ids.iter().enumerate() {
            f(i, &self.resolve(space, id)?.unwrap());
        }
        Ok(0)
    }

    fn text_marks(&self) -> Option<Arc<TextMarks>> {
        None
    }

    fn for_each(
        &self,
        _: Space,
        _: u32,
        _: &mut dyn FnMut(u32, &str) -> std::ops::ControlFlow<()>,
    ) -> gstore::Result<()> {
        panic!("a pass over the dictionary")
    }

    fn count(&self, space: Space) -> usize {
        (self.dict.id_limit(space) - space.first_id()) as usize
    }

    fn id_limit(&self, space: Space) -> u32 {
        self.dict.id_limit(space)
    }
}

#[test]
fn a_cancelled_query_stops_between_two_batches() {
    let mut dict = Dictionary::new();
    let mut triples = Vec::new();
    let title = dict.intern_predicate(&Term::iri("http://ex/title").dict_key());
    let year = dict.intern_predicate(&Term::iri("http://ex/year").dict_key());
    for i in 0..20_000 {
        let s = dict.intern_term(&Term::iri(format!("http://ex/i{i}")));
        let t = dict.intern_term(&Term::plain_literal(format!("title {i}")));
        let y = dict.intern_term(&Term::plain_literal(format!("{}", i % 7)));
        triples.extend([IdTriple::new(s, title, t), IdTriple::new(s, year, y)]);
    }
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    let flag = Arc::new(AtomicBool::new(false));
    let cancels = Arc::new(Cancels {
        dict,
        flag: Arc::clone(&flag),
        batches: AtomicUsize::new(0),
    });
    let dict = Dictionary::from_backing(Arc::clone(&cancels) as Arc<dyn DiskTermSource>);
    for q in [
        // The rows of a step, and the objects of a predicate.
        "SELECT * WHERE { ?i ?p ?y . ?i ?q ?t FILTER(CONTAINS(?t, \"title 7\") && ?y != ?t) }",
        "SELECT * WHERE { ?i ?p ?t FILTER(CONTAINS(?t, \"title 7\")) }",
    ] {
        flag.store(false, Ordering::Relaxed);
        cancels.batches.store(0, Ordering::Relaxed);
        let ev = Evaluator::new(&dict, &store).with_cancel(Arc::clone(&flag));
        assert!(ev.evaluate(&parse(q).unwrap()).is_err(), "{q}");
        assert_eq!(cancels.batches.load(Ordering::Relaxed), 1, "{q}");
    }
}
