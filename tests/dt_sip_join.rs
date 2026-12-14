//! Data test: sideways information passing (`src/query/sip.rs`).
//!
//! An OPTIONAL's right side and a group's exactly counted conjuncts are
//! evaluated restricted to the values the solutions before them bind. That
//! must never change a result: the same rows, in the same order (no
//! `ORDER BY` needed), as without it. Every query here runs with sideways
//! information passing off ([`SipMode::Off`], the reference), where it pays
//! ([`SipMode::Auto`]) and wherever it applies ([`SipMode::Always`]), each
//! by the materializing evaluator and by the streaming executor (every
//! SELECT streamed), without and with a VS-tree — and all runs must give
//! the reference's rows in the reference's order.
//!
//! The randomized tests generate small datasets and nested queries over
//! them (the second one also with mixed variables, VALUES rows with UNDEF
//! and sub-SELECTs with LIMIT); the adversarial test runs hand-written
//! shapes over a crafted dataset (not-well-designed nested OPTIONALs, UNION
//! branches without the key, literal / IRI / computed / graph-name keys,
//! duplicate and partly unbound left solutions, tied counts, EXISTS and
//! sub-SELECTs, ORDER BY ties, OFFSET). The work the restriction saves is
//! checked in `tests/dt_sip_join_work.rs`, the storage layouts in
//! `tests/dt_sip_join_layouts.rs`.

use std::collections::BTreeMap;

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, sip_mode_on_this_thread, SipMode, TopKOptions,
};
use gstore::query::{Evaluator, QueryResult, VsPolicy};
use gstore::signature::{EdgeDir, Signature, VsTree};
use gstore::store::TripleStore;

const EX: &str = "http://ex/";
const PREFIX: &str = "PREFIX : <http://ex/> ";

// ---- data ----------------------------------------------------------------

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
}

fn iri(local: &str) -> Term {
    Term::iri(format!("{EX}{local}"))
}

fn lit(s: &str) -> Term {
    Term::plain_literal(s)
}

/// A triple of terms.
type T3 = (Term, Term, Term);

/// A dataset (default graph plus named graphs, in id space) and the
/// VS-tree of its default graph.
struct Data {
    dict: Dictionary,
    store: TripleStore,
    named: BTreeMap<u32, TripleStore>,
    tree: VsTree,
}

/// How a query is run.
#[derive(Debug, Clone, Copy)]
struct Run {
    sip: SipMode,
    /// The streaming executor (every SELECT streamed), else the
    /// materializing evaluator.
    streaming: bool,
    /// With the dataset's VS-tree, under this policy.
    tree: Option<VsPolicy>,
}

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

impl Data {
    fn new(default: &[T3], named: &[(Term, Vec<T3>)]) -> Data {
        let mut dict = Dictionary::new();
        let ids = |dict: &mut Dictionary, triples: &[T3]| -> Vec<IdTriple> {
            triples
                .iter()
                .map(|(s, p, o)| {
                    IdTriple::new(
                        dict.intern_term(s),
                        dict.intern_predicate(&p.dict_key()),
                        dict.intern_term(o),
                    )
                })
                .collect()
        };
        let mut store = TripleStore::new();
        store.bulk_load(ids(&mut dict, default));
        let mut graphs = BTreeMap::new();
        for (g, triples) in named {
            let gid = dict.intern_term(g);
            let mut gs = TripleStore::new();
            gs.bulk_load(ids(&mut dict, triples));
            graphs.insert(gid, gs);
        }
        let mut entries = Vec::new();
        store.for_each_entity_adjacency(|e, outgoing, incoming| {
            let mut sig = Signature::new();
            for &(p, o) in outgoing {
                sig.encode_edge(p, o, EdgeDir::Out);
            }
            for &(p, s) in incoming {
                sig.encode_edge(p, s, EdgeDir::In);
            }
            entries.push((e, sig));
        });
        Data {
            dict,
            store,
            named: graphs,
            tree: VsTree::build(entries),
        }
    }

