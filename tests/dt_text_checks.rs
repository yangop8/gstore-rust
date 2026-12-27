//! Data test: FILTER conjuncts over constants that are decided on the
//! dictionary's string of a term (`src/query/term_test.rs`) — comparisons,
//! `IN`, `CONTAINS`, `STRSTARTS`, `STRENDS` and `REGEX`, also of `LCASE` and
//! `UCASE`, alone and under `||` and `&&` — hold exactly when the evaluator
//! finds them true.
//!
//! The reference is the FILTER evaluated after its pattern
//! ([`FilterPushdown::Off`]), which never compiles anything. The first tests go
//! through a table of terms of every kind with every sort of constant, and
//! `EvalStats::term_checks` tells which conjuncts were compiled; the last one
//! runs random queries on every storage layout, by both executors, over named
//! graphs and inside a transaction.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use gstore::dict::Dictionary;
use gstore::kvstore::{DiskDict, DiskStore};
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    filter_pushdown_on_this_thread, force_streaming_on_this_thread, EvalStats, FilterPushdown,
    TopKOptions,
};
use gstore::query::{Evaluator, QueryResult};
use gstore::store::TripleStore;
use gstore::{Database, DiskQueryMode, OpenOptions};

const PREFIXES: &str = "PREFIX : <http://ex/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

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

// ---- a table of terms ------------------------------------------------------

/// Texts with characters a dictionary key escapes, letters whose other case
/// has another length or depends on what is around it, and numbers.
const TEXTS: &[&str] = &[
    "",
    "a",
    "alpha",
    "Alpha",
    "ALPHABET",
    "the alpha",
    "say \"alpha\"",
    "back\\slash",
    "line\nalpha",
    "tab\talpha",
    "\u{1}",
    "@en",
    "^^<x>",
    "x.y",
    "stra\u{df}e",
    "STRASSE",
    "\u{130}stanbul",
    "\u{391}\u{39b}\u{3a6}\u{391}\u{3a3}",
    "\u{3b1}\u{3bb}\u{3c6}\u{3b1}\u{3c2}",
    "\u{fb01}ne",
    "\u{212a}elvin",
    "\u{1f600}",
];

/// Lexical forms of numbers, booleans and instants, valid and not.
const FORMS: &[(&str, &[&str])] = &[
    (
        "integer",
        &[
            "1",
            "01",
            "+1",
            "-1",
            "-0",
            "0",
            "42",
            "4294967296",
            "9223372036854775808",
            "1000000001",
            "x",
        ],
    ),
    ("byte", &["1", "05", "300"]),
    (
        "decimal",
        &[
            "1.0",
            "1.50",
            ".5",
            "0.1",
            "0.10",
            "0.0000000000000000000000000000000000000000001",
            "4294967296.0",
            "1000000001.0",
            "x",
        ],
    ),
    (
        "double",
        &[
            "1e0",
            "1.5",
            "0.1",
            "1e400",
            "INF",
            "NaN",
            "-0.0",
            "4294967296",
        ],
    ),
    (
        "float",
        &[
            "1",
            "0.1",
            "1.5",
            "INF",
            "-INF",
            "NaN",
            "1e39",
            "1000000001",
        ],
    ),
    ("boolean", &["true", "false", "1", "0", "TRUE"]),
    (
        "dateTime",
        &[
            "2020-01-01T00:00:00Z",
            "2020-01-01T01:00:00+01:00",
            "2020-01-01T00:00:00",
            "2020-01-01T00:00:00.5Z",
            "never",
        ],
    ),
    ("date", &["2020-01-01", "2020-01-02", "2020-13-01"]),
    ("gYear", &["2020", "alpha"]),
];

/// Terms of every kind the engine tells apart.
fn terms() -> Vec<Term> {
    let mut terms = Vec::new();
    for &text in TEXTS {
        terms.push(Term::iri(text));
        terms.push(Term::iri(format!("http://ex/{text}")));
        terms.push(Term::blank(text));
        terms.push(Term::plain_literal(text));
        for tag in ["en", "EN", "de"] {
            terms.push(Term::Literal {
                value: text.into(),
                datatype: None,
                lang: Some(tag.into()),
            });
        }
        terms.push(Term::typed_literal(text, format!("{XSD}string")));
        terms.push(Term::typed_literal(text, "http://ex/unknown"));
    }
    for (datatype, forms) in FORMS {
        for form in *forms {
            terms.push(Term::plain_literal(*form));
            terms.push(Term::typed_literal(*form, format!("{XSD}{datatype}")));
        }
    }
    terms
}

