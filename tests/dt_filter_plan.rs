//! Data test: FILTER pushdown and filter estimates
//! (`src/query/filter_push.rs`, the optimizer's filter estimates).
//!
//! The conjuncts of a FILTER over a BGP (or over BINDs over one) are
//! checked inside the BGP's joins as soon as their variables are bound.
//! That must never change a result: with the conjuncts pushed and the plans
//! unchanged ([`FilterPushdown::Push`]) every query gives the rows it gives
//! with pushdown off ([`FilterPushdown::Off`], the reference) in the same
//! order. The filter estimates ([`FilterPushdown::On`], the default, and
//! [`FilterPushdown::Unbounded`], without the scan bound) may choose another
//! plan, and so another order: there every query gives the reference's
//! rows as a multiset (a query with a `LIMIT` or `OFFSET` anywhere may then
//! slice other, equally valid rows, and is only checked to fail or succeed
//! as the reference does). In every mode, the materializing evaluator and
//! the streaming executor (every SELECT streamed) give the same rows in the
//! same order, with sideways information passing and value sets (what the
//! pushed conjuncts say about one variable, made before the joins:
//! `src/query/value_sets.rs`) off and wherever they apply, without and with a
//! VS-tree.
//!
//! The randomized tests generate small datasets and nested queries with
//! FILTERs over them (also BIND chains, mixed variables, volatile and EXISTS
//! conjuncts, sub-SELECTs and VALUES with UNDEF); the adversarial test runs
//! hand-written shapes over a crafted dataset (nested OPTIONALs, UNION
//! branches leaving the filtered variable unbound, BIND and VALUES terms
//! that are not in the store, EXISTS / NOT EXISTS / MINUS with inner
//! FILTERs, empty patterns, GRAPH ?g filters, numeric ranges, IN lists,
//! errors, ORDER BY / LIMIT / Top-K shapes); bushy plans have a test of
//! their own, and so have plans the estimates change (over a larger
//! dataset, where they do — and list the rows in another order) and
//! conjuncts of one variable over more values than they remember verdicts
//! for (a batch of 4096 rows, too, in the materializing pipeline). The work
//! pushdown saves is checked in
//! `tests/dt_filter_plan_work.rs`, the storage layouts in
//! `tests/dt_filter_plan_layouts.rs`.

use std::collections::BTreeMap;

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    filter_pushdown_on_this_thread, force_streaming_on_this_thread, sip_mode_on_this_thread,
    value_sets_on_this_thread, DpbMode, FilterPushdown, SipMode, TopKOptions, ValueSets,
};
use gstore::query::optimizer;
use gstore::query::{Evaluator, QueryResult, VsPolicy};
use gstore::signature::{EdgeDir, Signature, VsTree};
use gstore::store::TripleStore;

const EX: &str = "http://ex/";
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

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

