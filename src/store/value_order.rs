//! The values of a predicate in the order `ORDER BY` puts them in.
//!
//! `ORDER BY DESC(?v) LIMIT 10` over a predicate with a million values looks
//! at each of them to find ten. The order of the values depends on the
//! predicate's distinct objects alone, so the stores that know when those
//! change keep it between queries: [`ValueOrders`], one type for the
//! in-memory store, the on-disk one and RocksDB. The query engine makes the
//! orders and reads them (`query::value_order`, `query::best_first`).
//!
//! # When one is made
//!
//! An order costs a look at every value, about as much as a query without it,
//! and helps only the queries after that one. So a predicate has an *account*:
//! a query that could have used an order pays into it what it cost instead,
//! and the first query to come when the price of the order has been paid makes
//! it. A predicate asked for once is never ordered, and what the orders cost
//! is never more than what the queries cost without them.
//!
//! A write that changes the predicate's values takes the order away. If it had
//! not saved its price by then, the next one has to be paid for four times
//! over, the one after that sixteen times, and so on ([`Account::raised`]):
//! where a write comes before every query, little is spent on orders, and ever
//! less. The accounts themselves outlive the writes; they decide what is worth
//! making, never what is true.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::model::id::{EntityLiteralId, PredId};
use crate::query::engine::FxBuildHasher;

/// The distinct objects of a predicate, in ascending `ORDER BY` order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ValueOrder {
    ids: Vec<EntityLiteralId>,
    /// Bit `i`: `ORDER BY` does not tell value `i` from the one before it
    /// (`7`, `07` and `7.0`).
    tied: Vec<u64>,
}

impl ValueOrder {
    /// The order of `ids`; bit `i` of `tied` says whether value `i` ties with
    /// the one before it.
    pub(crate) fn new(ids: Vec<EntityLiteralId>, tied: Vec<u64>) -> ValueOrder {
        debug_assert_eq!(tied.len(), ids.len().div_ceil(64));
        ValueOrder { ids, tied }
    }

    /// The values, the smallest first.
    pub fn ids(&self) -> &[EntityLiteralId] {
        &self.ids
    }

    /// Whether `ORDER BY` puts value `i` and the one before it in the same
    /// place.
    #[inline]
    pub fn ties_with_previous(&self, i: usize) -> bool {
        self.tied
            .get(i / 64)
            .is_some_and(|w| w >> (i % 64) & 1 != 0)
    }
}

/// What keeping an order of `values` values takes: its list, its bits, and the
/// entry around them.
fn bytes_of(values: usize) -> usize {
    values * size_of::<EntityLiteralId>() + values.div_ceil(64) * 8 + 256
}

/// The most bytes the orders of one [`ValueOrders`] may take together: about
/// four million values. (A bound per copy of the indexes, as that of the kept
/// group sizes; what a small named graph keeps is less than its indexes.)
const KEPT_ORDERS_BYTES: usize = 16 << 20;

/// The most predicates with an account.
const MOST_ACCOUNTS: usize = 1024;

/// How often the price may be raised ([`Account::raised`]): to a thousand times
/// what an order costs. That is little enough to spend on orders nobody uses,
/// and where the writes stop, the next one is not put off for ever.
const MOST_RAISED: u32 = 5;

/// The orders a store keeps for its queries, and the accounts of its
/// predicates (see the [module docs](self)). A store that is told of every
/// change of a predicate's distinct objects drops its order
/// ([`forget`](Self::forget)); one that only knows *that* something changed
/// names an epoch, which moves with every change, and all orders of an older
/// one go.
///
/// The orders are bounded by [`KEPT_ORDERS_BYTES`]. Two that are used in turn
/// never push each other out: a new one takes the place only of those nobody
/// asked for since its own account was opened. The lock is held to look
/// something up, never while an order is made. After a panic under it nothing
/// is kept any more.
#[derive(Default)]
pub(crate) struct ValueOrders(Mutex<Kept>);

