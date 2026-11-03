//! The laptop's `dat worker` commands (spec §7.3): list, add, rm, drain, check, status. `setup`
//! is `worker::setup`.
//!
//! - `list --json` prints the workers as saved, `command:` argv included: it is this user's own
//!   local config, and the app's form edits those values. The human `list` hides the argv.
//! - `status` and `check` reach the worker through `dat worker rpc`, which starts the worker's
//!   daemon when none runs (that daemon runs its stale cleanup first): asking, or the app
//!   polling, brings back a daemon the user stopped.
//! - Worker-supplied text (details, versions, errors) loses its control characters before it
//!   is printed for a human (`clean`); JSON escapes it anyway.

use super::client::ToolConn;
use super::status::{self, Check};
use crate::profile::{self, Profile, Worker};
use crate::settings::{self, WorkerRow};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

/// `dat worker status`, `dat doctor`, `dat stack ls`: per worker, all in parallel. One deadline
/// covers connect (ssh's `ConnectTimeout=10` at most; milliseconds on a LAN), auth, hello and
/// ping, then the worker's gather, which it cuts at its 8 s `status::GATHER_LIMIT`: a connect
/// under about 7 s leaves the full 8 s for the answer.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// `dat worker check`: a daemon the check starts may take 90 s to listen.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

fn rows(v: &serde_json::Value) -> Result<Vec<WorkerRow>> {
    Ok(serde_json::from_value(v["workers"].clone())?)
}

/// Text from a worker (or a file) for a terminal: no control characters but `\n` and `\t`.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}

/// One worker-supplied field inside a line or row: `clean`, and no newline, carriage return or
/// tab either, so it cannot forge rows or shift columns.
pub fn field(s: &str) -> String {
    clean(s).replace(['\n', '\r', '\t'], " ")
}

/// With `json`, the workers as saved, `command:` included (see the module doc).
pub fn list(root: &Path, json: bool) -> Result<()> {
    let v = settings::workers_read(root)?;
    if json {
        println!("{v}");
        return Ok(());
    }
    let rows = rows(&v)?;
    if rows.is_empty() {
        println!("no workers yet: `dat worker add <name> --ssh user@host --worker-root ~/dat-worker`");
    }
    for r in rows {
        // A `command:` argv may carry a token: never printed.
        println!("{:<16} {:<30} {:<24} jobs {}{}", r.name, clean(&r.ssh.unwrap_or_else(|| "(command)".into())), r.root, r.jobs,
            if r.drain { "  draining" } else { "" });
    }
    Ok(())
}

/// Read, change, save: the profile and revision read here guard the save like the app's form.
fn edit(root: &Path, conn: &Connection, change: impl FnOnce(&mut Vec<WorkerRow>) -> Result<String>) -> Result<()> {
    edit_with(root, conn, vec![], change)
}

fn edit_with(root: &Path, conn: &Connection, drop_cleanup: Vec<String>, change: impl FnOnce(&mut Vec<WorkerRow>) -> Result<String>) -> Result<()> {
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let done = change(&mut rows)?;
    let mut save = json!({"profile": v["profile"], "revision": v["revision"], "workers": rows});
    if !drop_cleanup.is_empty() {
        save["drop_cleanup"] = json!(drop_cleanup);
    }
    settings::workers_save(root, conn, save)?;
    println!("{done}");
    Ok(())
}

pub fn add(root: &Path, conn: &Connection, name: &str, ssh: &str, worker_root: &str, jobs: usize) -> Result<()> {
    edit(root, conn, |rows| {
        ensure!(!rows.iter().any(|r| r.name == name), "worker {name} exists: change it in Settings → Workers or in the file");
        rows.push(WorkerRow { name: name.into(), ssh: Some(ssh.into()), root: worker_root.into(), jobs, drain: false, command: None });
        Ok(format!("added worker {name}; next: `dat worker setup {name}`"))
    })
}

