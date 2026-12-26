//! A predicate's pair list in the making: read from the index by object, and
//! sorted by subject, in as many pieces as those who make it like.
//!
//! The index hands the pairs out by object, then subject. A *stable* sort by
//! the subject alone puts them into the order of the list, by subject, then
//! object: one pass over the pairs for each digit of the subjects' ids. The
//! reading can stop after any leaf of the index and a pass at any pair, and go
//! on from there. So the work is the same however it is cut, and the last piece
//! is no longer than the others.
//!
//! Work is counted in *steps*: a third of a pair that is read or moved by the
//! sort, or two pairs of memory taken for that or given back. (A pair that is
//! read may bring page faults and reads of the file with it; one that is moved
//! goes to one of some thousand places, each in a page of memory of its own; and
//! memory that is new is a page fault for every 512 pairs.) Measured, a step
//! took 3 to 5 nanoseconds, whichever it was: so pieces of as many steps take
//! about as long as each other.

use std::io;

/// Reads pairs `(subject, object)` in the order of the index, from the one
/// given on as `(object, subject)`, and puts them behind those in the vector:
/// about as many as asked for. Whether there may be more, and how long it took,
/// in steps ([`STEP_NANOS`]): a slow file makes a piece shorter, not longer.
pub(crate) type ReadPairs<'a> =
    dyn FnMut((u32, u32), usize, &mut Vec<(u32, u32)>) -> io::Result<(bool, usize)> + 'a;

/// How long a step takes at most where nothing holds it up.
pub(crate) const STEP_NANOS: u128 = 4;

/// The steps it takes to read a pair, or to move one.
const PAIR_STEPS: usize = 3;

/// How many pairs of memory are taken or given back in a step.
const ROOM_PER_STEP: usize = 2;

/// The sort goes by digits of so many bits: three for an id. (Not by as few as
/// the ids of the dictionary take: a triple may have one above those.)
const DIGIT_BITS: u32 = 12;
const VALUES: usize = 1 << DIGIT_BITS;
const DIGITS: usize = u32::BITS.div_ceil(DIGIT_BITS) as usize;

/// How many pairs are read at once at most: the store is locked for so long.
const READ_AT_ONCE: usize = 1 << 14;

/// How many pairs of memory are taken or given back at once at most.
const ROOM_AT_ONCE: usize = 1 << 16;

/// Room for more pairs than there should be: reading ends with a leaf of the
/// index, which holds fewer than so many.
const LEAF: usize = 256;

/// The digit `d` of an id, the lowest one first.
#[inline]
fn digit(id: u32, d: usize) -> usize {
    (id >> (d as u32 * DIGIT_BITS)) as usize & (VALUES - 1)
}

