//! What an out-of-core dictionary remembers of the texts it has read: a mark of
//! each, eight bytes that tell of most constants that the text does not hold
//! them, without the text.
//!
//! A FILTER that looks for a constant in the texts of a variable (`CONTAINS`,
//! `STRSTARTS`, `STRENDS`, a plain `REGEX`) needs each of them, and most of them
//! for a `no`. The strings may all be in the [`TermCache`](super::cache::TermCache):
//! then it still takes a look-up, a lock and two or three cache lines of the CPU
//! that nothing else has touched lately to have one. The mark is one entry of a
//! table that lies in the order of the ids, and neighbours in a predicate's list
//! are mostly neighbours there.
//!
//! # A mark
//! The set of the pairs of neighbouring bytes of the text, the start and the end
//! of it counted as bytes of their own, ASCII letters in lower case, each pair
//! hashed to one of [`PAIRS`] bits; and a bit for a text that is not all ASCII.
//! A text that holds a constant holds all pairs of it, so a mark that lacks one
//! says `no` for certain. Any other answer is `perhaps`: the text is read
//! ([`TextSieve`]). It takes the same time for a constant never asked for
//! before; the mark is of the text alone.
//!
//! `LCASE`, `UCASE` and the flag `i` change letters beyond ASCII too, some of
//! them into ASCII ones, so there a text that is not all ASCII is always read. A
//! long text ([`LONGEST`]) has most of the bits, and one whose key is written
//! with an escape is no slice of it: both are marked as holding everything.
//!
//! # The table
//! A fixed number of entries, each for the ids that lead to it, which take it
//! from each other ([`TextMarks`]): what is forgotten is read again. An entry
//! names its id, so a mark is never taken for another's. Entries are read and
//! written without a lock. The table is made in pieces as texts are read.
//!
//! To note a mark takes a good part of the time in which a text is read from its
//! page. A few texts of solutions are marked when they are read first; but a pass
//! over all texts of a predicate notes them only if there was such a pass before
//! ([`TextMarks::passed_before`]): who asks once, or after each time that a term
//! was freed, pays for nothing.
//!
//! An id may be freed and stand for another term later. The table belongs to one
//! epoch of the dictionary: whoever reads a text takes the table before the
//! text, so what it notes after the id was freed is noted in a table that nobody
//! asks any more (see the module docs of
//! [`disk_dict`](crate::kvstore::disk_dict)).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::Space;
use crate::model::term::KeyParts;

/// Entries that are made together: a page of memory.
const PIECE: usize = 512;
/// A smaller table is not worth having.
const FEWEST: usize = 1 << 16;
/// The bits of an entry that are the mark; the others name its id.
const MARK_BITS: u32 = 56;
/// How many ids, one table length after the other, an entry tells apart, as a
/// power of two: with one bit for the space, what is left of it.
const TURN_BITS: u32 = u64::BITS - MARK_BITS - 1;
/// The bits for pairs of bytes.
const PAIRS: u64 = MARK_BITS as u64 - 1;
/// The bit of a text that is not all ASCII.
const WIDE: u64 = 1 << PAIRS;
/// The mark of a text that may hold anything.
const ANYTHING: u64 = (1 << MARK_BITS) - 1;
/// The bytes that stand for the start and the end of a text. (One that holds
/// them has a pair more in its mark.)
const START: u8 = 2;
const END: u8 = 3;
/// A longer text is not looked through: it has most pairs.
const LONGEST: usize = 512;
/// The most constants one of which a text is to hold.
const MOST_WANTED: usize = 16;
/// How many passes over many texts are remembered.
const PASSES: usize = 32;

/// The mark of a text (see the [module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mark(u64);

/// The share of a byte, an ASCII letter in lower case, in the hash of a pair.
/// (A multiplier with which the pairs of common words share few bits.)
const SHARES: [u32; 256] = {
    let mut shares = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let lower = (byte as u8).to_ascii_lowercase() as u32;
        shares[byte] = lower.wrapping_mul(0x27D4_EB2F);
        byte += 1;
    }
    shares
};

/// The bit of a pair of bytes with these [shares](SHARES).
#[inline]
fn bit(a: u32, b: u32) -> u64 {
    let hash = (a << 8).wrapping_add(b);
    1 << ((u64::from(hash) * PAIRS) >> 32)
}

/// The bit of a pair of bytes.
#[inline]
fn pair(a: u8, b: u8) -> u64 {
    bit(SHARES[usize::from(a)], SHARES[usize::from(b)])
}