/// `workers_save` refuses it while unfinished runs are pinned to the worker, or while finished
/// reviews' cleanups wait for it, unless `drop_cleanup` forgets those.
pub fn rm(root: &Path, conn: &Connection, name: &str, drop_cleanup: bool) -> Result<()> {
    edit_with(root, conn, if drop_cleanup { vec![name.to_string()] } else { vec![] }, |rows| {
        let i = rows.iter().position(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
        rows.remove(i);
        Ok(format!("removed worker {name}"))
    })
}

pub fn drain(root: &Path, conn: &Connection, name: &str, on: bool) -> Result<()> {
    edit(root, conn, |rows| {
        let r = rows.iter_mut().find(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
        r.drain = on;
        Ok(if on { format!("worker {name} drains: no new runs, its runs finish") } else { format!("worker {name} takes new runs again") })
    })
}

fn connection_fix(name: &str, w: &Worker, e: &str) -> String {
    let target = w.ssh_args();
    let ssh = |what: &str, cmd: &str| match &target {
        Some(t) => format!("{what}: `{cmd} {t}`"),
        None => format!("{what} (the worker's `command:` decides how)"),
    };
    let fix = if e.contains("update dat on") {
            format!("`dat worker setup {name}`; an old daemon that doesn't answer stays until `dat worker setup {name} --restart` (its running ops fail)")
        }
        else if w.command.is_some() && e.contains("can't start its transport") { "check the worker's `command:`: its program didn't start".into() }
        else if e.contains("Permission denied") { ssh("add this laptop's ssh key to the worker", "ssh-copy-id") }
        else if e.contains("Host key verification failed") { ssh("accept the worker's host key once", "ssh") }
        else if e.contains("not found") || e.contains("No such file") { format!("dat isn't on the worker's PATH for ssh commands: `dat worker setup {name}`") }
        else { ssh("check that the worker is on and reachable", "ssh") };
    format!("{e}; fix: {fix}")
}

/// The worker's doctor as seen from here: connection, handshake, version, its checks, and
/// which repositories can run there.
pub async fn check_rows(root: &Path, p: &Profile, name: &str, w: &Worker, limit: Duration) -> Vec<Check> {
    let (args, own) = status::laptop_needs(root, p);
    let deadline = tokio::time::Instant::now() + limit;
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::connect(name, w, &super::client_id(root))).await {
        Err(_) => return vec![Check::fail("Connection", format!("no handshake within {} s", limit.as_secs()))],
        Ok(Err(e)) => return vec![Check::fail("Connection", connection_fix(name, w, &format!("{e:#}")))],
        Ok(Ok(c)) => c,
    };
    let mut rows = vec![Check::ok("Connection", format!("handshake in {} ms", c.rtt.as_millis()))];
    match tokio::time::timeout_at(deadline, c.status(&args)).await {
        Err(_) => rows.push(Check::fail("Status", format!("no answer within {} s", limit.as_secs()))),
        Ok(Err(e)) => rows.push(Check::fail("Status", connection_fix(name, w, &format!("{e:#}")))),
        Ok(Ok(mut cap)) => {
            super::stale::judge(root, name, &mut cap);
            let here = super::version();
            rows.push(if cap.version == here { Check::ok("dat", format!("{} (protocol {})", cap.version, cap.protocol)) }
                else { Check::warn("dat", format!("{} on the worker, {here} here: `dat worker setup {name}` updates it and restarts an idle daemon \
                    (`dat worker setup {name} --restart` also stops running ops)", cap.version)) });
            rows.append(&mut cap.checks);
            cap.repos.extend(own);
            for (repo, r) in &cap.repos {
                let label = format!("Repo {repo}");
                rows.push(if r.ok { Check::ok(&label, "runnable") } else { Check::warn(&label, format!("not runnable: {}", r.why)) });
            }
            if let Some(row) = mcp_row(root, p, name, w, limit).await {
                rows.push(row);
            }
        }
    }
    rows
}

/// The `MCP` row: with an MCP server that has tools, a probe of the first one from the worker
/// to this laptop's gateway (starting it, as a job would), within `limit` like the other rows. It
/// opens a second connection to the worker (the probe's own). None without such a server.
async fn mcp_row(root: &Path, p: &Profile, name: &str, w: &Worker, limit: Duration) -> Option<Check> {
    let cfg = match crate::mcp::load(root, &p.name) {
        Ok(c) => c,
        Err(e) => return Some(Check::fail("MCP", format!("mcp.yaml: {}", clean(&format!("{e:#}"))))),
    };
    let server = cfg.servers.iter().find(|(_, s)| !s.tools.is_empty()).map(|(n, _)| n.clone())?;
    let run = async {
        crate::mcp::ensure_gateway(root, &cfg).await?;
        probe(root, &cfg, &server, || super::remote::RemoteExecutor::new(name, root, super::remote::Transport::Command(w.transport_argv()), 1)).await
    };
    Some(match tokio::time::timeout(limit, run).await {
        Ok(Ok(n)) => Check::ok("MCP", format!("{server}: {n} tools, through this laptop's gateway")),
        Ok(Err(e)) => Check::fail("MCP", format!("{server}: {}", clean(&format!("{e:#}")))),
        Err(_) => Check::fail("MCP", format!("{server}: no answer within {} s", limit.as_secs())),
    })
}

/// A probe grant, revoked when dropped: on success, on every error and when the probe's
/// deadline drops it, before or after the relay knows it.
struct ProbeGrant<'a> {
    root: &'a Path,
    id: String,
}

