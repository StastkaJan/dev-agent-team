use super::*;

// ---------- pure helpers ----------

/// First Jira-style key (APP-6481) in a branch name or title.
pub fn ticket_key(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let alnum = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_alphanumeric());
    for i in 0..b.len() {
        if !b[i].is_ascii_uppercase() || (i > 0 && alnum(i - 1)) {
            continue;
        }
        let mut j = i;
        while j < b.len() && (b[j].is_ascii_uppercase() || b[j].is_ascii_digit()) {
            j += 1;
        }
        let mut k = j + 1;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if j - i >= 2 && b.get(j) == Some(&b'-') && k > j + 1 && !alnum(k) {
            return Some(s[i..k].to_string());
        }
    }
    None
}

/// Lockfiles and build output: nobody reviews these.
pub fn ignored(path: &str) -> bool {
    const LOCKS: &[&str] = &["package-lock.json", "yarn.lock", "composer.lock", "pnpm-lock.yaml", "Cargo.lock"];
    LOCKS.iter().any(|l| path.ends_with(l))
        || path.contains(".min.")
        || path.ends_with(".map")
        || path.ends_with(".snap")
        || path.starts_with("dist/")
        || path.contains("/dist/")
}

/// New-side line numbers present in the diff, per file (where inline comments can go).
pub fn new_side_lines(diff: &str) -> BTreeMap<String, BTreeSet<u64>> {
    let mut out: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    let mut file = String::new();
    let mut n = 0u64;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            file = rest.rsplit_once(" b/").map(|(_, f)| f.to_string()).unwrap_or_default();
            out.entry(file.clone()).or_default();
        } else if line.starts_with("+++") || line.starts_with("---") {
        } else if let Some(h) = line.strip_prefix("@@ ") {
            n = h.split(' ').nth(1).and_then(|p| p.trim_start_matches('+').split(',').next()?.parse().ok()).unwrap_or(0);
        } else if line.starts_with('+') || line.starts_with(' ') {
            out.entry(file.clone()).or_default().insert(n);
            n += 1;
        }
    }
    out
}

/// Diff adds code in an area the security lens should look at.
pub fn security_relevant(diff: &str) -> bool {
    const HINTS: &[&str] = &[
        "postmessage", "innerhtml", "outerhtml", "eval(", "new function", "document.write", "cookie",
        "localstorage", "sessionstorage", "iframe", "content-security-policy", "csp", "password", "token",
        "secret", "auth", "select ", "insert into", "update ", "delete from", "exec(", "child_process",
        "unserialize", "deserialize", "redirect", "window.location", "file_get_contents",
    ];
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .any(|l| {
            let l = l.to_lowercase();
            HINTS.iter().any(|h| l.contains(h))
        })
}

/// Files a job opened with Read (repo-relative), from its stream transcript.
pub fn files_read(stream: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in stream.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            if c["type"] == "tool_use" && c["name"] == "Read" {
                if let Some(p) = c["input"]["file_path"].as_str() {
                    out.insert(p.trim_start_matches("/work/").to_string());
                }
            }
        }
    }
    out
}

/// After a round: Some(saturated) when the loop stops, None to run another round.
pub fn stop_after(round: u32, min: u32, max: u32, new: usize, unread: usize) -> Option<bool> {
    let quiet = new == 0 && unread == 0;
    if round >= min && quiet {
        Some(false)
    } else if round >= max {
        Some(true)
    } else {
        None
    }
}

pub(super) fn same_claim(a: &Value, b: &Value) -> bool {
    let norm = |v: &Value| v["claim"].as_str().unwrap_or("").trim().to_lowercase();
    a["file"] == b["file"] && a["repo"] == b["repo"] && norm(a) == norm(b)
}

/// An earlier posted comment seen as a finding, for `same_claim` and the verifier's `known`.
pub(super) fn previous_as_finding(p: &Value) -> Value {
    json!({"id": p["id"], "file": p["file"], "repo": p["repo"], "line": p["line"], "claim": p["text"], "severity": "previous"})
}

/// `previous` for the next pass: the earlier comments not reported `addressed` or `outdated`, then
/// this pass's posted ones; ids renumbered p1…pN.
pub(crate) fn carry_previous(previous: &[Value], status: &BTreeMap<String, Value>, posted: Vec<Value>) -> Vec<Value> {
    let gone = |p: &Value| p["id"].as_str().and_then(|id| status.get(id)).is_some_and(|s| s["status"] == "addressed" || s["status"] == "outdated");
    previous.iter().filter(|p| !gone(p)).cloned().chain(posted).enumerate()
        .map(|(i, mut c)| { c["id"] = json!(format!("p{}", i + 1)); c }).collect()
}

