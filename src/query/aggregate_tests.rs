//! Equivalence of the aggregation fast paths (module `aggregate`) with the
//! plain evaluation they replace: the plain grouping, `COUNT` decoding
//! every value and stable sort are kept here, as the reference; every
//! query of an adversarial battery runs over randomized data with them
//! (`PLAIN`, all Top-K options off) and with the fast paths under every
//! Top-K setting, and must return the same rows in the same order. The
//! work counters show the fast paths actually run.

use super::*;
use crate::dict::Dictionary;
use crate::model::IdTriple;
use crate::parser::sparql::parse;
use crate::store::TripleStore;

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The plain grouping (before `aggregate`): a key vector per solution
    /// in a hash map of member lists, groups in first-appearance order.
    pub(super) fn plain_group_solutions(
        &self,
        solutions: &[Binding],
        group_by: &[Expr],
        layout: &VarLayout,
    ) -> Groups {
        use std::collections::hash_map::Entry;
        let mut order: Vec<Vec<Option<u32>>> = Vec::new();
        let mut groups: HashMap<Vec<Option<u32>>, Vec<usize>> = HashMap::new();
        for (i, b) in solutions.iter().enumerate() {
            let key: Vec<Option<u32>> = group_by
                .iter()
                .map(|e| match e {
                    Expr::Var(v) => layout.index.get(v).and_then(|&vi| b[vi]),
                    e => self.eval_value(e, b, layout).map(|v| self.value_to_id(&v)),
                })
                .collect();
            match groups.entry(key.clone()) {
                Entry::Occupied(mut o) => o.get_mut().push(i),
                Entry::Vacant(v) => {
                    order.push(key);
                    v.insert(vec![i]);
                }
            }
        }
        if group_by.is_empty() && solutions.is_empty() {
            order.push(Vec::new());
            groups.insert(Vec::new(), Vec::new());
        }
        let mut members = Vec::new();
        let mut starts = vec![0];
        for key in &order {
            members.extend_from_slice(&groups[key]);
            starts.push(members.len());
        }
        Groups { members, starts }
    }

    /// The plain sort (before `aggregate`): every key computed per row,
    /// then a stable sort comparing them.
    pub(super) fn plain_sort_solutions(
        &self,
        solutions: &mut [Binding],
        order_by: &[OrderCondition],
        layout: &VarLayout,
    ) {
        let keys: Vec<Vec<_>> = solutions
            .iter()
            .map(|s| {
                order_by
                    .iter()
                    .map(|cond| order_key(&self.eval_value(&cond.expr, s, layout)))
                    .collect()
            })
            .collect();
        let mut perm: Vec<usize> = (0..solutions.len()).collect();
        perm.sort_by(|&a, &b| {
            for (k, cond) in order_by.iter().enumerate() {
                let ord = keys[a][k].cmp(&keys[b][k]);
                let ord = if cond.descending { ord.reverse() } else { ord };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        let sorted: Vec<Binding> = perm
            .iter()
            .map(|&i| std::mem::take(&mut solutions[i]))
            .collect();
        for (slot, b) in solutions.iter_mut().zip(sorted) {
            *slot = b;
        }
    }
}

/// Evaluates with the plain algorithms on this thread while it lives.
struct Plain;

impl Plain {
    fn on() -> Plain {
        PLAIN.with(|p| p.set(true));
        Plain
    }
}

impl Drop for Plain {
    fn drop(&mut self) {
        PLAIN.with(|p| p.set(false));
    }
}

/// SplitMix64: deterministic test data.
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

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

fn ex(local: &str) -> Term {
    Term::iri(format!("http://ex/{local}"))
}

fn typed(v: &str, dt: &str) -> Term {
    Term::typed_literal(v, format!("{XSD}{dt}"))
}

/// The objects the data draws from: IRIs, a plain literal with an IRI's
/// lexical form, language strings, numbers of every kind (equal values with
/// different terms, NaN, ±0, ±INF, a big integer), booleans, dates and
/// blank nodes.
fn objects() -> Vec<Term> {
    let mut v: Vec<Term> = (0..6).map(|i| ex(&format!("e{i}"))).collect();
    v.extend([
        Term::plain_literal("http://ex/e1"),
        Term::plain_literal("a"),
        Term::plain_literal("b"),
        Term::Literal {
            value: "a".into(),
            datatype: None,
            lang: Some("en".into()),
        },
        typed("1", "integer"),
        typed("01", "integer"),
        typed("2", "integer"),
        typed("-3", "integer"),
        typed("99999999999999999999", "integer"),
        typed("1.0", "decimal"),
        typed("1.50", "decimal"),
        typed("NaN", "double"),
        typed("INF", "double"),
        typed("-INF", "double"),
        typed("0.0e0", "double"),
        typed("-0.0e0", "double"),
        typed("1.5", "float"),
        typed("true", "boolean"),
        typed("2020-01-01T00:00:00Z", "dateTime"),
        Term::blank("b1"),
        Term::blank("b2"),
    ]);
    v
}

/// A randomized dataset: subjects `e0`…`e7`, predicates `:p :q :r :s`, the
/// [`objects`]; `:one` with one object for some of the subjects and `:key`
/// with one subject for some of the objects; and a named graph `:g` with a
/// few triples.
fn data(seed: u64, n: usize) -> (Dictionary, TripleStore, BTreeMap<u32, TripleStore>) {
    let mut rng = Rng(seed);
    let mut dict = Dictionary::new();
    let objs = objects();
    let preds = ["p", "q", "r", "s"];
    let triple = |dict: &mut Dictionary, rng: &mut Rng| {
        let s = ex(&format!("e{}", rng.below(8)));
        let p = ex(preds[rng.below(preds.len())]);
        // Skewed: low objects are common, so groups have many ties.
        let spread = 1 + rng.below(objs.len());
        let o = &objs[rng.below(spread)];
        IdTriple::new(
            dict.intern_term(&s),
            dict.intern_predicate(&p.dict_key()),
            dict.intern_term(o),
        )
    };
    let mut ids: Vec<IdTriple> = (0..n).map(|_| triple(&mut dict, &mut rng)).collect();
    let (one, key) = (ex("one"), ex("key"));
    for i in [0, 1, 3, 4, 6] {
        let e = dict.intern_term(&ex(&format!("e{i}")));
        let p = dict.intern_predicate(&one.dict_key());
        ids.push(IdTriple::new(e, p, dict.intern_term(&objs[rng.below(3)])));
        let p = dict.intern_predicate(&key.dict_key());
        let s = dict.intern_term(&ex(&format!("e{}", rng.below(3))));
        ids.push(IdTriple::new(s, p, dict.intern_term(&objs[i])));
    }
    let named_ids: Vec<IdTriple> = (0..n / 4).map(|_| triple(&mut dict, &mut rng)).collect();
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    let mut g = TripleStore::new();
    g.bulk_load(named_ids);
    let gid = dict.intern_term(&ex("g"));
    let mut named = BTreeMap::new();
    named.insert(gid, g);
    (dict, store, named)
}

/// The adversarial battery (without `PREFIX`); each is also run with the
/// solution modifiers of [`MODIFIERS`] appended (or put in place of a `$`,
/// before a trailing `VALUES`).
const SHAPES: &[&str] = &[
    // COUNT(*) alone: store counts, streamed counts.
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :nope ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(*) AS ?c) (COUNT(*) AS ?d) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?s }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?s }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?s ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { :e1 :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p :e1 }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?x }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :q ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o FILTER(isLiteral(?o)) }",
    "SELECT (COUNT(*) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p/:q ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s (:p|:q)+ ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { VALUES ?x { 1 2 3 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o MINUS { ?s :q ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { SELECT ?s WHERE { ?s :p ?o } LIMIT 3 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o BIND(BNODE() AS ?b) }",
    "SELECT DISTINCT (COUNT(*) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } HAVING (COUNT(*) > 3)",
    "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { ?s :p ?o }",
    "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :p ?o } }",
    "SELECT (COUNT(DISTINCT *) AS ?c) (COUNT(*) AS ?n) WHERE { ?s ?p [] }",
    "SELECT (COUNT(*) AS ?c) (SUM(1) AS ?d) WHERE { ?s :p ?o }",
    // COUNT(?v) / COUNT(DISTINCT ?v) on ids.
    "SELECT (COUNT(?o) AS ?c) (COUNT(DISTINCT ?o) AS ?d) WHERE { ?s :p ?o }",
    "SELECT ?s (COUNT(?o) AS ?c) (COUNT(DISTINCT ?o) AS ?d) WHERE { ?s ?p ?o } GROUP BY ?s",
    "SELECT ?s (COUNT(?p) AS ?c) (COUNT(DISTINCT ?p) AS ?d) WHERE { ?s ?p ?o } GROUP BY ?s",
    "SELECT (COUNT(?x) AS ?c) (COUNT(DISTINCT ?x) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
    "SELECT (COUNT(?nope) AS ?c) WHERE { ?s :p ?o }",
    "SELECT ?o (COUNT(?x) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :q ?x } } GROUP BY ?o",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) (COUNT(?k) AS ?d) WHERE { ?s ?p ?o BIND(STR(?o) AS ?k) }",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) WHERE { ?s ?p ?o BIND(IF(isIRI(?o), ?o, STR(?o)) AS ?k) }",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) WHERE { VALUES ?k { \"a\" <http://ex/e1> \"http://ex/e1\" \"zz\" 1 01 } }",
    "SELECT (COUNT(DISTINCT ?p) AS ?c) WHERE { { SELECT ?p WHERE { ?s ?p ?o } } }",
    "SELECT ?s (COUNT(DISTINCT ?p) AS ?c) WHERE { ?s ?p ?o . ?o ?p ?x } GROUP BY ?s",
    "SELECT ?g (COUNT(?o) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g",
    // GROUP BY keys: one, two, three, expressions, unbound, mixed kinds.
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c)",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?o)",
    "SELECT ?s ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ?o ORDER BY ?c ?s",
    "SELECT ?s ?p ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o . ?s :q ?x } GROUP BY ?s ?p ?o ORDER BY DESC(?c) ?o",
    "SELECT ?k (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (STR(?o) AS ?k) ORDER BY ?k",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY (DATATYPE(?o)) ORDER BY DESC(?c)",
    "SELECT ?x (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } } GROUP BY ?x ORDER BY DESC(?c) ?x",
    "SELECT ?x (COUNT(*) AS ?c) WHERE { { ?s :p ?x } UNION { ?s :q ?o } } GROUP BY ?x ORDER BY ?x",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY DESC(?c) ?p",
    "SELECT ?p (COUNT(DISTINCT ?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?p",
    "SELECT ?o (SUM(?o) AS ?t) (AVG(?o) AS ?a) (MIN(?o) AS ?lo) (MAX(?o) AS ?hi) \
     WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?t) ?o",
    "SELECT ?s (SAMPLE(?o) AS ?x) (GROUP_CONCAT(STR(?o); SEPARATOR=\",\") AS ?all) \
     WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o HAVING (COUNT(*) > 1) ORDER BY DESC(?c) ?o",
    "SELECT ?o WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(COUNT(?s)) ?o",
    "SELECT ?o ((COUNT(?s) * -1) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?n (STR(?o))",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (?c * 2) DESC(STR(?o))",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (xsd:string(?c)) ?o",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY (EXISTS { ?o :p ?z }) DESC(?c) ?o",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?c $ VALUES ?c { 1 2 3 }",
    "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o $ \
     VALUES ?o { <http://ex/e1> \"a\" 1 UNDEF }",
    "SELECT ?o ?v (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?v DESC(?c) ?o $ \
     VALUES ?v { 1 2 }",
    "SELECT DISTINCT ?c WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) \
     ",
    "SELECT DISTINCT (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c)",
    "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s ?p ?o FILTER(isNumeric(?o)) } GROUP BY ?s \
     ORDER BY DESC(SUM(?o)) ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) (?o + 0)",
    "SELECT ?g ?s (COUNT(*) AS ?c) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g ?s ORDER BY DESC(?c) ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY ?nope DESC(?c) ?o",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o LIMIT 9 } } \
     GROUP BY ?s ORDER BY DESC(?c) ?s",
    // ORDER BY without grouping (the keyed sort).
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o ?s",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY DESC(?o) ?s",
    "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY ?p DESC(?s) ?o",
    "SELECT ?s ?o ?x WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } } ORDER BY ?x ?o",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY (STR(?o)) DESC(?s)",
    "SELECT ?s ?o (STR(?o) AS ?k) WHERE { ?s ?p ?o } ORDER BY ?k ?s",
    "SELECT * WHERE { ?s ?p ?o BIND(STR(?o) AS ?k) } ORDER BY DESC(?k) ?s ?p",
    // Review: COUNT(*) inside GRAPH (the named graph's own store counts),
    // anonymous variables, a constant object, an IRI that names no
    // predicate, a trailing VALUES (joined after grouping: no shortcut),
    // a mixed predicate variable, nested OPTIONALs, inside EXISTS / ASK /
    // a join.
    "SELECT (COUNT(*) AS ?c) WHERE { GRAPH :g { ?s :p ?o } }",
    "SELECT ?c WHERE { GRAPH :g { SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } } }",
    "SELECT ?g ?c WHERE { GRAPH ?g { SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o } } }",
    "SELECT (COUNT(*) AS ?c) WHERE { [] :p [] }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p \"a\" }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :e1 ?o }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o FILTER(true) }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o . ?p ?q ?x }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } $ VALUES ?x { 1 2 }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } $ VALUES ?c { 3 7 11 }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x OPTIONAL { ?x :r ?y } } }",
    "SELECT ?s WHERE { ?s :p ?o FILTER EXISTS { SELECT (COUNT(*) AS ?c) WHERE { ?s :q ?x } } }",
    "SELECT ?s WHERE { ?s :p ?o \
     FILTER NOT EXISTS { { SELECT (COUNT(*) AS ?c) WHERE { ?s :q ?x } } FILTER(?c = 0) } }",
    "SELECT * WHERE { ?s :q ?o { SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } } }",
    // Review: COUNT(?v) over a variable a nested OPTIONAL leaves unbound,
    // a mixed predicate variable (entity-space ids, VALUES terms that are
    // and are not predicates), UNION branches binding IRIs, literals and
    // computed terms equal to dictionary terms, a copy of a predicate.
    "SELECT (COUNT(?y) AS ?c) (COUNT(DISTINCT ?y) AS ?d) \
     WHERE { ?s :p ?o OPTIONAL { ?o :q ?x OPTIONAL { ?x :r ?y } } }",
    "SELECT (COUNT(DISTINCT ?p) AS ?c) (COUNT(?p) AS ?d) \
     WHERE { { ?s ?p ?o } UNION { VALUES ?p { :p :q :zz :e1 } } }",
    "SELECT (COUNT(DISTINCT ?p) AS ?c) (COUNT(?p) AS ?d) WHERE { ?s ?p ?o . ?p ?q ?x }",
    "SELECT (COUNT(DISTINCT ?x) AS ?c) (COUNT(?x) AS ?d) WHERE { { ?s :p ?x } UNION { ?x :q ?o } \
     UNION { BIND(:e1 AS ?x) } UNION { BIND(\"a\" AS ?x) } UNION { BIND(STR(:e1) AS ?x) } }",
    "SELECT (COUNT(DISTINCT ?k) AS ?c) (COUNT(?k) AS ?d) WHERE { ?s ?p ?o BIND(?p AS ?k) }",
    "SELECT (COUNT(?x) AS ?c) (COUNT(DISTINCT ?x) AS ?d) (COUNT(*) AS ?n) \
     WHERE { VALUES ?x { 1 01 1.0 \"1\" :e1 UNDEF 1 } }",
    "SELECT (COUNT(DISTINCT ?g) AS ?c) (COUNT(?s) AS ?d) WHERE { GRAPH ?g { ?s ?p ?o } }",
    "SELECT (COUNT(DISTINCT ?o) AS ?c) (COUNT(*) AS ?n) WHERE { ?s :p ?o }",
    "SELECT (COUNT(DISTINCT ?b) AS ?c) WHERE { ?s :p ?o BIND(BNODE() AS ?b) }",
    "SELECT (COUNT(DISTINCT ?o) AS ?c) WHERE { ?s ?p ?o FILTER(?p != :q) }",
    "SELECT (COUNT(?o) AS ?c) (COUNT(DISTINCT ?o) AS ?d) WHERE { ?s (:p|:q)+ ?o }",
    "SELECT (COUNT(DISTINCT ?s) AS ?c) (COUNT(*) AS ?n) WHERE { ?s :p* ?o }",
    "SELECT (COUNT(DISTINCT ?o) AS ?c) WHERE { ?s :p ?o MINUS { ?s :q ?o } }",
    "SELECT (COUNT(?x) AS ?c) WHERE { { SELECT ?x WHERE { ?s :p ?x } ORDER BY DESC(?x) LIMIT 3 } }",
    "SELECT (COUNT(*) AS ?c) (COUNT(?x) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
    "SELECT (COUNT(?o) AS ?o) (COUNT(*) AS ?n) WHERE { ?s :p ?o }",
    "SELECT ?k (COUNT(*) AS ?c) WHERE { ?s ?p ?o BIND(?p AS ?k) } GROUP BY ?k ORDER BY DESC(?c) ?k",
    // Counts of one pattern from the store's statistics: every count over
    // every shape, a variable the pattern does not bind, unknown constants,
    // a literal predicate, a repeated variable; all-variable, constant ends.
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(DISTINCT ?p) AS ?b) (COUNT(DISTINCT ?o) AS ?c) \
     (COUNT(*) AS ?d) (COUNT(?s) AS ?e) (COUNT(?p) AS ?f) (COUNT(?o) AS ?g) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(DISTINCT ?p) AS ?b) WHERE { ?s ?p ?o }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(DISTINCT ?o) AS ?b) (COUNT(?s) AS ?c) \
     (COUNT(?nope) AS ?d) (COUNT(DISTINCT ?nope) AS ?e) WHERE { ?s :p ?o }",
    "SELECT (COUNT(DISTINCT ?o) AS ?a) (COUNT(?o) AS ?b) (COUNT(*) AS ?c) WHERE { :e1 :p ?o }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(?s) AS ?b) (COUNT(*) AS ?c) WHERE { ?s :p :e1 }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(?s) AS ?b) WHERE { ?s :q \"a\" }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(*) AS ?b) WHERE { ?s :nope ?o }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(*) AS ?b) WHERE { ?s :p :nope }",
    "SELECT (COUNT(DISTINCT ?o) AS ?a) (COUNT(?s) AS ?b) WHERE { :nope ?p ?o }",
    "SELECT (COUNT(DISTINCT ?p) AS ?a) (COUNT(?p) AS ?b) WHERE { :e1 ?p ?o }",
    "SELECT (COUNT(DISTINCT ?p) AS ?a) (COUNT(*) AS ?b) WHERE { ?s ?p :e1 }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) WHERE { ?s :p ?s }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(DISTINCT ?p) AS ?b) WHERE { ?s ?p ?p }",
    "SELECT (COUNT(DISTINCT ?s) AS ?a) WHERE { GRAPH :g { ?s :p ?o } }",
    "SELECT ?g ?a WHERE { GRAPH ?g { SELECT (COUNT(DISTINCT ?o) AS ?a) WHERE { ?s ?p ?o } } }",
    "SELECT * WHERE { ?s :q ?o { SELECT (COUNT(DISTINCT ?s) AS ?c) WHERE { ?s :p ?o } } }",
    // OPTIONALs at the end that change no count: `:one` is single-valued
    // per subject, `:key` per object, `:p` neither way; a constant end, both
    // ends given, an unknown predicate; after a join, a UNION, a BIND, a
    // path, VALUES; and the ones that have to be evaluated: a counted new
    // variable, one that occurs before, a FILTER, a variable that is not
    // always bound, a mixed one, two OPTIONALs sharing a variable, more than
    // one pattern, a variable predicate, no shared variable.
    "SELECT (COUNT(*) AS ?c) (COUNT(DISTINCT ?s) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) (COUNT(?o) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } \
     OPTIONAL { ?o :one ?y } OPTIONAL { ?z :key ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :key ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?x :one ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :q :e1 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { :e1 :q ?s } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :q ?o } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :q ?s } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :nope ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?y OPTIONAL { ?y :one ?x } }",
    "SELECT (COUNT(DISTINCT ?s) AS ?c) WHERE { { ?s :p ?o } UNION { ?s :q ?o } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { ?s :p ?o } UNION { ?o :q ?t } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o BIND(?o AS ?b) OPTIONAL { ?b :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s (:p|:q)+ ?o OPTIONAL { ?o :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { VALUES ?s { :e1 :e1 \"a\" :zz } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { VALUES ?s { :e1 UNDEF } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { SELECT ?s WHERE { ?s :p ?o } LIMIT 5 } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o MINUS { ?s :q ?o } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) (COUNT(?x) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(DISTINCT ?x) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :q ?x } OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } OPTIONAL { ?x :q ?y } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :q ?y } OPTIONAL { ?y :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x FILTER(isIRI(?x)) } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } FILTER(!BOUND(?x)) }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o OPTIONAL { ?p :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x . ?x :q ?y } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s ?q ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?y :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?x :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { OPTIONAL { ?s :one ?x } }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } } GROUP BY ?s",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } } HAVING (COUNT(?x) > 2)",
    // GROUP BY one variable of one pattern, read from an index: by object,
    // by subject, by predicate; every count; HAVING over counts, and over an
    // alias and the variable (not taken); expressions over counts, aliases
    // and constants, an alias used before it is bound; keys over the size
    // only (ties), the variable, functions of either, the ungrouped variable
    // and both (not taken); an ungrouped projection (an error), an unknown
    // predicate; repeated and mixed variables; in GRAPH and in a join.
    "SELECT ?o (COUNT(?s) AS ?c) (COUNT(DISTINCT ?s) AS ?d) (COUNT(?o) AS ?e) \
     (COUNT(DISTINCT ?o) AS ?f) (COUNT(*) AS ?g) WHERE { ?s :p ?o } GROUP BY ?o",
    "SELECT ?s (COUNT(?s) AS ?c) (COUNT(DISTINCT ?s) AS ?d) (COUNT(?o) AS ?e) \
     (COUNT(DISTINCT ?o) AS ?f) (COUNT(*) AS ?g) WHERE { ?s :p ?o } GROUP BY ?s",
    "SELECT ?p (COUNT(?s) AS ?c) (COUNT(DISTINCT ?p) AS ?d) (COUNT(?o) AS ?e) (COUNT(*) AS ?g) \
     WHERE { ?s ?p ?o } GROUP BY ?p",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ORDER BY ?c DESC(?s)",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?s ORDER BY DESC(?c)",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?c",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY DESC(STR(?p))",
    "SELECT ?p (COUNT(DISTINCT ?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?c",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?o) ?c",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?c DESC(STR(?o)) ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (isIRI(?o)) DESC(?c)",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (?o + 1) (DATATYPE(?o))",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (1) DESC(COUNT(?s) / 2)",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY (CONCAT(STR(?c), STR(?o)))",
    "SELECT ?o ?o WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(COUNT(*)) DESC(?o)",
    "SELECT ?o WHERE { ?s :p ?o } GROUP BY ?o",
    "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?o",
    "SELECT DISTINCT (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?c)",
    "SELECT DISTINCT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o HAVING (COUNT(?s) > 1) ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o \
     HAVING (COUNT(*) > 1) (COUNT(DISTINCT ?s) < 5 && COUNT(DISTINCT ?o) = 1)",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o HAVING (1 / 0) ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o HAVING (?c > 1) ORDER BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o HAVING (isIRI(?o)) ORDER BY ?o",
    "SELECT ?o (COUNT(?s) * -1 AS ?n) (?n / 2 AS ?m) (STR(?m) AS ?t) (\"x\" AS ?k) (1 / 0 AS ?e) \
     WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?m ?t ?e ?k ?o",
    "SELECT ?o (?m + 1 AS ?n) (COUNT(*) AS ?m) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?n ?o",
    "SELECT ?o (STR(?o) AS ?t) (COUNT(*) AS ?m) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?t ?m",
    "SELECT ?o (COUNT(*) AS ?s) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?s",
    "SELECT ?o (SUM(1) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o ORDER BY ?c",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?nope",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :nope ?o } GROUP BY ?o ORDER BY ?c",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :e1 ?o } GROUP BY ?s HAVING (COUNT(*) = 0)",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s :p ?s } GROUP BY ?s",
    "SELECT ?s (COUNT(*) AS ?c) WHERE { ?s ?p ?p } GROUP BY ?s",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?p ?p ?o } GROUP BY ?p",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { :e1 :p ?o } GROUP BY ?o",
    "SELECT ?p (COUNT(*) AS ?c) WHERE { :e1 ?p ?o } GROUP BY ?p",
    "SELECT * WHERE { GRAPH ?g { SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY DESC(?c) ?o LIMIT 2 } }",
    "SELECT * WHERE { ?s :q ?o { SELECT ?o (COUNT(*) AS ?c) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY DESC(?c) LIMIT 4 } }",
    // ORDER BY keys of a sub-SELECT the outer query cannot see: a count that
    // is the first key, the second, none, two of them; used in an expression,
    // HAVING, GROUP BY, ORDER BY, a UNION-free nesting; no column used, no
    // cut; and what keeps the keys: a used term, SELECT *, an ungrouped
    // sub-SELECT's column, COUNT(DISTINCT *), EXISTS, a key with effects,
    // DISTINCT, VALUES, an alias of another kind or a WHERE variable, a join.
    "SELECT (SUM(?n) AS ?t) (COUNT(*) AS ?c) WHERE { { SELECT ?o (COUNT(*) AS ?n) \
     WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 6 } }",
    "SELECT ?n WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY ?n (STR(?o)) ?o LIMIT 5 OFFSET 2 } }",
    "SELECT ?n WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY ?o ?n (STR(?o)) LIMIT 5 } }",
    "SELECT ?n ?m WHERE { { SELECT ?s (COUNT(*) AS ?n) (COUNT(DISTINCT ?o) AS ?m) \
     WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?m DESC(?n) DESC(?s) LIMIT 5 } }",
    "SELECT ?n (SAMPLE(?m) AS ?x) WHERE { { SELECT ?s (COUNT(*) AS ?n) (COUNT(DISTINCT ?o) AS ?m) \
     WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?m DESC(?s) LIMIT 5 } } GROUP BY ?n",
    "SELECT ((?n + 1) AS ?m) WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o } } ORDER BY DESC(?n)",
    "SELECT ?n (COUNT(*) AS ?c) WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } \
     GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 9 } } GROUP BY ?n HAVING (SUM(?n) > 1)",
    "SELECT (COUNT(*) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o LIMIT 7 } }",
    "SELECT (COUNT(*) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o ?s } }",
    "SELECT (COUNT(DISTINCT ?o) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o ?s } }",
    "SELECT (COUNT(DISTINCT ?o) AS ?c) WHERE { { SELECT ?s ?o WHERE { ?s ?p ?o } \
     ORDER BY ?o ?s LIMIT 9 } }",
    "SELECT (GROUP_CONCAT(STR(?o); SEPARATOR=\",\") AS ?all) WHERE { { SELECT ?s ?o \
     WHERE { ?s ?p ?o } ORDER BY ?o ?s } }",
    "SELECT ?o WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o LIMIT 5 } }",
    "SELECT * WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o LIMIT 5 } }",
    "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } \
     GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 9 } }",
    "SELECT ?n (EXISTS { ?o :p ?z } AS ?e) WHERE { { SELECT ?o (COUNT(*) AS ?n) \
     WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 9 } }",
    "SELECT ?n WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) (EXISTS { ?o :p ?z }) LIMIT 9 } }",
    "SELECT ?n WHERE { { SELECT DISTINCT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o LIMIT 9 } }",
    "SELECT ?n WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o LIMIT 9 VALUES ?o { :e1 :e2 \"a\" } } }",
    "SELECT ?n WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?n) ?o LIMIT 9 } } $ VALUES ?n { 1 2 3 }",
    "SELECT ?n WHERE { { SELECT ?s (SUM(?o) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?s \
     ORDER BY DESC(?n) ?s LIMIT 9 } }",
    "SELECT ?m WHERE { { SELECT ?s (MAX(?o) AS ?m) WHERE { ?s ?p ?o } GROUP BY ?s \
     ORDER BY DESC(?m) ?s LIMIT 9 } }",
    "SELECT ?s WHERE { { SELECT ?o (COUNT(*) AS ?s) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?s) ?o LIMIT 9 } }",
    "SELECT ?n WHERE { ?s :one ?x { SELECT ?s (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?s \
     ORDER BY DESC(?n) ?s LIMIT 3 } }",
    "SELECT ?n WHERE { { SELECT ?n ?o WHERE { { SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } \
     GROUP BY ?o ORDER BY DESC(?n) ?o LIMIT 9 } } ORDER BY ?n ?o LIMIT 4 } }",
    // Review: group-row keys on a predicate column, a term from MIN/MAX,
    // a boolean and an IF key, COUNT(DISTINCT) in ORDER BY, GROUP BY
    // without an aggregate.
    "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY DESC(?p)",
    "SELECT ?s (MAX(?o) AS ?m) WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY DESC(?m) ?s",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (?c > 2) DESC(STR(?o))",
    "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o \
     ORDER BY DESC(?c) (IF(isIRI(?o), 0, 1)) ?o",
    "SELECT ?o WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(COUNT(DISTINCT ?s)) DESC(?o)",
    "SELECT ?o ?s WHERE { ?s ?p ?o } GROUP BY ?o ?s ORDER BY DESC(?o) ?s",
    // Review: the streaming heap without grouping — DISTINCT (eager), keys
    // with effects (eager), an expression key, a predicate column, an
    // unknown variable, CONSTRUCT.
    "SELECT DISTINCT ?o WHERE { ?s ?p ?o } ORDER BY DESC(?o)",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY (xsd:string(?o)) ?s",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY (EXISTS { ?o :p ?z }) ?o ?s",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY (?o + 1) DESC(?s)",
    "SELECT ?s ?p WHERE { ?s ?p ?o } ORDER BY DESC(?p) ?s",
    "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?nope ?o",
    "CONSTRUCT { ?s :x ?o } WHERE { ?s ?p ?o } ORDER BY DESC(?o) ?s",
];

