//! Property: for any generated pipeline, the engine's outcome class (200 + schema / 4xx / 5xx)
//! matches what the registry-driven spec predicts. Known bugs are classified, never skipped.
//!
//! PPL_SURVEY=<file>: don't stop at the first failure; append one JSON line per test case to
//! <file> (bucket, bug ids hit, finding if any, query). `cargo run --bin report` aggregates it.
//! PPL_COMMIT=<sha>: plugin commit under test; when set, repro outcomes go to ledger/repros.jsonl.

use hegel::TestCase;
use hegel::generators::{self as gs, Collection};
use ppl_hegel::ppl::{self, Obs};
use ppl_hegel::{Cmd, Expr, Facts, Pipeline, Registry, Schema, Sig, Tri, Ty, Vals, check, pred, step, vals_of};
use serde_json::json;
use std::{io::Write, sync::OnceLock};

fn append_jsonl(path: impl AsRef<std::path::Path>, v: serde_json::Value) {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(f, "{v}").unwrap();
}

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| {
        ppl::create_fixture();
        Registry::default_root()
    })
}

// ---------- generation (biased toward well-typed; the spec decides independently) ----------

fn pick<T: Clone + Send + Sync>(tc: &TestCase, xs: &[T]) -> T {
    tc.draw_silent(gs::sampled_from(xs))
}

fn chance(tc: &TestCase, p: f64) -> bool {
    tc.draw_silent(gs::weighted_booleans(p))
}

/// String literals: plain words, numeric-looking strings, and a timestamp string, so value checks
/// see both valid and invalid inputs.
const STRS: &[&str] = &["", "a", "x", "complete", " ms", "42", "-7", "3.5", "2024-01-01 00:00:00"];

/// A leaf of type `t` whose values all satisfy (`want = Yes`) or include a violation of
/// (`want = No`) the predicate `requires`. None if the environment has no such leaf.
fn leaf_where(tc: &TestCase, env: &Schema, t: Ty, requires: &str, want: Tri) -> Option<Expr> {
    let fits = |e: &Expr| match vals_of(e, env) {
        Vals::Exact(vs) if !vs.is_empty() => {
            let ts: Vec<Tri> = vs.iter().map(|v| pred(requires, v)).collect();
            if want == Tri::Yes { ts.iter().all(|x| *x == Tri::Yes) } else { ts.contains(&Tri::No) }
        }
        _ => false,
    };
    let mut opts: Vec<Expr> = env.cols.iter().filter(|(_, ct)| *ct == t).map(|(n, _)| Expr::Field(n.clone())).collect();
    if t == Ty::Str {
        opts.extend(STRS.iter().map(|s| Expr::Str(s.to_string())));
    }
    opts.retain(fits);
    (!opts.is_empty()).then(|| pick(tc, &opts))
}

fn literal(tc: &TestCase, t: Ty) -> Option<Expr> {
    Some(match t {
        Ty::Int => Expr::Int(tc.draw_silent(gs::integers::<i64>().min_value(0).max_value(20))),
        Ty::Double => Expr::Double(format!("{}.5", tc.draw_silent(gs::integers::<u8>().max_value(20)))),
        Ty::Str => Expr::Str(pick(tc, STRS).to_string()),
        Ty::Bool => Expr::Bool(chance(tc, 0.5)),
        Ty::Bigint | Ty::Ts => return None, // no literal syntax yields these types
    })
}

fn leaf(tc: &TestCase, env: &Schema, want: Option<Ty>) -> Expr {
    let want = want.unwrap_or_else(|| pick(tc, &Ty::ALL));
    let mut opts: Vec<Expr> =
        env.cols.iter().filter(|(_, t)| *t == want).map(|(n, _)| Expr::Field(n.clone())).collect();
    opts.extend(literal(tc, want));
    if opts.is_empty() {
        // Nothing of the wanted type here: fall back to any field (likely ill-typed — fine).
        opts = env.cols.iter().map(|(n, _)| Expr::Field(n.clone())).collect();
    }
    pick(tc, &opts)
}

