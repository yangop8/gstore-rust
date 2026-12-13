# perf-stream-scan — lazy scans for ASK / LIMIT / EXISTS, and the all-variable ASK answer

## Changelog

- **`ASK`, `EXISTS` and `LIMIT` stop reading where their solutions stop.**
  The executors no longer build a pattern's whole candidate list before
  using it: each pattern's triples are read through new lazy scans of the
  store and handed on one at a time, so a streamed query reads only as far
  as it goes. `SELECT * WHERE { ?s ?p ?o } LIMIT 1` reads one triple
  instead of copying every triple first (on the on-disk store: one
  predicate's list, or a run of small predicates of at most 2048 triples
  together); a `LIMIT` over one predicate reads that far into it in
  memory and on RocksDB, and the on-disk store's long list is visited in
  the list cache instead of copied out of it. Answers and the order of
  rows are unchanged: the scans visit exactly the lists the executors read
  before, in the same order, through the same candidate restrictions.
- **`ASK { ?s ?p ?o }` and `EXISTS { ?a ?b ?c }` answer from the triple
  count.** With early termination on (the default), `ASK` / `EXISTS` of a
  single pattern of three distinct variables (after `EXISTS` substituted
  the outer solution's values) holds exactly when the dataset it is matched
  against has a triple — the store's exact triple count — and reads no
  triple: the default graph, a named graph inside `GRAPH`, an update's
  `WITH` graph or `USING` merge, an open transaction's view.
  `TopKOptions::NONE` still evaluates in full.
- **Cancellation preempts a single scan.** The cancel flag
  (`Evaluator::with_cancel`, `query_timeout`, `/cancel`) is now polled
  inside a pattern's scan after every 1024th triple it reads, so a single
  unbounded scan (`?s ?p ?o`) stops mid-scan instead of reading the whole
  store first (it was polled per 1024 entries of the already-read list).
  A backend may still read a piece at once before it hands it out: the
  on-disk store one predicate's list or a run of small predicates, RocksDB
  the rest of the store once a full scan runs past its first seeks
  (`Evaluator::with_cancel` says so).
- **Memory.** A streamed full scan holds at most one predicate's pairs, or
  a run of small predicates' (at most 2048 triples), on the on-disk store
  and none in memory instead of a copy of every triple; on RocksDB one
  that stops within its first seeks (at most 64 subjects) holds nothing,
  one that runs on holds `iter_all`'s copy as before.
- `TripleSource` gains six provided lazy scans — `for_each_po_by_s`,
  `for_each_o_by_sp`, `for_each_ps_by_o`, `for_each_s_by_po`,
  `for_each_so_by_p`, `for_each_triple` — each taking a visitor
  (`IdVisitor` / `PairVisitor` / `TripleVisitor`, `FnMut(..) ->
  ControlFlow<()>`) and returning `Break` exactly when the visitor broke.
  The defaults visit the list methods' lists; an override must visit
  exactly those lists in their order (read errors handled as the list
  method handles them). Overrides: `TripleStore` (its slices, no copy),
  `Backend`, the transaction overlay (lazy merges over the base's own
  scan), `DiskSource` and `DiskTriples` (a full scan a predicate, or a run
  of small ones, at a time; long lists from the list cache visited in
  place; through the overlay in a transaction) and `RocksStore`. Other
  implementations keep the defaults and need no change.
- `DiskStore::try_for_each_triple`: every triple in `(p, s, o)` order,
  until the visitor breaks, a pass at a time: one POS seek reads either one
  predicate or a run of small predicates that their statistics say hold at
  most 2048 triples together (a predicate that large or larger is read
  alone), each predicate's range sorted to `(s, o)`. Run to the end it
  sorts each predicate's POS range instead of scanning SPO once and
  bucketing — somewhat slower than `try_iter_all` (round 1 measured up to
  ~1.6×), the accepted price of holding one pass instead of two copies of
  every triple. `DiskTriples` visits a pass's first predicate from the list
  cache when it holds it (a cacheable list, 2048 pairs or more, always
  starts a pass). Passes are a review fix: reading one predicate at a time
  cost two B+ tree seeks per predicate, and a full scan run to the end over
  thousands of predicates of a few triples each was 1.4–1.7× slower than
  base (measurements below).
- RocksDB: `for_each_s_by_po` visits the POS range as it is read;
  `for_each_so_by_p` seeks each subject's run (`x|p` subjects, one SPO
  seek each) for a predicate with long object runs, as `so_by_p` does; a
  short-run predicate of more than 2048 triples is walked that way for at
  most one subject per 256 of its triples (at most 64) and then read from
  its sorted POS range past the last pair visited; a shorter one is read
  sorted at once. `for_each_triple` walks every predicate's subjects in
  `(p, s)` order through the `x|p|s` counter keys (one counter iterator and
  one SPO iterator for the whole walk), an SPO seek to each subject's run,
  for at most one subject per 256 triples and 64 in all, then reads the
  rest as `iter_all` does, past the last triple visited (a store of at most
  2048 triples is read whole): a scan that stops early pays a few seeks,
  one that runs on costs, holds and checks what `iter_all` did plus those
  seeks (the damaged-store checks of a full scan are unchanged). The seek
  budget scales with the size (review fix): a flat 64 seeks — and, for the
  full scan, a POS seek and two fresh iterators per predicate — made a
  scan that runs to the end up to 1.8× slower on small stores or
  predicates (measurements below).