/// More shapes, run without solution modifiers (`ASK` takes none).
const ONCE: &[&str] = &[
    "ASK { { SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?x } } FILTER(?c > 2) }",
    "ASK { { SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o } } FILTER(?c = 0) }",
    "ASK { ?s :p ?o FILTER EXISTS { { SELECT (COUNT(?x) AS ?c) WHERE { ?s :q ?x } } FILTER(?c > 1) } }",
];

/// Solution modifiers appended to each shape.
const MODIFIERS: &[&str] = &[
    "",
    " LIMIT 3",
    " LIMIT 1 OFFSET 2",
    " LIMIT 0",
    " OFFSET 1",
    " LIMIT 5000",
];

const PREFIX: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The Top-K settings each query runs under.
const SETTINGS: [TopKOptions; 4] = [
    TopKOptions::NONE,
    TopKOptions {
        early_termination: true,
        bounded_heap: false,
        dpb: DpbMode::Off,
    },
    TopKOptions {
        early_termination: false,
        bounded_heap: true,
        dpb: DpbMode::Off,
    },
    TopKOptions::ALL,
];

fn run(
    dict: &Dictionary,
    store: &TripleStore,
    named: &BTreeMap<u32, TripleStore>,
    q: &str,
    opts: TopKOptions,
) -> (std::result::Result<QueryResult, String>, EvalStats) {
    let query = parse(q).unwrap_or_else(|e| panic!("parse error {e} in {q}"));
    let ev = Evaluator::new(dict, store)
        .with_named(named)
        .with_topk_options(opts);
    let r = ev.evaluate(&query).map_err(|e| e.to_string());
    (r, ev.stats())
}

