//! Engine observations, and judging them against a prediction. Every way an observation can
//! relate to a prediction is a `Bucket`; an `Outcome` counts buckets over repeated runs.

use crate::registry::Kind;
use crate::spec::Prediction;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

string_enum! {
    pub enum OutcomeClass {
        Ok = "200",
        ClientError = "4xx",
        ServerError = "5xx",
    }
}

/// One engine run.
#[derive(Debug, Clone)]
pub enum Obs {
    /// Column (name, wire type) pairs.
    Ok(Vec<(String, String)>),
    Err { status: u16, kind: String, msg: String },
}

/// `Obs::Err` kinds the client synthesizes when the engine didn't answer.
pub const TIMEOUT_KIND: &str = "ClientTimeout";
pub const NODE_DOWN_KIND: &str = "NodeDown";
/// Appears in the error text once the planner's rule-call limit setting trips.
pub const RULE_CALL_LIMIT: &str = "rule_call_limit";
/// `error.type` of a rejected plan (HTTP 400, code RESOURCE_LIMIT_EXCEEDED).
pub const EXCEEDED_KIND: &str = "ExceededException";

impl Obs {
    /// The engine never answered: a client timeout (planner hang or other stall) or a dead connection.
    pub fn is_unanswered(&self) -> bool {
        matches!(self, Obs::Err { kind, .. } if kind == TIMEOUT_KIND || kind == NODE_DOWN_KIND)
    }

    pub fn class(&self) -> OutcomeClass {
        match self {
            Obs::Ok(_) => OutcomeClass::Ok,
            Obs::Err { status: 500.., .. } => OutcomeClass::ServerError,
            Obs::Err { .. } => OutcomeClass::ClientError,
        }
    }
}

string_enum! {
    /// How one observation relates to a prediction. Consistent buckets are explained by the spec
    /// (possibly via a known bug); the rest are findings.
    pub enum Bucket {
        Typed = "ok: typed",
        Rejected = "ok: rejected",
        /// A 4xx on a signature marked `may_fail`, or a check the spec can't decide.
        RuntimeMayFail = "ok: runtime 4xx (may_fail)",
        /// Matches the spec's schema, but a known bug is hit (often a lenient one).
        KnownLenient = "known-bug: lenient",
        KnownServerError = "known-bug: 5xx",
        /// 4xx where a known 5xx bug site should fail (its fix direction), or a known wrong-rejection.
        KnownRejected = "known-bug: rejected",
        /// A known 5xx site that was constant-folded or pruned into a 200 (`where abs(1.5)`).
        KnownMasked = "known-bug: masked",
        /// Any deviation, explained by a hit bug whose effect the spec doesn't model.
        KnownUnmodeled = "known-bug: unmodeled",
        /// 5xx on a query the spec rejects.
        BadError = "BAD ERROR",
        /// 200 on a query the spec rejects.
        BadAccept = "BAD ACCEPT",
        GoodSchema = "GOOD-CASE FAILURE",
        GoodServerError = "GOOD-CASE FAILURE (5xx)",
        GoodRejected = "GOOD-CASE FAILURE (wrongly rejected)",
        BuggySchema = "BUGGY-CASE FAILURE",
        BuggyServerError = "BUGGY-CASE FAILURE (5xx)",
        BuggyRejected = "BUGGY-CASE FAILURE (rejected)",
        /// The client timed out (default 20 s). Planning is not cancellable, so this is usually a
        /// planner loop; the harness checks the node afterwards and restarts it if needed.
        PlannerHang = "PLANNER HANG / timeout",
        /// The connection died (refused or reset): the node crashed, typically an OOM from a planner loop.
        NodeDown = "NODE DOWN",
        /// The planner stopped itself at `plugins.calcite.planner.rule_call_limit`. Whatever status it
        /// arrives with, it means a rule loop that the limit caught.
        PlannerLimit = "planner-limit",
    }
}

impl Bucket {
    /// Planner stalls and limits: never attributed to an unmodeled known bug.
    pub fn is_planner_event(self) -> bool {
        matches!(self, Bucket::PlannerHang | Bucket::NodeDown | Bucket::PlannerLimit)
    }

    pub fn is_consistent(self) -> bool {
        use Bucket::*;
        matches!(self, Typed | Rejected | RuntimeMayFail | KnownLenient | KnownServerError | KnownRejected | KnownMasked | KnownUnmodeled)
    }
}

/// Buckets of every observation of one query.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub counts: BTreeMap<Bucket, usize>,
    /// Finding buckets only: the message of the first observation in that bucket.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<Bucket, String>,
}

impl Outcome {
    /// Observations disagreed: a nondeterministic finding in itself.
    pub fn is_flaky(&self) -> bool {
        self.counts.len() > 1
    }

