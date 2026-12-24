//! How many groups of each size a predicate has.
//!
//! `?s <p> ?o GROUP BY ?o` has a group per object of `<p>`, `GROUP BY ?s` one
//! per subject; a group's size is the number of its triples. There may be a
//! million groups, but few different sizes: `k` of them need `k(k + 1) / 2`
//! triples. [`GroupCounts`] is the summary the query engine works with: the
//! groups by size, and the largest groups themselves.
//!
//! It is small, it depends on the triples of the predicate alone, and every
//! query that asks for counts per subject or object of the predicate begins
//! with it, whatever it then shows of them. So the stores that know when
//! their triples change keep it between queries: [`KeptGroups`], one type for
//! the in-memory store, the on-disk one and RocksDB.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::read_scope::{note_read_error, ReadScope};
use crate::model::id::{EntityLiteralId, PredId};
use crate::query::engine::FxBuildHasher;

/// What the triples of a group have in common (see
/// [`TripleSource::group_counts`](super::TripleSource::group_counts)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupSide {
    /// The subject: `GROUP BY ?s`.
    Subject,
    /// The object: `GROUP BY ?o`.
    Object,
}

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

/// The sizes of the groups of a predicate, and its largest groups (see
/// [`TripleSource::group_counts`](super::TripleSource::group_counts)).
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

    /// What keeping this takes: its lists, and the entry around them.
    fn bytes(&self) -> usize {
        let classes = self.classes.capacity() * size_of::<SizeClass>();
        let head = self.head.capacity() * size_of::<(u32, u32)>();
        classes + head + self.ends.capacity() * size_of::<u32>() + 256
    }
}

/// The most bytes the summaries of one [`KeptGroups`] may take together. The
/// largest one there can be (65,536 sizes) takes a sixth of it, one of a
/// million groups usually less than a fiftieth. It is a bound per copy of the
/// indexes: the clones of an in-memory store share one copy, but a server that
/// publishes a snapshot after each write has up to three (the published one,
/// the writer's and its spare), which share their summaries until the
/// predicates change. Each named graph is a store of its own; what a small one
/// keeps is bounded by its groups (12 bytes for one that is named, 16 for a
/// size), so it is less than its indexes.
const KEPT_GROUPS_BYTES: usize = 8 << 20;

/// The triples of the smallest predicate whose summary is kept: a smaller one
/// is counted in microseconds, and a database may have thousands of small
/// named graphs.
const KEPT_GROUPS_TRIPLES: u64 = 2048;

std::thread_local! {
    /// See [`keep_group_counts_from`].
    static KEPT_FROM: Cell<u64> = const { Cell::new(KEPT_GROUPS_TRIPLES) };
}

/// Keep the [`GroupCounts`] of predicates with `triples` triples or more, and
/// compute aggregates from them in stores with as many, in the queries this
/// thread evaluates; returns the bound before. A test hook: the stores of a
/// randomized test are too small for the default.
#[doc(hidden)]
pub fn keep_group_counts_from(triples: u64) -> u64 {
    KEPT_FROM.replace(triples)
}

/// How many triples make counted groups worth more than counting them again
/// ([`KEPT_GROUPS_TRIPLES`]).
#[inline]
pub(crate) fn worth_keeping() -> u64 {
    KEPT_FROM.get()
}

/// The summaries a store made for its queries, each valid as long as the
/// predicate's triples stay the same. A store that is told of every change
/// drops the predicate's ([`forget`](Self::forget)); one that only knows
/// *that* something changed names an epoch, which moves with every change, and
/// all of an older one go.
///
/// Bounded by [`KEPT_GROUPS_BYTES`]; the ones asked for longest ago make room
/// for a new one. The lock is held to look an entry up or to add one, never
/// while it is made: two queries that miss it both count. After a panic under
/// it nothing is kept any more.
#[derive(Default)]
pub(crate) struct KeptGroups(Mutex<Kept>);

#[derive(Default, Clone)]
struct Kept {
    /// The store's epoch the entries are of.
    epoch: u64,
    /// Per summary, when it was last asked for.
    entries: HashMap<(PredId, GroupSide), (Arc<GroupCounts>, u64)>,
    /// The bytes they are charged ([`GroupCounts::bytes`]).
    bytes: usize,
    /// How often one was asked for or added.
    clock: u64,
}

impl Kept {
    /// Drop what is not of `epoch`; `false` when that is over already.
    fn is_of(&mut self, epoch: u64) -> bool {
        if epoch > self.epoch {
            *self = Kept {
                epoch,
                ..Kept::default()
            };
        }
        epoch == self.epoch
    }

