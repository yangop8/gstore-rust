//! The lists of substring filters: a scan of a dictionary, and a test of one
//! term, against the index; what is kept, and how much of it.

use super::*;

/// SplitMix64: a small deterministic PRNG (no dependencies).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

/// Every datatype the engine computes with, one it compares, and others.
const DATATYPES: &[&str] = &[
    "integer",
    "nonPositiveInteger",
    "negativeInteger",
    "long",
    "int",
    "short",
    "byte",
    "nonNegativeInteger",
    "positiveInteger",
    "unsignedLong",
    "unsignedInt",
    "unsignedShort",
    "unsignedByte",
    "decimal",
    "double",
    "float",
    "boolean",
    "string",
    "dateTime",
    "date",
    "gYear",
    "unknown",
];

/// Lexical forms whose canonical form differs, for some datatype or other,
/// and ones that are valid for none.
const NUMBERS: &[&str] = &[
    "0",
    "1",
    "-1",
    "+1",
    "0012",
    "12",
    "-12",
    "-7.50",
    "-0.5",
    "0.5",
    "0.",
    "7.",
    "123456789012345678901234567890",
    "123456789012345678901234567890123456789012345678",
    "1234567890123456789012345678901234567890.25",
    "-0",
    "-0.0",
    "1200",
    "0012.500",
    "12.5",
    ".5",
    "5.",
    "1e3",
    "1E-3",
    "1.5e10",
    "12345678901234567890123",
    "1e400",
    "-1e400",
    "1e300",
    "INF",
    "-INF",
    "+INF",
    "NaN",
    "true",
    "false",
    " 12 ",
    " true ",
    "1.50",
    "100000000000000000000.5",
    "300",
    "2020-01-01T00:00:00Z",
    "2020-01-01",
    "-00120",
    "0.0000001",
];

/// A number of some digits, with a sign, a point, an exponent and zeros at its
/// ends now and then.
fn number(rng: &mut Rng) -> String {
    let digits = |rng: &mut Rng, most: usize| -> String {
        let n = rng.below(most + 1);
        (0..n).map(|_| rng.pick(b"00125") as char).collect()
    };
    let most = rng.pick(&[2, 4, 9, 20]);
    let mut n = rng.pick(&["", "", "", "-", "+"]).to_string();
    n += &digits(rng, most);
    n += rng.pick(&["", ".", "."]);
    n += &digits(rng, most);
    if rng.below(8) == 0 {
        n += rng.pick(&["e2", "E-3", "e15"]);
    }
    n
}

/// A string of a few syllables, some with characters a key escapes.
fn text(rng: &mut Rng) -> String {
    const PARTS: &[&str] = &[
        "lo",
        "ve",
        "ab",
        "abc",
        " ",
        "12",
        "0",
        "1",
        ".",
        "e",
        "é",
        "\u{1f600}",
        "\"",
        "\\",
        "\n",
        "\t",
        "\r",
        "n",
        "true",
        "INF",
        "http://",
        "/",
        "#",
    ];
    (0..rng.below(8)).map(|_| rng.pick(PARTS)).collect()
}

fn term(rng: &mut Rng) -> Term {
    let datatype = |name: &str| format!("http://www.w3.org/2001/XMLSchema#{name}");
    match rng.below(8) {
        0 => Term::iri(format!("http://e/{}", text(rng))),
        1 => Term::blank(format!("b{}", rng.below(5000))),
        2 => Term::Literal {
            value: text(rng),
            datatype: None,
            lang: Some(rng.pick(&["en", "de", "en-GB"]).to_string()),
        },
        3 => Term::typed_literal(text(rng), datatype(rng.pick(DATATYPES))),
        4 => Term::typed_literal(rng.pick(NUMBERS), datatype(rng.pick(DATATYPES))),
        5 => Term::typed_literal(number(rng), datatype(rng.pick(DATATYPES))),
        _ => Term::plain_literal(text(rng)),
    }
}

/// A dictionary of `n` random terms (some the same), a few of them freed and
/// the ids of some of those used again, with two damaged keys.
fn dictionary(rng: &mut Rng, n: usize) -> Dictionary {
    let mut dict = Dictionary::new();
    let ids: Vec<u32> = (0..n).map(|_| dict.intern_term(&term(rng))).collect();
    for key in ["\"open abc", "\"tru\\u0065 abc\"", "\"x\"abc"] {
        dict.try_intern_new(Space::Literal, key).unwrap();
    }
    for _ in 0..n / 20 {
        let id = rng.pick(&ids);
        dict.retire(Space::of_id(id), id);
    }
    for _ in 0..n / 40 {
        dict.intern_term(&term(rng));
    }
    dict
}

