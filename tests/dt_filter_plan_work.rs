//! Data test: the work FILTER pushdown and the filter estimates save
//! (`src/query/filter_push.rs`, the optimizer's filter estimates), through
//! the evaluator's work counters ([`EvalStats::bgp_bindings`]: the partial
//! solutions the BGP joins produce) — never clocks. That the answers stay
//! the same is `tests/dt_filter_plan.rs`'s part; here each filtered query's
//! rows are also checked against the unfiltered query's rows filtered by
//! hand.
//!
//! The dataset: 600 films, each with a director (three films each), four
//! actors out of 2,000 people (each with a name of their own), a year (30
//! of them) and, for two films in three, a genre (two of them).

use gstore::dict::Dictionary;
use gstore::model::{IdTriple, Term};
use gstore::parser::sparql::parse;
use gstore::query::engine::{
    force_streaming_on_this_thread, sip_mode_on_this_thread, EvalStats, SipMode, TopKOptions,
};
use gstore::query::{Evaluator, QueryResult};
use gstore::store::TripleStore;

const PREFIX: &str = "PREFIX : <http://ex/> ";
const FILMS: usize = 600;
const PEOPLE: usize = 2000;

/// The films (see the module docs).
struct Films {
    dict: Dictionary,
    store: TripleStore,
}

/// Restores the thread's streaming hook — also when a query panics.
struct Unforce;

impl Drop for Unforce {
    fn drop(&mut self) {
        force_streaming_on_this_thread(false);
    }
}

impl Films {
    fn new() -> Films {
        let mut dict = Dictionary::new();
        let iri = |s: &str| Term::iri(format!("http://ex/{s}"));
        let pred = |dict: &mut Dictionary, s: &str| dict.intern_predicate(&iri(s).dict_key());
        let (director, actor, name, year, genre) = (
            pred(&mut dict, "director"),
            pred(&mut dict, "actor"),
            pred(&mut dict, "name"),
            pred(&mut dict, "year"),
            pred(&mut dict, "genre"),
        );
        let mut triples = Vec::new();
        for f in 0..FILMS {
            let film = dict.intern_term(&iri(&format!("f{f}")));
            let d = dict.intern_term(&iri(&format!("d{}", f / 3)));
            triples.push(IdTriple::new(film, director, d));
            for k in 0..4 {
                let a = dict.intern_term(&iri(&format!("a{}", (f * 4 + k) % PEOPLE)));
                triples.push(IdTriple::new(film, actor, a));
            }
            let y = dict.intern_term(&Term::plain_literal(format!("Y{}", f % 30)));
            triples.push(IdTriple::new(film, year, y));
            if f % 3 != 0 {
                let g = dict.intern_term(&iri(&format!("G{}", f % 2)));
                triples.push(IdTriple::new(film, genre, g));
            }
        }
        for a in 0..PEOPLE {
            let person = dict.intern_term(&iri(&format!("a{a}")));
            let n = dict.intern_term(&Term::plain_literal(format!("N{a}")));
            triples.push(IdTriple::new(person, name, n));
        }
        let mut store = TripleStore::new();
        store.bulk_load(triples);
        Films { dict, store }
    }

    /// Evaluate `q` by the streaming executor (every SELECT streamed) or the
    /// materializing evaluator: its rows, sorted, and the work counters.
    fn run(&self, q: &str, streaming: bool) -> (Vec<Vec<Option<String>>>, EvalStats) {
        let query = parse(&format!("{PREFIX}{q}")).unwrap();
        let _unforce = Unforce;
        force_streaming_on_this_thread(streaming);
        let options = if streaming {
            TopKOptions::ALL
        } else {
            TopKOptions::NONE
        };
        let ev = Evaluator::new(&self.dict, &self.store).with_topk_options(options);
        let QueryResult::Select(rs) = ev.evaluate(&query).unwrap() else {
            panic!("not a SELECT: {q}");
        };
        let mut rows = rs.rows;
        rows.sort();
        (rows, ev.stats())
    }
}

