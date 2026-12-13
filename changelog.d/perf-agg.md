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
  distinct ids, dictionary ids in a bitmap per id range; cancel flag polled
  every 1024 solutions; path copies still charged to the path budget).
  Governed by `TopKOptions::early_termination`.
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
  grouping and sorting kept as the reference; ~120 query shapes × 6
  modifiers × 4 option settings × 6 random datasets compared row for row,
  plus work-counter, cancel, path-budget and heap-boundary tests);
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

Review (round 2), one session 19:46–21:45, same machine and commands.
**branch-r2** = perf/agg 2ed8a21 (count-only SELECTs streamed),
**branch-final** = 3e0320b (plus the bitmap set of a streamed
`COUNT(DISTINCT)`; later commits only change this fragment), both built
like base-1.99 (`cargo +1.99.1 build --release --locked -p gstore --bins`,
`CARGO_PROFILE_RELEASE_DEBUG=0`). Snapshot `--all --warm 3`, all 38
answers OK on every binary; runs back to back (base-1.99 19:46 load 5.5,
branch-r2 19:59 load 8–10, base-1.89 20:47 load 1.3–1.6, branch-final
21:42 load 4.5–8):

| query | base-1.89 | base-1.99 | branch-r2 | branch-final |
|---|---|---|---|---|
| q11 | 7315 ms | 7353 ms | 913 ms | 843 ms |
| q12 | 426 ms | 440 ms | 0.156 ms | 0.157 ms |
| q13 | 700 ms | 703 ms | 231 ms | 226 ms |
| q14 | 391 ms | 379 ms | 284 ms | 259 ms |
| x02 | 47.4 ms | 50.6 ms | 49.6 ms | 48.7 ms |
| x03 | 687 ms | 680 ms | 692 ms | 630 ms |
| x05 | 509 ms | 500 ms | 170 ms | 174 ms |
| x09 | 7716 ms | 7334 ms | 2155 ms | 2234 ms |
| x10 | 7345 ms | 7230 ms | 1036 ms | 1096 ms |

VmHWM after `--all`: base-1.89 8686 MiB, base-1.99 8681 MiB, branch-r2
6172 MiB, branch-final 6160 MiB. x10 (`COUNT(DISTINCT ?p)` over all
triples) was 2.3 s before the review (it still materialized).

The branch runs had the untouched queries up to 17 % slower (q04, x08):
load. Interleaved recheck with the kit's server and client (each binary
in turn: base-1.99, branch-r2, base-1.99, branch-r2; warm 3; load 1.1;
20:53): q04 1005 / 1024 vs 1023 / 1001 ms, q05 3796 / 3775 vs 3900 /
3824, x08 12933 / 12804 vs 13253 / 12884, x11 2147 / 2162 vs 2287 / 2180,
a03 8194 / 8165 vs 8479 / 8253, q02, q10, q17 within 4 %; x03 719 / 697
vs 585 / 595 ms.

Interleaved, the targets and 30 extra shapes on the kit's predicates
(counts over joins, OPTIONAL, UNION, MINUS, sub-SELECTs; GROUP BY with
ORDER BY … LIMIT; ORDER BY … LIMIT / OFFSET without grouping), answers
identical on every binary (20:12–20:28, load 6 → 3), base-1.99 runs vs
branch-r2 runs: q11 7627 / 7212 vs 835 / 785 ms, x09 7443 / 7177 vs
2069 / 1907, x10 7744 / 7025 vs 1095 / 1029; the streaming heap's shapes
(two keys with OFFSET 300000; DESC key with LIMIT 50000; one key LIMIT
10) 1672 / 1603 vs 1620 / 1576, 733 / 676 vs 613 / 608, 1465 / 1310 vs
1326 / 1271 ms; no shape slower than base-1.99. One shape slower than
before the review: `COUNT(DISTINCT ?s)` over all triples, 2.7 s
materialized, 4.4 s streamed (a hash set filled out of order), hence the
bitmaps: interleaved (21:17, load 5.5), branch-r2 vs branch-final,
`COUNT(DISTINCT ?s)` over all triples 4440 / 4316 vs 1015 / 1000 ms
(base-1.99 8186), `COUNT(DISTINCT ?o)` 3495 / 3184 vs 1128 / 1126, x10
1117 / 1106 vs 1021 / 1041, every other count shape equal or faster.

Disk layout, Stream mode (`--mode stream --warm 3`, load 1.3–3,
20:28–20:42), base-1.99 → branch-r2: q11 12223 → 747 ms, q12 638 →
0.166 ms, q13 2446 → 134 ms, q14 1406 → 409 ms, x02 5.12 → 5.30 ms, x03
757 → 487 ms, x05 1919 → 87.6 ms, x09 12908 → 3955 ms, x10 8084 →
1859 ms; server VmHWM 5449 → 1084 MiB.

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
- Review (round 2), checked and kept: two mutants of the count code
  survive because no input reaches them — a bound id that names no term,
  and a synthetic id in a predicate-only column (only triple patterns
  bind such a column); the checks stay as defence. Every other mutant
  tried (cancel poll, alias check, trailing `VALUES`, `COUNT(DISTINCT *)`,
  purity of keys, the heap thresholds) fails a test.
- Seen in the review, before this package and not changed by it: a
  stateful user function used both as a SELECT expression and as an
  `ORDER BY … LIMIT` key is called in a different order by the streaming
  heap (per solution) than by the full evaluation (all projections, then
  all keys); `SELECT (COUNT(?p) AS ?p)` over a predicate variable (an alias
  SPARQL forbids) renders the count with the predicate column's flag.
- For the integrator: the "Query performance" CHANGELOG section should say
  that this package changes no answer and no row order (order_changes:
  none).
