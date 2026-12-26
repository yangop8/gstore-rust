# r4-order — `ORDER BY ?v LIMIT k` is answered from the best values of `?v` on

## Changelog

- **`ORDER BY ?v LIMIT k` begins with the best values.** Before, every
  solution was looked at to find the `k` that stay: the ten best of a million.
  Now the store keeps the distinct values of a predicate in `ORDER BY` order;
  the pattern is evaluated for the best values first, a batch at a time, and
  when `k` solutions are there and no value left could give a better one, the
  rest is not read. Ascending or descending, numbers, dates and texts alike.
- **Pages by key cost the same at any depth**: `FILTER(?v < c) … ORDER BY
  DESC(?v) LIMIT k` goes to `c` by binary search. Other conjuncts on `?v`
  alone are tested before anything is read for the value.
- **When it applies.** The first key is a variable `?v`, the object of
  `?x <p> ?v`; the `WHERE` clause is one basic graph pattern whose plan begins
  with a pattern of the subject `?x` and a constant predicate (a star around
  `?x`, and what hangs on it), with pure `FILTER`s, `BIND`s of other variables,
  inside `GRAPH <g>` or not; `SELECT` without `DISTINCT`, aggregates or `GROUP
  BY`; any number of further keys, `OFFSET`. Not: `CONSTRUCT`, `OPTIONAL`,
  `UNION`, `MINUS`, sub-`SELECT`s, `GRAPH ?g`, a `FILTER` with `RAND()` or the
  like, plans that are not left-deep or begin with `?x ?p <C>`. A `FILTER` that
  names the value (`?v = "text"`, `IN`, `SAMETERM`) finds it in the dictionary
  as before.
- **What it may cost when it does not work out.** No statistic tells whether a
  `FILTER` on something else drops just the solutions with the best values. So
  an attempt may spend an eighth of what the full evaluation costs at least,
  counted beforehand in the store's own unit (a look-up costs more on disk than
  in memory): of its first scan, where triples of other subjects than those
  asked for count as next to nothing, or, where conditions on `?v` leave few
  subjects, of testing the values and looking those subjects up; where
  conditions on another variable have left few rows of that scan, of looking
  these up in the next pattern. Where already the least it needs is more, there
  is none — about one row asked for in 500 triples of the predicate in memory,
  in 650 on RocksDB, in 1,200 on disk. It begins with 64 subjects at most and
  ends as soon as the solutions still missing would cost more than is left.
  After that the query runs in full, as if there had been no attempt.
- **When an order is made.** It costs about as much as the query it helps, so
  the first query never makes one: each query that could have used an order is
  counted with what it cost without, and the first one after the price has been
  paid makes it — the second or third, usually. That one takes up to five times
  as long as without. When a write takes away an order that had not saved its
  price yet, the next one has to be paid for four times over, then sixteen
  times, up to a thousand: a predicate that is written to before each query
  spends little on orders and ever less.
- **What changes an order.** In memory (Materialize too, and the named graphs
  of all layouts): a write that gives the predicate a new object or takes the
  last triple of one away, also the rollback of one. On disk (Stream) and in
  RocksDB: any write. A Stream transaction that has written to the predicate
  reads without its order; one that has not uses that of the store.
- Answers and the order of rows are the same as before, ties included.
- Memory: at most 16 MiB of orders per store or named graph, 4 bytes and a bit
  per distinct value; those nobody asked for since a new one was paid for make
  room for it, those in use do not. An in-memory server that publishes a
  snapshot after each write has up to three copies, which share the orders of
  the predicates that have not changed since. Making one takes up to 32 MB
  more for the time it lasts; predicates with more than about 2.6 million
  distinct values are not ordered.
- API, additions only: provided method `TripleSource::value_order` (`None`
  unless a store overrides it) with the types `KeptOrder` and `ValueOrder`;
  `EvalStats` fields `best_first_runs`, `best_first_subjects`,
  `best_first_work` and `value_orders_made`. The rule is off with
  `TopKOptions::early_termination` off.
- New modules `store::value_order` (what is kept, for how long, who pays),
  `query::value_order` (putting the values in order in bounded memory) and
  `query::best_first` (the evaluation).
