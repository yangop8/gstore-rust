# perf-layout-scan — RocksDB and disk-Stream scan overheads

## Changelog
- No answer and no row order changes: every scan visits the same keys in
  the same order, and every computed term gets the same id (a stored
  term's, else a synthetic one) as before, on every layout, with the Top-K
  options on or off.
- Query performance (RocksDB): prefix scans of the `spo`, `pos`, `osp` and
  `stats` column families (the query path) no longer create an iterator
  each. They lease an idle iterator of that column family from a per-store
  pool and give it back when they end; a scan that finds none creates one.
  A pooled iterator has no upper bound and a skip limit of 256 deleted or
  overwritten keys per step (`max_skippable_internal_keys`): a step that
  would skip more stops with `Incomplete`, and the scan resumes after the
  last key it visited (that key followed by `0x00`; the store uses the
  bytewise comparator) on a fresh iterator bounded by the prefix's
  successor — the iterator every scan used before. A scan of a whole
  column family (an empty prefix: `iter_all`, e.g. `ASK { ?s ?p ?o }`,
  `COUNT(DISTINCT ?p)` over every triple, a `FILTER EXISTS` over every
  triple) still takes a fresh iterator and keeps no per-key bookkeeping, as
  before; so do the scans of the other column families (dictionary,
  journal, named graphs, metadata).
- RocksDB pool invalidation and retirement: every write batch, metadata
  write, `flush` (before and after it), SST ingestion and closing the store
  bump the pool's generation and empty the pool, so no scan starts on a
  view older than the last change. An iterator is tagged with the
  generation read before it was created; one given back with an older tag —
  also by a scan that raced an invalidation — is dropped, never leased, and
  so is one whose scan failed a read (a damaged block, an I/O error). The
  pool keeps at most 64 idle iterators (one given back to a full pool is
  dropped), and every pooled scan first retires the idle iterators created
  more than one second ago. Known effect: between writes an idle iterator
  pins the RocksDB version it was created on, so table files compaction has
  replaced stay on disk until the pool is next emptied (any of the changes
  above, or close) or a pooled scan runs more than a second after that
  iterator's creation. Round 1 also saw a higher end-of-run server RSS on
  RocksDB with the pool (cause not established); in this round the
  end-of-run RSS was the base's within 0.1 % in two comparisons and 1–2 %
  (27–51 MiB) higher in two (figures under "Measured numbers").
- Query performance (Stream mode): the out-of-core dictionary now
  remembers keys its `*2id` trees do not hold — typically a value a query
  computes per row (`BIND`, a function's answer) and turns into an id — in
  a bounded absent-key cache, so a repeated computed value no longer costs
  a B+tree descent per row. An entry is valid only at the pager write
  generation it was read at (read under the pager's read guard): any page
  write (a term interned by any path, a triple written) and any rolled-back
  operation invalidates it, so a term written since is never reported
  absent. Interning neither probes nor fills the cache. Admission: while a
  space's cache has room every absence is cached; once it is full (within
  one shard's share of its budget) an absence is cached only on its key's
  second miss since the space's doorkeeper (a 64 Ki-bit first-sighting
  filter, cleared when half full) was last cleared — so a query whose
  computed keys are all different does not pay an insert and an eviction
  per row (without it such a query was 9–12 % slower than the base).
- Memory budget (Stream mode): the dictionary's string → id share of
  `dict_cache_mb` (one fifth, 16 MiB of the default 80) is now split three
  to one between found keys (12 MiB) and absent keys (4 MiB); the absent
  share is divided per space (literals three quarters, entities and
  predicates an eighth each). The total is unchanged; the three
  doorkeepers add a fixed 24 KiB (8 KiB per space) outside it.
- `CacheStats` (`Dictionary::cache_stats`): on an out-of-core dictionary
  `key_entries`, `key_bytes` and `key_budget` cover both key caches (found
  and absent keys); `evictions` includes the absent-key cache's;
  `hits` / `misses` stay one per look-up of the term and key caches (a
  look-up answered by the absent-key cache counts as a key-cache miss). No
  field was added or removed.
- Fixed (pre-existing): `RUSTDOCFLAGS='-D warnings' cargo doc -p gstore
  --no-deps --features rocksdb` failed with four errors — the
  `backend::rocks` module docs linked the crate-private `SEEK_RUN` and gave
  `note_read_error` a redundant explicit target, and the `backend` module
  carried docs both on its declaration in `lib.rs` and in its own file, so
  its links to `TripleSource` and `MutableStore` were reported redundant
  (without a span). The module is now documented in one place.
- New tests: `tests/rocksdb_pooled_scans.rs` (feature `rocksdb`; a seeded
  run of `INSERT DATA`, `DELETE DATA`, whole-subject `DELETE WHERE` churn,
  committed and rolled-back transactions and memtable flushes on a RocksDB
  and an in-memory database, ten queries compared after every step — as a
  multiset, in order where the query orders — and on RocksDB with
  `TopKOptions::ALL` vs `NONE` in order); `tests/stream_absent_terms.rs`
  (computed literal and IRI keys on a Stream database vs an in-memory one
  across `INSERT DATA`, a rolled-back and a committed transaction,
  `DELETE DATA`, `reclaim_unused` and re-insertion, each query asked three
  times in a row); unit tests in `src/backend/rocks.rs` (reuse and
  invalidation by every kind of write, a stale give-back, the 64-iterator
  bound and the one-second retirement, deletion runs of 768 keys across
  memtables and table files, an over-long key inside a pooled range, a
  whole-column-family scan leasing nothing) and
  `src/kvstore/disk_dict.rs` (absent keys cached until a page changes,
  including a failed intern's rollback and an intern by the store sharing
  the pager; an absence read before a racing write not cached past it;
  interning leaves the cache alone).
- New tests (review): in `src/backend/rocks.rs`, random insert and delete
  runs (up to 700 keys of one `(s, p)`, 300 of one `(p, o)`, whole
  subjects) with flushes, every list a query reads compared in order with
  the in-memory store after each step (at least 50 resumed scans); six
  reader threads sharing one store; a damaged table-file block read
  through pooled iterators (only the scans that reach it fail, the same
  ones twice, and their iterators leave the pool); SPARQL over resumed
  pooled scans — nested `OPTIONAL`, `UNION` branches leaving a variable
  unbound, `VALUES` with unknown terms, a literal and an IRI of the same
  text, predicate variables, named graphs, `DISTINCT`, `ORDER BY` ties with
  `LIMIT`/`OFFSET`, `ASK`, `EXISTS`, `GROUP BY` — against the in-memory
  store with top-k on and off, through deletions in memtables, table files
  and rolled-back and committed transactions. In `src/dict/cache.rs`, a
  full absent-key cache admits a key on its second miss only; in
  `src/kvstore/disk_dict.rs`, readers caching absences while another
  backend on the same pager interns the keys never miss an interned key.

## GAP_PLAN status line
none

## Docs notes
- README.md, `dict_cache_mb` row of the `[storage]` table: "four fifths id
  → term, one fifth term → id" — add that the term → id fifth is split
  three to one between found keys and keys remembered as absent.
- docs/STORAGE_BACKEND.md, Stream-mode configuration line (`dict_cache_mb`)
  and the "有界缓存" bullet (`TermCache` / `KeyCache`, 16 MiB): the key
  budget is now `KeyCache` 12 MiB + absent-key cache 4 MiB (by default),
  the absent-key cache follows the pager's write generation (any page write
  or rollback empties it), `intern` does not use it, and once full it
  admits an absence on the key's second miss only (doorkeeper, 8 KiB per
  space outside the budget).
