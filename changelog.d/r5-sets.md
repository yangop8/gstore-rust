# r5-sets — the triples a FILTER's sets are made of are kept for the plan

## Changelog

- **What a FILTER has read is not read again.** Sets of values (a range of years as
  the subjects that have such a year) were made of triples that the
  plan then looked up once more, one subject at a time. These triples are kept
  while the query runs, sorted by subject, and the pattern takes them from there
  wherever it stands in the plan (`query::value_sets`, `KnownPairs`): at most one
  million for a plan, 8 MiB. This holds for every layout and both executors.
- A triple is read once by that and not twice, so sets are made for somewhat
  larger parts of a predicate than before: 30 % of it now, not half. What reading
  one costs is taken from `TripleSource::scan_per_lookup`: on RocksDB, where each
  is an iterator step, four times as much as elsewhere, but never more than
  before. A reader that may stop early (`LIMIT`, `ASK`, `EXISTS`) has its sets from
  smaller limits on; how far the triples of a poor set are counted for it is as
  before, so that a good one beside it is still paid for. A top-k query that may be
  answered from its best values (`ORDER BY ?v LIMIT k`) makes the sets that it made
  before, and no others.
- **On stores that are out of core, sets are also made to spare look-ups.** A
  second condition (one year, and ratings from some value on) was tested by looking
  the rating of every title of the year up, unless its set cut the scan enough. Now
  half of what these look-ups cost may be spent on it. Not where the store has the
  predicate's list, in memory, or over shards; nor for a reader that may need a few
  rows only. The set pays for that list as the look-ups did, so a query that is
  repeated still comes to it.
- **Look-ups by subject on the on-disk store go on from where the last one was**,
  a few pages up and down the tree instead of from its root
  (`kvstore::bptree::key_walk`, private). Each thread that reads keeps the pages
  of one path, some 16 KiB.
- **Join steps look up their rows' subjects 4,096 rows at a time**, ascending and
  each once, on stores out of core where the predicate's list is not read; the
  rows are then extended in their own order. At most 65,536 pairs (512 KiB) are
  held; the rows of the subjects beyond are looked up one by one as before.
- Subjects in no order are searched for in a pair list 32 at a time (every
  layout); those that ascend go on from one to the next, as before.
- SELECT results: the terms of a result's cells are found without a search for
  each cell, and JSON strings are tested for characters to escape eight bytes at
  a time.
- No result and no order changes, with or without `ORDER BY`.
- API, additions only: the provided method `TripleSource::for_each_pair_of`;
  `EvalStats` fields `step_pairs` and `step_batches`. A `TripleSource` that wraps
  another one should forward the method; without it queries run as before.
- Tests: work counters for the kept triples, for the sets made to spare look-ups
  and their limit (`tests/dt_value_sets_work.rs`), and for the look-ups of many
  rows (`list_step`), with hubs, repeated subjects and cancels; the walk of the
  tree against searches from the root, in trees that deletes have made uneven, and
  its page reads (`key_walk`); the new method on every store
  (`tests/stream_scan.rs`); random queries in every mode on every layout and in
  transactions (`tests/dt_value_sets.rs`, `tests/dt_step_lists.rs`).

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10, where value sets are described: the triples of a set are
  kept for the plan (bound: 1,048,576 for a plan), and what a set may cost where
  the index is out of core: also half of the look-ups that it spares.
- `docs/DESIGN.md` §10, join steps: look-ups of 4,096 rows together, ascending,
  where a pair list would have to be read and the look-ups are cheaper.
- `docs/STORAGE_BACKEND.md`, contract of `TripleSource`:
  `for_each_pair_of(subjects, pred, f)` visits the pairs of `so_by_p(pred)` whose
  subject is one of `subjects` (ascending and distinct), in that order, until `f`
  breaks. The default asks for one subject after the other.
- `docs/STORAGE_BACKEND.md`, where the on-disk store's per-thread cursor over the
  SPO tree is described, if it is: it is a path of nodes now, from the root to a
  leaf, each with the range of its keys. It is dropped by any write, as before.
- `docs/DEPLOY.md`, "Memory a database keeps for its queries": nothing new is
  kept between queries. A sentence for the text below the table: "While a query
  with a FILTER runs, it holds up to 8 MiB of triples that the FILTER has read,
  for each basic graph pattern."

## Measured numbers

IMDb kit (28 M triples), base and branch in turn in one session, both built by
the same compiler, answers compared by hash. CPU ms in the process, the lowest of
the repetitions, unless noted; the machine did other work at the time.

**Stream, queries repeated.** Nothing here needs the same text again; "settled"
needs the lists of the same predicates, as before.

| query | 6th to 20th run, base | branch | from the 160th on, base | branch |
|---|---|---|---|---|
| q17 | 28.3 | 18.1 | 11.1 | 5.8 |
| q18 | 33.2 | 27.1 | 29.5 | 27.2 |
| q08 | 2.8 | 2.4 | 2.8 | 2.1 |
| q06 | 1.4 | 1.4 | 1.4 | 1.2 |
| q10 | 1.7 | 1.1 | 1.0 | 0.7 |
| q05 | 1.5 | 1.2 | 1.1 | 1.0 |

**Stream, all queries of the kit in turn on one instance**, ten rounds, two runs
each: the sum of a settled round 194 -> 149 ms, of the second round 309 -> 248; q17 42.4 -> 18.8, q06 11.1
-> 3.0, q18 42.8 -> 34.8, q08 6.2 -> 4.9, q10 3.8 -> 3.3, x01 2.6 -> 1.8; none
slower beyond the noise. Highest resident memory 157 to 161 MB before and 158 after.

