//! The typing judgment: schema transfer per command, and `predict` for a whole query. The spec
//! is the oracle; it never sees an engine observation (that's `outcome`).

use crate::ppl::{Cmd, Expr, Query};
use crate::registry::{self, BugWhen, Check, CodeSite, Func, Kind, OnInvalid, Registry};
use crate::ty::{Predicate, Tri, Ty, V, Vals, pred};
use std::collections::BTreeMap;

/// Commands the spec models (used by `report gaps`).
pub const COMMANDS: &[&str] = &["where", "eval", "stats", "sort", "fields", "head", "rename", "dedup", "top", "rare"];

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub cols: Vec<(String, Ty)>,
    /// Whether column order is defined (after `fields`/`stats`); otherwise compare as a set.
    pub ordered: bool,
    /// Output of a global (no `by`) stats, or of `where false`, carried through eval/fields.
    /// See bugs `stats-then-count` and `dc-not-null-type-mismatch`.
    pub global_agg: bool,
    /// Value sets per column; a missing entry means `Vals::Top`.
    pub vals: BTreeMap<String, Vals>,
    /// Every fixture row is still present (no filter or aggregation yet), so each value in an
    /// `Exact` set definitely reaches the next command, and there is at least one row.
    pub all_rows: bool,
}

impl Schema {
    pub fn get(&self, n: &str) -> Option<Ty> {
        self.cols.iter().find(|(c, _)| c == n).map(|(_, t)| *t)
    }

    pub fn vals(&self, n: &str) -> Vals {
        self.vals.get(n).cloned().unwrap_or(Vals::Top)
    }

    /// Whether an observed `(name, wire type)` schema is this one.
    pub fn matches(&self, observed: &[(String, String)]) -> bool {
        let mut want: Vec<(String, String)> =
            self.cols.iter().map(|(n, t)| (n.clone(), t.to_string())).collect();
        let mut got = observed.to_vec();
        if !self.ordered {
            want.sort();
            got.sort();
        }
        want == got
    }
}

/// Why the spec predicts a 4xx.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Rejection {
    #[error("unknown field {0}")]
    UnknownField(String),
    #[error("unknown function {0}")]
    UnknownFunction(String),
    #[error("{func}({}) has no signature", wires(.args))]
    NoSignature { func: String, args: Vec<Ty> },
    /// A `reject-4xx` check that definitely fails.
    #[error("{func}: argument {arg} fails {pred}")]
    CheckFails { func: String, arg: usize, pred: Predicate },
    #[error("where condition is {0}")]
    WhereNotBool(Ty),
}

fn wires(ts: &[Ty]) -> String {
    ts.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ")
}

/// Bugs a query hits, and whether a data-dependent 4xx is acceptable. Read by `outcome`.
#[derive(Default, Debug, Clone)]
pub(crate) struct Facts {
    pub(crate) hits: Vec<(String, Kind)>,
    pub(crate) may_fail: bool,
}

impl Facts {
    fn hit(&mut self, reg: &Registry, bug: &str) {
        if !self.hits.iter().any(|(b, _)| b == bug) {
            self.hits.push((bug.to_string(), reg.bugs[bug].kind));
        }
    }

    pub(crate) fn any(&self, k: Kind) -> bool {
        self.hits.iter().any(|(_, h)| *h == k)
    }

    /// A hit bug whose effect the spec doesn't model (wrong values, names or types): any outcome
    /// is attributed to it.
    pub(crate) fn unmodeled(&self) -> bool {
        self.hits.iter().any(|(_, k)| !matches!(k, Kind::Lenient | Kind::ServerError | Kind::WrongRejection))
    }
}

/// The spec's verdict on one query. Judge observations with `classify` (in `outcome`).
#[derive(Debug, Clone)]
pub struct Prediction {
    /// The output schema, or why the query should be rejected.
    pub result: Result<Schema, Rejection>,
    pub(crate) facts: Facts,
}