impl Drop for ProbeGrant<'_> {
    fn drop(&mut self) {
        crate::mcp::revoke_worker_grant(self.root, &self.id);
    }
}

/// The probe of `server` under a new probe grant, on the worker `connect` reaches.
async fn probe(root: &Path, cfg: &dat_core::mcp::GatewayConfig, server: &str,
    connect: impl FnOnce() -> Result<super::remote::RemoteExecutor>) -> Result<usize> {
    let m = crate::mcp::probe_grant(root, cfg, server)?;
    let _revoke = ProbeGrant { root, id: m.grant.clone().expect("a worker grant") };
    connect()?.mcp_probe(server, &m).await
}

/// `dat worker check`. With `json`, failures are in the output and the exit code is 0.
pub async fn check(root: &Path, name: &str, json: bool) -> Result<bool> {
    let p = profile::load(root, &profile::active_name(root))?;
    let w = p.workers.get(name).with_context(|| format!("unknown worker {name}: `dat worker list`"))?;
    let rows = check_rows(root, &p, name, w, CHECK_TIMEOUT).await;
    let ok = rows.iter().all(|r| r.ok);
    if json {
        println!("{}", json!({"name": name, "ok": ok, "checks": rows}));
    } else {
        for r in &rows {
            println!("{} {:<24} {}", if !r.ok { "FIX " } else if r.warn { "warn" } else { "ok  " }, clean(&r.name), clean(&r.detail));
        }
    }
    Ok(ok || json)
}

