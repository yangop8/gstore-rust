# r3-pass — join steps and shared-object counts that go through a predicate once

## Changelog

- **A join step `?s <p> ?o` with many bound subjects reads the predicate once**
  instead of looking up each row's subject. This is for the materializing
  executor (`run_bgp_with`) on stores that are out of core or remote: the
  on-disk store in Stream mode, RocksDB, a transaction's view of them, and a
  store over shards. The rows, their order, the FILTER conjuncts pushed to the
  step, the counters and the reported errors are those of the look-ups.
  - The list is used from 8 rows on where the store has it in its cache, and
    otherwise where the look-ups of these very rows cost more than reading it.
    A subject next to the one before it is cheap to look up, one far from it is
    a search from the root of the index, so rows are priced by how far apart
    their subjects are (`src/query/list_step.rs`, "When").
  - A list longer than about 7 million pairs (54 MiB) is not read. Such a step
    keeps its look-ups. The length is known before the list is read, so no step
    changes its mind half way.
  - Over shards the length is asked for from 64 rows on, and a list is gathered
    only where the look-ups cost more than copying and sorting it.
  - Stores in memory (snapshot, Materialize) keep their look-ups, and so do
    named graphs, which are in memory on every layout.
  - The list cache of the on-disk store keeps a list read for a step where there
    is room, and drops others for it once, when it is asked for again. Queries
    that live off cached lists keep them next to such steps.
- **A join step `?s <p> ?o` with `?o` bound and `?s` free walks the predicate in
  the order of its objects** on the on-disk store in Stream mode and on RocksDB:
  from 64 rows on, for the rows whose objects ascend. The others are looked up,
  and so are all where the subjects have a candidate set.
- **Counts over predicates that share only their object** (`?m <p> ?x ;
  <q> ?x`: `COUNT(*)`, `COUNT(?m)`, `COUNT(DISTINCT ?m)`, `COUNT(DISTINCT ?x)`,
  two or more predicates) go through the predicates side by side in the order of
  their objects, on the same two stores, and hold no list. Taken where the store
  prices it no higher than the lists or look-ups by subject, and not where every
  list is in the cache. Up to 32 subjects of the shortest predicate are looked
  up in the others first: where none has them all, the count is prepared as
  before, and goes by object only if its candidates turn out to be many.
- No solution order changes. No format, REST or CLI change.
- A predicate changed by the open transaction has no walk by object. Its counts
  and its steps with a bound object are answered as before.
- API, additions only: the provided methods `TripleSource::by_object`, with the
  trait `ByObject`, and `TripleSource::with_so_by_p_for_lookups`, and the
  `EvalStats` fields `step_lists`, `step_walks` and `star_walks`. A
  `TripleSource` that wraps another one should forward both methods; without the
  first nothing is walked by object, and without the second the store does not
  learn that a list only saves look-ups.
- New: `src/query/list_step.rs`, `src/kvstore/pos_order.rs`, and
  `tests/dt_step_lists.rs` (random queries on every layout and over shards, in
  and after a transaction, with named graphs). The random counts of
  `tests/dt_index_aggregates.rs` cover shared objects.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation): a step of a left-deep plan is a
  look-up per row, one read of the predicate's pair list, or a walk by object;
  the choice is made by cost. Counts of a star with a shared object have the
  walk by object as a third way.
- Where the docs tell implementors of `TripleSource` what to provide:
  `by_object`, with `step_cost` and `seek_cost` in the unit of
  `pair_list_cost`, and `with_so_by_p_for_lookups` where the store caches lists.
- Where the list cache of the on-disk store is described: the rule for lists
  read in place of look-ups.

## Measured numbers

Release builds of base (1571ee5) and branch by the same compiler (1.89,
`rocksdb`), taking turns. Two other jobs kept the 4-vCPU machine loaded (load
average 7 to 12), so differences below 1.5x between single medians mean nothing.
The answers were the same everywhere.

IMDb kit over HTTP (`devcheck.py --warm 7`, query cache off): first run / median
of the seven after it in ms, best of two or three rounds, base → branch.

| query | on disk, Stream | RocksDB | memory (snapshot) | on disk, Materialize |
|---|---|---|---|---|
| q07 | 906 / 53 → 98 / 57 | 1502 / 1189 → 605 / 373 | 59 / 58 → 57 / 58 | 97 / 76 → 82 / 46 |
| q18 | 340 / 237 → 259 / 106 | 4013 / 137 → 4397 / 144 | 3655 / 55 → 3685 / 52 | 3732 / 76 → 4284 / 68 |
| q17 | 403 / 82 → 356 / 70 | 383 / 75 → 103 / 78 | 36 / 29 → 35 / 29 | 123 / 94 → 104 / 91 |
| q14 | 58 / 33 → 85 / 35 | 115 / 86 → 108 / 88 | 27 / 23 → 27 / 23 | 48 / 40 → 52 / 37 |
| q08 | 120 / 15 → 140 / 16 | 112 / 78 → 200 / 67 | 6.8 / 3.6 → 12 / 3.7 | 39 / 23 → 27 / 21 |

- q07 gains on RocksDB in every run, and on Stream in the first one; q18 on
  Stream. The code as it is now (the walk by object was made faster after the
  table), three rounds taking turns on Stream, `--warm 15`, as above: q07 716–794
  / 38–52 → 112–154 / 45–52, q18 275–373 / 182–224 → 298–398 / 107–110, the other
  three equal within the noise. RocksDB, two rounds: q07 856–1047 / 696–860 →
  359–472 / 197–283, q18 equal. Before that, q07 was 13 to 22 % slower than the
  base once warm, in each of four rounds.