impl Prediction {
    /// Ids of the bugs whose sites this query hits, in hit order.
    pub fn bugs(&self) -> impl Iterator<Item = &str> {
        self.facts.hits.iter().map(|(b, _)| b.as_str())
    }
}

/// Where an expression sits, for value checks.
#[derive(Clone, Copy, Default, Debug)]
struct Ctx<'r> {
    /// Inside a `where` condition.
    filter: bool,
    /// Under `and`/`or`, which may short-circuit, so an argument isn't definitely evaluated.
    guarded: bool,
    /// Inside a constant argument of a function the engine folds: its `fold_bug`.
    fold: Option<&'r str>,
}

/// No field references anywhere: the engine may constant-fold it at plan time.
fn is_const(e: &Expr) -> bool {
    match e {
        Expr::Field(_) => false,
        Expr::Call(_, args) => args.iter().all(is_const),
        _ => true,
    }
}

/// Value set of an expression: exact for literals and plain field references, else Top.
pub fn vals_of(e: &Expr, env: &Schema) -> Vals {
    match e {
        Expr::Field(n) => env.vals(n),
        Expr::Int(i) => Vals::Exact(vec![V::I(*i)]),
        Expr::Double(d) => Vals::Exact(vec![V::F(d.parse().unwrap())]),
        Expr::Str(s) => Vals::Exact(vec![V::S(s.clone())]),
        Expr::Bool(b) => Vals::Exact(vec![V::B(*b)]),
        Expr::Call(..) => Vals::Top,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    /// Every value satisfies the check.
    Valid,
    /// A violating value definitely reaches the call.
    Invalid,
    /// It might, or the spec can't tell.
    Maybe,
}

fn judge(c: &Check, arg: &Expr, env: &Schema, ctx: Ctx<'_>) -> Verdict {
    let Vals::Exact(vs) = vals_of(arg, env) else { return Verdict::Maybe };
    let tris: Vec<Tri> = vs.iter().map(|v| pred(c.requires, v)).collect();
    if tris.iter().all(|t| *t == Tri::Yes) {
        Verdict::Valid
    } else if tris.contains(&Tri::No) && env.all_rows && !ctx.guarded {
        Verdict::Invalid
    } else {
        Verdict::Maybe
    }
}

fn type_expr<'r>(
    e: &Expr,
    env: &Schema,
    reg: &'r Registry,
    funcs: &'r BTreeMap<String, Func>,
    facts: &mut Facts,
    ctx: Ctx<'r>,
) -> Result<Ty, Rejection> {
    match e {
        Expr::Field(n) => env.get(n).ok_or_else(|| Rejection::UnknownField(n.clone())),
        Expr::Int(_) => Ok(Ty::Int), // note int + int widens to bigint (see add.toml)
        Expr::Double(_) => Ok(Ty::Double),
        Expr::Str(_) => Ok(Ty::Str),
        Expr::Bool(_) => Ok(Ty::Bool),
        Expr::Call(name, args) => {
            let f = funcs.get(name).ok_or_else(|| Rejection::UnknownFunction(name.clone()))?;
            let short_circuits = name == registry::AND || name == registry::OR;
            let fold = match &f.fold_bug {
                Some(b) if args.iter().all(is_const) => Some(b.as_str()),
                _ => ctx.fold,
            };
            let inner = Ctx { guarded: ctx.guarded || short_circuits, fold, ..ctx };
            let tys = args
                .iter()
                .map(|a| type_expr(a, env, reg, funcs, facts, inner))
                .collect::<Result<Vec<_>, _>>()?;
            let sig = f
                .sig
                .iter()
                .find(|s| s.args.len() == tys.len() && s.args.iter().zip(&tys).all(|(c, t)| c.admits(*t)))
                .ok_or_else(|| Rejection::NoSignature { func: name.clone(), args: tys.clone() })?;
            if let Some(b) = &sig.bug {
                facts.hit(reg, b);
            }
            facts.may_fail |= sig.may_fail;
            for c in &sig.check {
                let a = &args[c.arg];
                let v = judge(c, a, env, ctx);
                if v == Verdict::Valid {
                    continue;
                }
                let applies = match c.bug_when {
                    BugWhen::Constant => is_const(a),
                    BugWhen::Filter => ctx.filter,
                    BugWhen::Any => true,
                };
                if let (Some(b), true) = (&c.bug, applies) {
                    facts.hit(reg, b);
                }
                if let (Some(b), OnInvalid::NullRow) = (ctx.fold, c.on_invalid) {
                    facts.hit(reg, b);
                }
                if c.on_invalid == OnInvalid::Reject4xx {
                    match v {
                        Verdict::Invalid => {
                            return Err(Rejection::CheckFails { func: name.clone(), arg: c.arg, pred: c.requires });
                        }
                        _ => facts.may_fail = true,
                    }
                }
            }
            Ok(sig.ret(&tys))
        }
    }
}

