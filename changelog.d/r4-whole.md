# r4-whole — the cost rules of the new query paths, examined together

## Changelog

- **A plan of several joins that is empty is seen to be so before anything is
  prepared for it.** Where a FILTER tests a variable, the values that pass are
  looked for first when that is cheap beside the scans the plan starts with.
  A bushy plan never runs those scans when a join's left operand has no
  solution, so its small left operands (joins that take up to a tenth of the
  plan's scans together) are now asked for one first. Such queries took up to 15
  times as long as without the sets.
- **Sets of values are weighed against the look-ups that would take place.** A
  FILTER on a variable that is bound by the second pattern saves a look-up only
  for the rows that a FILTER on the first pattern's object lets through. The
  values of that object are tested first now (for a reader of all rows), the
  rows that have one of those that pass are counted, and where these are less
  than a quarter of all, their number prices the other's set. (The share of the
  values would not do: a few years may be those of many films.) Where the values
  are too many to test, or the rows too many to count, a set is worth what it
  was: how many rows an equality or a range keeps is not guessed. With one year
  of a hundred selected, the other variable's values are no longer tested one by
  one for nothing. Sets for the two kinds of variables have a budget each, so
  that testing the values of one does not keep the other from being used. Values
  that a substring scan found already are weighed with their number, against the
  rows or against one pass over all pairs. A list that is walked for each value,
  for it has more than constants (`?x IN (1, 2, 1/0)`), is priced by its length
  where the reader may stop early or few rows ask for the variable.
- **`!(?x IN (…))` is read as `?x NOT IN (…)`**, and compiled as that: its list
  was walked for each value.
- **Long `IN` lists are compiled when they have been evaluated often enough**
  for it to pay: after about 4 x the square root of the list's length where the
  values are found in it, after 32 evaluations where they are not — and before
  the first where the solutions at hand have more values than one of the two.
  Before, the constants were looked up in the dictionary at the eighth
  evaluation however many there were, and those of a text test's companion
  before it was known whether any text passes.
- **RocksDB: the price of a look-up is that of a seek.** Star counts
  (`COUNT(*)` over patterns with one subject) weighed a look-up as in memory,
  and preferred many of them to a list that was read faster. The opposite for a
  step whose object is known already: such a look-up is mostly answered by the
  bloom filter, and costs less than was assumed, so no list is read for it.
- **Star counts ask patterns that share their object first** when the shortest
  of them has at most a quarter more triples than the shortest pattern of all:
  few subjects may have an object in common under both, and the others need not
  be asked about the rest.
- **A streamed product of operands can be cancelled.** `ORDER BY … LIMIT` over
  groups or an `OPTIONAL` that share no variable with the rest joined them to
  the end, whatever `[server] query_timeout` or `/cancel` said (since before
  this round).
- A FILTER whose sets of values cut nothing is remembered, as before, but told
  by the first eight members of a long `IN` list: a `GRAPH ?g` over many small
  graphs read the whole list for each of them.
- Lists of a dictionary scan that are kept have no spare room: their bound of
  8 MiB was up to twice that before.
- API, additions only: provided methods `TripleSource::lookup_cost` (default 64)
  and `TripleSource::exists_cost` (default `None`), cost hints like
  `pair_list_cost`; `EvalStats` field `operand_probes`.
- One search for a needle: the dictionary scans use the finder of the compiled
  text tests in place of a loop of their own.
- Answers and the order of rows are the same as before.

## GAP_PLAN status line

none

## Docs notes

- Wherever the docs list what a database keeps in memory besides its indexes,
  the parts are bounded one by one; together, at most, beside the dictionary
  and page caches that can be configured and the query result cache (64 MiB by
  default):

  | | per | posting lists | sets of subjects | group sizes | sum |
  |---|---|---|---|---|---|
  | in memory, snapshot, Materialize | copy of the indexes (up to three while a server publishes snapshots) | 16 MiB (objects) | 32 MiB | 8 MiB | 56 MiB |
  | Stream | database | 32 MiB | 16 MiB | 8 MiB | 56 MiB |
  | RocksDB | database | none | none | 8 MiB | 8 MiB |

  and for every layout 8 MiB of term lists of substring scans per generation of
  the dictionary, until the substring index is there, and as much again in a
  query that makes lists of its own. Copies share what a write has not touched.
  A named graph in memory is a store of its own with these bounds.
- `docs/STORAGE_BACKEND.md`, the cost hints of `TripleSource`: the two new
  methods.

## Measured numbers

Everything below ran while other jobs kept the 4-vCPU machine loaded; times
are CPU times of the query's thread, the least of 15 to 40 alternating runs,
or instruction counts.

