# r4-text — text FILTERs are decided on the dictionary's string

## Changelog

- **`CONTAINS`, `STRSTARTS`, `STRENDS` and `REGEX` in a FILTER are several
  times faster.** They were evaluated as expressions for each solution: the
  function looked up by name, the term parsed into a value with a text of its
  own, needle, pattern and flags copied. A conjunct that tests `?v` or
  `STR(?v)`, or `LCASE` or `UCASE` of one of them, against a constant is now
  compiled once and decided on the string the dictionary holds (new module
  `query::term_test`). The pattern and the flags of a `REGEX` have to be
  constants. An `||` of such tests, of comparisons with constants and of `IN`
  is compiled as a whole. Everything else is evaluated as before, among it
  whatever stands under `!`, in `BIND`, in `SELECT` expressions and in `HAVING`,
  and an `||` with one part that is none of these. The answers are the same,
  errors included: a text function of an IRI or a number is an error, which is
  false for a FILTER, also under `||`.
- **`IN` and `NOT IN` over constants look the term up** instead of comparing it
  with each member of the list. Lists of strings and IRIs alone did so already
  for `IN`; lists of numbers, mixed lists and `NOT IN` went through the list for
  every value and read each constant again. A long list is sorted for that once
  some values have been compared with it (four times the root of its length), so
  a pattern matched in many small named graphs does not sort it for each. Out of
  core two to four numbers are compared as before.
- **A text FILTER over a whole predicate reads the texts in the order of the
  dictionary.** Where the plan is about to test at least as many rows as a
  predicate has distinct objects, the objects are tested before, each once,
  and a row is only looked up in the set of those that pass; where few pass, the
  plan starts from their subjects. Out of core this makes the difference between
  one pass over the pages of the dictionary and a page for nearly each row. It is
  not done for a reader that may stop early (`LIMIT` without `ORDER BY`, `ASK`,
  `EXISTS`), for a variable the substring index has candidates for, where another
  conjunct may drop rows before the text is tested, where the list of the objects
  costs more to make than the rows, nor for a variable the plan binds later than
  by its first look-up. For one bound by that look-up, 32 of the objects are
  looked at first: most of them must have a row there; and `ORDER BY` with `LIMIT`
  by a variable of the first pattern tests the rows, because it soon drops most
  of them. Out of core at most 262,144 texts that lie apart, fewer than four to
  a page, go through the dictionary's cache, more or denser ones past it. Stores
  over shards list no objects, so nothing changes there. The set takes 4 bytes
  per passing text, plus a bitmap or a hash set, while the query runs; at most
  16 M objects are listed.
- **`ORDER BY` a text with `LIMIT` over a join no longer lists and sorts a whole
  predicate in vain.** The ranked enumeration for such queries can rank integers
  only, which it found out after it had listed the values of its first variable.
  It now estimates first, from the statistics, and looks at a few values of the
  keys before it reads a long list.
- Rows and their order are the same in all cases, with or without `ORDER BY`.
- API, additions only: `EvalStats` fields `term_checks` (checks decided on the
  dictionary's string) and `values_visited` (objects tested in place of rows).
- New tests: `tests/dt_text_checks.rs` (each compiled form against the
  evaluator, over IRIs, blank nodes, numbers, booleans, dates, language tags,
  escapes, empty texts and letters whose other case has another length; random
  conjunctions on every layout, both executors, inside a transaction and after
  it, in named graphs; when a list is sorted, by a work counter), six tests in
  `tests/dt_value_sets_work.rs` and one in `tests/dt_topk.rs` (work counters),
  and unit tests of the kinds of literals.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation), where it describes compiled FILTER
  conjuncts: the forms above; next to the value sets: the objects of a predicate
  tested in the order of the dictionary, and when.
- `docs/REFACTOR_BACKLOG.md`: the open points under "Requests/Not yet".

## Measured numbers

`gserver` release builds of base and branch by the same compiler (1.89,
`rocksdb`), the IMDb kit's databases, query cache off, one session on a shared
machine of 4 CPUs under load 7 to 9; warm medians in ms, base -> branch, one
server after the other (differences below a factor of 1.3 say nothing). These
queries are not part of the kit; they test all titles (about 1 M) or all names
(about 3 M) or join them with one or two patterns.