fn needles(texts: &[String]) -> Needles {
    Needles {
        texts: texts.to_vec(),
        literal: false,
    }
}

/// Constants to look for: pieces of the texts filters compare, and others.
fn constants(rng: &mut Rng, dict: &Dictionary, n: usize) -> Vec<Vec<String>> {
    let mut texts = Vec::new();
    for space in [Space::Entity, Space::Literal] {
        let _ = dict.for_each_term(space, space.first_id(), |_, key| {
            let (canonical, own) = substring_forms(key);
            texts.push(canonical.into_owned());
            texts.extend(own);
            ControlFlow::Continue(())
        });
    }
    let piece = |rng: &mut Rng| loop {
        let whole: Vec<char> = if rng.below(6) == 0 {
            text(rng).chars().collect()
        } else {
            texts[rng.below(texts.len())].chars().collect()
        };
        let from = rng.below(whole.len().max(1));
        let len = match rng.below(4) {
            0 => whole.len(),
            _ => 1 + rng.below(6),
        };
        let piece: String = whole.iter().skip(from).take(len).collect();
        if piece.len() >= 3 {
            return piece;
        }
    };
    (0..n)
        .map(|_| (0..1 + rng.below(3) / 2).map(|_| piece(rng)).collect())
        .collect()
}

/// A scan finds the very list the index gives, for every kind of term and of
/// constant; its literals; and the test of a term agrees.
#[test]
fn a_scan_lists_what_an_index_lists() {
    let mut rng = Rng(0x5ca0_1157);
    let (mut found, mut long) = (0, 0);
    for round in 0..6 {
        let dict = dictionary(&mut rng, 300 + 500 * round);
        let index = dictionary_string_index(&dict).unwrap();
        for texts in constants(&mut rng, &dict, 150) {
            let needles = needles(&texts);
            let want = index_list(&index, &needles);
            let key = ListKey::new(&needles, false);
            let got = scan_dictionary(&dict, &key, None).unwrap();
            assert_eq!(got, want, "{texts:?}");
            // What is kept is bounded in ids.
            assert_eq!(got.capacity(), got.len(), "{texts:?}");
            let literals: Vec<u32> = want.iter().copied().filter(|&i| !is_entity_id(i)).collect();
            let of_literals = ListKey::new(&needles, true);
            assert_eq!(
                scan_dictionary(&dict, &of_literals, None).unwrap(),
                literals,
                "{texts:?}"
            );
            long += usize::from(key.grams.len() > Trigrams::PASSES);
            let grams = Trigrams::new(key.grams);
            for space in [Space::Entity, Space::Literal] {
                let _ = dict.for_each_term(space, space.first_id(), |id, term| {
                    assert_eq!(
                        grams.hold_for(term),
                        want.binary_search(&id).is_ok(),
                        "{term:?} for {texts:?}"
                    );
                    ControlFlow::Continue(())
                });
            }
            found += want.len();
        }
    }
    assert!(
        found > 10_000 && long > 20,
        "{found} terms, {long} long constants"
    );
}

/// The canonical form of a number and a boolean consists of the bytes a
/// trigram is ruled out by; where it is not made (it is a piece of the
/// literal's own form), and for every other literal, it has no text of its own.
#[test]
fn only_numbers_and_booleans_have_a_canonical_form_of_their_own() {
    let mut rng = Rng(0x0dd_1e5);
    let numbers: Vec<String> = NUMBERS
        .iter()
        .map(|n| n.to_string())
        .chain((0..20_000).map(|_| number(&mut rng)))
        .collect();
    let (mut own, mut read, mut pieces) = (0, 0, 0);
    for name in DATATYPES {
        let datatype = format!("http://www.w3.org/2001/XMLSchema#{name}");
        for number in &numbers {
            let value = Value::from_term(&Term::typed_literal(number, datatype.clone()));
            let canonical = value.lexical();
            if may_differ(number, &datatype) {
                own += usize::from(canonical != *number);
            } else {
                assert!(number.contains(&canonical), "{number} {name}: {canonical}");
                read += 1;
                pieces += usize::from(canonical != *number);
            }
            if canonical != *number {
                for w in canonical.as_bytes().windows(3) {
                    assert!(in_number(&[w[0], w[1], w[2]]), "{canonical}");
                }
            }
        }
    }
    assert!(
        own > 20_000 && read > 100_000 && pieces > 10_000,
        "{own} differ, {read} are read as they are, {pieces} of them hold another form"
    );
}

