//! Database persistence: the three on-disk layouts, the auto-detecting
//! [`Database::open`], write-through to persistent backends, and file-level
//! backup / restore.
//!
//! ## Layouts ([`StorageKind`])
//!
//! | kind | marker in the directory | what is stored where |
//! |------|-------------------------|----------------------|
//! | [`StorageKind::RocksDb`] | `rocksdb/` | everything — triples, statistics, the dictionary (`dict` CF), named graphs (`gspo` CF) and the name (`meta` CF) — inside one RocksDB instance |
//! | [`StorageKind::Disk`] | `kvstore.kv` | triples, dictionary and named graphs in the paged B+ tree file (WAL-protected); `vstree.kv` beside it is the out-of-core VS-tree |
//! | [`StorageKind::Snapshot`] | `meta.bin` | bincode snapshot: `dict.bin`, `store.bin`, `named.bin`, `vstree.bin`, `meta.bin` |
//!
//! Detection precedence is exactly the table order: `rocksdb/` wins over
//! `kvstore.kv`, which wins over a snapshot. Saving a database into a directory
//! makes that directory hold *only* the saved layout (artifacts of another
//! layout are removed), so a directory is never ambiguous after a save.
//!
//! ### Legacy shadow snapshots next to `kvstore.kv`
//!
//! Builds before this module existed loaded an on-disk database into memory and
//! `save()`d it as a bincode snapshot *next to* the untouched `kvstore.kv`, while
//! every later open re-read `kvstore.kv` — so updates looked applied but were
//! never visible again. `kvstore.kv` stays authoritative. When such a "shadow"
//! `store.bin` is found beside it and is at least as new as `kvstore.kv`, its
//! content is the last state the user saw, so it is **reconciled into
//! `kvstore.kv`** (the triple/quad difference is applied) on open; an older
//! shadow is ignored. Either way the shadow files are then renamed to
//! `<file>.legacy` so the decision is made once and the data is never deleted.
//! The reconcile patches `kvstore.kv` in place in several page commits; the
//! decision to apply a shadow is recorded first (`SHADOW.apply`, bound to
//! that store file), so an open after a crash part-way finishes it instead
//! of comparing mtimes the partial commits changed.
//!
//! ## On-disk databases: Stream and Materialize mode, commit points
//!
//! An on-disk database opens in one of two modes ([`DiskQueryMode`], chosen by
//! the [`OpenOptions`] of [`Database::open_with`]); both read and write the
//! same version-1 `kvstore.kv`, so a directory can be opened in either, in
//! turn:
//!
//! * **Stream** — queries evaluate straight off the B+ trees: the default
//!   graph is a [`Backend::Disk`] ([`DiskTriples`]) and the dictionary an
//!   out-of-core [`DiskDict`] on the same pager (one id space). Open reads
//!   nothing proportional to the data except the named graphs (kept in
//!   memory, D11) and the O(P) predicate statistics; `vstree.kv` is used while
//!   it is fresh and never rebuilt at open unless
//!   [`vstree_on_open`](OpenOptions::vstree_on_open). Writes go by id: a new
//!   term is interned through the shared pager first (an orphan if its triple
//!   never comes), the triple through [`DiskTriples`] — inside a transaction
//!   into its overlay, so **no triple reaches the pager before commit** —
//!   and named-graph quads through `DiskTriples::named_op`.
//! * **Materialize** — the pre-Phase-6 path: an in-memory working set
//!   (dictionary, default and named graphs, as a [`Backend::Memory`]) for
//!   query evaluation, and every mutation written through to the
//!   [`DiskStore`] by *dictionary key*, so the working set's ids never have to
//!   line up with the store's. Inside a transaction the mutations are queued
//!   and only reach the store at [`Database::commit`] (a rollback discards
//!   them).
//!
//! The store's dirty pages are committed to `kvstore.kv` (through its WAL) at
//! every **commit point**: the end of each auto-commit SPARQL UPDATE,
//! `commit()`, `save()`/[`checkpoint`](Database::checkpoint), and — best
//! effort — when the database is dropped. If a write ever fails, memory and the
//! store may have diverged (Stream: the store is *broken*, refusing reads and
//! writes until reopened), so every later commit point reports the failure
//! instead of claiming durability. (Each pager commit is atomic; a transaction
//! whose dirty pages overflow the page cache is committed in several such
//! batches, so it is durable but not crash-atomic as a whole — see
//! `DiskStore::insert_ids` and plan item D12.)
//!
//! A RocksDB database evaluates directly over RocksDB. New dictionary terms are
//! written to the `dict` CF before the first triple that uses them (also those
//! a reasoner interns), named-graph quads go to the `gspo` CF *before* the
//! in-memory named graph changes, and the RocksDB WAL is fsynced at each commit
//! point. Write errors never panic: they are recorded and returned by the next
//! commit point, and a write that failed is not applied in memory either (a
//! failed term write forgets the freshly interned terms again), so a retry
//! persists it. Inside a transaction every RocksDB write carries an undo record
//! in the same atomic batch (see [`crate::backend::rocks`]): `commit()` deletes
//! the journal, `rollback()` replays it, and an open after a crash replays it —
//! so no uncommitted write survives a crash.
//!
//! ## Directory replacement
//!
//! A `rocksdb/` directory that a save or restore replaces is renamed out of the
//! way before it is deleted, so a crash mid-deletion never leaves a partial
//! store that layout detection would prefer over the newly committed layout.
//! [`Database::restore_into`] stages and validates the copy beside the target
//! and swaps it in as a whole directory. Builds never write over the
//! database they replace: the bulk builds and the incremental disk build
//! stage the new files in `.bulk-tmp/` and install them crash-safely
//! ([`crate::bulk::commit`]); the incremental RocksDB build writes
//! `rocksdb.tmp/` and swaps it in. A dropped database directory is renamed
//! aside (`<dir>.drop-old`) durably before it is deleted
//! ([`Database::drop_dir`]). A backup copy removes the destination's
//! VS-tree and write-ahead logs durably before the new store lands, and
//! copies `meta.bin` last.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use super::dirlock::{DirLock, SideLock};
use super::fsutil::{self, SnapshotWriter};
use super::load_threads::{worth_sharing, LoadThreads, Part};
use super::open_options::{default_open_options, DiskQueryMode, OpenOptions};
use super::{
    build_vstree, disk_vstree_entries, memory_vstree_entries, Database, Meta, BACKUP_OFFSET_FILE,
    DICT_FILE, DISK_CACHE_PAGES, KV_FILE, META_FILE, NAMED_FILE, REDO_LOG_FILE, ROCKS_SUBDIR,
    STORE_FILE, UPDATE_LOG_FILE, VSTREE_FILE, VSTREE_KV_FILE,
};
use crate::dict::{Dictionary, Space};
use crate::error::{GStoreError, Result};
use crate::kvstore::{DiskDict, DiskStore, DiskTriples};
use crate::model::id::is_literal_id;
use crate::model::{IdTriple, Term, Triple};
use crate::parser::import;
use crate::signature::VsTree;
use crate::store::read_scope::ReadScope;
use crate::store::{Backend, MutableStore, TripleSource, TripleStore};

/// The members of a bincode snapshot, in the order they are staged (`meta.bin`
/// last: it is the file layout detection keys on).
const SNAPSHOT_FILES: &[&str] = &[DICT_FILE, STORE_FILE, NAMED_FILE, VSTREE_FILE, META_FILE];

/// Suffix legacy shadow-snapshot files are renamed to (see the module docs).
const LEGACY_SUFFIX: &str = ".legacy";

/// The marker a legacy-shadow reconcile writes before it changes
/// `kvstore.kv` (see [`reconcile_legacy_shadow`]): the decision to apply the
/// shadow, bound to the store file it was taken for.
const SHADOW_APPLY_FILE: &str = "SHADOW.apply";

/// Test hook of the reconcile crash test: with this environment variable
/// set to `n`, a legacy-shadow reconcile commits after its first `n`
/// changes and parks for good (see [`fsutil::park_for_crash_test`]).
const SHADOW_PARK_ENV: &str = "GSTORE_SHADOW_PARK";

/// The lock file beside a database directory that a restore creating the
/// database holds ([`Database::lock_restore_target`]).
const RESTORE_LOCK_SUFFIX: &str = ".restore-lock";
/// The reclamation candidates [`Database::drain_rocks_pending`] checks and
/// frees per batch.
#[cfg(feature = "rocksdb")]
const PENDING_BATCH: usize = 65_536;

/// Bytes of snapshot members, without the largest, from which they are decoded
/// on threads beside it: some 0.2 s of work. A shorter open would gain little,
/// and lose on a busy machine, where a new thread waits for a core.
pub(super) const SIDE_BY_SIDE_FROM: u64 = 64 << 20;

/// Steps ([`Database::load_disk_materialize`]) of the parts of a Materialize-mode
/// open, without the longest, from which they are read on threads beside it: some
/// 0.1 s of work.
pub(super) const MATERIALIZE_SIDE_BY_SIDE_FROM: u64 = 1_000_000;

/// What a restore holds from before it stages a backup until the staged copy
/// is installed ([`Database::lock_restore_target`]): the target directory's
/// lock, and — for a restore that creates the database — the lock file
/// beside it. Released when dropped.
#[derive(Debug)]
pub(crate) struct RestoreLock {
    _dir: Option<DirLock>,
    _side: Option<SideLock>,
}

/// Which persistent layout a database directory holds.
///
/// | kind | marker in the directory | what is stored where |
/// |------|-------------------------|----------------------|
/// | [`RocksDb`](Self::RocksDb) | `rocksdb/` | everything (triples, statistics, dictionary, named graphs, name) in one RocksDB instance |
/// | [`Disk`](Self::Disk) | `kvstore.kv` | triples, dictionary and named graphs in the WAL-protected B+ tree file; `vstree.kv` is the out-of-core VS-tree |
/// | [`Snapshot`](Self::Snapshot) | `meta.bin` | bincode snapshot: `dict.bin`, `store.bin`, `named.bin`, `vstree.bin`, `meta.bin` |
///
/// [`Database::open`] detects the layout with exactly this precedence
/// (`rocksdb/` over `kvstore.kv` over a snapshot). Saving a database into a
/// directory leaves only the saved layout there.
///
/// **Commit points.** On-disk and RocksDB databases persist every committed
/// update to their own directory: each auto-commit SPARQL UPDATE,
/// [`Database::commit`], [`Database::sync`], [`Database::save`] /
/// [`Database::checkpoint`], and (best effort) dropping the database make the
/// updates applied so far durable; a persistence failure is reported by the
/// next commit point. An on-disk database evaluates queries either straight
/// off its B+ trees (Stream mode) or over an in-memory working set loaded at
/// open (Materialize mode; see [`DiskQueryMode`]); either way a transaction's
/// triples reach the store only at `commit`. A RocksDB transaction writes
/// through but is journaled, so a crash before `commit` undoes it on the next
/// open.
///
/// **Legacy shadow snapshots.** Builds before this layout handling `save()`d an
/// updated on-disk database as a bincode snapshot next to the untouched
/// `kvstore.kv`. `kvstore.kv` stays authoritative; a shadow `store.bin` at least
/// as new as it is reconciled into it on open (it holds the updates that build
/// reported as applied), an older one is ignored, and either way the shadow
/// files are renamed to `*.legacy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    /// A bincode snapshot (`meta.bin`, `dict.bin`, `store.bin`, …), loaded fully
    /// into memory and persisted only by [`Database::save`].
    Snapshot,
    /// The on-disk B+ tree KVstore (`kvstore.kv`), updated by write-through.
    Disk,
    /// A RocksDB store (`rocksdb/`); opening one needs the `rocksdb` feature.
    RocksDb,
}

impl fmt::Display for StorageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StorageKind::Snapshot => "in-memory snapshot",
            StorageKind::Disk => "on-disk B+ tree",
            StorageKind::RocksDb => "RocksDB",
        })
    }
}

/// `<path>.wal`, the pager write-ahead log beside a paged file (the rule
/// lives in [`Pager::wal_path`](crate::kvstore::Pager::wal_path) only,
/// review disk#9).
pub(crate) fn wal_of(path: &Path) -> PathBuf {
    crate::kvstore::Pager::wal_path(path)
}

// ---- disk write-through sink --------------------------------------------------

/// One mutation, in dictionary-key form, destined for the on-disk store.
#[derive(Debug, Clone)]
pub(super) enum DiskOp {
    /// Insert or delete a triple (or a quad).
    Quad {
        insert: bool,
        /// Named graph IRI key (`None` ⇒ default graph).
        graph: Option<String>,
        s: String,
        p: String,
        o: String,
        o_is_literal: bool,
    },
    /// Free the id of a term the working set reclaimed (R4; a store without
    /// the `FREE_IDS` feature keeps the term).
    Free { space: Space, key: String },
}

impl DiskOp {
    /// Resolve an id-level mutation against the working-set dictionary.
    fn resolve(
        dict: &Dictionary,
        insert: bool,
        graph: Option<u32>,
        id: IdTriple,
    ) -> Option<DiskOp> {
        let graph = match graph {
            Some(g) => Some(dict.term(g)?.into_string()),
            None => None,
        };
        Some(DiskOp::Quad {
            insert,
            graph,
            s: dict.term(id.sub)?.into_string(),
            p: dict.pred(id.pred)?.into_string(),
            o: dict.term(id.obj)?.into_string(),
            o_is_literal: is_literal_id(id.obj),
        })
    }
}

/// Write-through state of an on-disk (`kvstore.kv`) database.
pub(super) struct DiskSink {
    pub(super) store: DiskStore,
    /// Mutations of the open transaction, applied at commit.
    pending: Vec<DiskOp>,
    /// Set once a write-through or a commit (flush) failed: the store may no
    /// longer match the working set — or its pager is failed, half-applied
    /// until a reopen replays its write-ahead log — so every later commit
    /// point fails and nothing is flushed again (not on drop either).
    broken: Option<String>,
    /// Whether mutations reached `store` since its last flush.
    dirty: bool,
    /// Mutations applied (or, once broken, skipped) since the last successful
    /// flush: what reopening without a commit point drops.
    unflushed: u64,
}

impl fmt::Debug for DiskSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskSink")
            .field("triples", &self.store.triple_count())
            .field("quads", &self.store.quad_count())
            .field("pending", &self.pending.len())
            .field("dirty", &self.dirty)
            .field("broken", &self.broken)
            .field("unflushed", &self.unflushed)
            .finish()
    }
}

impl DiskSink {
    fn new(store: DiskStore) -> DiskSink {
        DiskSink {
            store,
            pending: Vec::new(),
            broken: None,
            dirty: false,
            unflushed: 0,
        }
    }

    /// Why the sink is broken, with how many mutations since its last
    /// successful commit point did not reach the file (see
    /// [`Database::storage_failure`]).
    fn failure(&self) -> Option<String> {
        self.broken.as_ref().map(|e| {
            format!(
                "{e}; {} change(s) since the last successful commit point are not durable",
                self.unflushed
            )
        })
    }

    fn fail(&mut self, msg: impl Into<String>) {
        if self.broken.is_none() {
            self.broken = Some(msg.into());
        }
    }

    fn apply(&mut self, op: &DiskOp) {
        self.unflushed += 1;
        if self.broken.is_some() {
            return;
        }
        self.dirty = true;
        let res = match op {
            DiskOp::Quad {
                insert,
                graph,
                s,
                p,
                o,
                o_is_literal: lit,
            } => match (graph, insert) {
                (None, true) => self.store.insert_keys(s, p, o, *lit),
                (None, false) => self.store.delete_keys(s, p, o, *lit),
                (Some(g), true) => self.store.insert_quad_keys(g, s, p, o, *lit),
                (Some(g), false) => self.store.delete_quad_keys(g, s, p, o, *lit),
            },
            DiskOp::Free { space, key } => self.store.free_key(*space, key),
        };
        match res {
            Ok(_) => {}
            Err(GStoreError::StorageFailed(why)) => self.fail(why),
            Err(e) => self.fail(e.to_string()),
        }
    }

    /// Apply `op` now (auto-commit) or queue it for the transaction's commit.
    fn record(&mut self, op: DiskOp, in_txn: bool) {
        if in_txn {
            self.pending.push(op);
        } else {
            self.apply(&op);
        }
    }

    fn commit_pending(&mut self) {
        for op in std::mem::take(&mut self.pending) {
            self.apply(&op);
        }
    }

    fn discard_pending(&mut self) {
        self.pending.clear();
    }

    /// Commit the store's dirty pages to `kvstore.kv` (WAL-protected). A
    /// failure breaks the sink: the pages may be half-applied (the pager is
    /// then failed and only a reopen, replaying its log, repairs the file),
    /// and a retry must never commit them again on top.
    fn flush(&mut self) -> Result<()> {
        if let Some(e) = &self.broken {
            return Err(GStoreError::StorageFailed(format!(
                "an update could not be written to the on-disk store ({e}); its contents may \
                 no longer match this session, so nothing more is committed"
            )));
        }
        if self.dirty {
            if let Err(e) = self.store.flush() {
                self.fail(match &e {
                    GStoreError::StorageFailed(why) => why.clone(),
                    other => other.to_string(),
                });
                return Err(e);
            }
            self.dirty = false;
        }
        self.unflushed = 0;
        Ok(())
    }
}