**Instructions, Stream, a settled run**: q02 0.62 of the base, q10 0.63, q04 0.68,
q05 0.71, q08 0.79, q20 0.79, q09 0.86, q16 0.92, q14 0.93; the others of the kit
that were counted 0.94 to 1.00.

**Pages read by the first run** on a store just opened, Stream: no query of the
kit reads more; q06 14 % fewer. Shapes outside of the kit: two ranges, five years
and ratings, half of the pages; a chain of four patterns 13 to 26 % fewer.

**Shapes outside of the kit, Stream**, 2nd to 8th run / 9th to 15th / 31st to 37th:

| shape | base | branch |
|---|---|---|
| one year and a rating from 5 on | 13.6 / 11.8 / 11.4 | 5.3 / 6.0 / 4.3 |
| one later year, the same | 6.8 / 6.3 / 3.5 | 4.2 / 2.9 / 2.2 |
| two years and a rating from 6 on | 11.3 / 13.1 / 4.3 | 3.7 / 3.4 / 3.3 |
| five years and a rating from 5 on | 35.0 / 18.1 / 18.7 | 10.1 / 10.1 / 9.5 |
| two ranges, a name of each | 13.2 / 13.8 / 13.3 | 8.8 / 8.8 / 7.8 |
| the same with many rows | 34.4 / 41.8 / 19.6 | 19.0 / 25.8 / 14.0 |

and in the 2nd to 8th run alone: one range that keeps about 5, 15, 30 and 60 % of a
predicate 3.5, 19.8, 21.2, 34.2 -> 2.1, 8.3, 15.6, 30.2; the same with a sum over a
second predicate, 10, 15, 30 and 60 %: 9.7, 23.1, 29.1, 46 -> 5.8, 10.7, 22.4, 47;
a chain of four patterns 20.4 -> 10.1, grouped 28.7 -> 13.4; ORDER BY a joined value
with LIMIT 10 77.5 -> 65.3.

**Where it loses, Stream.** Few subjects and a very large set of values (one early
year and a rating from 5 on): 0.13 -> 0.17 ms, 0.15 -> 0.22 in another run; more values are counted before the
set is given up, for half of the cost of the start at most. The first run of one
later year with such a range reads 38 % more pages (some thousand), later runs take
half of the time. The first run of one range over 60 % of its predicate, for which no
set is made, reads some 500 pages more: its values are counted up to one half. An
`EXISTS` asked for some hundred solutions, each with a range of its own, read 15 % more
pages in 13 % less time: a page that a thread holds on its path is not marked as used
in the page cache.

*Lists come later, and some to other queries.* A pair list is bought with what queries
spend for want of it, so a query that spends less buys it later, or leaves it to the
next. In twelve random orders of the kit's queries, each run 35 times in a row, the
branch took 0.81 of the CPU time of the base (0.80 in fourteen orders of 12 runs), and
each order took less. One query lost more than 30 % in any of them: q07 took 1.4 and
1.7 times as long over its 35 runs in two, as its lists came later. In the kit's own
order, 30 runs each, q18 takes three times as long for 13 runs after q17: in the base
q17 has bought the list of the years in the place of a longer one, which leaves room for
the list of titles; here the lists of others fill the 64 MB until q18 has paid for a
place. One of the twelve orders brings q18 to the same in either build.

**Snapshot and materializing mode**: no query lost beyond the noise. Snapshot q17
11.1 -> 8.2, q18 10.1 -> 7.8, a range that keeps 15 % 21.0 -> 13.9, two ranges with
a name of each 10.2 -> 7.5, the grouped chain 4.6 -> 2.6; materializing q17 13.4 ->
9.3, q18 12.2 -> 8.9, q08 2.8 -> 2.1, the grouped chain 7.1 -> 3.0.

**RocksDB** (server, wall ms, lowest median of 15 runs in four rounds): q17 39.6 ->
34.5, q08 3.5 -> 3.1, q10 3.3 -> 2.5, q18 11.1 -> 9.9, q06 2.2 -> 2.1, q05 3.0 ->
2.8; two ranges with a name of each 19.7 -> 17.6, with many rows 32.7 -> 27.1,
ORDER BY a joined value with LIMIT 10 82 -> 70, a sum over a range that keeps 15 %
34.5 -> 28.6. The first run of q17 reads what it read before. A range over 60 % of a
predicate takes about 60 or about 80 ms from one start of the server to
the next, with either build.

*Which query pays for a list moves.* A query that spends less for want of a
predicate's pair list pays less for it, so the list is read later, and by whichever
query still needs it. After q17, q06 has four runs of 20 to 90 ms on RocksDB, the
last of which reads the list; before, q17 had done that for it (alone it has them
in either build). One year with a wide range of ratings takes 9 in place of 5 ms
after the kit's queries until it has paid as well (some 12 runs), then 4.

All 38 answers of the kit are right on every layout. Resident memory of the server
after the kit's queries, 13 runs each: Stream 222 -> 221 MiB, RocksDB 1,322 to
1,336 -> 1,304 to 1,330 MiB.

## Requests/Not yet

- Before its lists are there, q17 reads some 6,000 pages a run, in turn, through a
  page cache of 4,096: each is evicted before it is asked for again. A policy that
  keeps a part of such a cycle would save most of these reads; that belongs to the
  pager.
- A set that was given up is not weighed again when other sets have left few
  candidates: built and measured on seven shapes with two ranges, no gain.
- The cells of a result own their terms (`ResultSet` is public); sharing one string
  among equal cells would save most of what is left of naming many rows.
- Costs of blocks that are not in the cache are not known to the prices of sets: a
  first run may read more than it spares (see above).