/// `:i<n> :p <the n-th term>` and `:i<n> :q <the 7n-th term>`, by id.
struct Table {
    dict: Dictionary,
    store: TripleStore,
    /// How many different terms there are.
    terms: u64,
}

impl Table {
    fn new() -> Table {
        let terms = terms();
        let mut dict = Dictionary::new();
        let mut triples = Vec::new();
        for i in 0..terms.len() {
            let s = dict.intern_term(&Term::iri(format!("http://ex/i{i}")));
            for (p, o) in [("p", i), ("q", i * 7 % terms.len())] {
                let p = dict.intern_predicate(&Term::iri(format!("http://ex/{p}")).dict_key());
                triples.push(IdTriple::new(s, p, dict.intern_term(&terms[o])));
            }
        }
        let mut store = TripleStore::new();
        store.bulk_load(triples);
        Table {
            dict,
            store,
            terms: terms
                .iter()
                .map(Term::dict_key)
                .collect::<BTreeSet<_>>()
                .len() as u64,
        }
    }

    fn run(&self, q: &str, mode: FilterPushdown) -> (QueryResult, EvalStats) {
        let _mode = filter_pushdown_on_this_thread(mode);
        let query = parse(q).unwrap_or_else(|e| panic!("{e} in {q}"));
        let ev = Evaluator::new(&self.dict, &self.store);
        let rows = ev.evaluate(&query).unwrap_or_else(|e| panic!("{e} in {q}"));
        (rows, ev.stats())
    }

    /// `pattern FILTER(test)` with the FILTER in the pattern and after it: how
    /// many rows, and how many tests were compiled ones.
    fn check(&self, pattern: &str, test: &str) -> (usize, u64) {
        let q = format!("{PREFIXES}SELECT * WHERE {{ {pattern} FILTER({test}) }}");
        let (expected, _) = self.run(&q, FilterPushdown::Off);
        let (rows, stats) = self.run(&q, FilterPushdown::On);
        assert!(rows == expected, "{test}: {rows:?}\nis not {expected:?}");
        let QueryResult::Select(rows) = rows else {
            panic!("a SELECT");
        };
        (rows.rows.len(), stats.term_checks)
    }
}

/// What a text function may be asked of.
const SUBJECTS: &[(&str, bool)] = &[
    ("?o", true),
    ("STR(?o)", true),
    ("LCASE(?o)", true),
    ("UCASE(?o)", true),
    ("LCASE(STR(?o))", true),
    ("UCASE(STR(?o))", true),
    // (Not compiled.)
    ("STR(LCASE(?o))", false),
    ("LANG(?o)", false),
];

/// Needles, and whether they are simple literals.
const NEEDLES: &[(&str, bool)] = &[
    ("\"\"", true),
    ("\"a\"", true),
    ("\"alpha\"", true),
    ("\"ALPHA\"", true),
    ("\"alphabetical order\"", true),
    ("\"alpha\"^^xsd:string", true),
    ("\"\\\"\"", true),
    ("\"\\\\\"", true),
    ("\"\\n\"", true),
    ("\"\u{df}\"", true),
    ("\"SS\"", true),
    ("\"i\u{307}\"", true),
    ("\"\u{3c3}\"", true),
    ("\"\u{3c2}\"", true),
    ("\"k\"", true),
    ("\"FI\"", true),
    ("\"1\"", true),
    ("LCASE(\"ALPHA\")", true),
    ("UCASE(CONCAT(\"al\", \"pha\"))", true),
    // (Left to the evaluator: compatible with some texts only, or an error.)
    ("\"alpha\"@en", false),
    ("1", false),
    ("<http://ex/alpha>", false),
    ("\"alpha\"^^:unknown", false),
    ("LCASE(1)", false),
    ("STR(?s)", false),
];

/// Patterns, and whether they are valid without a flag.
const PATTERNS: &[(&str, bool)] = &[
    ("\"alpha\"", true),
    ("\"^A\"", true),
    ("\"^$\"", true),
    ("\"\"", true),
    ("\"a.*a\"", true),
    ("\"a . a\"", true),
    ("\"x.y\"", true),
    ("\"^alpha$\"", true),
    ("\"\\\\\\\\\"", true),
    ("\"\u{df}|SS\"", true),
    ("\"^[0-9]+$\"^^xsd:string", true),
    ("\"alpha\"@en", false),
    ("\"(\"", false),
    ("1", false),
];

