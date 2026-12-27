//! The triples of one predicate of a [`DiskStore`] in the order of their
//! objects ([`TripleSource::by_object`](crate::store::TripleSource::by_object)):
//! a cursor over its keys `(p, o, s)` in the POS tree.
//!
//! A reader that goes from triple to triple ([`ByObject::seek`]) is given them
//! out of the pages of the page cache. One that means to go through all of the
//! predicate ([`ByObject::in_blocks`]) is so at first, too: many a walk is at
//! its end after a few triples. When it has gone on from leaf to leaf for a while
//! it is given blocks of many leaves; and those are read past the cache where
//! there is no room in it for the predicate and the one it is compared with, once
//! the walk has gone further than most, or where what it reads is to be kept
//! otherwise. That takes half as long for a triple that is not in the cache, and
//! what this holds stays there.
//!
//! What such a walk reads in blocks is *gathered*, where the store has
//! [room](KeptLists::gather) to keep it: the leaves come in the order of the
//! list, so it is there as soon as they are read, without a sort. No walk reads
//! more than it needs for that. What it leaves is a [`ByObjectRun`]: the triples
//! from one on to another, those included that came one by one at the start, as a
//! rule all the predicate has, or fewer where the walk ended before that did. The
//! next walk goes through that in memory, and reads what lies before and behind
//! it, to leave a longer one.

use std::io;
use std::sync::Arc;

use crate::error::Result;
use crate::model::id::{EntityLiteralId, PredId};
use crate::query::candidates::gallop;
use crate::store::list_cache::{ByObjectRun, Gathering, KeptLists};
use crate::store::read_scope::note_read_error;
use crate::store::{BlocksByObject, ByObject, PartByObject};

use super::bptree::LeafCursor;
use super::store::{key3, DiskStore};

/// An object and a subject.
type Pair = (EntityLiteralId, EntityLiteralId);

/// How many triples are decoded at once: after a search of the tree the
/// least, then twice as many each time up to the most (more than a leaf has).
/// Then a walk in blocks reads past the cache.
const LEAST: usize = 16;
const MOST: usize = 1024;

/// The most triples in a block that is read past the cache: the store is locked
/// for so long, less than a tenth of a millisecond. And about as many as come out
/// of the cache at once.
const MOST_BLOCK: usize = 1 << 14;
const MOST_CACHED: usize = 1 << 12;

/// More triples than a leaf holds: a block ends with one.
const LEAF: usize = 256;

/// How many triples of a long predicate are read through the page cache first,
/// two hundred leaves: a walk that ends within them finds them there again.
const NEAR: usize = 1 << 15;

/// About as many triples are read in the time of a search: one that needs fewer of
/// them than one in so many searches for each.
const FAR: usize = 128;

/// The costs of [`ByObject`]. Measured, a triple of the walk took a fifth to a
/// tenth of the time of a pair of a list that is read, copied and sorted, and
/// one far off a third of an SPO look-up of a scattered subject, or as long as
/// one of a neighbour.
const STEP_COST: u64 = 4;
const SEEK_COST: u64 = 64;

/// The same in memory.
const KEPT_STEP_COST: u64 = 1;
const KEPT_SEEK_COST: u64 = 8;

/// A walk that gathers may come past this many triples that its reader does not
/// ask for, and one for so many that it does, before it gives that up and
/// searches.
const PASSED: usize = 1024;
const PER_PASSED: usize = 4;