fn int(n: usize) -> Term {
    Term::typed_literal(n.to_string(), XSD_INTEGER)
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
    push: FilterPushdown,
    sip: SipMode,
    values: ValueSets,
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

/// Puts bushy plans back on this thread — also when a test fails.
struct AllowBushy;

impl Drop for AllowBushy {
    fn drop(&mut self) {
        optimizer::set_bushy_plans_on_this_thread(true);
    }
}

/// The rows of a result as a sorted multiset (other results as they are).
fn sorted(r: &Result<QueryResult, String>) -> Result<QueryResult, String> {
    match r {
        Ok(QueryResult::Select(rs)) => {
            let mut rs = rs.clone();
            rs.rows.sort();
            Ok(QueryResult::Select(rs))
        }
        other => other.clone(),
    }
}

/// Whether `q` slices its solutions (or a sub-SELECT's) by `LIMIT` or
/// `OFFSET`: another order may then give other, equally valid rows.
fn sliced(q: &str) -> bool {
    q.contains("LIMIT") || q.contains("OFFSET")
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
        let _push = filter_pushdown_on_this_thread(how.push);
        let _sip = sip_mode_on_this_thread(how.sip);
        let _values = value_sets_on_this_thread(how.values);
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

    /// Run `q` every way (see the module docs) against the reference.
    /// Returns whether the query parsed.
    fn check(&self, q: &str, tree: VsPolicy) -> bool {
        if parse(q).is_err() {
            return false;
        }
        for tree in [None, Some(tree)] {
            let how = |push, (sip, values), streaming| Run {
                push,
                sip,
                values,
                streaming,
                tree,
            };
            const PLAIN: (SipMode, ValueSets) = (SipMode::Off, ValueSets::Off);
            // (Without pushdown there are no value sets.)
            let sets = |push| {
                let all = [
                    PLAIN,
                    (SipMode::Always, ValueSets::Off),
                    (SipMode::Off, ValueSets::Always),
                    (SipMode::Always, ValueSets::Always),
                ];
                all.into_iter()
                    .take(if push == FilterPushdown::Off { 2 } else { 4 })
            };
            let reference = self.run(q, how(FilterPushdown::Off, PLAIN, false));
            // The plans of pushdown off: the same rows in the same order.
            for push in [FilterPushdown::Off, FilterPushdown::Push] {
                for sets in sets(push) {
                    for streaming in [false, true] {
                        let how = how(push, sets, streaming);
                        assert_eq!(
                            self.run(q, how),
                            reference,
                            "{how:?} differs from pushdown off:\n{q}"
                        );
                    }
                }
            }
            // With filter estimates: the same solutions; both executors
            // agree row for row.
            for push in [FilterPushdown::On, FilterPushdown::Unbounded] {
                let first = self.run(q, how(push, PLAIN, false));
                if sliced(q) {
                    assert_eq!(
                        first.is_ok(),
                        reference.is_ok(),
                        "{push:?}: {first:?} vs {reference:?}:\n{q}"
                    );
                } else {
                    assert_eq!(
                        sorted(&first),
                        sorted(&reference),
                        "{push:?} gives other solutions than pushdown off:\n{q}"
                    );
                }
                for sets in sets(push) {
                    for streaming in [false, true] {
                        let how = how(push, sets, streaming);
                        assert_eq!(
                            self.run(q, how),
                            first,
                            "{how:?} differs from the materializing evaluator:\n{q}"
                        );
                    }
                }
            }
        }
        true
    }
}

// ---- randomized ------------------------------------------------------------

/// A random graph over `n` entities: links over five predicates (`:p4`
/// with many triples), names and integer scores shared between entities,
/// tags, and links to the named graphs' names.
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
        if rng.chance(70) {
            t.push((e(i), iri("score"), int(rng.below(8))));
        }
        if rng.chance(30) {
            t.push((e(i), iri("tag"), lit(&format!("t{}", rng.below(3)))));
        }
        if rng.chance(15) {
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
/// end, a predicate variable, a name, a score or a tag. `wide`: sometimes a
/// predicate variable of the shared pool (a mixed variable).
fn triple(rng: &mut Rng, n: usize, wide: bool) -> String {
    if wide && rng.chance(15) {
        return format!(
            "{} {} {}",
            var(rng),
            ["?a", "?b", "?p"][rng.below(3)],
            var(rng)
        );
    }
    let p = format!(":p{}", rng.below(5));
    match rng.below(14) {
        0 => format!("{} {p} :e{}", var(rng), rng.below(n)),
        1 => format!(":e{} {p} {}", rng.below(n), var(rng)),
        2 => format!("{} ?p {}", var(rng), var(rng)),
        3 => format!("{} :name {}", var(rng), var(rng)),
        4 | 5 => format!("{} :score ?s", var(rng)),
        6 => format!("{} :tag {}", var(rng), var(rng)),
        _ => format!("{} {p} {}", var(rng), var(rng)),
    }
}

/// One random FILTER conjunct: comparisons with constants (the estimated
/// kinds and others), variables of the pool and the BIND variables `?k`,
/// numeric ranges, errors, built-ins with and without a StringIndex
/// substring, a constant, and the conjuncts that never move (volatile,
/// EXISTS).
fn atom(rng: &mut Rng, n: usize) -> String {
    let k = rng.below(n + 2);
    match rng.below(24) {
        0 | 1 => format!("{} = :e{k}", var(rng)),
        2 => format!("{} != :e{k}", var(rng)),
        3 => format!("{} IN (:e{k}, :e{}, \"n1\")", var(rng), rng.below(n)),
        4 => format!("{} NOT IN (:e{k})", var(rng)),
        5 => format!("sameTerm({}, :e{k})", var(rng)),
        6 => format!(
            "?s {} {}",
            ["<", "<=", ">", ">="][rng.below(4)],
            rng.below(8)
        ),
        7 => format!("{} < ?s", rng.below(8)),
        8 => format!("BOUND({})", var(rng)),
        9 => format!("!BOUND({})", var(rng)),
        10 => format!("CONTAINS(STR({}), \"e1\")", var(rng)),
        11 => format!("STRSTARTS(STR({}), \"http://ex/e1\")", var(rng)),
        12 => format!("REGEX(STR({}), \"[13]$\")", var(rng)),
        13 => format!("isIRI({})", var(rng)),
        14 => format!("{} = {}", var(rng), var(rng)),
        15 => format!("STR({}) < STR({})", var(rng), var(rng)),
        16 => "RAND() < 2".to_string(),
        17 => format!("EXISTS {{ {} :p{} ?z }}", var(rng), rng.below(5)),
        18 => format!("NOT EXISTS {{ {} :p{} ?z }}", var(rng), rng.below(5)),
        19 => ["?k = \"xy\"", "STRLEN(?k) > 1", "BOUND(?k2)"][rng.below(3)].to_string(),
        20 => format!("COALESCE({}, :e1) = :e1", var(rng)),
        21 => [
            "xsd:integer(?s) > 2",
            "?s + 1 > 4",
            "?s * 2 = 4",
            "?s / 0 = 1",
        ][rng.below(4)]
        .to_string(),
        22 => format!("{} > 3", var(rng)),
        _ => format!(
            "({} = :e{k} || ?s > 3 || {})",
            var(rng),
            ["true", "false"][rng.below(2)]
        ),
    }
}

/// A random FILTER expression: one to three conjuncts.
fn filter_expr(rng: &mut Rng, n: usize) -> String {
    let parts: Vec<String> = (0..1 + rng.below(3)).map(|_| atom(rng, n)).collect();
    parts.join(" && ")
}

/// A group of one to three triple patterns under one or two FILTERs, often
/// with a BIND (or a chain of two) between them: a FILTER over a BGP, or
/// over BINDs over one.
fn filtered_bgp(rng: &mut Rng, n: usize, wide: bool) -> String {
    let tps: Vec<String> = (0..1 + rng.below(3))
        .map(|_| triple(rng, n, wide))
        .collect();
    let mut g = format!("{} .", tps.join(" . "));
    if rng.chance(35) {
        let e = [
            "CONCAT(\"x\", \"y\")",
            "STR(?a)",
            "?s + 1",
            // volatile, and the same value on every run
            "RAND() * 0",
            "COALESCE(?b, :e1)",
            // not pure, and the same value on every run
            "isBlank(BNODE())",
        ][rng.below(6)];
        g.push_str(&format!(" BIND({e} AS ?k)"));
        if rng.chance(30) {
            g.push_str(" BIND(CONCAT(STR(?k), \"!\") AS ?k2)");
        }
    }
    for _ in 0..1 + usize::from(rng.chance(25)) {
        g.push_str(&format!(" FILTER({})", filter_expr(rng, n)));
    }
    g
}

/// A random group of one to three elements, nested up to `depth`. `wide`:
/// also mixed variables, VALUES rows with UNDEF and sub-SELECTs with LIMIT.
fn group(rng: &mut Rng, n: usize, depth: usize, wide: bool) -> String {
    let mut parts = Vec::new();
    for _ in 0..(1 + rng.below(3)) {
        let pick = match (depth, wide) {
            (0, _) => rng.below(5),
            (_, false) => rng.below(16),
            (_, true) => rng.below(18),
        };
        let part = match pick {
            0..=3 => format!("{{ {} }}", filtered_bgp(rng, n, wide)),
            4 => format!("{} .", triple(rng, n, wide)),
            5 | 6 => format!("OPTIONAL {{ {} }}", group(rng, n, depth - 1, wide)),
            7 => format!(
                "{{ {} }} UNION {{ {} }}",
                group(rng, n, depth - 1, wide),
                group(rng, n, depth - 1, wide)
            ),
            8 => format!("{{ {} }}", group(rng, n, depth - 1, wide)),
            9 => format!("MINUS {{ {} }}", group(rng, n, depth - 1, wide)),
            10 => format!("FILTER({})", filter_expr(rng, n)),
            11 => match rng.below(3) {
                0 => format!(
                    "VALUES {} {{ :e{} :e{} \"n1\" }}",
                    var(rng),
                    rng.below(n),
                    n + 5
                ),
                1 => format!("BIND(:e{} AS {})", rng.below(n), var(rng)),
                _ => format!("BIND(CONCAT(\"x\", \"y\") AS {})", var(rng)),
            },
            12 => format!("GRAPH ?g {{ {} }}", filtered_bgp(rng, n, wide)),
            13 => format!(
                "GRAPH ?g {{ ?g :p0 {} . {} FILTER(?g = :g{}) }}",
                var(rng),
                triple(rng, n, wide),
                rng.below(2)
            ),
            14 => format!(
                "FILTER {}EXISTS {{ {} }}",
                ["", "NOT "][rng.below(2)],
                filtered_bgp(rng, n, wide)
            ),
            15 => format!(
                "{{ SELECT * WHERE {{ {} }} }}",
                group(rng, n, depth - 1, wide)
            ),
            16 => format!(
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

/// A random query: a group under a random form and solution modifiers.
fn random_query(rng: &mut Rng, n: usize, wide: bool) -> String {
    let body = group(rng, n, 2, wide);
    let q = match rng.below(12) {
        0 => format!("ASK {{ {body} }}"),
        1 => format!("SELECT * WHERE {{ {body} }} LIMIT {}", rng.below(4)),
        2 => format!("SELECT DISTINCT * WHERE {{ {body} }}"),
        3 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?a LIMIT 3 OFFSET 1"),
        4 => format!("SELECT * WHERE {{ {body} }} ORDER BY ?s ?a ?b ?c ?d ?e"),
        5 => format!("SELECT (COUNT(*) AS ?n) WHERE {{ {body} }}"),
        // A filtered BGP alone: the plain pushdown shape.
        6 | 7 => format!("SELECT * WHERE {{ {} }}", filtered_bgp(rng, n, wide)),
        _ => format!("SELECT * WHERE {{ {body} }}"),
    };
    format!("{PREFIX}{q}")
}

/// `rounds` datasets with `per_round` random queries each, every query
/// checked every way. Most queries must parse.
fn randomized(seed: u64, rounds: usize, per_round: usize, wide: bool) {
    let mut rng = Rng(seed);
    let (mut parsed, mut total) = (0, 0);
    for round in 0..rounds {
        let n = 4 + rng.below(12);
        let data = random_data(&mut rng, n);
        let tree = if round % 2 == 0 {
            VsPolicy::Tree
        } else {
            VsPolicy::Auto
        };
        for _ in 0..per_round {
            let q = random_query(&mut rng, n, wide);
            total += 1;
            if data.check(&q, tree) {
                parsed += 1;
            }
        }
    }
    // The generator mostly writes valid queries (a BIND of a variable
    // already in scope does not parse).
    assert!(
        parsed * 10 > total * 8,
        "{parsed} of {total} queries parsed"
    );
}

#[test]
fn randomized_filters_give_the_same_rows() {
    randomized(0xf117_e125, 30, 30, false);
}

#[test]
fn randomized_filters_with_mixed_variables_and_partial_rows_give_the_same_rows() {
    // Also mixed variables (nothing is pushed into their BGPs), VALUES rows
    // with UNDEF and sub-SELECTs with LIMIT.
    randomized(0x0dd_f117, 24, 30, true);
}

// ---- adversarial shapes ----------------------------------------------------

/// The crafted dataset: films with directors, integer ratings, genres,
/// years and (for some) titles; people with literal names shared across
/// entities, and named graphs.
fn crafted() -> Data {
    let mut t: Vec<T3> = Vec::new();
    for f in 0..24 {
        let film = iri(&format!("f{f}"));
        t.push((film.clone(), iri("director"), iri(&format!("d{}", f % 6))));
        if f % 3 != 0 {
            t.push((film.clone(), iri("rating"), int(f % 10)));
            t.push((film.clone(), iri("genre"), iri(&format!("G{}", f % 2))));
        }
        if f % 4 == 1 {
            t.push((film.clone(), iri("title"), lit(&format!("T{}", f % 3))));
        }
        t.push((film, iri("year"), lit(&format!("{}", 2000 + f % 4))));
    }
    for d in 0..6 {
        let dir = iri(&format!("d{d}"));
        t.push((dir.clone(), iri("name"), lit(&format!("N{}", d % 3))));
        if d != 5 {
            t.push((dir.clone(), iri("knows"), iri(&format!("d{}", (d + 1) % 6))));
        }
        t.push((dir, iri("in"), iri("g1")));
    }
    t.push((iri("g1"), iri("name"), lit("N0")));
    let named = vec![
        (
            iri("g1"),
            vec![
                (iri("f1"), iri("rating"), int(9)),
                (iri("f2"), iri("director"), iri("d1")),
                (iri("d1"), iri("name"), lit("N1")),
            ],
        ),
        (iri("g2"), vec![(iri("f4"), iri("rating"), int(1))]),
    ];
    Data::new(&t, &named)
}

/// The adversarial shapes (see the module docs).
const SHAPES: &[&str] = &[
    // a FILTER over a BGP: the estimated kinds, others, several FILTERs
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d = :d1) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r >= 5 && ?d != :d2) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r . ?d :name ?n FILTER(?n = \"N1\") }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 2) FILTER(?r < 8) }",
    "SELECT * WHERE { ?f :director ?d . ?f :genre ?g FILTER(?g IN (:G0, :nope)) }",
    "SELECT * WHERE { ?f :director ?d . ?f :genre ?g FILTER(sameTerm(?g, :G1) && ?d = :d4) }",
    "SELECT * WHERE { ?f :director ?d . ?f :year ?y FILTER(?y = \"2001\" && ?d IN (:d1, :d3)) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(5 < ?r && ?r <= 8) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r = 3 || ?d = :d0) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(!(?d = :d1)) }",
    "SELECT * WHERE { ?f :director ?d . ?d :knows ?e . ?e :name ?n FILTER(?n = \"N2\" && ?d != ?e) }",
    // a conjunct without variables; empty and missing patterns
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(false) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(true && ?r > 4) }",
    "SELECT * WHERE { FILTER(true) }",
    "SELECT * WHERE { FILTER(false) }",
    "SELECT * WHERE { ?f :nopred ?x . ?f :rating ?r FILTER(?r > 1) }",
    "SELECT * WHERE { ?f :director :nobody . ?f :rating ?r FILTER(?r > 1) }",
    // errors: type errors, a division by zero, an unbound variable
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d > 3) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r / 0 = 1 || ?r = 4) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?zz = 1) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(!BOUND(?zz) && ?r > 6) }",
    "SELECT * WHERE { ?f :director ?d . ?f :title ?t FILTER(xsd:integer(?t) > 0 || ?d = :d1) }",
    // built-ins, casts, string constraints
    "SELECT * WHERE { ?f :director ?d . ?d :name ?n FILTER(CONTAINS(?n, \"1\") && STRLEN(?n) = 2) }",
    "SELECT * WHERE { ?f :director ?d . ?d :name ?n FILTER(STRSTARTS(STR(?d), \"http://ex/d1\")) }",
    "SELECT * WHERE { ?f :director ?d . ?d :name ?n FILTER(REGEX(?n, \"^N[12]$\") && ?f != :f7) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(xsd:integer(?r) * 2 >= 10) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(COALESCE(?r, 0) > 3 && IF(?r > 5, true, false)) }",
    "SELECT * WHERE { ?f ?p ?o . ?f :rating ?r FILTER(?p = :genre && isIRI(?o) && ?r > 3) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(DATATYPE(?r) = xsd:integer && ?r != 7) }",
    // volatile and EXISTS conjuncts: nothing pushed / the rest at the end
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d = :d1 && RAND() < 2) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(RAND() < 2) FILTER(?r > 3) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 3 && EXISTS { ?f :genre :G1 }) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(NOT EXISTS { ?d :knows ?e FILTER(?e = :d2) } && ?r < 7) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(EXISTS { ?f :genre ?g . ?f :year ?y FILTER(?y = \"2002\") }) }",
    // FILTER over BIND and BIND chains
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(?r + 1 AS ?k) FILTER(?d = :d2 && ?k > 3) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(STR(?d) AS ?k) BIND(CONCAT(?k, \"!\") AS ?k2) FILTER(?r > 4 && STRLEN(?k2) > 3) }",
    "SELECT ?f ?d ?r WHERE { ?f :director ?d . ?f :rating ?r BIND(RAND() AS ?k) FILTER(?r > 4 && ?k < 2) }",
    "SELECT ?f ?d ?r WHERE { ?f :director ?d . ?f :rating ?r BIND(BNODE() AS ?k) FILTER(?r > 4 && isBlank(?k)) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(?r AS ?k) FILTER(?k > 4) }",
    "SELECT * WHERE { ?f :director ?d BIND(:d1 AS ?k) FILTER(?d = ?k) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(?r + 1 AS ?k) FILTER(?d = :d2 && EXISTS { ?f :genre ?g }) }",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(EXISTS { ?f :title ?t } AS ?k) FILTER(?r > 2 && ?k) }",
    // computed terms not in the store, made for fewer solutions below the FILTER
    "SELECT ?k (COUNT(*) AS ?c) WHERE { ?f :director ?d . ?f :rating ?r BIND(?r * 3 AS ?k) FILTER(?d != :d1 && ?k > 2) } GROUP BY ?k",
    "SELECT DISTINCT ?k WHERE { ?f :director ?d . ?f :year ?y BIND(CONCAT(?y, STR(?d)) AS ?k) FILTER(?d != :d2) }",
    "SELECT * WHERE { ?f :director ?d . ?f :year ?y BIND(CONCAT(?y, \"-\") AS ?k) FILTER(?d IN (:d3, :d4)) } ORDER BY ?k",
    // nested OPTIONALs, UNION branches leaving the filtered variable unbound
    "SELECT * WHERE { ?f :director ?d OPTIONAL { { ?f :rating ?r . ?f :genre ?g FILTER(?r > 3) } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r OPTIONAL { { ?f :genre ?g . ?d :name ?n FILTER(?g = :G1) } } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :year ?y . { ?f :genre ?g . ?f :rating ?r FILTER(?r >= 4) } } }",
    "SELECT * WHERE { { ?f :rating ?r } UNION { ?f :title ?t } . { ?f :director ?d . ?d :name ?n FILTER(?n = \"N1\") } }",
    "SELECT * WHERE { { ?f :rating ?r } UNION { ?f :title ?t } FILTER(?r > 3) }",
    "SELECT * WHERE { { { ?f :rating ?r . ?f :director ?d FILTER(?r > 3) } UNION { ?f :title ?t . ?f :director ?d FILTER(?d = :d1) } } }",
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r } FILTER(!BOUND(?r) || ?r > 5) }",
    // synthetic terms: BIND and VALUES values that are not in the store
    "SELECT * WHERE { VALUES ?x { :f1 \"zz\" 42 } { ?f :director ?d . ?f :rating ?r FILTER(?r > 3) } }",
    "SELECT * WHERE { BIND(\"N1\" AS ?n) { ?d :name ?m . ?f :director ?d FILTER(?m = \"N1\") } }",
    "SELECT * WHERE { VALUES (?f ?r) { (:f1 UNDEF) (:f2 5) (UNDEF 7) } { ?f :director ?d . ?f :rating ?r FILTER(?r > 1) } }",
    // EXISTS / NOT EXISTS / MINUS with inner FILTERs
    "SELECT * WHERE { ?f :director ?d FILTER EXISTS { ?f :rating ?r . ?f :genre ?g FILTER(?r > 4) } }",
    "SELECT * WHERE { ?f :director ?d FILTER NOT EXISTS { ?f :rating ?r . ?f :genre ?g FILTER(?g = :G0) } }",
    "SELECT * WHERE { ?f :director ?d MINUS { ?f :rating ?r . ?f :genre ?g FILTER(?r < 5) } }",
    "SELECT * WHERE { ?f :director ?d MINUS { { ?f :rating ?r . ?f :genre ?g FILTER(?r < 5) } } }",
    // GRAPH ?g filters
    "SELECT * WHERE { GRAPH ?g { ?f :rating ?r . ?f ?p ?o FILTER(?r > 2) } }",
    "SELECT * WHERE { GRAPH ?g { ?f ?p ?o FILTER(?g = :g1) } }",
    "SELECT * WHERE { GRAPH ?g { ?f :director ?d . ?d :name ?n FILTER(?n = \"N1\") } }",
    "SELECT * WHERE { ?d :in ?g . GRAPH ?g { ?d :name ?n . ?f :director ?d FILTER(?n != \"N0\") } }",
    "SELECT * WHERE { GRAPH :g1 { ?f :rating ?r . ?f :director ?d FILTER(?r = 9) } }",
    // a mixed predicate variable: nothing pushed
    "SELECT * WHERE { ?f ?p ?o . ?p :name ?n FILTER(?o = :d1) }",
    "SELECT * WHERE { ?f :director ?p . ?x ?p ?y FILTER(?p != :d1) }",
    // sub-SELECTs
    "SELECT * WHERE { { SELECT ?f ?r WHERE { ?f :rating ?r . ?f :director ?d FILTER(?r > 3) } } }",
    "SELECT * WHERE { ?f :director :d1 { SELECT ?f ?r WHERE { ?f :rating ?r . ?f :genre ?g FILTER(?g = :G1) } LIMIT 3 } }",
    // solution modifiers: ORDER BY ties, OFFSET, LIMIT, DISTINCT, ASK, GROUP BY, Top-K
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 2) } ORDER BY ?d",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 2) } ORDER BY DESC(?r) LIMIT 4",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d = :d1 || ?d = :d2) } ORDER BY ?r OFFSET 1 LIMIT 3",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 2) } LIMIT 3",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(?d = :d1) } OFFSET 2",
    "SELECT DISTINCT ?d WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r >= 5) }",
    "ASK { ?f :director ?d . ?f :rating ?r FILTER(?r = 7 && ?d = :d1) }",
    "SELECT ?d (COUNT(*) AS ?c) WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 3) } GROUP BY ?d",
    "SELECT ?d (MAX(?r) AS ?m) WHERE { ?f :director ?d . ?f :rating ?r . ?f :genre ?g FILTER(?g = :G0) } GROUP BY ?d ORDER BY ?d",
    "SELECT * WHERE { ?f :director ?d . ?f :rating ?r . ?f :year ?y FILTER(?y = \"2001\") } ORDER BY ?r LIMIT 2",
    "SELECT ?f WHERE { ?f :director ?d . ?d :name ?n FILTER(?n = \"N0\") } ORDER BY DESC(?f) LIMIT 3",
    "SELECT (COUNT(*) AS ?c) WHERE { ?f :director ?d . ?f :rating ?r FILTER(?r > 3 && ?d != :d0) }",
];

