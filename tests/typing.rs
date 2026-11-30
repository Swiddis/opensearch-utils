//! Property: for any generated query, the engine's outcome class (200 + schema / 4xx / 5xx)
//! matches what the registry-driven spec predicts. Known bugs are classified, never skipped.
//!
//! PPL_SURVEY=<file>: don't stop at the first finding; append one `SurveyRecord` per test case to
//! <file>. `cargo run --bin report` aggregates it.
//! PPL_COMMIT=<sha>: plugin commit under test; when set, repro outcomes go to ledger/repros.jsonl.

use hegel::TestCase;
use hegel::generators::{self as gs, Collection};
use ppl_hegel::outcome::Obs;
use ppl_hegel::ppl::{Cmd, Expr, Query};
use ppl_hegel::records::{self, Ledger, SurveyRecord};
use ppl_hegel::registry::{Registry, Returns, Sig};
use ppl_hegel::spec::{Schema, predict, step, vals_of};
use ppl_hegel::ty::{ArgClass, Predicate, Tri, Ty, Vals, pred};
use ppl_hegel::{client, fixture};
use std::sync::Once;

/// Loads the fixture index once per test binary.
fn setup() -> &'static Registry {
    static S: Once = Once::new();
    S.call_once(|| client::load(fixture::INDEX, &fixture::mappings(), &fixture::docs()));
    Registry::global()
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
fn leaf_where(tc: &TestCase, env: &Schema, t: Ty, requires: Predicate, want: Tri) -> Option<Expr> {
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
    let want = want.unwrap_or_else(|| pick(tc, Ty::ALL));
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
            Some(w) if i == 0 && sig.returns == Returns::Arg0 => w,
            _ => pick(tc, &Ty::ALL.iter().copied().filter(|t| class.admits(*t)).collect::<Vec<_>>()),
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
            .filter(|(_, s)| match (want, s.returns) {
                (None, _) => true,
                (Some(w), Returns::Arg0) => s.args.first().is_some_and(|c| c.admits(w)),
                (Some(w), Returns::Is(t)) => t == w,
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
                        .and_then(|c| leaf_where(tc, env, t, c.requires, if chance(tc, 0.5) { Tri::Yes } else { Tri::No }))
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

fn field(tc: &TestCase, env: &Schema, class: ArgClass) -> Option<String> {
    let fs: Vec<String> = env.cols.iter().filter(|(_, t)| class.admits(*t)).map(|(n, _)| n.clone()).collect();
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
                let want = if chance(tc, 0.8) { Some(pick(tc, Ty::ALL)) } else { None };
                let e = expr(tc, reg, &env, want, depth);
                // Keep the local env current so later assignments can reference earlier ones.
                if let Ok(s) = step(&Cmd::Eval(vec![(n.clone(), e.clone())]), &env) {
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
                        let class = if chance(tc, 0.05) { ArgClass::Any } else { *class };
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

fn query(tc: &TestCase, reg: &Registry) -> Query {
    let mut env = fixture::source_schema();
    let mut cmds = vec![];
    let mut fresh = 0;
    let mut c = Collection::new(tc, 1, Some(5));
    while c.more() {
        let cmd = command(tc, reg, &env, &mut fresh);
        let next = step(&cmd, &env);
        cmds.push(cmd);
        match next {
            Ok(s) => env = s,
            Err(_) => break, // the rest of the query is untestable past a type error
        }
    }
    Query { index: fixture::INDEX.into(), cmds }
}

// ---------- tests ----------

/// Every repro in `registry/bugs/` still shows its recorded outcome class. A failure means the bug
/// was fixed or changed shape: update the bug record. Outcomes are logged to `ledger/repros.jsonl`
/// when PPL_COMMIT is set, so the report can say on which commit a bug was last seen or fixed.
#[test]
fn known_bugs_reproduce() {
    let reg = setup();
    let mut ledger = records::commit().map(|c| (c, Ledger::load(Ledger::default_path())));
    let mut stale = vec![];
    for b in reg.bugs.values() {
        for r in &b.repro {
            let (want, got) = (b.expect(r), client::run(&r.query));
            if let Some((commit, l)) = &mut ledger {
                l.record(commit, &b.id, &r.query, want, got.class());
            }
            if want != got.class() {
                stale.push(format!("{} (expected {want}, got {got:?}): {}", b.id, r.query));
            }
        }
    }
    assert!(stale.is_empty(), "STALE REGISTRY, update these bug records:\n{}", stale.join("\n"));
}

#[hegel::test]
fn queries_match_spec(tc: TestCase) {
    let reg = setup();
    let q = query(&tc, reg);
    let text = q.to_string();
    tc.note(&text);
    let p = predict(&q, &fixture::source_schema());
    let mut obs: Vec<Obs> = vec![client::run(&text)];
    // Replay findings once: an outcome that changes between identical runs is flaky, its own
    // (nondeterministic) finding, and shouldn't be filed as a deterministic bug.
    if !p.classify(&obs).is_consistent() {
        obs.push(client::run(&text));
    }
    let outcome = p.classify(&obs);
    tc.event(outcome.label());
    match std::env::var("PPL_SURVEY") {
        Ok(path) => SurveyRecord {
            ts: records::now(),
            commit: records::commit(),
            query: text,
            bugs: p.bugs().map(String::from).collect(),
            got: obs.iter().map(Obs::class).collect(),
            outcome,
        }
        .append(path.as_ref()),
        Err(_) => {
            if let Some(finding) = outcome.findings().next() {
                panic!("{}{finding}\nquery: {text}", if outcome.is_flaky() { "FLAKY: " } else { "" })
            }
        }
    }
}