/// The write-through sink behind `disk`, exclusively (no locking needed). A
/// lock poisoned by a panic in the middle of a store operation leaves the
/// sink broken: the store may no longer match the working set.
fn sink_mut(disk: &mut Mutex<Option<DiskSink>>) -> &mut Option<DiskSink> {
    let poisoned = disk.is_poisoned();
    disk.clear_poison();
    let sink = disk.get_mut().unwrap_or_else(|e| e.into_inner());
    if poisoned {
        if let Some(s) = sink.as_mut() {
            s.fail("a panic interrupted an operation on the on-disk store");
        }
    }
    sink
}

impl Drop for DiskSink {
    /// Best-effort: commit mutations applied since the last commit point, so a
    /// tool that inserts through the API and exits without `save()` loses
    /// nothing. Queued (uncommitted-transaction) mutations are dropped. A
    /// broken sink commits nothing: the file keeps its last committed state
    /// (or the batch its write-ahead log holds, replayed by the next open).
    fn drop(&mut self) {
        if self.broken.is_none() && self.dirty {
            let _ = self.store.flush();
        }
    }
}

/// `(s, p, o, o_is_literal)` in dictionary-key form.
type KeyTriple = (String, String, String, bool);
/// `(graph, s, p, o, o_is_literal)` in dictionary-key form.
type KeyQuad = (String, String, String, String, bool);

fn key_triple(dict: &Dictionary, t: IdTriple) -> Option<KeyTriple> {
    Some((
        dict.term(t.sub)?.into_string(),
        dict.pred(t.pred)?.into_string(),
        dict.term(t.obj)?.into_string(),
        is_literal_id(t.obj),
    ))
}

/// Remove the artifacts of every layout other than `keep` from `dir`.
pub(crate) fn remove_other_layouts(dir: &Path, keep: StorageKind) -> Result<()> {
    // A legacy-shadow reconcile's marker (see `reconcile_legacy_shadow`)
    // concerns the store and the snapshot of the layouts being replaced.
    fsutil::remove_file_if_exists(&dir.join(SHADOW_APPLY_FILE))?;
    if keep != StorageKind::Snapshot {
        // The commit record first (it would roll leftover temp files
        // forward), then `store.bin` (the file a legacy-shadow reconcile is
        // triggered by), then the rest.
        fsutil::remove_file_if_exists(&dir.join(fsutil::SNAPSHOT_COMMIT_FILE))?;
        for name in std::iter::once(STORE_FILE)
            .chain(SNAPSHOT_FILES.iter().copied().filter(|n| *n != STORE_FILE))
        {
            let path = dir.join(name);
            fsutil::remove_file_if_exists(&path)?;
            fsutil::remove_file_if_exists(&fsutil::tmp_path(&path))?;
        }
    }
    if keep != StorageKind::Disk {
        let kv = dir.join(KV_FILE);
        if kv.exists() || wal_of(&kv).exists() {
            // The out-of-core VS-tree file belongs to the disk layout; leave a
            // `vstree.kv` alone otherwise (it may be a memory database's
            // opted-in streaming index). Each file before its WAL: a crash
            // between the two leaves a log beside no store (removed by the
            // next build or save here), never a store whose committed log
            // is gone — a torn file a legacy-shadow reconcile would patch.
            for path in [kv, dir.join(VSTREE_KV_FILE)] {
                fsutil::remove_file_if_exists(&path)?;
                fsutil::remove_file_if_exists(&wal_of(&path))?;
            }
        }
    }
    if keep != StorageKind::RocksDb {
        // Crash-safe: `rocksdb/` takes precedence in layout detection, so it is
        // renamed out of the way (durably) before it is deleted — a half-deleted
        // store must never shadow the layout that was just committed.
        fsutil::discard_dir(&dir.join(ROCKS_SUBDIR))?;
    }
    fsutil::sync_dir(dir)
}

/// Build the out-of-core VS-tree file at `path` from `entries`, atomically:
/// built under a temp name, then renamed over `path` (after removing any stale
/// WAL that would otherwise replay into the new file), then reopened.
pub(super) fn write_vstree_kv(
    path: &Path,
    entries: Vec<(u32, crate::signature::Signature)>,
) -> Result<VsTree> {
    let tmp = fsutil::tmp_path(path);
    fsutil::remove_file_if_exists(&wal_of(&tmp))?;
    fsutil::remove_file_if_exists(&tmp)?;
    drop(VsTree::build_disk(&tmp, entries)?);
    fsutil::remove_file_if_exists(&wal_of(path))?;
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        fsutil::sync_dir(if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        })?;
    }
    VsTree::open_disk(path)
}

