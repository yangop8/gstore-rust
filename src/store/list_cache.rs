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

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::model::id::{EntityLiteralId, PredId, INVALID_PRED_ID};
use crate::signature::Signature;

use super::list_account::{ListAccounts, PairList, Walk};
use super::read_scope::noting_failure;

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

/// Which long list an entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ListKey {
    SByPo(PredId, EntityLiteralId),
    PsByO(EntityLiteralId),
    SoByP(PredId),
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
}

impl CachedList {
    fn bytes(&self) -> usize {
        LIST_ENTRY_OVERHEAD
            + match self {
                CachedList::Ids(v) => v.capacity() * 4,
                CachedList::Pairs(v) => v.capacity() * 8,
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
            CachedList::Pairs(_) => None,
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
            CachedList::Ids(_) => None,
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

/// The work counters of a store's kept lists: for tests and measurements, not
/// an API.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeptListCounts {
    /// Long lists read, because they were not held; of those of a full scan
    /// and of merges with a transaction's changes nothing is known.
    pub read: u64,
    /// Lists and sets that came to stay, since the store was opened.
    pub kept: u64,
    /// Lists and sets held now, and the bytes they are charged.
    pub held: usize,
    pub bytes: usize,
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
    /// A later time, and what they had [spent](Self::spent) until then. It is
    /// the next `since`, once they have spent as much again.
    mark: (u64, u64),
    /// How many of them there were since the store changed, and what they have
    /// spent together.
    readers: u32,
    spent: u64,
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
/// much on doing without it — and else read, used and dropped: that several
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
        self.clock += 1;
        held.asked = self.clock;
        held.uses = held.uses.saturating_add(1);
        self.order.insert(self.clock, key);
        Some(held.list.clone())
    }

    /// Whether `bytes` more fit in once the lists go that nobody has asked for
    /// since the one of `key` was asked for (none, if it never was); and how
    /// many lists it took to see that.
    fn has_place(&self, key: ListKey, bytes: usize) -> (bool, u64) {
        if bytes > self.budget {
            return (false, 0);
        }
        let mut lacking = (self.bytes + bytes).saturating_sub(self.budget);
        let since = self.wanted.get(&key).map_or(0, |w| w.since);
        let mut looked = 0;
        for (&asked, old) in &self.order {
            if lacking == 0 || asked >= since {
                break;
            }
            looked += 1;
            lacking = lacking.saturating_sub(self.lists[old].list.bytes());
        }
        (lacking == 0, looked)
    }

    /// What the readers of the list of `key`, which costs `price`, still have
    /// to spend before it is read and let in, given that it has a place, and if
    /// that is not more than the price. Reading it, too, counts, for the price.
    fn due(&self, key: ListKey, price: u64) -> Option<u64> {
        let paid = self.wanted.get(&key).map_or(0, |w| w.paid);
        let due = self.needed(key, price).saturating_sub(paid);
        (due <= price).then_some(due)
    }

    /// What is still [due](Self::due) for the list of `key`, of so many `bytes`,
    /// for a reader that may read it for that; but never less than a
    /// [part](LEAST_PART) of its `price`. `None` where it would not be let in.
    fn offer(&mut self, key: ListKey, bytes: usize, price: u64) -> Option<u64> {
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
        let due = due.map(|due| due.max(price / LEAST_PART));
        if let Some(wanted) = self.wanted.get_mut(&key) {
            wanted.offered = due.is_some_and(|due| due < price);
        }
        due
    }

    /// `list`, which is not here, was read at a cost of `price`. Whether it
    /// was let in.
    fn put(&mut self, key: ListKey, list: CachedList, price: u64) -> bool {
        let bytes = list.bytes();
        let is_let_in = self.bytes + bytes <= self.budget
            || (self.due(key, price).is_some() && self.has_place(key, bytes).0);
        if !is_let_in {
            if self.wanted.get(&key).is_some_and(|w| w.offered) {
                // It had a place, and its reader used what was in that.
                self.learn(key, true);
                let clock = self.clock;
                let wanted = self.wanted_mut(key);
                (wanted.paid, wanted.mark) = (0, (clock, wanted.spent));
            }
            self.pay(key, bytes, price, price, 0);
            return false;
        }
        while self.bytes + bytes > self.budget {
            let Some((_, old)) = self.order.pop_first() else {
                break;
            };
            self.push_out(old);
        }
        // Its readers have bought it if they had paid for a part before, be it
        // that the last one did, too: it may have tried to do without it.
        let is_bought = self.due(key, price).is_some_and(|due| due < price);
        let wanted = self.wanted.remove(&key);
        self.clock += 1;
        self.bytes += bytes;
        self.order.insert(self.clock, key);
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
        let wanted = self.wanted_mut(key);
        wanted.offered = false;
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
            mark: (self.clock, 0),
            readers: 0,
            spent: 0,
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
    /// bought for more than it has spared its readers has to wait longer.
    fn clear(&mut self) {
        let lists = std::mem::take(&mut self.lists);
        for (key, old) in lists.into_iter().filter(|(_, old)| old.rent > 0) {
            self.learn(key, !old.has_paid_off());
        }
        self.wanted.clear();
        self.order.clear();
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
    /// See [`KeptLists::counts`].
    read: u64,
    kept: u64,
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
            read: 0,
            kept: 0,
        }
    }

    /// Whether `epoch`, which a reader has read from the store, is that of the
    /// cache: a cache of an older one is emptied, but not for a reader that is
    /// behind.
    fn is_of(&mut self, epoch: u64) -> bool {
        if self.epoch < epoch {
            self.epoch = epoch;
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
        self.put(key, guest.list.clone(), guest.price);
        Some(guest.list)
    }

    /// Keep `list`, which was just read at a cost of `price`.
    fn read(&mut self, epoch: u64, key: ListKey, list: CachedList, price: u64) {
        if let (CachedList::Pairs(pairs), ListKey::SoByP(pred)) = (&list, key) {
            let first = pairs.first().map_or(0, |x| x.0);
            self.accounts.read(epoch, pred, first);
        }
        if !self.holds(key) {
            // (Else another reader has read it at the same time.)
            self.put(key, list, price);
        }
    }

    /// Keep `list`, which is not here and cost `price` when it was read: on its
    /// shelf if it is let in, else as a guest if there is room.
    fn put(&mut self, key: ListKey, list: CachedList, price: u64) {
        let is_let_in = self.shelf(&key).put(key, list.clone(), price);
        self.kept += u64::from(is_let_in);
        if !is_let_in && !matches!(key, ListKey::Entities(_)) {
            self.guest = Some(Guest { key, list, price });
        }
        let room = self.lists.budget + self.sets.budget;
        let left = room - (self.lists.bytes + self.sets.bytes);
        self.guest.take_if(|guest| guest.list.bytes() > left);
    }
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
pub(crate) struct KeptLists {
    /// What reading and sorting a pair costs, see
    /// [`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost).
    per_pair: u64,
    /// What of that is left to the reader that reads the list, however much was
    /// spent on look-ups in its place.
    left_per_pair: u64,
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
            cache: Mutex::new(ListCache::new(LIST_CACHE_BYTES)),
        }
    }

    fn cache(&self) -> MutexGuard<'_, ListCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pair list of `pred`, `pairs` long, as this store reads it, and what
    /// is still due for it. (That of [`INVALID_PRED_ID`] stands for all triples
    /// together, which are never kept.)
    pub(crate) fn pair_list(&self, epoch: u64, pred: PredId, pairs: u64) -> PairList {
        let mut list = PairList {
            pred,
            pairs,
            per_pair: self.per_pair,
            due: None,
        };
        if let Some(bytes) = kept_bytes(pred, pairs) {
            let mut cache = self.cache();
            if cache.is_of(epoch) {
                let price = list.cost();
                list.due = cache.lists.offer(ListKey::SoByP(pred), bytes, price);
            }
        }
        list
    }

    /// The readers of the pair list of `pred`, `pairs` long and not here, have
    /// spent `cost` on looking up what they needed of it.
    pub(crate) fn pay(&self, epoch: u64, pred: PredId, pairs: u64, cost: u64) {
        let left = pairs.saturating_mul(self.left_per_pair);
        self.spent(epoch, pred, pairs, cost, left);
    }

    /// They have spent `cost` on doing without it: that counts
    /// [`LOOKUP_WEIGHT`] times, and pays for it but for the last `left`.
    fn spent(&self, epoch: u64, pred: PredId, pairs: u64, cost: u64, left: u64) {
        let Some(bytes) = kept_bytes(pred, pairs) else {
            return;
        };
        let mut cache = self.cache();
        if cache.is_of(epoch) {
            let price = pairs.saturating_mul(self.per_pair);
            let cost = cost.saturating_mul(LOOKUP_WEIGHT);
            let key = ListKey::SoByP(pred);
            cache.lists.pay(key, bytes, cost, price, left);
        }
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
        cache.read(epoch, key, T::cached(Arc::clone(&list)), price);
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
            cache.read(epoch, key, CachedList::Ids(Arc::clone(&set)), price);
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

    /// The reader of `walk`, over the subjects of `list`, ended it.
    pub(crate) fn ended(&self, epoch: u64, list: &PairList, walk: &Walk) {
        self.cache().accounts.ended(epoch, list, walk);
        self.spent(epoch, list.pred, list.pairs, walk.spent, 0);
    }

    /// `list` is read for the reader of `walk`, which was cut, or never made a
    /// step.
    pub(crate) fn cut(&self, epoch: u64, list: &PairList, walk: &Walk) {
        self.cache().accounts.cut(epoch, list, walk);
        self.spent(epoch, list.pred, list.pairs, walk.spent, 0);
    }

    /// What there is and what was done so far.
    pub(crate) fn counts(&self) -> KeptListCounts {
        let cache = self.cache();
        let guest = cache.guest.as_ref().map_or(0, |guest| guest.list.bytes());
        KeptListCounts {
            read: cache.read,
            kept: cache.kept,
            held: cache.lists.lists.len() + cache.sets.lists.len() + usize::from(guest > 0),
            bytes: cache.lists.bytes + cache.sets.bytes + guest,
        }
    }

    /// Forget everything, and give the lists `bytes` of room from now on, and
    /// the sets no more than that. For tests and measurements.
    pub(crate) fn start_with(&self, bytes: usize) {
        *self.cache() = ListCache::new(bytes);
    }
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
                assert_eq!(shelf.lists[key].asked, *asked);
            }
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
