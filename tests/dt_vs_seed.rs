//! Data test (vs-seed): `VsPolicy::Auto` declines the VS-tree seeds that
//! cannot pay off (`gstore::query::vs_policy`, "declined").
//!
//! - Triggers (they fail with the declines removed): a variable of one
//!   pattern is neither walked (in-memory tree) nor listed (out-of-core
//!   tree); a seed the store bounds above `SEED_LIMIT` is not walked, one
//!   bounded at it is; above it an out-of-core tree lists it only where the
//!   listing pays off, inside `ASK` / `EXISTS` too.
//! - The battery: kit-shaped queries over a synthetic film graph (variable
//!   stars, anchored stars, OPTIONAL, UNION, FILTER, FILTER EXISTS, ASK,
//!   COUNT, GROUP BY, LIMIT / OFFSET, ORDER BY), adversarial shapes around
//!   the declined variables (nested OPTIONALs, UNION branches without the
//!   variable, VALUES / BIND terms, a literal spelled as an IRI, mixed and
//!   shared predicate variables, repeated patterns, empty joins, ORDER BY
//!   ties, BGPs the greedy planner plans) plus random BGPs, on every layout
//!   a VS-tree serves — in memory, on disk in Stream and in Materialize
//!   mode, RocksDB (feature `rocksdb`) — and again inside an open
//!   transaction that deleted triples (the trees then hold stale bits) and
//!   then inserted new entities, under `Tree`, `Auto`, `Auto` declining
//!   every seed (seed limit 0) and `Off`, each with the streaming executor
//!   on and off (`TopKOptions::ALL` / `NONE`):
//!   - every answer equals an oracle's (a database built afresh from the
//!     surviving triples, `Off`), with `ORDER BY` in order; a `LIMIT`
//!     without `ORDER BY` is a slice of the right size of the full answer;
//!   - the two executors return the same rows in the same order;
//!   - `Auto` returns `Tree`'s rows in `Tree`'s order (this graph is far
//!     below the seed limit, so only one-pattern seeds are declined, which
//!     never change a plan) — except on an out-of-core tree with stale bits,
//!     where `Auto` tests the current store (answers compared);
//!   - documented deviations hold under every policy: a labelled blank node
//!     in a pattern names a stored node (none here: no row), and a `FROM`
//!     clause is skipped (the default graph's answer).
//!
//! Policies are switched per thread with `scoped_vs_policy`, the seed limit
//! with `vs_policy::scoped_seed_limit`; the query cache is bypassed by a
//! unique comment per statement.

use std::fs;
use std::path::{Path, PathBuf};

use gstore::query::engine::TopKOptions;
use gstore::query::vs_policy::{scoped_seed_limit, SEED_LIMIT};
use gstore::query::{reset_vs_stats, scoped_vs_policy, vs_stats, VsPolicy, VsStats};
use gstore::{Database, DiskQueryMode, OpenOptions, QueryResult};