/// See the module docs. The triples are decoded a batch at a time: the pager
/// is locked for a batch, never while the caller has control, and within a
/// batch the next triple is a few comparisons away.
pub(super) struct PosOrder<'a> {
    store: &'a DiskStore,
    pred: PredId,
    /// Where lists are kept, and the epoch of the store; until the walk has asked
    /// for room there.
    lists: Option<(&'a KeptLists, u64)>,
    /// What an earlier walk has left, and the position in it. The reader is `in`
    /// it, or in `batch`. `unused`: where that is kept, until the walk comes to it.
    kept: Option<Arc<ByObjectRun>>,
    unused: Option<(&'a KeptLists, u64)>,
    kept_at: usize,
    in_kept: bool,
    /// Behind the last triple of `batch` (`None`: not started, or read past the
    /// cache).
    cursor: Option<LeafCursor>,
    /// Triples read, and the position in them.
    batch: Vec<Pair>,
    at: usize,
    /// How many to read next.
    size: usize,
    /// No triple follows the ones in `batch`.
    ended: bool,
    /// The reader takes blocks; or did, and goes from triple to triple now, since
    /// there is little near those it asks for. (So many triples were read, by so
    /// many searches.)
    in_blocks: bool,
    in_steps: bool,
    pub(super) read: usize,
    /// How many were read last, and how many of them the reader had a use for.
    fresh: usize,
    used: usize,
    pub(super) searches: usize,
    gathered: Option<Gathered<'a>>,
    /// What a reader of blocks was given before anything is gathered: all triples
    /// from `lead_from` on, where the walk began. Until one is left out.
    lead: Option<Vec<Pair>>,
    lead_from: Pair,
    /// How many batches were read.
    #[cfg(test)]
    pub(super) batches: usize,
}

/// `batch` holds all triples from one on that the walk came to, and they are to
/// be kept.
struct Gathered<'a> {
    right: Gathering<'a>,
    /// How many triples the predicate has.
    pairs: usize,
    /// The first of them is the first one from here on.
    from: Pair,
    /// How many of them the reader did not ask for.
    passed: usize,
    /// What was read before the first of them.
    before: usize,
}

/// The pair as one number, in the order of the tree: that takes one comparison.
#[inline]
fn number((object, subject): Pair) -> u64 {
    u64::from(object) << 32 | u64::from(subject)
}

/// The least pair behind `pair`, if there is any.
fn behind((object, subject): Pair) -> Option<Pair> {
    match subject.checked_add(1) {
        Some(subject) => Some((object, subject)),
        None => object.checked_add(1).map(|object| (object, 0)),
    }
}

impl<'a> PosOrder<'a> {
    pub(super) fn new(store: &'a DiskStore, pred: PredId) -> PosOrder<'a> {
        PosOrder {
            store,
            pred,
            lists: None,
            kept: None,
            unused: None,
            kept_at: 0,
            in_kept: false,
            cursor: None,
            batch: Vec::new(),
            at: 0,
            size: LEAST,
            ended: false,
            in_blocks: false,
            in_steps: false,
            read: 0,
            fresh: 0,
            used: 0,
            searches: 0,
            gathered: None,
            lead: None,
            lead_from: (0, 0),
            #[cfg(test)]
            batches: 0,
        }
    }

    /// A walk that uses what an earlier one has left in `lists`, those of `store`
    /// at `epoch`, and may leave there what it reads.
    pub(super) fn keeping(
        store: &'a DiskStore,
        pred: PredId,
        lists: &'a KeptLists,
        epoch: u64,
    ) -> PosOrder<'a> {
        PosOrder {
            lists: Some((lists, epoch)),
            unused: Some((lists, epoch)),
            kept: lists.by_object(epoch, pred),
            ..PosOrder::new(store, pred)
        }
    }

    /// The average of what a triple costs that was `kept` and one `read`.
    fn cost(&self, kept: u64, read: u64) -> u64 {
        let Some(run) = &self.kept else {
            return read;
        };
        let pairs = self.store.pred_num(self.pred).max(1) as u64;
        let here = (run.pairs.len() as u64).min(pairs);
        (kept * here + read * (pairs - here)).div_ceil(pairs)
    }

    /// What the walk would have cost up to here with nothing kept.
    pub(super) fn cost_so_far(&self) -> u64 {
        (self.read + self.kept_at) as u64 * STEP_COST + self.searches as u64 * SEEK_COST
    }