const FLAGS: &[(&str, bool)] = &[
    ("", true),
    (", \"\"", true),
    (", \"i\"", true),
    (", \"s\"", true),
    (", \"m\"", true),
    (", \"x\"", true),
    (", \"q\"", true),
    (", \"smixq\"", true),
    (", \"g\"", false),
    (", \"i\"@en", false),
    (", 1", false),
];

/// Whether `REGEX(…, pattern flags)` is no error: `q` makes any text a pattern.
fn valid((pattern, valid): (&str, bool), (flags, known): (&str, bool)) -> bool {
    known && (valid || (pattern == "\"(\"" && flags.contains('q')))
}

#[test]
fn text_functions_of_a_term_hold_when_the_evaluator_finds_them_true() {
    let table = Table::new();
    let mut found = 0;
    let mut check = |test: &str, compiled: bool| {
        let (rows, checks) = table.check("?s :p ?o", test);
        // (The index of substrings may leave too few texts to compile for.)
        assert!(checks > 0 || !compiled || rows <= 8, "{test}");
        assert!(checks == 0 || compiled, "{test}");
        found += usize::from(rows > 0);
        // What is not found there: not what has no such text, nor an error.
        let (_, checks) = table.check("?s :p ?o", &format!("!{test}"));
        assert_eq!(checks > 0, compiled, "!{test}");
        let (_, checks) = table.check("?s :p ?o", &format!("!(!{test})"));
        assert_eq!(checks, 0, "two of them: {test}");
    };
    let mut tests = 0;
    for &(x, plain) in SUBJECTS {
        for f in ["CONTAINS", "STRSTARTS", "STRENDS"] {
            for &(needle, simple) in NEEDLES {
                check(&format!("{f}({x}, {needle})"), plain && simple);
                tests += 1;
            }
        }
        for &pattern in PATTERNS {
            for &flags in FLAGS {
                check(
                    &format!("REGEX({x}, {}{})", pattern.0, flags.0),
                    plain && valid(pattern, flags),
                );
                tests += 1;
            }
        }
    }
    assert!(found * 3 > tests, "{found} of {tests} find something");
    // All terms but the first few, whether tested by value or by solution.
    for test in [
        "CONTAINS(?o, \"a\")",
        "STRENDS(LCASE(STR(?o)), \"alpha\")",
        "REGEX(?o, \"^a.*A$\", \"i\")",
        "!CONTAINS(UCASE(?o), \"A\")",
    ] {
        let (_, checks) = table.check("?s :p ?o", test);
        assert!(checks + 8 >= table.terms, "{test}: {checks}");
    }
}

/// Constants of every kind, as a query writes them.
fn constants() -> Vec<String> {
    let mut constants = vec![
        ":alpha".to_owned(),
        "<alpha>".to_owned(),
        "42".to_owned(),
        "-1".to_owned(),
        "1.5".to_owned(),
        "1e0".to_owned(),
        "true".to_owned(),
        "\"alpha\"".to_owned(),
        "\"alpha\"@en".to_owned(),
        "\"alpha\"@EN".to_owned(),
        "\"say \\\"alpha\\\"\"".to_owned(),
        "\"alpha\"^^xsd:string".to_owned(),
        "\"alpha\"^^:unknown".to_owned(),
        "\"absent\"^^:unknown".to_owned(),
        "\"absent\"".to_owned(),
        "\"1000000001\"^^xsd:float".to_owned(),
        "\"1000000000\"^^xsd:float".to_owned(),
        "\"1e39\"^^xsd:double".to_owned(),
        "\"1e-46\"^^xsd:double".to_owned(),
        "\"0\"^^xsd:float".to_owned(),
        "\"0.1000\"^^xsd:decimal".to_owned(),
    ];
    for (datatype, forms) in FORMS {
        for form in *forms {
            constants.push(format!("\"{form}\"^^xsd:{datatype}"));
        }
    }
    constants
}

