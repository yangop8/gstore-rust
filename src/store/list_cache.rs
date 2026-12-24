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
/// sake of the sets it also uses.
pub(crate) const SET_CACHE_BYTES: usize = 16 << 20;

/// Bytes charged per kept list on top of its entries: its key, twice, and
/// its place in the map.
pub(crate) const LIST_ENTRY_OVERHEAD: usize = 512;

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
    /// Lists and sets taken in, since the store was opened.
    pub kept: u64,
    /// Lists and sets held now, and the bytes they are charged.
    pub held: usize,
    pub bytes: usize,
}

/// Lists that share a budget: what was asked for least recently makes room
/// for another.
struct Shelf {
    budget: usize,
    bytes: usize,
    /// Counts the times a list was asked for, or added.
    asked: u64,
    /// The keys by when that last was; the first is the next to go.
    order: BTreeMap<u64, ListKey>,
    /// The lists, with their places in `order`.
    lists: HashMap<ListKey, (CachedList, u64)>,
}

impl Shelf {
    fn new(budget: usize) -> Shelf {
        Shelf {
            budget,
            bytes: 0,
            asked: 0,
            order: BTreeMap::new(),
            lists: HashMap::new(),
        }
    }

    fn get(&mut self, key: ListKey) -> Option<CachedList> {
        let (list, place) = self.lists.get_mut(&key)?;
        // (The list asked for last has its place already.)
        if *place != self.asked {
            self.order.remove(place);
            self.asked += 1;
            *place = self.asked;
            self.order.insert(*place, key);
        }
        Some(list.clone())
    }

    /// `false`: it is here already, or longer than the budget.
    fn put(&mut self, key: ListKey, list: CachedList) -> bool {
        let bytes = list.bytes();
        if bytes > self.budget || self.lists.contains_key(&key) {
            return false;
        }
        while self.bytes + bytes > self.budget {
            let Some((_, old)) = self.order.pop_first() else {
                break;
            };
            if let Some((gone, _)) = self.lists.remove(&old) {
                self.bytes -= gone.bytes();
            }
        }
        self.asked += 1;
        self.bytes += bytes;
        self.order.insert(self.asked, key);
        self.lists.insert(key, (list, self.asked));
        true
    }

    fn clear(&mut self) {
        *self = Shelf::new(self.budget);
    }
}

/// The long lists of a store, read once and kept until it changes (see the
/// [module docs](self)). Lists shorter than [`LIST_CACHE_MIN_LEN`] never are.
/// An answer from the cache is the very list the read gave, so results and
/// their order do not change.
///
/// Bounded by [`LIST_CACHE_BYTES`] for the lists and [`SET_CACHE_BYTES`] for
/// the sets; what was asked for least recently goes first. (Not what is the
/// cheapest to read again: once a set is kept, the dear lists it was made of
/// are out of use, and would hold their places against the pair lists its
/// query goes on to read.)
struct ListCache {
    epoch: u64,
    lists: Shelf,
    sets: Shelf,
    accounts: ListAccounts,
    /// See [`KeptLists::counts`].
    read: u64,
    kept: u64,
}