- **q17, q14 and q08 do not change**: no step of theirs reads a list or walks by
  object. Their steps have few rows, or the streaming executor runs them (q14).
- On memory and Materialize nothing of this package takes part (`step_lists`,
  `step_walks` and `star_walks` are 0): their differences are noise. q02, q03,
  q16, x02 and x07 were run along and are equal within it.
- With the pages of the database evicted before each run (Stream, in process,
  first run): q07 646 to 777 → 163 to 203 ms.

Shapes of a step over the kit's data, evaluator in process, median of the warm
runs in ms, base → branch:

| shape | Stream | RocksDB |
|---|---|---|
| `averageRating ?r ; primaryTitle ?t`, FILTER on `?r` | 257–275 → 121–136 | 316 → 330–363 (look-ups) |
| `genre <a large one> ; primaryTitle ?t` | 713–726 → 283–324 | 828 → 354–358 |
| `averageRating ?r ; director ?p . ?p name ?n`, FILTER on `?r` | 445–520 → 139–174 | 875–972 → 927–995 (look-ups) |
| `averageRating ?r ; primaryTitle ?t ; startYear ?y ; genre ?g`, FILTER on `?r` | 465–473 → 128–131 | 528–538 → 467–470 |
| the same shapes with few rows | equal | equal |
| `?p deathYear ?y . ?m director ?p` (by object) | 113 → 19 | 235 → 122 |
| `?p birthYear ?y . ?m actor ?p` (by object) | 152 → 98–105 | 293–347 → 297–300 |

First runs on Stream with the pages evicted, in ms, for the first, second, fourth
and sixth row: 796–851 → 353–373, 1314–1381 → 580–604, 1139–1150 → 550, 256–279 →
126–133. Six such queries, q07 and q18 taking turns in one process, so that their
lists compete for the 32 MiB list cache: a round 2.6–3.9 s → 1.1–2.1 s (measured
before the cache kept the lists of others).

Lists that compete, synthetic data, Stream: a count of a star that lives off two
cached lists of 1.6 million pairs each, in turns with a step of 80,000 scattered
rows over a third predicate, ms per round after the lists have settled: 40–48 +
230–250 → 38–46 + 94–100. With every list of a step put into the cache, the
count alone took 470–540.

Shared objects, synthetic data (200,000 subjects, 300,000 triples per predicate
unless noted), CPU ms, base → branch:

| shape | Stream, first run | Stream, warm | RocksDB, warm |
|---|---|---|---|
| equal sizes, few triples in common | 51 → 12 | 10.9 → 6.9 | 97 → 75 |
| 1 : 3 and 1 : 5 | not measured | not measured | 150–165 → 95–153; 160 → 42–66 |
| 1 : 100 | | 27–31 → 8.5–11 | 7.9 → 8.1 (look-ups) |
| disjoint objects | | 10.5 → 2.6–4 | 60–99 → 44 |
| hubs | | 11 → 3–5 | 70 → 22–53 |
| all triples in common | | 175 → 51 million instructions | 97–104 → 74–83 |

Over 190,000 results of random queries, many of them counts with shared
objects, on random data and the four layouts, before, in and after a
transaction, by the price rule and with every step forced through a list or a
walk: the same as the base's, row by row. (But for the order in a few results
after an update, on memory and Materialize, too: two stores of the base that are
loaded and changed alike differ in it as often.)

**Where the package is slower, or could be:**

- **Counts over a shared object asked again and again on Stream**, where the base
  has its lists in the cache from the second run on and the walk by object reads
  its pages again. Synthetic data in the shape of q07 (0.8 and 2.2 million
  triples), warm: 41 → 42–45 ms, 1.01 to 1.08 times, and up to 1.15 times in
  turns with other queries. The first run is 320–510 → 42–106 ms, so the base is
  ahead only after dozens of runs. The walk goes through more pages than the page
  cache holds: look-ups that take turns with it were 5 to 10 % slower.
- Predicates that share objects and no subject: 0.60 → 0.60 ms warm, first run 33
  → 30 ms on Stream; 80 → 80 ms on RocksDB. The look at 32 subjects does not show.
- A step at the limit of the price rule. Out of core the rule is on the safe
  side: it takes a scattered look-up for 21 to 25 pairs of a list, where 50 to
  100 were measured (24 to 56 on RocksDB), and up to more than a thousand with
  the pages evicted. In a transaction that changed the predicate, base and branch are
  equal within the noise at 2,000 to 150,000 rows.
- Shards in one process, where a look-up takes 8 to 18 gathered pairs: the rule
  takes it for 8. Over the network it is a request to every shard; that was not
  measured.
- The walk by object for rows whose objects lie far apart, RocksDB: equal from
  300 rows on, 1.2 us → 1.4 us per row at 100 rows. For neighbours 1.0 → 0.3 to
  0.6 us, on Stream 0.6–0.8 → 0.07–0.11 us.

## Requests/Not yet

- Reading lists for stores in memory was left out: the rule is for stores out of
  core. Forced there, it took 10 to 20 % off q18, q17 and q14, which a rule with
  a price of its own could win.
- The streaming executor (ORDER BY with LIMIT, LIMIT) goes depth first and keeps
  its look-ups, so q14 gains nothing.
- RocksDB keeps look-ups for steps at which a list would be about 1.2 to 1.7
  times as fast (the first and third row of the table of shapes). The price of a
  look-up does not know how long a predicate the look-ups go through.
- The walk of counts by object does not learn that a query comes back, which the
  first case above would need. Less would do: a page that is read from the file
  is copied three times on its way into the page cache.
- The prices were measured on this machine with cached files. Over a cold disk a
  list, read in order, is worth more.
