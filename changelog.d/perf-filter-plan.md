# perf-filter-plan — FILTER pushdown into BGPs and filter selectivity in the join order

## Changelog
- **Order (filter estimates):** a FILTER's selectivity now steers the join
  order of the BGP under it, so such a BGP may run another plan and list
  the same solutions in another order. This happens only where all of
  these hold: the FILTER is directly over a BGP, or over a chain of BINDs
  of pushable expressions (below) over one — not an OPTIONAL's own FILTER,
  which is its left-join condition — and none of its conjuncts is
  volatile; the BGP has at least two patterns, is not a constant star of
  up to three patterns and has no mixed predicate variable; one of the
  FILTER's top-level `&&` conjuncts compares a BGP variable with a
  constant by `=`, `sameTerm`, `IN` (constants only), `<`, `<=`, `>` or
  `>=`; and the plan chosen with that estimate differs from the plan chosen
  without it and scans in full at most 4× as many triples
  (`optimizer::ESTIMATE_SCAN_LIMIT`). What follows from the order follows
  too, each as valid under SPARQL as before: the order of the solutions
  where `ORDER BY` does not fix it (all of them without `ORDER BY`, ties
  with it), the rows a `LIMIT` / `OFFSET` slice keeps (also a
  sub-SELECT's), the order of `GROUP BY` groups and the values of
  `GROUP_CONCAT` and `SAMPLE`. Pushdown on its own (next item) changes no
  order.
- **Behaviour change (errors):** a FILTER conjunct that cannot be checked
  early (an `EXISTS`, or one mentioning a variable the BGP does not bind)
  now runs only on the solutions the pushed conjuncts let
  through. An error only such a conjunct raises — an `EXISTS` holding a
  failing or denied `SERVICE` — is therefore no longer reported for a
  solution a pushed conjunct rejects (`false && error` is `false`), by
  either executor. Before, `&&` evaluated both operands on every solution.
- Faster FILTER queries (new module `src/query/filter_push.rs`, both
  executors, the sideways-passing restricted path and DP-B). Rows are
  unchanged; there is no API or format change:
  - A FILTER over a BGP is split into its top-level `&&` conjuncts. A
    conjunct is *pushed* when its value depends only on the variables it
    mentions — variables, constants, `&&`, `||`, `!`, unary and arithmetic
    operators, comparisons, `IN`, XSD casts and the pure built-ins (never
    `EXISTS`, aggregates, `RAND`, `NOW`, `UUID`, `STRUUID`, `BNODE`, graph
    built-ins, user functions, `PFN` or the advanced graph functions) — and
    every variable it mentions is bound by the BGP's patterns. A pushed
    conjunct is checked on the partial solutions of the first join step
    that binds all its variables (a left-deep plan: a stable compaction of
    each step's new rows, 4,096 at a time, or, streamed, before going
    deeper); in a bushy plan at every lowest join-tree node binding them,
    on the node's rows before they are joined further. The other conjuncts
    stay at the end, per FILTER expression and in their order.
  - A pushed conjunct of one variable remembers its verdict per value of
    the variable, for up to 4,096 values (then it is evaluated on each
    solution again): a range over a year checked on millions of partial
    solutions is evaluated once per year.
  - Nothing is pushed into a BGP with a mixed predicate variable, nor past
    a volatile conjunct (it would run on fewer solutions): the FILTER is
    then evaluated after the BGP exactly as before.
  - A FILTER over `BIND(e AS ?k)` over a BGP (or over a chain of BINDs over
    one; the kit's q08 shape): when `e` is pushable and no conjunct is
    volatile, the pushable conjuncts not mentioning `?k` move below the BIND
    into the BGP, and the BIND extends only the solutions that pass them.
  - Filter estimates in the cost model (`src/query/optimizer.rs`, "Filter
    estimates"): an equality with `k` constants keeps `k / NDV` of the rows
    binding the variable, an open range a third
    (`optimizer::RANGE_SELECTIVITY`), `!=` all of them. Each step still
    costs its unfiltered output and passes on only the estimated
    survivors. The plan chosen with the estimates is kept only when it
    scans in full (its first pattern, or every leaf of a bushy tree) at most
    `ESTIMATE_SCAN_LIMIT` = 4 times as many triples as the plan chosen
    without them; otherwise that plan runs (round-1 review fix: estimates
    alone traded the anchored start of a shape like the kit's x01 for a
    full scan of the names). Each of the two searches has its own
    `OPT_WORK_BUDGET`; a cancel between them returns the first plan,
    uncached. The estimates are part of the plan-cache key; the plan chosen
    without them is still cached under the patterns' plain key.
  - Accepted cost: a shape like the kit's x06, `?p :birthYear ?b ; :name ?n
    FILTER(?n = "…")`, would profit from starting with the names, but that
    scan is more than 4× the base plan's start, so it keeps the base plan.
  - The sideways-information-passing restricted evaluation of a FILTER
    over a BGP pushes the same conjuncts and runs the same plan as the full
    evaluation; DP-B's solution positions use the same plan too.
  - Streamed loops whose rows a pushed conjunct drops poll the cancel check
    at least every 1,024 dropped rows; the materializing compaction every
    1,024 rows.
- New tests:
  - `tests/dt_filter_plan.rs`: randomized equivalence (two generators, 1,620
    queries; the second also with mixed variables, VALUES rows with UNDEF
    and sub-SELECTs with LIMIT) and 80 adversarial shapes (nested
    OPTIONALs, UNION branches leaving the filtered variable unbound, BIND
    and VALUES terms not in the store, EXISTS / NOT EXISTS / MINUS with
    inner FILTERs, empty patterns, GRAPH ?g filters, errors, ranges, IN,
    volatile conjuncts, BIND chains, ORDER BY / LIMIT / Top-K / GROUP BY).
    With pushdown and the plans unchanged, every query gives pushdown off's
    rows in order; with the estimates the same multiset (queries with a
    LIMIT/OFFSET: the same success or failure); in every mode both
    executors agree row for row, with sideways information passing off
    and `Always`, without and with a VS-tree. Also: bushy plans (bow-tie
    shapes, checked to run as a binary join, against left-deep plans),
    19 shapes over a larger dataset whose plans the estimates change (8
    of them list their rows in another order), 9 shapes whose conjuncts
    of one variable see more values than they remember verdicts for (and
    steps of more than one 4,096-row batch), the hook's restore, and that
    nothing is pushed past a volatile conjunct or into a mixed BGP.
  - `tests/dt_filter_plan_layouts.rs`: 15 queries on memory, snapshot,
    disk Materialize/Stream and RocksDB, each also inside an open
    transaction and after its rollback; and the error behaviour change on
    every layout.
  - `tests/dt_filter_plan_work.rs`: work counters (`bgp_bindings`), against
    the same query unfiltered or with an unestimable form of its FILTER.
    Four of its five tests fail on the base code (pushdown into a BGP, below
    a BIND, into a sideways-restricted right side; estimates steering the
    order); the fifth guards the anchored start (x01 shape).
  - Unit tests (optimizer): the per-variable selectivity and filtered NDV,
    the estimates' canonical form, a filtered start chosen within the scan
    bound and refused beyond it, a stop between the searches, the x01 shape
    (a step costs its unfiltered output; the bound keeps the anchored
    start), and the estimates in the greedy/2-opt search of a large BGP.
  - Hidden test hook: `gstore::query::engine::filter_pushdown_on_this_thread`
    (`FilterPushdown::{Off, Push, On, Unbounded}`; `On` is the default).

## GAP_PLAN status line
none

## Docs notes
- docs/DESIGN.md (query engine): a FILTER over a BGP (or over BINDs over
  one) is checked inside the BGP's joins as soon as its variables are
  bound, and its comparisons with constants are filter estimates of the
  join order (`src/query/filter_push.rs`, whose module docs give the
  contract: which conjuncts move, where they are checked, the scan bound,
  and the one order change with its exact conditions; the optimizer's
  module docs, "Filter estimates", give the cost model).
- README.md "SPARQL semantics and known deviations": a FILTER conjunct
  that is not checked early (EXISTS) runs only on the solutions the other
  conjuncts let through, so an error only it would raise is not reported
  for solutions they reject (`false && error` is `false`).
- CHANGELOG.md: the order item under "Changelog" above, with its exact
  conditions (plan guarantee G3).
- docs/BENCHMARKS.md: the kit's FILTER queries (numbers below).

## Measured numbers
`python3 -I /home/user/imdb-tools/devcheck.py BIN q06 q08 q17 q18 x01 x06
--warm 5`, one session, 4 CPUs shared with other builds (load 2–4), warm
medians in ms, all answers OK. "base 1.89" is the kit's baseline
(`f585d65`, 1.89.0), "base" this branch's base `261fa0a` (the sip-join
head) built with 1.99.1, "branch" `5a67a86` built with 1.99.1 (the build
measured predates only that commit's doc-example edit).

| query | base 1.89 | base | branch | branch / base |
|---|---|---|---|---|
| snapshot q06 | 490 | 484 | 117 | 0.24 |
| snapshot q08 | 863 | 839 | 148 | 0.18 |
| snapshot q17 | 948 | 845 | 184 | 0.22 |
| snapshot q18 | 331 | 319 | 206 | 0.65 |
| snapshot x01 | 83.0 | 79.9 | 81.3 | 1.02 |
| snapshot x06 | 381 | 379 | 381 | 1.01 |
| disk Stream q06 | 909 | 841 | 132 | 0.16 |
| disk Stream q08 | 1547 | 1517 | 90.2 | 0.06 |
| disk Stream q17 | 1972 | 1733 | 155 | 0.09 |
| disk Stream q18 | 1243 | 1269 | 277 | 0.22 |
| disk Stream x01 | 19.7 | 28.8 | 20.3 | 0.70 |
| disk Stream x06 | 577 | 566 | 572 | 1.01 |

- q06, q17: the conjuncts on the year and the rating are checked on the
  first steps' rows instead of on the complete solutions; q08: its FILTER
  moves below its BIND into the BGP. q18: its ranges are checked at the
  first step, each year's verdict remembered. Without the remembered
  verdicts and the 4,096-row batches (an earlier build of this branch),
  q18's ten million range checks made it slower than its base (384 vs
  337 ms).
- Scratch shapes over the same two patterns (`?m ont:primaryTitle ?t ;
  ont:startYear ?y`), base vs branch, two alternating runs each, warm 5,
  load 6–9 (the full test suite ran meanwhile): `SELECT (COUNT(*) AS ?c)`
  with `FILTER(?y >= <n> && ?y < <n>)` 653 / 616 → 225 / 260 ms; `SELECT
  ?m ?t ?y` with `FILTER(CONTAINS(?t, "<s>") && xsd:integer(?y) >= <n> &&
  xsd:integer(?y) < <n>)` 355 / 358 → 233 / 237 ms; with only the
  `CONTAINS` 369 / 405 → 368 / 383 ms; `SELECT (COUNT(*) AS ?c)` with
  `FILTER(STRLEN(?t) > 0)` (millions of titles: no verdicts remembered)
  633 / 620 → 638 / 642 ms (+2 %; the earlier build, checking after every
  partial solution: +6 %).
- x01 and x06 keep their base plans (the scan bound); same time (the
  base's 28.8 ms for x01 on Stream is noise: 19.7 ms for the 1.89
  baseline).
- `devcheck --all --warm 3` on the snapshot, base vs branch (38 queries,
  all OK on both): faster q06 (507 → 133), q08 (902 → 159), q17
  (968 → 193), q18 (382 → 222); every other query within 10 % or
  3 ms, except q10 (92 → 113, no FILTER; re-measured alternately with
  9 warm runs: 127 / 86.8 base, 86.3 / 87.5 branch, i.e. noise). Peak
  RSS the same (8711 vs 8713 MiB).
- The 1.99.1 base build of `261fa0a` (which also carries the earlier
  packages) is within about 12 % of the 1.89 baseline on these queries,
  either way: neither the compiler nor the earlier packages explain the
  branch's differences.

## Requests/Not yet
- Not pushed (by design, for a later round): a FILTER that is an
  OPTIONAL's own condition (the parser makes `OPTIONAL { … FILTER(…) }` —
  also `OPTIONAL { { … FILTER(…) } }` — the left-join condition), a FILTER
  over a group that is not a BGP or BINDs over one (OPTIONAL, UNION, …: it
  runs after the group as before), conjuncts inside `||`, and the BGPs
  inside `EXISTS` (evaluated per outer solution).
- The estimates are coarse: `k / NDV` for an equality and a third per open
  range, with no histograms; a range over a variable with few values may
  be over- or underestimated. The scan bound limits what a wrong estimate
  can cost to about 4× the base plan's full scan (plus the later steps'
  cost, which the bound does not cover). The x01 unit test shows the cost
  model alone, with candidate sets distorting the anchored plan's NDVs,
  still preferring the name scan: the bound is what keeps that plan.
- x06's shape keeps its base plan (see "Changelog"); a finer bound (for
  example by the estimated cost of the base plan's later steps) could let
  it start with the names.
- The cost model takes a pattern's cardinality without the candidate
  sets of its variables (`card` is the pattern's, while the NDVs are
  tightened by the candidates), so a `CONTAINS` constraint, whose string
  index candidates make a lookup of few titles cheap, does not steer the
  join order: q18 still starts with the years, where starting from the
  title candidates would read far fewer rows. A candidate-aware
  cardinality would change plans (and orders) beyond FILTER estimates;
  for a later round.
- Verdicts are remembered only for conjuncts of one variable; a conjunct
  of two variables (`?a < ?b`) is evaluated on each solution.
