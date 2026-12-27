# r5-first — the first run of a query in Stream mode reads and sorts less

## Changelog

- **First runs in Stream mode take a third to a half less time.** What most of them
  shared was reading the subjects or the objects of whole predicates, for the
  sets of entities that can be the answer. Of a predicate of a million triples
  the store read some 4,400 pages one by one, each into a new buffer and through
  the page cache, which they put out; it wrote down a number of eight bytes per
  triple, sorted them, and gave out a copy of the list it kept. Now
  - such a predicate is read **past the page cache**, up to 16 pages at a time
    into one buffer, as the lists of pairs already were. That is so for
    predicates of more pages than an eighth of the cache (512 pages, about
    115,000 triples, with the default of 16 MiB); shorter ones go through the
    cache as before. So do those of up to half of it where the list has fewer
    than 2,048 ids: such a list is not kept, and the next query that wants it
    finds the pages. No page behind the predicate is read;
  - its subjects are **marked in a bit map** of the entities instead of sorted,
    where that takes no more memory than the numbers did;
  - its objects, and how often each occurs, are taken from all entries of a page
    together, without a branch for each; where an object has 32 triples or more on
    average, the end of each one's is found by growing steps, as before, so that few
    of them are looked at;
  - the list is **lent** to the query where the store keeps it, not copied.

  Most of this shows on a database whose signature index is in use, as it is
  after a build: only then do queries make sets of entities from whole
  predicates. An insert in Stream mode puts the index out of use until it is
  rebuilt, as before; queries of such a database gain where they count or list
  the objects of a predicate, and by the cheaper page misses, else little.
- **A page that is not in the page cache is read into the buffer of the page it
  puts out**, unless somebody still reads that one. A miss of a full cache takes
  0.8 µs instead of 1.1, and the server asks the system for less memory.
- The server needs less memory for its first queries: some 118 MiB at most instead
  of 148 after every query of the benchmark kit was asked six times in a row, 188
  instead of 230 to 250 when they are asked in turn.
- Queries that stop early or ask for one subject read the same pages as before
  (one more where two long predicates that are read lie next to each other in the
  index: the leaf they share is read for each).
  Later runs, which find the lists in memory, take the same time; lists of fewer
  than 2,048 ids are not kept, and reading one again takes as long as before or less.
- Answers, plans and the order of rows without `ORDER BY` are the same.
- API: `TripleSource::ids_by_p(pred, side)`, new, with a default: the list of
  `subs_by_p` or `objs_by_p`, not copied if the store keeps it. A store that
  wraps another one should forward it. `LentIds`, new: what it returns, a slice of
  ids that is the caller's own or the store's.
- Tests: `a_small_page_cache_changes_no_answer` (`tests/kept_lists.rs`): two
  stores of the same data, whose predicates are long for one page cache and short
  for the other, give the same rows in the same order between writes and in
  transactions. In the crate: the ids of a predicate are those of its pairs for
  predicates of all shapes, also with wrong statistics; a long list leaves the
  page cache to others and reads exactly the pages of a scan (counted), several at
  a time to the end, also where leaves are not full (counted); one of few ids,
  which is not kept, finds its pages there the next time (counted); of an object
  with many triples few are looked at (counted), and one of them that is not of
  the index's shape is an error, as before; a miss makes no new buffer (counted);
  the wrappers forward `ids_by_p`.

## GAP_PLAN status line

none

## Docs notes

- `docs/STORAGE_BACKEND.md`, table of the provided whole-predicate reads: a row
  for `ids_by_p`: 一个谓词的主语或宾语列表(`LentIds`),store 保留着它时不复制(默认实现经 `subs_by_p` /
  `objs_by_p`);包装别的 store 的实现应当转发。
- `docs/STORAGE_BACKEND.md` / `docs/DESIGN.md`, the B+ tree and the pager:
  whole-predicate reads (`so_by_p`, `subs_by_p`, `objs_by_p`, `object_counts`)
  of more than an eighth of the page cache go past it, up to 16 pages in one
  read, `subs_by_p` and `objs_by_p` of fewer than 2,048 ids only from half of it
  on, as no list of theirs is kept; shorter ones go through it. A miss reuses the
  buffer of an evicted page.
- `docs/DEPLOY.md`, "Memory a database keeps for its queries", row "B+ tree
  pages": beside the 16 MiB, buffers of at most 8 pages that were put out
  (32 KiB) wait for the next page to be read. Nothing else is kept. While a list
  of subjects is made, a bit map of the entities of the database takes 1 byte for
  8 of them (before: 16 bytes for each triple of the predicate).
- `docs/BENCHMARKS.md`: the first runs in Stream mode, below.

## Measured numbers

One machine with 4 virtual CPUs, shared with other builds; the binaries take
turns, medians. Stream mode, the database of the IMDb kit, the server's result
cache off. None of the gains needs the same text or the same predicates to have
been asked before: they are first runs.

All queries of the kit in a row, six times each, on one server (the first run of
a query finds what the queries before it left), ms, five runs:

| | before | after |
|---|---|---|
| first runs, all 38 | 1065 (least of five: 800) | 542 (473) |
| q17 | 312 | 94 |
| q18 | 227 | 184 |
| q06 | 147 | 46 |
| q14 | 71 | 44 |
| q11 | 63 | 28 |
| q07 | 62 | 39 |
| q08 | 49 | 29 |
| x06 | 32 | 12 |
| q13 | 12 | 5 |
| most memory of the server, MiB | 144–148 | 113–116 |

