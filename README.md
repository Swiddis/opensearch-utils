# ppl-hegel

Property tests that check PPL end to end against an executable type spec. For each generated
pipeline, the spec predicts the outcome class (200 with an exact schema, a 4xx, or a known 5xx).
The test runs the query on a live cluster and classifies what actually happened. Known bugs are
recorded in the registry and classified, never skipped, so the search space doesn't shrink as bugs pile up.

Context: [opensearch-project/sql#5754](https://github.com/opensearch-project/sql/issues/5754).
Design and findings: `~/notes/ppl-typing/`.

## Setup

The harness runs its own single node under `./node` (gitignored). The SQL plugin is built from
the `./sql` submodule, pinned to the commit under test.

```sh
git submodule update --init sql
./node.sh setup     # downloads the OpenSearch min distribution + job-scheduler snapshot (~12 s)
./node.sh plugin    # builds the SQL plugin from ./sql and installs it (a few minutes)
./node.sh start     # :9277; also stop | restart | status
```

To test another SQL commit, `git -C sql checkout <sha>`, then run `./node.sh plugin && ./node.sh start`.
`node/commit` records which commit is installed, and the tests stamp ledger rows with it.
Download URLs and versions are in `node.sh`; `node/versions` records what was fetched.

To point at a different cluster instead, set `PPL_URL` (credentials go in the URL, e.g.
`https://admin:admin@localhost:9200`) and `PPL_COMMIT=<plugin sha>`. The test creates and overwrites the index `ppl_hegel`.

## Running

```sh
# Fail-fast: stops at the first unregistered finding, shrinks it, prints a reproduce_failure blob.
HEGEL_TEST_CASES=3000 cargo test --test typing

# Survey: don't stop; write one JSON line per case (bucket, bug ids hit, finding, query).
PPL_SURVEY=~/workplace/ppl-hegel/survey.jsonl HEGEL_TEST_CASES=3000 cargo test --test typing

# Report: families, bugs, what needs attention, and survey findings grouped by shape.
PPL_SURVEY=~/workplace/ppl-hegel/survey.jsonl cargo run --bin report

# Coverage gaps: documented functions and commands that aren't in the registry, by doc page.
cargo run --bin report -- gaps
```

`known_bugs_reproduce` runs every bug's repro queries and appends an outcome to
`ledger/repros.jsonl` only when it differs from the last one recorded for that commit, bug and query (so reruns on the same build add nothing). That ledger is committed, and it's how the report knows the commit
where a bug was first seen and the commit where it was fixed. `HEGEL_SEED=<n>` makes a run
reproducible. 3000 cases take about 25 s.

## Outcome buckets

| Bucket | Meaning |
| --- | --- |
| `ok: typed` / `ok: rejected` | Engine agrees with the spec (schema matches, or the query was correctly rejected with a 4xx) |
| `known-bug: lenient` / `5xx` / `rejected` | Query relies on a registered bug and behaved as recorded (a 4xx on a known-5xx site also counts) |
| `GOOD-CASE FAILURE` | Query touches no registered bug, but the schema mismatched, it was wrongly rejected, or it 5xx'd |
| `BUGGY-CASE FAILURE` | Same, but the query also touches a registered bug |
| `BAD ERROR` | Spec says ill-typed, but the engine returned 200 or 5xx (should be 4xx) |
| `FLAKY` | A finding whose outcome class changed on an immediate replay (survey mode only) |
| `PLANNER HANG / timeout` | No answer within `PPL_TIMEOUT` (default 20 s). Planning isn't cancellable, so this is usually a Volcano loop |
| `NODE DOWN` | The connection was refused or reset: the node died (typically an OOM from a planner loop) |
| `planner-limit` | The error type is `ExceededException` or the text mentions `rule_call_limit`: the planner's rule-call limit stopped a loop |

The last three are always findings (a known server-error bug on the query still wins over a hang).
After a hang or crash the harness waits up to 14 s for the `sql-worker` threads to drain (three clean probes in a row), and
restarts its own node (`kill`, then `./node.sh start`; never a cluster given by `PPL_URL`) if the node
doesn't answer, its heap is over 85 % or a worker is still busy. It then reapplies settings and reloads
the fixture. In survey mode the query and the recovery action are appended to `<PPL_SURVEY>.hangs`.
A hang is not replayed. Don't put a looping query in a repro: the server keeps spinning on it.

`PPL_PLANNER_RULE_LIMIT=<n>` sets the transient `plugins.calcite.planner.rule_call_limit` and
`plugins.calcite.planner.rule_call_limit_enforcement` (`PPL_PLANNER_RULE_LIMIT_ENFORCEMENT`, default
`reject`; a reject is a 400 `ExceededException`) at fixture setup (and after a restart). Unset, nothing is sent. A plugin without the setting answers 400, which is
tolerated.

## Registry

```
registry/
  README.md              precise reference: signature format, value checks, bug records
  taxonomy.toml          kinds (severity of what the user sees) and families (root-cause classes)
  bugs/<id>.toml         one record per known deviation: family, kind, GH issues, triage, repros
  functions/<name>.toml  signatures, with value checks; a `bug` on a signature or check is a site
  aggregations/<name>.toml
```

See [`registry/README.md`](registry/README.md) for what every field means. In short: `args` and
`returns` are the type rules, `[[sig.check]]` says which *values* are valid and whether a bad one
gives a null for that row (`null-row`) or fails the query (`reject-4xx`), and `bug` points at a
record in `bugs/`.

### Workflow on a finding

1. Reduce the query by hand (`curl` it against `:9277`). Shrinking helps, but its output is still noisy.
2. If the spec is wrong, fix it: a misjudged return type goes in the signature; an outcome that depends on the *values* (a 4xx only for some inputs, or a null for bad ones) goes in a `[[sig.check]]`. See [`registry/README.md`](registry/README.md).
3. If the engine is wrong, find or create the bug record in `registry/bugs/` (one per mechanism, not per function). Point the affected signatures at it, add a `repro`, and rerun. The generator keeps exploring through those sites.
4. File it upstream and add the number to `gh`.
5. When `known_bugs_reproduce` fails or the report says "changed", the bug was probably fixed. Update or delete the record. Its history stays in the ledger.

A known-5xx site that doesn't crash inside a larger pipeline was usually pruned or constant-folded away. That's why fixes are detected through repros, not survey results.

### Growing the spec around a hot topic

To bring an area into the spec (e.g. "array fields"):

1. Run `cargo run --bin report -- gaps` to see what the docs describe that the registry doesn't (array functions are `collection.md`; mv* commands are under `cmd/`).
2. Add signature files for those functions, and spec rules plus generator arms for the commands.
3. Add a family to `taxonomy.toml` if the area's failures don't fit an existing one.
4. Run a survey, then use the report to see which new sites and findings appear.

## Layout

Terms are defined in `GLOSSARY.md`.

- `src/ty.rs`: column types, argument classes, value sets and value predicates.
- `src/registry.rs`: registry records (closed name sets are enums), loading and cross-validation, code sites.
- `src/ppl.rs`: the query AST (`Query`, `Cmd`, `Expr`) and rendering to PPL text.
- `src/spec.rs`: the typing judgment (`step` = per-command schema transfer) and `predict`. Never sees the engine.
- `src/outcome.rs`: observations, buckets, and `Prediction::classify`.
- `src/fixture.rs`: the fixture index's mappings and documents, and its source schema.
- `src/client.rs`: engine I/O (create an index, run a query).
- `src/records.rs`: the repro ledger and survey records, plugin-commit lookup.
- `src/bin/report.rs`: the markdown report and the `gaps` subcommand.
- `tests/typing.rs`: the generator (biased toward well-typed; the spec judges independently) and both tests.
- `node.sh`, `sql/` (submodule), `node/` (gitignored): the harness's own cluster.
- `ledger/repros.jsonl`: repro outcomes per plugin commit.

Generator: 60 % of queries follow a shape from `SHAPES` in `tests/typing.rs` (stacked stats, `fields | head`
and `sort | head` interleavings, sort on computed columns, filters mixing pushable and function
predicates, dedup, top/rare, rename, `fields -`), aimed at the Volcano pushdown rules; the rest are random
command sequences. Sites that depend on two commands (`head` after `head`, `rename` after `dedup`) are
checked in `predict`, not `step`.

Adding a command: add a `Cmd` variant, its rendering (`ppl.rs`), its `step` rule and its name in `COMMANDS` (`spec.rs`), plus a generator arm in `command()`. A rule that hits a bug gets a `CodeSite` variant (`registry.rs`).
Adding a field type: extend `Ty` and `fixture::FIELDS`.
