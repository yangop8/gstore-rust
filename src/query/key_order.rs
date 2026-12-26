//! Rows ordered by several keys, one key at a time, as far as a cut needs.
//!
//! A child module of the evaluator, used by `index_agg` for `ORDER BY` over
//! many groups and by `aggregate` for every sort of whole solutions. A later
//! key is needed only for the rows that tie on the earlier ones, and when the
//! caller shows only the first `k` rows, no key at all for the rows that are
//! behind the cut already. So the keys are computed a level at a time
//! ([`order_by_keys`]):
//!
//! 1. the rows that still tie form *runs*; at first all rows are one run;
//! 2. the caller computes the level's key for all rows in runs at once (a
//!    column decoded from the dictionary is then read in id order);
//! 3. each run is cut at `k` (`select_nth_unstable`, keeping the rows whose
//!    key equals the last one that fits), sorted by the key, and split into
//!    the runs of equal keys; runs that begin at `k` or later are dropped.
//!
//! What is left after the last key are the rows that tie on every key;
//! [`order_ties`] puts them in the order of a position the caller gives, its
//! solution order. The first `k` rows are then exactly the first `k` of a
//! stable sort by all keys: comparing level by level is the lexicographic
//! comparison, and a row that is dropped has `k` rows before it. The rows
//! after them are the remaining ones in no particular order.
//!
//! # Keys
//!
//! Keys compare as `OrderKey`s, the evaluator's `ORDER BY` keys. A
//! [`KeyColumn`] stores them in a compact form: the texts one after the
//! other in one buffer, the numbers in a list, and per key eight bytes that
//! decide most comparisons — the 8 bytes after the longest prefix the texts
//! of its kind share (the IRIs of a column mostly begin alike), or the
//! number's bits made order-preserving. In a column that holds keys of
//! several groups (blank nodes, IRIs, numbers, strings, …) the first three
//! of those bits are the group. The eight bytes order the keys except for
//! ties, which the whole keys decide. A column with far fewer keys than rows
//! (a class, a year) is sorted by itself first, and the eight bytes become
//! the keys' ranks: then no two rows compare whole keys.

use std::cmp::Ordering;
use std::ops::Range;

use super::*;
use crate::query::value::{order_key_tuple, OrdF64};

/// How many rows or runs the ordering handles between two polls of the
/// caller's stop flag.
const POLL: usize = 1024;

/// The keys of a column are ranked before its rows are sorted when it has at
/// least this many rows per key.
const ROWS_PER_RANKED_KEY: usize = 4;

/// The `OrderKey` group of IRIs.
const IRI_GROUP: u8 = 2;

/// Whether the keys of an `OrderKey` group differ in their number (numbers
/// and dateTimes); all others differ in their text only.
fn is_number_group(group: u8) -> bool {
    matches!(group, 3 | 6)
}

/// `x` as bits that compare as [`OrdF64`] does: `-0.0` equals `0.0`, NaN is
/// last.
pub(super) fn ordered_bits(x: f64) -> u64 {
    if x.is_nan() {
        return u64::MAX;
    }
    let bits = if x == 0.0 { 0 } else { x.to_bits() };
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | 1 << 63
    }
}

/// The first 8 bytes of `text`, padded with zeros, as a number.
pub(super) fn first_bytes(text: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    let n = text.len().min(8);
    b[..n].copy_from_slice(&text[..n]);
    u64::from_be_bytes(b)
}

/// One key of a [`KeyColumn`].
struct Key {
    /// Orders the keys of the column except for ties (after
    /// [`KeyColumn::seal`]; after [`KeyColumn::rank`] equal keys only tie).
    short: u64,
    /// Where the text begins, or the number's position in the list.
    at: usize,
    /// The text's length.
    len: u32,
    group: u8,
}

/// The distinct values of one sort key (see the module docs).
#[derive(Default)]
pub(super) struct KeyColumn {
    keys: Vec<Key>,
    texts: Vec<u8>,
    numbers: Vec<(OrdF64, i128)>,
    /// Whether the keys' short forms are their ranks.
    ranked: bool,
}

impl KeyColumn {
    /// How many keys the column has: the number of the next one.
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// The bytes of its texts.
    pub(super) fn text_len(&self) -> usize {
        self.texts.len()
    }

