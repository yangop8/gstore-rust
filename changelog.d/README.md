# changelog.d — change fragments

**Status: folded.** The fragments of the fourth round, for Stream mode — one per
package (`r5-early.md`, `r5-first.md`, `r5-sets.md`, `r5-texts.md`) and one of its
last review (`r5-rev-filters.md`) — were folded after its last integration and
removed:

- `CHANGELOG.md`: the "Stream mode, fourth round" section at the top of
  "Unreleased";
- `docs/BENCHMARKS.md` §10.4: the method and the kit's queries before and after;
- `docs/DEPLOY.md`: "Memory a database keeps for its queries";
- `docs/STORAGE_BACKEND.md` and `docs/DESIGN.md` §10: the contracts of
  `TripleSource` and the store's walks, look-ups and kept lists;
- `docs/REFACTOR_BACKLOG.md`: part M — what the round left open — and the
  entries of part L it settled.

Before that, the fragments of performance round 3 — one per package
of its waves 1 to 3 (`r3-agg1.md`, `r3-heap.md`, `r3-load.md`, `r3-open.md`,
`r3-pass.md`, `r3-scan.md`, `r3-star.md`, `r3-values.md`, `r3-write.md`) and
of wave 4 (`r4-bg.md`, `r4-groups.md`, `r4-join.md`, `r4-lists.md`,
`r4-order.md`, `r4-substr.md`, `r4-text.md`, `r4-whole.md`) — were folded
after its last integration and removed. Later packages replaced rules that earlier
fragments describe (what the list cache keeps and what a list costs, for
example); the documents describe the code as it ended up, the fragments in
the git history the steps.

- `CHANGELOG.md`: the "Performance round 3" section at the top of
  "Unreleased" (what a user notices first, changes by topic, order of
  solutions, API, accepted trade-offs, tests);
- `docs/BENCHMARKS.md` §10.3: the method, the kit's queries on every layout
  and the packages' measurements outside the kit;
- `docs/DEPLOY.md`: "Memory a database keeps for its queries", "Opening a
  large database", the damaged-page error and the upgrade note;
- `docs/DESIGN.md` §3, §4 and §10, and `docs/STORAGE_BACKEND.md` (the
  contract of `TripleSource`, the kept lists, early scans, opens, B+ tree
  writes): the notes addressed to them;
- `docs/REFACTOR_BACKLOG.md`: part L — what the round left open — and the
  entries of parts I, J and K it settled;
- `README.md`: a summary and pointers.

Before that, the allocator stall fix (K.9) wrote its section of
`CHANGELOG.md` directly, without fragments. The IMDb benchmark follow-up's
fragments — one per package of its query-performance campaign
(`perf-server-cli.md`, `perf-vs-seed.md`, `perf-agg.md`,
`perf-stream-scan.md`, `perf-layout-scan.md`, `perf-sip-join.md`,
`perf-filter-plan.md`) — were folded by its integration and removed:

- `CHANGELOG.md`: the "Query performance (IMDb benchmark follow-up)"
  section at the top of "Unreleased" (behaviour changes with every order
  change and its conditions, API and compatibility, measured numbers,
  accepted trade-offs, tests);
- `README.md`, `docs/DEPLOY.md` (server and CLI behaviour, upgrade notes),
  `docs/DESIGN.md` §10, `docs/CPP_PARITY.md` and
  `docs/STORAGE_BACKEND.md`: the notes addressed to them;
- `docs/REFACTOR_BACKLOG.md`: part K — what the packages and the
  integration deferred.
- `docs/BENCHMARKS.md` §10: the integrated tree measured against the IMDb
  kit's baseline (every query on every layout).

Before that, the review-fix campaign's fragments — one per work
package of its five rounds (37 packages) plus each round's integration
record (`r1-integration.md` … `r5-integration.md`), 42 in all — were folded
by the campaign's closing step and removed:

- `CHANGELOG.md`: the "Review-fix campaign (after Phase 6)" section at the
  top of "Unreleased" (upgrade notes, behaviour changes, fixes, new tests
  and tools, measured numbers), and the corrections the fragments asked for
  in the Phase 6, Phase 5 and Phase 3 sections and the CI notes;
- `docs/DEPLOY.md`: the "Secure defaults and upstream-compat switches"
  section (one table row per compat switch: key, secure default, upstream
  value, risk, whether `scripts/conformance.sh` enables it; the limits),
  the new "Operations" and "Upgrade notes" sections, and the deployment
  notes of the other sections;
- `README.md`: the user-facing notes, including the new "SPARQL semantics
  and known deviations", "HTTP behaviour and secure defaults" and
  "Upgrading from an earlier version" sections;
- `docs/STORAGE_BACKEND.md`: the "Review-fix campaign" section (commit
  protocol, crash recovery, the format registry's "no format change"
  table) and the in-place corrections;
- `docs/GAP_PLAN.md`: the campaign's status lines (§10) and the updated
  status paragraphs and rows;
- `docs/REFACTOR_BACKLOG.md`: part J — the plan's deferred ids and every
  partial or deferred id and remaining refactor the fragments reported,
  each with its review ids and reason, and the refuted findings;
- `docs/CPP_PARITY.md`, `docs/DESIGN.md` §11 and `docs/PFN.md`: the notes
  addressed to them.

Before that, the Phase 6 fragments — one per work package of Rounds 1–4
plus their merge and review records, and the CI toolchain-pin note — were
folded by the closing package (R4-CLOSURE) into `CHANGELOG.md` (the
"Phase 6" section of "Unreleased", and its "CI notes"), `README.md`,
`docs/BENCHMARKS.md`, `docs/GAP_PLAN.md` §9 and the other `docs/*.md`, and
removed. The full text of every set of fragments stays in the git history
of this directory. The directory is empty until work runs in parallel
again; the convention below is kept for that.

Phase 6 work packages (docs/PHASE6_PLAN.md) ran in parallel worktrees, so
none of them edited the shared documents (`README.md`, `CHANGELOG.md`,
`docs/*.md`). Each package instead wrote **one fragment**,
`changelog.d/<phase>-<ID>.md` (for example `phase6-R1-BENCH.md`), and the
closing package folded every fragment into those documents and removed the
fragments. The review-fix campaign's packages did the same, naming each
fragment after the package key (`changelog.d/r1-http-surface.md`); a round's
integration wrote `changelog.d/r<N>-integration.md`. The IMDb follow-up's
packages wrote `changelog.d/perf-<key>.md`, those of performance round 3
`changelog.d/r3-<key>.md` and, in its fourth wave, `changelog.d/r4-<key>.md`,
and those of the round after it `changelog.d/r5-<key>.md`
(rounds 3 to 5 of the review-fix campaign had used the same prefixes; the
git history tells them apart by date).

A fragment has exactly these sections, in this order (contract C10):

```markdown
# <ID> — <one-line title>

## Changelog
Bullets in CHANGELOG.md's style, for its "Unreleased" section: what changed
for users and developers, behaviour changes first, new files and tools after.

## GAP_PLAN status line
One line for the phase's row of docs/GAP_PLAN.md §8 / §9 (or "none").

## Docs notes
What README.md / docs/*.md must say once this lands: new commands, options,
configuration keys, formats, caveats — with the target file for each.

## Measured numbers
The benchmark figures behind the package's acceptance items: commands,
machine state (say so when other jobs were running), base vs branch measured
in the same session, and which items were left to a later, quiet
measurement.

## Requests/Not yet
Changes the package needed outside its file ownership (for the integrator or
a later round), and what it did not finish, with the reason.
```

Write fragments in English, keep them factual, and give numbers with their
units and the command that produced them.
