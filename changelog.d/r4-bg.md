# r4-bg — in Stream mode the readers make their long lists in pieces, so no run has to buy one

## Changelog

- **Look-ups pay in full in Stream mode, too, and no query waits for it.** The
  on-disk store adds up what queries spend on doing without the pair list of a
  predicate (look-ups, walks by object). Up to now that could pay for three
  fifths of the list at most, because the query that came last had to read and
  sort all of it: paid for in full, that run took up to six times as long as the
  ones before. Now, once the whole price has been spent, the list is begun, and
  each query that does without it does a *piece* of the work in return: for about
  a quarter to two fifths of the time that its own look-ups take. When the last
  piece is done the list is at hand for everyone; that is after they have spent
  about two and a half times its price more.
  - One list per store is in the making at a time, only one that has a place in
    the cache, and never in the place of lists that are in use. No thread is
    started; an idle store does nothing.
  - A query that needs the list itself while it is half done finishes it, and
    pays for what is left.
  - A query that was cancelled does no piece. One that has much to do does it a
    million steps at a time, some 4 ms, and stops after those once it is
    cancelled, or another query waits for the list.
  - A write, a rollback or closing the store drops an unfinished list. Lists that
    were begun in vain are begun later the next time (three, then nine times the
    price).
  - An unreadable page or a wrong pair count in a piece ends the making, is
    counted and logged once, and does not touch the answer of the query that did
    the piece. A query that *needs* the list reports the error as before.
- **Reading a long list from disk takes a third to a half less time**, in one go
  or in pieces: keys are taken from the leaves in passing, pages are read up to
  16 at a time and do not displace what the page cache holds, and the pairs are
  put in order by counting rather than by comparing. This is what a store gains
  that is written to too often for lists to last. Lists under 2,048 pairs are
  read as before (at 512 pairs the new way was slower: 16 against 12 ns a pair).
- RocksDB stores keep to buying a list at once; Memory and Materialize mode have
  no such lists. Nothing changes there.
- Answers, and the order of rows without `ORDER BY`, are the same.
- API: `KeptListCounts` has the new fields `making`, `making_bytes`, `pieces`,
  `steps`, `made`, `given_up` and `failed`. `TripleSource::note_lookups`, which is
  new since the last release, takes a third argument: whether the query that
  reports its look-ups has been cancelled meanwhile.
- Tests: `tests/kept_lists.rs` (queries that do without a list make it; few are
  made in vain between writes); in the crate, every list lent over 1,500 random
  steps of reads, writes, rollbacks, compactions and reopens against a fresh
  read, eight readers that share the pieces of one list, damaged and truncated
  files, a store closed with a list half done, cancelled readers, and readers
  that stop between two parts of a long piece.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, "Stream 模式常驻内存的东西": besides the 64 MiB of
  long lists and 16 MiB of entity sets, **one list in the making**, up to 64 MiB
  at 16 bytes a pair, for as long as it takes and per open database. It takes
  up to twice the room of the finished list.
- `docs/DEPLOY.md`, where it says what memory a server needs: the same. A server
  in Stream mode that fills its lists needs some 40 to 60 MiB more than before.
- `docs/DESIGN.md` §10: the price of a list, `src/store/list_cache.rs` ("Lists
  made in pieces") and `src/store/list_making.rs`.
- The statement for the previous change, that in Stream mode look-ups pay for
  three fifths of a list and the kit gains nothing there, no longer holds.
- Anyone who measures: in Stream mode a query settles only after its lists have
  been made: the ones that matter took 17 rounds of the kit, the last one 26.
  Before that its runs are up to 1.5 times as long. `kept_list_counts()` says
  whether any are still coming.

## Measured numbers

IMDb kit, some 28 million triples, all 38 queries in turn in one process, CPU
time of the query's thread, query *result* cache off as always in the kit (the
product has it on). Base: the commit this branch starts from, same compiler
(1.89, and 1.99.1 for the figures in lockstep). Answers and their order were the
same in every run, and the expected ones on all four layouts (`devcheck.py --all`).

The machine was shared, and the same program could be twice as slow a minute
later. Two processes one after the other therefore say little about a query of a
few milliseconds. The figures of the next table come from the two sides **in
lockstep**, a round of one, a round of the other, each on its own copy of the
database. Three series of 60 rounds, all reported; medians of rounds 27 to 60.

| | base ms | branch ms | |
|---|---|---|---|
| q07 | 43 to 47 | 7.9 to 8.5 | 0.18, 0.18, 0.18 |
| q06 | 8.4 to 9.1 | 3.1 to 3.3 | 0.36, 0.36, 0.37 |
| q17 | 33 to 35 | 19 to 21 | 0.59, 0.56, 0.57 |
| q10 | 2.4 to 2.6 | 1.9 to 2.1 | 0.82, 0.81, 0.80 |
| q08 | 4.8 to 5.2 | 4.3 to 4.7 | 0.91, 0.89, 0.89 |
| q18 | 34 to 37 | 34 to 38 | 1.03, 1.01, 0.97 |
| all 38 | 142 to 153 | 87 to 95 | 0.62, 0.61, 0.61 |

The sum is below 100 ms in these three. In one of three series with a state
shortly before this one, while the machine was busier, it was 109 (167 in the
base), so "below 100 ms" is not claimed.

**What it costs first.** The gain is one of long sessions.

- Lists are begun in round 4 and arrive in rounds 5, 14, 17 and 26; some 52
  million steps in 328 pieces, none in vain. Rounds 4 to 10 take 1.05 to 1.10
  times as long as in the base, rounds 11 to 17 0.76 to 0.81 times. All rounds
  together: 1.03 and 1.06 times the base's after 10, 1.01 and 1.02 after 15, 0.90
  after 26, 0.75 after 60 (in the first series 0.79, 0.82, 0.79 and 0.71: its first
  round met a disturbance on the side of the base).