    /// Evaluate `q` as `how` says: its result, errors as text.
    fn run(&self, q: &str, how: Run) -> Result<QueryResult, String> {
        let query = parse(q).map_err(|e| format!("parse: {e}"))?;
        let _sip = sip_mode_on_this_thread(how.sip);
        let _unforce = Unforce;
        force_streaming_on_this_thread(how.streaming);
        let options = if how.streaming {
            TopKOptions::ALL
        } else {
            TopKOptions::NONE
        };
        let ev = match how.tree {
            Some(policy) => {
                Evaluator::with_vstree(&self.dict, &self.store, &self.tree).with_vs_policy(policy)
            }
            None => Evaluator::new(&self.dict, &self.store),
        };
        let ev = ev.with_named(&self.named).with_topk_options(options);
        ev.evaluate(&query).map_err(|e| e.to_string())
    }

    /// Run `q` every way (see the module docs); each run must give the
    /// reference's result, rows in order. Returns whether the query parsed.
    fn check(&self, q: &str, tree: VsPolicy) -> bool {
        if parse(q).is_err() {
            return false;
        }
        for tree in [None, Some(tree)] {
            let reference = self.run(
                q,
                Run {
                    sip: SipMode::Off,
                    streaming: false,
                    tree,
                },
            );
            for sip in [SipMode::Off, SipMode::Auto, SipMode::Always] {
                for streaming in [false, true] {
                    let how = Run {
                        sip,
                        streaming,
                        tree,
                    };
                    let got = self.run(q, how);
                    assert_eq!(
                        got, reference,
                        "{how:?} differs from the full evaluation:\n{q}"
                    );
                }
            }
        }
        true
    }
}

// ---- randomized ------------------------------------------------------------

/// A random graph over `n` entities: links over five predicates (`:p4`
/// with many triples, so that restricting it pays), names, literal values
/// shared between entities, and a few entities with no links at all.
fn random_triples(rng: &mut Rng, n: usize) -> Vec<T3> {
    let e = |i: usize| iri(&format!("e{i}"));
    let mut t = Vec::new();
    for _ in 0..(3 * n) {
        let p = format!("p{}", rng.below(4));
        t.push((e(rng.below(n)), iri(&p), e(rng.below(n))));
    }
    for _ in 0..(5 * n) {
        t.push((e(rng.below(n)), iri("p4"), e(rng.below(n))));
    }
    for i in 0..n {
        if rng.chance(60) {
            t.push((
                e(i),
                iri("name"),
                lit(&format!("n{}", rng.below(n / 2 + 1))),
            ));
        }
        if rng.chance(30) {
            // A literal several entities share: a literal join key.
            t.push((e(i), iri("tag"), lit(&format!("t{}", rng.below(3)))));
        }
        if rng.chance(15) {
            // The graph names occur as nodes too.
            t.push((e(i), iri("in"), iri(&format!("g{}", rng.below(2)))));
        }
    }
    t.push((iri("g0"), iri("p0"), e(0)));
    t
}

fn random_data(rng: &mut Rng, n: usize) -> Data {
    let default = random_triples(rng, n);
    let named = vec![
        (iri("g0"), random_triples(rng, n / 2 + 1)),
        (iri("g1"), random_triples(rng, n / 2 + 1)),
    ];
    Data::new(&default, &named)
}

/// A random variable of a small pool (so that groups share variables).
fn var(rng: &mut Rng) -> String {
    format!("?{}", ["a", "b", "c", "d", "e"][rng.below(5)])
}

