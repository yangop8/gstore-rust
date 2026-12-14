# perf-sip-join — order-preserving sideways information passing for OPTIONAL, groups and UNION

## Changelog
- **Behaviour change (materializing evaluator):** an OPTIONAL whose left
  side has no solution no longer evaluates its right side, as the streaming
  executor (`LIMIT` / `ASK` / `EXISTS`) already did. This includes an
  OPTIONAL nested in another OPTIONAL's right side when none of its left
  solutions is compatible with the outer left solutions (the restriction
  below leaves its left side empty). An error only such a right side
  would raise (a failing or denied `SERVICE`, an exceeded property-path
  budget) is therefore no longer reported for such a query. Results are
  otherwise unchanged.
- **Order (one corner case):** queries without `ORDER BY` keep their
  solution order, except when all of these hold: the right side of an
  OPTIONAL that is now skipped (previous item) holds a BGP of two or more
  patterns that is not a constant star of up to three patterns; a BGP
  evaluated after it in the same query has the same compiled patterns (the
  plan cache's key); and the two differ in their FILTER substring
  constraints (`CONTAINS`, `STRSTARTS`, `STRENDS`, plain `REGEX`). The
  later BGP then plans for itself instead of reusing the plan cached for
  the skipped one, so its solutions — and a `LIMIT`/`OFFSET` slice without
  `ORDER BY` — may come in another, equally valid order. The streaming
  executor already behaved this way.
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
    Anything the store does not count is always restricted — unless the
    restriction cannot reach a BGP of it (an OPTIONAL right side that is a
    BIND, VALUES, sub-SELECT, GRAPH, SERVICE or path is evaluated in full
    without building the value sets).
  - Streaming executor: an OPTIONAL whose right side is a left-deep BGP
    without a mixed variable, starting with a pattern on a variable the
    left side binds, is looked up for each left solution, using one plan
    prepared once. When these lookups have cost about one full evaluation,
    the right side is evaluated in full with the same plan and probed for
    the remaining left solutions. A lookup is charged 64 posting-list
    entries for each store lookup it makes (one for the first pattern,
    one for each solution of a step before the last) plus the solutions
    it extends. The full evaluation is
    estimated by what it surely does: its first step reads the triples the
    first pattern matches with its own constants (`count_s_by_po` /
    `count_o_by_sp` / `count_po_by_s` / `count_ps_by_o` for a constant end,
    else the predicate's or the store's count), and its second step looks
    up each solution of the first, 64 entries each, counted where the
    candidate sets tell how many there are (all those triples when no
    variable of the first pattern has a candidate set; the candidates of
    its one variable when the rest is constant). Later steps are not
    counted. `EvalStats::join_probe_rows` also counts the right solutions
    each lookup hands out.
  - A restricted BGP whose plan cannot depend on the candidate sets (one
    pattern, a constant star, or a cached plan) skips the VS-tree
    refinement under every `VsPolicy`, and no decision is counted in
    `vs_stats()`. So does the BGP right side of a streamed OPTIONAL (it is
    prepared once for the per-solution lookups), also when it then runs in
    full. Any other restricted BGP is refined, planned and cached exactly
    as before.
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
    compared in order. A second randomized test also generates mixed
    variables, VALUES rows with UNDEF and sub-SELECTs with LIMIT. It also
    runs 87 adversarial shapes.
  - `tests/dt_sip_join_layouts.rs`: 21 queries on memory, snapshot, disk
    Materialize/Stream and RocksDB, each also inside an open transaction
    and after its rollback.
  - `tests/dt_sip_join_work.rs`: work counters (`bgp_bindings`,
    `join_probe_rows`, VS-tree reads, index entries read through a
    counting store). Five of its nine tests fail on the base code. Of
    the other four, one bounds the cost of the streamed lookups on any
    code, and three compare `SipMode::Auto` with `Off` through the new
    test hook: one fails when the lookups are budgeted by the predicate's
    count instead of the first pattern's own count, one when the budget
    leaves out the second step's lookups, and one when a lookup is charged
    one store lookup however many it makes.
  - 14 `sip-*` probes in `tests/executor_differential.rs`.
  - Unit tests: the hash join on either build side and at the
    inline/allocated key boundary, all-variable candidate lookups
    against the filtered scan, and the streamed lookups' estimate of the
    first step's solutions.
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
  left solution does not evaluate its right side (nor does one nested in
  another OPTIONAL's right side whose left solutions are all incompatible
  with the outer left side), so errors only that right side would raise
  are not reported, by either executor.
- CHANGELOG.md: the order corner case under "Changelog" above, with its
  exact conditions (plan guarantee G3).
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
three binaries in every session (38/38 for `--all`). The two bases are
within run-to-run noise of each other, so the differences below are the
code's, not the compiler's.

Session 1, quiet machine. The branch binary is 4e8c256; 2cfd914 (no
`triple_count` call for an all-variable scan without candidates, which
costs one field read on this store) and the round-2 review's changes to
the streamed lookups' budget (session 3) came later.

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

Session 2: 2cfd914, before the round-2 review. The machine was busy with
other jobs (1-min load 5–22), so these numbers are noisier.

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

Session 3 (round-2 review): the final code, 8b0a481 (later commits change
only docs and tests), against the same base binaries and, for the lookup
budget, two earlier states of this branch: **v1** = 5f37bad (budget: the
predicate's count, as in the reviewed design) and **v2** = 005ec94 (budget:
what the first pattern matches with its own constants, without the second
step). The machine was busy (1-min load 3–10, other jobs and at times this
branch's test suite), so small differences are noise.

- Targets, warm 5 (base 1.99.1 / base 1.89 / branch; load 3.1 / 6.4 / 5.8):
  - q02: 318 / 331 / 1.02 ms
  - q04: 997 / 1038 / 3.96 ms
  - q05: 3673 / 3841 / 3.69 ms
  - q10: 221 / 229 / 93.1 ms
  - x03: 675 / 711 / 733 ms
  - x08: 12855 / 12960 / 0.151 ms
  - x11: 2173 / 2135 / 0.152 ms
  - x12: 314 / 338 / 0.210 ms
  - x13: 311 / 325 / 0.423 ms
  - server VmHWM: 5273 / 5286 / 2796 MiB
- `--all`, warm 3: 38/38 OK for base 1.99.1 and the branch. Apart from
  the targets, the largest gaps (x03, a01, x06, q18, x10: up to 12 %)
  were re-measured alternating base 1.99.1 and branch twice (warm 5, load
  6.4–7.5): x03 701 / 700 and 684 / 655 ms, a01 174 / 173 and 184 / 171
  ms, x06 359 / 390 and 360 / 358 ms, q18 330 / 339 and 348 / 340 ms, x10
  7630 / 7663 and 7424 / 7406 ms. q06 / q07 / q08 (19 %, 12 %, 5 % in the
  `--all` run of v2) came out 533 / 519, 260 / 262 and 965 / 848 ms.
- On-disk Stream mode, warm 3 (base 1.99.1 → branch, load 8.5–9.2): q02
  330 → 4.42, q04 904 → 4.78, q05 4441 → 3.35, q10 116 → 29.8, x03 618 →
  560, x08 14770 → 0.214, x11 3114 → 0.178, x12 304 → 0.629, x13 310 →
  0.847 ms; server VmHWM 2834 → 334 MiB.
- Scratch queries for the streamed OPTIONAL, not in the kit. S3: the
  titles of one year (`?m ont:startYear Y`), `OPTIONAL { ?m ont:genre G ;
  ont:numVotes ?n }`, `ORDER BY DESC(?n) ?m LIMIT 10` (streamed Top-K),
  with G a genre of far fewer titles than the year has. S5: the same with
  `ont:titleType T` for a title type of many more titles than the year.
  S6: S3 as `COUNT(*)` (materializing). S7: S5 without `ORDER BY`, with a
  `LIMIT` above the result size. S8: S3 with a genre of many more titles
  than the year. S9: S3 with a genre of about as many titles as the year,
  the budget's worst case. S4: `?m ont:director ?d OPTIONAL { ?m
  ont:averageRating ?r BIND(?r AS ?x) }` as `COUNT(*)`, a right side the
  restriction cannot reach. `compare.py --save` gave byte-identical
  answers for base 1.99.1 and the branch, S1–S9.
  - Snapshot, warm 5 (base 1.99.1 / branch, load 5.8): S1 892 / 864, S2
    1252 / 681, S3 4.45 / 4.98, S4 715 / 712, S5 94.0 / 43.9, S6 2.73 /
    1.74, S7 97.7 / 49.0, S8 110 / 49.0, S9 12.5 / 16.4 ms.
  - The budget variants back to back (v1 / v2 / branch, warm 5, load 9–10,
    so all slower): S3 22.9 / 8.93 / 9.91, S5 44.3 / 99.2 / 50.6, S7 46.1
    / 100.0 / 48.2, S8 45.8 / 117 / 47.5, S9 12.1 / 13.6 / 17.4 ms. At
    load 3–5 earlier: S3 4.72 (base 1.99.1) / 8.99 (v1) / 4.87 (v2), S5
    100 / 43.8 / 99.8 ms.
  - On-disk Stream mode, warm 3 (base 1.99.1 → branch, load 9.3): S3 20.8
    → 12.1, S5 124 → 38.2, S7 125 → 28.1, S8 155 → 35.3, S9 21.0 → 26.8
    ms.

  So the final budget keeps v1's gain where the right side's first
  pattern is large (S5, S7, S8: about twice as fast as the base) and v2's
  protection where it is small (S3: within about 12 % of the base, where
  v1 took about twice as long). S9 is the price: a right side about as
  large as the left side reaches the budget late and then runs in full
  (+31 % snapshot, +28 % Stream); by design at most about twice the right
  side's work.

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
  - a streamed per-row lookup whose first pattern is all variables (its
    budget).

  On a cluster that is one call per shard. While shards overlap it reads
  every predicate's list, which is as much as an unrestricted scan, even
  when the operand is then evaluated restricted. The count is not cached
  per query. An all-variable scan without candidates no longer asks for
  it (2cfd914). Likewise every counted `?s <p> ?o` operand asks for
  `count_so_by_p`, which the cluster views (`ShardedStore`, `Checked`)
  answer with the trait default, the length of the merged `so_by_p` list:
  one more read of that predicate's list per counted operand (the
  optimizer already asks the same for such patterns of larger BGPs). An
  override answering from `pred_card` (summed per shard, merged while
  shards overlap) would make it cheap; not done here (outside this
  package's files).
- Deviation from the reviewed design (item 4, "estimated from the
  predicate count"), round-2 review: budgeted by the predicate's count, a
  right side starting with a rare constant (`?m :genre "rare" ; :votes
  ?n`) was looked up for every left solution although its full
  evaluation reads a few hundred triples (scratch query S3 below: 1.9×
  the base's time), and one starting with a common constant switched to
  the full evaluation while the lookups were still far cheaper (S5). The
  budget is now the estimate described under "Changelog".
- The streamed lookups' budget can still miss either way. When candidate
  sets from the other patterns let the full evaluation's first step read
  fewer triples than its pattern matches (a lookup per candidate instead
  of the list), the lookups can run on for up to that count / 64 left
  solutions before the switch. Steps after the second are not counted,
  so for a long right side the switch can come while the lookups are
  still cheaper. As with any such budget, a left side just large enough
  to reach it costs up to about twice the full evaluation of the right
  side (scratch query S9 under "Measured numbers": +31 %). Knowing the
  left side's size up front (a counted left BGP) would avoid that; not
  done here.
- The streaming executor's group decides the payoff rule by the smallest
  of the conjuncts evaluated before a counted one, which need not bind the
  counted conjunct's variables; the restriction then comes from a larger
  conjunct and only filters (results unchanged). The materializing
  evaluator uses the joined solutions' count.
- Not done: the streamed MINUS right side and non-BGP streamed OPTIONAL
  right sides are still evaluated in full on the first left solution.
  Sub-SELECT and GRAPH are never restricted.