    /// Append the key of `value`.
    pub(super) fn push(&mut self, value: &Option<Value>) {
        let (group, number, int, text) = order_key_tuple(value);
        if is_number_group(group) {
            self.keys.push(Key {
                short: 0,
                at: self.numbers.len(),
                len: 0,
                group,
            });
            self.numbers.push((number, int));
        } else {
            self.push_text(group, &text);
        }
    }

    /// Append the key of the term with the dictionary key `key`: what
    /// [`push`](Self::push) of its value appends, without copying an IRI.
    pub(super) fn push_dict_key(&mut self, key: &str) {
        match key.strip_prefix('<').and_then(|k| k.strip_suffix('>')) {
            Some(iri) => self.push_text(IRI_GROUP, iri),
            None => self.push(&Value::from_dict_key(key)),
        }
    }

    fn push_text(&mut self, group: u8, text: &str) {
        self.keys.push(Key {
            short: 0,
            at: self.texts.len(),
            // A term is far shorter than 4 GiB: an index key holds it.
            len: text.len() as u32,
            group,
        });
        self.texts.extend_from_slice(text.as_bytes());
    }

    fn text(&self, k: &Key) -> &[u8] {
        &self.texts[k.at..k.at + k.len as usize]
    }

    /// Compute the keys' short forms, once all keys are there.
    pub(super) fn seal(&mut self) {
        // Per group the first text and how much of it all others share.
        let mut shared: [Option<(usize, usize)>; 7] = [None; 7];
        for (i, k) in self.keys.iter().enumerate() {
            if is_number_group(k.group) {
                shared[usize::from(k.group)] = Some((i, 0));
                continue;
            }
            let text = self.text(k);
            shared[usize::from(k.group)] = Some(match shared[usize::from(k.group)] {
                None => (i, text.len()),
                Some((first, n)) => {
                    let head = &self.text(&self.keys[first])[..n];
                    let common = head.iter().zip(text).take_while(|(a, b)| a == b).count();
                    (first, common)
                }
            });
        }
        let mixed = shared.iter().flatten().count() > 1;
        for i in 0..self.keys.len() {
            let k = &self.keys[i];
            let short = if is_number_group(k.group) {
                ordered_bits(self.numbers[k.at].0 .0)
            } else {
                let skip = shared[usize::from(k.group)].map_or(0, |(_, n)| n);
                first_bytes(&self.text(k)[skip..])
            };
            self.keys[i].short = if mixed {
                u64::from(k.group) << 61 | short >> 3
            } else {
                short
            };
        }
    }

    /// Replace the short forms of a sealed column by the keys' ranks: equal
    /// for equal keys, so that they decide every comparison.
    fn rank(&mut self) {
        let mut order: Vec<u32> = (0..self.keys.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| self.order(a, b));
        let mut ranks = vec![0u64; order.len()];
        for (i, pair) in order.windows(2).enumerate() {
            let rises = self.order(pair[0], pair[1]).is_ne();
            ranks[pair[1] as usize] = if rises {
                i as u64 + 1
            } else {
                ranks[pair[0] as usize]
            };
        }
        for (k, rank) in self.keys.iter_mut().zip(ranks) {
            k.short = rank;
        }
        self.ranked = true;
    }

    /// The order of two keys of a sealed column, by their short forms if
    /// those tell.
    pub(super) fn order(&self, a: u32, b: u32) -> Ordering {
        let short = |i: u32| self.keys[i as usize].short;
        short(a).cmp(&short(b)).then_with(|| self.compare(a, b))
    }

    /// The order of two whole keys: the one of their `OrderKey`s.
    fn compare(&self, a: u32, b: u32) -> Ordering {
        let (a, b) = (&self.keys[a as usize], &self.keys[b as usize]);
        a.group.cmp(&b.group).then_with(|| {
            if is_number_group(a.group) {
                self.numbers[a.at].cmp(&self.numbers[b.at])
            } else {
                self.text(a).cmp(self.text(b))
            }
        })
    }
}

/// One level's key for each of the rows asked about.
#[derive(Default)]
pub(super) struct RowKeys {
    pub(super) column: KeyColumn,
    /// Per row, the number of its key in `column`.
    pub(super) of_row: Vec<u32>,
}

