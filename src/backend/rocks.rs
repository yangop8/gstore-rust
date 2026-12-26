//! A persistent RocksDB-backed triple store.
//!
//! Mirrors the in-memory [`TripleStore`](crate::store::TripleStore): the same
//! three redundant orderings answer every triple-pattern shape, but the data
//! lives on disk in RocksDB column families and survives process restarts.
//!
//! | column family | composite key (big-endian) | answers                          |
//! |---------------|----------------------------|----------------------------------|
//! | `spo`         | `s ‖ p ‖ o`                | `exists`, `po_by_s`, `o_by_sp`   |
//! | `pos`         | `p ‖ o ‖ s`                | `s_by_po`, `so_by_p`, `*_by_p`   |
//! | `osp`         | `o ‖ s ‖ p`                | `ps_by_o`, `p_by_so`, `object_keys` |
//! | `stats`       | tagged counter keys        | optimizer statistics             |
//! | `dict`        | `space ‖ id`               | the string dictionary (`id → key`) |
//! | `gspo`        | `g ‖ s ‖ p ‖ o`            | named-graph quads                |
//! | `meta`        | UTF-8 name                 | database name, layout markers    |
//!
//! Each id component is a 4-byte **big-endian** `u32`, so RocksDB's byte order
//! equals numeric order and a prefix range scan over an ordering returns exactly
//! the matching triples, already sorted — the disk analogue of `TripleStore`'s
//! sorted adjacency vectors. Values are empty: the key *is* the triple.
//!
//! ## Optimizer statistics: maintained counters (the `stats` CF)
//!
//! The cost-based optimizer calls `triple_count` / `distinct_subjects` /
//! `distinct_objects` / `num_predicates` / `pred_card` / `pred_distinct_subj` /
//! `pred_distinct_obj` on the hot planning path, so they must be **O(1)**, not
//! range scans. We therefore *maintain* them by reference counting on every
//! insert/remove, persisted in the `stats` CF (and cached in memory for the four
//! global ones). Each logical statistic is backed by a tagged counter key:
//!
//! | tag            | key bytes        | meaning                                   |
//! |----------------|------------------|-------------------------------------------|
//! | `T`/`P`/`S`/`O`| 1 byte           | triples / distinct preds / subjects / objs (global) |
//! | `c` + `p`      | 5 bytes          | `pred_card(p)`                            |
//! | `u` + `p`      | 5 bytes          | `pred_distinct_subj(p)`                    |
//! | `v` + `p`      | 5 bytes          | `pred_distinct_obj(p)`                     |
//! | `s` + `s`      | 5 bytes          | per-subject triple count (transition aid) |
//! | `o` + `o`      | 5 bytes          | per-object triple count (transition aid)  |
//! | `x` + `p` + `s`| 9 bytes          | per-`(pred,subj)` count (transition aid)  |
//! | `y` + `p` + `o`| 9 bytes          | per-`(pred,obj)` count (transition aid)   |
//!
//! A distinct-count is bumped only when its underlying per-key counter crosses
//! `0 ↔ 1`; counters that hit `0` are deleted, so `subject_keys`/`object_keys`/
//! `predicates` can be read by scanning the relevant `stats` prefix. This trades
//! a handful of extra `stats` writes per triple for O(1), *exact* statistics
//! (as the disk B+ tree store maintains its own exact counts).
//!
//! ## Durability of the dictionary and named graphs
//!
//! A RocksDB-backed [`Database`](crate::Database) keeps its whole persistent
//! state in this one RocksDB instance: besides the triple orderings, the `dict`
//! CF holds every dictionary term (`E`/`L`/`P` space tag + 4-byte big-endian
//! id → the term's dictionary key) and the `gspo` CF holds the named-graph
//! quads. New terms are written *before* the first triple that references them
//! (a triple whose term is missing would be damage), so the state RocksDB
//! recovers after a crash is always self-consistent and nothing depends on a
//! separately-saved `dict.bin`. While a journal records (below), the new
//! terms are journaled too, so a crash between a term and its triple does
//! not leave the term behind as an orphan.
//!
//! ## Transactions and statements: the undo journal
//!
//! A `Database` transaction writes straight through to RocksDB (queries inside
//! it read their own writes), so to keep it crash-atomic every mutation made
//! while one is open ([`begin_journal`](RocksStore::begin_journal)) carries, *in
//! the same atomic write batch*, an undo record in the `meta` CF: the inverse
//! operation, keyed by a sequence number. The `Database` journals every
//! auto-commit statement the same way — a SPARQL UPDATE request (`LOAD`,
//! `CLEAR`, `DROP`, `COPY`, `MOVE`, `ADD` included) and an `insert_sources` /
//! `remove_sources` import (`gadd`, `gsub`, `/api batchInsert` /
//! `batchRemove`) — so that a statement is crash-atomic as a whole: never a
//! prefix of it (half of a DELETE/INSERT rename), whatever its size. (The
//! disk layout's commit point writes a statement as one only while its dirty
//! pages fit the page cache; a larger one is committed in several batches
//! and a crash can leave a prefix of it, D12.) A failed statement's journal
//! is committed too, and so is a panicking one's: what it applied before
//! failing stays applied, as documented.
//!
//! Commit deletes the whole journal in one batch, together with the
//! dictionary terms the transaction or statement freed
//! ([`commit_journal_with`](RocksStore::commit_journal_with)); until then a
//! freed id is neither deleted nor reused (the `Database` defers its frees),
//! since the triples a replay restores may still name it. Rollback replays
//! it newest-first and deletes it in one batch with the terms that are
//! unreferenced afterwards ([`rollback_keeping_journal`](RocksStore::rollback_keeping_journal)).
//!
//! If the process dies with a journal present (an uncommitted transaction or
//! statement, or a rollback cut short), the next open undoes it before
//! anything else — so after a crash no uncommitted write survives — in
//! bounded chunks: the newest 65,536 records (`REPLAY_CHUNK`) at a time, read with a
//! reverse iterator, are undone, then deleted from the journal in one batch
//! that also writes their reclamation candidates (the terms of the triples
//! and quads they removed, and the terms recorded as written new) to the
//! pending range of the `meta` CF (`\0reclaim-pending\0` ‖ space tag ‖
//! be32(id), one key per term). The journal left on disk is thus always an
//! older prefix, and the open holds one chunk of records at a time however
//! long the journal is (an auto-commit `gadd` journals a record per triple
//! and per new term). Replaying is idempotent (each record sets one key
//! present or absent), so a chunk cut short is simply repeated. The
//! `Database` then checks the pending candidates in bounded batches and
//! deletes each batch from the range in one batch with the terms of it
//! nothing references ([`pending_reclaim`](RocksStore::pending_reclaim),
//! [`settle_pending`](RocksStore::settle_pending)) before it serves the
//! database. Each step of a crash recovery is therefore complete or
//! repeated: no window leaves an orphan term. (A binary that predates the
//! pending range ignores it: the candidates then stay allocated until
//! `gcompact --reclaim`.) The recovery costs about one write batch per
//! record, as the statement did.
//!
//! A record is 18 bytes: the undo op (`+` re-insert, `-` remove), a kind
//! byte, 4 bytes, then the triple's three ids. Kind `0` is a default-graph
//! triple, `1` a quad of the graph whose id the 4 bytes hold, `2` a
//! dictionary term written new (its space tag in the first of the 4 bytes,
//! its id three times). A term record replays as nothing but a reclamation
//! candidate ([`take_replayed`](RocksStore::take_replayed)); it is a `-`
//! record, so a binary that predates term records replays it as the
//! removal of the triple `(id, id, id)` — which cannot be stored at that
//! point of the history, its term being new — and frees the term the same
//! way: the journal format stays readable by every earlier binary.
//!
//! If the journal cannot be deleted or replayed (a write error), the store
//! refuses further triple and quad writes until a retry succeeds — a stale
//! journal replayed later would otherwise undo newer writes.
//!
//! ## Commit points and bounded resources
//!
//! The `Database`'s commit point fsyncs RocksDB's write-ahead log
//! ([`sync_wal`](RocksStore::sync_wal)): every write acknowledged so far
//! survives a crash or a power failure. That includes a save at the
//! database's home — the servers' `check_point` save after every write — so
//! memtables are flushed to table files only by an explicit
//! `Database::checkpoint`, a backup (a RocksDB checkpoint) and when the
//! store is closed, and RocksDB's own size limits (a full memtable, the WAL
//! total of 256 MiB). A flush per write would add no
//! durability, only a few small table files — and with them open
//! descriptors and compaction work — per write. RocksDB keeps at most
//! [`RocksTuning::max_open_files`] files open (`[storage]
//! rocksdb_max_open_files`, default [`DEFAULT_MAX_OPEN_FILES`]) and
//! four old info logs.
//!
//! ## Write errors
//!
//! [`MutableStore`] returns a plain `bool`, so a failed RocksDB write cannot be
//! returned from `insert`/`remove`. Instead the write is reported as "not
//! applied" (`false`), the in-memory counters are left untouched, and the error
//! is kept until [`RocksStore::take_error`] collects it — the `Database` facade
//! surfaces it at its next commit point. Nothing panics on an I/O failure.
//!
//! ## Reads: raw-iterator scans, exact counts
//!
//! Every prefix scan runs a raw iterator, decoding each key in place (no
//! allocation per key), and stops at the first key outside the prefix.
//! Prefix scans of the triple orderings and of the `stats` CF (the query
//! path, including the SPO seeks of `so_by_p` and of the lazy scans below,
//! one leased iterator per walk) reuse idle iterators from a pool (below);
//! every other scan — of
//! another column family, of a whole column family (an empty prefix:
//! `iter_all`), and the rest of a pooled scan that had to be resumed —
//! runs a fresh iterator whose `iterate_upper_bound` is the prefix's
//! successor (none for an empty prefix).
//! An iterator or point-read error is reported through
//! [`note_read_error`], so the
//! statement reading it fails instead of seeing a silently shortened list —
//! and so is a key whose length is not the one its column family's
//! decoder needs (a damaged store, or a key another tool wrote): it is
//! never sliced into a panic.
//! The contract-C1 counts come from the exact counters above
//! (`count_po_by_s` = `s|s`, `count_ps_by_o` = `o|o`, `count_o_by_sp` =
//! `x|p|s`, `count_s_by_po` = `y|p|o`, `count_so_by_p` = `c|p`) — one point
//! read, never a scan — and equal the lengths of the lists exactly. The
//! per-predicate counters `c|`/`u|`/`v|` are mirrored in memory (loaded at
//! open after the journal replay, changed only after a successful write
//! batch, reloaded after every journal replay), so `pred_card` and friends
//! never touch RocksDB. The contract order mostly comes without sorting:
//! `subs_by_p` / `objs_by_p` read the `x|p` / `y|p` keys, and `iter_all`
//! places every SPO triple straight into its predicate's slice (sized by the
//! exact `c|p`), in `(p, s, o)` order. `so_by_p` chooses by the mirrored
//! counters: a predicate whose subjects have long object runs (`c|p` ≥
//! 32 × `u|p`, the crate's `SEEK_RUN`) walks its `x|p` subjects with one
//! SPO seek each; any other reads its POS range and sorts it (a seek costs
//! about as much as reading tens of keys, so for short runs — LUBM's
//! predicates average 1–3 objects per subject — the scan and sort is
//! faster; measured at univ 8).
//!
//! ## Kept lists
//!
//! Reading and sorting a whole predicate takes a second for a few million
//! triples, so the lists of 2048 entries or more that `so_by_p`,
//! `with_so_by_p`, `subs_by_p`, `objs_by_p` and `listed_entities` give, and the
//! ones the lazy scans below end in, are kept in memory (`store::list_cache`:
//! 64 MiB of lists and 16 MiB of sets of entities per open store, those in use
//! before those that are not). They are of one *epoch*, the pool's generation
//! (below), which every write moves once it is applied — also one inside a
//! transaction, one that undoes it, and one that failed: a list read before
//! it is never lent after it. `pair_list_cost` says what the pair list of a
//! predicate costs now: nothing while it is kept, less than reading it where
//! readers have spent something on doing without it (`note_lookups`).
//!
//! ## Pooled scan iterators
//!
//! Creating a RocksDB iterator takes a consistent view of the store (the
//! current memtables and table files) and sets up a cursor in each — a
//! cost that dominated short scans: a join probing `o_by_sp` once per row
//! paid it per row. So the prefix scans of the `spo`, `pos`, `osp` and
//! `stats` column families lease an idle iterator of that column family
//! from the store's pool and give it back when they end; a scan that
//! finds none creates one. A pooled iterator has no upper bound (it serves
//! any prefix), so it is created with a skip limit of 256 deleted or
//! overwritten keys per step (`max_skippable_internal_keys`): when a step
//! would skip more — a run of deletions RocksDB has not compacted away
//! yet, inside the prefix or past its end — it stops with an `Incomplete`
//! status, and the scan goes on from the successor of the last key it
//! visited (that key followed by a `0x00` byte: the store uses RocksDB's
//! bytewise comparator) on a fresh iterator bounded by the prefix's
//! successor, as every scan did before. The scan's answer is the same
//! either way.
//!
//! An iterator sees the store as it was when it was created, so the pool
//! never hands out one older than the last change: every write batch, every
//! metadata write, [`flush`](RocksStore::flush), SST ingestion and closing
//! the store bump the pool's generation and empty the pool. An iterator
//! leased before the bump is dropped when it is given back (its scan, which
//! overlapped the write, keeps the view it started with, as a fresh
//! iterator's scan would); one a racing scan gives back after the pool was
//! emptied carries the old generation and is dropped instead of being
//! leased; so is one whose scan failed a read (a damaged block, an I/O
//! error). The pool keeps at most 64 idle iterators (one given back to a
//! full pool is dropped), and every pooled scan first retires the idle
//! iterators created more than a second ago — so, between writes, an idle
//! iterator pins the RocksDB version it was created on (table files
//! compaction has since replaced stay on disk) until the pool is next
//! emptied (by any of the changes above) or a pooled scan runs more than
//! a second after its creation.
//!
//! The lazy scans of the streaming executor (`ASK`, `EXISTS`, `LIMIT`) read
//! only as far as they are visited: `for_each_s_by_po` visits the POS range
//! as the iterator reads it; `for_each_so_by_p` walks the `x|p` subjects
//! with SPO seeks — all of them for long object runs, as `so_by_p` does,
//! otherwise at most one per 256 of the predicate's triples and at most 64
//! before it reads the rest of the predicate from its sorted POS range (a
//! predicate of at most 2048 triples is read sorted at once);
//! `for_each_so_by_p_early`, for a reader that will probably stop, goes on
//! seeking until that has cost what the list does, the blocks counted that
//! it had to read — or what is still due for a list that will be kept, and
//! hardly at all where walks have lately ended in one that will not more often
//! than not (`store::list_account`). A list that is kept is visited in place
//! of both walks;
//! `for_each_triple` walks every predicate's subjects that way, through the
//! `x|p|s` counter keys in `(p, s)` order, for at most one subject per 256
//! triples and 64 in all before it reads the rest as `iter_all` does, past
//! the last triple visited (a store of at most 2048 triples is read whole)
//! — so a scan that runs on costs and checks what `iter_all` does plus a
//! few seeks (a few percent), and one that stops early pays a few seeks
//! (`for_each_triple_early` again goes on seeking).
//! Run to the end they visit exactly the lists the list methods return, in
//! their order.
//!
//! ## Tuning (options only; the format is unchanged)
//!
//! [`RocksTuning`]: one LRU block cache shared by every column family (and
//! every store of the process with the same capacity; default
//! [`DEFAULT_BLOCK_CACHE_MB`] MiB, environment [`BLOCK_CACHE_ENV`]) and
//! whole-key bloom filters on the column families read by point lookups
//! (`spo`, `stats`, `gspo`), and the bound on open files above. None
//! changes a key, a value or the column family set: files written with or
//! without them open either way.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rocksdb::{
    checkpoint::Checkpoint,
    perf::{PerfContext, PerfMetric},
    BlockBasedOptions, Cache, ColumnFamilyDescriptor, DBCompressionType, DBRawIterator, ErrorKind,
    IngestExternalFileOptions, Options, ReadOptions, WriteBatch, DB,
};

use crate::error::{GStoreError, Result};
use crate::model::id::{is_literal_id, EntityLiteralId, PredId, INVALID_PRED_ID};
use crate::model::IdTriple;
use crate::signature::Signature;
use crate::store::group_counts::KeptGroups;
use crate::store::list_cache::{KeptListCounts, KeptLists, ListKey, Listed};
use crate::store::read_scope::note_read_error;
use crate::store::value_order::ValueOrders;
use crate::store::{
    visit_pairs, ByObject, EarlyReader, GroupCounts, GroupSide, IdListVisitor, IdVisitor,
    KeptOrder, MutableStore, ObjectCounts, ObjectRun, PairListVisitor, PairVisitor, SubjectRuns,
    TripleSource, TripleVisitor,
};

pub(crate) const CF_SPO: &str = "spo";
pub(crate) const CF_POS: &str = "pos";
pub(crate) const CF_OSP: &str = "osp";
pub(crate) const CF_STATS: &str = "stats";
pub(crate) const CF_DICT: &str = "dict";
pub(crate) const CF_GSPO: &str = "gspo";
pub(crate) const CF_META: &str = "meta";
/// Every column family, in creation order.
pub(crate) const ALL_CFS: [&str; 7] = [CF_SPO, CF_POS, CF_OSP, CF_STATS, CF_DICT, CF_GSPO, CF_META];

/// `meta` CF key holding the database name (byte for byte the `Database`
/// layer's `NAME_KEY`).
pub const META_NAME_KEY: &str = "name";
/// `meta` CF key marking that the dictionary and named graphs live in their
/// column families (the `Database` layer's `LAYOUT_KEY`).
pub const META_LAYOUT_KEY: &str = "layout";
/// The value of the layout marker: RocksDB layout `"1"`.
pub const LAYOUT_VERSION: &[u8] = b"1";

/// `meta` CF key prefix of the open transaction's undo journal; each record is
/// `JOURNAL_PREFIX ‖ be64(seq)` (see the module docs). The leading NUL keeps it
/// apart from the UTF-8 names (`name`, `layout`) stored in the same CF.
const JOURNAL_PREFIX: &[u8] = b"\x00txn-undo\x00";
/// The exclusive upper bound of the journal key range.
const JOURNAL_END: &[u8] = b"\x00txn-undo\x01";
/// Journal record op: undo by re-inserting / by removing.
const UNDO_INSERT: u8 = b'+';
const UNDO_REMOVE: u8 = b'-';
/// The kind byte of a journal record: a default-graph triple, a named-graph
/// quad, or a dictionary term written new (see the module docs).
const REC_TRIPLE: u8 = 0;
const REC_QUAD: u8 = 1;
const REC_TERM: u8 = 2;
/// Up to this many records, clearing a journal deletes them one by one
/// (their keys are written again by the next journal, so the deletes
/// collapse in the memtable); a longer one is cleared with one range delete.
const POINT_CLEAR_MAX: u64 = 1024;
/// `meta` CF key prefix of the reclamation candidates a journal replay at
/// open has left (see the module docs): `PENDING_PREFIX ‖ space tag ‖
/// be32(id)`, with an empty value — one key per term, however many records
/// named it.
const PENDING_PREFIX: &[u8] = b"\x00reclaim-pending\x00";
/// The journal records a replay at open holds and undoes at once: each
/// such chunk, newest first, is deleted from the journal in one batch with
/// its reclamation candidates (see the module docs).
const REPLAY_CHUNK: usize = 65_536;

#[cfg(test)]
thread_local! {
    /// Test-only: the [`REPLAY_CHUNK`] of replays on this thread (0: the
    /// constant).
    pub(crate) static REPLAY_CHUNK_FOR_TEST: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Test-only: the most journal records a replay at open on this thread
    /// held at once.
    pub(crate) static REPLAY_MAX_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Test-only failpoint: a replay at open on this thread stops (as if the
    /// process died) after this many chunks.
    pub(crate) static REPLAY_STOP_AFTER_CHUNKS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The key of the pending reclamation candidate `(space, id)`.
fn pending_key(space: TermSpace, id: u32) -> Vec<u8> {
    let mut key = PENDING_PREFIX.to_vec();
    key.push(space.tag());
    key.extend_from_slice(&id.to_be_bytes());
    key
}

/// A decoded journal record: `(undo op, kind, graph or term tag, triple)`.
type JournalRecord = (u8, u8, u32, IdTriple);

/// One journal record decoded from its value (see the module docs).
fn decode_record(v: &[u8]) -> std::result::Result<JournalRecord, String> {
    let valid = v.len() == 18
        && matches!(v[0], UNDO_INSERT | UNDO_REMOVE)
        && match v[1] {
            REC_TERM => v[0] == UNDO_REMOVE && TermSpace::from_tag(v[2]).is_some(),
            _ => true,
        };
    if !valid {
        return Err("corrupt rocksdb undo journal record".to_string());
    }
    // Kind byte 1 is a quad; any other but a term record is a default-graph
    // triple (as every earlier binary read it).
    let kind = match v[1] {
        REC_QUAD | REC_TERM => v[1],
        _ => REC_TRIPLE,
    };
    let tag = match kind {
        REC_TERM => u32::from(v[2]),
        _ => de(&v[2..6]),
    };
    Ok((
        v[0],
        kind,
        tag,
        IdTriple::new(de(&v[6..10]), de(&v[10..14]), de(&v[14..18])),
    ))
}

/// The dictionary terms undoing record `(op, kind, tag, t)` may leave
/// unreferenced: those of an undone insert, and a term written new.
fn record_candidates(
    op: u8,
    kind: u8,
    tag: u32,
    t: IdTriple,
    out: &mut impl Extend<(TermSpace, u32)>,
) {
    if kind == REC_TERM {
        if let Some(space) = TermSpace::from_tag(tag as u8) {
            out.extend([(space, t.sub)]);
        }
        return;
    }
    if op == UNDO_REMOVE {
        let obj = if is_literal_id(t.obj) {
            TermSpace::Literal
        } else {
            TermSpace::Entity
        };
        out.extend([
            (TermSpace::Entity, t.sub),
            (TermSpace::Predicate, t.pred),
            (obj, t.obj),
        ]);
        if kind == REC_QUAD {
            out.extend([(TermSpace::Entity, tag)]);
        }
    }
}

/// The key of journal record `seq`.
fn journal_key(seq: u64) -> Vec<u8> {
    let mut key = JOURNAL_PREFIX.to_vec();
    key.extend_from_slice(&seq.to_be_bytes());
    key
}

/// The length of a triple-ordering key (`spo`, `pos`, `osp`): three ids.
const KEY3_LEN: usize = 12;
/// The length of a quad key (`gspo`): four ids.
const KEY4_LEN: usize = 16;
/// The length of a single-id counter key (`c|`, `u|`, `v|`, `s|`, `o|`) and
/// of a dictionary key (`dict`): a tag and one id.
const TAG1_LEN: usize = 5;
/// The length of a pair counter key (`x|`, `y|`): a tag and two ids.
const TAG2_LEN: usize = 9;

/// A key of column family `cf` that does not have the length `len` its
/// decoder needs — a damaged store, or a key another tool wrote — as the
/// read error reporting it (never a slice-index panic).
fn check_len(cf: &str, k: &[u8], len: usize) -> std::result::Result<(), String> {
    if k.len() == len {
        return Ok(());
    }
    let shown = &k[..k.len().min(16)];
    Err(format!(
        "corrupt rocksdb key in column family '{cf}': {} byte(s) {shown:02x?}{}, expected {len}",
        k.len(),
        if k.len() > shown.len() { "…" } else { "" }
    ))
}

/// The default bound on the files RocksDB keeps open (`[storage]
/// rocksdb_max_open_files`). RocksDB's own default (unlimited) keeps a
/// descriptor per table file for as long as the store is open.
pub const DEFAULT_MAX_OPEN_FILES: i32 = 4096;
/// How many old RocksDB info logs (`LOG.old.*`) are kept: each open starts
/// a new one, and a backup copies them all.
const KEEP_LOG_FILES: usize = 4;
/// The write-ahead logs' total size at which RocksDB flushes the column
/// families that still hold the oldest log. A commit point only syncs the
/// WAL (a memtable flush adds no durability), so without a bound the logs a
/// rarely written column family keeps alive would pile up until its
/// memtable filled.
const MAX_TOTAL_WAL_BYTES: u64 = 256 << 20;
/// Whether RocksDB tells the kernel, for each table file it opens, that the
/// file will be read at random places (its default). The kernel then reads
/// nothing ahead, and RocksDB's own read-ahead starts only once one iterator
/// has read several blocks in a row. A join does neither: it makes many
/// short scans whose keys mostly ascend, each with a repositioned iterator,
/// so with a cold page cache nearly every block was a device read of its
/// own. Without the advice the kernel sees the ascending reads and joins
/// them. Pages in memory are read the same either way.
///
/// The price is reading more bytes than needed where the look-ups are really
/// scattered: about twice as many in the smallest cold queries measured,
/// which took as long as before. Looking random subjects up in a store thirty
/// times the block cache was faster without the advice (by a third or more)
/// while the page cache had room for the blocks in use, and as fast where it
/// had room for a fraction of them — reading 1.7 times the bytes there, which
/// a device of little bandwidth would feel.
const ADVISE_RANDOM_ON_OPEN: bool = false;

/// The environment variable setting the shared block cache, in MiB (`0`:
/// RocksDB's own default, a 32 MiB cache per column family).
pub const BLOCK_CACHE_ENV: &str = "GSTORE_ROCKS_BLOCK_CACHE_MB";
/// The default shared block cache, in MiB.
pub const DEFAULT_BLOCK_CACHE_MB: usize = 256;
/// The default bloom filter density, in bits per key.
pub const DEFAULT_BLOOM_BITS: f64 = 10.0;

/// Read-side tuning of a [`RocksStore`]: options only — keys, values and the
/// column family set are the same with any tuning (see the module docs).
#[derive(Debug, Clone, PartialEq)]
pub struct RocksTuning {
    /// Capacity of the LRU block cache shared by every column family (and by
    /// every store of this process opened with the same capacity); `0` keeps
    /// RocksDB's default of one 32 MiB cache per column family.
    pub block_cache_bytes: usize,
    /// Bits per key of the whole-key bloom filters written for the column
    /// families read by point lookups (`spo`, `stats`, `gspo`); `0` = none.
    pub bloom_bits_per_key: f64,
    /// The most files RocksDB keeps open (table files beyond it are closed
    /// and reopened through its table cache); `-1` = unlimited, RocksDB's
    /// own default (one descriptor per table file).
    pub max_open_files: i32,
}

impl Default for RocksTuning {
    /// [`RocksTuning::from_env`].
    fn default() -> Self {
        RocksTuning::from_env()
    }
}

/// The tuning installed by [`set_default_rocks_tuning`] (`conf.ini`'s
/// `[storage]` keys in a server), if any.
static INSTALLED_TUNING: Mutex<Option<RocksTuning>> = Mutex::new(None);

/// Install the tuning stores of this process open with (a server installs
/// `conf.ini`'s `[storage] rocksdb_block_cache_mb` / `rocksdb_bloom` /
/// `rocksdb_max_open_files`); the environment ([`BLOCK_CACHE_ENV`]) still
/// overrides the block cache.
pub fn set_default_rocks_tuning(tuning: RocksTuning) {
    *INSTALLED_TUNING
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(tuning);
}

impl RocksTuning {
    /// The defaults — the installed tuning ([`set_default_rocks_tuning`]),
    /// else [`DEFAULT_BLOCK_CACHE_MB`], [`DEFAULT_BLOOM_BITS`] and
    /// [`DEFAULT_MAX_OPEN_FILES`] — with the
    /// block cache taken from [`BLOCK_CACHE_ENV`] when it is set to a number
    /// of MiB (the environment wins, as for the other storage settings). A
    /// value that is not one is logged (once per process) and ignored.
    pub fn from_env() -> RocksTuning {
        let installed = INSTALLED_TUNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let base = installed.unwrap_or(RocksTuning {
            block_cache_bytes: DEFAULT_BLOCK_CACHE_MB << 20,
            bloom_bits_per_key: DEFAULT_BLOOM_BITS,
            max_open_files: DEFAULT_MAX_OPEN_FILES,
        });
        let env = std::env::var(BLOCK_CACHE_ENV).ok();
        let (mb, warning) = block_cache_mb(env.as_deref());
        if let Some(w) = warning {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| crate::gs_warn!("rocksdb tuning: {w}"));
        }
        // Only a valid value overrides.
        let env_set = env
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| v.parse::<usize>().is_ok());
        RocksTuning {
            block_cache_bytes: if env_set {
                mb.saturating_mul(1 << 20)
            } else {
                base.block_cache_bytes
            },
            bloom_bits_per_key: base.bloom_bits_per_key,
            max_open_files: base.max_open_files,
        }
    }

    /// RocksDB's own defaults (per-column-family caches, no filters, no
    /// bound on open files): the options of stores before Phase 6.
    pub fn rocksdb_defaults() -> RocksTuning {
        RocksTuning {
            block_cache_bytes: 0,
            bloom_bits_per_key: 0.0,
            max_open_files: -1,
        }
    }
}

