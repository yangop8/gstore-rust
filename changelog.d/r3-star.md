# r3-star — counts of a subject star from the runs of its predicates

## Changelog

- **Counts over a star of patterns no longer build its solutions.** A query
  whose only results are `COUNT(*)`, `COUNT(?v)` and `COUNT(DISTINCT ?v)`
  over patterns around one subject variable — `?m <p> ?a ; <q> ?b ; <r> <o>`,
  also two patterns that share their object (`?m <p> ?a ; <q> ?a`) — reads
  how many triples each subject has of each predicate, multiplies, and adds
  up; before, every combination of the objects was a solution that was built
  and counted. `OPTIONAL { ?m <s> ?x }` counts too: a subject without a match
  counts once. All counts of the query are answered that way or none.
- Evaluated as before: a FILTER, a variable predicate, a second subject, an
  `OPTIONAL` of more than one pattern or with a variable another one uses,
  `COUNT(DISTINCT *)`, more than 64 patterns, more than `i64::MAX`
  solutions, and every store over shards.
- **How the runs are read** (`src/query/star_count.rs`, "Lists or lookups"):
  the subjects are walked in ascending order from the shortest predicate, or
  from the candidate set of the subject. A predicate is read from its pair
  list where the store holds it (in memory, or cached by the on-disk store),
  from an index of its subjects with their counts where the store has one
  (RocksDB, new) and the objects do not matter, and otherwise by a lookup per
  subject — or its list is read, at once when the known number of lookups
  would cost more, else when they have cost as much. The on-disk store asks
  the full price of a list the first time, and less than half of it from the
  second query on (until the store changes) if its list cache will keep it.
  The lists read for one count are bounded (about 7 million pairs, 54 MiB, on
  disk). Two predicates that share hardly a subject cost a
  few binary searches, or index seeks, when their subjects lie apart in the
  id order; where they are interleaved the walk visits each subject of the
  smaller one.
- **An `OPTIONAL` whose own variable no result counts is not evaluated when
  every count of the query is `DISTINCT`**: it can repeat a solution, not
  lose or change one.
- No order changes. The plan a counted star would have had is still the plan
  of a later BGP with the same patterns in the same query (it decides the
  order of that one's solutions).
- A damaged page that such a count used to read, and no longer reads, no
  longer fails that query (as for the counts of one pattern).
- In a transaction, the on-disk store takes the pair list of a predicate the
  transaction does not touch from its list cache.
- API, additions only: provided methods `TripleSource::pair_list_cost` and
  `TripleSource::subject_runs` with the trait `SubjectRuns`; `EvalStats`
  fields `star_counts`, `star_lookups` and `star_lists`. A `TripleSource`
  that wraps another one should forward both methods; without them stars are
  counted as before. The rule is off with `TopKOptions::early_termination`
  off.
- New module `query::star_count` (private) with its tests; random stars on
  every store, in and after transactions, in `tests/dt_index_aggregates.rs`.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation): counts of a star from the runs of
  its predicates; lists, subject index or lookups by cost.
- Where the docs tell implementors of `TripleSource` what to provide:
  `pair_list_cost` (what lending a pair list costs, in list entries copied in
  memory; a lookup counts 64) and `subject_runs`.

## Measured numbers

IMDb kit, `gserver` release builds of base (8acbc12) and branch by the same
compiler (1.89, `rocksdb`), query cache off, five warm runs after the first,
base and branch in turn in one session (`devcheck.py`). Other jobs kept the
4-vCPU machine loaded (load average 9 to 17), so differences below 1.5x
between single medians mean nothing. First run / warm median in ms, base →
branch; every kit answer equal to the kit's. Below the three kit queries,
other stars over the kit's data, with equal answers.

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| q07 | 152 / 94 → 43 / 43 | 486 / 317 → 545 / 52 | 213 / 122 → 55 / 63 | 909 / 692 → 836 / 745 |
| x02 | 80 / 81 → 0.33 / 0.10 | 127 / 2.0 → 113 / 2.2 | 12 / 10 → 8.9 / 0.30 | 779 / 1008 → 1.3 / 0.19 |
| x07 | 39 / 49 → 0.09 / 0.08 | 14 / 0.60 → 13 / 0.54 | 1.2 / 0.77 → 0.26 / 0.27 | 346 / 321 → 0.17 / 0.12 |
| `director ?d ; actor ?a ; genre ?g` | 288 / 301 → 41 / 40 | 928 / 907 → 637 / 433 | 509 / 458 → 85 / 58 | 3340 / 3204 → 351 / 183 |
| `averageRating ?r OPTIONAL { actor ?d }` | 523 / 504 → 19 / 19 | 609 / 459 → 207 / 19 | 473 / 571 → 19 / 20 | 969 / 948 → 128 / 87 |
| `deathYear ?d ; knownFor ?k` | 48 / 48 → 14 / 14 | 344 / 136 → 322 / 159 | 100 / 85 → 21 / 22 | 416 / 431 → 225 / 81 |
| `COUNT(DISTINCT ?g)`, `director ?d ; genre ?g` | 116 / 116 → 29 / 29 | 523 / 447 → 182 / 39 | 203 / 201 → 42 / 30 | 1406 / 1605 → 350 / 210 |
| `averageRating ?r ; numVotes ?v` | 77 / 77 → 9.7 / 9.8 | 340 / 305 → 55 / 12 | 134 / 116 → 9.8 / 14 | 885 / 859 → 121 / 79 |
| `COUNT(DISTINCT ?m)`, `actor ?p ; director ?p` | 94 / 93 → 39 / 39 | 658 / 328 → 310 / 52 | 152 / 162 → 52 / 40 | 976 / 749 → 825 / 626 |
| `actress ?a ; actor ?b` | 264 / 264 → 30 / 30 | 1807 / 1594 → 455 / 424 | 707 / 944 → 42 / 33 | 2951 / 3085 → 248 / 178 |