/// A row of a run while the run is sorted.
#[derive(Clone, Copy)]
struct Entry {
    short: u64,
    key: u32,
    /// Its position among the rows of this level.
    row: u32,
}

/// Put `rows` (fewer than 2³²) in the order of `descending.len()` keys, as
/// far as the first `k` of them need it: `keys(level, rows)` gives a level's
/// key for some of the rows, ascending or `descending[level]`. The answer
/// are the runs of two or more rows that tie on every key and begin before
/// `k`, for [`order_ties`]. `None`: `keys` gave none, or `stop` (polled
/// between the runs) said so, and the order is unfinished.
pub(super) fn order_by_keys<R: Copy>(
    rows: &mut [R],
    k: usize,
    descending: &[bool],
    stop: &dyn Fn() -> bool,
    keys: impl FnMut(usize, &[R]) -> Option<RowKeys>,
) -> Option<Vec<Range<usize>>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    if k > 0 && rows.len() > 1 {
        runs.push(0..rows.len());
    }
    order_runs_by_keys(rows, k, runs, descending, stop, keys)
}

/// [`order_by_keys`] for rows that are in the order of earlier keys already:
/// `runs` are the ones that tie on those (two or more rows each, one run
/// after the other, all beginning before `k`), and only they are put in
/// order.
pub(super) fn order_runs_by_keys<R: Copy>(
    rows: &mut [R],
    k: usize,
    mut runs: Vec<Range<usize>>,
    descending: &[bool],
    stop: &dyn Fn() -> bool,
    mut keys: impl FnMut(usize, &[R]) -> Option<RowKeys>,
) -> Option<Vec<Range<usize>>> {
    let mut tied: Vec<R> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    for (level, &descending) in descending.iter().enumerate() {
        if runs.is_empty() {
            break;
        }
        tied.clear();
        for run in &runs {
            tied.extend_from_slice(&rows[run.clone()]);
        }
        let RowKeys { mut column, of_row } = keys(level, &tied)?;
        debug_assert_eq!(of_row.len(), tied.len());
        column.seal();
        if column.len().saturating_mul(ROWS_PER_RANKED_KEY) <= tied.len() {
            column.rank();
        }
        let compare = |a: &Entry, b: &Entry| {
            let ord = a.short.cmp(&b.short).then_with(|| {
                if column.ranked || a.key == b.key {
                    Ordering::Equal
                } else {
                    column.compare(a.key, b.key)
                }
            });
            if descending {
                ord.reverse()
            } else {
                ord
            }
        };
        let mut left = Vec::new();
        let mut base = 0;
        let mut since_poll = 0;
        for run in runs {
            since_poll += run.len();
            if since_poll >= POLL {
                since_poll = 0;
                if stop() {
                    return None;
                }
            }
            entries.clear();
            entries.extend((base..base + run.len()).map(|row| {
                let key = of_row[row];
                Entry {
                    short: column.keys[key as usize].short,
                    key,
                    row: row as u32,
                }
            }));
            base += run.len();
            // The run begins before `k`, so at least one row of it fits.
            let fit = (k - run.start).min(entries.len());
            let mut kept = entries.len();
            if fit < kept {
                let (_, last, rest) = entries.select_nth_unstable_by(fit - 1, compare);
                let last = *last;
                kept = fit;
                for i in 0..rest.len() {
                    if compare(&rest[i], &last) == Ordering::Equal {
                        rest.swap(kept - fit, i);
                        kept += 1;
                    }
                }
            }
            entries[..kept].sort_unstable_by(compare);
            for (row, e) in rows[run.clone()].iter_mut().zip(&entries) {
                *row = tied[e.row as usize];
            }
            let mut from = 0;
            while from < kept && run.start + from < k {
                let len = entries[from..kept]
                    .iter()
                    .take_while(|e| compare(e, &entries[from]) == Ordering::Equal)
                    .count();
                if len > 1 {
                    left.push(run.start + from..run.start + from + len);
                }
                from += len;
            }
        }
        runs = left;
    }
    Some(runs)
}

