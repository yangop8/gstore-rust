# r3-values — a FILTER's values cut the plan before it runs; candidate scans that do not pay per triple

## Changelog

- **A FILTER that compares a variable with constants is much faster when few
  values pass.** `?m :year ?y . ?m :title ?t FILTER(?y = 1975)` read every
  `:year` to find the few that pass. Now the values are found first: the ids
  of the terms that an equality, an `IN`, a `sameTerm` or an `||` of them
  admits, or the predicate's distinct objects (a few hundred years) on which
  the variable's conjuncts hold, each tested once. From these the store's
  lists lead to the subjects, over several patterns if need be, and the plan
  starts with those rows only (new module `query::value_sets`). It works for
  every layout, with uncommitted data of a transaction, in named graphs, and
  in both executors.
- **Rows and their order are the same**, with or without `ORDER BY`: the plan
  is chosen as before, and only its candidate sets get smaller.
- Finding the values is bounded by what it can save. The sets of one basic
  graph pattern cost at most half of the scans its plan starts with; a plan
  that starts with few rows, or a small graph, is left alone; subjects of a
  value are counted with a limit before they are read, so a value that most
  subjects have costs next to nothing; and a range that keeps a good share of
  the rows (more than about a seventh of the pattern the plan starts with) is
  not used. For readers that may stop early (`LIMIT` without `ORDER BY`,
  `ASK`, `EXISTS`) all sets of a query together share one small bound, and a
  FILTER whose sets did not help is not tried again in the query.
- Over shards (`ShardedStore`, a cluster) only an equality with one value is
  used, at the end of a pattern the plan starts with: counts and value lists
  would ask every shard.
- **Scans with candidate sets do not search the set for each triple.** A list
  in the order of the restricted end is merged with the set and left at its
  last member; the members of a set that a pattern with a constant end has cut
  already are handed out without a lookup each. The candidates of a predicate
  are looked up one by one up to a 64th of its triples when everything is read,
  and up to an eighth, as before, when the reader may stop early.
- These scans poll the cancel flag for each 1,024 triples looked at; before,
  a long run without a match in it was not interrupted.
- A read error on a page that such a query no longer reads no longer fails
  it, as with any faster access path.
- **Limit of comparisons by id.** An equality finds its constant by the
  dictionary key of the term. A literal that an embedding program interned
  through `Dictionary::intern_literal` in a spelling other than
  `Term::dict_key`'s has another id, and is not found by it. The compiled
  FILTER checks had this limit already; value sets rely on it from the first
  row on. The loaders, SPARQL Update and the API that takes terms all write
  the canonical key.
