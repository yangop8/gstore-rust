# perf-sip-join — order-preserving sideways information passing for OPTIONAL, groups and UNION

## Changelog
- **Behaviour change (materializing evaluator):** an OPTIONAL whose left
  side has no solution no longer evaluates its right side, as the streaming
  executor (`LIMIT` / `ASK` / `EXISTS`) already did. An error only the right
  side would raise (a failing or denied `SERVICE`) is therefore no longer
  reported for such a query. Results are otherwise unchanged.
- Faster OPTIONAL, group and UNION queries with a selective side (new
  module `src/query/sip.rs`, both executors). Rows and their order are
  unchanged; there is no API or format change:
  - An OPTIONAL's right side is evaluated restricted to the values that
    every left solution gives the variables they share. A BGP takes these
    values as candidate sets after its plan has been chosen, so the plan,
    the plan cache and the order of its solutions stay those of the full
    evaluation. The restriction passes through UNION, FILTER (except a
    FILTER with a volatile function or EXISTS), nested groups and the left
    side of a nested OPTIONAL or MINUS. It never reaches BIND, VALUES,
    sub-SELECT, EXISTS, GRAPH, SERVICE, property paths, the right side of a
    MINUS or OPTIONAL, or a BGP with a mixed predicate variable. Predicate
    variables and synthetic ids are never restricted.
  - In a group, a conjunct the store counts exactly (a single pattern
    `?s <p> ?o` or `?s ?p ?o` with distinct, non-mixed variables, or a UNION
    of such patterns) is not evaluated up front. Its exact count
    (`count_so_by_p` / `triple_count`) is the size the greedy join order
    uses, so the order is the same as before. The conjunct is evaluated at
    its turn, restricted to the values bound by the conjuncts joined before
    it (`Evaluator::join_plan`, shared by both executors). This covers the
    kit's `{ ?m :p :x } . { … } UNION { … }` shape.
  - Payoff rule: a conjunct or right side the store counts exactly is
    restricted only when fewer than half that many solutions pass into it.
    Anything the store does not count is always restricted.
  - Streaming executor: an OPTIONAL whose right side is a left-deep BGP
    starting with a pattern on a variable the left side binds is looked up
    for each left solution, using one plan prepared once. When these
    lookups have cost about one full evaluation (the first pattern's
    predicate count, or the triple count for a predicate variable), the
    right side is evaluated in full with the same plan and probed for the
    remaining left solutions. `EvalStats::join_probe_rows` also counts the
    right solutions each lookup hands out.
  - A restricted BGP whose plan cannot depend on the candidate sets (one
    pattern, a constant star, or a cached plan) skips the VS-tree
    refinement under every `VsPolicy`, and no decision is counted in
    `vs_stats()`. Any other restricted BGP is refined, planned and cached
    exactly as before.
  - A restricted all-variable pattern `?s ?p ?o`, e.g. `?m :title "X" .
    { ?m ?p ?o }` or `OPTIONAL { ?m ?p ?o }`, looks up each subject (or
    object) candidate and sorts the result back into the whole-store scan's
    `(p, s, o)` order. It no longer reads every triple of the store and
    filters them (round-1 review fix). An all-variable scan without
    candidates does not ask the store for its triple count.
  - The hash join (`join_sets_hash`) builds its table on the smaller side.
    The output is still left-major, right-minor whatever the hasher, and
    keys of up to four shared variables are not allocated.
- New tests:
  - `tests/dt_sip_join.rs`: randomized equivalence with SIP off, `Auto`
    and `Always`, each with the materializing and the streaming executor,
    with and without a VS-tree (policies `Tree`, `Auto`, `Off`). Rows are
    compared in order. It also runs 56 adversarial shapes.
  - `tests/dt_sip_join_layouts.rs`: memory, snapshot, disk
    Materialize/Stream and RocksDB, each also inside an open transaction
    and after its rollback.
  - `tests/dt_sip_join_work.rs`: work counters (`bgp_bindings`,
    `join_probe_rows`, VS-tree reads, index entries read through a
    counting store). Five of its six tests fail on the base code; the
    sixth bounds the cost of the streamed lookups.
  - 14 `sip-*` probes in `tests/executor_differential.rs`.
  - Unit tests: the hash join on either build side and at the
    inline/allocated key boundary, and all-variable candidate lookups
    against the filtered scan.
  - Hidden test hook: `gstore::query::engine::sip_mode_on_this_thread`
    (`SipMode::{Off, Auto, Always}`).