- docs/STORAGE_BACKEND.md, RocksDB "读" bullet ("有界的 raw iterator 扫描"):
  prefix scans of the triple orderings and the `stats` CF lease pooled,
  unbounded iterators with a skip limit of 256 (resume on a bounded
  iterator after `Incomplete`); whole-column-family scans (`iter_all`) and
  the other column families' scans still take a fresh iterator, as before;
  an iterator whose scan failed a read is dropped; the invalidation and
  retirement rules and the pinning effect as in the Changelog bullets
  above.
- docs/DEPLOY.md (RocksDB operations): disk space — between writes, table
  files that compaction replaced can stay on disk while an idle pooled
  iterator pins them (released by the next write, close, or a pooled scan
  more than one second after that iterator's creation).

## Measured numbers
Tool: the kit's `devcheck.py` (one server per run, query cache off, warm
medians, every answer checked against the kit's expected answers: no run
below had a mismatch or an error). Machine: 4 CPUs, shared with other
agents' jobs (each figure's load average is in its devcheck output; noted
below). Times are warm medians in ms, base → branch.

**Review re-measurement (the final code, 2026-12-14).** Base: `f585d65`,
branch: this package's final code, both built in the same session with
`cargo +1.99.1 build --release --locked -p gstore --bins --features
rocksdb` (rustc 1.99.1); the kit's 1.89 baseline binaries
(`/home/user/imdb-bench/bin-baseline`, outside the repository) were run in
the same sessions for reference.

