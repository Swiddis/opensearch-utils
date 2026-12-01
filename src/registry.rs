//! The spec's data (`registry/`): signatures, bugs, taxonomy. Every closed set of names is an
//! enum, so serde rejects bad files; `load` only checks cross-references.

use crate::outcome::OutcomeClass;
use crate::ty::{ArgClass, Predicate, Ty};
use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path, sync::OnceLock};

/// What a signature returns: a concrete type, or `arg0` (same type as the first argument).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize)]
#[serde(try_from = "String")]
pub enum Returns {
    Arg0,
    Is(Ty),
}

impl TryFrom<String> for Returns {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        match s.as_str() {
            "arg0" => Ok(Returns::Arg0),
            t => Ty::parse(t).map(Returns::Is).ok_or_else(|| format!("unknown return type {t:?}")),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Sig {
    pub args: Vec<ArgClass>,
    pub returns: Returns,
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

impl Sig {
    pub fn ret(&self, args: &[Ty]) -> Ty {
        match self.returns {
            Returns::Arg0 => args[0],
            Returns::Is(t) => t,
        }
    }
}

string_enum! {
    /// Intended behaviour on a value that violates a check.
    pub enum OnInvalid {
        /// That row's result is null; the query succeeds.
        NullRow = "null-row",
        /// The query fails with a 4xx.
        Reject4xx = "reject-4xx",
    }
}

string_enum! {
    /// When a check's bug shows instead of its `on_invalid` behaviour.
    pub enum BugWhen {
        Any = "any",
        /// The argument has no field references, so it's constant-folded at plan time.
        Constant = "constant",
        /// The call is inside a `where` condition.
        Filter = "filter",
    }
}

impl Default for BugWhen {
    fn default() -> Self {
        BugWhen::Any
    }
}

/// A value requirement on one argument, and what the engine should do when a value violates it.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// 0-based argument index.
    pub arg: usize,
    pub requires: Predicate,
    pub on_invalid: OnInvalid,
    /// Bug the engine shows on violating values (instead of `on_invalid`), limited by `bug_when`.
    #[serde(default)]
    pub bug: Option<String>,
    #[serde(default)]
    pub bug_when: BugWhen,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Func {
    #[serde(skip)]
    pub name: String,
    /// Render template with `{0}`, `{1}`… placeholders; defaults to `name({0}, {1}, …)`.
    #[serde(default)]
    pub template: Option<String>,
    /// Bug the engine shows when it constant-folds this function: with a constant argument, any
    /// `null-row` check inside it that isn't definitely valid hits this bug instead.
    #[serde(default)]
    pub fold_bug: Option<String>,
    pub sig: Vec<Sig>,
}

string_enum! {
    /// Observable behaviour of a bug (`[kinds]` in `taxonomy.toml` adds severity and description).
    pub enum Kind {
        WrongResult = "wrong-result",
        Nondeterministic = "nondeterministic",
        ServerError = "server-error",
        WrongType = "wrong-type",
        BadError = "bad-error",
        WrongRejection = "wrong-rejection",
        Lenient = "lenient",
    }
}

impl Kind {
    /// Whether the spec can model this kind at a site; other kinds are repro-only for now.
    pub fn at_site(self) -> bool {
        !matches!(self, Kind::Nondeterministic | Kind::BadError)
    }

    /// Outcome class a repro of this kind shows, unless the repro says otherwise.
    pub fn default_expect(self) -> OutcomeClass {
        match self {
            Kind::Lenient => OutcomeClass::Ok,
            Kind::WrongRejection => OutcomeClass::ClientError,
            _ => OutcomeClass::ServerError,
        }
    }
}

string_enum! {
    pub enum Triage {
        /// It's a bug.
        Confirmed = "confirmed",
        /// Intent unclear, e.g. leniency.
        NeedsDecision = "needs-decision",
    }
}

impl Default for Triage {
    fn default() -> Self {
        Triage::Confirmed
    }
}

/// One known engine deviation (`registry/bugs/<id>.toml`). Sites (signatures, checks, code sites)
/// point here by id, so notes, issue links and repros live in exactly one place.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Bug {
    #[serde(skip)]
    pub id: String,
    pub title: String,
    /// Key into `[families]` in `registry/taxonomy.toml`.
    pub family: String,
    pub kind: Kind,
    /// GitHub issue numbers in opensearch-project/sql. Empty = not filed yet.
    #[serde(default)]
    pub gh: Vec<u32>,
    #[serde(default)]
    pub triage: Triage,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub repro: Vec<Repro>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Repro {
    /// Runs against the fixture index (`fixture::INDEX`).
    pub query: String,
    /// Outcome class the bug shows today. Defaults from the kind.
    #[serde(default)]
    pub expect: Option<OutcomeClass>,
}

impl Bug {
    pub fn expect(&self, r: &Repro) -> OutcomeClass {
        r.expect.unwrap_or(self.kind.default_expect())
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct KindInfo {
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
    pub kinds: BTreeMap<Kind, KindInfo>,
    pub families: BTreeMap<String, Family>,
}

/// Bug sites that live in spec code (command rules in `spec::step`) rather than in a registry file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CodeSite {
    StatsThenCount,
    LogicalNonBoolean,
    EvalSelfAssignRename,
    StatsDuplicateAggAlias,
    DcNotNullTypeMismatch,
    DcAvgAfterStats,
    HeadOffsetPastLimit,
    RenameAfterDedup,
}

impl CodeSite {
    pub const ALL: &[CodeSite] = &[
        CodeSite::StatsThenCount,
        CodeSite::LogicalNonBoolean,
        CodeSite::EvalSelfAssignRename,
        CodeSite::StatsDuplicateAggAlias,
        CodeSite::DcNotNullTypeMismatch,
        CodeSite::DcAvgAfterStats,
        CodeSite::HeadOffsetPastLimit,
        CodeSite::RenameAfterDedup,
    ];

    /// (bug id, where the rule lives).
    pub fn info(self) -> (&'static str, &'static str) {
        match self {
            CodeSite::StatsThenCount => {
                ("stats-then-count", "command stats: global stats (via eval/fields) then stats of only zero-arg aggs")
            }
            CodeSite::LogicalNonBoolean => ("logical-non-boolean", "command where: non-boolean condition"),
            CodeSite::EvalSelfAssignRename => ("eval-self-assign-rename", "command eval: x = x"),
            CodeSite::StatsDuplicateAggAlias => {
                ("stats-duplicate-agg-alias", "command stats: two identical aggregation calls")
            }
            CodeSite::DcNotNullTypeMismatch => {
                ("dc-not-null-type-mismatch", "command stats: dc over a constant/global-agg column, with 2+ aggregations")
            }
            // Over-approximate: the trigger isn't pinned down, so any stats-then-stats with dc and avg counts.
            CodeSite::DcAvgAfterStats => {
                ("dc-not-null-type-mismatch", "command stats: dc and avg together, after an earlier stats/top/rare")
            }
            CodeSite::HeadOffsetPastLimit => (
                "limit-offset-exceeds-prior-limit",
                "command head: offset larger than what an earlier head left (head 1 | head 6 from 2)",
            ),
            CodeSite::RenameAfterDedup => {
                ("rename-after-dedup-dropped", "command rename: directly after dedup, on a projected (fields/stats) input")
            }
        }
    }

    pub fn bug(self) -> &'static str {
        self.info().0
    }
}

/// Functions the spec treats specially by name (checked to exist at load).
pub const AND: &str = "and";
pub const OR: &str = "or";
pub const DC: &str = "dc";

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
    /// The registry under this crate's root, loaded once.
    pub fn global() -> &'static Registry {
        static R: OnceLock<Registry> = OnceLock::new();
        R.get_or_init(|| Registry::load(Path::new(env!("CARGO_MANIFEST_DIR"))))
    }

