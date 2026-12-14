# perf-vs-seed — no useless VS-tree seeds (Auto declines unprofitable seeds)

## Changelog
- **Behaviour change (query performance; answers unchanged): `VsPolicy::Auto`
  (the default) declines VS-tree seeds that cannot pay off.** A subject
  variable without a candidate set (all its edges' neighbours are variables,
  so its query signature is predicate bits only) used to be *seeded* every
  time: an in-memory tree walked from the root, or, for an out-of-core tree,
  the store's posting lists listed. `Auto` now gives it no set in two cases
  (documented with the exact conditions in `src/query/vs_policy.rs`):
  - *declined (single)* — the plan cannot read the variable's set: it occurs
    in one pattern only on the exact DP search (≤ 14 patterns and ≤ 64 query
    variables); on the greedy planner (more than 14 patterns, or more than
    64 variables) in one subject/object slot while another variable occupies
    two or more. The seed would admit every value the pattern's scan gives
    the variable, so the plan, the solutions **and their order** are those
    of `VsPolicy::Tree`. `optimizer::plan_reads_candidates` states the rule
    next to the planners.
  - *declined (large)* — the store's bound on the seed exceeds
    `vs_policy::SEED_LIMIT` (2¹⁶ entities). The bound is the least, over the
    query's predicate bits, of the distinct subjects (out-edges) or objects
    (in-edges) summed over the predicates behind the bit — exact statistics,
    no list read, so the decision is deterministic and the same in both
    executors (they share `prepare_bgp`). The answers are unchanged, but a
    seed feeds the planner's distinct-value estimate of the variable
    (`min(statistic, seed size)`; the greedy planner also sizes and samples
    the set), so **the plan, and the order of solutions of a query without
    `ORDER BY`, can differ from `Tree`'s and from the previous release's.**
    That needs all of: the BGP is planned by the cost-based search (not a
    constant star, not a plan cached for an earlier structurally equal BGP
    of the query); the variable occurs where the plan reads its set (not a
    *single* decline); and the seed's size would have lowered one of the
    variable's distinct-value statistics enough to make the search choose
    another plan. A `LIMIT` / `OFFSET` over an unspecified order may then
    select a different, equally valid slice. On the IMDb kit this happens
    to one query of 38 (q09, a `LIMIT 10` star; see Measured numbers).
    Accepted slower shape: two populations above the limit that barely
    overlap, joined on the subject (`?x :p ?a . ?x :q ?b` where few subjects
    have both) — the seed would have cut the first scan to the overlap:
    3× / 1.4× slower on the in-memory snapshot (kit x02 48 → 153 ms, x07 36
    → 51 ms), much more on the on-disk layout, where the seed is a cheap
    posting-list listing (Stream: x02 6 → 379 ms, x07 1.3 → 120 ms).
  - `VsStats` (per-thread counters, `vs_policy::vs_stats`) gains
    `declined_single` and `declined_large`, counted in `total()`, and
    `VsStats::declined()`.
- **Fix (pre-existing): the greedy planner settles frontier ties the same
  way on every call.** `planner::neighbors_in` returned a `HashSet`, so for
  BGPs planned greedily (more than 14 patterns, or more than 64 variables)
  equal-score frontier variables were chosen in a per-set random order: the
  plan — and the order of solutions without `ORDER BY` — could differ from
  run to run, and between the materializing and the streaming executor. It
  now returns a `BTreeSet` and ties go to the lowest variable index of the
  query's layout. Order change against the previous release: only for such
  BGPs with tied frontier scores, where the previous order was itself not
  reproducible.
- New `#[doc(hidden)]` test hook `vs_policy::scoped_seed_limit(limit)`
  (per-thread, restored by the returned `SeedLimitGuard` on drop).