/// `dat worker status`: every worker (or those named) at once, each within `STATUS_TIMEOUT`.
pub async fn status(root: &Path, names: &[String], json: bool) -> Result<()> {
    let p = profile::load(root, &profile::active_name(root))?;
    for n in names {
        ensure!(p.workers.contains_key(n), "unknown worker {n}: `dat worker list`");
    }
    let all = status::status_all(root, &p, names, STATUS_TIMEOUT).await;
    if json {
        println!("{}", serde_json::to_string(&all)?);
    } else {
        if all.is_empty() {
            println!("no workers: `dat worker add <name> --ssh user@host --worker-root ~/dat-worker`");
        }
        for s in &all {
            println!("{:<16} {}", s.name, clean(&status::summary(s)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(ssh: Option<&str>, command: Option<&[&str]>) -> Worker {
        Worker { ssh: ssh.map(String::from), root: "~/w".into(), jobs: 1, drain: false,
            command: command.map(|c| c.iter().map(|s| s.to_string()).collect()) }
    }

    #[test]
    fn fixes_name_the_ssh_target_and_never_the_command() {
        let desk = worker(Some("mrc@desk:2222"), None);
        assert_eq!(desk.ssh_args().as_deref(), Some("-p 2222 mrc@desk"));
        assert_eq!(worker(Some("mrc@desk"), None).ssh_args().as_deref(), Some("mrc@desk"));
        let fix = connection_fix("desk", &desk, "worker desk: the connection closed: Permission denied (publickey).");
        assert!(fix.ends_with("fix: add this laptop's ssh key to the worker: `ssh-copy-id -p 2222 mrc@desk`"), "{fix}");
        let cmd = worker(None, Some(&["tunnel", "--token", "s3cret"]));
        assert_eq!(cmd.ssh_args(), None);
        let fix = connection_fix("pc", &cmd, "worker pc: can't start its transport: No such file or directory (os error 2)");
        assert!(fix.contains("check the worker's `command:`") && !fix.contains("s3cret") && !fix.contains("tunnel"), "{fix}");
    }

    #[tokio::test]
    async fn a_transport_that_cannot_start_is_not_quoted() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "workers:\n  pc: {root: /tmp/pc, command: [/nonexistent/tunnel, --token, s3cret]}\n", "{}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        let rows = check_rows(tmp.path(), &p, "pc", &p.workers["pc"], Duration::from_secs(5)).await;
        assert_eq!((rows.len(), rows[0].name.as_str(), rows[0].ok), (1, "Connection", false));
        assert!(!rows[0].detail.contains("s3cret") && !rows[0].detail.contains("/nonexistent"), "{}", rows[0].detail);
        let all = status::status_all(tmp.path(), &p, &[], Duration::from_secs(5)).await;
        assert!(!all[0].error.as_deref().unwrap().contains("s3cret"), "{:?}", all[0]);
    }

    #[tokio::test]
    async fn a_command_that_prints_its_token_is_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(),
            "workers:\n  pc: {root: /tmp/pc, command: [sh, -c, 'echo \"bad token $0\" >&2; exit 1', s3cret-token-value]}\n", "{}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        let rows = check_rows(tmp.path(), &p, "pc", &p.workers["pc"], Duration::from_secs(5)).await;
        assert!(!rows[0].ok && rows[0].detail.contains("bad token <redacted>"), "{}", rows[0].detail);
        assert!(!rows[0].detail.contains("s3cret"), "{}", rows[0].detail);
        let all = status::status_all(tmp.path(), &p, &[], Duration::from_secs(5)).await;
        let json = serde_json::to_string(&all).unwrap();
        assert!(json.contains("bad token <redacted>") && !json.contains("s3cret"), "{json}");
    }

    fn loki() -> dat_core::mcp::GatewayConfig {
        serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}}}").unwrap()
    }

    /// No grant file or grant record is left under `root`.
    fn no_grant_left(root: &Path) {
        let left = crate::worker::testing::files_under(&root.join("data/mcp"));
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn a_probe_that_fails_before_it_reaches_the_worker_leaves_no_live_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let e = probe(tmp.path(), &loki(), "loki", || anyhow::bail!("no transport")).await.unwrap_err();
        assert_eq!(e.to_string(), "no transport");
        no_grant_left(tmp.path());
    }

    #[tokio::test]
    async fn a_probe_cut_by_its_deadline_leaves_no_live_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let connect = || super::super::remote::RemoteExecutor::new("w", &root, super::super::remote::Transport::Command(vec!["sleep".into(), "30".into()]), 1);
        let cut = tokio::time::timeout(Duration::from_millis(300), probe(tmp.path(), &loki(), "loki", connect)).await;
        assert!(cut.is_err(), "the transport never answers");
        no_grant_left(tmp.path());
    }

    #[tokio::test]
    async fn a_malformed_mcp_yaml_fails_the_mcp_row() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "workers:\n  pc: {root: /tmp/pc, command: [/nonexistent/tunnel]}\n", "{}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        std::fs::write(tmp.path().join("profiles/t/mcp.yaml"), "servers: [oops").unwrap();
        let row = mcp_row(tmp.path(), &p, "pc", &p.workers["pc"], Duration::from_secs(5)).await.expect("a row");
        assert!(!row.ok && row.name == "MCP" && row.detail.contains("mcp.yaml"), "{row:?}");
    }

    #[test]
    fn worker_text_loses_its_terminal_escapes() {
        assert_eq!(clean("dat\u{1b}[2J 1.0\r\n\tok\u{7}"), "dat[2J 1.0\n\tok");
    }
}