/// A temporary directory, removed on drop (also when an assertion fails).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let d =
            std::env::temp_dir().join(format!("gstore_dt_vs_seed_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// xorshift64*: deterministic test data.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

const NS: &str = "http://ex/o/";
const PERSONS: usize = 160;
const FILMS: usize = 120;
const GENRES: usize = 6;

fn person(i: usize) -> String {
    format!("<http://ex/person/{i}>")
}
fn film(i: usize) -> String {
    format!("<http://ex/film/{i}>")
}
fn pred(name: &str) -> String {
    format!("<{NS}{name}>")
}
fn int(v: usize) -> String {
    format!("\"{v}\"^^<http://www.w3.org/2001/XMLSchema#integer>")
}

/// A synthetic film graph in the shape of the IMDb kit's (persons with a
/// name, birth / death years, the films they are known for and `knows`
/// edges; films with a title, a year, genres, a rating, a director and
/// actors), as N-Triples lines.
fn film_graph() -> Vec<String> {
    let mut rng = Rng(0xf11e);
    let mut out = Vec::new();
    for i in 0..PERSONS {
        let p = person(i);
        out.push(format!("{p} {} \"Person {i}\" .", pred("name")));
        if rng.chance(80) {
            out.push(format!(
                "{p} {} {} .",
                pred("birthYear"),
                int(1900 + rng.below(90))
            ));
        }
        if rng.chance(25) {
            out.push(format!(
                "{p} {} {} .",
                pred("deathYear"),
                int(1950 + rng.below(70))
            ));
        }
        for _ in 0..1 + rng.below(3) {
            out.push(format!(
                "{p} {} {} .",
                pred("knownFor"),
                film(rng.below(FILMS))
            ));
        }
        for _ in 0..rng.below(3) {
            out.push(format!(
                "{p} {} {} .",
                pred("knows"),
                person(rng.below(PERSONS))
            ));
        }
    }
    for i in 0..FILMS {
        let f = film(i);
        out.push(format!("{f} {} \"Film {i}\" .", pred("title")));
        out.push(format!(
            "{f} {} {} .",
            pred("startYear"),
            int(1980 + rng.below(20))
        ));
        for _ in 0..1 + rng.below(2) {
            out.push(format!(
                "{f} {} \"G{}\" .",
                pred("genre"),
                rng.below(GENRES)
            ));
        }
        if rng.chance(70) {
            out.push(format!(
                "{f} {} {} .",
                pred("averageRating"),
                int(1 + rng.below(9))
            ));
        }
        out.push(format!(
            "{f} {} {} .",
            pred("director"),
            person(rng.below(PERSONS / 4))
        ));
        for _ in 0..2 + rng.below(4) {
            out.push(format!(
                "{f} {} {} .",
                pred("actor"),
                person(rng.below(PERSONS))
            ));
        }
    }
    // Three predicates are nodes too (a `label` each), so a variable can be
    // bound in predicate position and as a subject (a mixed variable); one
    // person's nickname is spelled as another person's IRI (a literal and
    // an IRI with the same lexical form).
    for name in ["knows", "director", "actor"] {
        out.push(format!("{} {} \"{name}\" .", pred(name), pred("label")));
    }
    out.push(format!(
        "{} {} \"http://ex/person/1\" .",
        person(PERSONS - 1),
        pred("nick")
    ));
    out.sort();
    out.dedup();
    out
}

/// Adversarial shapes around the variables `Auto` declines (review
/// vs-seed round 2): nested and not-well-designed OPTIONALs, UNION branches
/// that leave the variable unbound, VALUES / BIND terms (some not in the
/// dictionary), a literal spelled as an IRI, MINUS, EXISTS inside OPTIONAL,
/// a sub-SELECT, repeated patterns, empty joins of two populations (the
/// *declined (large)* shape), mixed and shared predicate variables, ORDER
/// BY ties under LIMIT, DISTINCT / OFFSET, and two BGPs the greedy planner
/// plans (a query of more than 64 variables, a BGP of 15 patterns).
fn adversarial_queries() -> Vec<(String, bool, Option<usize>)> {
    let q = |body: &str| format!("PREFIX o: <{NS}> {body}");
    let wide: Vec<String> = (0..65).map(|i| format!("?w{i}")).collect();
    let ones = vec!["1"; wide.len()].join(" ");
    vec![
        (
            q(
                "SELECT ?p ?n ?m ?d ?y WHERE { ?p o:name ?n OPTIONAL { ?p o:knownFor ?m \
               OPTIONAL { ?m o:director ?d . ?d o:deathYear ?y } } }",
            ),
            false,
            None,
        ),
        (
            q(
                "SELECT * WHERE { ?p o:deathYear ?d OPTIONAL { ?q o:knows ?r \
               OPTIONAL { ?p o:knows ?r } } }",
            ),
            false,
            None,
        ),
        (
            q(
                "SELECT * WHERE { { ?p o:deathYear ?d } UNION { ?m o:genre \"G1\" } \
               OPTIONAL { ?p o:knows ?q . ?q o:knownFor ?k } }",
            ),
            false,
            None,
        ),
        (
            q(
                "SELECT * WHERE { VALUES ?p { <http://ex/person/1> <http://ex/person/2> \
               <http://ex/nobody> \"Person 3\" 42 } ?p o:knownFor ?m . ?m o:genre ?g }",
            ),
            false,
            None,
        ),
        (
            q("SELECT * WHERE { ?m o:startYear ?y \
               BIND(IRI(CONCAT(\"http://ex/person/\", STR(?y - 1980))) AS ?p) \
               ?p o:knownFor ?m2 . ?m2 o:director ?d }"),
            false,
            None,
        ),
        (
            q(
                "SELECT ?x ?y WHERE { ?x o:nick ?l . ?y o:name ?n ; o:knownFor ?m \
               FILTER(STR(?y) = ?l) }",
            ),
            false,
            None,
        ),
        (
            q("SELECT * WHERE { ?x o:nick ?v . ?v o:name ?n }"),
            false,
            None,
        ),
        (
            q("SELECT ?p ?n WHERE { ?p o:name ?n MINUS { ?p o:deathYear ?d ; o:knownFor ?m } }"),
            false,
            None,
        ),
        (
            q(
                "SELECT ?p ?m WHERE { ?p o:name ?n OPTIONAL { ?p o:knownFor ?m \
               FILTER EXISTS { ?m o:director ?d . ?d o:deathYear ?y } } }",
            ),
            false,
            None,
        ),
        (
            q(
                "SELECT ?p ?c WHERE { ?p o:deathYear ?dy { SELECT ?p (COUNT(?m) AS ?c) \
               WHERE { ?p o:knownFor ?m . ?m o:genre ?g } GROUP BY ?p } }",
            ),
            false,
            None,
        ),
        (
            q("SELECT ?p ?m WHERE { ?p o:knownFor ?m . ?p o:knownFor ?m . ?m o:director ?d }"),
            false,
            None,
        ),
        (
            q("SELECT ?p WHERE { ?p o:knownFor ?m . ?p o:knownFor ?m2 . ?p o:deathYear ?d }"),
            false,
            None,
        ),
        (
            q("SELECT * WHERE { ?x o:deathYear ?d . ?x o:title ?t }"),
            false,
            None,
        ),
        (
            q("ASK { ?x o:name ?n . ?x o:averageRating ?r }"),
            true,
            None,
        ),
        (
            q("SELECT ?r ?l ?a ?b WHERE { ?r o:label ?l . ?a ?r ?b . ?b o:deathYear ?y }"),
            false,
            None,
        ),
        (
            q("SELECT * WHERE { ?a ?r ?b . ?b ?r ?c . ?c o:deathYear ?y }"),
            false,
            None,
        ),
        (
            q("SELECT ?p ?m WHERE { ?p o:knownFor ?m . ?m o:startYear ?y } ORDER BY ?y LIMIT 10"),
            false,
            Some(10),
        ),
        (
            q(
                "SELECT DISTINCT ?d WHERE { ?m o:director ?d . ?d o:knownFor ?k . ?k o:genre ?g } \
               ORDER BY ?d LIMIT 5 OFFSET 2",
            ),
            true,
            None,
        ),
        (
            q("SELECT * WHERE { ?p o:knows ?q . ?q o:deathYear ?d } LIMIT 1000 OFFSET 3"),
            false,
            Some(1000),
        ),
        (
            q("SELECT * WHERE { ?p o:deathYear ?d OPTIONAL { ?p o:knownFor ?m } } LIMIT 6"),
            false,
            Some(6),
        ),
        (
            q(
                "SELECT * WHERE { ?p o:knownFor ?m OPTIONAL { ?p o:deathYear ?d } \
               FILTER(!BOUND(?d) || ?d > 1990) }",
            ),
            false,
            None,
        ),
        (
            q(
                "SELECT ?d (COUNT(*) AS ?c) WHERE { ?m o:director ?d . ?m o:actor ?a . \
               ?a o:deathYear ?y } GROUP BY ?d HAVING (COUNT(*) > 1) ORDER BY ?d",
            ),
            true,
            None,
        ),
        (
            q("ASK { ?p o:name ?n FILTER NOT EXISTS { ?p o:knownFor ?m } }"),
            true,
            None,
        ),
        (
            q(&format!(
                "SELECT ?p ?m ?d ?k WHERE {{ VALUES ({}) {{ ({ones}) }} \
                 ?p o:knownFor ?m . ?m o:director ?d . ?d o:knows ?k }}",
                wide.join(" ")
            )),
            false,
            None,
        ),
        (
            q(
                "SELECT * WHERE { ?m o:title ?t . ?m o:startYear ?y . ?m o:director ?d . \
               ?d o:name ?dn . ?m o:actor ?a . ?a o:name ?an . ?m o:averageRating ?r . \
               ?m o:genre ?g . ?d o:birthYear ?db . ?a o:birthYear ?ab . \
               ?other o:director ?d . ?other o:title ?ot . ?other o:startYear ?oy . \
               ?a o:knownFor ?ak . ?ak o:title ?akt }",
            ),
            false,
            None,
        ),
    ]
}

/// The battery's fixed queries (kit shapes), each with whether its order is
/// total (then compared in order everywhere) and its `LIMIT` when it has
/// one without `ORDER BY` (then any slice of that size of the full answer).
fn fixed_queries() -> Vec<(String, bool, Option<usize>)> {
    let q = |body: &str| format!("PREFIX o: <{NS}> {body}");
    vec![
        (
            q("SELECT ?p ?d ?m WHERE { ?p o:deathYear ?d ; o:knownFor ?m . ?m o:genre \"G1\" }"),
            false,
            None,
        ),
        (
            q("SELECT ?p ?d ?m WHERE { ?p o:deathYear ?d ; o:knownFor ?m . ?m o:genre \"G1\" } LIMIT 5"),
            false,
            Some(5),
        ),
        (
            q("SELECT ?p ?b ?d WHERE { ?p o:birthYear ?b ; o:deathYear ?d ; o:knownFor ?m . \
               ?m o:genre \"G2\" } LIMIT 3"),
            false,
            Some(3),
        ),
        (q("SELECT (COUNT(*) AS ?c) WHERE { ?x o:name ?n . ?x o:title ?t }"), true, None),
        (q("SELECT (COUNT(*) AS ?c) WHERE { ?x o:deathYear ?d . ?x o:knownFor ?m }"), true, None),
        (
            q("SELECT ?m ?t ?y ?r WHERE { ?m o:actor <http://ex/person/7> ; o:title ?t . \
               OPTIONAL { ?m o:startYear ?y } OPTIONAL { ?m o:averageRating ?r } } ORDER BY ?y ?t ?m"),
            true,
            None,
        ),
        (
            q("SELECT DISTINCT ?co ?n WHERE { ?m o:actor <http://ex/person/3> . \
               { ?m o:actor ?co } UNION { ?m o:director ?co } ?co o:name ?n }"),
            false,
            None,
        ),
        (
            q("SELECT ?m ?t ?r WHERE { ?m o:startYear ?y ; o:averageRating ?r ; o:title ?t \
               FILTER(?y >= 1990 && ?r >= 5) }"),
            false,
            None,
        ),
        (q("SELECT ?p WHERE { ?m o:director ?p . ?m o:actor ?p }"), false, None),
        (
            q("SELECT ?a ?n WHERE { ?m o:director <http://ex/person/5> ; o:actor ?a . ?a o:name ?n }"),
            false,
            None,
        ),
        (
            q("SELECT ?a ?dy WHERE { ?m o:director ?d ; o:actor ?a . ?d o:name \"Person 2\" \
               OPTIONAL { ?a o:deathYear ?dy } }"),
            false,
            None,
        ),
        (
            q("ASK { ?p o:deathYear ?d ; o:knownFor ?m . ?m o:genre \"G3\" }"),
            true,
            None,
        ),
        (
            q("SELECT ?p WHERE { ?p o:name ?n FILTER EXISTS { ?p o:knownFor ?m . \
               ?m o:averageRating ?r } } ORDER BY ?p LIMIT 10"),
            true,
            None,
        ),
        (
            q("SELECT ?p WHERE { ?p o:name ?n FILTER NOT EXISTS { ?p o:knownFor ?m . \
               ?m o:director ?p } } LIMIT 4"),
            false,
            Some(4),
        ),
        (q("SELECT * WHERE { ?p o:knows ?q . ?q o:knows ?r . ?r o:knows ?p }"), false, None),
        (q("SELECT ?x WHERE { ?x o:knows ?x }"), false, None),
        (
            q("SELECT ?g (COUNT(?m) AS ?c) WHERE { ?m o:genre ?g ; o:director ?d . \
               ?d o:birthYear ?by } GROUP BY ?g ORDER BY ?g"),
            true,
            None,
        ),
        (
            q("SELECT * WHERE { ?p o:knownFor ?m . ?m o:director ?d . ?d o:knownFor ?m2 } \
               LIMIT 7 OFFSET 2"),
            false,
            Some(7),
        ),
        (
            q("SELECT ?p ?x WHERE { ?p o:deathYear ?d ; ?x ?y . ?y o:genre \"G0\" }"),
            false,
            None,
        ),
        (
            q("SELECT ?m ?t WHERE { ?m o:title ?t ; o:startYear ?y ; o:genre ?g } \
               ORDER BY DESC(?y) ?m LIMIT 5"),
            true,
            None,
        ),
    ]
}

/// Random BGPs over the film graph's predicates, mostly between variables.
fn random_queries(seed: u64, n: usize) -> Vec<(String, bool, Option<usize>)> {
    let preds = [
        "name",
        "birthYear",
        "deathYear",
        "knownFor",
        "knows",
        "title",
        "startYear",
        "genre",
        "averageRating",
        "director",
        "actor",
    ];
    let mut rng = Rng(seed);
    (0..n)
        .map(|_| {
            let var = |rng: &mut Rng| format!("?{}", ["a", "b", "c", "d", "e"][rng.below(5)]);
            let mut body = String::new();
            for _ in 0..1 + rng.below(4) {
                let s = if rng.chance(90) {
                    var(&mut rng)
                } else {
                    person(rng.below(PERSONS))
                };
                let p = pred(preds[rng.below(preds.len())]);
                let o = if rng.chance(80) {
                    var(&mut rng)
                } else {
                    film(rng.below(FILMS))
                };
                body.push_str(&format!("{s} {p} {o} . "));
            }
            (format!("SELECT * WHERE {{ {body}}}"), false, None)
        })
        .collect()
}

type Rows = Vec<Vec<Option<String>>>;

fn sorted(mut rows: Rows) -> Rows {
    rows.sort();
    rows
}

/// The answer of `q` as rows (an ASK as one row holding its boolean).
fn answer(db: &mut Database, q: &str) -> Rows {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match db.query(&format!("# dt_vs_seed {n}\n{q}")) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        Ok(QueryResult::Ask(b)) => vec![vec![Some(b.to_string())]],
        other => panic!("{q}: {other:?}"),
    }
}

/// How `Auto` is run: with the built-in seed limit, or declining every
/// seed the store does not bound by 0.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Run {
    Tree,
    Auto,
    AutoDeclineAll,
    Off,
}

