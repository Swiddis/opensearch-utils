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
    S.call_once(|| {
        client::load(fixture::INDEX, &fixture::mappings(), &fixture::docs());
        client::apply_settings();
    });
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

/// The kinds of command the generator can ask for. Shapes (below) are sequences of these.
#[derive(Clone, Copy, Debug, PartialEq)]
enum K {
    Eval,
    Where,
    /// A conjunction of pushable predicates (`field <op> literal`, `isnotnull`) and a non-pushable
    /// one (a function of fields), the shape that leaves a residual filter above the scan.
    WherePush,
    Stats,
    /// Stats biased to dc/max/avg/count, grouped by earlier outputs: the stacked-stats shape.
    StackStats,
    Sort,
    /// Sort preferring computed columns (eval/stats outputs).
    SortComputed,
    Fields,
    FieldsX,
    Head,
    Rename,
    Dedup,
    Top,
    Rare,
}

/// Column names that eval (`e<n>`), stats (`a<n>`) or rename (`r<n>`) introduced.
fn computed(env: &Schema) -> Vec<String> {
    let is = |n: &str| n.len() > 1 && n[1..].chars().all(|c| c.is_ascii_digit()) && "ear".contains(&n[..1]);
    env.cols.iter().map(|(n, _)| n.clone()).filter(|n| is(n)).collect()
}

const STACK_AGGS: &[&str] = &["dc", "dc", "max", "avg", "count", "min", "sum"];

fn stats_cmd(tc: &TestCase, reg: &Registry, env: &Schema, fresh: &mut u32, stacked: bool) -> Cmd {
    let mut aggs = vec![];
    let mut c = Collection::new(tc, 1, Some(if stacked { 3 } else { 2 }));
    while c.more() {
        let pool: Vec<_> = reg.aggregations.values().filter(|f| !stacked || STACK_AGGS.contains(&f.name.as_str())).collect();
        let f = pick(tc, &pool);
        let sig = pick(tc, &f.sig);
        let args = sig
            .args
            .iter()
            .map(|class| {
                let class = if chance(tc, 0.05) { ArgClass::Any } else { *class };
                Expr::Field(field(tc, env, class).unwrap_or_else(|| pick(tc, &env.cols).0))
            })
            .collect();
        *fresh += 1;
        aggs.push((Expr::Call(f.name.clone(), args), format!("a{fresh}")));
    }
    // Stacked stats group by prior outputs (a mix of aggregate columns and keys) most of the time.
    let by = if stacked && chance(tc, 0.85) { names(tc, env, 1, 2) } else { names(tc, env, 0, 2) };
    Cmd::Stats(aggs, by)
}

/// `field <op> literal` on a field of the environment (pushable as a range/term query), or `isnotnull`.
fn pushable(tc: &TestCase, reg: &Registry, env: &Schema) -> Expr {
    let (n, t) = pick(tc, &env.cols);
    if chance(tc, 0.25) {
        return Expr::Call("isnotnull".into(), vec![Expr::Field(n)]);
    }
    let op = pick(tc, &["gt", "gte", "lt", "lte", "eq", "neq"]);
    match literal(tc, t) {
        Some(l) if reg.functions.contains_key(op) => Expr::Call(op.into(), vec![Expr::Field(n), l]),
        _ => Expr::Call("isnotnull".into(), vec![Expr::Field(n)]),
    }
}

fn where_push(tc: &TestCase, reg: &Registry, env: &Schema, depth: u32) -> Expr {
    let mut e = pushable(tc, reg, env);
    for _ in 0..tc.draw_silent(gs::integers::<u8>().max_value(2)) {
        // Non-pushable terms are boolean functions of fields; pushable ones may repeat.
        let next = if chance(tc, 0.5) { expr(tc, reg, env, Some(Ty::Bool), depth.max(1)) } else { pushable(tc, reg, env) };
        let join = if chance(tc, 0.85) { "and" } else { "or" };
        e = Expr::Call(join.into(), if chance(tc, 0.5) { vec![e, next] } else { vec![next, e] });
    }
    e
}

