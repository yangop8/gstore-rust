# perf-agg — aggregation without full-materialization costs

## Changelog
- No answer and no row order changes: every aggregate and `ORDER BY` query
  returns the rows of the plain evaluation, in the same order (ties
  included), on every layout, with the Top-K options on or off.
- Query performance: a SELECT whose only results are counts (every
  projection `(COUNT(*) AS ?x)` or `(COUNT([DISTINCT] ?v) AS ?x)` over a
  variable, each under its own alias; no `GROUP BY`, `HAVING`, `ORDER BY`,
  trailing `VALUES` or projected graph function) no longer materializes its
  solutions. With only `COUNT(*)`: over one triple pattern `?s <p> ?o` it
  reads the store's exact per-predicate count (below 2³¹; the on-disk
  store's 32-bit count saturates, a larger count is streamed), over
  `?s ?p ?o` the store's triple count. Otherwise it counts the streamed
  solutions without storing them (a `COUNT(DISTINCT ?v)` keeps the set of
  distinct ids; cancel flag polled every 1024 solutions; path copies still
  charged to the path budget). Governed by `TopKOptions::early_termination`.
- Query performance: `COUNT(?v)` and `COUNT(DISTINCT ?v)` count the ids the
  variable is bound to instead of decoding every term (predicate columns
  included); the count's term is interned once per value per query.
- Query performance: `GROUP BY` numbers the solutions by group in one pass,
  keyed on plain ids (no key vector per solution for one or two keys), and
  hands each group its solutions without a per-group vector.
- Query performance: `ORDER BY` (the solutions of a query without grouping,
  and group rows) computes a bare variable's sort key once per distinct id
  and compares integer ranks; other keys are still evaluated once per row,
  in the same order as before. The sort is unstable on (keys, position) —
  the stable sort's order.
- Query performance: `ORDER BY … LIMIT` after `GROUP BY` keeps only the best
  `OFFSET + LIMIT` group rows in a bounded heap, ranked by keys and position,
  with keys computed lazily (a later key only while the earlier ones tie).
  Used only without `DISTINCT`, when every `ORDER BY` key is free of effects
  (not `EXISTS`, an IRI call — XSD cast, user or legacy `rs:` function —, a
  bare legacy graph built-in, a registered user function, `BNODE`, `RAND`,
  `UUID`, `STRUUID`, an aggregate, a graph function or a PFN call), when
  `OFFSET + LIMIT` is below the number of possible rows (groups × trailing
  `VALUES` rows) and, above 1024 rows, at most an eighth of them. Governed by
  `TopKOptions::bounded_heap`; counted in `EvalStats::heap_topk`.
- Query performance: the streaming `ORDER BY … LIMIT` heap (no `DISTINCT`,
  no grouping) computes a solution's later sort keys only while the earlier
  ones tie with the worst solution kept, when every key is free of effects
  (same list as above); memory stays `O(k)` (no per-id memo there).
- `EvalStats::streamed` also counts a streamed count-only SELECT (a
  `COUNT(*)` answered from the store's count counts nowhere);
  `EvalStats::heap_topk` also counts the group-row heap.
- New: `src/query/aggregate.rs` (child module of the evaluator, like
  `topk.rs`) with its unit tests `src/query/aggregate_tests.rs` (the plain
  grouping and sorting kept as the reference; ~75 query shapes × 6
  modifiers × 4 option settings × 6 random datasets compared row for row);
  `tests/dt_aggregate.rs` (every layout and inside a transaction with
  deletes and inserts; default options vs `TopKOptions::NONE`; second
  formulations taking the other code path; exact `COUNT(*)`; work-counter
  tests that fail on the code before); `examples/agg_bench.rs` (synthetic
  aggregate micro benchmark, options off vs on, rows checked identical).

## GAP_PLAN status line
none

## Docs notes
- docs/BENCHMARKS.md (or the IMDb follow-up section of CHANGELOG.md): the
  devcheck numbers below.
- The `TopKOptions` / `EvalStats` rustdoc and the "Aggregate queries" and
  "LIMIT, ORDER BY … LIMIT, ASK and EXISTS" sections of the evaluator's
  module docs already describe the new paths; README.md needs no change (no
  behaviour change visible to users).

## Measured numbers
All on the shared 4-vCPU machine, IMDb kit (about 28 M triples), times =
warm medians of `python3 -I /home/user/imdb-tools/devcheck.py BIN …`
(client round trip, query cache off, every answer checked: all OK).
Binaries: **base-1.89** = the kit's `bin-baseline` (f585d65, rustc 1.89.0,
`--features rocksdb`); **base-1.99** = f585d65 built here with
`cargo +1.99.1 build --release --locked -p gstore --bins`
(`CARGO_PROFILE_RELEASE_DEBUG=0`); **branch** = perf/agg 6264cff (the code
of this package; later commits only add this fragment) built the same way
with rustc 1.99.1.

Snapshot layout, `--all` (warm 3), quiet machine (load 1.0–1.1), runs
back to back 15:13–15:40 (base-1.99, branch, base-1.89):