- Tests: `tests/stream_scan.rs` (every store's lazy scans equal its lists,
  in order, and stop exactly where the visitor breaks — memory, overlays,
  `DiskStore`, `DiskSource`, `DiskTriples` cold / warm / in a transaction,
  RocksDB with each predicate shape; the on-disk full scan over 600 small
  predicates and ones of 2047, 2048 and 5000 triples, read in passes,
  stopped before and at every predicate's start, cold, warm (its visitor
  also reading through the list cache), in a transaction and through an
  overlay; 102 queries answer the same rows in the same order through the
  lazy scans as through the lists and under every executor setting, on
  memory, disk Stream (also inside a transaction) and RocksDB; a cancelled
  scan of 40000 triples stops after exactly 2048; `LIMIT 1` reads one
  triple, `ASK { ?s ?p ?o }` and `FILTER EXISTS { ?a ?b ?c }` none; `WITH` /
  `USING` updates with `FILTER (NOT) EXISTS { ?s ?p ?o }`, a transaction
  that empties the store, and one that re-inserts, deletes twice, inserts
  then deletes, and inserts into a named graph, on every layout, early
  termination on and off); `tests/executor_differential.rs` gains probes for
  the all-variable patterns.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, the `TripleSource` contract list (next to
  "`iter_all` 按 `(p, s, o)` 顺序返回三元组"): the six lazy scans,
  their contract (same entries, same order as the list method; `Break`
  exactly when the visitor broke; read errors as the list method) and that
  a backend need not override them. RocksDB section: the lazy scans (POS
  range as read; seek walk of at most one subject per 256 triples and 64
  subjects for short-run predicates over 2048 triples, then the sorted POS
  range; a full scan walks the `x|p|s` keys for at most one subject per
  256 triples and 64 subjects, then reads the rest as `iter_all`). The
  on-disk section: `DiskStore::try_for_each_triple`, its passes and its
  trade-off (above); a `DiskTriples` lazy scan of a long list still fills
  the list cache as the list method does — only the full scan
  (`for_each_triple`) leaves it alone.
- `docs/CPP_PARITY.md`, the "查询取消" bullet ("在pattern/phase边界检查"):
  a single pattern's scan is also preempted, after every 1024th triple it
  reads.
- `docs/REFACTOR_BACKLOG.md` analytics#6: the streaming method it asks for
  exists now (`for_each_so_by_p`, overridden by `DiskTriples` and
  `RocksStore`); `CsrGraph::build` does not use it yet, and `DiskTriples`'
  lazy `so_by_p` still goes through the list cache like the list method.
- README.md "SPARQL semantics" / performance notes, if they describe `ASK`
  cost: `ASK { ?s ?p ?o }` answers from the triple count.

## Measured numbers