fn wrong(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// See the [module docs](self).
pub(crate) struct Making {
    /// Where to read on, as `(object, subject)`; `None`: all is read.
    from: Option<(u32, u32)>,
    /// How many pairs there are, by the store's statistics.
    expected: usize,
    pairs: Vec<(u32, u32)>,
    /// Where the sort moves them to.
    other: Vec<(u32, u32)>,
    /// How many subjects have each value of each digit; in the pass of a digit,
    /// where the next pair with that value goes.
    counts: Vec<[u32; VALUES]>,
    /// The digit whose pass it is in, or comes to next, and how many pairs that
    /// has moved.
    digit: usize,
    at: usize,
    steps: u64,
}

impl Making {
    /// The list of a predicate of so many pairs, of which nothing is made: it
    /// takes no memory yet.
    pub(crate) fn new(expected: usize) -> Making {
        Making {
            from: Some((0, 0)),
            expected,
            pairs: Vec::new(),
            other: Vec::new(),
            counts: Vec::new(),
            digit: 0,
            at: 0,
            steps: 0,
        }
    }

    /// The most memory that a list of so many pairs takes until it is made.
    pub(crate) fn most_bytes(pairs: usize) -> usize {
        let beside = DIGITS * size_of::<[u32; VALUES]>() + LEAF * size_of::<(u32, u32)>();
        pairs
            .saturating_mul(2 * size_of::<(u32, u32)>())
            .saturating_add(beside)
    }

    /// How many steps were made. (Not how long they took: this is the same on
    /// every machine.)
    pub(crate) fn steps(&self) -> u64 {
        self.steps
    }

    /// Make so many steps more, or as many as there are. Whether the list is
    /// made. An error is one of reading, or of memory, or it says that the index
    /// is not what the statistics say: then the list cannot be made.
    ///
    /// Nobody can stop it before that: who makes long pieces is held up.
    pub(crate) fn work(&mut self, steps: usize, read: &mut ReadPairs<'_>) -> io::Result<bool> {
        let mut left = steps;
        while let Some(from) = self.from {
            if left == 0 {
                return Ok(false);
            }
            let took = self.read_on(from, left.div_ceil(PAIR_STEPS), read)?;
            left = left.saturating_sub(took);
        }
        while let Some(digit) = self.pass() {
            if left == 0 {
                return Ok(false);
            }
            let took = if self.other.len() < self.pairs.len() {
                self.make_room(left)?
            } else {
                self.move_on(digit, left)
            };
            self.steps += took as u64;
            left = left.saturating_sub(took);
        }
        while !self.other.is_empty() {
            if left == 0 {
                return Ok(false);
            }
            let took = self.give_back(left);
            self.steps += took as u64;
            left = left.saturating_sub(took);
        }
        Ok(true)
    }

    /// The list, which is made.
    pub(crate) fn into_list(mut self) -> Vec<(u32, u32)> {
        self.pairs.shrink_to_fit();
        self.pairs
    }

    /// Read about `most` pairs from `from` on, or fewer. How long that took, in
    /// steps.
    fn read_on(
        &mut self,
        from: (u32, u32),
        most: usize,
        read: &mut ReadPairs<'_>,
    ) -> io::Result<usize> {
        if self.counts.is_empty() {
            self.pairs
                .try_reserve_exact(self.expected.saturating_add(LEAF))?;
            self.counts.try_reserve_exact(DIGITS)?;
            self.counts.resize(DIGITS, [0; VALUES]);
        }
        let start = self.pairs.len();
        // (One more than there should be, to see that there is none.)
        let most = most.min(READ_AT_ONCE).min(self.expected - start).max(1);
        let (more, slow) = read(from, most, &mut self.pairs)?;
        if self.pairs.len() > self.expected {
            return Err(wrong(
                "a predicate has more triples than its statistics say",
            ));
        }
        // The sort relies on the order of the index, and so does going on in it.
        let place = |(object, subject)| u64::from(object) << 32 | u64::from(subject);
        let new = self.pairs.get(start..).unwrap_or_default();
        let (mut least, mut in_order) = (place(from), true);
        for &(subject, object) in new {
            let here = place((object, subject));
            in_order &= here >= least;
            least = here.saturating_add(1);
            for (d, counts) in self.counts.iter_mut().enumerate() {
                counts[digit(subject, d)] += 1;
            }
        }
        if !in_order {
            return Err(wrong("index keys out of order"));
        }
        self.from = match new.last() {
            Some(&(subject, object)) if more => match subject.checked_add(1) {
                Some(subject) => Some((object, subject)),
                None => object.checked_add(1).map(|object| (object, 0)),
            },
            _ => None,
        };
        if self.from.is_none() && self.pairs.len() < self.expected {
            return Err(wrong(
                "a predicate has fewer triples than its statistics say",
            ));
        }
        let steps = PAIR_STEPS * new.len();
        self.steps += steps as u64;
        Ok(steps.max(slow).max(1))
    }

    /// The digit whose pass it is in, or comes to next: subjects that all have
    /// the same value of a digit are in order by that.
    fn pass(&mut self) -> Option<usize> {
        if self.at == 0 {
            let &(first, _) = self.pairs.first()?;
            let differ = |d: usize| {
                let same = self.counts[d][digit(first, d)];
                same as usize != self.pairs.len()
            };
            self.digit = (self.digit..DIGITS).find(|&d| differ(d)).unwrap_or(DIGITS);
        }
        (self.digit < DIGITS).then_some(self.digit)
    }

    /// Take memory for the pairs that the sort moves: bit by bit, as each new
    /// page of it takes as long as some hundred steps.
    fn make_room(&mut self, steps: usize) -> io::Result<usize> {
        let all = self.pairs.len();
        self.other.try_reserve_exact(all - self.other.len())?;
        let more = (all - self.other.len())
            .min(steps.saturating_mul(ROOM_PER_STEP))
            .min(ROOM_AT_ONCE);
        self.other.resize(self.other.len() + more, (0, 0));
        Ok(more.div_ceil(ROOM_PER_STEP))
    }

    /// Give that memory back once the pairs are in order, bit by bit, too: all of
    /// it at once takes a millisecond for some million pairs.
    fn give_back(&mut self, steps: usize) -> usize {
        let less = steps.saturating_mul(ROOM_PER_STEP).min(ROOM_AT_ONCE);
        let left = self.other.len().saturating_sub(less);
        let less = self.other.len() - left;
        self.other.truncate(left);
        self.other.shrink_to_fit();
        less.div_ceil(ROOM_PER_STEP)
    }

    /// Move the next pairs in the pass of `digit`, for about so many `steps`.
    /// How many that took.
    fn move_on(&mut self, d: usize, steps: usize) -> usize {
        let places = &mut self.counts[d];
        if self.at == 0 {
            let mut sum = 0;
            for count in places.iter_mut() {
                sum += std::mem::replace(count, sum);
            }
        }
        let most = (steps / PAIR_STEPS).max(1);
        let to = self.pairs.len().min(self.at.saturating_add(most));
        let other = &mut self.other[..];
        for &pair in &self.pairs[self.at..to] {
            let place = &mut places[digit(pair.0, d)];
            other[*place as usize] = pair;
            *place += 1;
        }
        let moved = to - self.at;
        self.at = to;
        if to == self.pairs.len() {
            std::mem::swap(&mut self.pairs, &mut self.other);
            (self.at, self.digit) = (0, d + 1);
        }
        moved * PAIR_STEPS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(seed: u64) -> impl FnMut(u64) -> u64 {
        let mut x = seed;
        move |below| {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405);
            (x >> 32) % below
        }
    }

    /// An index of random pairs `(object, subject)`, about `n`.
    fn index(n: u64, objects: u64, subjects: u64) -> Vec<(u32, u32)> {
        let mut next = random(n ^ objects ^ subjects);
        let mut index: Vec<(u32, u32)> = (0..n)
            .map(|_| (next(objects) as u32, next(subjects) as u32))
            .collect();
        index.sort_unstable();
        index.dedup();
        index
    }

    /// Reads `index` in leaves of 100 pairs, for so many steps a pair.
    fn reader(index: &[(u32, u32)], slow: usize) -> Box<ReadPairs<'_>> {
        Box::new(move |from, most, into| {
            assert!(most > 0);
            let at = index.partition_point(|&x| x < from);
            let to = (at + most).next_multiple_of(100).min(index.len());
            into.extend(index[at..to].iter().map(|&(o, s)| (s, o)));
            Ok((to < index.len(), slow * (to - at)))
        })
    }

    fn sorted(index: &[(u32, u32)]) -> Vec<(u32, u32)> {
        let mut list: Vec<(u32, u32)> = index.iter().map(|&(o, s)| (s, o)).collect();
        list.sort_unstable();
        list
    }

    const ALL: u64 = 1 << 32;

    /// However the work is cut, the list is the sorted one, and takes the same
    /// number of steps; no piece is longer than was asked for, but for the rest
    /// of a leaf.
    #[test]
    fn a_list_made_in_pieces_is_the_sorted_list() {
        let mut next = random(3);
        for (n, objects, subjects) in [
            (0, 1, 1),
            (1, 5, 5),
            (1, ALL, ALL),
            (5000, 9000, 1),
            (5000, 1, 9000),
            (30_000, 900, 700),
            (30_000, 40, 1 << 22),
            (30_000, ALL, ALL),
            (200_000, 1 << 20, 1 << 13),
        ] {
            let index = index(n, objects, subjects);
            let want = sorted(&index);
            let mut at_once = Making::new(index.len());
            assert!(at_once.work(usize::MAX, &mut reader(&index, 0)).unwrap());
            let all = at_once.steps();
            assert!(at_once.into_list() == want, "{n} {objects} {subjects}");
            for most in [100_000, 1000, 77] {
                let mut list = Making::new(index.len());
                let mut pieces = 0;
                loop {
                    let steps = 1 + next(most) as usize;
                    let (before, room) = (list.steps(), list.other.capacity());
                    let made = list.work(steps, &mut reader(&index, 0)).unwrap();
                    let did = list.steps() - before;
                    pieces += 1;
                    let rest = PAIR_STEPS * 101;
                    assert!(did <= (steps + rest) as u64, "{did} of {steps}");
                    // Nor does it give back more memory than that.
                    let given = room.saturating_sub(list.other.capacity());
                    assert!(given <= LEAF + steps * ROOM_PER_STEP, "{given}, {steps}");
                    if made {
                        break;
                    }
                    assert!(did > 0);
                }
                // (Memory is counted in whole steps for each piece, and each of
                // its portions.)
                let portions = 2 * index.len().div_ceil(ROOM_AT_ONCE) as u64;
                assert!(list.steps().abs_diff(all) <= pieces + portions, "{all}");
                assert!(list.work(1, &mut reader(&index, 0)).unwrap(), "is made");
                let list = list.into_list();
                assert!(list == want, "{n} {objects} {subjects} {most}");
                assert_eq!(list.capacity(), list.len());
            }
        }
    }

    /// Pieces are shorter where reading is slow, down to what is read at once,
    /// and more of them. Nothing else changes, and nothing is read twice.
    #[test]
    fn a_slow_reader_shortens_the_pieces() {
        let index = index(200_000, 1 << 20, 1 << 12);
        let mut pieces = Vec::new();
        for slow in [0, 8, 2, 2000] {
            let mut list = Making::new(index.len());
            let (mut n, mut read) = (0, 0);
            let mut reader = reader(&index, slow);
            loop {
                let made = list.work(1 << 17, &mut |from, most, into| {
                    let before = into.len();
                    let answer = reader(from, most, into);
                    read += into.len() - before;
                    answer
                });
                n += 1;
                if made.unwrap() {
                    break;
                }
            }
            assert_eq!(read, index.len());
            assert!(list.into_list() == sorted(&index));
            pieces.push(n);
        }
        // Four times as much is read at once at most, as long as that takes no
        // longer than it should. The rest is one pass, and the memory for it.
        let calls = index.len().div_ceil(READ_AT_ONCE);
        let steps = index.len() * PAIR_STEPS + 2 * index.len() / ROOM_PER_STEP;
        let rest = steps.div_ceil(1 << 17);
        for (n, reads) in pieces.into_iter().zip([calls.div_ceil(4), calls].repeat(2)) {
            let want = reads + rest - 1..=reads + rest;
            assert!(want.contains(&n), "{n} pieces, {want:?}");
        }
    }

    /// An error of reading, and an index that is not as the statistics say, end
    /// the making; so does a list there is no memory for.
    #[test]
    fn a_list_that_cannot_be_made_is_an_error() {
        let index = index(5000, 3000, 5000);
        let n = index.len();
        for (expected, what) in [(n - 1, "more"), (n / 2, "more"), (n + 1, "fewer")] {
            for steps in [usize::MAX, 500] {
                let mut list = Making::new(expected);
                let error = loop {
                    match list.work(steps, &mut reader(&index, 0)) {
                        Ok(made) => assert!(!made),
                        Err(e) => break e.to_string(),
                    }
                };
                assert!(error.contains(what), "{expected} of {n}: {error}");
            }
        }
        let mut list = Making::new(n);
        let mut calls = 0;
        let error = list.work(usize::MAX, &mut |from, _, into| {
            calls += 1;
            match calls {
                3 => Err(io::Error::other("bad block")),
                _ => reader(&index, 0)(from, 1000, into),
            }
        });
        assert_eq!(error.unwrap_err().to_string(), "bad block");
        // Two leaves in the wrong order, one of them twice, a pair twice.
        for moved in [vec![1, 0, 2], vec![0, 0], vec![0, 2, 1]] {
            let leaves: Vec<_> = moved.iter().map(|&i| &index[i * 100..][..100]).collect();
            let mut damaged = leaves.concat().into_iter();
            let mut list = Making::new(moved.len() * 100);
            let error = list.work(usize::MAX, &mut |_, _, into| {
                into.extend(damaged.by_ref().take(150).map(|(o, s)| (s, o)));
                Ok((damaged.len() > 0, 0))
            });
            assert!(error.unwrap_err().to_string().contains("order"));
        }
        let mut list = Making::new(usize::MAX / 8);
        let error = list.work(1, &mut |_, _, _| panic!("nothing is read"));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
    }
}
