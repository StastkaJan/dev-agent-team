//! Commands backed by the dat CLI, and the app's local files (cache, UI error log).

use crate::Host;
use serde_json::Value;

/// One row of `dat connections --json`: how a connection authenticates and its last test.
#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
pub struct Connection {
    pub name: String,
    pub kind: String,
    /// `secret` · `cli` · `missing` · `local`.
    pub auth: String,
    /// The secret key or CLI the auth comes from.
    pub via: String,
    /// `ok` · `expired` · `missing` · `missing scope <x>` · `error: …`.
    pub status: String,
    pub identity: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub detail: Option<String>,
    pub checked_at: i64,
}
use std::path::{Path, PathBuf};

impl Host {
    /// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
    pub fn log_ui_error(&self, message: String) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join("data/app-ui-errors.log")) {
            let _ = writeln!(f, "[{}] {}", crate::now(), message.trim());
        }
    }

    /// Last result of a slow list (tickets, review requests), so tabs open instantly.
    fn cache_path(&self, name: &str) -> std::path::PathBuf {
        let profile = self.active_profile();
        if profile.is_empty() || !profile.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return self.root.join("data/cache/invalid-profile.json");
        }
        self.root.join("data/cache").join(profile).join(format!("{name}.json"))
    }

    pub(crate) fn save_cache(&self, name: &str, v: &Value) {
        let p = self.cache_path(name);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, v.to_string());
    }

    pub fn cached(&self, name: String) -> Option<Value> {
        if !matches!(name.as_str(), "tickets" | "review_requests") {
            return None;
        }
        serde_json::from_str(&std::fs::read_to_string(self.cache_path(&name)).ok()?).ok()
    }
}

/// Worker names reach dat as argv after `--`; this keeps them to dat's own rule.
pub(crate) fn worker_name(name: &str) -> Result<(), String> {
    if (1..=128).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { Ok(()) }
    else { Err(format!("invalid worker name {name:?}")) }
}

/// config/local/<profile>/profile.yaml: where workers live (spec §7.1).
fn local_profile_file(root: &Path, profile: &str) -> Result<PathBuf, String> {
    if profile.is_empty() || !profile.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("invalid profile name".into());
    }
    Ok(root.join("config/local").join(profile).join("profile.yaml"))
}

/// Why a `dat worker setup` ended without its `done` line: the exit status and the end of
/// dat's own stderr (at most 2 KiB).
fn setup_failure(status: &str, stderr: &str) -> String { command_failure("dat worker setup", status, stderr) }

fn command_failure(command: &str, status: &str, stderr: &str) -> String {
    let err = stderr.trim().trim_start_matches("Error: ");
    let mut cut = err.len().saturating_sub(2048);
    while !err.is_char_boundary(cut) { cut += 1; }
    let tail = &err[cut..];
    let mut msg = format!("{command} ended without a result ({status})");
    if !tail.is_empty() {
        msg.push_str(": ");
        if cut > 0 { msg.push('…'); }
        msg.push_str(tail);
    }
    msg
}

/// A worker code as dat takes it: `dat-worker-pair:v1:` and base64, at most 4 KiB, no whitespace inside.
fn worker_code(code: &str) -> Result<&str, String> {
    let code = code.trim();
    let body = code.strip_prefix("dat-worker-pair:v1:").ok_or("not a worker pairing code")?;
    if code.len() > 4096 { return Err("the pairing code is too long".into()); }
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
        return Err("the pairing code has characters a code never has".into());
    }
    Ok(code)
}

// Caller values reach dat's argv as data: option values joined with `=`, positionals after
// `--`, so one starting with `-` (`--help`) is never taken for an option.

fn package_arg(package: Option<String>) -> String {
    format!("--package={}", package.as_deref().unwrap_or("team"))
}

/// `--instructions=<text>`, unless the text is blank.
fn instructions_arg(instructions: Option<String>) -> Option<String> {
    instructions.filter(|t| !t.trim().is_empty()).map(|t| format!("--instructions={t}"))
}

/// `--on=<host>`, unless the choice is blank (Default).
fn on_arg(host: Option<String>) -> Option<String> {
    host.as_deref().map(str::trim).filter(|h| !h.is_empty()).map(|h| format!("--on={h}"))
}

/// `--no-peers`, or one `--peer=<repo[@branch]>` per item of the comma-separated list
/// (trimmed, empties dropped).
fn peers_args(peers: Option<String>, no_peers: Option<bool>) -> Vec<String> {
    if no_peers == Some(true) { return vec!["--no-peers".into()]; }
    peers.iter().flat_map(|p| p.split(',')).map(str::trim).filter(|p| !p.is_empty()).map(|p| format!("--peer={p}")).collect()
}

/// How much of a chat's stderr is kept for its error.
const STDERR_TAIL: usize = 8 << 10;

type PairingChild = std::sync::Arc<std::sync::Mutex<std::process::Child>>;

/// One pairing attempt, named by the app so that a cancel reaches only the attempt it meant.
struct Attempt {
    name: String,
    id: String,
    /// `worker_pair` runs it; else a cancel that overtook its start, remembered for it.
    started: bool,
    cancelled: bool,
    /// Spawned (under `PAIRING`'s lock) only while not cancelled. It stays here, un-reaped,
    /// until its owner has seen it exit under its lock, so a cancel never signals a reused pid.
    child: Option<PairingChild>,
}

/// The pairing attempts: one started per worker name, and up to `EARLY_CANCELS` cancels of
/// attempts that haven't started yet.
static PAIRING: std::sync::Mutex<Vec<Attempt>> = std::sync::Mutex::new(Vec::new());
const EARLY_CANCELS: usize = 16;
/// The most agent jobs at once a pairing asks for (the dialog says so too).
const MAX_PAIR_JOBS: u32 = 64;

fn pairing() -> std::sync::MutexGuard<'static, Vec<Attempt>> {
    PAIRING.lock().unwrap_or_else(|e| e.into_inner())
}

