//! The laptop's `dat worker` commands (spec §7.3): list, add, rm, drain, check, status. `setup`
//! is `worker::setup`.

use super::client::ToolConn;
use super::status::{self, Check};
use crate::profile::{self, Profile, Worker};
use crate::settings::{self, WorkerRow};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

/// `dat worker status`, `dat doctor`, `dat stack ls`: per worker, all in parallel. Above the
/// worker's 8 s `status::GATHER_LIMIT`, with room for ssh and the handshake.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// `dat worker check`: a daemon the check starts may take 90 s to listen.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

fn rows(v: &serde_json::Value) -> Result<Vec<WorkerRow>> {
    Ok(serde_json::from_value(v["workers"].clone())?)
}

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
        println!("{:<16} {:<30} {:<24} jobs {}{}", r.name, r.ssh.unwrap_or_else(|| "(command)".into()), r.root, r.jobs,
            if r.drain { "  draining" } else { "" });
    }
    Ok(())
}

/// Read, change, save: the profile and revision read here guard the save like the app's form.
fn edit(root: &Path, conn: &Connection, change: impl FnOnce(&mut Vec<WorkerRow>) -> Result<String>) -> Result<()> {
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let done = change(&mut rows)?;
    settings::workers_save(root, conn, json!({"profile": v["profile"], "revision": v["revision"], "workers": rows}))?;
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

/// `workers_save` refuses it while unfinished runs are pinned to the worker.
pub fn rm(root: &Path, conn: &Connection, name: &str) -> Result<()> {
    edit(root, conn, |rows| {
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
    let fix = if e.contains("update dat on") { format!("`dat worker setup {name}`") }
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
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::open(name, &w.transport_argv(), &super::client_id(root))).await {
        Err(_) => return vec![Check::fail("Connection", format!("no handshake within {} s", limit.as_secs()))],
        Ok(Err(e)) => return vec![Check::fail("Connection", connection_fix(name, w, &format!("{e:#}")))],
        Ok(Ok(c)) => c,
    };
    let mut rows = vec![Check::ok("Connection", format!("handshake in {} ms", c.rtt.as_millis()))];
    match tokio::time::timeout_at(deadline, c.status(&args)).await {
        Err(_) => rows.push(Check::fail("Status", format!("no answer within {} s", limit.as_secs()))),
        Ok(Err(e)) => rows.push(Check::fail("Status", connection_fix(name, w, &format!("{e:#}")))),
        Ok(Ok(mut cap)) => {
            let here = env!("CARGO_PKG_VERSION");
            rows.push(if cap.version == here { Check::ok("dat", format!("{} (protocol {})", cap.version, cap.protocol)) }
                else { Check::warn("dat", format!("{} on the worker, {here} here: `dat worker setup {name}` updates it", cap.version)) });
            rows.append(&mut cap.checks);
            cap.repos.extend(own);
            for (repo, r) in &cap.repos {
                let label = format!("Repo {repo}");
                rows.push(if r.ok { Check::ok(&label, "runnable") } else { Check::warn(&label, format!("not runnable: {}", r.why)) });
            }
        }
    }
    rows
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
            println!("{} {:<24} {}", if !r.ok { "FIX " } else if r.warn { "warn" } else { "ok  " }, r.name, r.detail);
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
            println!("{:<16} {}", s.name, status::summary(s));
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
}
