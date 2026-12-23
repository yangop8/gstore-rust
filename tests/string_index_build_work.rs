//! The build of the dictionary substring index: the index it makes, against
//! one made here term by term, and its work — heap allocations, counted by
//! the test binary's allocator — instead of its time.
//!
//! The dictionary has what a real one has: freed ids in both spaces, terms
//! that are indexed under two strings (a number whose lexical form is not
//! the canonical one), escapes, language tags, terms shorter than a trigram,
//! several bytes to a character.

#[path = "common/alloc_counter.rs"]
mod alloc_counter;

use std::collections::{BTreeMap, HashMap};

use alloc_counter::blocks_during;
use gstore::dict::{Dictionary, Space};
use gstore::kvstore::StringIndex;
use gstore::model::Term;
use gstore::query::engine::dictionary_string_index;
use gstore::query::value::Value;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }
}

fn random_term(r: &mut Rng) -> Term {
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    const WORDS: [&str; 12] = [
        "",
        "a",
        "ab",
        "the ",
        "é",
        "漢字",
        "😀",
        "say \"hi\"",
        "back\\slash",
        "\nline\t",
        "aaaa",
        "x@y",
    ];
    let words = |r: &mut Rng| -> String { (0..r.below(5)).map(|_| WORDS[r.below(12)]).collect() };
    let n = r.below(400);
    let typed = |value: String, dt: &str| Term::typed_literal(value, format!("{XSD}{dt}"));
    match r.below(12) {
        0..=2 => Term::iri(format!("http://e/{}/{n}", ["a", "é", "b c"][r.below(3)])),
        3 => Term::Blank(format!("b{n}")),
        4 | 5 => Term::plain_literal(format!("{}{n}", words(r))),
        6 => Term::plain_literal(words(r)),
        7 => Term::Literal {
            value: words(r),
            datatype: None,
            lang: Some(["en", "de-AT"][r.below(2)].into()),
        },
        8 => typed(
            format!("{}{n}", ["", "00", "+", " ", "x"][r.below(5)]),
            "integer",
        ),
        9 => typed(format!("{n}.{}0", r.below(3)), "decimal"),
        10 => typed(["1", "true", "0", "yes"][r.below(4)].into(), "boolean"),
        _ => typed(words(r), ["string", "token"][r.below(2)]),
    }
}

/// `n` draws interned, a fifth of the terms freed again.
fn random_dictionary(r: &mut Rng, n: usize) -> Dictionary {
    let mut dict = Dictionary::new();
    let mut keys = Vec::new();
    for _ in 0..n {
        let t = random_term(r);
        dict.intern_term(&t);
        keys.push(t);
    }
    for t in &keys {
        if r.below(5) == 0 {
            // (Some were drawn twice: nothing is left to free then.)
            match t {
                Term::Literal { .. } => dict.free_literal(&t.dict_key()),
                _ => dict.free_entity(&t.dict_key()),
            };
        }
    }
    dict
}

/// Trigram → ids, and every id.
type Parts = (BTreeMap<u32, Vec<u32>>, Vec<u32>);

/// What an index holds, read from its serialized form.
fn parts(idx: &StringIndex) -> Parts {
    type Fields = (HashMap<u32, String>, HashMap<u32, Vec<u32>>, Vec<u32>, bool);
    let bytes = bincode::serialize(idx).unwrap();
    let (by_id, trigrams, ids, keeps_strings): Fields = bincode::deserialize(&bytes).unwrap();
    assert!(by_id.is_empty() && !keeps_strings);
    (trigrams.into_iter().collect(), ids)
}

/// The same from the definition: each term under the text of its value's
/// canonical form and under its own lexical form.
fn expected(dict: &Dictionary) -> Parts {
    let mut trigrams: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut ids = Vec::new();
    for space in [Space::Entity, Space::Literal] {
        for id in space.first_id()..dict.id_limit(space) {
            let Some(key) = dict.resolve(space, id) else {
                continue;
            };
            ids.push(id);
            let term = Term::from_dict_key(&key).unwrap();
            let own = match &term {
                Term::Iri(s) | Term::Blank(s) | Term::Literal { value: s, .. } => s.clone(),
            };
            for form in [Value::from_term(&term).lexical(), own] {
                for w in form.as_bytes().windows(3) {
                    let gram = u32::from_be_bytes([0, w[0], w[1], w[2]]);
                    let list = trigrams.entry(gram).or_default();
                    if list.last() != Some(&id) {
                        list.push(id);
                    }
                }
            }
        }
    }
    (trigrams, ids)
}

#[test]
fn the_index_holds_exactly_the_trigrams_of_the_dictionary() {
    for seed in 1..=30u64 {
        let mut r = Rng(seed * 7919);
        let dict = random_dictionary(&mut r, 100 + seed as usize * 60);
        let live = dict.entity_num() + dict.literal_num();
        let slots = |s: Space| (dict.id_limit(s) - s.first_id()) as usize;
        let holes = slots(Space::Entity) + slots(Space::Literal) - live;
        assert!(live >= 64 && holes > 0, "{live} terms, {holes} holes");
        let idx = dictionary_string_index(&dict).expect("large enough for an index");
        assert_eq!(idx.len(), live);
        let (trigrams, ids) = parts(&idx);
        let (want_trigrams, want_ids) = expected(&dict);
        assert_eq!(ids, want_ids, "seed {seed}");
        assert_eq!(trigrams, want_trigrams, "seed {seed}");
    }
}

/// The text of a term is read in the dictionary, not copied: what a build
/// allocates is the growth of its lists, far less than one block a term.
#[test]
fn a_build_does_not_allocate_for_each_term() {
    let mut dict = Dictionary::new();
    let n = 60_000;
    for i in 0..n / 2 {
        dict.intern_entity(&format!("<http://example.org/item/{i}>"));
        dict.intern_literal(&match i % 3 {
            0 => format!("\"the label of number {i}\""),
            1 => format!("\"étiquette {i}\"@fr"),
            _ => format!("\"{i} items\""),
        });
    }
    let (idx, work) = blocks_during(|| dictionary_string_index(&dict).unwrap());
    assert_eq!(idx.len(), n);
    // The work ran on this thread: the lists alone hold an id for every
    // trigram of every term.
    assert!(work.bytes > n * 10 * 4, "{work:?}");
    assert!((work.allocs as usize) < n / 2, "{work:?} for {n} terms");
}