/// Schema transfer for one command, for callers that only need the next schema (the generator).
/// `Err` means the spec predicts a 4xx.
pub fn step(cmd: &Cmd, env: &Schema) -> Result<Schema, Rejection> {
    step_with(cmd, env, Registry::global(), &mut Facts::default())
}

fn step_with(cmd: &Cmd, env: &Schema, reg: &Registry, facts: &mut Facts) -> Result<Schema, Rejection> {
    let need = |n: &str| env.get(n).ok_or_else(|| Rejection::UnknownField(n.to_string()));
    let plain = Ctx::default();
    match cmd {
        Cmd::Where(e) => match type_expr(e, env, reg, &reg.functions, facts, Ctx { filter: true, ..plain })? {
            // Filtering keeps value sets as upper bounds but drops the guarantee that they occur.
            // A literal `where false` folds to an empty Values, which trips stats-then-count like a
            // global stats does, so it sets global_agg.
            Ty::Bool => Ok(Schema { global_agg: matches!(e, Expr::Bool(false)), all_rows: false, ..env.clone() }),
            t => {
                facts.hit(reg, CodeSite::LogicalNonBoolean.bug());
                Err(Rejection::WhereNotBool(t))
            }
        },
        Cmd::Eval(asg) => {
            let mut out = env.clone();
            for (n, e) in asg {
                if matches!(e, Expr::Field(f) if f == n) {
                    facts.hit(reg, CodeSite::EvalSelfAssignRename.bug());
                }
                let t = type_expr(e, &out, reg, &reg.functions, facts, plain)?;
                let v = vals_of(e, &out);
                // Overwriting an existing column moves it to the end.
                out.cols.retain(|(c, _)| c != n);
                out.cols.push((n.clone(), t));
                out.vals.insert(n.clone(), v);
            }
            Ok(out)
        }
        Cmd::Stats(aggs, by) => {
            let mut cols = vec![];
            for (e, alias) in aggs {
                cols.push((alias.clone(), type_expr(e, env, reg, &reg.aggregations, facts, plain)?));
            }
            for b in by {
                cols.push((b.clone(), need(b)?));
            }
            let zero_arg = aggs.iter().all(|(e, _)| matches!(e, Expr::Call(_, a) if a.is_empty()));
            if env.global_agg && by.is_empty() && zero_arg {
                facts.hit(reg, CodeSite::StatsThenCount.bug());
            }
            // NOT NULL inputs: a constant eval column (a single-literal value set) or any column
            // after a global stats.
            let not_null = |e: &Expr| match e {
                Expr::Field(n) => env.global_agg || matches!(env.vals(n), Vals::Exact(v) if v.len() == 1),
                _ => false,
            };
            let dc_not_null =
                aggs.iter().any(|(e, _)| matches!(e, Expr::Call(f, a) if f == registry::DC && a.iter().any(not_null)));
            if dc_not_null && aggs.len() >= 2 {
                facts.hit(reg, CodeSite::DcNotNullTypeMismatch.bug());
            }
            let has = |f: &str| aggs.iter().any(|(e, _)| matches!(e, Expr::Call(n, _) if n == f));
            if has(registry::DC) && has("avg") && env.ordered && !env.all_rows {
                facts.hit(reg, CodeSite::DcAvgAfterStats.bug());
            }
            let calls: Vec<String> = aggs.iter().map(|(e, _)| format!("{e:?}")).collect();
            if calls.iter().enumerate().any(|(i, c)| calls[..i].contains(c)) {
                facts.hit(reg, CodeSite::StatsDuplicateAggAlias.bug());
            }
            // Group keys keep their (upper-bound) value sets; aggregate outputs are unknown.
            let vals = by.iter().map(|b| (b.clone(), env.vals(b))).collect();
            Ok(Schema { cols, ordered: true, global_agg: by.is_empty(), vals, all_rows: false })
        }
        Cmd::Sort(keys) => {
            for (k, _) in keys {
                need(k)?;
            }
            Ok(Schema { global_agg: false, ..env.clone() })
        }
        Cmd::Fields(fs) => {
            let cols = fs.iter().map(|f| Ok((f.clone(), need(f)?))).collect::<Result<_, Rejection>>()?;
            Ok(Schema { cols, ordered: true, ..env.clone() })
        }
        // Keeps the remaining columns in order; column order stays as defined as it was.
        Cmd::FieldsExclude(fs) => {
            for f in fs {
                need(f)?;
            }
            let cols = env.cols.iter().filter(|(c, _)| !fs.contains(c)).cloned().collect();
            Ok(Schema { cols, ..env.clone() })
        }
        // Row-dropping commands. Like `sort`/`where` they clear global_agg (whether stats-then-count
        // survives them is untested), and the fixture rows are no longer all guaranteed present.
        Cmd::Head(..) => Ok(Schema { global_agg: false, all_rows: false, ..env.clone() }),
        Cmd::Dedup { fields, .. } => {
            for f in fields {
                need(f)?;
            }
            Ok(Schema { global_agg: false, all_rows: false, ..env.clone() })
        }
        // Renames in place. A target that already exists replaces that column (observed; the
        // generator never produces it).
        Cmd::Rename(rs) => {
            let mut out = env.clone();
            for (old, new) in rs {
                let t = out.get(old).ok_or_else(|| Rejection::UnknownField(old.clone()))?;
                let v = out.vals.remove(old);
                out.cols.retain(|(c, _)| c != new || c == old);
                let at = out.cols.iter().position(|(c, _)| c == old).unwrap();
                out.cols[at] = (new.clone(), t);
                out.vals.remove(new);
                if let Some(v) = v {
                    out.vals.insert(new.clone(), v);
                }
            }
            Ok(out)
        }
        // Output: by columns, then the fields, then `count` (bigint). Same shape as a grouped stats.
        Cmd::TopRare { fields, by, .. } => {
            let mut cols = vec![];
            for n in by.iter().chain(fields) {
                cols.push((n.clone(), need(n)?));
            }
            cols.push(("count".to_string(), Ty::Bigint));
            let vals = by.iter().chain(fields).map(|n| (n.clone(), env.vals(n))).collect();
            Ok(Schema { cols, ordered: true, global_agg: false, vals, all_rows: false })
        }
    }
}