#[test]
fn the_fast_paths_return_the_plain_rows_in_the_plain_order() {
    let mut checked = 0;
    for seed in 1..=6u64 {
        let (dict, store, named) = data(seed, 40 + 25 * seed as usize);
        let shapes = SHAPES
            .iter()
            .flat_map(|shape| MODIFIERS.iter().map(move |m| (*shape, *m)))
            .chain(ONCE.iter().map(|shape| (*shape, "")));
        for (shape, m) in shapes {
            let q = if shape.contains('$') {
                format!("{PREFIX}{}", shape.replace('$', m))
            } else {
                format!("{PREFIX}{shape}{m}")
            };
            let expected = {
                let _plain = Plain::on();
                run(&dict, &store, &named, &q, TopKOptions::NONE).0
            };
            // BNODE() labels differ per evaluation: compare the rest.
            if shape.contains("BNODE") {
                let got = run(&dict, &store, &named, &q, TopKOptions::ALL).0;
                assert_eq!(got.is_ok(), expected.is_ok(), "{q}");
                continue;
            }
            for opts in SETTINGS {
                let (got, _) = run(&dict, &store, &named, &q, opts);
                assert_eq!(got, expected, "seed {seed}, {opts:?}:\n{q}");
                checked += 1;
            }
        }
    }
    assert!(checked > 1000, "{checked} runs compared");
}