/// The process-wide LRU block cache of `bytes` capacity, created on first
/// use and shared by every store opened with that capacity.
fn shared_cache(bytes: usize) -> Cache {
    static CACHES: OnceLock<Mutex<Vec<(usize, Cache)>>> = OnceLock::new();
    let mut caches = CACHES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some((_, c)) = caches.iter().find(|(b, _)| *b == bytes) {
        return c.clone();
    }
    let cache = Cache::new_lru_cache(bytes);
    caches.push((bytes, cache.clone()));
    cache
}

/// The block cache size, in MiB, that [`BLOCK_CACHE_ENV`]'s value `v` asks
/// for, and a warning when it is set but is not a number of MiB (the default
/// is used then: an operator capping the cache with `64M` must learn that
/// the cap was not applied).
fn block_cache_mb(v: Option<&str>) -> (usize, Option<String>) {
    match v.map(str::trim).filter(|v| !v.is_empty()) {
        None => (DEFAULT_BLOCK_CACHE_MB, None),
        Some(t) => match t.parse::<usize>() {
            Ok(mb) => (mb, None),
            Err(_) => (
                DEFAULT_BLOCK_CACHE_MB,
                Some(format!(
                    "{BLOCK_CACHE_ENV}={t:?} is not a number of MiB; \
                     the default of {DEFAULT_BLOCK_CACHE_MB} MiB is used"
                )),
            ),
        },
    }
}

/// The options of column family `name`: LZ4 for the triple orderings, and
/// the shared block cache and bloom filters of `tuning`. The bulk build
/// writes its SST files with exactly these options.
pub(crate) fn cf_options(name: &str, tuning: &RocksTuning) -> Options {
    let mut o = Options::default();
    if matches!(name, CF_SPO | CF_POS | CF_OSP | CF_GSPO) {
        // Byte order = numeric order comes from the big-endian keys; just
        // enable a space-saving compressor.
        o.set_compression_type(DBCompressionType::Lz4);
    }
    let cache = tuning.block_cache_bytes > 0;
    let bloom = tuning.bloom_bits_per_key > 0.0 && matches!(name, CF_SPO | CF_STATS | CF_GSPO);
    if cache || bloom {
        let mut t = BlockBasedOptions::default();
        if cache {
            t.set_block_cache(&shared_cache(tuning.block_cache_bytes));
        }
        if bloom {
            // A full (not block-based) filter over whole keys.
            t.set_bloom_filter(tuning.bloom_bits_per_key, false);
        }
        o.set_block_based_table_factory(&t);
    }
    o
}

/// The state of the undo journal (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Journal {
    /// No transaction: mutations are not journaled.
    Off,
    /// A transaction is open; the next record gets this sequence number.
    Recording(u64),
    /// The journal of an ended transaction is still on disk because deleting
    /// (`replay == false`: it committed) or replaying (`replay == true`: it
    /// rolled back) it failed. Triple/quad writes are refused until a retry
    /// ([`RocksStore::heal_journal`]) succeeds.
    Stale { replay: bool, why: String },
}

/// Which id space a dictionary term belongs to (the `dict` CF key tag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TermSpace {
    /// IRIs and blank nodes (ids `< LITERAL_FIRST_ID`).
    Entity,
    /// Literals (public ids `>= LITERAL_FIRST_ID`).
    Literal,
    /// Predicates (their own id space).
    Predicate,
}

impl TermSpace {
    /// The `dict` CF key tag of this space.
    pub(crate) fn tag(self) -> u8 {
        match self {
            TermSpace::Entity => b'E',
            TermSpace::Literal => b'L',
            TermSpace::Predicate => b'P',
        }
    }

    fn from_tag(tag: u8) -> Option<TermSpace> {
        match tag {
            b'E' => Some(TermSpace::Entity),
            b'L' => Some(TermSpace::Literal),
            b'P' => Some(TermSpace::Predicate),
            _ => None,
        }
    }
}

// Global counter keys (single byte).
pub(crate) const K_TRIPLES: &[u8] = b"T";
pub(crate) const K_PREDS: &[u8] = b"P";
pub(crate) const K_SUBJECTS: &[u8] = b"S";
pub(crate) const K_OBJECTS: &[u8] = b"O";

// Tagged per-key counter prefixes.
pub(crate) const T_CARD: u8 = b'c'; // c|p          -> pred_card(p)
pub(crate) const T_PSUBJ: u8 = b'u'; // u|p         -> pred_distinct_subj(p)
pub(crate) const T_POBJ: u8 = b'v'; // v|p          -> pred_distinct_obj(p)
pub(crate) const T_SUB: u8 = b's'; // s|s          -> per-subject count
pub(crate) const T_OBJ: u8 = b'o'; // o|o          -> per-object count
pub(crate) const T_PS: u8 = b'x'; // x|p|s         -> per-(pred,subj) count
pub(crate) const T_PO: u8 = b'y'; // y|p|o         -> per-(pred,obj) count

/// The in-memory mirror of one predicate's `c|`/`u|`/`v|` counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PredCounts {
    /// `c|p`: triples with the predicate.
    card: u64,
    /// `u|p`: its distinct subjects.
    subjects: u64,
    /// `v|p`: its distinct objects.
    objects: u64,
}

/// A persistent, RocksDB-backed triple store. Implements the same
/// [`TripleSource`] + [`MutableStore`] seam as [`TripleStore`](crate::store::TripleStore),
/// so it is a drop-in [`StorageBackend`](crate::store::StorageBackend).
pub struct RocksStore {
    /// The idle scan iterators (see the module docs). Declared before `db`:
    /// fields are dropped in declaration order, and every pooled iterator
    /// reads `db`.
    pool: IterPool,
    db: DB,
    /// The long lists read lately, and what readers have spent without them;
    /// its epoch is the generation of the pool (which moves after every
    /// change).
    lists: KeptLists,
    /// The predicates' groups by size, as counted for queries; its epoch is
    /// the same.
    groups: KeptGroups,
    /// The predicates' distinct objects in `ORDER BY` order, as made for
    /// queries; its epoch is the same.
    orders: ValueOrders,
    // In-memory caches of the four global counters (reloaded from the `stats` CF
    // on open) so the hot read path never touches disk for them.
    triple_count: u64,
    num_predicates: u64,
    distinct_subjects: u64,
    distinct_objects: u64,
    /// The mirror of the `c|`/`u|`/`v|` counters, by predicate (see the
    /// module docs); predicates without triples are absent.
    preds: BTreeMap<PredId, PredCounts>,
    /// The first write failure not yet collected by [`take_error`](Self::take_error).
    error: Mutex<Option<String>>,
    /// The transaction undo journal (see the module docs).
    journal: Mutex<Journal>,
    /// Terms of the triples and quads a journal replay removed (see
    /// [`take_replayed`](Self::take_replayed)).
    replayed: Mutex<Vec<(TermSpace, u32)>>,
    /// Whether the `meta` CF may hold pending reclamation candidates (left
    /// by a journal replay at open; see
    /// [`pending_reclaim`](Self::pending_reclaim)).
    pending: AtomicBool,
    /// Every read fails (see [`RocksStore::debug_fail_reads`]).
    fail_reads: AtomicBool,
    /// The write batches written since a write hook was installed, and the
    /// hook (see [`RocksStore::debug_set_write_hook`]).
    writes: AtomicU64,
    write_hook: Mutex<Option<WriteHook>>,
    /// Test-only failpoints (see [`RocksStore::inject_failures`]).
    #[cfg(test)]
    failpoints: Failpoints,
}

/// A hook run after each write batch a store writes, with the number of
/// batches written since it was installed (see
/// [`RocksStore::debug_set_write_hook`]).
pub type WriteHook = Arc<dyn Fn(u64) + Send + Sync>;

/// Test-only write-failure injection, standing in for e.g. `ENOSPC`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Failpoints {
    /// Writes to the `dict` and `gspo` column families fail.
    pub(crate) side_writes: std::sync::atomic::AtomicBool,
    /// Deleting the undo journal fails.
    pub(crate) journal_clear: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl Failpoints {
    fn hit(flag: &std::sync::atomic::AtomicBool, what: &str) -> Result<()> {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(GStoreError::Database(format!(
                "rocksdb write ({what}): injected failure (No space left on device)"
            )));
        }
        Ok(())
    }
}

impl std::fmt::Debug for RocksStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RocksStore")
            .field("path", &self.db.path())
            .field("triple_count", &self.triple_count)
            .finish()
    }
}

/// The value of a counter key (`be64`); `None` for a value of another size.
fn counter_value(v: &[u8]) -> Option<u64> {
    let b: [u8; 8] = v.try_into().ok()?;
    Some(u64::from_be_bytes(b))
}

/// The subjects of a predicate with their triple counts: its `x|p|s`
/// counter keys, walked by an iterator bounded to them. (Not one of the pool:
/// it is kept for a whole query, which reads many keys or few.)
struct CounterRuns<'a> {
    it: DBRawIterator<'a>,
    pred: PredId,
    /// The counter the iterator is at, once it was moved to one.
    at: Option<(EntityLiteralId, u64)>,
    ended: bool,
    /// Keys stepped over, and the ids they passed: how close the subjects
    /// are, which says how many keys a seek would skip.
    steps: u64,
    passed: u64,
}

impl CounterRuns<'_> {
    /// The counter at the iterator's position; at its end, or after a read
    /// error, which is reported, nothing any more.
    fn read(&mut self) -> Option<(EntityLiteralId, u64)> {
        let read = match self.it.item() {
            Some((k, v)) => check_len(CF_STATS, k, TAG2_LEN).and_then(|()| {
                let n = counter_value(v).ok_or("a counter that is not 8 bytes long")?;
                Ok(Some((de(&k[5..9]), n)))
            }),
            None => match self.it.status() {
                Ok(()) => Ok(None),
                Err(e) => Err(e.into_string()),
            },
        };
        self.at = read.unwrap_or_else(|e| {
            note_read_error(format!("rocksdb read ({CF_STATS}): {e}"));
            None
        });
        self.ended = self.at.is_none();
        self.at
    }
}

impl SubjectRuns for CounterRuns<'_> {
    /// Steps to a subject that should be near and seeks one that should be
    /// far, by how close the subjects it stepped over were. It takes one step
    /// before a seek, too: that is cheap, and shows when they begin to lie
    /// further apart, where the next one is the subject wanted again.
    fn seek(&mut self, from: EntityLiteralId) -> Option<(EntityLiteralId, u64)> {
        if self.ended {
            return None;
        }
        if let Some((at, n)) = self.at {
            if at >= from {
                return Some((at, n));
            }
            let far = u64::from(from - at) * self.steps > self.passed * STEPS_PER_SEEK;
            let mut reached = (at, n);
            for _ in 0..if far { 1 } else { 2 * STEPS_PER_SEEK } {
                self.it.next();
                reached = self.read()?;
                self.steps += 1;
                if reached.0 >= from {
                    break;
                }
            }
            self.passed += u64::from(reached.0 - at);
            if self.steps > 1024 {
                // The last steps count more than the ones long before.
                self.steps /= 2;
                self.passed /= 2;
            }
            if reached.0 >= from {
                return Some(reached);
            }
        }
        self.it.seek(tag2(T_PS, self.pred, from));
        self.read()
    }
}

/// The triples of a predicate in the order of their objects: its POS keys,
/// walked by an iterator bounded to them. (Not one of the pool, as
/// [`CounterRuns`].)
struct PosOrder<'a> {
    it: DBRawIterator<'a>,
    pred: PredId,
    /// The triple `(object, subject)` the iterator is at, once it was moved to
    /// one.
    at: Option<(EntityLiteralId, EntityLiteralId)>,
    ended: bool,
    /// How many steps are tried before a seek.
    tries: u64,
}

impl PosOrder<'_> {
    /// The triple at the iterator's position; at its end, or after a read
    /// error, which is reported, nothing any more.
    fn read(&mut self) -> Option<(EntityLiteralId, EntityLiteralId)> {
        let read = match self.it.key() {
            Some(k) => check_len(CF_POS, k, 12).map(|()| Some((de(&k[4..8]), de(&k[8..12])))),
            None => match self.it.status() {
                Ok(()) => Ok(None),
                Err(e) => Err(e.into_string()),
            },
        };
        self.at = read.unwrap_or_else(|e| {
            note_read_error(format!("rocksdb read ({CF_POS}): {e}"));
            None
        });
        self.ended = self.at.is_none();
        self.at
    }
}

impl ByObject for PosOrder<'_> {
    fn step_cost(&self) -> u64 {
        OBJECT_STEP_COST
    }

    fn seek_cost(&self) -> u64 {
        OBJECT_SEEK_COST
    }

    /// Steps to a triple that should be near and seeks one that should be
    /// far. Each time steps get there more of them are tried, and only one
    /// after they did not, so what is stepped over in vain is not more than
    /// what was not. (Coming to the very next triple says nothing.)
    fn seek(
        &mut self,
        from: (EntityLiteralId, EntityLiteralId),
    ) -> Option<(EntityLiteralId, EntityLiteralId)> {
        if self.ended {
            return None;
        }
        if let Some(at) = self.at {
            if at >= from {
                return Some(at);
            }
            let next = at.0 == from.0 && at.1.checked_add(1) == Some(from.1);
            for _ in 0..self.tries {
                self.it.next();
                let reached = self.read()?;
                if reached >= from {
                    if !next {
                        self.tries = (2 * self.tries).min(2 * STEPS_PER_SEEK);
                    }
                    return Some(reached);
                }
            }
            self.tries = 1;
        }
        self.it.seek(key3(self.pred, from.0, from.1));
        self.read()
    }
}

/// The smallest key greater than every key starting with `prefix` (the
/// exclusive upper bound of a prefix scan); `None` when there is none (an
/// empty or all-`0xFF` prefix).
pub(crate) fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// A scan's read error, or the error a visitor stopped it with.
enum ScanError {
    Read(String),
    Visit(String),
}

impl ScanError {
    /// As a [`GStoreError`]: a read error names what was read.
    fn into_error(self, what: &str) -> GStoreError {
        match self {
            ScanError::Read(e) => GStoreError::Database(format!("rocksdb read ({what}): {e}")),
            ScanError::Visit(e) => GStoreError::Database(e),
        }
    }
}

/// After how many keys of one predicate `distinct_p_of_s` seeks past it
/// instead of stepping on.
const SKIP_AFTER: u32 = 8;

/// About how many keys a counter iterator steps over in the time of one seek
/// (`CounterRuns`).
const STEPS_PER_SEEK: u64 = 16;

/// What a pair of a predicate's list costs in the unit of
/// [`TripleSource::pair_list_cost`]: the key is read from the POS range, the
/// pair copied out and sorted by subject. Measured, reading a list took as
/// long as an `exists` for every three of its pairs (most are answered by a
/// bloom filter), or as one subject's objects for every ten.
const PAIR_READ_COST: u64 = 24;

/// What one subject's objects cost in that unit: an iterator seek. (More where
/// the write buffer and several files have to be searched.)
const RUN_SEEK_COST: u64 = 10 * PAIR_READ_COST;

/// What an `exists` costs in that unit where the bloom filter answers it. (One
/// that finds its triple reads the block, and takes two to three times as
/// long.)
const EXISTS_COST: u64 = 3 * PAIR_READ_COST;

/// What a subject of a lazy walk costs in the same unit: its counter key, and
/// a seek to its run in SPO. Measured with the blocks in memory, a walk took
/// two thirds of the time this says.
const WALK_SEEK_COST: u64 = 300;

/// What a block that a walk had to read, as the block cache did not hold it,
/// costs in seeks: as much as the pairs in a block of the list (some 300 in
/// 4 KiB). The subjects of a predicate that few have lie far apart in SPO,
/// so every seek may read a block of its own; a walk within its account then
/// still reads no more blocks than the list.
const WALK_BLOCK_SEEKS: u64 = 300 * PAIR_READ_COST / WALK_SEEK_COST;

/// After how many subjects a lazy walk looks at its reader's cancel flag.
const WALK_POLL: u64 = 1024;

/// What the next triple of a predicate by object costs in that unit, and one
/// far from the last ([`ByObject`]). Measured, a step took between a third and
/// three quarters of the time of a pair, and a seek more than twice that of the
/// look-ups of the subjects of a short predicate in a long one.
const OBJECT_STEP_COST: u64 = 12;
const OBJECT_SEEK_COST: u64 = 256;

/// The cost of finding the triples of a subject or an object, for
/// [`KeptOrder`].
const ORDER_LOOKUP: u64 = 128;

/// `so_by_p` walks a predicate's subjects with SPO seeks when it has at
/// least this many triples per distinct subject (see the module docs).
pub(crate) const SEEK_RUN: u64 = 32;

// ---- the scan iterator pool (see the module docs) ---------------------------

/// The column families whose scans lease pooled iterators: the triple
/// orderings and the statistics, which the query path reads.
const POOLED_CFS: [&str; 4] = [CF_SPO, CF_POS, CF_OSP, CF_STATS];
/// The most idle iterators the pool keeps.
const POOL_MAX_IDLE: usize = 64;
/// A pooled scan retires the idle iterators created longer ago than this
/// (the pool's `max_age`).
const POOL_MAX_AGE: Duration = Duration::from_secs(1);
/// The deleted or overwritten keys a pooled iterator skips in one step
/// before it stops with an `Incomplete` status (and its scan resumes on a
/// fresh, bounded iterator).
const POOL_SKIP_LIMIT: u64 = 256;

/// The index in [`POOLED_CFS`] of column family `cf`, if its scans are
/// pooled.
fn pooled_cf(cf: &str) -> Option<usize> {
    POOLED_CFS.iter().position(|&c| c == cf)
}

/// An iterator of the pool. Its lifetime is extended to `'static`: the
/// pool that holds it is a field of the [`RocksStore`] declared before the
/// `db` it reads, so it is dropped first, and a leased one borrows the
/// store (see [`IterPool`]).
type PoolIter = DBRawIterator<'static>;

/// An idle iterator, or one on lease.
struct PoolEntry {
    /// The index of its column family in [`POOLED_CFS`].
    cf: usize,
    /// The pool's generation when it was created (see [`IterPool`]).
    generation: u64,
    /// When it was created.
    born: Instant,
    it: PoolIter,
}

/// The idle scan iterators of a store (see the module docs).
///
/// `generation` moves after every change of the store's contents (and
/// at close); an iterator is tagged with the generation read *before* it
/// was created, so it can only be newer than its tag, never older, and
/// one tagged with an older generation than the current one is never
/// leased. Writers bump the generation after their write is applied:
/// a scan that starts after the write returned sees the new generation
/// and so a view that includes the write.
struct IterPool {
    generation: AtomicU64,
    idle: Mutex<Vec<PoolEntry>>,
    /// A pooled scan retires the idle iterators created longer ago than
    /// this: [`POOL_MAX_AGE`]. (Tests that count the leases of several
    /// scans lift it, so a slow machine cannot retire an iterator between
    /// two of them.)
    max_age: Duration,
    /// Pooled iterators created, leases served from the pool, and scans
    /// resumed on a fresh iterator after an `Incomplete` status (tests
    /// read them; relaxed counters).
    created: AtomicU64,
    reused: AtomicU64,
    resumed: AtomicU64,
}

impl Default for IterPool {
    fn default() -> IterPool {
        IterPool {
            generation: AtomicU64::new(0),
            idle: Mutex::default(),
            max_age: POOL_MAX_AGE,
            created: AtomicU64::new(0),
            reused: AtomicU64::new(0),
            resumed: AtomicU64::new(0),
        }
    }
}

impl IterPool {
    fn lock(&self) -> MutexGuard<'_, Vec<PoolEntry>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An idle iterator of column family `cf` of the current generation,
    /// if there is one. Idle iterators of an older generation, or created
    /// more than `max_age` ([`POOL_MAX_AGE`]) ago, are retired first
    /// (dropped once the lock is released: dropping one may release table
    /// files).
    fn take(&self, cf: usize) -> Option<PoolEntry> {
        let now = Instant::now();
        let generation = self.generation.load(Ordering::SeqCst);
        let mut retired = Vec::new();
        let found = {
            let mut idle = self.lock();
            let mut i = 0;
            while i < idle.len() {
                let e = &idle[i];
                if e.generation != generation || now.duration_since(e.born) > self.max_age {
                    retired.push(idle.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            idle.iter()
                .rposition(|e| e.cf == cf)
                .map(|i| idle.swap_remove(i))
        };
        drop(retired);
        if found.is_some() {
            self.reused.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    /// Return a leased iterator: kept for reuse if no change happened since
    /// it was created and the pool has room, else dropped.
    fn give_back(&self, e: PoolEntry) {
        if e.generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        let mut idle = self.lock();
        if idle.len() < POOL_MAX_IDLE {
            idle.push(e);
        } else {
            drop(idle);
            drop(e);
        }
    }

    /// The store changed (or closes): no idle iterator may be leased again.
    /// Bumps the generation, then drops every idle iterator.
    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let stale = std::mem::take(&mut *self.lock());
        drop(stale);
    }
}

/// A pooled iterator on lease: given back to the pool when dropped.
struct Lease<'a> {
    pool: &'a IterPool,
    entry: Option<PoolEntry>,
}

impl Lease<'_> {
    fn it(&mut self) -> &mut PoolIter {
        &mut self.entry.as_mut().expect("a lease holds its iterator").it
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(e) = self.entry.take() {
            self.pool.give_back(e);
        }
    }
}

/// The last key a pooled scan visited, kept so that the scan can resume
/// after it: inline up to 16 bytes (every key the pooled column families
/// hold), on the heap for a longer one (a damaged store's).
struct LastKey {
    inline: [u8; 16],
    len: usize,
    heap: Vec<u8>,
    set: bool,
}

impl LastKey {
    fn new() -> LastKey {
        LastKey {
            inline: [0; 16],
            len: 0,
            heap: Vec::new(),
            set: false,
        }
    }

    #[inline]
    fn set(&mut self, k: &[u8]) {
        self.set = true;
        if let Ok(k) = <&[u8; KEY3_LEN]>::try_from(k) {
            // A triple key (most keys): a fixed-size copy.
            self.inline[..KEY3_LEN].copy_from_slice(k);
            self.len = KEY3_LEN;
        } else if k.len() <= self.inline.len() {
            self.inline[..k.len()].copy_from_slice(k);
            self.len = k.len();
        } else {
            self.heap.clear();
            self.heap.extend_from_slice(k);
            self.len = usize::MAX;
        }
    }

    /// Where a resumed scan of `prefix` starts: the smallest key after the
    /// last one visited (that key followed by `0x00`, in RocksDB's bytewise
    /// order), or the prefix itself when none was visited.
    fn resume_at(&self, prefix: &[u8]) -> Vec<u8> {
        if !self.set {
            return prefix.to_vec();
        }
        let mut k = if self.len == usize::MAX {
            self.heap.clone()
        } else {
            self.inline[..self.len].to_vec()
        };
        k.push(0);
        k
    }
}

/// Visit the keys of `it` from `start` (an empty `start`: the first key) as
/// long as they begin with `prefix`, until `f` returns `Ok(false)` or an
/// error, recording each visited key in `last` when `incomplete_resumes`
/// (a pooled iterator's scan, the only one that can resume). `Ok(true)`
/// when the range ended or `f` stopped; `Ok(false)` when
/// `incomplete_resumes` and the iterator gave up with an `Incomplete`
/// status (too many deleted keys in one step: the caller resumes after
/// `last`).
///
/// Generic and inlined, like the loop it replaced, so the visitor of a
/// full scan (`iter_all`: every key of the store) is inlined into it; an
/// empty `prefix` is not compared at all (a `bcmp` call per key in a
/// profile of such a scan).
#[inline]
fn visit_range<F>(
    it: &mut DBRawIterator<'_>,
    start: &[u8],
    prefix: &[u8],
    incomplete_resumes: bool,
    last: &mut LastKey,
    f: &mut F,
) -> std::result::Result<bool, ScanError>
where
    F: FnMut(&[u8], &[u8]) -> std::result::Result<bool, String>,
{
    if start.is_empty() {
        it.seek_to_first();
    } else {
        it.seek(start);
    }
    let bounded = !prefix.is_empty();
    while let Some((k, v)) = it.item() {
        if (bounded && !k.starts_with(prefix)) || !f(k, v).map_err(ScanError::Visit)? {
            return Ok(true);
        }
        if incomplete_resumes {
            last.set(k);
        }
        it.next();
    }
    match it.status() {
        Ok(()) => Ok(true),
        Err(e) if incomplete_resumes && e.kind() == ErrorKind::Incomplete => Ok(false),
        Err(e) => Err(ScanError::Read(e.into_string())),
    }
}

impl RocksStore {
    /// Open (creating if absent) a RocksDB triple store at directory `path`,
    /// with the default [`RocksTuning`] (shared block cache, bloom filters).
    /// Persisted data and maintained statistics are reloaded.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<RocksStore> {
        RocksStore::open_with(path, &RocksTuning::default())
    }

    /// [`open`](Self::open) with explicit tuning.
    ///
    /// A journal left behind (by a process that died in a transaction or
    /// statement) is undone first, in bounded chunks; the dictionary terms
    /// the undo may have left unreferenced are kept in the pending range
    /// until they are checked and freed ([`pending_reclaim`](Self::pending_reclaim),
    /// [`settle_pending`](Self::settle_pending), or
    /// [`take_replayed`](Self::take_replayed)), so no crash leaves them
    /// behind as orphans (see the module docs).
    pub fn open_with<P: AsRef<Path>>(path: P, tuning: &RocksTuning) -> Result<RocksStore> {
        RocksStore::open_inner(path.as_ref(), tuning)
    }

    fn open_inner(path: &Path, tuning: &RocksTuning) -> Result<RocksStore> {
        let mut db_opts = Options::default();
        db_opts.create_if_missing(true);
        db_opts.create_missing_column_families(true);
        // Bounded resources (options only, the files are the same): open
        // table files, old info logs, and the WAL kept alive by column
        // families that are written rarely (see the constants).
        db_opts.set_max_open_files(tuning.max_open_files);
        db_opts.set_keep_log_file_num(KEEP_LOG_FILES);
        db_opts.set_max_total_wal_size(MAX_TOTAL_WAL_BYTES);
        db_opts.set_advise_random_on_open(ADVISE_RANDOM_ON_OPEN);

        let cfs = ALL_CFS
            .iter()
            .map(|name| ColumnFamilyDescriptor::new(*name, cf_options(name, tuning)))
            .collect::<Vec<_>>();
        let db = DB::open_cf_descriptors(&db_opts, path, cfs)
            .map_err(|e| GStoreError::Database(format!("rocksdb open: {e}")))?;

        let mut store = RocksStore {
            pool: IterPool::default(),
            lists: KeptLists::new(PAIR_READ_COST, 0),
            groups: KeptGroups::default(),
            orders: ValueOrders::default(),
            db,
            triple_count: 0,
            num_predicates: 0,
            distinct_subjects: 0,
            distinct_objects: 0,
            preds: BTreeMap::new(),
            error: Mutex::new(None),
            journal: Mutex::new(Journal::Off),
            replayed: Mutex::new(Vec::new()),
            pending: AtomicBool::new(true),
            fail_reads: AtomicBool::new(false),
            writes: AtomicU64::new(0),
            write_hook: Mutex::new(None),
            #[cfg(test)]
            failpoints: Failpoints::default(),
        };
        store.load_counters()?;
        // A journal left behind is an uncommitted transaction or statement
        // (or a rollback cut short) of a process that died: undo it before
        // anything reads, in bounded chunks whose candidates are kept in the
        // pending range (see the module docs). The replay reloads the
        // counters once it has run.
        store.recover_journal()?;
        // Whether candidates wait (also ones an earlier open left): read
        // once here, cleared once they are settled.
        store.pending_reclaim(1)?;
        store.sync_wal()?;
        Ok(store)
    }

    /// (Re)load the cached global counters and the `c|`/`u|`/`v|` mirror from
    /// the `stats` CF.
    fn load_counters(&mut self) -> Result<()> {
        let global = |key: &[u8]| -> Result<u64> {
            self.get_counter(key)
                .map_err(|e| GStoreError::Database(format!("rocksdb read (stats): {e}")))
        };
        let (t, p, s, o) = (
            global(K_TRIPLES)?,
            global(K_PREDS)?,
            global(K_SUBJECTS)?,
            global(K_OBJECTS)?,
        );
        let mut preds: BTreeMap<PredId, PredCounts> = BTreeMap::new();
        for tag in [T_CARD, T_PSUBJ, T_POBJ] {
            self.try_scan(CF_STATS, &[tag], |k, v| {
                let (true, Some(n)) = (k.len() == 5, counter_value(v)) else {
                    return Err(format!("corrupt rocksdb counter {k:?}"));
                };
                let c = preds.entry(de(&k[1..5])).or_default();
                match tag {
                    T_CARD => c.card = n,
                    T_PSUBJ => c.subjects = n,
                    _ => c.objects = n,
                }
                Ok(true)
            })
            .map_err(|e| e.into_error("stats"))?;
        }
        preds.retain(|_, c| c.card > 0);
        self.triple_count = t;
        self.num_predicates = p;
        self.distinct_subjects = s;
        self.distinct_objects = o;
        self.preds = preds;
        Ok(())
    }

    /// Flush memtables to SST so all data is durable on disk (every column
    /// family: triples, statistics, dictionary, named graphs and metadata).
    pub fn flush(&self) -> Result<()> {
        // Idle iterators pin the memtables being flushed (see the module
        // docs): let them go.
        self.pool.invalidate();
        for name in ALL_CFS {
            self.db
                .flush_cf(self.cf(name))
                .map_err(|e| GStoreError::Database(format!("rocksdb flush: {e}")))?;
        }
        self.pool.invalidate();
        Ok(())
    }

    /// Fsync RocksDB's write-ahead log: every write acknowledged so far survives
    /// a power failure, not only a process crash. Cheaper than [`flush`](Self::flush)
    /// (no memtable → SST compaction); the `Database` facade calls it at each
    /// commit point.
    #[track_caller]
    pub fn sync_wal(&self) -> Result<()> {
        self.db
            .flush_wal(true)
            .map_err(|e| GStoreError::Database(format!("rocksdb WAL sync: {e}")))?;
        // Recorded for the fsync audit (review tests-b#3).
        crate::sync_probe::rocks_wal_synced(self.db.path());
        Ok(())
    }

    /// The directory this RocksDB store lives in.
    pub fn path(&self) -> PathBuf {
        self.db.path().to_path_buf()
    }

    /// Write a consistent, openable point-in-time copy of the whole store (all
    /// column families) into the **new** directory `dest` via a RocksDB
    /// checkpoint (hard-linked SST files where possible). `dest` must not exist.
    pub fn checkpoint_to<P: AsRef<Path>>(&self, dest: P) -> Result<()> {
        let cp = Checkpoint::new(&self.db)
            .map_err(|e| GStoreError::Database(format!("rocksdb checkpoint: {e}")))?;
        cp.create_checkpoint(dest.as_ref())
            .map_err(|e| GStoreError::Database(format!("rocksdb checkpoint: {e}")))
    }

    /// Ingest the finished SST files `files` (sorted keys, written with the
    /// options [`cf_options`] gives `cf`) into column family `cf`, moving
    /// them into the store. For the bulk build, on a fresh store: the cached
    /// counters are not reloaded (reopen the store).
    pub(crate) fn ingest_sst(&self, cf: &str, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let mut opts = IngestExternalFileOptions::default();
        opts.set_move_files(true);
        let res = self
            .db
            .ingest_external_file_cf_opts(self.cf(cf), &opts, files.to_vec());
        self.pool.invalidate();
        res.map_err(|e| GStoreError::Database(format!("rocksdb ingest ({cf}): {e}")))
    }

    /// Collect (and clear) the first write error recorded since the last call.
    /// `insert`/`remove` report a failed write as "not applied" and stash the
    /// error here instead of panicking.
    pub fn take_error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn record_error_msg(&self, what: &str, e: &str) {
        let mut slot = self.error.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(format!("rocksdb write ({what}): {e}"));
        }
    }