## GAP_PLAN status line
none

## Docs notes
- docs/DESIGN.md (query engine):
  - An OPTIONAL's right side and a group's exactly counted conjuncts are
    evaluated restricted to the values bound by the solutions before them
    (`src/query/sip.rs`, whose module docs give the restriction contract
    and how far the restriction reaches).
  - The group join order now uses the store's exact counts for counted
    conjuncts. This relies on contract C1 (`count_so_by_p`), and on
    `triple_count` equalling `iter_all`'s length. The `TripleSource` docs
    say so now.
  - Skipping the VS-tree refinement for restricted BGPs relies on the tree
    holding a superset of each entity's signature (it is used only while
    `index_valid`).
- README.md "SPARQL semantics and known deviations": an OPTIONAL with no
  left solution does not evaluate its right side, so errors only that
  right side would raise are not reported, by either executor.
- docs/BENCHMARKS.md: the kit's OPTIONAL and UNION queries (numbers below).

## Measured numbers
Kit: `python3 -I /home/user/imdb-tools/devcheck.py BIN …` on the snapshot
database (28,325,884 triples), query cache off, default VS policy (auto),
4 CPUs; warm medians. Binaries: **base 1.89** =
`/home/user/imdb-bench/bin-baseline` (f585d65, rustc 1.89.0, features
rocksdb); **base 1.99.1** = a release build of f585d65 with rustc 1.99.1,
the branch's compiler, to tell compiler effects from code effects;
**branch** = a release build of this branch with rustc 1.99.1. Every
answer was checked against the kit's expected answers: all OK for all
three binaries in both sessions (38/38 for `--all`). The two bases are
within run-to-run noise of each other, so the differences below are the
code's, not the compiler's.

Session 1, quiet machine. The branch binary is 4e8c256; the final head
adds only 2cfd914 (no `triple_count` call for an all-variable scan
without candidates, which costs one field read on this store).

`devcheck.py BIN q02 q04 q05 q10 --warm 5` (1-min load 7.4 / 2.7 / 1.2):

| query | base 1.89 | base 1.99.1 | branch |
|---|---|---|---|
| q02 | 344 ms | 351 ms | 1.22 ms |
| q04 | 1057 ms | 1050 ms | 1.78 ms |
| q05 | 4142 ms | 3889 ms | 2.07 ms |
| q10 | 236 ms | 223 ms | 88.4 ms |

The server's peak RSS (VmHWM) at the end was 3269 / 3252 / 2528 MiB, against
2526 MiB after open.

`devcheck.py BIN --all` (warm 3, 1-min load about 1.0). These queries got
faster (base 1.89 / base 1.99.1 / branch):

| query | base 1.89 | base 1.99.1 | branch |
|---|---|---|---|
| q02 | 357 ms | 359 ms | 1.21 ms |
| q04 | 1109 ms | 1140 ms | 1.79 ms |
| q05 | 4032 ms | 4050 ms | 2.61 ms |
| q10 | 243 ms | 229 ms | 89.0 ms |
| x08 | 14606 ms | 12932 ms | 0.238 ms |
| x11 | 2541 ms | 2155 ms | 0.278 ms |
| x12 | 361 ms | 413 ms | 0.456 ms |
| x13 | 437 ms | 329 ms | 0.655 ms |

x03 has a huge left side and a counted right side, which the payoff rule
evaluates in full: 720 / 697 / 725 ms. Every other query stayed within
run-to-run noise. The largest branch/base-1.99.1 gaps were:

- q11: 8198 vs 7558 ms (base 1.89: 8024)
- x10: 7825 vs 7454 ms (8612)
- a03: 7715 vs 7570 ms (7451)

Right afterwards they were re-measured, alternating base 1.99.1 and branch
(warm 5, load 1.0–1.5):

- q11: 7783 / 7756 ms
- x09: 7756 / 7758 ms
- x10: 7298 / 7797 ms
- a03: 7737 / 8259 ms
- x03: 728 / 723 ms
- q07: 257 / 252 ms
- q08: 884 / 888 ms

In session 2 the same comparison came out the other way round: x10 8193 / 7741 ms, a03
8488 / 8519 ms. None of them runs the changed code. The single all-variable
pattern of x10 only reached the `triple_count` call that 2cfd914 removes.

Session 2: the final head 2cfd914. The machine was busy with other jobs
(1-min load 5–22), so these numbers are noisier.

