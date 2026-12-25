//! Making the order of a predicate's values
//! ([`ValueOrder`](crate::store::ValueOrder)): its distinct objects sorted as
//! `ORDER BY` sorts them, with a mark where two of them tie.
//!
//! There may be millions of values, and their keys take many times the room of
//! their ids. So the keys are not kept: each value has a *record* of twelve
//! bytes, its id and the eight that decide most comparisons, and only values
//! whose records tie are read again.
//!
//! 1. The values are read in the order of the dictionary, and each gives the
//!    *head* of its key ([`Heads`]): the group (IRI, number, string, …) and
//!    the first bits of the number, or of the text after what the texts of the
//!    group have in common — a sample says what that is, and texts that begin
//!    otherwise stand before or behind those that do.
//! 2. The records are sorted. Where heads differ, the order is found.
//! 3. A long run of texts with equal heads, or one of long texts, has a longer
//!    beginning in common: it goes back to step 1 by itself. Other runs are put
//!    in order by their whole keys, a batch of them at a time.
//!
//! # What it takes
//!
//! Twelve bytes a value and [`BATCH_BYTES`], at most [`MOST_BYTES`] together:
//! more values are not ordered. (The list of the ids, four bytes a value, is
//! taken apart while the records are made, and these while the finished list
//! is: address space is reserved for both, but not in use.) Every value is
//! read once, most of those that tie in their first bytes once or twice more;
//! where that is not enough — texts that differ late, over and over — it is
//! given up after [`MOST_READS`] times the values. The query's cancel flag is
//! asked between pieces of [`SCAN_POLL`] values read and of [`SORT_PIECE`]
//! records sorted. An order that is stopped, given up, or for which a read
//! failed is none.

use std::cmp::Ordering;
use std::ops::Range;

use super::key_order::{first_bytes, ordered_bits, KeyColumn};
use super::*;
use crate::query::value::{order_key_text, order_key_tuple};
use crate::store::ValueOrder;

/// The most memory it may take to make an order.
const MOST_BYTES: usize = 32 << 20;
/// What the whole keys of a batch of runs may take of it: their texts at most
/// half of it.
const BATCH_BYTES: usize = 2 << 20;
/// The most values in a batch.
const BATCH: usize = 16_384;
/// A run of texts with equal heads that is longer than this is not compared by
/// whole keys: its texts begin alike for longer.
const LONG_RUN: usize = 4096;
/// How many records are sorted between two polls.
const SORT_PIECE: usize = 1 << 16;
/// How many values of a run are looked at for what they have in common.
const SAMPLE: usize = 64;
/// How often, on average, a value may be read, and how often one at most.
const MOST_READS: usize = 8;
const MOST_DEPTH: usize = 64;

/// The head of a value's key in two parts, the more significant one first, and
/// its id: records compare as their heads, and by id where these are equal.
type Record = [u32; 3];

fn record(head: u64, id: u32) -> Record {
    [(head >> 32) as u32, head as u32, id]
}

fn head_of(r: &Record) -> u64 {
    u64::from(r[0]) << 32 | u64::from(r[1])
}

/// Whether the key of a group ([`OrderKey`](crate::query::value::OrderKey)) is
/// a number.
fn is_number(group: u8) -> bool {
    matches!(group, 3 | 6)
}

/// Whether `values` values are few enough to be ordered.
pub(super) fn can_be_ordered(values: usize) -> bool {
    values <= (MOST_BYTES - BATCH_BYTES) / size_of::<Record>()
}

/// What the texts of each group have in common at their beginning, as far as a
/// sample shows.
#[derive(Default)]
struct Heads {
    common: [Option<String>; 8],
}

/// The length of the longest beginning `a` and `b` share, in whole characters.
fn shared(a: &str, b: &str) -> usize {
    let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    let mut n = same;
    while !a.is_char_boundary(n) {
        n -= 1;
    }
    n
}

impl Heads {
    /// Take the term with the dictionary key `key` into the sample.
    fn sample(&mut self, key: &str) {
        self.with_text(key, |common, text| match common {
            Some(common) => {
                let n = shared(common, text);
                common.truncate(n);
            }
            None => *common = Some(text.to_owned()),
        });
    }

    fn with_text(&mut self, key: &str, f: impl FnOnce(&mut Option<String>, &str)) {
        match order_key_text(key) {
            Some((group, text)) => f(&mut self.common[usize::from(group)], text),
            None => {
                let (group, _, _, text) = order_key_tuple(&Value::from_dict_key(key));
                if !is_number(group) {
                    f(&mut self.common[usize::from(group)], &text);
                }
            }
        }
    }