#[derive(Default, Clone)]
struct Kept {
    /// The store's epoch the orders are of.
    epoch: u64,
    accounts: HashMap<PredId, Account, FxBuildHasher>,
    /// What the orders take ([`bytes_of`]).
    bytes: usize,
    /// How often an account was asked for.
    clock: u64,
}

/// What a predicate's queries paid for want of an order, and the order.
#[derive(Default, Clone)]
struct Account {
    /// What they paid since an order was last made, or tried.
    rent: u64,
    /// How often the price is multiplied by four: once more for each order that
    /// was gone before it had saved its price, or that could not be made.
    raised: u32,
    order: Option<Arc<ValueOrder>>,
    /// The price of `order`, and what it has saved.
    price: u64,
    saved: u64,
    /// When the first rent since then was paid, and when it was last asked
    /// for ([`Kept::clock`]).
    opened: u64,
    asked: u64,
}

impl Account {
    /// The order is gone; returns the bytes it took.
    fn close(&mut self) -> usize {
        let Some(gone) = self.order.take() else {
            return 0;
        };
        self.raised = if self.saved < self.price {
            (self.raised + 1).min(MOST_RAISED)
        } else {
            0
        };
        bytes_of(gone.ids.len())
    }
}

impl Kept {
    /// Drop the orders that are not of `epoch`; `false` when that is over
    /// already.
    fn is_of(&mut self, epoch: u64) -> bool {
        if epoch > self.epoch {
            self.epoch = epoch;
            self.bytes = 0;
            for account in self.accounts.values_mut() {
                account.close();
            }
        }
        epoch == self.epoch
    }

    /// The account of `pred`, asked for now.
    fn account(&mut self, pred: PredId) -> &mut Account {
        self.clock += 1;
        if self.accounts.len() >= MOST_ACCOUNTS && !self.accounts.contains_key(&pred) {
            let without = self.accounts.iter().filter(|(_, a)| a.order.is_none());
            let oldest = without.min_by_key(|(_, a)| a.asked).map(|(&p, _)| p);
            if let Some(oldest) = oldest {
                self.accounts.remove(&oldest);
            }
        }
        let account = self.accounts.entry(pred).or_default();
        account.asked = self.clock;
        account
    }

    /// The orders that may go for one of `bytes` for an account opened at
    /// `opened`, those asked for longest ago first; `None` if that is not
    /// enough.
    fn room_for(&self, bytes: usize, opened: u64) -> Option<Vec<PredId>> {
        let mut free = KEPT_ORDERS_BYTES.checked_sub(self.bytes)?;
        let mut idle: Vec<(u64, PredId, usize)> = Vec::new();
        for (&pred, a) in &self.accounts {
            if let Some(order) = a.order.as_ref().filter(|_| a.asked < opened) {
                idle.push((a.asked, pred, bytes_of(order.ids.len())));
            }
        }
        idle.sort_unstable();
        let mut gone = Vec::new();
        for (_, pred, taken) in idle {
            if free >= bytes {
                break;
            }
            free += taken;
            gone.push(pred);
        }
        (free >= bytes).then_some(gone)
    }
}

impl ValueOrders {
    /// The distinct objects of `pred` change.
    pub(crate) fn forget(&mut self, pred: PredId) {
        if let Ok(kept) = self.0.get_mut() {
            if let Some(account) = kept.accounts.get_mut(&pred) {
                kept.bytes -= account.close();
            }
        }
    }

    /// How many orders there are, and the bytes they take.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        self.0.lock().map_or((0, 0), |kept| {
            let orders = kept.accounts.values().filter(|a| a.order.is_some());
            (orders.count(), kept.bytes)
        })
    }
}

impl Clone for ValueOrders {
    /// For a copy of the store: the same orders, dropped by the changes of
    /// each on its own.
    fn clone(&self) -> ValueOrders {
        ValueOrders(Mutex::new(
            self.0.lock().map(|kept| kept.clone()).unwrap_or_default(),
        ))
    }
}

