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

`known_bugs_reproduce` runs every bug's repro queries and appends the outcomes to
`ledger/repros.jsonl`. That ledger is committed, and it's how the report knows the commit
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

## Registry

```
registry/
  taxonomy.toml          kinds (severity of what the user sees) and families (root-cause classes)
  bugs/<id>.toml         one record per known deviation: family, kind, GH issues, triage, repros
  functions/<name>.toml  signatures; a signature with `bug = "<id>"` is a site of that bug
  aggregations/<name>.toml
```

A bug record:

```toml
title  = "String operands implicitly coerced to DOUBLE in numeric functions and aggregations"
family = "coercion"         # key into [families] in taxonomy.toml
kind   = "lenient"          # key into [kinds]: wrong-result | nondeterministic | server-error | wrong-type | bad-error | lenient
gh     = []                 # GH issue numbers; empty = not filed yet (the report lists these)
triage = "needs-decision"   # or "confirmed" (default)
notes  = "..."

[[repro]]
query  = "source=ppl_hegel | eval x = (i + k) | fields x"
expect = "200"              # outcome class today; defaults to 200 for lenient, 5xx otherwise
```

A site, one per signature:

```toml
template = "({0} + {1})"         # optional; default renders name({0}, {1}, ...)

[[sig]]
args = ["numeric", "string"]     # concrete type, or integral | numeric | any; first match wins
returns = "double"               # concrete type, or arg0
may_fail = true                  # a data-dependent runtime 4xx is fine (overflow, bad strings)
bug = "implicit-string-to-double"
```

- Only `lenient` and `server-error` bugs can have sites, because those are the kinds the classifier can model. Other kinds are repro-only for now.
- Some sites need spec logic rather than a signature (e.g. "global stats followed by stats of zero-arg aggs"). Those live in `step()` in `src/lib.rs` and are listed in `CODE_SITES`, so the report counts them too.
- The registry is validated on load: unknown families, kinds or bug ids, or a site pointing at a kind that can't be modeled, all panic with the offending file.

Types: `int bigint double string boolean timestamp`, the wire names in the `_plugins/_ppl` response schema.

### Workflow on a finding

1. Reduce the query by hand (`curl` it against `:9277`). Shrinking helps, but its output is still noisy.
2. If the spec is wrong (a misjudged return type), fix the signature.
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

- `src/lib.rs`: types, registry loading and validation, pipeline AST and rendering, and the typing judgment (`step` = per-command schema transfer, plus the code sites).
- `src/ppl.rs`: fixture index, HTTP client, plugin-commit lookup.
- `src/bin/report.rs`: the markdown report and the `gaps` subcommand.
- `tests/typing.rs`: the generator (biased toward well-typed; the spec judges independently), the classifier, and both tests.
- `node.sh`, `sql/` (submodule), `node/` (gitignored): the harness's own cluster.
- `ledger/repros.jsonl`: repro outcomes per plugin commit.

Adding a command: add a `Cmd` variant, its rendering, its `step` rule and its name in `COMMANDS` (all in `lib.rs`), plus a generator arm in `command()`.
Adding a field type: extend `Ty` and `ppl::FIELDS`.
