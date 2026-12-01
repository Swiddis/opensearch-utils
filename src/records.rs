//! Run records: the committed repro ledger, and per-case survey records.

use crate::outcome::{Outcome, OutcomeClass};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io::Write, path::{Path, PathBuf}};

/// Plugin commit under test: `PPL_COMMIT`, else `node/commit` written by `./node.sh plugin`.
/// (`_cat/plugins` only exposes the version, not the commit.) Set PPL_COMMIT when pointing at
/// any other cluster, or ledger rows are skipped.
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

/// Append one JSON line to any file (the survey's `.hangs` side file uses this).
pub fn append_line(path: &Path, v: &impl Serialize) {
    append_jsonl(path, v)
}

fn append_jsonl(path: &Path, v: &impl Serialize) {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(f, "{}", serde_json::to_string(v).unwrap()).unwrap();
}

/// (line number, parsed row) for each line; a missing file is empty.
fn read_jsonl<T: DeserializeOwned>(path: &Path) -> Vec<(usize, Result<T, serde_json::Error>)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, serde_json::from_str(l)))
        .collect()
}

/// One repro run. Fields are in key order, so serialized rows are stable.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LedgerRow {
    pub bug: String,
    pub commit: String,
    pub expect: OutcomeClass,
    pub got: OutcomeClass,
    pub matched: bool,
    pub query: String,
    pub ts: u64,
}

/// `ledger/repros.jsonl`: append-only, and a row is only appended when the (expect, got) of its
/// (commit, bug, query) changes. Reruns on the same build leave the committed file untouched,
/// but a repro that changes on the same commit (flakiness, a patched plugin, an edited `expect`)
/// is still recorded.
pub struct Ledger {
    path: PathBuf,
    rows: Vec<LedgerRow>,
}

/// One bug's repro history, collapsed to one verdict per run (matched iff every repro matched).
#[derive(Debug, PartialEq)]
pub struct History {
    /// First commit where the bug reproduced.
    pub first_seen: Option<String>,
    /// First commit where it stopped reproducing after having reproduced.
    pub fixed_at: Option<String>,
    /// Latest run: (commit, reproduced).
    pub latest: Option<(String, bool)>,
}

impl Ledger {
    pub fn default_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("ledger/repros.jsonl")
    }

    /// Panics on a malformed row: the file is committed, so every row should parse.
    pub fn load(path: impl Into<PathBuf>) -> Ledger {
        let path = path.into();
        let rows = read_jsonl(&path)
            .into_iter()
            .map(|(n, r)| r.unwrap_or_else(|e| panic!("{}:{n}: {e}", path.display())))
            .collect();
        Ledger { path, rows }
    }

    pub fn rows(&self) -> &[LedgerRow] {
        &self.rows
    }

    /// Records a repro run; returns whether a row was appended.
    pub fn record(&mut self, commit: &str, bug: &str, query: &str, expect: OutcomeClass, got: OutcomeClass) -> bool {
        let last = self.rows.iter().rev().find(|r| r.commit == commit && r.bug == bug && r.query == query);
        if last.is_some_and(|r| r.expect == expect && r.got == got) {
            return false;
        }
        let row = LedgerRow {
            bug: bug.into(),
            commit: commit.into(),
            expect,
            got,
            matched: expect == got,
            query: query.into(),
            ts: now(),
        };
        append_jsonl(&self.path, &row);
        self.rows.push(row);
        true
    }

    pub fn history(&self, bug: &str) -> History {
        // Rows of one test run share a commit and are written within seconds of each other.
        let mut runs: Vec<(u64, &str, bool)> = vec![];
        for r in self.rows.iter().filter(|r| r.bug == bug) {
            match runs.last_mut() {
                Some((t, c, m)) if *c == r.commit && r.ts.abs_diff(*t) < 600 => *m &= r.matched,
                _ => runs.push((r.ts, &r.commit, r.matched)),
            }
        }
        History {
            first_seen: runs.iter().find(|r| r.2).map(|r| r.1.to_string()),
            fixed_at: runs.windows(2).find(|w| w[0].2 && !w[1].2).map(|w| w[1].1.to_string()),
            latest: runs.last().map(|r| (r.1.to_string(), r.2)),
        }
    }
}

/// One generated query in a survey run (`PPL_SURVEY=<file>`).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SurveyRecord {
    pub ts: u64,
    pub commit: Option<String>,
    pub query: String,
    /// Bugs whose sites the query hits.
    pub bugs: Vec<String>,
    /// Outcome class of each observation.
    pub got: Vec<OutcomeClass>,
    pub outcome: Outcome,
}

impl SurveyRecord {
    pub fn append(&self, path: &Path) {
        append_jsonl(path, self);
    }

    /// Skips lines that don't parse (e.g. surveys written by an older format).
    pub fn load_all(path: &Path) -> Vec<SurveyRecord> {
        read_jsonl(path).into_iter().filter_map(|(_, r)| r.ok()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OutcomeClass::*;

    fn temp_ledger(name: &str) -> Ledger {
        let p = std::env::temp_dir().join(format!("ppl-hegel-ledger-{name}-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Ledger::load(p)
    }

    #[test]
    fn ledger_appends_only_on_change_and_reloads() {
        let mut l = temp_ledger("dedup");
        assert!(l.record("c1", "b", "q", ServerError, ServerError));
        assert!(!l.record("c1", "b", "q", ServerError, ServerError));
        assert!(l.record("c1", "b", "q", ServerError, ClientError));
        assert!(l.record("c2", "b", "q", ServerError, ClientError));
        let reloaded = Ledger::load(&l.path);
        assert_eq!(reloaded.rows(), l.rows());
        assert_eq!(reloaded.rows().len(), 3);
        std::fs::remove_file(&l.path).unwrap();
    }

    #[test]
    fn history_finds_first_seen_and_fix() {
        let mut l = temp_ledger("history");
        l.record("c1", "b", "q", ServerError, ServerError);
        l.rows.last_mut().unwrap().ts = 0;
        l.record("c2", "b", "q", ServerError, ClientError);
        let h = l.history("b");
        assert_eq!(h, History { first_seen: Some("c1".into()), fixed_at: Some("c2".into()), latest: Some(("c2".into(), false)) });
        std::fs::remove_file(&l.path).unwrap();
    }
}