/// The modification time of `path`, if available.
fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Database {
    // ---- layout detection + the auto-detecting opener ----------------------

    /// Which persistent layout directory `dir` holds, if any (precedence:
    /// RocksDB, then on-disk KVstore, then bincode snapshot — see the
    /// [`StorageKind`]). Works with or without the `rocksdb` feature.
    pub fn storage_kind<P: AsRef<Path>>(dir: P) -> Option<StorageKind> {
        let dir = dir.as_ref();
        if fsutil::dir_or_staged_exists(&dir.join(ROCKS_SUBDIR)) {
            Some(StorageKind::RocksDb)
        } else if dir.join(KV_FILE).is_file() {
            Some(StorageKind::Disk)
        } else if dir.join(META_FILE).is_file() || dir.join(fsutil::SNAPSHOT_COMMIT_FILE).is_file()
        {
            Some(StorageKind::Snapshot)
        } else {
            None
        }
    }

    /// Open the database in directory `dir`, whatever its layout: a bincode
    /// snapshot, an on-disk KVstore (`kvstore.kv`), or a RocksDB store
    /// (`rocksdb/`, which needs the `rocksdb` feature — without it this returns
    /// a clear error rather than misreading the directory). The returned
    /// database remembers `dir` as its [`home`](Self::home): for the persistent
    /// layouts every committed update is written back there. Uses the
    /// process's [`default_open_options`] (an
    /// on-disk database opens in their [`DiskQueryMode`]); see
    /// [`open_with`](Self::open_with).
    pub fn open<P: AsRef<Path>>(dir: P) -> Result<Database> {
        Database::open_with(dir, &default_open_options())
    }

    /// [`open`](Self::open) with explicit [`OpenOptions`] (contract C7): the
    /// disk query mode and page cache of an on-disk database, its dictionary
    /// cache budget in Stream mode, and whether a missing or stale VS-tree is
    /// built at open. Taken as given: neither the installed defaults nor the
    /// environment change them.
    pub fn open_with<P: AsRef<Path>>(dir: P, options: &OpenOptions) -> Result<Database> {
        let dir = dir.as_ref();
        Database::recover_restore(dir)?;
        if !dir.is_dir() {
            return Err(GStoreError::Database(format!(
                "database directory '{}' does not exist",
                dir.display()
            )));
        }
        // Every layout is locked against other processes before anything is
        // read (see `dirlock`), and before a store swap an interrupted
        // install left is finished: its names are also those of an install
        // in progress in another process (a bulk build holds the lock), whose
        // `rocksdb.new` the repair would delete. A RocksDB store also takes
        // its own `rocksdb/LOCK` when it opens.
        let rocks = dir.join(ROCKS_SUBDIR);
        let lock =
            if Database::storage_kind(dir).is_some() || fsutil::STORE_SWAP.in_progress(&rocks) {
                Some(super::dirlock::DirLock::acquire(dir)?)
            } else {
                None
            };
        fsutil::recover_dir_swap(&rocks)?;
        let mut db = match Database::storage_kind(dir) {
            Some(StorageKind::RocksDb) => Database::open_rocks_layout(dir, options),
            Some(StorageKind::Disk) => Database::load_disk_with(dir, options),
            Some(StorageKind::Snapshot) => Database::load_snapshot(dir),
            None => Err(GStoreError::Database(format!(
                "'{}' does not contain a gStore database (no meta.bin snapshot, \
                 kvstore.kv or rocksdb/ store)",
                dir.display()
            ))),
        }?;
        db.dir_lock = lock;
        Ok(db)
    }

    /// Hold the inter-process lock of directory `dir` (see
    /// [`dirlock`](super::dirlock)) for as long as this database lives — for a
    /// database built in memory and saved into `dir` that is now served from
    /// there ([`open`](Self::open) takes the lock itself). A no-op when the
    /// database already holds `dir`'s lock; a lock on another directory is
    /// released. Fails when another process holds `dir`.
    pub fn hold_dir_lock<P: AsRef<Path>>(&mut self, dir: P) -> Result<()> {
        let dir = dir.as_ref();
        // The file `<dir>/LOCK` names now, not the path the lock was taken
        // under: a directory moved away is not `dir` any more (review db#10).
        if self.dir_lock.as_ref().is_some_and(|held| held.holds(dir)) {
            return Ok(());
        }
        self.dir_lock = Some(super::dirlock::DirLock::acquire(dir)?);
        Ok(())
    }

    /// Whether this database holds a directory's inter-process lock (opened
    /// with [`open`](Self::open), or after [`hold_dir_lock`](Self::hold_dir_lock)).
    pub fn holds_dir_lock(&self) -> bool {
        self.dir_lock.is_some()
    }

    /// Load a database from directory `dir`. Equivalent to [`open`](Self::open):
    /// any layout is accepted.
    pub fn load<P: AsRef<Path>>(dir: P) -> Result<Database> {
        Database::open(dir)
    }

    #[cfg(feature = "rocksdb")]
    fn open_rocks_layout(dir: &Path, options: &OpenOptions) -> Result<Database> {
        Database::open_rocksdb_with(dir, options)
    }

    #[cfg(not(feature = "rocksdb"))]
    fn open_rocks_layout(dir: &Path, _options: &OpenOptions) -> Result<Database> {
        Err(GStoreError::Database(format!(
            "'{}' is a RocksDB-backed database, but this build of gstore was compiled \
             without the `rocksdb` feature; rebuild with `--features rocksdb` to open it",
            dir.display()
        )))
    }

    /// The directory this database was opened from or built into, if any. For
    /// the persistent layouts (on-disk, RocksDB) this is where every committed
    /// update is written; [`checkpoint`](Self::checkpoint) saves there.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// The layout this live database persists as.
    pub fn storage(&self) -> StorageKind {
        if self.is_disk_backed() {
            return StorageKind::Disk;
        }
        #[cfg(feature = "rocksdb")]
        if self.store.as_rocks().is_some() {
            return StorageKind::RocksDb;
        }
        StorageKind::Snapshot
    }

    /// How this on-disk database answers queries — [`DiskQueryMode::Stream`]
    /// (off the B+ trees) or [`DiskQueryMode::Materialize`] (an in-memory
    /// working set) — or `None` for the other layouts.
    pub fn disk_query_mode(&self) -> Option<DiskQueryMode> {
        if self.store.as_disk().is_some() {
            Some(DiskQueryMode::Stream)
        } else if self.has_disk_sink() {
            Some(DiskQueryMode::Materialize)
        } else {
            None
        }
    }

    /// Persist the database to its own [`home`](Self::home) directory: commits
    /// the write-through of an on-disk / RocksDB database, or re-saves the
    /// snapshot of an in-memory one. Errors if the database has no home (it was
    /// built in memory and never opened from a directory) or if an earlier
    /// update could not be persisted.
    ///
    /// For a RocksDB database it also flushes the memtables to table files
    /// (a [`save`](Self::save) at home only syncs the WAL): no more durable,
    /// but the next open has no log to replay.
    pub fn checkpoint(&self) -> Result<()> {
        let Some(home) = self.home.clone() else {
            return Err(GStoreError::Database(format!(
                "database '{}' has no home directory to checkpoint to; use save(dir)",
                self.name
            )));
        };
        let _persist = self.persist_guard();
        self.save_locked(&home)?;
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            rocks.flush()?;
        }
        Ok(())
    }

    /// A commit point without a full save: make every mutation applied so far
    /// durable on a persistent layout (commit the on-disk store's dirty pages
    /// through its WAL; fsync RocksDB's WAL) and report any persistence failure
    /// recorded since the previous commit point. Auto-commit SPARQL UPDATEs and
    /// [`commit`](Self::commit) already do this; call it after mutating through
    /// the direct API ([`insert_triple`](Self::insert_triple), …). A no-op for an
    /// in-memory database — persist that with [`save`](Self::save) — except
    /// for its redo and update logs: what they are still owed is appended
    /// and they are `fdatasync`ed (see
    /// [`enable_redo_log`](Self::enable_redo_log)).
    pub fn sync(&self) -> Result<()> {
        let _persist = self.persist_guard();
        self.commit_point()?;
        self.sync_logs()
    }

    /// Detach this database from its on-disk storage, returning a purely
    /// in-memory database with the same content (pending write-through is
    /// committed first). Later updates and saves no longer touch the original
    /// directory. The reasoning rules it kept there (and their ledgers) are
    /// read into memory with it (unless they live in a directory set with
    /// [`set_reason_db_dir`](Self::set_reason_db_dir), which is kept), so
    /// they stay manageable and [`backup`](Self::backup) carries them.
    pub fn into_memory(mut self) -> Result<Database> {
        if self.store.as_disk().is_some() && self.txn.is_some() {
            return Err(GStoreError::Database(
                "into_memory: commit or roll back the open transaction first (a Stream-mode \
                 transaction lives in the on-disk store's overlay)"
                    .into(),
            ));
        }
        self.commit_point()?;
        if self.reason_home.dir.is_none() {
            if let Some(home) = &self.home {
                self.reason_home.mem = crate::reason::store::read_rule_dir(home)?;
            }
        }
        #[cfg(feature = "rocksdb")]
        if self.store.as_rocks().is_some() {
            let mut mem = TripleStore::new();
            crate::store::MutableStore::bulk_load(&mut mem, self.store.iter_all());
            self.store = Backend::Memory(mem);
        }
        if let Some(dt) = self.store.as_disk() {
            // Stream mode: read the triples and every term (ids kept) into
            // memory; a read error fails the detach.
            let scope = ReadScope::enter();
            let all = dt.iter_all();
            if let Some(e) = scope.take_error() {
                return Err(super::read_failure("detaching the on-disk store", e));
            }
            drop(scope);
            let dict = self.dict.materialize()?;
            let mut mem = TripleStore::new();
            mem.bulk_load(all);
            // Dropping the store closes it (its writes were just committed).
            self.store = Backend::Memory(mem);
            self.dict = dict;
        }
        // Dropping the sink closes the disk store (nothing left to flush).
        *sink_mut(&mut self.disk) = None;
        self.home = None;
        self.dir_lock = None;
        if self.vstree.is_disk_backed() {
            // The paged node file belongs to the old directory.
            self.rebuild_index();
        }
        Ok(self)
    }

    // ---- saving --------------------------------------------------------------

    /// Save the database into directory `dir` (created if necessary).
    ///
    /// * In-memory database: writes the bincode snapshot as one crash-atomic set
    ///   (temp files + a commit record, renamed into place) and removes any
    ///   other layout's files
    ///   from `dir`. Reasoning rules it holds in memory (see
    ///   [`reason_db_dir`](Self::reason_db_dir)) replace `dir`'s; holding
    ///   none, it leaves `dir`'s rules alone.
    /// * On-disk database: at its home directory, commits the write-through to
    ///   `kvstore.kv` — no shadow `store.bin` is written. Into another
    ///   directory, it commits and then copies the store files there.
    /// * RocksDB database: at its home directory, a commit point (RocksDB's
    ///   WAL is fsynced; memtables are flushed by [`checkpoint`](Self::checkpoint)
    ///   and when the database is closed). Into another directory, it writes
    ///   a RocksDB checkpoint to `dir/rocksdb` — a consistent, openable copy
    ///   of every column family.
    ///
    /// Inside an open transaction, the persistent layouts save only what has
    /// been committed; an in-memory snapshot captures the live state.
    pub fn save<P: AsRef<Path>>(&self, dir: P) -> Result<()> {
        let _persist = self.persist_guard();
        self.save_locked(dir.as_ref())
    }

    /// [`save`](Self::save), with `persist_lock` held by the caller.
    pub(super) fn save_locked(&self, dir: &Path) -> Result<()> {
        let at_home = self
            .home
            .as_deref()
            .is_some_and(|h| fsutil::same_dir(h, dir));
        // A new directory's entry is made durable too (review db#12), and so
        // is the entry of one that is not the database's home but already
        // existed: its creator (`gbuild`'s claim, a caller's
        // `create_dir_all`) may not have synced it.
        if at_home {
            fsutil::create_dir_durable(dir)?;
        } else {
            fsutil::ensure_dir_durable(dir)?;
        }
        // Saving over a database another process has open — replacing its
        // files, removing its other layouts — would strand every write it
        // acknowledges later; saving into a new (or empty) directory another
        // saver is filling would mix both saves' files, or delete the files
        // the other one staged (review db#11). So every save into a
        // directory that is not the database's home takes that directory's
        // lock first, whatever it holds — an empty directory is locked too —
        // (a database of this process shares it), and every save that
        // writes files there holds the lock's writer exclusion, which also
        // serializes savers within this process. A save at home writes
        // files only as a snapshot; it uses the database's own lock.
        let lock = if at_home {
            None
        } else {
            Some(super::dirlock::DirLock::acquire(dir)?)
        };
        let _writing = match &lock {
            Some(lock) => Some(lock.writing()),
            None if self.storage() == StorageKind::Snapshot => self
                .dir_lock
                .as_ref()
                .filter(|own| own.holds(dir))
                .map(|own| own.writing()),
            None => None,
        };
        if self.is_disk_backed() {
            self.commit_point()?;
            return if at_home {
                Ok(())
            } else {
                self.copy_disk_files_to(dir)
            };
        }
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            self.commit_point()?;
            if at_home {
                // The commit point (a WAL fsync) is all the durability a save
                // at home needs: a memtable flush per save — check_point's
                // save after every write — would leave a few small table
                // files (and descriptors) behind per write. Memtables are
                // flushed by an explicit `checkpoint`, a backup and close.
                return Ok(());
            }
            let target = dir.join(ROCKS_SUBDIR);
            let staged = fsutil::tmp_path(&target);
            fsutil::remove_dir_if_exists(&staged)?;
            rocks.checkpoint_to(&staged)?;
            fsutil::install_staged_dir(&staged, &target)?;
            return remove_other_layouts(dir, StorageKind::RocksDb);
        }
        // Reasoning rules held in memory (see `reason_db_dir`) go with the
        // snapshot; with none, the directory's own are left alone. Whether
        // they can be written is decided before anything is (round-4
        // review): the destination's rule lock, taken without waiting —
        // so contract C8's order is kept — refuses the whole save while
        // another operation changes those rules, instead of installing the
        // snapshot and then leaving the directory's old rules beside it.
        let rules = if self.reason_db_dir().is_none() && !self.reason_home.mem.is_empty() {
            Some(crate::reason::store::try_lock_rules(dir)?)
        } else {
            None
        };
        self.save_snapshot(dir)?;
        if let Some(held) = &rules {
            crate::reason::store::write_memory_rules_locked(&self.reason_home.mem, dir, held)?;
        }
        Ok(())
    }

    /// Write the bincode snapshot set into `dir` (crash-atomic as a set).
    fn save_snapshot(&self, dir: &Path) -> Result<()> {
        let Some(mem) = self.store.as_memory() else {
            return Err(GStoreError::Database(
                "only an in-memory store can be saved as a snapshot".into(),
            ));
        };
        let meta = Meta {
            name: self.name.clone(),
            triple_num: mem.triple_count(),
            entity_num: self.dict.entity_num() as u64,
            literal_num: self.dict.literal_num() as u64,
            predicate_num: self.dict.predicate_num() as u64,
        };
        let mut w = SnapshotWriter::begin(dir, SNAPSHOT_FILES)?;
        w.stage(DICT_FILE, &self.dict)?;
        w.stage(STORE_FILE, mem)?;
        w.stage(NAMED_FILE, &self.named)?;
        // Persist a fresh in-memory VS-tree snapshot. Rebuild it from the store
        // when the live tree is stale *or* out-of-core (a disk-backed tree holds
        // no in-memory nodes, so serializing it directly would write an empty
        // tree — rebuild from the store instead so the snapshot is complete).
        if self.index_valid && !self.vstree.is_disk_backed() {
            w.stage(VSTREE_FILE, &self.vstree)?;
        } else {
            w.stage(VSTREE_FILE, &build_vstree(&self.store))?;
        }
        w.stage(META_FILE, &meta)?;
        w.commit()?;
        remove_other_layouts(dir, StorageKind::Snapshot)
    }

    /// Copy a (just committed) on-disk database's store files into `dir`.
    fn copy_disk_files_to(&self, dir: &Path) -> Result<()> {
        let Some(home) = self.home.as_deref() else {
            return Err(GStoreError::Database(
                "on-disk database has no home directory".into(),
            ));
        };
        let stale = match self.store.as_disk() {
            // The committed state's flag (an open transaction is not copied).
            Some(dt) => dt.disk_store().map_or(true, |s| s.vstree_stale()),
            None => self
                .disk_guard()
                .as_ref()
                .is_none_or(|s| s.store.vstree_stale()),
        };
        let kv_dst = dir.join(KV_FILE);
        let vs_src = home.join(VSTREE_KV_FILE);
        let vs_dst = dir.join(VSTREE_KV_FILE);
        // Removed durably before the new store lands: a stale WAL beside the
        // destination (it would replay into the new copy) and the
        // destination's VS-tree — an old tree must never pair with the new
        // `kvstore.kv`, whose header may say "fresh" (review durability#4).
        // A copy that stops after the store and before the tree leaves a
        // store without a VS-tree, which an open rebuilds.
        for path in [wal_of(&kv_dst), wal_of(&vs_dst), vs_dst.clone()] {
            fsutil::remove_file_if_exists(&path)?;
        }
        fsutil::sync_dir(dir)?;
        fsutil::copy_file_atomic(&home.join(KV_FILE), &kv_dst)?;
        if !stale && vs_src.is_file() {
            fsutil::copy_file_atomic(&vs_src, &vs_dst)?;
        }
        // (Otherwise the copy's header says the VS-tree is stale; it is
        // rebuilt on open.)
        remove_other_layouts(dir, StorageKind::Disk)
    }

    // ---- bincode snapshot ----------------------------------------------------

    /// Load a bincode snapshot directory (finishing an interrupted save first).
    pub(super) fn load_snapshot(dir: &Path) -> Result<Database> {
        fsutil::recover_snapshot(dir, SNAPSHOT_FILES)?;
        Database::read_snapshot(dir)
    }

    /// An in-memory copy of the snapshot database in `dir`, read **without**
    /// taking the directory's inter-process lock ([`dirlock`](super::dirlock))
    /// and without touching the directory — to inspect a database another
    /// process (a running `gserver`) may have open. Saves replace a snapshot
    /// atomically, so the copy is either the state before a concurrent save
    /// or the one after it (a read racing a save's final renames fails its
    /// consistency check instead — retry). The copy is detached: it has no
    /// [`home`](Self::home) and never writes back to `dir`. Only the snapshot
    /// layout can be read this way; open an on-disk or RocksDB database with
    /// [`open`](Self::open).
    pub fn read_copy<P: AsRef<Path>>(dir: P) -> Result<Database> {
        let dir = dir.as_ref();
        match Database::storage_kind(dir) {
            Some(StorageKind::Snapshot) => {
                let mut db = Database::read_snapshot(dir)?;
                db.home = None;
                Ok(db)
            }
            Some(kind) => Err(GStoreError::Database(format!(
                "'{}' holds a {kind} database; read_copy reads snapshot databases only",
                dir.display()
            ))),
            None => Err(GStoreError::Database(format!(
                "'{}' does not contain a gStore database",
                dir.display()
            ))),
        }
    }

    /// Read the snapshot files of `dir` (no recovery, see
    /// [`load_snapshot`](Self::load_snapshot)).
    fn read_snapshot(dir: &Path) -> Result<Database> {
        Database::read_snapshot_with(dir, LoadThreads::of_process(), SIDE_BY_SIDE_FROM)
    }

    /// [`read_snapshot`](Self::read_snapshot), its members decoded side by side
    /// on `threads` if they are large enough: if all but the largest have at
    /// least `side_by_side_from` bytes together.
    pub(super) fn read_snapshot_with(
        dir: &Path,
        threads: &LoadThreads,
        side_by_side_from: u64,
    ) -> Result<Database> {
        let meta: Meta = fsutil::read_bincode(&dir.join(META_FILE))?;
        let (mut dict, mut store, mut named, mut vstree) = (None, None, None, None);
        let size = |file: &str| fs::metadata(dir.join(file)).map_or(0, |m| m.len());
        let parts: [Part; 4] = [
            (
                size(DICT_FILE),
                Box::new(|| dict = Some(fsutil::read_bincode(&dir.join(DICT_FILE)))),
            ),
            (
                size(STORE_FILE),
                Box::new(|| store = Some(fsutil::read_bincode(&dir.join(STORE_FILE)))),
            ),
            (
                size(NAMED_FILE),
                Box::new(|| named = Some(Database::read_named_graphs(dir))),
            ),
            (
                size(VSTREE_FILE),
                Box::new(|| vstree = Some(fsutil::read_bincode(&dir.join(VSTREE_FILE)))),
            ),
        ];
        threads.run_if_long(parts.into(), side_by_side_from);
        // Of several unreadable members the first in this order is reported,
        // whichever failed first.
        const RUN: &str = "every part has run";
        let dict: Dictionary = dict.expect(RUN)?;
        let store: TripleStore = store.expect(RUN)?;
        // Only a missing named.bin means "no named graphs" (databases written
        // before named graphs existed); any other read error fails the open
        // (review db#1 / robust#4 / durability#3).
        let named = named.expect(RUN)?;
        // Sanity check that the snapshot is internally consistent.
        if store.triple_count() != meta.triple_num {
            return Err(GStoreError::Database(format!(
                "corrupt database: meta says {} triples but store has {}",
                meta.triple_num,
                store.triple_count()
            )));
        }
        if dict.entity_num() as u64 != meta.entity_num {
            return Err(GStoreError::Database(format!(
                "corrupt database: meta says {} entities but dict has {}",
                meta.entity_num,
                dict.entity_num()
            )));
        }
        if dict.literal_num() as u64 != meta.literal_num {
            return Err(GStoreError::Database(format!(
                "corrupt database: meta says {} literals but dict has {}",
                meta.literal_num,
                dict.literal_num()
            )));
        }
        if dict.predicate_num() as u64 != meta.predicate_num {
            return Err(GStoreError::Database(format!(
                "corrupt database: meta says {} predicates but dict has {}",
                meta.predicate_num,
                dict.predicate_num()
            )));
        }
        // The VS-tree is rebuilt from the store if absent or unreadable.
        let vstree: VsTree = vstree
            .expect(RUN)
            .unwrap_or_else(|_| VsTree::build(memory_vstree_entries(&store)));
        let mut db = Database::new(meta.name);
        db.dict = dict;
        db.store = Backend::Memory(store);
        db.named = named.into();
        db.vstree = vstree;
        db.index_valid = true;
        db.home = Some(dir.to_path_buf());
        Ok(db)
    }

    /// The named graphs stored in `dir`'s `named.bin`.
    ///
    /// Every snapshot save writes `named.bin`, so only a database written
    /// before named graphs existed lacks it: a missing file (and only that —
    /// not a dangling symlink) reads as "no named graphs". Every other error
    /// — EIO, EACCES, EMFILE, a truncated or undecodable file — is returned
    /// with the file's path: treating it as "no named graphs" would let the
    /// next save or `gcompact --reclaim` overwrite the graphs with an empty
    /// map and free their terms (review db#1 / robust#4 / durability#3). The
    /// snapshot format records no per-member length or checksum, so a file
    /// that decodes is trusted as it is.
    pub(super) fn read_named_graphs(dir: &Path) -> Result<BTreeMap<u32, TripleStore>> {
        let path = dir.join(NAMED_FILE);
        match fsutil::read_bincode(&path) {
            Ok(named) => Ok(named),
            Err(GStoreError::Io(e))
                if e.kind() == std::io::ErrorKind::NotFound
                    && fs::symlink_metadata(&path).is_err() =>
            {
                Ok(BTreeMap::new())
            }
            Err(e) => Err(GStoreError::Database(format!(
                "cannot read the named graphs of the database at '{}' from '{}': {e}",
                dir.display(),
                path.display()
            ))),
        }
    }

    // ---- on-disk B+ tree KVstore ---------------------------------------------

    /// Build an on-disk database (B+ tree KVstore) in directory `dir` from RDF
    /// files (and directories / URLs), detecting each file's format by
    /// extension (as [`build_from_files`](Self::build_from_files) does): the
    /// bulk build ([`crate::bulk::build`] with
    /// [`BulkTarget::Disk`](crate::bulk::BulkTarget::Disk) and the default
    /// [`BulkOptions`](crate::bulk::BulkOptions)) — the input streams in, is
    /// sorted under a bounded memory budget and written bottom-up as
    /// `kvstore.kv` and a fresh `vstree.kv`, and installed crash-safely,
    /// replacing whatever layout `dir` held. Ids equal the memory build's.
    /// Strict. Fails while a database of this process (or another process)
    /// has `dir` open: unload it first.
    pub fn build_disk<P: AsRef<Path>, Q: AsRef<Path>>(dir: P, files: &[Q]) -> Result<()> {
        let sources = import::sources_from_paths(files)?;
        Database::build_disk_bulk_from_sources(
            dir,
            &sources,
            &import::ImportOptions::strict(),
            &mut (),
        )
        .map(|_| ())
    }

    /// [`build_disk`](Self::build_disk) from `sources` with explicit
    /// [`import::ImportOptions`] (e.g. tolerant, logging skipped statements
    /// to `log`); returns the import counts. The bulk build with the default
    /// [`BulkOptions`](crate::bulk::BulkOptions); call [`crate::bulk::build`]
    /// for other options and the full report.
    pub fn build_disk_bulk_from_sources<P: AsRef<Path>>(
        dir: P,
        sources: &[import::Source],
        opts: &import::ImportOptions,
        log: &mut dyn import::ErrorLog,
    ) -> Result<import::ImportReport> {
        let dir = dir.as_ref();
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().trim_end_matches(".db").to_string())
            .unwrap_or_else(|| "disk".to_string());
        let report = crate::bulk::build(
            dir,
            &name,
            crate::bulk::BulkInput::Sources(sources),
            opts,
            log,
            crate::bulk::BulkTarget::Disk,
            &crate::bulk::BulkOptions::default(),
        )?;
        for w in &report.warnings {
            crate::gs_warn!(
                "disk build of '{}': built (the new database is in place), but its install \
                 did not finish: {w}",
                dir.display()
            );
        }
        Ok(report.import)
    }

    /// The pre-Phase-6 incremental disk build (unlike
    /// [`build_disk`](Self::build_disk): one B+ tree insert per index and term,
    /// through the page cache); kept for comparisons and `gbuild
    /// --incremental`.
    #[doc(hidden)]
    pub fn build_disk_incremental<P: AsRef<Path>, Q: AsRef<Path>>(
        dir: P,
        files: &[Q],
    ) -> Result<()> {
        let sources = import::sources_from_paths(files)?;
        Database::build_disk_from_sources_incremental(
            dir,
            &sources,
            &import::ImportOptions::strict(),
            &mut (),
        )
        .map(|_| ())
    }

    /// [`build_disk`](Self::build_disk)'s inputs with explicit
    /// [`import::ImportOptions`]: the bulk build, as
    /// [`build_disk_bulk_from_sources`](Self::build_disk_bulk_from_sources)
    /// (the incremental reference — `gbuild --incremental`, the bulk build's
    /// comparison tests — is
    /// [`build_disk_from_sources_incremental`](Self::build_disk_from_sources_incremental)).
    pub fn build_disk_from_sources<P: AsRef<Path>>(
        dir: P,
        sources: &[import::Source],
        opts: &import::ImportOptions,
        log: &mut dyn import::ErrorLog,
    ) -> Result<import::ImportReport> {
        Database::build_disk_bulk_from_sources(dir, sources, opts, log)
    }

    /// [`build_disk_incremental`](Self::build_disk_incremental) from
    /// `sources` (the pre-Phase-6 body of the disk build). The new store is
    /// built in the bulk build's staging area and installed by the bulk
    /// build's crash-safe install, so a build that fails or is interrupted
    /// leaves the database `dir` held before as it was.
    #[doc(hidden)]
    pub fn build_disk_from_sources_incremental<P: AsRef<Path>>(
        dir: P,
        sources: &[import::Source],
        opts: &import::ImportOptions,
        log: &mut dyn import::ErrorLog,
    ) -> Result<import::ImportReport> {
        let dir = dir.as_ref();
        // The directory's entry durably, whoever created it (round-5 review
        // follow-up of tests-b#3: this build used a plain `create_dir_all`).
        fsutil::ensure_dir_durable(dir)?;
        // Another build of this process rebuilding `dir` would share the
        // staging area below, and replacing the files of a database another
        // process serves (or one of this process has open) would strand its
        // later writes: refused, as the bulk build refuses, the claim and the
        // lock taken in one step and held meanwhile (review bulkcli#13).
        let (_guard, _lock) = super::dirlock::BuildGuard::lock(dir)?;
        crate::bulk::commit::refuse_open_store(dir)?;
        // The new store and VS-tree are built in the bulk build's staging
        // area, which no layout detection reads, and installed by its
        // install (review durability#5): until the new `kvstore.kv` is
        // renamed into place the old database — whatever its layout — is
        // untouched, so a build that fails (a strict parse error, ENOSPC) or
        // a crash leaves it as it was.
        let staging = dir.join(crate::bulk::STAGING_DIR);
        fsutil::remove_dir_if_exists(&staging)?;
        fs::create_dir_all(&staging)?;
        let built = (|| -> Result<import::ImportReport> {
            let kv = staging.join(KV_FILE);
            let mut ds = DiskStore::open(&kv, DISK_CACHE_PAGES)?;
            let report = ds.import_sources(sources, opts, log)?;
            ds.flush()?;
            // The out-of-core VS-tree alongside the store, so a later
            // `load_disk` filters through it on disk instead of
            // materializing it.
            drop(write_vstree_kv(
                &staging.join(VSTREE_KV_FILE),
                disk_vstree_entries(&ds)?,
            )?);
            ds.mark_vstree_fresh();
            ds.flush()?;
            Ok(report)
        })();
        let report = match built {
            Ok(report) => report,
            Err(e) => {
                let _ = fsutil::remove_dir_if_exists(&staging);
                return Err(e);
            }
        };
        for w in crate::bulk::commit::install_staged_disk(dir, &staging)? {
            crate::gs_warn!(
                "incremental disk build of '{}': built (the new database is in place), but \
                 its install did not finish: {w}",
                dir.display()
            );
        }
        Ok(report)
    }

    /// Whether directory `dir` holds an on-disk KVstore database.
    pub fn is_disk<P: AsRef<Path>>(dir: P) -> bool {
        dir.as_ref().join(KV_FILE).is_file()
    }

    /// Open an on-disk database in the mode of the process's
    /// [`default_open_options`]; see
    /// [`load_disk_with`](Self::load_disk_with). Takes the directory's lock
    /// as [`open`](Self::open) does.
    pub fn load_disk<P: AsRef<Path>>(dir: P) -> Result<Database> {
        Database::load_disk_with(dir, &default_open_options())
    }

    /// Open an on-disk database in `options`' [`DiskQueryMode`]. The
    /// `kvstore.kv` B+ trees are the source of truth either way:
    ///
    /// * **Stream**: the default graph is read from them on demand
    ///   ([`Backend::Disk`]) and the dictionary through an out-of-core,
    ///   writable [`DiskDict`] on the same pager, opened once here and shared
    ///   by every statement; only the named graphs are loaded. `vstree.kv` is
    ///   used if it is fresh; a stale or missing one is rebuilt (a streaming
    ///   pass) only with [`vstree_on_open`](OpenOptions::vstree_on_open),
    ///   else queries evaluate without the VS-tree until
    ///   [`rebuild_index`](Self::rebuild_index).
    /// * **Materialize**: their content (dictionary, default graph, named
    ///   graphs) is materialized as the in-memory working set queries evaluate
    ///   over, and every later committed mutation is written through to the
    ///   store (see the [`StorageKind`] docs). The out-of-core VS-tree
    ///   (`vstree.kv`) is opened — or rebuilt first if an update made it stale,
    ///   or if the dictionary's ids had a gap (its entries are keyed by the
    ///   store's ids).
    ///
    /// Opening writes (a WAL replay, a legacy-shadow reconcile, a VS-tree
    /// rebuild), and the database writes every committed update through, so
    /// the directory's inter-process lock ([`dirlock`](super::dirlock)) is
    /// taken first and held for as long as the database lives, as
    /// [`open`](Self::open) holds it (shared with `open`'s own when it calls
    /// this): fails, touching nothing, while another process holds it
    /// (review db#17).
    pub fn load_disk_with<P: AsRef<Path>>(dir: P, options: &OpenOptions) -> Result<Database> {
        let dir = dir.as_ref();
        let kv = dir.join(KV_FILE);
        if !kv.is_file() {
            return Err(GStoreError::Database(format!(
                "no on-disk KVstore at '{}'",
                kv.display()
            )));
        }
        let lock = super::dirlock::DirLock::acquire(dir)?;
        let mut ds = DiskStore::open_with(&kv, options.disk_cache_pages, options.free_ids_if_new)?;
        reconcile_legacy_shadow(dir, &mut ds)?;
        let mut db = match options.disk_query_mode {
            DiskQueryMode::Stream => Database::load_disk_stream(dir, ds, options),
            DiskQueryMode::Materialize => {
                let threads = LoadThreads::of_process();
                Database::load_disk_materialize(dir, ds, threads, MATERIALIZE_SIDE_BY_SIDE_FROM)
            }
        }?;
        db.dir_lock = Some(lock);
        Ok(db)
    }

    /// The Stream-mode half of [`load_disk_with`](Self::load_disk_with).
    fn load_disk_stream(dir: &Path, ds: DiskStore, options: &OpenOptions) -> Result<Database> {
        let named = ds.named_to_memory()?;
        let vskv = dir.join(VSTREE_KV_FILE);
        let fresh = vskv.is_file() && !ds.vstree_stale();
        let mut dt = DiskTriples::new(ds)?;
        let (vstree, index_valid) = if fresh {
            (VsTree::open_disk(&vskv)?, true)
        } else if options.vstree_on_open {
            let tree = write_vstree_kv(&vskv, disk_vstree_entries(dt.disk_store()?)?)?;
            dt.mark_vstree_fresh();
            dt.commit_point()?;
            (tree, true)
        } else {
            (VsTree::new(), false)
        };
        let (term_bytes, key_bytes) = options.dict_cache_split();
        let dict = DiskDict::open_shared(dt.shared_pager()?)?
            .with_cache_budgets(term_bytes, key_bytes)
            .with_write_check(dt.write_check())
            .writable();
        let mut db = Database::new(disk_db_name(dir));
        db.dict = Dictionary::from_backing(Arc::new(dict));
        db.store = Backend::Disk(dt);
        db.named = named.into();
        db.vstree = vstree;
        db.index_valid = index_valid;
        db.home = Some(dir.to_path_buf());
        Ok(db)
    }

    /// The Materialize-mode half of [`load_disk_with`](Self::load_disk_with):
    /// the dictionary, the default graph and the named graphs are read side by
    /// side on `threads` if they are large enough: if all but the longest take
    /// `side_by_side_from` steps together.
    pub(super) fn load_disk_materialize(
        dir: &Path,
        mut ds: DiskStore,
        threads: &LoadThreads,
        side_by_side_from: u64,
    ) -> Result<Database> {
        // How long a part takes, in the time a triple takes: a term, which is
        // read, copied and hashed on its own, takes up to twice as long. The
        // counts are those of the file's header, whatever they are: they only
        // decide which thread does what.
        let steps = |count: u64| count.min(1 << 40);
        let terms = [ds.entity_num(), ds.literal_num(), ds.predicate_num()];
        let terms: u64 = terms.iter().map(|&n| steps(n as u64)).sum();
        let (terms, triples) = (2 * terms, steps(ds.triple_count()));
        let quads = steps(ds.quad_count());
        // Side by side, each part reads the file through a cache of its own; a
        // file that cannot be opened once more is read by this thread alone.
        let reader = || ds.second_reader(&dir.join(KV_FILE));
        let readers = if worth_sharing(&[terms, triples, quads], side_by_side_from) {
            reader().zip(reader())
        } else {
            None
        };
        let (for_terms, for_quads) = readers.as_ref().map_or((&ds, &ds), |(t, q)| (t, q));
        let from = readers.as_ref().map_or(u64::MAX, |_| side_by_side_from);
        let (mut dict, mut store, mut named) = (None, None, None);
        let parts: [Part; 3] = [
            // `DiskStore::dictionary` keeps every id as stored (a freed id is a
            // free hole, a term stored twice is refused), so the working set's
            // ids are the store's and `vstree.kv` (built over them) lines up.
            (terms, Box::new(|| dict = Some(for_terms.dictionary()))),
            (
                triples,
                Box::new(|| store = Some(ds.default_graph_to_memory())),
            ),
            (
                quads,
                Box::new(|| named = Some(for_quads.named_to_memory())),
            ),
        ];
        threads.run_if_long(parts.into(), from);
        drop(readers);
        // Of several unreadable parts the first in this order is reported,
        // whichever failed first.
        const RUN: &str = "every part has run";
        let dict = dict.expect(RUN)?;
        let store = store.expect(RUN)?;
        let named = named.expect(RUN)?;
        let aligned = dictionary_aligned(&dict, &ds);
        let name = disk_db_name(dir);
        // Out-of-core VS-tree: open the persisted paged node file, unless an
        // update since it was built made it stale (or it is missing) — then
        // rebuild it from the just-loaded store, whose ids are the store's.
        let vskv = dir.join(VSTREE_KV_FILE);
        let vstree = if aligned && vskv.is_file() && !ds.vstree_stale() {
            VsTree::open_disk(&vskv)?
        } else {
            let tree = write_vstree_kv(&vskv, memory_vstree_entries(&store))?;
            ds.mark_vstree_fresh();
            ds.flush()?;
            tree
        };
        let mut db = Database::new(name);
        db.dict = dict;
        db.store = Backend::Memory(store);
        db.named = named.into();
        db.vstree = vstree;
        // The disk-backed tree is consistent with the just-loaded store, so
        // the query path may use it as a candidate filter.
        db.index_valid = true;
        db.home = Some(dir.to_path_buf());
        *sink_mut(&mut db.disk) = Some(DiskSink::new(ds));
        Ok(db)
    }

    // ---- RocksDB -------------------------------------------------------------

    /// Whether directory `dir` holds a RocksDB-backed database. A plain
    /// directory check, available with or without the `rocksdb` feature.
    pub fn is_rocksdb<P: AsRef<Path>>(dir: P) -> bool {
        fsutil::dir_or_staged_exists(&dir.as_ref().join(ROCKS_SUBDIR))
    }

    /// Build a **persistent**, RocksDB-backed database in directory `dir` from an
    /// in-memory RDF document (Turtle / N-Triples). Everything — triples,
    /// statistics, dictionary, named graphs, name — lives in the RocksDB store
    /// under `dir/rocksdb`; reopen it with [`open`](Self::open) /
    /// [`open_rocksdb`](Self::open_rocksdb). The full query engine (optimizer,
    /// VS-tree, analytics) runs over it unchanged via the [`Backend`] seam.
    ///
    /// The `build_rocksdb_*` helpers are the **per-triple, small-data**
    /// builds (one write batch per triple through the live store, plan D15):
    /// fixtures and small inputs. Large inputs — and `gbuild --rocksdb` — go
    /// through the bulk build, [`crate::bulk::build`] with
    /// [`BulkTarget::RocksDb`](crate::bulk::BulkTarget::RocksDb) (sorted SST
    /// files ingested into a fresh store, installed crash-safely), which
    /// writes byte-identical column families. The returned database holds
    /// `dir`'s directory lock; the build fails while a database of this
    /// process (or another process) has `dir` open.
    #[cfg(feature = "rocksdb")]
    pub fn build_rocksdb_from_str<P: AsRef<Path>>(
        name: impl Into<String>,
        dir: P,
        content: &str,
    ) -> Result<Database> {
        let opts = import::ImportOptions {
            blank_nodes: import::BlankNodes::Keep,
            ..import::ImportOptions::strict()
        };
        let mut db = Database::new(name);
        let mut acc = super::BuildAccumulator::default();
        import::import_reader(
            content.as_bytes(),
            import::RdfFormat::Turtle,
            "<string>",
            &opts,
            &mut (),
            &mut |batch: &mut Vec<crate::parser::nquads::Quad>| acc.add(&mut db, batch),
        )?;
        Database::create_rocksdb(db, acc, dir.as_ref())
    }

    /// Build a RocksDB-backed database in `dir` from RDF files (and
    /// directories / URLs), detecting each file's format by extension (see
    /// [`build_from_files`](Self::build_from_files)). The input streams in;
    /// N-Quads / TriG statements keep their named graph (the `gspo` CF). A
    /// per-triple small-data helper, see
    /// [`build_rocksdb_from_str`](Self::build_rocksdb_from_str).
    #[cfg(feature = "rocksdb")]
    pub fn build_rocksdb_from_files<P: AsRef<Path>, Q: AsRef<Path>>(
        name: impl Into<String>,
        dir: P,
        files: &[Q],
    ) -> Result<Database> {
        let sources = import::sources_from_paths(files)?;
        let (db, _) = Database::build_rocksdb_from_sources(
            name,
            dir,
            &sources,
            &import::ImportOptions::strict(),
            &mut (),
        )?;
        Ok(db)
    }

    /// [`build_rocksdb_from_files`](Self::build_rocksdb_from_files) from
    /// `sources` with explicit [`import::ImportOptions`]; returns the import
    /// counts too.
    #[cfg(feature = "rocksdb")]
    pub fn build_rocksdb_from_sources<P: AsRef<Path>>(
        name: impl Into<String>,
        dir: P,
        sources: &[import::Source],
        opts: &import::ImportOptions,
        log: &mut dyn import::ErrorLog,
    ) -> Result<(Database, import::ImportReport)> {
        let mut db = Database::new(name);
        let mut acc = super::BuildAccumulator::default();
        let report =
            import::import_sources(sources, "build", opts, log, &mut |batch: &mut Vec<
                crate::parser::nquads::Quad,
            >| {
                acc.add(&mut db, batch)
            })?;
        Ok((Database::create_rocksdb(db, acc, dir.as_ref())?, report))
    }

    /// Write an encoded build (`db`'s dictionary, `acc`'s ids) into a fresh
    /// RocksDB store, staged as `dir/rocksdb.tmp` and swapped in for
    /// `dir/rocksdb` once complete: a build that fails leaves the database
    /// `dir` held as it was.
    #[cfg(feature = "rocksdb")]
    fn create_rocksdb(
        mut db: Database,
        acc: super::BuildAccumulator,
        dir: &Path,
    ) -> Result<Database> {
        use crate::backend::rocks::RocksStore;
        // Everything is encoded already: an exhausted id space has failed
        // before anything in `dir` is replaced.
        let super::BuildAccumulator {
            default: ids,
            named,
        } = acc;
        // The database directory's entry durably (review tests-b#3: the
        // fsync audit found it was not), also when it already existed.
        fsutil::ensure_dir_durable(dir)?;
        // A database of this process serving `dir` would lose its files below
        // (and a RocksDB one its store), and another build of this process
        // would share the staging directory — refused, like a bulk build, the
        // claim and the lock taken in one step (review bulkcli#13); another
        // process holding `dir` is refused by the lock, which the new
        // database then keeps for as long as it lives (as `open` does).
        let (_guard, lock) = super::dirlock::BuildGuard::lock(dir)?;
        let rocks_dir = dir.join(ROCKS_SUBDIR);
        // Finish a swap a crash interrupted (as every open does) before
        // anything is staged: its `rocksdb.new` may be the database.
        fsutil::recover_dir_swap(&rocks_dir)?;
        // An older binary serving the store takes only `rocksdb/LOCK`.
        crate::bulk::commit::refuse_open_store(dir)?;
        // The new store is written into `rocksdb.tmp` and swapped in as a
        // whole (review durability#5, #15): until the swap the database
        // `dir` held — whatever its layout — is untouched, so a build that
        // fails or is interrupted leaves it as it was.
        let staged = fsutil::StagedDir::begin(&rocks_dir, &fsutil::STORE_SWAP)?;
        {
            let mut rocks = RocksStore::open(staged.path())?;
            // Dictionary first: a term without a triple is harmless, the
            // reverse not.
            rocks.replace_dictionary(rocks_layout::dict_entries(&db.dict))?;
            crate::store::MutableStore::bulk_load(&mut rocks, ids);
            if let Some(e) = rocks.take_error() {
                return Err(GStoreError::Database(e));
            }
            // Named graphs: the `gspo` CF and the in-memory map.
            for (gid, quads) in named {
                for &id in &quads {
                    rocks.insert_quad(gid, id)?;
                }
                db.named.bulk_load(gid, quads);
            }
            rocks.put_meta(rocks_layout::NAME_KEY, db.name.as_bytes())?;
            rocks.put_meta(rocks_layout::LAYOUT_KEY, rocks_layout::LAYOUT_VERSION)?;
            rocks.flush()?;
            // Closed before its directory is renamed.
        }
        // Again, right before the swap (see `refuse_open_store`).
        crate::bulk::commit::refuse_open_store(dir)?;
        match staged.install() {
            Ok(()) => {}
            Err(e) if e.committed => {
                // Past the commit point the new store is `rocksdb/`, or
                // `rocksdb.new` with no `rocksdb/` (which every open's
                // recovery moves into place). Finish the move now; while
                // `rocksdb/` is missing the build must not open it (that
                // would create an empty store there, and the next open's
                // recovery would then delete `rocksdb.new`, the real
                // build) nor remove the other layouts: refuse, and leave
                // `rocksdb.new` for the next open.
                if let Err(again) = fsutil::recover_dir_swap(&rocks_dir) {
                    crate::gs_warn!(
                        "RocksDB build of '{}': moving the new store into place failed \
                         again: {again}",
                        dir.display()
                    );
                }
                if !rocks_dir.is_dir() {
                    return Err(GStoreError::Database(format!(
                        "RocksDB build of '{}': the new store is built, but it could not be \
                         moved into place ({}); the next open of the database moves it",
                        dir.display(),
                        e.error
                    )));
                }
                crate::gs_warn!(
                    "RocksDB build of '{}': the new store is in place, but its swap did not \
                     finish: {}",
                    dir.display(),
                    e.error
                );
            }
            Err(e) => return Err(e.error),
        }
        // `rocksdb/` takes precedence in layout detection: the new store is
        // the database now, whatever else the directory still holds.
        if let Err(e) = remove_other_layouts(dir, StorageKind::RocksDb) {
            crate::gs_warn!(
                "RocksDB build of '{}': built (the new store is in place), but the other \
                 layouts could not be removed: {e}",
                dir.display()
            );
        }
        db.store = Backend::Rocks(RocksStore::open(&rocks_dir)?);
        db.home = Some(dir.to_path_buf());
        db.dir_lock = Some(lock);
        db.rebuild_index();
        Ok(db)
    }

    /// Reopen a RocksDB-backed database. The triples are read from RocksDB on
    /// demand; the dictionary and named graphs are reloaded from their column
    /// families and the VS-tree is rebuilt. A database written by an older build
    /// (dictionary in `dict.bin`) is migrated into the column families first —
    /// unless that build had applied updates whose new terms it never saved, in
    /// which case it cannot be opened safely and an error says so.
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb<P: AsRef<Path>>(dir: P) -> Result<Database> {
        Database::open_rocksdb_with(dir, &default_open_options())
    }

    /// [`open_rocksdb`](Self::open_rocksdb) with explicit [`OpenOptions`]:
    /// [`vstree_on_open`](OpenOptions::vstree_on_open) builds the VS-tree at
    /// open (it is not persisted for RocksDB).
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb_with<P: AsRef<Path>>(dir: P, options: &OpenOptions) -> Result<Database> {
        use crate::backend::rocks::RocksStore;
        let dir = dir.as_ref();
        let rocks_dir = dir.join(ROCKS_SUBDIR);
        if !dir.is_dir() {
            return Err(GStoreError::Database(format!(
                "no RocksDB store at '{}'",
                rocks_dir.display()
            )));
        }
        // The directory's inter-process lock (see `dirlock`) before anything
        // is read or a swap is finished, as `open` takes it for every layout
        // (shared with `open`'s own when it calls this).
        let lock = super::dirlock::DirLock::acquire(dir)?;
        fsutil::recover_dir_swap(&rocks_dir)?;
        if !rocks_dir.is_dir() {
            return Err(GStoreError::Database(format!(
                "no RocksDB store at '{}'",
                rocks_dir.display()
            )));
        }
        // A journal a crash left behind is undone by the open, in bounded
        // chunks; the terms the undo may have left unreferenced wait in the
        // store's pending range (see `drain_rocks_pending` below).
        let rocks =
            RocksStore::open_with(&rocks_dir, &crate::backend::rocks::RocksTuning::default())?;
        let (dict, named, name) = if rocks.get_meta(rocks_layout::LAYOUT_KEY)?.is_some() {
            let terms = rocks.terms_as(|key| Arc::from(key))?;
            let dict = rocks_layout::dictionary_from_terms(terms)?;
            let named = rocks_layout::named_from_quads(rocks.quads()?);
            let name = match rocks.get_meta(rocks_layout::NAME_KEY)? {
                Some(n) => String::from_utf8_lossy(&n).into_owned(),
                None => rocks_layout::dir_name(dir),
            };
            (dict, named, name)
        } else {
            rocks_layout::migrate_legacy(dir, &rocks)?
        };
        let mut db = Database::new(name);
        db.dict = dict;
        db.store = Backend::Rocks(rocks);
        db.named = named.into();
        db.home = Some(dir.to_path_buf());
        db.dir_lock = Some(lock);
        // A transaction or statement a crash interrupted was undone by the
        // open: the terms of what it had inserted (and the terms it wrote
        // new) are reclamation candidates, kept in the store's pending
        // range. They are checked in bounded batches, each deleted from the
        // range in one batch with the `dict` CF entries of its unreferenced
        // terms — a crash before it keeps them pending — so none is left as
        // an orphan.
        db.drain_rocks_pending()?;
        db.commit_point()?;
        // The VS-tree is not rebuilt at open (it walks every entity's edges
        // in RocksDB): queries evaluate without it until `rebuild_index()`.
        // `vstree_on_open` (`[storage]`, or `GSTORE_VSTREE_ON_OPEN=1` through
        // the default options) restores the rebuild at open.
        db.index_valid = false;
        if options.vstree_on_open {
            db.rebuild_index();
        }
        Ok(db)
    }

    // ---- file-level backup / restore -----------------------------------------

    /// File-level backup of a *persisted* database directory `src` into `dst`,
    /// copying every database file present — the snapshot files, the on-disk
    /// KVstore and VS-tree files **with their WALs**, the `rocksdb/` store
    /// (recursively), and the update/redo logs — without loading anything into
    /// memory. Database files of `dst` that `src` lacks are removed, so `dst`
    /// mirrors `src`. Intended for a database no process is writing (callers
    /// that copy a database directory hold its lock, as `gbackup` and the
    /// `/api` backup of an unloaded database do); for a live database prefer
    /// [`backup`](Self::backup) (a RocksDB checkpoint or a committed copy).
    ///
    /// An interrupted save in `src` (a snapshot commit, a store swap) is
    /// finished first, so the copy is coherent — only under `src`'s lock:
    /// those names are also those of a save in progress in another process
    /// (a `gbuild --force`, a bulk install, which hold the lock), whose staged
    /// files the repair would delete. Fails, touching nothing, while another
    /// process holds it.
    ///
    /// Refused, touching nothing, when `dst` is `src` or lies inside it (a
    /// "backup" that would delete the source's own write-ahead logs, review
    /// bulkcli#4), and while another process has a database in `dst` open.
    /// The copy never pairs files of two states (review durability#4): what
    /// must not meet the new files — `dst`'s write-ahead logs, its
    /// `vstree.kv` (an old VS-tree beside a new `kvstore.kv` whose header
    /// says "fresh" would prune the entities added since), a snapshot commit
    /// record, and every database file `src` lacks — is removed durably
    /// first, and `meta.bin`, the file the snapshot layout is detected by,
    /// is copied last; so a copy that fails part-way leaves no stale
    /// VS-tree and no mixed snapshot.
    pub fn backup_dir<P: AsRef<Path>, Q: AsRef<Path>>(src: P, dst: Q) -> Result<()> {
        let (src, dst) = (src.as_ref(), dst.as_ref());
        if !src.is_dir() {
            return Err(GStoreError::Database(format!(
                "backup source '{}' is not a directory",
                src.display()
            )));
        }
        if fsutil::is_within(dst, src) {
            return Err(GStoreError::Database(format!(
                "backup destination '{}' is the database directory '{}' or lies inside it",
                dst.display(),
                src.display()
            )));
        }
        let rocks = src.join(ROCKS_SUBDIR);
        let _lock = if fsutil::snapshot_in_progress(src, SNAPSHOT_FILES)
            || fsutil::STORE_SWAP.in_progress(&rocks)
        {
            let lock = super::dirlock::DirLock::acquire(src)?;
            fsutil::recover_snapshot(src, SNAPSHOT_FILES)?;
            fsutil::recover_dir_swap(&rocks)?;
            Some(lock)
        } else {
            None
        };
        // The directory's entry durably (review tests-b#3: the fsync audit
        // found it was not), also when it already existed.
        fsutil::ensure_dir_durable(dst)?;
        // A database another process has open in `dst` is not rewritten
        // under it (as a save into another directory refuses).
        let _dst_lock = if Database::storage_kind(dst).is_some() {
            Some(super::dirlock::DirLock::acquire(dst)?)
        } else {
            None
        };

        let kv = Path::new(KV_FILE);
        let vs = Path::new(VSTREE_KV_FILE);
        // The copy order: the snapshot members with `meta.bin` (the file the
        // layout is detected by) last of all; each paged file before its WAL
        // and `kvstore.kv` before `vstree.kv` (a store without its VS-tree
        // just rebuilds it).
        let mut names: Vec<PathBuf> = SNAPSHOT_FILES
            .iter()
            .filter(|n| **n != META_FILE)
            .map(PathBuf::from)
            .collect();
        for paged in [kv, vs] {
            names.push(paged.to_path_buf());
            names.push(wal_of(paged));
        }
        for extra in [
            UPDATE_LOG_FILE,
            REDO_LOG_FILE,
            BACKUP_OFFSET_FILE,
            META_FILE,
        ] {
            names.push(PathBuf::from(extra));
        }
        // Removed durably before anything is copied: a destination WAL (it
        // would replay into the new main file), the destination VS-tree (it
        // must never pair with the new store), a snapshot commit record (it
        // would roll stale temp files forward over the copies), `meta.bin`
        // (copied last), and every file the source lacks.
        let mut stale: Vec<PathBuf> = vec![
            wal_of(kv),
            wal_of(vs),
            vs.to_path_buf(),
            PathBuf::from(fsutil::SNAPSHOT_COMMIT_FILE),
            PathBuf::from(META_FILE),
        ];
        stale.extend(names.iter().filter(|n| !src.join(n).is_file()).cloned());
        for name in &stale {
            fsutil::remove_file_if_exists(&dst.join(name))?;
        }
        // So is a `rocksdb/` store (and its swap siblings) the source lacks:
        // it takes precedence in layout detection, so a copy failing
        // part-way must not leave it to be served beside the new files.
        let (rocks_src, rocks_dst) = (src.join(ROCKS_SUBDIR), dst.join(ROCKS_SUBDIR));
        if !rocks_src.is_dir() {
            fsutil::discard_dir(&rocks_dst)?;
        }
        fsutil::sync_dir(dst)?;
        for name in &names {
            let from = src.join(name);
            if from.is_file() {
                fsutil::copy_file_atomic(&from, &dst.join(name))?;
            }
        }
        if rocks_src.is_dir() {
            fsutil::replace_dir_with_copy(&rocks_src, &rocks_dst)?;
        }
        // The reasoning rules (`reason_rule_files/`), as upstream's
        // whole-directory copy carries them.
        crate::reason::store::copy_rule_dir(src, dst)?;
        fsutil::sync_dir(dst)
    }

    /// Delete the database directory `dir` crash-safely: it is renamed aside
    /// to `<dir>.drop-old` (a name no database scan reads), the rename is
    /// made durable, and only then is the tree deleted — so neither a crash
    /// nor an error part-way leaves a half-deleted database under its live
    /// name (review durability#10). A leftover `<dir>.drop-old` of an
    /// earlier interrupted drop is removed first, also when `dir` no longer
    /// exists. Returns whether `dir` existed. Takes `dir`'s lock first
    /// (shared with one this process holds): fails, touching nothing, while
    /// another process has the database open. Once the rename is durable the
    /// database is gone: a failure deleting the moved-aside files is logged,
    /// and they go with the next drop of the name.
    pub fn drop_dir<P: AsRef<Path>>(dir: P) -> Result<bool> {
        let dir = dir.as_ref();
        let _lock = super::dirlock::DirLock::acquire_existing(dir)?;
        fsutil::discard_db_dir(dir)
    }

    /// Restore the database held in `backup` (any layout) into directory
    /// `target`, replacing whatever database `target` held. Crash-safe and
    /// validated: the backup is first copied into a staging directory beside
    /// `target` (a snapshot backup is loaded — which validates it — and saved
    /// there; an on-disk or RocksDB backup is copied file by file, see
    /// [`backup_dir`](Self::backup_dir)), the staged copy is opened to check it
    /// is a readable database, and only then is it swapped in for `target` as a
    /// whole directory (an interrupted swap is completed by the next
    /// [`open`](Self::open)). A corrupt or truncated backup therefore leaves
    /// `target` untouched. `target` is replaced as a whole, so it must be a
    /// directory dedicated to the database (as `<name>.db` is). Open the result
    /// with [`open`](Self::open).
    ///
    /// Without the `rocksdb` feature a RocksDB backup can be restored but not
    /// opened, so it is only checked for a RocksDB `CURRENT` file.
    pub fn restore_into<P: AsRef<Path>, Q: AsRef<Path>>(backup: P, target: Q) -> Result<()> {
        let target = target.as_ref();
        // A database another process serves from `target` (it holds the
        // directory lock) must not be swapped out from under it: refused,
        // and the directory held for the whole restore.
        let _lock = Database::lock_restore_target(target)?;
        let staged = Database::stage_restore(backup.as_ref(), target)?;
        Database::install_restore(&staged, target)
    }

    /// Lock directory `target` for a restore into it, before anything is
    /// staged beside it. [`restore_into`](Self::restore_into) and the
    /// server's restores hold the lock until the staged copy is installed
    /// ([`install_restore`](Self::install_restore)), so no other process opens
    /// `target` meanwhile: its open would repair the staged copy away (see
    /// [`recover_restore`](Self::recover_restore)), or serve — and acknowledge
    /// writes to — a database the swap then replaces. An interrupted earlier
    /// restore of `target` is finished here (under the lock of the directory
    /// it concerns), so a `target` that this repair recreates — moved aside
    /// by the crash — is locked too. A restore that creates the database
    /// (no `target` directory to lock) holds the lock file beside it
    /// instead, `<target>.restore-lock` ([`SideLock`]), which another
    /// process's repair of `target` takes too. Fails, staging nothing,
    /// while another process holds either lock.
    pub(crate) fn lock_restore_target(target: &Path) -> Result<RestoreLock> {
        let held = super::dirlock::DirLock::acquire_existing(target)?;
        let side = match held {
            Some(_) => None,
            None => Some(SideLock::acquire(target, RESTORE_LOCK_SUFFIX)?),
        };
        Database::recover_restore(target)?;
        let dir = match held {
            Some(lock) => Some(lock),
            None => super::dirlock::DirLock::acquire_existing(target)?,
        };
        Ok(RestoreLock {
            _dir: dir,
            _side: side,
        })
    }

    /// The first half of [`restore_into`](Self::restore_into): copy `backup`
    /// into the staging directory of `target` and validate the copy, without
    /// touching `target` itself. Returns the staged directory, to be passed to
    /// [`install_restore`](Self::install_restore) (or
    /// [`discard_staged_restore`](Self::discard_staged_restore)). The caller
    /// holds `target`'s lock from before this call until then
    /// ([`lock_restore_target`](Self::lock_restore_target)).
    pub(crate) fn stage_restore(backup: &Path, target: &Path) -> Result<PathBuf> {
        let Some(kind) = Database::storage_kind(backup) else {
            return Err(GStoreError::Database(format!(
                "'{}' does not contain a database backup",
                backup.display()
            )));
        };
        // Finish (or clean up after) an interrupted earlier restore of `target`.
        Database::recover_restore(target)?;
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            // The swap below syncs the parent; a parent created here is made
            // durable in its own parent (round-5 review follow-up of db#12).
            fsutil::create_dir_durable(parent)?;
        }
        let staged = fsutil::RESTORE_SWAP.staging(target);
        fsutil::remove_dir_if_exists(&staged)?;
        let built = (|| -> Result<()> {
            match kind {
                // Loading validates the snapshot (meta vs. contents).
                StorageKind::Snapshot => {
                    Database::load_snapshot(backup)?.save(&staged)?;
                    crate::reason::store::copy_rule_dir(backup, &staged)
                }
                _ => {
                    Database::backup_dir(backup, &staged)?;
                    remove_other_layouts(&staged, kind)?;
                    validate_restored_copy(&staged, kind)
                }
            }
        })();
        if let Err(e) = built {
            let _ = fsutil::remove_dir_if_exists(&staged);
            return Err(e);
        }
        #[cfg(test)]
        restore_probe::staged(target);
        Ok(staged)
    }

    /// The second half of [`restore_into`](Self::restore_into): swap the staged
    /// copy in for `target` (crash-safe; see [`recover_restore`](Self::recover_restore)).
    /// No process may have a database open in `target` while this runs.
    pub(crate) fn install_restore(staged: &Path, target: &Path) -> Result<()> {
        fsutil::install_staged_dir_as(staged, target, &fsutil::RESTORE_SWAP)
    }

    /// Drop a staged restore that will not be installed.
    pub(crate) fn discard_staged_restore(staged: &Path) {
        let _ = fsutil::remove_dir_if_exists(staged);
    }

    /// Complete an interrupted [`restore_into`](Self::restore_into) of directory
    /// `dir` (the staged copy had fully replaced nothing yet, or was half way
    /// through the swap), or remove its leftovers. Run by [`open`](Self::open);
    /// only the restore's own `<dir>.restore-*` siblings are ever touched.
    ///
    /// Only under the lock of the directory the swap is about: the names a
    /// crash leaves are those of a restore in progress in another process
    /// (which holds that lock), whose staged copy or moved-aside database
    /// the repair would delete. While `dir` itself is moved aside
    /// (`<dir>.restore-old`, its lock file with it), that directory's lock is
    /// taken instead. Fails, touching nothing, while another process holds it.
    pub(crate) fn recover_restore(dir: &Path) -> Result<()> {
        if !fsutil::RESTORE_SWAP.in_progress(dir) {
            return Ok(());
        }
        let aside = fsutil::RESTORE_SWAP.moved_aside(dir);
        // With neither (a restore creating the database staged or is
        // installing its copy), the lock beside `dir` that such a restore
        // holds ([`lock_restore_target`](Self::lock_restore_target)).
        let _lock = if dir.is_dir() {
            (Some(super::dirlock::DirLock::acquire(dir)?), None)
        } else if aside.is_dir() {
            (Some(super::dirlock::DirLock::acquire(&aside)?), None)
        } else {
            (None, Some(SideLock::acquire(dir, RESTORE_LOCK_SUFFIX)?))
        };
        fsutil::recover_dir_swap_as(dir, &fsutil::RESTORE_SWAP)
    }

    // ---- zipped backups (feature `zip`, see `crate::zipio`) ------------------

    /// Pack the backup directory `dir` (a [`backup`](Self::backup) or
    /// [`backup_dir`](Self::backup_dir) result) into the archive `zip`, then
    /// remove `dir` — upstream's `backup compress=true` /
    /// `gbackup -z 1`: `<db>.db_<YYYYmmddHHMMSS>.zip`, the backup's files at
    /// the archive root. `dir` is kept when packing fails. Without the `zip`
    /// feature this fails, naming the feature.
    pub fn pack_backup<P: AsRef<Path>, Q: AsRef<Path>>(dir: P, zip: Q) -> Result<()> {
        let dir = dir.as_ref();
        if !dir.is_dir() {
            return Err(GStoreError::Database(format!(
                "backup '{}' is not a directory",
                dir.display()
            )));
        }
        crate::zipio::pack_dir(dir, zip.as_ref())?;
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// Unpack the zipped backup `zip` into `scratch` (a fresh directory the
    /// caller removes afterwards) under `limits`, and return the directory
    /// holding the database: `scratch` itself (the upstream layout), or its
    /// one sub-directory when the archive wraps the backup in a directory
    /// (`zip -r x.zip lubm.db_…`). Whether that holds a database is the
    /// caller's to check ([`storage_kind`](Self::storage_kind)).
    pub fn unpack_backup(
        zip: &Path,
        scratch: &Path,
        limits: &crate::zipio::ZipLimits,
    ) -> std::result::Result<PathBuf, crate::zipio::ZipError> {
        crate::zipio::unpack(zip, scratch, limits, &|_| true)?;
        if Database::storage_kind(scratch).is_some() {
            return Ok(scratch.to_path_buf());
        }
        let entries: Vec<PathBuf> = fs::read_dir(scratch)?.flatten().map(|e| e.path()).collect();
        match entries.as_slice() {
            [only] if only.is_dir() && Database::storage_kind(only).is_some() => Ok(only.clone()),
            _ => Ok(scratch.to_path_buf()),
        }
    }

    /// [`restore_into`](Self::restore_into) from a zipped backup (`grestore
    /// x.zip`): unpacked under `limits` into `<target>.unzip-tmp` beside
    /// `target` (removed afterwards), then validated and swapped in like a
    /// backup directory. Without the `zip` feature this fails, naming it.
    pub fn restore_from_zip<P: AsRef<Path>, Q: AsRef<Path>>(
        zip: P,
        target: Q,
        limits: &crate::zipio::ZipLimits,
    ) -> Result<()> {
        let target = target.as_ref();
        if !crate::zipio::AVAILABLE {
            return Err(crate::zipio::ZipError::FeatureMissing.into());
        }
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            // Durably, as the restore's own parent (round-5 review follow-up
            // of db#12).
            fsutil::create_dir_durable(parent)?;
        }
        let mut scratch = target.as_os_str().to_owned();
        scratch.push(".unzip-tmp");
        let scratch = crate::zipio::ScratchDir::fresh(PathBuf::from(scratch))?;
        let backup = Database::unpack_backup(zip.as_ref(), scratch.path(), limits)?;
        Database::restore_into(&backup, target)
    }

    // ---- write-through hooks (called by the mutation paths) ----------------

    /// Record a persistence failure to report at the next commit point.
    pub(super) fn note_persist_error(&self, e: impl fmt::Display) {
        let mut slot = self.persist_error_slot();
        if slot.is_none() {
            *slot = Some(e.to_string());
        }
    }

    /// Write one *applied* mutation of the default graph (`graph == None`) or
    /// of a named graph through to an on-disk store (queued inside a
    /// transaction). The other layouts persist elsewhere: RocksDB default-graph
    /// triples go to RocksDB through the [`Backend`], and named-graph quads
    /// through [`persist_named_quad`](Self::persist_named_quad) *before* the
    /// in-memory graph is changed. In-memory: nothing to do. Stream mode:
    /// default-graph triples were written by id through the [`Backend::Disk`]
    /// already; a named-graph quad goes to `DiskTriples::named_op` (queued in
    /// the store's transaction, applied first at its commit).
    pub(super) fn persist_mutation(&mut self, insert: bool, graph: Option<u32>, id: IdTriple) {
        if let Some(dt) = self.store.as_disk_mut() {
            if let Some(g) = graph {
                if let Err(e) = dt.named_op(insert, g, id) {
                    self.note_persist_error(e);
                }
            }
            return;
        }
        let in_txn = self.txn.is_some();
        if let Some(sink) = sink_mut(&mut self.disk).as_mut() {
            match DiskOp::resolve(&self.dict, insert, graph, id) {
                Some(op) => sink.record(op, in_txn),
                None => sink.fail("a mutated triple references an id missing from the dictionary"),
            }
        }
    }

    /// Mirror a named-graph change to RocksDB's `gspo` CF (journaled inside a
    /// transaction). Returns `false` — the error noted for the next commit
    /// point — when the write failed; the caller must then leave the in-memory
    /// graph unchanged, so memory never holds a change RocksDB lacks (a retry
    /// then writes it again). Always `true` for the other layouts.
    #[cfg_attr(not(feature = "rocksdb"), allow(unused_variables))]
    pub(super) fn persist_named_quad(&mut self, insert: bool, graph: u32, id: IdTriple) -> bool {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks_mut() {
            // A stale undo journal blocks writes until it is cleaned up.
            if let Err(e) = rocks.heal_journal() {
                self.note_persist_error(e);
                return false;
            }
            let res = if insert {
                rocks.insert_quad(graph, id)
            } else {
                rocks.remove_quad(graph, id)
            };
            if let Err(e) = res {
                self.note_persist_error(e);
                return false;
            }
        }
        true
    }

    // ---- RocksDB transaction journal ---------------------------------------

    /// Start journaling a transaction's RocksDB writes (no-op otherwise).
    pub(super) fn rocks_begin_journal(&mut self) -> Result<()> {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks_mut() {
            return rocks.begin_journal();
        }
        Ok(())
    }

    /// Whether this is a RocksDB database journaling an open transaction.
    pub(super) fn rocks_journaling(&self) -> bool {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            return rocks.journaling();
        }
        false
    }

    /// Roll back the journaled transaction: replay its undo journal, which
    /// stays on disk until [`rocks_commit_journal_with`](Self::rocks_commit_journal_with)
    /// deletes it with the terms the rollback frees.
    pub(super) fn rocks_rollback_journal(&mut self) -> Result<()> {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks_mut() {
            return rocks.rollback_keeping_journal();
        }
        Ok(())
    }

    /// Roll back a transaction whose commit could not delete its undo
    /// journal (review gap-rocksdb-exec#5): replay the stale journal now —
    /// it stays on disk until [`rocks_commit_journal_with`](Self::rocks_commit_journal_with)
    /// deletes it with the terms the replay leaves unreferenced — so the
    /// transaction is undone instead of being committed by the next write's
    /// cleanup or undone by the next open, whichever comes first. If the
    /// replay fails the journal stays stale for replay (writes are refused;
    /// the next write or open finishes the rollback). No-op for the other
    /// layouts.
    pub(super) fn rocks_rollback_uncleared_journal(&mut self) -> Result<()> {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks_mut() {
            return rocks.rollback_uncleared_journal();
        }
        Ok(())
    }

    /// RocksDB, outside a transaction: journal the auto-commit statement
    /// about to run (a SPARQL UPDATE request, `insert_sources` /
    /// `remove_sources`), so that it is crash-atomic as a whole — a crash
    /// before [`rocks_end_statement`](Self::rocks_end_statement) undoes all
    /// of it at the next open, never a prefix, whatever its size (a
    /// disk-layout statement is crash-atomic only while its dirty pages fit
    /// the page cache; a larger one is committed in several batches, D12).
    /// While the journal
    /// records, freed ids wait for the statement's end (as in a
    /// transaction). `Ok(false)` (nothing to end) for the other layouts and
    /// inside a transaction (whose own journal records the statement); an
    /// error — a stale journal that cannot be cleaned up — before anything
    /// is applied.
    pub(super) fn rocks_begin_statement(&mut self) -> Result<bool> {
        #[cfg(feature = "rocksdb")]
        if self.txn.is_none() {
            if let Some(rocks) = self.store.as_rocks_mut() {
                rocks.begin_journal()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// End the auto-commit statement [`rocks_begin_statement`](Self::rocks_begin_statement)
    /// journaled — also when it failed part-way: what it applied stays
    /// applied, as documented for a failed statement — by deleting its
    /// journal in one batch with the `dict` CF entries of the ids it left
    /// unreferenced, then retiring those ids. Durable at the next commit
    /// point. On error the journal stays stale (writes are refused until it
    /// is deleted) and the ids stay allocated.
    pub(super) fn rocks_end_statement(&mut self) -> Result<()> {
        let dead = self.committed_dead();
        let ended = self.rocks_commit_journal_with(&dead);
        if ended.is_ok() {
            self.free_dead(dead, true);
        }
        ended
    }

    /// Run `body`, the work of an auto-commit statement that
    /// [`rocks_begin_statement`](Self::rocks_begin_statement) journaled
    /// (`journaled`), so that a panic inside it — a bug, which the servers
    /// answer with a 500 while they keep serving the database — ends the
    /// statement like a failed one before the unwind goes on: what it
    /// applied stays applied (on the disk layout the next commit point
    /// writes it too), and the journal is not left recording outside a
    /// transaction, where it would refuse every later statement and
    /// transaction ("already being journaled"), hold every freed id, and be
    /// replayed by the next open — undoing writes acknowledged after the
    /// panic. Just `body(self)` when nothing is journaled.
    pub(super) fn rocks_statement_body<T>(
        &mut self,
        journaled: bool,
        body: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if !journaled {
            return body(self);
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(self))) {
            Ok(done) => done,
            Err(panic) => {
                if self.txn.is_none() && self.rocks_journaling() {
                    let ended = self.rocks_end_statement();
                    if let Err(e) = ended.and_then(|()| self.commit_point()) {
                        crate::gs_warn!(
                            "the journal of a statement that panicked could not be deleted: {e}"
                        );
                    }
                }
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Apply the queued write-through of a committing transaction.
    pub(super) fn disk_commit_pending(&mut self) {
        if let Some(sink) = sink_mut(&mut self.disk).as_mut() {
            sink.commit_pending();
        }
    }

    /// Drop the queued write-through of a rolled-back transaction.
    pub(super) fn disk_discard_pending(&mut self) {
        if let Some(sink) = sink_mut(&mut self.disk).as_mut() {
            sink.discard_pending();
        }
    }

    /// Whether this is an on-disk (`kvstore.kv`) database, in either mode.
    pub(super) fn is_disk_backed(&self) -> bool {
        self.store.as_disk().is_some() || self.has_disk_sink()
    }

    /// Whether mutations are written through to an on-disk store by key
    /// (Materialize mode).
    pub(super) fn has_disk_sink(&self) -> bool {
        self.disk_guard().is_some()
    }

    /// The write-through sink, through its lock (see [`sink_mut`] for a
    /// poisoned lock).
    pub(super) fn disk_guard(&self) -> MutexGuard<'_, Option<DiskSink>> {
        match self.disk.lock() {
            Ok(sink) => sink,
            Err(poisoned) => {
                self.disk.clear_poison();
                let mut sink = poisoned.into_inner();
                if let Some(s) = sink.as_mut() {
                    s.fail("a panic interrupted an operation on the on-disk store");
                }
                sink
            }
        }
    }

    /// Why the on-disk (`kvstore.kv`) store of this database is broken, if it
    /// is: a write or a commit failed — in Stream mode the store refuses
    /// every statement, in Materialize mode the working set may hold changes
    /// the file does not — so every later commit point fails until the
    /// database is reopened. The text names the failure and how many changes
    /// since the last successful commit point are not durable.
    ///
    /// Such a database is retired *without* a commit point (a server's
    /// `unload`, or simply dropping it): its file is consistent through its
    /// write-ahead log, and reopening replays a complete log (so the batch of
    /// a commit that failed after its log was written survives) and drops
    /// everything else that was not committed. `None` for a healthy store
    /// and for the other layouts.
    pub fn storage_failure(&self) -> Option<String> {
        if let Some(sink) = self.disk_guard().as_ref() {
            if let Some(f) = sink.failure() {
                return Some(f);
            }
        }
        let dt = self.store.as_disk()?;
        dt.broken().map(|e| {
            format!(
                "{e}; {} change(s) since the last successful commit point are not durable",
                dt.unsynced_writes()
            )
        })
    }

    /// The pending persistence failure, through its lock (a plain value: a
    /// poisoned lock is taken over).
    fn persist_error_slot(&self) -> MutexGuard<'_, Option<String>> {
        self.persist_error.lock().unwrap_or_else(|e| {
            self.persist_error.clear_poison();
            e.into_inner()
        })
    }

    /// A commit point: make every mutation applied so far durable (commit the
    /// on-disk store's dirty pages / fsync RocksDB's WAL), then report the first
    /// persistence failure recorded since the previous commit point.
    pub(super) fn commit_point(&self) -> Result<()> {
        self.commit_point_report().0
    }

    /// [`commit_point`](Self::commit_point), and whether every failure it
    /// met was the on-disk store's flush (no RocksDB error, no recorded
    /// write error): only then can a failed commit point have left its
    /// whole batch in a write-ahead log the next open replays (see
    /// `CommitFate::Replayed`).
    pub(super) fn commit_point_report(&self) -> (Result<()>, bool) {
        let mut failure: Option<GStoreError> = None;
        let mut only_flush = true;
        // Write errors recorded before this commit point (taken first: a
        // Stream-mode store also records the error that breaks its flush,
        // which is the flush's own failure, not another one).
        let prior = self
            .persist_error_slot()
            .take()
            .or_else(|| self.store.take_write_error());
        {
            let mut disk = self.disk_guard();
            if let Some(sink) = disk.as_mut() {
                if let Err(e) = sink.flush() {
                    failure = Some(e);
                }
            }
        }
        // Stream mode: one WAL-protected flush of the applied writes (and of
        // the terms interned for them); refused once the store is broken.
        if let Some(dt) = self.store.as_disk() {
            if let Err(e) = dt.commit_point() {
                failure.get_or_insert(e);
            }
        }
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            if let Err(e) = rocks.sync_wal() {
                only_flush = false;
                failure.get_or_insert(e);
            }
            // Not `take`n: a stale journal keeps failing commit points until
            // it is cleaned up.
            if let Some(e) = rocks.journal_error() {
                only_flush = false;
                failure.get_or_insert(GStoreError::Database(format!("rocksdb: {e}")));
            }
        }
        let during = self
            .persist_error_slot()
            .take()
            .or_else(|| self.store.take_write_error());
        let recorded = prior.or(if failure.is_none() { during } else { None });
        if let Some(msg) = recorded {
            only_flush = false;
            failure.get_or_insert(GStoreError::Database(format!(
                "an update could not be persisted: {msg}"
            )));
        }
        (failure.map_or(Ok(()), Err), only_flush)
    }

    /// Intern a triple's terms (and its graph IRI) for an insert. Errs once a
    /// dictionary id space is exhausted. For a RocksDB database, brand-new
    /// dictionary terms are written to the `dict` CF *before* the triple; if
    /// that fails the insert is abandoned (`Ok(None)`) and the error is
    /// reported at the next commit point.
    pub(super) fn intern_for_insert(
        &mut self,
        t: &Triple,
        graph: Option<&str>,
    ) -> Result<Option<(Option<u32>, IdTriple)>> {
        #[cfg(feature = "rocksdb")]
        if self.store.as_rocks().is_some() {
            return self.intern_persisting_terms(t, graph);
        }
        let gid = match graph {
            Some(g) => Some(self.dict.try_intern_entity(&Term::iri(g).dict_key())?),
            None => None,
        };
        Ok(Some((gid, self.encode_triple(t)?)))
    }

    #[cfg(feature = "rocksdb")]
    fn intern_persisting_terms(
        &mut self,
        t: &Triple,
        graph: Option<&str>,
    ) -> Result<Option<(Option<u32>, IdTriple)>> {
        use crate::backend::rocks::TermSpace;
        use rocks_layout::intern_tracked;
        let mut fresh: Vec<(TermSpace, u32, String)> = Vec::new();
        let dict = &mut self.dict;
        let gid = match graph {
            Some(g) => Some(intern_tracked(
                dict,
                TermSpace::Entity,
                Term::iri(g).dict_key(),
                &mut fresh,
            )?),
            None => None,
        };
        let s = intern_tracked(dict, TermSpace::Entity, t.subject.dict_key(), &mut fresh)?;
        let p = intern_tracked(
            dict,
            TermSpace::Predicate,
            t.predicate.dict_key(),
            &mut fresh,
        )?;
        let o_space = if t.object.is_literal() {
            TermSpace::Literal
        } else {
            TermSpace::Entity
        };
        let o = intern_tracked(dict, o_space, t.object.dict_key(), &mut fresh)?;
        // Known terms whose earlier write failed are written again now.
        let mut retried: Vec<(TermSpace, u32, String)> = Vec::new();
        if !self.unpersisted_terms.is_empty() {
            let used = [
                gid.map(|g| (TermSpace::Entity, g)),
                Some((TermSpace::Entity, s)),
                Some((TermSpace::Predicate, p)),
                Some((o_space, o)),
            ];
            for (space, id) in used.into_iter().flatten() {
                let pending = self.unpersisted_terms.contains(&(space, id))
                    && !fresh
                        .iter()
                        .chain(&retried)
                        .any(|(sp, i, _)| (*sp, *i) == (space, id));
                let key = match space {
                    TermSpace::Predicate => self.dict.pred(id),
                    _ => self.dict.term(id),
                };
                if let (true, Some(key)) = (pending, key) {
                    retried.push((space, id, key.into_string()));
                }
            }
        }
        if !fresh.is_empty() || !retried.is_empty() {
            let terms: Vec<(TermSpace, u32, &str)> = fresh
                .iter()
                .chain(&retried)
                .map(|(sp, id, k)| (*sp, *id, k.as_str()))
                .collect();
            if let Some(rocks) = self.store.as_rocks() {
                // New to the store (fresh, or never written): journaled as
                // such inside a transaction or statement, so a crash before
                // the triple lets the next open free them.
                if let Err(e) = rocks.put_new_terms(&terms) {
                    // Forget the terms again, so that a retry interns them
                    // afresh and persists them: a known-but-unpersisted term
                    // would let a later triple reference an id RocksDB has no
                    // dictionary entry for.
                    for (space, _, key) in &fresh {
                        match space {
                            TermSpace::Entity => self.dict.free_entity(key),
                            TermSpace::Literal => self.dict.free_literal(key),
                            TermSpace::Predicate => self.dict.free_predicate(key),
                        };
                    }
                    self.note_persist_error(e);
                    return Ok(None);
                }
            }
            for (space, id, _) in &retried {
                self.unpersisted_terms.remove(&(*space, *id));
            }
        }
        Ok(Some((gid, IdTriple::new(s, p, o))))
    }

    /// After reasoning inserted `added` into the default graph: write the new
    /// triples through to an on-disk store (RocksDB already persisted them,
    /// terms first, see [`infer`](Self::infer)).
    pub(super) fn persist_inferred(&mut self, added: &[IdTriple]) {
        // Stream mode: the reasoner inserted them through the on-disk store.
        if self.has_disk_sink() {
            for &t in added {
                self.persist_mutation(true, None, t);
            }
        }
    }

    /// Run a reasoner over the dictionary and default graph. `run` gets the
    /// insert function to use for every inferred triple: a plain store insert,
    /// except on RocksDB, where the dictionary terms the triple uses (which the
    /// reasoner may just have interned, e.g. `rdf:type` or a rule-head
    /// constant) are written to the `dict` CF *before* the triple — the
    /// invariant every insert keeps, so a crash never leaves a persisted triple
    /// whose terms are missing. A triple whose terms cannot be persisted is not
    /// inserted (the error is reported at the next commit point).
    pub(super) fn infer<R>(&mut self, run: R) -> Vec<IdTriple>
    where
        R: FnOnce(
            &mut Dictionary,
            &mut Backend,
            &mut dyn FnMut(&Dictionary, &mut Backend, IdTriple) -> bool,
        ) -> Vec<IdTriple>,
    {
        #[cfg(feature = "rocksdb")]
        if self.store.as_rocks().is_some() {
            use crate::backend::rocks::TermSpace;
            // Terms already written during this run (re-writing one is a
            // harmless overwrite; this just avoids doing it per triple).
            let mut written: HashSet<(TermSpace, u32)> = HashSet::new();
            // Terms whose write failed: the reasoner may have interned them,
            // so the next insert that uses one must write it first.
            let mut unwritten: HashSet<(TermSpace, u32)> = HashSet::new();
            let mut failure: Option<String> = None;
            let added = run(&mut self.dict, &mut self.store, &mut |dict, store, t| {
                let terms: Vec<(TermSpace, u32, String)> = rocks_layout::terms_of(dict, &[t])
                    .into_iter()
                    .filter(|(space, id, _)| !written.contains(&(*space, *id)))
                    .collect();
                if !terms.is_empty() {
                    let borrowed: Vec<(TermSpace, u32, &str)> =
                        terms.iter().map(|(s, i, k)| (*s, *i, k.as_str())).collect();
                    let res = match store.as_rocks() {
                        Some(rocks) => rocks.put_terms(&borrowed),
                        None => Ok(()),
                    };
                    if let Err(e) = res {
                        failure.get_or_insert_with(|| e.to_string());
                        unwritten.extend(terms.iter().map(|(s, i, _)| (*s, *i)));
                        return false;
                    }
                    written.extend(terms.iter().map(|(s, i, _)| (*s, *i)));
                }
                store.insert(t)
            });
            self.unpersisted_terms.retain(|k| !written.contains(k));
            self.unpersisted_terms
                .extend(unwritten.into_iter().filter(|k| !written.contains(k)));
            if let Some(e) = failure {
                self.note_persist_error(e);
            }
            return added;
        }
        run(&mut self.dict, &mut self.store, &mut |_, store, t| {
            store.insert(t)
        })
    }

    // ---- id reclamation (see the `reclaim` module) --------------------------

    /// Whether this database's layout can persist a freed id: every layout
    /// but a `kvstore.kv` without the `FREE_IDS` feature (a pre-Phase-6 file
    /// keeps reclamation off until `gcompact --enable-reclaim`).
    pub(super) fn layout_frees_ids(&self) -> bool {
        if let Some(dt) = self.store.as_disk() {
            return dt.frees_ids();
        }
        if let Some(sink) = self.disk_guard().as_ref() {
            return sink.store.frees_ids();
        }
        true
    }

    /// Turn the free-id list on for an on-disk store (`gcompact
    /// --enable-reclaim`); nothing to do for the other layouts. Durable at
    /// the next commit point.
    pub(super) fn enable_layout_free_ids(&mut self) -> Result<()> {
        if let Some(dt) = self.store.as_disk_mut() {
            return dt.enable_reclaim();
        }
        if let Some(sink) = sink_mut(&mut self.disk).as_mut() {
            sink.store.enable_reclaim()?;
            sink.dirty = true;
        }
        Ok(())
    }

    /// Persist the free of the unreferenced terms `dead` before the dictionary
    /// retires them (not for Stream mode, see [`stream_free`](Self::stream_free)),
    /// returning the ones that may be retired:
    ///
    /// * Materialize: a key-level [`DiskOp::Free`] each (the store frees the
    ///   term's id in its own id space);
    /// * RocksDB: one `dict` CF delete batch after the triple batches (a
    ///   crash in between leaves an orphan term, which is harmless) — unless
    ///   `rocks_persisted` (the commit's journal batch deleted them). If it
    ///   fails, nothing is retired (memory keeps the terms RocksDB keeps) and
    ///   the error is reported at the next commit point;
    /// * a snapshot database: nothing now (written by the next save).
    #[cfg_attr(not(feature = "rocksdb"), allow(unused_variables))]
    pub(super) fn persist_frees(
        &mut self,
        dead: Vec<crate::dict::TermId>,
        rocks_persisted: bool,
    ) -> Vec<crate::dict::TermId> {
        let dict = &self.dict;
        if let Some(sink) = sink_mut(&mut self.disk).as_mut() {
            for t in &dead {
                if let Some(key) = dict.resolve(t.space, t.id) {
                    let op = DiskOp::Free {
                        space: t.space,
                        key: key.into_string(),
                    };
                    sink.record(op, false);
                }
            }
            return dead;
        }
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            use crate::backend::rocks::TermSpace;
            if !rocks_persisted {
                let terms: Vec<(TermSpace, u32)> = dead
                    .iter()
                    .map(|t| (rocks_layout::term_space(t.space), t.id))
                    .collect();
                if let Err(e) = rocks.delete_terms(&terms) {
                    self.note_persist_error(e);
                    return Vec::new();
                }
            }
            for t in &dead {
                self.unpersisted_terms
                    .remove(&(rocks_layout::term_space(t.space), t.id));
            }
        }
        dead
    }

    /// RocksDB: the terms of the inserts a completed journal replay undid
    /// (a rollback, or the retry finishing one a failure cut short — see
    /// `RocksStore::take_replayed`) become reclamation candidates. Taken
    /// at every call, so the store's buffer never holds more than the
    /// replays since the last statement; dropped under
    /// [`IdReclaim::Off`](super::IdReclaim::Off).
    pub(super) fn note_rocks_replayed(&mut self) {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks() {
            let replayed = rocks.take_replayed();
            if self.id_reclaim == super::IdReclaim::Immediate {
                for (space, id) in replayed {
                    self.reclaim.note(crate::dict::TermId {
                        space: rocks_layout::dict_space(space),
                        id,
                    });
                }
            }
        }
    }

    /// RocksDB: check the reclamation candidates a journal replay at open
    /// left in the store's pending range, [`PENDING_BATCH`] at a time, and
    /// free the ones nothing references: each batch leaves the range in one
    /// atomic batch with the `dict` CF entries of its dead terms
    /// (`RocksStore::settle_pending`), then the dictionary retires them.
    /// Bounded memory however many candidates a long journal left; a crash
    /// part-way keeps the rest pending for the next open. Called before the
    /// database serves anything (no transaction, no statement), so no write
    /// can re-reference a term between its check and its free. Without id
    /// reclamation the candidates are only dropped; one whose reference
    /// check fails stays allocated (`gcompact --reclaim` frees it).
    #[cfg(feature = "rocksdb")]
    pub(super) fn drain_rocks_pending(&mut self) -> Result<()> {
        loop {
            let Some(rocks) = self.store.as_rocks() else {
                return Ok(());
            };
            let batch = rocks.pending_reclaim(PENDING_BATCH)?;
            if batch.is_empty() {
                return Ok(());
            }
            let mut cands: Vec<crate::dict::TermId> = batch
                .iter()
                .map(|&(space, id)| crate::dict::TermId {
                    space: rocks_layout::dict_space(space),
                    id,
                })
                .collect();
            cands.sort_unstable();
            cands.dedup();
            let dead = if self.reclaims_ids() {
                let check = self.dead_of(&cands);
                if !check.failed.is_empty() {
                    crate::gs_warn!(
                        "id reclamation: the reference check of {} term(s) a journal replay left \
                         failed ({}); their ids stay allocated until `gcompact --reclaim`",
                        check.failed.len(),
                        check.error.as_deref().unwrap_or("a read error")
                    );
                }
                check.dead
            } else {
                Vec::new()
            };
            let frees: Vec<_> = dead
                .iter()
                .map(|t| (rocks_layout::term_space(t.space), t.id))
                .collect();
            if let Some(rocks) = self.store.as_rocks() {
                rocks.settle_pending(&batch, &frees)?;
            }
            self.free_dead(dead, true);
        }
    }

    /// Stream mode: free the unreferenced terms `dead` inside the on-disk
    /// store, by id, under its writer gate ([`DiskTriples::free_ids`]); returns
    /// how many were freed. A refusal or a write error breaks the store and is
    /// reported at the next commit point.
    pub(super) fn stream_free(&mut self, dead: &[crate::dict::TermId]) -> usize {
        let Some(backing) = self.dict.backing().cloned() else {
            return 0;
        };
        let Some(dt) = self.store.as_disk_mut() else {
            return 0;
        };
        match dt.free_ids(dead, &*backing) {
            Ok(n) => n,
            Err(e) => {
                self.note_persist_error(e);
                0
            }
        }
    }

    /// RocksDB: commit the journaled transaction (or statement), deleting
    /// the `dict` CF entries of the terms it freed (`dead`) in the same
    /// atomic batch as the journal — or delete a journal that was replayed
    /// and kept (a rollback, an open) with the terms the replay left
    /// unreferenced. Other layouts: nothing to do.
    #[cfg_attr(not(feature = "rocksdb"), allow(unused_variables))]
    pub(super) fn rocks_commit_journal_with(&mut self, dead: &[crate::dict::TermId]) -> Result<()> {
        #[cfg(feature = "rocksdb")]
        if let Some(rocks) = self.store.as_rocks_mut() {
            let terms: Vec<_> = dead
                .iter()
                .map(|t| (rocks_layout::term_space(t.space), t.id))
                .collect();
            return rocks.commit_journal_with(&terms);
        }
        Ok(())
    }
}