/// Over typed literals, only the numbers a missing trigram could be found in
/// are parsed: nothing else is copied out of its key.
#[test]
fn a_typed_literal_is_read_in_its_key() {
    let holds = |needle: &str, value: &str, name: &str| {
        let key = Term::typed_literal(value, format!("http://www.w3.org/2001/XMLSchema#{name}"));
        let grams = ListKey::new(&needles(&[needle.to_string()]), false).grams;
        Trigrams::new(grams).hold_for(&key.dict_key())
    };
    assert!(holds("12.5", "0012.500", "decimal"));
    assert!(holds("0012", "0012", "integer"));
    assert!(holds("true", "1", "boolean"));
    assert!(!holds("true", "1", "integer"));
    assert!(!holds("2021", "2020-01-01", "date"));
    assert!(!holds("12a", "0012", "integer"));
    assert!(holds("12.0", "12", "double") && !holds("12.0", "12", "decimal"));
    assert!(holds("-12", "-0012", "integer") && !holds("-12", "0012", "integer"));
    for (value, name) in [
        ("0012.500", "decimal"),
        ("0012", "integer"),
        ("12.25", "double"),
        ("12.5", "float"),
        ("2020-01-01", "date"),
    ] {
        let datatype = format!("http://www.w3.org/2001/XMLSchema#{name}");
        assert!(!may_differ(value, &datatype), "{value} is parsed");
    }
    assert!(holds("2020-01", "2020-01-01", "date"));
}

fn list(n: usize) -> IdList {
    Arc::new((0..n as u32).collect())
}

fn key_of(i: usize) -> ListKey {
    ListKey::new(&needles(&[format!("needle {i}")]), false)
}

/// The lists kept are bounded together, in number and in ids, not each.
#[test]
fn what_is_kept_is_bounded_as_a_sum() {
    let mut lists = Lists::default();
    for i in 0..20 {
        lists.put(&key_of(i), &list(10));
        assert!(lists.kept.len() <= KEPT_LISTS);
    }
    assert_eq!((lists.kept.len(), lists.ids), (KEPT_LISTS, 10 * KEPT_LISTS));
    assert!(lists.get(&key_of(11)).is_none() && lists.get(&key_of(12)).is_some());
    // Four lists of 0.7 Mi ids: two fit.
    for i in 0..4 {
        lists.put(&key_of(100 + i), &list(700 << 10));
        assert!(lists.ids <= KEPT_IDS);
        let ids: usize = lists.kept.iter().map(|(_, l)| l.len()).sum();
        assert_eq!(ids, lists.ids);
    }
    assert!(lists.get(&key_of(101)).is_none() && lists.get(&key_of(102)).is_some());
    // One that is too long for the place changes nothing.
    let before = lists.kept.len();
    lists.put(&key_of(200), &list(KEPT_IDS + 1));
    assert_eq!(lists.kept.len(), before);
}

/// The list of all terms answers for the literals too, not the other way
/// around.
#[test]
fn a_list_of_all_terms_serves_where_literals_would_do() {
    let key = |literals| ListKey::new(&needles(&["needle".to_string()]), literals);
    let mut lists = Lists::default();
    lists.put(&key(true), &list(3));
    assert!(lists.get(&key(true)).is_some() && lists.get(&key(false)).is_none());
    let mut lists = Lists::default();
    lists.put(&key(false), &list(3));
    assert!(lists.get(&key(true)).is_some() && lists.get(&key(false)).is_some());
}

/// Different questions are counted, not scans; a list too long to keep is
/// asked for again. Another dictionary state has none of the lists, and one
/// scan of it for free; a snapshot starts the count over.
#[test]
fn different_questions_are_counted() {
    let mut scanned = ScannedLists::default();
    for _ in 0..4 {
        scanned.add(7, &key_of(1), &list(3));
    }
    assert_eq!(scanned.seen(), (1, 1));
    assert!(!scanned.enough(7));
    assert!(scanned.get(7, &key_of(1)).is_some() && scanned.get(8, &key_of(1)).is_none());
    for _ in 0..2 {
        scanned.add(7, &key_of(2), &list(KEPT_LIST + 1));
    }
    assert_eq!(scanned.seen(), (1, 3));
    assert!(scanned.enough(7) && !scanned.enough(8));
    scanned.keep_only(7);
    assert_eq!(scanned.seen(), (1, 3));
    let snapshot = scanned.for_a_snapshot();
    assert_eq!(snapshot.seen(), (1, 0));
    assert!(snapshot.get(7, &key_of(1)).is_some());
    scanned.add(8, &key_of(1), &list(3));
    assert_eq!(scanned.seen(), (1, 3));
    assert!(scanned.get(7, &key_of(1)).is_none());
    scanned.add(8, &key_of(2), &list(3));
    assert!(scanned.enough(8) && scanned.enough(9));
    scanned.keep_only(9);
    assert_eq!(scanned.seen(), (0, 4));
    scanned.clear();
    assert!(!scanned.enough(8));
    // One question to each state never adds up.
    for generation in 1..20 {
        scanned.add(generation, &key_of(1), &list(3));
        assert_eq!(scanned.seen(), (1, 1));
    }
}