    /// The head of the key of the term with the dictionary key `key`: smaller
    /// for a smaller key, or equal.
    fn head(&self, key: &str) -> u64 {
        match order_key_text(key) {
            Some((group, text)) => self.head_of_text(group, text),
            None => {
                let (group, number, _, text) = order_key_tuple(&Value::from_dict_key(key));
                if is_number(group) {
                    u64::from(group) << 61 | ordered_bits(number.0) >> 3
                } else {
                    self.head_of_text(group, &text)
                }
            }
        }
    }

    fn head_of_text(&self, group: u8, text: &str) -> u64 {
        let common = self.common[usize::from(group)].as_deref().unwrap_or("");
        let (place, rest) = match text.strip_prefix(common) {
            Some(rest) => (1, rest),
            // (Shorter than the common beginning, too: before it.)
            None if text < common => (0, text),
            None => (2, text),
        };
        u64::from(group) << 61 | place << 59 | first_bytes(rest.as_bytes()) >> 5
    }
}

/// An order while it is made.
struct Making<'m, 'a, S: TripleSource> {
    ev: &'m Evaluator<'a, S>,
    /// Bit `i`: the value at place `i` ties with the one before it.
    tied: Vec<u64>,
    /// How many values may still be read.
    reads: usize,
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The order of `ids`, the distinct objects of a predicate, ascending by
    /// id. `None` when the query was cancelled or a read failed (which the
    /// caller reports), when a value is unknown to the dictionary, or when it
    /// would take too long (see the [module docs](self)).
    pub(super) fn order_of_values(&self, ids: Vec<u32>) -> Option<ValueOrder> {
        let values = ids.len();
        if !can_be_ordered(values) {
            return None;
        }
        let mut making = Making {
            ev: self,
            tied: vec![0; values.div_ceil(64)],
            reads: values.saturating_mul(MOST_READS).saturating_add(SAMPLE),
        };
        let mut records = making.records(ids)?;
        making.put_in_order(&mut records, 0..values, 0)?;
        // The finished list, from its end, in place of the records.
        let mut ids: Vec<u32> = Vec::with_capacity(values);
        while !records.is_empty() {
            let rest = records.len().saturating_sub(SORT_PIECE);
            ids.extend(records[rest..].iter().rev().map(|r| r[2]));
            records.truncate(rest);
            records.shrink_to_fit();
        }
        ids.reverse();
        Some(ValueOrder::new(ids, making.tied))
    }
}

impl<S: TripleSource> Making<'_, '_, S> {
    /// Read the terms `ids` (ascending, each once), in that order.
    fn read(&mut self, ids: &[u32], f: &mut dyn FnMut(u32, &str)) -> Option<()> {
        self.reads = self.reads.checked_sub(ids.len())?;
        let literals = ids.partition_point(|&id| id < LITERAL_FIRST_ID);
        let (entities, literals) = ids.split_at(literals);
        let mut seen = 0;
        for (space, part) in [(Space::Entity, entities), (Space::Literal, literals)] {
            for piece in part.chunks(SCAN_POLL) {
                if self.ev.cancelled() {
                    return None;
                }
                self.ev.dict.visit_sorted(space, piece, &mut |id, key| {
                    seen += 1;
                    f(id, key);
                });
            }
        }
        (seen == ids.len()).then_some(())
    }

    /// What the texts of `len` values, `id(i)` ascending, have in common.
    fn heads(&mut self, len: usize, id: impl Fn(usize) -> u32) -> Option<Heads> {
        let step = len.div_ceil(SAMPLE).max(1);
        let sample: Vec<u32> = (0..len).step_by(step).map(id).collect();
        let mut heads = Heads::default();
        self.read(&sample, &mut |_, key| heads.sample(key))?;
        Some(heads)
    }

    /// The records of `ids`.
    fn records(&mut self, mut ids: Vec<u32>) -> Option<Vec<Record>> {
        let heads = self.heads(ids.len(), |i| ids[i])?;
        let mut records: Vec<Record> = Vec::with_capacity(ids.len());
        while !ids.is_empty() {
            let rest = ids.len().saturating_sub(SORT_PIECE);
            self.read(&ids[rest..], &mut |id, key| {
                records.push(record(heads.head(key), id));
            })?;
            ids.truncate(rest);
            ids.shrink_to_fit();
        }
        Some(records)
    }