| FILTER | snapshot | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| `REGEX`, titles, `COUNT(*)` | 395 -> 99 | 1156 -> 150 | 473 -> 70 | 622 -> 136 |
| `REGEX` with `i`, titles, `COUNT(*)` | 450 -> 128 | 1204 -> 134 | 431 -> 85 | 431 -> 203 |
| `CONTAINS(LCASE(..))`, titles, `COUNT(*)` | 430 -> 110 | 995 -> 136 | 406 -> 79 | 383 -> 145 |
| `CONTAINS`, titles, `SELECT` | 328 -> 65 | 954 -> 95 | 339 -> 49 | 322 -> 85 |
| `CONTAINS` or `STRSTARTS`, titles | 556 -> 98 | 1053 -> 136 | 517 -> 72 | 444 -> 188 |
| two-letter `CONTAINS`, names, `COUNT(*)` | 1577 -> 211 | 7313 -> 304 | 1576 -> 151 | 1510 -> 277 |
| `REGEX`, names | 2253 -> 211 | 8842 -> 354 | 1623 -> 172 | 1969 -> 333 |
| `CONTAINS(?n, "")`, passed by all names | 1227 -> 316 | 8497 -> 327 | 1186 -> 199 | 1468 -> 862 |
| year range and `CONTAINS` of the title | 475 -> 55 | 1348 -> 99 | 316 -> 49 | 1153 -> 137 |
| `CONTAINS(LCASE(..))`, `ORDER BY` title `LIMIT 10` | 305 -> 76 | 1059 -> 133 | 318 -> 113 | 458 -> 133 |
| `IN`, 3 numbers, about 0.4 M rows | 71 -> 32 | 64 -> 60 | 108 -> 30 | 109 -> 70 |
| `IN`, 10 numbers, the same | 134 -> 36 | 141 -> 90 | 218 -> 35 | 181 -> 78 |
| `ORDER BY` title `LIMIT 10` of a join with actors | 109 -> 58 | 356 -> 255 | 64 -> 59 | 216 -> 173 |

- `IN` over 1,000 numbers: 9.7 s -> 47 ms on the snapshot. `NOT IN` over 1,000
  strings, all names: about 100 s -> 1.5 s.
- Compiled tests alone, row by row (a build before the third point above),
  snapshot: `REGEX` over titles about 119 ms, over names about 1,270 ms.
- Kit, snapshot, instructions: q18 97 M -> 79 M; Stream: q18 308 M -> 165 M (warm
  about 100 -> 40 ms), with no object tested ahead. q14 109.2 M -> 108.9 M: it
  sorts by integers, for which the enumeration's estimate is the same.
- The whole kit on the four layouts, two rounds of base and branch in turn, five
  warm runs each: all answers right, and no query slower beyond the noise of the
  machine (instruction counts: q07, q11, q14 on the snapshot and q14, q17 on
  Stream within 0.4 %, x05 on Stream up to 0.9 % more). The branch's build for
  these rounds and counts had not all guards of the third point above; the final
  one answered the whole kit rightly on all four layouts (instruction counts:
  q13, q17 and x09 on Stream within 0.4 %).
- Kit queries in turn with five text queries on Stream, one run each in a round:
  no query slower; q14 81 -> 18 ms, q17 58 -> 26, q18 227 -> 110. A part of that
  is the load of the machine; the likely rest is that the text queries push fewer
  lists of the others out of the list cache (not checked by itself).
- With the guards the review added (the cost of the object list, a top-k heap,
  texts that lie apart, long lists, few numbers), two rounds of base and branch
  in turn, five warm runs each, the better median of both; snapshot, Stream,
  Materialize, RocksDB in ms: `REGEX` over titles 363 -> 80, 1020 -> 124,
  356 -> 79, 449 -> 207; `CONTAINS(LCASE(..))` with `ORDER BY` title `LIMIT 10`
  329 -> 100, 982 -> 223, 329 -> 102, 452 -> 267; ten years and `CONTAINS` of
  the title 49 -> 40, 198 -> 112, 46 -> 39, 129 -> 117; `IN` with 3 numbers
  79 -> 31, 61 -> 55, 72 -> 30, 109 -> 73; `ORDER BY` votes `LIMIT 10` with
  `CONTAINS` of the title 33 -> 34, 69 -> 55, 33 -> 34, 72 -> 73. q02, q14 and
  q18 answered rightly on all four and were no slower.
- What these guards are for, on synthetic data (0.3 M subjects), warm, as a
  multiple of the base's time without them and with them: a small predicate
  and a text of one with 1.2 M triples, Stream 3.2 and 0.7; years sorted with
  `LIMIT 10` and a test of the title, snapshot 3.1 and 1.0, Stream 3.3 and 0.9;
  a predicate with one text in 45, Stream 1.2 to 1.5 and 0.3; `IN` over 2,000
  numbers in 2,000 graphs of 20 triples 6.1 and 1.1; `||` of three numbers,
  Stream 1.3 and 1.0.
- Shapes made to lose: a semi-join before the text that leaves no row (snapshot
  124 / 136 -> 103 / 93 ms, Stream 328 -> 286, Materialize 76 -> 80, RocksDB
  573 / 581 -> 594 / 552); a test of the subject beside the text test (snapshot
  243 -> 47).

## Requests/Not yet

- An `||` with a part that is not compiled (`STRLEN(?n) > 60 || ?v IN (...)`)
  is evaluated as a whole, with the pass over the list. Its compiled parts could
  be asked first.
- A variable that is bound after more than one look-up, or that sees fewer rows
  than its predicate has objects, is tested row by row. On Stream a row costs
  roughly 25 times as much as an object tested in order (from the times above),
  so a set would pay from far fewer rows there; that needs a price per store and
  an estimate of the rows that get there.
- `FILTER(!CONTAINS(...))` stays with the evaluator: its error is not false.