| query | base-1.99 | base-1.89 | branch | branch vs base-1.99 |
|---|---|---|---|---|
| q11 top-10 actors (GROUP BY + ORDER BY DESC(COUNT) + LIMIT 10) | 7921 ms | 8729 ms | 819 ms | 9.7× |
| q12 COUNT(*) one predicate | 444 ms | 448 ms | 0.136 ms | ~3000× |
| q13 genre histogram (GROUP BY + ORDER BY) | 704 ms | 753 ms | 233 ms | 3.0× |
| q14 ORDER BY DESC(?v) ?t ?m LIMIT 100 | 395 ms | 458 ms | 259 ms | 1.5× |
| x02 COUNT(*) of a join with no solution | 47.3 ms | 49.8 ms | 51.2 ms | 0.92× (noise) |
| x03 COUNT(*) over a big OPTIONAL | 695 ms | 780 ms | 642 ms | 1.08× |
| x05 GROUP BY, LIMIT > groups | 514 ms | 579 ms | 168 ms | 3.1× |
| x09 COUNT/SUM over a 400000-row GROUP BY top-k | 7752 ms | 8044 ms | 2223 ms | 3.5× |
| x10 COUNT(DISTINCT ?p) over all triples | 7547 ms | 7853 ms | 2319 ms | 3.3× |

The 29 other queries: branch within 0.88–1.40× of base-1.99 (sub-ms
queries noisiest; x08 14190 vs 13332 ms, x12/x13 359/353 vs 339/340 ms,
none of them touched by the package). base-1.89 is 1.0–1.2× slower than
base-1.99 across the board (compiler). Server VmHWM after `--all`: branch
6176 MiB, base-1.99 8681 MiB, base-1.89 8685 MiB.

Disk layout, Stream mode (`--mode stream --warm 3`, load 1.1, 15:07–15:09),
base-1.89 → branch: q11 13056 → 807 ms (16×), q12 688 → 0.354 ms,
q13 2651 → 148 ms (18×), q14 1586 → 434 ms (3.7×), x02 6.35 → 5.46 ms,
x03 811 → 494 ms (1.6×), x05 2118 → 88.0 ms (24×); server VmHWM
941 → 325 MiB.

Earlier, loaded session (load 7.5–10, 14:37–14:46; `q11 q12 q13 q14 x02
x03 x05 q07 q19 --warm 5`), base-1.89 / base-1.99 / branch: q11 8794 /
9547 / 897 ms, q12 530 / 438 / 0.250 ms, q13 742 / 747 / 244 ms, q14 475 /
556 / 317 ms, x02 50.5 / 59.6 / 58.1 ms, x03 779 / 848 / 717 ms, x05 555 /
674 / 164 ms, q07 (control) 303 / 261 / 240 ms; VmHWM 3214 / 3255 /
2797 MiB. A branch `--all` in that session (load 10.3, against base-1.89
at load 8.1) had the untouched queries 10–25 % slower; the quiet rerun
above shows that was the load.

Synthetic micro benchmark (`cargo +1.99.1 run --release --example
agg_bench -- 1 3`, 4.32 M triples, best of 3, load 2–3, base = f585d65
with this example copied in), base default → branch default: COUNT(*) one
predicate 42.7 ms → 3.0 µs, all triples 317 ms → 2.2 µs, join 221 →
105 ms, COUNT(?m) 312 → 88 ms, COUNT(DISTINCT ?a) 582 → 115 ms, genre
histogram 492 → 39 ms, GROUP BY LIMIT > groups 487 → 41 ms, top-10 actors
3.76 s → 369 ms, all actors sorted 3.80 → 1.04 s, top-100 voted titles
64 → 45 ms, titles sorted by year, title 1.21 s → 483 ms.

Not measured: the RocksDB layout (`--rocks`; the branch binaries were built
without the feature) — covered by `tests/dt_aggregate.rs` with
`--features rocksdb`.

## Requests/Not yet
- x02 is unchanged (~50 ms): the join of the two populations is already
  cheap; the streamed count runs the same plan without storing anything.
- x03 gains only ~1.1× on the snapshot (1.6× on Stream): the streamed
  count still runs the OPTIONAL's per-solution lookups. Counting an
  OPTIONAL without enumerating it (left count plus right multiplicities)
  would be a new special case — not done.
- `GROUP BY` (q11, x09) still materializes the WHERE solutions before
  grouping (q11: one solution per actor credit, ~0.8 s): a streaming
  `GROUP BY` would remove that — not done. A count-only SELECT (x10's
  `COUNT(DISTINCT ?p)`) streams since the review.
- Backlog item "GroupTopK KeyMemo clones a memoized OrderKey per lookup":
  the comparison borrows the memoized key; a key is cloned only when its
  row enters the heap.
- The 2³¹ guard on the on-disk per-predicate count (saturating `u32`) has
  no test with that many triples (impractical); below it the counts are
  checked on every layout, inside a transaction too.
- A sort key that is never computed (lazy heap keys) never reads the
  dictionary: on a store whose dictionary read fails (contract C2), a query
  whose failing term sits only in a skipped key now answers where the
  plain path failed — as early termination already does for `LIMIT`.
- For the integrator: the "Query performance" CHANGELOG section should say
  that this package changes no answer and no row order (order_changes:
  none).