/// A random triple pattern: mostly `?x :pK ?y`, sometimes with a constant
/// end, a predicate variable or all three variables. `wide`: sometimes a
/// predicate variable of the shared pool, which other patterns use as a
/// subject or object (a mixed variable).
fn triple(rng: &mut Rng, n: usize, wide: bool) -> String {
    if wide && rng.chance(20) {
        return format!(
            "{} {} {}",
            var(rng),
            ["?a", "?b", "?p"][rng.below(3)],
            var(rng)
        );
    }
    let p = format!(":p{}", rng.below(5));
    match rng.below(12) {
        0 => format!("{} {p} :e{}", var(rng), rng.below(n)),
        1 => format!(":e{} {p} {}", rng.below(n), var(rng)),
        2 => format!("{} ?p {}", var(rng), var(rng)),
        3 => format!("{} :name {}", var(rng), var(rng)),
        4 => format!("{} :tag {}", var(rng), var(rng)),
        5 => "?a ?p ?o".to_string(),
        _ => format!("{} {p} {}", var(rng), var(rng)),
    }
}

/// A random group of one to three elements, nested up to `depth`. `wide`:
/// also mixed variables (see [`triple`]), VALUES rows with UNDEF and
/// sub-SELECTs with LIMIT.
fn group(rng: &mut Rng, n: usize, depth: usize, wide: bool) -> String {
    let mut parts = Vec::new();
    for _ in 0..(1 + rng.below(3)) {
        let pick = match (depth, wide) {
            (0, _) => 0,
            (_, false) => rng.below(14),
            (_, true) => rng.below(16),
        };
        let part = match pick {
            0..=3 => {
                let mut tps = vec![triple(rng, n, wide)];
                if rng.chance(30) {
                    tps.push(triple(rng, n, wide));
                }
                format!("{} .", tps.join(" . "))
            }
            4..=6 => format!("OPTIONAL {{ {} }}", group(rng, n, depth - 1, wide)),
            7 => format!(
                "{{ {} }} UNION {{ {} }}",
                group(rng, n, depth - 1, wide),
                group(rng, n, depth - 1, wide)
            ),
            8 => format!("{{ {} }}", group(rng, n, depth - 1, wide)),
            9 => format!("MINUS {{ {} }}", group(rng, n, depth - 1, wide)),
            10 => match rng.below(4) {
                0 => format!("FILTER({} != :e{})", var(rng), rng.below(n)),
                1 => format!("FILTER(BOUND({}))", var(rng)),
                2 => format!("FILTER EXISTS {{ {} }}", triple(rng, n, wide)),
                _ => format!("FILTER(CONTAINS(STR({}), \"1\"))", var(rng)),
            },
            11 => match rng.below(3) {
                0 => format!(
                    "VALUES {} {{ :e{} :e{} \"t1\" }}",
                    var(rng),
                    rng.below(n),
                    n + 5
                ),
                1 => format!("BIND(:e{} AS ?k)", rng.below(n)),
                _ => "BIND(CONCAT(\"x\", \"y\") AS ?k)".to_string(),
            },
            12 => format!("GRAPH ?g {{ {} }}", triple(rng, n, wide)),
            13 => format!(
                "{{ SELECT * WHERE {{ {} }} }}",
                group(rng, n, depth - 1, wide)
            ),
            14 => format!(
                "VALUES ({} {}) {{ (:e{} UNDEF) (UNDEF :e{}) (:e{} :e{}) (UNDEF UNDEF) }}",
                var(rng),
                var(rng),
                rng.below(n),
                rng.below(n),
                rng.below(n),
                rng.below(n)
            ),
            _ => format!(
                "{{ SELECT * WHERE {{ {} }} LIMIT {} }}",
                group(rng, n, depth - 1, wide),
                1 + rng.below(3)
            ),
        };
        parts.push(part);
    }
    parts.join(" ")
}

/// A random query: a group under a random form and solution modifiers
/// (`wide`: see [`group`]).
fn random_query(rng: &mut Rng, n: usize, wide: bool) -> String {
    let body = group(rng, n, 3, wide);
    let q = match rng.below(10) {
        0 => format!("ASK {{ {body} }}"),
        1 => format!("SELECT * WHERE {{ {body} }} LIMIT {}", rng.below(4)),
        2 => format!("SELECT DISTINCT * WHERE {{ {body} }}"),
        3 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?a LIMIT 3 OFFSET 1"),
        4 => format!("SELECT * WHERE {{ {body} }} OFFSET 2"),
        _ => format!("SELECT * WHERE {{ {body} }}"),
    };
    format!("{PREFIX}{q}")
}