#[test]
fn adversarial_shapes_give_the_same_rows() {
    let data = crafted();
    for shape in SHAPES {
        let q = format!("{PREFIX}{shape}");
        for tree in [VsPolicy::Tree, VsPolicy::Auto, VsPolicy::Off] {
            assert!(data.check(&q, tree), "does not parse: {q}");
        }
    }
}

// ---- plans the estimates change ------------------------------------------------

/// 300 films, each with a director (three films each), an integer rating
/// (ten of them), a year (30 of them), two actors out of 200 people with
/// names and, for two films in three, a genre (two of them): enough rows
/// for the filter estimates to choose other plans.
fn films() -> Data {
    let mut t: Vec<T3> = Vec::new();
    for f in 0..300 {
        let film = iri(&format!("f{f}"));
        t.push((film.clone(), iri("director"), iri(&format!("d{}", f / 3))));
        t.push((film.clone(), iri("rating"), int(f % 10)));
        t.push((film.clone(), iri("year"), lit(&format!("Y{}", f % 30))));
        for k in 0..2 {
            t.push((
                film.clone(),
                iri("actor"),
                iri(&format!("a{}", (f * 2 + k) % 200)),
            ));
        }
        if f % 3 != 0 {
            t.push((film, iri("genre"), iri(&format!("G{}", f % 2))));
        }
    }
    for a in 0..200 {
        t.push((
            iri(&format!("a{a}")),
            iri("name"),
            lit(&format!("N{}", a % 50)),
        ));
    }
    Data::new(&t, &[])
}

