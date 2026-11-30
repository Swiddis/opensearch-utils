//! Executable type spec for a PPL subset: types, the function registry, the pipeline AST,
//! and the schema-transfer rules for each command. The spec is the oracle; it never
//! talks to the engine.

pub mod ppl;

use serde::Deserialize;
use std::{collections::BTreeMap, fmt, fs, path::Path};

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Ty {
    Int,
    Bigint,
    Double,
    Str,
    Bool,
    Ts,
}

impl Ty {
    pub const ALL: [Ty; 6] = [Ty::Int, Ty::Bigint, Ty::Double, Ty::Str, Ty::Bool, Ty::Ts];

    /// Name used in the `_plugins/_ppl` response schema and in registry files.
    pub fn wire(self) -> &'static str {
        match self {
            Ty::Int => "int",
            Ty::Bigint => "bigint",
            Ty::Double => "double",
            Ty::Str => "string",
            Ty::Bool => "boolean",
            Ty::Ts => "timestamp",
        }
    }

    pub fn parse(s: &str) -> Option<Ty> {
        Ty::ALL.into_iter().find(|t| t.wire() == s)
    }

    /// Registry argument classes: a concrete type, or `integral` / `numeric` / `any`.
    pub fn in_class(self, class: &str) -> bool {
        match class {
            "any" => true,
            "integral" => matches!(self, Ty::Int | Ty::Bigint),
            "numeric" => matches!(self, Ty::Int | Ty::Bigint | Ty::Double),
            c => Ty::parse(c) == Some(self),
        }
    }
}

// ---------- values (refinements) ----------
//
// Types describe columns; refinements describe the values in them. The spec tracks, per column,
// the exact set of non-null values that may occur (known for fixture columns and literals, `Top`
// once a function computes something). Value checks on signatures (`[[sig.check]]`) use these sets
// to predict data-dependent outcomes. Refinements never enter signature matching or schema comparison.

#[derive(Clone, Debug, PartialEq)]
pub enum V {
    S(String),
    I(i64),
    F(f64),
    B(bool),
}

