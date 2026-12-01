//! The PPL query model: expressions, commands, and rendering to PPL text.

use crate::registry::Registry;
use std::fmt;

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
    /// `fields - a, b`
    FieldsExclude(Vec<String>),
    /// `head N [from M]`
    Head(usize, Option<usize>),
    /// (old, new) pairs
    Rename(Vec<(String, String)>),
    /// `dedup [count] fields [keepempty=true]`
    Dedup { count: Option<usize>, fields: Vec<String>, keepempty: bool },
    /// `top|rare [n] fields [by by]`
    TopRare { rare: bool, n: Option<usize>, fields: Vec<String>, by: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct Query {
    pub index: String,
    pub cmds: Vec<Cmd>,
}

/// Renders calls through their registry `template`, if any.
fn render_expr(e: &Expr, f: &mut String) {
    match e {
        Expr::Field(n) => f.push_str(n),
        Expr::Int(i) => f.push_str(&i.to_string()),
        Expr::Double(d) => f.push_str(d),
        Expr::Str(s) => f.push_str(&format!("'{s}'")),
        Expr::Bool(b) => f.push_str(&b.to_string()),
        Expr::Call(name, args) => {
            let reg = Registry::global();
            let func = reg.functions.get(name).or_else(|| reg.aggregations.get(name)).unwrap();
            let args: Vec<String> = args
                .iter()
                .map(|a| {
                    let mut s = String::new();
                    render_expr(a, &mut s);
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

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ex = |e: &Expr| {
            let mut s = String::new();
            render_expr(e, &mut s);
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
                Cmd::FieldsExclude(fs) => format!("fields - {}", fs.join(", ")),
                Cmd::Head(n, from) => match from {
                    Some(m) => format!("head {n} from {m}"),
                    None => format!("head {n}"),
                },
                Cmd::Rename(rs) => format!(
                    "rename {}",
                    rs.iter().map(|(o, n)| format!("{o} as {n}")).collect::<Vec<_>>().join(", ")
                ),
                Cmd::Dedup { count, fields, keepempty } => format!(
                    "dedup {}{}{}",
                    count.map(|c| format!("{c} ")).unwrap_or_default(),
                    fields.join(", "),
                    if *keepempty { " keepempty=true" } else { "" }
                ),
                Cmd::TopRare { rare, n, fields, by } => format!(
                    "{} {}{}{}",
                    if *rare { "rare" } else { "top" },
                    n.map(|c| format!("{c} ")).unwrap_or_default(),
                    fields.join(", "),
                    if by.is_empty() { String::new() } else { format!(" by {}", by.join(", ")) }
                ),
            };
            write!(f, " | {s}")?;
        }
        Ok(())
    }
}
