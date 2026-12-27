//! The pairs two ascending pair lists have in common.
//!
//! Two predicates' pair lists ([`TripleSource::so_by_p`]) hold millions of
//! pairs, and which of the two lists has the smaller pair next cannot be
//! foreseen: a merge that branches on it, or that searches ahead each time,
//! waits for the outcome of every comparison. So [`common_pairs`] goes on in
//! one of two ways, and chooses anew for each block of the lists:
//!
//! * It **leaps** where much can be skipped: from a pair of one list to the
//!   first one of the other list that is not before it, by galloping, and
//!   back. That is the way for lists of very different lengths, and for
//!   subjects that lie in stretches of their own. A block starts with
//!   [`LEAPS`] leaps, and as long as they skip [`SKIPPED`] pairs each, the
//!   next one does, too.
//! * Else it **merges** the block, step by step: a step compares one pair of
//!   each list and moves on in the list that has the smaller one, or in both.
//!   What it does depends on no branch, only on the comparison's result as a
//!   number. As the steps of one merge wait for each other all the same, the
//!   block is cut into [`LANES`] parts of the same length, which are merged
//!   in turn, a step each, and overlap in the CPU. What a part finds is kept
//!   until the parts before it are done, so the pairs come out in order.
//!
//! [`TripleSource::so_by_p`]: crate::store::TripleSource::so_by_p

use std::ops::ControlFlow;

use super::candidates::gallop;

/// A subject and an object, compared in this order.
type Pair = (u32, u32);

/// The most steps or leaps between two calls of the visitor, and the most pairs
/// it gets at once.
const POLL: usize = 1024;

/// The leaps at the start of a block, and how many pairs each has to skip on
/// average for the next ones to be leaps, too. Measured on lists of a million
/// pairs with stretches of random length, a leap took as long as merging 6 to
/// 8 pairs.
const LEAPS: usize = 64;
const SKIPPED: usize = 6;

/// What a leap costs, in steps of a merge, where it goes some ten pairs far: for a
/// choice between a merge and something else. Measured with 75 thousand and
/// 1.5 million pairs.
const LEAP_COST: u64 = 12;

/// How long a leap takes, in steps of a merge, each time that it goes √2 times as
/// far; and each time beyond so many, if so many pairs are come past that they are
/// not in the caches of the CPU. Measured with 0.3 to 6 million pairs, 10 to 500 of
/// them to a leap: 10 to 20 steps in the caches, 13 to 70 not.
const LEAP_TIME: u64 = 2;
const MISS_TIME: u64 = 4;
const NEAR: u32 = 8;
const CACHED: u64 = 1 << 18;

/// How many parts of a block are merged in turn, and the pairs of both lists
/// in a part. (The pairs kept are half as many: 128 KiB.)
const LANES: usize = 4;
const PART: usize = 8 * POLL;

/// What [`common_pairs`] did: the steps of its merges, its leaps, and the pairs
/// that those came past.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeWork {
    pub(crate) steps: u64,
    pub(crate) leaps: u64,
    pub(crate) leapt: u64,
}

impl MergeWork {
    /// About what [`common_pairs`] will do with two lists of so many pairs that
    /// lie in the same range, spread alike.
    pub(crate) fn expected(a: u64, b: u64) -> MergeWork {
        let all = a.saturating_add(b);
        // One to the next pair of the shorter list, and one back.
        let leaps = 2 * a.min(b);
        match all < leaps.saturating_mul(SKIPPED as u64) {
            true => MergeWork {
                steps: all,
                ..MergeWork::default()
            },
            false => MergeWork {
                steps: 0,
                leaps,
                leapt: all,
            },
        }
    }

    /// What it costs, a step of a merge one, for a choice between it and look-ups
    /// in a store: whose prices are low, too, where they lie far apart.
    pub(crate) fn cost(&self) -> u64 {
        self.steps
            .saturating_add(self.leaps.saturating_mul(LEAP_COST))
    }

    /// About how long it takes, a step of a merge one, for a choice between two
    /// merges.
    pub(crate) fn time(&self) -> u64 {
        let far = self.leapt / self.leaps.max(1);
        let times = far.saturating_mul(far).max(1).ilog2();
        let misses = match self.leapt > CACHED {
            true => times.saturating_sub(NEAR),
            false => 0,
        };
        let each = u64::from(times) * LEAP_TIME + u64::from(misses) * MISS_TIME;
        self.steps.saturating_add(self.leaps.saturating_mul(each))
    }
}