/// What the spec predicts for `q` run against an index with schema `source`.
pub fn predict(q: &Query, source: &Schema) -> Prediction {
    let reg = Registry::global();
    let mut facts = Facts::default();
    let mut env = source.clone();
    // Cross-command sites: what an earlier `head` leaves in the request, and the previous command.
    let mut room = i64::MAX;
    let mut prev: Option<(&Cmd, bool)> = None;
    for c in &q.cmds {
        match c {
            Cmd::Head(n, from) => {
                let from = from.unwrap_or(0) as i64;
                if room != i64::MAX && room - from < 0 {
                    facts.hit(reg, CodeSite::HeadOffsetPastLimit.bug());
                }
                room = (*n as i64).min(room.saturating_sub(from));
            }
            Cmd::Stats(..) | Cmd::TopRare { .. } => room = i64::MAX,
            Cmd::Rename(_) if matches!(prev, Some((Cmd::Dedup { .. }, true))) => {
                facts.hit(reg, CodeSite::RenameAfterDedup.bug());
            }
            _ => {}
        }
        prev = Some((c, env.ordered));
        match step_with(c, &env, reg, &mut facts) {
            Ok(s) => env = s,
            Err(e) => return Prediction { result: Err(e), facts },
        }
    }
    Prediction { result: Ok(env), facts }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture;
    use crate::outcome::Obs;

    fn predict_cmds(q: &[Cmd]) -> Prediction {
        predict(&Query { index: fixture::INDEX.into(), cmds: q.to_vec() }, &fixture::source_schema())
    }

    fn call(f: &str, args: Vec<Expr>) -> Expr {
        Expr::Call(f.into(), args)
    }

    /// Whether a data-dependent 4xx from the engine is consistent with the prediction.
    fn tolerates_4xx(p: &Prediction) -> bool {
        let obs = Obs::Err { status: 400, kind: "IllegalArgument".into(), msg: String::new() };
        p.classify(&[obs]).is_consistent()
    }

    #[test]
    fn checks_predict_definite_and_maybe_outcomes() {
        let sub = |len: i64| call("substring", vec![Expr::Field("k".into()), Expr::Int(1), Expr::Int(len)]);
        let ev = |e: Expr| Cmd::Eval(vec![("x".into(), e)]);
        let filter = Cmd::Where(call("gt", vec![Expr::Field("i".into()), Expr::Int(100)]));
        let bugs = |p: &Prediction| p.bugs().map(String::from).collect::<Vec<_>>();

        // reject-4xx with a definitely-invalid constant on all rows: spec predicts 4xx, bug site hit.
        let p = predict_cmds(&[ev(sub(-1))]);
        assert!(p.result.is_err() && bugs(&p) == ["substring-negative-length"]);
        // Valid constant: no uncertainty at all, so a 4xx is a finding.
        let p = predict_cmds(&[ev(sub(2))]);
        assert!(p.result.is_ok() && bugs(&p).is_empty() && !tolerates_4xx(&p));
        // After a filter the rows may be gone: 4xx becomes a maybe.
        let p = predict_cmds(&[filter.clone(), ev(sub(-1))]);
        assert!(p.result.is_ok() && tolerates_4xx(&p));

        // null-row coercion: field k holds non-numeric strings, kn only numeric ones. Neither changes
        // the predicted outcome; only floor on a constant hits the fold bug.
        let plus = |a: Expr| call("add", vec![a, Expr::Int(1)]);
        for e in [plus(Expr::Field("k".into())), plus(Expr::Field("kn".into())), plus(Expr::Str("x".into()))] {
            let p = predict_cmds(&[ev(e)]);
            assert!(p.result.is_ok() && bugs(&p).is_empty() && !tolerates_4xx(&p));
        }
        let p = predict_cmds(&[ev(call("floor", vec![Expr::Str("x".into())]))]);
        assert_eq!(bugs(&p), ["string-literal-fold-throws"]);
        let p = predict_cmds(&[ev(call("floor", vec![Expr::Field("k".into())]))]);
        assert!(bugs(&p).is_empty());
        // Folding reaches through nested calls, even when no rows reach it; valid strings stay clean.
        let abs = |e: Expr| call("abs", vec![e]);
        for q in [vec![ev(call("ceil", vec![abs(Expr::Str("x".into()))]))], vec![filter.clone(), ev(call("floor", vec![abs(Expr::Str("".into()))]))]] {
            assert_eq!(bugs(&predict_cmds(&q)), ["string-literal-fold-throws"]);
        }
        for e in [abs(Expr::Str("12".into())), abs(Expr::Field("k".into()))] {
            assert!(bugs(&predict_cmds(&[ev(call("ceil", vec![e]))])).is_empty());
        }

        // Invalid timestamp string: a definite reject-4xx, and its 5xx bug site is hit in any context.
        let cmp = call("gt", vec![Expr::Field("ts".into()), Expr::Str("x".into())]);
        for c in [ev(cmp.clone()), Cmd::Where(cmp)] {
            let p = predict_cmds(&[c]);
            assert!(p.result.is_err() && bugs(&p) == ["timestamp-string-runtime"]);
        }
        // A valid one is clean.
        let ok = call("gt", vec![Expr::Field("ts".into()), Expr::Str("2024-01-01 00:00:00".into())]);
        let p = predict_cmds(&[Cmd::Where(ok)]);
        assert!(p.result.is_ok() && bugs(&p).is_empty() && !tolerates_4xx(&p));
    }

    fn cols(p: &Prediction) -> Vec<String> {
        p.result.as_ref().unwrap().cols.iter().map(|(n, t)| format!("{n}:{t}")).collect()
    }

    fn names(ns: &[&str]) -> Vec<String> {
        ns.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_commands_transfer_schemas() {
        let f = |ns: &[&str]| Cmd::Fields(names(ns));
        // rename keeps position; fields - keeps the rest in order; top/rare output by, fields, count.
        let p = predict_cmds(&[f(&["k", "i", "d"]), Cmd::Rename(vec![("i".into(), "r1".into())])]);
        assert_eq!(cols(&p), ["k:string", "r1:int", "d:double"]);
        let p = predict_cmds(&[f(&["k", "i", "d"]), Cmd::FieldsExclude(names(&["i"]))]);
        assert_eq!(cols(&p), ["k:string", "d:double"]);
        let top = Cmd::TopRare { rare: false, n: Some(2), fields: names(&["k"]), by: names(&["i"]) };
        assert_eq!(cols(&predict_cmds(&[top])), ["i:int", "k:string", "count:bigint"]);
        let dedup = Cmd::Dedup { count: Some(2), fields: names(&["k", "i"]), keepempty: true };
        assert!(predict_cmds(&[Cmd::Head(3, Some(1)), dedup.clone()]).result.is_ok());
        let bad = Cmd::Dedup { count: None, fields: names(&["nope"]), keepempty: false };
        assert!(predict_cmds(&[bad]).result.is_err());
    }

    #[test]
    fn sequence_sites_fire_on_their_pairs() {
        let bugs = |q: &[Cmd]| predict_cmds(q).bugs().map(String::from).collect::<Vec<_>>();
        let f = |ns: &[&str]| Cmd::Fields(names(ns));
        // Offset past what the first head left (2 > 1); an offset equal to it is fine; stats resets.
        assert_eq!(bugs(&[Cmd::Head(1, None), Cmd::Head(6, Some(2))]), ["limit-offset-exceeds-prior-limit"]);
        assert!(bugs(&[Cmd::Head(2, None), Cmd::Head(3, Some(2))]).is_empty());
        let count = Cmd::Stats(vec![(Expr::Call("count".into(), vec![]), "c".into())], names(&["k"]));
        assert!(bugs(&[Cmd::Head(1, None), count, Cmd::Head(6, Some(2))]).is_empty());
        // rename straight after dedup, behind a projection; a plain source dedup is fine.
        let dedup = Cmd::Dedup { count: None, fields: names(&["k"]), keepempty: false };
        let ren = Cmd::Rename(vec![("i".into(), "r".into())]);
        assert_eq!(bugs(&[f(&["k", "i"]), dedup.clone(), ren.clone()]), ["rename-after-dedup-dropped"]);
        assert!(bugs(&[dedup, ren]).is_empty());
    }
}