/// Two NaN keys tie, whatever their datatypes: `ORDER BY` keeps such rows in
/// solution order, sorted as a whole or by a heap. (The ranks of the full
/// sort told `"NaN"^^xsd:double` and `"NaN"^^xsd:float` apart — NaN is not
/// `==` to itself — and ordered the rows by them.)
#[test]
fn nan_keys_of_different_datatypes_tie() {
    let (dict, store, named) = data(1, 40);
    let nan = ["\"NaN\"^^xsd:double", "\"NaN\"^^xsd:float"];
    let rows: String = (0..40)
        .map(|i| {
            let v = if i % 5 == 4 {
                format!("{i}")
            } else {
                nan[i % 2].into()
            };
            format!("({v} {i}) ")
        })
        .collect();
    for order in ["?v", "DESC(?v)", "?v DESC(?i)"] {
        let q = |m: &str| {
            format!("{PREFIX}SELECT ?i WHERE {{ VALUES (?v ?i) {{ {rows}}} }} ORDER BY {order}{m}")
        };
        for m in ["", " LIMIT 7", " LIMIT 39", " LIMIT 5 OFFSET 11"] {
            let expected = {
                let _plain = Plain::on();
                run(&dict, &store, &named, &q(m), TopKOptions::NONE).0
            };
            for opts in SETTINGS {
                let (got, _) = run(&dict, &store, &named, &q(m), opts);
                assert_eq!(got, expected, "{opts:?}: ORDER BY {order}{m}");
            }
        }
    }
}

/// The fast paths' work counters, on one dataset.
fn stats_of(q: &str, opts: TopKOptions) -> (QueryResult, EvalStats) {
    let (dict, store, named) = data(7, 400);
    let (r, stats) = run(&dict, &store, &named, &format!("{PREFIX}{q}"), opts);
    (r.expect("query runs"), stats)
}

/// Every count over one triple pattern comes from the store's statistics:
/// no BGP is evaluated and nothing is streamed.
#[test]
fn counts_of_one_pattern_come_from_the_statistics() {
    for (q, binds) in [
        ("SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o }", 50),
        ("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }", 50),
        ("SELECT (COUNT(DISTINCT ?p) AS ?c) WHERE { ?s ?p ?o }", 50),
        (
            "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(DISTINCT ?o) AS ?b) (COUNT(?p) AS ?c) \
             WHERE { ?s ?p ?o }",
            50,
        ),
        (
            "SELECT (COUNT(?o) AS ?a) (COUNT(DISTINCT ?o) AS ?b) (COUNT(DISTINCT ?s) AS ?c) \
             (COUNT(*) AS ?n) (COUNT(?nope) AS ?z) WHERE { ?s :p ?o }",
            50,
        ),
        (
            "SELECT (COUNT(DISTINCT ?o) AS ?a) (COUNT(*) AS ?b) WHERE { :e1 :p ?o }",
            2,
        ),
        (
            "SELECT (COUNT(DISTINCT ?s) AS ?a) (COUNT(?s) AS ?b) WHERE { ?s :p :e1 }",
            2,
        ),
        // A constant the dictionary does not have.
        ("SELECT (COUNT(DISTINCT ?o) AS ?a) WHERE { ?s :nope ?o }", 0),
        ("SELECT (COUNT(DISTINCT ?p) AS ?a) WHERE { :nope ?p ?o }", 0),
    ] {
        let (fast, stats) = stats_of(q, TopKOptions::ALL);
        let (full, full_stats) = stats_of(q, TopKOptions::NONE);
        assert_eq!(fast, full, "{q}");
        assert_eq!(stats.index_counts, 1, "{q}");
        assert_eq!(stats.bgp_bindings, 0, "{q}: no BGP was evaluated");
        assert_eq!(stats.streamed, 0, "{q}");
        assert_eq!(full_stats.index_counts, 0, "{q}");
        assert!(
            full_stats.bgp_bindings >= binds,
            "{q}: the full count binds"
        );
    }
    // One count without a statistic: all are streamed.
    for q in [
        "SELECT (COUNT(DISTINCT ?p) AS ?a) (COUNT(*) AS ?b) WHERE { :e1 ?p ?o }",
        "SELECT (COUNT(DISTINCT ?s) AS ?a) WHERE { ?s ?p ?s }",
        "SELECT (COUNT(DISTINCT ?s) AS ?a) WHERE { ?s ?p ?p }",
        "SELECT (COUNT(DISTINCT ?s) AS ?a) WHERE { ?s :p ?o . ?o :q ?x }",
    ] {
        let (_, stats) = stats_of(q, TopKOptions::ALL);
        assert_eq!((stats.index_counts, stats.streamed), (0, 1), "{q}");
    }
}

