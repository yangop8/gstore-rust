# r4-substr — the first substring filters read the dictionary instead of waiting for its index

## Changelog

- **The first `CONTAINS` / `STRSTARTS` / `STRENDS` / plain `REGEX` of a process
  no longer waits for the substring index.** Over a dictionary in memory
  (snapshot, Materialize, RocksDB) of at least 65,536 terms the candidates of
  such a filter come from one pass over the dictionary's texts, about a
  twentieth of the time of a build. What a pass finds is kept for the next
  query with the same constant.
  - The index is built when a **fourth** different constant is asked for, by the
    query that asks, which waits for it as the very first one did before. Until
    then a process saves the memory of the index, which is more than that of the
    terms.
  - The index is still there from the start for smaller dictionaries (it takes a
    few milliseconds), and still never for less than 64 terms and for
    dictionaries on disk (Stream): their queries do what they did.
  - A candidate set of up to 4,096 ids is cut by testing its members, with no
    list at all, as long as one query does not test more than a third of the
    dictionary that way. A variable whose candidates cannot influence the plan
    gets no list where the FILTER has few values to test: its predicate has at
    most 4,096 triples, or the other end of the pattern is one of a handful of
    ids with no more of them. Such questions add up over the queries: when they
    tested a third of the dictionary's terms, the next one gets a list after
    all, so that one asked for ever ends up with a list, or an index.
  - A reader that finds another one building the index, or extending it after an
    update, reads the dictionary instead of going on without candidates.
  - After an update that adds or frees terms: an index is extended, as before.
    Without one, one question per update is answered by a pass each time (which
    takes no longer than extending); more of them add up to an index.
  - Kept beside the slot of the index: at most eight lists and 2 Mi ids (8 MiB)
    together, none of more than 1 Mi, until the index is there or the dictionary
    changes. A query keeps as much for itself while it runs.
- **Rows, their order and the plans are those of the index**, for every query and
  every way to the candidates. Two cases where the index itself was not one
  answer: a reader that met a build planned without candidates, so its order
  depended on timing, and no longer does; and an index that was extended after
  terms were freed may still list their ids, which count in the estimates of a
  plan, where a pass lists none (as an index built anew).
- Scans watch the request's cancel flag every 1,024 terms, as a build does; a
  cancelled one keeps nothing.
- No format, REST or CLI change.
- API, additions only: the `EvalStats` fields `substring_scans` and
  `substring_members`. An evaluator without a database
  (`Evaluator::new(dict, store)`) reads a large dictionary too, and keeps the
  lists for its query; one with a provider of its own
  (`EvalProviders::string_index`) asks that for the index, as before.
  `Database::string_index()` builds on first use, as before: call it once after
  opening to have the index ahead of the queries.