    /// Test-only: the write-failure injection switches of this store.
    #[cfg(test)]
    pub(crate) fn inject_failures(&self) -> &Failpoints {
        &self.failpoints
    }

    /// A test hook: while `on`, every read of the triple orderings and the
    /// statistics fails as an I/O error would — reported through
    /// [`note_read_error`]; lists come back empty, counts zero, existence
    /// checks `true` — and writes, which read first, fail.
    #[doc(hidden)]
    pub fn debug_fail_reads(&self, on: bool) {
        self.fail_reads.store(on, Ordering::SeqCst);
    }

    /// The `x|p|s` counters of `pred`, from the first one on.
    fn counter_runs(&self, pred: PredId) -> CounterRuns<'_> {
        let failed = self.injected_read_failure();
        if let Some(e) = &failed {
            note_read_error(format!("rocksdb read ({CF_STATS}): {e}"));
        }
        let prefix = tag1(T_PS, pred);
        CounterRuns {
            it: self.raw_iter(CF_STATS, prefix_end(&prefix)),
            pred,
            at: None,
            ended: failed.is_some(),
            steps: 0,
            passed: 0,
        }
    }

    /// The triples of `pred` in the order of their objects, read as they are
    /// asked for.
    fn pos_order(&self, pred: PredId) -> PosOrder<'_> {
        let failed = self.injected_read_failure();
        if let Some(e) = &failed {
            note_read_error(format!("rocksdb read ({CF_POS}): {e}"));
        }
        PosOrder {
            it: self.raw_iter(CF_POS, prefix_end(&pred.to_be_bytes())),
            pred,
            at: None,
            ended: failed.is_some(),
            tries: 2 * STEPS_PER_SEEK,
        }
    }

    /// The injected read failure, while [`debug_fail_reads`](Self::debug_fail_reads) is on.
    #[inline]
    fn injected_read_failure(&self) -> Option<String> {
        self.fail_reads
            .load(Ordering::Relaxed)
            .then(|| "injected read failure (Input/output error)".to_string())
    }

    /// A test hook for crash tests: run `hook` after every write batch this
    /// store writes from now on (each triple or quad change, dictionary
    /// batch and journal deletion is one), with the number written since
    /// the call — so a test child can stop at an exact point of a statement
    /// (and be killed there). `None` removes it. Only the batch counter is
    /// touched when no hook is installed.
    #[doc(hidden)]
    pub fn debug_set_write_hook(&self, hook: Option<WriteHook>) {
        self.writes.store(0, Ordering::SeqCst);
        *self
            .write_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Write `wb` atomically (every write of this store goes through here),
    /// then run the write hook, if one is installed.
    fn write(&self, wb: WriteBatch) -> std::result::Result<(), rocksdb::Error> {
        let res = self.db.write(wb);
        // Also after a failed write: no pooled view taken before a write
        // whose outcome is unknown is leased after it.
        self.pool.invalidate();
        res?;
        let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        let hook = self
            .write_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(n);
        }
        Ok(())
    }

    // ---- transaction undo journal (meta CF) -----------------------------

    fn journal_state(&self) -> std::sync::MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start journaling mutations for a transaction or an auto-commit
    /// statement (see the module docs). Fails if one is already being
    /// journaled, or if the journal of an earlier one is still stale and
    /// cannot be cleaned up now.
    pub fn begin_journal(&mut self) -> Result<()> {
        self.heal_journal()?;
        let mut j = self.journal_state();
        if *j != Journal::Off {
            return Err(GStoreError::Database(
                "rocksdb: a transaction is already being journaled".into(),
            ));
        }
        *j = Journal::Recording(0);
        Ok(())
    }

    /// Whether a transaction's mutations are currently being journaled.
    pub fn journaling(&self) -> bool {
        matches!(*self.journal_state(), Journal::Recording(_))
    }

    /// Commit the journaled transaction: delete its undo journal in one atomic
    /// batch. On failure the journal stays stale (writes are refused) until a
    /// later [`heal_journal`](Self::heal_journal) deletes it.
    pub fn commit_journal(&mut self) -> Result<()> {
        self.commit_journal_with(&[])
    }

    /// [`commit_journal`](Self::commit_journal), deleting the dictionary
    /// terms `frees` (the ids the transaction freed) in the same atomic batch
    /// as the journal: either the transaction is committed with its frees or
    /// (a crash before the batch) it is undone at the next open with its
    /// terms still stored. Without a journal the terms are deleted alone.
    ///
    /// The same call finishes a journal that was replayed but kept — by
    /// [`rollback_keeping_journal`](Self::rollback_keeping_journal) —
    /// deleting it with `frees`, the terms the replay left unreferenced.
    /// (A journal recovered at open is deleted chunk by chunk by the open
    /// itself, its candidates kept in the pending range.)
    pub fn commit_journal_with(&mut self, frees: &[(TermSpace, u32)]) -> Result<()> {
        let records = match &*self.journal_state() {
            Journal::Off => None,
            Journal::Recording(n) => Some(Some(*n)),
            Journal::Stale { replay: false, .. } => Some(None),
            Journal::Stale { replay: true, why } => {
                return Err(GStoreError::Database(format!(
                    "rocksdb: a rolled-back transaction's undo journal must be replayed first \
                     ({why})"
                )))
            }
        };
        let Some(records) = records else {
            return self.delete_terms(frees);
        };
        match self.clear_journal_with(records, frees) {
            Ok(()) => {
                *self.journal_state() = Journal::Off;
                Ok(())
            }
            Err(e) => {
                // Stale until a retry deletes it (the frees are then not
                // made; the terms stay as orphans).
                let why = e.to_string();
                *self.journal_state() = Journal::Stale {
                    replay: false,
                    why: why.clone(),
                };
                Err(GStoreError::Database(format!(
                    "rocksdb: a transaction's undo journal could not be cleared: {why}"
                )))
            }
        }
    }

    /// The dictionary ids completed journal replays left possibly
    /// unreferenced — the terms of the triples and quads they removed, and
    /// the terms the journal recorded as written new — since the last call:
    /// the replay at open (an interrupted transaction or statement undone),
    /// a rollback, or the retry that finished a replay cut short. The
    /// database takes them at open, after every statement and at every
    /// commit, and frees the ones nothing references.
    ///
    /// The candidates a replay at open left in the pending range are handed
    /// over too — all of them at once, deleted from the range here: a
    /// `Database` takes them in bounded batches instead, deleted with the
    /// terms it frees ([`pending_reclaim`](Self::pending_reclaim),
    /// [`settle_pending`](Self::settle_pending)). An error reading or
    /// deleting them leaves them pending.
    pub fn take_replayed(&self) -> Vec<(TermSpace, u32)> {
        let mut out =
            std::mem::take(&mut *self.replayed.lock().unwrap_or_else(PoisonError::into_inner));
        if self.pending.load(Ordering::SeqCst) {
            if let Ok(pending) = self.pending_reclaim(usize::MAX) {
                if self.settle_pending(&pending, &[]).is_ok() {
                    self.pending.store(false, Ordering::SeqCst);
                    out.extend(pending);
                }
            }
        }
        out
    }

    /// The first `limit` reclamation candidates (sorted by space tag, then
    /// id) a journal replay at open left in the pending range: the terms of
    /// the triples and quads it removed, and the terms the journal recorded
    /// as written new. They stay pending — a crash keeps them for the next
    /// open — until [`settle_pending`](Self::settle_pending) deletes them.
    pub fn pending_reclaim(&self, limit: usize) -> Result<Vec<(TermSpace, u32)>> {
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        self.try_scan(CF_META, PENDING_PREFIX, |k, _| {
            let rest = &k[PENDING_PREFIX.len()..];
            let space = (rest.len() == 5)
                .then(|| TermSpace::from_tag(rest[0]))
                .flatten()
                .ok_or_else(|| "corrupt rocksdb pending reclamation key".to_string())?;
            out.push((space, de(&rest[1..5])));
            Ok(out.len() < limit)
        })
        .map_err(|e| e.into_error("pending reclamation"))?;
        if out.is_empty() {
            // Settled: later `take_replayed` calls (one per statement of a
            // `Database`) need not look again.
            self.pending.store(false, Ordering::SeqCst);
        }
        Ok(out)
    }

    /// Delete the pending reclamation candidates `taken` (from
    /// [`pending_reclaim`](Self::pending_reclaim)) and the dictionary terms
    /// `frees` (those of them nothing references) in one atomic batch: a
    /// crash before it leaves both as they were, to be checked again.
    pub fn settle_pending(
        &self,
        taken: &[(TermSpace, u32)],
        frees: &[(TermSpace, u32)],
    ) -> Result<()> {
        let mut wb = WriteBatch::default();
        let meta = self.cf(CF_META);
        for (space, id) in taken {
            wb.delete_cf(meta, pending_key(*space, *id));
        }
        let dict = self.cf(CF_DICT);
        for (space, id) in frees {
            wb.delete_cf(dict, tag1(space.tag(), *id));
        }
        if wb.is_empty() {
            return Ok(());
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (pending reclamation): {e}")))
    }

    /// Roll back the journaled transaction: replay its undo journal newest
    /// first (restoring every triple and quad it changed), then delete it. On
    /// failure the journal stays stale (writes are refused) until a later
    /// [`heal_journal`](Self::heal_journal) finishes the rollback; a crash
    /// finishes it on the next [`open`](Self::open). The counter mirror is
    /// reloaded from the `stats` CF either way.
    pub fn rollback_journal(&mut self) -> Result<()> {
        if !self.journaling() {
            return Ok(());
        }
        *self.journal_state() = Journal::Stale {
            replay: true,
            why: String::new(),
        };
        self.heal_journal()
    }

    /// [`rollback_journal`](Self::rollback_journal), but the replayed
    /// journal stays on disk until
    /// [`commit_journal_with`](Self::commit_journal_with) deletes it in one
    /// batch with the terms the rollback leaves unreferenced (its
    /// [`take_replayed`](Self::take_replayed) terms that nothing references
    /// any more): a crash before that batch replays the journal again at the
    /// next open — which frees those terms then — so no crash leaves them
    /// behind as orphans. Triple and quad writes are refused in between. If
    /// the replay fails, the journal stays stale as after a failed
    /// [`rollback_journal`](Self::rollback_journal).
    pub fn rollback_keeping_journal(&mut self) -> Result<()> {
        if !self.journaling() {
            return Ok(());
        }
        self.replay_kept_journal()
    }

    /// Roll back the transaction whose commit failed to delete its undo
    /// journal ([`commit_journal_with`](Self::commit_journal_with) left it
    /// stale for deletion): replay the journal instead, keeping it as
    /// [`rollback_keeping_journal`](Self::rollback_keeping_journal) does
    /// until `commit_journal_with` deletes it with the terms the replay
    /// left unreferenced. Without this a later
    /// [`heal_journal`](Self::heal_journal) would delete the journal —
    /// committing the transaction — while a reopen before it would replay
    /// it, undoing the transaction (review gap-rocksdb-exec#5). If the
    /// replay fails, the journal stays stale for replay: the next write or
    /// open finishes the rollback, so the transaction never becomes
    /// durable. A no-op unless the journal is stale for deletion.
    pub fn rollback_uncleared_journal(&mut self) -> Result<()> {
        if !matches!(*self.journal_state(), Journal::Stale { replay: false, .. }) {
            return Ok(());
        }
        self.replay_kept_journal()
    }

    /// Replay the journal on disk, keeping it (see
    /// [`rollback_keeping_journal`](Self::rollback_keeping_journal)).
    fn replay_kept_journal(&mut self) -> Result<()> {
        // No longer recording while it replays: the replay's own writes
        // must not append records to the journal they undo (a crash replays
        // that journal again from its start anyway).
        *self.journal_state() = Journal::Stale {
            replay: true,
            why: "being rolled back".into(),
        };
        let res = self.replay_records_on_disk();
        let mut j = self.journal_state();
        match res {
            Ok(_) => {
                *j = Journal::Stale {
                    replay: false,
                    why: "rolled back; not deleted yet".into(),
                };
                Ok(())
            }
            Err(e) => {
                let why = e.to_string();
                *j = Journal::Stale {
                    replay: true,
                    why: why.clone(),
                };
                Err(GStoreError::Database(format!(
                    "rocksdb: a transaction's undo journal could not be replayed: {why}"
                )))
            }
        }
    }

    /// Retry the cleanup of a stale journal — one whose deletion (after a
    /// commit) or replay (after a rollback) failed; a no-op otherwise. Errs,
    /// keeping it stale, if the retry fails too.
    pub fn heal_journal(&mut self) -> Result<()> {
        let replay = match &*self.journal_state() {
            Journal::Stale { replay, .. } => *replay,
            _ => return Ok(()),
        };
        let res = if replay {
            self.replay_journal()
        } else {
            self.clear_journal_with(None, &[])
        };
        let mut j = self.journal_state();
        match res {
            Ok(()) => {
                *j = Journal::Off;
                Ok(())
            }
            Err(e) => {
                let why = e.to_string();
                *j = Journal::Stale {
                    replay,
                    why: why.clone(),
                };
                Err(GStoreError::Database(format!(
                    "rocksdb: a transaction's undo journal could not be {}: {why}",
                    if replay { "replayed" } else { "cleared" }
                )))
            }
        }
    }

    /// The reason triple/quad writes are refused, if they are (a stale journal).
    pub fn journal_error(&self) -> Option<String> {
        match &*self.journal_state() {
            Journal::Stale { replay, why } => Some(format!(
                "a transaction's undo journal could not be {} ({why}); writes are refused \
                 until that succeeds",
                if *replay { "replayed" } else { "cleared" }
            )),
            _ => None,
        }
    }

    /// The next journal key while a journal is recording (advancing its
    /// sequence number), else `None`.
    fn next_journal_key(&self) -> Option<Vec<u8>> {
        let mut j = self.journal_state();
        let Journal::Recording(seq) = &mut *j else {
            return None;
        };
        let key = journal_key(*seq);
        *seq += 1;
        Some(key)
    }

    /// Append the undo record of a mutation to `wb` when a transaction is being
    /// journaled. `undo` is the op that reverses it.
    fn journal_into(&self, wb: &mut WriteBatch, undo: u8, graph: Option<u32>, t: IdTriple) {
        let Some(key) = self.next_journal_key() else {
            return;
        };
        let mut val = Vec::with_capacity(18);
        val.push(undo);
        match graph {
            Some(g) => {
                val.push(REC_QUAD);
                val.extend_from_slice(&be(g));
            }
            None => {
                val.push(REC_TRIPLE);
                val.extend_from_slice(&[0; 4]);
            }
        }
        val.extend_from_slice(&key3(t.sub, t.pred, t.obj));
        wb.put_cf(self.cf(CF_META), key, val);
    }

    /// Append the record of a dictionary term written new to `wb` when a
    /// journal is recording, so that a replay hands the term over as a
    /// reclamation candidate (see the module docs). The record is an
    /// `UNDO_REMOVE` of the triple `(id, id, id)` with kind [`REC_TERM`]: a
    /// binary that predates term records replays it as the removal of a
    /// triple that cannot be stored at that point of the history (its term
    /// is new) — a no-op — and frees the term the same way.
    fn journal_term_into(&self, wb: &mut WriteBatch, space: TermSpace, id: u32) {
        let Some(key) = self.next_journal_key() else {
            return;
        };
        let mut val = Vec::with_capacity(18);
        val.push(UNDO_REMOVE);
        val.push(REC_TERM);
        val.extend_from_slice(&[space.tag(), 0, 0, 0]);
        val.extend_from_slice(&key3(id, id, id));
        wb.put_cf(self.cf(CF_META), key, val);
    }

    /// Every journal record `(undo op, kind, graph or term tag, triple)`,
    /// oldest first.
    #[allow(clippy::type_complexity)]
    fn journal_records(&self) -> Result<Vec<(u8, u8, u32, IdTriple)>> {
        let mut out = Vec::new();
        self.try_scan(CF_META, JOURNAL_PREFIX, |_, v| {
            out.push(decode_record(v)?);
            Ok(true)
        })
        .map_err(|e| e.into_error("journal"))?;
        Ok(out)
    }

    /// Recover the journal a process that died left behind (at open):
    /// undo it newest first in chunks of [`REPLAY_CHUNK`] records, read
    /// with a reverse iterator below the previous chunk. Each chunk's
    /// records are deleted, once undone, in one batch with its reclamation
    /// candidates (written to the pending range, one key per term), so the
    /// journal left on disk is always an older prefix: a crash during the
    /// recovery resumes where it stopped, and the replay holds one chunk of
    /// records at a time, whatever the journal's length (a `gadd` of
    /// millions of triples journals a record per triple and per new term).
    /// The counters are reloaded afterwards, whatever it got through.
    fn recover_journal(&mut self) -> Result<()> {
        let recovered = self.recover_journal_chunks();
        let reloaded = self.load_counters();
        recovered?;
        reloaded
    }

    fn recover_journal_chunks(&mut self) -> Result<()> {
        #[cfg(test)]
        let chunk_len = match REPLAY_CHUNK_FOR_TEST.with(std::cell::Cell::get) {
            0 => REPLAY_CHUNK,
            n => n,
        };
        #[cfg(not(test))]
        let chunk_len = REPLAY_CHUNK;
        let mut upper = JOURNAL_END.to_vec();
        #[cfg(test)]
        let mut chunks = 0usize;
        loop {
            // The newest records below `upper`, newest first.
            let mut records: Vec<(Vec<u8>, JournalRecord)> = Vec::new();
            {
                let mut it = self.raw_iter(CF_META, Some(upper.clone()));
                it.seek_to_last();
                while records.len() < chunk_len {
                    let Some((k, v)) = it.item() else { break };
                    if !k.starts_with(JOURNAL_PREFIX) {
                        break;
                    }
                    let rec = decode_record(v).map_err(GStoreError::Database)?;
                    records.push((k.to_vec(), rec));
                    it.prev();
                }
                it.status().map_err(|e| {
                    GStoreError::Database(format!("rocksdb read (journal): {}", e.into_string()))
                })?;
            }
            let Some((oldest, _)) = records.last() else {
                return Ok(());
            };
            let oldest = oldest.clone();
            #[cfg(test)]
            REPLAY_MAX_HELD.with(|m| m.set(m.get().max(records.len())));
            let mut candidates = std::collections::HashSet::new();
            for (_, (op, kind, tag, t)) in records {
                record_candidates(op, kind, tag, t, &mut candidates);
                self.apply_undo(op, kind, tag, t)?;
            }
            #[cfg(test)]
            {
                chunks += 1;
                if REPLAY_STOP_AFTER_CHUNKS.with(std::cell::Cell::get) == Some(chunks - 1) {
                    return Err(GStoreError::Database(
                        "rocksdb journal recovery: injected stop".into(),
                    ));
                }
            }
            let mut wb = WriteBatch::default();
            let meta = self.cf(CF_META);
            wb.delete_range_cf(meta, &oldest, &upper);
            for (space, id) in candidates {
                wb.put_cf(meta, pending_key(space, id), b"");
            }
            self.write(wb).map_err(|e| {
                GStoreError::Database(format!("rocksdb write (journal recovery): {e}"))
            })?;
            self.pending.store(true, Ordering::SeqCst);
            upper = oldest;
        }
    }

    /// Undo one journal record `(op, kind, tag, t)` (idempotent: it sets one
    /// key present or absent).
    fn apply_undo(&mut self, op: u8, kind: u8, tag: u32, t: IdTriple) -> Result<()> {
        let insert = op == UNDO_INSERT;
        match kind {
            REC_TERM => {}
            REC_QUAD => {
                self.quad_write(tag, t, insert)?;
            }
            _ => {
                let res = if insert {
                    self.write_insert(t)
                } else {
                    self.write_remove(t)
                };
                res.map_err(|e| {
                    GStoreError::Database(format!("rocksdb write (journal replay): {e}"))
                })?;
            }
        }
        Ok(())
    }

    /// Undo every journaled mutation (newest first), then delete the journal.
    /// Idempotent: a replay cut short is completed by running it again. The
    /// cached counters and the mirror are reloaded from the `stats` CF after
    /// the replay, whatever it got through.
    fn replay_journal(&mut self) -> Result<()> {
        if self.replay_records_on_disk()? {
            self.clear_journal_with(None, &[])?;
        }
        Ok(())
    }

    /// Undo every journaled mutation (newest first), keeping the journal;
    /// `Ok(false)` when there is none. The cached counters and the mirror
    /// are reloaded from the `stats` CF after the replay, whatever it got
    /// through.
    fn replay_records_on_disk(&mut self) -> Result<bool> {
        let records = self.journal_records()?;
        if records.is_empty() {
            return Ok(false);
        }
        let replayed = self.replay_records(records);
        let reloaded = self.load_counters();
        replayed?;
        reloaded?;
        Ok(true)
    }

    fn replay_records(&mut self, records: Vec<(u8, u8, u32, IdTriple)>) -> Result<()> {
        // Undoing an insert may leave its terms unreferenced, and so may
        // a term written new. They are handed over (`take_replayed`) only
        // once the whole replay has run: a replay cut short adds nothing,
        // and the retry that completes it adds them once.
        let mut terms = Vec::new();
        for (op, kind, tag, t) in &records {
            record_candidates(*op, *kind, *tag, *t, &mut terms);
        }
        for (op, kind, tag, t) in records.into_iter().rev() {
            self.apply_undo(op, kind, tag, t)?;
        }
        self.replayed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(terms);
        Ok(())
    }

    /// Delete the journal — the `Some(n)` records a recording journal wrote,
    /// or (`None`) whatever is on disk — and the dictionary terms `frees` in
    /// one atomic batch. Nothing is written when there is nothing to delete.
    fn clear_journal_with(&self, records: Option<u64>, frees: &[(TermSpace, u32)]) -> Result<()> {
        #[cfg(test)]
        Failpoints::hit(&self.failpoints.journal_clear, "journal")?;
        let mut wb = WriteBatch::default();
        let meta = self.cf(CF_META);
        match records {
            Some(n) if n <= POINT_CLEAR_MAX => {
                for seq in 0..n {
                    wb.delete_cf(meta, journal_key(seq));
                }
            }
            _ => wb.delete_range_cf(meta, JOURNAL_PREFIX, JOURNAL_END),
        }
        let dict = self.cf(CF_DICT);
        for (space, id) in frees {
            wb.delete_cf(dict, tag1(space.tag(), *id));
        }
        if wb.is_empty() {
            return Ok(());
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (journal): {e}")))
    }

    /// Refuse a triple/quad write while the journal is stale (see the module
    /// docs), trying to clean it up first.
    fn writable(&mut self) -> std::result::Result<(), String> {
        if self.journal_error().is_none() {
            return Ok(());
        }
        self.heal_journal().map_err(|e| e.to_string())
    }

    // ---- dictionary (dict CF) ---------------------------------------------

    /// Persist dictionary terms `(space, id, key)` in one atomic batch
    /// (overwriting any previous term stored under the same id).
    pub fn put_terms(&self, terms: &[(TermSpace, u32, &str)]) -> Result<()> {
        self.write_terms(terms, false)
    }

    /// [`put_terms`](Self::put_terms) for terms that are **new** to the
    /// store — no stored triple or quad uses their ids — written before the
    /// first triple that uses them. While a journal is recording, each one
    /// is journaled in the same batch (see the module docs), so a crash
    /// before the triple that would use it lets the next open free it
    /// instead of leaving it behind as an orphan.
    pub fn put_new_terms(&self, terms: &[(TermSpace, u32, &str)]) -> Result<()> {
        self.write_terms(terms, true)
    }

    fn write_terms(&self, terms: &[(TermSpace, u32, &str)], new: bool) -> Result<()> {
        if terms.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        Failpoints::hit(&self.failpoints.side_writes, "dictionary")?;
        let cf = self.cf(CF_DICT);
        let mut wb = WriteBatch::default();
        for (space, id, key) in terms {
            wb.put_cf(cf, tag1(space.tag(), *id), key.as_bytes());
            if new {
                self.journal_term_into(&mut wb, *space, *id);
            }
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (dictionary): {e}")))
    }

    /// Delete the dictionary terms `(space, id)` in one atomic batch: ids
    /// freed by reclamation (a gap in the `dict` CF is a free id). Written
    /// after the triple batches that left them unreferenced, so a crash in
    /// between only leaves orphan terms.
    pub fn delete_terms(&self, terms: &[(TermSpace, u32)]) -> Result<()> {
        if terms.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        Failpoints::hit(&self.failpoints.side_writes, "dictionary")?;
        let cf = self.cf(CF_DICT);
        let mut wb = WriteBatch::default();
        for (space, id) in terms {
            wb.delete_cf(cf, tag1(space.tag(), *id));
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (dictionary): {e}")))
    }

    /// Replace the entire stored dictionary with `terms`, atomically (used after
    /// id reclamation and when migrating a legacy `dict.bin`).
    pub fn replace_dictionary<'a, I>(&self, terms: I) -> Result<()>
    where
        I: IntoIterator<Item = (TermSpace, u32, &'a str)>,
    {
        let cf = self.cf(CF_DICT);
        let mut wb = WriteBatch::default();
        // Every dict key is 5 bytes `tag ‖ be(id)`; this range covers them all.
        wb.delete_range_cf(cf, vec![0u8; 5], vec![0xFFu8; 6]);
        for (space, id, key) in terms {
            wb.put_cf(cf, tag1(space.tag(), id), key.as_bytes());
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (dictionary): {e}")))
    }

    /// Every stored dictionary term as `(space, id, key)`, in `(space, id)` order.
    pub fn load_terms(&self) -> Result<Vec<(TermSpace, u32, String)>> {
        self.terms_as(str::to_string)
    }

    /// [`load_terms`](Self::load_terms), each key in the form `make` gives it.
    pub(crate) fn terms_as<S>(&self, make: impl Fn(&str) -> S) -> Result<Vec<(TermSpace, u32, S)>> {
        let mut out = Vec::new();
        self.try_scan(CF_DICT, &[], |k, v| {
            let space = (k.len() == TAG1_LEN)
                .then(|| TermSpace::from_tag(k[0]))
                .flatten()
                .ok_or_else(|| "corrupt rocksdb dictionary key".to_string())?;
            let key = std::str::from_utf8(v)
                .map_err(|_| "non-UTF-8 rocksdb dictionary term".to_string())?;
            out.push((space, de(&k[1..5]), make(key)));
            Ok(true)
        })
        .map_err(|e| e.into_error("dictionary"))?;
        Ok(out)
    }

    // ---- named graphs (gspo CF) --------------------------------------------

    /// Insert a quad (graph-IRI entity id + triple). Returns `true` if new.
    /// Journaled inside a transaction; refused while the journal is stale.
    pub fn insert_quad(&self, g: u32, t: IdTriple) -> Result<bool> {
        if let Some(e) = self.journal_error() {
            return Err(GStoreError::Database(format!("rocksdb write (quad): {e}")));
        }
        self.quad_write(g, t, true)
    }

    /// Remove a quad. Returns `true` if it existed. Journaled inside a
    /// transaction; refused while the journal is stale.
    pub fn remove_quad(&self, g: u32, t: IdTriple) -> Result<bool> {
        if let Some(e) = self.journal_error() {
            return Err(GStoreError::Database(format!("rocksdb write (quad): {e}")));
        }
        self.quad_write(g, t, false)
    }

    /// Set quad `(g, t)` present (`insert`) or absent, journaling the change.
    /// Returns whether it changed.
    fn quad_write(&self, g: u32, t: IdTriple, insert: bool) -> Result<bool> {
        let cf = self.cf(CF_GSPO);
        let key = key4(g, t.sub, t.pred, t.obj);
        let present = self
            .db
            .get_pinned_cf(cf, key)
            .map_err(|e| GStoreError::Database(format!("rocksdb read (quad): {e}")))?
            .is_some();
        if present == insert {
            return Ok(false);
        }
        #[cfg(test)]
        Failpoints::hit(&self.failpoints.side_writes, "quad")?;
        let mut wb = WriteBatch::default();
        if insert {
            wb.put_cf(cf, key, b"");
            self.journal_into(&mut wb, UNDO_REMOVE, Some(g), t);
        } else {
            wb.delete_cf(cf, key);
            self.journal_into(&mut wb, UNDO_INSERT, Some(g), t);
        }
        self.write(wb)
            .map_err(|e| GStoreError::Database(format!("rocksdb write (quad): {e}")))?;
        Ok(true)
    }

    /// Every named-graph quad as `(graph_id, triple)`, sorted.
    pub fn quads(&self) -> Result<Vec<(u32, IdTriple)>> {
        let mut out = Vec::new();
        self.try_scan(CF_GSPO, &[], |k, _| {
            if k.len() != KEY4_LEN {
                return Err("corrupt rocksdb quad key".to_string());
            }
            out.push((
                de(&k[0..4]),
                IdTriple::new(de(&k[4..8]), de(&k[8..12]), de(&k[12..16])),
            ));
            Ok(true)
        })
        .map_err(|e| e.into_error("quads"))?;
        Ok(out)
    }

    // ---- metadata (meta CF) ------------------------------------------------

    /// Store a metadata value (database name, layout markers).
    pub fn put_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        let res = self.db.put_cf(self.cf(CF_META), key.as_bytes(), value);
        self.pool.invalidate();
        res.map_err(|e| GStoreError::Database(format!("rocksdb write (meta): {e}")))
    }

    /// Read a metadata value.
    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.db
            .get_cf(self.cf(CF_META), key.as_bytes())
            .map_err(|e| GStoreError::Database(format!("rocksdb read (meta): {e}")))
    }

    // ---- column-family handles -------------------------------------------

    fn cf(&self, name: &str) -> &rocksdb::ColumnFamily {
        self.db
            .cf_handle(name)
            .expect("column family was created at open")
    }

    // ---- counter helpers (stats CF) --------------------------------------

    /// The counter at `key` (`0` when absent), or the read error.
    fn get_counter(&self, key: &[u8]) -> std::result::Result<u64, String> {
        if let Some(e) = self.injected_read_failure() {
            return Err(e);
        }
        match self.db.get_pinned_cf(self.cf(CF_STATS), key) {
            Ok(None) => Ok(0),
            Ok(Some(v)) => {
                counter_value(&v).ok_or_else(|| format!("corrupt rocksdb counter {key:?}"))
            }
            Err(e) => Err(e.into_string()),
        }
    }

    /// The counter at `key` for a query: a read error is reported (see the
    /// module docs) and reads as `0`.
    fn counter(&self, key: &[u8]) -> u64 {
        self.get_counter(key).unwrap_or_else(|e| {
            note_read_error(format!("rocksdb read (stats): {e}"));
            0
        })
    }

    /// Whether the counter at `key` is present: `true` on a read error,
    /// which is reported (an existence check never answers "absent" when in
    /// doubt).
    fn counter_present(&self, key: &[u8]) -> bool {
        match self.get_counter(key) {
            Ok(n) => n > 0,
            Err(e) => {
                note_read_error(format!("rocksdb read (stats): {e}"));
                true
            }
        }
    }

    /// Apply a `+1`/`-1` delta to the counter at `key`, deleting it when it
    /// reaches zero. Returns `(old, new)` so callers can detect `0 ↔ 1`
    /// transitions that move a distinct-count. A read error fails the write.
    fn step(
        &self,
        wb: &mut WriteBatch,
        key: &[u8],
        up: bool,
    ) -> std::result::Result<(u64, u64), String> {
        let old = self.get_counter(key)?;
        let new = if up { old + 1 } else { old.saturating_sub(1) };
        let cf = self.cf(CF_STATS);
        if new == 0 {
            wb.delete_cf(cf, key);
        } else {
            wb.put_cf(cf, key, new.to_be_bytes());
        }
        Ok((old, new))
    }

    fn set_global(&self, wb: &mut WriteBatch, key: &[u8], value: u64) {
        wb.put_cf(self.cf(CF_STATS), key, value.to_be_bytes());
    }

    // ---- scans -----------------------------------------------------------

    /// A raw iterator over column family `cf`, bounded above by `upper`.
    fn raw_iter(&self, cf: &str, upper: Option<Vec<u8>>) -> rocksdb::DBRawIterator<'_> {
        let mut opts = ReadOptions::default();
        if let Some(end) = upper {
            opts.set_iterate_upper_bound(end);
        }
        self.db.raw_iterator_cf_opt(self.cf(cf), opts)
    }

    /// An iterator of column family `POOLED_CFS[cf]` on lease from the pool
    /// (see the module docs): an idle one, else a new one (no upper bound,
    /// the pool's skip limit).
    fn lease(&self, cf: usize) -> Lease<'_> {
        if let Some(entry) = self.pool.take(cf) {
            return Lease {
                pool: &self.pool,
                entry: Some(entry),
            };
        }
        // The generation before the iterator: its view is at least as new.
        let generation = self.pool.generation.load(Ordering::SeqCst);
        let mut opts = ReadOptions::default();
        opts.set_max_skippable_internal_keys(POOL_SKIP_LIMIT);
        let it = self.db.raw_iterator_cf_opt(self.cf(POOLED_CFS[cf]), opts);
        // SAFETY: only the lifetime changes (the type is otherwise the same).
        // The iterator reads `self.db`, which outlives it: it is either on
        // lease — the `Lease` borrows `self` — or idle in `self.pool`, which
        // is emptied when the store is dropped (`Drop` invalidates it) and
        // is in any case dropped before `db` (field order).
        let it = unsafe { std::mem::transmute::<DBRawIterator<'_>, PoolIter>(it) };
        self.pool.created.fetch_add(1, Ordering::Relaxed);
        Lease {
            pool: &self.pool,
            entry: Some(PoolEntry {
                cf,
                generation,
                born: Instant::now(),
                it,
            }),
        }
    }

    /// Visit every `(key, value)` of column family `cf` that starts with
    /// `prefix` (empty: the whole CF), ascending, until `f` returns
    /// `Ok(false)` or an error. Nothing is copied: `f` decodes in place.
    /// The scan leases a pooled iterator when `cf` is pooled and `prefix`
    /// is not empty; if that one gives up on a run of deleted keys
    /// (`Incomplete`), the scan goes on after the last key it visited on a
    /// fresh iterator bounded by the prefix's successor — the one other
    /// scans use (see the module docs and [`scan_pooled`](Self::scan_pooled)).
    fn try_scan(
        &self,
        cf: &str,
        prefix: &[u8],
        mut f: impl FnMut(&[u8], &[u8]) -> std::result::Result<bool, String>,
    ) -> std::result::Result<(), ScanError> {
        if matches!(cf, CF_SPO | CF_POS | CF_OSP | CF_STATS) {
            if let Some(e) = self.injected_read_failure() {
                return Err(ScanError::Read(e));
            }
        }
        // A scan of a whole column family (`iter_all`) takes a fresh
        // iterator, as before the pool: creating one costs nothing next to
        // reading every key, and the scan then pays no per-key bookkeeping.
        if !prefix.is_empty() {
            if let Some(i) = pooled_cf(cf) {
                // The lease is given back when this statement ends.
                return self.scan_pooled(&mut None, i, prefix, &mut f);
            }
        }
        let mut last = LastKey::new();
        let mut it = self.raw_iter(cf, prefix_end(prefix));
        visit_range(&mut it, prefix, prefix, false, &mut last, &mut f).map(|_| ())
    }

    /// [`try_scan`](Self::try_scan) of the non-empty `prefix` of the pooled
    /// column family `POOLED_CFS[cf]`, on the iterator `lease` holds —
    /// leased on first use and kept for the caller's next scan of the same
    /// column family, so a walk that seeks many short ranges (the lazy
    /// scans' SPO runs: [`walk_spo_runs`](Self::walk_spo_runs)) leases one
    /// iterator for all of them. An `Incomplete` status resumes the scan on
    /// a fresh bounded iterator (the lease stays usable: the next seek
    /// resets its status); a read error drops the leased iterator instead
    /// of giving it back (a later scan through `lease` leases another).
    /// The caller checks for injected read failures.
    fn scan_pooled<'a, F>(
        &'a self,
        lease: &mut Option<Lease<'a>>,
        cf: usize,
        prefix: &[u8],
        f: &mut F,
    ) -> std::result::Result<(), ScanError>
    where
        F: FnMut(&[u8], &[u8]) -> std::result::Result<bool, String>,
    {
        let mut last = LastKey::new();
        let held = lease.get_or_insert_with(|| self.lease(cf));
        match visit_range(held.it(), prefix, prefix, true, &mut last, f) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => {
                // An iterator that failed a read (a damaged block, an I/O
                // error) is not given back to serve other scans.
                if matches!(e, ScanError::Read(_)) {
                    if let Some(mut failed) = lease.take() {
                        failed.entry = None;
                    }
                }
                return Err(e);
            }
        }
        self.pool.resumed.fetch_add(1, Ordering::Relaxed);
        let start = last.resume_at(prefix);
        let mut it = self.raw_iter(POOLED_CFS[cf], prefix_end(prefix));
        visit_range(&mut it, &start, prefix, false, &mut last, f).map(|_| ())
    }

    /// Visit every key of `cf` starting with `prefix`, ascending, decoded in
    /// place; every one must be `len` bytes long (a key of another length —
    /// a damaged store — ends the scan with a read error instead of reaching
    /// the decoder). A read error is reported through [`note_read_error`]
    /// and ends the scan (the statement fails; see the module docs).
    fn scan(&self, cf: &str, prefix: &[u8], len: usize, mut f: impl FnMut(&[u8])) {
        let res = self.try_scan(cf, prefix, |k, _| {
            check_len(cf, k, len)?;
            f(k);
            Ok(true)
        });
        if let Err(ScanError::Read(e) | ScanError::Visit(e)) = res {
            note_read_error(format!("rocksdb read ({cf}): {e}"));
        }
    }

    /// [`scan`](Self::scan), stopping when `f` breaks (and returning
    /// `Break` then). The iterator stays open while `f` runs: RocksDB reads
    /// take no lock, so `f` may read the store again.
    fn scan_until(
        &self,
        cf: &str,
        prefix: &[u8],
        len: usize,
        mut f: impl FnMut(&[u8]) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut flow = ControlFlow::Continue(());
        let res = self.try_scan(cf, prefix, |k, _| {
            check_len(cf, k, len)?;
            flow = f(k);
            Ok(flow.is_continue())
        });
        if let Err(ScanError::Read(e) | ScanError::Visit(e)) = res {
            note_read_error(format!("rocksdb read ({cf}): {e}"));
        }
        flow
    }

    /// The number of keys of `cf` starting with `prefix` (each `len` bytes).
    fn count_keys(&self, cf: &str, prefix: &[u8], len: usize) -> u64 {
        let mut n = 0u64;
        self.scan(cf, prefix, len, |_| n += 1);
        n
    }

    /// The ids of a tagged single-id `stats` prefix (`s`/`o`), each live
    /// counter key being `tag ‖ be(id)`: ascending.
    fn ids_under(&self, tag: u8) -> Vec<EntityLiteralId> {
        let mut out = Vec::new();
        self.scan(CF_STATS, &[tag], TAG1_LEN, |k| out.push(de(&k[1..5])));
        out
    }

    /// The second ids under a tagged pair prefix (the `x|p` subjects, the
    /// `y|p` objects): ascending.
    fn ids_under_pred(&self, tag: u8, pred: PredId, hint: u64) -> Vec<EntityLiteralId> {
        let mut out = reserved(hint);
        self.scan(CF_STATS, &tag1(tag, pred), TAG2_LEN, |k| {
            out.push(de(&k[5..9]))
        });
        out
    }

    /// All predicate ids currently present (one `c`-tagged `stats` key each),
    /// ascending — from the in-memory mirror.
    pub fn predicates(&self) -> Vec<PredId> {
        self.preds.keys().copied().collect()
    }

    /// The mirrored counters of `pred` (zero when it has no triples).
    #[inline]
    fn pred_counts(&self, pred: PredId) -> PredCounts {
        self.preds.get(&pred).copied().unwrap_or_default()
    }

    // ---- mutation core ----------------------------------------------------

    /// Whether triple `t` is stored (an SPO point read).
    fn contains(&self, t: IdTriple) -> std::result::Result<bool, String> {
        if let Some(e) = self.injected_read_failure() {
            return Err(e);
        }
        self.db
            .get_pinned_cf(self.cf(CF_SPO), key3(t.sub, t.pred, t.obj))
            .map(|v| v.is_some())
            .map_err(|e| e.into_string())
    }

    fn insert_ids(&mut self, t: IdTriple) -> bool {
        if let Err(e) = self.writable() {
            self.record_error_msg("insert", &e);
            return false;
        }
        match self.write_insert(t) {
            Ok(changed) => changed,
            Err(e) => {
                self.record_error_msg("insert", &e);
                false
            }
        }
    }

    fn remove_ids(&mut self, t: IdTriple) -> bool {
        if let Err(e) = self.writable() {
            self.record_error_msg("remove", &e);
            return false;
        }
        match self.write_remove(t) {
            Ok(changed) => changed,
            Err(e) => {
                self.record_error_msg("remove", &e);
                false
            }
        }
    }

    /// Insert `t` (journaled inside a transaction). `Ok(false)` if present.
    /// A failed read or write changes nothing: the cached counters and the
    /// mirror advance only once the batch is written.
    fn write_insert(&mut self, t: IdTriple) -> std::result::Result<bool, String> {
        if self.contains(t)? {
            return Ok(false);
        }
        let IdTriple { sub, pred, obj } = t;
        let mut wb = WriteBatch::default();
        wb.put_cf(self.cf(CF_SPO), key3(sub, pred, obj), b"");
        wb.put_cf(self.cf(CF_POS), key3(pred, obj, sub), b"");
        wb.put_cf(self.cf(CF_OSP), key3(obj, sub, pred), b"");

        let triples = self.triple_count + 1;
        let mut preds = self.num_predicates;
        let mut subjects = self.distinct_subjects;
        let mut objects = self.distinct_objects;
        let mut pc = self.pred_counts(pred);
        self.set_global(&mut wb, K_TRIPLES, triples);

        // predicate cardinality + distinct-predicate transition
        let (old, new) = self.step(&mut wb, &tag1(T_CARD, pred), true)?;
        pc.card = new;
        if old == 0 {
            preds += 1;
            self.set_global(&mut wb, K_PREDS, preds);
        }
        // distinct subjects / objects
        if self.step(&mut wb, &tag1(T_SUB, sub), true)?.0 == 0 {
            subjects += 1;
            self.set_global(&mut wb, K_SUBJECTS, subjects);
        }
        if self.step(&mut wb, &tag1(T_OBJ, obj), true)?.0 == 0 {
            objects += 1;
            self.set_global(&mut wb, K_OBJECTS, objects);
        }
        // per-predicate distinct subjects / objects
        if self.step(&mut wb, &tag2(T_PS, pred, sub), true)?.0 == 0 {
            pc.subjects = self.step(&mut wb, &tag1(T_PSUBJ, pred), true)?.1;
        }
        if self.step(&mut wb, &tag2(T_PO, pred, obj), true)?.0 == 0 {
            pc.objects = self.step(&mut wb, &tag1(T_POBJ, pred), true)?.1;
        }
        self.journal_into(&mut wb, UNDO_REMOVE, None, t);

        self.write(wb).map_err(|e| e.into_string())?;
        self.triple_count = triples;
        self.num_predicates = preds;
        self.distinct_subjects = subjects;
        self.distinct_objects = objects;
        self.set_pred_counts(pred, pc);
        Ok(true)
    }

    /// Remove `t` (journaled inside a transaction). `Ok(false)` if absent.
    fn write_remove(&mut self, t: IdTriple) -> std::result::Result<bool, String> {
        if !self.contains(t)? {
            return Ok(false);
        }
        let IdTriple { sub, pred, obj } = t;
        let mut wb = WriteBatch::default();
        wb.delete_cf(self.cf(CF_SPO), key3(sub, pred, obj));
        wb.delete_cf(self.cf(CF_POS), key3(pred, obj, sub));
        wb.delete_cf(self.cf(CF_OSP), key3(obj, sub, pred));

        let triples = self.triple_count.saturating_sub(1);
        let mut preds = self.num_predicates;
        let mut subjects = self.distinct_subjects;
        let mut objects = self.distinct_objects;
        let mut pc = self.pred_counts(pred);
        self.set_global(&mut wb, K_TRIPLES, triples);

        let (_, new) = self.step(&mut wb, &tag1(T_CARD, pred), false)?;
        pc.card = new;
        if new == 0 {
            preds = preds.saturating_sub(1);
            self.set_global(&mut wb, K_PREDS, preds);
        }
        if self.step(&mut wb, &tag1(T_SUB, sub), false)?.1 == 0 {
            subjects = subjects.saturating_sub(1);
            self.set_global(&mut wb, K_SUBJECTS, subjects);
        }
        if self.step(&mut wb, &tag1(T_OBJ, obj), false)?.1 == 0 {
            objects = objects.saturating_sub(1);
            self.set_global(&mut wb, K_OBJECTS, objects);
        }
        if self.step(&mut wb, &tag2(T_PS, pred, sub), false)?.1 == 0 {
            pc.subjects = self.step(&mut wb, &tag1(T_PSUBJ, pred), false)?.1;
        }
        if self.step(&mut wb, &tag2(T_PO, pred, obj), false)?.1 == 0 {
            pc.objects = self.step(&mut wb, &tag1(T_POBJ, pred), false)?.1;
        }
        self.journal_into(&mut wb, UNDO_INSERT, None, t);

        self.write(wb).map_err(|e| e.into_string())?;
        self.triple_count = triples;
        self.num_predicates = preds;
        self.distinct_subjects = subjects;
        self.distinct_objects = objects;
        self.set_pred_counts(pred, pc);
        Ok(true)
    }

    /// Record `pred`'s counters in the mirror (after a successful write).
    fn set_pred_counts(&mut self, pred: PredId, pc: PredCounts) {
        if pc.card == 0 {
            self.preds.remove(&pred);
        } else {
            self.preds.insert(pred, pc);
        }
    }
}

