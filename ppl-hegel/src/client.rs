//! Engine I/O: create an index, run a PPL query. Nothing else.

use crate::outcome::{NODE_DOWN_KIND, Obs, RULE_CALL_LIMIT, TIMEOUT_KIND};
use crate::fixture;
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
            let full = e["details"].as_str().or(e["reason"].as_str()).unwrap_or("");
            let mut msg: String = full.chars().take(300).collect();
            // The setting name can sit past the truncation point (or only in the raw body).
            if v.to_string().contains(RULE_CALL_LIMIT) && !msg.contains(RULE_CALL_LIMIT) {
                msg = format!("[{RULE_CALL_LIMIT}] {msg}");
            }
            Obs::Err { status, kind: e["type"].as_str().unwrap_or("").to_string(), msg }
        }
        // A client timeout counts as a server failure (class 5xx): the engine didn't answer.
        Err(ureq::Error::Transport(t)) if t.to_string().contains("timed out") => {
            Obs::Err { status: 504, kind: TIMEOUT_KIND.into(), msg: format!("no response within {:?}", timeout()) }
        }
        // Refused or reset: the node died (e.g. OOM in the planner). Don't abort the run over it.
        Err(e) => Obs::Err { status: 599, kind: NODE_DOWN_KIND.into(), msg: e.to_string().chars().take(300).collect() },
    }
}

/// `PPL_PLANNER_RULE_LIMIT=<n>`: set the transient `plugins.calcite.planner.rule_call_limit` and
/// `..._enforcement` (`PPL_PLANNER_RULE_LIMIT_ENFORCEMENT`, default `reject`). Only when set. Plugins built before the setting exists answer 400, which is tolerated. Transient
/// settings don't survive a node restart, so `recover` calls this again.
pub fn apply_settings() {
    let Ok(n) = std::env::var("PPL_PLANNER_RULE_LIMIT") else { return };
    let Ok(n) = n.parse::<u64>() else { panic!("PPL_PLANNER_RULE_LIMIT must be an integer, got {n:?}") };
    // `reject` makes a runaway plan fail with a 400 (ExceededException) instead of truncating it.
    let mode = std::env::var("PPL_PLANNER_RULE_LIMIT_ENFORCEMENT").unwrap_or_else(|_| "reject".into());
    let body = json!({ "transient": {
        "plugins.calcite.planner.rule_call_limit": n,
        "plugins.calcite.planner.rule_call_limit_enforcement": mode,
    } });
    match agent().put(&format!("{}/_cluster/settings", url())).send_json(body) {
        Ok(_) => eprintln!("set plugins.calcite.planner.rule_call_limit={n}, enforcement={mode}"),
        Err(ureq::Error::Status(400, _)) => eprintln!("plugin has no rule_call_limit settings (400); continuing"),
        Err(e) => panic!("setting rule_call_limit: {e}"),
    }
}

fn probe_agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(5)).build()
}

/// (heap used %, active sql-worker threads), or None if the node doesn't answer.
fn health() -> Option<(u64, u64)> {
    let a = probe_agent();
    let base = url();
    let stats: Value = a.get(&format!("{base}/_nodes/stats/jvm")).call().ok()?.into_json().ok()?;
    let heap = stats["nodes"].as_object()?.values().filter_map(|n| n["jvm"]["mem"]["heap_used_percent"].as_u64()).max()?;
    let pool: Value = a.get(&format!("{base}/_cat/thread_pool/sql-worker?format=json&h=active")).call().ok()?.into_json().ok()?;
    let active = pool.as_array()?.iter().filter_map(|r| r["active"].as_str()?.parse::<u64>().ok()).sum();
    Some((heap, active))
}

fn sh(cmd: &str, args: &[&str]) {
    let _ = std::process::Command::new(cmd)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stderr(if cmd == "kill" { std::process::Stdio::null() } else { std::process::Stdio::inherit() })
        .status();
}

/// Heap fraction at which the node counts as pinned.
const HEAP_PINNED: u64 = 85;

/// After an unanswered query: make sure one hang doesn't poison later cases. Planning isn't
/// cancellable, so a looping planner keeps a `sql-worker` thread spinning (and allocating) after the
/// client gave up. Waits up to 14 s for it to drain; if the node doesn't answer, the heap is pinned
/// or a worker is still busy, restarts the harness's own node (`./node.sh`), reapplies settings and
/// reloads the fixture. Never restarts a cluster given by PPL_URL. Returns what it did.
pub fn recover() -> String {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Healthy means three probes in a row, a second apart: no busy sql-worker and heap below the limit.
    let mut last = None;
    let mut streak = 0;
    for _ in 0..14 {
        last = health();
        streak = if matches!(last, Some((h, 0)) if h < HEAP_PINNED) { streak + 1 } else { 0 };
        if streak == 3 {
            return "node healthy, no restart".into();
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let why = match last {
        None => "node not answering".to_string(),
        Some((h, a)) => format!("heap {h}%, {a} sql-worker active"),
    };
    if std::env::var("PPL_URL").is_ok() {
        return format!("{why}; PPL_URL is set, not restarting");
    }
    let pid = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/node/pid")).unwrap_or_default();
    let pid = pid.trim();
    let alive = |p: &str| std::process::Command::new("kill").args(["-0", p]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
    if !pid.is_empty() {
        sh("kill", &[pid]);
        for _ in 0..20 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        sh("kill", &["-9", pid]);
        while alive(pid) {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        // Let the data directory lock and the port be released.
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    // A start right after a kill can fail ("node exited"); retry rather than leave the run with a dead node.
    let started = (0..3).any(|_| {
        sh("./node.sh", &["start"]);
        health().is_some() || {
            std::thread::sleep(std::time::Duration::from_secs(5));
            false
        }
    });
    assert!(started, "recover: node did not come back after {why}; stopping instead of failing every later case");
    apply_settings();
    load(fixture::INDEX, &fixture::mappings(), &fixture::docs());
    format!("{why}; node restarted")
}