fn arg_types(tc: &TestCase, sig: &Sig, want: Option<Ty>) -> Vec<Ty> {
    sig.args
        .iter()
        .enumerate()
        .map(|(i, class)| match want {
            Some(w) if i == 0 && sig.returns == "arg0" => w,
            _ => pick(tc, &Ty::ALL.into_iter().filter(|t| t.in_class(class)).collect::<Vec<_>>()),
        })
        .collect()
}

fn expr(tc: &TestCase, reg: &Registry, env: &Schema, want: Option<Ty>, depth: u32) -> Expr {
    // Occasionally ignore the wanted type to explore ill-typed space.
    let want = if chance(tc, 0.05) { None } else { want };
    if depth > 0 && chance(tc, 0.6) {
        let cands: Vec<(&str, &Sig)> = reg
            .functions
            .values()
            .flat_map(|f| f.sig.iter().map(move |s| (f.name.as_str(), s)))
            .filter(|(_, s)| match want {
                None => true,
                Some(w) if s.returns == "arg0" => s.args.first().is_some_and(|c| w.in_class(c)),
                Some(w) => Ty::parse(&s.returns) == Some(w),
            })
            .collect();
        if !cands.is_empty() {
            let (name, sig) = cands[tc.draw_silent(gs::integers::<usize>().max_value(cands.len() - 1))];
            let args = arg_types(tc, sig, want)
                .into_iter()
                .enumerate()
                .map(|(i, t)| {
                    // Aim checked arguments at either side of their predicate half the time.
                    let checked = sig.check.iter().find(|c| c.arg == i);
                    checked
                        .filter(|_| chance(tc, 0.5))
                        .and_then(|c| leaf_where(tc, env, t, &c.requires, if chance(tc, 0.5) { Tri::Yes } else { Tri::No }))
                        .unwrap_or_else(|| expr(tc, reg, env, Some(t), depth - 1))
                })
                .collect();
            return Expr::Call(name.to_string(), args);
        }
    }
    leaf(tc, env, want)
}

/// Distinct column names (duplicates like `fields k, k` are an open spec question; not generated).
fn names(tc: &TestCase, env: &Schema, min: usize, max: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (n, _) in tc.draw_silent(gs::samples(&env.cols).min_size(min).max_size(max)) {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

fn field(tc: &TestCase, env: &Schema, class: &str) -> Option<String> {
    let fs: Vec<String> = env.cols.iter().filter(|(_, t)| t.in_class(class)).map(|(n, _)| n.clone()).collect();
    (!fs.is_empty()).then(|| pick(tc, &fs))
}

fn command(tc: &TestCase, reg: &Registry, env: &Schema, fresh: &mut u32) -> Cmd {
    let mut name = |p: &str| {
        *fresh += 1;
        format!("{p}{fresh}")
    };
    let depth = tc.draw_silent(gs::integers::<u32>().max_value(3));
    match tc.draw_silent(gs::integers::<u8>().max_value(4)) {
        0 => Cmd::Eval({
            let mut asg = vec![];
            let mut env = env.clone();
            let mut c = Collection::new(tc, 1, Some(2));
            while c.more() {
                let n = if chance(tc, 0.2) { pick(tc, &env.cols).0 } else { name("e") };
                let want = if chance(tc, 0.8) { Some(pick(tc, &Ty::ALL)) } else { None };
                let e = expr(tc, reg, &env, want, depth);
                // Keep the local env current so later assignments can reference earlier ones.
                if let Ok(s) = step(&Cmd::Eval(vec![(n.clone(), e.clone())]), &env, reg, &mut Facts::default()) {
                    env = s;
                }
                asg.push((n, e));
            }
            asg
        }),
        1 => Cmd::Where(expr(tc, reg, env, Some(Ty::Bool), depth.max(1))),
        2 => {
            let mut aggs = vec![];
            let mut c = Collection::new(tc, 1, Some(2));
            while c.more() {
                let f = pick(tc, &reg.aggregations.values().collect::<Vec<_>>());
                let sig = pick(tc, &f.sig);
                let args = sig
                    .args
                    .iter()
                    .map(|class| {
                        let class = if chance(tc, 0.05) { "any" } else { class };
                        Expr::Field(field(tc, env, class).unwrap_or_else(|| pick(tc, &env.cols).0))
                    })
                    .collect();
                aggs.push((Expr::Call(f.name.clone(), args), name("a")));
            }
            let by = names(tc, env, 0, 2);
            Cmd::Stats(aggs, by)
        }
        3 => Cmd::Sort(names(tc, env, 1, 2).into_iter().map(|n| (n, chance(tc, 0.7))).collect()),
        _ => Cmd::Fields(names(tc, env, 1, env.cols.len())),
    }
}

fn pipeline<'r>(tc: &TestCase, reg: &'r Registry) -> Pipeline<'r> {
    let mut env = ppl::source_schema();
    let mut cmds = vec![];
    let mut fresh = 0;
    let mut c = Collection::new(tc, 1, Some(5));
    while c.more() {
        let cmd = command(tc, reg, &env, &mut fresh);
        let next = step(&cmd, &env, reg, &mut Facts::default());
        cmds.push(cmd);
        match next {
            Ok(s) => env = s,
            Err(_) => break, // the rest of the pipeline is untestable past a type error
        }
    }
    Pipeline { index: ppl::INDEX.into(), cmds, reg }
}

