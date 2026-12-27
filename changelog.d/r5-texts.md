# r5-texts — FILTERs on texts in Stream mode

## Changelog

- **Faster FILTERs on texts in Stream mode** (`CONTAINS`, `STRSTARTS`,
  `STRENDS`, `REGEX`, `IN` and comparisons with constants, on one variable).
  Two changes, neither of which needs the same query again:
  - the terms of up to 1,024 solutions are asked of the dictionary together
    instead of one after the other (`src/query/term_batch.rs`,
    `DiskTermSource::visit_texts`): look-ups in the string cache are grouped,
    and what is not cached is read in the order of the pages;
  - the dictionary remembers eight bytes of each text that such a FILTER has
    read (`src/dict/text_marks.rs`): which pairs of letters are in it. For most
    texts that do not hold a constant this is the answer, without the string,
    **whatever constant, function or predicate** the texts were read for. A
    pass over all texts of a predicate notes them from the second time on; one
    that happens once costs what it did. Texts of more than some hundred bytes
    are read as before: they hold most pairs.
- `!CONTAINS(…)`, `!STRSTARTS(…)`, `!STRENDS(…)` and `!REGEX(…)` are tested on
  the dictionary's string like the functions themselves (every layout); they were
  evaluated as expressions, with a term built for each solution. `<`, `<=`, `>`
  and `>=` with a string constant no longer copy the string.
- Trade-offs:
  - the marks take an eighth of the room for strings in `dict_cache_mb` (8 of
    64 MiB by default); the total is as before;
  - strings that a mark rules out are not cached any more, unless the mark took
    the place of another text's. A later query that needs them all for something
    else reads them from their pages, once;
  - the second pass over all texts of a predicate notes the marks and takes a
    fifth to two fifths longer; from the third on it is faster. Passes over
    predicates that have no room in the table together take the marks from each
    other: one that finds its own gone tries again after 2, 4, … 16 passes, and
    is as before in between.
- The order of solutions does not change, with `ORDER BY` or without.
- API: `DiskTermSource` has two new methods with defaults, `visit_texts` and
  `text_marks`; `gstore::dict` exports `TextMarks` and `TextSieve`; `EvalStats`
  has `batched_checks` and `texts_spared`.
- Tests: `tests/dt_term_batches.rs` (random queries and data with a fixed seed,
  against the path without the rules and a database in memory, in and after a
  transaction, with ids that are used again; work counters), and unit tests of
  the marks and who takes them from whom, the grouped look-ups and what is read
  off a pattern.

## GAP_PLAN status line

none

## Docs notes

- `docs/DEPLOY.md`, "Memory a database keeps for its queries", the row
  "Dictionary strings and ids": "80 MiB, an eighth of the part for strings
  (8 MiB) as marks of texts read by FILTERs; no marks where that eighth is less
  than 512 KiB". Setting and total are unchanged; "Dropped by": "use of other
  terms; freeing a term" holds for the marks too.
- `README.md`, the row `dict_cache_mb`: "four fifths id → term" now includes the
  marks (an eighth of them).
- `docs/STORAGE_BACKEND.md`, `dict_cache_mb`: the same; the contract of
  `DiskTermSource`: `visit_texts` may leave out a text that the sieve is not for,
  hands strings out in any order, and returns of how many ids it was told so
  without their strings.
- `docs/DESIGN.md` §10, pushed FILTERs: out of core, the materializing pipeline
  tests one conjunct after the other on a batch of rows. A conjunct with a `!` of
  a text function is compiled, but never makes the evaluator test all objects of a
  predicate first: most texts pass it.

## Measured numbers

Base 56131e3 against this branch; four vCPUs shared with other jobs. Wall and
processor times of short queries swing by a factor of two with the load, both ways;
instructions do not. The IMDb kit (not in this repository), result cache off,
Stream mode unless said otherwise. Every answer was the same.

With the final code. The kit in turn, a new server for each block, 6 blocks of 12
rounds, base and branch interleaved, at a load of about 20 (so all times are half as
long again as on an idle machine):

| What | Base | Branch |
|---|---|---|
| q18, median of the blocks' medians (range of the blocks) | 66.5 (66–68) ms | 31.5 (31–34) ms |
| all 38 kit queries, sum of these medians | 278 ms | 235 ms |
| all 38 kit queries, sum of the minima | 210 ms | 179 ms |
| resident memory of the server after 7 rounds (2 runs) | 163–167 MiB | 160–178 MiB |
| resident memory after the kit, each query 6 times (2 runs) | 147–155 MiB | 151 MiB |