    fn remove(&mut self, key: &(PredId, GroupSide)) {
        if let Some((gone, _)) = self.entries.remove(key) {
            self.bytes -= gone.bytes();
        }
    }
}

impl KeptGroups {
    /// The summary of the groups `key` of a predicate with `triples` triples:
    /// the one kept, or what `make` gives, which is then kept — unless the
    /// predicate is small or a read failed. `epoch` is the store's now, before
    /// `make` reads anything; 0 in a store that calls
    /// [`forget`](Self::forget). With `firsts` the summary must know the
    /// smallest subjects: one that does not is made again, and replaced.
    pub(crate) fn kept_or_made(
        &self,
        epoch: u64,
        triples: u64,
        key: (PredId, GroupSide),
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        if triples < worth_keeping() {
            return make().map(Arc::new);
        }
        if let Some(kept) = self.get(epoch, key, firsts) {
            return Some(kept);
        }
        let scope = ReadScope::enter();
        let made = make();
        let failed = scope.take_error();
        drop(scope);
        // Reported even if there is no summary, which would hide it.
        if let Some(e) = failed {
            note_read_error(e);
            return made.map(Arc::new);
        }
        let made = Arc::new(made?);
        self.put(epoch, key, &made);
        Some(made)
    }

    fn get(&self, epoch: u64, key: (PredId, GroupSide), firsts: bool) -> Option<Arc<GroupCounts>> {
        let mut kept = self.0.lock().ok()?;
        if !kept.is_of(epoch) {
            return None;
        }
        kept.clock += 1;
        let now = kept.clock;
        let (counts, asked) = kept.entries.get_mut(&key)?;
        *asked = now;
        (counts.firsts || !firsts).then(|| Arc::clone(counts))
    }

    fn put(&self, epoch: u64, key: (PredId, GroupSide), counts: &Arc<GroupCounts>) {
        let Ok(mut kept) = self.0.lock() else {
            return;
        };
        if !kept.is_of(epoch) {
            return;
        }
        // Another query may have made it at the same time, and knows more.
        let better = |(old, _): &(Arc<GroupCounts>, u64)| old.firsts && !counts.firsts;
        let bytes = counts.bytes();
        if bytes > KEPT_GROUPS_BYTES || kept.entries.get(&key).is_some_and(better) {
            return;
        }
        kept.remove(&key);
        while kept.bytes + bytes > KEPT_GROUPS_BYTES {
            let oldest = kept.entries.iter().min_by_key(|(_, (_, asked))| *asked);
            let Some(oldest) = oldest.map(|(&key, _)| key) else {
                break;
            };
            kept.remove(&oldest);
        }
        kept.bytes += bytes;
        kept.clock += 1;
        let now = kept.clock;
        kept.entries.insert(key, (Arc::clone(counts), now));
    }

    /// The triples of `pred` change.
    pub(crate) fn forget(&mut self, pred: PredId) {
        if let Ok(kept) = self.0.get_mut() {
            if !kept.entries.is_empty() {
                kept.remove(&(pred, GroupSide::Subject));
                kept.remove(&(pred, GroupSide::Object));
            }
        }
    }

    /// How many summaries there are, and the bytes they are charged.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        self.0.lock().map_or((0, 0), |k| (k.entries.len(), k.bytes))
    }
}

impl Clone for KeptGroups {
    /// For a copy of the store: the same summaries, dropped by the changes of
    /// each on its own.
    fn clone(&self) -> KeptGroups {
        KeptGroups(Mutex::new(
            self.0.lock().map(|kept| kept.clone()).unwrap_or_default(),
        ))
    }
}

