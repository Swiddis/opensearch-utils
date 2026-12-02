# Glossary

Domain terms used in code, registry files and reports. Code names are in `backticks`.

## Spec side (never talks to the engine)

**Spec**: the executable model of how PPL should type a query. Given a query and a source schema, it produces a prediction. It lives in `spec.rs` and reads the registry.

**Registry**: the spec's data under `registry/`: function and aggregation signatures, bugs and the taxonomy (`Registry`, `registry.rs`). It is loaded once and validated at load time.

**Query**: a PPL query as an AST, consisting of a source index and a list of commands (`ppl::Query`). It renders to PPL text.

**Value set** (refinement): the exact non-null values a column may hold (`Vals::Exact`), or unknown (`Vals::Top`). Value sets never affect typing; they only feed checks.

**Check**: a value requirement on one argument of a signature (`[[sig.check]]`), plus what should happen when it fails. Its predicate is evaluated three-valued (`Tri`).

**Rejection**: why the spec predicts a 4xx: ill-typed, unknown name, or a `reject-4xx` check that definitely fails (`Rejection`).

**Prediction**: the spec's output for one query: the output schema or a rejection, plus the bugs whose sites the query hits (`Prediction`). Built by `predict` and consumed by `classify`.

## Bugs

**Bug**: one known engine deviation, one file per bug in `registry/bugs/`. It has a kind, a family, repros and GH links.

**Kind**: what a bug looks like from outside: `lenient`, `server-error`, `wrong-rejection`, `wrong-type`, `wrong-result`, `bad-error`, `nondeterministic` (`Kind`). The kind decides how the bug changes classification.

**Family**: a root cause shared by several bugs, such as F3 coercion. Families are open-ended and keyed by string in `taxonomy.toml`.

**Site**: a place in the spec that points at a bug. A site is a signature (`sig.bug`), a check (`check.bug`) or a **code site**, which is a command rule in `spec.rs` (`CodeSite`). A query that reaches a site "hits" that bug.

**Repro**: a fixed query recorded with a bug, together with the outcome class (`OutcomeClass`: 200/4xx/5xx) the bug shows today.

## Engine side

**Fixture**: the fixed index the queries run against: field mappings plus documents (`fixture.rs`). Its source schema, including value sets, is derived from the documents.

**Client**: does the I/O against the engine and nothing else: it loads an index and runs a query (`client.rs`).

**Observation**: what one engine run returned: either 200 with a schema, or an error status (`Obs`).

## Judging

**Bucket**: the classification of one observation against a prediction (`Bucket`). A bucket is either *consistent* (the result is expected, possibly because of a known bug) or a *finding* (something the spec doesn't explain).

**Finding**: an inconsistent bucket, such as a good-case failure, a buggy-case failure or a bad error. It is a candidate new bug.

**Outcome**: the buckets of all observations of one query, with counts (`Outcome`).

**Flaky**: an outcome with more than one distinct bucket. Flakiness is derived from the outcome, not classified directly.

## Runs

**Ledger**: the committed history of repro outcomes per plugin commit (`ledger/repros.jsonl`, `Ledger`). A row is appended only when a repro's outcome changes.

**Survey**: an uncommitted JSONL record of a property-test run, one `SurveyRecord` per generated query. `report` aggregates it.
