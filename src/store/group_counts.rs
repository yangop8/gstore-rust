//! How many groups of each size a predicate has.
//!
//! `?s <p> ?o GROUP BY ?o` has a group per object of `<p>`, `GROUP BY ?s` one
//! per subject; a group's size is the number of its triples. There may be a
//! million groups, but few different sizes: `k` of them need `k(k + 1) / 2`
//! triples. [`GroupCounts`] is the summary the query engine works with: the
//! groups by size, and the largest groups themselves.

use std::collections::HashMap;

use crate::model::id::EntityLiteralId;
use crate::query::engine::FxBuildHasher;

/// One group of a predicate's triples, as it was counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Group {
    /// The smallest subject of an object's group (0: not known, or not
    /// needed — a group of another kind).
    pub(crate) first: EntityLiteralId,
    /// What its triples have in common: an object, a subject (or a
    /// predicate).
    pub(crate) key: u32,
    /// The number of its triples, at least 1.
    pub(crate) n: u32,
}

impl Group {
    /// Orders the groups as their first triples in the predicate's pair list
    /// ([`so_by_p`](super::TripleSource::so_by_p)).
    pub(crate) fn position(&self) -> u64 {
        u64::from(self.first) << 32 | u64::from(self.key)
    }
}

/// The groups of one size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeClass {
    /// How many triples each of them has.
    pub size: u32,
    /// How many groups there are.
    pub groups: u32,
    /// Where the first of them stands: its smallest subject (0 if it is not
    /// known, or the groups are those of subjects) in the upper half, its id
    /// in the lower one.
    pub first: u64,
}

/// The sizes of the groups of a predicate, and its largest groups.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GroupCounts {
    /// By size, the largest first.
    classes: Vec<SizeClass>,
    /// The groups of the first classes as `(key, first)`, class by class: as
    /// many whole classes as fit into [`HEAD_GROUPS`].
    head: Vec<(u32, EntityLiteralId)>,
    /// Where each of those classes ends in `head`.
    ends: Vec<u32>,
    firsts: bool,
}

/// The most groups a [`GroupCounts`] names.
pub(crate) const HEAD_GROUPS: usize = 1 << 14;

/// How many groups a loop here handles between two calls of its `stop`.
const POLL: usize = 1024;

/// Sizes below this are looked up in a table, larger ones in a map.
const TABLE_SIZES: usize = 1 << 12;

/// A value per group size.
pub(crate) struct BySize<T> {
    empty: T,
    /// As long as the sizes met so far need: a query over a small graph does
    /// not pay for a table of [`TABLE_SIZES`].
    table: Vec<T>,
    rest: HashMap<u32, T, FxBuildHasher>,
}

