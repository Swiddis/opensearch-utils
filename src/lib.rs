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
    /// `lenient`: engine accepts this today but the spec says it should be a 4xx.
    /// `5xx`: engine 500s today on this signature.
    #[serde(default)]
    pub bug: Option<String>,
    #[serde(default)]
    pub note: String,
    /// Data-dependent runtime 4xx is acceptable (e.g. casting arbitrary strings).
    #[serde(default)]
    pub may_fail: bool,
    /// Minimal query exhibiting the bug; `known_bugs_reproduce` checks it still behaves as recorded,
    /// so fixes get noticed and the registry entry promoted.
    #[serde(default)]
    pub repro: Option<String>,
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

pub struct Registry {
    pub functions: BTreeMap<String, Func>,
    pub aggregations: BTreeMap<String, Func>,
}

impl Registry {
    pub fn load(root: &Path) -> Registry {
        let dir = |d: &str| -> BTreeMap<String, Func> {
            let mut m = BTreeMap::new();
            for e in fs::read_dir(root.join(d)).unwrap() {
                let p = e.unwrap().path();
                let name = p.file_stem().unwrap().to_str().unwrap().to_string();
                let mut f: Func = toml::from_str(&fs::read_to_string(&p).unwrap())
                    .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
                for s in &f.sig {
                    let ok_ret = s.returns == "arg0" || Ty::parse(&s.returns).is_some();
                    let ok_bug = matches!(s.bug.as_deref(), None | Some("lenient") | Some("5xx"));
                    assert!(ok_ret && ok_bug, "{}: bad sig {s:?}", p.display());
                }
                f.name = name.clone();
                m.insert(name, f);
            }
            m
        };
        Registry { functions: dir("registry/functions"), aggregations: dir("registry/aggregations") }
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

/// Registry facts a query relies on, used to classify its outcome.
#[derive(Default, Debug, Clone)]
pub struct Facts {
    pub lenient: Vec<String>,
    pub crash: Vec<String>,
    pub may_fail: bool,
}

pub fn type_expr(e: &Expr, env: &Schema, funcs: &BTreeMap<String, Func>, facts: &mut Facts) -> Result<Ty, String> {
    match e {
        Expr::Field(n) => env.get(n).ok_or_else(|| format!("unknown field {n}")),
        Expr::Int(_) => Ok(Ty::Int), // note int + int widens to bigint (see add.toml)
        Expr::Double(_) => Ok(Ty::Double),
        Expr::Str(_) => Ok(Ty::Str),
        Expr::Bool(_) => Ok(Ty::Bool),
        Expr::Call(name, args) => {
            let f = funcs.get(name).ok_or_else(|| format!("unknown function {name}"))?;
            let tys = args.iter().map(|a| type_expr(a, env, funcs, facts)).collect::<Result<Vec<_>, _>>()?;
            let sig = f
                .sig
                .iter()
                .find(|s| s.args.len() == tys.len() && s.args.iter().zip(&tys).all(|(c, t)| t.in_class(c)))
                .ok_or_else(|| {
                    format!("{name}({}) has no signature", tys.iter().map(|t| t.wire()).collect::<Vec<_>>().join(", "))
                })?;
            let tag = || format!("{name}({}): {}", sig.args.join(", "), sig.note);
            match sig.bug.as_deref() {
                Some("lenient") => facts.lenient.push(tag()),
                Some("5xx") => facts.crash.push(tag()),
                _ => {}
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
        Cmd::Where(e) => match type_expr(e, env, &reg.functions, facts)? {
            Ty::Bool => Ok(env.clone()),
            t => Err(format!("where condition is {}", t.wire())),
        },
        Cmd::Eval(asg) => {
            let mut out = env.clone();
            for (n, e) in asg {
                let t = type_expr(e, &out, &reg.functions, facts)?;
                // Overwriting an existing column moves it to the end.
                out.cols.retain(|(c, _)| c != n);
                out.cols.push((n.clone(), t));
            }
            Ok(out)
        }
        Cmd::Stats(aggs, by) => {
            let mut cols = vec![];
            for (e, alias) in aggs {
                cols.push((alias.clone(), type_expr(e, env, &reg.aggregations, facts)?));
            }
            for b in by {
                cols.push((b.clone(), need(b)?));
            }
            Ok(Schema { cols, ordered: true })
        }
        Cmd::Sort(keys) => {
            for (k, _) in keys {
                need(k)?;
            }
            Ok(env.clone())
        }
        Cmd::Fields(fs) => {
            let cols = fs.iter().map(|f| Ok((f.clone(), need(f)?))).collect::<Result<_, String>>()?;
            Ok(Schema { cols, ordered: true })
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