// ---------- classification ----------

/// Ok(bucket) = outcome is consistent with the spec + registry; Err = a finding.
fn classify(spec: &Result<Schema, String>, facts: &Facts, obs: &Obs) -> Result<&'static str, String> {
    match classify_modeled(spec, facts, obs) {
        // Unmodeled bugs (wrong names/values/types) explain whatever deviation we see.
        Err(_) if !facts.other.is_empty() => Ok("known-bug: unmodeled"),
        r => r,
    }
}

fn classify_modeled(spec: &Result<Schema, String>, facts: &Facts, obs: &Obs) -> Result<&'static str, String> {
    // A known-5xx signature that didn't crash was usually pruned or constant-folded away, so it
    // isn't evidence of a fix (`known_bugs_reproduce` covers that); classify the rest normally.
    let good = facts.bugs().next().is_none();
    match (spec, obs) {
        (_, Obs::Err { status: 500.., .. }) if !facts.crash.is_empty() => Ok("known-bug: 5xx"),
        // 4xx is the intended fix direction for a known-5xx site, and the recorded behaviour of a
        // known wrong-rejection site. Neither firing is evidence of a fix (pruning, folding,
        // a Maybe verdict); `known_bugs_reproduce` covers that.
        (_, Obs::Err { status: 400..=499, .. }) if !facts.crash.is_empty() || !facts.rejects.is_empty() => {
            Ok("known-bug: rejected")
        }
        (Err(_), Obs::Err { status: 400..=499, .. }) => Ok("ok: rejected"),
        // A known-5xx site can also be constant-folded or pruned into a 200 (`where abs(1.5)`).
        (Err(_), Obs::Ok(_)) if !facts.crash.is_empty() => Ok("known-bug: masked"),
        (Err(why), Obs::Err { status, kind, msg }) => {
            Err(format!("BAD ERROR: {status} {kind} on ill-typed query (spec: {why}): {msg}"))
        }
        (Err(why), Obs::Ok(cols)) => Err(format!("BAD ERROR: 200 on ill-typed query (spec: {why}); got {cols:?}")),
        (Ok(s), Obs::Ok(cols)) if s.matches(cols) => {
            Ok(if good { "ok: typed" } else { "known-bug: lenient" })
        }
        (Ok(s), Obs::Ok(cols)) => Err(format!(
            "{}: schema mismatch\n  spec: {:?} (ordered={})\n  got:  {cols:?}",
            if good { "GOOD-CASE FAILURE" } else { "BUGGY-CASE FAILURE" },
            s.cols.iter().map(|(n, t)| (n.as_str(), t.wire())).collect::<Vec<_>>(),
            s.ordered
        )),
        (Ok(_), Obs::Err { status: 400..=499, .. }) if facts.may_fail => Ok("ok: runtime 4xx (may_fail)"),
        (Ok(_), Obs::Err { status, kind, msg }) => Err(format!(
            "{}: {status} {kind}: {msg}",
            match (*status >= 500, good) {
                (true, true) => "GOOD-CASE FAILURE (5xx)",
                (true, false) => "BUGGY-CASE FAILURE (5xx)",
                (false, true) => "GOOD-CASE FAILURE (wrongly rejected)",
                (false, false) => "BUGGY-CASE FAILURE (rejected)",
            }
        )),
    }
}