/// The non-null values an expression may take. `Exact` lists them all; `Top` means unknown.
#[derive(Clone, Debug, PartialEq)]
pub enum Vals {
    Top,
    Exact(Vec<V>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tri {
    Yes,
    No,
    Unknown,
}

/// Value predicates usable as `requires` in a signature check.
pub const PREDICATES: &[&str] = &["numeric-string", "nonneg", "positive", "nonzero", "timestamp-string"];

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Three-valued on purpose: only clearly-valid and clearly-invalid values give a definite answer,
/// so engine parser quirks (`1e3`, `" 12"`, `NaN`) land on Unknown instead of a wrong prediction.
pub fn pred(name: &str, v: &V) -> Tri {
    let any_digit = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
    match (name, v) {
        ("numeric-string", V::S(s)) => {
            let body = s.strip_prefix('-').unwrap_or(s);
            let mut parts = body.splitn(2, '.');
            let (a, b) = (parts.next().unwrap_or(""), parts.next());
            if digits(a) && b.is_none_or(digits) {
                Tri::Yes
            } else if !any_digit(s) {
                Tri::No
            } else {
                Tri::Unknown
            }
        }
        ("nonneg", V::I(i)) => if *i >= 0 { Tri::Yes } else { Tri::No },
        ("nonneg", V::F(f)) => if *f >= 0.0 { Tri::Yes } else { Tri::No },
        ("positive", V::I(i)) => if *i > 0 { Tri::Yes } else { Tri::No },
        ("positive", V::F(f)) => if *f > 0.0 { Tri::Yes } else { Tri::No },
        ("nonzero", V::I(i)) => if *i != 0 { Tri::Yes } else { Tri::No },
        ("timestamp-string", V::S(s)) => {
            let b = s.as_bytes();
            let shape = b.len() == 19
                && b.iter().enumerate().all(|(i, c)| match i {
                    4 | 7 => *c == b'-',
                    10 => *c == b' ',
                    13 | 16 => *c == b':',
                    _ => c.is_ascii_digit(),
                });
            if shape { Tri::Yes } else if !any_digit(s) { Tri::No } else { Tri::Unknown }
        }
        _ => Tri::Unknown,
    }
}

// ---------- registry ----------

#[derive(Deserialize, Clone, Debug)]
pub struct Sig {
    pub args: Vec<String>,
    /// Concrete type, or `arg0` (same type as the first argument).
    pub returns: String,
    /// Id of a record in `registry/bugs/` describing how the engine deviates on this signature.
    #[serde(default)]
    pub bug: Option<String>,
    /// A data-dependent 4xx is acceptable and the spec can't predict it (e.g. overflow).
    /// Prefer a `check` when the condition is a property of an argument's values.
    #[serde(default)]
    pub may_fail: bool,
    /// Value-level requirements on arguments. See `registry/README.md`.
    #[serde(default)]
    pub check: Vec<Check>,
}

/// A value requirement on one argument, and what the engine should do when a value violates it.
#[derive(Deserialize, Clone, Debug)]
pub struct Check {
    /// 0-based argument index.
    pub arg: usize,
    /// One of `PREDICATES`.
    pub requires: String,
    /// Intended behaviour on a violating value: `null-row` (that row's result is null, the query
    /// succeeds) or `reject-4xx` (the query fails with a 4xx).
    pub on_invalid: String,
    /// Bug the engine shows on violating values (instead of `on_invalid`), limited by `bug_when`.
    #[serde(default)]
    pub bug: Option<String>,
    /// `any`, `constant` (the argument has no field references, so it's constant-folded at plan
    /// time), or `filter` (the call is inside a `where` condition).
    #[serde(default = "any_ctx")]
    pub bug_when: String,
}

fn any_ctx() -> String {
    "any".into()
}

impl Sig {
    pub fn ret(&self, args: &[Ty]) -> Ty {
        match self.returns.as_str() {
            "arg0" => args[0],
            r => Ty::parse(r).expect("validated at load"),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Func {
    #[serde(skip)]
    pub name: String,
    /// Render template with `{0}`, `{1}`… placeholders; defaults to `name({0}, {1}, …)`.
    #[serde(default)]
    pub template: Option<String>,
    pub sig: Vec<Sig>,
}

/// One known engine deviation (`registry/bugs/<id>.toml`). Sites (signatures, command rules)
/// point here by id, so notes, issue links and repros live in exactly one place.
#[derive(Deserialize, Clone, Debug)]
pub struct Bug {
    #[serde(skip)]
    pub id: String,
    pub title: String,
    /// Key into `[families]` in `registry/taxonomy.toml`.
    pub family: String,
    /// Key into `[kinds]` in `registry/taxonomy.toml` (observable behaviour + severity).
    pub kind: String,
    /// GitHub issue numbers in opensearch-project/sql. Empty = not filed yet.
    #[serde(default)]
    pub gh: Vec<u32>,
    /// `confirmed` (it's a bug) or `needs-decision` (intent unclear, e.g. leniency).
    #[serde(default = "confirmed")]
    pub triage: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub repro: Vec<Repro>,
}

fn confirmed() -> String {
    "confirmed".into()
}

#[derive(Deserialize, Clone, Debug)]
pub struct Repro {
    /// Runs against the fixture index (`ppl::INDEX`).
    pub query: String,
    /// Outcome class the bug shows today: `200`, `4xx` or `5xx`. Defaults from the kind.
    #[serde(default)]
    pub expect: Option<String>,
}

impl Bug {
    pub fn expect(&self, r: &Repro) -> String {
        r.expect.clone().unwrap_or_else(|| {
            match self.kind.as_str() {
                "lenient" => "200",
                "wrong-rejection" => "4xx",
                _ => "5xx",
            }
            .into()
        })
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Kind {
    /// 1 = most severe.
    pub severity: u8,
    pub description: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Family {
    pub title: String,
    pub mechanism: String,
    #[serde(default)]
    pub fix_point: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Taxonomy {
    pub kinds: BTreeMap<String, Kind>,
    pub families: BTreeMap<String, Family>,
}

/// Bug kinds the spec can model at a site; other kinds are repro-only for now.
pub const SITE_KINDS: &[&str] = &["lenient", "server-error", "wrong-rejection", "wrong-result", "wrong-type"];

/// Bug sites that live in spec code rather than in a registry file: (bug id, where).
pub const CODE_SITES: &[(&str, &str)] = &[
    ("stats-then-count", "command stats: global stats (via eval/fields) then stats of only zero-arg aggs"),
    ("logical-non-boolean", "command where: non-boolean condition"),
    ("eval-self-assign-rename", "command eval: x = x"),
    ("stats-duplicate-agg-alias", "command stats: two identical aggregation calls"),
    ("dc-not-null-type-mismatch", "command stats: dc over a constant/global-agg column, with 2+ aggregations"),
];

/// Commands the spec models (used by `report gaps`).
pub const COMMANDS: &[&str] = &["where", "eval", "stats", "sort", "fields"];

pub struct Registry {
    pub functions: BTreeMap<String, Func>,
    pub aggregations: BTreeMap<String, Func>,
    pub bugs: BTreeMap<String, Bug>,
    pub taxonomy: Taxonomy,
}

fn load_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> BTreeMap<String, T> {
    let mut m = BTreeMap::new();
    for e in fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "toml") {
            let v = toml::from_str(&fs::read_to_string(&p).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            m.insert(p.file_stem().unwrap().to_str().unwrap().to_string(), v);
        }
    }
    m
}

impl Registry {
    /// Loads and cross-validates the registry; panics with the offending file on any error.
    pub fn load(root: &Path) -> Registry {
        let r = root.join("registry");
        let mut functions: BTreeMap<String, Func> = load_dir(&r.join("functions"));
        let mut aggregations: BTreeMap<String, Func> = load_dir(&r.join("aggregations"));
        let mut bugs: BTreeMap<String, Bug> = load_dir(&r.join("bugs"));
        let taxonomy: Taxonomy = toml::from_str(&fs::read_to_string(r.join("taxonomy.toml")).unwrap())
            .unwrap_or_else(|e| panic!("taxonomy.toml: {e}"));
        for (id, b) in &mut bugs {
            b.id = id.clone();
            assert!(taxonomy.families.contains_key(&b.family), "bugs/{id}.toml: unknown family {}", b.family);
            assert!(taxonomy.kinds.contains_key(&b.kind), "bugs/{id}.toml: unknown kind {}", b.kind);
            assert!(matches!(b.triage.as_str(), "confirmed" | "needs-decision"), "bugs/{id}.toml: bad triage");
            for rp in &b.repro {
                assert!(matches!(b.expect(rp).as_str(), "200" | "4xx" | "5xx"), "bugs/{id}.toml: bad expect");
            }
        }
        let site_ok = |id: &str, at: &str| {
            let b = bugs.get(id).unwrap_or_else(|| panic!("{at}: unknown bug {id}"));
            assert!(SITE_KINDS.contains(&b.kind.as_str()), "{at}: bug {id} has kind {}, not modelable at a site", b.kind);
        };
        for (dir, m) in [("functions", &mut functions), ("aggregations", &mut aggregations)] {
            for (name, f) in m.iter_mut() {
                f.name = name.clone();
                for s in &f.sig {
                    let at = format!("{dir}/{name}.toml");
                    assert!(s.returns == "arg0" || Ty::parse(&s.returns).is_some(), "{at}: bad returns {s:?}");
                    if let Some(b) = &s.bug {
                        site_ok(b, &at);
                    }
                    for c in &s.check {
                        assert!(c.arg < s.args.len(), "{at}: check arg {} out of range {s:?}", c.arg);
                        assert!(PREDICATES.contains(&c.requires.as_str()), "{at}: unknown predicate {}", c.requires);
                        assert!(matches!(c.on_invalid.as_str(), "null-row" | "reject-4xx"), "{at}: bad on_invalid {}", c.on_invalid);
                        assert!(matches!(c.bug_when.as_str(), "any" | "constant" | "filter"), "{at}: bad bug_when {}", c.bug_when);
                        if let Some(b) = &c.bug {
                            site_ok(b, &at);
                        }
                    }
                }
            }
        }
        for (b, at) in CODE_SITES {
            site_ok(b, at);
        }
        Registry { functions, aggregations, bugs, taxonomy }
    }

    /// Every place the spec points at a bug: (bug id, human-readable site).
    pub fn sites(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        for (kind, m) in [("fn", &self.functions), ("agg", &self.aggregations)] {
            for f in m.values() {
                for s in &f.sig {
                    if let Some(b) = &s.bug {
                        out.push((b.clone(), format!("{kind} {}({})", f.name, s.args.join(", "))));
                    }
                    for c in &s.check {
                        if let Some(b) = &c.bug {
                            let at = format!("{kind} {}({}) arg {} fails {} [{}]", f.name, s.args.join(", "), c.arg, c.requires, c.bug_when);
                            out.push((b.clone(), at));
                        }
                    }
                }
            }
        }
        out.extend(CODE_SITES.iter().map(|(b, at)| (b.to_string(), at.to_string())));
        out
    }

    pub fn default_root() -> Registry {
        Registry::load(Path::new(env!("CARGO_MANIFEST_DIR")))
    }
}

// ---------- AST ----------

#[derive(Clone, Debug)]
pub enum Expr {
    Field(String),
    Int(i64),
    Double(String),
    Str(String),
    Bool(bool),
    Call(String, Vec<Expr>),
}

#[derive(Clone, Debug)]
pub enum Cmd {
    Where(Expr),
    Eval(Vec<(String, Expr)>),
    /// (aggregation call, alias), group-by fields
    Stats(Vec<(Expr, String)>, Vec<String>),
    Sort(Vec<(String, bool)>),
    Fields(Vec<String>),
}

pub struct Pipeline<'r> {
    pub index: String,
    pub cmds: Vec<Cmd>,
    pub reg: &'r Registry,
}

fn render_expr(e: &Expr, reg: &Registry, f: &mut String) {
    match e {
        Expr::Field(n) => f.push_str(n),
        Expr::Int(i) => f.push_str(&i.to_string()),
        Expr::Double(d) => f.push_str(d),
        Expr::Str(s) => f.push_str(&format!("'{s}'")),
        Expr::Bool(b) => f.push_str(&b.to_string()),
        Expr::Call(name, args) => {
            let func = reg.functions.get(name).or_else(|| reg.aggregations.get(name)).unwrap();
            let args: Vec<String> = args
                .iter()
                .map(|a| {
                    let mut s = String::new();
                    render_expr(a, reg, &mut s);
                    s
                })
                .collect();
            match &func.template {
                Some(t) => {
                    let mut out = t.clone();
                    for (i, a) in args.iter().enumerate() {
                        out = out.replace(&format!("{{{i}}}"), a);
                    }
                    f.push_str(&out);
                }
                None => f.push_str(&format!("{name}({})", args.join(", "))),
            }
        }
    }
}

impl fmt::Display for Pipeline<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ex = |e: &Expr| {
            let mut s = String::new();
            render_expr(e, self.reg, &mut s);
            s
        };
        write!(f, "source={}", self.index)?;
        for c in &self.cmds {
            let s = match c {
                Cmd::Where(e) => format!("where {}", ex(e)),
                Cmd::Eval(asg) => format!(
                    "eval {}",
                    asg.iter().map(|(n, e)| format!("{n} = {}", ex(e))).collect::<Vec<_>>().join(", ")
                ),
                Cmd::Stats(aggs, by) => {
                    let a: Vec<String> = aggs.iter().map(|(e, n)| format!("{} as {n}", ex(e))).collect();
                    let mut s = format!("stats {}", a.join(", "));
                    if !by.is_empty() {
                        s += &format!(" by {}", by.join(", "));
                    }
                    s
                }
                Cmd::Sort(keys) => format!(
                    "sort {}",
                    keys.iter().map(|(k, asc)| if *asc { k.clone() } else { format!("-{k}") }).collect::<Vec<_>>().join(", ")
                ),
                Cmd::Fields(fs) => format!("fields {}", fs.join(", ")),
            };
            write!(f, " | {s}")?;
        }
        Ok(())
    }
}

// ---------- typing judgment ----------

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

    pub fn matches(&self, observed: &[(String, String)]) -> bool {
        let mut want: Vec<(String, String)> =
            self.cols.iter().map(|(n, t)| (n.clone(), t.wire().to_string())).collect();
        let mut got = observed.to_vec();
        if !self.ordered {
            want.sort();
            got.sort();
        }
        want == got
    }
}

/// Registry facts a query relies on, used to classify its outcome. Vectors hold bug ids.
#[derive(Default, Debug, Clone)]
pub struct Facts {
    /// Bugs where the engine accepts what the spec rejects.
    pub lenient: Vec<String>,
    /// Bugs where the engine 5xx's.
    pub crash: Vec<String>,
    /// Bugs where the engine 4xx's on what the spec accepts.
    pub rejects: Vec<String>,
    /// Bugs whose effect the spec doesn't model (wrong values, names or types): any outcome is
    /// attributed to them.
    pub other: Vec<String>,
    pub may_fail: bool,
}

impl Facts {
    pub fn hit(&mut self, reg: &Registry, bug: &str) {
        let v = match reg.bugs[bug].kind.as_str() {
            "lenient" => &mut self.lenient,
            "wrong-rejection" => &mut self.rejects,
            "server-error" => &mut self.crash,
            _ => &mut self.other,
        };
        if !v.iter().any(|b| b == bug) {
            v.push(bug.to_string());
        }
    }

    pub fn bugs(&self) -> impl Iterator<Item = &String> {
        self.lenient.iter().chain(&self.crash).chain(&self.rejects).chain(&self.other)
    }
}

/// Where an expression sits, for value checks.
#[derive(Clone, Copy, Default, Debug)]
pub struct Ctx {
    /// Inside a `where` condition.
    pub filter: bool,
    /// Under `and`/`or`, which may short-circuit, so an argument isn't definitely evaluated.
    pub guarded: bool,
}

/// No field references anywhere: the engine may constant-fold it at plan time.
pub fn is_const(e: &Expr) -> bool {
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
pub enum Verdict {
    /// Every value satisfies the check.
    Valid,
    /// A violating value definitely reaches the call.
    Invalid,
    /// It might, or the spec can't tell.
    Maybe,
}

pub fn judge(c: &Check, arg: &Expr, env: &Schema, ctx: Ctx) -> Verdict {
    let Vals::Exact(vs) = vals_of(arg, env) else { return Verdict::Maybe };
    let tris: Vec<Tri> = vs.iter().map(|v| pred(&c.requires, v)).collect();
    if tris.iter().all(|t| *t == Tri::Yes) {
        Verdict::Valid
    } else if tris.contains(&Tri::No) && env.all_rows && !ctx.guarded {
        Verdict::Invalid
    } else {
        Verdict::Maybe
    }
}

pub fn type_expr(
    e: &Expr,
    env: &Schema,
    reg: &Registry,
    funcs: &BTreeMap<String, Func>,
    facts: &mut Facts,
    ctx: Ctx,
) -> Result<Ty, String> {
    match e {
        Expr::Field(n) => env.get(n).ok_or_else(|| format!("unknown field {n}")),
        Expr::Int(_) => Ok(Ty::Int), // note int + int widens to bigint (see add.toml)
        Expr::Double(_) => Ok(Ty::Double),
        Expr::Str(_) => Ok(Ty::Str),
        Expr::Bool(_) => Ok(Ty::Bool),
        Expr::Call(name, args) => {
            let f = funcs.get(name).ok_or_else(|| format!("unknown function {name}"))?;
            let inner = Ctx { guarded: ctx.guarded || matches!(name.as_str(), "and" | "or"), ..ctx };
            let tys = args
                .iter()
                .map(|a| type_expr(a, env, reg, funcs, facts, inner))
                .collect::<Result<Vec<_>, _>>()?;
            let sig = f
                .sig
                .iter()
                .find(|s| s.args.len() == tys.len() && s.args.iter().zip(&tys).all(|(c, t)| t.in_class(c)))
                .ok_or_else(|| {
                    format!("{name}({}) has no signature", tys.iter().map(|t| t.wire()).collect::<Vec<_>>().join(", "))
                })?;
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
                let applies = match c.bug_when.as_str() {
                    "constant" => is_const(a),
                    "filter" => ctx.filter,
                    _ => true,
                };
                if let (Some(b), true) = (&c.bug, applies) {
                    facts.hit(reg, b);
                }
                if c.on_invalid == "reject-4xx" {
                    match v {
                        Verdict::Invalid => return Err(format!("{name}: argument {} fails {}", c.arg, c.requires)),
                        _ => facts.may_fail = true,
                    }
                }
            }
            Ok(sig.ret(&tys))
        }
    }
}

/// Schema transfer for one command. `Err` means the spec predicts a 4xx (ill-typed, or a
/// `reject-4xx` check that definitely fails).
pub fn step(cmd: &Cmd, env: &Schema, reg: &Registry, facts: &mut Facts) -> Result<Schema, String> {
    let need = |n: &str| env.get(n).ok_or_else(|| format!("unknown field {n}"));
    let plain = Ctx::default();
    match cmd {
        Cmd::Where(e) => match type_expr(e, env, reg, &reg.functions, facts, Ctx { filter: true, ..plain })? {
            // Filtering keeps value sets as upper bounds but drops the guarantee that they occur.
            // A literal `where false` folds to an empty Values, which trips stats-then-count like a
            // global stats does, so it sets global_agg.
            Ty::Bool => Ok(Schema { global_agg: matches!(e, Expr::Bool(false)), all_rows: false, ..env.clone() }),
            t => {
                facts.hit(reg, "logical-non-boolean");
                Err(format!("where condition is {}", t.wire()))
            }
        },
        Cmd::Eval(asg) => {
            let mut out = env.clone();
            for (n, e) in asg {
                if matches!(e, Expr::Field(f) if f == n) {
                    facts.hit(reg, "eval-self-assign-rename");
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
                facts.hit(reg, "stats-then-count");
            }
            // NOT NULL inputs: a constant eval column (a single-literal value set) or any column
            // after a global stats.
            let not_null = |e: &Expr| match e {
                Expr::Field(n) => env.global_agg || matches!(env.vals(n), Vals::Exact(v) if v.len() == 1),
                _ => false,
            };
            let dc_not_null = aggs.iter().any(|(e, _)| matches!(e, Expr::Call(f, a) if f == "dc" && a.iter().any(not_null)));
            if dc_not_null && aggs.len() >= 2 {
                facts.hit(reg, "dc-not-null-type-mismatch");
            }
            let calls: Vec<String> = aggs.iter().map(|(e, _)| format!("{e:?}")).collect();
            if calls.iter().enumerate().any(|(i, c)| calls[..i].contains(c)) {
                facts.hit(reg, "stats-duplicate-agg-alias");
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
            let cols = fs.iter().map(|f| Ok((f.clone(), need(f)?))).collect::<Result<_, String>>()?;
            Ok(Schema { cols, ordered: true, ..env.clone() })
        }
    }
}

pub fn check(p: &Pipeline, source: &Schema) -> (Result<Schema, String>, Facts) {
    let mut facts = Facts::default();
    let mut env = source.clone();
    for c in &p.cmds {
        match step(c, &env, p.reg, &mut facts) {
            Ok(s) => env = s,
            Err(e) => return (Err(e), facts),
        }
    }
    (Ok(env), facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicates_are_three_valued() {
        let s = |x: &str| V::S(x.into());
        for (p, v, want) in [
            ("numeric-string", s("42"), Tri::Yes),
            ("numeric-string", s("-3.5"), Tri::Yes),
            ("numeric-string", s("abc"), Tri::No),
            ("numeric-string", s(""), Tri::No),
            ("numeric-string", s(" 12"), Tri::Unknown), // engine parser quirks stay unpredicted
            ("numeric-string", s("1e3"), Tri::Unknown),
            ("nonneg", V::I(0), Tri::Yes),
            ("nonneg", V::I(-1), Tri::No),
            ("timestamp-string", s("2024-01-01 00:00:00"), Tri::Yes),
            ("timestamp-string", s("x"), Tri::No),
            ("timestamp-string", s("2024-01-01"), Tri::Unknown),
        ] {
            assert_eq!(pred(p, &v), want, "{p}({v:?})");
        }
    }

    fn verdict(q: &[Cmd]) -> (Result<Schema, String>, Facts) {
        let reg = Registry::default_root();
        let p = Pipeline { index: ppl::INDEX.into(), cmds: q.to_vec(), reg: &reg };
        check(&p, &ppl::source_schema())
    }

    fn call(f: &str, args: Vec<Expr>) -> Expr {
        Expr::Call(f.into(), args)
    }

    #[test]
    fn checks_predict_definite_and_maybe_outcomes() {
        let sub = |len: i64| call("substring", vec![Expr::Field("k".into()), Expr::Int(1), Expr::Int(len)]);
        let ev = |e: Expr| Cmd::Eval(vec![("x".into(), e)]);
        let filter = Cmd::Where(call("gt", vec![Expr::Field("i".into()), Expr::Int(100)]));

        // reject-4xx with a definitely-invalid constant on all rows: spec predicts 4xx, bug site hit.
        let (r, f) = verdict(&[ev(sub(-1))]);
        assert!(r.is_err() && f.crash == ["substring-negative-length"] && !f.may_fail);
        // Valid constant: no uncertainty at all.
        let (r, f) = verdict(&[ev(sub(2))]);
        assert!(r.is_ok() && f.crash.is_empty() && !f.may_fail);
        // After a filter the rows may be gone: 4xx becomes a maybe.
        let (r, f) = verdict(&[filter.clone(), ev(sub(-1))]);
        assert!(r.is_ok() && f.may_fail);

        // null-row coercion: field k holds non-numeric strings, kn only numeric ones. Neither changes
        // the predicted outcome; only floor on a constant hits the fold bug.
        let plus = |a: Expr| call("add", vec![a, Expr::Int(1)]);
        for e in [plus(Expr::Field("k".into())), plus(Expr::Field("kn".into())), plus(Expr::Str("x".into()))] {
            let (r, f) = verdict(&[ev(e)]);
            assert!(r.is_ok() && f.bugs().next().is_none() && !f.may_fail);
        }
        let (_, f) = verdict(&[ev(call("floor", vec![Expr::Str("x".into())]))]);
        assert_eq!(f.rejects, ["string-literal-fold-throws"]);
        let (_, f) = verdict(&[ev(call("floor", vec![Expr::Field("k".into())]))]);
        assert!(f.rejects.is_empty());

        // Invalid timestamp string: a definite reject-4xx, and its 5xx bug site is hit in any context.
        let cmp = call("gt", vec![Expr::Field("ts".into()), Expr::Str("x".into())]);
        for c in [ev(cmp.clone()), Cmd::Where(cmp)] {
            let (r, f) = verdict(&[c]);
            assert!(r.is_err() && f.crash == ["timestamp-string-runtime"]);
        }
        // A valid one is clean.
        let ok = call("gt", vec![Expr::Field("ts".into()), Expr::Str("2024-01-01 00:00:00".into())]);
        let (r, f) = verdict(&[Cmd::Where(ok)]);
        assert!(r.is_ok() && f.bugs().next().is_none() && !f.may_fail);
    }
}