/// An attempt id as the app makes one (a UUID): it names a `PAIRING` entry, nothing else.
fn attempt_id(id: &str) -> Result<(), String> {
    if (1..=64).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') { Ok(()) }
    else { Err(format!("invalid pairing attempt {id:?}")) }
}

/// Drops an attempt's entry however the pairing ends (a panic included).
struct PairingEntry(String, String);
impl Drop for PairingEntry {
    fn drop(&mut self) {
        pairing().retain(|a| !(a.name == self.0 && a.id == self.1));
    }
}

/// A pairing's end when its attempt was cancelled; `code_used`: dat had been started with it.
fn pairing_cancelled(code_used: bool) -> Value {
    serde_json::json!({"done": true, "ok": false, "cancelled": true, "code_used": code_used, "error": "Cancelled"})
}

/// Running chat: dat's PID and, for Claude, its container.
static CHAT: std::sync::Mutex<Option<(u32, Option<String>)>> = std::sync::Mutex::new(None);

impl Host {
    pub async fn settings(&self) -> Result<Value, String> {
        self.dat_json(vec!["settings".into()]).await
    }

    pub async fn settings_action(&self, action: String, input: Value) -> Result<Value, String> {
        if !matches!(action.as_str(), "save" | "profile" | "reset" | "doctor" | "secret" | "install" | "remove" | "workers" | "workers-save" | "overlay"
            | "repo-token" | "connection-test" | "credential-remove") {
            return Err("Unknown settings action".into());
        }
        let value = serde_json::from_str(&self.dat_input(vec!["settings".into(), "--action".into(), action], Some(input.to_string())).await?)
            .map_err(|e| e.to_string())?;
        Ok(value)
    }

    /// Live status of every worker (`dat worker status --json`): each within 15 s, in parallel.
    pub async fn worker_status(&self) -> Result<Value, String> {
        self.dat_json(vec!["worker".into(), "status".into(), "--json".into()]).await
    }

    /// Test connection: `dat worker check --json`, failures in the result.
    pub async fn worker_check(&self, name: String) -> Result<Value, String> {
        worker_name(&name)?;
        self.dat_json(vec!["worker".into(), "check".into(), "--json".into(), "--".into(), name]).await
    }

