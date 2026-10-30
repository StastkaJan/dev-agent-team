//! Desktop app: tray, inbox, native notifications (ARCHITECTURE.md §12).
//! ponytail: reads/writes the orchestrator's SQLite directly (WAL makes that
//! safe on one machine); switch to the HTTP API when the orchestrator moves off-host.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

/// Bundle root: DAT_ROOT, else ~/.local/share/dev-agent-team for a deb/rpm install, else
/// the checkout this binary sits in (target/release/dat-app), else the checkout it was built from.
fn root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::var_os("DAT_ROOT").map(PathBuf::from)
            .or_else(dat_core::install::installed_root)
            .or_else(|| std::env::current_exe().ok()?.ancestors().find(|d| d.join("profiles/default/profile.yaml").is_file()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")))
    }).clone()
}

fn db_path() -> PathBuf {
    root().join("data/state.db")
}

fn open() -> Result<Connection, String> {
    let path = db_path();
    let c = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("{}: {e} (has `dat serve` run yet?)", path.display()))?;
    c.busy_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
    Ok(c)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[derive(Serialize)]
struct InboxItem {
    id: String,
    issue: String,
    kind: String,
    title: String,
    body: Value,
    created_at: i64,
}

#[derive(Serialize)]
struct Issue {
    key: String,
    state: String,
    repo: Option<String>,
    updated_at: i64,
    summary: Option<String>,
    cost_usd: f64,
    tokens: i64,
    /// `issue` (my ticket) or `review` (someone else's PR, §3.5).
    kind: String,
    package: String,
}

#[derive(Serialize)]
struct Cred {
    id: String,
    state: String,
    five_hour: Option<f64>,
    seven_day: Option<f64>,
    five_hour_reset: Option<i64>,
    seven_day_reset: Option<i64>,
    observed_at: Option<i64>,
    until: Option<i64>,
}

#[derive(Serialize)]
struct Event {
    ts: i64,
    kind: String,
    job_id: Option<String>,
    data: Value,
}

#[derive(Serialize)]
struct Entry {
    /// init | text | thinking | tool | result | done | error
    kind: &'static str,
    title: String,
    body: String,
    is_error: bool,
}

#[derive(Serialize)]
struct JobView {
    id: String,
    input: Value,
    /// job_finished event data (role, output, cost, tokens, error); null while running.
    finished: Value,
    entries: Vec<Entry>,
    next: usize,
}

#[derive(Serialize)]
struct IssueDetail {
    key: String,
    state: String,
    prev_state: Option<String>,
    created_at: i64,
    updated_at: i64,
    ctx: Value,
    events: Vec<Event>,
    cost_usd: f64,
    tokens: Value,
    /// Per model: {model: {input, output, cache_read, cache_write, cost_usd, jobs}}.
    models: Value,
    /// Estimated [5 h, weekly] quota percentage points (dat_core::quota).
    quota: [f64; 2],
}

fn open_inbox(c: &Connection) -> rusqlite::Result<Vec<InboxItem>> {
    let mut s = c.prepare(
        "SELECT id, team_id, kind, title, body_json, created_at FROM inbox WHERE state = 'open' ORDER BY created_at",
    )?;
    let rows = s.query_map([], |r| {
        Ok(InboxItem {
            id: r.get(0)?,
            issue: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            kind: r.get(2)?,
            title: r.get(3)?,
            body: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
            created_at: r.get(5)?,
        })
    })?;
    rows.collect()
}

#[tauri::command]
fn inbox() -> Result<Vec<InboxItem>, String> {
    open_inbox(&open()?).map_err(|e| e.to_string())
}