impl Mark {
    fn of_text(text: &str) -> Mark {
        if text.len() > LONGEST {
            return Mark(ANYTHING);
        }
        let (mut bits, mut last, mut all) = (0, SHARES[usize::from(START)], 0);
        for &byte in text.as_bytes() {
            all |= byte;
            let next = SHARES[usize::from(byte)];
            bits |= bit(last, next);
            last = next;
        }
        let wide = if all.is_ascii() { 0 } else { WIDE };
        Mark(bits | bit(last, SHARES[usize::from(END)]) | wide)
    }

    /// Of the text of the term with this dictionary key: its lexical form,
    /// whatever its datatype.
    pub(crate) fn of_key(key: &str) -> Mark {
        match KeyParts::of(key) {
            Some(KeyParts::Literal { value: text, .. })
            | Some(KeyParts::Iri(text) | KeyParts::Blank(text)) => Mark::of_text(text),
            None => Mark(ANYTHING),
        }
    }
}

/// One of the things a text is to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wanted {
    pairs: u64,
    /// In whatever case: a text that is not all ASCII may hold it anyway.
    folded: bool,
}

/// What a text must hold for a test to be true of it: one of some constants. A
/// dictionary that keeps [`TextMarks`] tells most texts that hold none of them
/// without reading the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSieve {
    any: Vec<Wanted>,
}

impl TextSieve {
    /// For a text that holds `part`, at its start or its end if so said, and
    /// if `folded`, in whatever case. `None` if that says nothing of a text, or
    /// is not known to.
    pub(crate) fn part(part: &str, start: bool, end: bool, folded: bool) -> Option<TextSieve> {
        // (`ſ` matches `s` where case does not count.)
        if folded && !part.is_ascii() {
            return None;
        }
        let (mut pairs, mut last) = (0, start.then_some(START));
        for &byte in part.as_bytes() {
            pairs |= last.map_or(0, |last| pair(last, byte));
            last = Some(byte);
        }
        if let (true, Some(last)) = (end, last) {
            pairs |= pair(last, END);
        }
        (pairs != 0).then(|| TextSieve {
            any: vec![Wanted { pairs, folded }],
        })
    }

    /// For a text that `self` or `other` is for; `None` when there are too many
    /// constants.
    pub(crate) fn or(mut self, other: TextSieve) -> Option<TextSieve> {
        self.any.extend(other.any);
        (self.any.len() <= MOST_WANTED).then_some(self)
    }

    /// For a text that both `self` and `other` are for.
    pub(crate) fn and(self, other: &TextSieve) -> TextSieve {
        if self.any.len() * other.any.len() > MOST_WANTED {
            return self;
        }
        let both = |a: &Wanted, b: &Wanted| Wanted {
            pairs: a.pairs | b.pairs,
            folded: a.folded || b.folded,
        };
        let pairs = self.any.iter();
        let any = pairs.flat_map(|a| other.any.iter().map(move |b| both(a, b)));
        TextSieve { any: any.collect() }
    }

    /// Whether the text of `mark` may be one that this is for.
    #[inline]
    pub(crate) fn admits(&self, Mark(bits): Mark) -> bool {
        self.any
            .iter()
            .any(|w| bits & w.pairs == w.pairs || (w.folded && bits & WIDE != 0))
    }
}

/// What an out-of-core dictionary remembers of the texts of entities and
/// literals it has read, by id: which pairs of letters are in them, in eight
/// bytes each.
pub struct TextMarks {
    pieces: Box<[OnceLock<Box<[AtomicU64]>>]>,
    /// The number of entries, a power of two.
    entries: usize,
    /// The first and the last id and the number of ids of the last passes.
    passes: Mutex<VecDeque<(u32, u32, usize)>>,
}

