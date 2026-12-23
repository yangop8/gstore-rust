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
  disk). Two predicates that share hardly a subject cost a few binary
  searches, or index seeks, when their subjects lie apart in the id order;
  where they are interleaved the walk visits each subject of the smaller one.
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
compiler (1.89, `rocksdb`), query cache off, base and branch in turn. Other
jobs kept the 4-vCPU machine loaded (load average 7 to 14), so differences
below 1.5x between single medians mean nothing. First run / median of the
five after it in ms, the best of two or three rounds, base → branch. The
answers of base and branch were the same. Below the three kit queries, other
stars over the kit's data.

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| q07 | 135 / 95 → 64 / 39 | 611 / 351 → 512 / 38 | 122 / 116 → 40 / 39 | 999 / 599 → 838 / 606 |
| x02 | 101 / 85 → 0.52 / 0.10 | 266 / 2.5 → 243 / 2.6 | 11 / 6.5 → 0.42 / 0.09 | 1136 / 1530 → 0.84 / 0.10 |
| x07 | 58 / 52 → 0.51 / 0.16 | 44 / 0.56 → 40 / 0.56 | 2.3 / 0.82 → 0.36 / 0.10 | 481 / 201 → 0.58 / 0.10 |
| `director ?d ; actor ?a ; genre ?g` | 301 / 258 → 60 / 44 | 1334 / 988 → 701 / 327 | 514 / 434 → 62 / 52 | 2546 / 2380 → 397 / 228 |
| `averageRating ?r OPTIONAL { actor ?d }` | 555 / 469 → 28 / 28 | 860 / 506 → 392 / 19 | 517 / 492 → 21 / 23 | 1197 / 1087 → 188 / 104 |
| `deathYear ?d ; knownFor ?k` | 69 / 46 → 21 / 13 | 413 / 162 → 404 / 129 | 104 / 77 → 14 / 17 | 556 / 304 → 229 / 107 |
| `COUNT(DISTINCT ?g)`, `director ?d ; genre ?g` | 108 / 109 → 47 / 31 | 586 / 477 → 281 / 36 | 225 / 176 → 43 / 43 | 1318 / 1236 → 305 / 210 |
| `averageRating ?r ; numVotes ?v` | 82 / 80 → 11 / 11 | 443 / 346 → 112 / 10 | 100 / 83 → 12 / 15 | 748 / 568 → 147 / 71 |
| `COUNT(DISTINCT ?m)`, `actor ?p ; director ?p` | 94 / 92 → 39 / 38 | 636 / 355 → 589 / 47 | 163 / 135 → 49 / 46 | 879 / 652 → 883 / 626 |
| `actress ?a ; actor ?b` | 309 / 263 → 46 / 30 | 1986 / 1566 → 545 / 290 | 641 / 596 → 43 / 39 | 2724 / 2628 → 192 / 94 |

- x02 and x07 gain most because the subjects of their two predicates lie
  mostly in different stretches of ids: a leap over each takes a few binary
  searches in memory, a few seeks on RocksDB. With interleaved ids the walk
  is linear in the smaller predicate.
- On Stream a VS-tree in use lists the entities with every predicate of the
  star first, as before, and x02 and x07 cost little beyond that, so their
  times do not change.
- q07 on RocksDB is unchanged: the shared object needs lists or `exists`
  lookups, which cost the same there.
- Stream, the first four runs of a star after the store changed, in ms;
  synthetic data (3 to 4.5 million pairs in the longest list), VS policy
  `off`, best of two or three rounds. The second run is the one that may read
  a list at the lower price:

  | shape | base | branch |
  |---|---|---|
  | shared object | 107, 58, 55, 56 | 130, 183, 20, 20 |
  | two patterns, subjects half of the other's | 136, 82, 83, 82 | 122, 176, 15, 15 |
  | list too long for the cache, every second subject | 252, 199, 196, 195 | 243, 161, 155, 159 |
  | two lists that do not fit the cache together | 186, 114, 114, 114 | 172, 215, 106, 88 |

- **The worst case is that second run**: up to 3.3 times as long as the
  evaluation, once per predicate and state of the store; it is made up for
  by the next few. A workload that writes, asks the same star twice and
  writes again pays it every time (1.9 times the two runs of the base for
  the first row above, 1.4 for the second). Pricing every list at its full
  cost would avoid it and leave the warm runs of q07 and of the `actor ;
  director` star as slow as before.
- Two predicates whose subjects alternate in the id order and hardly overlap,
  140,000 each: memory 24 → 0.7 ms; Materialize 0.55 → 0.7, where the base
  merges two id lists for its candidate set.
- RocksDB by pair lists instead of the subject counters (measured to decide
  whether the counters are worth their code): x02 617 ms warm against 0.19,
  `director ; actor ; genre` 805 against 183, `averageRating ; numVotes` 138
  against 79, `actress ; actor` 1189 against 178 (before the review of the
  package).
- Stream, the eight stars of the table that cost lists or lookups, in turn on
  one server for four rounds, so that their lists compete for the cache: a
  round 5.4 to 5.9 s → 2.4 to 3.1 s; peak memory of the server 389 → 227 MiB.
- Shapes where the rule could lose, on synthetic data (3 million triples),
  alternating, 50 to 100 warm runs: a small predicate interleaved with large
  ones and hardly a subject in common (memory, where the VS-tree's seed is
  what helps: 6.5 / 6.5 ms; RocksDB 47 / 41; Stream 0.65 / 0.64), a rare
  predicate and two large ones (0.21 / 0.23; 5.5 / 5.2; 2.7 / 2.6), hubs of
  3,000 objects with a shared object (0.16 / 0.14; 0.48 / 0.44; 5.8 / 6.2).
  Equal within the noise.
- 4,000 named graphs of about ten triples each, `GRAPH ?g { SELECT (COUNT(*)
  AS ?n) { ?c :p ?a ; :q ?b } }`: 12 to 21 ms on both.
- Over 30,000 random aggregate queries on random data with deletes and
  inserts in between, on the four layouts and with the VS policy `auto` and
  `off`: the same results, row by row, as the base's.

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
