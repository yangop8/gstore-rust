//! Micro benchmark: aggregate queries — `COUNT(*)`, `COUNT(?v)`,
//! `COUNT(DISTINCT ?v)`, `GROUP BY` with `ORDER BY … LIMIT`, and a large
//! `ORDER BY … LIMIT` — over a synthetic film dataset (titles with a title,
//! a year, genres, votes and a Zipf-like cast; people with a name).
//!
//! ```text
//! cargo run --release --example agg_bench [scale] [runs]
//! ```
//!
//! `scale` (default 1: about 4.3 million triples) multiplies the dataset
//! sizes; `runs` (default 3) is how often each query runs per setting (the
//! best time is printed). Each query runs with every Top-K optimization off
//! ([`TopKOptions::NONE`]: no streamed `COUNT(*)`, no store count, no group
//! heap) and with the defaults; the rows are checked to be identical, in
//! order.

use std::time::{Duration, Instant};

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::TopKOptions;
use gstore::query::{Evaluator, QueryResult};
use gstore::store::TripleStore;

const EX: &str = "http://ex/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// The number of genres (a title has one to three).
const GENRES: u64 = 28;

/// SplitMix64: a small deterministic PRNG.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn iri(local: &str) -> Term {
    Term::iri(format!("{EX}{local}"))
}

fn typed(v: String, dt: &str) -> Term {
    Term::typed_literal(v, format!("{XSD}{dt}"))
}

struct Data {
    dict: Dictionary,
    store: TripleStore,
}

/// `titles` titles and `people` people; each title has 0–9 cast members
/// drawn so that a few people have many credits.
fn films(titles: u64, people: u64) -> Data {
    let mut rng = Rng(42);
    let mut dict = Dictionary::new();
    let mut ids = Vec::new();
    let preds: Vec<u32> = [
        "primaryTitle",
        "startYear",
        "genre",
        "numVotes",
        "averageRating",
        "actor",
        "director",
        "name",
    ]
    .iter()
    .map(|p| dict.intern_predicate(&iri(p).dict_key()))
    .collect();
    let mut add = |dict: &mut Dictionary, s: &Term, p: usize, o: &Term| {
        ids.push(IdTriple::new(
            dict.intern_term(s),
            preds[p],
            dict.intern_term(o),
        ));
    };
    for i in 0..people {
        let who = iri(&format!("person{i}"));
        add(
            &mut dict,
            &who,
            7,
            &Term::plain_literal(format!("Person {i}")),
        );
    }
    for i in 0..titles {
        let t = iri(&format!("title{i}"));
        add(
            &mut dict,
            &t,
            0,
            &Term::plain_literal(format!("Title {}", i % (titles / 2))),
        );
        let year = 1900 + rng.below(126);
        add(&mut dict, &t, 1, &typed(year.to_string(), "integer"));
        for _ in 0..1 + rng.below(3) {
            let g = format!("Genre {}", rng.below(GENRES));
            add(&mut dict, &t, 2, &Term::plain_literal(g));
        }
        if rng.below(10) < 3 {
            let spread = 1 + rng.below(2_000_000);
            let votes = 5 + rng.below(spread);
            add(&mut dict, &t, 3, &typed(votes.to_string(), "integer"));
            let rating = format!("{}.{}", 1 + rng.below(9), rng.below(10));
            add(&mut dict, &t, 4, &typed(rating, "decimal"));
        }
        for _ in 0..rng.below(10) {
            // Skewed: the square of a uniform draw favours low ids.
            let r = rng.below(people);
            let who = r * r / people;
            add(&mut dict, &t, 5, &iri(&format!("person{who}")));
        }
        if rng.below(4) == 0 {
            let who = rng.below(people);
            add(&mut dict, &t, 6, &iri(&format!("person{who}")));
        }
    }
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    Data { dict, store }
}