impl ListCache {
    /// With `budget` bytes for the lists, and no more for the sets.
    fn new(budget: usize) -> ListCache {
        ListCache {
            epoch: 0,
            lists: Shelf::new(budget),
            sets: Shelf::new(SET_CACHE_BYTES.min(budget)),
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

    /// Whether to [`put`](Self::put) the pair list of `pred`, `pairs` long,
    /// which a reader took in place of lookups: where there is room for it, or
    /// others have to make some once, when it is
    /// [wanted again](ListAccounts::wanted_again). After that the ones that
    /// are here stay. (Lists that do not fit in together and are wanted in
    /// turns would push each other out each time, and none would ever be
    /// here.)
    fn has_place(&mut self, epoch: u64, pred: PredId, pairs: usize) -> bool {
        self.lists.bytes + LIST_ENTRY_OVERHEAD + pairs * 8 <= self.lists.budget
            || self.accounts.wanted_again(epoch, pred)
    }

    /// Keep `list`, if there is room for it.
    fn put(&mut self, epoch: u64, key: ListKey, list: CachedList) -> bool {
        let first = match &list {
            CachedList::Pairs(pairs) => pairs.first().map_or(0, |x| x.0),
            CachedList::Ids(_) => 0,
        };
        let kept = self.shelf(&key).put(key, list);
        self.kept += u64::from(kept);
        if let (true, ListKey::SoByP(pred)) = (kept, key) {
            self.accounts.read(epoch, pred, first, true);
        }
        kept
    }
}

/// The lists a store has read and what its readers have spent without one
/// (see the [module docs](self)). The guard of what is inside is never held
/// while a list is read or visited: concurrent readers do not queue on that,
/// and may read through the cache themselves.
pub(crate) struct KeptLists {
    /// What reading and sorting a pair costs, see
    /// [`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost).
    per_pair: u64,
    cache: Mutex<ListCache>,
}

impl KeptLists {
    /// No lists yet, of a store that reads a pair for `per_pair`.
    pub(crate) fn new(per_pair: u64) -> KeptLists {
        KeptLists {
            per_pair,
            cache: Mutex::new(ListCache::new(LIST_CACHE_BYTES)),
        }
    }

    fn cache(&self) -> MutexGuard<'_, ListCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pair list of `pred`, `pairs` long, as this store reads it. (That of
    /// [`INVALID_PRED_ID`] stands for all triples together, which are never
    /// kept.)
    pub(crate) fn pair_list(&self, pred: PredId, pairs: u64) -> PairList {
        let longest = self
            .cache()
            .lists
            .budget
            .saturating_sub(LIST_ENTRY_OVERHEAD)
            / 8;
        PairList {
            pred,
            pairs,
            per_pair: self.per_pair,
            kept: pred != INVALID_PRED_ID
                && (LIST_CACHE_MIN_LEN as u64..=longest as u64).contains(&pairs),
        }
    }

    /// The list of `key` if it is here, for a reader that uses it now.
    pub(crate) fn at_hand<T: Entry>(&self, epoch: u64, key: ListKey) -> Option<Arc<Vec<T>>> {
        let mut cache = self.cache();
        if !cache.is_of(epoch) {
            return None;
        }
        cache.shelf(&key).get(key).and_then(T::lent)
    }

    /// Whether the list of `key` is here. Asking does not count as using it.
    pub(crate) fn holds(&self, epoch: u64, key: ListKey) -> bool {
        let mut cache = self.cache();
        cache.is_of(epoch) && cache.shelf(&key).lists.contains_key(&key)
    }

    /// The list of `key`: from the cache, or `read` — and then kept if it is
    /// long, unless a read failed (it may be cut short).
    pub(crate) fn list<T: Entry>(
        &self,
        epoch: u64,
        key: ListKey,
        read: impl FnOnce() -> Vec<T>,
    ) -> Listed<T> {
        match self.at_hand(epoch, key) {
            Some(list) => Listed::Cached(list),
            None => self.read(epoch, key, read, |_, _| true),
        }
    }

    /// The pair list of `pred` for a reader that takes it in place of
    /// look-ups: kept as [`ListCache::has_place`] says.
    pub(crate) fn pairs_for_lookups(
        &self,
        epoch: u64,
        pred: PredId,
        read: impl FnOnce() -> Vec<(u32, u32)>,
    ) -> Listed<(u32, u32)> {
        let key = ListKey::SoByP(pred);
        match self.at_hand(epoch, key) {
            Some(list) => Listed::Cached(list),
            None => self.read(epoch, key, read, |cache, pairs| {
                cache.has_place(epoch, pred, pairs)
            }),
        }
    }

    /// `read` the list of `key`, and keep it if it is long and `keep`, given
    /// its length, says so.
    fn read<T: Entry>(
        &self,
        epoch: u64,
        key: ListKey,
        read: impl FnOnce() -> Vec<T>,
        keep: impl FnOnce(&mut ListCache, usize) -> bool,
    ) -> Listed<T> {
        let (mut list, failed) = noting_failure(read);
        if list.len() < LIST_CACHE_MIN_LEN || failed {
            return Listed::Read(list);
        }
        list.shrink_to_fit();
        let mut cache = self.cache();
        cache.read += 1;
        if !cache.is_of(epoch) || !keep(&mut cache, list.len()) {
            return Listed::Read(list);
        }
        let list = Arc::new(list);
        if cache.put(epoch, key, T::cached(Arc::clone(&list))) {
            return Listed::Cached(list);
        }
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
            cache.put(epoch, key, CachedList::Ids(Arc::clone(&set)));
        }
        set
    }

    /// What the pair list of `pred`, `pairs` long, costs a reader at `epoch`
    /// that could do without it
    /// ([`TripleSource::pair_list_cost`](super::TripleSource::pair_list_cost)):
    /// nothing when it is here, else its [price](ListAccounts::price).
    pub(crate) fn price(&self, epoch: u64, pred: PredId, pairs: u64) -> u64 {
        if self.holds(epoch, ListKey::SoByP(pred)) {
            return 0;
        }
        let list = self.pair_list(pred, pairs);
        self.cache().accounts.price(epoch, &list)
    }

    /// The walk that a reader of `list`, which is not here, may make before it
    /// is read ([`ListAccounts::walk`]).
    pub(crate) fn walk(&self, epoch: u64, list: &PairList, after: usize) -> Walk {
        self.cache().accounts.walk(epoch, list, after)
    }

    /// The reader of `walk`, over the subjects of `list`, ended it.
    pub(crate) fn ended(&self, epoch: u64, list: &PairList, walk: &Walk) {
        self.cache().accounts.ended(epoch, list, walk);
    }

    /// `list` is read for the reader of `walk`, which was cut, or never made a
    /// step.
    pub(crate) fn cut(&self, epoch: u64, list: &PairList, walk: &Walk) {
        self.cache().accounts.cut(epoch, list, walk);
    }

    /// `list` was read and is not kept: it starts with the subject `first`.
    pub(crate) fn starts_with(&self, epoch: u64, list: &PairList, first: EntityLiteralId) {
        self.cache().accounts.read(epoch, list.pred, first, false);
    }

    /// What there is and what was done so far.
    pub(crate) fn counts(&self) -> KeptListCounts {
        let cache = self.cache();
        KeptListCounts {
            read: cache.read,
            kept: cache.kept,
            held: cache.lists.lists.len() + cache.sets.lists.len(),
            bytes: cache.lists.bytes + cache.sets.bytes,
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

    fn lists() -> KeptLists {
        KeptLists::new(20)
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
            let bytes: usize = shelf.lists.values().map(|(list, _)| list.bytes()).sum();
            assert_eq!(shelf.bytes, bytes);
            assert!(bytes <= shelf.budget);
            assert_eq!(shelf.order.len(), shelf.lists.len());
        }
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
        assert!(!ask(&lists, set_key(2), half));
        assert_eq!(lists.counts().held, 5);
        for _ in 0..2 {
            assert!(!ask(&lists, set_key(3), SET_CACHE_BYTES / 4));
        }
        assert_eq!(lists.counts().held, 5);
    }

    /// The list that is not asked for goes first, not the one that was read
    /// first.
    #[test]
    fn a_list_in_use_outlives_one_that_is_not() {
        let lists = lists();
        let used = ListKey::SoByP(100);
        ask(&lists, used, THIRD);
        for pred in 0..20 {
            ask(&lists, ListKey::SoByP(pred), THIRD);
            assert!(ask(&lists, used, THIRD), "after {pred}");
        }
    }

    /// A query makes a set of the subjects of two predicates, which it does
    /// not ask for again, and then reads their pair lists, which just fit:
    /// from the second time on it reads nothing.
    #[test]
    fn what_a_set_was_made_of_makes_room() {
        let lists = lists();
        for round in 0..3 {
            if !ask(&lists, set_key(1), 1 << 19) {
                assert_eq!(round, 0);
                for p in [1, 2] {
                    ask(&lists, ListKey::SubsByP(p), 1 << 21);
                }
            }
            for (p, len) in [(1, 7 << 18), (2, 3 << 21)] {
                let held = ask(&lists, ListKey::SoByP(p), len);
                assert_eq!(held, round > 0, "round {round}, list {p}");
            }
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
        assert_eq!(lists.counts().held, 4);
        let key = ListKey::SoByP(8);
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
        assert_eq!(lists.price(2, 8, 5000), 0);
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