/// A raised flag ends a scan at its next check.
#[test]
fn a_cancelled_scan_ends() {
    let mut rng = Rng(1);
    let dict = dictionary(&mut rng, 3000);
    let key = key_of(0);
    let flag = AtomicBool::new(true);
    let r = scan_dictionary(&dict, &key, Some(&flag));
    assert!(matches!(r, Err(GStoreError::Cancelled)), "{r:?}");
}

/// The plan sees what it would see with an index: every candidate set it can
/// read is the one the index gives, IRIs included, and the order it chooses is
/// the same. A set it cannot read may be missing, or hold only the literals.
#[test]
fn a_set_the_plan_reads_is_the_one_an_index_gives() {
    let _when = substring_scans_on_this_thread(0, usize::MAX);
    let mut data = String::from("@prefix : <http://ex/> .\n");
    for i in 0..5000 {
        data += &format!(
            ":river{i} :title \"{} river {}\" ; :tag \"river {}\" , :river{} , \"0{i}.50\"^^\
             <http://www.w3.org/2001/XMLSchema#decimal> .\n",
            i % 90,
            i % 70,
            i % 50,
            i % 40
        );
    }
    data += ":a :one \"river 7\" , :river7 . :b :few :river1 , :river2 , :river3 , :c .\n";
    let db = crate::Database::build_from_str("sets", &data).unwrap();
    let index = dictionary_string_index(db.dict()).unwrap();
    let (mut read, mut left, mut literals) = (0, 0, 0);
    for body in [
        "?i :title ?t . ?j :tag ?t .",
        "?i :tag ?t . ?t :title ?u .",
        "?i :tag ?t . ?i :title ?u . ?j :tag ?u .",
        "?i :title ?u ; :tag ?t .",
        "?i :tag ?t .",
        ":a :one ?t . ?i :tag ?t .",
        "?x :few ?t . ?t :title ?u .",
        "?x :one ?t . ?i :title ?u .",
    ] {
        for filter in ["CONTAINS(?t, T)", "CONTAINS(STR(?t), T)", "REGEX(?t, T)"] {
            for text in ["river", "river 7", "http://ex/river1", "7.5", "zzz"] {
                if filter.starts_with("REGEX") && text.contains('.') {
                    continue; // (Not plain text.)
                }
                let filter = filter.replace("T)", &format!("\"{text}\")"));
                let q =
                    format!("PREFIX : <http://ex/> SELECT * WHERE {{ {body} FILTER({filter}) }}");
                let Query::Select(select) = crate::parser::sparql::parse(&q).unwrap() else {
                    panic!("{q}")
                };
                let layout = VarLayout::build(&select.pattern);
                let GraphPattern::Filter(filters, inner) = &select.pattern else {
                    panic!("{q}")
                };
                let GraphPattern::Bgp(tps) = &**inner else {
                    panic!("{q}")
                };
                let prepare = |ev: &Evaluator<'_, TripleStore>| {
                    let constraints = ev.filter_string_constraints(filters, &layout);
                    assert_eq!(constraints.len(), 1, "{q}");
                    match ev.prepare_bgp_for(tps, &layout, &constraints, false) {
                        PreparedBgp::Plan(p) => (p.cands, format!("{:?}", p.exec)),
                        _ => panic!("{q}"),
                    }
                };
                let indexed = Evaluator::new(db.dict(), db.store());
                let (want, plan) = prepare(&indexed.with_string_index(Arc::clone(&index)));
                let (got, same) = prepare(&Evaluator::new(db.dict(), db.store()));
                assert_eq!(plan, same, "{q}");
                let t = layout.index["t"];
                let set = |of: &Candidates| of.get(&t).map(|s| s.to_vec());
                let whole = set(&want).unwrap();
                let occurrences = SeedOccurrences::new(tps, &layout, &FilterEstimates::default());
                if tps.len() > 1 && occurrences.plan_reads(t) {
                    assert_eq!(set(&got).unwrap(), whole, "{q}");
                    read += 1;
                } else if let Some(set) = set(&got) {
                    let of_literals: Vec<u32> = whole
                        .iter()
                        .copied()
                        .filter(|&i| !is_entity_id(i))
                        .collect();
                    assert!(set == whole || set == of_literals, "{q}");
                    literals += usize::from(set != whole);
                } else {
                    left += 1;
                }
                for v in 0..layout.len() {
                    assert!(v == t || got.get(&v) == want.get(&v), "{q}");
                }
            }
        }
    }
    assert!(
        read >= 45 && left > 0 && literals > 0,
        "{read} read, {left} left out, {literals} of literals only"
    );
}