/// An `OPTIONAL` that can change no count is not evaluated: over a
/// predicate with one object per subject (`:one`) or one subject per object
/// (`:key`), with a constant end, or between two variables the left side
/// binds. One that can is.
#[test]
fn optionals_that_change_no_count_are_not_evaluated() {
    // (WHERE, OPTIONALs left out, counted from the statistics)
    let left_out = [
        ("?s :p ?o OPTIONAL { ?s :one ?x }", 1, true),
        ("?s :p ?o OPTIONAL { ?x :key ?o }", 1, true),
        (
            "?s :p ?o OPTIONAL { ?s :one ?x } OPTIONAL { ?o :one ?y }",
            2,
            true,
        ),
        ("?s :p ?o OPTIONAL { ?s :q :e1 }", 1, true),
        ("?s :p ?o OPTIONAL { ?s :q ?o }", 1, true),
        ("?s :p ?o OPTIONAL { ?s :nope ?x }", 1, true),
        ("?s :p ?o . ?o :q ?y OPTIONAL { ?y :one ?x }", 1, false),
        // The one before it has to be evaluated.
        (
            "?s :p ?o OPTIONAL { ?o :q ?y } OPTIONAL { ?o :one ?x }",
            1,
            false,
        ),
    ];
    let evaluated = [
        "?s :p ?o OPTIONAL { ?s :q ?x }",
        "?s :p ?o OPTIONAL { ?s :key ?x }",
        "?s :p ?o OPTIONAL { ?x :one ?o }",
        "?s :p ?o OPTIONAL { ?s :one ?x FILTER(isIRI(?x)) }",
        "?s :p ?o OPTIONAL { ?s :q ?y } OPTIONAL { ?y :one ?x }",
        "?s :p ?o OPTIONAL { ?s :one ?x } OPTIONAL { ?s :q ?x }",
        "{ ?s :p ?o } UNION { ?o :q ?t } OPTIONAL { ?s :one ?x }",
        "?s ?p ?o OPTIONAL { ?p :one ?x }",
        "?s :p ?o OPTIONAL { ?y :one ?x }",
    ];
    let run = |q: &str| {
        let q = format!("SELECT (COUNT(*) AS ?c) (COUNT(DISTINCT ?s) AS ?d) WHERE {{ {q} }}");
        let (fast, stats) = stats_of(&q, TopKOptions::ALL);
        assert_eq!(fast, stats_of(&q, TopKOptions::NONE).0, "{q}");
        stats
    };
    for (q, skipped, stored) in left_out {
        let stats = run(q);
        assert_eq!(stats.skipped_optionals, skipped, "{q}");
        let counts = (stats.index_counts, stats.streamed);
        assert_eq!(counts, if stored { (1, 0) } else { (0, 1) }, "{q}");
    }
    for q in evaluated {
        let stats = run(q);
        // (From its runs, when it is an OPTIONAL of the same subject.)
        let counted = stats.streamed + stats.star_counts;
        assert_eq!((stats.skipped_optionals, counted), (0, 1), "{q}");
    }
    // A counted variable of the OPTIONAL.
    let q = "SELECT (COUNT(*) AS ?c) (COUNT(?x) AS ?d) WHERE { ?s :p ?o OPTIONAL { ?s :one ?x } }";
    assert_eq!(stats_of(q, TopKOptions::ALL).1.skipped_optionals, 0);
}

/// A distinct count that a transaction's changes make the store probe many
/// keys for is streamed instead: the probes cannot be cancelled. Once the
/// statistic is known, and for a few changes, it is read from the store.
#[test]
fn a_statistic_of_many_changed_keys_is_not_probed() {
    use crate::store::Overlay;
    let n = index_agg::STAT_PROBE_LIMIT as u32;
    let mut dict = Dictionary::new();
    let p = dict.intern_predicate(&ex("p").dict_key());
    let q = dict.intern_predicate(&ex("q").dict_key());
    let ids: Vec<u32> = (0..2 * n)
        .map(|i| dict.intern_term(&ex(&format!("e{i}"))))
        .collect();
    let mut base = TripleStore::new();
    base.bulk_load((0..n as usize).map(|i| IdTriple::new(ids[i], p, ids[i / 3])));
    let mut overlay = Overlay::new();
    let count = |overlay: &Overlay, q: &str| {
        let view = overlay.view(&base);
        let query = parse(&format!("{PREFIX}{q}")).unwrap();
        let ev = Evaluator::new(&dict, &view);
        let fast = ev.evaluate(&query).unwrap();
        let full = Evaluator::new(&dict, &view).with_topk_options(TopKOptions::NONE);
        assert_eq!(fast, full.evaluate(&query).unwrap(), "{q}");
        (ev.stats().index_counts, ev.stats().streamed)
    };
    let distinct = "SELECT (COUNT(DISTINCT ?s) AS ?c) (COUNT(*) AS ?n) WHERE { ?s :p ?o }";
    assert_eq!(count(&overlay, distinct), (1, 0));
    // `n` changed subjects: as many probes as are allowed; then one more.
    for i in 0..n as usize {
        assert!(overlay.insert(&base, IdTriple::new(ids[n as usize + i], p, ids[0])));
    }
    assert_eq!(count(&overlay, distinct), (1, 0));
    assert!(overlay.remove(&base, IdTriple::new(ids[7], p, ids[2])));
    assert_eq!(count(&overlay, distinct), (0, 1));
    // The plain counts need no probe, and neither does another predicate.
    for q in [
        "SELECT (COUNT(*) AS ?n) WHERE { ?s :p ?o }",
        "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s :q ?o }",
    ] {
        assert_eq!(count(&overlay, q), (1, 0), "{q}");
    }
    // Known by now (another reader asked): no probe is left.
    use crate::store::DistinctStat;
    let view = overlay.view(&base);
    let of_p = DistinctStat::SubjectsOf(p);
    assert_eq!(view.distinct_stat_probes(of_p), u64::from(n) + 1);
    assert_eq!(view.distinct_stat_probes(DistinctStat::SubjectsOf(q)), 0);
    assert_eq!(view.pred_distinct_subj(p), 2 * n as usize - 1);
    assert_eq!(view.distinct_stat_probes(of_p), 0);
    assert_eq!(count(&overlay, distinct), (1, 0));
    // An OPTIONAL is evaluated when telling would take the probes.
    let optional = "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o OPTIONAL { ?s :p ?x } }";
    let skipped = |overlay: &Overlay| {
        let view = overlay.view(&base);
        let ev = Evaluator::new(&dict, &view);
        ev.evaluate(&parse(&format!("{PREFIX}{optional}")).unwrap())
            .unwrap();
        ev.stats().skipped_optionals
    };
    assert_eq!(skipped(&overlay), 1);
    assert!(overlay.insert(&base, IdTriple::new(ids[7], p, ids[2])));
    assert!(overlay.remove(&base, IdTriple::new(ids[8], p, ids[2])));
    assert_eq!(skipped(&overlay), 0);
}