    /// Loads and cross-validates the registry; panics with the offending file on any error.
    pub fn load(root: &Path) -> Registry {
        let r = root.join("registry");
        let mut functions: BTreeMap<String, Func> = load_dir(&r.join("functions"));
        let mut aggregations: BTreeMap<String, Func> = load_dir(&r.join("aggregations"));
        let mut bugs: BTreeMap<String, Bug> = load_dir(&r.join("bugs"));
        let taxonomy: Taxonomy = toml::from_str(&fs::read_to_string(r.join("taxonomy.toml")).unwrap())
            .unwrap_or_else(|e| panic!("taxonomy.toml: {e}"));
        for k in Kind::ALL {
            assert!(taxonomy.kinds.contains_key(k), "taxonomy.toml: no [kinds.{k}]");
        }
        for (id, b) in &mut bugs {
            b.id = id.clone();
            assert!(taxonomy.families.contains_key(&b.family), "bugs/{id}.toml: unknown family {}", b.family);
        }
        let site_ok = |id: &str, at: &str| {
            let b = bugs.get(id).unwrap_or_else(|| panic!("{at}: unknown bug {id}"));
            assert!(b.kind.at_site(), "{at}: bug {id} has kind {}, not modelable at a site", b.kind);
        };
        for (dir, m) in [("functions", &mut functions), ("aggregations", &mut aggregations)] {
            for (name, f) in m.iter_mut() {
                f.name = name.clone();
                let at = format!("{dir}/{name}.toml");
                if let Some(b) = &f.fold_bug {
                    site_ok(b, &at);
                }
                for s in &f.sig {
                    if let Some(b) = &s.bug {
                        site_ok(b, &at);
                    }
                    for c in &s.check {
                        assert!(c.arg < s.args.len(), "{at}: check arg {} out of range {s:?}", c.arg);
                        if let Some(b) = &c.bug {
                            site_ok(b, &at);
                        }
                    }
                }
            }
        }
        for s in CodeSite::ALL {
            let (b, at) = s.info();
            site_ok(b, at);
        }
        for f in [AND, OR] {
            assert!(functions.contains_key(f), "registry/functions: missing {f}.toml (the spec relies on it)");
        }
        assert!(aggregations.contains_key(DC), "registry/aggregations: missing {DC}.toml (the spec relies on it)");
        Registry { functions, aggregations, bugs, taxonomy }
    }

    /// Every place the spec points at a bug: (bug id, human-readable site).
    pub fn sites(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        for (kind, m) in [("fn", &self.functions), ("agg", &self.aggregations)] {
            for f in m.values() {
                if let Some(b) = &f.fold_bug {
                    out.push((b.clone(), format!("{kind} {}: null-row check inside a constant argument", f.name)));
                }
                for s in &f.sig {
                    let args = s.args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                    if let Some(b) = &s.bug {
                        out.push((b.clone(), format!("{kind} {}({args})", f.name)));
                    }
                    for c in &s.check {
                        if let Some(b) = &c.bug {
                            let at = format!("{kind} {}({args}) arg {} fails {} [{}]", f.name, c.arg, c.requires, c.bug_when);
                            out.push((b.clone(), at));
                        }
                    }
                }
            }
        }
        out.extend(CodeSite::ALL.iter().map(|s| (s.bug().to_string(), s.info().1.to_string())));
        out
    }
}