impl std::fmt::Debug for ValueOrders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kept = self.0.lock().map_or(0, |kept| {
            let orders = kept.accounts.values().filter(|a| a.order.is_some());
            orders.count()
        });
        f.debug_struct("ValueOrders").field("kept", &kept).finish()
    }
}

/// Where a store keeps the order of one predicate's values (see
/// [`TripleSource::value_order`](super::TripleSource::value_order)). Costs
/// are the query engine's, in entries of a posting list handed out.
pub struct KeptOrder<'s> {
    orders: &'s ValueOrders,
    epoch: u64,
    pred: PredId,
    lookup: u64,
    objects: Box<dyn Fn() -> Vec<EntityLiteralId> + 's>,
}

impl<'s> KeptOrder<'s> {
    /// The place for the order of the distinct objects of `pred`, which
    /// `objects` lists, in a store that is at `epoch` (0 for one that calls
    /// [`ValueOrders::forget`]) and takes the time of `lookup` entries to find
    /// the triples of one subject or object.
    pub(crate) fn new(
        orders: &'s ValueOrders,
        epoch: u64,
        pred: PredId,
        lookup: u64,
        objects: impl Fn() -> Vec<EntityLiteralId> + 's,
    ) -> KeptOrder<'s> {
        KeptOrder {
            orders,
            epoch,
            pred,
            lookup,
            objects: Box::new(objects),
        }
    }

    /// The predicate's distinct objects, ascending by id.
    pub(crate) fn objects(&self) -> Vec<EntityLiteralId> {
        (self.objects)()
    }

    /// The cost of a look-up.
    pub(crate) fn lookup(&self) -> u64 {
        self.lookup
    }

    /// The order, if it is there.
    pub(crate) fn get(&self) -> Option<Arc<ValueOrder>> {
        let mut kept = self.orders.0.lock().ok()?;
        if !kept.is_of(self.epoch) {
            return None;
        }
        kept.account(self.pred).order.clone()
    }

    /// Whether to make the order of `values` values now, at `price`: it has
    /// been paid for, and there is room for it. Once it has been paid for, the
    /// account begins anew: so no other query makes it at the same time, and
    /// none soon if this one does not get to [`put`](Self::put) it; and if
    /// there is no room, the orders nobody asks for from now on make some.
    pub(crate) fn is_due(&self, values: usize, price: u64) -> bool {
        let Ok(mut kept) = self.orders.0.lock() else {
            return false;
        };
        if !kept.is_of(self.epoch) {
            return false;
        }
        let account = kept.account(self.pred);
        let due = price.saturating_mul(1 << (2 * account.raised));
        if account.order.is_some() || account.rent < due.max(1) {
            return false;
        }
        account.rent = 0;
        let opened = account.opened;
        if kept.room_for(bytes_of(values), opened).is_none() {
            return false;
        }
        let account = kept.account(self.pred);
        account.raised = (account.raised + 1).min(MOST_RAISED);
        true
    }

    /// A query that could have used the order cost `rent` more without it.
    pub(crate) fn pay(&self, rent: u64) {
        if let Ok(mut kept) = self.orders.0.lock() {
            let now = kept.clock + 1;
            let account = kept.account(self.pred);
            if account.rent == 0 {
                account.opened = now;
            }
            account.rent = account.rent.saturating_add(rent);
        }
    }

    /// Keep `order`, made at `price` after [`is_due`](Self::is_due) said so.
    pub(crate) fn put(&self, order: &Arc<ValueOrder>, price: u64) {
        let Ok(mut kept) = self.orders.0.lock() else {
            return;
        };
        if !kept.is_of(self.epoch) {
            return;
        }
        let bytes = bytes_of(order.ids.len());
        let account = kept.account(self.pred);
        if account.order.is_some() {
            return;
        }
        let opened = account.opened;
        let Some(gone) = kept.room_for(bytes, opened) else {
            return;
        };
        for pred in gone {
            if let Some(other) = kept.accounts.get_mut(&pred) {
                kept.bytes -= other.close();
            }
        }
        kept.bytes += bytes;
        let account = kept.account(self.pred);
        account.order = Some(Arc::clone(order));
        account.raised = account.raised.saturating_sub(1);
        (account.price, account.saved) = (price, 0);
    }

    /// The order saved a query `saved`.
    pub(crate) fn credit(&self, saved: u64) {
        if let Ok(mut kept) = self.orders.0.lock() {
            let account = kept.account(self.pred);
            account.saved = account.saved.saturating_add(saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(values: usize) -> Arc<ValueOrder> {
        let ids = (0..values as u32).collect();
        Arc::new(ValueOrder::new(ids, vec![0; values.div_ceil(64)]))
    }

    /// The place of `pred` in `orders` at `epoch`.
    fn place(orders: &ValueOrders, epoch: u64, pred: PredId) -> KeptOrder<'_> {
        KeptOrder::new(orders, epoch, pred, 1, Vec::new)
    }

    /// What a query of `pred` does: use the order, or make it if it is due, or
    /// pay `rent`. Returns which.
    fn ask(orders: &ValueOrders, epoch: u64, pred: PredId, (rent, price): (u64, u64)) -> char {
        let kept = place(orders, epoch, pred);
        if kept.get().is_some() {
            kept.credit(rent);
            return 'u';
        }
        if kept.is_due(100, price) {
            kept.put(&order(100), price);
            kept.credit(rent);
            return 'm';
        }
        kept.pay(rent);
        '.'
    }

    fn asked(
        orders: &ValueOrders,
        epoch: u64,
        pred: PredId,
        n: usize,
        costs: (u64, u64),
    ) -> String {
        (0..n).map(|_| ask(orders, epoch, pred, costs)).collect()
    }

    /// The queries that came before have paid for an order: never the first
    /// makes it, and one that costs as much as five queries is made by the
    /// sixth. It is made once.
    #[test]
    fn an_order_is_made_once_its_price_is_paid() {
        let orders = ValueOrders::default();
        assert_eq!(asked(&orders, 0, 1, 8, (10, 50)), ".....muu");
        assert_eq!(asked(&orders, 0, 2, 4, (10, 1)), ".muu");
        assert_eq!(asked(&orders, 0, 3, 4, (0, 0)), "....", "nothing to gain");
        assert_eq!(orders.held(), (2, 2 * bytes_of(100)));
        // A copy of the store has them too, and drops them on its own.
        let mut copy = orders.clone();
        copy.forget(1);
        copy.forget(7);
        assert_eq!((copy.held().0, orders.held().0), (1, 2));
        assert!(place(&copy, 0, 1).get().is_none() && place(&orders, 0, 1).get().is_some());
    }

    /// Where the values change before each query, or each few of them, the
    /// orders cost less and less: each that was gone before it had saved its
    /// price makes the next four times as dear. One that has saved it does not.
    #[test]
    fn an_order_that_does_not_last_gets_dearer() {
        let mut orders = ValueOrders::default();
        let mut made = Vec::new();
        for query in 0..5000 {
            if ask(&orders, 0, 1, (10, 20)) == 'm' {
                made.push(query);
            }
            orders.forget(1);
        }
        // (After 2, 8, 32, … queries that paid; never after more than 2,048.)
        assert_eq!(made, [2, 11, 44, 173, 686, 2735, 4784]);
        // The same store told of an epoch, which moves with every write.
        let orders = ValueOrders::default();
        let makes = |epoch: &u64| ask(&orders, *epoch, 1, (10, 20)) == 'm';
        assert_eq!((0..5000).filter(makes).collect::<Vec<_>>(), made);

        let mut orders = ValueOrders::default();
        let rounds = (0..5).map(|_| {
            let round = asked(&orders, 0, 1, 6, (10, 20));
            orders.forget(1);
            round
        });
        assert_eq!(rounds.collect::<Vec<_>>(), ["..muuu"; 5]);
    }

    /// One that was begun and not finished — the query was cancelled, or gave
    /// it up — is not tried again soon.
    #[test]
    fn an_order_that_was_not_finished_gets_dearer() {
        let orders = ValueOrders::default();
        let mut tried = Vec::new();
        for query in 0..100 {
            let kept = place(&orders, 0, 1);
            if kept.is_due(100, 20) {
                assert!(!kept.is_due(100, 20), "by one query at a time");
                tried.push(query);
            } else {
                kept.pay(10);
            }
        }
        assert_eq!(tried, [2, 11, 44]);
    }

    /// The orders stay within their bound. One takes the place only of those
    /// nobody asked for since its own queries began: two that are used in turn
    /// do not push each other out.
    #[test]
    fn orders_in_use_are_not_pushed_out() {
        let large = KEPT_ORDERS_BYTES / 4 * 3 / 4;
        let orders = ValueOrders::default();
        let ask = |pred: PredId| {
            let kept = place(&orders, 0, pred);
            if kept.get().is_some() {
                return 'u';
            }
            if kept.is_due(large, 1) {
                kept.put(&order(large), 1);
                return 'm';
            }
            kept.pay(1);
            '.'
        };
        let turns = |n: usize| (0..n).map(|_| [1, 2].map(ask)).collect::<Vec<_>>();
        assert_eq!(
            turns(5),
            [['.', '.'], ['m', '.'], ['u', '.'], ['u', '.'], ['u', '.']]
        );
        assert_eq!(orders.held(), (1, bytes_of(large)));
        // The first one is not asked for any more: its room goes to the second,
        // which was paid for since.
        assert_eq!((0..3).map(|_| ask(2)).collect::<String>(), "muu");
        assert!(place(&orders, 0, 1).get().is_none());
        assert_eq!(orders.held(), (1, bytes_of(large)));
        // One beyond the bound is never due.
        let kept = place(&orders, 0, 4);
        kept.pay(1000);
        assert!(!kept.is_due(KEPT_ORDERS_BYTES, 1) && orders.held().0 == 1);
    }

    /// There are not more accounts than the bound allows, and those with an
    /// order stay.
    #[test]
    fn the_accounts_are_bounded() {
        let orders = ValueOrders::default();
        assert_eq!(asked(&orders, 0, 0, 3, (1, 1)), ".mu");
        for pred in 1..3 * MOST_ACCOUNTS as u32 {
            place(&orders, 0, pred).pay(1);
        }
        assert_eq!(orders.0.lock().unwrap().accounts.len(), MOST_ACCOUNTS);
        assert!(place(&orders, 0, 0).get().is_some());
    }

    /// An order is given for its own epoch only; one of an epoch that is over
    /// comes too late. After a panic under the lock there is none.
    #[test]
    fn an_order_is_kept_for_its_epoch() {
        let orders = ValueOrders::default();
        assert_eq!(asked(&orders, 5, 1, 3, (1, 1)), ".mu");
        assert!(place(&orders, 4, 1).get().is_none());
        assert!(place(&orders, 5, 1).get().is_some());
        assert!(place(&orders, 6, 1).get().is_none());
        assert!(place(&orders, 5, 1).get().is_none());
        place(&orders, 5, 1).put(&order(100), 1);
        assert!(!place(&orders, 5, 1).is_due(100, 1));
        assert_eq!(orders.held(), (0, 0));

        let orders = Arc::new(orders);
        let other = Arc::clone(&orders);
        let _ = std::thread::spawn(move || {
            let _held = other.0.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert_eq!(asked(&orders, 7, 1, 3, (1, 1)), "...");
        assert_eq!(ValueOrders::clone(&orders).held(), (0, 0));
    }

    #[test]
    fn ties_are_read_where_they_were_marked() {
        let order = ValueOrder::new((0..130).collect(), vec![1 << 1 | 1 << 63, 1, 1 << 1]);
        let tied = (0..200).filter(|&i| order.ties_with_previous(i));
        assert_eq!(tied.collect::<Vec<_>>(), [1, 63, 64, 129]);
    }
}