- New tests: `tests/dt_vs_seed.rs` (a synthetic film graph: a battery of
  whole queries under `Tree` / `Auto` / `Auto` with every seed declined /
  `Off`, top-k on and off, on the in-memory snapshot, the on-disk database
  in Stream and Materialize mode, RocksDB with `--features rocksdb`, and
  inside a transaction with deletes, against an oracle; trigger tests for
  both decline kinds, one at the exact limit with 65,537 subjects);
  `src/query/vs_policy_tests.rs` (random BGPs of 1–20 patterns through every
  planner, the plan unchanged by single declines; the store's bound equals a
  brute-force count; seeds at the limit kept, one above declined; every seed
  declined keeps the answers); `planner.rs`
  `ties_are_settled_the_same_way_on_every_call` (stars of 3 and 6 equal
  arms). Review (round 2) additions: the battery also runs 25 adversarial
  shapes around the declined variables (nested and not-well-designed
  OPTIONALs, UNION branches without the variable, VALUES / BIND terms
  outside the dictionary, a literal spelled as an IRI, MINUS, EXISTS inside
  OPTIONAL, a sub-SELECT, repeated patterns, empty joins of two
  populations, mixed and shared predicate variables, ORDER BY ties under
  `LIMIT`, `OFFSET`, a query of more than 64 variables and a BGP of 15
  patterns — the greedy planner, under both executors) and checks them
  again after the open transaction inserts new entities;
  `vs_policy_tests.rs` `mixed_and_repeated_variables_keep_the_plan`
  (mixed variables and repeated patterns through every planner: the plan
  and the rows of `Tree`).

## GAP_PLAN status line
none

## Docs notes
- docs/DESIGN.md §10, the "VS-tree 策略" bullet: it says `Auto` computes
  exactly `Tree`'s sets; amend: wherever both compute one — `Auto` declines
  the seeds the plan cannot read (*declined (single)*, exact: nothing
  changes but the work) and the seeds whose store bound exceeds
  `SEED_LIMIT` = 2¹⁶ (*declined (large)*: the same answers, the plan and an
  unspecified order can differ). Add `declined_single` and `declined_large`
  to the list of `vs_stats()` counters.
- docs/REFACTOR_BACKLOG.md: refinement of *declined (large)* — probe a
  deterministic strided sample of the cheapest bit class's entities
  (through `VsTree::probe` on an in-memory tree, the store's edge lookups on
  an out-of-core one) to estimate the seed's real size, and seed after all
  when the sample says the overlap is small (the x02 / x07 shape, which
  costs most on the on-disk layout). Needs a cheap class-sampling call in
  the `TripleSource` API (none today).
- docs/CPP_PARITY.md, the "VS-tree候选过滤" row, and docs/STORAGE_BACKEND.md,
  the "`vstree.kv` 与 VS-tree 策略" paragraph: both say `Auto` gives exactly
  the walk's sets (plans, answers and order unchanged); amend as for
  DESIGN.md — wherever both compute a set; *declined (large)* can change
  the plan and an unspecified order (exact conditions in
  `src/query/vs_policy.rs`). (docs/BENCHMARKS.md and docs/GAP_PLAN.md quote
  an earlier measurement of code `b9e8dc0`: historical, leave.)
- CHANGELOG.md: the accepted slower shapes with their numbers (Measured
  numbers below).
- README.md / docs/DEPLOY.md: nothing (no option, key or format changes;
  `GSTORE_VS_POLICY=tree` keeps the previous seeding for comparison).

## Measured numbers
IMDb kit (`/home/user/imdb-bench`, outside the repository; query cache off),
`python3 -I /home/user/imdb-tools/devcheck.py BIN …`, warm medians (first
run in brackets where it matters), ms. Three binaries, all in one session
(2026-12-13 14:30–16:10 UTC), on a shared 4-vCPU machine (load 1–11 from
other agents' builds and measurements; each run's load is in its log):
**base** = `/home/user/imdb-bench/bin-baseline` (f585d65, rustc 1.89.0,
`--features rocksdb`); **base 1.99** = the same commit built with rustc
1.99.1, no features (`heavy.sh env CARGO_PROFILE_RELEASE_DEBUG=0 cargo
+1.99.1 build --release --locked -p gstore --bins`), to separate the
compiler from the change; **branch** = cb52a6e (the code of this package;
later commits change docs only), rustc 1.99.1, no features, same command.
Every answer of every run was checked OK against expected.json.

Targets, snapshot layout (`devcheck BIN q09 q16 x02 x07 q02 q04 q05 q06
q07 q08 q10 q12 q17 q18 --warm 5`, two rounds interleaved base / base 1.99
/ branch; per binary: round 1, round 2):

