# perf-stream-scan — lazy scans for ASK / LIMIT / EXISTS, and the all-variable ASK answer

## Changelog

- **`ASK`, `EXISTS` and `LIMIT` stop reading where their solutions stop.**
  The executors no longer build a pattern's whole candidate list before
  using it: each pattern's triples are read through new lazy scans of the
  store and handed on one at a time, so a streamed query reads only as far
  as it goes. `SELECT * WHERE { ?s ?p ?o } LIMIT 1` reads one triple
  instead of copying every triple first (on the on-disk store: one
  predicate's list); a `LIMIT` over one predicate reads that far into it in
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
- **Memory.** A streamed full scan holds at most one predicate's pairs (the
  on-disk store) or none (in memory) instead of a copy of every triple; on
  RocksDB one that stops within its first 64 subjects holds nothing, one
  that runs on holds `iter_all`'s copy as before.
- `TripleSource` gains six provided lazy scans — `for_each_po_by_s`,
  `for_each_o_by_sp`, `for_each_ps_by_o`, `for_each_s_by_po`,
  `for_each_so_by_p`, `for_each_triple` — each taking a visitor
  (`IdVisitor` / `PairVisitor` / `TripleVisitor`, `FnMut(..) ->
  ControlFlow<()>`) and returning `Break` exactly when the visitor broke.
  The defaults visit the list methods' lists; an override must visit
  exactly those lists in their order (read errors handled as the list
  method handles them). Overrides: `TripleStore` (its slices, no copy),
  `Backend`, the transaction overlay (lazy merges over the base's own
  scan), `DiskSource` and `DiskTriples` (a full scan one predicate at a
  time; long lists from the list cache visited in place; through the
  overlay in a transaction) and `RocksStore`. Other implementations keep
  the defaults and need no change.
- `DiskStore::try_for_each_triple`: every triple in `(p, s, o)` order, one
  predicate at a time, until the visitor breaks. Run to the end it sorts
  each predicate's POS range instead of scanning SPO once and bucketing —
  somewhat slower than `try_iter_all` (round 1 measured up to ~1.6×), the
  accepted price of holding one predicate's pairs instead of two copies of
  every triple.
- RocksDB: `for_each_s_by_po` visits the POS range as it is read;
  `for_each_so_by_p` seeks each subject's run (`x|p` subjects, one SPO
  seek each) for a predicate with long object runs, as `so_by_p` does; a
  short-run predicate of more than 2048 triples is walked that way for at
  most 64 subjects and then read from its sorted POS range past the last
  pair visited; a shorter one is read sorted at once. `for_each_triple`
  walks the predicates (a POS seek each) through their subjects' SPO runs
  for at most 64 subjects in all, then reads the rest as `iter_all` does,
  past the last triple visited (a store of at most 2048 triples is read
  whole): a scan that stops early pays a few seeks, one that runs on costs,
  holds and checks what `iter_all` did (the damaged-store checks of a full
  scan are unchanged).
- Tests: `tests/stream_scan.rs` (every store's lazy scans equal its lists,
  in order, and stop exactly where the visitor breaks — memory, overlays,
  `DiskStore`, `DiskSource`, `DiskTriples` cold / warm / in a transaction,
  RocksDB with each predicate shape; 85 queries answer the same rows in the
  same order through the lazy scans as through the lists and under every
  executor setting, on memory, disk Stream and RocksDB; a cancelled scan of
  40000 triples stops after exactly 2048; `LIMIT 1` reads one triple,
  `ASK { ?s ?p ?o }` and `FILTER EXISTS { ?a ?b ?c }` none; `WITH` /
  `USING` updates with `FILTER (NOT) EXISTS { ?s ?p ?o }` and a transaction
  that empties the store, on every layout, early termination on and off);
  `tests/executor_differential.rs` gains probes for the all-variable
  patterns.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, the `TripleSource` contract list (next to
  "`iter_all` 按 `(p, s, o)` 顺序返回三元组"): the six lazy scans,
  their contract (same entries, same order as the list method; `Break`
  exactly when the visitor broke; read errors as the list method) and that
  a backend need not override them. RocksDB section: the lazy scans (POS
  range as read; seek walk of at most 64 subjects for short-run predicates
  over 2048 triples, then the sorted POS range; a full scan seeks at most
  64 subjects, then reads the rest as `iter_all`). The on-disk section:
  `DiskStore::try_for_each_triple` and its trade-off (above); a
  `DiskTriples` lazy scan of a long list still fills the list cache as the
  list method does — only the full scan (`for_each_triple`) leaves it
  alone.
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

## Requests/Not yet

- Merge order: `git merge-tree` (textual, not built) merges server-cli →
  vs-seed → agg → this package → layout-scan without a conflict.
  layout-scan reworks the `src/backend/rocks.rs` scans (iterator pool):
  its integration must move `scan_until`, `walk_so_by_p` and
  `next_predicate` (they call `raw_iter`) onto the pooled iterators too,
  and keep `for_each_triple`'s run-on part on `iter_all_by_pred`.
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
- RocksDB's lazy `so_by_p` walk depends on the `x|p` subject keys matching
  the SPO index (as `so_by_p_seek` already did for long-run predicates);
  a damaged stats column family could make the first 64 subjects' walk
  differ from the POS scan the list method uses for short-run predicates.
  The answers from the triple count depend on RocksDB's stored counters
  as the existing counter checks already do (`count_s_by_po(..) > 0` in
  the candidate filter, the reported triple count); on a sharded store the
  count is the shards' sum (each triple lives on one shard), and a remote
  read error fails the query as a failed scan would.
- Not done: `CsrGraph::build` over the lazy scans (REFACTOR_BACKLOG
  analytics#6); a `DiskSource` / `DiskStore` lazy `so_by_p` that stops
  inside one predicate's POS range (each predicate is read and sorted whole
  — the `(s, o)` order needs the whole range).