/// The pair as one number, in the order of the lists.
#[inline(always)]
fn key(p: Pair) -> u64 {
    u64::from(p.0) << 32 | u64::from(p.1)
}

/// Hand the pairs that are in both `a` and `b` (each ascending, without
/// duplicates) to `found`, in runs of [`POLL`] at most, ascending, until it
/// breaks (`Break` then). It is called at least every [`POLL`] steps or leaps,
/// with no pair where none was found, or none can be told yet: a caller that
/// may be cancelled looks at its flag there.
pub(crate) fn common_pairs(
    a: &[Pair],
    b: &[Pair],
    work: &mut MergeWork,
    found: &mut dyn FnMut(&[Pair]) -> ControlFlow<()>,
) -> ControlFlow<()> {
    common_pairs_in(&mut Vec::new(), a, b, work, found)
}

/// [`common_pairs`] for a caller that has the two lists piece by piece: `kept`
/// is the room it takes, which is empty at first.
pub(crate) fn common_pairs_in(
    kept: &mut Vec<Pair>,
    mut a: &[Pair],
    mut b: &[Pair],
    work: &mut MergeWork,
    found: &mut dyn FnMut(&[Pair]) -> ControlFlow<()>,
) -> ControlFlow<()> {
    while !a.is_empty() && !b.is_empty() {
        let (leaps, skipped) = leap(&mut a, &mut b, found)?;
        work.leaps += leaps as u64;
        work.leapt += skipped as u64;
        // (Short lists are at an end after a few leaps: there is no block then.)
        let at_end = a.is_empty() || b.is_empty();
        if skipped < SKIPPED * leaps && !at_end {
            merge_block(&mut a, &mut b, kept, work, found)?;
        }
    }
    ControlFlow::Continue(())
}

/// [`common_pairs`] of the starts of `a` and `b`, by [`LEAPS`] leaps, or fewer
/// to the end of a list: the leaps, and the pairs they came past. The lists
/// start behind them then.
fn leap(
    a: &mut &[Pair],
    b: &mut &[Pair],
    found: &mut dyn FnMut(&[Pair]) -> ControlFlow<()>,
) -> ControlFlow<(), (usize, usize)> {
    let mut out = [(0, 0); LEAPS];
    let (mut i, mut j, mut n, mut leaps) = (0, 0, 0, 0);
    while let (true, Some(&p), Some(&q)) = (leaps < LEAPS, a.get(i), b.get(j)) {
        leaps += 1;
        let (x, y) = (key(p), key(q));
        if x < y {
            i = gallop(a, i + 1, |&p| key(p) < y);
        } else if y < x {
            j = gallop(b, j + 1, |&q| key(q) < x);
        } else {
            out[n] = p;
            (i, j, n) = (i + 1, j + 1, n + 1);
        }
    }
    (*a, *b) = (&a[i..], &b[j..]);
    found(&out[..n])?;
    ControlFlow::Continue((leaps, i + j))
}