- The list of a predicate's distinct objects (`TripleSource::objs_by_p`) is
  cheaper: the in-memory store remembers it for predicates with few objects for
  their triples until the predicate changes (at most 16 MiB per store, and
  never more than a part of the store's own size), and the on-disk store
  searches from object to object instead of reading the whole predicate.
- API, additions only: provided methods `TripleSource::count_s_by_po_within`,
  `count_o_by_sp_within` and `objs_by_p_within` (a store that cannot answer
  within a bound says `None`); `DiskStore::try_count_s_by_po_within` and
  `try_count_o_by_sp_within`; `EvalStats` fields `scanned` (triples and
  candidates the scans looked at), `value_sets` (basic graph patterns whose
  start was cut) and `value_set_work` (what the sets cost, in list entries); the
  hidden test hook `ValueSets` / `value_sets_on_this_thread`.
- New tests: `tests/dt_value_sets.rs` (random data and queries, value sets
  off, on and forced, both executors, every layout, inside a transaction and
  after a rollback, named graphs), `tests/dt_value_sets_work.rs` (work
  counters: what the sets save and what they may cost),
  `query::engine::candidate_scan_tests`.

## GAP_PLAN status line

none

## Docs notes

- `docs/DESIGN.md` §10 (query evaluation): value sets between planning and
  execution, next to the sets of `sip`; the "caller may stop early" flag
  (`Evaluator::wanting`), which any cost bound of a scan can read.
- Where the docs tell implementors of `TripleSource` about the contract: the
  "Bounded reads" section of the trait's docs.
- `docs/REFACTOR_BACKLOG.md`, note on x06 and q18 (a filter that steers the
  join order): answered by restricting the plan, not by changing it.

## Measured numbers

IMDb kit, `gserver` release builds of base and branch by the same compiler
(1.89, `rocksdb`), query cache off, base and branch servers alternating three
times in one session, nine warm runs each. Other jobs kept the 4-vCPU machine
loaded (load average 8 to 10). First run / warm median in ms, base → branch;
every answer equal to the kit's, all bodies equal byte for byte.

| query | memory (snapshot) | on disk, Stream | on disk, Materialize | RocksDB |
|---|---|---|---|---|
| x06 | 124 / 86 → 0.5 / 0.10 | 423 / 235 → 160 / 6.6 | 140 / 94 → 19 / 14 | 699 / 380 → 0.5 / 0.10 |
| q06 | 35 / 35 → 14 / 3.4 | 155 / 90 → 72 / 13 | 48 / 48 → 17 / 12 | 229 / 132 → 36 / 16 |
| q17 | 43 / 45 → 17 / 14 | 142 / 109 → 83 / 46 | 81 / 81 → 51 / 51 | 151 / 152 → 69 / 38 |
| q18 | 1780 / 78 → 1673 / 25 | 245 / 203 → 169 / 151 | 1769 / 96 → 1747 / 38 | 1942 / 225 → 1991 / 121 |
| q08 | 37 / 35 → 3.8 / 2.9 | 126 / 75 → 34 / 8.6 | 55 / 53 → 12 / 11 | 86 / 81 → 47 / 41 |

- Instructions of one warm request (callgrind, millions), base → branch.
  Snapshot: x06 441 → 0.16, q06 155 → 6.7, q17 189 → 59, q18 359 → 69, q08
  340 → 21. Stream: x06 2211 → 31, q06 602 → 52, q17 707 → 223, q18 1182 →
  845, q08 534 → 64.
- All 38 kit queries on the four layouts, three alternating rounds: q14 and
  x07 gain on some layouts (q14 on Stream 29 → 19 ms, x07 on RocksDB 387 →
  218), the others show no change outside the noise. For those whose single
  medians differed most (q11, a02, a04, x01, x02, x05, x09, q07, q20)
  the instruction counts of base and branch are equal within 2%, or lower on
  the branch.
- Synthetic worst cases: one million subjects, 5.3 million triples; a type
  that 98% of the subjects have, a flag of two values, a value held by 90%, 120
  values spread evenly, a unique string; joins of these, counted to the end
  or with a `LIMIT`; also an `IN` over values that every row of the start has,
  so that the sets cannot save anything. Instructions on Stream, base →
  branch, millions: equality that keeps 1 row in 120 551 → 182; range that
  keeps 1 in 10 1012 → 659, 1 in 3 1579 → 1455, nearly all 2676 → 2515; the
  useless `IN` 1562 → 1400; the flag 1964 → 1782; the 98% type 2635 → 2465, and
  with a start of 5,000 rows and `LIMIT 10` 62.1 → 62.7; a wide range with
  `LIMIT 10` 22.1 → 22.6. Snapshot: 1 in 120 275 → 17, 1 in 10 410 → 220, 1 in 3
  634 → 642, nearly all 1344 → 1326, the useless `IN` 457 → 449, the flag 818 →
  761. The largest increases of any shape on these two layouts: the wide
  range with `LIMIT 10`, 0.5 million (2%) on Stream and 0.08 million on the
  snapshot (0.20 → 0.28), not visible on the clock, and 1.3% for 1 in 3 on the
  snapshot. On the clock (three alternating rounds) no shape is slower on any
  of the three layouts beyond the noise.
- Synthetic, 3,000 named graphs of 15 triples under one dictionary,
  `GRAPH ?g { … FILTER }`: up to 2% more instructions than the base.
- `EXISTS` with a FILTER over the synthetic data, about 1,500 probes on
  Stream: 2.7 to 3.2 s on both, no difference outside the noise.

## Requests/Not yet

- An out-of-core VS-tree seed that a value set makes useless is still listed
  (most of what x06 and q06 cost on Stream and Materialize now), and q18 on
  Stream still looks up one title per year row that passes: both are the next
  wave's.
- An `EXISTS` with an equality that is asked for each outer row uses value sets
  only until the query's bound for early readers is spent (a few hundred
  probes); the rest run as before.
- The costs are the same for all stores. A lookup in memory is cheaper than
  they say, so there the sets' gain is smaller near the limits (never a loss
  in the shapes measured); a store-specific lookup cost would sharpen it.