IMDb kit devcheck (`python3 -I devcheck.py BIN QUERIES [--mode
stream|materialize] [--rocks] --warm N`; query cache off; warm medians in
ms, server VmHWM in MiB), all in one session on 2026-12-13, base and
branch run back to back. Binaries, all release with the `rocksdb`
feature: **base** = `f585d65` built with rustc 1.89.0 (the kit baseline);
**base-1.99** = `f585d65` built with rustc 1.99.1 (same compiler as the
branch); **branch** = this package built with rustc 1.99.1 — the RocksDB
numbers from the final code but for one equivalent line (a local in place
of `&mut u64::MAX`), the other layouts from an earlier build of it with
the same code outside `src/backend/rocks.rs` (but `% 1024 == 0` for
`is_multiple_of(1024)`). The machine (4 vCPU) was shared with other
packages' builds and tests (load 1–16): differences under ~25% on queries
over 1 ms are noise unless repeated (see the re-runs). Query shapes: a01
`ASK { ?s ?p ?o }`; a02 a two-pattern `ASK` join; a03 a one-pattern
`SELECT` with `FILTER EXISTS { ?a ?b ?c }`; a04 `SELECT * WHERE { ?s ?p
?o } LIMIT 1`; a05 `LIMIT 5` with `FILTER NOT EXISTS`; q15 / q20
controls (a constant `ASK`, a small join).

Targets (warm 5; materialize warm 3; a03 on Stream warm 1):

| query | snapshot base | base-1.99 | branch | Stream base | branch | RocksDB base | branch | materialize base | branch |
|---|---|---|---|---|---|---|---|---|---|
| a01 | 174 | 230 | 0.120 | 960 | 0.132 | 4743 / 3535 | 0.178 | 232 | 0.176 |
| a02 | 117 / 148 | 117 / 122 | 136 / 129 | 3.56 | 3.04 | 24.1 / 20.4 | 0.178 | 39.5 | 49.5 |
| a03 | 7592 | 10953 | 0.199 | 44748 | 0.442 | 156465 (`--all`, warm 1) | 0.252 | 9762 | 0.416 |
| a04 | 193 | 255 | 0.116 | 916 | 36.9 | 4725 / 3589 | 0.143 | 213 | 0.235 |
| a05 | 56.2 / 63.6 | 65.0 / 69.8 | 63.5 / 55.1 | 1.44 | 0.794 | 63.1 / 46.8 | 0.322 | 5.79 | 3.99 |
| q15 | 0.119 | 0.120 | 0.117 | 0.119 | 0.114 | 0.108 / 0.137 | 0.104 | 0.129 | 0.162 |
| q20 | 0.327 | 0.326 | 0.336 | 0.457 | 0.406 | 0.628 / 0.734 | 0.592 | 0.367 | 0.411 |
| VmHWM | 2859 | 2860 | 2534 | 694 | 59 | 1559 | 1038 | 2103 | 2102 |

(`x / y`: a second run, warm 9 on the snapshot, warm 5 on RocksDB.) a02 /
a05 do not change: their first solution is far into a join, not into a
scan. Stream a04 reads (and sorts) the first predicate's POS range — the
cost of `DiskStore::try_for_each_triple`'s `(s, o)` order; a03 alone on
Stream: VmHWM 677 → 15 MiB.

A full scan run to the end (`ASK { ?s ?p ?o FILTER(?s = ?o) }`, warm
2): snapshot base 9527 (VmHWM 2851) → branch 9222 (2533); Stream base
59062 (816) → branch 63693 (315), the accepted per-predicate trade-off
(1.08× here); RocksDB base 16540 (1556; load 14), base-1.99 11908 /
12454 (1556; load 1–3), branch 12478 / 12315 (1558 / 1557; load 1–10):
level. An intermediate RocksDB version that also ran a full scan one
predicate at a time measured 16913 (1311) and read x08 / x10 about 1.5×
slower in `--all` (26105 / 17217 vs 17697 / 11195) — hence the hybrid.