    /// Put the values of `records` at the places `at` of the order in order;
    /// `depth`: how many longer runs they are a part of.
    fn put_in_order(
        &mut self,
        records: &mut [Record],
        at: Range<usize>,
        depth: usize,
    ) -> Option<()> {
        self.sort(&mut records[at.clone()])?;
        let mut batch: Vec<Range<usize>> = Vec::new();
        let mut values = 0;
        let mut start = at.start;
        for (looked, i) in at.clone().enumerate() {
            if looked % SCAN_POLL == 0 && self.ev.cancelled() {
                return None;
            }
            let head = head_of(&records[i]);
            if i + 1 < at.end && head_of(&records[i + 1]) == head {
                continue;
            }
            let run = start..i + 1;
            start = run.end;
            if run.len() == 1 {
                continue;
            }
            let numbers = is_number((head >> 61) as u8);
            if run.len() > LONG_RUN && !numbers {
                self.put_longer_in_order(records, run, &at, depth)?;
                continue;
            }
            if run.len() > BATCH {
                return None;
            }
            if values + run.len() > BATCH {
                self.compare(records, &batch, &at, depth)?;
                batch.clear();
                values = 0;
            }
            values += run.len();
            batch.push(run);
        }
        self.compare(records, &batch, &at, depth)
    }

    /// Put a `run` of texts with equal heads in order that is one of those at
    /// `at`, by what follows after a longer common beginning.
    fn put_longer_in_order(
        &mut self,
        records: &mut [Record],
        run: Range<usize>,
        at: &Range<usize>,
        depth: usize,
    ) -> Option<()> {
        // (All of them again: they are many terms with one text.)
        if depth == MOST_DEPTH || (depth > 0 && run == *at) {
            return None;
        }
        self.lengthen(&mut records[run.clone()])?;
        self.put_in_order(records, run, depth + 1)
    }

    /// New heads for the texts of a `run` with equal ones, for which they are
    /// ascending by id: of what follows after a longer common beginning.
    fn lengthen(&mut self, run: &mut [Record]) -> Option<()> {
        let heads = self.heads(run.len(), |i| run[i][2])?;
        let mut ids: Vec<u32> = Vec::with_capacity(SCAN_POLL);
        for piece in run.chunks_mut(SCAN_POLL) {
            ids.clear();
            ids.extend(piece.iter().map(|r| r[2]));
            let mut left = piece.iter_mut();
            self.read(&ids, &mut |id, key| {
                if let Some(r) = left.next() {
                    *r = record(heads.head(key), id);
                }
            })?;
        }
        Some(())
    }

    /// Put `runs`, each of values with equal heads, in the order of their
    /// whole keys, and mark the values that tie. (`at` and `depth` as in
    /// [`put_in_order`](Self::put_in_order), whose runs they are.)
    fn compare(
        &mut self,
        records: &mut [Record],
        runs: &[Range<usize>],
        at: &Range<usize>,
        depth: usize,
    ) -> Option<()> {
        let mut ids: Vec<u32> = Vec::with_capacity(runs.iter().map(Range::len).sum());
        for run in runs {
            ids.extend(records[run.clone()].iter().map(|r| r[2]));
        }
        ids.sort_unstable();
        let mut keys = KeyColumn::default();
        let mut room = true;
        self.read(&ids, &mut |_, key| {
            room &= keys.text_len() + key.len() <= BATCH_BYTES / 2;
            if room {
                keys.push_dict_key(key);
            }
        })?;
        if !room {
            // Long texts: fewer of them at a time.
            return match runs {
                [] => None,
                [run] => self.put_longer_in_order(records, run.clone(), at, depth),
                _ => {
                    let (some, others) = runs.split_at(runs.len() / 2);
                    self.compare(records, some, at, depth)?;
                    self.compare(records, others, at, depth)
                }
            };
        }
        keys.seal();
        let number = |r: &Record| ids.partition_point(|&id| id < r[2]) as u32;
        let mut order: Vec<u32> = Vec::new();
        let mut since_poll = 0;
        for run in runs {
            since_poll += run.len();
            if since_poll >= SCAN_POLL {
                since_poll = 0;
                if self.ev.cancelled() {
                    return None;
                }
            }
            order.clear();
            order.extend(records[run.clone()].iter().map(number));
            order.sort_unstable_by(|&a, &b| keys.order(a, b).then(a.cmp(&b)));
            let mut before = None;
            for (place, &key) in run.clone().zip(&order) {
                records[place][2] = ids[key as usize];
                if before.is_some_and(|b| keys.order(b, key) == Ordering::Equal) {
                    self.tied[place / 64] |= 1 << (place % 64);
                }
                before = Some(key);
            }
        }
        Some(())
    }

