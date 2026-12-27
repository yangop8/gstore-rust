//! The long lists of a store that has to read them — a predicate's pairs,
//! subjects or objects, a class's members, the sets of entities made of them —
//! kept in memory while the store does not change, and the
//! [accounts](super::list_account) that decide when a reader who could do
//! without a predicate's pair list reads it.
//!
//! The on-disk store ([`DiskTriples`](crate::kvstore::DiskTriples)) and the
//! RocksDB one have a [`KeptLists`] each. They say with every question which
//! *epoch* the store is in, a number that moves with every change of its
//! contents. A list is kept under the epoch read *before* the list was, so one
//! that a change overtook is never lent, and the first question of a later
//! epoch empties the cache.
//!
//! # Lists made in pieces
//!
//! Where every reader of a pair list can do without it for less than what is
//! left of its price, none of them ever reads it, though all of them together
//! have spent more; and the one that did would take many times as long as the
//! others. The on-disk store has its lists made by all of them instead
//! ([`KeptLists::in_pieces`]). Once they have spent the whole price of a list on
//! doing without it, each reader that does so again, of this list or any other,
//! makes a [`Piece`] of it in return: for a quarter to two fifths of the time
//! that it spends itself, however much that is, a few milliseconds at once. So
//! no run takes much longer than the ones before, no other thread is needed, and
//! a store that is not read does nothing. The list is there when they have spent
//! about two and a half times its price more. Until then it costs its full price
//! again, for one that would rather read it than do without it: that one
//! [finishes](KeptLists::finish) what the others have begun.
//!
//! A store makes one list at a time, of its committed triples. It is dropped
//! when the store changes; nothing of it is seen by anybody before it is
//! finished and let in as a list that was read.
//!
//! # What a walk by object leaves
//!
//! A reader that goes through a predicate in the order of its objects
//! ([`TripleSource::by_object`](super::TripleSource::by_object)) reads its triples
//! in the order of a list, which nobody has to sort or to pay for: it may leave
//! here what it came past ([`KeptLists::gather`]), a [`ByObjectRun`], and the next
//! one goes through that in memory. It is let in like any list, by use.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use crate::model::id::{EntityLiteralId, PredId, INVALID_PRED_ID};
use crate::signature::Signature;

use super::list_account::{ListAccounts, PairList, Walk};
use super::list_making::{Making, ReadPairs};
use super::read_scope::noting_failure;
use super::LentIds;

/// Lists with at least this many entries are kept: a shorter one is read in
/// the time of a few look-ups.
pub(crate) const LIST_CACHE_MIN_LEN: usize = 2048;

/// The byte budget of the lists of one store (charged 4 or 8 bytes an entry,
/// and [`LIST_ENTRY_OVERHEAD`] a list).
pub(crate) const LIST_CACHE_BYTES: usize = 64 << 20;

/// The byte budget of the sets of entities, beside that of the lists: a query
/// whose lists just fit must not read one of them again each time for the
/// sake of the sets it also uses. (What the sets leave of it can hold one list
/// more, a [`Guest`].)
pub(crate) const SET_CACHE_BYTES: usize = 16 << 20;

/// Bytes charged per kept list on top of its entries: its key, twice, and
/// its place in the map.
pub(crate) const LIST_ENTRY_OVERHEAD: usize = 512;

/// How often what a reader spends on doing without a list counts, against what
/// reading it costs. The look-ups and walks that a reader weighs against a list
/// are priced low, so that it reads one only where that is sure to be cheaper:
/// measured, they take 1.3 to 4 times as long as pairs of a list do that cost as
/// much, both on the on-disk store and on RocksDB.
pub(crate) const LOOKUP_WEIGHT: u64 = 2;

/// The part of its price, one in so many, that a list costs its readers even
/// when it is paid for: one that spends less without it leaves reading it to the
/// others. So a query that takes a millisecond does not take a second once
/// because of what others have spent.
pub(crate) const LEAST_PART: u64 = 32;

/// How many [steps](super::list_making) of a list its readers make for each pair
/// that they could have had read for what they spend on doing without one. A pair
/// takes ten until its list is made: three to read it, three for each of the two
/// passes that sort it as a rule, and one for the memory of those.
///
/// (Measured, a look-up that is taken to cost 512 takes 0.9 microseconds and
/// more, with what is done with its answer, and the 102 steps for it 0.3 to 0.5.
/// With twice as much, runs that were nothing but look-ups took twice as long.)
const STEPS_PER_PAIR: u64 = 4;

/// The fewest steps that a reader makes, and the most that it makes at once. For
/// fewer it does not pay to look for the place where the last one ended: what is
/// owed is carried over. The most take 3 to 6 milliseconds: then it looks whether
/// it is cancelled, or another one waits for the list.
const LEAST_PIECE: u64 = 1 << 12;
const MOST_PIECE: usize = 1 << 20;

/// The part of the lists' budget, one in so many, that a pair list may take
/// which is read for its subjects ([`KeptLists::takes_pairs`]).
const PART_FOR_SUBJECTS: usize = 8;

/// How many triples a walk by object goes through in the time that it takes to
/// read a pair, or an id, of a list; or somewhat fewer.
const WALKED_PER_READ: usize = 4;

/// The most memory that a list may take while it is made in pieces.
const MOST_MAKING: usize = 64 << 20;

/// Which long list an entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ListKey {
    SByPo(PredId, EntityLiteralId),
    PsByO(EntityLiteralId),
    SoByP(PredId),
    /// The same by object, or a part of them ([`ByObjectRun`]).
    OsByP(PredId),
    SubsByP(PredId),
    ObjsByP(PredId),
    /// The entities with these predicate bits
    /// ([`TripleSource::listed_entities`](super::TripleSource::listed_entities)).
    Entities(Signature),
}

/// A kept list.
#[derive(Clone)]
pub(crate) enum CachedList {
    Ids(Arc<Vec<u32>>),
    Pairs(Arc<Vec<(u32, u32)>>),
    Run(Arc<ByObjectRun>),
}

/// The triples of a predicate from one on to another, in the order of their
/// objects: what a walk that reads them so has come past.
pub(crate) struct ByObjectRun {
    /// `(object, subject)`, ascending: all that the predicate has from `from` on
    /// up to the last one here, or, if they are `to_end`, all from there on.
    pub(crate) pairs: Vec<(u32, u32)>,
    pub(crate) from: (u32, u32),
    pub(crate) to_end: bool,
}

impl ByObjectRun {
    /// Whether the first triple from `from` on, or that there is none, is known
    /// here.
    pub(crate) fn covers(&self, from: (u32, u32)) -> bool {
        self.from <= from && (self.to_end || self.pairs.last().is_some_and(|&last| from <= last))
    }

    /// Whether what `other` has of the same predicate is here, too.
    fn has_all_of(&self, other: &ByObjectRun) -> bool {
        self.from <= other.from
            && (self.to_end || !other.to_end && self.pairs.last() >= other.pairs.last())
    }
}

impl CachedList {
    fn bytes(&self) -> usize {
        LIST_ENTRY_OVERHEAD
            + match self {
                CachedList::Ids(v) => v.capacity() * 4,
                CachedList::Pairs(v) => v.capacity() * 8,
                CachedList::Run(v) => v.pairs.capacity() * 8,
            }
    }
}

/// What a list is made of: ids, or pairs of them.
pub(crate) trait Entry: Copy {
    fn cached(list: Arc<Vec<Self>>) -> CachedList;
    fn lent(list: CachedList) -> Option<Arc<Vec<Self>>>;
}

impl Entry for u32 {
    fn cached(list: Arc<Vec<u32>>) -> CachedList {
        CachedList::Ids(list)
    }
    fn lent(list: CachedList) -> Option<Arc<Vec<u32>>> {
        match list {
            CachedList::Ids(list) => Some(list),
            CachedList::Pairs(_) | CachedList::Run(_) => None,
        }
    }
}

impl Entry for (u32, u32) {
    fn cached(list: Arc<Vec<(u32, u32)>>) -> CachedList {
        CachedList::Pairs(list)
    }
    fn lent(list: CachedList) -> Option<Arc<Vec<(u32, u32)>>> {
        match list {
            CachedList::Pairs(list) => Some(list),
            CachedList::Ids(_) | CachedList::Run(_) => None,
        }
    }
}

/// A list the cache lends, or one just read that it does not have.
pub(crate) enum Listed<T> {
    Cached(Arc<Vec<T>>),
    Read(Vec<T>),
}

impl<T: Copy> Listed<T> {
    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Listed::Cached(list) => list,
            Listed::Read(list) => list,
        }
    }

    pub(crate) fn into_vec(self) -> Vec<T> {
        match self {
            Listed::Cached(list) => list.to_vec(),
            Listed::Read(list) => list,
        }
    }
}

impl From<Listed<EntityLiteralId>> for LentIds {
    fn from(list: Listed<EntityLiteralId>) -> LentIds {
        match list {
            Listed::Cached(list) => list.into(),
            Listed::Read(list) => list.into(),
        }
    }
}

/// The work counters of a store's kept lists: for tests and measurements, not
/// an API.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeptListCounts {
    /// Long lists read by one reader, because they were not held; of those of a
    /// full scan and of merges with a transaction's changes nothing is known.
    pub read: u64,
    /// How often a walk by object has left here what it had read.
    pub gathered: u64,
    /// Lists and sets that came to stay, since the store was opened.
    pub kept: u64,
    /// Lists and sets held now, and the bytes they are charged.
    pub held: usize,
    pub bytes: usize,
    /// Pair lists that are being made in pieces now (one at most), and the most
    /// memory they take.
    pub making: usize,
    pub making_bytes: usize,
    /// The pieces that were made, and the steps of work done on such lists: a
    /// pair takes ten until its list is there, as a rule.
    pub pieces: u64,
    pub steps: u64,
    /// The lists that were made so to the end; those given up before, as the
    /// store changed or somebody read the list in the meantime; and those that
    /// could not be made, by an error.
    pub made: u64,
    pub given_up: u64,
    pub failed: u64,
}

/// Whether the list of `key` is what a [walk by object](ByObjectRun) leaves.
fn is_run(key: ListKey) -> bool {
    matches!(key, ListKey::OsByP(_))
}

/// How many lists that are not here a [`Shelf`] remembers at most.
const MOST_WANTED: usize = 4096;

/// A list on a [`Shelf`].
struct Held {
    list: CachedList,
    /// When it was last asked for: its place in [`Shelf::order`].
    asked: u64,
    /// How often it was asked for since it came.
    uses: u32,
    /// What each of its readers spent before they had paid for it; 0 for one
    /// that was read for its price.
    rent: u64,
    price: u64,
}

impl Held {
    /// Whether it has spared its readers so far what it cost them, also if the
    /// look-ups they would have made are priced right and not low. The one that
    /// read it is one of them.
    fn has_paid_off(&self) -> bool {
        let readers = u64::from(self.uses) + 1;
        let spared = readers.saturating_mul(self.rent) / LOOKUP_WEIGHT;
        spared >= self.price
    }
}

/// What a [`Shelf`] knows of a list that was asked for and is not here.
#[derive(Clone, Copy)]
struct Wanted {
    /// What of that which its readers have spent on reading it or on doing
    /// without it, since it was last here or bought, counts as paid for it.
    paid: u64,
    /// From when on they have spent half of what is [needed](Shelf::needed), or
    /// more: a list nobody has asked for since is worth less than this one.
    since: u64,
    /// What that was before the last one of them paid, if it was anything. A
    /// list that is made is so after that; and if the last one paid much, then
    /// every list here was asked for before, also those that are in use.
    was_since: u64,
    /// A later time, and what they had [spent](Self::spent) until then. It is
    /// the next `since`, once they have spent as much again.
    mark: (u64, u64),
    /// How many of them there were since the store changed, and what they have
    /// spent together.
    readers: u32,
    spent: u64,
    /// What they have really spent on doing without it: as it is, with no
    /// [`LOOKUP_WEIGHT`], and without what it cost to read it.
    rent: u64,
    /// The last one was told that it has a place, for less than the price of
    /// reading it, and has not paid anything since.
    offered: bool,
    /// Whether it had a place when that was last looked for, and until when that
    /// will do for an answer: to look through many lists each time a reader
    /// wants to know the price could take longer than what that reader does.
    place: (bool, u64),
}

/// The most that [`Shelf::vain`] counts.
const MOST_VAIN: u32 = 2;