`--all` (38 queries, every answer OK, 0 MISMATCH on every layout;
snapshot warm 3, Stream and RocksDB warm 1): besides the targets, Stream
q09 15.3 → 8.02, q12 982 → 675, q15 0.415 → 0.187, x06 1071 → 760; no
query slower beyond noise (Stream q19 0.251 → 0.370 and x01 23.9 → 28.7
are sub-ms / one warm run). On the snapshot one pass read x08–x13 17–41%
slower than base (1.89); re-measured against base-1.99, interleaved
(base-1.99, branch, base-1.99, branch; warm 3), the branch is level or
faster: q09 69.3 / 67.3 vs 71.1 / 61.4, x08 13662 / 14971 vs 13482 /
12927, x09 7861 / 8543 vs 7674 / 7460, x10 8655 / 8271 vs 7940 / 7092,
x11 2602 / 2496 vs 2198 / 1958, x12 376 / 383 vs 358 / 294, x13 369 / 390
vs 373 / 336. RocksDB (base at load 14, branch at load 1 — the 10–30%
gains outside the targets are the load): the full-scan queries stay
level (x08 17697 → 15763, x10 11195 → 10545, x11 5856 → 5547); none
slower beyond noise (x12 346 → 378, q19 0.433 → 0.511).

Review re-measurement (2026-12-13, one session, the kit lock held; each
round starts base-1.99, branch and fix servers in turn; warm medians in
ms, `x / y`: rounds). **branch** = `e61b74b`, the package as submitted;
**fix** = with the review fixes (the RocksDB seek budget and the on-disk
passes; its RocksDB and snapshot numbers come from a build before the
passes, the same code there); both release, rustc 1.99.1, `rocksdb`
feature. The synthetic stores are generated for the review: `micro`
(205100 triples: a short-run predicate P of 2100 triples, one B of 200000,
3000 rows of a predicate q), `many` (3300: 150 predicates of about 20
triples, 300 rows of q), `many2` (20100: 2000 predicates of 10, 100 rows
of q). Queries: q1 counts q's rows with a per-row `FILTER NOT EXISTS { ?x
<P> ?y FILTER(?y = <nothing>) }` (a lazy `so_by_p` run to the end per
row); q2 the same over B for two rows; q3 `?x <P> ?y FILTER(?y =
<nothing>) LIMIT 1`; m1 q's rows with a per-row `FILTER NOT EXISTS { ?x ?y
?z FILTER(?z = <nothing>) }` (a full scan run to the end per row); m2 that
full scan alone with `LIMIT 1` (warm 7):

| store | query | base-1.99 | branch | fix |
|---|---|---|---|---|
| RocksDB micro | q1 | 1249 / 1263 | 1525 / 1501 | 1357 / 1332 |
| | q2 | 79.6 / 79.6 | 83.3 / 78.4 | 82.4 / 79.9 |
| | q3 | 0.577 / 0.536 | 0.656 / 0.644 | 0.551 / 0.533 |
| RocksDB many | m1 | 211 / 213 | 383 / 381 | 237 / 229 |
| | m2 | 0.983 / 1.00 | 1.43 / 1.48 | 0.908 / 1.00 |
| RocksDB many2 | m1 | 419 / 420 | 485 / 471 | 444 / 441 |
| | m2 | 4.44 / 4.42 | 5.41 / 5.15 | 4.50 / 4.58 |
| Stream many | m1 | 111 / 113 | 130 / 131 | 108 / 108 |
| | m2 | 0.509 / 0.479 | 0.547 / 0.565 | 0.495 / 0.516 |
| Stream many2 | m1 | 254 / 239 | 361 / 345 | 233 / 231 |
| | m2 | 2.29 / 2.28 | 3.31 / 3.51 | 2.42 / 2.23 |

What is left on RocksDB q1 (+7%) is the lazy `so_by_p`'s eight seeks (one
per 256 of P's 2100 triples) before it reads the POS range, paid by each
of 3000 scans that run to the end: bounded by the budget, the price of the
early stop. The IMDb kit, interleaved the same way: RocksDB (warm 3) a01
3550 / 3510 → 0.207 / 0.234 → 0.161 / 0.115, a02 19.4 / 18.0 → 0.169 /
0.229 → 0.176 / 0.131, a04 3640 / 3570 → 0.151 / 0.171 → 0.143 / 0.111,
a05 49.6 / 48.6 → 0.293 / 0.273 → 0.319 / 0.275; q02, q06, q12, q15, q20,
x04, x08 and x10 level (x08 16400 / 16000 → 16500 / 16300 → 16400 / 15400,
x10 10700 / 10600 → 10800 / 11500 → 10900 / 10600). Stream (warm 40) a01
1040 / 1000 / 984 → 0.117 / 0.115 / 0.096 → 0.123 / 0.136 / 0.096, a05
1.19 / 1.20 / 1.24 → 0.632 / 0.689 / 0.638 → 0.688 / 0.673 / 0.598, x07
0.955 / 1.01 / 0.959 → 1.03 / 1.06 / 1.03 → 0.956 / 0.929 / 0.900, q01,
q19, q20 and x04 level; (warm 2) a04 991 / 965 → 35.1 / 46.0 → 35.9 /
34.5, q09, q12, x06 and x08 level. Snapshot (warm 5; its code is the same
in branch and fix) q01, q02, q04–q07, q09, q10, q16, q20, x03, x08 and x09
level (q02 330 / 344 → 334 / 323 → 314 / 355, x08 13300 / 13800 → 13000 /
12700 → 12600 / 13200). `--all` of fix: RocksDB and Stream (warm 1) 38 OK,
0 MISMATCH; Stream a01 0.127, a03 0.351, a04 33.0. Snapshot x07 (`COUNT`
of a two-pattern join; warm 30, four rounds) 34.3 / 36.0 / 35.3 / 38.9 →
34.6 / 35.1 / 36.2 / 39.1 → 35.3 / 34.6 / 35.1 / 36.1, q04, x03 and q20
level: the per-row visitor costs nothing measurable.

## Requests/Not yet

- Merge order: `git merge-tree` (textual, not built) merges server-cli →
  vs-seed → agg → this package → layout-scan without a conflict.
  layout-scan reworks the `src/backend/rocks.rs` scans (iterator pool):
  its integration must move `scan_until` and `walk_spo_runs` (they call
  `raw_iter` / `try_scan`) onto the pooled iterators too, and keep
  `for_each_triple`'s run-on part on `iter_all_by_pred`.
- sip-join conflicts in `src/query/engine.rs`: it adds a candidate-
  restricted all-variable scan to `candidate_triples_in`, which this
  package replaced by the visitor `scan_candidates`. Resolution: keep
  `scan_candidates`, port the block inside it (collect each candidate's
  `po_by_s` / `ps_by_o` triples, sort to `(p, s, o)`, then hand them to
  `f` with `?`; its per-1024-candidates cancel poll returns `Break`), and
  fall through to `scan_triples(binding, plan, f)`.
- `cargo doc --features rocksdb` with `-D warnings` fails on four
  existing errors (the private `SEEK_RUN` link and a redundant explicit
  link target in `src/backend/rocks.rs`'s module docs, two more redundant
  link targets rustdoc gives no span for): the same four on the base,
  none added here (layout-scan touches those docs).
- RocksDB's lazy walks depend on the `x|p|s` counter keys matching the
  SPO index (as `so_by_p_seek` already did for long-run predicates): a
  damaged stats column family could make the first subjects' walk of a
  short-run predicate's `so_by_p` or of a full scan differ from the POS
  scan or `iter_all` the list methods use.
  The answers from the triple count depend on RocksDB's stored counters
  as the existing counter checks already do (`count_s_by_po(..) > 0` in
  the candidate filter, the reported triple count); on a sharded store the
  count is the shards' sum (each triple lives on one shard), and a remote
  read error fails the query as a failed scan would.
- Not done: `CsrGraph::build` over the lazy scans (REFACTOR_BACKLOG
  analytics#6); a `DiskSource` / `DiskStore` lazy `so_by_p` that stops
  inside one predicate's POS range (each predicate is read and sorted whole
  — the `(s, o)` order needs the whole range).