/// The rows of `q` on `db` under `run` with the top-k `options`, and the
/// decisions taken.
fn run(db: &mut Database, q: &str, run: Run, options: TopKOptions) -> (Rows, VsStats) {
    let policy = match run {
        Run::Tree => VsPolicy::Tree,
        Run::Auto | Run::AutoDeclineAll => VsPolicy::Auto,
        Run::Off => VsPolicy::Off,
    };
    let _policy = scoped_vs_policy(policy);
    let _limit = scoped_seed_limit(if run == Run::AutoDeclineAll {
        0
    } else {
        SEED_LIMIT
    });
    let saved = db.topk_options();
    db.set_topk_options(options);
    reset_vs_stats();
    let rows = answer(db, q);
    let st = vs_stats();
    db.set_topk_options(saved);
    (rows, st)
}

/// A database of the battery and how its VS-tree is kept.
struct Layout {
    name: &'static str,
    db: Database,
    /// The tree is out of core (`vstree.kv`).
    disk: bool,
}

fn open_disk(dir: &Path, mode: DiskQueryMode) -> Database {
    let opts = OpenOptions::new()
        .with_disk_query_mode(mode)
        .with_vstree_on_open(true);
    Database::open_with(dir, &opts).unwrap()
}

/// Every layout a VS-tree serves, over the N-Triples `text`.
fn layouts(tmp: &TempDir, tag: &str, text: &str) -> Vec<Layout> {
    let nt = tmp.0.join(format!("{tag}.nt"));
    fs::write(&nt, text).unwrap();
    let mut mem = Database::build_from_str("mem", text).unwrap();
    if !mem.stats().index_valid {
        mem.rebuild_index();
    }
    let mut out = vec![Layout {
        name: "memory",
        db: mem,
        disk: false,
    }];
    for (name, mode) in [
        ("stream", DiskQueryMode::Stream),
        ("materialize", DiskQueryMode::Materialize),
    ] {
        let dir = tmp.0.join(format!("{tag}-{name}"));
        Database::build_disk(&dir, &[&nt]).unwrap();
        out.push(Layout {
            name,
            db: open_disk(&dir, mode),
            disk: true,
        });
    }
    #[cfg(feature = "rocksdb")]
    {
        let dir = tmp.0.join(format!("{tag}-rocks"));
        let mut db = Database::build_rocksdb_from_str("rocks", &dir, text).unwrap();
        if !db.stats().index_valid {
            db.rebuild_index();
        }
        out.push(Layout {
            name: "rocksdb",
            db,
            disk: false,
        });
    }
    for l in &out {
        assert!(l.db.stats().index_valid, "{}: a usable VS-tree", l.name);
    }
    out
}