/// Lists that share a budget, let in *by use*. While there is room every list
/// is. After that one is let in only in the place of lists that nobody has
/// asked for since it was itself last read — or since its readers spent half as
/// much on doing without it; or of what a [walk](ByObjectRun) has left, at no
/// cost, and none has come to yet — and else read, used and dropped: that several
/// queries in turn, whose lists do not fit in together, push out each other's,
/// and read all of them each time, is what a cache that lets in every list
/// does. So the ones that came first stay for as long as they are used, and
/// what is used no more makes room for a list the second time that one is asked
/// for.
///
/// Two lists of which each is asked for twice in a row could still push each
/// other out all the time, and a query could buy a list in the place of one
/// that it uses itself; or the store changes each time before a list has been
/// of use that its readers have paid for. A list that was here, or was read, in
/// vain — for fewer than two others than the one that let it in, or for less than
/// its readers had [paid](Held::has_paid_off) — costs three times as much the next
/// time, and nine times if that was in vain, too: so in the long run such lists
/// add a ninth to what is spent anyway.
struct Shelf {
    budget: usize,
    bytes: usize,
    /// Counts the times a list was asked for.
    clock: u64,
    /// The keys by when that last was; the first is the next to go.
    order: BTreeMap<u64, ListKey>,
    /// The places in `order` of what walks have left and none has come to yet
    /// (see [`to_go`](Self::to_go)).
    unused: BTreeSet<u64>,
    lists: HashMap<ListKey, Held>,
    wanted: HashMap<ListKey, Wanted>,
    /// How often in a row a list was let in, or read to be, in vain: where it
    /// was. Kept when the store changes.
    vain: HashMap<ListKey, u32>,
}

impl Shelf {
    fn new(budget: usize) -> Shelf {
        Shelf {
            budget,
            bytes: 0,
            clock: 0,
            order: BTreeMap::new(),
            unused: BTreeSet::new(),
            lists: HashMap::new(),
            wanted: HashMap::new(),
            vain: HashMap::new(),
        }
    }

    /// What the readers of the list of `key`, which costs `price`, have to spend
    /// for it to be let in where others have to go, the last read of it
    /// included.
    fn needed(&self, key: ListKey, price: u64) -> u64 {
        let vain = self.vain.get(&key).map_or(0, |&n| n);
        price.saturating_mul(3u64.pow(vain))
    }

    /// The list of `key` has been here, or was read, to some use or `in_vain`.
    fn learn(&mut self, key: ListKey, in_vain: bool) {
        if !in_vain {
            self.vain.remove(&key);
        } else if self.vain.len() < MOST_WANTED || self.vain.contains_key(&key) {
            let n = self.vain.entry(key).or_insert(0);
            *n = MOST_VAIN.min(*n + 1);
        }
    }

    fn get(&mut self, key: ListKey) -> Option<CachedList> {
        let held = self.lists.get_mut(&key)?;
        self.order.remove(&held.asked);
        self.unused.remove(&held.asked);
        self.clock += 1;
        held.asked = self.clock;
        held.uses = held.uses.saturating_add(1);
        self.order.insert(self.clock, key);
        Some(held.list.clone())
    }

    /// Whether `bytes` more fit in once the lists go that [may](Self::to_go) for
    /// the one of `key`; and how many lists it took to see that.
    fn has_place(&self, key: ListKey, bytes: usize) -> (bool, u64) {
        self.place_since(self.since(key, false), key, bytes)
    }

    /// The same for one that is made, not read: whether it [had a
    /// place](Wanted::was_since) when its last reader came.
    fn had_place(&self, key: ListKey, bytes: usize) -> bool {
        self.place_since(self.since(key, true), key, bytes).0
    }

    /// The time from when on what was asked for is worth more than the list of
    /// `key`, which is read or `made`: from the start, if that never was.
    fn since(&self, key: ListKey, made: bool) -> u64 {
        let wanted = self.wanted.get(&key);
        wanted.map_or(0, |w| if made { w.was_since } else { w.since })
    }

    fn place_since(&self, since: u64, key: ListKey, bytes: usize) -> (bool, u64) {
        if bytes > self.budget {
            return (false, 0);
        }
        let mut lacking = (self.bytes + bytes).saturating_sub(self.budget);
        let mut looked = 0;
        for asked in self.to_go(since, key, bytes) {
            if lacking == 0 {
                break;
            }
            looked += 1;
            lacking = lacking.saturating_sub(self.bytes_of(asked));
        }
        (lacking == 0, looked)
    }

    /// The places in the order of the lists that may go for the one of `key`, of so
    /// many `bytes`, one after the other: those that nobody has asked for since
    /// then; and what a walk has left later than that, if none has come to it yet.
    /// But this not for what the next walk leaves, nor for a short list: a walk
    /// goes through [`WALKED_PER_READ`] triples in the time a pair of a list takes.
    fn to_go(&self, since: u64, key: ListKey, bytes: usize) -> impl Iterator<Item = u64> + '_ {
        let long = bytes.saturating_mul(WALKED_PER_READ);
        let unused = self.unused.range(since..).copied();
        let unused = unused.filter(move |&asked| !is_run(key) && self.bytes_of(asked) <= long);
        let old = self.order.range(..since).map(|(&asked, _)| asked);
        old.chain(unused)
    }

    /// What the list takes that has this place in the order.
    fn bytes_of(&self, asked: u64) -> usize {
        let held = self.order.get(&asked).and_then(|key| self.lists.get(key));
        held.map_or(0, |held| held.list.bytes())
    }

    /// What the readers of the list of `key`, which costs `price`, still have
    /// to spend before it is read and let in, given that it has a place, and if
    /// that is not more than the price. Reading it, too, counts, for the price.
    fn due(&self, key: ListKey, price: u64) -> Option<u64> {
        let paid = self.wanted.get(&key).map_or(0, |w| w.paid);
        let due = self.needed(key, price).saturating_sub(paid);
        (due <= price).then_some(due)
    }

    /// Whether the readers of the list of `key`, which costs `price`, have spent
    /// all that is needed for it on doing without it. Where a list can be made
    /// in pieces, they make it from then on.
    fn is_to_be_made(&self, key: ListKey, price: u64) -> bool {
        let rent = self.wanted.get(&key).map_or(0, |w| w.rent);
        rent >= self.needed(key, price)
    }

    /// What is still [due](Self::due) for the list of `key`, of so many `bytes`,
    /// for a reader that may read it for that; but never less than a
    /// [part](LEAST_PART) of its `price`. `None` where it would not be let in.
    ///
    /// One that [is to be made](Self::is_to_be_made) `in_pieces` costs all of
    /// its price again: those who can do without it for less do so, and make it,
    /// and none of them has to take long over it at once.
    fn offer(&mut self, key: ListKey, bytes: usize, price: u64, in_pieces: bool) -> Option<u64> {
        let clock = self.clock;
        let place = match self.wanted.get(&key).map(|w| w.place) {
            Some((place, until)) if clock < until => place,
            _ => {
                let (place, looked) = self.has_place(key, bytes);
                if let Some(wanted) = self.wanted.get_mut(&key) {
                    wanted.place = (place, clock + looked / 16);
                }
                place
            }
        };
        let due = self.due(key, price).filter(|_| place);
        let due = due.map(|due| match in_pieces && self.is_to_be_made(key, price) {
            true => price,
            false => due.max(price / LEAST_PART),
        });
        if let Some(wanted) = self.wanted.get_mut(&key) {
            wanted.offered = due.is_some_and(|due| due < price);
        }
        due
    }

    /// Whether the list of `key`, of so many `bytes`, is let in if it is read
    /// now, at a cost of `price`, or was `made` in pieces for it.
    fn lets_in(&self, key: ListKey, bytes: usize, price: u64, made: bool) -> bool {
        self.bytes + bytes <= self.budget
            || (self.due(key, price).is_some()
                && match made {
                    true => self.had_place(key, bytes),
                    false => self.has_place(key, bytes).0,
                })
    }

    /// `list`, which is not here, was read at a cost of `price`, or `made` in
    /// pieces for it. Whether it was let in.
    fn put(&mut self, key: ListKey, list: CachedList, price: u64, made: bool) -> bool {
        let bytes = list.bytes();
        let is_let_in = self.lets_in(key, bytes, price, made);
        if !is_let_in {
            if made || self.wanted.get(&key).is_some_and(|w| w.offered) {
                // It had a place, and its reader used what was in that.
                self.learn(key, true);
                let clock = self.clock;
                let wanted = self.wanted_mut(key);
                (wanted.paid, wanted.mark) = (0, (clock, wanted.spent));
                wanted.rent = 0;
            }
            self.pay(key, bytes, price, price, 0);
            return false;
        }
        let since = self.since(key, made);
        while self.bytes + bytes > self.budget {
            let Some(next) = self.to_go(since, key, bytes).next() else {
                break;
            };
            self.unused.remove(&next);
            if let Some(old) = self.order.remove(&next) {
                self.push_out(old);
            }
        }
        // Its readers have bought it if they had paid for a part before, be it
        // that the last one did, too: it may have tried to do without it.
        let is_bought = made || self.due(key, price).is_some_and(|due| due < price);
        let wanted = self.wanted.remove(&key);
        self.clock += 1;
        self.bytes += bytes;
        self.order.insert(self.clock, key);
        if is_run(key) {
            self.unused.insert(self.clock);
        }
        let held = Held {
            list,
            asked: self.clock,
            uses: 0,
            rent: wanted
                .filter(|_| is_bought)
                .map_or(0, |w| w.spent / u64::from(w.readers.max(1))),
            price,
        };
        self.lists.insert(key, held);
        true
    }

    /// `list` in the place of the one of `key`, which is here and shorter, if
    /// there is room for it: whether there is.
    fn replace(&mut self, key: ListKey, list: CachedList) -> bool {
        let Some(held) = self.lists.get_mut(&key) else {
            return false;
        };
        let bytes = self.bytes - held.list.bytes() + list.bytes();
        if bytes > self.budget {
            return false;
        }
        (self.bytes, held.list) = (bytes, list);
        true
    }

    /// The readers of the list of `key`, which would cost `price`, have spent
    /// so much more: on doing without it, or reading it though it was not let
    /// in. That pays for the list, but for the last `left` of what is
    /// [needed](Self::needed).
    fn pay(&mut self, key: ListKey, bytes: usize, spent: u64, price: u64, left: u64) {
        if bytes > self.budget || self.lists.contains_key(&key) {
            return;
        }
        self.clock += 1;
        let now = self.clock;
        let needed = self.needed(key, price);
        let half = needed / 2;
        let was_since = self.wanted.get(&key).map_or(0, |w| w.since);
        let wanted = self.wanted_mut(key);
        wanted.offered = false;
        wanted.was_since = was_since;
        wanted.readers = wanted.readers.saturating_add(1);
        let paid = wanted.paid.saturating_add(spent);
        wanted.paid = wanted.paid.max(paid.min(needed.saturating_sub(left)));
        let before = wanted.spent;
        wanted.spent = before.saturating_add(spent);
        if wanted.spent - wanted.mark.1 >= half {
            let since = if spent >= half { now } else { wanted.mark.0 };
            (wanted.since, wanted.mark) = (since, (now, before));
            wanted.place.1 = 0;
        }
    }

    /// The readers of the list of `key` have spent so much on doing without it.
    fn pay_rent(&mut self, key: ListKey, cost: u64) {
        if let Some(wanted) = self.wanted.get_mut(&key) {
            wanted.rent = wanted.rent.saturating_add(cost);
        }
    }

    /// The list of `key` could not be made.
    fn give_up(&mut self, key: ListKey) {
        self.learn(key, true);
        if let Some(wanted) = self.wanted.get_mut(&key) {
            wanted.rent = 0;
        }
    }

    /// What is known of the list of `key`; wanted from now on, if nothing is.
    fn wanted_mut(&mut self, key: ListKey) -> &mut Wanted {
        if self.wanted.len() >= MOST_WANTED && !self.wanted.contains_key(&key) {
            // Half of them go at once: a long list may push out thousands of
            // short ones, and each of those is wanted from then on.
            let mut since: Vec<u64> = self.wanted.values().map(|w| w.since).collect();
            let (_, &mut middle, _) = since.select_nth_unstable(MOST_WANTED / 2);
            self.wanted.retain(|_, w| w.since > middle);
        }
        self.wanted.entry(key).or_insert(Wanted {
            paid: 0,
            since: self.clock,
            was_since: 0,
            mark: (self.clock, 0),
            readers: 0,
            spent: 0,
            rent: 0,
            offered: false,
            place: (false, 0),
        })
    }

    /// Drop the list of `key`, whose place is gone from the order.
    fn push_out(&mut self, key: ListKey) {
        if let Some(old) = self.lists.remove(&key) {
            self.bytes -= old.list.bytes();
            let wanted = self.wanted_mut(key);
            (wanted.since, wanted.mark) = (old.asked, (old.asked, 0));
            wanted.place.1 = 0;
            let is_bought = old.rent > 0;
            self.learn(key, old.uses < 2 || (is_bought && !old.has_paid_off()));
        }
    }

    /// The store has changed: nothing here is of any use any more. What was
    /// bought for more than it has spared its readers has to wait longer, and so
    /// has what a walk has left and no other one has used.
    fn clear(&mut self) {
        let lists = std::mem::take(&mut self.lists);
        for (key, old) in lists {
            if is_run(key) {
                self.learn(key, old.uses == 0);
            } else if old.rent > 0 {
                self.learn(key, !old.has_paid_off());
            }
        }
        self.wanted.clear();
        self.order.clear();
        self.unused.clear();
        self.bytes = 0;
    }
}