/// Same effect as `dat answer`: the orchestrator picks it up on its next tick.
#[tauri::command]
fn answer(id: String, text: String) -> Result<(), String> {
    let c = open()?;
    let n = c
        .execute(
            "UPDATE inbox SET state='answered', answered_at=?2, answer_json=?3 WHERE id=?1 AND state='open'",
            params![id, now(), text.trim()],
        )
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err(format!("{id} is no longer open"));
    }
    c.execute(
        "INSERT INTO events (ts, kind, json) VALUES (?1, 'inbox_answered', ?2)",
        params![now(), serde_json::json!({"id": id, "via": "app"}).to_string()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn issues() -> Result<Vec<Issue>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT i.key, i.state, i.repo, i.updated_at, COALESCE(json_extract(i.ctx, '$.issue.summary'), json_extract(i.ctx, '$.review.info.title')),
                    COALESCE(SUM(json_extract(e.json, '$.cost_usd')), 0),
                    COALESCE(SUM(COALESCE(json_extract(e.json, '$.tokens.input'), 0)
                               + COALESCE(json_extract(e.json, '$.tokens.output'), 0)
                               + COALESCE(json_extract(e.json, '$.tokens.cache_read'), 0)
                               + COALESCE(json_extract(e.json, '$.tokens.cache_write'), 0)), 0),
                    CASE WHEN json_type(i.ctx, '$.review') = 'object' THEN 'review' ELSE 'issue' END,
                    COALESCE(json_extract(i.ctx, '$.package.id'), 'team')
             FROM issues i LEFT JOIN events e ON e.team_id = i.key AND e.kind = 'job_finished'
             GROUP BY i.key ORDER BY i.updated_at DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([], |r| {
            Ok(Issue {
                key: r.get(0)?,
                state: r.get(1)?,
                repo: r.get(2)?,
                updated_at: r.get(3)?,
                summary: r.get(4)?,
                cost_usd: r.get(5)?,
                tokens: r.get(6)?,
                kind: r.get(7)?,
                package: r.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

#[tauri::command]
fn creds() -> Result<Vec<Cred>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT id, state, five_hour, seven_day, five_hour_reset, seven_day_reset, observed_at, exhausted_until
             FROM credentials ORDER BY id",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([], |r| {
            Ok(Cred {
                id: r.get(0)?,
                state: r.get(1)?,
                five_hour: r.get(2)?,
                seven_day: r.get(3)?,
                five_hour_reset: r.get(4)?,
                seven_day_reset: r.get(5)?,
                observed_at: r.get(6)?,
                until: r.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

#[tauri::command]
fn issue_detail(key: String) -> Result<IssueDetail, String> {
    let c = open()?;
    let (state, prev_state, created_at, updated_at, ctx): (String, Option<String>, i64, i64, String) = c
        .query_row(
            "SELECT state, prev_state, created_at, updated_at, ctx FROM issues WHERE key = ?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|e| format!("{key}: {e}"))?;
    let mut s = c
        .prepare("SELECT ts, kind, job_id, json FROM events WHERE team_id = ?1 ORDER BY seq DESC LIMIT 500")
        .map_err(|e| e.to_string())?;
    let quota = dat_core::quota::load(&c).map_err(|e| e.to_string())?;
    let mut events: Vec<Event> = s
        .query_map([&key], |r| {
            Ok(Event {
                ts: r.get(0)?,
                kind: r.get(1)?,
                job_id: r.get(2)?,
                data: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null),
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| e.to_string())?;
    // estimated 5 h / weekly quota per job (dat_core::quota), and the issue's total
    let mut quota_total = [0.0; 2];
    for e in events.iter_mut().filter(|e| e.kind == "job_finished") {
        if let Some(q) = e.job_id.as_ref().and_then(|j| quota.get(j)) {
            e.data["quota"] = serde_json::json!(q);
        }
    }
    let ids: Vec<String> = c
        .prepare("SELECT job_id FROM events WHERE team_id = ?1 AND kind = 'job_finished' AND job_id IS NOT NULL")
        .and_then(|mut s| s.query_map([&key], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    for q in ids.iter().filter_map(|j| quota.get(j)) {
        quota_total[0] += q[0];
        quota_total[1] += q[1];
    }
    let (cost_usd, input, output, cache_read, cache_write): (f64, i64, i64, i64, i64) = c
        .query_row(
            "SELECT COALESCE(SUM(json_extract(json, '$.cost_usd')), 0),
                    COALESCE(SUM(json_extract(json, '$.tokens.input')), 0),
                    COALESCE(SUM(json_extract(json, '$.tokens.output')), 0),
                    COALESCE(SUM(json_extract(json, '$.tokens.cache_read')), 0),
                    COALESCE(SUM(json_extract(json, '$.tokens.cache_write')), 0)
             FROM events WHERE team_id = ?1 AND kind = 'job_finished'",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|e| e.to_string())?;
    let tokens = serde_json::json!({"input": input, "output": output, "cache_read": cache_read,
        "cache_write": cache_write, "total": input + output + cache_read + cache_write});
    let models = issue_models(&c, &key).map_err(|e| e.to_string())?;
    Ok(IssueDetail {
        key,
        state,
        prev_state,
        created_at,
        updated_at,
        ctx: serde_json::from_str(&ctx).unwrap_or(Value::Null),
        events,
        cost_usd,
        tokens,
        models,
        quota: quota_total,
    })
}

fn issue_models(c: &Connection, key: &str) -> rusqlite::Result<Value> {
    let mut s = c.prepare(
        "SELECT m.key, COUNT(*), SUM(json_extract(m.value, '$.input')), SUM(json_extract(m.value, '$.output')),
                SUM(json_extract(m.value, '$.cache_read')), SUM(json_extract(m.value, '$.cache_write')),
                SUM(json_extract(m.value, '$.cost_usd'))
         FROM events e, json_each(e.json, '$.models') m
         WHERE e.team_id = ?1 AND e.kind = 'job_finished' AND json_type(e.json, '$.models') = 'object' GROUP BY m.key ORDER BY 7 DESC",
    )?;
    let rows = s.query_map([key], |r| {
        Ok((r.get::<_, String>(0)?, serde_json::json!({"jobs": r.get::<_, i64>(1)?, "input": r.get::<_, i64>(2)?,
            "output": r.get::<_, i64>(3)?, "cache_read": r.get::<_, i64>(4)?, "cache_write": r.get::<_, i64>(5)?,
            "cost_usd": r.get::<_, f64>(6)?})))
    })?;
    Ok(Value::Object(rows.collect::<rusqlite::Result<_>>()?))
}

const MAX_BODY: usize = 4000;

fn clip(s: &str) -> String {
    if s.len() <= MAX_BODY {
        return s.to_string();
    }
    let end = (0..=MAX_BODY).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    format!("{}\n… ({} more chars)", &s[..end], s.len() - end)
}

/// The argument that says what a tool call does, for the one-line title.
fn tool_title(name: &str, input: &Value) -> String {
    let key = ["file_path", "command", "pattern", "path", "url", "description"]
        .iter()
        .find_map(|k| input[*k].as_str());
    match key {
        Some(v) => format!("{name}: {}", v.lines().next().unwrap_or("")),
        None => name.to_string(),
    }
}

fn entries(line: &str) -> Vec<Entry> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
    let e = |kind, title: String, body: String, is_error| Entry { kind, title, body, is_error };
    let blocks = || v["message"]["content"].as_array().cloned().unwrap_or_default();
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => vec![e("init", format!("started · {}", v["model"].as_str().unwrap_or("")),
            format!("tools: {}", v["tools"].as_array().map(|t| t.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()), false)],
        Some("assistant") => blocks()
            .iter()
            .filter_map(|b| match b["type"].as_str() {
                Some("text") => Some(e("text", "says".into(), clip(b["text"].as_str().unwrap_or("")), v["is_api_error_message"] == true)),
                Some("thinking") => b["thinking"].as_str().filter(|t| !t.is_empty())
                    .map(|t| e("thinking", "thinks".into(), clip(t), false)),
                Some("tool_use") => Some(e("tool", tool_title(b["name"].as_str().unwrap_or("tool"), &b["input"]),
                    clip(&serde_json::to_string_pretty(&b["input"]).unwrap_or_default()), false)),
                _ => None,
            })
            .collect(),
        Some("user") => blocks()
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                let text = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                    _ => String::new(),
                };
                e("result", "result".into(), clip(&text), b["is_error"] == true)
            })
            .collect(),
        Some("result") => vec![e("done", format!("finished · {} turns · ${:.4}", v["num_turns"], v["total_cost_usd"].as_f64().unwrap_or(0.0)),
            String::new(), v["is_error"] == true)],
        // `codex exec --json`
        Some("thread.started") => vec![e("init", "started · codex".into(), String::new(), false)],
        Some("item.started") if v["item"]["type"] == "command_execution" =>
            vec![e("tool", tool_title("Shell", &v["item"]), String::new(), false)],
        Some("item.completed") => {
            let i = &v["item"];
            let text = |k: &str| clip(i[k].as_str().unwrap_or(""));
            match i["type"].as_str() {
                Some("agent_message") => vec![e("text", "says".into(), text("text"), false)],
                Some("reasoning") => vec![e("thinking", "thinks".into(), text("text"), false)],
                Some("command_execution") => vec![e("result", "result".into(), text("aggregated_output"), i["status"] == "failed")],
                _ => vec![],
            }
        }
        Some("turn.completed") => vec![e("done", format!("finished · {} output tokens", v["usage"]["output_tokens"]), String::new(), false)],
        Some("turn.failed") => vec![e("error", "failed".into(), clip(v["error"]["message"].as_str().unwrap_or("")), true)],
        _ => vec![],
    }
}

/// A job's input, outcome and transcript from line `from` on (poll while running).
#[tauri::command]
fn job(id: String, from: usize) -> Result<JobView, String> {
    if id.contains('/') || id.contains("..") {
        return Err("bad job id".into());
    }
    let dir = root().join("data/jobs").join(&id);
    let input = std::fs::read_to_string(dir.join("input.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let c = open()?;
    let mut finished: Value = c
        .query_row("SELECT json FROM events WHERE job_id = ?1 AND kind = 'job_finished' ORDER BY seq DESC LIMIT 1", [&id], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    if finished.is_object() {
        if let Some(q) = dat_core::quota::load(&c).ok().and_then(|m| m.get(&id).copied()) {
            finished["quota"] = serde_json::json!(q);
        }
    }
    let text = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let entries = lines.iter().skip(from).flat_map(|l| entries(l)).collect();
    Ok(JobView { id, input, finished, entries, next: lines.len() })
}

#[derive(Serialize)]
struct Review {
    diff: String,
    base: String,
    branch: Option<String>,
    pr_url: Option<String>,
    /// The diff is only what came after the last push to the PR.
    incremental: bool,
    pr_body: Option<String>,
    /// Review track: team-drafted comments (verified findings) to prefill.
    pr_review: bool,
    provider: Option<String>,
    drafts: Vec<Value>,
}

/// Branch diff for in-app review, straight from the team's worktree.
#[tauri::command]
async fn review(key: String) -> Result<Review, String> {
    let ctx: Value = open()?
        .query_row("SELECT ctx FROM issues WHERE key = ?1", [&key], |r| r.get::<_, String>(0))
        .map_err(|e| format!("{key}: {e}"))
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
    // After a push, only what came since it: the PR already has the rest.
    let since = ctx["pushed_sha"].as_str().or(ctx["base_sha"].as_str());
    let (Some(wt), Some(base)) = (ctx["worktree"].as_str(), since) else {
        return Err("no code yet: the team hasn't started this issue's worktree".into());
    };
    if let Some(worker) = ctx["worker"].as_str() {
        return Err(format!("this run's worktree is on worker {worker}; review it there"));
    }
    // The agent can rewrite the worktree's .git: git runs on its pinned git dir, without
    // external diff drivers or textconv.
    let out = dat_core::git::pinned_cmd(std::path::Path::new(wt))
        .map_err(|e| e.to_string())?
        .args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-U5", &format!("{base}...HEAD")])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let config = settings().await?;
    let provider = config["repos"].as_array().and_then(|repos| repos.iter().find(|r| r["name"] == ctx["repo"]))
        .and_then(|r| r["vcs"].as_str()).map(String::from);
    Ok(Review {
        provider,
        diff: String::from_utf8_lossy(&out.stdout).into_owned(),
        base: base.to_string(),
        branch: ctx["branch"].as_str().map(String::from),
        pr_url: ctx["pr"]["url"].as_str().map(String::from),
        incremental: ctx["pushed_sha"].is_string(),
        pr_body: ctx["pr_body"].as_str().map(String::from),
        pr_review: ctx["review"].is_object(),
        drafts: ctx["review"]["findings"].as_array().or(ctx["self_review"]["findings"].as_array()).cloned().unwrap_or_default(),
    })
}

/// Picked up by `dat serve` before the issue's next step (§ in-app review).
#[tauri::command]
fn submit_review(key: String, verdict: String, summary: String, comments: Value) -> Result<(), String> {
    if !["approve", "request_changes", "comment", "skip"].contains(&verdict.as_str()) {
        return Err(format!("unknown verdict {verdict}"));
    }
    let answer = serde_json::json!({"verdict": verdict, "summary": summary, "comments": comments});
    let c = open()?;
    c.execute(
        "INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at, answered_at, answer_json)
         VALUES (?1, ?2, 'review', ?3, '{}', 'answered', ?4, ?4, ?5)",
        params![format!("{key}-review-{}", now()), key, format!("{key}: your review"), now(), answer.to_string()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Serialize)]
struct Finding {
    id: String,
    issue: String,
    repo: Option<String>,
    role: Option<String>,
    status: Option<String>,
    severity: Option<String>,
    finding: Value,
}

/// Review findings; one issue's, or all of them (deferred nits per repo).
#[tauri::command]
fn findings(key: Option<String>) -> Result<Vec<Finding>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT id, team_id, repo, source_role, status, verdict_severity, json FROM findings
             WHERE ?1 IS NULL OR team_id = ?1 ORDER BY repo, team_id, id",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([&key], |r| {
            Ok(Finding {
                id: r.get(0)?,
                issue: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                repo: r.get(2)?,
                role: r.get(3)?,
                status: r.get(4)?,
                severity: r.get(5)?,
                finding: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

/// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
#[tauri::command]
fn log_ui_error(message: String) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(root().join("data/app-ui-errors.log")) {
        let _ = writeln!(f, "[{}] {}", now(), message.trim());
    }
}

/// http(s) → browser; `local://<repo>/pr/<id>` → the sandbox PR's review page.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string());
    }
    let rest = url.strip_prefix("local://").ok_or_else(|| format!("can't open {url}"))?;
    let (repo, id) = rest.split_once("/pr/").ok_or_else(|| format!("unexpected local url {url}"))?;
    let page = root().join("data/local/prs").join(repo).join(format!("{id}.html"));
    if !page.exists() {
        return Err(format!("no review page for {url} (created when the PR is opened or updated)"));
    }
    app.opener().open_path(page.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

fn dat_bin(root: &std::path::Path) -> PathBuf {
    // A deb/rpm install puts dat next to dat-app in /usr/bin.
    let sibling = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat")));
    ["target/release/dat", "target/debug/dat"].iter().map(|p| root.join(p)).chain(sibling)
        .find(|p| p.exists()).unwrap_or_else(|| PathBuf::from("dat"))
}

/// Run the orchestrator CLI; it holds the tracker credentials, the app doesn't.
async fn dat(args: Vec<String>) -> Result<String, String> {
    dat_input(args, None).await
}

async fn dat_input(args: Vec<String>, input: Option<String>) -> Result<String, String> {
    let root = root();
    let bin = dat_bin(&root);
    let writes_settings = input.is_some() && args.first().is_some_and(|a| a == "settings");
    let out = tauri::async_runtime::spawn_blocking(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = if writes_settings { Some(SETTINGS_WRITE.lock().unwrap()) } else { None };
        let mut child = Command::new(bin).arg("--root").arg(root).args(args)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input.as_bytes())?;
        }
        child.wait_with_output()
    }).await.map_err(|e| e.to_string())?.map_err(|e: std::io::Error| e.to_string())?;
    if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).into_owned()) }
    else { Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("Error: ").to_string()) }
}

#[tauri::command]
async fn settings() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["settings".into()]).await?).map_err(|e| e.to_string())
}

#[tauri::command]
async fn settings_action(action: String, input: Value) -> Result<Value, String> {
    if !matches!(action.as_str(), "save" | "profile" | "reset" | "doctor" | "secret" | "install" | "remove" | "workers" | "workers-save") {
        return Err("Unknown settings action".into());
    }
    let value = serde_json::from_str(&dat_input(vec!["settings".into(), "--action".into(), action], Some(input.to_string())).await?)
        .map_err(|e| e.to_string())?;
    Ok(value)
}

/// Worker names reach dat as argv after `--`; this keeps them to dat's own rule.
fn worker_name(name: &str) -> Result<(), String> {
    if (1..=128).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { Ok(()) }
    else { Err(format!("invalid worker name {name:?}")) }
}

/// config/local/<profile>/profile.yaml: where workers live (spec §7.1).
fn local_profile_file(root: &std::path::Path, profile: &str) -> Result<PathBuf, String> {
    if profile.is_empty() || !profile.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("invalid profile name".into());
    }
    Ok(root.join("config/local").join(profile).join("profile.yaml"))
}

/// Live status of every worker (`dat worker status --json`): each within 15 s, in parallel.
#[tauri::command]
async fn worker_status() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["worker".into(), "status".into(), "--json".into()]).await?).map_err(|e| e.to_string())
}

/// Test connection: `dat worker check --json`, failures in the result.
#[tauri::command]
async fn worker_check(name: String) -> Result<Value, String> {
    worker_name(&name)?;
    serde_json::from_str(&dat(vec!["worker".into(), "check".into(), "--json".into(), "--".into(), name]).await?).map_err(|e| e.to_string())
}

/// Streams `dat worker setup --json` into `on_event`; one setup per worker at a time. Returns
/// the final `{"done": true, "ok": …}` line (with `"error"` when setup couldn't start).
#[tauri::command]
async fn worker_setup(name: String, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    worker_name(&name)?;
    static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    {
        let mut running = RUNNING.lock().unwrap();
        if running.contains(&name) {
            return Err(format!("{name} is already being set up"));
        }
        running.push(name.clone());
    }
    let n = name.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        use std::io::{BufRead, Read};
        use std::process::{Command, Stdio};
        let root = root();
        let mut child = Command::new(dat_bin(&root)).arg("--root").arg(&root).args(["worker", "setup", "--json", "--"]).arg(&n)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        // stderr is drained alongside, so a chatty one can't fill its pipe and stall setup.
        let mut stderr = child.stderr.take().unwrap();
        let drain = std::thread::spawn(move || { let mut s = String::new(); let _ = stderr.read_to_string(&mut s); s });
        let mut done = Value::Null;
        for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
            if e["done"] == true { done = e; } else { let _ = on_event.send(e); }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let err = drain.join().unwrap_or_default();
        if status.success() && !done.is_null() { Ok(done) } else { Err(setup_failure(&status.to_string(), &err)) }
    }).await.map_err(|e| e.to_string());
    RUNNING.lock().unwrap().retain(|x| x != &name);
    result?
}