/// The rows of `?o IN (list)` and of its negation. Lists of integers, strings
/// and IRIs alone are looked up by id, not compiled into tests of a term.
#[test]
fn a_list_of_constants_is_a_look_up() {
    let table = Table::new();
    let constants = constants();
    let mut rng = Rng(0x11_5701);
    let check = |list: &[&str]| -> [usize; 2] {
        let list = list.join(", ");
        ["", "NOT "].map(|not| {
            let test = format!("?o {not}IN ({list})");
            let (rows, _) = table.check("?s :p ?o", &test);
            table.check("?s :p ?o", &format!("({test} || ?o = 42)"));
            table.check(
                "?s :p ?o . ?s :q ?r",
                &format!("({test} && ?o != 42 || ?r = 1)"),
            );
            rows
        })
    };
    let mut found = [0; 2];
    let mut note = |rows: [usize; 2]| {
        for (n, rows) in found.iter_mut().zip(rows) {
            *n += usize::from(rows > 0);
        }
    };
    note(check(&[]));
    for c in &constants {
        note(check(&[c]));
    }
    for round in 0..120 {
        let n = [2, 3, 9, 60][round % 4];
        // Of one kind every other time: with another kind of literal in the
        // list NOT IN is an error for each literal.
        let kinds = ["xsd:integer", "xsd:d", "xsd:float", "alpha", ""];
        let kind = rng.pick(&kinds);
        let of_kind: Vec<&str> = constants
            .iter()
            .map(String::as_str)
            .filter(|c| c.contains(kind))
            .collect();
        let list: Vec<&str> = (0..n).map(|_| rng.pick(&of_kind)).collect();
        note(check(&list));
    }
    assert!(found[0] > 100 && found[1] > 100, "{found:?}");

    // Compiled: also a list that is long, and one of integers next to each
    // other (a float is as near to all of them).
    let near: Vec<String> = (0..400).map(|i| (1_000_000_000 + i).to_string()).collect();
    let near = near.join(", ");
    for (test, compiled) in [
        (format!("?o IN ({near})"), true),
        (format!("?o NOT IN ({near})"), true),
        ("?o IN (1, \"alpha\", :alpha)".to_owned(), true),
        ("?o IN (1, ?s)".to_owned(), false),
        ("?o IN (1, -1, 40 + 2)".to_owned(), true),
        ("?o IN (1, 1 / 0)".to_owned(), false),
        ("STR(?o) IN (\"1\", \"2\")".to_owned(), false),
    ] {
        let (rows, checks) = table.check("?s :p ?o", &test);
        assert!(rows > 0, "{test}");
        assert_eq!(checks > 0, compiled, "{test}");
    }
}

/// A long list is sorted for a look-up only where there are as many values to
/// compare with it as pay for that: a pattern may be matched many times, each
/// time with a few of them (once for each named graph). They are at hand here,
/// so the first is looked up already.
#[test]
fn a_long_list_is_not_sorted_for_few_values() {
    let mut dict = Dictionary::new();
    let mut triples = Vec::new();
    for (p, n) in [("few", 30), ("some", 60), ("many", 2000)] {
        let p = dict.intern_predicate(&Term::iri(format!("http://ex/{p}")).dict_key());
        for i in 0..n {
            let s = dict.intern_term(&Term::iri(format!("http://ex/s{i}")));
            let o = Term::typed_literal(i.to_string(), format!("{XSD}integer"));
            triples.push(IdTriple::new(s, p, dict.intern_term(&o)));
        }
    }
    let mut store = TripleStore::new();
    store.bulk_load(triples);
    let list = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    for (p, listed, checks) in [
        ("few", 3, 30),
        ("few", 64, 0),
        ("few", 1000, 0),
        ("some", 64, 60),
        ("some", 1000, 60),
        ("many", 1000, 2000),
    ] {
        for (not, rows) in [("", listed.min(30)), ("NOT ", 30 - listed.min(30))] {
            let list = list(listed);
            let q =
                format!("{PREFIXES}SELECT * WHERE {{ ?s :{p} ?o FILTER(?o {not}IN ({list})) }}");
            let ev = Evaluator::new(&dict, &store);
            let QueryResult::Select(got) = ev.evaluate(&parse(&q).unwrap()).unwrap() else {
                panic!("a SELECT");
            };
            let checked = ev.stats().term_checks;
            assert_eq!(checked, checks, "{p}, {listed}");
            if p == "few" {
                assert_eq!(got.rows.len(), rows, "{p}, {not}{listed}");
            }
        }
    }
}