#[test]
fn randomized_queries_give_the_same_rows_in_the_same_order() {
    let mut rng = Rng(0x5195_7a1e);
    let (mut parsed, mut total) = (0, 0);
    for round in 0..30 {
        let n = 4 + rng.below(12);
        let data = random_data(&mut rng, n);
        let tree = if round % 2 == 0 {
            VsPolicy::Tree
        } else {
            VsPolicy::Auto
        };
        for _ in 0..40 {
            let q = random_query(&mut rng, n, false);
            total += 1;
            if data.check(&q, tree) {
                parsed += 1;
            }
        }
    }
    // The generator mostly writes valid queries.
    assert!(
        parsed * 10 > total * 9,
        "{parsed} of {total} queries parsed"
    );
}

#[test]
fn randomized_queries_with_mixed_variables_and_partial_rows_keep_rows_and_order() {
    // The wide generator also writes mixed variables (a variable both in a
    // predicate position and as a subject or object), VALUES rows with
    // UNDEF (left solutions that leave a key unbound) and sub-SELECTs with
    // LIMIT (which a restriction must never reach).
    let mut rng = Rng(0x0b5e_55ed);
    let (mut parsed, mut total) = (0, 0);
    for round in 0..24 {
        let n = 4 + rng.below(12);
        let data = random_data(&mut rng, n);
        let tree = if round % 2 == 0 {
            VsPolicy::Auto
        } else {
            VsPolicy::Tree
        };
        for _ in 0..40 {
            let q = random_query(&mut rng, n, true);
            total += 1;
            if data.check(&q, tree) {
                parsed += 1;
            }
        }
    }
    assert!(
        parsed * 10 > total * 9,
        "{parsed} of {total} queries parsed"
    );
}

// ---- adversarial shapes ----------------------------------------------------

/// The crafted dataset: films with directors, ratings and genres (`:rating`
/// and `:genre` have exactly as many triples, a tied count, and so do the
/// ranks of kind `:R`, in another order), people with
/// literal names shared across entities, entities without some
/// predicates, a node that is a literal key and a graph name, and named
/// graphs.
fn crafted() -> Data {
    let mut t: Vec<T3> = Vec::new();
    for f in 0..12 {
        let film = iri(&format!("f{f}"));
        t.push((film.clone(), iri("director"), iri(&format!("d{}", f % 4))));
        if f % 3 != 0 {
            t.push((film.clone(), iri("rating"), lit(&format!("r{}", f % 5))));
            t.push((film.clone(), iri("genre"), iri(&format!("G{}", f % 2))));
        }
        if f % 4 == 1 {
            t.push((film.clone(), iri("title"), lit(&format!("T{}", f % 3))));
        }
        t.push((film, iri("year"), lit(&format!("{}", 2000 + f % 3))));
    }
    for d in 0..4 {
        let dir = iri(&format!("d{d}"));
        t.push((dir.clone(), iri("name"), lit(&format!("N{}", d % 2))));
        if d != 3 {
            t.push((dir.clone(), iri("knows"), iri(&format!("d{}", (d + 1) % 4))));
        }
        t.push((dir, iri("in"), iri("g1")));
    }
    // Eight ranks (as many as ratings: a tie between a counted conjunct
    // and an evaluated one), listing the rated films in reverse order.
    for (k, f) in [11, 10, 8, 7, 5, 4, 2, 1].into_iter().enumerate() {
        let rank = iri(&format!("k{k}"));
        t.push((rank.clone(), iri("rankOf"), iri(&format!("f{f}"))));
        t.push((rank, iri("kind"), iri("R")));
    }
    t.push((iri("g1"), iri("name"), lit("N0")));
    t.push((iri("g1"), iri("director"), iri("d2")));
    let named = vec![
        (
            iri("g1"),
            vec![
                (iri("f1"), iri("rating"), lit("r9")),
                (iri("d1"), iri("name"), lit("N1")),
            ],
        ),
        (iri("g2"), vec![(iri("g1"), iri("rating"), lit("r1"))]),
    ];
    Data::new(&t, &named)
}

