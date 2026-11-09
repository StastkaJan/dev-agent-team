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
        let how = match &r.paired {
            Some(p) => match (p.direct.is_some(), p.relay.is_some()) {
                (true, true) => "paired (direct, relay)",
                (true, false) => "paired (direct)",
                _ => "paired (relay)",
            }
            .to_string(),
            None => clean(&r.ssh.unwrap_or_else(|| "(command)".into())),
        };
        println!("{:<16} {:<30} {:<24} jobs {}{}", r.name, how, r.root, r.jobs,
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
        rows.push(WorkerRow { name: name.into(), ssh: Some(ssh.into()), root: worker_root.into(), jobs, drain: false, command: None, paired: None });
        Ok(format!("added worker {name}; next: `dat worker setup {name}`"))
    })
}

/// Retries of a pairing whose answer was lost, while the code is valid (review M7).
const PAIR_RETRY_WAITS: [Duration; 3] = if cfg!(test) {
    [Duration::from_millis(200), Duration::from_millis(400), Duration::from_millis(800)]
} else {
    [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20)]
};

/// A code argument: `-` reads one line from stdin (decision 13: a code in argv sits in
/// `/proc/<pid>/cmdline`).
fn code_arg(code: &str) -> Result<String> {
    if code != "-" {
        return Ok(code.to_string());
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).context("reading the code from stdin")?;
    Ok(line.trim().to_string())
}

/// `dat worker add <name> --pair <code>`: pair, then save the entry. With `json`, JSON lines:
/// {"fingerprint": …, "worker": …} first, then {"done": true, "ok": …, "error"?}.
#[allow(dead_code)] // the plan's interface; `main` passes `--replace-key` through `add_paired_replacing`
pub async fn add_paired(root: &Path, conn: &Connection, name: &str, code: &str, jobs: usize, json: bool) -> Result<()> {
    add_paired_replacing(root, conn, name, code, jobs, json, false).await
}

/// `add_paired`; with `replace_key`, an entry `name` paired with another key (a re-keyed worker,
/// spec §5.6) takes the code's key. With `json` a failure is the last line, and `Ok`.
pub async fn add_paired_replacing(root: &Path, conn: &Connection, name: &str, code: &str, jobs: usize, json: bool, replace_key: bool) -> Result<()> {
    let ran = pair_and_save(root, conn, name, code, jobs, json, replace_key).await;
    match (ran, json) {
        (Ok(done), true) => println!("{}", json!({"done": true, "ok": true, "message": done})),
        (Ok(done), false) => println!("{done}"),
        (Err(e), true) => println!("{}", json!({"done": true, "ok": false, "error": format!("{e:#}")})),
        (Err(e), false) => return Err(e),
    }
    Ok(())
}

/// The steps of `add_paired`: everything that can refuse happens before the dial (decision 12).
async fn pair_and_save(root: &Path, conn: &Connection, name: &str, code: &str, jobs: usize, json: bool, replace_key: bool) -> Result<String> {
    use super::paircode::WorkerCode;
    use dat_remote::noise::fingerprint;
    let c = WorkerCode::decode(&code_arg(code)?)?;
    ensure!(c.is_pairing(), "this is an endpoints code: `dat worker add {name} --update-endpoints <code>`");
    ensure!(c.exp.is_some_and(|e| e > crate::db::now()), "the code expired; ask the worker's owner for a new one (`dat worker pair`)");
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let at = rows.iter().position(|r| r.name == name);
    let mut replacing = None;
    if let Some(r) = at.map(|i| &rows[i]) {
        let Some(p) = &r.paired else {
            anyhow::bail!("worker {name} exists: change it in Settings → Workers or in the file");
        };
        // The same key: a re-pairing after the worker revoked this laptop; the entry stays.
        if p.key != c.worker_pubkey {
            let old = p.key_bytes().map_or_else(|| "a bad key".to_string(), |k| fingerprint(&k));
            let new = fingerprint(&c.key());
            ensure!(replace_key, "worker {name} is paired with another key ({old}; this code names {new}): if the worker was re-keyed, \
                `dat worker add {name} --pair <code> --replace-key`");
            replacing = Some((old, new));
        }
    }
    let paired = crate::profile::Paired { key: c.worker_pubkey.clone(), relay: c.relay.clone(), room: c.room.clone(), direct: c.direct.clone() };
    let (jobs, drain) = at.map_or((jobs, false), |i| (rows[i].jobs, rows[i].drain));
    let row = |root: String| WorkerRow { name: name.into(), ssh: None, command: None, root, jobs, drain, paired: Some(paired.clone()) };
    let check = |r: &WorkerRow| Worker { ssh: None, root: r.root.clone(), jobs: r.jobs, drain: r.drain, command: None, paired: r.paired.clone() }.check(name);
    check(&row("/pending".into())).with_context(|| format!("worker {name}"))?;
    let me = super::paired::laptop_key(root)?;
    let fp = fingerprint(&me.public);
    if json {
        let mut first = json!({"fingerprint": fp, "worker": c.name});
        if let Some((old, new)) = &replacing {
            first["old_fingerprint"] = json!(old);
            first["new_fingerprint"] = json!(new);
        }
        println!("{first}");
    } else {
        if let Some((old, new)) = &replacing {
            println!("replacing {name}'s key {old} with {new}");
        }
        println!("confirm on the worker: this laptop's key is {fp}");
    }
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    let reply = pair_retrying(&c, &me).await?;
    let worker_root = reply["root"].as_str().unwrap_or_default().to_string();
    let saved = row(worker_root);
    check(&saved).with_context(|| format!("the worker's root {:?} can't be saved", saved.root)).and_then(|_| {
        match at {
            Some(i) => rows[i] = saved,
            None => rows.push(saved),
        }
        let save = json!({"profile": v["profile"], "revision": v["revision"], "workers": rows});
        settings::workers_save(root, conn, save).map(|_| ())
    })
    .map_err(|e| {
        // The worker's root changed under runs pinned to this entry: the same code again can't
        // be saved until they end (Claude F10).
        let retry = if format!("{e:#}").contains("unfinished run") {
            "finish or stop those runs, then pair again: the same command with the same code within its 5 minutes \
            (the worker answers it again without asking), or after that a new code from `dat worker pair --replace` there, \
            which revokes nothing for this laptop"
        } else {
            "run the same command with the same code again within its 5 minutes (the worker answers it again without asking), \
            or after that have its owner run `dat worker pair --replace` there, which revokes nothing for this laptop"
        };
        anyhow::anyhow!("{e:#}\n{} paired this laptop, but its entry wasn't saved here: {retry}", c.name)
    })?;
    super::paired::clear_direct_failed(root, name);
    let release = reply["release"].as_str().map_or("a development build".to_string(), |r| format!("dat {}", field(r)));
    Ok(format!("paired worker {name} ({}, {release}); next: `dat worker check {name}`", field(reply["worker"].as_str().unwrap_or("?"))))
}