/// Out of core the query keeps the values it reads of the dictionary: with a few
/// numbers these are compared, not the keys read again.
#[test]
fn a_few_numbers_are_compared_with_the_values_kept() {
    let dir = TempDir::new();
    let line = |i: usize| format!("<http://ex/s{i}> <http://ex/p> \"{i}\"^^<{XSD}integer> .\n");
    let text: String = (0..6000).map(line).collect();
    let store = DiskStore::build_str(dir.0.join("few.kv"), 256, &text).unwrap();
    let lazy = DiskDict::open_shared(store.shared_pager()).unwrap();
    let lazy = Dictionary::from_backing(Arc::new(lazy));
    let eager = store.dictionary().unwrap();
    for (test, rows, on_keys) in [
        ("?o IN (1, 2, 3)", 3, false),
        ("?o NOT IN (1, 2.0)", 5998, false),
        ("?o = 1 || ?o = 2.0 || ?o > 5997", 4, false),
        ("?o = 1 || ?o IN (2, 3, 4)", 4, false),
        ("?o = 1 || ?o IN (2, 3, 4, 5)", 5, true),
        ("?o > 5990", 9, true),
        ("?o = 1 || CONTAINS(STR(?o), \"599\")", 17, true),
        ("?o IN (1, 2, \"a\")", 2, true),
    ] {
        let q = parse(&format!(
            "{PREFIXES}SELECT * WHERE {{ ?s :p ?o FILTER({test}) }}"
        ))
        .unwrap();
        for (dict, compiled) in [(&lazy, on_keys), (&eager, true)] {
            let ev = Evaluator::new(dict, &store);
            let QueryResult::Select(got) = ev.evaluate(&q).unwrap() else {
                panic!("a SELECT");
            };
            assert_eq!(got.rows.len(), rows, "{test}");
            assert_eq!(ev.stats().term_checks > 0, compiled, "{test}");
        }
    }
}

/// A test of `v` that is compiled, or (sometimes) one that is not.
fn random_test(rng: &mut Rng, v: &str, constants: &[String], compiled: &mut bool) -> String {
    let constant = |rng: &mut Rng| constants[rng.below(constants.len())].clone();
    match rng.below(12) {
        0..=3 => {
            let (x, ok) = SUBJECTS[rng.below(SUBJECTS.len())];
            let (needle, simple) = NEEDLES[rng.below(NEEDLES.len())];
            *compiled &= ok && simple;
            let f = rng.pick(&["CONTAINS", "STRSTARTS", "STRENDS"]);
            format!("{f}({}, {needle})", x.replace("?o", v))
        }
        4..=5 => {
            let (x, ok) = SUBJECTS[rng.below(SUBJECTS.len())];
            let pattern = PATTERNS[rng.below(PATTERNS.len())];
            let flags = FLAGS[rng.below(FLAGS.len())];
            *compiled &= ok && valid(pattern, flags);
            format!("REGEX({}, {}{})", x.replace("?o", v), pattern.0, flags.0)
        }
        6..=8 => {
            let op = rng.pick(&["=", "!=", "<", "<=", ">", ">="]);
            if rng.chance(50) {
                format!("{v} {op} {}", constant(rng))
            } else {
                format!("{} {op} {v}", constant(rng))
            }
        }
        9 => {
            let (needle, simple) = NEEDLES[rng.below(NEEDLES.len())];
            *compiled &= simple;
            format!("!STRSTARTS(LCASE({v}), {needle})")
        }
        10 => {
            let not = rng.pick(&["", "NOT "]);
            format!("{v} {not}IN ({}, {})", constant(rng), constant(rng))
        }
        _ => {
            *compiled = false;
            rng.pick(&[
                "isLiteral(?o)",
                "!(CONTAINS(?o, \"a\") || ?o = 1)",
                "?o = ?r",
                "STRLEN(?o) > 4",
            ])
            .to_owned()
        }
    }
}