    pub fn is_consistent(&self) -> bool {
        self.counts.keys().all(|b| b.is_consistent())
    }

    /// Messages of the finding buckets.
    pub fn findings(&self) -> impl Iterator<Item = &str> {
        self.details.values().map(String::as_str)
    }

    /// One label per query: its bucket, or `FLAKY`.
    pub fn label(&self) -> &'static str {
        match (self.is_flaky(), self.counts.keys().next()) {
            (false, Some(b)) => b.as_str(),
            _ => "FLAKY",
        }
    }
}

impl Prediction {
    /// Bucket each observation of this query. `obs` must be non-empty.
    pub fn classify(&self, obs: &[Obs]) -> Outcome {
        assert!(!obs.is_empty(), "classify needs at least one observation");
        let mut out = Outcome::default();
        for o in obs {
            let (b, detail) = self.bucket(o);
            *out.counts.entry(b).or_default() += 1;
            if !b.is_consistent() {
                out.details.entry(b).or_insert_with(|| format!("{b}: {detail}"));
            }
        }
        out
    }

    fn bucket(&self, obs: &Obs) -> (Bucket, String) {
        let r = self.bucket_modeled(obs);
        match r {
            (b, _) if !b.is_consistent() && !b.is_planner_event() && self.facts.unmodeled() => (Bucket::KnownUnmodeled, String::new()),
            r => r,
        }
    }

