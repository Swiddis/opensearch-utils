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

// ---------- registry ----------

#[derive(Deserialize, Clone, Debug)]
pub struct Sig {
    pub args: Vec<String>,
    /// Concrete type, or `arg0` (same type as the first argument).
    pub returns: String,
    /// Id of a record in `registry/bugs/` describing how the engine deviates on this signature.
    #[serde(default)]
    pub bug: Option<String>,
    /// Data-dependent runtime 4xx is acceptable (e.g. casting arbitrary strings).
    #[serde(default)]
    pub may_fail: bool,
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
        r.expect.clone().unwrap_or_else(|| if self.kind == "lenient" { "200" } else { "5xx" }.into())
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
pub const SITE_KINDS: &[&str] = &["lenient", "server-error"];

/// Bug sites that live in spec code rather than in a registry file: (bug id, where).
pub const CODE_SITES: &[(&str, &str)] = &[
    ("stats-then-count", "command stats: global stats (via eval/fields) then stats of only zero-arg aggs"),
    ("logical-non-boolean", "command where: non-boolean condition"),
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
    /// Output of a global (no `by`) stats, carried through eval/fields. See bug `stats-then-count`.
    pub global_agg: bool,
}

impl Schema {
    pub fn get(&self, n: &str) -> Option<Ty> {
        self.cols.iter().find(|(c, _)| c == n).map(|(_, t)| *t)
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
    pub lenient: Vec<String>,
    pub crash: Vec<String>,
    pub may_fail: bool,
}

impl Facts {
    pub fn hit(&mut self, reg: &Registry, bug: &str) {
        let v = if reg.bugs[bug].kind == "lenient" { &mut self.lenient } else { &mut self.crash };
        if !v.iter().any(|b| b == bug) {
            v.push(bug.to_string());
        }
    }

    pub fn bugs(&self) -> impl Iterator<Item = &String> {
        self.lenient.iter().chain(&self.crash)
    }
}

pub fn type_expr(
    e: &Expr,
    env: &Schema,
    reg: &Registry,
    funcs: &BTreeMap<String, Func>,
    facts: &mut Facts,
) -> Result<Ty, String> {
    match e {
        Expr::Field(n) => env.get(n).ok_or_else(|| format!("unknown field {n}")),
        Expr::Int(_) => Ok(Ty::Int), // note int + int widens to bigint (see add.toml)
        Expr::Double(_) => Ok(Ty::Double),
        Expr::Str(_) => Ok(Ty::Str),
        Expr::Bool(_) => Ok(Ty::Bool),
        Expr::Call(name, args) => {
            let f = funcs.get(name).ok_or_else(|| format!("unknown function {name}"))?;
            let tys = args.iter().map(|a| type_expr(a, env, reg, funcs, facts)).collect::<Result<Vec<_>, _>>()?;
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
            Ok(sig.ret(&tys))
        }
    }
}

/// Schema transfer for one command. `Err` means the spec says the query is ill-typed.
pub fn step(cmd: &Cmd, env: &Schema, reg: &Registry, facts: &mut Facts) -> Result<Schema, String> {
    let need = |n: &str| env.get(n).ok_or_else(|| format!("unknown field {n}"));
    match cmd {
        Cmd::Where(e) => match type_expr(e, env, reg, &reg.functions, facts)? {
            Ty::Bool => Ok(Schema { global_agg: false, ..env.clone() }),
            t => {
                facts.hit(reg, "logical-non-boolean");
                Err(format!("where condition is {}", t.wire()))
            }
        },
        Cmd::Eval(asg) => {
            let mut out = env.clone();
            for (n, e) in asg {
                let t = type_expr(e, &out, reg, &reg.functions, facts)?;
                // Overwriting an existing column moves it to the end.
                out.cols.retain(|(c, _)| c != n);
                out.cols.push((n.clone(), t));
            }
            Ok(out)
        }
        Cmd::Stats(aggs, by) => {
            let mut cols = vec![];
            for (e, alias) in aggs {
                cols.push((alias.clone(), type_expr(e, env, reg, &reg.aggregations, facts)?));
            }
            for b in by {
                cols.push((b.clone(), need(b)?));
            }
            let zero_arg = aggs.iter().all(|(e, _)| matches!(e, Expr::Call(_, a) if a.is_empty()));
            if env.global_agg && by.is_empty() && zero_arg {
                facts.hit(reg, "stats-then-count");
            }
            Ok(Schema { cols, ordered: true, global_agg: by.is_empty() })
        }
        Cmd::Sort(keys) => {
            for (k, _) in keys {
                need(k)?;
            }
            Ok(Schema { global_agg: false, ..env.clone() })
        }
        Cmd::Fields(fs) => {
            let cols = fs.iter().map(|f| Ok((f.clone(), need(f)?))).collect::<Result<_, String>>()?;
            Ok(Schema { cols, ordered: true, global_agg: env.global_agg })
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