| query | base | base 1.99 | branch |
|---|---:|---:|---:|
| q09 (vs-seed target) | 56.6, 65.2 | 69.4, 52.8 | **1.20, 1.35** |
| q16 (vs-seed target) | 214, 200 | 227, 191 | **1.17, 1.23** |
| x02 (accepted slower) | 55.1, 51.2 | 52.8, 47.6 | **167, 171** |
| x07 (accepted slower) | 53.0, 39.8 | 45.1, 35.8 | **49.1, 62.6** |
| q02 | 383, 434 | 404, 345 | 296, 338 |
| q04 | 1160, 1144 | 1197, 1022 | 978, 958 |
| q05 | 4101, 4053 | 4557, 3927 | 3642, 3828 |
| q06 | 535, 516 | 520, 509 | 398, 380 |
| q07 | 294, 299 | 342, 275 | 194, 188 |
| q08 | 959, 1020 | 1048, 944 | 828, 807 |
| q10 | 236, 228 | 283, 245 | 98.7, 83.3 |
| q12 | 474, 457 | 508, 453 | 301, 290 |
| q17 | 1017, 984 | 957, 977 | 749, 752 |
| q18 | 403, 363 | 361, 386 | 248, 255 |

`devcheck BIN --all --warm 3`, snapshot (38 queries; base 14:40, base 1.99
14:46, branch 14:56): 38/38 OK for each. Warm medians base / base 1.99 /
branch: q09 57.7 / 54.4 / 1.57; q16 211 / 236 / 1.63; x02 48.2 / 49.4 /
153; x07 36.3 / 36.8 / 50.8; a02 115 / 134 / 0.566; a05 55.4 / 65.8 /
1.42; x01 85.9 / 90.2 / 0.807; q10 236 / 236 / 108; q12 474 / 502 / 315;
q14 469 / 423 / 316; q17 1050 / 1040 / 717; q06 537 / 641 / 401; q07 267
/ 262 / 196; q02 405 / 384 / 297; q04 1089 / 1160 / 936; q05 4152 / 4660
/ 3820; q08 1030 / 963 / 826; q13 824 / 806 / 668; q18 355 / 411 / 237;
x03 750 / 867 / 592; x05 529 / 575 / 428; x06 417 / 432 / 290; x12 377 /
438 / 268; x13 352 / 409 / 274; q11 8580 / 9410 / 8080; x09 9630 / 9280 /
8080; x10 8220 / 8830 / 7700; the rest (q01 q03 q15 q19 q20 x04 below 1
ms; a01 a03 a04 x08 x11) within the run-to-run noise. The broad 20–35 %
gains on one-pattern and unanchored queries (q11–q14, x05, x06) are the
*single* and *large* declines skipping the seed walk; a02 / a05 / x01
(an ASK, a `LIMIT` and an anchored query, which reach only a few values of
the declined variable) drop to about 1 ms.

On-disk database (`--mode stream`, the out-of-core tree: a seed is a
posting-list listing; `devcheck BIN q09 q16 x02 x07 q06 q08 q10 q17 --mode
stream --warm 3`, 15:05–15:15, load 1–2), base / base 1.99 / branch:
q09 18.8 / 16.0 / 1.77; q16 223 / 221 / 1.55; **x02 6.02 / 5.29 / 379
(first run 174 / 151 / 460); x07 1.32 / 1.81 / 120**; q06 887 / 867 /
840; q08 1540 / 1570 / 1540; q10 106 / 119 / 101; q17 1860 / 1920 / 1610.
`--mode materialize` (`devcheck BIN q09 q16 x02 x07 --mode materialize
--warm 3`, 15:42–16:05): q09 30.8 / 30.4 / 1.17; q16 165 / 161 / 0.898;
**x02 10.6 / 10.4 / 210; x07 1.66 / 1.66 / 41.6**.