    /// Go to the first triple that is not before `from`. Whether there is one.
    fn go_to(&mut self, from: Pair, cancelled: &dyn Fn() -> bool) -> bool {
        // The next leaf is tried once: where the triples sought are far apart,
        // the leaves between them are not read.
        let mut follow = true;
        loop {
            let kept = self.kept.as_ref().filter(|run| run.covers(from));
            // (What is gathered is to go on up to there without a gap.)
            self.in_kept = kept.is_some() && self.gathered.is_none();
            if let (Some(run), true) = (kept, self.in_kept) {
                if let Some((lists, epoch)) = self.unused.take() {
                    lists.walks_through(epoch, self.pred);
                }
                self.kept_at = gallop(&run.pairs, self.kept_at, |&t| t < from);
                return self.kept_at < run.pairs.len();
            }
            if self.batch.last().is_some_and(|&last| last >= from) {
                self.at = gallop(&self.batch, self.at, |&t| t < from);
                return true;
            }
            if self.ended {
                return false;
            }
            let read = self.read;
            if let Err(e) = self.fill(from, std::mem::take(&mut follow), cancelled) {
                note_read_error(format_args!("kvstore read failed: {e}"));
                self.end_here();
            }
            (self.fresh, self.used) = (self.read - read, 0);
        }
    }

    /// The first triple from `from` on, if there is one where the reader is: most
    /// of those asked for one by one are a few triples further on.
    #[inline]
    fn next_here(&mut self, from: Pair) -> Option<Pair> {
        let (triples, at) = match &self.kept {
            Some(run) if self.in_kept => (&run.pairs, &mut self.kept_at),
            _ => (&self.batch, &mut self.at),
        };
        let from = number(from);
        if triples.last().is_none_or(|&last| number(last) < from) {
            return None;
        }
        *at = gallop(triples, *at, |&t| number(t) < from);
        triples.get(*at).copied()
    }

    /// There is nothing more to be read, or nobody to read it for.
    fn end_here(&mut self) {
        (self.gathered, self.kept) = (None, None);
        self.batch = Vec::new();
        self.at = 0;
        self.ended = true;
    }

    /// The triples from the one the walk is at.
    fn here(&self) -> &[Pair] {
        match &self.kept {
            Some(run) if self.in_kept => &run.pairs[self.kept_at..],
            _ => &self.batch[self.at..],
        }
    }

    /// Read a batch from `from` on, the one before having no triple that is not
    /// before it: in the same leaf, in the next one if that is allowed
    /// (`follow`; it may all be before `from`), else after a search.
    fn fill(&mut self, from: Pair, follow: bool, cancelled: &dyn Fn() -> bool) -> Result<()> {
        #[cfg(test)]
        {
            self.batches += 1;
        }
        let few = match self.in_steps {
            // (Decoding more than that takes longer than to come here again.)
            true => self.fresh >= LEAST * self.used.max(1),
            false => self.in_blocks && self.fresh > FAR * self.used.max(1),
        };
        if few {
            // (What is read from here on is not all that the predicate has there.)
            self.size = LEAST;
            self.stop_gathering();
        }
        if self.in_steps {
            // (It would grow with all that the reader comes past.)
            self.lead = None;
        }
        if self.in_blocks && self.size > MOST {
            if let Some((lists, epoch)) = self.lists.take() {
                self.start_gathering(lists, epoch, from);
            }
            let is_past = self.gathered.is_some() || self.read > NEAR && !self.is_small();
            if is_past && self.fill_block(from, cancelled)? {
                return Ok(());
            }
        }
        debug_assert!(self.gathered.is_none(), "the batch is all that is kept");
        let (tree, pager) = self.store.pos_index();
        let (pred, key) = (self.pred, key3(self.pred, from.0, from.1));
        // Out of `self` while in use: a read error leaves no cursor behind.
        let mut last = self.cursor.take();
        let near = match &mut last {
            Some(cursor) if cursor.at_leaf_end() => follow,
            // (Rather a few triples nobody asked for than a gap.)
            Some(_) if self.lead.is_some() => true,
            Some(cursor) => cursor.seek_in_leaf(&key)?,
            None => false,
        };
        let mut cursor = match last {
            Some(cursor) if near => cursor,
            _ => {
                self.size = LEAST;
                match self.searches {
                    0 => self.lead_from = from,
                    _ => self.lead = None,
                }
                self.searches += 1;
                tree.cursor_ge(&pager, &key)?
            }
        };
        self.batch.clear();
        self.at = 0;
        let (batch, ended) = (&mut self.batch, &mut self.ended);
        // (Not after a search.)
        let most = match self.in_blocks && self.size > MOST {
            true => MOST_CACHED,
            false => 1,
        };
        while !*ended && batch.len() < most {
            let n = cursor.keys_of_leaf(
                &pager,
                self.size.min(MOST),
                |&[a, b, c, d, triple @ ..]: &[u8; 12]| {
                    if u32::from_be_bytes([a, b, c, d]) == pred {
                        let triple = u64::from_be_bytes(triple);
                        batch.push(((triple >> 32) as u32, triple as u32));
                    } else {
                        *ended = true;
                    }
                },
            )?;
            *ended |= n == 0;
        }
        if let Some(lead) = &mut self.lead {
            lead.extend_from_slice(&self.batch);
        }
        self.read += self.batch.len();
        self.size = (2 * self.size).min(2 * MOST);
        self.cursor = Some(cursor);
        Ok(())
    }