/// Put the rows of each of `runs`, which tie on every key, in the order of
/// `position` (different for each row), as far as the first `k` rows need
/// it. `None`: `stop` said so.
pub(super) fn order_ties<R: Copy>(
    rows: &mut [R],
    k: usize,
    runs: &[Range<usize>],
    stop: &dyn Fn() -> bool,
    position: impl Fn(&R) -> u64,
) -> Option<()> {
    let mut since_poll = 0;
    for run in runs {
        since_poll += run.len();
        if since_poll >= POLL {
            since_poll = 0;
            if stop() {
                return None;
            }
        }
        let run_rows = &mut rows[run.clone()];
        let fit = k.saturating_sub(run.start).min(run_rows.len());
        if fit == 0 {
            continue;
        }
        if fit < run_rows.len() {
            run_rows.select_nth_unstable_by_key(fit - 1, &position);
        }
        run_rows[..fit].sort_unstable_by_key(&position);
    }
    Some(())
}

impl<'a, S: TripleSource> Evaluator<'a, S> {
    /// The terms `ids` name (each `None`: unbound) as keys, each different
    /// id decoded once: in id order and past the term caches, or with
    /// `cached` as the other expressions decode ids. `None` when cancelled.
    pub(super) fn id_keys(
        &self,
        ids: impl Iterator<Item = Option<u32>>,
        is_pred: bool,
        cached: bool,
    ) -> Option<RowKeys> {
        let mut keys = RowKeys::default();
        let mut number: HashMap<Option<u32>, u32, FxBuildHasher> = HashMap::default();
        let mut distinct: Vec<Option<u32>> = Vec::new();
        for (i, id) in ids.enumerate() {
            if i.is_multiple_of(POLL) && self.cancelled() {
                return None;
            }
            let at = *number.entry(id).or_insert_with(|| {
                distinct.push(id);
                distinct.len() as u32 - 1
            });
            keys.of_row.push(at);
        }
        drop(number);
        if cached {
            for (i, id) in distinct.iter().enumerate() {
                if i.is_multiple_of(POLL) && self.cancelled() {
                    return None;
                }
                let value = id.and_then(|id| self.id_to_value(id, is_pred));
                keys.column.push(&value);
            }
            return Some(keys);
        }
        // In id order, unbound first; the keys then get their new numbers.
        let mut order: Vec<u32> = (0..distinct.len() as u32).collect();
        order.sort_unstable_by_key(|&at| distinct[at as usize]);
        let mut sorted: Vec<u32> = Vec::with_capacity(order.len());
        let mut key_of = vec![0u32; order.len()];
        for (key, &at) in order.iter().enumerate() {
            key_of[at as usize] = key as u32;
            match distinct[at as usize] {
                Some(id) => sorted.push(id),
                None => keys.column.push(&None),
            }
        }
        self.push_terms(&sorted, is_pred, &mut keys.column)?;
        for at in &mut keys.of_row {
            *at = key_of[*at as usize];
        }
        Some(keys)
    }