/// The `ORDER BY` keys of a sub-`SELECT` after those that decide every
/// column the outer query reads are not computed; where something else may
/// be read, all are.
#[test]
fn keys_nobody_can_see_are_not_computed() {
    let inner = "SELECT ?o (COUNT(*) AS ?n) WHERE { ?s :p ?o . ?s :q ?x } GROUP BY ?o ORDER BY";
    // (outer SELECT, keys and cut of the sub-SELECT, keys left out)
    for (outer, order, unseen) in [
        ("(SUM(?n) AS ?t)", "DESC(?n) ?o LIMIT 5", 1),
        ("?n", "?n (STR(?o)) ?o LIMIT 5 OFFSET 1", 2),
        ("?n", "?o ?n (STR(?o)) LIMIT 5", 1),
        ("(COUNT(*) AS ?c)", "DESC(?n) ?o LIMIT 5", 2),
        ("(1 AS ?one)", "DESC(?n) ?o OFFSET 5", 2),
        ("(COUNT(DISTINCT ?o) AS ?c)", "DESC(?n) ?o", 2),
        ("(COUNT(DISTINCT ?o) AS ?c)", "DESC(?n) ?o LIMIT 5", 0),
        ("?o", "DESC(?n) ?o LIMIT 5", 0),
        ("?n", "?o ?n LIMIT 5", 0),
        ("?n", "(?n + 0) ?o LIMIT 5", 0),
        ("*", "DESC(?n) ?o LIMIT 5", 0),
        ("(COUNT(DISTINCT *) AS ?c)", "DESC(?n) ?o LIMIT 5", 0),
        ("?n", "DESC(?n) (xsd:string(?o)) LIMIT 5", 0),
    ] {
        let q = format!("SELECT {outer} WHERE {{ {{ {inner} {order} }} }}");
        let (fast, stats) = stats_of(&q, TopKOptions::ALL);
        let (full, full_stats) = stats_of(&q, TopKOptions::NONE);
        assert_eq!(fast, full, "{q}");
        assert_eq!(stats.unseen_keys, unseen, "{q}");
        assert_eq!(full_stats.unseen_keys, 0, "{q}");
    }
    // A variable read by the outer query's other clauses.
    for (clauses, unseen) in [
        ("ORDER BY ?n", 1),
        ("ORDER BY ?o", 0),
        ("GROUP BY ?o", 0),
        ("HAVING (COUNT(?o) > 1)", 0),
        ("VALUES ?n { 1 }", 0),
    ] {
        let q = format!(
            "SELECT (SUM(1) AS ?t) WHERE {{ {{ {inner} DESC(?n) (STR(?o)) LIMIT 5 }} }} {clauses}"
        );
        let (_, stats) = stats_of(&q, TopKOptions::ALL);
        // (`ORDER BY` next to an aggregate reads the group's first solution.)
        assert_eq!(stats.unseen_keys, unseen, "{q}");
    }
}

#[test]
fn count_star_over_a_join_streams_without_storing() {
    let q = "SELECT (COUNT(*) AS ?c) WHERE { ?s :p ?o . ?o :q ?x }";
    let (fast, stats) = stats_of(q, TopKOptions::ALL);
    let (full, full_stats) = stats_of(q, TopKOptions::NONE);
    assert_eq!(fast, full);
    assert_eq!(stats.streamed, 1);
    assert_eq!(full_stats.streamed, 0);
}

/// Review: the set of a streamed `COUNT(DISTINCT ?v)` holds exactly the
/// ids a hash set holds, whatever their range: bitmap words and their
/// growth, both ends of each dictionary range and of the bitmaps, synthetic
/// ids, in random orders.
#[test]
fn the_distinct_id_set_is_a_set() {
    let edges = [
        0,
        1,
        63,
        64,
        65,
        4095,
        4096,
        ID_BITMAP_LIMIT - 1,
        ID_BITMAP_LIMIT,
        ID_BITMAP_LIMIT + 1,
        LITERAL_FIRST_ID - 1,
        LITERAL_FIRST_ID,
        LITERAL_FIRST_ID + 1,
        LITERAL_FIRST_ID + ID_BITMAP_LIMIT - 1,
        LITERAL_FIRST_ID + ID_BITMAP_LIMIT,
        2 * LITERAL_FIRST_ID - 1,
        2 * LITERAL_FIRST_ID,
        SYNTH_BASE,
        u32::MAX,
    ];
    let mut rng = Rng(7);
    for round in 0..8 {
        let mut ids: Vec<u32> = edges.to_vec();
        for _ in 0..4000 {
            let id = match rng.below(4) {
                0 => rng.below(1 << 14) as u32,
                1 => LITERAL_FIRST_ID + rng.below(1 << 14) as u32,
                2 => edges[rng.below(edges.len())],
                _ => rng.next() as u32,
            };
            ids.push(id);
        }
        if round % 2 == 1 {
            ids.reverse();
        }
        let mut set = IdSet::default();
        let mut reference: HashSet<u32> = HashSet::new();
        for id in ids {
            assert_eq!(set.insert(id), reference.insert(id), "{id}");
        }
    }
}

/// Review: a query whose only results are counts — `COUNT(?v)` and
/// `COUNT(DISTINCT ?v)` too, next to `COUNT(*)` — streams its solutions when
/// the store's statistics do not answer it; any other projection,
/// `COUNT(DISTINCT *)` or a count over an expression does not.
#[test]
fn count_only_queries_stream_their_solutions() {
    for q in [
        "SELECT (COUNT(DISTINCT ?p) AS ?c) WHERE { :e1 ?p ?o }",
        "SELECT (COUNT(?o) AS ?c) (COUNT(*) AS ?n) WHERE { ?s :p ?o FILTER(isIRI(?o)) }",
        "SELECT (COUNT(DISTINCT ?x) AS ?c) (COUNT(?x) AS ?d) \
         WHERE { ?s :p ?o OPTIONAL { ?o :q ?x } }",
        "SELECT (COUNT(?nope) AS ?c) WHERE { ?s :p ?o . ?o :q ?x }",
    ] {
        let (fast, stats) = stats_of(q, TopKOptions::ALL);
        let (full, full_stats) = stats_of(q, TopKOptions::NONE);
        assert_eq!(fast, full, "{q}");
        assert_eq!(stats.streamed, 1, "{q}");
        assert_eq!(full_stats.streamed, 0, "{q}");
        assert!(full_stats.bgp_bindings > 0, "{q}");
    }
    for q in [
        "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { ?s ?p ?o }",
        "SELECT (COUNT(DISTINCT *) AS ?c) WHERE { ?s ?p ?o . ?o ?q ?x }",
        "SELECT (COUNT(STR(?o)) AS ?c) WHERE { ?s ?p ?o }",
        "SELECT (COUNT(?o) AS ?c) (SUM(1) AS ?n) WHERE { ?s ?p ?o }",
        "SELECT (COUNT(?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?s",
        "SELECT (COUNT(*) AS ?c) (COUNT(?o) AS ?c) WHERE { ?s ?p ?o }",
    ] {
        let (_, stats) = stats_of(q, TopKOptions::ALL);
        assert_eq!(stats.streamed, 0, "{q}");
    }
}

#[test]
fn order_by_limit_after_group_by_keeps_a_heap() {
    let q =
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o LIMIT 3";
    let (fast, stats) = stats_of(q, TopKOptions::ALL);
    let (full, full_stats) = stats_of(q, TopKOptions::NONE);
    assert_eq!(fast, full);
    assert_eq!(stats.heap_topk, 1);
    assert_eq!(full_stats.heap_topk, 0);
    // Groups that are read from an index are cut without a heap.
    let (_, stats) = stats_of(&q.replace("?p", ":p"), TopKOptions::ALL);
    assert_eq!((stats.heap_topk, stats.index_groups), (0, 1));
    // Not when the heap would keep every group, nor with a key that has
    // effects, nor with DISTINCT.
    for q in [
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) LIMIT 500",
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY (xsd:string(?c)) LIMIT 3",
        "SELECT ?o (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o \
         ORDER BY (EXISTS { ?o :p ?z }) LIMIT 3",
        "SELECT DISTINCT ?c WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) LIMIT 2",
    ] {
        let (_, stats) = stats_of(q, TopKOptions::ALL);
        assert_eq!(stats.heap_topk, 0, "{q}");
    }
}

#[test]
fn the_group_heap_pays_only_when_it_keeps_few_rows() {
    // Keeps every possible row: no heap.
    assert!(!group_heap_pays(10, 10));
    assert!(!group_heap_pays(11, 10));
    // Small heaps always pay.
    assert!(group_heap_pays(9, 10));
    assert!(group_heap_pays(HEAP_SMALL, 1_000_000));
    // Large ones only when they keep at most an eighth of the rows.
    assert!(group_heap_pays(2000, 16_000));
    assert!(!group_heap_pays(2000, 15_999));
}

/// A cancel requested before the query starts is reported (the count
/// never runs).
#[test]
fn a_cancelled_streamed_count_reports_the_cancel() {
    let (dict, store, named) = data(9, 400);
    let q = parse(&format!(
        "{PREFIX}SELECT (COUNT(*) AS ?c) WHERE {{ ?s ?p ?o . ?o ?q ?x }}"
    ))
    .unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    let ev = Evaluator::new(&dict, &store)
        .with_named(&named)
        .with_cancel(cancel);
    assert!(matches!(ev.evaluate(&q), Err(GStoreError::Cancelled)));
}

/// Review (G5): the streamed count polls the cancel flag itself. Its
/// solutions come from a `VALUES` block through a `BIND` — no BGP step or
/// `FILTER` of the streaming executor polls there — and the user function
/// of the `BIND` requests the cancel at its 10th call: the count stops at
/// its next poll (1024 solutions) and the query reports the cancel; with
/// the poll removed it ran through all 5000 solutions.
#[test]
fn a_streamed_count_polls_the_cancel_flag() {
    let (dict, store, named) = data(9, 40);
    let values: String = (0..5000).map(|i| format!("{i} ")).collect();
    for count in ["COUNT(*)", "COUNT(DISTINCT ?y)"] {
        let q = parse(&format!(
            "{PREFIX}SELECT ({count} AS ?c) WHERE {{ VALUES ?x {{ {values} }} \
             BIND(trip(?x) AS ?y) }}"
        ))
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicU64::new(0));
        let (flag, seen) = (Arc::clone(&cancel), Arc::clone(&calls));
        let ev = Evaluator::new(&dict, &store)
            .with_named(&named)
            .with_cancel(Arc::clone(&cancel))
            .with_function("trip", move |_| {
                if seen.fetch_add(1, AtomicOrdering::SeqCst) + 1 == 10 {
                    flag.store(true, AtomicOrdering::SeqCst);
                }
                Some(Value::Int(1))
            });
        assert!(matches!(ev.evaluate(&q), Err(GStoreError::Cancelled)));
        let n = calls.load(AtomicOrdering::SeqCst);
        assert!(
            (10..=COUNT_POLL).contains(&n),
            "{count}: {n} solutions after the cancel at the 10th"
        );
        assert_eq!(ev.stats().streamed, 1, "{count}: the count was streamed");
    }
}

