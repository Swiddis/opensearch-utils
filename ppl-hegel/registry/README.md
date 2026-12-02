# Registry reference

The registry is the spec's data: what each function accepts and returns, what it does with bad
values, and which known bugs the engine shows where. `src/registry.rs` loads and cross-validates it,
and any unknown key, predicate or bug id panics with the offending file.

```
registry/
  taxonomy.toml            kinds (what a deviation looks like, by severity) and families (root causes)
  bugs/<id>.toml           one record per known engine deviation
  functions/<name>.toml    scalar functions and operators: one or more signatures
  aggregations/<name>.toml same format, used by `stats`
```

## How the spec uses a signature

For each call, the spec:

1. Types the arguments and picks the **first** signature whose `args` classes all match. If none
   matches, the query is ill-typed and the spec predicts a 4xx.
2. Computes the result type from `returns`.
3. Runs each `[[sig.check]]` against what it knows about the argument's **values**. That can turn
   the prediction into a 4xx, mark the outcome as uncertain, or attribute it to a known bug.
4. Records the signature's `bug`, if any, so the outcome is classified against that bug instead
   of being reported as new.

The spec compares **types and outcome classes** (200 + schema / 4xx / 5xx), never result values.
In particular, nothing below ever asserts that a cell *is* null.

## Function file

```toml
template = "({0} + {1})"   # optional; how a call renders. Default: name({0}, {1}, ...)
fold_bug = "<id>"          # optional; see "fold_bug"

[[sig]]                    # one block per signature; order matters (first match wins)
args = ["numeric", "string"]
returns = "double"
bug = "<id>"               # optional; see "Signature-level bug"
may_fail = true            # optional; see "may_fail"

[[sig.check]]              # zero or more, attached to the [[sig]] above
arg = 1
requires = "numeric-string"
on_invalid = "null-row"
bug = "<id>"               # optional
bug_when = "any"           # optional, default "any"
```

### `args`: argument classes

Each entry matches one argument's **type**:

| Class | Matches |
| --- | --- |
| `int` `bigint` `double` `string` `boolean` `timestamp` | exactly that type. These are the wire names in the `_plugins/_ppl` response schema |
| `integral` | `int`, `bigint` |
| `numeric` | `int`, `bigint`, `double` |
| `any` | every type |

Integer literals are `int`; `int + int` widens to `bigint` (see `add.toml`).

### `returns`

A concrete type, or `arg0` (the same type as the first argument, e.g. `abs`, `min`).

### Signature-level `bug`

The id of a record in `bugs/`. It means "whenever this signature is chosen, the engine deviates as
that record describes". What the classifier expects follows from the bug's **kind**:

| Bug kind | The spec predicts | The engine shows | Classified as |
| --- | --- | --- | --- |
| `lenient` | 4xx (the spec wouldn't have this signature) | 200 with the signature's `returns` type | `known-bug: lenient` |
| `server-error` | the signature's normal result | 5xx | `known-bug: 5xx` (a 4xx or a masked 200 is also accepted) |
| `wrong-rejection` | the signature's normal result | 4xx | `known-bug: rejected` |
| `wrong-result`, `wrong-type` | the signature's normal result | anything | `known-bug: unmodeled` |

A known bug that *doesn't* fire inside a generated pipeline is never treated as evidence of a fix,
because pruning and constant folding often hide it. Fixes are detected by the bug's repros instead.

### `[[sig.check]]`: value checks

Types say what kind of value an argument is. Checks say which **values** are valid. The spec
tracks, per column, the exact set of non-null values that can occur: it's known for fixture
columns (read off the fixture docs), for literals, and for plain copies (`eval x = y`), and
unknown once a function computes something.

| Key | Meaning |
| --- | --- |
| `arg` | 0-based index of the checked argument |
| `requires` | a value predicate (table below) |
| `on_invalid` | what the engine **should** do when a value fails the predicate (next table) |
| `bug` | optional: a bug the engine shows on failing values instead of `on_invalid` |
| `bug_when` | when that bug applies: `any`, `constant` (the argument has no field references, so it's constant-folded at plan time), or `filter` (the call is inside a `where` condition) |

**`on_invalid`: the two invalid-input outcomes.** These are easy to conflate, so they have
deliberately different names:

| Value | Meaning | What the spec predicts for the query |
| --- | --- | --- |
| `null-row` | A bad value makes **that row's result null**, and the query succeeds. Example: string-to-number coercion (`'abc' + 1` → null), as documented in `docs/user/ppl/functions/conversion.md` | 200. Bad values never change the predicted type or status |
| `reject-4xx` | A bad value makes **the whole query fail** with a 4xx. Example: `substring(s, 1, -1)`, `ln(0)` | 4xx if a bad value definitely reaches the call; otherwise a 4xx is tolerated but not required |

So `null-row` doesn't mean "assert the cell is null" (values aren't checked), and it doesn't mean
"predict a 4xx". It means "invalid input is fine for the outcome class; expect 200".

**Predicates.** All are three-valued: clearly valid, clearly invalid, or unknown. Values the engine
might parse in surprising ways (`1e3`, `" 12"`, `2024-01-01` without a time) count as unknown, so
they never produce a definite prediction either way.

| Predicate | Valid | Invalid | Unknown |
| --- | --- | --- | --- |
| `numeric-string` | `-?digits(.digits)?` | strings with no digit at all | everything else |
| `nonneg` | numbers ≥ 0 | numbers < 0 | non-numbers |
| `positive` | numbers > 0 | numbers ≤ 0 | non-numbers |
| `nonzero` | integers ≠ 0 | 0 | everything else |
| `timestamp-string` | `YYYY-MM-DD HH:MM:SS` | strings with no digit at all | everything else |

**Verdicts.** For each check the spec reaches one of three verdicts:

| Verdict | When | Effect |
| --- | --- | --- |
| valid | every possible value is valid | nothing |
| invalid | some value is clearly invalid, **and** every fixture row still reaches this point (no `where` or `stats` before it), **and** the call isn't under `and`/`or` (which may short-circuit) | `reject-4xx`: the spec predicts 4xx. `bug` (if `bug_when` applies) is recorded |
| maybe | anything else (unknown values, possibly-filtered rows, computed arguments) | `reject-4xx`: a 4xx is tolerated (`may_fail`). `bug` (if `bug_when` applies) is recorded |

Example: floor/ceil coerce strings like everything else (`null-row`), but on a *constant* bad string
they're folded at plan time and throw a 400:

```toml
[[sig]]
args = ["string"]
returns = "double"
[[sig.check]]
arg = 0
requires = "numeric-string"
on_invalid = "null-row"
bug = "string-literal-fold-throws"   # kind wrong-rejection: the engine 4xx's
bug_when = "constant"
```

To add a predicate, add a `Predicate` variant and a case to `pred()` in `src/ty.rs`. Keep it
three-valued.

### `may_fail`

"This signature can 4xx depending on data, and the spec can't tell when." It's the fallback for
conditions that aren't a property of one argument's values. Today that's only overflow in integral
`+ - *` and huge `round` scales. Prefer a check whenever the condition is about an argument's
values: a check predicts definite outcomes, while `may_fail` only tolerates them.

### `fold_bug`

For functions the engine constant-folds at plan time (floor, ceil). When every argument of the
call is constant, any `null-row` check anywhere inside those arguments that isn't definitely valid
hits this bug, so `ceil(abs('x'))` is attributed to it even though `abs` alone would yield null.

## Bug record (`bugs/<id>.toml`)

```toml
title  = "floor/ceil on an invalid constant string return 400 instead of null"
family = "coercion"        # key into [families] in taxonomy.toml (root-cause class)
kind   = "wrong-rejection" # key into [kinds]: what the deviation looks like (see table above)
gh     = []                # GitHub issue numbers in opensearch-project/sql; empty = not filed
triage = "confirmed"       # default; or "needs-decision" when it may be intended
notes  = "..."

[[repro]]                  # minimal queries against the fixture index, ppl_hegel
query  = "source=ppl_hegel | eval x = floor('x') | fields x"
expect = "4xx"             # optional; outcome class today. Default from kind:
                           # lenient -> 200, wrong-rejection -> 4xx, otherwise 5xx
```

- **Sites** are the places a bug can fire: signature `bug`s, check `bug`s, and `CodeSite` in
  `src/registry.rs` for rules that live in `step()` (e.g. "stats of only `count()` after a global
  stats"). Every kind except `nondeterministic` and `bad-error` can have sites. A bug with no site
  is repro-only, which is fine for shapes too specific to model; see `stacked-stats-dc-planner`.
- **Repros** must be safe to rerun: no query that hangs or exhausts the node. The client gives up
  after `PPL_TIMEOUT` seconds (default 20) and counts that as 5xx, but the server keeps working.
- `known_bugs_reproduce` runs every repro and fails when one changes. That's how fixes get
  noticed. When the plugin commit is known, it also appends the outcome to `ledger/repros.jsonl`,
  but only if it differs from the last row for the same commit, bug and query, so reruns on the
  same build add nothing.

## Fixture

`src/fixture.rs`: one index, `ppl_hegel`, with `k` keyword, `kn` keyword (only numeric-looking strings),
`t` text, `i` integer, `l` long, `d` double, `b` boolean and `ts` date, over 7 docs that include
nulls, missing fields, 0, negatives and 1e10. The value sets the checks use are read off the same
docs, so they can't drift.