impl<T: Copy> BySize<T> {
    /// Every size has the value `empty`.
    pub(crate) fn new(empty: T) -> BySize<T> {
        BySize {
            empty,
            table: Vec::new(),
            rest: HashMap::default(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, size: u32) -> T {
        match self.table.get(size as usize) {
            Some(&value) => value,
            None if self.rest.is_empty() => self.empty,
            None => self.rest.get(&size).copied().unwrap_or(self.empty),
        }
    }

    #[inline]
    pub(crate) fn slot(&mut self, size: u32) -> &mut T {
        let at = size as usize;
        if at >= TABLE_SIZES {
            return self.rest.entry(size).or_insert(self.empty);
        }
        if at >= self.table.len() {
            self.table.resize((at + 1).next_power_of_two(), self.empty);
        }
        &mut self.table[at]
    }
}

impl GroupCounts {
    /// The summary of `groups` (each once); `firsts`: they know their
    /// smallest subjects. `None` when `stop` says so, which is asked at least
    /// once: whoever counted the groups may have been stopped before the first
    /// of them.
    pub(crate) fn of(
        groups: &[Group],
        firsts: bool,
        stop: &dyn Fn() -> bool,
    ) -> Option<GroupCounts> {
        if stop() {
            return None;
        }
        // Per size the number of groups and the position of the first.
        let mut by_size = BySize::new((0u32, u64::MAX));
        for chunk in groups.chunks(POLL) {
            if stop() {
                return None;
            }
            for g in chunk {
                let (groups, first) = by_size.slot(g.n);
                *groups += 1;
                *first = (*first).min(g.position());
            }
        }
        let class = |(size, (groups, first)): (u32, (u32, u64))| SizeClass {
            size,
            groups,
            first,
        };
        let in_table = || {
            let sizes = by_size.table.iter().enumerate().rev();
            sizes
                .filter(|(_, met)| met.0 > 0)
                .map(|(size, &met)| (size as u32, met))
        };
        // Exactly as long as they are: a store may keep them.
        let mut classes = Vec::with_capacity(by_size.rest.len() + in_table().count());
        classes.extend(by_size.rest.iter().map(|(&size, &met)| class((size, met))));
        classes.sort_unstable_by_key(|c| std::cmp::Reverse(c.size));
        classes.extend(in_table().map(class));

        let mut named = 0usize;
        let whole = classes.iter().take_while(|c| {
            named += c.groups as usize;
            named <= HEAD_GROUPS
        });
        let whole = whole.count();
        let mut ends = Vec::with_capacity(whole);
        let mut end = 0;
        for c in &classes[..whole] {
            // From here on: where the next group of that size goes.
            by_size.slot(c.size).0 = end;
            end += c.groups;
            ends.push(end);
        }
        let mut head = vec![(0, 0); end as usize];
        if let Some(least) = classes[..whole].last() {
            for chunk in groups.chunks(POLL) {
                if stop() {
                    return None;
                }
                for g in chunk.iter().filter(|g| g.n >= least.size) {
                    let (at, _) = by_size.slot(g.n);
                    head[*at as usize] = (g.key, g.first);
                    *at += 1;
                }
            }
        }
        Some(GroupCounts {
            classes,
            head,
            ends,
            firsts,
        })
    }

    /// The different sizes with their groups, the largest first.
    pub fn classes(&self) -> &[SizeClass] {
        &self.classes
    }

    /// Whether the smallest subjects of the groups are known.
    pub fn firsts(&self) -> bool {
        self.firsts
    }

    /// The groups of the `i`-th of the [`classes`](Self::classes), each as its
    /// id and its smallest subject, in no particular order; `None` for a class
    /// whose groups are not named: the summary names those of the first
    /// classes, up to about sixteen thousand.
    pub fn groups(&self, i: usize) -> Option<&[(u32, EntityLiteralId)]> {
        let end = *self.ends.get(i)?;
        let start = i.checked_sub(1).map_or(0, |before| self.ends[before]);
        Some(&self.head[start as usize..end as usize])
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use super::*;

    const GO_ON: &dyn Fn() -> bool = &|| false;

    /// Groups with ids that are not in order; those of `n` triples have the
    /// smallest subjects `subject(their number)`.
    fn groups(sizes: impl IntoIterator<Item = u32>) -> Vec<Group> {
        let group = |(i, n): (usize, u32)| Group {
            first: (i as u32).wrapping_mul(7919) % 1000,
            key: (i as u32).wrapping_mul(2_654_435_761),
            n,
        };
        sizes.into_iter().enumerate().map(group).collect()
    }

    /// `of` against a model: sizes on both sides of the table's end, and
    /// classes that end the head exactly, one group before and one after its
    /// room is used up.
    #[test]
    fn a_summary_has_every_size_and_the_largest_groups() {
        const HEAD: u32 = HEAD_GROUPS as u32;
        let repeat = |size: u32, n: u32| std::iter::repeat_n(size, n as usize);
        let cases: Vec<(&str, Vec<u32>, Option<usize>)> = vec![
            ("no group", vec![], Some(0)),
            ("one group", vec![3], Some(1)),
            ("few groups", (1..50).map(|i| 1 + i % 7).collect(), Some(7)),
            (
                "sizes around the table's end",
                (4090..4100).chain([1, 70_000, 4095, 4096]).collect(),
                None,
            ),
            (
                "the head ends exactly",
                repeat(9, 10)
                    .chain(repeat(5, HEAD - 10))
                    .chain(repeat(1, 3))
                    .collect(),
                Some(2),
            ),
            (
                "one group too many",
                repeat(9, 10)
                    .chain(repeat(5, HEAD - 9))
                    .chain(repeat(1, 3))
                    .collect(),
                Some(1),
            ),
            (
                "one group of room",
                repeat(9, 10)
                    .chain(repeat(5, HEAD - 11))
                    .chain(repeat(1, 3))
                    .collect(),
                Some(2),
            ),
            ("no head", repeat(2, HEAD + 1).collect(), Some(0)),
        ];
        for (what, sizes, named) in cases {
            let groups = groups(sizes);
            for firsts in [false, true] {
                let counts = GroupCounts::of(&groups, firsts, GO_ON).unwrap();
                assert_eq!(counts.firsts(), firsts);
                let mut want: BTreeMap<u32, Vec<Group>> = BTreeMap::new();
                for g in &groups {
                    want.entry(g.n).or_default().push(*g);
                }
                assert_eq!(counts.classes().len(), want.len(), "{what}");
                let mut whole = 0;
                for (i, (size, groups)) in want.iter().rev().enumerate() {
                    let class = SizeClass {
                        size: *size,
                        groups: groups.len() as u32,
                        first: groups.iter().map(Group::position).min().unwrap(),
                    };
                    assert_eq!(counts.classes()[i], class, "{what}");
                    if let Some(got) = counts.groups(i) {
                        let want: Vec<_> = groups.iter().map(|g| (g.key, g.first)).collect();
                        assert_eq!(got, want, "{what}");
                        assert_eq!(whole, i, "{what}: no gap");
                        whole += 1;
                    }
                }
                assert_eq!(whole, named.unwrap_or(want.len()), "{what}");
                assert!(counts.groups(want.len()).is_none());
                assert!(counts.head.len() <= HEAD_GROUPS);
                // Nothing is held that is not used.
                assert_eq!(counts.classes.capacity(), counts.classes.len());
                assert_eq!(counts.ends.capacity(), counts.ends.len());
                assert_eq!(counts.head.capacity(), counts.head.len());
            }
        }
    }

    /// Stopped at whichever time it asks, there is no summary; also when there
    /// is no group, which may mean that counting them was stopped.
    #[test]
    fn a_stopped_summary_is_none() {
        for n in [0, 1, 5000] {
            let groups = groups((0..n).map(|i| 1 + i % 3));
            let asked = Cell::new(0);
            let stop_at = |at: u32| {
                asked.set(0);
                GroupCounts::of(&groups, true, &|| {
                    asked.set(asked.get() + 1);
                    asked.get() == at
                })
            };
            assert!(stop_at(0).is_some());
            let polls = asked.get();
            assert_eq!(polls, 1 + 2 * groups.len().div_ceil(POLL) as u32);
            for at in 1..=polls {
                assert!(stop_at(at).is_none(), "{n} groups, stopped at {at}");
                assert_eq!(asked.get(), at);
            }
        }
    }

    /// The table is as long as the sizes need, and no longer than its bound.
    #[test]
    fn a_table_of_sizes_is_as_long_as_they_need() {
        let mut few = BySize::new(0u8);
        assert_eq!(few.table.capacity(), 0);
        for size in [1, 3, 2, 3] {
            *few.slot(size) += 1;
        }
        assert_eq!((few.table.len(), few.rest.len()), (4, 0));
        assert_eq!(
            [0, 1, 2, 3, 4, 1 << 20].map(|s| few.get(s)),
            [0, 1, 1, 2, 0, 0]
        );
        let mut many = BySize::new(7u8);
        let last = TABLE_SIZES as u32 - 1;
        for size in [last, last + 1, u32::MAX] {
            *many.slot(size) += 1;
        }
        assert_eq!((many.table.len(), many.rest.len()), (TABLE_SIZES, 2));
        assert_eq!(
            [0, last, last + 1, last + 2, u32::MAX].map(|s| many.get(s)),
            [7, 8, 8, 7, 8]
        );
    }
}