#[test]
fn tests_under_or_and_and_hold_when_the_evaluator_finds_them_true() {
    let table = Table::new();
    let constants = constants();
    let mut rng = Rng(0x0a_0d_0b);
    let (mut compiled_ones, mut found) = (0, 0);
    let runs = 1200;
    for _ in 0..runs {
        let mut compiled = true;
        let mut test = |rng: &mut Rng, v: &str| random_test(rng, v, &constants, &mut compiled);
        let (test, two) = match rng.below(6) {
            0 => (
                format!("{} || {}", test(&mut rng, "?o"), test(&mut rng, "?o")),
                false,
            ),
            1 => (
                format!(
                    "{} && {} || {}",
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o")
                ),
                false,
            ),
            2 => (
                format!(
                    "({} || {}) && {}",
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o")
                ),
                false,
            ),
            3 => (
                format!(
                    "{} || ({} || {}) && {}",
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o"),
                    test(&mut rng, "?o"),
                ),
                false,
            ),
            // Two variables: one || of them each, or (not compiled) an &&.
            4 => (
                format!(
                    "{} || {} || {}",
                    test(&mut rng, "?o"),
                    test(&mut rng, "?r"),
                    test(&mut rng, "?o")
                ),
                true,
            ),
            _ => (format!("!({})", test(&mut rng, "?o")), false),
        };
        // (Only the `!` of anything but a text function keeps an expression from
        // being compiled besides its parts.)
        let compiled = compiled && !test.starts_with('!');
        let pattern = if two || test.contains("?r") {
            "?s :p ?o . ?s :q ?r"
        } else {
            "?s :p ?o"
        };
        let (rows, checks) = table.check(pattern, &test);
        // (One that only listed terms pass is a test of the id.)
        let by_id = test.contains(" = ") || test.contains(" IN ");
        assert!(checks > 0 || !compiled || by_id, "{test}");
        compiled_ones += usize::from(checks > 0);
        found += usize::from(rows > 0);
    }
    assert!(
        compiled_ones * 6 > runs,
        "{compiled_ones} of {runs} compiled"
    );
    assert!(found * 2 > runs, "{found} of {runs} find something");
}

/// What no term test may stand for: a predicate (its ids are of another
/// space), a variable that is not always bound, and one of BIND.
#[test]
fn other_variables_are_left_to_the_evaluator() {
    let table = Table::new();
    for (pattern, test) in [
        ("?s ?o ?r", "CONTAINS(STR(?o), \"ex/p\")"),
        ("?s ?o ?r", "REGEX(?o, \"p\")"),
        ("?s ?o ?r", "?o IN (:p, 1)"),
        (
            "?s :q ?r OPTIONAL { ?s :p ?o . ?o :p ?x }",
            "CONTAINS(?o, \"a\")",
        ),
        (
            "?s :q ?r OPTIONAL { ?s :p ?o . ?o :p ?x }",
            "!BOUND(?o) || CONTAINS(?o, \"a\")",
        ),
        ("?s :p ?r BIND(UCASE(?r) AS ?o)", "CONTAINS(?o, \"ALPHA\")"),
    ] {
        let (rows, checks) = table.check(pattern, test);
        assert_eq!(checks, 0, "{test}");
        assert!(
            rows > 0 || test.starts_with("REGEX") || pattern.contains("OPTIONAL"),
            "{test}"
        );
    }
    // (The rows of a predicate variable are the right ones.)
    let (rows, _) = table.check(
        "?s ?p ?o",
        "CONTAINS(STR(?p), \"ex/p\") && CONTAINS(?o, \"alpha\")",
    );
    let (of_p, _) = table.check("?s :p ?o", "CONTAINS(?o, \"alpha\")");
    assert_eq!(rows, of_p);
}

// ---- every layout ----------------------------------------------------------

/// A directory under the system temp dir, removed when dropped — also when
/// the test fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gstore_text_checks_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create a temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The databases of `data` on every storage layout, their query caches off.
fn layouts(data: &Path, scratch: &Path) -> Vec<(&'static str, Database)> {
    let memory = Database::build_from_files("texts", &[data]).unwrap();
    let snapshot = scratch.join("snapshot");
    memory.save(&snapshot).unwrap();
    let on_disk = |name: &str, mode: DiskQueryMode| {
        let dir = scratch.join(name);
        Database::build_disk(&dir, &[data]).unwrap();
        Database::open_with(&dir, &OpenOptions::new().with_disk_query_mode(mode)).unwrap()
    };
    #[allow(unused_mut)]
    let mut dbs = vec![
        ("snapshot", Database::open(&snapshot).unwrap()),
        ("memory", memory),
        (
            "materialize",
            on_disk("materialize", DiskQueryMode::Materialize),
        ),
        ("stream", on_disk("stream", DiskQueryMode::Stream)),
    ];
    #[cfg(feature = "rocksdb")]
    {
        let dir = scratch.join("rocks");
        drop(Database::build_rocksdb_from_files("texts", &dir, &[data]).unwrap());
        dbs.push(("rocksdb", Database::open_rocksdb(&dir).unwrap()));
    }
    for (_, db) in &mut dbs {
        db.set_query_cache_size(0);
    }
    dbs
}