/// Shapes over [`films`] whose plan the filter estimates change.
const ESTIMATED: &[&str] = &[
    "SELECT * WHERE { ?f :genre ?g . ?f :year ?y FILTER(?y = \"Y7\") }",
    "SELECT * WHERE { ?f :genre ?g . ?f :year ?y . ?f :director ?d FILTER(?y IN (\"Y1\", \"Y2\") && ?g = :G1) }",
    "SELECT * WHERE { ?f :genre ?g . ?f :rating ?r . ?f :year ?y FILTER(?r > 7 && ?y < \"Y2\") }",
    // the estimated start binds the names first: another order
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") }",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n IN (\"N3\", \"N4\")) }",
    "SELECT * WHERE { ?f :actor ?a . ?a :name ?n . ?f :rating ?r FILTER(?n = \"N3\" && ?r > 2) }",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n BIND(STR(?n) AS ?k) FILTER(sameTerm(?n, \"N7\") && STRLEN(?k) > 0) }",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } LIMIT 3",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } OFFSET 2",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } ORDER BY ?g LIMIT 4",
    "SELECT * WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } ORDER BY DESC(?f) OFFSET 1 LIMIT 3",
    "SELECT ?g (COUNT(*) AS ?c) WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } GROUP BY ?g",
    "SELECT DISTINCT ?f WHERE { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") }",
    // the same inside other patterns
    "SELECT * WHERE { ?f :director ?d OPTIONAL { ?f :rating ?r . { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } } }",
    "SELECT * WHERE { ?f :director :d7 . { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } }",
    "SELECT * WHERE { ?f :rating ?r { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N5\") } UNION { ?f :director ?d FILTER(?d = :d3) } }",
    "SELECT * WHERE { ?f :director ?d FILTER EXISTS { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N9\") } }",
    "SELECT * WHERE { ?f :director ?d MINUS { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N9\") } }",
    "ASK { ?f :genre ?g . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N49\" && ?g = :G0) }",
];

