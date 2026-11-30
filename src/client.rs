//! Engine I/O: create an index, run a PPL query. Nothing else.

use crate::outcome::Obs;
use serde_json::{Value, json};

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

/// (Re)create `index` with these mappings and documents.
pub fn load(index: &str, mappings: &Value, docs: &[Value]) {
    let base = url();
    let _ = agent().delete(&format!("{base}/{index}")).call();
    agent().put(&format!("{base}/{index}"))
        .send_json(json!({ "mappings": mappings }))
        .expect("create index");
    let mut bulk = String::new();
    for d in docs {
        bulk += &format!("{}\n{d}\n", json!({"index": {"_index": index}}));
    }
    agent().post(&format!("{base}/_bulk?refresh=true"))
        .set("content-type", "application/x-ndjson")
        .send_string(&bulk)
        .expect("bulk load");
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