/// The column of variable `var` in the rows of `q` (`SELECT *` lists the
/// variables in the order they first occur).
fn column(q: &str, var: &str) -> usize {
    let mut seen: Vec<&str> = Vec::new();
    for word in q.split(|c: char| !(c.is_alphanumeric() || c == '?')) {
        if let Some(v) = word.strip_prefix('?') {
            if !seen.contains(&v) {
                seen.push(v);
            }
        }
    }
    seen.iter().position(|&v| v == var).unwrap()
}

/// The rows of `plain` (rows, then work) whose `var` passes `keep`.
fn filtered(
    plain: &(Vec<Vec<Option<String>>>, EvalStats),
    col: usize,
    keep: impl Fn(&str) -> bool,
) -> Vec<Vec<Option<String>>> {
    plain
        .0
        .iter()
        .filter(|r| r[col].as_deref().is_some_and(&keep))
        .cloned()
        .collect()
}

#[test]
fn a_filter_over_a_bgp_is_checked_inside_its_joins() {
    // `?f` is bound by the first pattern whatever the plan, so the
    // conjunct is checked on the first step's rows: two films in three
    // fail it, and the later steps extend only the others. (`STR(?f) < c`
    // gives the optimizer no estimate and the StringIndex no substring: the
    // plan and the candidates are the unfiltered query's.)
    let films = Films::new();
    let plain_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y . ?f :director ?d }";
    let filt_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y . ?f :director ?d \
                  FILTER(STR(?f) < \"http://ex/f2\") }";
    for streaming in [false, true] {
        let plain = films.run(plain_q, streaming);
        let filt = films.run(filt_q, streaming);
        let col = column(plain_q, "f");
        assert_eq!(
            filt.0,
            filtered(&plain, col, |f| f < "<http://ex/f2"),
            "streaming {streaming}"
        );
        assert!(!filt.0.is_empty());
        let (p, f) = (plain.1.bgp_bindings, filt.1.bgp_bindings);
        assert!(
            f * 2 < p,
            "streaming {streaming}: the filter cuts the joins' rows: {f} of {p} partial solutions"
        );
    }
}