/// The long lists of a store, read once and kept until it changes (see the
/// [module docs](self)). Lists shorter than [`LIST_CACHE_MIN_LEN`] never are.
/// An answer from the cache is the very list the read gave, so results and
/// their order do not change.
///
/// Bounded by [`LIST_CACHE_BYTES`] for the lists and [`SET_CACHE_BYTES`] for
/// the sets; which of them stay, says [`Shelf`]. (Not the ones that are the
/// dearest to read again: once a set is kept, the dear lists it was made of
/// are out of use, and would hold their places against the pair lists its
/// query goes on to read.) Where both leave room, the last list read that was
/// not let in is their [`Guest`].
struct ListCache {
    epoch: u64,
    lists: Shelf,
    sets: Shelf,
    guest: Option<Guest>,
    accounts: ListAccounts,
    making: Option<Unfinished>,
    /// The predicates whose triples walks are gathering now, and what each of
    /// them may take.
    gathering: Vec<(PredId, usize)>,
    /// See [`KeptLists::counts`].
    read: u64,
    gathered: u64,
    kept: u64,
    pieces: u64,
    steps: u64,
    made: u64,
    given_up: u64,
    failed: u64,
}

/// A pair list that its readers, and those of others, make in pieces. All there
/// is of it is memory: nobody works on it but in the call that has a [`Piece`].
struct Unfinished {
    pred: PredId,
    /// `None` inside: it is made, or cannot be. (See [`KeptLists`] for the order
    /// of the locks.)
    list: Arc<Mutex<Option<Making>>>,
    /// The most memory it takes.
    bytes: usize,
    /// The steps that its readers owe it: too few for a piece so far.
    owed: u64,
    /// One of them needs it now, and makes the rest of it.
    is_awaited: bool,
}

/// A piece of the pair list of `pred` that a reader makes in return for doing
/// without one ([`KeptLists::make`]): `steps` of it, at most [`MOST_PIECE`] at
/// once.
#[must_use]
pub(crate) struct Piece {
    pub(crate) pred: PredId,
    list: Arc<Mutex<Option<Making>>>,
    steps: usize,
}

/// The right to gather the triples of a predicate by object, which are let in if
/// they come soon ([`KeptLists::gather`]): one walk at a time has it, and what
/// all of them may gather counts like what is held already.
pub(crate) struct Gathering<'a> {
    lists: &'a KeptLists,
    epoch: u64,
    pred: PredId,
}

impl Gathering<'_> {
    /// Keep `run`, in the place of what was kept of the predicate if that is
    /// shorter. Whether all of it is kept now.
    pub(crate) fn keep(self, mut run: ByObjectRun) -> bool {
        run.pairs.shrink_to_fit();
        let price = (run.pairs.len() as u64).saturating_mul(self.lists.per_pair);
        // (`self`, and with it the room it has, goes after the lock.)
        let mut cache = self.lists.cache();
        cache.is_of(self.epoch) && cache.keep_run(self.pred, Arc::new(run), price)
    }

    /// The walk has found that it does not need most of the triples on its way, and
    /// goes on without them. The next one like it would find the same: some of them
    /// have to come by before one tries it again.
    pub(crate) fn give_up(self) {
        let mut cache = self.lists.cache();
        if cache.is_of(self.epoch) {
            cache.lists.learn(ListKey::OsByP(self.pred), true);
        }
    }
}

impl Drop for Gathering<'_> {
    fn drop(&mut self) {
        self.lists.cache().stop_gathering(self.pred);
    }
}

/// The last list that was read and not [let in](Shelf), or asked for again
/// since. It takes nobody's place, but goes when another one comes, or when the
/// lists and sets leave it no room in what both may hold together: queries that
/// ask for a list a few times in a row, and then for the next one, would else
/// read each of them every time that does not come to stay.
struct Guest {
    key: ListKey,
    list: CachedList,
    price: u64,
}

impl ListCache {
    /// With `budget` bytes for the lists, and no more for the sets.
    fn new(budget: usize) -> ListCache {
        ListCache {
            epoch: 0,
            lists: Shelf::new(budget),
            sets: Shelf::new(SET_CACHE_BYTES.min(budget)),
            guest: None,
            accounts: ListAccounts::default(),
            making: None,
            gathering: Vec::new(),
            read: 0,
            gathered: 0,
            kept: 0,
            pieces: 0,
            steps: 0,
            made: 0,
            given_up: 0,
            failed: 0,
        }
    }

    /// Whether `epoch`, which a reader has read from the store, is that of the
    /// cache: a cache of an older one is emptied, but not for a reader that is
    /// behind.
    fn is_of(&mut self, epoch: u64) -> bool {
        if self.epoch < epoch {
            self.epoch = epoch;
            if let Some(unfinished) = self.making.take() {
                self.given_up += 1;
                self.lists.learn(ListKey::SoByP(unfinished.pred), true);
            }
            self.lists.clear();
            self.sets.clear();
            self.guest = None;
        }
        self.epoch == epoch
    }

    /// Where the list of `key` is kept.
    fn shelf(&mut self, key: &ListKey) -> &mut Shelf {
        match key {
            ListKey::Entities(_) => &mut self.sets,
            _ => &mut self.lists,
        }
    }

    /// Whether the list of `key` is here, be it as a guest.
    fn holds(&mut self, key: ListKey) -> bool {
        self.shelf(&key).lists.contains_key(&key)
            || self.guest.as_ref().is_some_and(|guest| guest.key == key)
    }

    /// The list of `key` if it is here, for a reader that uses it now. A guest
    /// may come to stay.
    fn get(&mut self, key: ListKey) -> Option<CachedList> {
        if let Some(list) = self.shelf(&key).get(key) {
            return Some(list);
        }
        let guest = self.guest.take_if(|guest| guest.key == key)?;
        self.put(key, guest.list.clone(), guest.price, false);
        Some(guest.list)
    }

    /// Keep `list`, which was just read at a cost of `price`, or `made` in
    /// pieces.
    fn read(&mut self, epoch: u64, key: ListKey, list: CachedList, price: u64, made: bool) {
        if let (CachedList::Pairs(pairs), ListKey::SoByP(pred)) = (&list, key) {
            let first = pairs.first().map_or(0, |x| x.0);
            self.accounts.read(epoch, pred, first);
        }
        if !self.holds(key) {
            // (Else another reader has read it at the same time.)
            self.put(key, list, price, made);
        }
        let is_it = |unfinished: &mut Unfinished| ListKey::SoByP(unfinished.pred) == key;
        if self.holds(key) && self.making.take_if(is_it).is_some() {
            self.given_up += 1;
        }
    }

    /// Keep `list`, which is not here and cost `price` when it was read or
    /// `made`: on its shelf if it is let in, else as a guest if there is room.
    fn put(&mut self, key: ListKey, list: CachedList, price: u64, made: bool) {
        let is_let_in = self.shelf(&key).put(key, list.clone(), price, made);
        self.kept += u64::from(is_let_in);
        if !is_let_in && !matches!(key, ListKey::Entities(_)) {
            self.guest = Some(Guest { key, list, price });
        }
        self.keep_to_room();
    }

    /// The guest goes where the lists and the sets leave no room for it.
    fn keep_to_room(&mut self) {
        let room = self.lists.budget + self.sets.budget;
        let left = room - (self.lists.bytes + self.sets.bytes);
        self.guest.take_if(|guest| guest.list.bytes() > left);
    }

    /// The readers of `list` have spent `cost` on doing without it: that counts
    /// [`LOOKUP_WEIGHT`] times, and pays for it but for the last `left`.
    fn spend(&mut self, list: &PairList, cost: u64, left: u64) {
        if let Some(bytes) = kept_bytes(list.pred, list.pairs) {
            let (key, weighed) = (
                ListKey::SoByP(list.pred),
                cost.saturating_mul(LOOKUP_WEIGHT),
            );
            self.lists.pay(key, bytes, weighed, list.cost(), left);
            self.lists.pay_rent(key, cost);
        }
    }

    /// The piece that a reader makes which has spent `cost` on doing without
    /// `list`: of the list that is in the making, whichever that is; else of this
    /// one, if it is time to begin it.
    fn piece(&mut self, list: &PairList, cost: u64) -> Option<Piece> {
        if self.making.is_none() {
            self.making = Some(self.begin(list)?);
        }
        let unfinished = self.making.as_mut().filter(|m| !m.is_awaited)?;
        let steps = cost.saturating_mul(STEPS_PER_PAIR) / list.per_pair.max(1);
        unfinished.owed = unfinished.owed.saturating_add(steps);
        if unfinished.owed < LEAST_PIECE {
            return None;
        }
        let steps = std::mem::take(&mut unfinished.owed);
        Some(Piece {
            pred: unfinished.pred,
            list: Arc::clone(&unfinished.list),
            steps: usize::try_from(steps).unwrap_or(usize::MAX),
        })
    }

    /// `list` in the making, if it [is to be made](Shelf::is_to_be_made) and
    /// [had a place](Shelf::had_place).
    fn begin(&mut self, list: &PairList) -> Option<Unfinished> {
        let (key, bytes) = (
            ListKey::SoByP(list.pred),
            kept_bytes(list.pred, list.pairs)?,
        );
        let making = making_bytes(list.pairs)?;
        let is_due = self.lists.is_to_be_made(key, list.cost()) && !self.holds(key);
        if !is_due || !self.lists.had_place(key, bytes) {
            return None;
        }
        Some(Unfinished {
            pred: list.pred,
            // (Its memory is taken with the first piece, not in here.)
            list: Arc::new(Mutex::new(Some(Making::new(list.pairs as usize)))),
            bytes: making,
            owed: 0,
            is_awaited: false,
        })
    }

    /// See [`Gathering::keep`].
    fn keep_run(&mut self, pred: PredId, run: Arc<ByObjectRun>, price: u64) -> bool {
        if run.pairs.len() < LIST_CACHE_MIN_LEN {
            return false;
        }
        let key = ListKey::OsByP(pred);
        self.guest.take_if(|guest| guest.key == key);
        match self.lists.lists.get(&key).map(|held| &held.list) {
            Some(CachedList::Run(kept)) if kept.pairs.len() >= run.pairs.len() => {
                return kept.has_all_of(&run);
            }
            Some(_) => {
                if !self.lists.replace(key, CachedList::Run(run)) {
                    return false;
                }
                self.keep_to_room();
            }
            None => self.put(key, CachedList::Run(run), price, false),
        }
        self.gathered += 1;
        self.holds(key)
    }

    /// The most that the lists being gathered may take, all together.
    fn being_gathered(&self) -> usize {
        self.gathering.iter().map(|&(_, bytes)| bytes).sum()
    }

    fn stop_gathering(&mut self, pred: PredId) {
        self.gathering.retain(|&(of, _)| of != pred);
    }

    /// Whether `list` is the one in the making.
    fn makes(&self, list: &Arc<Mutex<Option<Making>>>) -> bool {
        self.making
            .as_ref()
            .is_some_and(|unfinished| Arc::ptr_eq(&unfinished.list, list))
    }
}

/// What a pair list of so many pairs takes in memory while it is made in pieces:
/// `None` if that is more than it may.
fn making_bytes(pairs: u64) -> Option<usize> {
    let bytes = Making::most_bytes(usize::try_from(pairs).ok()?);
    (bytes <= MOST_MAKING).then_some(bytes)
}

/// What the pair list of `pred`, `pairs` long, is charged if it may be kept.
fn kept_bytes(pred: PredId, pairs: u64) -> Option<usize> {
    if pred == INVALID_PRED_ID || pairs < LIST_CACHE_MIN_LEN as u64 {
        return None;
    }
    let bytes = usize::try_from(pairs).ok()?.checked_mul(8)?;
    bytes.checked_add(LIST_ENTRY_OVERHEAD)
}

/// The lists a store has read and what its readers have spent without one
/// (see the [module docs](self)). The guard of what is inside is never held
/// while a list is read or visited: concurrent readers do not queue on that,
/// and may read through the cache themselves.
///
/// An unfinished list has a lock of its own, which is held for a [`Piece`] of
/// it. Whoever holds that may take the one of the cache, for a few
/// instructions; nobody may do it the other way round, or keep either of them
/// while an answer is formed.
pub(crate) struct KeptLists {
    /// What reading and sorting a pair costs, see
    /// [`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost).
    per_pair: u64,
    /// What of that is left to the reader that reads the list, however much was
    /// spent on look-ups in its place.
    left_per_pair: u64,
    /// Whether readers who have spent the price of a list make it in pieces.
    in_pieces: bool,
    cache: Mutex<ListCache>,
}