#[test]
fn plans_the_estimates_change_give_the_same_solutions_by_both_executors() {
    let data = films();
    let mut changed = 0;
    for shape in ESTIMATED {
        let q = format!("{PREFIX}{shape}");
        for tree in [VsPolicy::Auto, VsPolicy::Off] {
            assert!(data.check(&q, tree), "does not parse: {q}");
        }
        let how = |push| Run {
            push,
            sip: SipMode::Off,
            values: ValueSets::Auto,
            streaming: false,
            tree: None,
        };
        if data.run(&q, how(FilterPushdown::On)) != data.run(&q, how(FilterPushdown::Off)) {
            changed += 1;
        }
    }
    // The shapes do reach plans of their own (in another order).
    assert!(changed >= 6, "{changed} of {} shapes", ESTIMATED.len());
}

// ---- bushy plans -----------------------------------------------------------

/// Two stars (`?x` and `?y`, each pinned by two constant edges) joined by
/// bridge edges `?x → ?y`: the shape the optimizer runs as a binary join.
/// Each star's subjects have integer scores and names.
fn bowtie() -> Data {
    let mut t: Vec<T3> = Vec::new();
    for x in 0..40 {
        let s = iri(&format!("x{x}"));
        t.push((s.clone(), iri("ta"), iri("A")));
        t.push((s.clone(), iri("tb"), iri("B")));
        t.push((s.clone(), iri("score"), int(x % 7)));
        t.push((s, iri("name"), lit(&format!("n{}", x % 5))));
    }
    for y in 0..40 {
        let s = iri(&format!("y{y}"));
        t.push((s.clone(), iri("tc"), iri("C")));
        t.push((s.clone(), iri("td"), iri("D")));
        t.push((s, iri("score"), int(y % 4)));
    }
    for (x, y) in [(5, 7), (9, 3), (12, 7), (20, 21), (33, 3), (6, 6)] {
        t.push((iri(&format!("x{x}")), iri("bridge"), iri(&format!("y{y}"))));
    }
    Data::new(&t, &[])
}

const BOWTIE: &str = "?x :ta :A . ?x :tb :B . ?y :tc :C . ?y :td :D . ?x :bridge ?y";

#[test]
fn bushy_plans_check_the_conjuncts_at_their_lowest_nodes() {
    let data = bowtie();
    let filters = [
        // one star's variable, the other's, both, neither (a constant)
        "FILTER(STR(?x) < \"http://ex/x3\")",
        "FILTER(?y != :y3)",
        "FILTER(?x != :x5 && ?y != :y21)",
        "FILTER(STR(?x) > STR(?y))",
        "FILTER(true)",
        "FILTER(false)",
        "FILTER(?x IN (:x5, :x9, :x33))",
    ];
    let _restore = AllowBushy;
    for f in filters {
        for extra in ["", " . ?x :score ?s", " . ?y :score ?s", " . ?x :name ?n"] {
            for f2 in ["", " FILTER(?s > 1)", " FILTER(?n = \"n0\" || ?s = 2)"] {
                if (f2.contains("?s") && !extra.contains("?s"))
                    || (f2.contains("?n") && !extra.contains("?n"))
                {
                    continue;
                }
                let q = format!("{PREFIX}SELECT * WHERE {{ {BOWTIE}{extra} {f}{f2} }}");
                optimizer::set_bushy_plans_on_this_thread(true);
                let before = optimizer::bushy_plans_on_this_thread();
                assert!(data.check(&q, VsPolicy::Auto), "does not parse: {q}");
                if extra.is_empty() {
                    assert!(
                        optimizer::bushy_plans_on_this_thread() > before,
                        "the bow-tie is run as a binary join: {q}"
                    );
                }
                // The left-deep plans agree with the bushy ones.
                optimizer::set_bushy_plans_on_this_thread(false);
                let how = |push| Run {
                    push,
                    sip: SipMode::Off,
                    values: ValueSets::Auto,
                    streaming: false,
                    tree: None,
                };
                let left_deep = sorted(&data.run(&q, how(FilterPushdown::On)));
                optimizer::set_bushy_plans_on_this_thread(true);
                assert_eq!(
                    sorted(&data.run(&q, how(FilterPushdown::On))),
                    left_deep,
                    "{q}"
                );
            }
        }
    }
}