/// Every repro in `registry/bugs/` still shows its recorded outcome class. A failure means the bug
/// was fixed or changed shape: update the bug record. Outcomes are logged to `ledger/repros.jsonl`
/// when PPL_COMMIT is set, so the report can say on which commit a bug was last seen or fixed.
#[test]
fn known_bugs_reproduce() {
    let reg = registry();
    let ledger = ppl::commit().map(|c| (c, concat!(env!("CARGO_MANIFEST_DIR"), "/ledger/repros.jsonl")));
    // Latest (expect, got) per (commit, bug, query). A row is only appended when that changes, so
    // reruns on the same build don't grow the ledger, but a repro that changes on the same commit
    // (flakiness, a locally patched plugin, an edited `expect`) is still recorded.
    let mut last: std::collections::HashMap<(String, String, String), (String, String)> = Default::default();
    if let Some((_, path)) = &ledger {
        for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
            last.insert((s("commit"), s("bug"), s("query")), (s("expect"), s("got")));
        }
    }
    let mut stale = vec![];
    for b in reg.bugs.values() {
        for r in &b.repro {
            let (want, got) = (b.expect(r), ppl::run(&r.query));
            if let Some((commit, path)) = &ledger {
                let key = (commit.clone(), b.id.clone(), r.query.clone());
                let outcome = (want.clone(), got.class().to_string());
                if last.get(&key) != Some(&outcome) {
                    append_jsonl(path, json!({
                        "ts": ppl::now(), "commit": commit, "bug": b.id, "query": r.query,
                        "expect": want, "got": got.class(), "matched": want == got.class(),
                    }));
                    last.insert(key, outcome);
                }
            }
            if want != got.class() {
                stale.push(format!("{} (expected {want}, got {got:?}): {}", b.id, r.query));
            }
        }
    }
    assert!(stale.is_empty(), "STALE REGISTRY, update these bug records:\n{}", stale.join("\n"));
}

#[hegel::test]
fn pipelines_match_spec(tc: TestCase) {
    let reg = registry();
    let p = pipeline(&tc, reg);
    let q = p.to_string();
    tc.note(&q);
    let (spec, facts) = check(&p, &ppl::source_schema());
    let obs = ppl::run(&q);
    let outcome = classify(&spec, &facts, &obs);
    // Replay findings once: an outcome class that changes between identical runs is its own
    // (nondeterministic) finding, and shouldn't be filed as a deterministic bug.
    let flaky = outcome.is_err() && ppl::run(&q).class() != obs.class();
    let bucket = match &outcome {
        Ok(b) => b.to_string(),
        Err(_) if flaky => "FLAKY".to_string(),
        Err(f) => f.split(':').next().unwrap().to_string(),
    };
    tc.event(&bucket);
    match std::env::var("PPL_SURVEY") {
        Ok(path) => append_jsonl(path, json!({
            "ts": ppl::now(), "commit": ppl::commit(), "bucket": bucket, "bugs": facts.bugs().collect::<Vec<_>>(),
            "finding": outcome.as_ref().err(), "got": obs.class(), "query": q,
        })),
        Err(_) => {
            if let Err(finding) = outcome {
                panic!("{finding}\nquery: {q}")
            }
        }
    }
}