impl KeptLists {
    /// No lists yet, of a store that reads a pair for `per_pair`. Look-ups pay
    /// for a list, but for `left_per_pair` a pair: a reader whose own cost less
    /// than that never reads it on their account.
    pub(crate) fn new(per_pair: u64, left_per_pair: u64) -> KeptLists {
        KeptLists {
            per_pair,
            left_per_pair,
            in_pieces: false,
            cache: Mutex::new(ListCache::new(LIST_CACHE_BYTES)),
        }
    }

    /// The same, of a store that can read a predicate's pairs from any place on
    /// ([`ReadPairs`]): once the readers of a list have spent its whole price on
    /// doing without it, they make it in pieces, each about in proportion to
    /// what it has spent.
    pub(crate) fn in_pieces(per_pair: u64, left_per_pair: u64) -> KeptLists {
        KeptLists {
            in_pieces: true,
            ..KeptLists::new(per_pair, left_per_pair)
        }
    }

    fn cache(&self) -> MutexGuard<'_, ListCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pair list of `pred`, `pairs` long, as this store reads it, and what
    /// is still due for it. (That of [`INVALID_PRED_ID`] stands for all triples
    /// together, which are never kept.)
    pub(crate) fn pair_list(&self, epoch: u64, pred: PredId, pairs: u64) -> PairList {
        let mut list = self.not_offered(pred, pairs);
        if let Some(bytes) = kept_bytes(pred, pairs) {
            let in_pieces = self.in_pieces && making_bytes(pairs).is_some();
            let mut cache = self.cache();
            if cache.is_of(epoch) {
                let (key, price) = (ListKey::SoByP(pred), list.cost());
                list.due = cache.lists.offer(key, bytes, price, in_pieces);
            }
        }
        list
    }

    /// The same list, whatever is due for it.
    fn not_offered(&self, pred: PredId, pairs: u64) -> PairList {
        PairList {
            pred,
            pairs,
            per_pair: self.per_pair,
            due: None,
        }
    }

    /// The readers of the pair list of `pred`, `pairs` long and not here, have
    /// spent `cost` on looking up what they needed of it. The piece of a list
    /// that this one is to [make](Self::make) in return, if any.
    pub(crate) fn pay(&self, epoch: u64, pred: PredId, pairs: u64, cost: u64) -> Option<Piece> {
        let left = pairs.saturating_mul(self.left_per_pair);
        let list = self.not_offered(pred, pairs);
        self.spent(&mut self.cache(), epoch, &list, cost, left)
    }

    fn spent(
        &self,
        cache: &mut ListCache,
        epoch: u64,
        list: &PairList,
        cost: u64,
        left: u64,
    ) -> Option<Piece> {
        if !cache.is_of(epoch) {
            return None;
        }
        cache.spend(list, cost, left);
        if self.in_pieces {
            cache.piece(list, cost)
        } else {
            None
        }
    }

    /// Make `piece`, with what `read` reads of its predicate, unless another
    /// reader is at the same list: then nobody waits, and what was to be done is
    /// left to those who come next. So it is once this one is `cancelled`, or
    /// another one needs the list, as far as it is not done. A reader's answer
    /// does not depend on this: an error is noted here, and not one of its query.
    pub(crate) fn make(
        &self,
        epoch: u64,
        piece: Piece,
        cancelled: &dyn Fn() -> bool,
        read: &mut ReadPairs<'_>,
    ) {
        let mut left = piece.steps;
        while left > 0 && !cancelled() {
            let mut making = match piece.list.try_lock() {
                Ok(making) => making,
                Err(TryLockError::WouldBlock) => return,
                Err(TryLockError::Poisoned(making)) => none_of(making.into_inner()),
            };
            let steps = left.min(MOST_PIECE);
            let of = (piece.pred, &piece.list);
            if !matches!(
                self.work(epoch, of, &mut making, steps, read),
                Worked::ToGoOn
            ) {
                return;
            }
            left -= steps;
        }
    }

    /// The pair list of `pred` for a reader that needs it now, if it is in the
    /// making: this one makes the rest of it, after the piece that another one
    /// may be at. `None` also if that fails: then it is to be read as if nothing
    /// was made of it.
    pub(crate) fn finish(
        &self,
        epoch: u64,
        pred: PredId,
        read: &mut ReadPairs<'_>,
    ) -> Option<Listed<(u32, u32)>> {
        let list = {
            let mut cache = self.cache();
            if !cache.is_of(epoch) {
                return None;
            }
            let unfinished = cache.making.as_mut().filter(|m| m.pred == pred)?;
            unfinished.is_awaited = true;
            Arc::clone(&unfinished.list)
        };
        let mut making = match list.lock() {
            Ok(making) => making,
            Err(making) => none_of(making.into_inner()),
        };
        match self.work(epoch, (pred, &list), &mut making, usize::MAX, read) {
            Worked::Made(list) => {
                Some(Arc::try_unwrap(list).map_or_else(Listed::Cached, Listed::Read))
            }
            Worked::ToGoOn | Worked::Ended => None,
        }
    }

    /// Make so many steps of the list of `pred`, whose lock `making` is, and let
    /// it in if it is made then.
    fn work(
        &self,
        epoch: u64,
        (pred, list): (PredId, &Arc<Mutex<Option<Making>>>),
        making: &mut Option<Making>,
        steps: usize,
        read: &mut ReadPairs<'_>,
    ) -> Worked {
        let before = making.as_ref().map_or(0, Making::steps);
        let done = match making.as_mut() {
            // (After a panic the list is dropped, in whatever state it is.)
            Some(making) => catch_unwind(AssertUnwindSafe(|| making.work(steps, read)))
                .unwrap_or_else(|_| Err(io::Error::other("a panic"))),
            // Another one has come to its end, and is through with the cache; or
            // has got lost on the way.
            None => Err(io::Error::other("a panic")),
        };
        let did = making.as_ref().map_or(before, Making::steps) - before;
        // (Memory is taken and given back while the cache is not locked.)
        let made = match done {
            Ok(false) => None,
            Ok(true) => making.take().map(|making| Ok(Arc::new(making.into_list()))),
            Err(e) => {
                *making = None;
                Some(Err(e))
            }
        };
        let key = ListKey::SoByP(pred);
        let mut cache = self.cache();
        cache.steps += did;
        cache.pieces += u64::from(did > 0 && steps < usize::MAX);
        // A list of another epoch is not the store's, nor is one begun before
        // the cache was emptied.
        if !cache.is_of(epoch) || !cache.makes(list) {
            return Worked::Ended;
        }
        match made {
            None if cache.making.as_ref().is_some_and(|m| m.is_awaited) => Worked::Ended,
            None => Worked::ToGoOn,
            Some(Ok(pairs)) => {
                cache.making = None;
                cache.made += 1;
                let price = self.not_offered(pred, pairs.len() as u64).cost();
                cache.read(
                    epoch,
                    key,
                    CachedList::Pairs(Arc::clone(&pairs)),
                    price,
                    true,
                );
                Worked::Made(pairs)
            }
            Some(Err(e)) => {
                cache.making = None;
                cache.failed += 1;
                cache.lists.give_up(key);
                drop(cache);
                crate::gs_warn!("the pair list of predicate {pred} could not be made: {e}");
                Worked::Ended
            }
        }
    }

    /// The right to keep what a walk by object reads of `pred`, which has `pairs`
    /// triples, if all of them would be let in now, or have room beside the other
    /// lists where a part is here already. If they would not, this walk counts as
    /// one that has read them: so the next one may take the place of lists that
    /// nobody has asked for by then. Where the store has changed before what a walk
    /// left was of use, or a walk has [given up](Gathering::give_up), some walks more
    /// have to come by before one is to gather again: it takes a tenth of its time,
    /// for the memory.
    pub(crate) fn gather(&self, epoch: u64, pred: PredId, pairs: u64) -> Option<Gathering<'_>> {
        let bytes = kept_bytes(pred, pairs)?;
        let price = pairs.saturating_mul(self.per_pair);
        let key = ListKey::OsByP(pred);
        let mut cache = self.cache();
        if !cache.is_of(epoch) || cache.gathering.iter().any(|&(of, _)| of == pred) {
            return None;
        }
        let others = cache.being_gathered();
        let has_room = match cache.lists.lists.get(&key) {
            // (Not once two walks have found nothing to add to it.)
            Some(part) => {
                let more = bytes.saturating_sub(part.list.bytes());
                cache.lists.bytes + others + more <= cache.lists.budget
                    && cache.lists.vain.get(&key).is_none_or(|&n| n < MOST_VAIN)
            }
            // (Also where there is room: not after it was kept in vain.)
            None => {
                cache.lists.due(key, price).is_some()
                    && cache.lists.lets_in(key, bytes + others, price, false)
            }
        };
        if !has_room {
            cache.lists.pay(key, bytes, price, price, 0);
            return None;
        }
        cache.gathering.push((pred, bytes));
        Some(Gathering {
            lists: self,
            epoch,
            pred,
        })
    }

    /// What is kept of the triples of `pred` by object. Asking does not count as
    /// using it: many only want to know what a walk would cost.
    pub(crate) fn by_object(&self, epoch: u64, pred: PredId) -> Option<Arc<ByObjectRun>> {
        let mut cache = self.cache();
        if !cache.is_of(epoch) {
            return None;
        }
        let key = ListKey::OsByP(pred);
        let held = cache.lists.lists.get(&key).map(|held| &held.list);
        let guest = cache.guest.as_ref().filter(|guest| guest.key == key);
        match held.or(guest.map(|guest| &guest.list))? {
            CachedList::Run(run) => Some(Arc::clone(run)),
            _ => None,
        }
    }

    /// A walk goes through what is kept of `pred` [by object](Self::by_object).
    pub(crate) fn walks_through(&self, epoch: u64, pred: PredId) {
        let mut cache = self.cache();
        if cache.is_of(epoch) {
            cache.get(ListKey::OsByP(pred));
        }
    }

    /// Whether a reader that has to read all `pairs` pairs of `pred` for its
    /// subjects is to keep them as the pair list: where that takes a small part
    /// of what the lists may, and the place of none. Or that list is here.
    pub(crate) fn takes_pairs(&self, epoch: u64, pred: PredId, pairs: u64) -> bool {
        let mut cache = self.cache();
        if !cache.is_of(epoch) {
            return false;
        }
        if cache.holds(ListKey::SoByP(pred)) {
            return true;
        }
        let taken = cache.lists.bytes + cache.being_gathered();
        let left = cache.lists.budget.saturating_sub(taken);
        let most = left.min(cache.lists.budget / PART_FOR_SUBJECTS);
        kept_bytes(pred, pairs).is_some_and(|bytes| bytes <= most)
    }

    /// The list of `key` if it is here, for a reader that uses it now.
    pub(crate) fn at_hand<T: Entry>(&self, epoch: u64, key: ListKey) -> Option<Arc<Vec<T>>> {
        let mut cache = self.cache();
        if !cache.is_of(epoch) {
            return None;
        }
        cache.get(key).and_then(T::lent)
    }

    /// Whether the list of `key` is here. Asking does not count as using it.
    pub(crate) fn holds(&self, epoch: u64, key: ListKey) -> bool {
        let mut cache = self.cache();
        cache.is_of(epoch) && cache.holds(key)
    }

    /// The list of `key`: from the cache, or `read` — and then kept if it is
    /// long and there is a [place](Shelf) for it, or [room](Guest), unless a read
    /// failed (it may be cut short).
    pub(crate) fn list<T: Entry>(
        &self,
        epoch: u64,
        key: ListKey,
        read: impl FnOnce() -> Vec<T>,
    ) -> Listed<T> {
        if let Some(list) = self.at_hand(epoch, key) {
            return Listed::Cached(list);
        }
        let (mut list, failed) = noting_failure(read);
        if list.len() < LIST_CACHE_MIN_LEN || failed {
            return Listed::Read(list);
        }
        list.shrink_to_fit();
        let mut cache = self.cache();
        cache.read += 1;
        if !cache.is_of(epoch) {
            return Listed::Read(list);
        }
        // (What an id costs does not matter: nobody does without a list of ids,
        // so they are paid for by reading them only.)
        let price = (list.len() as u64).saturating_mul(self.per_pair);
        let list = Arc::new(list);
        cache.read(epoch, key, T::cached(Arc::clone(&list)), price, false);
        Arc::try_unwrap(list).map_or_else(Listed::Cached, Listed::Read)
    }

    /// The entities with the predicate bits `bits`: kept, or made by `list` —
    /// and then kept, also a set of few entities, or of none, for it takes the
    /// lists of whole predicates to find that out — unless a read failed.
    pub(crate) fn entities(
        &self,
        epoch: u64,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        let key = ListKey::Entities(*bits);
        if let Some(set) = self.at_hand(epoch, key) {
            return set;
        }
        let (mut set, failed) = noting_failure(list);
        set.shrink_to_fit();
        let set = Arc::new(set);
        let mut cache = self.cache();
        if !failed && cache.is_of(epoch) {
            let price = set.len() as u64 + 1;
            cache.read(epoch, key, CachedList::Ids(Arc::clone(&set)), price, false);
        }
        set
    }

    /// What the pair list of `pred`, `pairs` long, costs a reader at `epoch`
    /// that could do without it
    /// ([`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost)):
    /// nothing when it is here; else what is still due for it, if that makes it
    /// a list that is kept; else what reading it takes.
    pub(crate) fn price(&self, epoch: u64, pred: PredId, pairs: u64) -> u64 {
        if self.holds(epoch, ListKey::SoByP(pred)) {
            return 0;
        }
        let list = self.pair_list(epoch, pred, pairs);
        list.due.unwrap_or(list.cost()).max(1)
    }

    /// The walk that a reader of `list`, which is not here, may make before it
    /// is read ([`ListAccounts::walk`]).
    pub(crate) fn walk(&self, epoch: u64, list: &PairList, after: usize) -> Walk {
        self.cache().accounts.walk(epoch, list, after)
    }

    /// The reader of `walk`, over the subjects of `list`, ended it. As with
    /// [`pay`](Self::pay), it may be given a piece to make.
    pub(crate) fn ended(&self, epoch: u64, list: &PairList, walk: &Walk) -> Option<Piece> {
        let mut cache = self.cache();
        cache.accounts.ended(epoch, list, walk);
        self.spent(&mut cache, epoch, list, walk.spent, 0)
    }

    /// `list` is read for the reader of `walk`, which was cut, or never made a
    /// step.
    pub(crate) fn cut(&self, epoch: u64, list: &PairList, walk: &Walk) {
        let mut cache = self.cache();
        cache.accounts.cut(epoch, list, walk);
        if cache.is_of(epoch) {
            cache.spend(list, walk.spent, 0);
        }
    }

    /// What there is and what was done so far.
    pub(crate) fn counts(&self) -> KeptListCounts {
        let cache = self.cache();
        let guest = cache.guest.as_ref().map_or(0, |guest| guest.list.bytes());
        KeptListCounts {
            read: cache.read,
            gathered: cache.gathered,
            kept: cache.kept,
            held: cache.lists.lists.len() + cache.sets.lists.len() + usize::from(guest > 0),
            bytes: cache.lists.bytes + cache.sets.bytes + guest,
            making: usize::from(cache.making.is_some()),
            making_bytes: cache.making.as_ref().map_or(0, |m| m.bytes),
            pieces: cache.pieces,
            steps: cache.steps,
            made: cache.made,
            given_up: cache.given_up,
            failed: cache.failed,
        }
    }

    /// Forget everything, and give the lists `bytes` of room from now on, and
    /// the sets no more than that. For tests and measurements.
    pub(crate) fn start_with(&self, bytes: usize) {
        *self.cache() = ListCache::new(bytes);
    }
}