- Targets, warm 5 (base 1.99.1 / branch / base 1.89):
  - q02: 334 / 1.12 / 446 ms
  - q04: 1054 / 2.31 / 1338 ms
  - q05: 4412 / 2.19 / 5061 ms
  - q10: 364 / 136 / 276 ms
- `--all`, warm 3 (base 1.99.1 → branch):
  - q02: 419 → 0.732 ms
  - q04: 1307 → 1.54 ms
  - q05: 5398 → 2.36 ms
  - q10: 357 → 117 ms
  - x08: 24005 → 0.193 ms
  - x11: 3485 → 3.79 ms
  - x12: 560 → 0.251 ms
  - x13: 543 → 0.661 ms
  - x03: 1281 → 1109 ms
- On-disk database in Stream mode, `devcheck.py BIN q02 q04 q05 q10 x03
  x08 x11 x12 x13 --mode stream --warm 3` (base 1.99.1 → branch):
  - q02: 339 → 1.10 ms
  - q04: 1103 → 2.06 ms
  - q05: 4832 → 2.72 ms
  - q10: 131 → 22.8 ms
  - x03: 674 → 587 ms
  - x08: 16243 → 0.453 ms
  - x11: 3191 → 0.287 ms
  - x12: 355 → 0.654 ms
  - x13: 342 → 0.953 ms
  - server VmHWM: 2785 → 238 MiB
- Scratch queries, not in the kit, given with `--sparql` (warm 5, base
  1.99.1 → branch). `compare.py --save` gave byte-identical answers for
  both binaries:
  - S1 `SELECT (COUNT(*) AS ?c) WHERE { ?m ont:director ?d OPTIONAL {
    ?m ont:averageRating ?r ; ont:numVotes ?v } }` is the known slow
    shape: a huge left side with an uncounted right side, always
    restricted. 873 → 903 ms (+3 %).
  - S2 `SELECT (COUNT(*) AS ?c) WHERE { ?m ont:director ?d . { ?m
    ont:averageRating ?r } UNION { ?m ont:startYear ?r } }` is a counted
    UNION after a large counted conjunct. 1273 → 714 ms.
  - The second alternated round of this run has no x10 and nothing after
    it. Both servers, base and branch, were killed at x10 for lack of
    memory: x09 and x10 peak at about 7.8 GiB, and other jobs were running.
- What remains of q10 is VS-tree work under the default policy. With
  `--vs off`, q10 takes 2.25 ms on the branch (q05: 1.92 ms) and 83.4 ms
  on base 1.99.1. A probe with `VsPolicy::Tree` showed that only q10's
  first, unrestricted BGP consults the tree, because the restricted ones
  skip it. Fewer useless VS-tree seeds is package vs-seed's subject.

Not measured here: RocksDB and disk Materialize timings. Their answers
are covered by `tests/dt_sip_join_layouts.rs`.

## Requests/Not yet
- Known slow shape, kept as designed: an OPTIONAL right side the store does
  not count exactly (for example a two-pattern BGP) is always restricted,
  even when the left side is huge. Building the value set then costs a sort
  of the left side's values for little gain. The kit has no such query; the
  scratch query S1 under "Measured numbers" has this shape (+3 %, within
  noise). The kit's x03 has a huge left side but a counted right side, so
  the payoff rule evaluates that right side in full, as before.
- Cluster stores, for a later round: in these cases the evaluator asks the
  store for `triple_count`:
  - an exactly counted `?s ?p ?o` conjunct or OPTIONAL right side;
  - a streamed per-row lookup whose first pattern has a predicate
    variable (its budget).

  On a cluster that is one call per shard. While shards overlap it reads
  every predicate's list, which is as much as an unrestricted scan, even
  when the operand is then evaluated restricted. The count is not cached
  per query. An all-variable scan without candidates no longer asks for
  it (2cfd914).
- Plan-cache corner (not an ordering guarantee break of this package's
  operators, listed for completeness): the materializing evaluator no
  longer prepares the right side of an OPTIONAL with no left solution. A
  structurally identical BGP later in the same evaluation with different
  `FILTER` substring constraints therefore plans for itself instead of
  reusing the cached plan, as the streaming executor already did.
- Not done: the streamed MINUS right side and non-BGP streamed OPTIONAL
  right sides are still evaluated in full on the first left solution.
  Sub-SELECT and GRAPH are never restricted.