/// Why a `dat worker setup` ended without its `done` line: the exit status and the end of
/// dat's own stderr (at most 2 KiB).
fn setup_failure(status: &str, stderr: &str) -> String {
    let err = stderr.trim().trim_start_matches("Error: ");
    let mut cut = err.len().saturating_sub(2048);
    while !err.is_char_boundary(cut) { cut += 1; }
    let tail = &err[cut..];
    let mut msg = format!("dat worker setup ended without a result ({status})");
    if !tail.is_empty() {
        msg.push_str(": ");
        if cut > 0 { msg.push('…'); }
        msg.push_str(tail);
    }
    msg
}

/// Open config file: the active profile's local file in the system editor, made first if
/// missing (as `{}`: an empty overlay would replace the whole profile).
#[tauri::command]
fn open_config(app: AppHandle) -> Result<String, String> {
    let root = root();
    let profile = std::env::var("DAT_PROFILE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::fs::read_to_string(root.join("config/active_profile")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "default".into())
    });
    let file = local_profile_file(&root, &profile)?;
    if !file.exists() {
        use std::io::Write;
        std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
        // create_new: never clobber a file a save wrote in between.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
            Ok(mut f) => f.write_all(format!("# Your settings for profile {profile}, on top of profiles/{profile}/profile.yaml; not in Git.\n{{}}\n").as_bytes())
                .map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    app.opener().open_path(file.display().to_string(), None::<&str>).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}