/// A dataset for the path budget: `:a0`…`:a4 :p :h`, `:h :q :h` (a
/// self-loop, so `(:q|:q)/(:q|:q)` reaches `:h` from `:h` by 4 routes).
fn path_data() -> (Dictionary, TripleStore) {
    let mut dict = Dictionary::new();
    let p = dict.intern_predicate(&ex("p").dict_key());
    let q = dict.intern_predicate(&ex("q").dict_key());
    let h = dict.intern_term(&ex("h"));
    let mut ids = vec![IdTriple::new(h, q, h)];
    for i in 0..5 {
        let a = dict.intern_term(&ex(&format!("a{i}")));
        ids.push(IdTriple::new(a, p, h));
    }
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    (dict, store)
}

/// Review (G5): a streamed `COUNT(*)` hands out and charges a property
/// path's copies exactly as the full evaluation does — under every budget
/// both executors answer the same count, or both refuse.
#[test]
fn streamed_counts_charge_the_path_budget_as_the_full_evaluation() {
    let (dict, store) = path_data();
    let named = BTreeMap::new();
    let two = "(:q|:q)/(:q|:q)";
    let shapes = [
        format!("SELECT (COUNT(*) AS ?c) WHERE {{ :h {two}/(:q|:q) ?x }}"),
        format!("SELECT (COUNT(*) AS ?c) WHERE {{ ?a :p ?h . ?h {two} ?x }}"),
        format!("SELECT (COUNT(*) AS ?c) WHERE {{ ?a :p ?h OPTIONAL {{ ?h {two} ?x }} }}"),
        format!("SELECT (COUNT(*) AS ?c) WHERE {{ {{ ?a :p ?h }} UNION {{ ?h {two} ?x }} }}"),
        format!("SELECT (COUNT(*) AS ?c) WHERE {{ ?a :p ?h . ?h {two} ?x FILTER(?a != :a0) }}"),
    ];
    for q in &shapes {
        let q = format!("{PREFIX}{q}");
        let query = parse(&q).unwrap();
        let (mut refused, mut answered) = (0, 0);
        for max in 0..=40u64 {
            let eval = |opts: TopKOptions| {
                let ev = Evaluator::new(&dict, &store)
                    .with_named(&named)
                    .with_topk_options(opts)
                    .with_path_max_duplicates(max);
                let r = ev.evaluate(&query).map_err(|e| e.to_string());
                (r, ev.stats())
            };
            let (full, _) = eval(TopKOptions::NONE);
            let (streamed, stats) = eval(TopKOptions::ALL);
            assert_eq!(streamed, full, "budget {max}: {q}");
            assert_eq!(stats.streamed, 1, "{q}");
            match full {
                Ok(_) => answered += 1,
                Err(_) => refused += 1,
            }
        }
        assert!(answered > 0 && refused > 0, "{q}: {answered} / {refused}");
    }
}

/// Review: a sort key with an effect besides its value — here a registered
/// user function counting its calls — is computed for every row, in the
/// plain order (no lazy keys): the answers, which show the counts, match
/// the plain evaluation's under every setting, in the group heap's place
/// and in the streaming heap's.
#[test]
fn a_key_with_effects_is_computed_for_every_row() {
    let (dict, store, named) = data(5, 200);
    let queries = [
        "SELECT ?o (COUNT(*) AS ?c) (MAX(?s) AS ?m) WHERE { ?s ?p ?o } GROUP BY ?o \
         ORDER BY DESC(?c) DESC(tick()) LIMIT 3",
        "SELECT ?o ?s WHERE { ?s ?p ?o } ORDER BY ?o DESC(tick()) LIMIT 3",
        "SELECT ?o (COUNT(*) AS ?c) (tick() AS ?t) WHERE { ?s ?p ?o } GROUP BY ?o \
         ORDER BY DESC(?c) ?t LIMIT 2",
    ];
    let eval = |q: &str, opts: TopKOptions| {
        let ticks = Arc::new(AtomicU64::new(0));
        let ev = Evaluator::new(&dict, &store)
            .with_named(&named)
            .with_topk_options(opts)
            .with_function("tick", move |_| {
                Some(Value::Int(ticks.fetch_add(1, AtomicOrdering::SeqCst) as i64))
            });
        let r = ev.evaluate(&parse(q).unwrap()).map_err(|e| e.to_string());
        (r, ev.stats())
    };
    for q in queries {
        let q = format!("{PREFIX}{q}");
        let expected = {
            let _plain = Plain::on();
            eval(&q, TopKOptions::NONE).0
        };
        assert!(expected.is_ok(), "{q}: {expected:?}");
        for opts in SETTINGS {
            assert_eq!(eval(&q, opts).0, expected, "{opts:?}: {q}");
        }
    }
    // The group heap is not used with such a key.
    let (_, stats) = eval(&format!("{PREFIX}{}", queries[0]), TopKOptions::ALL);
    assert_eq!(stats.heap_topk, 0, "{stats:?}");
}

/// `:e0`…`:e{n-1}` with one to three `:p` triples each.
fn many_groups(n: usize) -> (Dictionary, TripleStore) {
    let mut dict = Dictionary::new();
    let p = dict.intern_predicate(&ex("p").dict_key());
    let objs: Vec<u32> = (0..3)
        .map(|i| dict.intern_term(&ex(&format!("o{i}"))))
        .collect();
    let mut ids = Vec::new();
    for i in 0..n {
        let s = dict.intern_term(&ex(&format!("e{i}")));
        for o in &objs[..1 + i % 3] {
            ids.push(IdTriple::new(s, p, *o));
        }
    }
    let mut store = TripleStore::new();
    store.bulk_load(ids);
    (dict, store)
}

/// Review (round-1 fix, `group_heap_pays`): the group heap is used when it
/// keeps fewer rows than possible — the groups times the trailing `VALUES`
/// rows — and, above 1024 rows, at most an eighth of them; the answers are
/// the plain ones either way.
#[test]
fn the_group_heap_is_used_exactly_when_it_pays() {
    let groups = 9000;
    let (dict, store) = many_groups(groups);
    let named = BTreeMap::new();
    let top = |k: usize, values: &str| {
        format!(
            "{PREFIX}SELECT ?s ?z (COUNT(*) AS ?c) WHERE {{ ?s :p ?o }} GROUP BY ?s \
             ORDER BY DESC(?c) ?s ?z LIMIT {k} {values}"
        )
    };
    let cases = [
        // (LIMIT, trailing VALUES, heap expected)
        (10, "", true),
        (1024, "", true),
        (groups / 8, "", true),
        (groups / 8 + 1, "", false),
        (groups - 1, "", false),
        (groups, "", false),
        (groups + 5, "", false),
        // Two VALUES rows: twice the rows possible.
        (1000, "VALUES ?z { 1 2 }", true),
        (2 * groups / 8, "VALUES ?z { 1 2 }", true),
        (2 * groups / 8 + 1, "VALUES ?z { 1 2 }", false),
        // No VALUES row: no row at all.
        (10, "VALUES ?z { }", false),
    ];
    for (k, values, heap) in cases {
        let q = top(k, values);
        let expected = {
            let _plain = Plain::on();
            run(&dict, &store, &named, &q, TopKOptions::NONE).0
        };
        let (got, stats) = run(&dict, &store, &named, &q, TopKOptions::ALL);
        assert_eq!(got, expected, "{q}");
        assert_eq!(stats.heap_topk, u64::from(heap), "{q}: {stats:?}");
    }
    // Fewer groups (no VALUES): up to 1024 rows the heap only has to keep
    // fewer rows than there are groups; above, an eighth is the limit.
    for (groups, k, heap) in [
        (30, 29, true),
        (30, 30, false),
        (2000, 1024, true),
        (2000, 1025, false),
    ] {
        let (dict, store) = many_groups(groups);
        let (_, stats) = run(&dict, &store, &named, &top(k, ""), TopKOptions::ALL);
        assert_eq!(
            stats.heap_topk,
            u64::from(heap),
            "LIMIT {k} of {groups} groups"
        );
    }
}