/// The name of the on-disk database in `dir`: the directory name without its
/// `.db` suffix.
fn disk_db_name(dir: &Path) -> String {
    dir.file_name()
        .map(|s| s.to_string_lossy().trim_end_matches(".db").to_string())
        .unwrap_or_else(|| "disk".to_string())
}

/// Whether `dict` — read from `ds` by [`DiskStore::dictionary`], which keeps
/// every stored id — holds the store's terms: no id past a space's
/// high-water mark (trailing free holes are trimmed, so the limit may be
/// lower) and the live counts equal the store's. A mismatch means a damaged
/// store; `vstree.kv` is then not trusted.
fn dictionary_aligned(dict: &Dictionary, ds: &DiskStore) -> bool {
    let limits = ds.term_limits();
    let live = [ds.entity_num(), ds.literal_num(), ds.predicate_num()];
    let counts = [dict.entity_num(), dict.literal_num(), dict.predicate_num()];
    Space::ALL.into_iter().enumerate().all(|(i, space)| {
        u64::from(dict.id_limit(space)) <= u64::from(space.first_id()) + limits[i]
            && counts[i] == live[i]
    })
}

/// Check that a restored on-disk / RocksDB copy in `dir` opens as a database.
/// Without the `rocksdb` feature a RocksDB copy cannot be opened, so it is only
/// checked for the `CURRENT` file every RocksDB directory has.
fn validate_restored_copy(dir: &Path, kind: StorageKind) -> Result<()> {
    if kind == StorageKind::RocksDb && !cfg!(feature = "rocksdb") {
        let current = dir.join(ROCKS_SUBDIR).join("CURRENT");
        return if current.is_file() {
            Ok(())
        } else {
            Err(GStoreError::Database(format!(
                "the RocksDB backup has no '{}'",
                current.display()
            )))
        };
    }
    // An on-disk copy is opened in Stream mode (memory bounded by the caches,
    // as the server that restores it may serve a database larger than its
    // RAM) and then read whole — every term and every triple, streamed, as
    // a Materialize-mode open would read them into memory — so a truncated
    // or damaged store fails here (the open alone reads only the header,
    // the statistics and the named graphs).
    let options = default_open_options().with_disk_query_mode(DiskQueryMode::Stream);
    Database::open_with(dir, &options)
        .and_then(|db| read_whole_disk_store(&db))
        .map_err(|e| GStoreError::Database(format!("the backup is not a readable database: {e}")))
}