| Instructions of a settled run, in process | Base | Branch |
|---|---|---|
| q18 | 191 M | 137 M |
| q05, q06, q07, q08, q14, q17 | | −1.2 to +0.2 % |

Two pairs of rotations that were not interleaved did not show the gain in the sum
(medians of the rounds from the third on: 165 → 161 and 247 → 275 ms); q07 was slower
there. Interleaved it takes 94 → 91 ms, with the same reads. q18 gained in each of
them.

Queries in turn that take the marks from each other, in process, processor time,
medians of 3 × 14 rounds, base and branch alternately, at that load:

| In turn | Base | Branch |
|---|---|---|
| q18 alone: first / second / settled | 276 / 75 / 40 ms | 254 / 72 / 19 ms |
| q18, after a pass over the texts of a larger predicate | 274 / 69 / 40 ms | 243 / **113** / 29 ms |
| that pass | 367 / 322 / 318 ms | 374 / **401** / 292 ms |
| q18, after a text FILTER on as many IRIs | 290 / 71 / 42 ms | 261 / 60 / 20 ms |
| that FILTER | 83 / 33 / 31 ms | 92 / 32 / 29 ms |

Two passes in turn, over about a million and some million texts, on the server (mean
of 37 rounds): 151 + 422 → 113 + 428 ms.

The rest was measured before the last changes to who keeps the marks, which leave a
query alone on its database as it was except for long texts.

Of twelve kit queries the settled instructions are the same within about 1 % on the
snapshot layout, in Materialize mode and on RocksDB (x01: 2 and 6 % fewer on two of
them). First runs in Stream mode, instructions: q18 834 → 788 M; q05, q06, q08, q14
and q17 between −0.4 and +1.7 %.

By shape, in process, settled minimum of 3 × 7 runs (first run in brackets):

| Shape | Base | Branch |
|---|---|---|
| `CONTAINS` on some ten thousand rows of a year range | 45 (47) ms | 22 (33) ms |
| the same with `LCASE` | 48 (52) ms | 25 (50) ms |
| the same with a `REGEX` | 46 (51) ms | 21 (28) ms |
| the same with one letter: no use of the marks | 46 (60) ms | 31 (37) ms |
| `COUNT`, `CONTAINS` on all of about a million texts | 145 (178) ms | 23 (178) ms |
| `STRSTARTS` on all of them, texts read before | 131 (136) ms | 8 (18) ms |
| `STRENDS` on some million texts, more than there are marks | 469 (560) ms | 367 (608) ms |
| `!CONTAINS` with a year range | 121 (147) ms | 47 (79) ms |
| a range of strings | 57 (**62**) ms | 38 (**135**) ms |

- The last line's first run is slower because the queries before it no longer
  left the strings in the cache.
- Passes over all texts of a predicate in a new process, runs 1 / 2 / 3, medians
  of five: about a million texts 335 / 296 / 299 → 315 / 357 / 224 ms; some million
  566 / 465 / 453 → 579 / 656 / 401 ms. The second run notes the marks. In sum
  the branch is ahead from the third run on, and from about the sixth.
- With the final code, instructions of 12 runs in a new process (synthetic, 200,000
  titles and 50,000 texts of some 400 bytes): a constant that all texts hold, a pass
  over them +5 %, of which a good part is the second run, a top-k query +2 %, the
  streaming executor +2 %; the long texts −2 %, on rows and in a pass; a constant that
  no title holds, a pass −71 %. (Without the rule that a reader stops asking for marks
  that tell nothing, and that a pass does not ask twice, the streaming executor and the
  top-k query had +5 % and +8 %.)
- A term freed before each query (synthetic, 200,000 titles): on rows 183 → 146
  ms, passes 54 → 56 ms.
- Texts per entry of the table of marks: with 2.4 they still save a quarter, with
  7 nothing, with 19 they cost a quarter. They are used for passes up to 3.

## Requests/Not yet

- The streaming executor (`LIMIT`, `ASK`, `EXISTS`) tests one row at a time and
  only asks for the mark of each; batches there would read ahead of a reader that
  may stop.
- The first run of a query like q18 is mostly the listing of candidates and the
  look-ups of the pairs, not the texts.
- Sets of start years are read and sorted from several lists: a few milliseconds
  of q18, in `value_sets` / `candidates`.