// ---- TripleSource (read face) --------------------------------------------

impl TripleSource for RocksStore {
    fn exists(&self, sub: EntityLiteralId, pred: PredId, obj: EntityLiteralId) -> bool {
        self.contains(IdTriple::new(sub, pred, obj))
            .unwrap_or_else(|e| {
                note_read_error(format!("rocksdb read ({CF_SPO}): {e}"));
                false
            })
    }

    /// `s ? ?` → `(pred, obj)` pairs, sorted by `(pred, obj)` (SPO key order).
    fn po_by_s(&self, sub: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        let mut out = Vec::new();
        self.scan(CF_SPO, &be(sub), KEY3_LEN, |k| {
            out.push((de(&k[4..8]), de(&k[8..12])))
        });
        out
    }

    /// `s p ?` → objects, ascending (SPO key order).
    fn o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> Vec<EntityLiteralId> {
        let mut out = Vec::new();
        self.scan(CF_SPO, &key2(sub, pred), KEY3_LEN, |k| {
            out.push(de(&k[8..12]))
        });
        out
    }

    /// `s ? o` → predicates linking subject to object, ascending. OSP key is
    /// `o ‖ s ‖ p`, so the `(o, s)` prefix yields predicates in ascending order.
    fn p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> Vec<PredId> {
        let mut out = Vec::new();
        self.scan(CF_OSP, &key2(obj, sub), KEY3_LEN, |k| {
            out.push(de(&k[8..12]))
        });
        out
    }

    /// `? ? o` → `(pred, sub)` pairs, sorted by `(pred, sub)` to match
    /// [`TripleStore`](crate::store::TripleStore): the OSP scan yields them
    /// in `(s, p)` order, so the object's own (in-degree sized) list is
    /// sorted.
    fn ps_by_o(&self, obj: EntityLiteralId) -> Vec<(PredId, EntityLiteralId)> {
        let mut out = Vec::new();
        self.scan(CF_OSP, &be(obj), KEY3_LEN, |k| {
            out.push((de(&k[8..12]), de(&k[4..8])))
        });
        out.sort_unstable();
        out
    }

    /// `? p o` → subjects, ascending (POS `(p, o)` prefix).
    fn s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> Vec<EntityLiteralId> {
        let mut out = Vec::new();
        self.scan(CF_POS, &key2(pred, obj), KEY3_LEN, |k| {
            out.push(de(&k[8..12]))
        });
        out
    }