- Random queries on random data (up to 12,000 films and 9,000 persons, 2,000
  small named graphs, writes, transactions, rollbacks, reclaimed ids and
  reopened databases between the queries), the merged code against the start of
  the round (922de03) in one process: in memory, snapshot, Materialize, Stream,
  RocksDB and stores over shards. 170,000 queries on the merged code, 320,000
  while the changes above were made (35,000 of them in a build with debug
  assertions and overflow checks), and on their last state 21,000 against the
  start of the round and 21,000 against the merged code: no difference in the
  rows or in their order. With the last prices, 105,000 queries more on twelve
  further sets of data, half against either, and no difference.
- Reading and writing at once: three readers beside a writer, every answer
  compared with the state the reader saw: 270,000 checks over five layouts,
  45,000 of them on the last state, and no stale answer. (The same check finds
  hundreds when it is told to compare with the state before.)
- The shapes repaired, start of the round / merged / now, in ms:

  | shape | layout | start | merged | now |
  |---|---|---|---|---|
  | bushy plan, first operand empty, `CONTAINS` on another | Stream | 0.041 | 0.35 to 0.6 | 0.043 |
  | bushy plan, left part of the second operand empty | Stream | 0.026 | 0.11 | 0.026 |
  | `IN` with 40 to 900 constants, few solutions | all | 1 | 1.4x to 2x | 0.97x to 1.08x |
  | one year of many, `NOT IN` of a rating | Materialize | 0.126 | 0.21 | 0.13 to 0.14 |
  | one year of many, `NOT IN` of a rating, 12,000 films | RocksDB | 4.5 | 3.1 | 2.3 |
  | `LIMIT 1`, a long list with an expression in it | Stream | 0.036 | 0.65 | 0.041 |
  | star count, one shared object | RocksDB | 1.66 | 2.8 | 1.06 |
  | star counts | RocksDB | 1 | 1.5x to 2.5x | 0.9x to 1.2x |
  | step with a known object | RocksDB | 1 | 2.35x | 1.05x |

  Two were found last, and measured on this branch before and after their
  repair, not on the merged code: `!(?r IN (...))` with some 220 members, one of
  them an expression, in memory: start 0.32, before 1.3, now 0.33 ms;
  `GRAPH ?g` with a `NOT IN` of a few hundred constants, Materialize and Stream:
  0.96, 1.6, 1.0 ms.

- The prices were settled last, on a grid of 84 shapes (a year, a choice or a
  range of years with ranges and lists of votes, ratings, languages and years of
  birth, and with needles in the title) with 3,000, 12,000 and 40,000 films, on
  80 `IN` lists of 20 to 1,000 constants and on some 180 other shapes with lists,
  limits and joins, in memory, Materialize, Stream and RocksDB, best of 9:

  | grid of 84, geometric mean | 3,000 films | 12,000 | 40,000 |
  |---|---|---|---|
  | in memory, against the start of the round | 0.60x | 0.47x | 0.44x |
  | Materialize | 0.41x | 0.15x | 0.11x |
  | Stream | 0.34x | 0.20x | 0.17x |
  | RocksDB | 0.44x | 0.18x | 0.14x |
  | against the merged code, the four layouts | 0.95x to 1.00x | 0.86x to 0.96x | 0.97x to 1.00x |

  On another set of data the means against the merged code are 0.92x to 1.02x
  with 3,000 films and up to 1.3x with more: there no year passes the ranges, and
  the ratings are tested before the years (0.02 -> 0.08 ms at most, 0.2 to 13 ms
  at the start of the round). The sums are lower than those of the merged code
  for every size and layout. Of the 80 lists none takes more than 1.15 times as
  long as in the merged code, and together 0.87 times. What else is slower is
  listed below.
- An earlier form of the prices on the IMDb data, where a few years are those of
  many films: eight ranges of years with six needles, and four conjuncts on the
  votes with needles, ratings and years, four layouts, against the merged code.
  Votes and a rating 0.02x to 0.5x; RocksDB, years and a needle many titles have
  0.3x to 0.7x, a needle few have 0.74x to 1.2x (at most 22 ms of 120); in memory
  0.8x to 1.1x.
- A write to one of the query's predicates before every run, 35,000 runs on
  five layouts: 195 s at the start of the round, 129 s now; no query took 1.5
  times as long in the median.