const WORDS: &[&str] = &[
    "river",
    "River",
    "RIVER",
    "stone",
    "Stone",
    "night",
    "\u{c9}t\u{e9}",
    "\u{e9}t\u{e9}",
    "stra\\u00DFe",
    "the \\\"end\\\"",
    "two\\nlines",
    "no. 7",
    "",
];

/// An item with a title of up to three words (one in eight has a tag), a note
/// of any kind, a year and a link to another item.
fn item(rng: &mut Rng, i: usize, items: usize) -> String {
    let title: Vec<&str> = (0..rng.below(4)).map(|_| rng.pick(WORDS)).collect();
    let tag = if rng.chance(12) { "@en" } else { "" };
    let note = match rng.below(6) {
        0 => format!(":river{}", rng.below(40)),
        1 => rng.below(300).to_string(),
        2 => format!("\"{}\"^^xsd:decimal", rng.below(30) as f64 / 10.0),
        3 => format!("\"{}\"^^:unknown", rng.pick(WORDS)),
        _ => format!("\"{} {i}\"", rng.pick(WORDS)),
    };
    format!(
        ":i{i} :title \"{}\"{tag} ; :note {note} ; :year {} ; :next :i{} .\n",
        title.join(" "),
        1950 + rng.below(60),
        rng.below(items)
    )
}

/// The default graph and a named one.
fn dataset(rng: &mut Rng) -> String {
    let mut t = String::from(
        "@prefix : <http://ex/> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n",
    );
    for i in 0..1500 {
        t.push_str(&item(rng, i, 1500));
    }
    t.push_str("GRAPH :g {\n");
    for i in 0..1200 {
        t.push_str(&item(rng, i, 1200));
    }
    t.push_str("}\n");
    t
}

/// A test of `v`, a title or a note.
fn text_test(rng: &mut Rng, v: &str) -> String {
    let word = rng.pick(WORDS);
    let x = rng
        .pick(&["?", "STR(?)", "LCASE(?)", "UCASE(STR(?))"])
        .replace('?', v);
    match rng.below(6) {
        0 => format!("CONTAINS({x}, \"{word}\")"),
        1 => format!("STRSTARTS({x}, LCASE(\"{word}\"))"),
        2 => format!("STRENDS({x}, UCASE(\"{word}\"))"),
        3 => format!(
            "REGEX({x}, \"^(the|{}) \", \"i\")",
            rng.pick(&["river", "stone", "no"])
        ),
        4 => format!(
            "CONTAINS({x}, \"{}\") || {v} = {}",
            rng.below(30),
            rng.below(30)
        ),
        _ => {
            let list: Vec<String> = (0..20).map(|_| rng.below(300).to_string()).collect();
            let not = rng.pick(&["", "", "NOT "]);
            format!("{v} {not}IN ({}, \"{word}\")", list.join(", "))
        }
    }
}

fn random_query(rng: &mut Rng) -> String {
    let mut pattern = "?i :title ?t".to_owned();
    let mut tests = vec![text_test(rng, "?t")];
    if rng.chance(60) {
        pattern += " ; :note ?n";
        tests.push(text_test(rng, "?n"));
    }
    if rng.chance(50) {
        pattern += " ; :year ?y";
        tests.push(format!("?y > {}", 1950 + rng.below(50)));
    }
    if rng.chance(30) {
        pattern += " . ?j :next ?i ; :title ?u";
        tests.push(format!(
            "{} || {}",
            text_test(rng, "?u"),
            text_test(rng, "?t")
        ));
    }
    let mut group = format!("{pattern} FILTER(({}))", tests.join(") && ("));
    group = match rng.below(6) {
        0 => format!("GRAPH :g {{ {group} }}"),
        1 => format!("GRAPH ?g {{ {group} }}"),
        2 => format!("?i :year 1960 OPTIONAL {{ {group} }}"),
        3 => format!("?i :year 1960 FILTER EXISTS {{ {group} }}"),
        _ => group,
    };
    match rng.below(6) {
        0 => format!("{PREFIXES}SELECT (COUNT(*) AS ?c) WHERE {{ {group} }}"),
        1 => format!(
            "{PREFIXES}SELECT * WHERE {{ {group} }} LIMIT {}",
            1 + rng.below(30)
        ),
        2 => format!("{PREFIXES}SELECT * WHERE {{ {group} }} ORDER BY ?t LIMIT 9"),
        3 => format!("{PREFIXES}ASK {{ {group} }}"),
        _ => format!("{PREFIXES}SELECT * WHERE {{ {group} }}"),
    }
}