    /// `? p ?` → `(sub, obj)` pairs in `(sub, obj)` order: for long object
    /// runs the predicate's subjects (its `x|p` counter keys, ascending),
    /// each followed by its objects from an SPO seek to `(s, p)`; otherwise
    /// the POS range sorted (see the module docs). Both give the same list; a
    /// long one is kept.
    fn so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        self.listed_so_by_p(pred).into_vec()
    }

    /// Distinct subjects of a predicate: its `x|p` counter keys, ascending.
    /// Kept when they are many.
    fn subs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        self.listed_ids(pred, GroupSide::Subject).into_vec()
    }

    /// Distinct objects of a predicate: its `y|p` counter keys, ascending.
    /// Kept when they are many.
    fn objs_by_p(&self, pred: PredId) -> Vec<EntityLiteralId> {
        self.listed_ids(pred, GroupSide::Object).into_vec()
    }

    /// Every subject: the `s|` counter keys, ascending.
    fn subject_keys(&self) -> Vec<EntityLiteralId> {
        self.ids_under(T_SUB)
    }

    /// Every object: the `o|` counter keys, ascending.
    fn object_keys(&self) -> Vec<EntityLiteralId> {
        self.ids_under(T_OBJ)
    }

    fn triple_count(&self) -> u64 {
        self.triple_count
    }

    fn distinct_subjects(&self) -> usize {
        self.distinct_subjects as usize
    }

    fn distinct_objects(&self) -> usize {
        self.distinct_objects as usize
    }

    fn num_predicates(&self) -> usize {
        self.num_predicates as usize
    }

    fn pred_card(&self, pred: PredId) -> usize {
        self.pred_counts(pred).card as usize
    }

    fn pred_distinct_subj(&self, pred: PredId) -> usize {
        self.pred_counts(pred).subjects as usize
    }

    fn pred_distinct_obj(&self, pred: PredId) -> usize {
        self.pred_counts(pred).objects as usize
    }

    /// Every triple in `(p, s, o)` order: one SPO scan, each triple placed
    /// straight into its predicate's slice of the result (sized by the exact
    /// `c|p` counters). Within a predicate the SPO order is `(s, o)`.
    fn iter_all(&self) -> Vec<IdTriple> {
        self.iter_all_by_pred()
    }

    // ---- C1 counts, from the exact counters (see the module docs) ----------

    fn count_po_by_s(&self, sub: EntityLiteralId) -> u64 {
        self.counter(&tag1(T_SUB, sub))
    }

    fn count_o_by_sp(&self, sub: EntityLiteralId, pred: PredId) -> u64 {
        self.counter(&tag2(T_PS, pred, sub))
    }

    /// No counter covers `(s, o)`: the OSP `(o, s)` keys are counted.
    fn count_p_by_so(&self, sub: EntityLiteralId, obj: EntityLiteralId) -> u64 {
        self.count_keys(CF_OSP, &key2(obj, sub), KEY3_LEN)
    }

    fn count_ps_by_o(&self, obj: EntityLiteralId) -> u64 {
        self.counter(&tag1(T_OBJ, obj))
    }

    fn count_s_by_po(&self, pred: PredId, obj: EntityLiteralId) -> u64 {
        self.counter(&tag2(T_PO, pred, obj))
    }

    fn count_so_by_p(&self, pred: PredId) -> u64 {
        self.pred_counts(pred).card
    }

    /// A predicate's pairs cost an iterator step each, and a sort — or, with
    /// long object runs, an SPO seek for each subject
    /// ([`so_by_p`](TripleSource::so_by_p)), as much as a lookup.
    fn scan_per_lookup(&self) -> usize {
        16
    }

    fn lookup_cost(&self) -> u64 {
        RUN_SEEK_COST
    }

    fn exists_cost(&self) -> Option<u64> {
        Some(EXISTS_COST)
    }

    // (The bounded counts keep the defaults: a count is one point read.)

    /// The `y|p|o` counter keys, one per object; those of a list that is kept
    /// cost their copy only.
    fn objs_by_p_within(
        &self,
        pred: PredId,
        max_ids: usize,
        budget: u64,
    ) -> Option<Vec<EntityLiteralId>> {
        let objects = self.pred_counts(pred).objects;
        if objects > max_ids as u64 || objects > budget {
            return None;
        }
        (objects.saturating_mul(8) <= budget
            || self.lists.holds(self.epoch(), ListKey::ObjsByP(pred)))
        .then(|| self.objs_by_p(pred))
    }

    /// The list of [`so_by_p`](TripleSource::so_by_p), lent where it is kept.
    fn with_so_by_p(&self, pred: PredId, f: &mut PairListVisitor<'_>) {
        f(self.listed_so_by_p(pred).as_slice())
    }

    /// The list of [`subs_by_p`](TripleSource::subs_by_p) or
    /// [`objs_by_p`](TripleSource::objs_by_p), lent where it is kept.
    fn with_ids_by_p(&self, pred: PredId, side: GroupSide, f: &mut IdListVisitor<'_>) {
        f(self.listed_ids(pred, side).as_slice())
    }

    /// A list that is kept.
    fn with_pairs_at_hand(&self, pred: PredId, f: &mut PairListVisitor<'_>) -> bool {
        let list = self.lists.at_hand(self.epoch(), ListKey::SoByP(pred));
        list.is_some_and(|list| {
            f(&list);
            true
        })
    }

    /// 0 for a list that is kept; else what reading and mostly sorting it
    /// takes, less what its readers have spent on doing without it if it will
    /// be kept.
    fn pair_list_cost(&self, pred: PredId) -> Option<u64> {
        let pairs = self.pred_counts(pred).card;
        Some(self.lists.price(self.epoch(), pred, pairs))
    }

    fn note_lookups(&self, pred: PredId, cost: u64, _cancelled: &dyn Fn() -> bool) {
        let pairs = self.pred_counts(pred).card;
        self.lists.pay(self.epoch(), pred, pairs, cost);
    }

    /// Kept, unless a read failed.
    fn listed_entities(
        &self,
        bits: &Signature,
        list: &mut dyn FnMut() -> Vec<EntityLiteralId>,
    ) -> Arc<Vec<EntityLiteralId>> {
        self.lists.entities(self.epoch(), bits, list)
    }

    /// The predicate's `x|p|s` counters.
    fn subject_runs(&self, pred: PredId) -> Option<Box<dyn SubjectRuns + '_>> {
        Some(Box::new(self.counter_runs(pred)))
    }

    /// The predicate's POS keys.
    fn by_object(&self, pred: PredId) -> Option<Box<dyn ByObject + '_>> {
        Some(Box::new(self.pos_order(pred)))
    }

    /// Without the subjects from the `y|p|o` counters, one key per object;
    /// with them from the predicate's POS keys, whose first one per object
    /// holds the smallest subject.
    fn object_counts(&self, pred: PredId, first_subs: bool) -> Option<ObjectCounts> {
        let mut runs: Vec<ObjectRun> = reserved(self.pred_counts(pred).objects);
        if first_subs {
            self.scan(CF_POS, &be(pred), KEY3_LEN, |k| {
                let obj = de(&k[4..8]);
                match runs.last_mut() {
                    Some(run) if run.obj == obj => run.count = run.count.saturating_add(1),
                    _ => runs.push(ObjectRun {
                        obj,
                        count: 1,
                        first_sub: de(&k[8..12]),
                    }),
                }
            });
        } else {
            let res = self.try_scan(CF_STATS, &tag1(T_PO, pred), |k, v| {
                check_len(CF_STATS, k, TAG2_LEN)?;
                let n = counter_value(v)
                    .ok_or_else(|| "a counter value is not 8 bytes long".to_string())?;
                runs.push(ObjectRun {
                    obj: de(&k[5..9]),
                    count: u32::try_from(n).unwrap_or(u32::MAX),
                    first_sub: 0,
                });
                Ok(true)
            });
            if let Err(ScanError::Read(e) | ScanError::Visit(e)) = res {
                note_read_error(format!("rocksdb read ({CF_STATS}): {e}"));
            }
        }
        Some(ObjectCounts { runs, first_subs })
    }

    /// Kept until the store changes — by a transaction, too, whose writes are
    /// in the store: its rollback is a change like any other.
    fn group_counts(
        &self,
        pred: PredId,
        side: GroupSide,
        firsts: bool,
        make: &mut dyn FnMut() -> Option<GroupCounts>,
    ) -> Option<Arc<GroupCounts>> {
        let triples = self.pred_counts(pred).card;
        self.groups
            .kept_or_made(self.epoch(), triples, (pred, side), firsts, make)
    }

    /// Kept until the store changes, as the group sizes.
    fn value_order(&self, pred: PredId) -> Option<KeptOrder<'_>> {
        let objects = move || self.objs_by_p(pred);
        let (orders, epoch) = (&self.orders, self.epoch());
        Some(KeptOrder::new(orders, epoch, pred, ORDER_LOOKUP, objects))
    }

    /// The runs of predicates in the subject's SPO keys, seeking past a
    /// predicate with many objects.
    fn distinct_p_of_s(&self, sub: EntityLiteralId) -> u64 {
        self.distinct_preds_of_subject(sub)
    }

    /// The predicates of the object's OSP keys when it has few triples, else
    /// one `y|p|o` point read per predicate.
    fn distinct_p_of_o(&self, obj: EntityLiteralId) -> u64 {
        let degree = self.counter(&tag1(T_OBJ, obj));
        if degree == 0 {
            return 0;
        }
        if degree <= self.preds.len().max(16) as u64 {
            let mut ps = Vec::with_capacity(degree as usize);
            self.scan(CF_OSP, &be(obj), KEY3_LEN, |k| ps.push(de(&k[8..12])));
            ps.sort_unstable();
            ps.dedup();
            return ps.len() as u64;
        }
        self.preds
            .keys()
            .filter(|&&p| self.counter(&tag2(T_PO, p, obj)) > 0)
            .count() as u64
    }

    fn has_subject(&self, sub: EntityLiteralId) -> bool {
        self.counter_present(&tag1(T_SUB, sub))
    }

    fn has_object(&self, obj: EntityLiteralId) -> bool {
        self.counter_present(&tag1(T_OBJ, obj))
    }

    fn has_predicate(&self, pred: PredId) -> bool {
        self.preds.contains_key(&pred)
    }

    // ---- lazy scans (see the module docs) -----------------------------------

    /// The POS `(p, o)` range, visited as it is read.
    fn for_each_s_by_po(
        &self,
        pred: PredId,
        obj: EntityLiteralId,
        f: &mut IdVisitor<'_>,
    ) -> ControlFlow<()> {
        self.scan_until(CF_POS, &key2(pred, obj), KEY3_LEN, |k| f(de(&k[8..12])))
    }

    /// A predicate with long object runs walks its `x|p` subjects with an
    /// SPO seek each, as [`so_by_p`](TripleSource::so_by_p) does, visiting
    /// each run as it is read. Any other predicate of more than 2048
    /// triples is walked the same way for at most one subject per 256 of
    /// its triples and at most 64, so a visitor that stops early pays a few
    /// seeks instead of the whole range; the rest then comes from its sorted
    /// POS range, past the last pair visited (a visitor that runs on pays
    /// those seeks on top of the range: a few percent), and is kept. A shorter
    /// one is read sorted at once (the seeks would gain nothing). A list that
    /// is kept is visited as it is.
    fn for_each_so_by_p(&self, pred: PredId, f: &mut PairVisitor<'_>) -> ControlFlow<()> {
        if let Some(list) = self.lists.at_hand(self.epoch(), ListKey::SoByP(pred)) {
            return visit_pairs(list.iter().copied(), f);
        }
        let card = self.pred_counts(pred).card;
        if self.long_object_runs(pred) {
            self.walk_then_list(pred, Seeks::of(u64::MAX), &|| false, f)
                .0
        } else if card <= LAZY_SCAN_MIN {
            visit_pairs(self.so_by_p_scan(pred), f)
        } else {
            let seeks = Seeks::of(lazy_seeks(card));
            self.walk_then_list(pred, seeks, &|| false, f).0
        }
    }

    /// Every triple in `(p, s, o)` order: every predicate's subjects walked
    /// as [`for_each_so_by_p`](TripleSource::for_each_so_by_p) walks one's
    /// (the `x|p|s` keys are in `(p, s)` order), for at most
    /// `lazy_seeks` seeks, then the rest as `iter_all` reads it, past the
    /// last triple visited (the walk stops between two subjects' runs): a
    /// scan that runs on costs — and answers, over a damaged store — what
    /// `iter_all` does, plus those seeks.
    fn for_each_triple(&self, f: &mut TripleVisitor<'_>) -> ControlFlow<()> {
        let total = self.triple_count();
        let seeks = if total > LAZY_SCAN_MIN {
            lazy_seeks(total)
        } else {
            0
        };
        self.walk_then_all(Seeks::of(seeks), &|| false, f).0
    }

    /// The same walk for as many seeks as the predicate's account allows
    /// (`store::list_account`), at least the ones every scan makes. (A long
    /// predicate of long object runs is walked to its end in any case, and a
    /// short one is read at once.)
    fn for_each_so_by_p_early(
        &self,
        pred: PredId,
        reader: &EarlyReader<'_>,
        f: &mut PairVisitor<'_>,
    ) -> ControlFlow<()> {
        let pairs = self.pred_counts(pred).card;
        if pairs <= LAZY_SCAN_MIN
            || self.long_object_runs(pred)
            || self.lists.holds(self.epoch(), ListKey::SoByP(pred))
        {
            return self.for_each_so_by_p(pred, f);
        }
        self.walk_within_account(pred, pairs, reader, |seeks| {
            self.walk_then_list(pred, seeks, reader.cancelled, f)
        })
    }

    fn for_each_triple_early(
        &self,
        reader: &EarlyReader<'_>,
        f: &mut TripleVisitor<'_>,
    ) -> ControlFlow<()> {
        let total = self.triple_count();
        if total <= LAZY_SCAN_MIN {
            return self.for_each_triple(f);
        }
        // (The account of all predicates together goes under the id no
        // predicate has.)
        self.walk_within_account(INVALID_PRED_ID, total, reader, |seeks| {
            self.walk_then_all(seeks, reader.cancelled, f)
        })
    }
}

/// How far a lazy walk of subjects' SPO runs
/// ([`RocksStore::walk_spo_runs`]) went.
enum SeekWalk {
    /// The visitor broke, or the scan was cancelled.
    Stopped,
    /// Every subject was walked (or a read error, reported, ended the walk).
    Done,
    /// The seek budget ran out before the next subject; the last triple
    /// visited, if any (the walk stops between two subjects' runs).
    Cut(Option<IdTriple>),
}

/// What a lazy walk of subjects' SPO runs may still spend, in seeks.
struct Seeks {
    left: u64,
    /// For a walk that pays for the blocks it reads as well
    /// ([`WALK_BLOCK_SEEKS`]): this thread's counters of RocksDB, and the
    /// blocks among them that are settled.
    blocks: Option<(PerfContext, u64)>,
}

impl Seeks {
    /// `n` seeks, whatever they read.
    fn of(n: u64) -> Seeks {
        Seeks {
            left: n,
            blocks: None,
        }
    }

    /// Up to `n` seeks, fewer where they read blocks.
    fn or_blocks(n: u64) -> Seeks {
        let counters = PerfContext::default();
        let read = blocks_read(&counters);
        Seeks {
            left: n,
            blocks: Some((counters, read)),
        }
    }

    /// Settle what the walk has read, and take a seek; `false`: there is none
    /// left.
    fn take(&mut self) -> bool {
        if let Some((counters, settled)) = &mut self.blocks {
            let read = blocks_read(counters);
            let more = read.saturating_sub(*settled);
            self.left = self
                .left
                .saturating_sub(more.saturating_mul(WALK_BLOCK_SEEKS));
            *settled = read;
        }
        let one = self.left > 0;
        self.left -= u64::from(one);
        one
    }

    /// Run the walk's visitor: the blocks it reads are not the walk's.
    fn visit(&mut self, f: impl FnOnce() -> ControlFlow<()>) -> ControlFlow<()> {
        let Some((counters, settled)) = &mut self.blocks else {
            return f();
        };
        let before = blocks_read(counters);
        let flow = f();
        *settled += blocks_read(counters).saturating_sub(before);
        flow
    }
}

/// How many blocks this thread has read because the block cache did not hold
/// them.
fn blocks_read(counters: &PerfContext) -> u64 {
    counters.metric(PerfMetric::BlockReadCount)
}

/// The most SPO seeks a lazy `so_by_p` of a predicate with short object
/// runs makes before it reads the rest of the predicate from its POS range,
/// and a lazy full scan before it reads the rest of the store as
/// `iter_all`.
const LAZY_SEEKS: u64 = 64;

/// A lazy walk seeks at most one subject per this many triples of what it
/// walks (and at most [`LAZY_SEEKS`]): a walk that runs on, and then reads
/// the rest at once, then costs only a few percent more than a read of the
/// whole (a seek costs about as much as reading and sorting a few entries).
const LAZY_SEEK_SHARE: u64 = 256;

/// The seek budget of a lazy walk over `n` triples (see
/// [`LAZY_SEEK_SHARE`]).
fn lazy_seeks(n: u64) -> u64 {
    (n / LAZY_SEEK_SHARE).min(LAZY_SEEKS)
}

/// A predicate with short object runs and at most this many triples is read
/// sorted at once by a lazy `so_by_p` (its POS range is short), and a store
/// of at most this many triples whole by a lazy full scan.
const LAZY_SCAN_MIN: u64 = 2048;

/// An empty list with room for `hint` items when that much can be had: a
/// capacity taken from a stored counter must not abort the process (an
/// allocation failure) when the counter is damaged — the list then grows as
/// it is read instead.
fn reserved<T>(hint: u64) -> Vec<T> {
    let mut v = Vec::new();
    let _ = v.try_reserve_exact(usize::try_from(hint).unwrap_or(usize::MAX));
    v
}

impl RocksStore {
    /// Whether `pred`'s subjects have long object runs (`c|p` ≥
    /// [`SEEK_RUN`] × `u|p`): then [`so_by_p`](TripleSource::so_by_p) seeks
    /// each subject's run instead of sorting the POS range.
    fn long_object_runs(&self, pred: PredId) -> bool {
        let c = self.pred_counts(pred);
        c.card >= SEEK_RUN.saturating_mul(c.subjects.max(1))
    }

    /// Visit `pred`'s pairs in `(s, o)` order: through its `x|p` subjects for
    /// at most `seeks` seeks, then the rest from its sorted POS range, past
    /// the last pair visited (the walk stops between two subjects' runs).
    /// With the outcome: what of `seeks` was spent, and whether the range was
    /// read.
    fn walk_then_list(
        &self,
        pred: PredId,
        mut seeks: Seeks,
        cancelled: &dyn Fn() -> bool,
        f: &mut PairVisitor<'_>,
    ) -> (ControlFlow<()>, u64, bool) {
        let budget = seeks.left;
        let end = self.walk_so_by_p(pred, &mut seeks, cancelled, f);
        let made = budget - seeks.left;
        match end {
            SeekWalk::Stopped => (ControlFlow::Break(()), made, false),
            SeekWalk::Done => (ControlFlow::Continue(()), made, false),
            SeekWalk::Cut(last) => {
                let rest = self.listed_so_by_p(pred);
                let rest = rest.as_slice();
                let from = last.map_or(0, |l| rest.partition_point(|&x| x <= (l.sub, l.obj)));
                let flow = visit_pairs(rest[from..].iter().copied(), f);
                (flow, made, true)
            }
        }
    }

    /// [`walk_then_list`](Self::walk_then_list) for every triple, in
    /// `(p, s, o)` order: the rest is what `iter_all` reads.
    fn walk_then_all(
        &self,
        mut seeks: Seeks,
        cancelled: &dyn Fn() -> bool,
        f: &mut TripleVisitor<'_>,
    ) -> (ControlFlow<()>, u64, bool) {
        let key = |t: &IdTriple| (t.pred, t.sub, t.obj);
        let budget = seeks.left;
        let end = match budget {
            0 => SeekWalk::Cut(None),
            _ => self.walk_spo_runs(&[T_PS], &mut seeks, cancelled, &mut |t| f(t)),
        };
        let made = budget - seeks.left;
        let last = match end {
            SeekWalk::Stopped => return (ControlFlow::Break(()), made, false),
            SeekWalk::Done => return (ControlFlow::Continue(()), made, false),
            SeekWalk::Cut(last) => last,
        };
        let all = self.iter_all_by_pred();
        let start = last.map_or(0, |l| all.partition_point(|t| key(t) <= key(&l)));
        for &t in &all[start..] {
            if f(t).is_break() {
                return (ControlFlow::Break(()), made, true);
            }
        }
        (ControlFlow::Continue(()), made, true)
    }

    /// Run `scan` — a walk for the seeks it is given, then the list — for as
    /// many as the account of the `pairs` pairs of `pred` allows, at least
    /// the [`lazy_seeks`] that a scan makes whose reader goes on to the end,
    /// and enter in the account what it did: beyond those, or all of it where
    /// the list would be kept, and spare the scans to come every seek.
    fn walk_within_account(
        &self,
        pred: PredId,
        pairs: u64,
        reader: &EarlyReader<'_>,
        scan: impl FnOnce(Seeks) -> (ControlFlow<()>, u64, bool),
    ) -> ControlFlow<()> {
        let epoch = self.epoch();
        let list = self.lists.pair_list(epoch, pred, pairs);
        let mut walk = self.lists.walk(epoch, &list, reader.after);
        let least = lazy_seeks(pairs);
        let budget = walk.budget / WALK_SEEK_COST;
        let (flow, seeks, listed) = scan(match budget > least {
            true => Seeks::or_blocks(budget),
            false => Seeks::of(least),
        });
        let free = if list.due.is_some() { 0 } else { least };
        walk.spent = seeks.saturating_sub(free) * WALK_SEEK_COST;
        if listed {
            self.lists.cut(epoch, &list, &walk);
        } else if walk.spent > 0 {
            self.lists.ended(epoch, &list, &walk);
        }
        flow
    }

    /// The epoch of the kept lists and groups: the pool's generation, which
    /// every write moves once it is applied, also one that failed, one inside
    /// a transaction and one of its rollback.
    fn epoch(&self) -> u64 {
        self.pool.generation.load(Ordering::SeqCst)
    }

    /// The list of [`so_by_p`](TripleSource::so_by_p): the kept one, or read,
    /// and kept when it is long.
    fn listed_so_by_p(&self, pred: PredId) -> Listed<(EntityLiteralId, EntityLiteralId)> {
        let read = || self.read_so_by_p(pred);
        self.lists.list(self.epoch(), ListKey::SoByP(pred), read)
    }

    /// The list of [`subs_by_p`](TripleSource::subs_by_p) or
    /// [`objs_by_p`](TripleSource::objs_by_p): as
    /// [`listed_so_by_p`](Self::listed_so_by_p) has the pairs.
    fn listed_ids(&self, pred: PredId, side: GroupSide) -> Listed<EntityLiteralId> {
        let counts = self.pred_counts(pred);
        let (tag, ids, key) = match side {
            GroupSide::Subject => (T_PS, counts.subjects, ListKey::SubsByP(pred)),
            GroupSide::Object => (T_PO, counts.objects, ListKey::ObjsByP(pred)),
        };
        let read = || self.ids_under_pred(tag, pred, ids);
        self.lists.list(self.epoch(), key, read)
    }

    /// The list of [`so_by_p`](TripleSource::so_by_p), read.
    fn read_so_by_p(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        match self.long_object_runs(pred) {
            true => self.so_by_p_seek(pred),
            false => self.so_by_p_scan(pred),
        }
    }

    /// What the lists kept in memory have saved and cost: a work counter for
    /// tests and measurements, not an API.
    #[doc(hidden)]
    pub fn kept_list_counts(&self) -> KeptListCounts {
        self.lists.counts()
    }

    /// Forget the lists kept in memory, and give them `bytes` of room from now
    /// on. For tests and measurements, not an API.
    #[doc(hidden)]
    pub fn debug_set_list_budget(&self, bytes: usize) {
        self.lists.start_with(bytes);
    }

    /// [`so_by_p`](TripleSource::so_by_p) through the predicate's POS range,
    /// sorted to `(s, o)`.
    fn so_by_p_scan(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        let mut out = reserved(self.pred_counts(pred).card);
        self.scan(CF_POS, &be(pred), KEY3_LEN, |k| {
            out.push((de(&k[8..12]), de(&k[4..8])))
        });
        out.sort_unstable();
        out
    }

    /// [`so_by_p`](TripleSource::so_by_p) through the `x|p` subjects and SPO
    /// seeks.
    fn so_by_p_seek(&self, pred: PredId) -> Vec<(EntityLiteralId, EntityLiteralId)> {
        let mut out = reserved(self.pred_counts(pred).card);
        // No seek budget: every subject is walked.
        let mut seeks = Seeks::of(u64::MAX);
        self.walk_so_by_p(pred, &mut seeks, &|| false, &mut |s, o| {
            out.push((s, o));
            ControlFlow::Continue(())
        });
        out
    }

    /// Visit `pred`'s `(s, o)` pairs through its `x|p` subjects (ascending),
    /// one SPO seek to `(s, p)` each (see
    /// [`walk_spo_runs`](Self::walk_spo_runs)).
    fn walk_so_by_p(
        &self,
        pred: PredId,
        seeks: &mut Seeks,
        cancelled: &dyn Fn() -> bool,
        f: &mut PairVisitor<'_>,
    ) -> SeekWalk {
        self.walk_spo_runs(&tag1(T_PS, pred), seeks, cancelled, &mut |t| {
            f(t.sub, t.obj)
        })
    }

    /// Visit the triples of the `(p, s)` runs whose `x|p|s` counter keys
    /// start with `prefix` (`[T_PS]`: every predicate's; `x|p`: one
    /// predicate's), in `(p, s, o)` order — the keys ascending, each run's
    /// objects from one SPO seek to `(s, p)` — until `f` breaks or the
    /// `seeks` budget is spent (one per subject walked, see [`Seeks`]; the walk
    /// then stops before the next subject). One counter iterator and one SPO
    /// iterator, both leased from the pool (see the module docs), serve the
    /// whole walk. A read error is reported and ends the walk
    /// ([`SeekWalk::Done`]).
    fn walk_spo_runs(
        &self,
        prefix: &[u8],
        seeks: &mut Seeks,
        cancelled: &dyn Fn() -> bool,
        f: &mut dyn FnMut(IdTriple) -> ControlFlow<()>,
    ) -> SeekWalk {
        if let Some(e) = self.injected_read_failure() {
            note_read_error(format!("rocksdb read ({CF_SPO}): {e}"));
            return SeekWalk::Done;
        }
        // One pooled SPO iterator serves every run of the walk (a seek
        // each); it goes back to the pool when the walk ends.
        let spo_cf = pooled_cf(CF_SPO).expect("SPO scans are pooled");
        let mut spo: Option<Lease<'_>> = None;
        let mut last = None;
        let mut walked = 0u64;
        let mut end = SeekWalk::Done;
        let res = self.try_scan(CF_STATS, prefix, |k, _| {
            if !seeks.take() {
                end = SeekWalk::Cut(last);
                return Ok(false);
            }
            walked += 1;
            if walked.is_multiple_of(WALK_POLL) && cancelled() {
                end = SeekWalk::Stopped;
                return Ok(false);
            }
            check_len(CF_STATS, k, TAG2_LEN)?;
            let (pred, s) = (de(&k[1..5]), de(&k[5..9]));
            let mut stopped = false;
            // A read error that ends this run (a bad block) fails the walk
            // — the list must not be silently short.
            self.scan_pooled(&mut spo, spo_cf, &key2(s, pred), &mut |key, _| {
                check_len(CF_SPO, key, KEY3_LEN)?;
                let t = IdTriple::new(s, pred, de(&key[8..12]));
                last = Some(t);
                stopped = seeks.visit(|| f(t)).is_break();
                Ok(!stopped)
            })
            .map_err(|e| match e {
                ScanError::Read(e) => format!("rocksdb read ({CF_SPO}): {e}"),
                ScanError::Visit(e) => e,
            })?;
            if stopped {
                end = SeekWalk::Stopped;
                return Ok(false);
            }
            Ok(true)
        });
        let failed = match res {
            Ok(()) => false,
            Err(ScanError::Read(e)) => {
                note_read_error(format!("rocksdb read ({CF_STATS}): {e}"));
                true
            }
            Err(ScanError::Visit(e)) => {
                note_read_error(e);
                true
            }
        };
        if failed {
            SeekWalk::Done
        } else {
            end
        }
    }

    /// [`iter_all`](TripleSource::iter_all) (see there).
    fn iter_all_by_pred(&self) -> Vec<IdTriple> {
        /// One predicate's slice of the result: `start..end`, filled up to `next`.
        struct Slot {
            pred: PredId,
            start: usize,
            next: usize,
            end: usize,
        }
        // Each predicate's slice starts after the triples of the smaller ones.
        // The counters only size the result when they add up (without
        // overflow) to the global triple counter and the space can be had:
        // a damaged `stats` CF must not abort the process on a huge
        // allocation (or wrap the sum), so it is read and sorted instead.
        let total = self
            .preds
            .values()
            .try_fold(0u64, |n, c| n.checked_add(c.card))
            .filter(|&n| n == self.triple_count)
            .and_then(|n| usize::try_from(n).ok());
        let mut out: Vec<IdTriple> = Vec::new();
        let Some(total) = total.filter(|&n| out.try_reserve_exact(n).is_ok()) else {
            let mut all: Vec<IdTriple> = reserved(self.triple_count);
            self.scan(CF_SPO, &[], KEY3_LEN, |k| {
                all.push(IdTriple::new(de(&k[0..4]), de(&k[4..8]), de(&k[8..12])));
            });
            all.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
            return all;
        };
        let mut slots: Vec<Slot> = Vec::with_capacity(self.preds.len());
        let mut at = 0usize;
        for (&pred, c) in &self.preds {
            // In range: the cards add up to `total` without overflow.
            let end = at + c.card as usize;
            slots.push(Slot {
                pred,
                start: at,
                next: at,
                end,
            });
            at = end;
        }
        out.resize(total, IdTriple::new(0, 0, 0));
        let mut spill: Vec<IdTriple> = Vec::new();
        self.scan(CF_SPO, &[], KEY3_LEN, |k| {
            let t = IdTriple::new(de(&k[0..4]), de(&k[4..8]), de(&k[8..12]));
            match slots.binary_search_by_key(&t.pred, |s| s.pred) {
                Ok(i) if slots[i].next < slots[i].end => {
                    out[slots[i].next] = t;
                    slots[i].next += 1;
                }
                _ => spill.push(t),
            }
        });
        if spill.is_empty() && slots.iter().all(|s| s.next == s.end) {
            return out;
        }
        // The counters disagree with the SPO keys (a read error, already
        // reported, cut the scan short — or the `stats` CF is damaged): sort
        // what was read instead.
        let mut all: Vec<IdTriple> = Vec::with_capacity(out.len() + spill.len());
        for s in &slots {
            all.extend_from_slice(&out[s.start..s.next]);
        }
        all.extend(spill);
        all.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
        all
    }

    /// [`distinct_p_of_s`](TripleSource::distinct_p_of_s) (see there).
    fn distinct_preds_of_subject(&self, sub: EntityLiteralId) -> u64 {
        if let Some(e) = self.injected_read_failure() {
            note_read_error(format!("rocksdb read ({CF_SPO}): {e}"));
            return 0;
        }
        let prefix = be(sub);
        let mut it = self.raw_iter(CF_SPO, prefix_end(&prefix));
        it.seek(prefix);
        let mut n = 0u64;
        let mut last: Option<PredId> = None;
        let mut run = 0u32;
        while let Some(k) = it.key() {
            if !k.starts_with(&prefix) {
                break;
            }
            if let Err(e) = check_len(CF_SPO, k, KEY3_LEN) {
                note_read_error(format!("rocksdb read ({CF_SPO}): {e}"));
                return n;
            }
            let p = de(&k[4..8]);
            if last != Some(p) {
                n += 1;
                last = Some(p);
                run = 0;
            }
            run += 1;
            if run < SKIP_AFTER {
                it.next();
                continue;
            }
            // A long run of one predicate: seek to the next predicate.
            match p.checked_add(1) {
                Some(next) => {
                    it.seek(key2(sub, next));
                    run = 0;
                }
                None => break,
            }
        }
        if let Err(e) = it.status() {
            note_read_error(format!("rocksdb read ({CF_SPO}): {e}"));
        }
        n
    }

    // ---- diagnostics (tests, tools) ---------------------------------------

