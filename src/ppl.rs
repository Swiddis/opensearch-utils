//! OpenSearch client: fixture index and PPL execution.

use crate::{Schema, Ty, V, Vals};
use serde_json::{Value, json};

pub const INDEX: &str = "ppl_hegel";

/// e.g. `https://admin:admin@localhost:9200` for a security-enabled dev cluster.
pub fn url() -> String {
    std::env::var("PPL_URL").unwrap_or_else(|_| "http://localhost:9277".into()) // ./node.sh default
}

/// Client-side request timeout in seconds (`PPL_TIMEOUT`, default 20). Some generated queries make
/// the planner loop until the server's 5-minute query timeout; this keeps one from stalling a run.
fn timeout() -> std::time::Duration {
    let secs = std::env::var("PPL_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
    std::time::Duration::from_secs(secs)
}

/// Accepts invalid certs: this only ever targets local dev clusters with self-signed certs.
fn agent() -> &'static ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    A.get_or_init(|| {
        let tls = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).build().unwrap();
        ureq::AgentBuilder::new().tls_connector(std::sync::Arc::new(tls)).timeout(timeout()).build()
    })
}

/// Fixture field -> OpenSearch mapping type, PPL type.
pub const FIELDS: &[(&str, &str, Ty)] = &[
    ("k", "keyword", Ty::Str),
    ("kn", "keyword", Ty::Str), // only numeric-looking strings: valid string->number coercions
    ("t", "text", Ty::Str),
    ("i", "integer", Ty::Int),
    ("l", "long", Ty::Bigint),
    ("d", "double", Ty::Double),
    ("b", "boolean", Ty::Bool),
    ("ts", "date", Ty::Ts),
];

/// Fixture documents. Values include nulls, missing fields, zeros, negatives and 1e10.
fn docs() -> Vec<Value> {
    vec![
        json!({"k":"a","kn":"42","t":"x complete 12 ms","i":1,"l":2,"d":1.5,"b":true,"ts":"2024-01-01T00:00:00Z"}),
        json!({"k":"b","kn":"-7","t":"done complete 7 ms","i":0,"l":-3,"d":0.0,"b":false,"ts":"2024-01-02T12:30:00Z"}),
        json!({"k":"a","kn":"3.5","t":"no match here","i":-5,"l":10000000000i64,"d":-2.25,"b":true,"ts":"2023-12-31T23:59:59Z"}),
        json!({"k":"","kn":"0","t":"","i":7,"l":0,"d":1e10,"b":false,"ts":"2024-06-01T00:00:00Z"}),
        json!({"k":"complete","kn":null,"t":"complete","i":null,"l":null,"d":null,"b":null,"ts":null}),
        json!({"k":"c"}),
        json!({"i":3,"d":3.0}),
    ]
}

/// Exact non-null value sets per column, read off `docs()`. Dates stay Top (no predicate uses them).
fn source_vals() -> std::collections::BTreeMap<String, Vals> {
    let docs = docs();
    FIELDS
        .iter()
        .filter(|(_, m, _)| *m != "date")
        .map(|(n, _, _)| {
            let vs = docs
                .iter()
                .filter_map(|d| match &d[*n] {
                    Value::String(s) => Some(V::S(s.clone())),
                    Value::Bool(b) => Some(V::B(*b)),
                    Value::Number(x) => Some(x.as_i64().map(V::I).unwrap_or_else(|| V::F(x.as_f64().unwrap()))),
                    _ => None,
                })
                .collect();
            (n.to_string(), Vals::Exact(vs))
        })
        .collect()
}

pub fn source_schema() -> Schema {
    Schema {
        cols: FIELDS.iter().map(|(n, _, t)| (n.to_string(), *t)).collect(),
        ordered: false,
        global_agg: false,
        vals: source_vals(),
        all_rows: true,
    }
}

/// (Re)create the fixture index from `docs()`.
pub fn create_fixture() {
    let base = url();
    let _ = agent().delete(&format!("{base}/{INDEX}")).call();
    let props: serde_json::Map<String, Value> =
        FIELDS.iter().map(|(n, m, _)| (n.to_string(), json!({ "type": m }))).collect();
    agent().put(&format!("{base}/{INDEX}"))
        .send_json(json!({ "mappings": { "properties": props } }))
        .expect("create fixture index");
    let mut bulk = String::new();
    for d in docs() {
        bulk += &format!("{}\n{d}\n", json!({"index": {"_index": INDEX}}));
    }
    agent().post(&format!("{base}/_bulk?refresh=true"))
        .set("content-type", "application/x-ndjson")
        .send_string(&bulk)
        .expect("bulk load fixture");
}

#[derive(Debug)]
pub enum Obs {
    /// Column (name, wire type) pairs.
    Ok(Vec<(String, String)>),
    Err { status: u16, kind: String, msg: String },
}

impl Obs {
    /// Outcome class: `200`, `4xx` or `5xx`.
    pub fn class(&self) -> &'static str {
        match self {
            Obs::Ok(_) => "200",
            Obs::Err { status: 500.., .. } => "5xx",
            Obs::Err { .. } => "4xx",
        }
    }
}

/// Plugin commit for ledger rows: `PPL_COMMIT`, else `node/commit` written by `./node.sh plugin`.
/// (`_cat/plugins` only exposes the version, not the commit.) Set PPL_COMMIT when pointing at
/// any other cluster, or rows are skipped.
pub fn commit() -> Option<String> {
    std::env::var("PPL_COMMIT")
        .ok()
        .or_else(|| std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/node/commit")).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

pub fn run(query: &str) -> Obs {
    match agent().post(&format!("{}/_plugins/_ppl", url())).send_json(json!({ "query": query })) {
        Ok(r) => {
            let v: Value = r.into_json().expect("json response");
            let cols = v["schema"]
                .as_array()
                .expect("schema")
                .iter()
                .map(|c| (c["name"].as_str().unwrap().to_string(), c["type"].as_str().unwrap().to_string()))
                .collect();
            Obs::Ok(cols)
        }
        Err(ureq::Error::Status(status, r)) => {
            let v: Value = r.into_json().unwrap_or_default();
            let e = &v["error"];
            let msg = e["details"].as_str().or(e["reason"].as_str()).unwrap_or("").chars().take(300).collect();
            Obs::Err { status, kind: e["type"].as_str().unwrap_or("").to_string(), msg }
        }
        // A client timeout counts as a server failure (class 5xx): the engine didn't answer.
        Err(ureq::Error::Transport(t)) if t.to_string().contains("timed out") => {
            Obs::Err { status: 504, kind: "ClientTimeout".into(), msg: format!("no response within {:?}", timeout()) }
        }
        Err(e) => panic!("transport error: {e}"),
    }
}