#[test]
fn a_filter_over_a_bind_moves_below_it_into_the_bgp() {
    // The kit's q08 shape: FILTER over BIND over a BGP. The conjunct not
    // mentioning the BIND's variable is checked inside the BGP, the other
    // one after the BIND.
    let films = Films::new();
    let plain_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y \
                   BIND(CONCAT(STR(?y), \"!\") AS ?k) }";
    let filt_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y \
                  BIND(CONCAT(STR(?y), \"!\") AS ?k) \
                  FILTER(STR(?f) < \"http://ex/f2\" && STRLEN(?k) > 2) }";
    for streaming in [false, true] {
        let plain = films.run(plain_q, streaming);
        let filt = films.run(filt_q, streaming);
        let (cf, ck) = (column(plain_q, "f"), column(plain_q, "k"));
        let want: Vec<_> = filtered(&plain, cf, |f| f < "<http://ex/f2")
            .into_iter()
            .filter(|r| r[ck].as_deref().is_some_and(|k| k.len() > 4))
            .collect();
        assert_eq!(filt.0, want, "streaming {streaming}");
        assert!(!filt.0.is_empty());
        let (p, f) = (plain.1.bgp_bindings, filt.1.bgp_bindings);
        assert!(
            f < p,
            "streaming {streaming}: the conjunct below the BIND cuts the BGP's rows: {f} of {p}"
        );
    }
}

#[test]
fn a_restricted_right_side_gets_the_same_pushdown() {
    // Sideways information passing evaluates the OPTIONAL's right side for
    // the three films of `:d7` only; the FILTER of the group inside it is
    // pushed there as well. (A FILTER directly inside the OPTIONAL would be
    // its left-join condition instead.)
    let films = Films::new();
    let plain_q = "SELECT * WHERE { ?f :director :d7 \
                   OPTIONAL { ?f :year ?y . { ?f :genre ?g . ?f :actor ?a } } }";
    let filt_q = "SELECT * WHERE { ?f :director :d7 \
                  OPTIONAL { ?f :year ?y . { ?f :genre ?g . ?f :actor ?a \
                  FILTER(STR(?f) > \"http://ex/f22\") } } }";
    for streaming in [false, true] {
        let (plain, filt, full) = {
            let _sip = sip_mode_on_this_thread(SipMode::Always);
            let plain = films.run(plain_q, streaming);
            let filt = films.run(filt_q, streaming);
            let _off = sip_mode_on_this_thread(SipMode::Off);
            (plain, filt, films.run(filt_q, streaming))
        };
        assert_eq!(filt.0, full.0, "streaming {streaming}");
        assert_eq!(filt.0.len(), 6, "streaming {streaming}: {:?}", filt.0);
        let (p, f) = (plain.1.bgp_bindings, filt.1.bgp_bindings);
        // (The streaming executor evaluates this right side in full.)
        assert!(
            streaming || f < full.1.bgp_bindings,
            "the right side is restricted: {f} vs {}",
            full.1.bgp_bindings
        );
        assert!(
            f < p,
            "streaming {streaming}: the restricted right side is filtered inside its joins: \
             {f} of {p}"
        );
    }
}

#[test]
fn filter_estimates_steer_the_join_order() {
    // Unfiltered, the 400 genres come before the 600 years. `?y = "Y7"`
    // keeps one year in 30: starting with the years and extending only the
    // 20 films of `Y7` is cheaper. `STR(?y) = "Y7"` is pushed too but gives
    // no estimate, so its plan is the unfiltered one (the year last, where
    // the check saves no join).
    let films = Films::new();
    let est_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y FILTER(?y = \"Y7\") }";
    let plain_q = "SELECT * WHERE { ?f :genre ?g . ?f :year ?y FILTER(STR(?y) = \"Y7\") }";
    for streaming in [false, true] {
        let est = films.run(est_q, streaming);
        let plain = films.run(plain_q, streaming);
        assert_eq!(est.0, plain.0, "streaming {streaming}");
        assert!(!est.0.is_empty());
        let (e, p) = (est.1.bgp_bindings, plain.1.bgp_bindings);
        assert!(
            e < p,
            "streaming {streaming}: the estimates choose the cheaper order: {e} vs {p}"
        );
    }
}

#[test]
fn an_anchored_start_is_kept_under_a_selective_filter() {
    // The round-1 review's regression (the kit's x01 shape): `?n = c` keeps
    // one name in 2,000, which made a full scan of the names look cheap and
    // replaced the anchored start (the three films of `:d1`). A step costs
    // its unfiltered output, and the scan bound keeps the anchored plan.
    let films = Films::new();
    let plain_q = "SELECT * WHERE { ?m :director :d1 . ?m :actor ?a . ?a :name ?n }";
    let filt_q = "SELECT * WHERE { ?m :director :d1 . ?m :actor ?a . ?a :name ?n \
                  FILTER(?n = \"N13\") }";
    for streaming in [false, true] {
        let plain = films.run(plain_q, streaming);
        let filt = films.run(filt_q, streaming);
        let col = column(plain_q, "n");
        assert_eq!(
            filt.0,
            filtered(&plain, col, |n| n == "\"N13\""),
            "streaming {streaming}"
        );
        assert_eq!(filt.0.len(), 1);
        let (p, f) = (plain.1.bgp_bindings, filt.1.bgp_bindings);
        assert!(
            f <= p && f < PEOPLE as u64 / 10,
            "streaming {streaming}: no scan of the names: {f} partial solutions ({p} unfiltered)"
        );
    }
}
