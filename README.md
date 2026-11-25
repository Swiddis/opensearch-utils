# ppl-hegel

Property tests that check PPL end to end against an executable type spec. For each generated
pipeline, the spec predicts the outcome class (200 with an exact schema, a 4xx, or a known 5xx).
The test runs the query on a live cluster and classifies what actually happened. Known bugs are
recorded in the registry and classified, never skipped, so the search space doesn't shrink as bugs pile up.

Context: [opensearch-project/sql#5754](https://github.com/opensearch-project/sql/issues/5754).

## Running

You need a running OpenSearch with the SQL plugin. The test creates (and overwrites) the index `ppl_hegel`.

```sh
# Cluster URL; credentials go in the URL. Defaults to http://localhost:9200.
export PPL_URL=https://admin:admin@localhost:9200

# Fail-fast: stops at the first unregistered finding, shrinks it, prints a reproduce_failure blob.
HEGEL_TEST_CASES=3000 cargo test --test typing

# Survey: don't stop; append every finding to a file and print outcome-bucket stats.
PPL_SURVEY=survey.txt HEGEL_TEST_CASES=3000 HEGEL_STATISTICS=1 cargo test --test typing -- --nocapture

# Check that every registered bug still reproduces (fails when a bug has been fixed).
cargo test --test typing known_bugs_reproduce
```

`HEGEL_SEED=<n>` makes a run reproducible. 3000 cases take about 30 s.

## Outcome buckets

| Bucket | Meaning |
| --- | --- |
| `ok: typed` / `ok: rejected` | Engine agrees with the spec (schema matches, or the query was correctly rejected with a 4xx) |
| `known-bug: lenient` / `5xx` / `rejected` | Query relies on a registered bug and behaved as recorded (a 4xx on a known-5xx signature also counts) |
| `GOOD-CASE FAILURE` | Query uses only good signatures, but the schema mismatched, it was wrongly rejected, or it 5xx'd |
| `BUGGY-CASE FAILURE` | Same, but the query also touches a registered bug |
| `BAD ERROR` | Spec says ill-typed, but the engine returned 200 or 5xx (should be 4xx) |

## Registry

One file per function: `registry/functions/<name>.toml` and `registry/aggregations/<name>.toml`.
Signatures are tried in order, and the first one that matches wins.

```toml
template = "({0} + {1})"         # optional; default renders name({0}, {1}, ...)

[[sig]]
args = ["integral", "integral"]  # concrete type, or integral | numeric | any
returns = "bigint"               # concrete type, or arg0
may_fail = true                  # a data-dependent runtime 4xx is fine (e.g. overflow)

[[sig]]
args = ["numeric", "string"]
returns = "double"
bug = "lenient"                  # engine accepts this; spec says it should be a 4xx
# bug = "5xx"                    # or: engine 500s on this today
note = "implicit string->double coercion"
repro = "source=ppl_hegel | eval x = (i + k) | fields x"   # checked by known_bugs_reproduce
```

Types: `int bigint double string boolean timestamp`. These are the wire names used in the `_plugins/_ppl` response schema.

### Workflow on a finding

1. Take the query from the failure and reduce it by hand (`curl` it). Shrinking helps, but the results are still noisy.
2. If the spec is wrong (you misjudged a return type), fix the signature.
3. If the engine is wrong, add a `bug` signature with a `note` (ideally an issue number) and a `repro`, then rerun. The generator keeps exploring through that cell instead of avoiding it.
4. When `known_bugs_reproduce` fails, a bug was fixed. Drop the `bug` tag, or delete the signature if the fix makes it a 4xx.

A known-5xx signature that doesn't crash inside a larger pipeline is usually pruned or
constant-folded. That's why fixes are detected only through `repro`.

## Layout

- `src/lib.rs`: types, registry loading, pipeline AST and rendering, and the typing judgment (`step` = per-command schema transfer).
- `src/ppl.rs`: fixture index (mapping and docs) and the HTTP client.
- `tests/typing.rs`: the generator (biased toward well-typed; the spec judges independently), the classifier, and both tests.

Adding a command: add a `Cmd` variant, its rendering, and its `step` rule in `lib.rs`, plus a generator arm in `command()`.
Adding a field type: extend `Ty` and `ppl::FIELDS`.