// ---- many values -------------------------------------------------------------

/// 6000 items, each with a value of its own (integer, or a plain literal
/// for one in eleven), a class out of seven and, for half of them, a
/// partner item: a conjunct of one variable sees more values than it
/// remembers verdicts for.
fn many_values() -> Data {
    let mut t: Vec<T3> = Vec::new();
    for i in 0..6000 {
        let s = iri(&format!("i{i}"));
        let v = if i % 11 == 0 {
            lit(&format!("v{i}"))
        } else {
            int(i)
        };
        t.push((s.clone(), iri("v"), v));
        t.push((s.clone(), iri("class"), iri(&format!("c{}", i % 7))));
        if i % 2 == 0 {
            t.push((s, iri("partner"), iri(&format!("i{}", (i * 7) % 6000))));
        }
    }
    Data::new(&t, &[])
}

#[test]
fn conjuncts_over_more_values_than_they_remember_give_the_same_rows() {
    let data = many_values();
    let shapes = [
        "SELECT * WHERE { ?s :v ?n . ?s :class ?c FILTER(?n >= 100 && ?c != :c3) }",
        "SELECT * WHERE { ?s :class ?c . ?s :v ?n FILTER(?n < 50 || ?n > 5900) }",
        // errors on the plain literals: false, also when remembered
        "SELECT * WHERE { ?s :v ?n . ?s :class ?c FILTER(xsd:integer(?n) > 10 && ?c = :c1) }",
        "SELECT * WHERE { ?s :v ?n . ?s :class ?c FILTER(!(?n > 10) && ?c IN (:c1, :c2)) }",
        "SELECT * WHERE { ?s :partner ?t . ?t :v ?n . ?s :v ?m FILTER(?n > ?m && ?m >= 3000) }",
        "SELECT * WHERE { ?s :partner ?t . ?t :class ?c . ?s :v ?m FILTER(?c = :c2 && STRLEN(STR(?m)) = 4) }",
        "SELECT ?c (COUNT(*) AS ?k) WHERE { ?s :v ?n . ?s :class ?c FILTER(?n > 4000) } GROUP BY ?c",
        "SELECT * WHERE { ?s :v ?n . ?s :class ?c FILTER(?n > 4000) } ORDER BY ?c LIMIT 7",
        "SELECT * WHERE { ?s :v ?n . ?s :class ?c FILTER(?n > 4000) } LIMIT 5000",
    ];
    for shape in shapes {
        let q = format!("{PREFIX}{shape}");
        assert!(data.check(&q, VsPolicy::Auto), "does not parse: {q}");
    }
}

// ---- equal values, other terms ---------------------------------------------------

/// 420 items, each with a value out of fourteen terms that compare equal,
/// share a lexical form, or neither — integers written two ways, a
/// decimal, a double NaN, `xsd:string`, plain and language-tagged literals
/// of the same text, an IRI — a class out of five and, for one item in
/// three, a partner: a remembered verdict belongs to one term, not to its
/// value or its text.
fn variants() -> Data {
    let xsd = |t: &str| format!("http://www.w3.org/2001/XMLSchema#{t}");
    let terms = [
        int(5),
        Term::typed_literal("05", xsd("integer")),
        Term::typed_literal("5.0", xsd("decimal")),
        Term::typed_literal("5", xsd("string")),
        lit("5"),
        Term::Literal {
            value: "5".into(),
            datatype: None,
            lang: Some("en".into()),
        },
        iri("5"),
        int(4),
        int(6),
        Term::typed_literal("-0", xsd("integer")),
        Term::typed_literal("NaN", xsd("double")),
        lit("abc"),
        Term::typed_literal("x", "http://ex/unknown"),
        Term::typed_literal("1e1", xsd("double")),
    ];
    let mut t: Vec<T3> = Vec::new();
    for i in 0..420 {
        let s = iri(&format!("i{i}"));
        t.push((s.clone(), iri("v"), terms[(i * 7) % terms.len()].clone()));
        t.push((s.clone(), iri("class"), iri(&format!("c{}", i % 5))));
        if i % 3 == 0 {
            t.push((s, iri("partner"), iri(&format!("i{}", (i * 11) % 420))));
        }
    }
    Data::new(&t, &[])
}

#[test]
fn equal_values_of_other_terms_keep_their_own_verdicts() {
    let data = variants();
    let filters = [
        "?v = 5",
        "?v = \"5\"",
        "?v = 5.0e0",
        "sameTerm(?v, 5)",
        "sameTerm(?v, \"5\")",
        "?v IN (5, \"5\", :5)",
        "?v NOT IN (5, \"abc\")",
        "?v > 4",
        "?v <= \"5\"",
        "!(?v < 5)",
        "?v != ?v",
        "STR(?v) = \"5\"",
        "isNumeric(?v) && ?v != 5",
        "LANG(?v) = \"en\" || isIRI(?v)",
        "DATATYPE(?v) = xsd:decimal",
        "xsd:integer(?v) = 5",
        "xsd:double(?v) > 4.5",
        "LANGMATCHES(LANG(?v), \"*\")",
        "COALESCE(xsd:integer(?v), 9) = 9",
    ];
    for f in filters {
        for shape in [
            format!("SELECT * WHERE {{ ?s :v ?v . ?s :class ?c FILTER({f}) }}"),
            format!("SELECT * WHERE {{ ?s :class ?c . ?s :v ?v FILTER({f} && ?c != :c2) }}"),
            format!(
                "SELECT * WHERE {{ ?s :partner ?t . ?t :v ?v . ?s :v ?w \
                 FILTER({f}) FILTER(?w != ?v || ?s = ?t) }}"
            ),
            format!("SELECT ?v (COUNT(*) AS ?n) WHERE {{ ?s :v ?v . ?s :class ?c FILTER({f}) }} GROUP BY ?v ORDER BY ?v"),
            format!("SELECT * WHERE {{ ?s :v ?v . ?s :class ?c FILTER({f}) }} ORDER BY ?v ?s LIMIT 9"),
        ] {
            let q = format!("{PREFIX}{shape}");
            assert!(data.check(&q, VsPolicy::Auto), "does not parse: {q}");
        }
    }
}