/// The oracle's answers: a database built afresh from `lines`, `Off`, the
/// materializing executor.
fn oracle(lines: &[String], queries: &[(String, bool, Option<usize>)]) -> Vec<Rows> {
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut db = Database::build_from_str("oracle", &text).unwrap();
    queries
        .iter()
        .map(|(q, _, _)| run(&mut db, q, Run::Off, TopKOptions::NONE).0)
        .collect()
}

/// `got` is `want` — in order when the order is total; for a `LIMIT`
/// without `ORDER BY`, a slice of that size of the full answer `full`.
fn check_answer(
    got: &Rows,
    want: &Rows,
    full: &Rows,
    total: bool,
    limit: Option<usize>,
    what: &str,
) {
    if total {
        assert_eq!(got, want, "{what}");
    } else if let Some(limit) = limit {
        // As many rows as the oracle's slice (`LIMIT`, after any `OFFSET`).
        assert_eq!(got.len(), want.len(), "{what}");
        assert!(got.len() <= limit, "{what}");
        let mut pool = sorted(full.clone());
        for row in got {
            let at = pool
                .binary_search(row)
                .unwrap_or_else(|_| panic!("{what}: {row:?} not an answer"));
            pool.remove(at);
        }
    } else {
        assert_eq!(sorted(got.clone()), sorted(want.clone()), "{what}");
    }
}