/// Queries that test the objects of a predicate before they read its rows (the
/// last one per graph).
const WHOLE: &[&str] = &[
    "SELECT * WHERE { ?i :title ?t FILTER(CONTAINS(LCASE(?t), \"ri\")) }",
    "SELECT * WHERE { ?i :note ?n FILTER(REGEX(STR(?n), \"1.*\\\\d$\")) }",
    "SELECT (COUNT(*) AS ?c) WHERE { ?i :note ?n FILTER(STRSTARTS(?n, \"\")) }",
    "SELECT * WHERE { ?i :title ?t FILTER(REGEX(?t, \"^.st\")) } ORDER BY ?t LIMIT 20",
    "SELECT * WHERE { ?i :next ?j ; :title ?t FILTER(CONTAINS(?t, \"\\n\")) }",
    "SELECT * WHERE { GRAPH ?g { ?i :title ?t FILTER(CONTAINS(LCASE(?t), \"ri\")) } }",
];

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

fn answer(db: &mut Database, q: &str, mode: FilterPushdown, streaming: bool) -> QueryResult {
    let _mode = filter_pushdown_on_this_thread(mode);
    let _unforce = Unforce;
    force_streaming_on_this_thread(streaming);
    db.set_topk_options(if streaming {
        TopKOptions::ALL
    } else {
        TopKOptions::NONE
    });
    db.query(q).unwrap_or_else(|e| panic!("{e}: {q}"))
}

/// Every query by both executors against its FILTER evaluated after the
/// pattern: the same rows in the same order. (Without filter estimates, which
/// may choose another plan.) Returns how many had rows.
fn check_all(db: &mut Database, state: &str, queries: &[String]) -> usize {
    let mut found = 0;
    for q in queries {
        let expected = answer(db, q, FilterPushdown::Off, false);
        found += match &expected {
            QueryResult::Select(rows) => usize::from(!rows.rows.is_empty()),
            _ => 0,
        };
        for streaming in [false, true] {
            assert!(
                answer(db, q, FilterPushdown::Push, streaming) == expected,
                "{state}, streaming {streaming}: {q}"
            );
        }
    }
    found
}

#[test]
fn every_layout_gives_the_rows_of_the_evaluator() {
    let mut rng = Rng(0x7e57_7e57);
    let scratch = TempDir::new();
    let data = scratch.0.join("data.trig");
    fs::write(&data, dataset(&mut rng)).unwrap();
    let whole = WHOLE.iter().map(|q| format!("{PREFIXES}{q}"));
    let queries = whole.chain((0..70).map(|_| random_query(&mut rng)));
    let queries: Vec<String> = queries.collect();
    let mut add = String::new();
    for i in 0..80 {
        add += &item(&mut rng, 1500 + i, 1500);
    }
    let updates = [
        format!(
            "{PREFIXES}INSERT DATA {{ {add} GRAPH :g {{ {} }} }}",
            item(&mut rng, 1201, 1200)
        ),
        format!("{PREFIXES}DELETE WHERE {{ ?i :year 1960 ; :title ?t }}"),
    ];
    for (layout, mut db) in layouts(&data, &scratch.0) {
        let found = check_all(&mut db, layout, &queries);
        assert!(found > 25, "{layout}: {found} have rows");
        if layout == "memory" {
            for q in &queries[..WHOLE.len() - 1] {
                let ev = Evaluator::new(db.dict(), db.store());
                ev.evaluate(&parse(q).unwrap()).unwrap();
                assert!(ev.stats().values_visited > 0, "{q}");
            }
        }
        db.begin().unwrap();
        for u in &updates {
            db.query(u).unwrap();
        }
        check_all(
            &mut db,
            &format!("{layout}, in a transaction"),
            &queries[..40],
        );
        db.rollback().unwrap();
        check_all(&mut db, &format!("{layout}, rolled back"), &queries[40..]);
    }
}