/// Only the group rows that can reach the result are projected (K.9): with
/// a LIMIT and no DISTINCT, the first OFFSET + LIMIT of them in their final
/// order; with DISTINCT, or without a LIMIT, every one. On the sort path
/// (`TopKOptions::NONE`: every group row is kept and sorted) and with the
/// group heap. The answers are checked by
/// `tests/grouped_rows_offset_limit_distinct.rs`.
#[test]
fn only_the_group_rows_that_can_reach_the_result_are_projected() {
    let groups = 60;
    let (dict, store) = many_groups(groups);
    let cases = [
        // (DISTINCT or not, solution modifiers, group rows projected)
        ("", "ORDER BY DESC(?c) ?s OFFSET 2 LIMIT 3", 5),
        ("", "ORDER BY ?s LIMIT 1", 1),
        ("", "LIMIT 4", 4),
        ("", "OFFSET 10 LIMIT 4", 14),
        ("", "OFFSET 58 LIMIT 5", groups),
        ("", "ORDER BY DESC(?c) ?s LIMIT 100", groups),
        ("", "ORDER BY DESC(?c) ?s", groups),
        ("", "OFFSET 3", groups),
        ("DISTINCT", "ORDER BY DESC(?c) ?s LIMIT 3", groups),
        ("DISTINCT", "LIMIT 3", groups),
    ];
    for opts in [TopKOptions::NONE, TopKOptions::ALL] {
        let ev = Evaluator::new(&dict, &store).with_topk_options(opts);
        for (distinct, modifiers, projected) in cases {
            let text = format!(
                "{PREFIX}SELECT {distinct} ?s (COUNT(*) AS ?c) WHERE {{ ?s :p ?o }} \
                 GROUP BY ?s {modifiers}"
            );
            let Query::Select(q) = parse(&text).unwrap() else {
                panic!("not a SELECT: {text}")
            };
            let layout = VarLayout::build(&q.pattern);
            let solutions = ev.eval_pattern(&q.pattern, &layout);
            let rows = ev
                .eval_aggregation(&solutions, None, &layout, &HashSet::new(), &q)
                .unwrap();
            assert_eq!(rows.len(), projected, "{opts:?}: {text}");
        }
    }
}

/// A sort of `BULK_SORT_ROWS` rows or more over an out-of-core dictionary
/// decodes its bare variables' keys without caching them (see the module
/// docs): the dictionary's term cache and the query's id memo gain no entry
/// per key, where a smaller sort caches them as before. Either way the rows
/// come in the order the in-memory dictionary gives: by object, subject and
/// predicate columns, over every kind of term [`objects`] has and terms
/// drawn per row, with ties.
#[test]
fn a_bulk_sort_caches_no_key_and_keeps_the_order() {
    use crate::kvstore::{DiskDict, DiskStore};
    let path = std::env::temp_dir().join(format!("gstore_bulk_sort_{}.kv", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("kv.wal"));
    let n = BULK_SORT_ROWS + 500;
    let objs = objects();
    let mut rng = Rng(11);
    let mut text = String::new();
    for i in 0..n {
        let v = rng.below(n / 2);
        let o = match i % 8 {
            0 | 1 => objs[rng.below(objs.len())].clone(),
            2 => typed(&format!("{}", v as i64 - (n / 4) as i64), "integer"),
            3 => typed(&format!("{v}.5"), "decimal"),
            4 => Term::Literal {
                value: format!("w{v}"),
                datatype: None,
                lang: Some(["en", "fr"][v % 2].into()),
            },
            5 => Term::plain_literal(format!("w{v}")),
            6 => typed(&format!("20{:02}-01-01T00:00:00Z", v % 100), "dateTime"),
            _ => ex(&format!("o{v}")),
        };
        let line = format!(
            "<http://ex/s{i}> <http://ex/p{}> {} .\n",
            i % 3,
            o.to_ntriples()
        );
        text.push_str(&line);
    }
    let ds = DiskStore::build_str(&path, 256, &text).unwrap();
    let eager = ds.dictionary().unwrap();
    // A new backend each time: its caches start empty.
    let lazy = || {
        Dictionary::from_backing(std::sync::Arc::new(
            DiskDict::open_shared(ds.shared_pager()).unwrap(),
        ))
    };
    // The result, the terms the dictionary cached and the values memoized.
    let eval = |dict: &Dictionary, q: &str, opts: TopKOptions| {
        let ev = Evaluator::new(dict, &ds).with_topk_options(opts);
        let r = ev.evaluate(&parse(q).unwrap()).unwrap();
        let memoized = ev.memo.borrow().values.len();
        (r, dict.cache_stats().term_entries, memoized)
    };
    let sorts = [
        // n rows: bulk.
        "SELECT ?s ?o WHERE { ?s ?p ?o } ORDER BY ?o DESC(?s)",
        "SELECT ?s ?p ?o WHERE { ?s ?p ?o } ORDER BY DESC(?p) ?o",
        "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?c DESC(?s)",
        // n / 3 rows, and about 2,700 groups (one per distinct object):
        // not bulk.
        "SELECT ?s ?o WHERE { ?s :p1 ?o } ORDER BY DESC(?o) ?s",
        "SELECT ?o (COUNT(?s) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?o ORDER BY DESC(?c) ?o",
    ];
    for q in sorts {
        let q = format!("{PREFIX}{q}");
        for opts in [TopKOptions::NONE, TopKOptions::ALL] {
            let (expected, _, _) = eval(&eager, &q, opts);
            assert_eq!(eval(&lazy(), &q, opts).0, expected, "{opts:?}: {q}");
        }
    }
    // The sort of `rows` rows keeps one of them: only its term is cached.
    let first = |rows: usize| {
        let q = format!(
            "SELECT ?o WHERE {{ {{ SELECT ?o WHERE {{ ?s ?p ?o }} LIMIT {rows} }} }} \
             ORDER BY ?o LIMIT 1"
        );
        let (expected, _, _) = eval(&eager, &q, TopKOptions::NONE);
        let (got, cached, memoized) = eval(&lazy(), &q, TopKOptions::NONE);
        assert_eq!(got, expected, "{rows} rows");
        (cached, memoized)
    };
    let (cached, memoized) = first(BULK_SORT_ROWS);
    assert!(
        cached <= 1 && memoized == 0,
        "bulk: {cached} cached, {memoized} memoized"
    );
    let (cached, memoized) = first(BULK_SORT_ROWS - 1);
    assert!(
        cached > 1000 && memoized > 1000,
        "not bulk: {cached} cached, {memoized} memoized"
    );
    drop(ds);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("kv.wal"));
}

/// A sort computes a key only for the rows whose order still depends on it:
/// a later key for the rows that tie on the earlier ones, and none for a
/// group row that is behind the last one shown already. Counted by the
/// values the query memoized over an out-of-core dictionary (a sort of
/// fewer than `BULK_SORT_ROWS` rows memoizes each term it decodes).
#[test]
fn a_sort_computes_a_later_key_only_for_the_rows_that_tie() {
    use crate::kvstore::{DiskDict, DiskStore};
    struct Files(std::path::PathBuf);
    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("kv.wal"));
        }
    }
    let files =
        Files(std::env::temp_dir().join(format!("gstore_sort_ties_{}.kv", std::process::id())));
    drop(Files(files.0.clone()));
    // 3,000 subjects with an own value each, two values shared by many, and
    // `1 + i % 3` more objects.
    let n = 3000;
    let mut text = String::new();
    for i in 0..n {
        let s = format!("<http://ex/s{i}>");
        text.push_str(&format!("{s} <http://ex/own> \"v{i}\" .\n"));
        text.push_str(&format!("{s} <http://ex/half> \"h{}\" .\n", i % 2));
        for j in 0..1 + i % 3 {
            text.push_str(&format!("{s} <http://ex/many> <http://ex/m{j}> .\n"));
        }
    }
    let ds = DiskStore::build_str(&files.0, 256, &text).unwrap();
    let eager = ds.dictionary().unwrap();
    let cases = [
        // No two rows tie on the first key: the second one is not computed.
        ("SELECT ?s WHERE { ?s :own ?v } ORDER BY ?v ?s", n),
        // All do.
        ("SELECT ?s WHERE { ?s :half ?v } ORDER BY ?v ?s", n + 2),
        // The groups with three and with two objects fill the rows shown:
        // the subjects of the others are not decoded (their count is).
        (
            "SELECT ?s (COUNT(?o) AS ?c) WHERE { ?s :many ?o . ?s :half ?h } \
             GROUP BY ?s ORDER BY DESC(?c) ?s LIMIT 2000",
            2 * n / 3 + 3,
        ),
    ];
    for (q, decoded) in cases {
        let q = parse(&format!("{PREFIX}{q}")).unwrap();
        let eval = |dict: &Dictionary| {
            let ev = Evaluator::new(dict, &ds);
            let r = ev.evaluate(&q).unwrap();
            let memoized = ev.memo.borrow().values.len();
            (r, memoized)
        };
        let lazy = Dictionary::from_backing(std::sync::Arc::new(
            DiskDict::open_shared(ds.shared_pager()).unwrap(),
        ));
        let (got, memoized) = eval(&lazy);
        assert_eq!(got, eval(&eager).0, "{q:?}");
        assert!(memoized <= decoded, "{memoized} for {decoded}: {q:?}");
    }
}

/// A sort stops when the query is cancelled.
#[test]
fn a_cancelled_sort_reports_the_cancel() {
    let (dict, store) = many_groups(50);
    let q = parse(&format!(
        "{PREFIX}SELECT ?s WHERE {{ ?s :p ?o }} ORDER BY ?o (STR(?s)) (BNODE())"
    ));
    let Query::Select(q) = q.unwrap() else {
        panic!("not a SELECT")
    };
    let layout = VarLayout::build(&q.pattern);
    let cancel = Arc::new(AtomicBool::new(false));
    let ev = Evaluator::new(&dict, &store).with_cancel(Arc::clone(&cancel));
    let mut solutions = ev.eval_pattern(&q.pattern, &layout);
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    for keys in 1..=3 {
        let err = ev.sort_solutions(&mut solutions, usize::MAX, &q.order_by[..keys], &layout);
        assert!(matches!(err, Err(GStoreError::Cancelled)), "{keys} keys");
    }
}