/// The terms the compiled checks tell apart: lexical forms of every
/// datatype FILTER compares by value, well-typed and not, the strings around
/// them, tags, unknown datatypes and IRIs.
fn compared_terms() -> Vec<Term> {
    let xsd = |lex: &str, t: &str| {
        Term::typed_literal(lex, format!("http://www.w3.org/2001/XMLSchema#{t}"))
    };
    let tagged = |lex: &str, tag: &str| Term::Literal {
        value: lex.into(),
        datatype: None,
        lang: Some(tag.into()),
    };
    let mut terms = vec![
        iri("x"),
        iri("y"),
        Term::iri("1"),
        lit(""),
        lit("x"),
        lit("1"),
        lit("true"),
        lit("a\"b\\c\nd"),
        xsd("a\"b\\c\nd", "string"),
        lit("\u{e9}\u{1f600}"),
        xsd("x", "string"),
        xsd("1", "string"),
        tagged("x", "en"),
        tagged("x", "EN"),
        tagged("x", "de"),
        Term::typed_literal("x", "http://ex/unknown"),
        Term::typed_literal("1", "http://ex/unknown"),
        Term::typed_literal("y", "http://ex/unknown"),
        xsd("P1D", "duration"),
    ];
    for lex in [
        "1", "01", " 1 ", "2", "-1", "1.5", "1.0", "x", "1e0", "NaN", "INF",
    ] {
        for t in ["integer", "byte", "decimal", "float", "double", "boolean"] {
            terms.push(xsd(lex, t));
        }
    }
    for lex in ["true", "false", "TRUE"] {
        terms.push(xsd(lex, "boolean"));
    }
    for lex in [
        "2020-01-01T00:00:00Z",
        "2020-01-01T01:00:00+01:00",
        "2020-01-01T00:00:01Z",
        "2020-01-01",
        "not a date",
    ] {
        terms.push(xsd(lex, "dateTime"));
        terms.push(xsd(lex, "date"));
    }
    terms
}

/// A conjunct that compares one variable with constants is compiled after a
/// few evaluations: it must hold for exactly the terms the expression holds
/// for, whatever the constant and on whichever side it is. So must the value
/// set made of it.
#[test]
fn compiled_checks_hold_where_the_expression_does() {
    let terms = compared_terms();
    let mut t: Vec<T3> = Vec::new();
    // Twenty items of other terms first: the conjunct is compiled by then.
    for i in 0..20 {
        t.push((
            iri(&format!("first{i}")),
            iri("v"),
            lit(&format!("first{i}")),
        ));
    }
    for (i, term) in terms.iter().enumerate() {
        t.push((iri(&format!("i{i}")), iri("v"), term.clone()));
    }
    let data = Data::new(&t, &[]);
    let mut holds = 0;
    let mut check = |filter: &str| {
        let q = format!("{PREFIX}SELECT * WHERE {{ ?s :v ?v FILTER({filter}) }}");
        let how = |push, values, streaming| Run {
            push,
            sip: SipMode::Off,
            values,
            streaming,
            tree: None,
        };
        let reference = data.run(&q, how(FilterPushdown::Off, ValueSets::Off, false));
        match &reference {
            Ok(QueryResult::Select(rs)) => holds += rs.rows.len(),
            other => panic!("{other:?}: {q}"),
        }
        // (`Always`: the ids an equality admits, looked up in the dictionary,
        // or each of the predicate's objects tested.)
        for values in [ValueSets::Off, ValueSets::Always] {
            for streaming in [false, true] {
                assert_eq!(
                    data.run(&q, how(FilterPushdown::On, values, streaming)),
                    reference,
                    "{values:?}, streaming {streaming}: {q}"
                );
            }
        }
    };
    let absent = [
        lit("nowhere"),
        iri("nowhere"),
        Term::typed_literal("7", XSD_INTEGER),
    ];
    let constants: Vec<String> = terms.iter().chain(&absent).map(Term::to_ntriples).collect();
    for (i, c) in constants.iter().enumerate() {
        for op in ["=", "!=", "<", "<=", ">", ">="] {
            check(&format!("?v {op} {c}"));
            check(&format!("{c} {op} ?v"));
        }
        let d = &constants[(i * 31 + 7) % constants.len()];
        let e = &constants[(i * 17 + 3) % constants.len()];
        check(&format!("sameTerm(?v, {c})"));
        check(&format!("sameTerm({c}, ?v)"));
        check(&format!("?v IN ({c}, {d}, {e})"));
        check(&format!("?v NOT IN ({c}, {d}, {e})"));
        check(&format!("?v = {c} || {d} = ?v || sameTerm(?v, {e})"));
        check(&format!("?v = {c} || ?s = :i{i}"));
        check(&format!("!(?v = {c})"));
        check(&format!("?v = {c} && ?v = {d}"));
        check(&format!("?v = {c} || ?v > {d}"));
        check(&format!("(?v = {c}) = true"));
    }
    assert!(holds > 5000, "{holds}");
}

// ---- the plan cache --------------------------------------------------------------

#[test]
fn the_same_patterns_unfiltered_keep_the_plain_plan() {
    // A BGP with a FILTER whose estimates choose another plan, and the same
    // patterns without it in one query: the estimated plan has a cache key
    // of its own, so the unfiltered patterns run the plan (and list the
    // rows in the order) they run without the FILTER around — whichever of
    // the two is evaluated first.
    let data = films();
    let plain = "?f :genre ?g . ?f :actor ?a . ?a :name ?n";
    let alone = format!("{PREFIX}SELECT * WHERE {{ {plain} }}");
    let how = |push, streaming| Run {
        push,
        sip: SipMode::Off,
        values: ValueSets::Auto,
        streaming,
        tree: None,
    };
    let rows = |q: &str, push, streaming| match data.run(q, how(push, streaming)) {
        Ok(QueryResult::Select(rs)) => rs.rows,
        other => panic!("{q}: {other:?}"),
    };
    let want = rows(&alone, FilterPushdown::Off, false);
    assert!(want.len() > 100);
    let filtered = format!("{plain} FILTER(?n = \"N3\")");
    let alone_filtered = format!("{PREFIX}SELECT * WHERE {{ {filtered} }}");
    assert_ne!(
        rows(&alone_filtered, FilterPushdown::On, false),
        rows(&alone_filtered, FilterPushdown::Off, false),
        "the estimates choose another plan (another order)"
    );
    for streaming in [false, true] {
        for push in [
            FilterPushdown::Off,
            FilterPushdown::On,
            FilterPushdown::Unbounded,
        ] {
            let first =
                format!("{PREFIX}SELECT * WHERE {{ {{ {filtered} }} UNION {{ {plain} }} }}");
            let got = rows(&first, push, streaming);
            assert_eq!(
                got[got.len() - want.len()..],
                want[..],
                "{push:?}, streaming {streaming}: the filtered BGP first"
            );
            let last = format!("{PREFIX}SELECT * WHERE {{ {{ {plain} }} UNION {{ {filtered} }} }}");
            assert_eq!(
                rows(&last, push, streaming)[..want.len()],
                want[..],
                "{push:?}, streaming {streaming}: the filtered BGP last"
            );
            assert!(data.check(&first, VsPolicy::Auto));
            assert!(data.check(&last, VsPolicy::Auto));
        }
    }
}

// ---- Top-K ---------------------------------------------------------------------

