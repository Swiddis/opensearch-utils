//! Registry + ledger + survey -> markdown report.
//!
//!   cargo run --bin report [-- --survey <survey.jsonl>]   bug/family status (default survey: $PPL_SURVEY)
//!   cargo run --bin report -- gaps [<ppl docs dir>]        documented functions/commands not in the registry

use ppl_hegel::{Bug, COMMANDS, Registry};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, path::Path};

fn jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .map(|s| s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let reg = Registry::default_root();
    if args.first().map(String::as_str) == Some("gaps") {
        let home = std::env::var("HOME").unwrap();
        let docs = args.get(1).cloned().unwrap_or(format!("{home}/workplace/sql/docs/user/ppl"));
        return gaps(&reg, Path::new(&docs));
    }
    let survey = args
        .windows(2)
        .find(|w| w[0] == "--survey")
        .map(|w| w[1].clone())
        .or_else(|| std::env::var("PPL_SURVEY").ok());
    status(&reg, survey.as_deref());
}

fn gh(b: &Bug) -> String {
    if b.gh.is_empty() { "**none**".into() } else { b.gh.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" ") }
}

/// Per bug: (first commit where the repro matched, commit where it stopped matching, latest state).
fn ledger_view(rows: &[Value], bug: &str) -> (String, String, String) {
    // Collapse rows to one verdict per (commit, run): matched iff every repro of the bug matched.
    let mut runs: Vec<(u64, String, bool)> = vec![];
    for r in rows.iter().filter(|r| r["bug"] == bug) {
        let (ts, c, m) = (r["ts"].as_u64().unwrap_or(0), r["commit"].as_str().unwrap_or("?").to_string(), r["matched"] == true);
        match runs.last_mut() {
            Some((t, lc, lm)) if *lc == c && ts.abs_diff(*t) < 600 => *lm &= m,
            _ => runs.push((ts, c, m)),
        }
    }
    let first = runs.iter().find(|r| r.2).map(|r| r.1.clone()).unwrap_or("—".into());
    let fixed = runs
        .windows(2)
        .find(|w| w[0].2 && !w[1].2)
        .map(|w| w[1].1.clone())
        .unwrap_or("—".into());
    let last = runs.last().map(|r| format!("{} @{}", if r.2 { "reproduces" } else { "**changed**" }, r.1)).unwrap_or("—".into());
    (first, fixed, last)
}