/// Run the battery's checks on every layout. `stale`: the trees may hold
/// stale bits (deletes since they were built).
fn check_battery(
    layouts: &mut [Layout],
    queries: &[(String, bool, Option<usize>)],
    want: &[Rows],
    full: &[Rows],
    stale: bool,
    when: &str,
) -> VsStats {
    let mut decided = VsStats::default();
    for (((q, total, limit), want), full) in queries.iter().zip(want).zip(full) {
        for l in layouts.iter_mut() {
            let mut by_run = Vec::new();
            for r in [Run::Tree, Run::Auto, Run::AutoDeclineAll, Run::Off] {
                let what = format!("{} {when} {r:?}: {q}", l.name);
                let (all, st) = run(&mut l.db, q, r, TopKOptions::ALL);
                let (none, _) = run(&mut l.db, q, r, TopKOptions::NONE);
                // G2: both executors, the same rows in the same order.
                assert_eq!(all, none, "executors differ: {what}");
                check_answer(&all, want, full, *total, *limit, &what);
                if r == Run::Auto {
                    decided.declined_single += st.declined_single;
                    decided.declined_large += st.declined_large;
                    decided.seeded += st.seeded;
                    decided.listed += st.listed;
                }
                by_run.push(all);
            }
            // Auto with the built-in limit: Tree's rows in Tree's order
            // (unless an out-of-core tree is stale).
            if !(stale && l.disk) {
                assert_eq!(
                    by_run[1], by_run[0],
                    "{} {when}: Auto is not Tree: {q}",
                    l.name
                );
            }
        }
    }
    decided
}