/// The part of the merge of `a` and `b` that comes before its `n`-th pair, as
/// a length of each list. (One pair more where that one is in both lists: they
/// are not parted.)
fn cut(a: &[Pair], b: &[Pair], n: usize) -> (usize, usize) {
    // The pairs of `a` that are smaller than all of `b` beyond the cut.
    let (mut low, mut high) = (n.saturating_sub(b.len()), n.min(a.len()));
    while low < high {
        let mid = (low + high) / 2;
        if key(a[mid]) < key(b[n - 1 - mid]) {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    let of_b = n - low;
    let both = of_b > 0 && a.get(low) == Some(&b[of_b - 1]);
    (low + usize::from(both), of_b)
}

/// [`common_pairs`] of the starts of `a` and `b`, [`LANES`] parts of [`PART`]
/// pairs or all there is; the lists start behind them then. `kept` is room to
/// work in.
#[inline(never)]
fn merge_block(
    a: &mut &[Pair],
    b: &mut &[Pair],
    kept: &mut Vec<Pair>,
    work: &mut MergeWork,
    found: &mut dyn FnMut(&[Pair]) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let all = a.len() + b.len();
    let part = PART.min(all.div_ceil(LANES));
    let (mut of_a, mut of_b) = ([&[][..]; LANES], [&[][..]; LANES]);
    let (mut i, mut j) = (0, 0);
    for l in 0..LANES {
        let (to_i, to_j) = cut(a, b, ((l + 1) * part).min(all));
        // (A cut may lie one pair behind the place it was asked for.)
        let (to_i, to_j) = (to_i.max(i), to_j.max(j));
        (of_a[l], of_b[l]) = (&a[i..to_i], &b[j..to_j]);
        (i, j) = (to_i, to_j);
    }
    (*a, *b) = (&a[i..], &b[j..]);

    // The common pairs of a part, at most half of its pairs, and room for the
    // pair that is written behind them in each step, common or not.
    let room = part / 2 + 2;
    if kept.len() < LANES * room {
        kept.resize(LANES * room, (0, 0));
    }
    let mut rooms = kept.chunks_exact_mut(room);
    let out: [&mut [Pair]; LANES] = std::array::from_fn(|_| rooms.next().unwrap_or(&mut []));
    let (mut i, mut j, mut n) = ([0; LANES], [0; LANES], [0; LANES]);
    let steps = (POLL / LANES).min(part + 1);
    let left = |i: &[usize; LANES], j: &[usize; LANES]| {
        (0..LANES).any(|l| i[l] < of_a[l].len() && j[l] < of_b[l].len())
    };
    let mut flow = ControlFlow::Continue(());
    while flow.is_continue() && left(&i, &j) {
        for _ in 0..steps {
            for l in 0..LANES {
                // (The only branch, foreseen until a part is at its end.)
                if let (Some(&p), Some(&q)) = (of_a[l].get(i[l]), of_b[l].get(j[l])) {
                    let (x, y) = (key(p), key(q));
                    out[l][n[l]] = p;
                    n[l] += usize::from(x == y);
                    i[l] += usize::from(x <= y);
                    j[l] += usize::from(y <= x);
                }
            }
        }
        flow = found(&[]);
    }
    work.steps += (0..LANES).map(|l| i[l] + j[l] - n[l]).sum::<usize>() as u64;
    flow?;
    let mut runs = out.iter().zip(n).flat_map(|(out, n)| out[..n].chunks(POLL));
    runs.try_for_each(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// SplitMix64.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u32) -> u32 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) % u64::from(n)) as u32
        }
    }

    /// The common pairs, and what finding them took. The visitor is called at
    /// least as often as it says, and never with pairs out of order.
    fn common(a: &[Pair], b: &[Pair]) -> (Vec<Pair>, MergeWork) {
        let (mut all, mut calls) = (Vec::new(), 0);
        let mut work = MergeWork::default();
        let flow = common_pairs(a, b, &mut work, &mut |run| {
            assert!(run.len() <= POLL);
            all.extend_from_slice(run);
            calls += 1;
            ControlFlow::Continue(())
        });
        assert!(flow.is_continue());
        assert!((work.steps + work.leaps).div_ceil(POLL as u64) <= calls);
        (all, work)
    }

    fn check(a: &BTreeSet<Pair>, b: &BTreeSet<Pair>, ctx: &str) -> MergeWork {
        let want: Vec<Pair> = a.intersection(b).copied().collect();
        let [a, b] = [a, b].map(|set| set.iter().copied().collect::<Vec<Pair>>());
        let (got, work) = common(&a, &b);
        assert!(got == want, "{ctx}: {} and {} pairs", a.len(), b.len());
        assert_eq!(common(&b, &a).0, got, "{ctx}");
        assert!(work.steps <= (a.len() + b.len()) as u64, "{ctx}: {work:?}");
        work
    }

    /// What two sets have in common, for lists of all lengths and ratios,
    /// with few and many objects a subject, few and many pairs in common, and
    /// subjects in stretches of their own.
    #[test]
    fn the_common_pairs_are_those_of_two_sets() {
        let mut rng = Rng(0x3E26E);
        let lengths = [0, 1, 2, 7, 60, 65, 300, 2_000, 9_000, 40_000];
        let (mut merged, mut leapt) = (0, 0);
        for len in lengths {
            for ratio in [1, 3, 10, 40, 1000] {
                for stretch in [0, 1, 40, 5_000] {
                    let subjects = 1 + len / [1, 3, 200][rng.below(3) as usize];
                    let objects = [3, 30, 100_000][rng.below(3) as usize];
                    let mut list = |n: u32, side: u32| -> BTreeSet<Pair> {
                        let subject = |s: u32| match stretch {
                            0 => s,
                            n => s / n * 2 * n + side * n + s % n,
                        };
                        (0..n)
                            .map(|_| (subject(rng.below(subjects)), rng.below(objects)))
                            .collect()
                    };
                    let (a, mut b) = (list(len, 0), list(len / ratio, 1));
                    let ctx = format!("{len} / {ratio}, stretches of {stretch}");
                    check(&a, &b, &ctx);
                    // And with pairs of the other in it.
                    let every = [1, 2, 50][rng.below(3) as usize];
                    b.extend(a.iter().step_by(every));
                    let work = check(&a, &b, &ctx);
                    merged += work.steps;
                    leapt += work.leaps;
                }
            }
        }
        assert!(merged > 100_000 && leapt > 10_000, "{merged}, {leapt}");
    }

    /// The parts of a block end wherever they do in a subject's pairs, and a
    /// pair that is in both lists there is found once.
    #[test]
    fn a_cut_does_not_part_a_common_pair() {
        let a: Vec<Pair> = (0..60).map(|i| (i / 25, i % 25)).collect();
        let b: Vec<Pair> = (0..60).map(|i| (i / 20, i % 20)).collect();
        for n in 0..=120 {
            let (i, j) = cut(&a, &b, n);
            assert!(i + j == n || i + j == n + 1, "{n}: {i}, {j}");
            let before = |list: &[Pair], end: usize, rest: &[Pair]| match (end, rest.first()) {
                (1.., Some(next)) => list[end - 1] < *next,
                _ => true,
            };
            assert!(before(&a, i, &b[j..]) && before(&b, j, &a[i..]), "{n}");
        }
        for len in [LANES * PART - 1, LANES * PART, LANES * PART + 1] {
            for step in [1, 2, 3] {
                let a: Vec<Pair> = (0..len as u32).map(|i| (i / 1000, i % 1000)).collect();
                let b: Vec<Pair> = a.iter().copied().step_by(step).collect();
                assert_eq!(common(&a, &b).0, b, "{len}, every {step}");
            }
        }
    }

    /// Lists whose subjects lie in stretches of their own are leapt through:
    /// by far fewer steps than a merge of them takes, also where only a part of
    /// the lists is like that, and also where the stretches are one subject's
    /// objects.
    #[test]
    fn stretches_are_leapt_over() {
        const LEN: u32 = 200_000;
        let stretches = |n: u32, side: u32| -> Vec<Pair> {
            (0..LEN)
                .map(|i| (i / n * 2 * n + side * n + i % n, 1))
                .collect()
        };
        for n in [1000, 100] {
            let (found, work) = common(&stretches(n, 0), &stretches(n, 1));
            assert!(found.is_empty() && work.steps == 0, "{n}: {work:?}");
            assert_eq!(work.leaps, u64::from(2 * LEN / n - 1), "{n}");
        }
        // Of one subject.
        let objects = |list: Vec<Pair>| -> Vec<Pair> { list.iter().map(|p| (7, p.0)).collect() };
        let (a, b) = (objects(stretches(1000, 0)), objects(stretches(1000, 1)));
        let (_, work) = common(&a, &b);
        assert!(work.steps == 0 && work.leaps < 400, "{work:?}");
        // Interleaved, then in stretches: the first half is merged, and at
        // most a block of the second one.
        let half = |side: u32| -> Vec<Pair> {
            let first = (0..LEN / 2).map(|i| (2 * i + side, 1));
            let second = stretches(1000, side).into_iter().map(|p| (p.0 + LEN, 1));
            first.chain(second).collect()
        };
        let (_, work) = common(&half(0), &half(1));
        let merged = u64::from(LEN)..=u64::from(LEN) + (LANES * PART) as u64;
        assert!(merged.contains(&(work.steps + 64 * 4)), "{work:?}");
        // A short list costs a leap or two for each of its pairs.
        let short: Vec<Pair> = (0..200).map(|i| (i * 997, 1)).collect();
        let long: Vec<Pair> = (0..LEN).map(|i| (i, 1)).collect();
        let (found, work) = common(&short, &long);
        assert_eq!((found, work.steps), (short, 0));
        assert!(work.leaps <= 400, "{work:?}");
    }

    /// What is expected of two lists that are spread alike is about what a merge
    /// of them does, whether it leaps or not.
    #[test]
    fn the_work_is_foreseen_for_lists_that_are_spread_alike() {
        let mut rng = Rng(0xF05E);
        let mut list = |n: u32| -> Vec<Pair> {
            let pairs = (0..n).map(|_| (rng.below(150_000), rng.below(1000)));
            pairs.collect::<BTreeSet<Pair>>().into_iter().collect()
        };
        let long = list(100_000);
        for (ratio, leaps) in [(1, false), (4, false), (8, false), (20, true), (300, true)] {
            let short = list(100_000 / ratio);
            let (_, work) = common(&short, &long);
            let expected = MergeWork::expected(short.len() as u64, long.len() as u64);
            assert_eq!(
                expected,
                MergeWork::expected(long.len() as u64, short.len() as u64)
            );
            assert_eq!(expected.steps == 0, leaps, "1 : {ratio}: {expected:?}");
            for (of, by) in [
                (work.cost(), expected.cost()),
                (work.time(), expected.time()),
            ] {
                let part = by as f64 / of as f64;
                assert!(
                    (0.8..1.25).contains(&part),
                    "1 : {ratio}: {work:?}, {expected:?}"
                );
            }
        }
        let nothing = MergeWork::expected(0, 1 << 40);
        assert_eq!((nothing.cost(), nothing.time()), (0, 0));
    }

    /// A leap takes longer the further it goes, and most where the lists are not in
    /// the caches; a merge of the same lists takes a step for each pair.
    #[test]
    fn far_leaps_take_long() {
        let each = |a: u64, b: u64| {
            let work = MergeWork::expected(a, b);
            assert!(work.leaps == 2 * a && work.steps == 0, "{work:?}");
            work.time() / work.leaps
        };
        let small: Vec<u64> = [20, 60, 300, 1000]
            .map(|ratio| each(200_000 / ratio, 200_000))
            .to_vec();
        assert_eq!(small, [12, 18, 28, 34]);
        let large: Vec<u64> = [20, 60, 300, 1000]
            .map(|ratio| each(1_500_000 / ratio, 1_500_000))
            .to_vec();
        assert_eq!(large, [12, 22, 52, 70]);
        let merge = MergeWork::expected(500_000, 1_500_000);
        assert_eq!((merge.time(), merge.cost()), (2_000_000, 2_000_000));
    }

    /// A visitor that breaks is not called again, and is asked to often enough:
    /// in a merge and in leaps, whether they find something or not.
    #[test]
    fn it_ends_where_the_visitor_says() {
        const LEN: u32 = 1 << 20;
        let every =
            |n: u32, side: u32| -> Vec<Pair> { (0..LEN).map(|i| (n * i + side, 1)).collect() };
        let stretches = |side: u32| -> Vec<Pair> {
            (0..LEN)
                .map(|i| (i / 40 * 80 + side * 40 + i % 40, 1))
                .collect()
        };
        for (what, a, b) in [
            ("nothing in common", every(2, 0), every(2, 1)),
            ("everything", every(1, 0), every(1, 0)),
            ("stretches", stretches(0), stretches(1)),
        ] {
            let (_, all) = common(&a, &b);
            for at in [1, 2, 30] {
                let (mut calls, mut work) = (0, MergeWork::default());
                let flow = common_pairs(&a, &b, &mut work, &mut |_| {
                    calls += 1;
                    if calls == at {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                assert_eq!((flow, calls), (ControlFlow::Break(()), at), "{what}");
                let most = at as u64 * POLL as u64;
                assert!(work.steps + work.leaps <= most, "{what}, {at}: {work:?}");
            }
            assert!(all.steps + all.leaps > 32 * POLL as u64, "{what}: {all:?}");
        }
    }
}
