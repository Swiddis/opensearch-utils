//! Registry + ledger + survey -> markdown report.
//!
//!   cargo run --bin report [-- --survey <survey.jsonl>]   bug/family status (default survey: $PPL_SURVEY)
//!   cargo run --bin report -- gaps [<ppl docs dir>]        documented functions/commands not in the registry

use ppl_hegel::records::{History, Ledger, SurveyRecord};
use ppl_hegel::registry::{Bug, Registry, Triage};
use ppl_hegel::spec::COMMANDS;
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, path::Path};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let reg = Registry::global();
    if args.first().map(String::as_str) == Some("gaps") {
        let home = std::env::var("HOME").unwrap();
        let docs = args.get(1).cloned().unwrap_or(format!("{home}/workplace/sql/docs/user/ppl"));
        return gaps(reg, Path::new(&docs));
    }
    let survey = args
        .windows(2)
        .find(|w| w[0] == "--survey")
        .map(|w| w[1].clone())
        .or_else(|| std::env::var("PPL_SURVEY").ok());
    status(reg, survey.as_deref());
}

fn gh(b: &Bug) -> String {
    if b.gh.is_empty() { "**none**".into() } else { b.gh.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" ") }
}

/// (first seen, fixed at, latest state) as table cells.
fn history_cells(h: &History) -> (String, String, String) {
    let dash = || "—".to_string();
    let latest = h
        .latest
        .as_ref()
        .map(|(c, ok)| format!("{} @{c}", if *ok { "reproduces" } else { "**changed**" }))
        .unwrap_or_else(dash);
    (h.first_seen.clone().unwrap_or_else(dash), h.fixed_at.clone().unwrap_or_else(dash), latest)
}

fn status(reg: &Registry, survey: Option<&str>) {
    let ledger = Ledger::load(Ledger::default_path());
    let cases = survey.map(|p| SurveyRecord::load_all(Path::new(p))).unwrap_or_default();
    let mut hits: BTreeMap<&str, usize> = BTreeMap::new();
    for c in &cases {
        for b in &c.bugs {
            *hits.entry(b).or_default() += 1;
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
        println!("Survey: `{p}`, {} cases. Repro ledger: {} rows.\n", cases.len(), ledger.rows().len());
    } else {
        println!("No survey given (`--survey <file>` or `$PPL_SURVEY`). Repro ledger: {} rows.\n", ledger.rows().len());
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
        let (first, fixed, last) = history_cells(&ledger.history(&b.id));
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
    list("No GH issue (confirmed)", bugs.iter().filter(|b| b.gh.is_empty() && b.triage == Triage::Confirmed).collect());
    list("Needs a decision on intent", bugs.iter().filter(|b| b.triage == Triage::NeedsDecision).collect());
    list("No repro", bugs.iter().filter(|b| b.repro.is_empty()).collect());
    list(
        "Latest repro run changed (fixed? update the record)",
        bugs.iter().filter(|b| ledger.history(&b.id).latest.is_some_and(|(_, ok)| !ok)).collect(),
    );
    let orphans: BTreeSet<&String> = sites.keys().filter(|b| !reg.bugs.contains_key(*b)).collect();
    if !orphans.is_empty() {
        println!("- Sites pointing at missing bugs: {orphans:?}");
    }

    if !cases.is_empty() {
        println!("\n## Survey outcomes\n");
        let mut buckets: BTreeMap<&str, usize> = BTreeMap::new();
        for c in &cases {
            *buckets.entry(c.outcome.label()).or_default() += 1;
        }
        println!("| bucket | cases | share |\n|---|---|---|");
        for (b, n) in &buckets {
            println!("| {b} | {n} | {:.1}% |", 100.0 * *n as f64 / cases.len() as f64);
        }
        println!("\n### Unregistered findings (grouped, normalized message)\n");
        let mut groups: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (c, finding) in cases.iter().flat_map(|c| c.outcome.findings().map(move |f| (c, f))) {
            let key = normalize(finding);
            let q = c.query.clone();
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
