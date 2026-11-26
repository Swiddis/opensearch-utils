//! OpenSearch client: fixture index and PPL execution.

use crate::{Schema, Ty};
use serde_json::{Value, json};

pub const INDEX: &str = "ppl_hegel";

/// e.g. `https://admin:admin@localhost:9200` for a security-enabled dev cluster.
pub fn url() -> String {
    std::env::var("PPL_URL").unwrap_or_else(|_| "http://localhost:9277".into()) // ./node.sh default
}

/// Accepts invalid certs: this only ever targets local dev clusters with self-signed certs.
fn agent() -> &'static ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    A.get_or_init(|| {
        let tls = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).build().unwrap();
        ureq::AgentBuilder::new().tls_connector(std::sync::Arc::new(tls)).build()
    })
}

/// Fixture field -> OpenSearch mapping type, PPL type.
pub const FIELDS: &[(&str, &str, Ty)] = &[
    ("k", "keyword", Ty::Str),
    ("t", "text", Ty::Str),
    ("i", "integer", Ty::Int),
    ("l", "long", Ty::Bigint),
    ("d", "double", Ty::Double),
    ("b", "boolean", Ty::Bool),
    ("ts", "date", Ty::Ts),
];

pub fn source_schema() -> Schema {
    Schema { cols: FIELDS.iter().map(|(n, _, t)| (n.to_string(), *t)).collect(), ordered: false, global_agg: false }
}

/// (Re)create the fixture index. Values include nulls, missing fields, zeros and negatives.
pub fn create_fixture() {
    let base = url();
    let _ = agent().delete(&format!("{base}/{INDEX}")).call();
    let props: serde_json::Map<String, Value> =
        FIELDS.iter().map(|(n, m, _)| (n.to_string(), json!({ "type": m }))).collect();
    agent().put(&format!("{base}/{INDEX}"))
        .send_json(json!({ "mappings": { "properties": props } }))
        .expect("create fixture index");
    let docs = [
        json!({"k":"a","t":"x complete 12 ms","i":1,"l":2,"d":1.5,"b":true,"ts":"2024-01-01T00:00:00Z"}),
        json!({"k":"b","t":"done complete 7 ms","i":0,"l":-3,"d":0.0,"b":false,"ts":"2024-01-02T12:30:00Z"}),
        json!({"k":"a","t":"no match here","i":-5,"l":10000000000i64,"d":-2.25,"b":true,"ts":"2023-12-31T23:59:59Z"}),
        json!({"k":"","t":"","i":7,"l":0,"d":1e10,"b":false,"ts":"2024-06-01T00:00:00Z"}),
        json!({"k":"complete","t":"complete","i":null,"l":null,"d":null,"b":null,"ts":null}),
        json!({"k":"c"}),
        json!({"i":3,"d":3.0}),
    ];
    let mut bulk = String::new();
    for d in docs {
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
        Err(e) => panic!("transport error: {e}"),
    }
}