impl std::fmt::Debug for TextMarks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextMarks")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl TextMarks {
    /// The bytes of the largest table that takes no more than `bytes`; 0 when
    /// that is too few for any.
    pub(crate) fn bytes_within(bytes: usize) -> usize {
        let entries = (bytes / size_of::<AtomicU64>()).checked_ilog2();
        let entries = entries.map_or(0, |bits| 1 << bits);
        if entries < FEWEST {
            return 0;
        }
        entries * size_of::<AtomicU64>()
    }

    /// An empty table of `bytes` ([`bytes_within`](Self::bytes_within)) once it
    /// is full.
    pub(crate) fn new(bytes: usize) -> TextMarks {
        let entries = bytes / size_of::<AtomicU64>();
        assert!(entries.is_power_of_two() && entries >= FEWEST);
        TextMarks {
            pieces: (0..entries / PIECE).map(|_| OnceLock::new()).collect(),
            entries,
            passes: Mutex::default(),
        }
    }

    /// Of how many texts it keeps the marks at most.
    pub(crate) fn len(&self) -> usize {
        self.entries
    }

    /// Whether there was a pass over the texts of `ids`, ascending, before this
    /// one (see the [module docs](self)).
    pub(crate) fn passed_before(&self, ids: &[u32]) -> bool {
        let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
            return false;
        };
        let pass = (first, last, ids.len());
        let mut passes = self.passes.lock().unwrap_or_else(PoisonError::into_inner);
        if passes.contains(&pass) {
            return true;
        }
        if passes.len() == PASSES {
            passes.pop_front();
        }
        passes.push_back(pass);
        false
    }

    /// Where the mark of `id` is, and what the entry says of the id; `None` for
    /// one that has none.
    #[inline]
    fn place(&self, space: Space, id: u32) -> Option<(usize, u64)> {
        let space_bit = match space {
            Space::Entity => 0,
            Space::Literal => 1 << TURN_BITS,
            Space::Predicate => return None,
        };
        let index = id.checked_sub(space.first_id())? as usize;
        let turn = (index >> self.entries.trailing_zeros()) as u64;
        let named = turn < 1 << TURN_BITS;
        named.then_some((index & (self.entries - 1), space_bit | turn))
    }

    /// The mark of the text of `id`, if it is known.
    #[inline]
    pub(crate) fn get(&self, space: Space, id: u32) -> Option<Mark> {
        let (at, name) = self.place(space, id)?;
        let entry = self.pieces[at / PIECE].get()?[at % PIECE].load(Ordering::Relaxed);
        // (A mark has the pair of the text's end at least.)
        (entry != 0 && entry >> MARK_BITS == name).then_some(Mark(entry & ANYTHING))
    }

    /// Note the mark of the text of `id`, read after the table was taken from
    /// the dictionary.
    pub(crate) fn set(&self, space: Space, id: u32, Mark(bits): Mark) {
        let Some((at, name)) = self.place(space, id) else {
            return;
        };
        let piece =
            self.pieces[at / PIECE].get_or_init(|| (0..PIECE).map(|_| AtomicU64::new(0)).collect());
        piece[at % PIECE].store(name << MARK_BITS | bits, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Term;

    /// Numbers that look random, the same each time.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % n
        }

        fn text(&mut self, longest: usize) -> String {
            let letters: Vec<char> = "abcstkABCSTK .1éÉßſKİ\u{2}\u{3}".chars().collect();
            let length = self.below(longest + 1);
            (0..length)
                .map(|_| letters[self.below(letters.len())])
                .collect()
        }
    }

    #[test]
    fn a_text_that_holds_a_part_is_never_sieved_out() {
        let mut n = Numbers(7);
        let (mut held, mut dropped) = (0, 0);
        for _ in 0..200_000 {
            let (text, part) = (n.text(12), n.text(3));
            let mark = Mark::of_text(&text);
            for (start, end, holds) in [
                (false, false, text.contains(&part)),
                (true, false, text.starts_with(&part)),
                (false, true, text.ends_with(&part)),
            ] {
                let Some(sieve) = TextSieve::part(&part, start, end, false) else {
                    continue;
                };
                assert!(!holds || sieve.admits(mark), "{part:?} in {text:?}");
                held += usize::from(holds);
                dropped += usize::from(!sieve.admits(mark));
            }
            if let Some(sieve) = TextSieve::part(&part, false, false, true) {
                let lower = text.to_lowercase().contains(&part);
                let upper = text.to_uppercase().contains(&part);
                let pattern = regex::RegexBuilder::new(&regex::escape(&part))
                    .case_insensitive(true)
                    .build();
                let any = held % 64 == 0 && pattern.unwrap().is_match(&text);
                let holds = lower || upper || any;
                assert!(!holds || sieve.admits(mark), "{part:?} in {text:?}, folded");
            }
        }
        assert!(held > 1000 && dropped > 200_000, "{held} {dropped}");
    }

    #[test]
    fn constants_together() {
        let part = |p: &str| TextSieve::part(p, false, false, false).unwrap();
        let admits = |sieve: &TextSieve, text: &str| sieve.admits(Mark::of_text(text));
        let either = part("ab").or(part("cd")).unwrap();
        // (Texts of which no two pairs share a bit with one that is looked for.)
        for (text, both) in [("ab", false), ("cd", false), ("cdab", true)] {
            assert!(admits(&either, text));
            assert_eq!(admits(&part("ab").and(&part("cd")), text), both);
        }
        assert!(!admits(&either, "acbd"));
        // Both of (`ab` or `cd`) and `ef`.
        let sieve = either.and(&part("ef"));
        assert!(admits(&sieve, "abef") && admits(&sieve, "efcd"));
        assert!(!admits(&sieve, "abcd") && !admits(&sieve, "xefx"));
        // Too many: the first is what is left of `and`, and nothing of `or`.
        let mut many = part("ab");
        for _ in 1..MOST_WANTED {
            many = many.or(part("cd")).unwrap();
        }
        assert_eq!(many.clone().and(&either_of("ef", "gh")), many);
        assert_eq!(many.or(part("ef")), None);
        fn either_of(a: &str, b: &str) -> TextSieve {
            let part = |p| TextSieve::part(p, false, false, false).unwrap();
            part(a).or(part(b)).unwrap()
        }
    }

    #[test]
    fn a_part_that_says_nothing_makes_no_sieve() {
        for (part, start, end, folded) in [
            ("", false, false, false),
            ("", true, false, false),
            ("x", false, false, false),
            ("né", false, false, true),
        ] {
            assert_eq!(TextSieve::part(part, start, end, folded), None, "{part:?}");
        }
        for (part, start, end) in [("x", true, false), ("x", false, true), ("", true, true)] {
            assert!(TextSieve::part(part, start, end, false).is_some());
        }
    }

    #[test]
    fn the_mark_of_a_key_is_that_of_its_lexical_form() {
        let sieve = TextSieve::part("needle", false, false, false).unwrap();
        let literal = |value: &str, datatype: Option<&str>, lang: Option<&str>| Term::Literal {
            value: value.into(),
            datatype: datatype.map(Into::into),
            lang: lang.map(Into::into),
        };
        for (term, admitted) in [
            (literal("a needle", None, None), true),
            (literal("a needle", None, Some("en")), true),
            (literal("a needle", Some("http://e/dt"), None), true),
            (literal("nothing", Some("http://needle/"), None), false),
            (literal("nothing", None, Some("needle")), false),
            (Term::iri("http://e/needle"), true),
            (Term::iri("http://e/none"), false),
            (Term::blank("needle"), true),
            // Written with an escape.
            (literal("a\nb", None, None), true),
            (literal(&"nothing ".repeat(100), None, None), true),
        ] {
            let mark = Mark::of_key(&term.dict_key());
            assert_eq!(sieve.admits(mark), admitted, "{term:?}");
        }
    }

    #[test]
    fn an_entry_is_of_one_id() {
        assert_eq!(TextMarks::bytes_within(0), 0);
        assert_eq!(TextMarks::bytes_within((512 << 10) - 1), 0);
        assert_eq!(TextMarks::bytes_within((1 << 20) - 1), 512 << 10);
        let bytes = TextMarks::bytes_within(512 << 10);
        let marks = TextMarks::new(bytes);
        let (entries, first) = (marks.len() as u32, Space::Literal.first_id());
        assert_eq!(entries, 1 << 16);
        let mark = |i: u32| Mark::of_text(&format!("text {i}"));
        // Those of one entry take it from each other.
        let ids = [
            (Space::Entity, 5),
            (Space::Literal, first + 5),
            (Space::Literal, first + 5 + entries),
            (Space::Entity, 5 + 127 * entries),
        ];
        for (i, &(space, id)) in ids.iter().enumerate() {
            assert_eq!(marks.get(space, id), None);
            marks.set(space, id, mark(i as u32));
            for (j, &(space, id)) in ids.iter().enumerate() {
                let known = (i == j).then(|| mark(i as u32));
                assert_eq!(marks.get(space, id), known, "{i} {j}");
            }
        }
        // Ids that an entry could not tell apart have none.
        marks.set(Space::Entity, 5 + 128 * entries, mark(9));
        assert_eq!(marks.get(Space::Entity, 5 + 128 * entries), None);
        assert_eq!(marks.get(Space::Entity, 5 + 127 * entries), Some(mark(3)));
        marks.set(Space::Predicate, 7, mark(9));
        assert_eq!(marks.get(Space::Predicate, 7), None);
        assert_eq!(marks.get(Space::Entity, 7), None);
        // A neighbour, in a piece that is there and in one that is not.
        assert_eq!(marks.get(Space::Entity, 6), None);
        assert_eq!(marks.get(Space::Entity, 6 + PIECE as u32), None);
    }

    #[test]
    fn a_pass_is_known_when_it_comes_again() {
        let marks = TextMarks::new(FEWEST * size_of::<AtomicU64>());
        assert!(!marks.passed_before(&[]) && !marks.passed_before(&[]));
        let pass = |i: u32| [i, i + 5, i + 9];
        assert!(!marks.passed_before(&pass(1)));
        assert!(marks.passed_before(&pass(1)) && marks.passed_before(&pass(1)));
        // One of more ids, or up to another one, is another.
        assert!(!marks.passed_before(&[1, 5, 6, 10]) && !marks.passed_before(&[1, 5, 11]));
        // More in turn than are remembered: none of them comes again in time.
        for _ in 0..3 {
            for i in 100..=100 + PASSES as u32 {
                assert!(!marks.passed_before(&pass(i)), "{i}");
            }
        }
        assert_eq!(marks.passes.lock().unwrap().len(), PASSES);
    }
}