/// Read every term and every default-graph triple of a Stream-mode
/// database's on-disk store once, keeping none of them (see
/// [`validate_restored_copy`]): an error when a page cannot be read or
/// decoded, or when the triple index disagrees with the header's count.
/// Nothing to do for another layout (its open read it all).
fn read_whole_disk_store(db: &Database) -> Result<()> {
    let Some(dt) = db.store.as_disk() else {
        return Ok(());
    };
    let ds = dt.disk_store()?;
    let mut triples = 0u64;
    ds.for_each_entity_adjacency(|_, out, _| {
        triples += out.len() as u64;
        std::ops::ControlFlow::Continue(())
    })?;
    if triples != ds.triple_count() {
        return Err(GStoreError::Database(format!(
            "its triple index holds {triples} triples, its header {}",
            ds.triple_count()
        )));
    }
    if let Some(terms) = db.dict.backing() {
        for space in [Space::Entity, Space::Literal, Space::Predicate] {
            terms.for_each(space, space.first_id(), &mut |_, _| {
                std::ops::ControlFlow::Continue(())
            })?;
        }
    }
    Ok(())
}

/// What identifies the store file `kv` in a [`SHADOW_APPLY_FILE`] marker:
/// its device and inode (a store replaced by a build, a copy or a restore —
/// renamed into place — is another file; one the reconcile patches in place
/// is the same). Off unix, where there is no such identity, every marker
/// counts.
fn store_identity(kv: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(kv).ok()?;
        Some(format!("{KV_FILE} dev={} ino={}\n", m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        fs::metadata(kv).ok().map(|_| format!("{KV_FILE}\n"))
    }
}

/// Reconcile a legacy shadow snapshot found next to `kvstore.kv` (see the
/// module docs), then retire the shadow files.
///
/// Crash-atomic (review durability#9): the store is patched in place, in as
/// many page commits as the difference needs, which changes its mtime — so
/// once the decision to apply the shadow is taken (by mtime, for a shadow a
/// legacy build wrote), it is first recorded durably in
/// [`SHADOW_APPLY_FILE`], bound to this store file. An open after a crash
/// part-way finds the marker and applies the shadow again (the difference
/// is recomputed: applying it is idempotent) instead of comparing mtimes
/// the partial commits have changed — which used to serve a mix of the two
/// states. The shadow files are retired once the store equals the shadow,
/// `store.bin` last, and the marker after them.
fn reconcile_legacy_shadow(dir: &Path, ds: &mut DiskStore) -> Result<()> {
    let shadow = dir.join(STORE_FILE);
    let marker = dir.join(SHADOW_APPLY_FILE);
    let kv = dir.join(KV_FILE);
    if !shadow.is_file() {
        // The marker of a reconcile that retired its shadow but crashed
        // before removing it.
        if marker.exists() {
            fsutil::remove_file_if_exists(&marker)?;
            fsutil::sync_dir(dir)?;
        }
        return Ok(());
    }
    let identity = store_identity(&kv);
    let pending =
        identity.is_some() && fs::read_to_string(&marker).ok().as_deref() == identity.as_deref();
    let apply = pending
        || match (mtime(&shadow), mtime(&kv)) {
            (Some(s), Some(k)) => s >= k,
            _ => false,
        };
    if apply {
        // An unreadable / inconsistent shadow cannot be trusted: keep the
        // store. (With a marker, the store already holds a part of it —
        // which only happens once the shadow was read whole before.)
        if let Ok(snap) = Database::load_snapshot(dir) {
            if !pending {
                if let Some(identity) = &identity {
                    fsutil::atomic_write(&marker, identity.as_bytes())?;
                }
            }
            apply_snapshot_to_disk(&snap, ds)?;
            ds.flush()?;
        }
    }
    for name in SNAPSHOT_FILES
        .iter()
        .copied()
        .filter(|n| *n != STORE_FILE)
        .chain(std::iter::once(STORE_FILE))
    {
        let path = dir.join(name);
        if path.is_file() {
            let _ = fs::rename(&path, fsutil::with_suffix(&path, LEGACY_SUFFIX));
        }
    }
    fsutil::sync_dir(dir)?;
    fsutil::remove_file_if_exists(&marker)?;
    fsutil::sync_dir(dir)
}

/// Make the disk store's default and named graphs equal those of `snap`.
/// Idempotent: the difference is computed from what the store holds now.
fn apply_snapshot_to_disk(snap: &Database, ds: &mut DiskStore) -> Result<()> {
    // The reconcile crash test's hook (read once per reconcile).
    let park_after: Option<usize> = std::env::var(SHADOW_PARK_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok());
    let mut changes = 0usize;
    let mut changed = |ds: &mut DiskStore| -> Result<()> {
        changes += 1;
        if park_after == Some(changes) {
            ds.flush()?;
            fsutil::park_for_crash_test(
                SHADOW_PARK_ENV,
                &format!("after {changes} changes of a legacy-shadow reconcile"),
            );
        }
        Ok(())
    };
    let disk_dict = ds.dictionary()?;
    let disk_triples: HashSet<KeyTriple> = ds
        .iter_all()?
        .into_iter()
        .filter_map(|t| key_triple(&disk_dict, t))
        .collect();
    let snap_triples: HashSet<KeyTriple> = snap
        .store
        .iter_all()
        .into_iter()
        .filter_map(|t| key_triple(&snap.dict, t))
        .collect();
    for (s, p, o, lit) in disk_triples.difference(&snap_triples) {
        ds.delete_keys(s, p, o, *lit)?;
        changed(ds)?;
    }
    for (s, p, o, lit) in snap_triples.difference(&disk_triples) {
        ds.insert_keys(s, p, o, *lit)?;
        changed(ds)?;
    }

    let quad = |dict: &Dictionary, g: u32, t: IdTriple| -> Option<KeyQuad> {
        let (s, p, o, lit) = key_triple(dict, t)?;
        Some((dict.term(g)?.into_string(), s, p, o, lit))
    };
    let disk_quads: HashSet<KeyQuad> = ds
        .quads()?
        .into_iter()
        .filter_map(|(g, t)| quad(&disk_dict, g, t))
        .collect();
    let snap_quads: HashSet<KeyQuad> = snap
        .named
        .iter()
        .flat_map(|(&g, st)| st.iter_all().map(move |t| (g, t)))
        .filter_map(|(g, t)| quad(&snap.dict, g, t))
        .collect();
    for (g, s, p, o, lit) in disk_quads.difference(&snap_quads) {
        ds.delete_quad_keys(g, s, p, o, *lit)?;
        changed(ds)?;
    }
    for (g, s, p, o, lit) in snap_quads.difference(&disk_quads) {
        ds.insert_quad_keys(g, s, p, o, *lit)?;
        changed(ds)?;
    }
    Ok(())
}

/// Test-only instrument of a restore's staging: for a watched target,
/// whether another process could have locked it (and so opened it) while a
/// backup was staged beside it — the window in which its open repairs the
/// staged copy away, or serves a database the swap then replaces.
#[cfg(test)]
pub(crate) mod restore_probe {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    use crate::db::dirlock::LOCK_FILE;

    /// The watched targets, and for each staging of one: whether its lock was
    /// free to another process then.
    static WATCHED: Mutex<Vec<(PathBuf, Vec<bool>)>> = Mutex::new(Vec::new());

    /// Watch the restores into `target`.
    pub(crate) fn watch(target: &Path) {
        let mut w = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        w.retain(|(t, _)| t != target);
        w.push((target.to_path_buf(), Vec::new()));
    }

    /// For each restore into `target` staged since [`watch`]: whether
    /// another process could have taken `target`'s lock then.
    pub(crate) fn lock_was_free(target: &Path) -> Vec<bool> {
        let w = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        w.iter()
            .find(|(t, _)| t == target)
            .map(|(_, seen)| seen.clone())
            .unwrap_or_default()
    }

    /// Called by `stage_restore` once a backup is staged for `target`.
    pub(super) fn staged(target: &Path) {
        let mut w = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, seen)) = w.iter_mut().find(|(t, _)| t == target) {
            seen.push(free_to_another_process(target));
        }
    }

    /// Whether `<dir>/LOCK` can be locked through a new open file
    /// description — as another process would take it — right now (released
    /// at once). When there is no directory, the lock file beside it that a
    /// restore creating the database holds (`true` when there is none).
    fn free_to_another_process(dir: &Path) -> bool {
        let opened = if dir.is_dir() {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(LOCK_FILE))
        } else {
            let mut side = dir.as_os_str().to_owned();
            side.push(super::RESTORE_LOCK_SUFFIX);
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(side)
        };
        let Ok(file) = opened else {
            return true;
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                true
            }
            Err(_) => false,
        }
    }
}