- x02 and x07 gain most because the subjects of their two predicates lie
  mostly in different stretches of ids: a leap over each takes a few binary
  searches in memory, a few seeks on RocksDB. With interleaved ids the walk
  is linear in the smaller predicate (synthetic, two predicates of 300,000 subjects each,
  every second id, 20 in common: memory 58 → 5 ms, RocksDB 200 → 60).
- On Stream a VS-tree in use lists the entities with every predicate of the
  star first, as before, and x02 and x07 cost little beyond that, so their
  warm times do not change. With `GSTORE_VS_POLICY=off`, first / warm: q07 750 /
  359 → 453 / 41, x02 371 / 319 → 263 / 0.11, x07 651 / 134 → 20 / 0.09.
- q07 on RocksDB is unchanged: the shared object needs lists or `exists`
  lookups, which cost the same there.
- `deathYear ; knownFor` on Stream is a lookup per subject on both sides
  (the longer list costs four times as much): alternating with 30 warm runs
  each, medians 141 to 214 → 147 to 182 ms; instructions of the whole query
  (callgrind) 1.07 → 1.02 billion. Without the change to `count_prefix` they
  were equal and the times about a seventh longer than the base's.
- RocksDB by pair lists instead of the subject counters (measured to decide
  whether the counters are worth their code): x02 617 ms warm against 0.19,
  `director ; actor ; genre` 805 against 183, `averageRating ; numVotes` 138
  against 79, `actress ; actor` 1189 against 178.
- Peak memory of a server that ran the ten queries on Stream: 400 → 188 MiB.
- Shapes where the rule could lose, on synthetic data (3 million triples),
  alternating, 50 to 100 warm runs: a small predicate interleaved with large
  ones and hardly a subject in common (memory, where the VS-tree's seed is
  what helps: 6.5 / 6.5 ms; RocksDB 47 / 41; Stream 0.65 / 0.64), a rare
  predicate and two large ones (0.21 / 0.23; 5.5 / 5.2; 2.7 / 2.6), hubs of
  3,000 objects with a shared object (0.16 / 0.14; 0.48 / 0.44; 5.8 / 6.2), a
  predicate read again and again just below the price of its list (Stream,
  50,000 subjects against 800,000 pairs, 50 / 46). Equal within the noise.
  Without the seed (the first version of this package) the first shape took
  80 ms on RocksDB against 42.
- 4,000 named graphs of about ten triples each, `GRAPH ?g { SELECT (COUNT(*)
  AS ?n) { ?c :p ?a ; :q ?b } }`: 12 to 21 ms on both. In a transaction with
  changes to the predicates of the star, six synthetic stars (first runs):
  the same answers, none slower beyond the noise, the largest differences
  25x in memory, 3.8x on Stream and 900x on RocksDB.
- Stream with the database's files evicted from the page cache before each
  start, seven synthetic stars from a list bought at once to lookups only,
  VS policy `auto` and `off`, two rounds: first query 97 to 440 ms on the
  base, 77 to 212 ms on the branch; none slower beyond the noise. The second
  run of the query, where its lists were read and kept: 67 to 201 → 4 to 23.
- All 38 kit queries on the four layouts: right answers, no difference
  outside the noise but q07, x02 and x07 (the ones whose single medians
  differed by more than 1.25x were run again, alternating).

## Requests/Not yet

- Stream could skip the VS-tree's listing for a star where the lists it
  would spare are cheap: x02 would drop from 2 to 0.1 ms warm, but a first
  run would have to read lists the listing spares now. Left as it is.
- A star with a FILTER on one of its objects, `GROUP BY ?m`, or `SUM` over
  an object could use the same walk; not needed by a kit query.
- The numbers a lookup and a disk pair are valued at (`LOOKUP_COST`,
  `PAIR_READ_COST` of `kvstore::store` and `backend::rocks`) were measured on
  this machine's cached files. Over a cold disk a list, read in order, is
  worth more.