impl std::fmt::Debug for KeptGroups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kept = self.0.lock().map_or(0, |kept| kept.entries.len());
        f.debug_struct("KeptGroups").field("kept", &kept).finish()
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

    /// A summary of `sizes` different sizes, without a head.
    fn summary(sizes: u32, firsts: bool) -> Arc<GroupCounts> {
        let class = |size| SizeClass {
            size,
            groups: 1,
            first: 0,
        };
        Arc::new(GroupCounts {
            classes: (0..sizes).rev().map(class).collect(),
            firsts,
            ..GroupCounts::default()
        })
    }

    /// What is kept stays within its bound: the ones asked for longest ago go
    /// first, so two that are used in turn both stay whatever else comes; and
    /// after a panic under the lock nothing is kept, without another one.
    #[test]
    fn the_summaries_kept_are_bounded() {
        let mut kept = KeptGroups::default();
        let key = |p| (p, GroupSide::Object);
        let one = summary(1000, true);
        let room = (KEPT_GROUPS_BYTES / one.bytes()) as u32;
        assert!(room > 400);
        for p in 0..3 * room {
            kept.put(0, key(p), &one);
            let (held, bytes) = kept.held();
            assert_eq!(
                (held as u32, bytes),
                ((p + 1).min(room), held * one.bytes())
            );
            for used in [0, 1] {
                assert!(p < used || kept.get(0, key(used), true).is_some(), "{p}");
            }
            assert!(kept.get(0, key(p), true).is_some());
        }
        // The largest there can be drops some of them, not all.
        let largest = summary(1 << 16, true);
        kept.put(0, (7, GroupSide::Subject), &largest);
        assert!(kept.held().1 <= KEPT_GROUPS_BYTES && kept.held().0 > 300);
        assert!(kept.get(0, key(1), true).is_some());
        kept.forget(1);
        kept.forget(9_999_999);
        assert!(kept.get(0, key(1), true).is_none() && kept.get(0, key(0), true).is_some());
        kept.forget(7);
        assert_eq!(kept.held().1, kept.held().0 * one.bytes());
        // One too large for the bound is not kept, and drops nothing.
        let held = kept.held();
        kept.put(0, key(5), &summary(1 << 20, true));
        assert_eq!(kept.held(), held);

        let poisoned = Arc::new(kept);
        let other = Arc::clone(&poisoned);
        let _ = std::thread::spawn(move || {
            let _held = other.0.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert!(poisoned.get(0, key(0), false).is_none());
        poisoned.put(0, key(0), &one);
        assert!(poisoned.get(0, key(0), false).is_none());
        assert_eq!(KeptGroups::clone(&poisoned).held(), (0, 0));
    }

    /// A summary is given for its own epoch only, and one that knows the
    /// smallest subjects is not replaced by one that does not.
    #[test]
    fn a_summary_is_kept_for_its_epoch() {
        let kept = KeptGroups::default();
        let key = (3, GroupSide::Object);
        let [with, without] = [true, false].map(|firsts| summary(4, firsts));
        let get = |epoch, firsts| kept.get(epoch, key, firsts).map(|c| c.firsts());
        kept.put(5, key, &without);
        assert_eq!((get(5, false), get(5, true)), (Some(false), None));
        kept.put(5, key, &with);
        assert_eq!((get(5, false), get(5, true)), (Some(true), Some(true)));
        kept.put(5, key, &without);
        assert_eq!(get(5, true), Some(true));
        // One of an epoch that is over comes too late.
        kept.put(4, key, &with);
        assert_eq!((get(4, false), get(5, false)), (None, Some(true)));
        assert_eq!((get(6, false), get(5, false)), (None, None));
        kept.put(5, key, &with);
        assert_eq!(kept.held(), (0, 0));
    }

    /// Not every summary is kept: not a small predicate's, nor one that was
    /// stopped or made while a read failed; and the error is passed on, also
    /// when there is no summary.
    #[test]
    fn only_whole_summaries_of_long_predicates_are_kept() {
        let kept = KeptGroups::default();
        let scope = ReadScope::enter();
        // Whether it was made, and given.
        let ask = |triples, made: Option<u32>, error: Option<&str>| {
            let mut asked = false;
            let mut make = || {
                asked = true;
                if let Some(e) = error {
                    note_read_error(e);
                }
                made.map(|n| Arc::into_inner(summary(n, true)).unwrap())
            };
            let got = kept.kept_or_made(1, triples, (3, GroupSide::Subject), false, &mut make);
            (asked, got.map(|c| c.classes().len() as u32))
        };
        let long = KEPT_GROUPS_TRIPLES;
        for _ in 0..2 {
            assert_eq!(ask(long - 1, Some(3), None), (true, Some(3)));
            assert_eq!(ask(long, None, None), (true, None));
        }
        assert_eq!(scope.take_error(), None);
        for made in [Some(2), None] {
            assert_eq!(ask(long, made, Some("no such page")), (true, made));
            assert_eq!(scope.take_error().as_deref(), Some("no such page"));
        }
        assert_eq!(ask(long, Some(4), None), (true, Some(4)));
        assert_eq!(ask(long, Some(5), None), (false, Some(4)));
        let before = keep_group_counts_from(long + 1);
        assert_eq!(ask(long, Some(5), None), (true, Some(5)));
        assert_eq!(keep_group_counts_from(before), long + 1);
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