#[test]
fn every_layout_and_policy_answers_the_battery_alike() {
    let tmp = TempDir::new("battery");
    let lines = film_graph();
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut layouts = layouts(&tmp, "battery", &text);
    let mut queries = fixed_queries();
    queries.extend(adversarial_queries());
    queries.extend(random_queries(77, 30));
    // The full answer of each query without its LIMIT (for the slices).
    let unlimited: Vec<(String, bool, Option<usize>)> = queries
        .iter()
        .map(|(q, t, l)| match l {
            Some(_) => {
                let cut = q.rfind("LIMIT").unwrap();
                (q[..cut].to_string(), *t, None)
            }
            None => (q.clone(), *t, *l),
        })
        .collect();
    let want = oracle(&lines, &queries);
    let full = oracle(&lines, &unlimited);
    // The adversarial shapes have answers to compare (all but the two
    // empty joins of a literal as a subject and of two disjoint
    // populations).
    let adversarial = adversarial_queries();
    let empty: Vec<&String> = adversarial
        .iter()
        .zip(oracle(&lines, &adversarial))
        .filter(|(_, rows)| rows.is_empty())
        .map(|((q, _, _), _)| q)
        .collect();
    assert_eq!(empty.len(), 2, "{empty:#?}");
    let decided = check_battery(&mut layouts, &queries, &want, &full, false, "fresh");
    assert!(decided.declined_single > 0, "{decided:?}");
    assert_eq!(
        decided.declined_large, 0,
        "this graph is far below the seed limit"
    );
    assert!(decided.seeded + decided.listed > 0, "{decided:?}");
    // Documented deviations, the same under every run: a labelled blank
    // node names a stored node (none: no row); FROM is skipped.
    let blank = format!("PREFIX o: <{NS}> SELECT * WHERE {{ _:b1 o:name ?n }}");
    let from = format!(
        "PREFIX o: <{NS}> SELECT ?n FROM <http://ex/g> WHERE {{ ?p o:name ?n ; o:deathYear ?d }}"
    );
    let plain = from.replace("FROM <http://ex/g> ", "");
    for l in &mut layouts {
        let deaths = run(&mut l.db, &plain, Run::Off, TopKOptions::NONE).0;
        assert!(!deaths.is_empty());
        for r in [Run::Tree, Run::Auto, Run::AutoDeclineAll, Run::Off] {
            for o in [TopKOptions::ALL, TopKOptions::NONE] {
                assert_eq!(run(&mut l.db, &blank, r, o).0.len(), 0, "{} {r:?}", l.name);
                let got = run(&mut l.db, &from, r, o).0;
                assert_eq!(sorted(got), sorted(deaths.clone()), "{} {r:?}", l.name);
            }
        }
    }

    // Inside a transaction that deleted a fifth of the triples (and every
    // triple of a few persons): the trees keep their stale bits.
    let mut rng = Rng(0xde1e7e);
    let dying: Vec<String> = (0..4).map(|_| person(rng.below(PERSONS))).collect();
    let (gone, kept): (Vec<String>, Vec<String>) = lines.iter().cloned().partition(|l| {
        dying
            .iter()
            .any(|p| l.starts_with(p.as_str()) || l.contains(&format!(" {p} ")))
            || rng.chance(20)
    });
    let want_txn = oracle(&kept, &queries);
    let full_txn = oracle(&kept, &unlimited);
    for l in &mut layouts {
        l.db.begin().unwrap();
        for chunk in gone.chunks(50) {
            l.db.query(&format!("DELETE DATA {{ {} }}", chunk.join("\n")))
                .unwrap();
        }
        assert!(
            l.db.stats().index_valid,
            "{}: deletes keep the tree",
            l.name
        );
    }
    check_battery(
        &mut layouts,
        &queries,
        &want_txn,
        &full_txn,
        true,
        "in a transaction",
    );
    // The same transaction then inserts new persons (new entities, with the
    // edges the declined and the seeded variables join on) and some of the
    // deleted triples again.
    let mut added: Vec<String> = Vec::new();
    for i in 0..12 {
        let p = person(PERSONS + i);
        added.push(format!("{p} {} \"Person {}\" .", pred("name"), PERSONS + i));
        added.push(format!("{p} {} {} .", pred("deathYear"), int(1990 + i)));
        added.push(format!(
            "{p} {} {} .",
            pred("knownFor"),
            film(rng.below(FILMS))
        ));
        added.push(format!(
            "{p} {} {} .",
            pred("knows"),
            person(rng.below(PERSONS))
        ));
        added.push(format!(
            "{} {} {p} .",
            film(rng.below(FILMS)),
            pred("actor")
        ));
    }
    added.extend(gone.iter().take(40).cloned());
    let mut after: Vec<String> = kept.iter().chain(&added).cloned().collect();
    after.sort();
    after.dedup();
    let want_ins = oracle(&after, &queries);
    let full_ins = oracle(&after, &unlimited);
    for l in &mut layouts {
        l.db.query(&format!("INSERT DATA {{ {} }}", added.join("\n")))
            .unwrap();
    }
    check_battery(
        &mut layouts,
        &queries,
        &want_ins,
        &full_ins,
        true,
        "in a transaction, after inserts",
    );
    for l in &mut layouts {
        l.db.rollback().unwrap();
    }
    check_battery(&mut layouts, &queries, &want, &full, true, "rolled back");
}

