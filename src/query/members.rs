//! Membership tests in one candidate set, as many as a scan makes.

use std::cell::{Cell, OnceCell};

/// Tests whether ids are in a set — ascending, and the same one in every call.
/// They are binary searches until so many were made that a bitmap over the
/// set's range, one memory access a test, had cost less: a scan that tests few
/// ids of a large set, or is repeated for each row of the steps before it,
/// makes none, or one for all of them.
#[derive(Debug, Default)]
pub(crate) struct Members {
    /// How many tests were made, or are about to be.
    asked: Cell<usize>,
    bitmap: OnceCell<Bitmap>,
}

/// The ids `first + i` for each bit `i` that is set.
#[derive(Debug)]
pub(crate) struct Bitmap {
    first: u32,
    words: Vec<u64>,
}

/// How the next tests are made.
#[derive(Clone, Copy)]
pub(crate) enum Tests<'m> {
    Bitmap(&'m Bitmap),
    Search(&'m [u32]),
}

/// The longest bitmap, in words (8 MiB): a set whose ids lie further apart is
/// searched. (So is one of entities and literals, whose ids start at 2 billion.)
const MOST_WORDS: usize = 1 << 20;

/// How many words are cleared, or members set, in the time a bitmap saves over
/// a search. (Measured, a search of a few thousand members took 15 to 40 ns,
/// depending on whether its outcome can be foreseen, and either of the others
/// about 1.)
const PER_SEARCH: usize = 8;

/// How many words the bitmap of `set` takes, if that many `tests` in it are
/// worth one.
fn words_of_bitmap(set: &[u32], tests: usize) -> Option<usize> {
    let words = (set.last()? - set.first()?) as usize / 64 + 1;
    let worth = tests.saturating_mul(PER_SEARCH);
    (words <= MOST_WORDS && worth >= set.len() + words).then_some(words)
}

/// Whether `tests` tests in `set` are a memory access each, as most of so many
/// are for which [`Members`] makes a bitmap: a pass over a list that is priced
/// by its length needs that.
pub(crate) fn are_quick(set: &[u32], tests: usize) -> bool {
    words_of_bitmap(set, tests).is_some()
}

impl Members {
    /// Count `n` more tests.
    #[inline]
    pub(crate) fn note(&self, n: usize) {
        self.asked.set(self.asked.get().saturating_add(n));
    }

    /// The tests in `set`.
    #[inline]
    pub(crate) fn tests<'m>(&'m self, set: &'m [u32]) -> Tests<'m> {
        if let Some(bitmap) = self.bitmap.get() {
            return Tests::Bitmap(bitmap);
        }
        match words_of_bitmap(set, self.asked.get()) {
            Some(words) => self.bitmap_of(set, words),
            None => Tests::Search(set),
        }
    }

    #[cold]
    fn bitmap_of<'m>(&'m self, set: &'m [u32], words: usize) -> Tests<'m> {
        Tests::Bitmap(self.bitmap.get_or_init(|| {
            #[cfg(test)]
            BUILT.with(|n| n.set(n.get() + 1));
            let first = set.first().map_or(0, |&id| id);
            let mut bits = Bitmap {
                first,
                words: vec![0; words],
            };
            for id in set {
                let at = id - first;
                bits.words[at as usize / 64] |= 1 << (at % 64);
            }
            bits
        }))
    }
}

impl Bitmap {
    #[inline(always)]
    pub(crate) fn has(&self, id: u32) -> bool {
        // (An id before the first one is far beyond the last one then.)
        let at = id.wrapping_sub(self.first);
        let word = self.words.get(at as usize / 64);
        word.is_some_and(|w| w >> (at % 64) & 1 != 0)
    }
}

impl Tests<'_> {
    #[inline]
    pub(crate) fn has(&self, id: u32) -> bool {
        match self {
            Tests::Bitmap(bits) => bits.has(id),
            Tests::Search(set) => set.binary_search(&id).is_ok(),
        }
    }
}

#[cfg(test)]
thread_local! {
    static BUILT: Cell<usize> = const { Cell::new(0) };
}

/// How many bitmaps this thread has built.
#[cfg(test)]
pub(crate) fn bitmaps_built() -> usize {
    BUILT.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every id is in the bitmap that is in the set, and no other, at the ends
    /// of the words, of the set and of the ids.
    #[test]
    fn a_bitmap_has_the_members() {
        const MAX: u32 = u32::MAX;
        let sets: [&[u32]; 7] = [
            &[],
            &[0],
            &[MAX],
            &[5, 6, 68, 69, 70, 132, 133],
            &[MAX - 130, MAX - 64, MAX - 1, MAX],
            &[2_000_000_000, 2_000_000_063, 2_000_000_064],
            // Too far apart.
            &[1, 2_000_000_000],
        ];
        for set in sets {
            let members = Members::default();
            let searched = matches!(members.tests(set), Tests::Search(_));
            assert!(searched, "{set:?}: before any test");
            members.note(1 << 20);
            let tests = members.tests(set);
            let far = set.last().is_some_and(|last| last - set[0] > 1 << 26);
            let bitmap = matches!(tests, Tests::Bitmap(_));
            assert_eq!(bitmap, !far && !set.is_empty(), "{set:?}");
            let around = set.iter().flat_map(|&id| {
                [0, 1, 63, 64, 65, 128].map(|d| [id.wrapping_add(d), id.wrapping_sub(d)])
            });
            for id in around.flatten().chain([0, 1, 1 << 31, MAX]) {
                assert_eq!(tests.has(id), set.contains(&id), "{set:?}: {id}");
            }
        }
    }

    /// A bitmap is built once the tests are worth it, and only once.
    #[test]
    fn a_bitmap_is_built_when_the_tests_are_worth_it() {
        let set: Vec<u32> = (0..1000).map(|i| i * 64).collect();
        let members = Members::default();
        let before = bitmaps_built();
        let mut searches = 0;
        for _ in 0..10_000 {
            members.note(1);
            searches += usize::from(matches!(members.tests(&set), Tests::Search(_)));
        }
        assert_eq!(bitmaps_built() - before, 1);
        // 1000 members in as many words.
        assert_eq!(searches, 2000 / PER_SEARCH - 1);
    }
}