RocksDB, targeted (`devcheck BIN q06 q08 q14 q17 q18 x02 x06 x07 q12 a01
--rocks --warm 3`, branch then base, load 1.0): q06 2684 → 1437 (1.87×),
q08 3200 → 1869 (1.71×), q14 1537 → 943 (1.63×), q17 4732 → 2818 (1.68×),
q18 2406 → 1159 (2.08×), x02 2227 → 1109 (2.01×), x06 1406 → 711 (1.98×),
x07 423 → 209 (2.02×); q12 667 → 654 and a01 (`ASK { ?s ?p ?o }`, a
whole-store scan, not pooled) 3503 → 3636: equal within the run-to-run
spread. End VmHWM / VmRSS: base 2461.0 / 2137.2 MiB, branch 2461.1 /
2137.4 MiB. An earlier session of the same set (the code before the
review's two changes, which do not touch the successful scan path;
alternating base, branch, 1.89 baseline, branch, base at load 1–2) gave
the same picture (q06 2714 / 2555 → 1367 / 1445, 1.89 baseline 2661; q17
4486 / 4513 → 2790 / 2760, 1.89 baseline 4637) with end VmHWM / VmRSS
base 2458.8 / 2135.2 and 2457.9 / 2134.1 MiB, branch 2509.6 / 2185.7 and
2484.9 / 2161.2 MiB (27–51 MiB higher; cause not established).

RocksDB, the q02 shape (`q02 x12 x13`: a director's films, their titles
and `OPTIONAL` rating; `--rocks --warm 9`, three alternating base/branch
pairs, load 4 → 1.5): q02 298 / 286 / 273 → 296 / 309 / 297, x12 290 /
286 / 278 → 318 / 300 / 301, x13 296 / 293 / 278 → 314 / 324 / 305 — the
branch 5–9 % slower. With glibc's dynamic mmap threshold fixed for both
builds (`MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072`, two
pairs, load ~5) the difference was gone: q02 289 / 296 → 295 / 278, x12
284 / 276 → 301 / 270, x13 285 / 303 → 287 / 295. The RocksDB part of
these queries is one long scan of a predicate's POS range (on a pooled
iterator) and a few hundred short scans; long pooled scans are not slower
elsewhere (q12, a full POS range scan of a larger predicate: 667 → 654). This
points at allocator behaviour rather than the scans, but the cause is not
established.

RocksDB `--all` (`devcheck BIN --all --rocks --warm 1`, branch at load
1.2 then base at load 4–7 while other jobs built): 38 OK each. Faster:
q06 1.58×, q08 1.68×, q14 1.46×, q17 1.70×, q18 2.03×, x01 1.49×, x02
1.99×, x06 2.02×, x07 2.01×; every other query within ±12 % (q02 0.89×,
x12 0.93×, x13 0.91×: the shape above; a03 145260 → 147102, x08 15642 →
16036, x10 11353 → 10312). End VmHWM / VmRSS: base 7240.8 / 4183.4 MiB,
branch 7242.0 / 4184.7 MiB.

Stream, targeted (`devcheck BIN q06 q08 q12 q17 q20 --sparql S1 --sparql
S2 --sparql S3 --mode stream --warm 5`, base, branch, base, branch, load
1.0–1.5). S1–S3 are review shapes over the kit's data, outside the
repository: S1 binds, for every row of a large string-valued predicate,
the string with a fixed suffix appended and joins it back to that
predicate, counting the rows (one look-up of a different absent key per
row: the absent-key cache's worst case); S2 does the same with a key built
from a small-domain integer predicate (few distinct absent keys, each
looked up many times); S3 binds a number computed from an integer
predicate per row and counts it. q08 1486 / 1477 → 1305 / 1331
(1.12×), S2 3787 / 3772 → 1608 / 1591 (2.36×), S3 1105 / 1104 → 731 / 722
(1.52×), S1 7446 / 7363 → 7494 / 7632 (+1–4 %); q06 852 / 838 → 839 /
854, q12 388 / 376 → 400 / 395, q17 1713 / 1653 → 1707 / 1749, q20 0.623
/ 0.654 → 0.907 / 0.730: within the spread of the base's own runs (q17
1586–1713 ms over this session's four base runs; q20 is sub-millisecond).
Without the review's doorkeeper (the implementation's binary, the same
session, two pairs, load 1–3) S1 was 6845 / 6914 → 7673 / 7529 (9–12 %
slower), S2 2.45×, S3 1.5×, q08 1.10–1.14×.