    /// Every `(key, value)` of column family `cf` (one of `spo`, `pos`,
    /// `osp`, `stats`, `dict`, `gspo`, `meta`), in key order. A diagnostic
    /// for tests and tools: it copies the whole column family into memory.
    #[doc(hidden)]
    pub fn debug_dump_cf(&self, cf: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(name) = ALL_CFS.iter().find(|n| **n == cf) else {
            return Err(GStoreError::Database(format!(
                "no rocksdb column family '{cf}'"
            )));
        };
        let mut out = Vec::new();
        self.try_scan(name, &[], |k, v| {
            out.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .map_err(|e| e.into_error(name))?;
        Ok(out)
    }

    /// Check that the statistics are exact: every counter of the `stats` CF
    /// equals a recount from the SPO keys (and no counter is missing or
    /// left at zero), POS and OSP hold exactly the SPO triples, and the
    /// cached global counters and the `c|`/`u|`/`v|` mirror equal the
    /// `stats` CF. A diagnostic for tests and tools: it holds every counter
    /// in memory. `Err` names the first difference.
    #[doc(hidden)]
    pub fn check_stats(&self) -> std::result::Result<(), String> {
        let read = |e: ScanError| match e {
            ScanError::Read(e) | ScanError::Visit(e) => e,
        };
        let mut want: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let mut triples = 0u64;
        let mut spo: Vec<[u32; 3]> = Vec::new();
        self.try_scan(CF_SPO, &[], |k, _| {
            check_len(CF_SPO, k, KEY3_LEN)?;
            let (s, p, o) = (de(&k[0..4]), de(&k[4..8]), de(&k[8..12]));
            spo.push([s, p, o]);
            triples += 1;
            for key in [
                tag1(T_CARD, p).to_vec(),
                tag1(T_SUB, s).to_vec(),
                tag1(T_OBJ, o).to_vec(),
                tag2(T_PS, p, s).to_vec(),
                tag2(T_PO, p, o).to_vec(),
            ] {
                *want.entry(key).or_default() += 1;
            }
            Ok(true)
        })
        .map_err(read)?;
        let mut derived: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let (mut subjects, mut objects, mut preds) = (0u64, 0u64, 0u64);
        for k in want.keys() {
            match k[0] {
                T_PS => {
                    *derived
                        .entry(tag1(T_PSUBJ, de(&k[1..5])).to_vec())
                        .or_default() += 1
                }
                T_PO => {
                    *derived
                        .entry(tag1(T_POBJ, de(&k[1..5])).to_vec())
                        .or_default() += 1
                }
                T_SUB => subjects += 1,
                T_OBJ => objects += 1,
                T_CARD => preds += 1,
                _ => {}
            }
        }
        want.extend(derived);
        let mut have: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        self.try_scan(CF_STATS, &[], |k, v| {
            let n = counter_value(v)
                .ok_or_else(|| format!("corrupt counter value at {}", show_key(k)))?;
            have.insert(k.to_vec(), n);
            Ok(true)
        })
        .map_err(read)?;
        // The global counters may be stored as 0 (after deletes) or absent.
        for (key, n) in [
            (K_TRIPLES, triples),
            (K_PREDS, preds),
            (K_SUBJECTS, subjects),
            (K_OBJECTS, objects),
        ] {
            let stored = have.remove(key).unwrap_or(0);
            if stored != n {
                return Err(format!(
                    "global counter {:?}: stored {stored}, recounted {n}",
                    key[0] as char
                ));
            }
        }
        for (key, n) in &want {
            match have.get(key) {
                Some(m) if m == n => {}
                other => {
                    return Err(format!(
                        "counter {}: stored {other:?}, recounted {n}",
                        show_key(key)
                    ))
                }
            }
        }
        if let Some((key, n)) = have.iter().find(|(k, _)| !want.contains_key(*k)) {
            return Err(format!("stray counter {} = {n}", show_key(key)));
        }
        for (cf, perm) in [(CF_POS, [1usize, 2, 0]), (CF_OSP, [2, 0, 1])] {
            let mut expect: Vec<[u32; 3]> = spo
                .iter()
                .map(|t| [t[perm[0]], t[perm[1]], t[perm[2]]])
                .collect();
            expect.sort_unstable();
            let mut got = Vec::with_capacity(expect.len());
            self.try_scan(cf, &[], |k, _| {
                check_len(cf, k, KEY3_LEN)?;
                got.push([de(&k[0..4]), de(&k[4..8]), de(&k[8..12])]);
                Ok(true)
            })
            .map_err(read)?;
            if got != expect {
                return Err(format!("{cf} does not hold exactly the SPO triples"));
            }
        }
        if (
            self.triple_count,
            self.num_predicates,
            self.distinct_subjects,
            self.distinct_objects,
        ) != (triples, preds, subjects, objects)
        {
            return Err("the cached global counters differ from the stats CF".into());
        }
        let mut mirror: BTreeMap<PredId, PredCounts> = BTreeMap::new();
        for (k, n) in &want {
            let c = match k[0] {
                T_CARD | T_PSUBJ | T_POBJ => mirror.entry(de(&k[1..5])).or_default(),
                _ => continue,
            };
            match k[0] {
                T_CARD => c.card = *n,
                T_PSUBJ => c.subjects = *n,
                _ => c.objects = *n,
            }
        }
        if mirror != self.preds {
            return Err("the c|/u|/v| mirror differs from the stats CF".into());
        }
        Ok(())
    }
}

/// A stats key for a message: its tag as a character, then the id bytes.
fn show_key(k: &[u8]) -> String {
    match k.split_first() {
        Some((t, rest)) => format!("{:?}{rest:?}", *t as char),
        None => "(an empty key)".into(),
    }
}

/// A forward cursor over the stored counters of one `stats` tag, in key
/// order, for the merges of [`RocksStore::verify_stats`].
struct CounterCursor<'a> {
    it: rocksdb::DBRawIterator<'a>,
    len: usize,
}

impl<'a> CounterCursor<'a> {
    /// The counters tagged `tag`, each key `len` bytes long.
    fn new(store: &'a RocksStore, tag: u8, len: usize) -> CounterCursor<'a> {
        let mut it = store.raw_iter(CF_STATS, prefix_end(&[tag]));
        it.seek([tag]);
        CounterCursor { it, len }
    }

    /// The next stored counter `(key, key length, value)`, `None` after the
    /// last.
    fn peek(&self) -> std::result::Result<Option<([u8; TAG2_LEN], usize, u64)>, String> {
        let Some((k, v)) = self.it.item() else {
            return self
                .it
                .status()
                .map(|()| None)
                .map_err(|e| format!("rocksdb read ({CF_STATS}): {}", e.into_string()));
        };
        check_len(CF_STATS, k, self.len)?;
        let n =
            counter_value(v).ok_or_else(|| format!("corrupt counter value at {}", show_key(k)))?;
        let mut key = [0u8; TAG2_LEN];
        key[..k.len()].copy_from_slice(k);
        Ok(Some((key, k.len(), n)))
    }

    /// The counter `key` must be the next one stored, with the value `n`:
    /// a stored counter before it is a stray.
    fn expect(&mut self, key: &[u8], n: u64) -> std::result::Result<(), String> {
        match self.peek()? {
            Some((k, len, m)) if &k[..len] == key => {
                if m != n {
                    return Err(format!(
                        "counter {}: stored {m}, recounted {n}",
                        show_key(key)
                    ));
                }
                self.it.next();
                Ok(())
            }
            Some((k, len, m)) if &k[..len] < key => {
                Err(format!("stray counter {} = {m}", show_key(&k[..len])))
            }
            _ => Err(format!("counter {}: missing, recounted {n}", show_key(key))),
        }
    }

    /// The end of the merge: no stored counter may be left.
    fn finish(&self) -> std::result::Result<(), String> {
        match self.peek()? {
            Some((k, len, m)) => Err(format!("stray counter {} = {m}", show_key(&k[..len]))),
            None => Ok(()),
        }
    }
}

impl RocksStore {
    /// Check that the statistics are exact — what
    /// [`check_stats`](Self::check_stats) checks — without holding them in
    /// memory: each ordering and each counter prefix is read once in key
    /// order and merged with the counts derived from the orderings (POS and
    /// OSP keys are point-checked against SPO, each `x|p|s` counter against
    /// the length of its SPO `(s, p)` run), so memory stays constant
    /// whatever the size of the store. [`verify_integrity`] (`gcompact
    /// --check`) runs it. `Err` names the first difference, or the first
    /// malformed key or counter value.
    ///
    /// [`verify_integrity`]: crate::Database::verify_integrity
    pub fn verify_stats(&self) -> std::result::Result<(), String> {
        if let Some(e) = self.injected_read_failure() {
            return Err(e);
        }
        let read = |e: ScanError| match e {
            ScanError::Read(e) => format!("rocksdb read: {e}"),
            ScanError::Visit(e) => e,
        };
        // Every stats key has a known tag, and that tag's length.
        self.try_scan(CF_STATS, &[], |k, _| {
            let len = match k.first() {
                Some(b'T' | b'P' | b'S' | b'O') => 1,
                Some(&(T_CARD | T_PSUBJ | T_POBJ | T_SUB | T_OBJ)) => TAG1_LEN,
                Some(&(T_PS | T_PO)) => TAG2_LEN,
                _ => return Err(format!("stray stats key {}", show_key(k))),
            };
            check_len(CF_STATS, k, len).map(|()| true)
        })
        .map_err(read)?;

        // SPO: the triples; `s|s` is the length of the subject's run.
        let mut s_cur = CounterCursor::new(self, T_SUB, TAG1_LEN);
        let (mut triples, mut subjects) = (0u64, 0u64);
        let mut run: Option<(u32, u64)> = None;
        self.try_scan(CF_SPO, &[], |k, _| {
            check_len(CF_SPO, k, KEY3_LEN)?;
            let s = de(&k[0..4]);
            triples += 1;
            match &mut run {
                Some((rs, n)) if *rs == s => *n += 1,
                _ => {
                    if let Some((rs, n)) = run.replace((s, 1)) {
                        subjects += 1;
                        s_cur.expect(&tag1(T_SUB, rs), n)?;
                    }
                }
            }
            Ok(true)
        })
        .map_err(read)?;
        if let Some((rs, n)) = run {
            subjects += 1;
            s_cur.expect(&tag1(T_SUB, rs), n)?;
        }
        s_cur.finish()?;

        // POS: every key is an SPO triple; `c|p` is the length of the
        // predicate's run, `v|p` its number of distinct objects, `y|p|o`
        // the length of the `(p, o)` run.
        let close_p = |c: &mut CounterCursor, v: &mut CounterCursor, p: u32, n: u64, d: u64| {
            c.expect(&tag1(T_CARD, p), n)?;
            v.expect(&tag1(T_POBJ, p), d)
        };
        let mut c_cur = CounterCursor::new(self, T_CARD, TAG1_LEN);
        let mut v_cur = CounterCursor::new(self, T_POBJ, TAG1_LEN);
        let mut y_cur = CounterCursor::new(self, T_PO, TAG2_LEN);
        let (mut pos_triples, mut preds) = (0u64, 0u64);
        // The predicate's run: (p, triples, distinct objects); the (p, o) run.
        let mut p_run: Option<(u32, u64, u64)> = None;
        let mut po_run: Option<(u32, u32, u64)> = None;
        self.try_scan(CF_POS, &[], |k, _| {
            check_len(CF_POS, k, KEY3_LEN)?;
            let (p, o, s) = (de(&k[0..4]), de(&k[4..8]), de(&k[8..12]));
            self.spo_must_hold(CF_POS, s, p, o)?;
            pos_triples += 1;
            if p_run.is_none_or(|(rp, _, _)| rp != p) {
                if let Some((rp, n, d)) = p_run.replace((p, 0, 0)) {
                    preds += 1;
                    close_p(&mut c_cur, &mut v_cur, rp, n, d)?;
                }
            }
            if po_run.is_none_or(|(rp, ro, _)| (rp, ro) != (p, o)) {
                if let Some((rp, ro, n)) = po_run.replace((p, o, 0)) {
                    y_cur.expect(&tag2(T_PO, rp, ro), n)?;
                }
                if let Some((_, _, d)) = &mut p_run {
                    *d += 1;
                }
            }
            if let (Some((_, n, _)), Some((_, _, m))) = (&mut p_run, &mut po_run) {
                *n += 1;
                *m += 1;
            }
            Ok(true)
        })
        .map_err(read)?;
        if let Some((rp, ro, n)) = po_run {
            y_cur.expect(&tag2(T_PO, rp, ro), n)?;
        }
        if let Some((rp, n, d)) = p_run {
            preds += 1;
            close_p(&mut c_cur, &mut v_cur, rp, n, d)?;
        }
        c_cur.finish()?;
        v_cur.finish()?;
        y_cur.finish()?;

        // OSP: every key is an SPO triple; `o|o` is the length of the
        // object's run.
        let mut o_cur = CounterCursor::new(self, T_OBJ, TAG1_LEN);
        let (mut osp_triples, mut objects) = (0u64, 0u64);
        let mut run: Option<(u32, u64)> = None;
        self.try_scan(CF_OSP, &[], |k, _| {
            check_len(CF_OSP, k, KEY3_LEN)?;
            let (o, s, p) = (de(&k[0..4]), de(&k[4..8]), de(&k[8..12]));
            self.spo_must_hold(CF_OSP, s, p, o)?;
            osp_triples += 1;
            match &mut run {
                Some((ro, n)) if *ro == o => *n += 1,
                _ => {
                    if let Some((ro, n)) = run.replace((o, 1)) {
                        objects += 1;
                        o_cur.expect(&tag1(T_OBJ, ro), n)?;
                    }
                }
            }
            Ok(true)
        })
        .map_err(read)?;
        if let Some((ro, n)) = run {
            objects += 1;
            o_cur.expect(&tag1(T_OBJ, ro), n)?;
        }
        o_cur.finish()?;
        for (cf, n) in [(CF_POS, pos_triples), (CF_OSP, osp_triples)] {
            if n != triples {
                return Err(format!("{cf} holds {n} triples, spo {triples}"));
            }
        }

        // `x|p|s` is the length of the SPO `(s, p)` run; per predicate they
        // add up to `c|p` (checked against POS above), and `u|p` counts them.
        let mut u_cur = CounterCursor::new(self, T_PSUBJ, TAG1_LEN);
        let close_x = |u: &mut CounterCursor, p: u32, sum: u64, keys: u64| {
            let card = self.get_counter(&tag1(T_CARD, p))?;
            if card != sum {
                return Err(format!(
                    "the x| counters of predicate {p} add up to {sum}, its c| counter is {card}"
                ));
            }
            u.expect(&tag1(T_PSUBJ, p), keys)
        };
        let mut spo = self.raw_iter(CF_SPO, None);
        let mut x_run: Option<(u32, u64, u64)> = None;
        let mut x_preds = 0u64;
        self.try_scan(CF_STATS, &[T_PS], |k, v| {
            check_len(CF_STATS, k, TAG2_LEN)?;
            let n = counter_value(v)
                .ok_or_else(|| format!("corrupt counter value at {}", show_key(k)))?;
            let (p, s) = (de(&k[1..5]), de(&k[5..9]));
            let at = key2(s, p);
            spo.seek(at);
            let mut len = 0u64;
            while let Some(key) = spo.key() {
                if !key.starts_with(&at) {
                    break;
                }
                check_len(CF_SPO, key, KEY3_LEN)?;
                len += 1;
                spo.next();
            }
            spo.status()
                .map_err(|e| format!("rocksdb read ({CF_SPO}): {}", e.into_string()))?;
            if len != n || n == 0 {
                return Err(format!(
                    "counter {}: stored {n}, recounted {len}",
                    show_key(k)
                ));
            }
            if x_run.is_none_or(|(rp, _, _)| rp != p) {
                if let Some((rp, sum, keys)) = x_run.replace((p, 0, 0)) {
                    x_preds += 1;
                    close_x(&mut u_cur, rp, sum, keys)?;
                }
            }
            if let Some((_, sum, keys)) = &mut x_run {
                *sum += n;
                *keys += 1;
            }
            Ok(true)
        })
        .map_err(read)?;
        if let Some((rp, sum, keys)) = x_run {
            x_preds += 1;
            close_x(&mut u_cur, rp, sum, keys)?;
        }
        u_cur.finish()?;
        if x_preds != preds {
            return Err(format!(
                "{preds} predicate(s) have triples, {x_preds} have x| counters"
            ));
        }

        // The global counters (stored as 0 after deletes, or absent), the
        // cached ones, and the c|/u|/v| mirror.
        for (key, n) in [
            (K_TRIPLES, triples),
            (K_PREDS, preds),
            (K_SUBJECTS, subjects),
            (K_OBJECTS, objects),
        ] {
            let stored = self.get_counter(key)?;
            if stored != n {
                return Err(format!(
                    "global counter {}: stored {stored}, recounted {n}",
                    show_key(key)
                ));
            }
        }
        if (
            self.triple_count,
            self.num_predicates,
            self.distinct_subjects,
            self.distinct_objects,
        ) != (triples, preds, subjects, objects)
        {
            return Err("the cached global counters differ from the stats CF".into());
        }
        if self.preds.len() as u64 != preds {
            return Err("the c|/u|/v| mirror differs from the stats CF".into());
        }
        let mut mirror = self.preds.iter();
        self.try_scan(CF_STATS, &[T_CARD], |k, v| {
            let p = de(&k[1..5]);
            let stored = PredCounts {
                card: counter_value(v).unwrap_or(0),
                subjects: self.get_counter(&tag1(T_PSUBJ, p))?,
                objects: self.get_counter(&tag1(T_POBJ, p))?,
            };
            match mirror.next() {
                Some((&mp, c)) if mp == p && *c == stored => Ok(true),
                _ => Err("the c|/u|/v| mirror differs from the stats CF".into()),
            }
        })
        .map_err(read)?;
        Ok(())
    }

    /// The check of a `cf` key that names the triple `(s, p, o)`: SPO must
    /// hold it.
    fn spo_must_hold(&self, cf: &str, s: u32, p: u32, o: u32) -> std::result::Result<(), String> {
        match self.db.get_pinned_cf(self.cf(CF_SPO), key3(s, p, o)) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(format!(
                "{cf} holds the triple ({s}, {p}, {o}), which spo lacks"
            )),
            Err(e) => Err(format!("rocksdb read ({CF_SPO}): {}", e.into_string())),
        }
    }
}

impl Drop for RocksStore {
    /// Closing flushes the memtables: a commit point only syncs the WAL
    /// (see the module docs), so without this the next open would replay
    /// the log written since the last flush. Not needed for durability; a
    /// failure is ignored (the WAL still holds every write).
    fn drop(&mut self) {
        let _ = self.flush();
        // Whatever the flush did: no pooled iterator outlives the store.
        self.pool.invalidate();
    }
}

// ---- MutableStore (write face) -------------------------------------------

impl MutableStore for RocksStore {
    fn insert(&mut self, t: IdTriple) -> bool {
        self.insert_ids(t)
    }
    fn remove(&mut self, t: IdTriple) -> bool {
        self.remove_ids(t)
    }
    fn bulk_load(&mut self, triples: Vec<IdTriple>) {
        for t in triples {
            self.insert_ids(t);
        }
    }
}

// ---- key encoding ---------------------------------------------------------

/// 4-byte big-endian id (ordering-preserving).
#[inline]
pub(crate) fn be(x: u32) -> [u8; 4] {
    x.to_be_bytes()
}

/// Decode a 4-byte big-endian id.
#[inline]
pub(crate) fn de(b: &[u8]) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[0..4]);
    u32::from_be_bytes(a)
}

/// 12-byte composite key from three ids.
#[inline]
pub(crate) fn key3(a: u32, b: u32, c: u32) -> [u8; 12] {
    let mut k = [0u8; 12];
    k[0..4].copy_from_slice(&be(a));
    k[4..8].copy_from_slice(&be(b));
    k[8..12].copy_from_slice(&be(c));
    k
}

/// 16-byte quad key `g ‖ s ‖ p ‖ o`.
#[inline]
pub(crate) fn key4(g: u32, s: u32, p: u32, o: u32) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..4].copy_from_slice(&be(g));
    k[4..16].copy_from_slice(&key3(s, p, o));
    k
}

/// 8-byte two-id prefix.
#[inline]
pub(crate) fn key2(a: u32, b: u32) -> [u8; 8] {
    let mut k = [0u8; 8];
    k[0..4].copy_from_slice(&be(a));
    k[4..8].copy_from_slice(&be(b));
    k
}

/// Tagged 5-byte counter key: `tag ‖ be(id)`.
#[inline]
pub(crate) fn tag1(tag: u8, id: u32) -> [u8; 5] {
    let mut k = [0u8; 5];
    k[0] = tag;
    k[1..5].copy_from_slice(&be(id));
    k
}