fn status(reg: &Registry, survey: Option<&str>) {
    let ledger = jsonl(&Path::new(env!("CARGO_MANIFEST_DIR")).join("ledger/repros.jsonl"));
    let cases = survey.map(|p| jsonl(Path::new(p))).unwrap_or_default();
    let mut hits: BTreeMap<&str, usize> = BTreeMap::new();
    for c in &cases {
        for b in c["bugs"].as_array().into_iter().flatten() {
            *hits.entry(b.as_str().unwrap_or("")).or_default() += 1;
        }
    }
    let mut sites: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (b, at) in reg.sites() {
        sites.entry(b).or_default().push(at);
    }
    let sev = |b: &Bug| reg.taxonomy.kinds[&b.kind].severity;
    let hit = |b: &Bug| hits.get(b.id.as_str()).copied().unwrap_or(0);

    println!("# ppl-hegel bug registry report\n");
    if let Some(p) = survey {
        println!("Survey: `{p}`, {} cases. Repro ledger: {} rows.\n", cases.len(), ledger.len());
    } else {
        println!("No survey given (`--survey <file>` or `$PPL_SURVEY`). Repro ledger: {} rows.\n", ledger.len());
    }

    println!("## Families\n");
    println!("| family | bugs | worst kind | no GH issue | survey hits | fix point |\n|---|---|---|---|---|---|");
    let mut fams: Vec<_> = reg.taxonomy.families.iter().collect();
    let in_fam = |f: &str| -> Vec<&Bug> { reg.bugs.values().filter(|b| b.family == f).collect() };
    fams.sort_by_key(|(f, _)| {
        let bs = in_fam(f);
        (std::cmp::Reverse(bs.iter().map(|b| hit(b)).sum::<usize>()), std::cmp::Reverse(bs.len()))
    });
    for (f, fam) in fams {
        let bs = in_fam(f);
        if bs.is_empty() {
            continue;
        }
        let worst = bs.iter().min_by_key(|b| sev(b)).map(|b| b.kind.as_str()).unwrap_or("");
        println!(
            "| {f}: {} | {} | {worst} | {} | {} | {} |",
            fam.title,
            bs.len(),
            bs.iter().filter(|b| b.gh.is_empty()).count(),
            bs.iter().map(|b| hit(b)).sum::<usize>(),
            fam.fix_point
        );
    }
    let empty: Vec<&str> =
        reg.taxonomy.families.keys().filter(|f| in_fam(f).is_empty()).map(String::as_str).collect();
    println!("\nFamilies with no registered bugs yet: {}\n", empty.join(", "));

    println!("## Bugs\n");
    println!("| bug | kind | family | GH | triage | sites | survey hits | first seen | fixed at | latest repro |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    let mut bugs: Vec<&Bug> = reg.bugs.values().collect();
    bugs.sort_by_key(|b| (sev(b), std::cmp::Reverse(hit(b)), b.id.clone()));
    for b in &bugs {
        let (first, fixed, last) = ledger_view(&ledger, &b.id);
        println!(
            "| `{}` {} | {} ({}) | {} | {} | {} | {} | {} | {first} | {fixed} | {last} |",
            b.id,
            b.title,
            b.kind,
            sev(b),
            b.family,
            gh(b),
            b.triage,
            sites.get(&b.id).map_or(0, Vec::len),
            hit(b)
        );
    }

    println!("\n## Needs attention\n");
    let list = |title: &str, xs: Vec<&&Bug>| {
        if !xs.is_empty() {
            println!("- {title}: {}", xs.iter().map(|b| format!("`{}`", b.id)).collect::<Vec<_>>().join(", "));
        }
    };
    list("No GH issue (confirmed)", bugs.iter().filter(|b| b.gh.is_empty() && b.triage == "confirmed").collect());
    list("Needs a decision on intent", bugs.iter().filter(|b| b.triage == "needs-decision").collect());
    list("No repro", bugs.iter().filter(|b| b.repro.is_empty()).collect());
    list(
        "Latest repro run changed (fixed? update the record)",
        bugs.iter().filter(|b| ledger_view(&ledger, &b.id).2.contains("changed")).collect(),
    );
    let orphans: BTreeSet<&String> = sites.keys().filter(|b| !reg.bugs.contains_key(*b)).collect();
    if !orphans.is_empty() {
        println!("- Sites pointing at missing bugs: {orphans:?}");
    }

    if !cases.is_empty() {
        println!("\n## Survey outcomes\n");
        let mut buckets: BTreeMap<&str, usize> = BTreeMap::new();
        for c in &cases {
            *buckets.entry(c["bucket"].as_str().unwrap_or("?")).or_default() += 1;
        }
        println!("| bucket | cases | share |\n|---|---|---|");
        for (b, n) in &buckets {
            println!("| {b} | {n} | {:.1}% |", 100.0 * *n as f64 / cases.len() as f64);
        }
        println!("\n### Unregistered findings (grouped, normalized message)\n");
        let mut groups: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for c in cases.iter().filter(|c| c["finding"].is_string()) {
            let key = normalize(c["finding"].as_str().unwrap());
            let q = c["query"].as_str().unwrap_or("").to_string();
            let e = groups.entry(key).or_insert((0, q.clone()));
            e.0 += 1;
            if q.len() < e.1.len() {
                e.1 = q; // keep the shortest example
            }
        }
        let mut gs: Vec<_> = groups.into_iter().collect();
        gs.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
        for (k, (n, q)) in gs.iter().take(20) {
            println!("- **{n}×** {k}\n  - e.g. `{q}`");
        }
    }
}

/// Collapse a finding to its shape: first line, numbers and generated names erased, truncated.
fn normalize(f: &str) -> String {
    let line = f.lines().next().unwrap_or("");
    let mut out = String::new();
    let mut prev_digit = false;
    for ch in line.chars() {
        if ch.is_ascii_digit() {
            if !prev_digit {
                out.push('#');
            }
            prev_digit = true;
        } else {
            out.push(ch);
            prev_digit = false;
        }
    }
    out.chars().take(140).collect()
}

/// Function names from doc headings like `## CONCAT` or `### DISTINCT_COUNT, DC`.
fn doc_functions(md: &str) -> Vec<String> {
    md.lines()
        .filter_map(|l| l.strip_prefix("### ").or_else(|| l.strip_prefix("## ")))
        .map(str::trim)
        .filter(|h| !h.is_empty() && h.split(", ").all(|n| n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')))
        .flat_map(|h| h.split(", ").map(str::to_lowercase).collect::<Vec<_>>())
        .collect()
}

fn gaps(reg: &Registry, docs: &Path) {
    // Registry names map to doc names; `cast_int` etc. are all CAST.
    let have: BTreeSet<String> = reg
        .functions
        .keys()
        .chain(reg.aggregations.keys())
        .map(|n| if n.starts_with("cast_") { "cast".into() } else { n.clone() })
        .collect();
    println!("# Registry coverage gaps vs `{}`\n", docs.display());
    println!("## Functions\n\n| doc | covered | missing |\n|---|---|---|");
    let mut files: Vec<_> = fs::read_dir(docs.join("functions")).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    for p in files {
        let names: BTreeSet<String> = doc_functions(&fs::read_to_string(&p).unwrap()).into_iter().collect();
        if names.is_empty() {
            continue;
        }
        let missing: Vec<&String> = names.iter().filter(|n| !have.contains(*n)).collect();
        println!(
            "| {} | {}/{} | {} |",
            p.file_name().unwrap().to_string_lossy(),
            names.len() - missing.len(),
            names.len(),
            missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    let mut cmds: Vec<String> = fs::read_dir(docs.join("cmd"))
        .unwrap()
        .map(|e| e.unwrap().path().file_stem().unwrap().to_string_lossy().to_string())
        .filter(|c| !matches!(c.as_str(), "index" | "syntax"))
        .collect();
    cmds.sort();
    let missing: Vec<&String> = cmds.iter().filter(|c| !COMMANDS.contains(&c.as_str())).collect();
    println!("\n## Commands\n\n{}/{} covered. Missing: {}", cmds.len() - missing.len(), cmds.len(), missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
}