/// The adversarial shapes (see the module docs).
const SHAPES: &[&str] = &[
    // OPTIONAL right sides restricted by a selective left side
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r . ?f :genre ?g } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f ?p ?o } }",
    "SELECT * WHERE { ?f :director :d1 . { ?f ?p ?o } }",
    "SELECT * WHERE { ?f :rating ?r OPTIONAL { ?x :rating ?r } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?d :name ?n } OPTIONAL { ?x :name ?n } }",
    // the object as the key, an inverse direction
    "SELECT * WHERE { ?d :name \"N1\" OPTIONAL { ?f :director ?d } }",
    // not well designed: the inner OPTIONAL uses a variable of the outer left side
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r OPTIONAL { ?d :knows ?k } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :title ?t OPTIONAL { ?f :rating ?r } } }",
    "SELECT * WHERE { ?f :year \"2001\" OPTIONAL { ?f :rating ?r } OPTIONAL { ?f :genre ?g FILTER(?r != \"r1\") } }",
    // UNION branches with and without the key
    "SELECT * WHERE { ?f :director :d2 OPTIONAL { { ?f :rating ?r } UNION { ?f :genre ?r } } }",
    "SELECT * WHERE { ?f :director :d2 OPTIONAL { { ?f :rating ?r } UNION { ?x :title ?r } } }",
    "SELECT * WHERE { ?f :director :d2 . { ?f :rating ?r } UNION { ?f :genre ?r } }",
    "SELECT * WHERE { ?f :director :d2 . { ?f :rating ?r } UNION { ?x :genre ?r } }",
    // literal, IRI, computed and graph-name keys
    "SELECT * WHERE { ?d :name ?n OPTIONAL { ?x :name ?n } }",
    "SELECT * WHERE { BIND(:f1 AS ?f) OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { BIND(CONCAT(\"r\", \"1\") AS ?r) OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { BIND(\"r1\" AS ?r) OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { VALUES ?f { :f1 :f2 :nope \"f3\" } OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { VALUES ?r { \"r1\" \"zz\" } . ?f :rating ?r . ?f :director ?d }",
    "SELECT * WHERE { GRAPH ?g { ?s :rating ?r } OPTIONAL { ?g :name ?n } }",
    "SELECT * WHERE { ?d :in ?g OPTIONAL { GRAPH ?g { ?d :name ?n } } }",
    "SELECT * WHERE { ?d :in ?g . { ?g :name ?n } }",
    // duplicate and partly unbound left solutions
    "SELECT * WHERE { { ?f :director :d1 } UNION { ?f :director :d1 } OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :title ?t } OPTIONAL { ?x :title ?t . ?x :rating ?r } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :title ?t } . { ?x :title ?t } }",
    "SELECT * WHERE { { ?f :director :d1 } UNION { ?f :year \"2000\" } OPTIONAL { ?f :rating ?r } }",
    // groups: tied counts, counted and uncounted conjuncts, nested groups
    "SELECT * WHERE { { ?f :rating ?r } { ?f :genre ?g } { ?f :director :d1 } }",
    "SELECT * WHERE { { ?f :genre ?g } { ?f :rating ?r } }",
    "SELECT * WHERE { { ?f :rating ?r } { ?k :rankOf ?f . ?k :kind :R } }",
    "SELECT * WHERE { { ?k :rankOf ?f . ?k :kind :R } { ?f :rating ?r } }",
    "SELECT * WHERE { { ?f :director :d1 . ?f :year ?y } { ?f :rating ?r } { ?f ?p ?o } }",
    "SELECT * WHERE { ?f :director :d3 OPTIONAL { { ?f :rating ?r } { ?f :genre ?g } } }",
    "SELECT * WHERE { ?f :director :d3 OPTIONAL { { ?f :rating ?r } { ?x :genre ?g } } }",
    "SELECT * WHERE { ?f :director :d0 OPTIONAL { { ?f :rating ?r } MINUS { ?f :genre :G0 } } }",
    "SELECT * WHERE { ?f :director :d0 OPTIONAL { ?f :rating ?r FILTER(?r != \"r1\") } }",
    "SELECT * WHERE { ?f :director :d0 OPTIONAL { { ?f :rating ?r FILTER(STR(?r) > \"r1\") } } }",
    // predicate and mixed variables
    "SELECT * WHERE { ?f ?p :d1 OPTIONAL { ?x ?p ?y } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f ?p ?o . ?p :name ?n } }",
    "SELECT * WHERE { ?f :director ?p OPTIONAL { ?x ?p ?y } }",
    // EXISTS and sub-SELECTs
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r FILTER EXISTS { ?f :genre ?g } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { { ?f :rating ?r FILTER NOT EXISTS { ?f :genre :G1 } } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { SELECT ?f ?r WHERE { ?f :rating ?r } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { SELECT ?f (COUNT(*) AS ?c) WHERE { ?f ?p ?o } GROUP BY ?f } }",
    "SELECT * WHERE { ?f :director ?d FILTER EXISTS { ?f :rating ?r OPTIONAL { ?f :genre ?g } } }",
    // an empty left side, and an OPTIONAL as the whole group
    "SELECT * WHERE { ?f :director :nobody OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { OPTIONAL { ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director :nobody . { ?f :rating ?r } UNION { ?f :genre ?r } }",
    // solution modifiers: ORDER BY ties, OFFSET, LIMIT, DISTINCT, ASK
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } ORDER BY ?d",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } ORDER BY ?d OFFSET 3 LIMIT 4",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } OFFSET 5",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } LIMIT 3",
    "SELECT DISTINCT ?d ?r WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } }",
    "ASK { ?f :director :d1 OPTIONAL { ?f :rating ?r } FILTER(!BOUND(?r)) }",
    "SELECT ?d (COUNT(?r) AS ?c) WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } } GROUP BY ?d",
    // left solutions from VALUES rows with UNDEF: keys partly unbound
    "SELECT * WHERE { VALUES (?f ?d) { (:f1 UNDEF) (UNDEF :d1) (:f2 :d0) (UNDEF UNDEF) } OPTIONAL { ?f :director ?d } }",
    "SELECT * WHERE { VALUES (?f ?d) { (:f1 UNDEF) (:f4 :d1) } . { ?f :director ?d } }",
    "SELECT * WHERE { VALUES (?f ?d) { (:f1 UNDEF) (UNDEF :d1) } OPTIONAL { ?f :director ?d } } LIMIT 3",
    // a repeated variable in the right side
    "SELECT * WHERE { ?d :name ?n OPTIONAL { ?d :knows ?d } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f ?p ?f } }",
    // sub-SELECTs with LIMIT / ORDER BY: a restriction must not reach them
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { SELECT ?f ?r WHERE { ?f :rating ?r } LIMIT 2 } }",
    "SELECT * WHERE { ?f :director :d1 . { SELECT ?f ?r WHERE { ?f :rating ?r } ORDER BY DESC(?r) LIMIT 3 } }",
    // the key bound only by the right side of a nested OPTIONAL or MINUS
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?x :rating ?r OPTIONAL { ?x :director ?f } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?x :rating ?r MINUS { ?x :director :d1 } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :rating ?r MINUS { ?f :genre :G1 } } }",
    // duplicate right solutions
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { { ?f :rating ?r } UNION { ?f :rating ?r } } }",
    // FILTERs: reading a variable out of their scope, volatile, the OPTIONAL's own
    "SELECT * WHERE { ?f :director ?d OPTIONAL { { ?f :rating ?r FILTER(?d = :d1) } } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { { ?f :rating ?r FILTER(RAND() < 2) } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r FILTER(?d != :d1) } }",
    // counted conjuncts that match nothing, and predicate variables they share
    "SELECT * WHERE { { ?f :director ?d } { ?f :nopred ?x } }",
    "SELECT * WHERE { ?f :director :d1 OPTIONAL { ?f :nopred ?x } }",
    "SELECT * WHERE { { ?f ?p :d1 } { ?x ?p ?y } }",
    "SELECT * WHERE { ?f :director :d1 . { ?f ?p ?o } { ?o ?q ?z } }",
    "SELECT * WHERE { BIND(:d1 AS ?d) . { ?f :director ?d } }",
    // an all-variable right side keyed by its object
    "SELECT * WHERE { ?x :name \"N1\" OPTIONAL { ?s ?p ?x } }",
    // a right side starting with a constant-object pattern (streamed lookups)
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :genre :G1 . ?f :rating ?r } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :genre :G1 . ?f :rating ?r } } LIMIT 6",
    // streamed lookups whose key some left solutions leave unbound
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :title ?t } OPTIONAL { ?x :title ?t . ?x :rating ?r } } LIMIT 9",
    // OPTIONAL inside GRAPH
    "SELECT * WHERE { GRAPH ?g { ?s ?p ?o OPTIONAL { ?s :rating ?r } } }",
    "SELECT * WHERE { GRAPH :g1 { ?f :rating ?r OPTIONAL { ?f :rating ?r2 } } }",
    // a mixed variable bound on the left, a subject on the right
    "SELECT * WHERE { ?f ?p :d1 OPTIONAL { ?p :name ?n } }",
    // chains of OPTIONALs, streamed
    "SELECT * WHERE { ?d :name ?n OPTIONAL { ?f :director ?d OPTIONAL { ?f :rating ?r OPTIONAL { ?f :genre ?g } } } } LIMIT 7",
    // counted conjuncts inside NOT EXISTS
    "SELECT * WHERE { ?f :director ?d FILTER NOT EXISTS { { ?f :rating ?r } { ?f :genre ?g } } }",
    // Top-K with ties over a restricted OPTIONAL
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :genre ?g } } ORDER BY ?g LIMIT 5",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :genre ?g } } ORDER BY DESC(?g) OFFSET 2 LIMIT 5",
    // GROUP BY over a counted UNION conjunct
    "SELECT ?f (COUNT(*) AS ?c) WHERE { ?f :director :d2 . { ?f :rating ?r } UNION { ?f :genre ?r } } GROUP BY ?f",
];