- New: `src/query/substrings.rs`; `tests/dt_substring_lists.rs` (random queries
  against an evaluator with an index: every layout, in and after transactions,
  updates, snapshots and versions of a `ConcurrentDb`, shards) and
  `tests/dt_substring_lists_work.rs` (how often a dictionary is read or indexed,
  how many members are tested).

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md`, the bullet on the substring index ("子串索引"): over a
  dictionary of at least 65,536 terms the index is built by the query with the
  fourth different constant; the first three read the dictionary. A new or freed
  term does not drop the index but makes the next use extend it.
- `docs/BENCHMARKS.md`, where q18's first run is explained by the build of the
  index: it reads the dictionary now, and the memory after q18 is that much
  smaller.

## Measured numbers

Release builds of base (db0f11e) and branch by the same compiler (1.89,
`rocksdb`), taking turns, query result cache off. Other jobs kept the 4-vCPU
machine loaded (load average 6 to 13). All answers were byte for byte the same.

IMDb kit, q18 (`devcheck.py q18 --warm 5`, two rounds, base → branch):

| layout | first run, ms | warm median, ms | memory after it, MiB |
|---|---|---|---|
| memory (snapshot) | 1819–1844 → 185–221 | 28 → 27–35 | 3385 → 2544 |
| on disk, Materialize | 1790–1838 → 121–191 | 31 → 27–28 | 2566 → 1782 |
| RocksDB | 1949–1985 → 254–295 | 76–77 → 72–73 | 1793 → 1052 |
| on disk, Stream (not concerned) | 284–285 → 292–315 | 72 → 69–71 | 95 → 95 |

All 38 queries of the kit, snapshot and RocksDB: q18 is the only one with a
substring filter. The others are equal within the noise.

Queries over the kit's data that come one after another in a new process, total
in ms (first / fourth query in brackets), base → branch:

| shape | snapshot | RocksDB |
|---|---|---|
| ten constants, `primaryTitle` with a range of `startYear` | 2126 (2103 / 5) → 2085 (129 / 1796) | 2967 (2496 / 114) → 2745 (119 / 2284) |
| ten constants, all of `name` | 1980 (1836 / 7) → 2805 (134 / 2282) | 3079 (2663 / 25) → 2894 (180 / 2200) |
| three constants in turns, nine queries | 2295 → 264 | 1997 → 318 |
| six constants, `LIMIT 5` | 2178 → 2842 | not measured |
| four constants of digits over integers | 2350 → 2479 | 2358 → 3087 |
| six constants that most terms have | 2712 → 3186 | not measured |
| two filters per query, four queries | 2449 → 2419 | 2729 → 3566 |
| the filter inside `EXISTS`, per outer row, two queries | 2523 → 33 | 3837 → 274 |
| a predicate of few triples; the names of a film's people | 2743 → 11; 2310 → 271 | 2324 → 5; 2617 → 113 |

Eight clients that ask at once in a new process, snapshot, first answers in ms:
one constant 2717–3023 for the one that builds and 314–504 for the others →
332–832 for all; eight constants 2214–2365 and 257–385 → 291–467. The second
round takes 170–440 → 1–13, because the base was still building.

One query after each of ten updates that add a term, snapshot, total of the
queries in ms: 2971 (1742, then 124 to 145 each) → 857 (74 to 97 each); with
constants in turns 3279 → 1061. The memory at the end is 3425 → 2544 MiB.

One pass over 1.5 million synthetic literals, CPU ms, by what they are, for a
constant of letters / of digits; the range of eight runs on the loaded machine,
where one kind differs by up to a factor of two from run to run:

| literals | letters | digits | build (three runs) |
|---|---|---|---|
| plain | 20–40 | 20–50 | 120–200 |
| integers (also with leading zeros), decimals, doubles, in plain digits | 30–70 | 60–140 | 210–680 |
| floats of more than six digits | 30–50 | 340–550 | 470–610 |
| doubles with an exponent | 40–70 | 360–620 | 520–550 |

The last two are parsed for their canonical form.

**Where it is slower:**

- **A process that asks for four different constants or more pays for three
  passes and a build**, 0.1 to 0.9 s more CPU than for the build alone, once
  per process (or per dictionary that is loaded anew). The wait moves from the
  first query to the fourth.
- **A predicate of at most 4,096 triples is tested**, also when the same
  constant comes again, until that has cost as much as a pass: 0.9 to 1.6 ms for
  4,000 values of a synthetic database of 1 million terms, for some 80 queries,
  where the index, once built, takes 0.02 to 1.1 ms for a constant that few or
  none of them have (for a frequent one the test is about as fast or faster). It
  is the price for not reading the dictionary for so small a question.
- Constants of digits over numbers written with an exponent, and floats of more
  than six digits: each is parsed for its canonical form, so a pass takes about
  ten times one over plain literals, and most of the time of the build it
  replaces. A process that asks for four such constants pays for nearly three
  builds more than before.
- Several clients whose first questions come together each read the dictionary,
  also for the same constant. The seven that went on without candidates before
  now take about 1.3 times as long with eight constants and about twice as long
  with one, for their first query only. The slowest of the eight is 3.5 to 8
  times faster.

## Requests/Not yet

- **No index is built in the background.** It would take the wait of the fourth
  question (about 2 s here) once per process, and for that need a thread, a slot
  that queries wait for and a flag to stop it for writers and a shutdown, with
  the memory of the index as it is. `Database::string_index()` does it on
  demand.
- The number of passes before a build (`SCANS`, three) is the choice of the
  design. A build costs what ten to twenty-five passes do, so about ten would
  waste less on processes that ask for five or six constants, and give those with
  many more of them more passes to wait for.
- What the index lists is not kept for the query, as the design has it (it was
  about memory without a bound). An `EXISTS` with one constant, prepared once per
  outer row, therefore looks its list up for every row once there is an index,
  as before: 4,000 rows over 1 million synthetic terms take 1.5 s, and 15 to
  20 ms with a list found by a pass. The query's own bound (eight lists, 2 Mi
  ids) would hold for the lists of the index too.
- `filter_push.rs`, `sip.rs` and `topk.rs` changed in the type of an argument
  only (`SubstringConstraints`).
- The test of a text for a trigram (`has_trigram`, `Trigrams` in
  `src/query/substrings.rs`) is the smallest that serves the scan. Whoever
  compiles FILTER checks on the bytes of the dictionary may want to share it.