// ---- triggers ---------------------------------------------------------------

/// A variable of one pattern gets no seed under `Auto`: the in-memory tree
/// is walked once (for `?d`, of two patterns), the out-of-core tree's
/// posting lists are read once; `Tree` walks for both. Fails with the
/// one-pattern decline removed.
#[test]
fn auto_seeds_no_one_pattern_variable() {
    let tmp = TempDir::new("single");
    let text: String = film_graph().iter().map(|l| format!("{l}\n")).collect();
    let mut layouts = layouts(&tmp, "single", &text);
    // ?f: one pattern; ?d: two (the object of one, the subject of the other).
    let q = format!("PREFIX o: <{NS}> SELECT * WHERE {{ ?f o:director ?d . ?d o:deathYear ?y }}");
    for l in &mut layouts {
        let (tree_rows, st) = run(&mut l.db, &q, Run::Tree, TopKOptions::ALL);
        assert_eq!((st.seeded, st.listed), (2, 0), "{}", l.name);
        let (rows, st) = run(&mut l.db, &q, Run::Auto, TopKOptions::ALL);
        assert_eq!(rows, tree_rows, "{}", l.name);
        assert_eq!(st.seeded + st.listed, 1, "{}: one seed computed", l.name);
        let walks = if l.disk { 0 } else { 1 };
        assert_eq!(st.tree_reads(), walks, "{}", l.name);
    }
}

/// `SEED_LIMIT`'s value, as this file assumes it (see the next test).
const LIMIT: usize = 1 << 16;