    /// Whether the page cache may have room for the predicate and for another one
    /// like it: then most of its leaves are there, or will be the next time. (Where
    /// they are not full, and it has not, they are read as if there were no blocks.)
    fn is_small(&self) -> bool {
        let pages = self.store.pos_index().1.capacity();
        self.store.pred_num(self.pred) / LEAF <= pages / 2
    }

    /// The same past the page cache, many leaves at once. `false`: `from` is too
    /// far from the last batch, so it is to be searched for.
    fn fill_block(&mut self, from: Pair, cancelled: &dyn Fn() -> bool) -> Result<bool> {
        self.cursor = None;
        if self.gathered.is_some() {
            return self.gather(from, cancelled);
        }
        if !self.is_near(from) {
            return Ok(false);
        }
        self.batch.clear();
        self.at = 0;
        self.read_block(Some(from))?;
        Ok(true)
    }

    /// Whether `from` is not further from the last batch than that is wide: it is
    /// not known how many triples lie between, but they may be as many.
    fn is_near(&self, from: Pair) -> bool {
        match (self.batch.first(), self.batch.last()) {
            (Some(first), Some(last)) => from.0 - last.0 <= last.0 - first.0,
            _ => false,
        }
    }

    /// Whether so many triples lie between the end of `run` and `from`, which is
    /// behind it, that a walk which gathers would [give up](PASSED) on the way: if
    /// the objects there have as many as those in the run.
    fn is_far_behind(run: &ByObjectRun, from: Pair) -> bool {
        let (Some(first), Some(last)) = (run.pairs.first(), run.pairs.last()) else {
            return true;
        };
        let (n, objects) = (run.pairs.len(), u64::from(last.0 - first.0) + 1);
        let between = u64::from(from.0.saturating_sub(last.0));
        between.saturating_mul(n as u64) / objects > (PASSED + n / PER_PASSED) as u64
    }

    /// Gather all triples from `from` on, or from the first one that is kept if
    /// that is before it, or with those before it that the reader was given: if
    /// they may be kept, too.
    fn start_gathering(&mut self, lists: &'a KeptLists, epoch: u64, from: Pair) {
        let kept = self.kept.as_ref().filter(|run| run.from < from);
        if kept.is_some_and(|run| Self::is_far_behind(run, from)) {
            return;
        }
        let lead = self.lead.take().filter(|_| self.is_near(from));
        let pairs = self.store.pred_num(self.pred);
        let Some(right) = lists.gather(epoch, self.pred, pairs as u64) else {
            return;
        };
        self.batch = Vec::new();
        self.at = 0;
        if self.batch.try_reserve_exact(pairs + LEAF).is_err() {
            return;
        }
        let mut gathered = Gathered {
            right,
            pairs,
            from,
            passed: 0,
            before: self.read,
        };
        if let Some(run) = self.kept.take_if(|run| run.from < from) {
            gathered.from = run.from;
            self.batch.extend_from_slice(&run.pairs);
        } else if let Some(lead) = lead {
            gathered.from = self.lead_from;
            gathered.before -= lead.len();
            self.batch.extend_from_slice(&lead);
        }
        self.gathered = Some(gathered);
    }