/// Live usage via `dat creds --refresh` (one tiny Haiku call per credential).
#[tauri::command]
async fn refresh_creds() -> Result<(), String> {
    dat(vec!["creds".into(), "--refresh".into()]).await.map(|_| ())
}

#[tauri::command]
async fn mcp_status() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["mcp".into(), "status".into(), "--json".into()]).await?).map_err(|e| e.to_string())
}

#[tauri::command]
async fn mcp_login_origins(server: String) -> Result<Vec<String>, String> {
    serde_json::from_str(&dat(vec!["mcp".into(), "login".into(), server, "--origins-only".into()]).await?).map_err(|e| e.to_string())
}

#[tauri::command]
async fn mcp_login(server: String, origins: Vec<String>) -> Result<(), String> {
    dat(vec!["mcp".into(), "login".into(), server, "--yes-origins".into(), origins.join(",")]).await.map(|_| ())
}

#[derive(Serialize)]
struct ModelUsage {
    model: String,
    jobs: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cost_usd: f64,
}

/// Tokens and cost per model since `since` (unix seconds), from finished jobs.
#[tauri::command]
fn usage(since: i64) -> Result<Vec<ModelUsage>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT m.key, COUNT(*),
                    SUM(json_extract(m.value, '$.input')), SUM(json_extract(m.value, '$.output')),
                    SUM(json_extract(m.value, '$.cache_read')), SUM(json_extract(m.value, '$.cache_write')),
                    SUM(json_extract(m.value, '$.cost_usd'))
             FROM events e, json_each(e.json, '$.models') m
             WHERE e.kind = 'job_finished' AND e.ts >= ?1 AND json_type(e.json, '$.models') = 'object'
             GROUP BY m.key ORDER BY 7 DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([since], |r| {
            Ok(ModelUsage {
                model: r.get(0)?,
                jobs: r.get(1)?,
                input: r.get(2)?,
                output: r.get(3)?,
                cache_read: r.get(4)?,
                cache_write: r.get(5)?,
                cost_usd: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct ActionUsage {
    run: Option<String>,
    summary: Option<String>,
    role: Option<String>,
    jobs: i64,
    tokens: i64,
    cost_usd: f64,
    last: i64,
}

/// Tokens and cost per run and agent role since `since`: what the spend was for.
#[tauri::command]
fn usage_actions(since: i64) -> Result<Vec<ActionUsage>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT e.team_id, COALESCE(json_extract(i.ctx, '$.issue.summary'), json_extract(i.ctx, '$.review.info.title')),
                    json_extract(e.json, '$.role'), COUNT(*),
                    COALESCE(SUM(COALESCE(json_extract(e.json, '$.tokens.input'), 0) + COALESCE(json_extract(e.json, '$.tokens.output'), 0)
                      + COALESCE(json_extract(e.json, '$.tokens.cache_read'), 0) + COALESCE(json_extract(e.json, '$.tokens.cache_write'), 0)), 0),
                    COALESCE(SUM(json_extract(e.json, '$.cost_usd')), 0), MAX(e.ts)
             FROM events e LEFT JOIN issues i ON i.key = e.team_id
             WHERE e.kind = 'job_finished' AND e.ts >= ?1
             GROUP BY e.team_id, json_extract(e.json, '$.role') ORDER BY 6 DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([since], |r| {
            Ok(ActionUsage {
                run: r.get(0)?,
                summary: r.get(1)?,
                role: r.get(2)?,
                jobs: r.get(3)?,
                tokens: r.get(4)?,
                cost_usd: r.get(5)?,
                last: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct UsagePoint {
    /// Bucket start, unix seconds (aligned to local time via `offset`).
    t: i64,
    model: String,
    tokens: i64,
    cost_usd: f64,
}

/// Per-model tokens and cost in `bucket`-second buckets since `since`.
/// `offset` = local UTC offset in seconds, so day buckets start at local midnight.
#[tauri::command]
fn usage_series(since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String> {
    let bucket = bucket.max(60);
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT ((e.ts + ?3) / ?2) * ?2 - ?3 AS t, m.key,
                    SUM(COALESCE(json_extract(m.value, '$.input'), 0) + COALESCE(json_extract(m.value, '$.output'), 0)
                      + COALESCE(json_extract(m.value, '$.cache_read'), 0) + COALESCE(json_extract(m.value, '$.cache_write'), 0)),
                    SUM(json_extract(m.value, '$.cost_usd'))
             FROM events e, json_each(e.json, '$.models') m
             WHERE e.kind = 'job_finished' AND e.ts >= ?1 AND json_type(e.json, '$.models') = 'object'
             GROUP BY t, m.key ORDER BY t",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map(rusqlite::params![since, bucket, offset], |r| {
            Ok(UsagePoint { t: r.get(0)?, model: r.get(1)?, tokens: r.get(2)?, cost_usd: r.get(3)? })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct QuotaSample {
    ts: i64,
    credential: String,
    five_hour: Option<f64>,
    seven_day: Option<f64>,
    five_hour_reset: Option<i64>,
    seven_day_reset: Option<i64>,
}

/// Subscription quota readings (5 h / weekly utilization) since `since`, plus the
/// last reading before it so lines start at the left edge.
#[tauri::command]
fn quota_series(since: i64) -> Result<Vec<QuotaSample>, String> {
    let c = open()?;
    let mut s = c
        .prepare(
            "SELECT ts, credential_id, five_hour, seven_day, five_hour_reset, seven_day_reset FROM quota_samples q
             WHERE ts >= ?1 OR ts = (SELECT MAX(ts) FROM quota_samples p WHERE p.credential_id = q.credential_id AND ts < ?1)
             ORDER BY ts",
        )
        .map_err(|e| e.to_string())?;
    let rows = s
        .query_map([since], |r| {
            Ok(QuotaSample {
                ts: r.get(0)?,
                credential: r.get(1)?,
                five_hour: r.get(2)?,
                seven_day: r.get(3)?,
                five_hour_reset: r.get(4)?,
                seven_day_reset: r.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<_>>().map_err(|e| e.to_string())
}

/// Last result of a slow list (tickets, review requests), so tabs open instantly.
fn cache_path(name: &str) -> PathBuf {
    let root = root();
    let profile = std::env::var("DAT_PROFILE").ok().filter(|p| !p.is_empty())
        .or_else(|| std::fs::read_to_string(root.join("config/active_profile")).ok())
        .unwrap_or_else(|| "default".into());
    let profile = profile.trim();
    if profile.is_empty() || !profile.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
        return root.join("data/cache/invalid-profile.json");
    }
    root.join("data/cache").join(profile).join(format!("{name}.json"))
}

fn save_cache(name: &str, v: &Value) {
    let p = cache_path(name);
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(p, v.to_string());
}

#[tauri::command]
fn cached(name: String) -> Option<Value> {
    if !matches!(name.as_str(), "tickets" | "review_requests") {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(cache_path(&name)).ok()?).ok()
}

/// My tickets from the tracker with their team state.
#[tauri::command]
async fn tickets() -> Result<Value, String> {
    let out = dat(vec!["tickets".into(), "--json".into()]).await?;
    let v: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    save_cache("tickets", &v);
    Ok(v)
}

/// One ticket with description and every comment.
#[tauri::command]
async fn ticket(key: String) -> Result<Value, String> {
    let out = dat(vec!["ticket".into(), key]).await?;
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

/// Open PRs where I'm a reviewer (`{requests, errors}`).
#[tauri::command]
async fn review_requests() -> Result<Value, String> {
    let out = dat(vec!["review-requests".into()]).await?;
    let v: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    save_cache("review_requests", &v);
    Ok(v)
}

#[tauri::command]
async fn start_review(repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>) -> Result<(), String> {
    let mut args = vec!["review".into(), repo, id.to_string(), "--package".into(), package.unwrap_or_else(|| "team".into())];
    if subagents == Some(true) { args.push("--subagents".into()); }
    if codex == Some(true) { args.push("--codex".into()); }
    if claude == Some(false) { args.push("--no-claude".into()); }
    if let Some(text) = instructions.filter(|t| !t.trim().is_empty()) { args.extend(["--instructions".into(), text]); }
    dat(args).await.map(|_| ())
}

#[tauri::command]
async fn stop_action(key: String) -> Result<(), String> {
    dat(vec!["stop".into(), key]).await?;
    Ok(())
}

#[tauri::command]
async fn start_ticket(key: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<(), String> {
    let mut args = vec!["start".into(), key, "--package".into(), package.unwrap_or_else(|| "team".into())];
    if subagents == Some(true) { args.push("--subagents".into()); }
    if let Some(text) = instructions.filter(|t| !t.trim().is_empty()) { args.extend(["--instructions".into(), text]); }
    dat(args).await.map(|_| ())
}

#[tauri::command]
async fn start_chat(summary: String, conversation: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<String, String> {
    let mut args = vec!["start-chat".into(), "--summary".into(), summary, "--package".into(), package.unwrap_or_else(|| "team".into())];
    if subagents == Some(true) { args.push("--subagents".into()); }
    if let Some(text) = instructions.filter(|t| !t.trim().is_empty()) { args.extend(["--instructions".into(), text]); }
    dat_input(args, Some(conversation)).await.map(|key| key.trim().to_string())
}

#[tauri::command]
async fn chat_providers() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["chat".into(), "--providers".into()]).await?).map_err(|e| e.to_string())
}

/// Running chat: dat's PID and, for Claude, its container.
static CHAT: std::sync::Mutex<Option<(u32, Option<String>)>> = std::sync::Mutex::new(None);

/// Streams a chat reply's deltas to `on_event`; dat holds the tokens and API keys, the app doesn't.
#[tauri::command]
async fn chat(request: Value, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::{BufRead, Read, Write};
        use std::process::{Command, Stdio};
        let root = root();
        let mut child = Command::new(dat_bin(&root)).arg("--root").arg(&root).arg("chat")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        *CHAT.lock().unwrap() = Some((child.id(), None));
        child.stdin.take().unwrap().write_all(request.to_string().as_bytes()).map_err(|e| e.to_string())?;
        let mut done = Value::Null;
        for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
            match e["type"].as_str() {
                Some("started") => *CHAT.lock().unwrap() = Some((child.id(), e["container"].as_str().map(String::from))),
                Some("done") => done = e,
                _ => { let _ = on_event.send(e); }
            }
        }
        let mut err = String::new();
        let _ = child.stderr.take().unwrap().read_to_string(&mut err);
        let ok = child.wait().map_err(|e| e.to_string())?.success();
        *CHAT.lock().unwrap() = None;
        if ok { Ok(done) } else { Err(err.trim().trim_start_matches("Error: ").to_string()) }
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn chat_stop() {
    if let Some((pid, container)) = CHAT.lock().unwrap().take() {
        if let Some(c) = container {
            let _ = std::process::Command::new("docker").args(["rm", "-f", &c]).output();
        }
        let _ = std::process::Command::new("kill").arg(pid.to_string()).output();
    }
}

#[tauri::command]
async fn app_packages() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["app-packages".into()]).await?).map_err(|e| e.to_string())
}

#[tauri::command]
async fn packages() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["packages".into()]).await?).map_err(|e| e.to_string())
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Notify on every new inbox item, keep the tray tooltip at the open count.
fn watch_inbox(app: AppHandle) {
    std::thread::spawn(move || {
        let mut seen: Option<HashSet<String>> = None;
        loop {
            let features = match tauri::async_runtime::block_on(app_packages()) {
                Ok(features) => features,
                Err(_) => { std::thread::sleep(Duration::from_secs(3)); continue; }
            };
            let coding = features["coding"].as_bool() == Some(true);
            let reviews = features["reviews"].as_bool() == Some(true);
            if let Ok(mut items) = open().and_then(|c| open_inbox(&c).map_err(|e| e.to_string())) {
                let visible: HashSet<String> = issues().unwrap_or_default().into_iter()
                    .filter(|issue| if issue.kind == "review" { reviews } else { coding })
                    .map(|issue| issue.key).collect();
                items.retain(|item| visible.contains(&item.issue));
                let ids: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
                match &seen {
                    // First pass: one summary instead of a burst for the backlog.
                    None if !items.is_empty() => {
                        let _ = app.notification().builder().title("dev-agent-team")
                            .body(format!("{} item(s) waiting for you", items.len())).show();
                    }
                    Some(old) => {
                        for item in items.iter().filter(|i| !old.contains(&i.id)) {
                            let _ = app.notification().builder().title(&item.title).body(hint(&item.kind)).show();
                        }
                    }
                    None => {}
                }
                if seen.as_ref() != Some(&ids) {
                    let _ = app.emit("inbox-changed", ids.len());
                    if let Some(tray) = app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(format!("dev-agent-team: {} waiting", ids.len())));
                    }
                }
                seen = Some(ids);
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

fn hint(kind: &str) -> &'static str {
    match kind {
        "plan_review" => "Plan ready: approve or correct",
        "local_review" => "Code ready: review it before the PR",
        "needs_info" => "Questions before work can start",
        "escalation" => "Agents are stuck and need direction",
        "pr_ready" => "PR is ready for your review",
        "pr_review" => "Review drafted: check and submit",
        _ => "Open the inbox",
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .invoke_handler(tauri::generate_handler![inbox, answer, issues, creds, issue_detail, refresh_creds, mcp_status, mcp_login_origins, mcp_login, open_url, tickets, start_ticket, start_chat, stop_action, job, review, submit_review, findings, ticket, log_ui_error, review_requests, start_review, packages, app_packages, chat, chat_stop, chat_providers, settings, settings_action, worker_status, worker_check, worker_setup, open_config, cached, usage, usage_actions, usage_series, quota_series])
        .setup(|app| {
            // Only the release build (pages embedded) may start at login; enabling
            // rewrites the entry to this binary. Dev builds need the vite server.
            if !cfg!(debug_assertions) {
                let _ = app.autolaunch().enable();
            }
            let open_item = MenuItem::with_id(app, "open", "Open", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("icon"))
                .tooltip("dev-agent-team")
                .menu(&Menu::with_items(app, &[&open_item, &quit])?)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "open" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;
            watch_inbox(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running dev-agent-team");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_transcript_shows_progress() {
        let kinds = |l: &str| entries(l).iter().map(|e| (e.kind, e.title.clone(), e.is_error)).collect::<Vec<_>>();
        assert_eq!(kinds(r#"{"type":"item.started","item":{"type":"command_execution","command":"cat a.ts","status":"in_progress"}}"#),
            [("tool", "Shell: cat a.ts".into(), false)]);
        assert_eq!(kinds(r#"{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"x","status":"failed"}}"#),
            [("result", "result".into(), true)]);
        assert_eq!(kinds(r#"{"type":"item.completed","item":{"type":"agent_message","text":"hi"}}"#), [("text", "says".into(), false)]);
    }

    #[test]
    fn worker_names_are_checked_before_they_reach_dat() {
        assert!(worker_name("desk-pc_2").is_ok());
        for bad in ["", "a b", "a/b", "x;y", &"x".repeat(129)] {
            assert!(worker_name(bad).is_err(), "{bad:?}");
        }
        assert!(local_profile_file(std::path::Path::new("/r"), "a/b").is_err());
        assert_eq!(local_profile_file(std::path::Path::new("/r"), "e2e").unwrap(), std::path::Path::new("/r/config/local/e2e/profile.yaml"));
    }

    #[test]
    fn a_setup_without_a_result_says_why() {
        assert_eq!(setup_failure("exit status: 1", ""), "dat worker setup ended without a result (exit status: 1)");
        assert_eq!(setup_failure("exit status: 1", "Error: no such worker x\n"), "dat worker setup ended without a result (exit status: 1): no such worker x");
        let long = format!("{}é{}", "a".repeat(10), "b".repeat(2047));
        let m = setup_failure("signal: 9", &long);
        assert!(m.ends_with(&"b".repeat(2047)) && m.contains(": …"), "{m}");
    }

    #[test]
    fn transcript_entries() {
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"tool_use","name":"Read","input":{"file_path":"/work/src/calc.js"}}]}}"#;
        let e = entries(tool);
        assert_eq!((e[0].kind, e[1].kind, e[1].title.as_str()), ("thinking", "tool", "Read: /work/src/calc.js"));
        let res = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"x"}],"is_error":true}]}}"#;
        let r = &entries(res)[0];
        assert_eq!((r.kind, r.body.as_str(), r.is_error), ("result", "x", true));
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"npm test\nmore"}}]}}"#;
        assert_eq!(entries(bash)[0].title, "Bash: npm test");
        assert!(entries("garbage").is_empty());
        assert!(clip(&"é".repeat(3000)).contains("more chars"));
    }
}