/// A seed the store bounds above `SEED_LIMIT` is not walked from an
/// in-memory tree; one bounded at the limit is. `?x` of
/// `?x p ?a . ?x q ?b` is bounded by the distinct subjects of `q`
/// (`LIMIT`), of `?x p ?a . ?x r ?b` by those of `r` (`LIMIT + 1`). On an
/// out-of-core tree a seed above the limit is a listing, kept where its
/// price is within the BGP's cheapest start: `?x p ?a . ?x r ?b` has no
/// other start (listed), the same with `<s5> k ?a` (one triple) has one
/// (declined). The pattern of an `ASK` or `EXISTS` follows the same rule
/// (listed): two large populations that overlap (`p`, `r`: true) or not at
/// all (`p`, `z`: false, where a walk without the seed scans a whole
/// population before it knows). Fails with the large decline removed, or
/// with the listing rule removed or not applied inside `ASK` / `EXISTS`.
#[test]
fn auto_seeds_nothing_the_store_bounds_above_the_limit() {
    assert_eq!(LIMIT as u64, SEED_LIMIT);
    let tmp = TempDir::new("large");
    let mut text = String::with_capacity((LIMIT + 1) * 120);
    for i in 0..=LIMIT {
        let s = format!("<http://ex/s{i}>");
        text.push_str(&format!(
            "{s} <http://ex/p> \"v\" .\n{s} <http://ex/r> \"v\" .\n"
        ));
        if i > 0 {
            text.push_str(&format!("{s} <http://ex/q> \"v\" .\n"));
        }
        // A population as large as `p`'s that shares no subject with it.
        text.push_str(&format!("<http://ex/t{i}> <http://ex/z> \"v\" .\n"));
    }
    text.push_str("<http://ex/s5> <http://ex/k> \"v\" .\n");
    let nt = tmp.0.join("large.nt");
    fs::write(&nt, &text).unwrap();
    let mut mem = Database::build_from_str("large", &text).unwrap();
    if !mem.stats().index_valid {
        mem.rebuild_index();
    }
    let dir = tmp.0.join("large-stream");
    Database::build_disk(&dir, &[&nt]).unwrap();
    let stream = open_disk(&dir, DiskQueryMode::Stream);
    // (Without the FILTER the counts could come from the predicates' lists,
    // with no candidate set asked for.)
    let at = "SELECT (COUNT(*) AS ?n) WHERE { ?x <http://ex/p> ?a . ?x <http://ex/q> ?b \
              FILTER(BOUND(?x)) }";
    let above = "SELECT (COUNT(*) AS ?n) WHERE { ?x <http://ex/p> ?a . ?x <http://ex/r> ?b \
                 FILTER(BOUND(?x)) }";
    let anchored = "SELECT (COUNT(*) AS ?n) WHERE { ?x <http://ex/p> ?a . ?x <http://ex/r> ?b . \
                    <http://ex/s5> <http://ex/k> ?a }";
    // Existence checks over two populations above the limit: overlapping
    // (`p`, `r`) and disjoint (`p`, `z`); the outer pattern of the EXISTS
    // forms has no subject variable, so it decides nothing.
    let checks = [
        ("ASK { ?x <http://ex/p> ?a . ?x <http://ex/r> ?b }", "true"),
        ("ASK { ?x <http://ex/p> ?a . ?x <http://ex/z> ?b }", "false"),
        (
            "SELECT ?c WHERE { <http://ex/s5> <http://ex/k> ?c \
             FILTER EXISTS { ?x <http://ex/p> ?a . ?x <http://ex/r> ?b } }",
            "\"v\"",
        ),
        (
            "SELECT ?c WHERE { <http://ex/s5> <http://ex/k> ?c \
             FILTER EXISTS { ?x <http://ex/p> ?a . ?x <http://ex/z> ?b } }",
            "",
        ),
        (
            "SELECT ?c WHERE { <http://ex/s5> <http://ex/k> ?c \
             FILTER NOT EXISTS { ?x <http://ex/p> ?a . ?x <http://ex/z> ?b } }",
            "\"v\"",
        ),
    ];
    let count = |n: usize| {
        vec![vec![Some(format!(
            "\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        ))]]
    };
    for (name, mut db) in [("memory", mem), ("stream", stream)] {
        assert!(db.stats().index_valid, "{name}");
        let (rows, st) = run(&mut db, at, Run::Auto, TopKOptions::ALL);
        assert_eq!(rows, count(LIMIT), "{name}");
        assert_eq!(
            st.seeded + st.listed,
            1,
            "{name}: bounded at the limit, seeded"
        );
        let disk = name == "stream";
        for options in [TopKOptions::ALL, TopKOptions::NONE] {
            let (rows, st) = run(&mut db, above, Run::Auto, options);
            assert_eq!(rows, count(LIMIT + 1), "{name}");
            assert_eq!(
                (st.seeded + st.listed, st.declined_large),
                if disk { (1, 0) } else { (0, 1) },
                "{name}: bounded above the limit; listed from the store if out of core"
            );
            assert_eq!(st.tree_reads(), 0, "{name}");
            let (rows, st) = run(&mut db, anchored, Run::Auto, options);
            assert_eq!(rows, count(LIMIT + 1), "{name}");
            assert_eq!(
                (st.seeded + st.listed, st.declined_large),
                (0, 1),
                "{name}: an anchored start, declined"
            );
            for (q, want) in checks {
                let (rows, st) = run(&mut db, q, Run::Auto, options);
                let want: Rows = if want.is_empty() {
                    Vec::new()
                } else {
                    vec![vec![Some(want.to_string())]]
                };
                assert_eq!(rows, want, "{name}: {q}");
                assert_eq!(
                    (st.seeded + st.listed, st.declined_large),
                    if disk { (1, 0) } else { (0, 1) },
                    "{name}: an existence check, listed from the store if out of core: {q}"
                );
                assert_eq!(st.tree_reads(), 0, "{name}: {q}");
            }
        }
        let (rows, st) = run(&mut db, above, Run::Tree, TopKOptions::ALL);
        assert_eq!(rows, count(LIMIT + 1), "{name}");
        assert_eq!(st.seeded, 1, "{name}");
    }
}