/// Tagged 9-byte counter key: `tag ‖ be(a) ‖ be(b)`.
#[inline]
pub(crate) fn tag2(tag: u8, a: u32, b: u32) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = tag;
    k[1..5].copy_from_slice(&be(a));
    k[5..9].copy_from_slice(&be(b));
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_end_is_the_exclusive_successor() {
        assert_eq!(prefix_end(b""), None);
        assert_eq!(prefix_end(&[0xFF, 0xFF]), None);
        assert_eq!(prefix_end(&[1, 2, 3]), Some(vec![1, 2, 4]));
        assert_eq!(prefix_end(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_end(&[0, 0xFF, 0xFF]), Some(vec![1]));
    }

    #[test]
    fn counter_values_are_eight_byte_big_endian() {
        assert_eq!(counter_value(&7u64.to_be_bytes()), Some(7));
        assert_eq!(counter_value(&[0, 1]), None);
        assert_eq!(counter_value(&[0; 9]), None);
    }

    /// A fresh scratch directory for one test.
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gstore_ut_rocks_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_block_cache_variable_warns_unless_it_is_a_number_of_mib() {
        assert_eq!(block_cache_mb(None), (DEFAULT_BLOCK_CACHE_MB, None));
        assert_eq!(block_cache_mb(Some("  ")), (DEFAULT_BLOCK_CACHE_MB, None));
        assert_eq!(block_cache_mb(Some("64")), (64, None));
        assert_eq!(block_cache_mb(Some(" 32 ")), (32, None));
        assert_eq!(block_cache_mb(Some("0")), (0, None));
        for bad in ["64M", "1g", "64 MiB", "-1"] {
            let (mb, warning) = block_cache_mb(Some(bad));
            assert_eq!(mb, DEFAULT_BLOCK_CACHE_MB, "{bad}");
            let w = warning.unwrap_or_else(|| panic!("{bad} was taken silently"));
            assert!(w.contains(BLOCK_CACHE_ENV) && w.contains(bad), "{w}");
        }
    }

    /// The store at `dir` with a statement journaled but never ended (the
    /// process died): `n` triples inserted, each with a new subject term.
    /// Returns the triples.
    fn crashed_statement(dir: &std::path::Path, n: u32) -> Vec<IdTriple> {
        let mut store = RocksStore::open_with(dir, &RocksTuning::rocksdb_defaults()).unwrap();
        assert!(store.insert(IdTriple::new(1, 1, 2)), "a committed triple");
        store.begin_journal().unwrap();
        let mut added = Vec::new();
        for i in 0..n {
            let t = IdTriple::new(100 + i, 1, 2);
            store
                .put_new_terms(&[(TermSpace::Entity, 100 + i, "<http://ex/new>")])
                .unwrap();
            assert!(store.insert(t));
            added.push(t);
        }
        assert_eq!(store.journal_records().unwrap().len(), 2 * n as usize);
        added
    }

    /// A journal a crash left is recovered at open in chunks (review of
    /// round 1: the open read the whole journal into memory, collected
    /// three or four candidates per record, and deleted the journal only
    /// after the whole replay): at most one chunk of records is held at a
    /// time, the journal is gone afterwards, and the candidates — one per
    /// term — wait in the pending range until they are settled.
    #[test]
    fn a_long_journal_is_recovered_in_bounded_chunks() {
        struct Gone(std::path::PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Gone(scratch("bounded_recovery"));
        let n = 1000u32;
        let added = crashed_statement(&dir.0, n);
        REPLAY_CHUNK_FOR_TEST.with(|c| c.set(64));
        REPLAY_MAX_HELD.with(|m| m.set(0));
        let store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        REPLAY_CHUNK_FOR_TEST.with(|c| c.set(0));
        let held = REPLAY_MAX_HELD.with(std::cell::Cell::get);
        assert!(
            (1..=64).contains(&held),
            "the recovery held {held} records at once (journal: {})",
            2 * n
        );
        assert!(store.journal_records().unwrap().is_empty());
        assert!(store.journal_error().is_none());
        assert_eq!(store.triple_count, 1, "the statement is undone");
        assert!(added.iter().all(|t| store.contains(*t) == Ok(false)));
        let pending = store.pending_reclaim(usize::MAX).unwrap();
        // Each new subject once, and the predicate and object of the
        // undone inserts once each.
        assert_eq!(pending.len(), n as usize + 2, "{:?}", &pending[..4]);
        assert!(pending.contains(&(TermSpace::Entity, 100)));
        assert!(pending.contains(&(TermSpace::Predicate, 1)));
        // Settled in batches: gone from the range with the terms freed.
        let first = store.pending_reclaim(10).unwrap();
        assert_eq!(first.len(), 10);
        store.settle_pending(&first, &first).unwrap();
        assert_eq!(
            store.pending_reclaim(usize::MAX).unwrap().len(),
            n as usize - 8
        );
        let rest = store.take_replayed();
        assert_eq!(rest.len(), n as usize - 8);
        assert!(store.pending_reclaim(usize::MAX).unwrap().is_empty());
    }

    /// A recovery cut short (the process died again) resumes where it
    /// stopped: the journal left is an older prefix of the original, the
    /// pending range keeps the candidates of the chunks already undone, and
    /// the next open finishes with the same result as an uninterrupted one.
    #[test]
    fn a_recovery_cut_short_resumes_where_it_stopped() {
        struct Gone(std::path::PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Gone(scratch("resumed_recovery"));
        let n = 500u32;
        let added = crashed_statement(&dir.0, n);
        REPLAY_CHUNK_FOR_TEST.with(|c| c.set(100));
        REPLAY_STOP_AFTER_CHUNKS.with(|c| c.set(Some(3)));
        let failed = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults());
        REPLAY_STOP_AFTER_CHUNKS.with(|c| c.set(None));
        assert!(failed.is_err(), "the injected stop");
        drop(failed);
        {
            // Three chunks were undone and deleted; the fourth was undone
            // but not deleted (it is replayed again).
            let store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
            assert!(store.journal_records().unwrap().is_empty());
            assert_eq!(store.triple_count, 1);
            assert!(added.iter().all(|t| store.contains(*t) == Ok(false)));
            let pending = store.pending_reclaim(usize::MAX).unwrap();
            assert_eq!(pending.len(), n as usize + 2);
        }
        REPLAY_CHUNK_FOR_TEST.with(|c| c.set(0));
    }

    /// A rollback that keeps its journal (for the batch that deletes it
    /// with the terms it frees) does not journal its own replay: the journal
    /// it leaves holds the transaction's records only — not one more record
    /// per undone change, which doubled the journal and the work of the
    /// next open's replay after a crash.
    #[test]
    fn a_rollback_keeping_its_journal_does_not_journal_its_replay() {
        struct Gone(std::path::PathBuf);
        impl Drop for Gone {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Gone(scratch("rollback_keeping"));
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let (kept, added, quad) = (
            IdTriple::new(1, 1, 2),
            IdTriple::new(3, 1, 4),
            IdTriple::new(5, 1, 6),
        );
        assert!(store.insert(kept));
        store.begin_journal().unwrap();
        assert!(store.insert(added));
        assert!(store.remove(kept));
        assert!(store.insert_quad(9, quad).unwrap());
        store
            .put_new_terms(&[(TermSpace::Entity, 7, "<http://ex/t>")])
            .unwrap();
        assert_eq!(store.journal_records().unwrap().len(), 4);

        store.rollback_keeping_journal().unwrap();
        assert_eq!(
            store.journal_records().unwrap().len(),
            4,
            "the rollback journaled its own replay"
        );
        assert_eq!(store.contains(kept), Ok(true));
        assert_eq!(store.contains(added), Ok(false));
        assert!(store.quads().unwrap().is_empty());
        assert!(store.journal_error().is_some(), "kept until deleted");
        let mut freed = store.take_replayed();
        freed.sort_by_key(|(space, id)| (space.tag(), *id));
        assert!(freed.contains(&(TermSpace::Entity, 7)), "{freed:?}");

        store
            .commit_journal_with(&[(TermSpace::Entity, 7)])
            .unwrap();
        assert!(store.journal_records().unwrap().is_empty());
        assert!(store.journal_error().is_none());
        assert!(store.load_terms().unwrap().is_empty());
    }

    /// A predicate on the seek path of `so_by_p` (many objects per subject)
    /// whose SPO data block in the middle is damaged on disk: the list must
    /// not come back short without an error — the seek to the next subject
    /// resets the iterator's status, so the error has to be seen before it.
    #[test]
    fn a_bad_spo_block_fails_so_by_p_instead_of_shortening_it() {
        let dir = Dir::new("sobyp_corrupt");
        const PRED: PredId = 3;
        let (subjects, objects) = (10u32, 1000u32);
        {
            let mut store =
                RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
            for s in 0..subjects {
                for o in 0..objects {
                    assert!(store.insert(IdTriple::new(100 + s, PRED, 100_000 + o)));
                }
            }
            let c = store.pred_counts(PRED);
            assert!(c.card >= SEEK_RUN * c.subjects, "not the seek path");
            store.flush().unwrap();
        }
        // The SPO table file: flip bytes a third of the way in (its data
        // blocks; the index and footer are at its end).
        let sst = {
            let db = DB::open_cf(&Options::default(), &dir.0, ALL_CFS).unwrap();
            let files = db.live_files().unwrap();
            let f = files
                .iter()
                .find(|f| f.column_family_name == CF_SPO)
                .expect("an spo table file");
            dir.0.join(f.name.trim_start_matches('/'))
        };
        let mut bytes = std::fs::read(&sst).unwrap();
        let at = bytes.len() / 3;
        for b in &mut bytes[at..at + 8] {
            *b ^= 0x5A;
        }
        std::fs::write(&sst, &bytes).unwrap();

        let store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let scope = crate::store::read_scope::ReadScope::enter();
        let got = TripleSource::so_by_p(&store, PRED);
        let err = scope.take_error();
        assert!(
            err.is_some(),
            "so_by_p answered {} of {} pairs with no read error",
            got.len(),
            subjects * objects
        );
        drop(scope);
        // The walk's pooled SPO iterator failed the read: it is not given
        // back to serve other scans.
        let spo = pooled_cf(CF_SPO).unwrap();
        assert_eq!(store.pool.lock().iter().filter(|e| e.cf == spo).count(), 0);
        // The same damage seen by a full scan, for comparison.
        let scope = crate::store::read_scope::ReadScope::enter();
        let _ = TripleSource::iter_all(&store);
        assert!(scope.take_error().is_some());
        drop(scope);
        drop(store);
    }

    // ---- the scan iterator pool ------------------------------------------

    /// A scratch directory removed when dropped (also when the test fails).
    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            Dir(scratch(tag))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl RocksStore {
        /// `(created, reused, resumed)` of the pool.
        fn pool_counts(&self) -> (u64, u64, u64) {
            (
                self.pool.created.load(Ordering::Relaxed),
                self.pool.reused.load(Ordering::Relaxed),
                self.pool.resumed.load(Ordering::Relaxed),
            )
        }

        /// Write a raw key, as another tool might (a write like any other:
        /// the pool's generation moves).
        fn put_raw(&self, cf: &str, key: &[u8]) {
            self.db.put_cf(self.cf(cf), key, b"").unwrap();
            self.pool.invalidate();
        }
    }

    /// Scans reuse an idle iterator of their column family; every write
    /// batch, removal, flush and metadata write moves the generation, so the
    /// next scan sees the change on a new iterator — never a stale view.
    /// The pool's age limit is lifted: the counts below hold however long
    /// the scans take (an iterator aged past `POOL_MAX_AGE` between two of
    /// them, as on a stalled machine, is still reused).
    #[test]
    fn pooled_scans_reuse_iterators_and_see_every_write() {
        let dir = Dir::new("pool_reuse");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        store.pool.max_age = Duration::MAX;
        for o in 0..10 {
            assert!(store.insert(IdTriple::new(1, 2, 100 + o)));
        }
        let (c0, r0, _) = store.pool_counts();
        assert_eq!(store.o_by_sp(1, 2), (100..110).collect::<Vec<_>>());
        if let Some(old) = Instant::now().checked_sub(POOL_MAX_AGE * 2) {
            for e in store.pool.lock().iter_mut() {
                e.born = old;
            }
        }
        for _ in 0..5 {
            assert_eq!(store.o_by_sp(1, 2).len(), 10);
            assert_eq!(store.po_by_s(1).len(), 10);
        }
        let (c1, r1, _) = store.pool_counts();
        assert_eq!(c1, c0 + 1, "one iterator serves every scan of `spo`");
        assert_eq!(r1, r0 + 10);
        // Another column family has iterators of its own.
        assert_eq!(store.s_by_po(2, 105), vec![1]);
        assert_eq!(store.pool_counts().0, c1 + 1);
        // A scan of a whole column family takes a fresh iterator.
        let before = store.pool_counts();
        assert_eq!(store.iter_all().len(), 10);
        assert_eq!(store.pool_counts(), before, "iter_all leases nothing");

        // A write: the next scan sees it, on a new iterator.
        assert!(store.insert(IdTriple::new(1, 2, 200)));
        assert!(store.pool.lock().is_empty(), "a write empties the pool");
        assert_eq!(store.o_by_sp(1, 2).last(), Some(&200));
        assert_eq!(store.pool_counts().0, c1 + 2);
        assert!(store.remove(IdTriple::new(1, 2, 100)));
        assert_eq!(store.o_by_sp(1, 2).first(), Some(&101));
        assert_eq!(store.pool_counts().0, c1 + 3);
        // A flush and a metadata write move it too.
        for change in 0..2 {
            assert_eq!(store.o_by_sp(1, 2).len(), 10);
            assert!(!store.pool.lock().is_empty());
            match change {
                0 => store.flush().unwrap(),
                _ => store.put_meta("pool-test", b"x").unwrap(),
            }
            assert!(store.pool.lock().is_empty(), "change {change}");
        }
        // Reads in a transaction see its own writes.
        store.begin_journal().unwrap();
        assert_eq!(store.o_by_sp(1, 2).len(), 10);
        assert!(store.insert(IdTriple::new(1, 2, 300)));
        assert_eq!(store.o_by_sp(1, 2).last(), Some(&300));
        store.rollback_journal().unwrap();
        assert_eq!(store.o_by_sp(1, 2).last(), Some(&200));
        drop(store);
    }

    /// An iterator given back after a write is dropped, and one that a
    /// racing scan pushed back after the pool was emptied (it carries the
    /// old generation) is never leased: the next scan creates a new one.
    #[test]
    fn a_stale_iterator_is_never_leased() {
        let dir = Dir::new("pool_stale");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        assert!(store.insert(IdTriple::new(1, 2, 3)));
        let spo = pooled_cf(CF_SPO).unwrap();
        // Given back after the generation moved: dropped.
        let lease = store.lease(spo);
        store.pool.invalidate();
        drop(lease);
        assert!(store.pool.lock().is_empty());
        // Pushed back with the old generation (the race): not leased.
        let mut lease = store.lease(spo);
        let entry = lease.entry.take().unwrap();
        store.pool.invalidate();
        store.pool.lock().push(entry);
        drop(lease);
        let (c0, r0, _) = store.pool_counts();
        assert_eq!(store.o_by_sp(1, 2), vec![3]);
        assert_eq!(store.pool_counts().0, c0 + 1, "a new iterator");
        assert_eq!(store.pool_counts().1, r0, "the stale one was not reused");
        assert_eq!(store.pool.lock().len(), 1, "only the new one is idle");
        drop(store);
    }

    /// The pool keeps at most `POOL_MAX_IDLE` iterators, and a pooled scan
    /// retires the idle ones created more than `POOL_MAX_AGE` ago.
    #[test]
    fn the_pool_is_bounded_and_retires_old_iterators() {
        let dir = Dir::new("pool_bounds");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        assert!(store.insert(IdTriple::new(1, 2, 3)));
        let spo = pooled_cf(CF_SPO).unwrap();
        let leases: Vec<Lease<'_>> = (0..POOL_MAX_IDLE + 6).map(|_| store.lease(spo)).collect();
        drop(leases);
        assert_eq!(store.pool.lock().len(), POOL_MAX_IDLE);
        // Age every idle iterator past the limit (no clock is waited for).
        let Some(old) = Instant::now().checked_sub(POOL_MAX_AGE * 2) else {
            return; // the clock started too recently to go back that far
        };
        for e in store.pool.lock().iter_mut() {
            e.born = old;
        }
        let (c0, r0, _) = store.pool_counts();
        assert_eq!(store.o_by_sp(1, 2), vec![3]);
        assert_eq!(store.pool_counts(), (c0 + 1, r0, 0));
        assert_eq!(store.pool.lock().len(), 1, "the old ones were retired");
        drop(store);
    }

    /// Deletion churn: runs of deleted keys longer than the pooled
    /// iterators' skip limit — inside a scanned prefix and right after it,
    /// in the memtable and, after a flush, in a table file. A pooled scan
    /// gives up on such a run (`Incomplete`) and resumes after the last key
    /// it visited on a bounded iterator: the lists are complete, in order,
    /// and no read error is reported.
    #[test]
    fn deletion_runs_resume_on_a_bounded_iterator() {
        let dir = Dir::new("pool_churn");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        const P: PredId = 7;
        let run = POOL_SKIP_LIMIT as u32 * 3;
        // Subject 10: live objects around a run of deleted ones.
        let live: Vec<u32> = (0..5).chain(50_000..50_005).collect();
        for &o in &live {
            assert!(store.insert(IdTriple::new(10, P, o)));
        }
        for o in 100..100 + run {
            assert!(store.insert(IdTriple::new(10, P, o)));
        }
        // Subject 11: every triple deleted (a run right after subject 10's
        // prefix); subject 12: live.
        for o in 0..run {
            assert!(store.insert(IdTriple::new(11, P, o)));
        }
        assert!(store.insert(IdTriple::new(12, P, 1)));
        for o in 100..100 + run {
            assert!(store.remove(IdTriple::new(10, P, o)));
        }
        for o in 0..run {
            assert!(store.remove(IdTriple::new(11, P, o)));
        }
        for flushed in [false, true] {
            if flushed {
                store.flush().unwrap();
            }
            let scope = crate::store::read_scope::ReadScope::enter();
            let (_, _, resumed0) = store.pool_counts();
            assert_eq!(store.o_by_sp(10, P), live, "flushed: {flushed}");
            assert_eq!(
                store.po_by_s(10),
                live.iter().map(|&o| (P, o)).collect::<Vec<_>>()
            );
            assert_eq!(store.o_by_sp(11, P), Vec::<u32>::new());
            assert_eq!(store.o_by_sp(12, P), vec![1]);
            assert_eq!(scope.take_error(), None, "flushed: {flushed}");
            let resumed = store.pool_counts().2 - resumed0;
            assert!(resumed >= 3, "flushed: {flushed}: {resumed} resumed scans");
            assert_eq!(store.check_stats(), Ok(()));
        }
        drop(store);
    }

    /// A key longer than its column family's keys inside a pooled range: a
    /// list read fails the statement (as without the pool), and a raw scan
    /// that accepts it resumes after it — the whole key, not a prefix of it
    /// — when a run of deleted keys follows.
    #[test]
    fn an_over_long_key_inside_a_pooled_range() {
        let dir = Dir::new("pool_long_key");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        const P: PredId = 3;
        let run = POOL_SKIP_LIMIT as u32 * 3;
        assert!(store.insert(IdTriple::new(20, P, 1)));
        for o in 1000..1000 + run {
            assert!(store.insert(IdTriple::new(20, P, o)));
        }
        for o in 1000..1000 + run {
            assert!(store.remove(IdTriple::new(20, P, o)));
        }
        assert!(store.insert(IdTriple::new(20, P, 900_000)));
        // 24 bytes, between `(20, P, 1)` and the deleted run.
        let mut long = key3(20, P, 2).to_vec();
        long.extend_from_slice(&[0xAB; 12]);
        store.put_raw(CF_SPO, &long);

        let scope = crate::store::read_scope::ReadScope::enter();
        let _ = store.o_by_sp(20, P);
        let err = scope.take_error().expect("the over-long key is reported");
        assert!(err.contains("corrupt rocksdb key"), "{err}");
        drop(scope);

        let mut seen: Vec<Vec<u8>> = Vec::new();
        let (_, _, resumed0) = store.pool_counts();
        let res = store.try_scan(CF_SPO, &key2(20, P), |k, _| {
            seen.push(k.to_vec());
            Ok(true)
        });
        assert!(res.is_ok());
        assert_eq!(
            seen,
            vec![key3(20, P, 1).to_vec(), long, key3(20, P, 900_000).to_vec()]
        );
        assert!(store.pool_counts().2 > resumed0, "the scan resumed");
        drop(store);
    }

    /// A small deterministic generator for the randomized pool tests.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }
    }

    /// The subjects of a predicate with their counts, by steps and by seeks,
    /// where they lie close and where they lie far apart; a damaged counter
    /// and a failing read are reported, not taken for the end.
    #[test]
    fn subject_runs_walk_the_counters() {
        let dir = Dir::new("subject_runs");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        const P: PredId = 3;
        // Every subject from 1000 on, every 97th one below, up to 3 objects
        // each; and the predicates next to it.
        let mut want: Vec<(u32, u64)> = Vec::new();
        for s in (0..1000).step_by(97).chain(1000..2000) {
            let n = 1 + s % 3;
            for o in 0..n {
                assert!(store.insert(IdTriple::new(s, P, o)));
            }
            want.push((s, u64::from(n)));
            assert!(store.insert(IdTriple::new(s + 1, P - 1, 0)));
            assert!(store.insert(IdTriple::new(s + 1, P + 1, 0)));
        }
        // A deleted stretch.
        for s in 1200..1700 {
            for o in 0..1 + s % 3 {
                assert!(store.remove(IdTriple::new(s, P, o)));
            }
        }
        want.retain(|&(s, _)| !(1200..1700).contains(&s));
        let scope = crate::store::read_scope::ReadScope::enter();
        let mut rng = Lcg(7);
        for far in [1, 5, 40, 700] {
            let mut runs = store.subject_runs(P).unwrap();
            let mut from = 0;
            loop {
                let next = want[want.partition_point(|&(s, _)| s < from)..].first();
                assert_eq!(runs.seek(from), next.copied(), "from {from}, by {far}");
                let Some(&(s, _)) = next else {
                    break;
                };
                from = s + 1 + rng.below(far) as u32;
            }
            assert_eq!(runs.seek(u32::MAX), None);
        }
        assert_eq!(store.subject_runs(P + 7).unwrap().seek(0), None);
        assert_eq!(scope.take_error(), None);

        // A counter without its value, then a key that is too long.
        store.put_raw(CF_STATS, &tag2(T_PS, P, 1500));
        let mut long = tag2(T_PS, P, 1190).to_vec();
        long.push(0);
        let expected = ["not 8 bytes", "corrupt rocksdb key"];
        for (from, expected) in [1200, 1100].into_iter().zip(expected) {
            let mut runs = store.subject_runs(P).unwrap();
            let mut seen = runs.seek(from);
            while let Some((s, _)) = seen {
                seen = runs.seek(s + 1);
            }
            assert_eq!(runs.seek(1800), None, "nothing after an error");
            let err = scope.take_error().expect("the damage is reported");
            assert!(err.contains(expected), "{err}");
            store.put_raw(CF_STATS, &long);
        }
        store.debug_fail_reads(true);
        assert_eq!(store.subject_runs(P).unwrap().seek(0), None);
        assert!(scope.take_error().is_some());
        drop(scope);
    }

    /// The triples of a predicate by object: the ones next to it are not taken
    /// for its own, also not past its last one and past the last id; a damaged
    /// key and a failing read are reported, not taken for the end.
    #[test]
    fn a_walk_by_object_keeps_to_its_predicate() {
        let dir = Dir::new("by_object");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        const P: PredId = PredId::MAX;
        let mut want: Vec<(u32, u32)> = Vec::new();
        for o in (0..500).chain([u32::MAX]) {
            for s in (0..1 + o % 70).chain([u32::MAX]) {
                assert!(store.insert(IdTriple::new(s, P, o)));
                want.push((o, s));
            }
            assert!(store.insert(IdTriple::new(7, P - 1, o)));
        }
        let scope = crate::store::read_scope::ReadScope::enter();
        for step in [1, 3, 50, 1000] {
            let mut walk = store.by_object(P).unwrap();
            for &t in want.iter().step_by(step) {
                assert_eq!(walk.seek(t), Some(t));
            }
        }
        let mut walk = store.by_object(P - 1).unwrap();
        assert_eq!(walk.seek((499, 8)), Some((u32::MAX, 7)));
        assert_eq!(walk.seek((u32::MAX, 8)), None);
        assert_eq!(walk.seek((u32::MAX, u32::MAX)), None);
        assert_eq!(store.by_object(5).unwrap().seek((0, 0)), None);
        assert_eq!(scope.take_error(), None);

        let mut long = key3(P, 100, 1).to_vec();
        long.push(0);
        store.put_raw(CF_POS, &long);
        let mut walk = store.by_object(P).unwrap();
        assert_eq!(walk.seek((100, 1)), Some((100, 1)));
        assert_eq!(walk.seek((100, 2)), None);
        assert_eq!(walk.seek((200, 0)), None, "nothing after an error");
        let err = scope.take_error().expect("the damage is reported");
        assert!(err.contains("corrupt rocksdb key"), "{err}");
        store.debug_fail_reads(true);
        assert_eq!(store.by_object(P).unwrap().seek((0, 0)), None);
        assert!(scope.take_error().is_some());
        drop(scope);
    }

    /// How many keys a walk by object steps over before it seeks: more the
    /// more often it came to a triple that way, one after it did not; reading
    /// the triples of one object, one by one, changes nothing.
    #[test]
    fn a_walk_by_object_learns_how_far_to_step() {
        let dir = Dir::new("by_object_learns");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        for o in 0..2000 {
            for s in 0..3 {
                assert!(store.insert(IdTriple::new(s, 3, o)));
            }
        }
        let mut walk = store.pos_order(3);
        let mut go = |o: u32, s: u32| {
            assert_eq!(walk.seek((o, s)), Some((o, s)));
            walk.tries
        };
        go(0, 0);
        assert_eq!(go(500, 0), 1, "far");
        // The object, and far again.
        assert_eq!([go(500, 1), go(500, 2), go(600, 0), go(600, 1)], [1; 4]);
        // Within a step, again and again, then not.
        assert_eq!(go(601, 0), 1, "two steps");
        let near = [(601, 1), (601, 2), (602, 0), (602, 2), (603, 1), (604, 0)];
        assert_eq!(near.map(|(o, s)| go(o, s)), [1, 1, 2, 4, 8, 16]);
        assert_eq!([go(700, 0), go(700, 1)], [1, 1], "far");
    }

    /// Where the subjects begin to lie further apart, the next one is stepped
    /// to again: the steps tell how close they are, also after many seeks.
    #[test]
    fn subject_runs_learn_how_close_the_subjects_are() {
        let dir = Dir::new("subject_runs_learn");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let sparse = (1..=1000).map(|i| 2000 + 100 * i);
        for s in (0..2000).chain(sparse.clone()) {
            assert!(store.insert(IdTriple::new(s, 3, 0)));
        }
        let mut runs = store.counter_runs(3);
        for s in 0..2000 {
            assert_eq!(runs.seek(s), Some((s, 1)));
        }
        assert!(runs.passed <= runs.steps, "next to each other");
        // Another predicate asks for the very subjects this one has.
        for s in sparse {
            assert_eq!(runs.seek(s), Some((s, 1)));
        }
        assert!(runs.passed > 50 * runs.steps, "about 100 apart");
        // Far beyond the next one it is a seek, and takes one step.
        let mut runs = store.counter_runs(3);
        for from in 0..1000 {
            runs.seek(from);
        }
        let steps = runs.steps;
        assert_eq!(runs.seek(1900), Some((1900, 1)));
        assert_eq!(runs.steps, steps + 1);
    }

    /// Every list and count a query reads through a pooled scan (and
    /// `iter_all`, which is not pooled), from `rocks` and from the in-memory
    /// `model`, compared in order; no read error either.
    fn same_scans_as_the_model<M: TripleSource>(
        rocks: &RocksStore,
        model: &M,
        (subjects, preds, objects): (u32, u32, u32),
        step: &str,
    ) {
        let scope = crate::store::read_scope::ReadScope::enter();
        for s in 0..subjects {
            assert_eq!(rocks.po_by_s(s), model.po_by_s(s), "{step}: po_by_s({s})");
            for p in 0..=preds + 1 {
                assert_eq!(
                    rocks.o_by_sp(s, p),
                    model.o_by_sp(s, p),
                    "{step}: o_by_sp({s}, {p})"
                );
            }
        }
        for o in 0..objects {
            assert_eq!(rocks.ps_by_o(o), model.ps_by_o(o), "{step}: ps_by_o({o})");
            for p in 1..=preds {
                assert_eq!(
                    rocks.s_by_po(p, o),
                    model.s_by_po(p, o),
                    "{step}: s_by_po({p}, {o})"
                );
            }
        }
        for s in (0..subjects).step_by(17) {
            for o in (0..objects).step_by(13) {
                assert_eq!(
                    rocks.p_by_so(s, o),
                    model.p_by_so(s, o),
                    "{step}: p_by_so({s}, {o})"
                );
            }
        }
        for p in 0..=preds + 1 {
            assert_eq!(rocks.so_by_p(p), model.so_by_p(p), "{step}: so_by_p({p})");
            assert_eq!(rocks.subs_by_p(p), model.subs_by_p(p), "{step}: subs({p})");
            let objs = model.objs_by_p(p);
            assert_eq!(rocks.objs_by_p(p), objs, "{step}: objs({p})");
            let (n, work) = (objs.len(), objs.len() as u64 * 8);
            assert_eq!(rocks.objs_by_p_within(p, n, work), Some(objs));
            if n > 0 {
                assert_eq!(rocks.objs_by_p_within(p, n - 1, u64::MAX), None);
                assert_eq!(rocks.objs_by_p_within(p, n, work - 1), None);
            }
        }
        assert_eq!(rocks.subject_keys(), model.subject_keys(), "{step}");
        assert_eq!(rocks.object_keys(), model.object_keys(), "{step}");
        assert_eq!(rocks.iter_all(), model.iter_all(), "{step}: iter_all");
        assert_eq!(scope.take_error(), None, "{step}");
        assert_eq!(rocks.check_stats(), Ok(()), "{step}");
    }

    /// Review (adversarial): random runs of inserts and deletions — runs of
    /// up to 700 objects of one `(s, p)` and of up to 300 subjects of one
    /// `(p, o)`, whole subjects, memtable flushes — so that deleted keys lie
    /// in, before and after the scanned prefixes of every ordering and of
    /// the `stats` CF, in memtables and table files. After every step every
    /// list a query reads equals the in-memory store's, in order: a pooled
    /// scan that gives up on a deletion run (`Incomplete`) and resumes after
    /// its last key misses nothing and repeats nothing, whatever the run's
    /// position, and an iterator that gave up serves the next scan.
    #[test]
    fn pooled_scans_match_the_in_memory_store_through_random_deletion_runs() {
        let dir = Dir::new("pool_model");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let mut model = crate::store::TripleStore::new();
        let shape @ (subjects, preds, objects) = (300u32, 3u32, 1200u32);
        let mut r = Lcg(0x9e37_79b9_7f4a_7c15);
        let apply = |store: &mut RocksStore,
                     model: &mut crate::store::TripleStore,
                     t: IdTriple,
                     insert: bool| {
            if insert {
                assert_eq!(store.insert(t), model.insert(t), "insert {t:?}");
            } else {
                assert_eq!(store.remove(t), model.remove(t), "remove {t:?}");
            }
        };
        let (created0, reused0, resumed0) = store.pool_counts();
        for step in 0..36 {
            let p = 1 + r.below(u64::from(preds)) as u32;
            let what = r.below(7);
            let label = format!("step {step} ({what})");
            match what {
                // A run of objects of one (s, p): inserted, or deleted (of
                // a few subjects, so that deletions meet earlier inserts).
                0..=2 => {
                    let s = 3 * r.below(6) as u32;
                    let lo = r.below(u64::from(objects)) as u32;
                    let hi = (lo + 1 + r.below(700) as u32).min(objects);
                    for o in lo..hi {
                        apply(&mut store, &mut model, IdTriple::new(s, p, o), what != 2);
                    }
                }
                // A run of subjects of one (p, o): inserted, or deleted (of
                // a few objects).
                3 | 4 => {
                    let o = 150 * r.below(8) as u32;
                    let lo = r.below(u64::from(subjects)) as u32;
                    let hi = (lo + 1 + r.below(300) as u32).min(subjects);
                    for s in lo..hi {
                        apply(&mut store, &mut model, IdTriple::new(s, p, o), what == 3);
                    }
                }
                // A whole subject (every predicate) deleted.
                5 => {
                    let s = 3 * r.below(6) as u32;
                    for (q, o) in TripleSource::po_by_s(&model, s) {
                        apply(&mut store, &mut model, IdTriple::new(s, q, o), false);
                    }
                }
                _ => store.flush().unwrap(),
            }
            same_scans_as_the_model(&store, &model, shape, &label);
        }
        let (created, reused, resumed) = store.pool_counts();
        assert!(reused - reused0 > 1000, "iterators were reused");
        assert!(created > created0);
        assert!(
            resumed - resumed0 >= 50,
            "deletion runs made pooled scans resume: {}",
            resumed - resumed0
        );
        drop(store);
    }

    /// Review (adversarial): readers on several threads share one store
    /// (as the server's do), leasing and giving back each other's
    /// iterators; every scan answers its full list, and the pool stays
    /// within its bound.
    #[test]
    fn pooled_iterators_serve_concurrent_readers() {
        let dir = Dir::new("pool_threads");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let mut model = crate::store::TripleStore::new();
        for s in 0..40u32 {
            for o in 0..(s % 7) * 5 {
                let t = IdTriple::new(s, 1 + s % 3, 1000 + o);
                assert!(store.insert(t));
                assert!(model.insert(t));
            }
        }
        // A deletion run inside one subject's range, so some scans resume.
        for o in 0..600 {
            assert!(store.insert(IdTriple::new(41, 2, 5000 + o)));
        }
        for o in 1..599 {
            assert!(store.remove(IdTriple::new(41, 2, 5000 + o)));
        }
        assert!(model.insert(IdTriple::new(41, 2, 5000)));
        assert!(model.insert(IdTriple::new(41, 2, 5599)));
        let store = &store;
        let model = &model;
        std::thread::scope(|scope| {
            for t in 0..6u32 {
                scope.spawn(move || {
                    let read = crate::store::read_scope::ReadScope::enter();
                    for round in 0..200u32 {
                        let s = (t * 7 + round) % 42;
                        let p = 1 + round % 3;
                        let o = 1000 + round % 35;
                        assert_eq!(store.po_by_s(s), TripleSource::po_by_s(model, s));
                        assert_eq!(store.o_by_sp(s, 2), TripleSource::o_by_sp(model, s, 2));
                        assert_eq!(store.ps_by_o(o), TripleSource::ps_by_o(model, o));
                        assert_eq!(store.subs_by_p(p), TripleSource::subs_by_p(model, p));
                    }
                    assert_eq!(read.take_error(), None);
                });
            }
        });
        assert!(store.pool.lock().len() <= POOL_MAX_IDLE);
        assert!(store.pool_counts().1 > 0, "iterators were reused");
        assert!(store.pool_counts().2 > 0, "some scans resumed");
    }

    /// Review (adversarial): a damaged data block read through pooled
    /// iterators. A scan that reaches it fails with a read error (never a
    /// silently short list); the iterator that saw the error is not given
    /// back to serve the next scan, and the scans that do not reach the
    /// damaged block answer in full — the second time as the first.
    #[test]
    fn a_damaged_block_fails_pooled_scans_that_reach_it_and_no_other() {
        let dir = Dir::new("pool_corrupt");
        const P: PredId = 3;
        let (subjects, objects) = (40u32, 400u32);
        {
            let mut store =
                RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
            for s in 0..subjects {
                for o in 0..objects {
                    assert!(store.insert(IdTriple::new(100 + s, P, 100_000 + o)));
                }
            }
            store.flush().unwrap();
        }
        let sst = {
            let db = DB::open_cf(&Options::default(), &dir.0, ALL_CFS).unwrap();
            let files = db.live_files().unwrap();
            let f = files
                .iter()
                .find(|f| f.column_family_name == CF_SPO)
                .expect("an spo table file");
            dir.0.join(f.name.trim_start_matches('/'))
        };
        let mut bytes = std::fs::read(&sst).unwrap();
        let at = bytes.len() / 3;
        for b in &mut bytes[at..at + 8] {
            *b ^= 0x5A;
        }
        std::fs::write(&sst, &bytes).unwrap();

        let store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let mut failed_first = Vec::new();
        for round in 0..2 {
            let mut failed = Vec::new();
            for s in 0..subjects {
                let scope = crate::store::read_scope::ReadScope::enter();
                let got = store.o_by_sp(100 + s, P);
                let error = scope.take_error();
                // The one SPO iterator is back in the pool unless it failed.
                let spo = pooled_cf(CF_SPO).unwrap();
                let idle = store.pool.lock().iter().filter(|e| e.cf == spo).count();
                assert_eq!(idle, usize::from(error.is_none()), "round {round}, {s}");
                match error {
                    Some(_) => failed.push(s),
                    None => assert_eq!(
                        got,
                        (100_000..100_000 + objects).collect::<Vec<_>>(),
                        "round {round}: subject {s} answered short with no error"
                    ),
                }
            }
            assert!(!failed.is_empty(), "the damage was not reached");
            assert!(failed.len() < subjects as usize / 2, "{failed:?}");
            if round == 0 {
                failed_first = failed;
            } else {
                assert_eq!(failed, failed_first, "the same scans fail, and only they");
            }
        }
        drop(store);
    }

    /// The lazy walks' SPO seeks — `so_by_p` of a predicate with long
    /// object runs, `for_each_so_by_p` and `for_each_triple` — run on one
    /// pooled SPO iterator per walk (a walk leases two iterators: the
    /// `stats` keys' and that one), given back when the walk ends. A run of
    /// deleted keys longer than the skip limit inside a subject's run, in
    /// the memtable and in a table file, resumes on a bounded iterator:
    /// the walks visit exactly the lists, in their order, with no read
    /// error, also when the visitor stops early.
    #[test]
    fn lazy_walks_seek_on_one_pooled_iterator_and_resume_deletion_runs() {
        let dir = Dir::new("pool_lazy_walks");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        // P has long object runs (`so_by_p` seeks every subject); Q has
        // short ones and more than LAZY_SCAN_MIN triples (the lazy walk
        // seeks a few subjects, then reads the POS range).
        const P: PredId = 5;
        const Q: PredId = 6;
        let run = POOL_SKIP_LIMIT as u32 * 3;
        let mut model: Vec<IdTriple> = Vec::new();
        for s in 100..108u32 {
            for o in (0..20).chain(100_000..100_020) {
                assert!(store.insert(IdTriple::new(s, P, o)));
                model.push(IdTriple::new(s, P, o));
            }
        }
        for s in 200..200 + LAZY_SCAN_MIN as u32 + 500 {
            assert!(store.insert(IdTriple::new(s, Q, 7)));
            model.push(IdTriple::new(s, Q, 7));
        }
        // Deleted runs inside subject 103's P run and subject 200's Q run
        // (the first subject either walk seeks).
        for (s, p) in [(103, P), (200, Q)] {
            for o in 1000..1000 + run {
                assert!(store.insert(IdTriple::new(s, p, o)));
            }
            for o in 1000..1000 + run {
                assert!(store.remove(IdTriple::new(s, p, o)));
            }
        }
        model.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
        let pairs = |p: PredId| -> Vec<(u32, u32)> {
            model
                .iter()
                .filter(|t| t.pred == p)
                .map(|t| (t.sub, t.obj))
                .collect()
        };
        let (model_p, model_q) = (pairs(P), pairs(Q));
        let c = store.pred_counts(P);
        assert!(c.card >= SEEK_RUN * c.subjects, "P is not on the seek path");
        assert!(!store.long_object_runs(Q));
        assert!(store.pred_counts(Q).card > LAZY_SCAN_MIN);
        let spo = pooled_cf(CF_SPO).unwrap();
        let idle_spo =
            |store: &RocksStore| store.pool.lock().iter().filter(|e| e.cf == spo).count();

        for flushed in [false, true] {
            if flushed {
                store.flush().unwrap();
            }
            let scope = crate::store::read_scope::ReadScope::enter();
            // One walk, one SPO iterator (and one `stats` iterator).
            store.pool.invalidate();
            let (c0, r0, resumed0) = store.pool_counts();
            assert_eq!(store.so_by_p(P), model_p, "flushed: {flushed}");
            assert_eq!(store.pool_counts().0, c0 + 2, "flushed: {flushed}");
            assert_eq!(store.pool_counts().1, r0, "no lease per subject's run");
            assert_eq!(idle_spo(&store), 1, "the walk gave its SPO iterator back");
            assert!(
                store.pool_counts().2 > resumed0,
                "subject 103's run resumed"
            );

            for (p, want) in [(P, &model_p), (Q, &model_q)] {
                let mut got = Vec::new();
                let flow = store.for_each_so_by_p(p, &mut |s, o| {
                    got.push((s, o));
                    ControlFlow::Continue(())
                });
                assert!(flow.is_continue());
                assert_eq!(&got, want, "pred {p}, flushed: {flushed}");
                for stop in [0, 1, 19, 20, 39, 40, 41, want.len() - 1] {
                    let mut got = Vec::new();
                    let flow = store.for_each_so_by_p(p, &mut |s, o| {
                        got.push((s, o));
                        if got.len() > stop {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    });
                    assert!(flow.is_break(), "pred {p}, stop {stop}");
                    assert_eq!(
                        got,
                        want[..=stop],
                        "pred {p}, stop {stop}, flushed: {flushed}"
                    );
                }
            }
            let mut all = Vec::new();
            let flow = store.for_each_triple(&mut |t| {
                all.push(t);
                ControlFlow::Continue(())
            });
            assert!(flow.is_continue());
            assert_eq!(all, model, "flushed: {flushed}");
            assert_eq!(store.iter_all(), model);
            for stop in [0, 39, 40, 41, 330, model.len() - 1] {
                let mut got = Vec::new();
                let flow = store.for_each_triple(&mut |t| {
                    got.push(t);
                    if got.len() > stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                assert!(flow.is_break());
                assert_eq!(got, model[..=stop], "stop {stop}, flushed: {flushed}");
            }
            assert_eq!(scope.take_error(), None, "flushed: {flushed}");
            assert_eq!(store.check_stats(), Ok(()));
        }
        drop(store);
    }

    /// Early scans walk as far as the predicate's account allows and go on in
    /// the list without a seam: the list's pairs in its order wherever they
    /// turn and wherever the reader stops. Walks that end in the list are
    /// entered as lost, and after one such the next scans make no more seeks
    /// than a scan without a hint, whether or not the store has changed since;
    /// walks their readers ended are not. (That is so for a list that is too
    /// long to be kept: here there is no room for any.)
    #[test]
    fn early_scans_walk_within_the_account_of_their_predicate() {
        let dir = Dir::new("early_scans");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        const P: PredId = 5;
        const N: u32 = 6000;
        let mut triples: Vec<IdTriple> = (0..50).map(|s| IdTriple::new(s, 1, s)).collect();
        triples.extend((0..N).map(|s| IdTriple::new(s + 10, P, s * 7 % 1000)));
        store.bulk_load(triples);
        store.debug_set_list_budget(0);
        let (list, all) = (store.so_by_p(P), store.iter_all_by_pred());
        assert_eq!(list.len(), N as usize);
        let price = u64::from(N) * PAIR_READ_COST;
        let pairs = store.lists.pair_list(store.epoch(), P, u64::from(N));
        assert_eq!(pairs.due, None);
        let budget = |store: &RocksStore| store.lists.walk(store.epoch(), &pairs, 1).budget;
        // The pairs of an early scan stopped at the `stop`-th.
        let early = |store: &RocksStore, stop: usize| {
            let mut got = Vec::new();
            let reader = EarlyReader {
                after: 1,
                cancelled: &|| false,
            };
            let _ = store.for_each_so_by_p_early(P, &reader, &mut |s, o| {
                got.push((s, o));
                if got.len() == stop {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            got
        };
        let seeks = (price / WALK_SEEK_COST) as usize;
        assert!(seeks > 400, "more than a scan without a hint: {seeks}");
        // Readers that stop inside the walk: nothing is lost.
        for stop in [1, 63, 64, 65, 400, seeks] {
            assert_eq!(early(&store, stop), list[..stop], "stop {stop}");
            assert_eq!(budget(&store), price, "stop {stop}");
        }
        // Past it: the list was read as well, and no walk is made until it
        // was read a few times more.
        assert_eq!(early(&store, seeks + 1), list[..=seeks]);
        assert_eq!(budget(&store), 0);
        let mut scans = 0;
        while budget(&store) == 0 {
            assert_eq!(early(&store, usize::MAX), list);
            scans += 1;
        }
        assert!((3..=5).contains(&scans), "{scans}");
        // Every place to turn at, and stops around it.
        for spent in (0..=price).step_by(1777) {
            store.debug_set_list_budget(0);
            let walk = crate::store::list_account::Walk {
                spent,
                ..crate::store::list_account::Walk::within(spent)
            };
            store.lists.cut(store.epoch(), &pairs, &walk);
            let turn = (budget(&store) / WALK_SEEK_COST).max(lazy_seeks(u64::from(N))) as usize;
            let stop = [1, turn, turn + 1, turn + 2, N as usize][spent as usize % 5];
            assert_eq!(early(&store, stop), list[..stop], "{spent}, stop {stop}");
        }
        // The same for every triple.
        for stop in [1, 50, 51, 300, 3000, all.len()] {
            for _ in 0..3 {
                let mut got = Vec::new();
                let reader = EarlyReader {
                    after: 1,
                    cancelled: &|| false,
                };
                let flow = store.for_each_triple_early(&reader, &mut |t| {
                    got.push(t);
                    if got.len() == stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                assert!(flow.is_break());
                assert_eq!(got, all[..stop]);
            }
        }
        // The walk looks at the cancel flag also where nobody else does.
        let mut seen = 0u64;
        let reader = EarlyReader {
            after: 1,
            cancelled: &|| true,
        };
        let (flow, made, listed) =
            store.walk_then_list(P, Seeks::of(5000), reader.cancelled, &mut |_, _| {
                seen += 1;
                ControlFlow::Continue(())
            });
        assert!(flow.is_break() && !listed && made <= WALK_POLL, "{made}");
        assert!(seen <= WALK_POLL);
        // What walks have lost is not forgotten when the store changes.
        store.debug_set_list_budget(0);
        early(&store, usize::MAX);
        assert_eq!(budget(&store), 0);
        assert!(store.insert(IdTriple::new(3, P, 3)));
        assert_eq!(budget(&store), 0);
    }

    /// The subjects of a predicate that few triples have lie far apart: a
    /// walk pays for the blocks it has to read, so that it reads no more of
    /// them than the list does; not for the ones its visitor reads.
    #[test]
    fn early_scans_pay_for_the_blocks_they_read() {
        const P: PredId = 5;
        const N: u32 = 2100;
        let dir = Dir::new("early_blocks");
        let open = || {
            let tuning = RocksTuning {
                block_cache_bytes: 8 << 20,
                ..RocksTuning::rocksdb_defaults()
            };
            RocksStore::open_with(&dir.0, &tuning).unwrap()
        };
        {
            let mut store = open();
            let triples = (0..N).flat_map(|s| {
                let others = (0..60).map(move |o| IdTriple::new(s, 1, (s + o) % 5000));
                others.chain([IdTriple::new(s, P, s % 7)])
            });
            store.bulk_load(triples.collect());
            store.flush().unwrap();
        }
        let counters = PerfContext::default();
        let reads = |f: &mut dyn FnMut(&RocksStore)| {
            let store = open();
            let before = blocks_read(&counters);
            f(&store);
            blocks_read(&counters) - before
        };
        let list = reads(&mut |store| assert_eq!(store.so_by_p(P).len(), N as usize));
        let reader = EarlyReader {
            after: 1,
            cancelled: &|| false,
        };
        let early = reads(&mut |store| {
            let mut n = 0;
            let _ = store.for_each_so_by_p_early(P, &reader, &mut |_, _| {
                n += 1;
                ControlFlow::Continue(())
            });
            assert_eq!(n, N);
        });
        assert!(list > 5 && early <= 3 * list, "{early} against {list}");
        // As many seeks as the account allows, and nothing for the blocks.
        let budget = u64::from(N) * PAIR_READ_COST / WALK_SEEK_COST;
        let walk = |store: &RocksStore, seeks: Seeks, visitor_reads: bool| {
            let (_, made, listed) = store.walk_then_list(P, seeks, &|| false, &mut |s, _| {
                if visitor_reads {
                    assert!(!store.ps_by_o(s).is_empty());
                }
                ControlFlow::Continue(())
            });
            assert!(listed);
            made
        };
        let free = reads(&mut |store| assert_eq!(walk(store, Seeks::of(budget), false), budget));
        assert!(free > early, "{free} against {early}");
        reads(&mut |store| {
            // The walk's own blocks are in the cache the second time.
            walk(store, Seeks::of(budget), false);
            let before = blocks_read(&counters);
            assert_eq!(walk(store, Seeks::or_blocks(budget), true), budget);
            assert!(blocks_read(&counters) > before, "the visitor's");
        });
    }

    /// A long list is read once, and again after anything was written: by a
    /// statement, by a transaction, which reads its own writes, by its
    /// rollback, or by a write that failed. The store then answers as one that
    /// never kept a list. A short list is read each time, as is one that a
    /// failed read has cut short.
    #[test]
    fn long_lists_are_kept_until_something_is_written() {
        // Subjects of one or two objects, and few of a great many.
        const P: PredId = 5;
        const Q: PredId = 6;
        const SHORT: PredId = 7;
        let dir = Dir::new("kept_lists");
        let mut store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
        let mut model = crate::store::TripleStore::new();
        let mut triples: Vec<IdTriple> = (0..3000)
            .flat_map(|s| [(s, s % 2500), (s, 9000 + s % 2)].map(|(s, o)| IdTriple::new(s, P, o)))
            .collect();
        triples.extend((0..3000).map(|o| IdTriple::new(o % 4, Q, o)));
        triples.extend((0..2000).map(|s| IdTriple::new(s, SHORT, 1)));
        store.bulk_load(triples.clone());
        model.bulk_load(triples);

        // Whole and lazily, by the list and by its pieces.
        let ask = |store: &RocksStore, model: &crate::store::TripleStore, state: &str| {
            for p in [P, Q, SHORT] {
                let want = TripleSource::so_by_p(model, p);
                assert_eq!(store.count_so_by_p(p), want.len() as u64, "{state}, {p}");
                assert_eq!(store.so_by_p(p), want, "{state}, {p}");
                store.with_so_by_p(p, &mut |got| assert_eq!(got, want, "{state}, {p}"));
                let mut got = Vec::new();
                let _ = store.for_each_so_by_p(p, &mut |s, o| {
                    got.push((s, o));
                    ControlFlow::Continue(())
                });
                assert_eq!(got, want, "{state}, {p}");
                assert_eq!(store.objs_by_p(p), model.objs_by_p(p), "{state}, {p}");
                assert_eq!(store.subs_by_p(p), model.subs_by_p(p), "{state}, {p}");
            }
        };
        // The pairs of P and Q, the subjects and objects of P, the objects of Q.
        const LONG: u64 = 5;
        let mut read = 0;
        let mut check = |store: &RocksStore, model: &crate::store::TripleStore, state: &str| {
            assert!(!store.with_pairs_at_hand(P, &mut |_| ()), "{state}");
            for _ in 0..3 {
                ask(store, model, state);
                assert_eq!(store.kept_list_counts().read, read + LONG, "{state}");
            }
            read += LONG;
            let leased = store.pool_counts();
            let mut lent = 0;
            assert!(store.with_pairs_at_hand(P, &mut |l| lent = l.len()));
            assert_eq!(lent as u64, store.count_so_by_p(P));
            assert_eq!(store.pair_list_cost(P), Some(0));
            assert!(store.objs_by_p_within(P, usize::MAX, 4000).is_some());
            assert!(store.objs_by_p_within(P, usize::MAX, 2400).is_none());
            assert_eq!(store.pool_counts(), leased, "{state}: nothing was read");
        };
        check(&store, &model, "loaded");
        for t in [IdTriple::new(7, P, 1), IdTriple::new(1, Q, 9999)] {
            assert!(store.insert(t) && model.insert(t));
            check(&store, &model, "a triple more");
        }
        let gone = IdTriple::new(8, P, 8);
        assert!(store.remove(gone) && model.remove(gone));
        check(&store, &model, "a triple less");

        let before = model.clone();
        store.begin_journal().unwrap();
        for t in [IdTriple::new(9, P, 1), IdTriple::new(1, Q, 9998)] {
            assert!(store.insert(t) && model.insert(t));
            check(&store, &model, "written in a transaction");
        }
        store.rollback_journal().unwrap();
        check(&store, &before, "rolled back");

        store.failpoints.side_writes.store(true, Ordering::SeqCst);
        assert!(store.put_terms(&[(TermSpace::Entity, 77, "x")]).is_err());
        store.failpoints.side_writes.store(false, Ordering::SeqCst);
        ask(&store, &before, "a write failed");

        store.debug_set_list_budget(LONG as usize * 40_000);
        store.debug_fail_reads(true);
        let scope = crate::store::read_scope::ReadScope::enter();
        assert!(store.so_by_p(P).is_empty());
        assert!(scope.take_error().is_some());
        store.debug_fail_reads(false);
        ask(&store, &before, "a read failed");
        assert_eq!(scope.take_error(), None);
        assert_eq!(store.kept_list_counts().held as u64, LONG);
        // No room at all.
        store.debug_set_list_budget(0);
        ask(&store, &before, "no room");
        assert_eq!(store.kept_list_counts().held, 0);
    }

    /// The rows of a query (an ASK as one row holding its answer).
    fn sparql_rows(db: &mut crate::Database, q: &str) -> Vec<Vec<Option<String>>> {
        match db.query(q).unwrap_or_else(|e| panic!("{q}: {e}")) {
            crate::query::QueryResult::Select(rs) => rs.rows,
            crate::query::QueryResult::Ask(b) => vec![vec![Some(b.to_string())]],
            other => panic!("{q}: {other:?}"),
        }
    }

    /// Review (adversarial): SPARQL over pooled scans that resume. Long
    /// lists of one subject, of one `(p, o)` and of one object lose runs of
    /// 300–600 keys (deleted, then flushed into table files, then more
    /// deleted inside a rolled-back and a committed transaction); each
    /// query shape — nested OPTIONAL, UNION branches that leave a variable
    /// unbound, VALUES with terms the store does not hold, a literal and an
    /// IRI of the same text, predicate variables, named graphs, DISTINCT,
    /// ties under ORDER BY with LIMIT/OFFSET, ASK, EXISTS, GROUP BY —
    /// answers on RocksDB as on the in-memory store (as a multiset, in order
    /// where the order is total), and the same rows in the same order with
    /// the top-k optimizations on and off.
    #[test]
    fn sparql_over_resumed_pooled_scans_answers_as_in_memory() {
        use crate::query::TopKOptions;
        const QUERIES: &[(&str, bool)] = &[
            ("SELECT ?o WHERE { <http://ex/a> <http://ex/p> ?o }", false),
            (
                "SELECT ?s WHERE { ?s <http://ex/p> <http://ex/hub> }",
                false,
            ),
            ("SELECT ?p ?s WHERE { ?s ?p <http://ex/hub> }", false),
            (
                "SELECT ?s ?n ?x ?y WHERE { ?s <http://ex/p> <http://ex/hub> \
                 OPTIONAL { ?s <http://ex/name> ?n \
                 OPTIONAL { ?s <http://ex/r> ?x . ?x <http://ex/name> ?y } } }",
                false,
            ),
            (
                "SELECT ?o ?s ?n WHERE { { <http://ex/a> <http://ex/p> ?o } \
                 UNION { ?s <http://ex/name> ?n FILTER(STRLEN(?n) < 3) } }",
                false,
            ),
            (
                "SELECT ?o ?p WHERE { VALUES ?o { <http://ex/o1> <http://ex/o300> \
                 <http://ex/o999> <http://ex/none> \"o5\" \"o700\" } <http://ex/a> ?p ?o }",
                false,
            ),
            (
                "SELECT ?p ?o WHERE { <http://ex/a> ?p ?o \
                 FILTER(STR(?o) = \"http://ex/o5\" || STR(?o) = \"o5\" || ?o = \"o650\") }",
                false,
            ),
            (
                "SELECT ?o ?k WHERE { <http://ex/a> <http://ex/p> ?o \
                 BIND(IRI(CONCAT(STR(?o), \"x\")) AS ?k) OPTIONAL { ?k ?q ?z } }",
                false,
            ),
            (
                "SELECT ?o ?n WHERE { <http://ex/a> <http://ex/p> ?o \
                 OPTIONAL { ?o <http://ex/name> ?n } }",
                false,
            ),
            (
                "SELECT ?p ?q (COUNT(*) AS ?c) WHERE { <http://ex/a> ?p ?o . ?o ?q ?x } \
                 GROUP BY ?p ?q ORDER BY ?p ?q",
                true,
            ),
            (
                "SELECT DISTINCT ?s WHERE { ?s ?p ?o } ORDER BY ?s LIMIT 50 OFFSET 100",
                true,
            ),
            (
                "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o } ORDER BY ?o ?s LIMIT 30 OFFSET 5",
                true,
            ),
            (
                "SELECT ?o WHERE { <http://ex/a> <http://ex/p> ?o } ORDER BY DESC(?o) LIMIT 7",
                true,
            ),
            ("ASK { <http://ex/a> <http://ex/p> <http://ex/o500> }", true),
            (
                "ASK { <http://ex/a> <http://ex/p> <http://ex/o1100> }",
                true,
            ),
            (
                "ASK { ?s <http://ex/p> <http://ex/hub> . ?s <http://ex/name> \"n450\" }",
                true,
            ),
            (
                "SELECT ?s WHERE { ?s <http://ex/p> <http://ex/hub> \
                 FILTER NOT EXISTS { ?s <http://ex/name> ?n } }",
                false,
            ),
            (
                "SELECT ?s WHERE { ?s <http://ex/name> ?n \
                 FILTER EXISTS { ?s <http://ex/p> <http://ex/hub> } }",
                false,
            ),
            (
                "SELECT ?p (COUNT(*) AS ?c) WHERE { ?s ?p ?o } GROUP BY ?p ORDER BY ?p",
                true,
            ),
            (
                "SELECT ?g ?s ?o WHERE { GRAPH ?g { ?s <http://ex/p> ?o } }",
                false,
            ),
            (
                "SELECT ?s ?o WHERE { GRAPH <http://ex/g1> { ?s ?p ?o } }",
                false,
            ),
            ("SELECT ?s ?p WHERE { ?s ?p <http://ex/o640> }", false),
        ];
        fn check(rocks: &mut crate::Database, mem: &mut crate::Database, step: &str) {
            for &(q, ordered) in QUERIES {
                rocks.set_topk_options(TopKOptions::ALL);
                let on = sparql_rows(rocks, q);
                rocks.set_topk_options(TopKOptions::NONE);
                let off = sparql_rows(rocks, q);
                rocks.set_topk_options(TopKOptions::ALL);
                assert_eq!(on, off, "{step}: top-k on/off differ: {q}");
                let (mut got, mut want) = (on, sparql_rows(mem, q));
                if !ordered {
                    got.sort();
                    want.sort();
                }
                assert_eq!(got, want, "{step}: {q}");
            }
        }
        fn update(rocks: &mut crate::Database, mem: &mut crate::Database, u: &str) {
            for db in [rocks, mem] {
                db.query(u).unwrap_or_else(|e| panic!("{u}: {e}"));
            }
        }
        // `a p o_i` (one subject's long list), `a q "o_i"` (the same text as
        // a literal), `s_j p hub` (one (p, o)'s long list), names, links.
        let mut nt = String::new();
        for i in 0..1200 {
            nt.push_str(&format!("<http://ex/a> <http://ex/p> <http://ex/o{i}> .\n"));
            if i % 3 == 0 {
                nt.push_str(&format!("<http://ex/a> <http://ex/q> \"o{i}\" .\n"));
            }
            if i % 4 == 0 {
                nt.push_str(&format!("<http://ex/o{i}> <http://ex/name> \"o{i}\" .\n"));
            }
        }
        for j in 0..900 {
            nt.push_str(&format!(
                "<http://ex/s{j}> <http://ex/p> <http://ex/hub> .\n"
            ));
            if j % 5 != 0 {
                nt.push_str(&format!("<http://ex/s{j}> <http://ex/name> \"n{j}\" .\n"));
            }
            if j % 2 == 0 {
                nt.push_str(&format!(
                    "<http://ex/s{j}> <http://ex/r> <http://ex/s{}> .\n",
                    j + 1
                ));
            }
            nt.push_str(&format!(
                "<http://ex/s{j}> <http://ex/p> <http://ex/o640> .\n"
            ));
        }
        let dir = Dir::new("pool_sparql");
        let mut rocks = crate::Database::build_rocksdb_from_str("rocks", &dir.0, &nt).unwrap();
        let mut mem = crate::Database::build_from_str("mem", &nt).unwrap();
        update(
            &mut rocks,
            &mut mem,
            "INSERT DATA { GRAPH <http://ex/g1> { <http://ex/a> <http://ex/p> <http://ex/o3> . \
             <http://ex/s1> <http://ex/p> <http://ex/hub> } }",
        );
        check(&mut rocks, &mut mem, "loaded");
        let resumed0 = rocks.backend().as_rocks().unwrap().pool_counts().2;

        let del = |range: std::ops::Range<u32>, f: &dyn Fn(u32) -> String| -> String {
            let body: Vec<String> = range.map(f).collect();
            format!("DELETE DATA {{ {} }}", body.join(" "))
        };
        // Runs inside the scanned ranges (o_i, s_j and o640's subjects).
        let a_p = |i: u32| format!("<http://ex/a> <http://ex/p> <http://ex/o{i}> .");
        let hub = |j: u32| format!("<http://ex/s{j}> <http://ex/p> <http://ex/hub> .");
        let o640 = |j: u32| format!("<http://ex/s{j}> <http://ex/p> <http://ex/o640> .");
        update(&mut rocks, &mut mem, &del(200..800, &a_p));
        update(&mut rocks, &mut mem, &del(100..500, &hub));
        update(&mut rocks, &mut mem, &del(300..700, &o640));
        check(&mut rocks, &mut mem, "deleted (memtable)");
        let resumed1 = rocks.backend().as_rocks().unwrap().pool_counts().2;
        assert!(resumed1 > resumed0, "no pooled scan resumed");
        rocks.checkpoint().unwrap();
        check(&mut rocks, &mut mem, "deleted (table files)");

        // More runs inside transactions: rolled back, then committed.
        for commit in [false, true] {
            for db in [&mut rocks, &mut mem] {
                db.begin().unwrap();
            }
            update(&mut rocks, &mut mem, &del(850..1150, &a_p));
            update(&mut rocks, &mut mem, &del(520..880, &hub));
            check(
                &mut rocks,
                &mut mem,
                &format!("in a transaction ({commit})"),
            );
            for db in [&mut rocks, &mut mem] {
                if commit {
                    db.commit().unwrap();
                } else {
                    db.rollback().unwrap();
                }
            }
            check(
                &mut rocks,
                &mut mem,
                &format!("after the transaction ({commit})"),
            );
        }
        rocks.checkpoint().unwrap();
        check(&mut rocks, &mut mem, "flushed again");
        let resumed2 = rocks.backend().as_rocks().unwrap().pool_counts().2;
        assert!(
            resumed2 > resumed1,
            "no pooled scan resumed after the flushes"
        );
        drop(rocks);
    }

    /// Damaged `c|p` counters (well-formed values that are wrong) make
    /// `iter_all` read and sort the keys instead: never a huge allocation
    /// (an abort) or a wrapped sum (an out-of-bounds panic).
    #[test]
    fn damaged_card_counters_do_not_size_iter_all() {
        let dir = Dir::new("iterall_card");
        let triples: Vec<IdTriple> = (0..10u32)
            .flat_map(|i| [IdTriple::new(i, 1, 50 + i), IdTriple::new(i, 2, 70 + i)])
            .collect();
        let mut want = triples.clone();
        want.sort_unstable_by_key(|t| (t.pred, t.sub, t.obj));
        {
            let mut store =
                RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
            for t in &triples {
                assert!(store.insert(*t));
            }
            assert_eq!(TripleSource::iter_all(&store), want);
        }
        for bad in [1000u64, 0x0000_4000_0000_0000, u64::MAX - 5, u64::MAX] {
            {
                let store =
                    RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
                store
                    .db
                    .put_cf(store.cf(CF_STATS), tag1(T_CARD, 1), bad.to_be_bytes())
                    .unwrap();
                store
                    .db
                    .put_cf(store.cf(CF_STATS), tag1(T_CARD, 2), bad.to_be_bytes())
                    .unwrap();
            }
            let store = RocksStore::open_with(&dir.0, &RocksTuning::rocksdb_defaults()).unwrap();
            assert_eq!(store.pred_counts(1).card, bad);
            let scope = crate::store::read_scope::ReadScope::enter();
            assert_eq!(TripleSource::iter_all(&store), want, "c|p = {bad:#x}");
            // The other counter-sized lists are only hints too.
            assert_eq!(TripleSource::so_by_p(&store, 1).len(), 10, "c|p = {bad:#x}");
            assert_eq!(scope.take_error(), None);
        }
    }
}