fn command(tc: &TestCase, reg: &Registry, env: &Schema, fresh: &mut u32, kind: K) -> Cmd {
    let mut name = |p: &str| {
        *fresh += 1;
        format!("{p}{fresh}")
    };
    let depth = tc.draw_silent(gs::integers::<u32>().max_value(3));
    match kind {
        K::Eval => Cmd::Eval({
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
        K::Where => Cmd::Where(expr(tc, reg, env, Some(Ty::Bool), depth.max(1))),
        K::WherePush => Cmd::Where(where_push(tc, reg, env, depth)),
        K::Stats => stats_cmd(tc, reg, env, fresh, false),
        K::StackStats => stats_cmd(tc, reg, env, fresh, true),
        K::Sort => Cmd::Sort(names(tc, env, 1, 2).into_iter().map(|n| (n, chance(tc, 0.7))).collect()),
        K::SortComputed => {
            let cs = computed(env);
            if cs.is_empty() {
                return command(tc, reg, env, fresh, K::Sort);
            }
            let mut keys: Vec<String> = vec![pick(tc, &cs)];
            if chance(tc, 0.3) {
                let k = pick(tc, &env.cols).0;
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            Cmd::Sort(keys.into_iter().map(|n| (n, chance(tc, 0.6))).collect())
        }
        K::Fields => {
            // Subsets, reorders (reversed or rotated) and the full list.
            let mut ns = names(tc, env, 1, env.cols.len());
            match tc.draw_silent(gs::integers::<u8>().max_value(2)) {
                0 => ns.reverse(),
                1 => {
                    let r = tc.draw_silent(gs::integers::<usize>().max_value(ns.len() - 1));
                    ns.rotate_left(r);
                }
                _ => {}
            }
            Cmd::Fields(ns)
        }
        K::FieldsX => {
            if env.cols.len() < 2 {
                return command(tc, reg, env, fresh, K::Fields);
            }
            let ns = names(tc, env, 1, env.cols.len() - 1);
            Cmd::FieldsExclude(ns.into_iter().take(env.cols.len() - 1).collect())
        }
        K::Head => {
            let n = tc.draw_silent(gs::integers::<usize>().min_value(1).max_value(8));
            let from = chance(tc, 0.35).then(|| tc.draw_silent(gs::integers::<usize>().max_value(3)));
            Cmd::Head(n, from)
        }
        K::Rename => {
            let olds = names(tc, env, 1, 2);
            Cmd::Rename(olds.into_iter().map(|o| (o, name("r"))).collect())
        }
        K::Dedup => Cmd::Dedup {
            count: chance(tc, 0.3).then(|| tc.draw_silent(gs::integers::<usize>().min_value(1).max_value(3))),
            fields: names(tc, env, 1, 2),
            keepempty: chance(tc, 0.25),
        },
        K::Top | K::Rare => {
            // The output has its own `count` column; a clash isn't modeled.
            if env.get("count").is_some() {
                return command(tc, reg, env, fresh, K::Fields);
            }
            let fields = names(tc, env, 1, 2);
            let rest: Vec<(String, Ty)> = env.cols.iter().filter(|(n, _)| !fields.contains(n)).cloned().collect();
            let by = if chance(tc, 0.6) && !rest.is_empty() {
                vec![pick(tc, &rest).0]
            } else {
                vec![]
            };
            let n = chance(tc, 0.5).then(|| tc.draw_silent(gs::integers::<usize>().min_value(1).max_value(3)));
            Cmd::TopRare { rare: kind == K::Rare, n, fields, by }
        }
    }
}

/// Generic kinds with their weights; the old five commands stay the bulk of the unshaped half.
const KINDS: &[(K, u32)] = &[
    (K::Eval, 5),
    (K::Where, 5),
    (K::WherePush, 3),
    (K::Stats, 5),
    (K::StackStats, 2),
    (K::Sort, 4),
    (K::SortComputed, 2),
    (K::Fields, 4),
    (K::FieldsX, 2),
    (K::Head, 3),
    (K::Rename, 2),
    (K::Dedup, 2),
    (K::Top, 1),
    (K::Rare, 1),
];

fn weighted_kind(tc: &TestCase) -> K {
    let total: u32 = KINDS.iter().map(|(_, w)| w).sum();
    let mut r = tc.draw_silent(gs::integers::<u32>().max_value(total - 1));
    for (k, w) in KINDS {
        if r < *w {
            return *k;
        }
        r -= w;
    }
    unreachable!()
}

/// Pipeline shapes aimed at the Volcano pushdown rules (project/filter/aggregate/limit/sort/dedup/
/// top-rare/top-k merge). Where a rule's repeat guard is suspect, the shape repeats the command.
const SHAPES: &[&[K]] = &[
    // repeated stats (aggregate + project pushdown guards)
    &[K::StackStats, K::StackStats],
    &[K::StackStats, K::StackStats, K::StackStats],
    &[K::StackStats, K::StackStats, K::StackStats, K::StackStats],
    &[K::Eval, K::StackStats, K::StackStats],
    &[K::WherePush, K::StackStats, K::StackStats],
    // limit/project/limit and sort/limit interleavings (limit guard checks only the top op)
    &[K::Fields, K::Head, K::Fields, K::Head],
    &[K::Head, K::Fields, K::Head],
    &[K::Sort, K::Head, K::Sort, K::Head],
    &[K::Sort, K::Head, K::Fields, K::Sort, K::Head],
    &[K::Head, K::Sort, K::Head],
    &[K::Fields, K::Sort, K::Head, K::Fields],
    // sort on computed outputs, sort after stats (sort-expr, sort-agg-measure, top-k merge)
    &[K::Eval, K::SortComputed, K::Head],
    &[K::Eval, K::SortComputed, K::Fields, K::Head],
    &[K::StackStats, K::SortComputed, K::Head],
    &[K::StackStats, K::StackStats, K::SortComputed, K::Head],
    &[K::StackStats, K::SortComputed],
    &[K::Eval, K::Sort, K::Head, K::SortComputed],
    // filters with pushable and non-pushable terms (residual filter), around project/limit/agg
    &[K::WherePush, K::Fields, K::Head],
    &[K::WherePush, K::Head, K::WherePush],
    &[K::WherePush, K::WherePush, K::Fields],
    &[K::WherePush, K::StackStats, K::SortComputed],
    &[K::WherePush, K::Sort, K::Head],
    &[K::Eval, K::WherePush, K::StackStats],
    // dedup, top/rare
    &[K::Dedup],
    &[K::WherePush, K::Dedup],
    &[K::Dedup, K::Sort, K::Head],
    &[K::Dedup, K::Fields],
    &[K::Dedup, K::Dedup],
    &[K::Top],
    &[K::Rare],
    &[K::WherePush, K::Top],
    &[K::Rare, K::SortComputed, K::Head],
    &[K::Top, K::Fields, K::Head],
    // rename and fields-minus under pushdown
    &[K::Rename, K::Fields, K::Sort],
    &[K::Rename, K::StackStats, K::SortComputed],
    &[K::Fields, K::FieldsX, K::Sort, K::Head],
    &[K::FieldsX, K::Head, K::Fields],
    &[K::Rename, K::WherePush, K::Head],
];

fn query(tc: &TestCase, reg: &Registry) -> Query {
    let mut env = fixture::source_schema();
    let mut cmds = vec![];
    let mut fresh = 0;
    let kinds: Vec<K> = if chance(tc, 0.6) {
        // A pushdown-targeting shape, optionally with a tail of generic commands.
        let mut ks = SHAPES[tc.draw_silent(gs::integers::<usize>().max_value(SHAPES.len() - 1))].to_vec();
        for _ in 0..tc.draw_silent(gs::integers::<u8>().max_value(1)) {
            ks.push(weighted_kind(tc));
        }
        ks
    } else {
        let mut ks = vec![];
        let mut c = Collection::new(tc, 1, Some(5));
        while c.more() {
            ks.push(weighted_kind(tc));
        }
        ks
    };
    for kind in kinds {
        let cmd = command(tc, reg, &env, &mut fresh, kind);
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

// A planner hang costs the client timeout plus a node restart, which would trip hegel's TooSlow check.
#[hegel::test(suppress_health_check = [hegel::HealthCheck::TooSlow])]
fn queries_match_spec(tc: TestCase) {
    let reg = setup();
    let q = query(&tc, reg);
    let text = q.to_string();
    tc.note(&text);
    let p = predict(&q, &fixture::source_schema());
    let mut obs: Vec<Obs> = vec![client::run(&text)];
    // A query the engine never answered: make sure the node is healthy (restart it if not) so this
    // case doesn't poison later ones, and record the query. A replay would only start another loop.
    if obs[0].is_unanswered() {
        let action = client::recover();
        eprintln!("UNANSWERED ({action}): {text}");
        if let Ok(path) = std::env::var("PPL_SURVEY") {
            records::append_line(
                format!("{path}.hangs").as_ref(),
                &serde_json::json!({ "ts": records::now(), "query": text, "obs": format!("{:?}", obs[0]), "recovery": action }),
            );
        }
    // Replay findings once: an outcome that changes between identical runs is flaky, its own
    // (nondeterministic) finding, and shouldn't be filed as a deterministic bug.
    } else if !p.classify(&obs).is_consistent() {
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