- IMDb kit, eight clients at once, result cache off, the merged code (before
  the changes above) against the start of the round, wall time of a mix of
  twelve queries, twice each per client: snapshot 3.9 s -> 0.70 s, Stream
  23.2 -> 2.2, Materialize 5.4 -> 0.62, RocksDB 18.9 -> 2.4. All eight running
  q17: 2.5 -> 0.58, 9.8 -> 2.2, 3.2 -> 0.62, 8.4 -> 1.8 s.
- The kit queries whose warm times had looked 1.15 times as long as at the start
  of the round, or longer (all below 6 ms), take 0.68 to 1.04 times as many
  instructions: the differences are the noise of sub-millisecond requests.
  q09 on the snapshot (+2 % over the wave before) looks the bit of a candidate
  set up for each row, 10 us in all; a05 on Materialize (+2 %) allocates the
  cells of its plan, 2 us.
- Before the last form of the prices, the 38 queries of the kit scanned and bound
  as many rows as in the merged code, tested as many values and spent as much on
  sets, on all four layouts, but for q17 (7 % less spent on sets) and q18 on
  RocksDB (1 % more).
- With the last prices all 38 answers of the kit are right on all four layouts.
  The least warm times of 27 runs, merged and now, add up to 51.7 and 51.7 ms on
  the snapshot, 58.0 and 57.5 on Materialize, 133 and 136 on Stream, 429 and 428
  on RocksDB. No query above 0.4 ms takes more than 1.25 times as long; what
  smaller ones differ by is the noise of the machine.
- Before the last form of the prices, of the compiled lists, of the lists behind
  a `!` and of the polls of a join, the kit was counted in instructions, in 76
  pairs of query and layout: within 1.1 % of the merged code but for a01 and a02
  on Stream (-2 and -4 %), q05 on Stream and x01 on the snapshot (+3 and +2 %,
  buffers that are copied more often as they grow) and a01 on RocksDB, whose
  first count had a background thread of the store in it. Eight clients with the
  mix of twelve queries, merged and now: snapshot 0.94 and 0.89 s, Stream 1.9
  and 2.2, Materialize 1.02 and 1.02, RocksDB 4.7 and 4.3 (in the noise).

## Requests/Not yet

Shapes that still take more than 1.15 times as long as at the start of the
round, all below about 2 ms:

- `LIMIT n` where the first rows are answers (0.04 -> 0.085 ms): sets of values
  may cost a reader that will stop early up to 65,536 units of work before
  their use is known. A limit that no such query notices would not find the
  rare values the sets are for.
- `ORDER BY` with a small `LIMIT` and few solutions (0.58 -> 0.71 ms): the
  bound of the full heap is checked a thousand times before it is given up.
- Stream, `IN` with some 200 texts that are not all found (1.2 -> 1.6 ms):
  looking the constants up in the dictionary takes fewer instructions than
  comparing with them, but reads it at 200 places.
- RocksDB, lists of a predicate with many deleted or overwritten versions that
  are not compacted yet (0.15 -> 0.26 ms): stepping over them costs several
  times what a pair does. The store does not know how many there are.
- Star counts of a few microseconds on RocksDB (0.022 -> 0.027 ms): making the
  plan.
- RocksDB with 3,000 films, a year or a range of years with a condition on the
  rating or on the director's year of birth: nine of 84 shapes 1.15 to 2.2 times
  (0.50 -> 1.07 ms), one of them on Stream, too (0.16 -> 0.21 ms). Sets are priced
  alike for all stores, but count and read their members with a seek each here.
  In the merged code, too.
- `ValueSets::Always`, a hook for tests, makes sets for each solution of an
  `EXISTS`, and is slow with it.

Shapes that are no slower than at the start of the round, but slower than in
the merged code:

- `LIMIT` or `ASK` with a list that is walked for each value, some 40 members or
  more and one of them an expression, that no row passes: 2 to 5 times in memory
  and on disk, 8 to 22 times on RocksDB (0.29 -> 6.5 ms with 40,000 films, as at
  the start of the round). To test all values costs more than sets may for a
  reader that stops early; the merged code took a comparison with a member for
  free. The same price keeps lists of hundreds from being walked for nothing.
- Two conditions, of which one is met by no value, where the plan starts with the
  pattern of the other: the values of that are tested and their rows counted
  first. Up to 0.1 ms more in memory and on disk, 0.03 -> 0.12 to 0.47 ms on
  RocksDB with 12,000 films (1.2 to 1.6 ms at the start of the round).
- `LIMIT` or `ORDER BY … LIMIT` over a long `IN` list, not all of whose values
  are found: up to 1.7 times the time of the merged code with some 800 constants
  (0.7 -> 1.2 ms). These rows come one by one, so how many there will be is not
  known, and the list is compiled after 32 of them in place of eight.