- A server that is asked each query six times in a row and then the next one
  (`devcheck.py`, one run a side) gains nothing: 1.07 times the base's sum of
  warm medians. (Measured before a pair counted for more steps; now the lists
  come later still.)
- CPU time of the whole process, start-up included, 60 rounds: 0.71, 0.75, 0.75
  times.

**No slow run while lists are made.** The median of the three series, for each
query and round up to the 26th, was 1.34 times that of the rounds before at most
(x01, round 4; in the base 1.35, q04). Of single runs, 6 of 878 were above 1.5 times
(1.77 at most: q07, 10 → 17 ms, where all pieces of that round together are some
3 ms), in the base 1 of 841.

A query that is nothing but look-ups feels its pieces most, as they are paid for
by those. Synthetic data, predicates of 600,000 pairs, 800 rows a step, each run
next to one of the base, medians of 5 to 7 series: 1.1 to 1.3 times over the
40 to 80 runs that the lists take, and 1.5 times in the worst four of them (2.6 →
3.9 ms, three steps), where the pairs begin to be sorted. It was up to 2 times
while a pair moved by the sort counted for one step only.

A query that is dear, but not as dear as the list, pays for it in a few runs in
a row, where the base has one long one: on a list of 3 million pairs, after many
small queries, 269 ms and five runs of 88 to 107 ms before it comes down to 30,
where the base takes 297 ms once. The sum of 14 such runs is 1.26 times that of
the base; of 12 that cost 170 ms each, 1.11 times.

**Where it is slower.** q04 settles at 1.15, 1.09 and 1.10 times its time in the
base (2.3 → 2.5 ms); q05, x01, q14 and q16, all under 4 ms, at 1.02 to 1.11; no
other of 1 ms or more above 1.03. They use lists that are at hand now where
look-ups were as fast or faster; which of the two it is changes with what else is
asked. Taken with six other short queries by itself, q04 was at 1.24 and 1.29
times (1.6 → 2.1 ms), and the sum of the seven at 0.94 and 0.96 times.

Other settings:

- Four clients, 13 rounds each, one process after the other, CPU time of the
  process: 0.74, 0.67, 0.75, 0.74 times; the same number of steps as with one, so
  nothing was read twice. Answers and their order as with one client.
- One core, 40 rounds in lockstep: 0.62 times from round 21 on, CPU time of the
  process 0.81 times.
- A write (one triple in, and out again) every 8, 60, 152, 228 and 342 queries, one
  pair each, CPU time of the process: 0.91, 0.80, 1.03, 0.84, 0.94 times. No list
  was begun at 8 and 60; two were given up in all. The writes took as long as in
  the base (median 4 to 8 ms, longest 10).

The rest was measured before pairs counted for more steps and a dear query could
make several pieces; one process after the other, all pairs:

- Files dropped from the system's page cache before each query, wall time, two
  pairs: 0.74 and 0.66 times. Runs above 1.5 times occur on both sides (up to 3.9
  times in the base, 2.0 in the branch).
- Room for 35 MiB of lists: 0.84 and 0.77 times. For 24 MiB: 0.96 and 0.87 times,
  at the same CPU time of the process.
- A write every 1, 3, 8, 24 and 60 queries, three pairs each, CPU time of the
  process: 0.78 to 0.98 times. All of that is the faster reading: no list was
  begun. Every 152, 228 and 342 queries, two pairs each: 0.90 to 0.93 times but
  for one of 1.10, with one list given up in each; every 570: 1.02 and 0.94 times.
- Writes, median / 99th percentile / longest, with one every query: single 1.0 /
  5.6 / 8.9 → 1.1 / 6.2 / 10.9 ms, batches 3.8 / 5.0 / 6.8 → 4.0 / 5.3 / 6.1 ms,
  commits 3.1 / 4.5 / 5.2 → 3.4 / 5.1 / 7.7 ms. They wait for the disk, and single
  runs of a side differ by more than the sides do. While a list was in the making
  there were too few writes for a tail (15 single ones a run).
- Materialize, three series in lockstep: 0.98, 0.98, 1.02 times. Memory and
  RocksDB, one `devcheck.py` run a side: 0.96 and 0.95 times. No pieces there.

Memory: in the rotation 99 → 139 MB at the end and 107 → 153 MB at the peak. The
server after `devcheck.py --all`: 134 → 194 MiB, which is more than the rotation
shows; RocksDB 1,253 → 1,255 MiB, Materialize and Memory as before.

Reading a list by itself (synthetic data, ns a pair): 2,048 pairs 12.7 → 8.9,
8,192 pairs 13 → 8.3, 65,536 pairs 18 to 23 → 9 to 10, 400,000 pairs 24 to 30 → 17.

## Requests/Not yet

- q18 is not helped (0.97 to 1.03 times). What it spends its time on was not
  looked into here.
- When a list is at hand, an on-disk store takes it for any step of eight rows or
  more (`in_reach` in `src/query/list_step.rs`). q04 above suggests that a few
  look-ups can be cheaper than searching a list of millions of pairs. Where the
  line is depends on what else is asked, so no rule was put in.
- RocksDB still buys its lists in one run, in the first three rounds of the kit,
  and such a run takes up to three times as long. Making them in pieces there was
  not tried. What puts the pairs in order (`src/store/list_making.rs`) knows
  nothing of the file they come from; the part that reads them in pieces is the
  on-disk store's own.
- A write still empties the lists of all predicates, and the one in the making.
