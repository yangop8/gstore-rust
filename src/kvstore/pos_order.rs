//! The triples of one predicate of a [`DiskStore`] in the order of their
//! objects ([`TripleSource::by_object`](crate::store::TripleSource::by_object)):
//! a cursor over its keys `(p, o, s)` in the POS tree.

use crate::error::Result;
use crate::model::id::{EntityLiteralId, PredId};
use crate::query::candidates::gallop;
use crate::store::read_scope::note_read_error;
use crate::store::ByObject;

use super::bptree::LeafCursor;
use super::store::{key3, DiskStore};

/// How many triples are decoded at once: after a search of the tree the
/// least, then twice as many each time up to the most (more than a leaf has).
const LEAST: usize = 16;
const MOST: usize = 1024;

/// The costs of [`ByObject`]. Measured, a triple of the walk took a fifth to a
/// tenth of the time of a pair of a list that is read, copied and sorted, and
/// one far off a third of an SPO look-up of a scattered subject, or as long as
/// one of a neighbour.
const STEP_COST: u64 = 4;
const SEEK_COST: u64 = 64;

/// See the module docs. The triples are decoded a batch at a time: the pager
/// is locked for a batch, never while the caller has control, and within a
/// batch the next triple is a few comparisons away.
pub(super) struct PosOrder<'a> {
    store: &'a DiskStore,
    pred: PredId,
    /// Behind the last triple of `batch` (`None`: not started).
    cursor: Option<LeafCursor>,
    /// Triples read, each as the number its object and subject are in the key
    /// (one comparison, in the order of the tree), and the position in them.
    batch: Vec<u64>,
    at: usize,
    /// How many to read next.
    size: usize,
    /// No triple follows the ones in `batch`.
    ended: bool,
    /// How often the tree was searched from its root, and how many batches
    /// were read.
    #[cfg(test)]
    pub(super) searches: usize,
    #[cfg(test)]
    pub(super) batches: usize,
}

impl<'a> PosOrder<'a> {
    pub(super) fn new(store: &'a DiskStore, pred: PredId) -> PosOrder<'a> {
        PosOrder {
            store,
            pred,
            cursor: None,
            batch: Vec::new(),
            at: 0,
            size: LEAST,
            ended: false,
            #[cfg(test)]
            searches: 0,
            #[cfg(test)]
            batches: 0,
        }
    }

    /// Read a batch from `from` on, the one before having no triple that is not
    /// before it: in the same leaf, in the next one if that is allowed
    /// (`follow`; it may all be before `from`), else after a search.
    fn fill(&mut self, from: (EntityLiteralId, EntityLiteralId), follow: bool) -> Result<()> {
        let (tree, pager) = self.store.pos_index();
        let (pred, key) = (self.pred, key3(self.pred, from.0, from.1));
        // Out of `self` while in use: a read error leaves no cursor behind.
        let mut last = self.cursor.take();
        let near = match &mut last {
            Some(cursor) if cursor.at_leaf_end() => follow,
            Some(cursor) => cursor.seek_in_leaf(&key)?,
            None => false,
        };
        let mut cursor = match last {
            Some(cursor) if near => cursor,
            _ => {
                self.size = LEAST;
                #[cfg(test)]
                {
                    self.searches += 1;
                }
                tree.cursor_ge(&pager, &key)?
            }
        };
        #[cfg(test)]
        {
            self.batches += 1;
        }
        self.batch.clear();
        self.at = 0;
        let (batch, ended) = (&mut self.batch, &mut self.ended);
        let n = cursor.keys_of_leaf(
            &pager,
            self.size,
            |&[a, b, c, d, triple @ ..]: &[u8; 12]| {
                if u32::from_be_bytes([a, b, c, d]) == pred {
                    batch.push(u64::from_be_bytes(triple));
                } else {
                    *ended = true;
                }
            },
        )?;
        self.ended |= n == 0;
        self.size = (2 * self.size).min(MOST);
        self.cursor = Some(cursor);
        Ok(())
    }
}

impl ByObject for PosOrder<'_> {
    fn step_cost(&self) -> u64 {
        STEP_COST
    }

    fn seek_cost(&self) -> u64 {
        SEEK_COST
    }

    fn seek(
        &mut self,
        from: (EntityLiteralId, EntityLiteralId),
    ) -> Option<(EntityLiteralId, EntityLiteralId)> {
        // The next leaf is tried once: where the triples sought are far apart,
        // the leaves between them are not read.
        let mut follow = true;
        let first = u64::from(from.0) << 32 | u64::from(from.1);
        loop {
            if self.batch.last().is_some_and(|&last| last >= first) {
                self.at = gallop(&self.batch, self.at, |&t| t < first);
                return self
                    .batch
                    .get(self.at)
                    .map(|&t| ((t >> 32) as u32, t as u32));
            }
            if self.ended {
                return None;
            }
            if let Err(e) = self.fill(from, std::mem::take(&mut follow)) {
                note_read_error(format_args!("kvstore read failed: {e}"));
                self.batch.clear();
                self.ended = true;
            }
        }
    }
}