/// RocksDB layout helpers: dictionary (de)serialization into the `dict` CF and
/// migration of databases written by older builds.
#[cfg(feature = "rocksdb")]
mod rocks_layout {
    use std::collections::{BTreeMap, HashSet};
    use std::path::Path;
    use std::sync::Arc;

    use super::{fsutil, Meta, DICT_FILE, LEGACY_SUFFIX, META_FILE, NAMED_FILE};
    use crate::backend::rocks::{RocksStore, TermSpace};
    // The `meta` CF keys and layout marker, shared with the bulk build's
    // writer (`bulk::rocks_sink`) so the two can never drift apart.
    pub(super) use crate::backend::rocks::{
        LAYOUT_VERSION, META_LAYOUT_KEY as LAYOUT_KEY, META_NAME_KEY as NAME_KEY,
    };
    use crate::dict::{Dictionary, Space};
    use crate::error::{GStoreError, Result};
    use crate::model::id::{is_literal_id, LITERAL_FIRST_ID};
    use crate::model::IdTriple;
    use crate::store::{MutableStore, TripleSource, TripleStore};

    pub(super) fn dir_name(dir: &Path) -> String {
        dir.file_name()
            .map(|s| s.to_string_lossy().trim_end_matches(".db").to_string())
            .unwrap_or_else(|| "rocksdb".to_string())
    }