    /// Append the terms `ids` (ascending, each once) name to `column`: the
    /// dictionary's strings read in id order and cached nowhere, computed
    /// terms from the query's own. `None` when cancelled.
    pub(super) fn push_terms(
        &self,
        ids: &[u32],
        is_pred: bool,
        column: &mut KeyColumn,
    ) -> Option<()> {
        let (stored, computed) = ids.split_at(ids.partition_point(|&id| !is_synth(id)));
        let literals = if is_pred {
            stored.len()
        } else {
            stored.partition_point(|&id| id < LITERAL_FIRST_ID)
        };
        let first = if is_pred {
            Space::Predicate
        } else {
            Space::Entity
        };
        let (firsts, rest) = stored.split_at(literals);
        for (space, part) in [(first, firsts), (Space::Literal, rest)] {
            for chunk in part.chunks(POLL) {
                if self.cancelled() {
                    return None;
                }
                // An id the dictionary has no term for sorts as unbound.
                let mut pending = chunk.iter();
                self.dict.visit_sorted(space, chunk, &mut |id, key| {
                    for _ in pending.by_ref().take_while(|&&want| want != id) {
                        column.push(&None);
                    }
                    column.push_dict_key(key);
                });
                for _ in pending {
                    column.push(&None);
                }
            }
        }
        for chunk in computed.chunks(POLL) {
            if self.cancelled() {
                return None;
            }
            for &id in chunk {
                column.push(&self.id_to_value_bulk(id, is_pred));
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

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

    /// Dictionary keys of every kind: equal values of different terms,
    /// texts that share a long prefix, end early or hold a NUL, numbers
    /// with equal `f64`s, both zeros, infinities, NaN of two datatypes,
    /// dateTimes, booleans, unknown datatypes.
    fn terms() -> Vec<String> {
        const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
        let mut out: Vec<String> = Vec::new();
        for n in [
            "",
            "a",
            "ab",
            "abcdefgh",
            "abcdefghi",
            "abcdefgh\0",
            "b",
            "\0",
        ] {
            out.push(format!("<http://ex/shared/{n}>"));
            out.push(format!("\"{n}\""));
            out.push(format!("\"{n}\"@en"));
        }
        out.extend(
            [
                "<x>",
                "<>",
                "_:b1",
                "_:b10",
                "_:b2",
                "\"zz\"^^<http://ex/dt>",
            ]
            .map(Into::into),
        );
        for n in [
            "0",
            "-0",
            "7",
            "07",
            "9007199254740993",
            "9007199254740992",
            "-12",
        ] {
            out.push(format!("\"{n}\"^^<{XSD}integer>"));
            out.push(format!("\"{n}.0\"^^<{XSD}decimal>"));
        }
        for n in ["0", "-0", "NaN", "INF", "-INF", "7", "1e300", "-1e-300"] {
            out.push(format!("\"{n}\"^^<{XSD}double>"));
            out.push(format!("\"{n}\"^^<{XSD}float>"));
        }
        for b in ["true", "false"] {
            out.push(format!("\"{b}\"^^<{XSD}boolean>"));
        }
        for t in [
            "2020-01-01T00:00:00Z",
            "2020-01-01T01:00:00+01:00",
            "1969-05-05T00:00:00Z",
        ] {
            out.push(format!("\"{t}\"^^<{XSD}dateTime>"));
        }
        out
    }

    fn value(key: &str) -> Option<Value> {
        key_term(key).map(|t| Value::from_term(&t))
    }

    fn column(keys: &[Option<&str>]) -> KeyColumn {
        let mut c = KeyColumn::default();
        for k in keys {
            match k {
                Some(k) => c.push_dict_key(k),
                None => c.push(&None),
            }
        }
        assert_eq!(c.len(), keys.len());
        c.seal();
        c
    }

    /// Every pair of keys compares as its `OrderKey`s, and the short forms
    /// never contradict it — in a column of all kinds and of each kind.
    #[test]
    fn a_column_orders_its_keys_as_order_keys() {
        let terms = terms();
        let mut all: Vec<Option<&str>> = terms.iter().map(|t| Some(t.as_str())).collect();
        all.push(None);
        let of_group = |g: u8| -> Vec<Option<&str>> {
            let group = |t: &Option<&str>| order_key_tuple(&t.and_then(value)).0;
            all.iter().copied().filter(|t| group(t) == g).collect()
        };
        let mut columns: Vec<Vec<Option<&str>>> = (0..7).map(of_group).collect();
        columns.push(all.clone());
        for keys in columns {
            assert!(!keys.is_empty());
            let c = column(&keys);
            for (i, a) in keys.iter().enumerate() {
                for (j, b) in keys.iter().enumerate() {
                    let want = order_key_tuple(&a.and_then(value))
                        .cmp(&order_key_tuple(&b.and_then(value)));
                    assert_eq!(c.compare(i as u32, j as u32), want, "{a:?} {b:?}");
                    let short = c.keys[i].short.cmp(&c.keys[j].short);
                    assert!(short == want || short == Ordering::Equal, "{a:?} {b:?}");
                }
            }
            let mut ranked = column(&keys);
            ranked.rank();
            for (i, a) in ranked.keys.iter().enumerate() {
                for (j, b) in ranked.keys.iter().enumerate() {
                    let want = c.compare(i as u32, j as u32);
                    assert_eq!(a.short.cmp(&b.short), want, "{:?} {:?}", keys[i], keys[j]);
                }
            }
        }
    }

    /// The first `k` rows are those of a stable sort by all keys, for every
    /// kind of cut, and the later keys are asked for tied rows only.
    #[test]
    fn the_first_rows_are_those_of_the_full_sort() {
        let terms = terms();
        let mut rng = Rng(9);
        for round in 0..400 {
            let n = rng.below(120);
            let levels = 1 + rng.below(3);
            // Few distinct values make ties at every level.
            let domain: Vec<Vec<usize>> = (0..levels)
                .map(|_| {
                    let size = 1 + rng.below(if round % 3 == 0 { 4 } else { 60 });
                    (0..size).map(|_| rng.below(terms.len() + 1)).collect()
                })
                .collect();
            let picks: Vec<Vec<usize>> = (0..n)
                .map(|_| domain.iter().map(|d| d[rng.below(d.len())]).collect())
                .collect();
            let descending: Vec<bool> = (0..levels).map(|_| rng.below(2) == 0).collect();
            let key = |t: usize| order_key_tuple(&terms.get(t).and_then(|t| value(t)));
            let mut want: Vec<usize> = (0..n).collect();
            want.sort_by(|&a, &b| {
                (0..levels)
                    .map(|l| {
                        let ord = key(picks[a][l]).cmp(&key(picks[b][l]));
                        if descending[l] {
                            ord.reverse()
                        } else {
                            ord
                        }
                    })
                    .find(|&o| o != Ordering::Equal)
                    .unwrap_or(Ordering::Equal)
            });
            for k in [0, 1, 2, n / 3, n.saturating_sub(1), n, n + 5, usize::MAX] {
                let mut rows: Vec<usize> = (0..n).collect();
                // The rows come in any order: the position decides ties.
                for i in (1..n).rev() {
                    rows.swap(i, rng.below(i + 1));
                }
                let mut asked: Vec<usize> = Vec::new();
                let runs = order_by_keys(&mut rows, k, &descending, &|| false, |level, tied| {
                    asked.push(tied.len());
                    let mut keys = RowKeys::default();
                    let mut number: HashMap<usize, u32> = HashMap::new();
                    for &row in tied {
                        let t = picks[row][level];
                        let next = keys.column.len() as u32;
                        let at = *number.entry(t).or_insert(next);
                        if at == next {
                            match terms.get(t) {
                                Some(t) => keys.column.push_dict_key(t),
                                None => keys.column.push(&None),
                            }
                        }
                        keys.of_row.push(at);
                    }
                    Some(keys)
                })
                .unwrap();
                assert!(runs.iter().all(|r| r.len() > 1 && r.start < k));
                order_ties(&mut rows, k, &runs, &|| false, |&r| r as u64).unwrap();
                let fit = k.min(n);
                assert_eq!(rows[..fit], want[..fit], "round {round}, k {k}");
                assert!(asked.windows(2).all(|w| w[1] <= w[0]), "{asked:?}");
                rows.sort_unstable();
                assert!(rows.into_iter().eq(0..n), "no row is lost");
            }
        }
    }

    /// A stop is heard between levels and between runs, and a level that
    /// gives no keys ends the ordering.
    #[test]
    fn the_ordering_stops_when_asked() {
        let same = |_: usize, rows: &[u32]| {
            let mut keys = RowKeys::default();
            for r in rows {
                keys.column.push(&Some(Value::Int(i64::from(r / 2))));
                keys.of_row.push(keys.column.len() as u32 - 1);
            }
            Some(keys)
        };
        let mut rows: Vec<u32> = (0..10_000).rev().collect();
        let polls = Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        };
        // One poll for the first level's one run, then one every so many
        // rows of the 5,000 runs of two.
        assert!(order_by_keys(&mut rows, usize::MAX, &[false, false], &stop, same).is_none());
        assert_eq!(polls.get(), 4);
        let none = order_by_keys(&mut rows, usize::MAX, &[false], &|| false, |_, _| None);
        assert!(none.is_none());
        let runs: Vec<Range<usize>> = (0..5000).map(|i| 2 * i..2 * i + 2).collect();
        polls.set(0);
        assert!(order_ties(&mut rows, usize::MAX, &runs, &stop, |&r| u64::from(r)).is_none());
        assert_eq!(polls.get(), 4);
    }
}