- Tests: random data and queries with ties of every kind (`7`, `07`, `7.0`,
  NaN, language tags, one instant in two time zones) against the evaluation
  without the rule, at any budget, with counters for the work; `?v` in a bound
  and inside an expression that is compared (`10 < ?v + 3`); a plan that begins
  with a variable predicate; the same between random writes, commits, rollbacks
  and reused ids on all layouts; cancellation; a read error while an order is
  made; the accounts.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md`, where the top-k heap is described: a third way next to the
  heap and its bound. The conditions, the budget and the argument why the
  answer is the same are in the module docs of `src/query/best_first.rs`, the
  accounts in `src/store/value_order.rs`, the memory while making an order in
  `src/query/value_order.rs`.
- Where the docs list what a store holds in memory besides its indexes: 16 MiB
  of orders at most per copy, not configurable.
- If the README or the benchmark page shows q14: its warm time is that from the
  third run on, without the result cache.

## Measured numbers

IMDb kit, `gserver` release builds of base (4ff1f30) and branch by the same
compiler (1.89, `rocksdb`), base and branch in turn, three rounds, query result
cache **off**; other jobs kept the 4-vCPU machine loaded. Best first run of a
server / best median of 7 warm runs, in ms:

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| q14 base | 21 / 15.5 | 66 / 19.0 | 21 / 13.8 | 104 / 86.5 |
| q14 branch | 17 / 0.41 | 71 / 0.73 | 22 / 0.38 | 88 / 1.1 |

The other 37 queries take the same time: base and branch in turn in processes
of their own, eight each with seven runs of every query, CPU time, no query
more than 1.05x on any layout, neither by the fastest run nor by the median of
the pairs (but for one of 5 µs). All answers are equal.

Texts that are not in the kit, over the same data. The branch's rule off and on
in turn in one process, CPU time per query, medians in ms:

| shape | memory (snapshot) | Stream | Materialize | RocksDB |
|---|---|---|---|---|
| ten smallest numbers with a text each | 17.9 → 0.24 | 21 → 0.74 | 13.0 → 0.50 | 51 → 0.33 |
| ten largest, a star of three patterns | 15.7 → 0.29 | 16.1 → 0.34 | 11.3 → 0.23 | 47 → 0.32 |
| fifty by the key and a second variable | 16.2 → 0.63 | 13.2 → 0.64 | 11.9 → 0.55 | 48 → 0.89 |
| a hundred below a bound (paging) | 55 → 0.74 | 63 → 0.86 | 36 → 0.63 | 74 → 0.89 |
| the same, a key with some hundred values | 20 → 0.73 | 27 → 1.59 | 19.9 → 20 | 55 → 1.10 |
| twenty best of the subjects of one large class | 154 → 64 | 239 → 8.1 | 67 → 10.7 | 837 → 73 |
| the first ten of 0.8 million texts | 102 → 0.24 | 471 → 0.30 | 90 → 0.22 | 226 → 0.39 |
| twenty texts from one on | 184 → 0.35 | 1297 → 0.61 | 142 → 0.31 | 213 → 0.61 |

What an attempt costs that finds nothing, or too little, and queries for which
there is none, in the same way:

| shape | memory (snapshot) | Stream | Materialize | RocksDB |
|---|---|---|---|---|
| a key of a few values, every row dropped by a `FILTER` on another variable | 326 → 330 (1.01x) | 1397 → 1365 (0.98x) | 269 → 265 (0.99x) | 479 → 480 (1.00x) |
| the same, a key of many values | 266 → 257 (0.97x) | 837 → 847 (1.01x) | 275 → 283 (1.03x) | 1044 → 1058 (1.01x) |
| the same, few values, a small row | 45 → 48 (1.06x) | 122 → 129 (1.05x) | 30 → 35 (1.14x) | 113 → 119 (1.05x) |
| 700 rows, of which the `FILTER` drops most | 42 → 42 (1.00x) | 136 → 135 (0.99x) | 33 → 33 (1.01x) | 140 → 139 (0.99x) |
| a range on the key, and all that is left dropped | 27 → 29 (1.05x) | 58 → 59 (1.02x) | 31 → 33 (1.06x) | 78 → 81 (1.04x) |
| the same with very little left | 0.04 → 0.05 (1.07x) | 0.09 → 0.09 (1.04x) | 0.03 → 0.03 (1.07x) | 0.14 → 0.15 (1.11x) |
| few subjects, two patterns (no attempt) | 0.51 → 0.53 (1.04x) | 0.88 → 0.89 (1.00x) | 0.40 → 0.40 (1.02x) | 1.56 → 1.55 (0.99x) |
| the same, three patterns (no attempt) | 0.49 → 0.47 (0.94x) | 0.91 → 0.89 (0.98x) | 0.37 → 0.38 (1.00x) | 1.55 → 1.60 (1.03x) |
| few subjects by a `FILTER` (no attempt) | 0.07 → 0.07 (1.00x) | 0.32 → 0.32 (0.99x) | 0.10 → 0.10 (1.01x) | 0.44 → 0.43 (0.97x) |
| `?v` equal to a number, two keys | 0.92 → 0.92 (1.00x) | 1.25 → 1.25 (1.00x) | 1.00 → 1.00 (1.00x) | 1.46 → 1.52 (1.04x) |

Some 80 shapes were measured on each layout, in one to four series of 6 to 100
runs each way, 23 of them with a gain on at least one layout. Of the others the
one that costs most, in every series, is the one with very little left (1.11x
on RocksDB: 13 µs). The third row varied most: 1.07x, 1.12x and 1.14x on
Materialize, 1.05x to 1.09x elsewhere. Four other series were above 1.15x, by
their medians, that were at 1.01x to 1.09x when repeated: the machine.

- **What a failed attempt costs, looked for once more** on synthetic data
  (400,000 subjects in memory and on Materialize, 200,000 and 400,000 on
  Stream, 150,000 on RocksDB; some 50 shapes; the rule off and on in turn in one
  process, CPU time, medians), after two estimates of what an attempt may cost
  had been lowered. With the old ones the worst were 1.19x (a ninth of the
  subjects by a class, no row in the end) and 1.45x (some thousand subjects by a
  range of the key: 19 µs). Now those are at 1.00x to 1.07x and none is above
  1.08x, but for single series that were at 1.03x and less when repeated. The
  tables above were measured before that; q14 has the same gain since, and a
  hundred or ten rows below a bound, a key with 200 values, take 11 to 14 → 0.3
  to 0.7 ms in memory and 31 to 32 → 0.5 to 1.3 ms on RocksDB.
- **The request that makes the order**, against the one before it, wall time in
  ms (what it had allocated at most, and what stays, on the snapshot): the
  integer key of q14 21 → 16 (0.9 MB, 0.2 MB), with the second request; 0.8
  million distinct texts 81 → 364 (13 MB, 3.3 MB) and 2.6 million 1,003 → 1,410
  (41 MB, 10.3 MB), with the third. The last two on Stream 382 → 972 and 4,809
  → 5,333, on RocksDB 177 → 429 and 1,499 → 1,591.
- **The query result cache on** (the default): the second run of q14 is
  answered by that cache in 0.1 ms as before, and makes no order. The gain is
  for other texts over the same predicate, and after a write elsewhere.
- **Files not in the page cache** (evicted before each run; 25 runs each way on
  Stream, 5 on RocksDB; wall time, medians): attempts that find nothing 939 →
  996 and 1,034 → 1,103 ms on Stream, where they read 0.7 MB in small pieces
  beside 281 MB, and 1,232 → 1,290 and 1,161 → 1,222 ms on RocksDB. q14 with
  its order at hand 24 → 1.1 and 84 → 1.7 ms.
- **Writes.** 200,000 subjects of synthetic data, one of three queries (an
  integer key, a text, an integer in a named graph) 60 times over, CPU time of
  the 59 after the first, rule off → on. The two runs without the rule beside
  each one with it differed by up to 1.5x, so take these as rough:

  | before each query | memory (snapshot) | Stream | Materialize | RocksDB |
  |---|---|---|---|---|
  | no write | 0.02 to 0.07x | 0.02 to 0.04x | 0.02 to 0.07x | 0.02 to 0.05x |
  | a new best value for the key | 0.59 to 1.12x | 1.03 to 1.17x | 0.92 to 1.27x | 0.95 to 1.12x |
  | a write to another predicate | 0.03 to 0.07x | 0.82 to 0.91x, graph 0.03x | 0.02 to 0.07x | 0.70 to 0.97x, graph 0.02x |
  | a new best value before every tenth | 0.17 to 0.33x | 0.21 to 0.27x | 0.23 to 0.51x | 0.29 to 0.35x |
  | open transaction that wrote the key | 0.03 to 0.07x | 0.92 to 0.97x, graph 0.02x | 0.02 to 0.07x | 0.02 to 0.05x |
  | open transaction that wrote another | 0.03 to 0.07x | 0.02 to 0.03x | 0.02 to 0.07x | 0.01 to 0.06x |

  Where a new best value comes before each query, the orders are made for
  nothing, and ever more rarely: over 500 queries instead of 60 the second row
  is 0.92 to 0.97x on Materialize, no difference any more.

## Requests/Not yet

- Where a plan on disk has a list of the candidates for `?x`, each subject of a
  value is looked for in it, and all subjects of the first value are, though
  ten may do: an attempt over a key with few values can be given up for that
  (the fifth row of the gains on Materialize). Reading the subjects of the
  first value only as far as needed would do away with it.
- The enumeration in key order (DP-B, for integer keys over a tree-shaped
  pattern with more solutions than values) is still tried before this. Where
  both apply, the best values alone would read less; none of the kit's queries
  is such a case.
- `OPTIONAL`, `UNION`, joins of several patterns' groups and `GRAPH ?g` below
  the `ORDER BY`: evaluated in full as before.
- An order is kept in memory only: after a restart it has to be paid for again.
- The bounds (16 MiB kept, 32 MB while making one, an eighth for an attempt)
  are constants, not options.