#[test]
fn the_heap_and_dpb_break_ties_by_the_plan_the_executors_run() {
    // `ORDER BY` + `LIMIT` over a filtered tree-shaped BGP: the bounded
    // heap orders ties by the streamed sequence, DP-B by each match's
    // position in the BGP's solution sequence, the full sort by the
    // materialized sequence — all three under the plan the estimates
    // choose. Many ties, so a different plan would keep other rows.
    let data = films();
    let shapes = [
        "SELECT ?f ?a ?r WHERE { ?f :rating ?r . ?f :actor ?a . ?a :name ?n FILTER(?n IN (\"N3\", \"N4\")) } ORDER BY ?r LIMIT 5",
        "SELECT ?f ?a ?r WHERE { ?f :rating ?r . ?f :actor ?a . ?a :name ?n FILTER(?n = \"N3\") } ORDER BY DESC(?r) LIMIT 3",
        "SELECT * WHERE { ?f :genre ?g . ?f :rating ?r . ?f :actor ?a . ?a :name ?n FILTER(?n IN (\"N3\", \"N7\", \"N9\") && ?r > 1) } ORDER BY ?r LIMIT 4 OFFSET 2",
        "SELECT DISTINCT ?f ?r WHERE { ?f :rating ?r . ?f :actor ?a . ?a :name ?n FILTER(?n IN (\"N3\", \"N4\")) } ORDER BY ?r LIMIT 4",
        "SELECT * WHERE { ?f :genre ?g . ?f :rating ?r . ?f :year ?y FILTER(?y = \"Y7\") } ORDER BY ?r LIMIT 3",
    ];
    let run = |q: &str, push, topk: TopKOptions| -> (Vec<Vec<Option<String>>>, u64) {
        let query = parse(q).unwrap();
        let _push = filter_pushdown_on_this_thread(push);
        let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(topk);
        match ev.evaluate(&query) {
            Ok(QueryResult::Select(rs)) => (rs.rows, ev.stats().dpb_topk),
            other => panic!("{q}: {other:?}"),
        }
    };
    let heap = TopKOptions {
        early_termination: true,
        bounded_heap: true,
        dpb: DpbMode::Off,
    };
    let dpb = TopKOptions {
        dpb: DpbMode::Always,
        ..heap
    };
    let mut changed = 0;
    for shape in shapes {
        let q = format!("{PREFIX}{shape}");
        let reference = run(&q, FilterPushdown::Off, TopKOptions::NONE).0;
        for push in [
            FilterPushdown::Off,
            FilterPushdown::Push,
            FilterPushdown::On,
            FilterPushdown::Unbounded,
        ] {
            let full = run(&q, push, TopKOptions::NONE).0;
            if matches!(push, FilterPushdown::Off | FilterPushdown::Push) {
                assert_eq!(full, reference, "{push:?}: {q}");
            } else if full != reference {
                changed += 1;
            }
            assert_eq!(run(&q, push, heap).0, full, "{push:?}, the heap: {q}");
            let (rows, dpb_runs) = run(&q, push, dpb);
            assert!(dpb_runs > 0, "{push:?}: DP-B answers {q}");
            assert_eq!(rows, full, "{push:?}, DP-B: {q}");
        }
    }
    assert!(changed >= 2, "the estimates keep other ties: {changed}");
}

// ---- the hook ----------------------------------------------------------------

#[test]
fn the_mode_hook_restores_the_previous_mode() {
    let data = crafted();
    let q = format!(
        "{PREFIX}SELECT * WHERE {{ ?f :director ?d . ?f :rating ?r . ?f :year ?y \
         FILTER(STR(?f) < \"http://ex/f2\") }}"
    );
    let query = parse(&q).unwrap();
    // The partial solutions the materializing evaluator's joins produce.
    let work = || {
        let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(TopKOptions::NONE);
        ev.evaluate(&query).unwrap();
        ev.stats().bgp_bindings
    };
    let default = work();
    let off = {
        let _off = filter_pushdown_on_this_thread(FilterPushdown::Off);
        work()
    };
    {
        let _push = filter_pushdown_on_this_thread(FilterPushdown::Push);
        {
            let _off = filter_pushdown_on_this_thread(FilterPushdown::Off);
            assert_eq!(work(), off);
        }
        assert_eq!(
            work(),
            default,
            "no estimate here: `Push` runs the default plan"
        );
    }
    assert!(default < off, "the default pushes: {default} vs {off}");
    assert_eq!(work(), default, "the default is back");
}

#[test]
fn nothing_is_pushed_past_a_volatile_conjunct_or_into_a_mixed_bgp() {
    let data = crafted();
    let work = |q: &str, push| {
        let query = parse(&format!("{PREFIX}{q}")).unwrap();
        let _push = filter_pushdown_on_this_thread(push);
        let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(TopKOptions::NONE);
        ev.evaluate(&query).unwrap();
        ev.stats().bgp_bindings
    };
    for q in [
        // a volatile conjunct left behind would run on fewer solutions
        "SELECT * WHERE { ?f :director ?d . ?f :rating ?r \
         FILTER(STR(?f) < \"http://ex/f2\" && RAND() < 2) }",
        // a mixed predicate variable runs the mixed pipeline
        "SELECT * WHERE { ?f :director ?p . ?x ?p ?y FILTER(?f = :f1) }",
        // nor below a BIND of a volatile expression
        "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(RAND() AS ?k) \
         FILTER(STR(?f) < \"http://ex/f2\") }",
    ] {
        assert_eq!(
            work(q, FilterPushdown::On),
            work(q, FilterPushdown::Off),
            "{q}"
        );
    }
    // The same shapes without the volatile part are pushed.
    for q in [
        "SELECT * WHERE { ?f :director ?d . ?f :rating ?r FILTER(STR(?f) < \"http://ex/f2\") }",
        "SELECT * WHERE { ?f :director ?d . ?f :rating ?r BIND(?r AS ?k) \
         FILTER(STR(?f) < \"http://ex/f2\") }",
    ] {
        assert!(
            work(q, FilterPushdown::Push) < work(q, FilterPushdown::Off),
            "{q}"
        );
    }
}

#[test]
fn a_filter_inside_an_exists_pattern_is_pushed_into_its_bgp() {
    // An EXISTS conjunct stays at the end of the outer BGP; its own
    // pattern, a FILTER over a BGP, is evaluated per outer solution with
    // that FILTER pushed into it like any other: here no film has an actor
    // before `a0`, so each film's two actors fail at the first step and
    // their names are never looked up.
    let data = films();
    let q = format!(
        "{PREFIX}SELECT ?f WHERE {{ ?f :director ?d FILTER NOT EXISTS \
         {{ ?f :actor ?a . ?a :name ?n FILTER(STR(?a) < \"http://ex/a\") }} }}"
    );
    let query = parse(&q).unwrap();
    for options in [TopKOptions::NONE, TopKOptions::ALL] {
        let run = |push| {
            let _push = filter_pushdown_on_this_thread(push);
            let ev = Evaluator::new(&data.dict, &data.store).with_topk_options(options);
            let QueryResult::Select(rs) = ev.evaluate(&query).unwrap() else {
                panic!("not a SELECT");
            };
            (rs.rows, ev.stats().bgp_bindings)
        };
        let (off_rows, off) = run(FilterPushdown::Off);
        let (rows, on) = run(FilterPushdown::On);
        assert_eq!(rows, off_rows, "{options:?}");
        assert_eq!(rows.len(), 300, "{options:?}");
        // 300 films; per film two actors, and without pushdown their names.
        assert_eq!(off, 300 + 300 * 4, "{options:?}");
        assert_eq!(on, 300 + 300 * 2, "{options:?}");
    }
}