    /// Sort `records`, asking for a cancel between the pieces.
    fn sort(&self, records: &mut [Record]) -> Option<()> {
        if self.ev.cancelled() {
            return None;
        }
        if records.len() <= SORT_PIECE {
            records.sort_unstable();
            return Some(());
        }
        let (less, _, more) = records.select_nth_unstable(records.len() / 2);
        self.sort(less)?;
        self.sort(more)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64*: a tiny deterministic generator.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 8) as usize % n.max(1)
        }
    }

    /// The order of `keys`, made and sorted by whole keys: the same places, and
    /// ties, whichever of the values that tie stands first.
    fn check(keys: &[String], what: &str) {
        let mut dict = Dictionary::new();
        let mut ids: Vec<u32> = Vec::new();
        for key in keys {
            ids.push(dict.intern_term(&key_term(key).unwrap()));
        }
        ids.sort_unstable();
        ids.dedup();
        let store = TripleStore::new();
        let ev = Evaluator::new(&dict, &store);
        let key = |id: u32| order_key_tuple(&Value::from_dict_key(&dict.term(id).unwrap()));
        let made = ev.order_of_values(ids.clone()).expect(what);
        let mut want: Vec<_> = ids.iter().map(|&id| (key(id), id)).collect();
        want.sort();
        assert_eq!(made.ids().len(), want.len(), "{what}");
        for (i, &id) in made.ids().iter().enumerate() {
            assert_eq!(
                key(id).cmp(&want[i].0),
                Ordering::Equal,
                "{what}, place {i}"
            );
            let tied = i > 0 && want[i].0.cmp(&want[i - 1].0) == Ordering::Equal;
            assert_eq!(made.ties_with_previous(i), tied, "{what}, place {i}");
        }
        let mut same = made.ids().to_vec();
        same.sort_unstable();
        assert_eq!(same, ids, "{what}: each value once");
    }

    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

    /// Every kind of value, with real ties and with keys that are nearly equal:
    /// the order is decided by `Ord`, where a NaN ties with itself and the
    /// zeros with each other.
    #[test]
    fn values_of_every_kind_are_in_order_and_their_ties_marked() {
        let mut keys: Vec<String> = Vec::new();
        for (n, datatype) in [
            ("7", "integer"),
            ("07", "integer"),
            ("7", "int"),
            ("7.0", "decimal"),
            ("7e0", "double"),
            ("7", "float"),
            ("NaN", "double"),
            ("NaN", "float"),
            ("INF", "double"),
            ("-INF", "float"),
            ("0", "double"),
            ("-0", "double"),
            ("0", "integer"),
            ("9007199254740993", "integer"),
            ("9007199254740992", "integer"),
            ("9007199254740992.0", "decimal"),
            ("-3", "integer"),
            ("2020-01-01T00:00:00Z", "dateTime"),
            ("2020-01-01T01:00:00+01:00", "dateTime"),
            ("2020-01-01", "date"),
            ("soon", "dateTime"),
            ("true", "boolean"),
            ("1", "boolean"),
            ("zz", "string"),
            ("zz", "token"),
        ] {
            keys.push(format!("\"{n}\"^^<{XSD}{datatype}>"));
        }
        for text in [
            "zz",
            "",
            "z",
            "zz\0",
            "zz zz zz zz",
            "zz zz zz z",
            "z\u{e9}",
        ] {
            keys.push(format!("\"{text}\""));
            keys.push(format!("\"{text}\"@en"));
            keys.push(format!("\"{text}\"@de"));
            keys.push(format!(
                "<http://ex/{}>",
                text.replace(' ', "/").replace('\0', "0")
            ));
        }
        keys.extend(["_:zz", "_:z"].map(String::from));
        check(&keys, "every kind");
        for key in &keys {
            check(std::slice::from_ref(key), key);
        }
        check(&[], "no value");
    }

    /// Texts that begin alike, for longer and longer, with a few that do not
    /// and may or may not be seen in the sample; more of them than are compared
    /// by whole keys at once.
    #[test]
    fn long_runs_of_texts_that_begin_alike_are_in_order() {
        let mut rng = Rng(77);
        let heads = [
            "",
            "the same beginning ",
            "the same beginning of many texts ",
            "the same beginning of many texts, and again ",
        ];
        for (share, outliers) in [([0, 0, 0, 1], 0), ([0, 1, 1, 6], 3), ([1, 1, 1, 1], 40)] {
            let mut keys = Vec::new();
            for i in 0..3 * LONG_RUN {
                let total: usize = share.iter().sum();
                let mut at = rng.below(total);
                let head = share.iter().position(|&n| {
                    let here = at < n;
                    at = at.wrapping_sub(n);
                    here
                });
                let head = heads[head.unwrap()];
                keys.push(match i % 3 {
                    0 => format!("\"{head}{}\"", rng.below(1 << 40)),
                    1 => format!("\"{head}{:x}\"@en", rng.below(1 << 20)),
                    _ => format!("\"{head}\u{e9}{}\"", rng.below(1 << 14)),
                });
            }
            for i in 0..outliers {
                keys.push(format!("\"{}\"", rng.below(1000)));
                keys.push(format!("\"zzz{i}\""));
                keys.push(format!("\"{}\"", &heads[3][..i + 1]));
            }
            check(&keys, &format!("{share:?}, {outliers} outliers"));
        }
    }

    /// Texts too long for their keys to be held together: books that begin
    /// alike, and pages of which a few do.
    #[test]
    fn long_texts_are_in_order() {
        let mut rng = Rng(5);
        let mut keys = vec!["\"\"".to_string(), "\"b\"".to_string()];
        for i in 0..4 {
            let book = "a page ".repeat(BATCH_BYTES / 42 - i % 2);
            keys.push(format!("\"{book}{}\"", rng.below(50)));
            keys.push(format!("\"{book}\"@l{i}"));
        }
        for _ in 0..500 {
            let (head, tail) = (rng.below(9), rng.below(300));
            keys.push(format!(
                "\"The page {head}{}{tail}\"",
                "of many ".repeat(1000)
            ));
        }
        check(&keys, "long texts");
    }

    /// Numbers that differ in their last digits only.
    #[test]
    fn numbers_beyond_the_precision_of_a_head_are_in_order() {
        let of = |i: u64| format!("\"{}\"^^<{XSD}integer>", (1 << 60) + i * 7919);
        let keys: Vec<String> = (0..9000).map(of).collect();
        check(&keys, "large integers");
    }

    fn texts(n: usize, of: impl Fn(usize) -> String) -> (Dictionary, Vec<u32>) {
        let mut dict = Dictionary::new();
        let ids = (0..n).map(|i| dict.intern_literal(&of(i))).collect();
        (dict, ids)
    }

    /// What would take too long, or too much memory, is not ordered: thousands
    /// of terms with one text, texts that differ later and later, and a few
    /// that are as long as a book.
    #[test]
    fn what_takes_too_much_is_given_up() {
        let store = TripleStore::new();
        let order = |(dict, ids): (Dictionary, Vec<u32>)| {
            let ev = Evaluator::new(&dict, &store);
            ev.order_of_values(ids).map(|o| o.ids().len())
        };
        let n = LONG_RUN + 1;
        let one_text = |i| format!("\"one\"^^<http://ex/{i}>");
        assert_eq!(order(texts(n, one_text)), None);
        assert_eq!(order(texts(n - 1, one_text)), Some(n - 1));
        assert_eq!(
            order(texts(2 * n, |i| format!("\"{}\"", "a".repeat(i)))),
            None
        );
        let one_book = |i| format!("\"{}\"@l{i}", "a page ".repeat(BATCH_BYTES / 14));
        assert_eq!(order(texts(2, one_book)), None);
        assert!(!can_be_ordered(MOST_BYTES / 12));
        assert!(can_be_ordered(2_600_000));
    }

    /// A query that is cancelled while it makes an order has none; so has one
    /// whose dictionary does not know a value.
    #[test]
    fn a_cancelled_order_is_none() {
        let (dict, mut ids) = texts(10_000, |i| format!("\"{i}\""));
        let store = TripleStore::new();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ev = Evaluator::new(&dict, &store).with_cancel(Arc::clone(&cancel));
        assert!(ev.order_of_values(ids.clone()).is_some());
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(ev.order_of_values(ids.clone()).is_none());
        cancel.store(false, std::sync::atomic::Ordering::Relaxed);
        ids.push(ids[9_999] + 1);
        assert!(ev.order_of_values(ids).is_none());
    }
}