    /// Intern `key` in `space`, recording it in `fresh` if it was new.
    pub(super) fn intern_tracked(
        dict: &mut Dictionary,
        space: TermSpace,
        key: String,
        fresh: &mut Vec<(TermSpace, u32, String)>,
    ) -> Result<u32> {
        let known = match space {
            TermSpace::Entity => dict.entity_id(&key),
            TermSpace::Literal => dict.literal_id(&key),
            TermSpace::Predicate => dict.predicate_id(&key),
        };
        if let Some(id) = known {
            return Ok(id);
        }
        let id = intern(dict, space, &key)?;
        fresh.push((space, id, key));
        Ok(id)
    }

    fn space_of(obj: u32) -> TermSpace {
        if is_literal_id(obj) {
            TermSpace::Literal
        } else {
            TermSpace::Entity
        }
    }

    /// Every live dictionary term as `(space, id, key)` (entities, literals,
    /// then predicates, each in id order). The dictionary of a RocksDB
    /// database is in memory (plan D4).
    pub(super) fn dict_entries(dict: &Dictionary) -> Vec<(TermSpace, u32, &str)> {
        [
            (Space::Entity, TermSpace::Entity),
            (Space::Literal, TermSpace::Literal),
            (Space::Predicate, TermSpace::Predicate),
        ]
        .into_iter()
        .flat_map(|(space, ts)| {
            dict.entries_in(space)
                .into_iter()
                .map(move |(id, k)| (ts, id, k))
        })
        .collect()
    }