#[test]
fn adversarial_shapes_give_the_same_rows_in_the_same_order() {
    let data = crafted();
    for shape in SHAPES {
        let q = format!("{PREFIX}{shape}");
        for tree in [VsPolicy::Tree, VsPolicy::Auto, VsPolicy::Off] {
            assert!(data.check(&q, tree), "does not parse: {q}");
        }
    }
}

#[test]
fn the_mode_hook_restores_the_previous_mode() {
    let data = crafted();
    let q = format!("{PREFIX}SELECT * WHERE {{ ?f :director :d1 OPTIONAL {{ ?f :rating ?r }} }}");
    let query = parse(&q).unwrap();
    // The BGP solutions the materializing evaluator produces.
    let work = || {
        let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(TopKOptions::NONE);
        ev.evaluate(&query).unwrap();
        ev.stats().bgp_bindings
    };
    let default = work();
    let off = {
        let _off = sip_mode_on_this_thread(SipMode::Off);
        work()
    };
    {
        let _always = sip_mode_on_this_thread(SipMode::Always);
        {
            let _off = sip_mode_on_this_thread(SipMode::Off);
            assert_eq!(work(), off);
        }
        assert_eq!(work(), default, "`Always` restricts as `Auto` does here");
    }
    assert!(default < off, "the default restricts: {default} vs {off}");
    assert_eq!(work(), default, "the default is back");
}