/// `link::pair_client`, again after a lost answer while the code is valid: R1b's used-code
/// record answers a retry of the same key without asking the owner again.
async fn pair_retrying(c: &super::paircode::WorkerCode, me: &dat_remote::noise::Keypair) -> Result<serde_json::Value> {
    let controller = super::hostname();
    let mut waits = PAIR_RETRY_WAITS.iter();
    loop {
        let e = match super::link::pair_client(c, me, &controller).await {
            Ok(reply) => return Ok(reply),
            Err(e) => e,
        };
        if e.chain().any(|x| x.is::<dat_remote::noise::KeyMismatch>()) {
            anyhow::bail!("the worker answering this code has another key than the code names: {e:#}");
        }
        let refused = e.chain().find_map(|x| x.downcast_ref::<super::link::PairRefused>()).map(|r| r.0.clone());
        // An attempt of ours a relay blip ended may still wait for the owner.
        let retry = refused.as_deref().is_none_or(|why| why.contains("another laptop is being confirmed"));
        let wait = waits.next().copied().filter(|w| retry && crate::db::now() + (w.as_secs() as i64) < c.exp.unwrap_or(0));
        let Some(wait) = wait else {
            match refused {
                Some(why) => anyhow::bail!("{} refused the pairing: {}", c.name, field(&why)),
                // Its text may hold a relay's close reason (before Noise): one clean line.
                None => anyhow::bail!("pairing with {}: {}", c.name, field(&format!("{e:#}"))),
            }
        };
        eprintln!("pairing with {}: {}; trying again in {} s", c.name, field(&format!("{e:#}")), wait.as_secs().max(1));
        tokio::time::sleep(wait).await;
    }
}