Later runs, which find the lists in memory, are the same work: within 1.5 % of
the instructions (q04, q06, q12, q15, a02, x02, x03), but q07 with a third fewer.

The last state, in which an object's many triples are not all looked at, a pass
reads its last pages together too, and the pages of short lists stay in the page
cache, measured in another session, medians of four runs: first runs of all 38
queries 891 → 553 ms, q17 248 → 105, q18 213 → 186, q06 118 → 36, q11 64 → 33,
q14 58 → 49, q08 38 → 29, x06 21 → 12, q13 11 → 5; later runs 160 → 148 ms
together; most memory 148–149 → 117–118 MiB. In turn, sixteen rounds, twice: the
first round 1,002 and 1,009 → 606 and 609 ms, the median of the last eight 186 and
190 → 173 and 167 ms, most memory 230–251 → 188 MiB.

Reading a list of few objects, which is not kept, again and again: 100,000 triples
of 200 objects 0.062 → 0.046 ms, 130,000 of 1,000 objects 0.12 → 0.10 ms. Counted
stars that need such a list for each run (200,000 triples of 700 objects) take
2.2 → 2.1 ms from the second run on, and read nothing from the file, as before.

A server of its own for each query, nothing in its memory; CPU time in ms, calls
that read a file, page faults, and the memory it grew by in MiB, five runs:

| | CPU | reads | faults | memory |
|---|---|---|---|---|
| q06 | 151 → 42 | 12,500 → 4,600 | 16,000 → 6,100 | 41 → 25 |
| q08 | 100 → 40 | 9,000 → 2,600 | 13,300 → 5,500 | 39 → 19 |
| q11 | 61 → 29 | 13,500 → 2,100 | 7,000 → 2,900 | 28 → 12 |
| q14 | 125 → 74 | 18,400 → 13,500 | 12,900 → 8,700 | 35 → 33 |
| q17 | 260 → 106 | 32,800 → 15,600 | 31,600 → 11,400 | 72 → 45 |
| q18 | 259 → 181 | 55,500 → 49,100 | 16,500 → 10,200 | 40 → 40 |
| x02 | 162 → 26 | 16,000 → 2,500 | 25,800 → 3,900 | 67 → 17 |
| x06 | 143 → 30 | 13,700 → 2,100 | 22,700 → 3,800 | 63 → 16 |
| q02, q04, q05, q10 (selective) | the same | the same | the same | the same |

Files not in the page cache of the system (dropped before each query), five runs:
the same number of bytes from the disk for every query; q06 427 → 331 ms, q08
314 → 192, q11 167 → 118, q14 471 → 405, q17 1161 → 1027, q18 1187 → 997, x02
392 → 143; q02, q05 and q10 the same.

The queries in turn on one server, twelve rounds, three times: CPU time of the
first round 0.8–1.5 → 0.5–0.7 s; of the settled rounds the same (the quietest
0.15 before, 0.14 after); most memory of the server 229–250 → 178–183 MiB.

Other layouts, instructions of the first and second runs of q02, q06, q08, q14,
q17 and (not on RocksDB) x02: snapshot layout and Materialize mode within 0.1 %, but for q02 and x02
within 2 % either way (a few thousand instructions). RocksDB, with q11 and a02
beside them: within 0.4 %, but for one background step of 0.6 million that fell
into the first run of another query.

Synthetic data (400,000 subjects), the store written to since its build, so that its
signature index is not used: grouping a predicate by its object 3.1 → 2.3 ms the
first time; stars that are counted, and queries with `LIMIT`, the same within the
noise, in the same pages. Over all shapes of the test program the stars take 14 %
fewer instructions (lists that have nothing to do with each other) or as many
(lists that run in step).

Synthetic worst shapes, a store just built:

- a query that reads a predicate twice (its subjects, then its pairs) finds none
  of its pages in the page cache the second time: 15,000 pages instead of 12,400
  in 73 ms instead of 84. They come from the page cache of the system; from the
  disk no more is read;
- a predicate of between an eighth of the page cache and all of it, with few objects,
  counted by its object again and again **with nothing kept in between** (a write
  before each query drops it): 500,000 triples of 1,000 objects take 0.8 ms as
  before, though their 2,200 pages are read from the file each time; with 900,000
  the two are within 20 % of each other, either way;
- `LIMIT 10` over two long predicates, for which whole lists are read as before:
  47 → 10 ms, 3,496 pages instead of 3,495.

## Requests/Not yet

- The costs the store names for whole-predicate reads (`objs_by_p_cost`,
  `pair_list_cost` and the engine's `prefer_lists`) are those of the slower
  reads. Lowering them would change plans; that needs its own measurements.
- Not done, as a simulation over the page reads of the kit's queries gave less
  than 3 % of a first run: reading neighbouring pages of the SPO tree and of the
  dictionary ahead into the page cache.
- Tried and taken out again: intersecting two long lists through the bits of one
  of them. It is up to four times as fast as a merge where the lists have nothing
  to do with each other, but the subjects of real predicates run in step, and
  there a merge guesses right: first runs in Materialize mode took up to 18 % more
  instructions (q08) and none in Stream mode got faster.