    /// The terms `(space, id, key)` the triples in `added` use, de-duplicated.
    pub(super) fn terms_of(dict: &Dictionary, added: &[IdTriple]) -> Vec<(TermSpace, u32, String)> {
        let mut seen: HashSet<(TermSpace, u32)> = HashSet::new();
        let mut out = Vec::new();
        for t in added {
            for (space, id) in [
                (TermSpace::Entity, t.sub),
                (TermSpace::Predicate, t.pred),
                (space_of(t.obj), t.obj),
            ] {
                if !seen.insert((space, id)) {
                    continue;
                }
                let key = match space {
                    TermSpace::Predicate => dict.pred(id),
                    _ => dict.term(id),
                };
                if let Some(k) = key {
                    out.push((space, id, k.into_string()));
                }
            }
        }
        out
    }

    /// The RocksDB term space of a dictionary space.
    pub(super) fn term_space(space: Space) -> TermSpace {
        match space {
            Space::Entity => TermSpace::Entity,
            Space::Literal => TermSpace::Literal,
            Space::Predicate => TermSpace::Predicate,
        }
    }

    /// The dictionary space of a RocksDB term space.
    pub(super) fn dict_space(space: TermSpace) -> Space {
        match space {
            TermSpace::Entity => Space::Entity,
            TermSpace::Literal => Space::Literal,
            TermSpace::Predicate => Space::Predicate,
        }
    }

    /// Rebuild the in-memory dictionary from the `dict` CF, keeping every id
    /// exactly as stored ([`Dictionary::from_shared`]). Gaps (ids freed by
    /// reclamation, or interned but never used by a persisted triple) become
    /// free ids; a term stored under two ids is refused.
    ///
    /// Every id is checked against its space's bound
    /// ([`ENTITY_ID_LIMIT`](crate::dict::ENTITY_ID_LIMIT) and the others)
    /// *before* its slot is allocated, and the slots are reserved fallibly:
    /// one corrupt entry with an id near `u32::MAX` used to size a vector of
    /// ~100 GB and abort the process (review db#18); it now fails the open
    /// as a corrupt dictionary.
    pub(super) fn dictionary_from_terms(
        terms: Vec<(TermSpace, u32, Arc<str>)>,
    ) -> Result<Dictionary> {
        use crate::dict::{ENTITY_ID_LIMIT, LITERAL_INDEX_LIMIT, PREDICATE_ID_LIMIT};
        let mut slots: [Vec<Option<Arc<str>>>; 3] = Default::default();
        for (space, id, key) in terms {
            let (i, first, limit) = match space {
                TermSpace::Entity => (0, 0, ENTITY_ID_LIMIT),
                TermSpace::Literal => (1, LITERAL_FIRST_ID, LITERAL_INDEX_LIMIT),
                TermSpace::Predicate => (2, 0, PREDICATE_ID_LIMIT),
            };
            let Some(index) = id.checked_sub(first) else {
                return Err(GStoreError::Database(format!(
                    "corrupt RocksDB dictionary: literal id {id} below the literal range"
                )));
            };
            if index >= limit {
                return Err(GStoreError::Database(format!(
                    "corrupt RocksDB dictionary: {} id {id} is beyond its id space",
                    dict_space(space).name()
                )));
            }
            let v = &mut slots[i];
            if (index as usize) < v.len() {
                return Err(GStoreError::Database(format!(
                    "corrupt RocksDB dictionary: id {id} stored out of order"
                )));
            }
            let grow = index as usize + 1 - v.len();
            if v.try_reserve(grow).is_err() {
                return Err(GStoreError::Database(format!(
                    "corrupt RocksDB dictionary: {} id {id} leaves a gap of {} ids that \
                     cannot be allocated",
                    dict_space(space).name(),
                    grow - 1
                )));
            }
            v.resize(index as usize, None);
            v.push(Some(key));
        }
        let [ent, lit, pred] = slots;
        Dictionary::from_shared(ent, lit, pred)
            .map_err(|e| GStoreError::Database(format!("corrupt RocksDB dictionary: {e}")))
    }

    /// Intern `key` in `space`, erring (instead of corrupting ids) once that
    /// id space is exhausted.
    fn intern(dict: &mut Dictionary, space: TermSpace, key: &str) -> Result<u32> {
        match space {
            TermSpace::Entity => dict.try_intern_entity(key),
            TermSpace::Literal => dict.try_intern_literal(key),
            TermSpace::Predicate => dict.try_intern_predicate(key),
        }
    }

    pub(super) fn named_from_quads(quads: Vec<(u32, IdTriple)>) -> BTreeMap<u32, TripleStore> {
        let mut grouped: BTreeMap<u32, Vec<IdTriple>> = BTreeMap::new();
        for (g, t) in quads {
            grouped.entry(g).or_default().push(t);
        }
        grouped
            .into_iter()
            .map(|(g, ts)| {
                let mut st = TripleStore::new();
                MutableStore::bulk_load(&mut st, ts);
                (g, st)
            })
            .collect()
    }

    /// Migrate a RocksDB database written by an older build — dictionary in a
    /// `dict.bin` snapshot, named graphs in `named.bin`, name in `meta.bin` —
    /// into the column families, then retire those files as `*.legacy`.
    pub(super) fn migrate_legacy(
        dir: &Path,
        rocks: &RocksStore,
    ) -> Result<(Dictionary, BTreeMap<u32, TripleStore>, String)> {
        let dict: Dictionary = fsutil::read_bincode(&dir.join(DICT_FILE)).map_err(|e| {
            GStoreError::Database(format!(
                "RocksDB database at '{}' has no dictionary (neither a `dict` column family \
                 nor a readable dict.bin): {e}",
                dir.display()
            ))
        })?;
        let meta: Option<Meta> = fsutil::read_bincode(&dir.join(META_FILE)).ok();
        // As for a snapshot: only a missing named.bin means "no named graphs";
        // an unreadable one stops the migration before anything is retired
        // (review db#1 / robust#4).
        let named = super::Database::read_named_graphs(dir)?;
        if meta.as_ref().map(|m| m.triple_num) != Some(rocks.triple_count()) {
            // The old build applied updates to RocksDB but saved its dictionary
            // only on an explicit save; triples with terms it never saved cannot
            // be decoded.
            let dangling = rocks
                .iter_all()
                .into_iter()
                .filter(|t| {
                    dict.term(t.sub).is_none()
                        || dict.pred(t.pred).is_none()
                        || dict.term(t.obj).is_none()
                })
                .count();
            if dangling > 0 {
                return Err(GStoreError::Database(format!(
                    "RocksDB database at '{}' (written by an older build) holds {dangling} \
                     triple(s) whose dictionary terms were never saved; it cannot be opened \
                     safely",
                    dir.display()
                )));
            }
        }
        rocks.replace_dictionary(dict_entries(&dict))?;
        for (&g, st) in &named {
            for t in st.iter_all() {
                rocks.insert_quad(g, t)?;
            }
        }
        let name = meta.map(|m| m.name).unwrap_or_else(|| dir_name(dir));
        rocks.put_meta(NAME_KEY, name.as_bytes())?;
        rocks.put_meta(LAYOUT_KEY, LAYOUT_VERSION)?;
        rocks.flush()?;
        for file in [DICT_FILE, META_FILE, NAMED_FILE] {
            let path = dir.join(file);
            if path.is_file() {
                let _ = std::fs::rename(&path, fsutil::with_suffix(&path, LEGACY_SUFFIX));
            }
        }
        Ok((dict, named, name))
    }
}
