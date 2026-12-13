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
  also by a scan that raced an invalidation — is dropped, never leased. The
  pool keeps at most 64 idle iterators (one given back to a full pool is
  dropped), and every pooled scan first retires the idle iterators created
  more than one second ago. Known effect: between writes an idle iterator
  pins the RocksDB version it was created on, so table files compaction has
  replaced stay on disk until the next write, close, or pooled scan more
  than a second after that iterator's creation. Round 1 also saw a higher
  end-of-run server RSS on RocksDB with the pool (cause not established);
  in this round's runs the end-of-run RSS was not higher than the base's
  (figures under "Measured numbers").
- Query performance (Stream mode): the out-of-core dictionary now
  remembers keys its `*2id` trees do not hold — typically a value a query
  computes per row (`BIND`, a function's answer) and turns into an id — in
  a bounded absent-key cache, so a repeated computed value no longer costs
  a B+tree descent per row. An entry is valid only at the pager write
  generation it was read at (read under the pager's read guard): any page
  write (a term interned by any path, a triple written) and any rolled-back
  operation invalidates it, so a term written since is never reported
  absent. Interning neither probes nor fills the cache.
- Memory budget (Stream mode): the dictionary's string → id share of
  `dict_cache_mb` (one fifth, 16 MiB of the default 80) is now split three
  to one between found keys (12 MiB) and absent keys (4 MiB); the absent
  share is divided per space (literals three quarters, entities and
  predicates an eighth each). The total is unchanged.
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
  or rollback empties it), and `intern` does not use it.
- docs/STORAGE_BACKEND.md, RocksDB "读" bullet ("有界的 raw iterator 扫描"):
  prefix scans of the triple orderings and the `stats` CF lease pooled,
  unbounded iterators with a skip limit of 256 (resume on a bounded
  iterator after `Incomplete`); whole-column-family scans (`iter_all`) and
  the other column families' scans still take a fresh iterator, as before;
  the invalidation and retirement rules and the pinning effect as in the
  Changelog bullets above.
- docs/DEPLOY.md (RocksDB operations): disk space — between writes, table
  files that compaction replaced can stay on disk while an idle pooled
  iterator pins them (released by the next write, close, or a pooled scan
  more than one second after that iterator's creation).

## Measured numbers
Machine: 4 CPUs, shared with other agents' builds, tests and benchmark runs
throughout (load average 1–9 at the runs below; each figure's load is in
its devcheck output). Tool: the kit's `devcheck.py` (one server per run,
warm medians, every answer checked against the kit's expected answers: no
run below had a mismatch or an error). Base: `f585d65` and branch: this
package's code, both built the same way in this session (`cargo +1.99.1
build --release --locked -p gstore --bins --features rocksdb`); the kit's
own 1.89 baseline binaries were measured only for reference (RocksDB q06
2868 ms, q08 3334, q17 5106, q12 713; Stream q08 1697, q17 2102). Times are
warm medians in ms, base → branch.

RocksDB, targeted queries, two pairs (base first; `devcheck BIN q06 q08 q09
q12 q14 q17 q18 q20 a01 a04 x02 x06 x07 x08 x10 x11 --rocks --warm 3`; pair
1 base at load 8.6, branch at 3.6; pair 2 both at about 1):

| query | pair 1 | pair 2 |
|---|---|---|
| q06 | 2817 → 1405 (2.00×) | 2649 → 1368 (1.94×) |
| q08 | 3236 → 1849 (1.75×) | 3093 → 1860 (1.66×) |
| q14 | 1593 → 989 (1.61×) | 1404 → 992 (1.42×) |
| q17 | 5122 → 2811 (1.82×) | 4580 → 2879 (1.59×) |
| q18 | 2512 → 1197 (2.10×) | 2380 → 1200 (1.98×) |
| x02 | 2471 → 1096 (2.25×) | 2241 → 1133 (1.98×) |
| x06 | 1506 → 697 (2.16×) | 1470 → 709 (2.07×) |
| x07 | 437 → 213 (2.05×) | 428 → 210 (2.04×) |
| q09 | 22.9 → 20.6 | 23.1 → 19.8 |
| q12 | 688 → 655 | 619 → 639 |
| q20 | 0.861 → 0.600 | 0.698 → 0.830 |
| a01 (full scan) | 3472 → 3381 | 3385 → 3363 |
| a04 (full scan) | 3618 → 3380 | 3325 → 3490 |
| x08 | 16745 → 15823 | 15635 → 15610 |
| x10 (full scan) | 11892 → 10547 | 10381 → 10385 |
| x11 | 6003 → 5540 | 5352 → 5308 |

End of run, server VmHWM / VmRSS: base 7213.6 / 4156.2 and 7215.2 / 4158.1
MiB, branch 7214.3 / 4157.1 and 7191.9 / 4134.5 MiB.

RocksDB, single-predicate scans (long pooled prefix scans) and short
queries, three pairs (branch first; `--rocks --warm 7`): q07 798 / 809 /
838 → 793 / 820 / 847; q12 629 / 615 / 651 → 640 / 630 / 606; x05 541 / 576
/ 525 → 547 / 537 / 582; x13 304 / 349 / 286 → 316 / 310 / 342; q09 22.1 /
24.8 / 21.3 → 20.4 / 20.1 / 25.0; q20 0.486 / 0.499 / 0.525 → 0.513 / 0.419
/ 0.462. x12 303 / 327 / 299 → 335 / 315 / 333 (and 316 → 346 in the
`--all` run below): slower in three of these four comparisons, by 9–11 %,
the one such query on RocksDB. Its profile (40 gdb stack samples per build)
is mostly `malloc`/`free` building the join's row index in both builds, the
RocksDB scan a small share; the same query shape on a synthetic RocksDB
database (4.5M triples, a gserver per build, 4 alternating rounds) was not
slower (241 / 244 / 230 / 211 → 216 / 220 / 218 / 235 ms). Not established;
for a quiet measurement.

RocksDB `--all` (`devcheck BIN --all --rocks --warm 1`, one warm run per
query, branch then base, load 3–4): 38 OK each. Faster: q06 2709 → 1744,
q08 3212 → 1944, q14 1566 → 1069, q17 4899 → 3116, q18 2503 → 1272, x01
5.06 → 2.98, x02 2346 → 1198, x06 1469 → 721, x07 426 → 219. Whole-store
scans: a01 3394 → 3669, a03 147302 → 153358, a04 3616 → 3584, x10 10665 →
10642. Every other query within ±12 % (q07 0.88×, x12 0.91×, q12 0.92×, x05
0.91×, x13 0.93×, x08 0.94×; q10 1.11×, x03 1.09×) but the sub-millisecond
q15 (0.338 → 0.204). End VmHWM / VmRSS: base 7240.3 / 4182.9 MiB, branch
7239.1 / 4181.5 MiB.

A regression found and fixed in this round: the first version leased a
pooled iterator for whole-store scans too, through a non-generic scan loop
(`&mut dyn FnMut` visitor) that compared every key with the empty prefix
(`bcmp`, a quarter of the profile's samples): RocksDB a01 (`ASK { ?s ?p ?o
}`) went from 3891 / 3968 / 4059 to 6819 / 7243 / 7355 ms (three
alternating pairs), and a01, a03, a04, x04, x08, x10 and x11 were
0.53–0.75× in an `--all` run. The loop is generic and inlined again and
skips an empty prefix (64aeae6; a01 then 3963 → 4150 and 4646 → 4841 ms),
and a whole-column-family scan takes a fresh iterator and records no last
key (6ab154e; the figures above).

Stream mode, targeted queries, two pairs (base first; `devcheck BIN q06 q08
q09 q12 q17 q20 --mode stream --warm 5`): q06 871 → 873, 856 → 887; q08
1560 → 1380, 1464 → 1374; q09 7.96 → 7.05, 6.87 → 6.53; q12 398 → 423, 381
→ 424; q17 1744 → 1876, 1693 → 1790; q20 0.562 → 0.744, 0.579 → 0.764.
Order control (`q09 q12 q20 q08 --mode stream --warm 20`, branch first, two
pairs): q08 1284 vs 1498 and 1309 vs 1596 (branch vs base); q12 411 vs 420
and 367 vs 430; q20 0.358 vs 0.466 and 0.399 vs 0.543; q09 13.7 vs 13.8 and
13.1 vs 14.9. Three more base-first pairs (`q09 q12 q20 --warm 20`) gave
q12 393 / 358 / 393 → 438 / 458 / 412 and q20 0.385 / 0.405 / 0.354 → 0.439
/ 0.384 / 0.357. So the q12 and q20 differences follow the order of the two
servers in this session, not the build: q12's profile has no dictionary
frame, and a synthetic Stream database (4.2M triples) gave the same times
for the same query shape (`COUNT(*)` over one predicate: 420 / 420 / 426 →
424 / 422 / 414 ms). q08 (a `BIND` computed per row, the absent-key cache's
case) is faster in every comparison: 1.07–1.29× here, 1.08–1.16× in three
base-first pairs of round-2's first build (1508 / 1629 / 1747 → 1397 / 1464
/ 1508), and 2440 → 1900 ms on a synthetic database (6.2M triples) for the
same shape. q17 was slower in 7 of the round's 8 comparisons, by 1–12 %
(also with the branch first: 1874 → 2003 in `--all`); its profiles (60
samples per build) are dominated by `pread` of SPO leaf pages in both
builds (48 of 59 and 37 of 60 samples), a path the change does not touch,
and the same query shape on the synthetic database showed no difference
(6580 / 6420 / 6600 / 6210 → 6510 / 6330 / 6750 / 6500 ms). Not
established; for a quiet measurement.

Stream `--all` (`devcheck BIN --all --mode stream --warm 1`, branch then
base, load 6–9): 38 OK each; q08 1791 → 1389, q09 12.2 → 7.37, q10 165 →
138; the rest within ±12 % but sub-millisecond single samples (q03 0.297 →
0.241, q19 0.345 → 0.432, q20 0.865 → 1.12). End VmHWM / VmRSS: base 5440.8
/ 2383.7 MiB, branch 5451.0 / 2393.5 MiB.

Left for a quiet machine: every figure above was taken with other jobs
running; the RocksDB x12 and Stream q17 differences above are the ones to
re-check.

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
- To re-check on a quiet machine: RocksDB x12 and Stream q17, the two
  queries that were slower in most comparisons of this round (by up to
  11 % and 12 %) without a cause found (see "Measured numbers").