    fn bucket_modeled(&self, obs: &Obs) -> (Bucket, String) {
        use Bucket::*;
        use OutcomeClass as C;
        let f = &self.facts;
        let good = f.hits.is_empty();
        let crash = f.any(Kind::ServerError);
        let none = String::new();
        match (&self.result, obs, obs.class()) {
            (_, Obs::Err { status, kind, msg }, _) if msg.contains(RULE_CALL_LIMIT) || kind == EXCEEDED_KIND => {
                (PlannerLimit, format!("{status} {kind}: {msg}"))
            }
            // A known-5xx site that didn't crash was usually pruned or constant-folded away, so it
            // isn't evidence of a fix (`known_bugs_reproduce` covers that).
            (_, _, C::ServerError) if crash => (KnownServerError, none),
            (_, Obs::Err { kind, msg, .. }, _) if obs.is_unanswered() => {
                (if kind == NODE_DOWN_KIND { NodeDown } else { PlannerHang }, msg.clone())
            }
            // 4xx is the intended fix direction for a known-5xx site, and the recorded behaviour of a
            // known wrong-rejection site. Neither is evidence of a fix (pruning, folding, a Maybe verdict).
            (_, _, C::ClientError) if crash || f.any(Kind::WrongRejection) => (KnownRejected, none),
            (Err(_), _, C::ClientError) => (Rejected, none),
            (Err(_), Obs::Ok(_), _) if crash => (KnownMasked, none),
            (Err(why), Obs::Err { status, kind, msg }, _) => {
                (BadError, format!("{status} {kind} on ill-typed query (spec: {why}): {msg}"))
            }
            (Err(why), Obs::Ok(cols), _) => (BadAccept, format!("200 on ill-typed query (spec: {why}); got {cols:?}")),
            (Ok(s), Obs::Ok(cols), _) if s.matches(cols) => (if good { Typed } else { KnownLenient }, none),
            (Ok(s), Obs::Ok(cols), _) => (
                if good { GoodSchema } else { BuggySchema },
                format!(
                    "schema mismatch\n  spec: {:?} (ordered={})\n  got:  {cols:?}",
                    s.cols.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect::<Vec<_>>(),
                    s.ordered
                ),
            ),
            (Ok(_), Obs::Err { .. }, C::ClientError) if f.may_fail => (RuntimeMayFail, none),
            (Ok(_), Obs::Err { status, kind, msg }, c) => (
                match (c == C::ServerError, good) {
                    (true, true) => GoodServerError,
                    (true, false) => BuggyServerError,
                    (false, true) => GoodRejected,
                    (false, false) => BuggyRejected,
                },
                format!("{status} {kind}: {msg}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{Facts, Rejection, Schema};
    use crate::ty::Ty;
    use Bucket::*;

    fn schema() -> Schema {
        Schema { cols: vec![("x".into(), Ty::Int)], ordered: true, global_agg: false, vals: Default::default(), all_rows: true }
    }

    fn prediction(ok: bool, hits: &[Kind], may_fail: bool) -> Prediction {
        let hits = hits.iter().enumerate().map(|(i, k)| (format!("bug{i}"), *k)).collect();
        let result = if ok { Ok(schema()) } else { Err(Rejection::UnknownField("y".into())) };
        Prediction { result, facts: Facts { hits, may_fail } }
    }

    fn ok_obs(ty: &str) -> Obs {
        Obs::Ok(vec![("x".into(), ty.into())])
    }

    fn err_obs(status: u16) -> Obs {
        Obs::Err { status, kind: "E".into(), msg: "m".into() }
    }

    fn timeout_obs(kind: &str) -> Obs {
        Obs::Err { status: if kind == TIMEOUT_KIND { 504 } else { 599 }, kind: kind.into(), msg: "m".into() }
    }

    fn limit_obs(status: u16) -> Obs {
        Obs::Err { status, kind: "E".into(), msg: "exceeded rule_call_limit 20000".into() }
    }

    #[test]
    fn each_observation_lands_in_one_bucket() {
        use Kind::{Lenient, ServerError, WrongRejection, WrongType};
        let cases: Vec<(Prediction, Obs, Bucket)> = vec![
            (prediction(true, &[], false), ok_obs("int"), Typed),
            (prediction(true, &[], false), ok_obs("bigint"), GoodSchema),
            (prediction(true, &[], false), err_obs(400), GoodRejected),
            (prediction(true, &[], false), err_obs(500), GoodServerError),
            (prediction(true, &[], true), err_obs(400), RuntimeMayFail),
            (prediction(true, &[], true), err_obs(500), GoodServerError),
            (prediction(true, &[Lenient], false), ok_obs("int"), KnownLenient),
            (prediction(true, &[Lenient], false), ok_obs("bigint"), BuggySchema),
            (prediction(true, &[Lenient], false), err_obs(500), BuggyServerError),
            (prediction(true, &[Lenient], false), err_obs(400), BuggyRejected),
            (prediction(true, &[WrongRejection], false), err_obs(400), KnownRejected),
            (prediction(true, &[ServerError], false), err_obs(500), KnownServerError),
            (prediction(true, &[ServerError], false), err_obs(400), KnownRejected),
            (prediction(true, &[WrongType], false), ok_obs("bigint"), KnownUnmodeled),
            (prediction(false, &[], false), err_obs(400), Rejected),
            (prediction(false, &[], false), err_obs(500), BadError),
            (prediction(false, &[], false), ok_obs("int"), BadAccept),
            (prediction(false, &[ServerError], false), ok_obs("int"), KnownMasked),
            (prediction(false, &[ServerError], false), err_obs(504), KnownServerError),
            (prediction(true, &[], false), timeout_obs(TIMEOUT_KIND), PlannerHang),
            (prediction(false, &[], false), timeout_obs(TIMEOUT_KIND), PlannerHang),
            (prediction(true, &[Lenient], false), timeout_obs(NODE_DOWN_KIND), NodeDown),
            (prediction(true, &[WrongType], false), timeout_obs(TIMEOUT_KIND), PlannerHang),
            (prediction(true, &[ServerError], false), timeout_obs(TIMEOUT_KIND), KnownServerError),
            (prediction(true, &[], false), limit_obs(400), PlannerLimit),
            (prediction(true, &[], false), limit_obs(500), PlannerLimit),
            (prediction(true, &[], false), Obs::Err { status: 400, kind: EXCEEDED_KIND.into(), msg: "Query planning exceeded 20000 rule calls".into() }, PlannerLimit),
            (prediction(false, &[], false), limit_obs(400), PlannerLimit),
        ];
        for (p, o, want) in cases {
            let out = p.classify(&[o.clone()]);
            assert_eq!(out.counts.keys().collect::<Vec<_>>(), [&want], "{p:?} / {o:?}");
            assert_eq!(out.findings().count(), usize::from(!want.is_consistent()));
        }
    }

    #[test]
    fn disagreeing_observations_are_flaky() {
        let p = prediction(true, &[], false);
        let steady = p.classify(&[ok_obs("int"), ok_obs("int")]);
        assert!(!steady.is_flaky() && steady.is_consistent() && steady.label() == "ok: typed");
        let flaky = p.classify(&[ok_obs("int"), err_obs(500)]);
        assert!(flaky.is_flaky() && !flaky.is_consistent() && flaky.label() == "FLAKY");
        assert!(flaky.findings().next().unwrap().starts_with("GOOD-CASE FAILURE (5xx): 500 E"));
    }

    #[test]
    fn outcomes_round_trip_as_bucket_strings() {
        let out = prediction(true, &[], false).classify(&[ok_obs("int"), err_obs(500)]);
        let json = serde_json::to_string(&out).unwrap();
        assert!(json.contains(r#""ok: typed":1"#), "{json}");
        assert_eq!(serde_json::from_str::<Outcome>(&json).unwrap(), out);
    }
}