    /// Streams `dat worker setup --json` into `on_event`; one setup per worker at a time. Returns
    /// the final `{"done": true, "ok": …}` line (with `"error"` when setup couldn't start).
    pub async fn worker_setup(&self, name: String, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String> {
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
        let (root, bin) = (self.root.clone(), self.bin.clone());
        let result = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Read};
            use std::process::{Command, Stdio};
            let mut child = Command::new(&bin).arg("--root").arg(&root).args(["worker", "setup", "--json", "--"]).arg(&n)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
            // stderr is drained alongside, so a chatty one can't fill its pipe and stall setup.
            let mut stderr = child.stderr.take().unwrap();
            let drain = std::thread::spawn(move || { let mut s = String::new(); let _ = stderr.read_to_string(&mut s); s });
            let mut done = Value::Null;
            for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
                let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
                if e["done"] == true { done = e; } else { on_event(e); }
            }
            let status = child.wait().map_err(|e| e.to_string())?;
            let err = drain.join().unwrap_or_default();
            if status.success() && !done.is_null() { Ok(done) } else { Err(setup_failure(&status.to_string(), &err)) }
        }).await.map_err(|e| e.to_string());
        RUNNING.lock().unwrap().retain(|x| x != &name);
        result?
    }

    /// Streams `dat worker add --pair=- --jobs=<n> --json -- <name>`, the code on its stdin
    /// (never in argv: it carries the PSK), into `on_event` (`{"fingerprint", "worker"}` first);
    /// returns its `{"done": true, "ok", "error"?}` line. One pairing per name. `attempt` names
    /// this pairing for `worker_pair_cancel`: once cancelled it ends with `"cancelled": true`
    /// (and `"code_used"`: whether dat had been started with the code), unless it had already
    /// paired.
    pub async fn worker_pair(&self, name: String, attempt: String, code: String, jobs: u32, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String> {
        worker_name(&name)?;
        attempt_id(&attempt)?;
        if !(1..=MAX_PAIR_JOBS).contains(&jobs) { return Err(format!("jobs must be 1 to {MAX_PAIR_JOBS}")); }
        let code = worker_code(&code)?.to_string();
        // Registered before any work is scheduled, so a cancel from now on is seen.
        {
            let mut all = pairing();
            if all.iter().any(|a| a.name == name && a.started && a.id != attempt) {
                return Err(format!("{name} is already being paired"));
            }
            if let Some(i) = all.iter().position(|a| a.name == name && a.id == attempt) {
                if all[i].started {
                    return Err(format!("{name} is already being paired"));
                }
                // Its cancel came first.
                all.remove(i);
                return Ok(pairing_cancelled(false));
            }
            all.push(Attempt { name: name.clone(), id: attempt.clone(), started: true, cancelled: false, child: None });
        }
        let _entry = PairingEntry(name.clone(), attempt.clone());
        let (n, id) = (name, attempt);
        let (root, bin) = (self.root.clone(), self.bin.clone());
        tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Read, Write};
            use std::process::{Command, Stdio};
            let cancelled = || pairing().iter().any(|a| a.name == n && a.id == id && a.cancelled);
            // Spawned under the lock a cancel takes: it sees either the flag here or the child.
            let (child, mut stdin, stdout, mut stderr) = {
                let mut all = pairing();
                let a = all.iter_mut().find(|a| a.name == n && a.id == id).ok_or_else(|| "pairing attempt lost".to_string())?;
                if a.cancelled {
                    return Ok(pairing_cancelled(false));
                }
                let mut child = Command::new(&bin).arg("--root").arg(&root)
                    .args(["worker", "add", "--pair=-"]).arg(format!("--jobs={jobs}")).args(["--json", "--"]).arg(&n)
                    .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
                let (stdin, stdout, stderr) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
                let child: PairingChild = std::sync::Arc::new(std::sync::Mutex::new(child));
                a.child = Some(child.clone());
                (child, stdin, stdout, stderr)
            };
            // The code and a newline, then closed. A dat that exits first leaves a broken pipe: its exit says why.
            let _ = stdin.write_all(format!("{code}\n").as_bytes());
            drop(stdin);
            let drain = std::thread::spawn(move || { let mut s = String::new(); let _ = stderr.read_to_string(&mut s); s });
            let mut done = Value::Null;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
                if e["done"] == true { done = e; } else { on_event(e); }
            }
            // Reaped under the lock a cancel signals under.
            let status = loop {
                if let Some(st) = child.lock().unwrap().try_wait().map_err(|e| e.to_string())? { break st; }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            let err = drain.join().unwrap_or_default();
            // A cancel that came too late to stop the pairing doesn't hide it.
            if done["ok"] != true && cancelled() { return Ok(pairing_cancelled(true)); }
            if status.success() && !done.is_null() { Ok(done) } else { Err(command_failure("dat worker add", &status.to_string(), &err)) }
        }).await.map_err(|e| e.to_string())?
    }

    /// Cancels pairing attempt `attempt` of `name`: kills its dat if one runs, and keeps it from
    /// starting if it hasn't yet (the cancel overtook it).
    pub fn worker_pair_cancel(&self, name: String, attempt: String) -> Result<(), String> {
        worker_name(&name)?;
        attempt_id(&attempt)?;
        let mut all = pairing();
        let Some(a) = all.iter_mut().find(|a| a.name == name && a.id == attempt) else {
            // Not started yet: remembered for it, among the latest few.
            if all.iter().filter(|a| !a.started).count() >= EARLY_CANCELS {
                let oldest = all.iter().position(|a| !a.started).unwrap();
                all.remove(oldest);
            }
            all.push(Attempt { name, id: attempt, started: false, cancelled: true, child: None });
            return Ok(());
        };
        a.cancelled = true;
        if let Some(child) = &a.child {
            let mut child = child.lock().unwrap();
            // Still un-reaped, so the pid is ours.
            if child.try_wait().map_err(|e| e.to_string())?.is_none() {
                std::process::Command::new("kill").args(["-TERM", &child.id().to_string()]).status().map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// `dat worker add --update-endpoints=- -- <name>`, the code on stdin.
    pub async fn worker_update_endpoints(&self, name: String, code: String) -> Result<String, String> {
        worker_name(&name)?;
        let code = worker_code(&code)?;
        // On stdin like a pairing: a full code carries the PSK, which argv would show to every process.
        self.dat_input(vec!["worker".into(), "add".into(), "--update-endpoints=-".into(), "--".into(), name], Some(format!("{code}\n"))).await
    }


    /// Open config file: the active profile's local file, made first if missing (as `{}`: an
    /// empty overlay would replace the whole profile).
    pub fn local_profile_file_ensured(&self) -> Result<PathBuf, String> {
        let profile = self.active_profile();
        let file = local_profile_file(&self.root, &profile)?;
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
        Ok(file)
    }

    /// `local://<repo>/pr/<id>` → the sandbox PR's review page, never outside data/local/prs.
    pub fn local_pr_page(&self, url: &str) -> Result<PathBuf, String> {
        let rest = url.strip_prefix("local://").ok_or_else(|| format!("can't open {url}"))?;
        let bad = || format!("unexpected local url {url}");
        let (repo, id) = rest.split_once("/pr/").ok_or_else(bad)?;
        let repo_ok = !matches!(repo, "" | "." | "..") && repo.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
        if !repo_ok || id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        let missing = || format!("no review page for {url} (created when the PR is opened or updated)");
        let prs = self.root.join("data/local/prs");
        let page = prs.join(repo).join(format!("{id}.html")).canonicalize().map_err(|_| missing())?;
        // A symlink can still lead out: the resolved page must sit under the resolved PR dir.
        if !page.starts_with(prs.canonicalize().map_err(|_| missing())?) {
            return Err(missing());
        }
        Ok(page)
    }

    /// Live usage via `dat creds --refresh` (one tiny Haiku call per credential).
    pub async fn refresh_creds(&self) -> Result<(), String> {
        self.dat(vec!["creds".into(), "--refresh".into()]).await.map(|_| ())
    }

    /// My tickets from the tracker with their team state.
    pub async fn tickets(&self) -> Result<Value, String> {
        let v = self.dat_json(vec!["tickets".into(), "--json".into()]).await?;
        self.save_cache("tickets", &v);
        Ok(v)
    }

    /// One ticket with description and every comment.
    pub async fn ticket(&self, key: String) -> Result<Value, String> {
        self.dat_json(vec!["ticket".into(), "--".into(), key]).await
    }

    /// Open PRs where I'm a reviewer (`{requests, errors}`).
    pub async fn review_requests(&self) -> Result<Value, String> {
        let v = self.dat_json(vec!["review-requests".into()]).await?;
        self.save_cache("review_requests", &v);
        Ok(v)
    }

    /// Live PR diff without creating a team run.
    pub async fn review_preview(&self, repo: String, id: u64) -> Result<Value, String> {
        self.dat_json(vec!["review-preview".into(), "--".into(), repo, id.to_string()]).await
    }

    pub async fn submit_pr_review(&self, repo: String, id: u64, verdict: String, comments: Value, head: String) -> Result<(), String> {
        let input = serde_json::json!({"head": head, "verdict": verdict, "comments": comments});
        self.dat_input(vec!["review-submit".into(), "--".into(), repo, id.to_string()], Some(input.to_string())).await.map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_review(&self, repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>, host: Option<String>) -> Result<(), String> {
        let mut args = vec!["review".into(), package_arg(package)];
        if subagents == Some(true) { args.push("--subagents".into()); }
        if codex == Some(true) { args.push("--codex".into()); }
        if claude == Some(false) { args.push("--no-claude".into()); }
        args.extend(instructions_arg(instructions));
        args.extend(on_arg(host));
        args.extend(["--".into(), repo, id.to_string()]);
        self.dat(args).await.map(|_| ())
    }

    pub async fn stop_action(&self, key: String) -> Result<(), String> {
        self.dat(vec!["stop".into(), "--".into(), key]).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_ticket(&self, key: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>, host: Option<String>, peers: Option<String>, no_peers: Option<bool>, route: Option<String>) -> Result<(), String> {
        let mut args = vec!["start".into(), package_arg(package)];
        if subagents == Some(true) { args.push("--subagents".into()); }
        // `""`: the package's own path (ADR 0022).
        args.extend(route.map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).map(|r| format!("--route={r}")));
        args.extend(instructions_arg(instructions));
        args.extend(on_arg(host));
        args.extend(peers_args(peers, no_peers));
        args.extend(["--".into(), key]);
        self.dat(args).await.map(|_| ())
    }

    pub async fn start_chat(&self, summary: String, conversation: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>, host: Option<String>) -> Result<String, String> {
        let mut args = vec!["start-chat".into(), format!("--summary={summary}"), package_arg(package)];
        if subagents == Some(true) { args.push("--subagents".into()); }
        args.extend(instructions_arg(instructions));
        args.extend(on_arg(host));
        self.dat_input(args, Some(conversation)).await.map(|key| key.trim().to_string())
    }

    /// The tracker and VC connections and their status (`dat connections --json`, ADR 0006);
    /// a test from the last 10 minutes unless `fresh`.
    pub async fn connections(&self, fresh: Option<bool>) -> Result<Vec<Connection>, String> {
        let mut args = vec!["connections".into(), "--json".into()];
        if fresh == Some(true) { args.push("--fresh".into()); }
        serde_json::from_value(self.dat_json(args).await?).map_err(|e| format!("connections: {e}"))
    }

    /// The machines a run can go to (`dat hosts --json`); `repo` and `review` narrow the answer.
    pub async fn hosts(&self, repo: Option<String>, review: Option<bool>) -> Result<Value, String> {
        let mut args = vec!["hosts".into(), "--json".into()];
        if review == Some(true) { args.push("--review".into()); }
        if let Some(r) = repo.as_deref().map(str::trim).filter(|r| !r.is_empty()) { args.push(format!("--repo={r}")); }
        self.dat_json(args).await
    }

    /// Moves a run that has no work yet to another machine.
    pub async fn move_run(&self, key: String, host: String) -> Result<(), String> {
        let on = on_arg(Some(host)).ok_or("Choose the machine to move the run to")?;
        let mut args = vec!["move".into(), on];
        args.extend(["--".into(), key]);
        self.dat(args).await.map(|_| ())
    }

    pub async fn chat_providers(&self) -> Result<Value, String> {
        self.dat_json(vec!["chat".into(), "--providers".into()]).await
    }

    pub async fn chat_skills(&self) -> Result<Value, String> {
        self.dat_json(vec!["chat".into(), "--skills".into()]).await
    }

    /// Streams a chat reply's deltas to `on_event`; dat holds the tokens and API keys, the app doesn't.
    pub async fn chat(&self, request: Value, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String> {
        let (root, bin) = (self.root.clone(), self.bin.clone());
        tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Read, Write};
            use std::process::{Command, Stdio};
            let mut child = Command::new(&bin).arg("--root").arg(&root).arg("chat")
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
            *CHAT.lock().unwrap() = Some((child.id(), None));
            // stderr is drained alongside (its last 8 KiB kept), so a chatty one can't fill its
            // pipe and stall the reply.
            let mut stderr = child.stderr.take().unwrap();
            let drain = std::thread::spawn(move || {
                let (mut tail, mut buf) = (Vec::new(), [0u8; 8192]);
                while let Ok(n @ 1..) = stderr.read(&mut buf) {
                    tail.extend_from_slice(&buf[..n]);
                    tail.drain(..tail.len().saturating_sub(STDERR_TAIL));
                }
                String::from_utf8_lossy(&tail).into_owned()
            });
            if let Err(e) = child.stdin.take().unwrap().write_all(request.to_string().as_bytes()) {
                // It quit (or stopped reading) early: its stderr says why, if anything does.
                let _ = child.kill();
                let _ = child.wait();
                *CHAT.lock().unwrap() = None;
                let err = drain.join().unwrap_or_default();
                let err = err.trim().trim_start_matches("Error: ");
                return Err(if err.is_empty() { e.to_string() } else { err.to_string() });
            }
            let mut done = Value::Null;
            for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
                let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
                match e["type"].as_str() {
                    Some("started") => *CHAT.lock().unwrap() = Some((child.id(), e["container"].as_str().map(String::from))),
                    Some("done") => done = e,
                    _ => on_event(e),
                }
            }
            let ok = child.wait().map_err(|e| e.to_string())?.success();
            let err = drain.join().unwrap_or_default();
            *CHAT.lock().unwrap() = None;
            if ok { Ok(done) } else { Err(err.trim().trim_start_matches("Error: ").to_string()) }
        }).await.map_err(|e| e.to_string())?
    }

    pub fn chat_stop(&self) {
        if let Some((pid, container)) = CHAT.lock().unwrap().take() {
            if let Some(c) = container {
                let _ = std::process::Command::new("docker").args(["rm", "-f", &c]).output();
            }
            let _ = std::process::Command::new("kill").arg(pid.to_string()).output();
        }
    }

    /// Paired phones (`dat remote devices --json`).
    pub async fn remote_devices(&self) -> Result<Value, String> {
        self.dat_json(vec!["remote".into(), "devices".into(), "--json".into()]).await
    }

    /// A fresh pairing: `{code, exp, svg?}`.
    pub async fn remote_pair(&self) -> Result<Value, String> {
        self.dat_json(vec!["remote".into(), "pair".into(), "--json".into()]).await
    }

    pub async fn remote_revoke(&self, name: String) -> Result<(), String> {
        self.dat(vec!["remote".into(), "devices".into(), "rm".into(), "--".into(), name]).await.map(|_| ())
    }

    /// Health and login state per MCP upstream (`dat mcp status --json`).
    pub async fn mcp_status(&self) -> Result<Value, String> {
        self.dat_json(vec!["mcp".into(), "status".into(), "--json".into()]).await
    }

    /// The origins an OAuth login for `server` would contact, without logging in.
    pub async fn mcp_login_origins(&self, server: String) -> Result<Vec<String>, String> {
        let v = self.dat_json(vec!["mcp".into(), "login".into(), "--origins-only".into(), "--".into(), server]).await?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    /// Register an MCP upstream; a bearer token goes over stdin, never argv.
    pub async fn mcp_add(&self, name: String, url: String, auth: String, token: String) -> Result<(), String> {
        let input = (auth == "bearer").then(|| format!("{token}\n"));
        self.dat_input(vec!["mcp".into(), "add".into(), "--auth".into(), auth, "--".into(), name, url], input).await.map(|_| ())
    }

    /// Tools `server` offers, each flagged `listed` when mcp.yaml already allows it.
    pub async fn mcp_tools(&self, server: String) -> Result<Value, String> {
        self.dat_json(vec!["mcp".into(), "tools".into(), "--".into(), server]).await
    }

    /// Replace the tools listed for `server`; a `!` prefix asserts the tool is read-only.
    pub async fn mcp_allow(&self, server: String, tools: Vec<String>) -> Result<(), String> {
        let args = ["mcp".to_string(), "allow".into(), "--".into(), server].into_iter().chain(tools).collect();
        self.dat(args).await.map(|_| ())
    }

    /// OAuth login for `server`, confirming exactly the `origins` the user saw.
    /// Streams the authorize URL into `on_url` as soon as dat prints it (the browser may not
    /// open), then waits for the login to finish.
    pub async fn mcp_login(&self, server: String, origins: Vec<String>, on_url: impl Fn(String) + Send + 'static) -> Result<(), String> {
        let yes = format!("--yes-origins={}", origins.join(","));
        let (root, bin) = (self.root.clone(), self.bin.clone());
        tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Read};
            use std::process::{Command, Stdio};
            let mut child = Command::new(&bin).arg("--root").arg(&root).args(["mcp", "login", &yes, "--", &server])
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
            let mut stderr = child.stderr.take().unwrap();
            let drain = std::thread::spawn(move || { let mut s = String::new(); let _ = stderr.read_to_string(&mut s); s });
            for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
                if line.starts_with("https://") || line.starts_with("http://") { on_url(line); }
            }
            let status = child.wait().map_err(|e| e.to_string())?;
            let err = drain.join().unwrap_or_default();
            if status.success() { Ok(()) } else { Err(err.trim().trim_start_matches("Error: ").to_string()) }
        }).await.map_err(|e| e.to_string())?
    }

    pub async fn app_packages(&self) -> Result<Value, String> {
        self.dat_json(vec!["app-packages".into()]).await
    }

    pub async fn packages(&self) -> Result<Value, String> {
        self.dat_json(vec!["packages".into()]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestHost;

    #[test]
    fn only_known_lists_are_cached() {
        let t = TestHost::new();
        t.host.save_cache("tickets", &serde_json::json!([1]));
        assert_eq!(t.host.cached("tickets".into()), Some(serde_json::json!([1])));
        assert_eq!(t.host.cached("../etc".into()), None);
        assert!(t.dir.path().join("data/cache/default/tickets.json").is_file());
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

    #[tokio::test]
    async fn worker_pairing_commands_reach_dat_as_data() {
        let t = TestHost::new();
        // The fake reads its stdin into `$root/stdin`, so the test sees the code arrive there.
        t.fake_dat_recording(r#"cat > "$root/stdin"; echo '{"fingerprint":"ab12-cd34","worker":"desk-pc"}'; echo '{"done":true,"ok":true}'"#);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let s = seen.clone();
        let code = "dat-worker-pair:v1:eyJ4IjoxfQ==";
        let done = t.host.worker_pair("desk".into(), "x1".into(), code.into(), 2, move |e| s.lock().unwrap().push(e)).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": true}));
        assert_eq!(seen.lock().unwrap()[0]["fingerprint"], "ab12-cd34");
        assert_eq!(std::fs::read_to_string(t.dir.path().join("stdin")).unwrap().trim(), code);
        assert_eq!(t.argv(), ["worker", "add", "--pair=-", "--jobs=2", "--json", "--", "desk"], "the code goes on stdin");
        std::fs::remove_file(t.dir.path().join("stdin")).unwrap();
        t.host.worker_update_endpoints("desk".into(), code.into()).await.unwrap();
        assert_eq!(t.argv(), ["worker", "add", "--update-endpoints=-", "--", "desk"], "the code goes on stdin");
        assert_eq!(std::fs::read_to_string(t.dir.path().join("stdin")).unwrap().trim(), code);
        for bad in ["dat-pair:v1:abc", "dat-worker-pair:v1:a b", "", &format!("dat-worker-pair:v1:{}", "A".repeat(5000))] {
            assert!(t.host.worker_pair("desk".into(), "x2".into(), bad.into(), 1, |_| {}).await.is_err(), "{bad:?}");
        }
        assert!(t.host.worker_pair("a b".into(), "x3".into(), code.into(), 1, |_| {}).await.is_err(), "worker names are checked first");
        for jobs in [0, 65] {
            let e = t.host.worker_pair("desk".into(), "x4".into(), code.into(), jobs, |_| {}).await.unwrap_err();
            assert_eq!(e, "jobs must be 1 to 64", "never clamped silently");
        }
    }

    const CODE: &str = "dat-worker-pair:v1:eyJ4IjoxfQ==";

    #[tokio::test]
    async fn a_pairing_can_be_cancelled() {
        let t = TestHost::new();
        t.fake_dat("cat >/dev/null; exec sleep 5");
        let host = Host::with_bin(t.dir.path().to_path_buf(), t.dir.path().join("fake-dat"));
        let run = tokio::spawn(async move { host.worker_pair("desk1".into(), "a1".into(), CODE.into(), 1, |_| {}).await });
        for _ in 0..100 {
            if PAIRING.lock().unwrap().iter().any(|a| a.name == "desk1" && a.child.is_some()) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        t.host.worker_pair_cancel("desk1".into(), "a1".into()).unwrap();
        let done = run.await.unwrap().unwrap();
        assert_eq!((done["ok"].as_bool(), done["cancelled"].as_bool(), done["code_used"].as_bool()), (Some(false), Some(true), Some(true)), "{done}");
        assert!(!PAIRING.lock().unwrap().iter().any(|a| a.name == "desk1" && a.started), "the attempt is gone");
    }

    /// A cancel that overtakes its pairing's start: dat never runs, the code isn't used, and a
    /// retry (a new attempt) is unaffected by it.
    #[tokio::test]
    async fn a_cancel_before_the_pairing_starts_wins() {
        let t = TestHost::new();
        t.fake_dat_recording(r#"cat > "$root/stdin"; echo '{"done":true,"ok":true}'"#);
        t.host.worker_pair_cancel("desk2".into(), "b1".into()).unwrap();
        let done = t.host.worker_pair("desk2".into(), "b1".into(), CODE.into(), 1, |_| {}).await.unwrap();
        assert_eq!((done["ok"].as_bool(), done["cancelled"].as_bool(), done["code_used"].as_bool()), (Some(false), Some(true), Some(false)), "{done}");
        assert!(!t.dir.path().join("argv").exists(), "dat never ran");
        assert!(!t.dir.path().join("stdin").exists(), "the code wasn't used");
        let done = t.host.worker_pair("desk2".into(), "b2".into(), CODE.into(), 1, |_| {}).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": true}), "a retry runs");
        // The old attempt's cancel, late: the next one runs all the same.
        t.host.worker_pair_cancel("desk2".into(), "b2".into()).unwrap();
        t.host.worker_pair_cancel("desk2".into(), "b1".into()).unwrap();
        let done = t.host.worker_pair("desk2".into(), "b3".into(), CODE.into(), 1, |_| {}).await.unwrap();
        assert_eq!(done["ok"].as_bool(), Some(true), "{done}");
        assert!(t.host.worker_pair_cancel("desk2".into(), "a b".into()).is_err(), "attempt ids are checked");
    }

    /// Only a cancel makes a failure read as cancelled.
    #[tokio::test]
    async fn a_failed_pairing_isnt_reported_as_cancelled() {
        let t = TestHost::new();
        t.fake_dat(r#"cat >/dev/null; echo '{"done":true,"ok":false,"error":"the code expired"}'"#);
        let done = t.host.worker_pair("desk3".into(), "c1".into(), CODE.into(), 1, |_| {}).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": false, "error": "the code expired"}));
    }

    #[tokio::test]
    async fn settings_actions_are_allowlisted_and_their_input_goes_on_stdin() {
        let t = TestHost::new();
        t.fake_dat_recording(r#"cat > "$root/stdin"; echo '{}'"#);
        for action in ["repo-token", "connection-test", "credential-remove"] {
            t.host.settings_action(action.into(), serde_json::json!({"token": "tok-secret"})).await.unwrap();
            assert_eq!(t.argv(), ["settings", "--action", action]);
            assert!(std::fs::read_to_string(t.dir.path().join("stdin")).unwrap().contains("tok-secret"), "the token goes on stdin, not argv");
        }
        assert_eq!(t.host.settings_action("rm-rf".into(), serde_json::json!({})).await.unwrap_err(), "Unknown settings action");
    }

    #[tokio::test]
    async fn review_preview_passes_repo_as_a_positional_argument() {
        let t = TestHost::new();
        t.fake_dat_recording(r#"printf '%s' '{"diff":"code"}'"#);
        let result = t.host.review_preview("--help".into(), 7).await.unwrap();
        assert_eq!(result["diff"], "code");
        assert_eq!(t.argv(), ["review-preview", "--", "--help", "7"]);
    }

    #[tokio::test]
    async fn personal_review_keeps_repo_and_comment_text_as_data() {
        let t = TestHost::new();
        t.fake_dat_recording("cat > \"$root/input\"");
        let comments = serde_json::json!([{"file":"src/code.rs", "line":3, "text":"check `this`\nand $that"}]);
        t.host.submit_pr_review("--help".into(), 7, "comment".into(), comments.clone(), "abc".into()).await.unwrap();
        assert_eq!(t.argv(), ["review-submit", "--", "--help", "7"]);
        let input: Value = serde_json::from_slice(&std::fs::read(t.dir.path().join("input")).unwrap()).unwrap();
        assert_eq!(input, serde_json::json!({"verdict":"comment", "head":"abc", "comments":comments}));
    }

    #[tokio::test]
    async fn start_ticket_passes_its_options() {
        let t = TestHost::new();
        t.fake_dat_recording("");
        // Blank instructions are dropped.
        t.host.start_ticket("T-1".into(), None, Some(true), Some("  ".into()), Some(" ".into()), None, None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--subagents", "--", "T-1"]);
        t.host.start_ticket("T-1".into(), Some("qa".into()), Some(true), Some("be brief\nplease".into()), None, None, None, Some(" quick ".into())).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=qa", "--subagents", "--route=quick", "--instructions=be brief\nplease", "--", "T-1"]);
        t.host.start_review("app".into(), 7, None, None, Some(false), Some(true), Some("look at x y".into()), None).await.unwrap();
        assert_eq!(t.argv(), ["review", "--package=team", "--codex", "--no-claude", "--instructions=look at x y", "--", "app", "7"]);
        t.host.stop_action("T-1".into()).await.unwrap();
        assert_eq!(t.argv(), ["stop", "--", "T-1"]);
        t.host.ticket("T-1".into()).await.unwrap_err();
        assert_eq!(t.argv(), ["ticket", "--", "T-1"]);
        t.host.start_chat("- fix it".into(), "conv".into(), None, None, Some("-v".into()), None).await.unwrap();
        assert_eq!(t.argv(), ["start-chat", "--summary=- fix it", "--package=team", "--instructions=-v"]);
        t.host.start_ticket("T-1".into(), None, None, None, Some("desk".into()), None, None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--on=desk", "--", "T-1"]);
        t.host.start_review("app".into(), 7, None, None, None, None, None, Some("local".into())).await.unwrap();
        assert_eq!(t.argv(), ["review", "--package=team", "--on=local", "--", "app", "7"]);
        t.host.start_chat("s".into(), "conv".into(), None, None, Some("-v".into()), Some("desk".into())).await.unwrap();
        assert_eq!(t.argv(), ["start-chat", "--summary=s", "--package=team", "--instructions=-v", "--on=desk"]);
        t.host.hosts(Some("calc".into()), Some(true)).await.unwrap_err(); // the fake prints nothing
        assert_eq!(t.argv(), ["hosts", "--json", "--review", "--repo=calc"]);
        t.host.move_run("--help".into(), "local".into()).await.unwrap();
        assert_eq!(t.argv(), ["move", "--on=local", "--", "--help"]);
        // Blank values are no choice: no `--repo=`, a trimmed `--on`, no move to nowhere.
        t.host.hosts(Some(" ".into()), None).await.unwrap_err();
        assert_eq!(t.argv(), ["hosts", "--json"]);
        t.host.start_ticket("T-1".into(), None, None, None, Some(" desk ".into()), None, None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--on=desk", "--", "T-1"]);
        // Peers: comma-separated, trimmed, empties dropped; one `--peer=` each.
        t.host.start_ticket("T-1".into(), None, None, None, None, Some(" pr@feat/x , atlas ,, ".into()), None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--peer=pr@feat/x", "--peer=atlas", "--", "T-1"]);
        t.host.start_ticket("T-1".into(), None, None, None, None, Some(" , ".into()), Some(false), None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--", "T-1"]);
        t.host.start_ticket("T-1".into(), None, None, None, None, Some("pr".into()), Some(true), None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--no-peers", "--", "T-1"]);
        t.host.start_ticket("T-1".into(), None, None, None, None, Some("--help".into()), None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=team", "--peer=--help", "--", "T-1"]);
        t.host.move_run("T-1".into(), "local".into()).await.unwrap();
        let e = t.host.move_run("T-2".into(), " ".into()).await.unwrap_err();
        assert!(e.contains("machine"), "{e}");
        assert_eq!(t.argv(), ["move", "--on=local", "--", "T-1"], "a blank move never runs dat");
    }

    #[tokio::test]
    async fn remote_device_commands_reach_dat_as_data() {
        let t = TestHost::new();
        t.fake_dat_recording("echo '[]'");
        assert_eq!(t.host.remote_devices().await.unwrap(), serde_json::json!([]));
        assert_eq!(t.argv(), ["remote", "devices", "--json"]);
        t.host.remote_pair().await.unwrap();
        assert_eq!(t.argv(), ["remote", "pair", "--json"]);
        t.host.remote_revoke("--help".into()).await.unwrap();
        assert_eq!(t.argv(), ["remote", "devices", "rm", "--", "--help"]);
    }

    #[tokio::test]
    async fn connections_parse_dat_rows() {
        let t = TestHost::new();
        t.fake_dat_recording(r#"echo '[{"name":"GitHub","kind":"github","auth":"cli","via":"gh","status":"ok","identity":"octo","scopes":["repo"],"detail":null,"checked_at":5}]'"#);
        let rows = t.host.connections(None).await.unwrap();
        assert_eq!(t.argv(), ["connections", "--json"]);
        assert_eq!((rows[0].identity.as_deref(), rows[0].scopes.as_deref(), rows[0].checked_at), (Some("octo"), Some(&["repo".to_string()][..]), 5));
        t.host.connections(Some(true)).await.unwrap();
        assert_eq!(t.argv(), ["connections", "--json", "--fresh"]);
        t.fake_dat_recording(r#"echo '[{"name":"Jira"}]'"#);
        assert!(t.host.connections(None).await.unwrap_err().starts_with("connections: missing field"));
    }

    #[tokio::test]
    async fn mcp_commands_reach_dat_as_data() {
        let t = TestHost::new();
        t.fake_dat_recording(r#"echo '["https://a.example"]'"#);
        t.host.mcp_status().await.unwrap();
        assert_eq!(t.argv(), ["mcp", "status", "--json"]);
        assert_eq!(t.host.mcp_login_origins("--help".into()).await.unwrap(), ["https://a.example"]);
        assert_eq!(t.argv(), ["mcp", "login", "--origins-only", "--", "--help"]);
        t.host.mcp_login("loki".into(), vec!["https://a.example".into(), "https://b.example".into()], |_| {}).await.unwrap();
        assert_eq!(t.argv(), ["mcp", "login", "--yes-origins=https://a.example,https://b.example", "--", "loki"]);
    }

    #[tokio::test]
    async fn option_like_values_stay_data() {
        let t = TestHost::new();
        t.fake_dat_recording("");
        t.host.start_ticket("--help".into(), Some("--help".into()), None, Some("--help".into()), Some("--help".into()), None, None, None).await.unwrap();
        assert_eq!(t.argv(), ["start", "--package=--help", "--instructions=--help", "--on=--help", "--", "--help"]);
        t.host.start_review("--help".into(), 7, None, None, None, None, Some("- a\n-b".into()), None).await.unwrap();
        assert_eq!(t.argv(), ["review", "--package=team", "--instructions=- a\n-b", "--", "--help", "7"]);
        t.host.stop_action("--help".into()).await.unwrap();
        assert_eq!(t.argv(), ["stop", "--", "--help"]);
    }

    #[tokio::test]
    async fn mcp_login_streams_the_authorize_url() {
        let t = TestHost::new();
        t.fake_dat(r#"echo 'loki will be allowed'; echo 'Open this URL if the browser did not start:'; echo 'https://a.example/authorize?x=1'"#);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        t.host.mcp_login("loki".into(), vec![], move |u| s.lock().unwrap().push(u)).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["https://a.example/authorize?x=1"]);
        t.fake_dat(r#"echo "Error: no browser callback within 5 minutes" >&2; exit 1"#);
        assert_eq!(t.host.mcp_login("loki".into(), vec![], |_| {}).await.unwrap_err(), "no browser callback within 5 minutes");
    }

    #[tokio::test]
    async fn worker_setup_streams_until_done() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{"step":"ssh"}'; echo 'noise'; echo '{"done":true,"ok":true}'"#);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let done = t.host.worker_setup("tower".into(), move |e| s.lock().unwrap().push(e)).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": true}));
        assert_eq!(*seen.lock().unwrap(), vec![serde_json::json!({"step": "ssh"})]);
        t.fake_dat(r#"echo "Error: no such worker" >&2; exit 1"#);
        let e = t.host.worker_setup("tower".into(), |_| {}).await.unwrap_err();
        assert!(e.ends_with(": no such worker"), "{e}");
        assert!(t.host.worker_setup("a b".into(), |_| {}).await.unwrap_err().contains("invalid worker name"));
    }

    /// A chat that must end within 5 s (a stuck one is killed so the test can fail).
    async fn chat(t: &TestHost) -> Result<Value, String> {
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), t.host.chat(serde_json::json!({}), |_| {})).await;
        if r.is_err() { t.host.chat_stop(); }
        r.expect("chat stalled on a full stderr pipe")
    }

    #[tokio::test]
    async fn chat_survives_a_flood_on_stderr() {
        let t = TestHost::new();
        let flood = r#"cat >/dev/null; head -c 1048576 /dev/zero | tr '\0' e >&2"#;
        t.fake_dat(&format!(r#"{flood}; echo '{{"type":"done","n":1}}'"#));
        assert_eq!(chat(&t).await.unwrap(), serde_json::json!({"type": "done", "n": 1}));
        t.fake_dat(&format!("{flood}; echo ' the end' >&2; exit 1"));
        let e = chat(&t).await.unwrap_err();
        assert!(e.ends_with("e the end") && e.len() <= 8192, "{} bytes, ends {:?}", e.len(), &e[e.len().saturating_sub(20)..]);
        t.fake_dat(r#"cat >/dev/null; echo "Error: no provider" >&2; exit 1"#);
        assert_eq!(chat(&t).await.unwrap_err(), "no provider");
    }

    #[tokio::test]
    async fn a_chat_that_never_reads_its_request_is_cleaned_up() {
        let t = TestHost::new();
        let big = serde_json::json!({"messages": "x".repeat(1 << 20)});
        t.fake_dat(r#"echo "Error: went away" >&2; exit 3"#);
        assert_eq!(t.host.chat(big.clone(), |_| {}).await.unwrap_err(), "went away");
        assert!(CHAT.lock().unwrap().is_none());
        // Without stderr, the write error.
        t.fake_dat("exit 3");
        let e = t.host.chat(big, |_| {}).await.unwrap_err();
        assert!(e.to_lowercase().contains("broken pipe"), "{e}");
        assert!(CHAT.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn tickets_are_cached() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '[{"key":"T-1"}]'"#);
        assert_eq!(t.host.tickets().await.unwrap()[0]["key"], "T-1");
        assert_eq!(t.host.cached("tickets".into()).unwrap()[0]["key"], "T-1");
    }

    #[test]
    fn the_local_profile_file_is_made_once() {
        let t = TestHost::new();
        let f = t.host.local_profile_file_ensured().unwrap();
        assert_eq!(f, t.dir.path().join("config/local/default/profile.yaml"));
        assert!(std::fs::read_to_string(&f).unwrap().ends_with("{}\n"));
        std::fs::write(&f, "mine: 1\n").unwrap();
        t.host.local_profile_file_ensured().unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "mine: 1\n");
    }

    #[test]
    fn local_pr_pages_resolve_inside_the_root() {
        let t = TestHost::new();
        let page = t.dir.path().join("data/local/prs/app/3.html");
        std::fs::create_dir_all(page.parent().unwrap()).unwrap();
        std::fs::write(&page, "").unwrap();
        assert_eq!(t.host.local_pr_page("local://app/pr/3").unwrap(), page.canonicalize().unwrap());
        assert!(t.host.local_pr_page("local://app/pr/4").unwrap_err().starts_with("no review page"));
        assert!(t.host.local_pr_page("ftp://x").unwrap_err().starts_with("can't open"));
    }

    #[test]
    fn local_pr_pages_never_leave_the_pr_dir() {
        let t = TestHost::new();
        let prs = t.dir.path().join("data/local/prs");
        std::fs::create_dir_all(prs.join("app")).unwrap();
        let outside = t.dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("1.html"), "").unwrap();
        std::fs::write(t.dir.path().join("data/local/1.html"), "").unwrap();
        let o = outside.display();
        for url in [format!("local://{o}/pr/1"), "local://../pr/1".into(), "local://./pr/1".into(), "local://a/b/pr/1".into(),
                    format!("local://app/pr/{o}/1"), "local://app/pr/x1".into(), "local://app/pr/".into(), "local:///pr/1".into()] {
            assert_eq!(t.host.local_pr_page(&url).unwrap_err(), format!("unexpected local url {url}"));
        }
        // Symlinks out of the PR dir, for the repo dir or the page itself, count as missing.
        std::os::unix::fs::symlink(&outside, prs.join("evil")).unwrap();
        std::os::unix::fs::symlink(outside.join("1.html"), prs.join("app/2.html")).unwrap();
        for url in ["local://evil/pr/1", "local://app/pr/2"] {
            assert!(t.host.local_pr_page(url).unwrap_err().starts_with("no review page"), "{url}");
        }
    }
}