/// What became of a list that a reader has worked on ([`KeptLists::work`]).
enum Worked {
    /// It is made, and let in if it had a place.
    Made(Arc<Vec<(u32, u32)>>),
    /// There is more to do, by whoever has the time.
    ToGoOn,
    /// There is nothing to do for one who does not need it: it could not be
    /// made, is of no use any more, or is about to be finished by another one.
    Ended,
}

/// The unfinished list that somebody has left behind in a panic: none.
fn none_of(mut making: MutexGuard<'_, Option<Making>>) -> MutexGuard<'_, Option<Making>> {
    *making = None;
    making
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::EdgeDir;

    const THIRD: usize = LIST_CACHE_BYTES / 4 / 8;
    /// A set of so many ids takes all the room of the sets.
    const FULL_SET: usize = (SET_CACHE_BYTES - LIST_ENTRY_OVERHEAD) / 4;

    fn lists() -> KeptLists {
        KeptLists::new(20, 0)
    }

    /// Asks for `key`, and has a list of `len` ids or pairs read when it is
    /// not held.
    fn ask(lists: &KeptLists, key: ListKey, len: usize) -> bool {
        let mut held = true;
        match key {
            ListKey::Entities(bits) => {
                let _ = lists.entities(0, &bits, &mut || {
                    held = false;
                    vec![1; len]
                });
            }
            ListKey::SoByP(_) => {
                let _ = lists.list(0, key, || {
                    held = false;
                    vec![(1, 1); len]
                });
            }
            _ => {
                let _ = lists.list(0, key, || {
                    held = false;
                    vec![1; len]
                });
            }
        }
        check(lists);
        held
    }

    /// The books are in order, and nobody has more than its budget.
    fn check(lists: &KeptLists) {
        let cache = lists.cache();
        for shelf in [&cache.lists, &cache.sets] {
            let bytes: usize = shelf.lists.values().map(|x| x.list.bytes()).sum();
            assert_eq!(shelf.bytes, bytes);
            assert!(bytes <= shelf.budget);
            assert_eq!(shelf.order.len(), shelf.lists.len());
            for (asked, key) in &shelf.order {
                let held = &shelf.lists[key];
                assert_eq!(held.asked, *asked);
                let is_unused = is_run(*key) && held.uses == 0;
                assert_eq!(shelf.unused.contains(asked), is_unused);
            }
            assert!(shelf.unused.iter().all(|at| shelf.order.contains_key(at)));
            assert!(shelf.wanted.len() <= MOST_WANTED);
            assert!(!shelf.wanted.keys().any(|key| shelf.lists.contains_key(key)));
        }
        if let Some(guest) = &cache.guest {
            assert!(!cache.lists.lists.contains_key(&guest.key));
            let bytes = cache.lists.bytes + cache.sets.bytes + guest.list.bytes();
            assert!(bytes <= cache.lists.budget + cache.sets.budget);
        }
    }

    /// Whether the list of `key` is here to stay.
    fn stays(lists: &KeptLists, key: ListKey) -> bool {
        lists.cache().shelf(&key).lists.contains_key(&key)
    }

    fn set_key(pred: PredId) -> ListKey {
        let mut bits = Signature::new();
        bits.encode_query_edge(Some(pred), None, EdgeDir::Out);
        ListKey::Entities(bits)
    }

    /// The sets of a query do not cost its lists their place, nor the other
    /// way round; and the sets have a bound, too.
    #[test]
    fn lists_and_sets_have_room_of_their_own() {
        let lists = lists();
        let half = SET_CACHE_BYTES / 2 / 4 - 200;
        for round in 0..3 {
            for i in 0..3 {
                assert_eq!(ask(&lists, ListKey::SoByP(i), THIRD), round > 0);
                let held = ask(&lists, set_key(i % 2), half);
                assert_eq!(held, round > 0 || i == 2);
            }
        }
        // Another set comes in when it is asked for again.
        assert!(!ask(&lists, set_key(2), half));
        assert!(!ask(&lists, set_key(2), half) && ask(&lists, set_key(2), half));
        assert_eq!(lists.counts().held, 5);
        for _ in 0..3 {
            assert!(!ask(&lists, set_key(3), SET_CACHE_BYTES / 4));
        }
        assert_eq!(lists.counts().held, 5);
    }

    /// The lists that are asked for in turn stay, and one that does not fit in
    /// beside them is read each time and costs them nothing: over 50 rounds
    /// each of them is read once. (With the ones used last kept, every list
    /// would be read in every round.)
    #[test]
    fn lists_that_do_not_fit_in_together_do_not_push_each_other_out() {
        let lists = lists();
        for round in 0..50 {
            for i in 0..5 {
                let held = ask(&lists, ListKey::SoByP(i), THIRD);
                assert_eq!(held, round > 0 && i < 3, "round {round}, list {i}");
            }
        }
        // (The fourth held is the last one read, a guest.)
        let counts = lists.counts();
        assert_eq!((counts.kept, counts.held, counts.read), (3, 4, 3 + 2 * 50));
    }

    /// Lists that are out of use make room for others the second time those
    /// are asked for; one in use does not, whatever comes and goes beside it.
    #[test]
    fn a_list_in_use_outlives_those_that_are_not() {
        let lists = lists();
        let used = ListKey::SoByP(100);
        ask(&lists, used, THIRD);
        for pred in 0..20 {
            for time in 0..4 {
                let key = ListKey::SoByP(pred);
                let held = ask(&lists, key, THIRD);
                assert_eq!(held, time > 0, "list {pred}, time {time}");
                let first = if pred < 2 { 0 } else { 1 };
                assert_eq!(stays(&lists, key), time >= first, "list {pred}");
                assert!(ask(&lists, used, THIRD), "after {pred}");
                assert!(stays(&lists, used), "after {pred}");
            }
        }
    }

    /// Lists of which three fit in, each asked for a few times in a row, and then
    /// the next: the ones that do not stay are read once each time they are
    /// asked for, not for every reader. So they are where the room of the sets
    /// is free, and nobody loses a place for it; where it is not, they are read
    /// each time, and the budgets hold.
    #[test]
    fn the_last_list_is_lent_again_while_there_is_room() {
        for (sets, reads) in [(0, 8 + 5 * 9..=8 + 6 * 9), (1, 120..=180)] {
            let lists = lists();
            for i in 0..sets {
                ask(&lists, set_key(i), FULL_SET);
            }
            for _ in 0..10 {
                for pred in 0..8 {
                    for _ in 0..3 {
                        ask(&lists, ListKey::SoByP(pred), THIRD);
                    }
                }
            }
            let counts = lists.counts();
            assert!(reads.contains(&counts.read), "{counts:?}");
            assert_eq!(counts.held, 4, "{counts:?}");
            // What is there for a reader costs nothing, and goes with the epoch.
            let last = (0..8).filter(|&pred| lists.price(0, pred, THIRD as u64) == 0);
            assert_eq!(last.count(), 4 - sets as usize);
            assert!(!lists.holds(1, ListKey::SoByP(7)));
            assert_eq!(lists.counts().bytes, 0);
        }
    }

    /// Three lists, one of which fits in, each asked for twice in a row: they
    /// do not go on pushing each other out. Nor does that keep one out for good
    /// that is asked for more often than the others from some time on.
    #[test]
    fn neighbours_do_not_take_turns_in_the_cache() {
        let lists = lists();
        let half = LIST_CACHE_BYTES / 2 / 8 + 1;
        let [a, b, c] = [1, 2, 3].map(ListKey::SoByP);
        for _ in 0..50 {
            for key in [a, a, b, b, c, c] {
                ask(&lists, key, half);
            }
        }
        let counts = lists.counts();
        assert!(counts.kept <= 6, "{counts:?}");
        assert!(counts.read <= 2 * 50 + 10, "{counts:?}");
        for key in [a, b, a] {
            let mut asked = 0;
            while !stays(&lists, key) {
                ask(&lists, key, half);
                asked += 1;
            }
            assert!(asked <= 10, "{asked}");
            for _ in 0..3 {
                assert!(ask(&lists, key, half));
            }
        }
    }

    /// A query makes a set of the subjects of two predicates, which it does
    /// not ask for again, and then reads their pair lists, which just fit:
    /// from the third time on it reads nothing.
    #[test]
    fn what_a_set_was_made_of_makes_room() {
        let lists = lists();
        for round in 0..4 {
            if !ask(&lists, set_key(1), 1 << 19) {
                assert_eq!(round, 0);
                for p in [1, 2] {
                    ask(&lists, ListKey::SubsByP(p), 1 << 21);
                }
            }
            for (p, len, first) in [(1, 7 << 18, 1), (2, 3 << 21, 2)] {
                let held = ask(&lists, ListKey::SoByP(p), len);
                assert_eq!(held, round >= first, "round {round}, list {p}");
            }
        }
    }

    /// A reader that would use the list of `pred`, `len` long, but can also do
    /// without it for `cost`: whether it read the list, or had it.
    fn step(lists: &KeptLists, pred: PredId, len: usize, cost: u64) -> &'static str {
        let price = lists.price(0, pred, len as u64);
        if price > cost {
            lists.pay(0, pred, len as u64, cost);
            return "none";
        }
        let held = ask(lists, ListKey::SoByP(pred), len);
        assert_eq!(held, price == 0);
        if held {
            "held"
        } else {
            "read"
        }
    }

    /// Steps that cost an eighth of what the list does that they do without buy
    /// it: it is read once, by the fifth.
    #[test]
    fn what_doing_without_a_list_costs_pays_for_it() {
        let lists = lists();
        let eighth = 10_000 * 20 / 8;
        let quarter = eighth * LOOKUP_WEIGHT;
        for time in 1..50 {
            let want = match time {
                ..5 => "none",
                5 => "read",
                _ => "held",
            };
            assert_eq!(step(&lists, 1, 10_000, eighth), want, "{time}");
        }
        assert_eq!((lists.counts().read, lists.counts().kept), (1, 1));
        // What is left to pay is the price; at last a small part of it.
        assert_eq!(lists.price(0, 2, 10_000), 4 * quarter);
        lists.pay(0, 2, 10_000, 3 * eighth);
        assert_eq!(lists.price(0, 2, 10_000), quarter);
        lists.pay(0, 2, 10_000, 2 * eighth);
        assert_eq!(lists.price(0, 2, 10_000), 4 * quarter / LEAST_PART);
        // Another epoch: nobody has paid for anything.
        assert_eq!(lists.price(1, 2, 10_000), 4 * quarter);
        // A list that is too short, or too long, to be kept is not paid for.
        for len in [LIST_CACHE_MIN_LEN - 1, LIST_CACHE_BYTES / 8] {
            for _ in 0..9 {
                lists.pay(1, 3, len as u64, len as u64 * 20);
                assert_eq!(lists.price(1, 3, len as u64), len as u64 * 20);
            }
        }
        // (A list of all triples, which stands for no predicate.)
        lists.pay(1, INVALID_PRED_ID, 10_000, 1 << 40);
        assert_eq!(lists.price(1, INVALID_PRED_ID, 10_000), 4 * quarter);
    }

    /// On a store with quick look-ups these pay for a part of a list only: one
    /// that costs less than the rest never has it read, however often it comes,
    /// and one that costs more the second time. Nor is the list out of reach for
    /// good after it was bought in vain; and scans pay for all of it.
    #[test]
    fn quick_look_ups_leave_a_part_of_the_price() {
        let lists = KeptLists::new(20, 8);
        let price = 10_000 * 20;
        let left = price / 5 * 2;
        for _ in 0..100 {
            assert_eq!(step(&lists, 1, 10_000, left - 1), "none");
        }
        assert_eq!(lists.price(0, 1, 10_000), left);
        assert_eq!(step(&lists, 1, 10_000, left), "read");
        for want in ["none", "read", "held"] {
            assert_eq!(step(&lists, 2, 10_000, left), want);
        }
        // Another one that is wanted as much takes the place of one that is not
        // used any more, though neither is paid for in full.
        lists.start_with(90_000);
        for (pred, most) in [(1, 1), (2, 2), (1, 5), (2, 5), (1, 12)] {
            let mut steps = 0;
            while step(&lists, pred, 10_000, left) != "read" {
                steps += 1;
            }
            assert!(steps <= most, "{pred}: {steps}");
        }
        // Where the store changes after so many of them, it is bought if two
        // use it after the one that read it, and not for a single one.
        for (steps, least, most) in [(3, 0, 5), (4, 100, 100)] {
            lists.start_with(LIST_CACHE_BYTES);
            for epoch in 0..100 {
                for _ in 0..steps {
                    let price = lists.price(epoch, 1, 10_000);
                    if price > left {
                        lists.pay(epoch, 1, 10_000, left);
                    } else {
                        let read = || vec![(1, 1); 10_000];
                        lists.list(epoch, ListKey::SoByP(1), read);
                    }
                }
            }
            let reads = lists.counts().read;
            assert!((least..=most).contains(&reads), "{steps}: {reads}");
        }
        lists.start_with(LIST_CACHE_BYTES);
        let list = lists.pair_list(0, 3, 10_000);
        lists.ended(
            0,
            &list,
            &Walk {
                spent: price,
                ..Walk::within(price)
            },
        );
        lists.start_with(LIST_CACHE_BYTES);
        lists.ended(
            0,
            &list,
            &Walk {
                spent: price,
                ..Walk::within(price)
            },
        );
        assert_eq!(lists.price(0, 3, 10_000), price / LEAST_PART);
    }

    /// The price of a long list, asked for again and again beside thousands of
    /// short ones, any of which would have to go: they are not looked through
    /// each time.
    #[test]
    fn a_price_is_named_without_a_look_at_every_list() {
        let lists = lists();
        let mut n = 0;
        while lists.counts().kept == n {
            n += 1;
            ask(&lists, ListKey::SByPo(1, n as u32), LIST_CACHE_MIN_LEN);
        }
        assert!(n > 5000, "{n}");
        // It has been asked for once: after all of them.
        let (key, pairs) = (ListKey::SoByP(9), THIRD as u64 * 3);
        assert!(!ask(&lists, key, pairs as usize));
        let looked = || {
            let cache = lists.cache();
            let (place, looked) = cache.lists.has_place(key, 8 * pairs as usize);
            assert!(place);
            looked
        };
        assert!(looked() > 3000, "{}", looked());
        let mut fresh = 0;
        for _ in 0..1000 {
            let until = |lists: &KeptLists| lists.cache().lists.wanted[&key].place.1;
            let before = until(&lists);
            let price = lists.price(0, 9, pairs);
            assert_eq!(price, pairs * 20 / LEAST_PART);
            lists.pay(0, 9, pairs, 1);
            fresh += u32::from(until(&lists) != before);
        }
        assert!((1..10).contains(&fresh), "{fresh}");
        // It is let in all the same, once somebody reads it.
        assert!(!ask(&lists, key, pairs as usize) && ask(&lists, key, pairs as usize));
    }

    /// A reader that spends next to nothing without the list does not read it,
    /// however often it comes: the next one does that would spend more.
    #[test]
    fn small_readers_leave_the_list_to_others() {
        let lists = lists();
        let price = 10_000 * 20;
        for _ in 0..1000 {
            assert_eq!(step(&lists, 1, 10_000, price / LEAST_PART - 1), "none");
        }
        assert_eq!(step(&lists, 1, 10_000, price / LEAST_PART), "read");
        assert_eq!(step(&lists, 1, 10_000, 1), "held");
    }

    /// A list that was bought by readers that would have spent little without it,
    /// and has to go again before it has spared as many of them what it cost, is
    /// not bought again as soon.
    #[test]
    fn a_list_that_has_not_paid_off_costs_more_the_next_time() {
        const LEN: usize = 10_000;
        let sixteenth = LEN as u64 * 20 / 16;
        // How many readers of `pred` it takes until its list is read.
        let steps = |lists: &KeptLists, pred| {
            let mut steps = 1;
            while step(lists, pred, LEN, sixteenth) != "read" {
                steps += 1;
            }
            steps
        };
        for (uses, again) in [(5, 25), (20, 9)] {
            let lists = lists();
            lists.start_with(LEN * 8 + 1000);
            assert_eq!(steps(&lists, 1), 9);
            for _ in 0..uses {
                assert_eq!(step(&lists, 1, LEN, sixteenth), "held");
            }
            // It goes for another one.
            assert_eq!(steps(&lists, 2), 9);
            assert_eq!(steps(&lists, 1), again, "{uses} uses");
        }
    }

    /// A list that is paid for by readers who did without it has no better claim
    /// than one that is read: it displaces nothing that is in use, however
    /// much is paid.
    #[test]
    fn rent_does_not_buy_the_place_of_a_list_in_use() {
        let lists = lists();
        let price = THIRD as u64 * 20;
        for _ in 0..100 {
            for pred in 0..3 {
                ask(&lists, ListKey::SoByP(pred), THIRD);
            }
            assert_eq!(step(&lists, 9, THIRD, price / 2), "none");
        }
        assert_eq!((lists.counts().read, lists.counts().kept), (3, 3));
        // One of them is not asked for any more.
        let mut steps = 0;
        while step(&lists, 9, THIRD, price / 2) != "read" {
            ask(&lists, ListKey::SoByP(1), THIRD);
            ask(&lists, ListKey::SoByP(2), THIRD);
            steps += 1;
        }
        assert!(steps <= 4, "{steps}");
        assert_eq!(step(&lists, 9, THIRD, price / 2), "held");
        assert!(ask(&lists, ListKey::SoByP(1), THIRD));
        assert!(ask(&lists, ListKey::SoByP(2), THIRD));
    }

    /// A query that asks for the price of a list and then goes through others,
    /// in whose place the list would have to be kept, before it reads it: that
    /// is in vain, and does not happen again and again.
    #[test]
    fn a_list_is_not_bought_in_the_place_of_its_neighbours() {
        let lists = lists();
        // (No room for a guest.)
        ask(&lists, set_key(1), FULL_SET);
        let price = THIRD as u64 * 20;
        let mut reads = 0;
        for _ in 0..1000 {
            let due = lists.price(0, 9, THIRD as u64);
            for pred in 0..3 {
                ask(&lists, ListKey::SoByP(pred), THIRD);
            }
            if due <= price / 5 * 3 {
                assert!(!ask(&lists, ListKey::SoByP(9), THIRD));
                reads += 1;
            } else {
                lists.pay(0, 9, THIRD as u64, price / 5 * 3);
            }
        }
        assert!((1..5).contains(&reads), "{reads}");
        assert_eq!(lists.counts().kept, 1 + 3);
        // Once the neighbours are gone it is.
        let mut steps = 0;
        while step(&lists, 9, THIRD, price / 5 * 3) != "held" {
            steps += 1;
        }
        assert!(steps <= 20, "{steps}");
    }

    /// The store changes after every so many steps. Where a list that they have
    /// paid for is of little use before that, they soon stop to buy it; where it
    /// is, they go on. The one that buys it may have paid, too: for a try to do
    /// without.
    #[test]
    fn what_was_bought_in_vain_costs_more_when_the_store_has_changed() {
        let price = 10_000 * 20;
        // What a step costs, or is worth (see [`LOOKUP_WEIGHT`]).
        let (cost, worth) = (price / 8, price / 4);
        let steps = [(1, 0), (5, 5), (6, 5), (11, 5), (12, 400), (20, 400)];
        for ((steps, most), tries) in steps.iter().flat_map(|&s| [(s, false), (s, true)]) {
            let lists = lists();
            let (mut reads, mut spent) = (0, 0);
            for epoch in 0..400 {
                for _ in 0..steps {
                    let due = lists.price(epoch, 1, 10_000);
                    if due > cost {
                        lists.pay(epoch, 1, 10_000, cost);
                        spent += worth;
                    } else {
                        if tries {
                            lists.pay(epoch, 1, 10_000, cost / 100);
                        }
                        let list = lists.list(epoch, ListKey::SoByP(1), || {
                            reads += 1;
                            vec![(1, 1); 10_000]
                        });
                        assert!(matches!(list, Listed::Cached(_)));
                    }
                }
            }
            // What they would spend without any list.
            let without = 400 * steps * worth;
            assert!(reads <= most, "{steps} steps, {tries}: {reads}");
            let all = spent + reads * price;
            assert!(all <= without + 8 * price, "{steps} steps, {tries}: {all}");
        }
    }

    /// The pairs of a predicate of a store that has its lists made in pieces: the
    /// `i`th by object, as `(object, subject)`.
    fn pair(i: usize) -> (u32, u32) {
        let object = i as u32 / 4;
        (object, i as u32 % 4 * 5000 + object * 37 % 5000)
    }

    /// Reads those of a predicate of `len`, in leaves of 100, and counts them.
    fn reader(len: usize, read: &std::cell::Cell<usize>) -> Box<ReadPairs<'_>> {
        Box::new(move |from, most, into| {
            let (mut at, mut end) = (0, len);
            while at < end {
                let middle = (at + end) / 2;
                match pair(middle) < from {
                    true => at = middle + 1,
                    false => end = middle,
                }
            }
            let to = (at + most).next_multiple_of(100).min(len);
            into.extend((at..to).map(|i| (pair(i).1, pair(i).0)));
            read.set(read.get() + to - at);
            Ok((to < len, 0))
        })
    }

    fn sorted(len: usize) -> Vec<(u32, u32)> {
        let mut list: Vec<(u32, u32)> = (0..len).map(|i| (pair(i).1, pair(i).0)).collect();
        list.sort_unstable();
        list
    }

    /// The length of the lists of the tests below, their price, and what of it
    /// look-ups leave to the reader that reads one.
    const LEN: usize = 10_000;
    const PRICE: u64 = LEN as u64 * 20;
    const LEFT: u64 = LEN as u64 * 8;

    fn in_pieces() -> KeptLists {
        KeptLists::in_pieces(20, 8)
    }

    /// A reader has spent `cost` for want of the list of `pred`, and makes the
    /// piece it is given in return. The predicate of that.
    fn pays(lists: &KeptLists, epoch: u64, pred: PredId, cost: u64) -> Option<PredId> {
        let piece = lists.pay(epoch, pred, LEN as u64, cost)?;
        let of = piece.pred;
        lists.make(
            epoch,
            piece,
            &|| false,
            &mut reader(LEN, &Default::default()),
        );
        Some(of)
    }

    /// The list of `pred` is begun, and a sixth of it read.
    fn begins(lists: &KeptLists, epoch: u64, pred: PredId) {
        assert_eq!(pays(lists, epoch, pred, PRICE - 1), None);
        assert_eq!(pays(lists, epoch, pred, PRICE / 8), Some(pred));
    }

    /// A list is begun when its readers have spent all of its price on doing
    /// without it, not a unit before; it is quoted in full from then on, and in
    /// part until then. It is not lent before it is made, and then it is the one
    /// that a reader would have read.
    #[test]
    fn a_list_is_made_by_those_who_have_paid_its_price() {
        let lists = in_pieces();
        let price = |epoch| lists.price(epoch, 1, LEN as u64);
        let making = || lists.counts().making;
        for epoch in 0..2 {
            assert_eq!((price(epoch), making()), (PRICE, 0));
            assert_eq!(pays(&lists, epoch, 1, PRICE - 1), None);
            assert_eq!((price(epoch), making()), (LEFT, 0));
        }
        assert_eq!(pays(&lists, 1, 1, 1), None, "too little for a piece");
        assert_eq!((price(1), making()), (PRICE, 1));
        assert_eq!(lists.counts().making_bytes, Making::most_bytes(LEN));
        let mut paid = 1;
        while price(1) > 0 {
            assert_eq!(price(1), PRICE);
            assert!(!lists.holds(1, ListKey::SoByP(1)));
            assert_eq!(pays(&lists, 1, 1, PRICE / 8), Some(1));
            paid += PRICE / 8;
        }
        let counts = lists.counts();
        assert_eq!((counts.made, counts.kept, counts.read), (1, 1, 0));
        assert_eq!((counts.making, counts.making_bytes), (0, 0));
        assert!(counts.steps <= paid / 5 + 200 * counts.pieces, "{counts:?}");
        assert!((12..=24).contains(&counts.pieces), "{counts:?}");
        let list = lists.at_hand::<(u32, u32)>(1, ListKey::SoByP(1));
        assert!(*list.unwrap() == sorted(LEN));
        assert_eq!(pays(&lists, 1, 1, PRICE), None, "it is there");
        check(&lists);
    }

    /// A piece is a fifth of what was spent, in steps; what is too little for one
    /// is carried over.
    #[test]
    fn a_piece_is_a_part_of_what_was_spent() {
        let lists = in_pieces();
        let pay = |cost| {
            lists
                .pay(0, 1, LEN as u64, cost)
                .map(|piece| piece.steps as u64)
        };
        assert_eq!(pay(PRICE - 1), None);
        assert_eq!(pay(5 * (LEAST_PIECE - 1)), None);
        assert_eq!(pay(5), Some(LEAST_PIECE));
        assert_eq!(pay(5 * LEAST_PIECE - 1), None);
        assert_eq!(pay(5 * LEAST_PIECE), Some(2 * LEAST_PIECE - 1));
        let more_than_any = 1 << 40;
        assert_eq!(pay(5 * more_than_any), Some(more_than_any));
        assert_eq!(pay(4), None, "nothing is left of that");
        // So is what walks have cost.
        let list = lists.pair_list(0, 1, LEN as u64);
        let walk = Walk {
            spent: 5 * LEAST_PIECE,
            ..Walk::within(PRICE)
        };
        let piece = lists.ended(0, &list, &walk).map(|piece| piece.steps as u64);
        assert_eq!(piece, Some(LEAST_PIECE));
        // On a store without pieces nobody is given one, or told more to pay.
        let lists = KeptLists::new(20, 8);
        for _ in 0..9 {
            assert!(lists.pay(0, 1, LEN as u64, u64::MAX).is_none());
            assert!(lists.ended(0, &list, &walk).is_none());
        }
        assert_eq!(lists.price(0, 1, LEN as u64), PRICE / LEAST_PART);
    }

    /// A reader that has spent much makes its piece bit by bit, and stops when it
    /// is cancelled, or another one waits for the list. Nobody waits for long.
    #[test]
    fn a_long_piece_is_made_bit_by_bit() {
        use std::cell::Cell;
        const LONG: usize = 1_000_000;
        // (Every pair has a subject of its own; the reader is as fast as can be.)
        let mut read = |from: (u32, u32), most: usize, into: &mut Vec<(u32, u32)>| {
            let start = from.0 + u32::from(from.1 > from.0);
            let end = LONG.min(start as usize + most) as u32;
            into.extend((start..end).map(|i| (i, i)));
            Ok(((end as usize) < LONG, 0))
        };
        let price = LONG as u64 * 20;
        for (cancelled_after, awaited_after, want) in [(9, 9, 4), (2, 9, 2), (9, 1, 1), (0, 9, 0)] {
            let lists = in_pieces();
            assert!(lists.pay(0, 1, LONG as u64, price - 1).is_none());
            let cost = 5 * (3 * MOST_PIECE as u64 + 1000);
            let piece = lists.pay(0, 1, LONG as u64, cost).unwrap();
            let asked = Cell::new(0);
            let cancelled = || {
                let pieces = lists.counts().pieces;
                assert_eq!(pieces, asked.replace(asked.get() + 1), "asked before each");
                pieces == cancelled_after
            };
            lists.make(0, piece, &cancelled, &mut |from, most, into| {
                if lists.counts().pieces + 1 == awaited_after {
                    lists.cache().making.as_mut().unwrap().is_awaited = true;
                }
                read(from, most, into)
            });
            let counts = lists.counts();
            assert_eq!((counts.pieces, counts.making), (want, 1));
            let most = (cost / 5).min(want * MOST_PIECE as u64);
            assert!(counts.steps.abs_diff(most) < 10, "{counts:?}");
            // The rest is done by one who needs it, as always.
            let list = lists.finish(0, 1, &mut read).unwrap();
            assert!(list
                .as_slice()
                .iter()
                .copied()
                .eq((0..LONG as u32).map(|i| (i, i))));
        }
    }

    /// One list is in the making at a time, by whoever has spent something: the
    /// next one is begun when that is done. None is that would have no place, or
    /// would take too much memory on the way.
    #[test]
    fn one_list_is_made_at_a_time_and_only_one_that_can_stay() {
        let lists = in_pieces();
        begins(&lists, 0, 1);
        for _ in 0..4 {
            assert_eq!(pays(&lists, 0, 2, PRICE / 8), Some(1), "the one in hand");
        }
        // (Shorter lists than those that are kept pay, too.)
        let mut others = 0;
        while let Some(piece) = lists.pay(0, 3, 100, PRICE / 8) {
            assert_eq!(piece.pred, 1);
            lists.make(0, piece, &|| false, &mut reader(LEN, &Default::default()));
            others += 1;
        }
        assert!(others > 0 && lists.holds(0, ListKey::SoByP(1)));
        assert_eq!(pays(&lists, 0, 2, PRICE / 2), Some(2));
        // A list of 32 MiB, or a little more, that takes twice as much.
        let most = (MOST_MAKING - Making::most_bytes(0)) as u64 / 16;
        for (pairs, begun) in [(most + 1, 0), (most, 1)] {
            let lists = in_pieces();
            let _ = lists.pay(0, 1, pairs, pairs * 20);
            let counts = lists.counts();
            assert_eq!(counts.making, begun);
            assert!(counts.making_bytes <= MOST_MAKING);
            let price = lists.price(0, 1, pairs);
            assert_eq!(price, pairs * if begun > 0 { 20 } else { 8 });
        }
    }

    /// A list for which others that are in use would have to go is not begun,
    /// however much its readers spend at once: half of its price, or many times
    /// that. When one of them is not asked for any more it is, and is let in.
    /// Where that one is asked for again before it is made, it was in vain.
    #[test]
    fn a_list_is_not_made_in_the_place_of_one_in_use() {
        let long = THIRD as u64;
        for (cost, wanted_again) in [(10, false), (20, false), (90, true)] {
            let lists = in_pieces();
            let pays = |others: std::ops::Range<PredId>| {
                for pred in others {
                    assert!(ask(&lists, ListKey::SoByP(pred), THIRD));
                }
                assert!(lists.price(0, 9, long) > 0);
                lists.pay(0, 9, long, long * cost)
            };
            // (No room for a guest.)
            ask(&lists, set_key(1), FULL_SET);
            for pred in 0..3 {
                ask(&lists, ListKey::SoByP(pred), THIRD);
            }
            for _ in 0..50 {
                assert!(pays(0..3).is_none());
                assert_eq!(lists.counts().making, 0);
            }
            let mut piece = pays(1..3);
            for _ in 0..3 {
                piece = piece.or_else(|| pays(1..3));
            }
            assert_eq!(piece.unwrap().pred, 9);
            if wanted_again {
                assert!(ask(&lists, ListKey::SoByP(0), THIRD));
            }
            let list = lists.finish(0, 9, &mut |from, most, into| {
                let at = from.0 + u32::from(from.1 > 1);
                let end = (at as usize + most).min(THIRD) as u32;
                into.extend((at..end).map(|i| (1, i)));
                Ok(((end as usize) < THIRD, 0))
            });
            assert_eq!(list.unwrap().as_slice().len(), THIRD);
            let held = (0..10).filter(|&pred| lists.holds(0, ListKey::SoByP(pred)));
            let want: &[PredId] = if wanted_again { &[0, 1, 2] } else { &[1, 2, 9] };
            assert_eq!(held.collect::<Vec<_>>(), want);
            assert_eq!(lists.cache().lists.vain.len(), usize::from(wanted_again));
            check(&lists);
        }
    }

    /// A list in the making is dropped when the store changes, when the cache is
    /// emptied, when reading fails or panics, when the index is not as long as it
    /// should be, and when somebody else has read it. Each time another one can
    /// be begun, and nothing of the first one is ever lent. Those which were in
    /// vain cost more the next time.
    #[test]
    fn a_list_that_is_not_finished_makes_room_for_the_next() {
        let key = ListKey::SoByP(1);
        let begun = || {
            let lists = in_pieces();
            begins(&lists, 0, 1);
            lists
        };
        let next = |lists: &KeptLists, epoch, (given_up, failed), needed| {
            let counts = lists.counts();
            assert_eq!(counts.making, 0);
            assert_eq!((counts.given_up, counts.failed), (given_up, failed));
            assert_eq!(counts.made, 0);
            // The price is needed once more, or three times.
            assert_eq!(pays(lists, epoch, 1, needed - 1), None);
            assert_eq!(lists.counts().making, 0);
            begins(lists, epoch, 2);
            assert!(!lists.holds(epoch, key));
            check(lists);
        };
        let piece = |lists: &KeptLists| lists.pay(0, 1, LEN as u64, PRICE / 4).unwrap();
        let unread = std::cell::Cell::new(0);

        let lists = begun();
        assert!(!lists.holds(1, key));
        next(&lists, 1, (1, 0), 3 * PRICE);

        let lists = begun();
        lists.start_with(LIST_CACHE_BYTES);
        next(&lists, 0, (0, 0), PRICE);

        let lists = begun();
        lists.make(0, piece(&lists), &|| false, &mut |_, _, _| {
            Err(io::Error::other("bad block"))
        });
        next(&lists, 0, (0, 1), 3 * PRICE);

        let lists = begun();
        lists.make(0, piece(&lists), &|| false, &mut |_, _, _| {
            panic!("a test's")
        });
        next(&lists, 0, (0, 1), 3 * PRICE);

        let lists = begun();
        lists.make(0, piece(&lists), &|| false, &mut |_, _, _| Ok((false, 0)));
        next(&lists, 0, (0, 1), 3 * PRICE);

        // (A panic while a reader has the lock, but not in reading.)
        let lists = begun();
        let last = piece(&lists);
        let list = Arc::clone(&last.list);
        let panics = std::thread::spawn(move || {
            let _guard = list.lock();
            panic!("a test's");
        });
        assert!(panics.join().is_err());
        lists.make(0, last, &|| false, &mut reader(LEN, &unread));
        assert_eq!(unread.get(), 0);
        next(&lists, 0, (0, 1), 3 * PRICE);

        // Read by somebody who does not know of it: that is no loss.
        let lists = begun();
        let last = piece(&lists);
        let read = lists.list(0, key, || sorted(LEN));
        assert!(matches!(read, Listed::Cached(_)));
        let counts = lists.counts();
        assert_eq!((counts.making, counts.given_up), (0, 1));
        lists.make(0, last, &|| false, &mut reader(LEN, &unread));
        assert_eq!((lists.counts().held, lists.counts().made), (1, 0));
        assert!(lists.cache().lists.vain.is_empty());

        // A store that changes while a piece is made: what it is worth is known
        // when it is done.
        let lists = begun();
        let last = lists.pay(0, 1, LEN as u64, u64::MAX).unwrap();
        lists.make(0, last, &|| false, &mut |from, most, into| {
            assert!(!lists.holds(1, key));
            reader(LEN, &unread)(from, most, into)
        });
        next(&lists, 1, (1, 0), 3 * PRICE);
        assert_eq!(lists.price(0, 1, LEN as u64), PRICE, "of a reader behind");
    }

    /// Where the store changes each time before a list is made, its readers need
    /// to spend its price before they begin it, then three times that, and nine
    /// times from then on.
    #[test]
    fn lists_begun_in_vain_are_begun_later() {
        let lists = in_pieces();
        for (epoch, times) in [1, 3, 9, 9, 9].into_iter().enumerate() {
            let mut needed = 0;
            assert!(!lists.holds(epoch as u64, ListKey::SoByP(1)));
            while lists.counts().making == 0 {
                pays(&lists, epoch as u64, 1, PRICE / 2);
                needed += PRICE / 2;
            }
            assert_eq!(needed, times * PRICE, "{epoch}");
        }
        // One that was made and has been of use is as cheap as the first time.
        for (epoch, needed) in [(5, 9), (6, 1)] {
            let mut paid = 0;
            while !lists.holds(epoch, ListKey::SoByP(1)) {
                pays(&lists, epoch, 1, PRICE / 2);
                paid += PRICE / 2;
            }
            assert!((needed * PRICE..=(needed + 3) * PRICE).contains(&paid));
            for _ in 0..50 {
                assert!(lists
                    .at_hand::<(u32, u32)>(epoch, ListKey::SoByP(1))
                    .is_some());
            }
        }
    }

    /// A reader that needs a list at once makes the rest of the one begun: no
    /// pair is read twice, and the others do without a piece in the meantime.
    /// Where that fails, it reads the list as if there was none.
    #[test]
    fn a_reader_finishes_the_list_it_needs() {
        let lists = in_pieces();
        let read = std::cell::Cell::new(0);
        let mut reader = reader(LEN, &read);
        assert!(lists.finish(0, 1, &mut reader).is_none(), "none is begun");
        begins(&lists, 0, 1);
        let piece = lists.pay(0, 1, LEN as u64, PRICE / 8).unwrap();
        lists.make(0, piece, &|| false, &mut reader);
        let piece = (LEN / 6).next_multiple_of(100);
        assert_eq!(read.get(), piece);
        assert!(lists.finish(0, 2, &mut reader).is_none(), "another one is");
        let list = lists.finish(0, 1, &mut |from, most, into| {
            assert!(lists.pay(0, 1, LEN as u64, PRICE).is_none());
            reader(from, most, into)
        });
        assert!(list.unwrap().as_slice() == sorted(LEN));
        assert_eq!(read.get(), LEN - piece, "but for the first piece");
        assert!(lists.holds(0, ListKey::SoByP(1)));
        let counts = lists.counts();
        assert_eq!((counts.made, counts.pieces, counts.read), (1, 2, 0));
        // It fails for the next one.
        begins(&lists, 0, 2);
        let list = lists.finish(0, 2, &mut |_, _, _| Err(io::Error::other("bad block")));
        assert!(list.is_none());
        let counts = lists.counts();
        assert_eq!((counts.making, counts.made, counts.failed), (0, 1, 1));
        check(&lists);
    }

    /// Many readers at once, of the same lists: no pair is read twice, whoever
    /// makes a piece, and the cache is not locked while one of them reads.
    #[test]
    fn readers_do_not_make_the_same_piece_twice() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let lists = in_pieces();
        let read = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for reader_of in 0..8 {
                let (lists, read) = (&lists, &read);
                s.spawn(move || {
                    let mut counted = |from, most, into: &mut Vec<_>| {
                        assert_eq!(lists.counts().making, 1);
                        let n = std::cell::Cell::new(0);
                        let answer = reader(LEN, &n)(from, most, into);
                        read.fetch_add(n.get(), Ordering::Relaxed);
                        answer
                    };
                    for pred in [1, 2, 1, 3, 2, 1] {
                        while !lists.holds(0, ListKey::SoByP(pred)) {
                            if let Some(piece) = lists.pay(0, pred, LEN as u64, PRICE / 6) {
                                lists.make(0, piece, &|| false, &mut counted);
                            }
                            if reader_of == 7 && lists.cache().making.is_some() {
                                // One of them cannot wait.
                                lists.finish(0, pred, &mut counted);
                            }
                        }
                    }
                });
            }
        });
        let counts = lists.counts();
        assert_eq!((counts.made, counts.failed, counts.given_up), (3, 0, 0));
        assert_eq!(read.into_inner(), 3 * LEN);
        for pred in 1..4 {
            let list = lists.at_hand::<(u32, u32)>(0, ListKey::SoByP(pred));
            assert!(*list.unwrap() == sorted(LEN));
        }
        check(&lists);
    }

    /// Lists of all sizes asked for at random: the books are in order all the
    /// time, as `ask` checks, and the ones asked for most often are there.
    #[test]
    fn the_books_are_in_order_whatever_is_asked_for() {
        let lists = lists();
        lists.start_with(1 << 20);
        let mut x = 7u64;
        let mut hits = [0; 3];
        for _ in 0..6000 {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405);
            let of = [3, 30, 3000][(x >> 33) as usize % 3];
            let i = (x >> 40) as u32 % of;
            let len = LIST_CACHE_MIN_LEN + (i as usize * 991) % 9000;
            let key = match i % 3 {
                0 => ListKey::SoByP(i),
                1 => ListKey::SByPo(i, of),
                _ => set_key(i),
            };
            hits[(x >> 33) as usize % 3] += u32::from(ask(&lists, key, len));
            // And now and then a walk goes through what is there, or leaves it.
            let pred = (x >> 50) as u32 % 5;
            if (x >> 55).is_multiple_of(4) {
                lists.walks_through(0, pred);
            } else if let Some(right) = lists.gather(0, pred, len as u64) {
                right.keep(ByObjectRun {
                    pairs: vec![(1, 1); len],
                    from: (0, 0),
                    to_end: false,
                });
            }
            check(&lists);
        }
        assert!(hits[0] > 1500 && hits[2] < 500, "{hits:?}");
        // What was wanted long ago is forgotten.
        for i in 0..MOST_WANTED as u32 + 500 {
            ask(&lists, ListKey::SByPo(1, i), LIST_CACHE_MIN_LEN);
        }
    }

    /// A store that changed holds nothing, and a reader that began before the
    /// change neither gets nor leaves anything.
    #[test]
    fn a_new_epoch_empties_the_cache() {
        let lists = lists();
        for pred in 0..9 {
            ask(&lists, ListKey::SoByP(pred), THIRD);
        }
        ask(&lists, set_key(1), 0);
        // (Three of the lists, the last one as a guest, and the set.)
        assert_eq!(lists.counts().held, 5);
        let key = ListKey::SoByP(1);
        assert!(lists.holds(0, key) && !lists.holds(1, key));
        assert_eq!((lists.counts().held, lists.counts().bytes), (0, 0));
        let pairs = || vec![(7, 7); 5000];
        assert_eq!(lists.list(2, key, pairs).as_slice(), pairs());
        assert!(!lists.holds(1, key));
        assert_eq!(lists.list(1, key, || vec![(1, 1)]).as_slice(), [(1, 1)]);
        assert_eq!(
            lists.list(1, key, || vec![(1, 1); 5000]).as_slice()[0],
            (1, 1)
        );
        assert_eq!(
            lists.list(2, key, Vec::<(u32, u32)>::new).as_slice(),
            pairs()
        );
        assert_eq!(lists.price(2, 1, 5000), 0);
        check(&lists);
    }

    /// A walk by object may leave what it reads where a list of that length would
    /// be let in, and in the place of a shorter one it left before. Once a store
    /// has changed before anybody used that, others have to come by first.
    #[test]
    fn what_a_walk_leaves_is_let_in_by_use() {
        let lists = KeptLists::in_pieces(20, 8);
        const LEN: usize = 3000;
        lists.start_with(3 * (LEN * 8 + LIST_ENTRY_OVERHEAD));
        let run = |len: usize| ByObjectRun {
            pairs: vec![(1, 1); len],
            from: (0, 0),
            to_end: false,
        };
        let walk = |epoch: u64, pred: PredId, len: usize| {
            let right = lists.gather(epoch, pred, LEN as u64);
            let is_kept = right.map(|right| right.keep(run(len)));
            check(&lists);
            is_kept
        };
        let kept = |epoch| {
            lists.walks_through(epoch, 1);
            lists.by_object(epoch, 1).map_or(0, |run| run.pairs.len())
        };
        assert_eq!(walk(0, 1, 10), Some(false), "not worth it");
        assert_eq!((walk(0, 1, 2500), kept(0)), (Some(true), 2500));
        assert_eq!((walk(0, 1, 2400), kept(0)), (Some(true), 2500));
        assert_eq!((walk(0, 1, LEN), kept(0)), (Some(true), LEN));
        // One that goes further is not here, though it is shorter.
        for (last, to_end, is_here) in [(1, false, true), (2, false, false), (1, true, false)] {
            let right = lists.gather(0, 1, LEN as u64).unwrap();
            let further = ByObjectRun {
                pairs: vec![(1, last); 2500],
                from: (1, 0),
                to_end,
            };
            assert_eq!((right.keep(further), kept(0)), (is_here, LEN));
        }
        assert_eq!(lists.counts().gathered, 2);
        // One that gives up makes the next ones wait; and two nobody adds to a list.
        for before in [0, 2] {
            (0..before).for_each(|_| assert_eq!(walk(0, 9, LEN), None));
            lists.gather(0, 9, LEN as u64).unwrap().give_up();
        }
        lists.gather(0, 1, LEN as u64).unwrap().give_up();
        assert_eq!(walk(0, 1, LEN), Some(true));
        lists.gather(0, 1, LEN as u64).unwrap().give_up();
        assert_eq!((walk(0, 1, LEN), kept(0)), (None, LEN));
        // It was of use: the next epoch's first walk leaves its list, too. Then two
        // that nobody has used, one after the other.
        for (epoch, before) in [(1, 0), (2, 2), (3, 8)] {
            for _ in 0..before {
                assert_eq!(walk(epoch, 1, LEN), None, "epoch {epoch}");
            }
            assert_eq!(walk(epoch, 1, LEN), Some(true), "epoch {epoch}");
        }
        assert_eq!(kept(3), LEN);
        assert_eq!(walk(4, 1, LEN), Some(true));
        // Two others leave no room for a fourth one while they are in use.
        assert_eq!((walk(4, 2, LEN), walk(4, 3, LEN)), (Some(true), Some(true)));
        for _ in 0..5 {
            assert_eq!(walk(4, 4, LEN), None);
            // (Whoever only asks what is here does not use it.)
            assert!((1..=4).all(|pred| lists.by_object(4, pred).is_some() == (pred < 4)));
            (1..4).for_each(|pred| lists.walks_through(4, pred));
        }
        assert_eq!(walk(4, 4, LEN), None);
        assert_eq!(walk(4, 4, LEN), Some(true), "nobody has asked for 1 since");
        assert_eq!(kept(4), 0);
    }

    /// What a walk has left goes for a list that is read for the first time, until
    /// another walk has come to it: not for one that is short against it, nor for
    /// what the next walk leaves. Lists that nobody asks for any more go before it.
    #[test]
    fn what_a_walk_leaves_makes_room_until_it_is_used() {
        const LEN: usize = 30_000;
        let bytes = LEN * 8 + LIST_ENTRY_OVERHEAD;
        let (old, long) = (ListKey::SoByP(7), ListKey::SoByP(8));
        for (uses, len, goes) in [(0, LEN, true), (0, LEN / 5, false), (1, LEN, false)] {
            let lists = KeptLists::in_pieces(20, 8);
            // (Room for three of them.)
            lists.start_with(3 * bytes + 100);
            let leave = |pred: PredId| {
                let right = lists.gather(0, pred, LEN as u64)?;
                let run = ByObjectRun {
                    pairs: vec![(1, 1); LEN],
                    from: (0, 0),
                    to_end: true,
                };
                let is_kept = right.keep(run);
                check(&lists);
                Some(is_kept)
            };
            assert!(!ask(&lists, old, LEN));
            assert_eq!((leave(1), leave(2)), (Some(true), Some(true)));
            assert_eq!(leave(3), None, "the first ones cost as little");
            (0..uses).for_each(|_| (1..3).for_each(|pred| lists.walks_through(0, pred)));
            assert!(!ask(&lists, long, len));
            check(&lists);
            let here = |pred| lists.by_object(0, pred).is_some();
            assert_eq!(
                (here(1), here(2)),
                (!goes, true),
                "{uses} uses, {len} pairs"
            );
            assert!(stays(&lists, old));
            assert_eq!(stays(&lists, long), goes);
            if !goes {
                ask(&lists, long, len);
                assert!(stays(&lists, long) && !stays(&lists, old));
                assert!(here(1) && here(2));
            }
        }
    }

    /// Neither a list that a failed read cut short, nor a set made of one, is
    /// kept, and the statement hears of the error.
    #[test]
    fn what_a_failed_read_gave_is_not_kept() {
        use crate::store::read_scope::{note_read_error, ReadScope};
        let lists = lists();
        let key = ListKey::SoByP(1);
        let scope = ReadScope::enter();
        let got = lists.list(0, key, || {
            note_read_error("bad block");
            vec![(1, 1); 5000]
        });
        assert_eq!(got.as_slice().len(), 5000);
        assert_eq!(scope.take_error().as_deref(), Some("bad block"));
        let bits = Signature::new();
        let set = lists.entities(0, &bits, &mut || {
            note_read_error("another");
            vec![1; 5000]
        });
        assert_eq!(set.len(), 5000);
        assert_eq!(scope.take_error().as_deref(), Some("another"));
        assert_eq!(lists.counts().held, 0);
        assert!(!ask(&lists, key, 5000) && ask(&lists, key, 5000));
        assert_eq!(scope.take_error(), None);
    }
}