/// Earlier comments still open this pass (a reviewer said `open`, or none said otherwise), with
/// the reviewer's note: MyReview's "Still open from last review" group.
pub(super) fn open_previous(r: &Review) -> Vec<Value> {
    r.previous.iter().filter_map(|p| {
        let st = p["id"].as_str().and_then(|id| r.previous_status.get(id));
        let status = st.and_then(|s| s["status"].as_str()).unwrap_or("open");
        (status == "open").then(|| { let mut p = p.clone(); p["note"] = st.map(|s| s["note"].clone()).unwrap_or(Value::Null); p })
    }).collect()
}

/// The open earlier comment a submitted comment repeats: same file, line within ±3, and a team
/// draft the member didn't edit (its text is the kept finding's comment). Member text always posts.
pub(super) fn duplicate_of_open(r: &Review, c: &Value, line: Option<u64>) -> Option<String> {
    if c["source"] != "team" { return None; }
    let file = c["file"].as_str()?;
    let unedited = r.findings.iter().any(|f| f["file"] == file && f["comment"].as_str().map(str::trim) == c["text"].as_str().map(str::trim));
    if !unedited { return None; }
    open_previous(r).into_iter().find(|p| p["file"] == file && match (p["line"].as_u64(), line) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 3,
        (None, None) => true,
        _ => false,
    }).and_then(|p| p["id"].as_str().map(String::from))
}

/// A candidate's `file` is `<repo>/<path>` in a multi-repo run (the diff's paths): the repo
/// goes to `repo`, the path stays. The longest matching repo name wins.
pub(super) fn split_repo(repos: &[String], primary: &str, f: &mut Value) {
    let file = f["file"].as_str().unwrap_or_default().to_string();
    let hit = repos.iter().filter(|r| file.strip_prefix(r.as_str()).is_some_and(|x| x.starts_with('/'))).max_by_key(|r| r.len());
    if let Some(r) = hit {
        f["file"] = json!(file[r.len() + 1..]);
        f["repo"] = json!(r);
    } else if f["repo"].is_null() {
        f["repo"] = json!(primary);
    }
}

/// The path as the diff names it: `<repo>/<file>` when the finding has a repo.
pub(super) fn prefixed(f: &Value) -> String {
    let file = f["file"].as_str().unwrap_or_default();
    f["repo"].as_str().map_or(file.to_string(), |r| format!("{r}/{file}"))
}

pub(super) fn brief(f: &Value) -> Value {
    json!({"id": f["id"], "file": prefixed(f), "line": f["line"], "severity": f["severity"],
           "claim": f["claim"], "reason": f["reason"]})
}

/// ADR 0035: structure findings kept per round, at most.
pub(super) const MAX_STRUCTURE: usize = 3;

/// The structure_reviewer's findings as candidates, the ones that delete the most first. The
/// shape is the suggestion; `rule_key` is `structure/<kind>` (ADR 0024 counts repeats by it).
pub(crate) fn structure_candidates(out: &Value) -> Vec<Value> {
    let mut found: Vec<Value> = out["payload"]["findings"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|f| f["shape"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .map(|f| {
            let outside = f["outside_diff"] == true;
            json!({"id": f["id"], "file": f["file"], "line": f["line"], "claim": f["claim"],
                "evidence": format!("simpler shape: {}; deletes: {}", f["shape"].as_str().unwrap_or_default(), f["deletes"].as_str().unwrap_or_default()),
                "suggestion": f["shape"], "severity": if outside { "nit" } else { f["severity"].as_str().unwrap_or("nit") },
                "source": "structure", "kind": "structure", "outside_diff": outside, "deleted_lines": f["deleted_lines"],
                "rule_key": format!("structure/{}", f["sub_key"].as_str().filter(|s| !s.is_empty()).unwrap_or("shape"))})
        }).collect();
    found.sort_by_key(|f| std::cmp::Reverse(f["deleted_lines"].as_u64().unwrap_or(0)));
    found
}

pub(super) fn blocks(f: &Value) -> bool {
    f["severity"] != "nit"
}