/// `dat worker add <name> --update-endpoints <code>`: the same pinned key, new endpoints, saved
/// after a handshake on each leg (spec §5.4): the relay leg must answer on its own (a direct
/// address that answers first would vouch for a room never dialled, Claude F3); a direct
/// address that doesn't answer from here is left out when the relay works, and must answer
/// when it is the only leg. A pairing code is taken too; its secret is ignored.
pub async fn update_endpoints(root: &Path, conn: &Connection, name: &str, code: &str) -> Result<()> {
    let c = super::paircode::WorkerCode::decode(&code_arg(code)?)?;
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let i = rows.iter().position(|r| r.name == name).with_context(|| format!("no worker {name}: `dat worker add {name} --pair <code>` pairs it"))?;
    let old = rows[i].paired.clone().with_context(|| format!("worker {name} isn't paired: only a paired worker's endpoints change this way"))?;
    ensure!(c.worker_pubkey == old.key, "this code is for another worker key than {name}'s pin; if the worker was re-keyed, pair it again");
    let mut new = crate::profile::Paired { key: old.key, relay: c.relay, room: c.room, direct: c.direct };
    let r = &rows[i];
    Worker { ssh: None, root: r.root.clone(), jobs: r.jobs, drain: r.drain, command: None, paired: Some(new.clone()) }.check(name)
        .with_context(|| format!("worker {name}"))?;
    let mut legs = vec![];
    if new.relay.is_some() {
        super::paired::try_endpoints(root, name, &crate::profile::Paired { direct: None, ..new.clone() }).await
            .context("the new endpoints weren't saved: their relay leg didn't answer")?;
        legs.push("relay".to_string());
    }
    if let Some(at) = new.direct.clone() {
        match super::paired::try_endpoints(root, name, &crate::profile::Paired { relay: None, room: None, ..new.clone() }).await {
            Ok(_) => legs.push("direct".into()),
            Err(e) if new.relay.is_some() => {
                legs.push(format!("not the direct address {at}, which didn't answer from here ({}): run this again on {name}'s network to add it",
                    field(&format!("{e:#}"))));
                new.direct = None;
            }
            Err(e) => return Err(e.context("the new endpoints weren't saved")),
        }
    }
    rows[i].paired = Some(new);
    super::paired::clear_direct_failed(root, name);
    settings::workers_save(root, conn, json!({"profile": v["profile"], "revision": v["revision"], "workers": rows}))?;
    println!("updated worker {name}'s endpoints (handshake via {})", legs.join("; "));
    Ok(())
}