    /// Read on, no triple left out, until there is one from `from` on. `false`,
    /// and nothing is gathered any more, when too many before it are not asked
    /// for.
    fn gather(&mut self, from: Pair, cancelled: &dyn Fn() -> bool) -> Result<bool> {
        while let Some(gathered) = &mut self.gathered {
            let first = gathered.from;
            self.at = self.batch.len();
            self.read_block(self.batch.last().map_or(Some(first), |&p| behind(p)))?;
            self.join();
            if self.ended || self.batch.last().is_some_and(|&p| p >= from) {
                return Ok(true);
            }
            if cancelled() {
                self.end_here();
                return Ok(true);
            }
            let read = self.batch.len();
            let Some(gathered) = &mut self.gathered else {
                break;
            };
            gathered.passed += read - self.at;
            // (More of them than the statistics know: those are wrong.)
            if gathered.passed > PASSED + read / PER_PASSED || read > gathered.pairs {
                self.stop_gathering();
            }
        }
        Ok(false)
    }

    fn stop_gathering(&mut self) {
        if let Some(gathered) = self.gathered.take() {
            gathered.right.give_up();
            self.batch = Vec::new();
            self.at = 0;
        }
    }

    /// Once all triples up to those that are kept are gathered, take those over,
    /// too.
    fn join(&mut self) {
        let last = self.batch.last().copied();
        let reached = |run: &mut Arc<ByObjectRun>| last.is_some_and(|last| last >= run.from);
        if let Some(run) = self.kept.take_if(reached) {
            let before = self.batch.partition_point(|&p| p < run.from);
            self.batch.truncate(before);
            self.batch.extend_from_slice(&run.pairs);
            self.ended = run.to_end;
        }
    }

    /// Read a block of triples from `start` on behind the ones in `batch`. An
    /// error where they are not in order.
    fn read_block(&mut self, start: Option<Pair>) -> io::Result<()> {
        let before = self.batch.len();
        let size = self.size;
        self.size = (2 * size).min(MOST_BLOCK);
        let Some(start) = start else {
            self.ended = true;
            return Ok(());
        };
        let (store, batch) = (self.store, &mut self.batch);
        let more = store.try_pairs_of_objects(self.pred, start, size, batch)?;
        let read = &self.batch[before..];
        self.read += read.len();
        self.ended = !more || read.is_empty();
        let in_order = read
            .windows(2)
            .fold(true, |so_far, w| so_far & (w[0] < w[1]));
        if !in_order || read.first().is_some_and(|&p| p < start) {
            let e = "index keys out of order";
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
        Ok(())
    }
}

impl ByObject for PosOrder<'_> {
    fn step_cost(&self) -> u64 {
        self.cost(KEPT_STEP_COST, STEP_COST)
    }

    fn seek_cost(&self) -> u64 {
        self.cost(KEPT_SEEK_COST, SEEK_COST)
    }

    fn seek(&mut self, from: Pair) -> Option<Pair> {
        self.used += 1;
        self.in_steps = self.in_blocks;
        if let Some(next) = self.next_here(from) {
            return Some(next);
        }
        self.go_to(from, &|| false).then(|| self.here()[0])
    }

    fn in_blocks(&mut self) -> Option<&mut dyn BlocksByObject> {
        if !std::mem::replace(&mut self.in_blocks, true) {
            self.lead = self.lists.is_some().then(Vec::new);
        }
        Some(self)
    }

    fn at_hand(&self) -> Option<PartByObject> {
        let run = self.kept.as_ref()?;
        let (&first, &last) = (run.pairs.first()?, run.pairs.last()?);
        Some(PartByObject {
            triples: run.pairs.len() as u64,
            from: run.from,
            first,
            last,
            to_end: run.to_end,
        })
    }
}

impl BlocksByObject for PosOrder<'_> {
    fn block(&mut self, from: Pair, used: usize, cancelled: &dyn Fn() -> bool) -> &[Pair] {
        self.used += used;
        match self.go_to(from, cancelled) {
            true => self.here(),
            false => &[],
        }
    }

    fn end(&mut self) -> (u64, bool) {
        let cost = self.cost_so_far();
        // What comes before the first block is read again each time.
        let is_little = |read| read <= 2 * MOST;
        let mut is_kept = is_little(self.read);
        if let Some(gathered) = self.gathered.take() {
            let run = ByObjectRun {
                from: gathered.from,
                pairs: std::mem::take(&mut self.batch),
                to_end: self.ended,
            };
            is_kept |= gathered.right.keep(run) && is_little(gathered.before);
        }
        self.end_here();
        (cost, is_kept)
    }
}