fn run(data: &Data, q: &str, opts: TopKOptions) -> (QueryResult, Duration) {
    let query = parse(q).expect("query parses");
    let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(opts);
    let start = Instant::now();
    let r = ev.evaluate(&query).expect("query runs");
    (r, start.elapsed())
}

fn best(data: &Data, q: &str, opts: TopKOptions, runs: usize) -> (QueryResult, Duration) {
    let (r, mut t) = run(data, q, opts);
    for _ in 1..runs {
        t = t.min(run(data, q, opts).1);
    }
    (r, t)
}

fn bench(name: &str, data: &Data, q: &str, runs: usize) {
    let (full, full_t) = best(data, q, TopKOptions::NONE, runs);
    let (all, all_t) = best(data, q, TopKOptions::ALL, runs);
    assert_eq!(all, full, "{name}: optimized result differs");
    let rows = match &all {
        QueryResult::Select(rs) => rs.rows.len(),
        _ => 0,
    };
    println!("{name:<34} none {full_t:>10.2?}  default {all_t:>10.2?}  rows {rows}");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let scale: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let runs: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(3);
    let start = Instant::now();
    let data = films(400_000 * scale, 600_000 * scale);
    println!(
        "{} triples, built in {:.1?}",
        data.store.triple_count(),
        start.elapsed()
    );
    let p = "PREFIX : <http://ex/> ";
    let queries = [
        (
            "COUNT(*) one predicate",
            "SELECT (COUNT(*) AS ?c) WHERE { ?m :genre ?g }",
        ),
        (
            "COUNT(*) all triples",
            "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }",
        ),
        (
            "COUNT(*) join (streamed)",
            "SELECT (COUNT(*) AS ?c) WHERE { ?m :actor ?a . ?a :name ?n }",
        ),
        (
            "COUNT(*) OPTIONAL (streamed)",
            "SELECT (COUNT(*) AS ?c) WHERE { ?m :director ?d OPTIONAL { ?m :averageRating ?r } }",
        ),
        (
            "COUNT(?m) one group",
            "SELECT (COUNT(?m) AS ?c) WHERE { ?m :actor ?a }",
        ),
        (
            "COUNT(DISTINCT ?a)",
            "SELECT (COUNT(DISTINCT ?a) AS ?c) WHERE { ?m :actor ?a }",
        ),
        (
            "genre histogram",
            "SELECT ?g (COUNT(?m) AS ?n) WHERE { ?m :genre ?g } GROUP BY ?g \
             ORDER BY DESC(?n) ?g",
        ),
        (
            "GROUP BY LIMIT > groups",
            "SELECT ?g (COUNT(?m) AS ?n) WHERE { ?m :genre ?g } GROUP BY ?g \
             ORDER BY DESC(?n) LIMIT 100",
        ),
        (
            "top-10 actors",
            "SELECT ?a (COUNT(?m) AS ?n) WHERE { ?m :actor ?a } GROUP BY ?a \
             ORDER BY DESC(?n) ?a LIMIT 10",
        ),
        (
            "top-10 actors with name",
            "SELECT ?a ?name (COUNT(?m) AS ?n) WHERE { ?m :actor ?a . ?a :name ?name } \
             GROUP BY ?a ?name ORDER BY DESC(?n) ?a LIMIT 10",
        ),
        (
            "all actors sorted",
            "SELECT ?a (COUNT(?m) AS ?n) WHERE { ?m :actor ?a } GROUP BY ?a \
             ORDER BY DESC(?n) ?a",
        ),
        (
            "top-100 voted titles",
            "SELECT ?m ?t ?v WHERE { ?m :numVotes ?v ; :primaryTitle ?t } \
             ORDER BY DESC(?v) ?t LIMIT 100",
        ),
        (
            "titles sorted by year, title",
            "SELECT ?m ?y ?t WHERE { ?m :startYear ?y ; :primaryTitle ?t } ORDER BY ?y ?t",
        ),
    ];
    for (name, q) in queries {
        bench(name, &data, &format!("{p}{q}"), runs);
    }
}