/// Another profile of this laptop root (`profiles/*`, `config/local/*`) with an entry paired
/// to `key`: the worker knows one controller for all of them (decision 14).
fn other_profile_using(root: &Path, key: &str) -> Option<String> {
    for dir in ["profiles", "config/local"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else { continue };
        for e in entries.flatten() {
            let Ok(text) = std::fs::read_to_string(e.path().join("profile.yaml")) else { continue };
            let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(&text) else { continue };
            let Some(workers) = doc.get("workers").and_then(|w| w.as_mapping()) else { continue };
            if workers.values().any(|w| w.get("paired").and_then(|p| p.get("key")).and_then(|k| k.as_str()) == Some(key)) {
                return Some(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// `dat worker rm`: removes the entry, then a paired worker hears `unpair` (best effort,
/// decision 7). `workers_save` refuses the removal while unfinished runs are pinned to the
/// worker, or while finished reviews' cleanups wait for it, unless `drop_cleanup` forgets those.
/// Only the local removal can fail: the remote half is reported, never an error.
pub async fn rm(root: &Path, conn: &Connection, name: &str, drop_cleanup: bool) -> Result<()> {
    let done = remove(root, conn, name, drop_cleanup).await?;
    println!("{}", done.removed);
    if let Some(u) = done.unpair {
        println!("{}", u.message);
    }
    Ok(())
}

/// What `rm` did: the local removal, then, for a paired worker, how its `unpair` went.
pub struct Removed {
    pub removed: String,
    pub unpair: Option<Unpair>,
}

/// How telling a removed paired worker to forget this laptop went (decision 7). `outcome`:
/// `forgotten` (the worker confirmed), `kept` (another profile here still uses the pairing,
/// decision 14), `unknown` (no confirmation: the worker may or may not have this laptop),
/// `unreachable`, or `local_error` (this laptop's key can't be used). `message` says what to do.
#[derive(Debug, serde::Serialize)]
pub struct Unpair {
    pub worker: String,
    pub outcome: &'static str,
    pub message: String,
}

/// The local half of `rm`: the entry goes (or the save refuses), then `tell_removed`.
pub async fn remove(root: &Path, conn: &Connection, name: &str, drop_cleanup: bool) -> Result<Removed> {
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let i = rows.iter().position(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
    rows.remove(i);
    let mut save = json!({"profile": v["profile"], "revision": v["revision"], "workers": rows});
    if drop_cleanup {
        save["drop_cleanup"] = json!([name]);
    }
    let (_, dropped) = settings::workers_save_dropping(root, conn, save)?;
    let unpair = match dropped.into_iter().find(|(n, _)| n == name) {
        Some((_, p)) => Some(tell_removed(root, name, &p).await),
        None => None,
    };
    Ok(Removed { removed: format!("removed worker {name}"), unpair })
}

/// The longest `tell_removed` waits for the worker: `unpair_client`'s own limits (the dial,
/// handshake and request, then the answer) and a second to spare, so a slow relay is heard.
const UNPAIR_WAIT: Duration = super::link::HELLO_LIMIT.saturating_add(super::link::UNPAIR_LIMIT).saturating_add(Duration::from_secs(1));

/// Decision 7's best-effort tail once paired worker `name`'s entry `p` is gone here (`dat
/// worker rm`, or a settings save that dropped it): `unpair`, unless another profile of this
/// root still uses the pairing (decision 14). Never an error: the entry is gone either way.
/// Only a confirmed `unpair` reads as the worker having forgotten this laptop (ledger C3, C4).
pub async fn tell_removed(root: &Path, name: &str, p: &crate::profile::Paired) -> Unpair {
    let say = |outcome, message: String| Unpair { worker: name.into(), outcome, message };
    if let Some(other) = other_profile_using(root, &p.key) {
        return say("kept", format!("kept this laptop's pairing on {name}: profile {other} still uses it"));
    }
    let me = match super::paired::laptop_key(root) {
        Ok(k) => k,
        Err(e) => return say("local_error", format!("couldn't tell {name} to forget this laptop: its key {} can't be used ({}); \
            {name}'s owner can remove this laptop there (`dat worker controllers` lists it, `dat worker controllers rm <its name>` removes it)",
            super::paired::laptop_key_path(root).display(), field(&format!("{e:#}")))),
    };
    // The worker may have renamed this laptop (ledger C9): its fingerprint finds it.
    let hint = format!("{name}'s owner can remove this laptop there: `dat worker controllers` lists it with key {}, \
        `dat worker controllers rm <its name>` removes it", dat_remote::noise::fingerprint(&me.public));
    let Some(key) = p.key_bytes() else {
        return say("unreachable", format!("couldn't tell {name} to forget this laptop (its pin is malformed); {hint}"));
    };
    let eps = super::paired::endpoints(root, name, p);
    match tokio::time::timeout(UNPAIR_WAIT, super::link::unpair_client(&eps, &key, &me)).await {
        Ok(Ok(true)) => say("forgotten", format!("told {name} to forget this laptop")),
        // 4401 `unknown controller` is also a worker whose controllers file can't be read for
        // a moment (it fails closed), and the request never went out: no proof of removal.
        Ok(Err(e)) => match super::paired::classify(name, eps.relay.is_some(), e) {
            e if e.is::<super::Unpaired>() => say("unknown", format!("{name} doesn't accept this laptop now, so its removal there \
                couldn't be confirmed (an unreadable controllers file there looks the same); {hint}")),
            e => say("unreachable", format!("couldn't reach {name} ({}); {hint}", field(&format!("{e:#}")))),
        },
        // An answer of no, or none in time: the outcome is unknown, not a refusal.
        Ok(Ok(false)) | Err(_) => say("unknown", format!("couldn't confirm that {name} forgot this laptop; {hint}")),
    }
}

pub fn drain(root: &Path, conn: &Connection, name: &str, on: bool) -> Result<()> {
    edit(root, conn, |rows| {
        let r = rows.iter_mut().find(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
        r.drain = on;
        Ok(if on { format!("worker {name} drains: no new runs, its runs finish") } else { format!("worker {name} takes new runs again") })
    })
}

/// The fix after a connection error. A paired worker's errors are typed and name their own.
fn connection_fix(name: &str, w: &Worker, e: &str) -> String {
    if w.paired.is_some() {
        return e.to_string();
    }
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

/// A paired worker on another dat: nothing here updates it.
fn paired_version_fix(_name: &str, theirs: &str, here: &str) -> String {
    format!("{theirs} on the worker, {here} here: its owner updates dat there")
}

/// The worker's doctor as seen from here: connection, handshake, version, its checks, and
/// which repositories can run there.
pub async fn check_rows(root: &Path, p: &Profile, name: &str, w: &Worker, limit: Duration) -> Vec<Check> {
    let (args, own) = status::laptop_needs(root, p);
    let deadline = tokio::time::Instant::now() + limit;
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::connect(root, name, w, &super::client_id(root))).await {
        Err(_) => return vec![Check::fail("Connection", format!("no handshake within {} s", limit.as_secs()))],
        Ok(Err(e)) => return vec![Check::fail("Connection", connection_fix(name, w, &format!("{e:#}")))],
        Ok(Ok(c)) => c,
    };
    let via = c.via.map_or(String::new(), |v| format!(" via {}", v.as_str()));
    let mut rows = vec![Check::ok("Connection", format!("handshake in {} ms{via}", c.rtt.as_millis()))];
    match tokio::time::timeout_at(deadline, c.status(&args)).await {
        Err(_) => rows.push(Check::fail("Status", format!("no answer within {} s", limit.as_secs()))),
        Ok(Err(e)) => rows.push(Check::fail("Status", connection_fix(name, w, &format!("{e:#}")))),
        Ok(Ok(mut cap)) => {
            super::stale::judge(root, name, &mut cap, w.paired.is_some());
            let here = super::version();
            rows.push(if cap.version == here { Check::ok("dat", format!("{} (protocol {})", cap.version, cap.protocol)) }
                else if w.paired.is_some() { Check::warn("dat", paired_version_fix(name, &cap.version, here)) }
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
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    /// A laptop bundle (profile `t`, active) with no workers, and a paired worker on a relay.
    async fn laptop_and_worker() -> (tempfile::TempDir, rusqlite::Connection, crate::worker::testing::PairedWorker) {
        let laptop = tempfile::tempdir().unwrap();
        profile::test_bundle(laptop.path(), "{}\n", "{}\n");
        std::fs::write(laptop.path().join("config/active_profile"), "t").unwrap();
        let conn = crate::db::open(&laptop.path().join("data/state.db")).unwrap();
        (laptop, conn, crate::worker::testing::PairedWorker::start(true).await)
    }

    fn pair_opts(endpoints_only: bool) -> crate::worker::connector::cli::PairOpts {
        crate::worker::connector::cli::PairOpts { replace: false, endpoints_only, direct: None, json: true }
    }

    fn controllers(w: &crate::worker::testing::PairedWorker) -> Vec<dat_remote::server::store::Device> {
        dat_remote::server::store::Records { dir: &crate::worker::connector::files::dir(w.root.path()), file: "controllers.json" }.list().unwrap()
    }

    #[tokio::test]
    async fn add_pair_pairs_saves_the_pin_and_status_reports_via() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 2, true).await.unwrap();
        owner.await.unwrap();
        let p = profile::load(laptop.path(), "t").unwrap();
        let entry = &p.workers["desk"];
        assert_eq!(entry.paired.as_ref().unwrap().key, code.worker_pubkey);
        let abs = std::fs::canonicalize(w.root.path()).unwrap();
        assert_eq!((entry.root.as_str(), entry.jobs), (abs.to_str().unwrap(), 2));
        let all = status::status_all(laptop.path(), &p, &[], Duration::from_secs(10)).await;
        assert!(all[0].reachable && all[0].rtt_ms.is_some(), "{:?}", all[0]);
        assert_eq!(all[0].via.as_deref(), Some("direct"), "the code carried the direct listener too");
        assert!(status::summary(&all[0]).contains("via direct"), "{}", status::summary(&all[0]));
        assert!(!laptop.path().join("data/workers/desk/link.json").exists(), "a probe never writes link.json");
        let rows = check_rows(laptop.path(), &p, "desk", entry, Duration::from_secs(10)).await;
        assert!(rows[0].ok && rows[0].detail.contains("via direct"), "{}", rows[0].detail);
        assert!(!laptop.path().join("data/workers/desk/link.json").exists(), "nor does a check");
    }

    #[tokio::test]
    async fn a_code_for_another_key_or_an_expired_code_is_refused() {
        let (laptop, conn, w) = laptop_and_worker().await;
        // Neither attempt gets as far as the owner's confirmation: no `pair_wait` session is needed.
        let mut code = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(false), crate::db::now()).unwrap();
        code.exp = Some(crate::db::now() - 1);
        let e = add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap_err();
        assert!(e.to_string().contains("expired"), "{e:#}");
        let other = crate::worker::testing::PairedWorker::start(false).await;
        let mut code = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(false), crate::db::now()).unwrap();
        code.worker_pubkey = B64.encode(&other.key.public); // XXpsk3 checks the key before msg3
        let e = add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap_err();
        assert!(e.to_string().contains("key"), "{e:#}");
        assert!(profile::load(laptop.path(), "t").unwrap().workers.is_empty(), "nothing saved");
        let eps = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(true), crate::db::now()).unwrap();
        let e = add_paired(laptop.path(), &conn, "desk", &eps.encode(), 1, false).await.unwrap_err();
        assert!(e.to_string().contains("--update-endpoints"), "{e:#}");
    }

    #[tokio::test]
    async fn update_endpoints_keeps_the_pin_and_needs_a_handshake() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let before = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
        assert_eq!(before.direct.as_deref(), Some(w.direct.as_str()), "the pairing code carried the direct listener");
        // An endpoints code with the relay only: a visible change.
        let mut eps = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(true), crate::db::now()).unwrap();
        eps.direct = None;
        update_endpoints(laptop.path(), &conn, "desk", &eps.encode()).await.unwrap();
        let saved = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
        assert_eq!((saved.direct.as_deref(), &saved.key), (None, &before.key), "endpoints changed, pin kept");
        // New endpoints that don't answer are never saved.
        let mut dead = eps.clone();
        dead.relay = Some("ws://127.0.0.1:9".into());
        assert!(update_endpoints(laptop.path(), &conn, "desk", &dead.encode()).await.is_err());
        assert_eq!(profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap(), saved);
        let mut wrong = eps.clone();
        wrong.worker_pubkey = B64.encode([5u8; 32]);
        let e = update_endpoints(laptop.path(), &conn, "desk", &wrong.encode()).await.unwrap_err();
        assert!(e.to_string().contains("another worker key"), "{e:#}");
    }

    /// Claude F3: each leg saved was verified on its own. A direct address that answers can't
    /// vouch for a new relay room that doesn't; a direct address that doesn't answer from here
    /// isn't saved when the relay leg works.
    #[tokio::test]
    async fn update_endpoints_saves_only_the_legs_that_answered() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let before = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
        let eps = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(true), crate::db::now()).unwrap();
        // The worker's direct listener answers, its "new" room doesn't exist on the relay.
        let mut wrong_room = eps.clone();
        wrong_room.direct = Some(w.direct.clone());
        wrong_room.room = Some("AAAAAAAAAAAAAAAAAAAAAA".into());
        let e = update_endpoints(laptop.path(), &conn, "desk", &wrong_room.encode()).await.unwrap_err();
        assert!(format!("{e:#}").contains("relay"), "{e:#}");
        assert_eq!(profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap(), before, "nothing saved");
        // A relay that works and a direct address that doesn't answer from here: the relay only.
        let mut dead_direct = eps.clone();
        dead_direct.direct = Some("127.0.0.1:9".into());
        update_endpoints(laptop.path(), &conn, "desk", &dead_direct.encode()).await.unwrap();
        let saved = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
        assert_eq!((saved.direct, saved.room), (None, eps.room.clone()));
    }

    #[tokio::test]
    async fn rm_of_a_paired_worker_unpairs_it_there() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        assert_eq!(controllers(&w).len(), 1);
        let done = remove(laptop.path(), &conn, "desk", false).await.unwrap();
        assert_eq!(done.unpair.map(|u| (u.outcome, u.message)), Some(("forgotten", "told desk to forget this laptop".into())));
        assert!(controllers(&w).is_empty(), "the worker forgot this laptop");
        assert!(!profile::load(laptop.path(), "t").unwrap().workers.contains_key("desk"));
    }

    /// Codex I2: a worker whose controllers.json can't be read fails closed (4401 `unknown
    /// controller`), though this laptop's record is still on its disk. `rm` doesn't call that
    /// a removal: once the file reads again, the laptop is still a controller there.
    #[tokio::test]
    async fn rm_while_the_workers_controllers_file_is_unreadable_confirms_nothing() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let file = crate::worker::connector::files::dir(w.root.path()).join(crate::worker::connector::files::CONTROLLERS);
        let saved = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"{not json").unwrap();
        assert!(crate::worker::connector::ctl::notify_changed(w.root.path()).await.is_err(), "the connector failed closed");
        let done = remove(laptop.path(), &conn, "desk", false).await.unwrap();
        assert_eq!(done.removed, "removed worker desk");
        let u = done.unpair.expect("a paired worker hears of it");
        let fp = dat_remote::noise::fingerprint(&crate::worker::paired::laptop_key(laptop.path()).unwrap().public);
        assert_eq!(u.outcome, "unknown", "{}", u.message);
        assert!(u.message.contains("doesn't accept this laptop now") && u.message.contains("couldn't be confirmed")
            && u.message.contains("dat worker controllers") && u.message.contains(&fp), "{}", u.message);
        assert!(!u.message.contains("forgotten") && !u.message.contains("had already"), "{}", u.message);
        std::fs::write(&file, saved).unwrap();
        assert!(crate::worker::connector::ctl::notify_changed(w.root.path()).await.unwrap());
        assert_eq!(controllers(&w).len(), 1, "the worker still has this laptop");
    }

    /// Claude F5: the entry is gone once saved; a laptop key that can't be read afterwards (or
    /// an unpair that can't start) is a warning, not a failed removal.
    #[tokio::test]
    async fn rm_succeeds_when_the_laptops_key_cant_be_read_after_the_save() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let key = laptop.path().join("data/worker/client.key");
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap(); // unreadable as a key
        let done = remove(laptop.path(), &conn, "desk", false).await.expect("removed here all the same");
        let u = done.unpair.unwrap();
        assert_eq!(u.outcome, "local_error", "{}", u.message);
        assert!(u.message.contains("client.key") && u.message.contains("dat worker controllers"), "{}", u.message);
        assert!(!profile::load(laptop.path(), "t").unwrap().workers.contains_key("desk"));
        assert_eq!(controllers(&w).len(), 1);
    }

    /// Claude F7: the app removes a worker by saving the list without it; a paired one then
    /// hears `unpair` as with `dat worker rm`, and the save's answer says how that went.
    #[tokio::test]
    async fn a_settings_save_that_drops_a_paired_worker_unpairs_it() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        add(laptop.path(), &conn, "ssh1", "mrc@desk", "~/w", 1).unwrap();
        let v = settings::workers_read(laptop.path()).unwrap();
        let keep: Vec<serde_json::Value> = v["workers"].as_array().unwrap().iter().filter(|r| r["name"] != "desk").cloned().collect();
        let save = json!({"profile": v["profile"], "revision": v["revision"], "workers": keep});
        let out = settings::apply(laptop.path(), &conn, "workers-save", save).await.unwrap();
        assert_eq!(out["unpaired"], json!([{"worker": "desk", "outcome": "forgotten", "message": "told desk to forget this laptop"}]), "{out}");
        assert_eq!(out["workers"].as_array().unwrap().len(), 1);
        assert!(controllers(&w).is_empty(), "the worker forgot this laptop");
        // A save that drops no paired worker says nothing of it.
        let v = settings::workers_read(laptop.path()).unwrap();
        let out = settings::apply(laptop.path(), &conn, "workers-save", json!({"profile": v["profile"], "revision": v["revision"], "workers": []})).await.unwrap();
        assert!(out.get("unpaired").is_none(), "{out}");
    }

    /// A renamed paired row keeps its pairing: the same key is still saved, so no `unpair`.
    #[tokio::test]
    async fn a_settings_save_that_renames_a_paired_worker_keeps_its_pairing() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let v = settings::workers_read(laptop.path()).unwrap();
        let mut rows = v["workers"].as_array().unwrap().clone();
        rows[0]["name"] = json!("desk2");
        let save = json!({"profile": v["profile"], "revision": v["revision"], "workers": rows});
        let out = settings::apply(laptop.path(), &conn, "workers-save", save).await.unwrap();
        assert!(out.get("unpaired").is_none(), "{out}");
        assert_eq!(out["workers"][0]["name"], json!("desk2"));
        assert_eq!(controllers(&w).len(), 1, "the worker still has this laptop");
    }

    /// Cancels queued for a paired worker live under its name: a rename would strand them, so
    /// it is refused until they went out.
    #[tokio::test]
    async fn a_paired_worker_with_pending_cancels_cant_be_renamed() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let pending = laptop.path().join("data/workers/desk/pending-cancels");
        std::fs::create_dir_all(&pending).unwrap();
        std::fs::write(pending.join("op-a"), "").unwrap();
        std::fs::write(pending.join("op-b"), "").unwrap();
        let v = settings::workers_read(laptop.path()).unwrap();
        let mut rows = v["workers"].as_array().unwrap().clone();
        rows[0]["name"] = json!("desk2");
        let save = json!({"profile": v["profile"], "revision": v["revision"], "workers": rows});
        let e = settings::apply(laptop.path(), &conn, "workers-save", save.clone()).await.unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("desk has 2 cancels waiting to be delivered"), "{e}");
        assert!(e.contains("dat worker rm desk"), "{e}");
        assert_eq!(settings::workers_read(laptop.path()).unwrap()["workers"][0]["name"], json!("desk"), "nothing saved");
        // Delivered: the rename goes through and keeps the pairing.
        std::fs::remove_dir_all(&pending).unwrap();
        let out = settings::apply(laptop.path(), &conn, "workers-save", save).await.unwrap();
        assert_eq!(out["workers"][0]["name"], json!("desk2"));
        assert_eq!(controllers(&w).len(), 1);
    }

    /// Decision 14: another profile of this root still uses the worker: no `unpair`.
    #[tokio::test]
    async fn rm_keeps_the_pairing_another_profile_uses() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let text = std::fs::read_to_string(laptop.path().join("config/local/t/profile.yaml")).unwrap();
        std::fs::create_dir_all(laptop.path().join("config/local/u")).unwrap();
        std::fs::write(laptop.path().join("config/local/u/profile.yaml"), text).unwrap();
        rm(laptop.path(), &conn, "desk", false).await.unwrap();
        assert_eq!(controllers(&w).len(), 1, "profile u still uses the pairing");
        assert!(!profile::load(laptop.path(), "t").unwrap().workers.contains_key("desk"));
    }

    /// Spec §12: a crash between the worker's commit and the laptop's save. The same code again saves.
    #[tokio::test]
    async fn a_save_lost_after_the_commit_is_recovered_with_the_same_code() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        // The worker commits; the laptop "crashes" before its save (the test calls only the pairing).
        let me = crate::worker::paired::laptop_key(laptop.path()).unwrap();
        crate::worker::link::pair_client(&code, &me, "laptop").await.unwrap();
        owner.await.unwrap();
        assert!(profile::load(laptop.path(), "t").unwrap().workers.is_empty());
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        assert!(profile::load(laptop.path(), "t").unwrap().workers.contains_key("desk"), "saved without asking the owner again");
    }

    /// A revoked laptop pairs again under the same name, with a run still pinned to the worker.
    #[tokio::test]
    async fn a_revoked_laptop_re_pairs_its_existing_entry() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 2, false).await.unwrap();
        owner.await.unwrap();
        conn.execute_batch(r#"INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('R-1', 'ESCALATED', '{"worker":"desk"}', 1, 1)"#).unwrap();
        let name = controllers(&w)[0].name.clone();
        crate::worker::connector::cli::controllers_rm(w.root.path(), &name, true).await.unwrap();
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
        owner.await.unwrap();
        let p = profile::load(laptop.path(), "t").unwrap();
        assert_eq!(p.workers["desk"].jobs, 2, "the entry was updated, not replaced");
        crate::worker::client::ToolConn::connect(laptop.path(), "desk", &p.workers["desk"], "x").await.expect("admitted again");
    }

    /// A paired entry with another key (a re-keyed worker) needs `--replace-key`.
    #[tokio::test]
    async fn another_key_under_the_same_name_needs_replace_key() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let yaml = format!("workers:\n  desk: {{root: /w, jobs: 2, paired: {{key: {}, direct: '127.0.0.1:9'}}}}\n", B64.encode([5u8; 32]));
        std::fs::write(laptop.path().join("config/local/t/profile.yaml"), yaml).unwrap();
        let code = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(false), crate::db::now()).unwrap();
        let e = add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap_err();
        assert!(e.to_string().contains("--replace-key"), "{e:#}");
        assert!(controllers(&w).is_empty(), "refused before it dialled");
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        add_paired_replacing(laptop.path(), &conn, "desk", &code.encode(), 1, false, true).await.unwrap();
        owner.await.unwrap();
        let p = profile::load(laptop.path(), "t").unwrap();
        assert_eq!((p.workers["desk"].paired.as_ref().unwrap().key.as_str(), p.workers["desk"].jobs), (code.worker_pubkey.as_str(), 2));
    }

    /// Claude F10: a re-pairing whose new root the save refuses (runs are pinned to the entry)
    /// says to finish or stop them first, not just to run the same command again.
    #[tokio::test]
    async fn a_new_root_refused_for_unfinished_runs_says_to_end_them_first() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let yaml = format!("workers:\n  desk: {{root: /w, jobs: 2, paired: {{key: {}, direct: '127.0.0.1:9'}}}}\n", B64.encode([5u8; 32]));
        std::fs::write(laptop.path().join("config/local/t/profile.yaml"), yaml).unwrap();
        conn.execute_batch(r#"INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('R-1', 'CHUNKS', '{"worker":"desk"}', 1, 1)"#).unwrap();
        let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
        let e = add_paired_replacing(laptop.path(), &conn, "desk", &code.encode(), 1, false, true).await.unwrap_err();
        owner.await.unwrap();
        let e = format!("{e:#}");
        assert!(e.contains("unfinished run") && e.contains("finish or stop those runs, then pair again"), "{e}");
        assert_eq!(profile::load(laptop.path(), "t").unwrap().workers["desk"].root, "/w", "nothing saved");
    }

    #[tokio::test]
    async fn add_pair_refuses_a_bad_row_before_it_dials() {
        let (laptop, conn, w) = laptop_and_worker().await;
        let code = crate::worker::connector::cli::make_code(w.root.path(), &pair_opts(false), crate::db::now()).unwrap();
        let e = add_paired(laptop.path(), &conn, "local", &code.encode(), 1, false).await.unwrap_err();
        assert!(format!("{e:#}").contains("reserved"), "{e:#}");
        add(laptop.path(), &conn, "ssh1", "mrc@desk", "~/w", 1).unwrap();
        let e = add_paired(laptop.path(), &conn, "ssh1", &code.encode(), 1, false).await.unwrap_err();
        assert!(e.to_string().contains("exists"), "{e:#}");
        assert!(controllers(&w).is_empty(), "nothing reached the worker");
    }

    #[tokio::test]
    async fn check_names_the_typed_reason_for_a_paired_worker() {
        let (laptop, _conn, w) = laptop_and_worker().await; // this laptop isn't a controller
        let yaml = format!("workers:\n  desk: {{root: /w, paired: {{key: {}, relay: '{}', room: {}}}}}\n",
            B64.encode(&w.key.public), w.relay.clone().unwrap().0, w.relay.clone().unwrap().1);
        profile::test_bundle(laptop.path(), &yaml, "{}\n");
        let p = profile::load(laptop.path(), "t").unwrap();
        let rows = check_rows(laptop.path(), &p, "desk", &p.workers["desk"], Duration::from_secs(10)).await;
        assert!(!rows[0].ok && rows[0].detail.contains("no longer accepts this laptop (or the relay refused the dial): pair again"), "{}", rows[0].detail);
        assert!(!rows[0].detail.contains("fix:"), "the typed text names its own fix: {}", rows[0].detail);
    }

    #[test]
    fn a_paired_workers_check_never_names_setup_from_here() {
        let mut cap = status::Capacity { version: "0.0.1".into(), ..Default::default() };
        cap.checks.push(Check::ok("Image dat/agent-base", "present"));
        super::super::stale::mark(&mut cap, "desk", &["dat/agent-base".into()], true);
        assert!(cap.checks[0].detail.contains("`dat worker setup --local`") && !cap.checks[0].detail.contains("setup desk"), "{}", cap.checks[0].detail);
        let fix = paired_version_fix("desk", "0.0.1", "0.0.2");
        assert!(fix.contains("its owner updates dat there") && !fix.contains("setup desk"), "{fix}");
    }

    fn worker(ssh: Option<&str>, command: Option<&[&str]>) -> Worker {
        Worker { ssh: ssh.map(String::from), root: "~/w".into(), jobs: 1, drain: false,
            command: command.map(|c| c.iter().map(|s| s.to_string()).collect()), paired: None }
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