The accepted slower shape (two populations above the limit that barely
overlap, joined on the subject; the kit's x02 and x07 are of that shape)
costs 3× (x02) and 1.4× (x07) on the snapshot, as reviewed in round 1 (40
→ 138 ms, 33 → 45 ms); **on the disk layout it costs far more in ratio** —
x02 6 → 379 ms (Stream) and 10.6 → 210 ms (Materialize), x07 1.3 → 120 ms
and 1.7 → 42 ms — because there the seed is a posting-list listing that is
cheap for this shape (a few ms warm), while the decline leaves a full scan
of one population in the B+ trees. RocksDB is not affected (no VS-tree after open, so no seed
on either side; not measured).

Order (G3): `python3 -I /home/user/imdb-tools/compare.py BIN --save DIR`
for base 1.99 and branch, then the raw JSON answers compared row by row
(scratch script, outside the repository). Snapshot, 38 queries: 37
identical rows in identical order; **q09** (`LIMIT 10` over an unspecified
order) returns a different, equally valid slice (both pass the kit's
subset check): its `?p` seed is declined as large and the seed's size had
lowered `?p`'s distinct-value estimate, so the DP picks another join
order — the documented condition. On-disk database in Stream mode
(`compare.py BIN --db /home/user/imdb-bench/work/imdb_disk.db --env
GSTORE_DISK_QUERY_MODE=stream --save DIR`): the same — 37 identical, q09
another valid slice. With
`GSTORE_VS_POLICY=tree` the branch returns base's rows in base's order for
q09, q16, q06, q17, x02 and x07 (snapshot), so the difference is the
decline alone; no other kit query changed order.

Compiler: base vs base 1.99 is within noise on every target (q05 / q06 /
q11 vary by ±10 % in both directions between runs), so the differences
above are the change, not rustc 1.99.1.

Tests: the full workspace test suite, `GSTORE_DISK_QUERY_MODE=memory` and
`=stream`: 3326 passed, 0 failed, 10 ignored each; `cargo test -p gstore
--features rocksdb`: 3065 passed, 0 failed, 10 ignored. After the review's
test additions: `GSTORE_DISK_QUERY_MODE=stream cargo test --workspace`
3327 passed, 0 failed, 10 ignored; `tests/dt_vs_seed.rs` and
`tests/dt_vs_policy.rs` also with `GSTORE_DISK_QUERY_MODE=memory` and with
`--features rocksdb`; clippy `-D warnings` (workspace, and gstore with
`--features rocksdb`), rustdoc `-D warnings`, `cargo +1.89 check
--all-targets` clean.

Review re-measurement (round 2, independent session 2026-12-13
16:42–18:10 UTC, load 6–15 on the 4 vCPUs from other agents' builds and
measurements). Binaries: **base** = `/home/user/imdb-bench/bin-baseline`
(rustc 1.89.0, `--features rocksdb`); **base 1.99** = f585d65 rebuilt with
rustc 1.99.1 from a source export (same command as above); **branch** =
0cdf92e (this package's code; the review commits change tests and docs
only), rustc 1.99.1. Every answer of every run OK.
- Snapshot, `devcheck BIN --all --warm 3` (38/38 OK each), warm medians
  base / base 1.99 / branch: q09 53.0 / 55.2 / 1.45; q16 191 / 207 / 1.50;
  a02 118 / 118 / 0.60; a05 55.0 / 56.9 / 1.89; x01 93.3 / 92.3 / 0.84;
  q10 223 / 255 / 86.1; q12 453 / 472 / 278; q07 256 / 273 / 191; q18
  396 / 362 / 232; **x02 47.8 / 54.4 / 158; x07 36.5 / 36.4 / 50.6**; every
  other query 0.75–1.02 × base. Point controls (`devcheck BIN q01 q03 q15
  q19 q20 x04 --warm 30`, two interleaved rounds, base 1.99 vs branch):
  0.10–0.55 ms on both, no overhead (q01 0.147, 0.121 vs 0.100, 0.128).
- On-disk database, Stream (`devcheck BIN --all --mode stream --warm 1`,
  38/38 OK each), base / branch: q09 9.22 / 2.30; q16 360 / 2.09; a02 4.32
  / 0.75; a05 5.08 / 2.12; x01 33.1 / 2.93; q12 831 / 575; q17 2910 /
  1980; q07 479 / 489 (no gain on this layout: the listing was cheap);
  **x02 10.4 / 550; x07 5.69 / 209**; the rest 0.83–1.15 × base (noise at
  this load).
- On-disk database, Materialize (`devcheck BIN q09 q16 x02 x07 a02 x01 q07
  --mode materialize --warm 3`), base 1.99 / branch: q09 44.9 / 2.47; q16
  170 / 0.97; a02 25.9 / 0.55; x01 96.9 / 0.89; q07 205 / 194; **x02 10.1 /
  159; x07 1.69 / 43.4**.
- Order: `compare.py BIN --save DIR` (snapshot) and `compare.py BIN --db
  …/imdb_disk.db --env GSTORE_DISK_QUERY_MODE=stream --save DIR`, base
  1.99 vs branch, raw JSON compared row by row: 37 of 38 identical in
  identical order on both layouts; q09 another valid slice (the documented
  large decline). Confirms the numbers above.

## Requests/Not yet
- Integrator / reviewer decision: the accepted slower shape is much
  costlier on the disk layout than the round-1 snapshot numbers suggested
  (x02 Stream 6 → 379 ms, x07 Stream 1.3 → 120 ms; see Measured numbers),
  while the targets gain on every layout (q16 Stream 223 → 1.6 ms). Not
  changed here: the reviewed design declines on the store's bound only.
  Refinement for docs/REFACTOR_BACKLOG.md: estimate the overlap before
  declining — probe a deterministic strided sample of the cheapest bit
  class's members (through `VsTree::probe` on an in-memory tree, through
  the store's edge lookups on an out-of-core one) and seed after all when
  the sample says the seed is small; the store has no cheap class-sampling
  call today (`subs_by_p` / `objs_by_p` return whole lists).
  Review (round 2): confirmed on all three layouts (Measured numbers,
  review re-measurement): on the disk layout the large decline is worth
  9.2 → 2.3 ms (q09), 360 → 2.1 ms (q16), 33 → 2.9 ms (x01), 4.3 → 0.75
  ms (a02) in Stream and 45–170 → 0.6–2.5 ms in Materialize, and costs
  10 → 550 ms (x02) and 5.7 → 209 ms (x07) in Stream, 10 → 159 / 1.7 → 43
  ms in Materialize; q07 (an unanchored join of two large populations that
  do overlap) gains on the snapshot (256 → 191 ms) and nothing on Stream.
  Without the seed that variable is planned and joined as under `Off`
  (x02 / x07: a full scan of the smaller population, each row probed in
  the other). Kept as reviewed. A disk-only alternative to the sample:
  an out-of-core seed is a listing whose cost the same exact counts price
  (`retain_with_classes` already chooses between lists and lookups by
  them), so it could be kept when that price is below the BGP's cheapest
  full scan of a pattern of the variable — but that changes the
  out-of-core plans again (G3) and needs its own review.
- Pre-existing, outside this package's files: `RUSTDOCFLAGS='-D warnings'
  cargo doc -p gstore --no-deps --features rocksdb` fails on the base code
  in `src/backend/rocks.rs` (module docs: a link to the private
  `SEEK_RUN`, three redundant explicit link targets such as
  ``[`note_read_error`](crate::store::read_scope::note_read_error)``). CI's
  rustdoc step runs with default features only, so CI is green; the owner
  of `src/backend/rocks.rs` should fix the links.
- docs/DESIGN.md, CHANGELOG.md, docs/REFACTOR_BACKLOG.md: the notes above
  (shared documents are not edited by packages).
- Integration (review, round 2): `optimizer::plan_reads_candidates` is
  exact only for the planners as they read candidate sets on this branch
  (the DPs: `min(statistic, |set|)` distinct-value estimates of variables
  two patterns share; the greedy planner: its nodes' sets). A package that
  makes the cost model read a variable's set anywhere else must make that
  function `true` there, or a *single* decline changes the plan. In
  particular filter-plan's `FilterEstimates` (equality selectivity
  `k / NDV`): if that NDV is the candidate-capped one of `build_ndv`, a
  subject variable of one pattern compared by a pushed `FILTER` conjunct
  (`?x :p ?y FILTER(?x = <iri>)`) is read by the plan, and the rule must
  say so. Likewise sip-join's `prepare_bgp_restricted` skips the VS-tree
  for plans that do not depend on candidate sets (one pattern, a constant
  star, a cached plan); the two rules should stay consistent. The
  randomized plan-equality tests in `src/query/vs_policy_tests.rs`
  (`one_pattern_declines_keep_the_plan_and_the_rows_on_every_planner`,
  `mixed_and_repeated_variables_keep_the_plan`) run BGPs without FILTERs;
  after the merge, extend them with pushed FILTER conjuncts.