Stream `--all` (`devcheck BIN --all --mode stream --warm 1`, branch then
base, load 1.0 and 1.7): 38 OK each; q08 1496 → 1367, q12 601 → 514, x01
25.6 → 22.1; the others within ±12 % except single sub-millisecond
samples (q01, q03, x04) and x03 728 → 852, a05 2.16 → 2.52, which a
re-check (`x03 x04 q01 q03 a05 q10 --mode stream --warm 7`, two pairs,
load 1.7–2.8) put level: x03 579 / 566 → 536 / 576, a05 1.25 / 1.36 →
1.27 / 1.35, x04 0.205 / 0.184 → 0.179 / 0.205. End VmHWM / VmRSS: base
5444.3 / 2386.9 MiB, branch 5460.3 / 2402.8 MiB (+16 MiB; the absent-key
cache is at most 4 MiB of it).

**The implementation's runs (2026-12-13/14, before the review).** Same
method (base and branch built with rustc 1.99.1 in one session; load 1–9).
RocksDB targeted, two pairs: q06 2817 → 1405 and 2649 → 1368, q08 3236 →
1849 and 3093 → 1860, q14 1593 → 989 and 1404 → 992, q17 5122 → 2811 and
4580 → 2879, q18 2512 → 1197 and 2380 → 1200, x02 2471 → 1096 and 2241 →
1133, x06 1506 → 697 and 1470 → 709, x07 437 → 213 and 428 → 210; q12,
q20, a01, a04, x08, x10, x11 level. RocksDB `--all`: 38 OK each, end
VmHWM / VmRSS base 7240.3 / 4182.9 MiB, branch 7239.1 / 4181.5 MiB. Stream
q08 1.07–1.29× faster in every comparison; Stream `--all` 38 OK each.

A regression the implementation found and fixed: its first version leased
a pooled iterator for whole-store scans too, through a non-generic scan
loop (`&mut dyn FnMut` visitor) that compared every key with the empty
prefix (`bcmp`, a quarter of the profile's samples): RocksDB a01 (`ASK {
?s ?p ?o }`) went from 3891 / 3968 / 4059 to 6819 / 7243 / 7355 ms (three
alternating pairs), and a01, a03, a04, x04, x08, x10 and x11 were
0.53–0.75× in an `--all` run. The loop is generic and inlined again and
skips an empty prefix (64aeae6), and a whole-column-family scan takes a
fresh iterator and records no last key (6ab154e): a01 is level since
(3498 / 3406 → 3382 / 3330 and 3503 → 3636 in the review's sessions).

## Requests/Not yet
- Not met / not contained here: RocksDB q12 (`SELECT (COUNT(*) …)` over one
  predicate: a full POS range scan of the predicate whose cost is reading
  the keys, not creating iterators) — it is the perf-agg package's exact
  `COUNT(*)` from the store's per-predicate counter. Stream q17 and most of
  Stream q08: profiles (gdb stack sampling, base build) put 18 of 30 q17
  samples (48 of 59 in a second profile) and ~45% of q08's in `pread` of
  SPO leaf pages through `try_o_by_sp` → `spo_range` → `read_page_shared`,
  i.e. page-cache misses under the default 16 MiB `disk_cache_mb`, not
  dictionary look-ups as round 1 assumed; the remaining dictionary share of
  q08 (~25% of samples, the per-row `BIND` key look-up) is what the
  absent-key cache addresses. A larger page cache or SPO leaf prefetch for
  runs of `o_by_sp` probes is outside this package (Stream page cache
  sizing / the stream-scan package). Stream q09 is the vs-seed package's;
  Stream q09 and q20, which round 1 listed as not met, measured at or below
  the snapshot layout's figures of the kit's baseline run in this round's
  base (q09 7–18 ms, q20 0.35–0.58 ms; snapshot 64.2 and 0.515 ms), so
  nothing was changed for them.
- For the integrator: the stream-scan package adds RocksDB `for_each_*`
  scan overrides; routed through `RocksStore::try_scan` they lease pooled
  iterators too (the other entry points — `raw_iter` and the SPO seeks of
  `so_by_p` — still create a fresh iterator per call).
- The pool's `created` / `reused` / `resumed` counters are test-only (no
  API); exposing them (e.g. in server stats) would be an API addition left
  for later.
- To re-check on a quiet machine: RocksDB q02, x12 and x13 were 5–9 %
  slower than the base in the review's three alternating pairs and level
  with glibc's mmap threshold fixed for both builds; the cause (allocator
  behaviour around the pooled iterators' pinned blocks is the likeliest)
  is not established (see "Measured numbers"). Stream q17, which the
  implementation measured up to 12 % slower, was level in the review's
  four runs.
- RocksDB end RSS was the base's within 0.1 % in two comparisons and
  27–51 MiB higher in two; idle pooled iterators keep the data blocks
  and the store state (memtables, files) they were created on until they
  are retired, but whether that is the difference was not established.
- The absent-key cache's doorkeepers (3 × 8 KiB) are outside the
  `dict_cache_mb` budget; making them part of it is left for later.
