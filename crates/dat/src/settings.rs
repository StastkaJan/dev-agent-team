//! Desktop settings. Secrets enter through stdin and never return to the UI.
use crate::{app_packages::AppPackage, config, packages, profile};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, io::Write, path::{Path, PathBuf}, process::Stdio};

const SECRET_KEYS: &[&str] = &[
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "BITBUCKET_EMAIL",
    "BITBUCKET_TOKEN",
    "JIRA_EMAIL",
    "JIRA_TOKEN",
];

/// `.env` key prefix of a repo's own token and email (Settings › Repos): `REPO_<NAME>_TOKEN`.
const REPO_PREFIX: &str = "REPO_";

/// What Settings shows of a secret: its last 4 characters, only when the rest stays hidden.
fn hint(value: &str) -> Option<String> {
    let n = value.chars().count();
    (n >= 12).then(|| value.chars().skip(n - 4).collect())
}

fn chat_keys() -> impl Iterator<Item = &'static &'static str> {
    crate::chat::PROVIDERS.iter().map(|p| &p.3).filter(|k| !k.is_empty())
}

pub(crate) fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn atomic_write(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let parent = path.parent().context("settings directory")?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if private {
            0o600
        } else {
            std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o644)
        };
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn document(path: &Path) -> Result<serde_yaml::Value> {
    if !path.exists() {
        return Ok(serde_yaml::Value::Mapping(Default::default()));
    }
    Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?)
}

/// One worker as Settings → Workers and `dat worker list` show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerRow {
    pub name: String,
    #[serde(default)]
    pub ssh: Option<String>,
    pub root: String,
    pub jobs: usize,
    #[serde(default)]
    pub drain: bool,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub paired: Option<crate::profile::Paired>,
}

#[derive(Debug)]
struct WorkersSave {
    profile: String,
    revision: String,
    workers: Vec<WorkerRow>,
    /// Removed workers whose pending cleanups are dropped (`dat worker rm --drop-cleanup`).
    drop_cleanup: Vec<String>,
}

/// `input` as a workers save. Errors name where the JSON is wrong, never the values in it
/// (a `command` argv could carry a token).
fn parse_workers_save(input: Value) -> Result<WorkersSave> {
    fn at<T: serde::de::DeserializeOwned>(v: Option<&Value>, path: &str) -> Result<T> {
        serde_json::from_value(v.cloned().unwrap_or(Value::Null)).map_err(|_| anyhow::anyhow!("invalid workers JSON at {path}"))
    }
    fn keys(v: &serde_json::Map<String, Value>, allowed: &[&str], path: &str) -> Result<()> {
        // The key itself is input too, so it isn't named.
        ensure!(v.keys().all(|k| allowed.contains(&k.as_str())), "invalid workers JSON at {path}: unknown field");
        Ok(())
    }
    let top = input.as_object().ok_or_else(|| anyhow::anyhow!("invalid workers JSON at $"))?;
    keys(top, &["profile", "revision", "workers", "drop_cleanup"], "$")?;
    let items: Vec<Value> = at(top.get("workers"), "$.workers")?;
    let mut workers = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let p = format!("$.workers[{i}]");
        let row = item.as_object().ok_or_else(|| anyhow::anyhow!("invalid workers JSON at {p}"))?;
        keys(row, &["name", "ssh", "root", "jobs", "drain", "command", "paired"], &p)?;
        workers.push(WorkerRow {
            name: at(row.get("name"), &format!("{p}.name"))?,
            ssh: at(row.get("ssh"), &format!("{p}.ssh"))?,
            root: at(row.get("root"), &format!("{p}.root"))?,
            jobs: at(row.get("jobs"), &format!("{p}.jobs"))?,
            drain: at::<Option<bool>>(row.get("drain"), &format!("{p}.drain"))?.unwrap_or(false),
            command: at(row.get("command"), &format!("{p}.command"))?,
            paired: at(row.get("paired"), &format!("{p}.paired"))?,
        });
    }
    Ok(WorkersSave {
        profile: at(top.get("profile"), "$.profile")?,
        revision: at(top.get("revision"), "$.revision")?,
        drop_cleanup: at::<Option<Vec<String>>>(top.get("drop_cleanup"), "$.drop_cleanup")?.unwrap_or_default(),
        workers,
    })
}

/// Workers live only in config/local/<profile>/profile.yaml (spec §7.1).
fn workers_file(root: &Path) -> Result<(String, PathBuf)> {
    let name = profile::active_name(root);
    ensure!(identifier(&name), "invalid profile name");
    Ok((name.clone(), profile::overlay_dir(root, &name).join("profile.yaml")))
}

/// The file's bytes, `None` when it is missing.
fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// What a form loaded, so a save can tell the file changed since: a digest of the profile's
/// name and the file's bytes, or of the name and "missing". Two profiles never share one.
fn workers_revision(profile: &str, bytes: Option<&[u8]>) -> String {
    let mut b = profile.as_bytes().to_vec();
    b.push(0);
    match bytes {
        Some(x) => {
            b.push(b'f');
            b.extend_from_slice(x);
        }
        None => b.push(b'-'),
    }
    crate::worker::digest(&b)
}

/// The revision of `profile`'s local file at `path` as it is now.
#[cfg(test)]
pub fn file_revision(profile: &str, path: &Path) -> Result<String> {
    Ok(workers_revision(profile, read_bytes(path)?.as_deref()))
}

fn utf8<'a>(path: &Path, bytes: Option<&'a [u8]>) -> Result<&'a str> {
    std::str::from_utf8(bytes.unwrap_or_default()).with_context(|| format!("{}: not UTF-8", path.display()))
}

fn parse_workers(path: &Path, text: &str) -> Result<BTreeMap<String, profile::Worker>> {
    let doc: serde_yaml::Value = if text.trim().is_empty() { serde_yaml::Value::Null } else { serde_yaml::from_str(text)? };
    Ok(match doc.get("workers") {
        Some(v) => serde_yaml::from_value(v.clone()).with_context(|| format!("{}: workers", path.display()))?,
        None => BTreeMap::new(),
    })
}

/// The blocks of a local profile.yaml that a reset keeps (`KEPT_KEYS`: `workers:` and
/// `remote:`), each only when it is a non-empty mapping.
fn local_kept(path: &Path, bytes: &[u8]) -> Result<serde_yaml::Mapping> {
    let text = utf8(path, Some(bytes))?;
    let doc: serde_yaml::Value = if text.trim().is_empty() { serde_yaml::Value::Null }
        else { serde_yaml::from_str(text).with_context(|| format!("{} isn't valid YAML; fix or remove it by hand", path.display()))? };
    let mut kept = serde_yaml::Mapping::new();
    for key in KEPT_KEYS {
        if let Some(v) = doc.get(*key).filter(|v| v.as_mapping().is_some_and(|m| !m.is_empty())) {
            kept.insert((*key).into(), v.clone());
        }
    }
    Ok(kept)
}

/// Machines and remote access (the relay secret, listen addresses) aren't overrides.
const KEPT_KEYS: &[&str] = &["workers", "remote"];

/// The local layer overrides the team profile: it holds more than a `workers:` block.
fn has_overrides(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        if e.file_name() != "profile.yaml" {
            return true;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else { return true };
        match serde_yaml::from_str::<serde_yaml::Value>(&text) {
            Ok(serde_yaml::Value::Mapping(m)) => m.keys().any(|k| !k.as_str().is_some_and(|k| KEPT_KEYS.contains(&k))),
            Ok(serde_yaml::Value::Null) => false,
            _ => true,
        }
    })
}

/// Held while a settings file is checked and replaced, across processes (the app, the CLI).
pub(crate) fn settings_lock(root: &Path) -> Result<std::fs::File> {
    let dir = root.join("data");
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("settings.lock"))?;
    f.lock()?;
    Ok(f)
}

pub fn workers_read(root: &Path) -> Result<Value> {
    let (name, path) = workers_file(root)?;
    // One read: the rows and the revision come from the same bytes.
    let bytes = read_bytes(&path)?;
    let rows: Vec<WorkerRow> = parse_workers(&path, utf8(&path, bytes.as_deref())?)?
        .into_iter()
        .map(|(n, w)| WorkerRow { name: n, ssh: w.ssh, root: w.root, jobs: w.jobs, drain: w.drain, command: w.command, paired: w.paired })
        .collect();
    Ok(json!({"profile": name, "file": path.display().to_string(), "exists": bytes.is_some(),
        "revision": workers_revision(&name, bytes.as_deref()), "workers": rows}))
}

/// `text` with its top-level `workers:` block replaced by `block`, or removed, and every
/// other line kept as it is. A file with no other keys (empty, comments, `{}`) gets the block
/// after its comments. A file left without keys gets `{}`, since an empty overlay would
/// replace the whole profile. A CRLF file gets the block with CRLF.
pub(crate) fn splice_workers(text: &str, block: Option<&str>) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = block.unwrap_or("").replace("\r\n", "\n").replace('\n', eol);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let key = |l: &str| !l.starts_with([' ', '\t', '#']) && !l.trim().is_empty();
    // `---`, `...` and `%` directives hold no setting: a file with only those is empty.
    let content = |l: &str| key(l) && !matches!(l.trim_end(), "---" | "...") && !l.starts_with('%');
    let indented = |l: &str| l.starts_with([' ', '\t']) && !l.trim().is_empty();
    let is_workers = |l: &str| l.strip_prefix("workers:").is_some_and(|r| r.trim().is_empty() || r.starts_with([' ', '\t', '#']));
    let mut out = if let Some(start) = lines.iter().position(|l| is_workers(l)) {
        let mut end = start + 1;
        for (i, l) in lines.iter().enumerate().skip(start + 1) {
            if key(l) {
                break;
            }
            if indented(l) {
                end = i + 1;
            }
        }
        [lines[..start].concat(), block, lines[end..].concat()].concat()
    } else if lines.iter().all(|l| !key(l) || l.trim() == "{}") {
        let kept: String = lines.iter().filter(|l| l.trim() != "{}").copied().collect();
        let sep = if kept.is_empty() || kept.ends_with('\n') { "" } else { eol };
        format!("{kept}{sep}{block}")
    } else {
        let sep = if text.ends_with('\n') { "" } else { eol };
        format!("{text}{sep}{block}")
    };
    if !out.lines().any(content) {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str("{}");
        out.push_str(eol);
    }
    out
}

/// The splice changed nothing but `workers`, `workers` reads back as `want`, and the new
/// file is a mapping (a null overlay would replace the whole profile).
fn verify_splice(old: &str, new: &str, want: &BTreeMap<String, profile::Worker>) -> Result<()> {
    let parse = |t: &str| -> Result<Option<serde_yaml::Mapping>> {
        match serde_yaml::from_str::<serde_yaml::Value>(t)? {
            serde_yaml::Value::Mapping(m) => Ok(Some(m)),
            serde_yaml::Value::Null => Ok(None),
            _ => bail!("the file is not a YAML mapping"),
        }
    };
    let mut before = if old.trim().is_empty() { Default::default() } else { parse(old)?.unwrap_or_default() };
    let mut after = parse(new)?.context("the file would be left empty")?;
    let got: BTreeMap<String, profile::Worker> = match after.remove("workers") {
        Some(v) => serde_yaml::from_value(v)?,
        None => BTreeMap::new(),
    };
    before.remove("workers");
    ensure!(before == after, "other settings in the file would change");
    ensure!(&got == want, "the workers block didn't read back as saved");
    Ok(())
}

/// Worker name -> the places that name it in `run_on` (`config/local/<p>/profile.yaml`,
/// `config/local/<p>/repos.yaml: <repo>`). `local` isn't a worker and is skipped.
pub fn run_on_refs(root: &Path, profile: &str, local_profile: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let mut refs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let top: serde_yaml::Value = serde_yaml::from_str(local_profile).context("profile.yaml")?;
    if let Some(v) = top.get("run_on").and_then(|v| v.as_str()).filter(|v| *v != crate::host::LOCAL) {
        refs.entry(v.to_string()).or_default().push(format!("config/local/{profile}/profile.yaml"));
    }
    let file = profile::overlay_dir(root, profile).join("repos.yaml");
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| file.display().to_string()),
    };
    let repos: serde_yaml::Value = serde_yaml::from_str(&text).with_context(|| format!("config/local/{profile}/repos.yaml"))?;
    for (repo, v) in repos.as_mapping().into_iter().flatten() {
        if let Some(w) = v.get("run_on").and_then(|v| v.as_str()).filter(|w| *w != crate::host::LOCAL) {
            refs.entry(w.to_string()).or_default().push(format!("config/local/{profile}/repos.yaml: {}", repo.as_str().unwrap_or("?")));
        }
    }
    Ok(refs)
}

/// How many cancels wait to go out to worker `name` (`RemoteExecutor`'s pending-cancel files).
fn pending_cancels(root: &Path, name: &str) -> usize {
    std::fs::read_dir(root.join("data/workers").join(name).join("pending-cancels")).map_or(0, |d| d.count())
}

pub fn workers_save(root: &Path, conn: &Connection, input: Value) -> Result<Value> {
    workers_save_dropping(root, conn, input).map(|(v, _)| v)
}

/// `workers_save`, and the paired workers the save removed (name, entry): the caller tells each
/// to forget this laptop (`worker::cli::tell_removed`, decision 7). An entry whose key a saved
/// row still has (a rename) isn't removed.
pub fn workers_save_dropping(root: &Path, conn: &Connection, input: Value) -> Result<(Value, Vec<(String, profile::Paired)>)> {
    let save = parse_workers_save(input)?;
    let (name, path) = workers_file(root)?;
    let mut want = BTreeMap::new();
    for r in save.workers {
        let w = profile::Worker { ssh: r.ssh.filter(|s| !s.is_empty()), root: r.root, jobs: r.jobs, drain: r.drain, command: r.command, paired: r.paired };
        w.check(&r.name).with_context(|| format!("worker {}", r.name))?;
        ensure!(want.insert(r.name.clone(), w).is_none(), "two workers are named {}", r.name);
    }
    let _lock = settings_lock(root)?;
    // One read under the lock: the revision check and the splice see the same bytes.
    let bytes = read_bytes(&path)?;
    ensure!(
        save.profile == name && workers_revision(&name, bytes.as_deref()) == save.revision,
        "config/local/{name}/profile.yaml changed outside the app — reload"
    );
    let text = utf8(&path, bytes.as_deref())?;
    let refs = run_on_refs(root, &save.profile, text)?;
    let mut drops = vec![];
    let mut unpaired = vec![];
    for (n, old) in parse_workers(&path, text)? {
        if !want.contains_key(&n) {
            if let Some(refs) = refs.get(&n) {
                bail!("worker {n} is the run_on default in {}: change that first", refs.join(", "));
            }
            // A row saved under another name with the same key (a rename) keeps the pairing.
            let renamed = old.paired.as_ref().is_some_and(|p| want.values().any(|w| w.paired.as_ref().is_some_and(|q| q.key == p.key)));
            if let Some(p) = old.paired.as_ref().filter(|_| !renamed) {
                unpaired.push((n.clone(), p.clone()));
            }
        }
        if want.get(&n).is_some_and(|w| w.root == old.root) {
            continue;
        }
        let unfinished: u64 = conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE state != 'DONE'
               AND (json_extract(ctx, '$.worker') = ?1 OR json_extract(ctx, '$.remote_op.worker') = ?1)", [&n], |r| r.get(0))?;
        ensure!(unfinished == 0, "worker {n} has {unfinished} unfinished run(s): let them finish before removing it or changing its root");
        // Cancels queued for it are kept under its name: renamed, they would never go out.
        // Read after the unfinished runs: a stop writes its marker before its run is DONE, so
        // this sees one or the other.
        let renamed = !want.contains_key(&n)
            && old.paired.as_ref().is_some_and(|p| want.values().any(|w| w.paired.as_ref().is_some_and(|q| q.key == p.key)));
        let cancels = if renamed { pending_cancels(root, &n) } else { 0 };
        ensure!(cancels == 0, "{n} has {cancels} cancel{} waiting to be delivered: rename it after they go out \
            (keep `dat serve` running until it answers), or remove it with `dat worker rm {n}` and pair it again under the new name",
            if cancels == 1 { "" } else { "s" });
        let pending: u64 = conn.query_row("SELECT COUNT(*) FROM cleanup WHERE host = ?1 OR op_worker = ?1", [&n], |r| r.get(0))?;
        if pending > 0 && !want.contains_key(&n) && save.drop_cleanup.contains(&n) {
            drops.push(n);
            continue;
        }
        ensure!(pending == 0, "worker {n} has {pending} pending cleanup(s) of finished reviews: keep `dat serve` running until the worker answers, \
            then try again; for a worker gone for good, `dat worker rm {n} --drop-cleanup` forgets them (their checkouts stay on it)");
    }
    let block = if want.is_empty() {
        None
    } else {
        let workers: serde_yaml::Mapping = want.iter().map(|(n, w)| (n.as_str().into(), w.to_yaml())).collect();
        let mut top = serde_yaml::Mapping::new();
        top.insert("workers".into(), serde_yaml::Value::Mapping(workers));
        Some(serde_yaml::to_string(&top)?)
    };
    let new = splice_workers(text, block.as_deref());
    verify_splice(text, &new, &want).context("can't change `workers:` in this file safely; edit it by hand (Open config file)")?;
    std::fs::create_dir_all(path.parent().context("profile directory")?)?;
    atomic_write(&path, new.as_bytes(), false)?;
    // Once the worker is gone, under the settings lock: nothing can place a run on it now.
    // Rows of a checkout on another machine stay; only their op, which ran on this worker, is
    // forgotten with it.
    for n in drops {
        let tx = crate::flow::write_tx(conn)?;
        let ops = tx.execute("UPDATE cleanup SET op = NULL, op_worker = NULL WHERE op_worker = ?1 AND host != ?1", [&n])?;
        let count = tx.execute("DELETE FROM cleanup WHERE host = ?1", [&n])?;
        crate::db::event(&tx, None, None, "cleanup_dropped", &json!({"worker": n, "count": count, "ops_forgotten": ops}))?;
        tx.commit()?;
        eprintln!("dropped {count} pending cleanup(s) of finished reviews on worker {n}: their checkouts stay on it");
    }
    Ok((workers_read(root)?, unpaired))
}

pub fn read(root: &Path) -> Result<Value> {
    let name = profile::active_name(root);
    ensure!(identifier(&name), "invalid profile name");
    let p = profile::load(root, &name)?;
    let env = config::secrets(root)?;
    let mut keys: BTreeSet<String> = SECRET_KEYS.iter().chain(chat_keys()).map(|k| k.to_string()).collect();
    keys.extend(
        env.keys()
            .filter(|k| config::token_id(k).is_some() || k.starts_with(REPO_PREFIX))
            .cloned(),
    );
    // Never a value: whether it is set and at most its last 4 characters.
    let secrets: Vec<Value> = keys
        .into_iter()
        .map(|key| {
            let value = env.get(&key).filter(|v| !v.is_empty());
            json!({"key": key, "configured": value.is_some(), "hint": value.and_then(|v| hint(v))})
        })
        .collect();
    let repos: Vec<Value> = p
        .repos
        .iter()
        .map(|(name, repo)| {
            json!({
                "name": name, "vcs": repo.vcs, "workspace": repo.workspace,
                "project": repo.project, "api_url": repo.api_url, "source": repo.source,
                "base": repo.base,
            })
        })
        .collect();
    // Read-only facts per repo for Workspace › Repos, apart from `repos` (which round-trips into
    // a save): its machine and the keys the member's repos.yaml changes.
    let (team_repos, my_repos) = profile::layered(root, &name, "repos.yaml")?;
    let repo_info: serde_json::Map<String, Value> = p.repos.iter().map(|(name, repo)| {
        let overrides: Vec<String> = my_repos.get(name).and_then(|m| m.as_mapping()).map(|m| m.iter()
            .filter(|(k, v)| team_repos.get(name).and_then(|t| t.get(*k)) != Some(*v))
            .filter_map(|(k, _)| k.as_str().filter(|k| !k.ends_with("_secret")).map(String::from)).collect()).unwrap_or_default();
        (name.clone(), json!({"run_on": repo.run_on, "overrides": overrides,
            "token_secret": repo.token_secret, "user_secret": repo.user_secret}))
    }).collect();
    // Settings › Subscriptions: kind, job limit and reserve per credential (no token).
    let credentials: Vec<Value> = config::load_credentials(root).unwrap_or_default().iter().map(|c| json!({
        "id": c.id, "kind": c.kind, "max_concurrent": c.max_concurrent, "reserve_for_human": c.reserve_for_human, "codex": c.codex,
    })).collect();
    let mut profiles = Vec::new();
    for entry in std::fs::read_dir(root.join("profiles"))? {
        let entry = entry?;
        if entry.path().join("profile.yaml").is_file() {
            if let Some(name) = entry.file_name().to_str().filter(|s| identifier(s)) {
                profiles.push(name.to_string());
            }
        }
    }
    profiles.sort();
    let mut installed = Vec::new();
    let mut package_errors = Vec::new();
    if root.join("packages").exists() {
        for entry in std::fs::read_dir(root.join("packages"))? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.starts_with('.') || !entry.path().join("package.json").exists() {
                continue;
            }
            match packages::load(root, &id) {
                Ok(package) => {
                    let mut value = serde_json::to_value(package)?;
                    let source = entry.path().join("source.json");
                    if source.exists() {
                        value["source"] =
                            serde_json::from_slice(&std::fs::read(source)?).unwrap_or(Value::Null);
                    }
                    installed.push(value);
                }
                Err(e) => package_errors.push(json!({"id": id, "error": format!("{e:#}")})),
            }
        }
    }
    installed.sort_by_key(|v| {
        (
            v["id"] != "team",
            v["name"].as_str().unwrap_or_default().to_string(),
        )
    });
    Ok(
        json!({"profile": name, "profiles": profiles, "profile_from_env": std::env::var("DAT_PROFILE").is_ok(),
        "app_packages": p.app_packages, "tracker": {"kind": p.tracker.kind, "base_url": p.tracker.base_url,
            "backlog_jql": p.tracker.backlog_jql, "jql": p.tracker.jql, "trigger_keyword": p.tracker.trigger_keyword},
        "review_auto": p.review.auto, "repos": repos, "overrides": has_overrides(&profile::overlay_dir(root, &name)), "secrets": secrets, "packages": installed, "package_errors": package_errors,
        "member": crate::org::files::linked(root).ok().flatten().map(|l| json!({"org": l.org_name, "handle": l.handle})),
        "data_dir": root.join("data"), "profile_source": profile_source(root, &name),
        "checks_floor": p.checks_floor, "forbid": p.routes.forbid, "run_on": p.run_on,
        "remote": remote_info(&p.remote), "credentials": credentials, "repo_info": repo_info}),
    )
}

/// Where the team profile comes from: its folder, the checkout's `origin` and when it was last
/// fetched (FETCH_HEAD's mtime), and the member's overlay folder. Git facts are null off a checkout.
fn profile_source(root: &Path, name: &str) -> Value {
    let git = |args: &[&str]| crate::git::git_cmd(root).ok()?.args(args).stderr(Stdio::null()).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    let fetched = git(&["rev-parse", "--path-format=absolute", "--git-path", "FETCH_HEAD"])
        .and_then(|f| std::fs::metadata(f).ok()?.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    json!({"dir": root.join("profiles").join(name), "remote": git(&["config", "--get", "remote.origin.url"]),
        "fetched": fetched, "overlay": profile::overlay_dir(root, name)})
}

/// Settings › Remote: the listen addresses, the address a pairing code carries (the same rule as
/// `remote_cli::pair_code`), and the relay with its room, never its secret.
fn remote_info(r: &profile::Remote) -> Value {
    let pairing = crate::tailscale::dialable(&r.listen).filter(|a| !crate::tailscale::wildcard(a));
    let relay = match crate::remote_cli::relay_of(r) {
        Ok(Some((url, _, room))) => json!({"url": url, "room": room}),
        Ok(None) => Value::Null,
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    json!({"listen": r.listen, "pairing_addr": pairing, "relay": relay})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    profile: String,
    app_packages: Vec<AppPackage>,
    tracker: Tracker,
    review_auto: bool,
    repos: Vec<Repository>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tracker {
    kind: String,
    base_url: String,
    backlog_jql: String,
    jql: String,
    trigger_keyword: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Repository {
    #[serde(default)]
    name: String,
    vcs: String,
    #[serde(default)]
    workspace: String,
    project: String,
    #[serde(default)]
    api_url: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    base: String,
}

fn validate_api(url: &str) -> Result<()> {
    let u = reqwest::Url::parse(url)?;
    ensure!(
        u.scheme() == "https"
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none(),
        "API URL must use HTTPS without credentials, query, or fragment"
    );
    Ok(())
}

pub async fn apply(root: &Path, conn: &Connection, action: &str, input: Value) -> Result<Value> {
    match action {
        "save" => {
            let save: Save = serde_json::from_value(input)?;
            let name = profile::active_name(root);
            ensure!(
                identifier(&name) && save.profile == name,
                "profile changed; reload Settings before saving"
            );
            ensure!(
                matches!(save.tracker.kind.as_str(), "jira" | "local"),
                "unknown tracker"
            );
            if save.tracker.kind == "jira" {
                validate_api(&save.tracker.base_url)?;
            }
            // Edits land in the personal overlay (config/local/<name>/), never in the team profile.
            // Locked before the read: a `dat worker add` meanwhile must not be overwritten.
            let _lock = settings_lock(root)?;
            let local = profile::overlay_dir(root, &name);
            let (team_doc, mut doc) = profile::layered(root, &name, "profile.yaml")?;
            doc["app_packages"] = serde_yaml::to_value(&save.app_packages)?;
            doc["tracker"]["kind"] = save.tracker.kind.into();
            doc["tracker"]["base_url"] = save.tracker.base_url.into();
            doc["tracker"]["backlog_jql"] = save.tracker.backlog_jql.into();
            doc["tracker"]["jql"] = save.tracker.jql.into();
            doc["tracker"]["trigger_keyword"] = save.tracker.trigger_keyword.into();
            doc["review"]["auto"] = save.review_auto.into();
            let _: profile::Profile = serde_yaml::from_value({
                let mut merged = document(&root.join("profiles/default/profile.yaml"))?;
                profile::merge(&mut merged, doc.clone());
                merged["name"] = name.clone().into();
                merged
            })
            .context("invalid settings")?;
            let (team_repos, old) = profile::layered(root, &name, "repos.yaml")?;
            let mut repos = serde_yaml::Value::Mapping(Default::default());
            let previous = profile::load(root, &name)?;
            let mut names: BTreeSet<String> = save.repos.iter().filter(|r| !r.name.is_empty()).map(|r| r.name.clone()).collect();
            let mut saved_names = BTreeSet::new();
            let mut remotes = BTreeSet::new();
            for mut repo in save.repos {
                repo.project = repo.project.trim().to_string();
                repo.api_url = repo.api_url.trim().trim_end_matches('/').to_string();
                if repo.vcs == "gitlab" && repo.project.contains("://") {
                    validate_api(&repo.project).context("invalid GitLab repository URL")?;
                    let url = reqwest::Url::parse(&repo.project)?;
                    let api = format!("{}/api/v4", url.origin().ascii_serialization());
                    ensure!(repo.api_url.is_empty() || repo.api_url == api,
                        "GitLab repository URL and API URL must refer to the same instance");
                    let project = url.path().trim_matches('/');
                    ensure!(!project.split('/').any(|s| s == "-"), "use the GitLab repository URL, without a branch or merge request path");
                    repo.project = project.strip_suffix(".git").unwrap_or(project).to_string();
                    repo.api_url = api;
                    repo.workspace.clear();
                }
                if repo.name.is_empty() {
                    let slug = repo.project.rsplit('/').next().unwrap_or_default().replace('.', "-");
                    ensure!(identifier(&slug), "enter a remote project before saving");
                    let mut alias = slug.clone();
                    if names.contains(&alias) { alias = format!("{}-{}", repo.vcs, repo.project.replace(['/', '.'], "-")); }
                    let stem = alias.clone();
                    let mut suffix = 2;
                    while names.contains(&alias) { alias = format!("{stem}-{suffix}"); suffix += 1; }
                    names.insert(alias.clone());
                    repo.name = alias;
                }
                ensure!(identifier(&repo.name) && saved_names.insert(repo.name.clone()), "repository names must be unique and contain letters, digits, dashes, or underscores");
                ensure!(
                    matches!(
                        repo.vcs.as_str(),
                        "local" | "github" | "gitlab" | "bitbucket"
                    ),
                    "unknown PR provider"
                );
                ensure!(
                    !repo.base.starts_with('-')
                        && !repo.base.contains(char::is_whitespace),
                    "invalid base branch"
                );
                if !repo.api_url.is_empty() {
                    validate_api(&repo.api_url)?;
                }
                if repo.vcs != "local" {
                    let remote = if repo.project.is_empty() {
                        format!("{}/{}", repo.workspace, repo.name)
                    } else {
                        repo.project.clone()
                    };
                    ensure!(
                        remote.split('/').count() >= 2
                            && remote.split('/').all(|s| !s.is_empty()
                                && s != "."
                                && s != ".."
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
                        "remote project must be owner/repository or namespace/project"
                    );
                }
                if repo.vcs != "local" {
                    let remote = if repo.project.is_empty() { format!("{}/{}", repo.workspace, repo.name) } else { repo.project.clone() };
                    ensure!(remotes.insert((repo.vcs.clone(), repo.api_url.clone(), remote.clone())), "repository is already configured");
                    let unchanged = previous.repos.get(&repo.name).is_some_and(|before| before.vcs == repo.vcs && before.api_url == repo.api_url && before.remote(&repo.name) == remote);
                    if !unchanged {
                        // Back to the default checkout (source_dir or app-managed clone), resolved at load.
                        repo.source = None;
                        repo.base.clear();
                    }
                }
                let mut value = old[&repo.name].clone();
                if value.is_null() {
                    value = serde_yaml::Value::Mapping(Default::default());
                }
                value["vcs"] = repo.vcs.into();
                value["workspace"] = repo.workspace.into();
                value["project"] = repo.project.into();
                value["api_url"] = repo.api_url.into();
                // Only a checkout path the user wrote by hand is kept; resolved defaults are machine-specific.
                if repo.source.is_none() {
                    if let Some(m) = value.as_mapping_mut() { m.remove("source"); }
                }
                value["base"] = repo.base.into();
                let _: profile::Repo = serde_yaml::from_value(value.clone())?;
                repos[&repo.name] = value;
            }
            let configured: std::collections::BTreeMap<String, profile::Repo> =
                serde_yaml::from_value(repos.clone())?;
            for (alias, before) in &previous.repos {
                let same = configured.get(alias).is_some_and(|after| {
                    before.vcs == after.vcs
                        && before.remote(alias) == after.remote(alias)
                        && before.api_url == after.api_url
                        && before.base == after.base
                });
                if !same {
                    let active: u64 = conn.query_row(
                        "SELECT COUNT(*) FROM issues WHERE state != 'DONE' AND repo = ?1",
                        [alias],
                        |r| r.get(0),
                    )?;
                    ensure!(active == 0, "finish existing runs for {alias} before changing or removing its repository");
                }
            }
            // Both documents are fully validated before either file is replaced.
            std::fs::create_dir_all(&local)?;
            for (file, team, mine) in [("repos.yaml", &team_repos, &repos), ("profile.yaml", &team_doc, &doc)] {
                write_overlay(&local.join(file), team, mine)?;
            }
            read(root)
        }
        "profile" => {
            let name = input["profile"].as_str().context("profile")?;
            ensure!(
                identifier(name)
                    && root
                        .join("profiles")
                        .join(name)
                        .join("profile.yaml")
                        .is_file(),
                "unknown profile"
            );
            ensure!(std::env::var("DAT_PROFILE").is_err(), "DAT_PROFILE overrides the active profile; remove it before switching profiles here");
            profile::load(root, name)?;
            let active: u64 = conn.query_row(
                "SELECT COUNT(*) FROM issues WHERE state != 'DONE'",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                active == 0,
                "finish or stop existing runs before switching profiles"
            );
            atomic_write(&root.join("config/active_profile"), name.as_bytes(), false)?;
            read(root)
        }
        "doctor" => Ok(json!(doctor(root)?)),
        "reset" => {
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let active: u64 = conn.query_row("SELECT COUNT(*) FROM issues WHERE state != 'DONE'", [], |r| r.get(0))?;
            ensure!(active == 0, "finish or stop existing runs before resetting to the team profile");
            let _lock = settings_lock(root)?;
            let dir = profile::overlay_dir(root, &name);
            // Workers and remote access aren't overrides: those local blocks stay.
            let path = dir.join("profile.yaml");
            let kept = match read_bytes(&path)? {
                Some(b) => local_kept(&path, &b)?,
                None => serde_yaml::Mapping::new(),
            };
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
            if !kept.is_empty() {
                std::fs::create_dir_all(&dir)?;
                // The file may hold the relay secret.
                let private = kept.contains_key("remote");
                atomic_write(&path, serde_yaml::to_string(&kept)?.as_bytes(), private)?;
            }
            read(root)
        }
        // A whole personal overlay file from Chat (never .env); kept only if the profile still loads.
        // ponytail: unlike "save", doesn't block repo changes under active runs; add that check if chat edits collide with runs.
        "overlay" => {
            let file = input["file"].as_str().context("file")?;
            let content = input["content"].as_str().context("content")?;
            ensure!(matches!(file, "profile.yaml" | "repos.yaml" | "mcp.yaml"), "only profile.yaml, repos.yaml or mcp.yaml can be changed");
            serde_yaml::from_str::<serde_yaml::Value>(content).with_context(|| format!("{file} is not valid YAML"))?;
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let _lock = settings_lock(root)?;
            let path = profile::overlay_dir(root, &name).join(file);
            let old = std::fs::read(&path).ok();
            // Only problems this change introduces block it (e.g. not a bearer key already missing in .env).
            let problems = || -> Result<Vec<String>> { Ok(crate::mcp::validate(&crate::mcp::load(root, &name)?, &config::secrets(root)?)) };
            let before = problems().unwrap_or_default();
            atomic_write(&path, content.as_bytes(), false)?;
            let check = profile::load(root, &name).and_then(|_| problems()).and_then(|after| {
                let new: Vec<String> = after.into_iter().filter(|p| !before.contains(p)).collect();
                ensure!(new.is_empty(), "{}", new.join("; "));
                Ok(())
            });
            if let Err(e) = check {
                match old { Some(b) => atomic_write(&path, &b, false)?, None => std::fs::remove_file(&path)? }
                return Err(e.context(format!("{file} not changed")));
            }
            read(root)
        }
        "secret" => {
            let key = input["key"].as_str().context("secret key")?;
            let value = input["value"].as_str().context("secret value")?;
            ensure!(!key.starts_with(REPO_PREFIX), "set a repository's own token with repo-token");
            save_secret(root, key, value)?;
            Ok(json!({"saved": true}))
        }
        // Settings › Repos › Set token: the repo's own token (and Bitbucket email) in .env under
        // its REPO_<NAME>_ keys, which the personal repos.yaml names; an empty token goes back
        // to the connection's. An empty email keeps the saved one.
        "repo-token" => {
            let repo = input["repo"].as_str().context("repository")?;
            let token = input["token"].as_str().unwrap_or_default();
            let name = profile::active_name(root);
            ensure!(identifier(&name), "invalid profile name");
            let _lock = settings_lock(root)?;
            let vcs = profile::load(root, &name)?.repos.get(repo).context("no such repository")?.vcs.clone();
            ensure!(vcs != "local", "local repositories use no token");
            let stem = format!("{REPO_PREFIX}{}", repo.to_uppercase().replace('-', "_"));
            let (key, user_key) = (format!("{stem}_TOKEN"), format!("{stem}_EMAIL"));
            let email = vcs == "bitbucket" && !token.is_empty();
            let user = match input["user"].as_str().unwrap_or_default() {
                "" => config::secrets(root)?.get(&user_key).cloned().unwrap_or_default(),
                u => u.to_string(),
            };
            ensure!(!email || !user.is_empty(), "Bitbucket needs the account email with the token");
            let (team, mut mine) = profile::layered(root, &name, "repos.yaml")?;
            let entry = mine.get_mut(repo).and_then(|v| v.as_mapping_mut()).context("no such repository")?;
            entry.remove("token_secret");
            entry.remove("user_secret");
            if !token.is_empty() { entry.insert("token_secret".into(), key.clone().into()); }
            if email { entry.insert("user_secret".into(), user_key.clone().into()); }
            save_secret(root, &user_key, if email { &user } else { "" })?;
            save_secret(root, &key, token)?;
            write_overlay(&profile::overlay_dir(root, &name).join("repos.yaml"), &team, &mine)?;
            read(root)
        }
        // The connection dialog's Test: whoami with the token typed (not saved), or the saved
        // login without one. Target: a repo, a connection by name, or a kind (Add connection).
        "connection-test" => {
            use crate::connections::{self, Auth};
            let p = profile::load(root, &profile::active_name(root))?;
            let env = config::secrets(root)?;
            let token = input["token"].as_str().unwrap_or_default().trim();
            let user = input["user"].as_str().unwrap_or_default().trim();
            let (c, saved, user_keys) = if let Some(repo) = input["repo"].as_str() {
                let r = p.repos.get(repo).context("no such repository")?;
                let c = connections::endpoint(r).context("repository API URL")?;
                let saved = connections::resolve_for_repo(root, r, c.host());
                (c, saved, [r.user_secret.clone().unwrap_or_default(), format!("{}_EMAIL", r.vcs.to_uppercase())])
            } else {
                let kind = input["kind"].as_str().context("connection kind")?;
                let url = input["base_url"].as_str().unwrap_or_default().trim().trim_end_matches('/');
                if !url.is_empty() { validate_api(url)?; }
                let named = input["conn"].as_str().and_then(|n| connections::list(&p).into_iter().find(|c| c.name == n));
                let c = named.or_else(|| connections::for_kind(&p, kind, url)).context("enter the Jira URL to test the connection")?;
                let saved = connections::resolve(root, &c.kind, c.host());
                let email = format!("{}_EMAIL", c.kind.to_uppercase());
                (c, saved, [String::new(), email])
            };
            let user = if user.is_empty() { user_keys.iter().find_map(|k| env.get(k).filter(|v| !v.is_empty())).cloned().unwrap_or_default() } else { user.into() };
            let auth = if token.is_empty() { saved } else { Ok(Auth::Secret { key: String::new(), user, token: token.into() }) };
            Ok(serde_json::to_value(connections::test_one(&c, auth).await)?)
        }
        // Settings › Subscriptions › Delete: out of the pool, its token out of .env. A job that
        // holds it keeps its token; the next pick no longer sees it. The last one stays: runs
        // would have nothing to use.
        "credential-remove" => {
            let id = input["id"].as_str().context("credential id")?;
            let pool = config::load_credentials(root)?;
            ensure!(!(pool.len() == 1 && pool[0].id == id),
                "{id} is the last enabled credential: add another one before deleting it, or new jobs have nothing to run on");
            let env = config::secrets(root)?;
            let key = config::token_key(id, env.contains_key(&config::token_key(id, true)));
            ensure!(env.contains_key(&key) || pool.iter().any(|c| c.id == id), "no credential {id}");
            save_secret(root, &key, "")?;
            read(root)
        }
        "install" => install(root, input).await,
        "remove" => {
            let id = input["id"].as_str().context("package id")?;
            packages::validate_id(id)?;
            ensure!(
                id != "team" && id != "opus-light",
                "bundled packages cannot be removed"
            );
            let count: u64 = conn.query_row("SELECT COUNT(*) FROM issues WHERE state != 'DONE' AND json_extract(ctx, '$.package.id') = ?1", [id], |r| r.get(0))?;
            ensure!(
                count == 0,
                "package is used by active runs; finish those runs before removing it"
            );
            std::fs::remove_dir_all(root.join("packages").join(id))?;
            read(root)
        }
        // A skill Chat proposed (```dat-skill:<name>), saved to the team's skills/ folder on the user's click.
        "skill" => {
            let name = input["name"].as_str().context("skill name")?;
            let content = input["content"].as_str().context("skill content")?;
            ensure!(identifier(name), "skill names are letters, digits, - and _");
            ensure!(content.len() <= 64 * 1024, "SKILL.md is over 64 KiB");
            let front = content.trim_start().strip_prefix("---").and_then(|r| r.split_once("\n---")).map(|(f, _)| f);
            ensure!(front.is_some_and(|f| f.lines().any(|l| l.starts_with("description:"))),
                "SKILL.md needs frontmatter with a description");
            let dir = root.join("skills").join(name);
            ensure!(!dir.is_symlink(), "skills/{name} is a symlink");
            atomic_write(&dir.join("SKILL.md"), content.as_bytes(), false)?;
            Ok(json!({"path": format!("skills/{name}/SKILL.md")}))
        }
        "workers" => workers_read(root),
        // A paired worker the save removed hears `unpair` (decision 7), as with `dat worker rm`;
        // `unpaired` says how each went (`worker::cli::Unpair`).
        "workers-save" => {
            let (mut v, dropped) = workers_save_dropping(root, conn, input)?;
            let mut told = vec![];
            for (name, p) in &dropped {
                told.push(crate::worker::cli::tell_removed(root, name, p).await);
            }
            if !told.is_empty() {
                v["unpaired"] = serde_json::to_value(&told)?;
            }
            Ok(v)
        }
        _ => bail!("unknown settings action"),
    }
}

/// The personal overlay file holding only what `mine` changes from `team`; none when nothing does.
fn write_overlay(path: &Path, team: &serde_yaml::Value, mine: &serde_yaml::Value) -> Result<()> {
    match profile::diff(team, mine) {
        Some(overlay) => atomic_write(path, serde_yaml::to_string(&overlay)?.as_bytes(), false)?,
        None if path.exists() => std::fs::remove_file(path)?,
        None => {}
    }
    Ok(())
}

pub(crate) fn save_secret(root: &Path, key: &str, value: &str) -> Result<()> {
    ensure!(
        SECRET_KEYS.contains(&key)
            || chat_keys().any(|k| *k == key)
            || [config::CLAUDE_PREFIX, config::CODEX_PREFIX, "MCP_", REPO_PREFIX].iter().any(|p| key
                .strip_prefix(p)
                .is_some_and(|s| !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))),
        "unsupported secret key"
    );
    // Pastes often bring a trailing newline, or quotes from an `export X="..."` line.
    let value = value.trim();
    let value = ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(value)
        .trim();
    ensure!(
        !value
            .chars()
            .any(|c| c.is_control() || c == '\'' || c == '"')
            && value.trim() == value,
        "use a single-line token or email without quotes or surrounding spaces"
    );
    let path = root.join(".env");
    let old = if path.exists() {
        std::fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let mut lines: Vec<&str> = old
        .lines()
        .filter(|line| line.split_once('=').is_none_or(|(k, _)| k.trim() != key))
        .collect();
    let entry = format!("{key}={value}");
    if !value.is_empty() {
        lines.push(&entry);
    }
    atomic_write(&path, format!("{}\n", lines.join("\n")).as_bytes(), true)?;
    crate::connections::forget(root);
    let pool_path = root.join("config/credentials.yaml");
    if let (Some((id, _)), true) = (config::token_id(key), pool_path.exists()) {
        let mut pool = document(&pool_path)?;
        let entries = pool["credentials"]
            .as_sequence_mut()
            .context("invalid credential pool")?;
        let matches_key = |entry: &serde_yaml::Value| {
            entry["id"].as_str().is_some_and(|e| e == id)
        };
        if value.is_empty() {
            entries.retain(|entry| !matches_key(entry));
        } else if !entries.iter().any(matches_key) {
            entries.push(serde_yaml::to_value(json!({"id": id}))?);
        }
        atomic_write(&pool_path, serde_yaml::to_string(&pool)?.as_bytes(), false)?;
    }
    Ok(())
}

async fn install(root: &Path, input: Value) -> Result<Value> {
    let url = input["url"].as_str().context("Git URL")?;
    validate_api(url)?;
    let subdir = input["subdir"].as_str().unwrap_or("").trim_matches('/');
    ensure!(
        subdir.is_empty() || subdir.split('/').all(|s| identifier(s)),
        "package subdirectory must contain simple directory names"
    );
    let revision = input["revision"].as_str().unwrap_or("");
    let tmp = tempfile::tempdir()?;
    let checkout = tmp.path().join("source");
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.file.allow=never",
        "clone",
        "--no-checkout",
        "--depth",
        "1",
        "--single-branch",
    ]);
    if !revision.is_empty() {
        cmd.arg("--branch").arg(revision);
    }
    cmd.arg("--")
        .arg(url)
        .arg(&checkout)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .context("package download timed out")??;
    ensure!(
        output.status.success(),
        "could not download package; check the HTTPS Git URL, branch/tag, and Git credentials"
    );
    install_checkout(root, url, subdir, &checkout)
}

fn install_checkout(root: &Path, url: &str, subdir: &str, checkout: &Path) -> Result<Value> {
    let read_blob = |name: &str| -> Result<Option<Vec<u8>>> {
        let path = if subdir.is_empty() {
            name.to_string()
        } else {
            format!("{subdir}/{name}")
        };
        let tree = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["ls-tree", "HEAD", "--", &path])
            .output()?;
        ensure!(tree.status.success(), "could not inspect package");
        if tree.stdout.is_empty() {
            return Ok(None);
        }
        ensure!(
            tree.stdout.starts_with(b"100644 blob ") || tree.stdout.starts_with(b"100755 blob "),
            "package files must be regular files"
        );
        let size = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["cat-file", "-s", &format!("HEAD:{path}")])
            .output()?;
        let size: usize = String::from_utf8(size.stdout)?.trim().parse()?;
        ensure!(size <= 1024 * 1024, "package file larger than 1 MB");
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["show", &format!("HEAD:{path}")])
            .output()?;
        ensure!(
            output.status.success() && output.stdout.len() <= 1024 * 1024,
            "package file missing or larger than 1 MB"
        );
        Ok(Some(output.stdout))
    };
    let manifest =
        read_blob("package.json")?.context("no package.json in the selected directory")?;
    let package: packages::Package =
        serde_json::from_slice(&manifest).context("invalid workflow package manifest")?;
    ensure!(
        package.engine == packages::Engine::SingleAgent,
        "downloaded packages must use the single_agent engine"
    );
    packages::validate_id(&package.id)?;
    let dest = root.join("packages").join(&package.id);
    ensure!(
        !dest.exists(),
        "package already installed; publish a new ID for a different version"
    );
    std::fs::create_dir_all(root.join("packages"))?;
    let staging = tempfile::tempdir_in(root.join("packages"))?;
    let dir = staging.path().join("packages").join(&package.id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("package.json"), manifest)?;
    for file in ["_common.md", "triage.md", "work.md", "review.md"] {
        if let Some(bytes) = read_blob(file)? {
            std::fs::write(dir.join(file), bytes)?;
        }
    }
    let loaded = packages::load(staging.path(), &package.id)?;
    // Threat model #14: an install below the team's check floor is refused (no profile: no floor).
    if let Ok(p) = profile::load(root, &profile::active_name(root)) {
        loaded.keeps_floor(&p.checks_floor)?;
    }
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "HEAD"])
        .output()?;
    ensure!(
        commit.status.success(),
        "could not record installed revision"
    );
    std::fs::write(
        dir.join("source.json"),
        serde_json::to_vec_pretty(
            &json!({"url": url, "subdir": subdir, "commit": String::from_utf8(commit.stdout)?.trim()}),
        )?,
    )?;
    std::fs::rename(dir, dest)?;
    read(root)
}

/// Configuration changes are applied after in-flight steps have saved their results.
pub fn revision(root: &Path) -> Result<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let name = profile::active_name(root);
    for path in [
        "config/active_profile".into(),
        "config/agents.yaml".into(),
        "config/credentials.yaml".into(),
        ".env".into(),
        "profiles/default/profile.yaml".into(),
        format!("profiles/{name}/profile.yaml"),
        format!("profiles/{name}/repos.yaml"),
        format!("config/local/{name}/profile.yaml"),
        format!("config/local/{name}/repos.yaml"),
    ] {
        match std::fs::read(root.join(path)) {
            Ok(bytes) => bytes.hash(&mut hasher),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0u8.hash(&mut hasher),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(hasher.finish())
}

/// The `agent_shell` rows of `dat doctor` for one repo: a warning listing what agents can read
/// and a failure per `from` file that is missing or open to others.
fn agent_shell_rows(name: &str, stack: &profile::Stack) -> Vec<Value> {
    if !stack.agent_shell { return Vec::new(); }
    let label = format!("Agent shell ({name})");
    let mut rows = vec![json!({"name": label, "ok": true, "warn": true, "detail": format!(
        "agents can read: {}; put only dev values and scoped tokens there (or use `{{path, from}}`)",
        if stack.files.is_empty() { "no `files:`".to_string() } else { stack.patterns().join(", ") })})];
    for (path, from) in stack.mapped() {
        if let Err(e) = profile::check_from_file(&from) {
            rows.push(json!({"name": format!("Box file {path} ({name})"), "ok": false, "detail": format!(
                "{e:#}; fix: chmod 600 {}", from.display())}));
        }
    }
    rows
}

/// Can this repo's box ever be admitted under the worker's box memory budget?
fn box_memory_check(stack: &profile::Stack, budget: u64, profile: &str) -> Result<(bool, String)> {
    let memory = profile::parse_bytes(&stack.memory)?;
    let (need, have) = (crate::stack::gib(memory), crate::stack::gib(budget));
    Ok(if memory <= budget { (true, format!("{need} of a {have} budget")) } else {
        (false, format!("stack.memory {need} exceeds the box memory budget {have}; {}",
            crate::stack::BUDGET_FIX.replace("<profile>", profile)))
    })
}

/// The Workers section of `dat doctor` (spec §9): per worker, whether it is reachable, its
/// version, its health and which repositories can run there; each at most
/// `worker::cli::STATUS_TIMEOUT`, all at once.
pub async fn doctor_workers(root: &Path) -> Result<Vec<Value>> {
    let p = profile::load(root, &profile::active_name(root))?;
    if p.workers.is_empty() {
        return Ok(vec![]);
    }
    let all = crate::worker::status::status_all(root, &p, &[], crate::worker::cli::STATUS_TIMEOUT).await;
    Ok(all.iter().flat_map(crate::worker::status::doctor_rows).collect())
}

/// `tmux -V` output, or None when tmux is missing.
fn tmux_version() -> Option<String> {
    let o = std::process::Command::new("tmux").arg("-V").env_remove("TMUX").env_remove("TMUX_PANE")
        .stdin(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The doctor row for host terminals, from `tmux -V` output (None = not installed).
fn tmux_row(version: Option<&str>) -> Value {
    let Some(text) = version else {
        return json!({"name": "tmux", "ok": true, "warn": true,
            "detail": "install tmux for host terminals (desktop and phone) and attachable worker jobs"});
    };
    let shown = text.trim().trim_start_matches("tmux").trim();
    match dat_remote::server::term::tmux_version(text) {
        None => json!({"name": "tmux", "ok": true, "warn": true, "detail": "could not read the tmux version"}),
        Some(v) if v >= (2, 9) => json!({"name": "tmux", "ok": true, "detail": format!("tmux {shown}")}),
        Some(_) => json!({"name": "tmux", "ok": false,
            "detail": format!("tmux {shown} is too old for host terminals: upgrade to 2.9 or newer")}),
    }
}

/// Which MCP rows `doctor` shows for the active profile's mcp.yaml: none without servers
/// (config/agents.yaml is global, so a role with `mcp:` alone says nothing about this
/// profile), only the failing config row when it doesn't parse, all of them otherwise.
fn mcp_doctor_scope(cfg: Result<dat_core::mcp::GatewayConfig>) -> Option<Result<dat_core::mcp::GatewayConfig, String>> {
    match cfg {
        Err(e) => Some(Err(format!("{e:#}"))),
        Ok(c) if c.servers.is_empty() => None,
        Ok(c) => Some(Ok(c)),
    }
}

/// Local setup check for a fresh machine: what is missing and the command that fixes it.
/// Network logins (acli, bkt, gh, glab) are only checked for presence; `dat connections` calls them.
pub fn doctor(root: &Path) -> Result<Vec<Value>> {
    let ok = |name: &str, detail: String| json!({"name": name, "ok": true, "detail": detail});
    let fail = |name: &str, detail: String| json!({"name": name, "ok": false, "detail": detail});
    // Passes (ok) but is shown as a warning.
    let warn = |name: &str, detail: String| json!({"name": name, "ok": true, "warn": true, "detail": detail});
    let runs = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .status().is_ok_and(|s| s.success())
    };
    let mut out = Vec::new();
    out.push(if runs("git", &["--version"]) { ok("Git", "installed".into()) } else { fail("Git", "install git".into()) });
    out.push(tmux_row(tmux_version().as_deref()));
    let docker = runs("docker", &["info"]);
    out.push(if docker { ok("Docker", "running".into()) }
        else { fail("Docker", "install Docker and make sure your user can run `docker info`".into()) });
    if docker {
        // Every profile: agent jobs need isolated gateways (ensure_network), not only box repos.
        let version = std::process::Command::new("docker").args(["version", "--format", "{{.Server.Version}}"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        out.push(if crate::runner::docker_supported(&version) { ok("Docker version", version) }
            else { fail("Docker version", format!("Docker {} or newer is needed for isolated gateways (this daemon reports {version:?}); upgrade Docker", crate::runner::MIN_DOCKER)) });
        out.push(match crate::runner::agents_network_problem() {
            None => ok("Agent network", "isolated gateway (or created on the first job)".into()),
            Some(problem) => fail("Agent network", problem),
        });
    }
    let name = profile::active_name(root);
    let p = profile::load(root, &name)?;
    let box_repos: Vec<(&String, &profile::Repo)> = p.repos.iter().filter(|(_, r)| r.stack.is_some()).collect();
    let at = |p: &str| root.join(p).display().to_string();
    // A deb/rpm install has no Rust sources: the proxy image wraps the shipped dat-proxy.
    let proxy = if root.join("Cargo.toml").is_file() {
        format!("docker build -f {} -t dat/proxy {}", at("images/proxy/Dockerfile"), root.display())
    } else {
        format!("docker build -f {} -t dat/proxy {}", at("images/proxy/prebuilt.Dockerfile"), at("images/proxy"))
    };
    let mut images: BTreeSet<(String, String)> = [
        ("dat/agent-base".to_string(), format!("docker build -t dat/agent-base {}", at("images/agent-base"))),
        ("dat/proxy".into(), proxy),
    ].into();
    let mcp = mcp_doctor_scope(crate::mcp::load(root, &name));
    if matches!(mcp, Some(Ok(_))) {
        let mcp_image = if root.join("Cargo.toml").is_file() {
            format!("docker build -f {} -t dat/mcp {}", at("images/mcp/Dockerfile"), root.display())
        } else {
            format!("docker build -f {} -t dat/mcp {}", at("images/mcp/prebuilt.Dockerfile"), at("images/mcp"))
        };
        images.insert(("dat/mcp".into(), mcp_image));
    }
    for repo in p.repos.values().filter(|r| r.image != "dat/agent-base") {
        images.insert((repo.image.clone(), "build or pull it (repo `image:` in the profile)".into()));
    }
    if !box_repos.is_empty() {
        images.insert((crate::stack::BOX_IMAGE.into(), format!("docker build -t {} {}", crate::stack::BOX_IMAGE, at("images/box"))));
    }
    if crate::stack::needs_egress_image(box_repos.iter().map(|(_, r)| *r)) {
        images.insert((crate::stack::EGRESS_IMAGE.into(), format!("docker build -t {} {}", crate::stack::EGRESS_IMAGE, at("images/egress"))));
    }
    for (image, fix) in images {
        let label = format!("Image {image}");
        out.push(if !docker { fail(&label, "needs Docker".into()) }
            else if runs("docker", &["image", "inspect", &image]) { ok(&label, "present".into()) }
            else { fail(&label, fix) });
    }
    if !box_repos.is_empty() {
        let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        out.push(if runtimes.contains("sysbox-runc") { ok("Sysbox", "runtime registered".into()) }
            else { fail("Sysbox", crate::stack::SYSBOX_FIX.into()) });
        let worktrees = root.join("data/worktrees");
        out.push(match std::fs::create_dir_all(&worktrees).map_err(anyhow::Error::from).and_then(|_| crate::stack::mount_ok(&worktrees)) {
            Ok(true) => ok("Worktrees mount", "nosuid,nodev".into()),
            Ok(false) => fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &worktrees.display().to_string())),
            Err(e) => fail("Worktrees mount", format!("{}: {e:#}", worktrees.display())),
        });
        if docker {
            let taken = existing_box_subnets();
            for (name, r) in &box_repos {
                let prepare = r.stack.as_ref().and_then(|s| s.prepare.as_deref()).unwrap_or_default();
                for (a, b) in subnet_collisions(&prepare_subnets(prepare), &taken) {
                    out.push(warn(&format!("Box subnet ({name})"), format!(
                        "`prepare` creates {a}, which overlaps {b}; pick a different --subnet or the box's inner network can't route to it")));
                }
            }
        }
        let budget = crate::stack::limits(&p.boxes)?.budget;
        for (name, r) in &box_repos {
            let (fits, detail) = box_memory_check(r.stack.as_ref().unwrap(), budget, &p.name)?;
            out.push(if fits { ok(&format!("Box memory ({name})"), detail) } else { fail(&format!("Box memory ({name})"), detail) });
            out.extend(agent_shell_rows(name, r.stack.as_ref().unwrap()));
            for e in &r.stack.as_ref().unwrap().preload_images {
                let label = format!("Box image {} ({name})", e.image());
                out.push(if !docker { fail(&label, "needs Docker".into()) }
                    else if runs("docker", &["image", "inspect", e.image()]) { ok(&label, "present".into()) }
                    else { fail(&label, format!("build it on this worker: `dat stack images {name}`")) });
            }
        }
    }
    // A worker's identity comes from the host that sends it the run (spec §11a).
    // One row when every checkout has one; a row per repo only where it is missing.
    if !dat_core::git::worker_mode() {
        let (mut checked, mut missing) = (0, vec![]);
        for (name, r) in &p.repos {
            let Some(source) = r.source_path().filter(|s| s.join("HEAD").is_file() || s.join(".git").exists()) else { continue };
            checked += 1;
            if let Err(e) = crate::git::commit_identity(&source) {
                missing.push(fail(&format!("Commit identity ({name})"), format!("{e:#}")));
            }
        }
        if checked > 0 && missing.is_empty() {
            out.push(ok("Commit identity", format!("user.name and user.email set for all {checked} checkouts")));
        }
        out.extend(missing);
    }
    for (name, _) in p.repos.iter().filter(|(_, r)| r.stack.is_none() && r.commands.setup_host.is_some()) {
        out.push(warn(&format!("setup_host ({name})"),
            "setup_host runs on the host in the agent-edited worktree; prefer setup (runs in a container)".into()));
    }
    match mcp {
        None => {}
        Some(Err(e)) => out.push(fail("MCP config", e)),
        Some(Ok(mcp_cfg)) => {
            let agents = config::load_agents(root).unwrap_or_default();
            let problems = crate::mcp::validate(&mcp_cfg, &config::secrets(root)?);
            let roles = agents.values().filter_map(|a| crate::mcp::resolve_tools(&mcp_cfg, a).err().map(|e| e.to_string()));
            let all: Vec<String> = problems.into_iter().chain(roles).collect();
            out.push(if all.is_empty() { ok("MCP config", "ok".into()) } else { fail("MCP config", all.join("; ")) });
            for (s, sc) in &mcp_cfg.servers {
                if matches!(sc.auth, dat_core::mcp::Auth::Oauth(_)) {
                    let label = format!("MCP {s}");
                    out.push(if root.join(format!("data/mcp/oauth/{s}.json")).exists() { ok(&label, "logged in".into()) }
                        else { fail(&label, format!("run `dat mcp login {s}`")) });
                }
            }
        }
    }
    let creds = config::load_credentials(root)?;
    let usable = creds.iter().filter(|c| c.token(root).is_ok()).count();
    out.push(if usable > 0 { ok("Claude subscriptions", format!("{usable} of {} with a token", creds.len())) }
        else { fail("Claude subscriptions", "add one in the Subscriptions tab, or scripts/credentials-add.sh <name>".into()) });
    for c in crate::connections::list(&p) {
        use crate::connections::Auth;
        let Some(auth) = c.auth(root) else { continue };
        out.push(match auth {
            Ok(Auth::Secret { key, .. }) => ok(&c.name, format!("{key} in Settings → Connections")),
            Ok(Auth::CliToken { tool, .. } | Auth::Cli { tool }) => ok(&c.name, format!("uses the `{tool}` login; `dat connections` tests it")),
            Err(e) => fail(&c.name, format!("{e:#}")),
        });
    }
    let missing: Vec<&String> = p.repos.iter()
        .filter(|(_, r)| r.vcs == "local" && !r.source_path().is_some_and(|s| s.exists()))
        .map(|(n, _)| n).collect();
    if !missing.is_empty() {
        out.push(fail("Local repositories", format!("checkout missing for {}", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "))));
    }
    Ok(out)
}

/// `--subnet <cidr>` / `--subnet=<cidr>` values in a shell command line (a plain scan: no
/// quoting rules beyond stripping quotes).
pub(crate) fn prepare_subnets(prepare: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut words = prepare.split_whitespace();
    while let Some(w) = words.next() {
        let value = if w == "--subnet" { words.next() } else { w.strip_prefix("--subnet=") };
        if let Some(v) = value {
            found.push(v.trim_matches(|c| c == '"' || c == '\'' || c == ';').to_string());
        }
    }
    found
}

/// IPv4 `a.b.c.d/len` to first and last address. IPv6 and junk give None.
fn cidr_range(cidr: &str) -> Option<(u32, u32)> {
    let (ip, len) = cidr.split_once('/')?;
    let len: u32 = len.parse().ok().filter(|l| *l <= 32)?;
    let addr: std::net::Ipv4Addr = ip.parse().ok()?;
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    let start = u32::from(addr) & mask;
    Some((start, start | !mask))
}

pub(crate) fn cidr_overlap(a: &str, b: &str) -> bool {
    match (cidr_range(a), cidr_range(b)) {
        (Some((a0, a1)), Some((b0, b1))) => a0 <= b1 && b0 <= a1,
        _ => false,
    }
}

/// (prepared subnet, "network (cidr)") pairs that overlap.
pub(crate) fn subnet_collisions(prepared: &[String], existing: &[(String, String)]) -> Vec<(String, String)> {
    prepared.iter().flat_map(|p| existing.iter().filter(|(_, c)| cidr_overlap(p, c)).map(move |(n, c)| (p.clone(), format!("{n} ({c})")))).collect()
}

/// (network, subnet) for `dat-agents` and every `dat-box-*` network.
fn existing_box_subnets() -> Vec<(String, String)> {
    let docker = |args: &[&str]| std::process::Command::new("docker").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let names = docker(&["network", "ls", "--format", "{{.Name}}"]);
    let mut subnets = Vec::new();
    for n in names.lines().map(str::trim).filter(|n| *n == crate::runner::NETWORK || n.starts_with("dat-box-")) {
        let cidrs = docker(&["network", "inspect", "-f", "{{range .IPAM.Config}}{{.Subnet}} {{end}}", n]);
        subnets.extend(cidrs.split_whitespace().map(|c| (n.to_string(), c.to_string())));
    }
    subnets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tmux_row_covers_missing_old_and_current() {
        let row = |v| super::tmux_row(v);
        let missing = row(None);
        assert_eq!((missing["ok"].as_bool(), missing["warn"].as_bool()), (Some(true), Some(true)));
        assert!(missing["detail"].as_str().unwrap().contains("install tmux"));
        assert_eq!(row(Some("tmux 3.4"))["detail"], "tmux 3.4");
        assert_eq!(row(Some("tmux next-3.5"))["ok"], true);
        assert_eq!(row(Some("tmux 2.8"))["ok"], false);
        assert_eq!(row(Some("tmux 2.9a"))["ok"], true);
        assert_eq!(row(Some("garbage"))["warn"], true);
    }

    fn workers_bundle(local: &str) -> (tempfile::TempDir, Connection) {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), local, "{}\n");
        std::fs::write(tmp.path().join("config/active_profile"), "t").unwrap();
        let conn = crate::db::open(&tmp.path().join("data/state.db")).unwrap();
        (tmp, conn)
    }

    fn worker_row(name: &str, ssh: &str, root: &str) -> Value {
        json!({"name": name, "ssh": ssh, "root": root, "jobs": 3, "drain": false, "command": null})
    }

    #[test]
    fn a_worker_a_run_on_default_names_stays() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\nrun_on: desk\n");
        let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
        assert!(e.contains("worker desk is the run_on default in config/local/t/profile.yaml"), "{e}");
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n").unwrap();
        std::fs::write(tmp.path().join("profiles/t/repos.yaml"), "aym: {vcs: local}\n").unwrap();
        std::fs::write(tmp.path().join("config/local/t/repos.yaml"), "aym: {run_on: desk}\n").unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
        assert!(e.contains("config/local/t/repos.yaml: aym"), "{e}");
        // A new address is fine: only removal is refused.
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("desk", "mrc@10.0.0.9", "~/w")]})).unwrap();
    }

    #[test]
    fn splice_replaces_only_the_workers_block() {
        let b = "workers:\n  a:\n    root: /w\n";
        assert_eq!(splice_workers("", Some(b)), b);
        assert_eq!(splice_workers("# mine\n{}\n", Some(b)), format!("# mine\n{b}"));
        assert_eq!(splice_workers("boxes: {max: 1}", Some(b)), format!("boxes: {{max: 1}}\n{b}"));
        assert_eq!(splice_workers("workers: {x: {root: /x}}\nboxes: {max: 1}\n", Some(b)), format!("{b}boxes: {{max: 1}}\n"));
        assert_eq!(
            splice_workers("workers:\n  x:\n    root: /x\n\n  # about y\n  y: {root: /y}\n# about boxes\nboxes: {max: 1}\n", Some(b)),
            format!("{b}# about boxes\nboxes: {{max: 1}}\n")
        );
        assert_eq!(splice_workers("workers_old: 1\nworkers:\n  x: {root: /x}\n", None), "workers_old: 1\n");
        assert_eq!(splice_workers("# only workers\nworkers:\n  x: {root: /x}\n", None), "# only workers\n{}\n");
    }

    #[test]
    fn workers_save_keeps_the_rest_of_the_local_file() {
        let local = "# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n  old: {ssh: mrc@old.lan, root: ~/dat}\n# trailing note\nreview:\n  auto: true\n";
        let (tmp, conn) = workers_bundle(local);
        let path = tmp.path().join("config/local/t/profile.yaml");
        let repos = std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap();
        let default = std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap();
        let read = workers_read(tmp.path()).unwrap();
        assert_eq!(read["workers"][0]["name"], "old");
        assert_eq!(read["revision"], file_revision("t", &path).unwrap());
        let saved = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [
            {"name": "desk", "ssh": "mrc@desk.lan:2222", "root": "~/dat-worker", "jobs": 2, "drain": true, "command": null}]})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n"), "{text}");
        assert!(text.ends_with("# trailing note\nreview:\n  auto: true\n"), "{text}");
        assert!(!text.contains("old"), "{text}");
        let p = profile::load(tmp.path(), "t").unwrap();
        assert_eq!(p.workers["desk"], profile::Worker { ssh: Some("mrc@desk.lan:2222".into()), root: "~/dat-worker".into(), jobs: 2, drain: true, command: None, paired: None });
        assert_eq!(p.boxes.max, 1);
        assert!(p.review.auto);
        assert_eq!(saved["revision"], file_revision("t", &path).unwrap());
        // Only the local layer is written.
        assert_eq!(std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap(), repos);
        assert_eq!(std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap(), default);
        assert!(!tmp.path().join("profiles/t/profile.yaml").exists());
    }

    #[test]
    fn a_paired_row_round_trips_and_takes_no_ssh() {
        let (tmp, conn) = workers_bundle("workers:\n  old: {ssh: mrc@old.lan, root: ~/dat}\n");
        let read = workers_read(tmp.path()).unwrap();
        let k = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        let row = |extra: Value| {
            let mut r = json!({"name": "desk", "root": "/home/o/dat-worker", "jobs": 2, "drain": false, "paired": {"key": k, "direct": "192.168.1.20:7790"}});
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            r
        };
        let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [row(json!({"ssh": "mrc@desk"}))]})).unwrap_err());
        assert!(e.contains("take no `ssh` or `command`"), "{e}");
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [row(json!({}))]})).unwrap();
        let back = workers_read(tmp.path()).unwrap();
        assert_eq!(back["workers"][0]["paired"], json!({"key": k, "direct": "192.168.1.20:7790"}));
        let p = profile::load(tmp.path(), "t").unwrap();
        assert_eq!(p.workers["desk"].paired.as_ref().unwrap().direct.as_deref(), Some("192.168.1.20:7790"));
    }

    #[test]
    fn a_file_changed_since_the_form_loaded_is_not_overwritten() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
        let read = workers_read(tmp.path()).unwrap();
        let path = tmp.path().join("config/local/t/profile.yaml");
        std::fs::write(&path, "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, jobs: 1}\n").unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap_err().to_string();
        assert_eq!(e, "config/local/t/profile.yaml changed outside the app — reload");
        assert!(std::fs::read_to_string(&path).unwrap().contains("jobs: 1"));
    }

    #[test]
    fn a_file_created_or_deleted_since_the_form_loaded_is_not_overwritten() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
        let path = tmp.path().join("config/local/t/profile.yaml");
        let stale = "config/local/t/profile.yaml changed outside the app — reload";
        let read = workers_read(tmp.path()).unwrap();
        std::fs::remove_file(&path).unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap_err().to_string();
        assert_eq!(e, stale);
        assert!(!path.exists());
        let read = workers_read(tmp.path()).unwrap();
        assert_eq!((read["revision"].as_str(), read["exists"].as_bool()), (Some(workers_revision("t", None).as_str()), Some(false)));
        std::fs::write(&path, "boxes: {max: 1}\n").unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": workers_revision("t", None), "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]}))
            .unwrap_err().to_string();
        assert_eq!(e, stale);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "boxes: {max: 1}\n");
        // A missing file is created on save, with only the workers block.
        std::fs::remove_file(&path).unwrap();
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": workers_revision("t", None), "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]})).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "workers:\n  desk:\n    ssh: mrc@desk.lan\n    root: ~/w\n    jobs: 3\n");
    }

    #[tokio::test]
    async fn workers_save_validates_and_keeps_workers_with_runs() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
        let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
        let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("x", "nohost", "~/w")]})).unwrap_err());
        assert!(e.contains("worker x") && e.contains("user@host"), "{e}");
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("x", "a@b", "~/w"), worker_row("x", "a@c", "~/v")]})).unwrap_err().to_string();
        assert!(e.contains("two workers are named x"), "{e}");
        assert!(workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [], "extra": 1})).is_err(), "unknown fields are refused");
        conn.execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('K-1', 'IMPLEMENTING', 0, 0, '{\"worker\":\"desk\"}')", []).unwrap();
        for workers in [json!([]), json!([worker_row("desk", "mrc@desk.lan", "~/other")])] {
            let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": workers})).unwrap_err().to_string();
            assert!(e.contains("worker desk has 1 unfinished run"), "{e}");
        }
        // A new address and drain are fine with runs there.
        let mut row = worker_row("desk", "mrc@10.0.0.9", "~/w");
        row["drain"] = json!(true);
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [row]})).unwrap();
        let w = &profile::load(tmp.path(), "t").unwrap().workers["desk"];
        assert!(w.drain && w.ssh.as_deref() == Some("mrc@10.0.0.9"));
        // A finished review whose checkout on the worker isn't removed yet keeps it too.
        conn.execute("UPDATE issues SET state = 'DONE' WHERE key = 'K-1'", []).unwrap();
        conn.execute("INSERT INTO cleanup (key, gen, host, root, created_at) VALUES ('R-1', 1, 'desk', '~/w', 0)", []).unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
        assert!(e.contains("worker desk has 1 pending cleanup"), "{e}");
        assert!(e.contains("dat worker rm desk --drop-cleanup"), "the way out is named: {e}");
        // A worker gone for good: removing it drops its cleanups, on request only, and says so.
        conn.execute("INSERT INTO cleanup (key, gen, host, root, created_at) VALUES ('R-2', 1, 'lab', '~/w', 0)", []).unwrap();
        // A checkout on lab whose op ran on desk: only the op is gone with desk.
        conn.execute("INSERT INTO cleanup (key, gen, host, root, op, op_worker, created_at) VALUES ('R-3', 1, 'lab', '~/w', 'op9', 'desk', 0)", []).unwrap();
        let e = crate::worker::cli::rm(tmp.path(), &conn, "desk", false).await.unwrap_err().to_string();
        assert!(e.contains("--drop-cleanup"), "{e}");
        crate::worker::cli::rm(tmp.path(), &conn, "desk", true).await.unwrap();
        assert!(!profile::load(tmp.path(), "t").unwrap().workers.contains_key("desk"));
        let left: Vec<(String, String, Option<String>, Option<String>)> = conn.prepare("SELECT key, host, op, op_worker FROM cleanup ORDER BY key").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(left, [("R-2".into(), "lab".into(), None, None), ("R-3".into(), "lab".into(), None, None)],
            "only desk's checkouts go; another machine's checkout stays, without desk's op");
        let ev: String = conn.query_row("SELECT json FROM events WHERE kind = 'cleanup_dropped'", [], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&ev).unwrap(), json!({"worker": "desk", "count": 1, "ops_forgotten": 1}));
    }

    #[test]
    fn workers_save_is_bound_to_the_profile_it_loaded() {
        let (tmp, conn) = workers_bundle("{}\n");
        let t_path = tmp.path().join("config/local/t/profile.yaml");
        let u_path = tmp.path().join("config/local/u/profile.yaml");
        std::fs::remove_file(&t_path).unwrap();
        let read = workers_read(tmp.path()).unwrap();
        assert_eq!(read["profile"], "t");
        // Missing or identical files of two profiles still have different revisions.
        assert_ne!(workers_revision("t", None), workers_revision("u", None));
        assert_ne!(workers_revision("t", Some(b"{}\n")), workers_revision("u", Some(b"{}\n")));
        assert_ne!(workers_revision("t", None), workers_revision("t", Some(b"")));
        std::fs::write(tmp.path().join("config/active_profile"), "u").unwrap();
        let stale = "config/local/u/profile.yaml changed outside the app — reload";
        let row = [worker_row("desk", "mrc@desk.lan", "~/w")];
        for profile in ["t", "u"] {
            let e = workers_save(tmp.path(), &conn, json!({"profile": profile, "revision": read["revision"], "workers": row})).unwrap_err();
            assert_eq!(e.to_string(), stale);
        }
        let e = workers_save(tmp.path(), &conn, json!({"revision": read["revision"], "workers": row})).unwrap_err();
        assert_eq!(e.to_string(), "invalid workers JSON at $.profile");
        assert!(!u_path.exists() && !t_path.exists());
        let read = workers_read(tmp.path()).unwrap();
        assert_eq!(read["profile"], "u");
        workers_save(tmp.path(), &conn, json!({"profile": "u", "revision": read["revision"], "workers": row})).unwrap();
        assert!(u_path.exists() && !t_path.exists());
    }

    #[test]
    fn bad_workers_json_names_the_place_not_the_value() {
        let (tmp, conn) = workers_bundle("{}\n");
        let rev = workers_read(tmp.path()).unwrap()["revision"].clone();
        let mut row = worker_row("desk", "mrc@desk.lan", "~/w");
        let cases = [
            (json!({"profile": "t", "revision": rev, "workers": [{"jobs": "sk-SECRET"}]}), "$.workers[0]"),
            (json!({"profile": "t", "revision": rev, "workers": "sk-SECRET"}), "$.workers"),
            (json!({"profile": "t", "revision": rev, "workers": [], "sk-SECRET": 1}), "$"),
            (json!({"profile": "t", "revision": rev, "workers": [], "extra": "sk-SECRET"}), "$: unknown field"),
            (json!({"profile": "t", "revision": rev, "workers": [{"name": "desk", "root": "/w", "jobs": 1, "sk-SECRET": 1}]}), "$.workers[0]: unknown field"),
            (json!(["sk-SECRET"]), "$"),
        ];
        for (input, at) in cases {
            let e = format!("{:#}", workers_save(tmp.path(), &conn, input).unwrap_err());
            assert!(e.starts_with(&format!("invalid workers JSON at {at}")) && !e.contains("SECRET"), "{e}");
        }
        for (field, bad, at) in [("jobs", json!("sk-SECRET"), "jobs"), ("command", json!(["dat", 1, "sk-SECRET"]), "command"), ("ssh", json!(["sk-SECRET"]), "ssh")] {
            row[field] = bad;
            let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev, "workers": [row.clone()]})).unwrap_err());
            assert_eq!(e, format!("invalid workers JSON at $.workers[0].{at}"));
            row = worker_row("desk", "mrc@desk.lan", "~/w");
        }
    }

    #[test]
    fn a_crlf_file_stays_crlf() {
        let (tmp, conn) = workers_bundle("boxes:\r\n  max: 1\r\nworkers:\r\n  old: {ssh: mrc@old.lan, root: /w}\r\nreview:\r\n  auto: true\r\n");
        let read = workers_read(tmp.path()).unwrap();
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]})).unwrap();
        let text = std::fs::read_to_string(tmp.path().join("config/local/t/profile.yaml")).unwrap();
        assert!(!text.replace("\r\n", "").contains('\n'), "{text:?}");
        assert!(text.starts_with("boxes:\r\n  max: 1\r\nworkers:\r\n  desk:\r\n") && text.ends_with("review:\r\n  auto: true\r\n"), "{text:?}");
        let p = profile::load(tmp.path(), "t").unwrap();
        assert!(p.review.auto && p.boxes.max == 1 && p.workers.contains_key("desk"));
        assert_eq!(splice_workers("a: 1\r\n", None), "a: 1\r\n");
        assert_eq!(splice_workers("# c\r\nworkers: {}\r\n", None), "# c\r\n{}\r\n");
    }

    #[test]
    fn removing_the_last_worker_never_leaves_a_null_overlay() {
        // A null overlay replaces the whole profile: `profile::load` then fails.
        let (tmp, conn) = workers_bundle("---\n");
        assert!(profile::load(tmp.path(), "t").is_err());
        for local in ["---\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n", "%YAML 1.1\n---\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n"] {
            let path = tmp.path().join("config/local/t/profile.yaml");
            std::fs::write(&path, local).unwrap();
            let read = workers_read(tmp.path()).unwrap();
            workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("{}\n"), "{text:?}");
            let p = profile::load(tmp.path(), "t").unwrap();
            assert!(p.workers.is_empty() && p.tracker.kind == "local");
        }
    }

    #[test]
    fn layouts_the_splice_cannot_handle_are_refused_untouched() {
        let unsafe_edit = "can't change `workers:` in this file safely";
        let w = "{ssh: mrc@desk.lan, root: ~/w}";
        for (local, refused_by_verify) in [
            // Flow style whose closing brace sits at column 0.
            (format!("workers: {{\n  desk: {w}\n}}\nboxes: {{max: 1}}\n"), true),
            // An anchor on the block, used elsewhere.
            (format!("workers: &w\n  desk: {w}\nreview: {{auto: true}}\nextra: *w\n"), true),
            // A multi-line quoted string with a line that looks like a `workers:` key.
            ("note: \"one\nworkers: two\n  three\"\nboxes: {max: 1}\n".to_string(), true),
            // Several documents.
            (format!("workers:\n  desk: {w}\n---\nboxes: {{max: 1}}\n"), false),
        ] {
            let (tmp, conn) = workers_bundle(&local);
            let path = tmp.path().join("config/local/t/profile.yaml");
            let rev = file_revision("t", &path).unwrap();
            if refused_by_verify {
                // The file reads: only the parse-after check stops the save.
                assert_eq!(workers_read(tmp.path()).unwrap()["revision"], rev, "{local}");
            }
            let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev,
                "workers": [worker_row("lab", "mrc@lab.lan", "/srv/dat")]})).unwrap_err());
            assert_eq!(e.contains(unsafe_edit), refused_by_verify, "{local}: {e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), local);
        }
    }

    #[test]
    fn digest_is_fnv1a() {
        assert_eq!(crate::worker::digest(b""), "cbf29ce484222325");
        assert_eq!(crate::worker::digest(b"a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn subnets_are_scanned_out_of_prepare_and_overlap_is_cidr_aware() {
        let p = prepare_subnets("docker network create --subnet 10.20.0.0/16 a && docker network create --subnet=\"172.30.1.0/24\" b; x --subnet");
        assert_eq!(p, ["10.20.0.0/16", "172.30.1.0/24"]);
        assert!(cidr_overlap("10.20.0.0/16", "10.20.5.0/24") && cidr_overlap("10.20.5.0/24", "10.20.0.0/16"));
        assert!(cidr_overlap("10.0.0.0/8", "10.255.255.255/32") && cidr_overlap("0.0.0.0/0", "192.168.1.0/24"));
        assert!(!cidr_overlap("10.20.0.0/16", "10.21.0.0/16") && !cidr_overlap("172.30.1.0/24", "172.30.2.0/24"));
        assert!(!cidr_overlap("fd00::/8", "fd00::/8") && !cidr_overlap("bogus", "10.0.0.0/8") && !cidr_overlap("10.0.0.0/33", "10.0.0.0/8"));
        let hit = subnet_collisions(&["172.30.1.0/24".into()], &[("dat-agents".into(), "172.30.0.0/16".into()), ("dat-box-K".into(), "10.9.0.0/24".into())]);
        assert_eq!(hit, [("172.30.1.0/24".to_string(), "dat-agents (172.30.0.0/16)".to_string())]);
    }

    #[test]
    fn box_memory_must_fit_the_budget() {
        let repo: profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, memory: 10g}").unwrap();
        let stack = repo.stack.unwrap();
        assert!(box_memory_check(&stack, 16 << 30, "e2e").unwrap().0);
        let (fits, detail) = box_memory_check(&stack, 8 << 30, "e2e").unwrap();
        assert!(!fits);
        assert!(detail.contains("config/local/e2e/profile.yaml") && detail.contains("lower stack.memory"), "{detail}");
    }

    #[test]
    fn agent_shell_warns_what_agents_can_read_and_checks_from_files() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let from = d.path().join("box.env.local");
        std::fs::write(&from, "X=1\n").unwrap();
        let stack = |yaml: &str| serde_yaml::from_str::<profile::Repo>(yaml).unwrap().stack.unwrap();
        let yaml = format!("vcs: local\nstack: {{compose: c.yml, service: app, agent_shell: true, files: [{{path: .env.local, from: {}}}, \"a/*.neon\"]}}", from.display());
        let s = stack(&yaml);
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rows = agent_shell_rows("aym", &s);
        let w = rows.iter().find(|r| r["warn"] == true).expect("warn row");
        assert_eq!(w["name"], "Agent shell (aym)");
        let detail = w["detail"].as_str().unwrap();
        assert!(detail.contains("agents can read") && detail.contains(".env.local") && detail.contains("a/*.neon"), "{detail}");
        let f = rows.iter().find(|r| r["ok"] == false).expect("FIX row");
        assert!(f["detail"].as_str().unwrap().contains("mode 0600 or 0400"), "{f}");
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(agent_shell_rows("aym", &s).iter().all(|r| r["ok"] == true));
        let off = stack("vcs: local\nstack: {compose: c.yml, service: app, files: [.env.local]}");
        assert!(agent_shell_rows("aym", &off).is_empty());
    }

    #[test]
    fn doctor_mcp_rows_follow_the_profile_mcp_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("profiles/p")).unwrap();
        // no mcp.yaml (or no servers): no rows, whatever agents.yaml says
        assert!(mcp_doctor_scope(crate::mcp::load(root, "p")).is_none());
        std::fs::write(root.join("profiles/p/mcp.yaml"), "servers: {}\n").unwrap();
        assert!(mcp_doctor_scope(crate::mcp::load(root, "p")).is_none());
        std::fs::write(root.join("profiles/p/mcp.yaml"), "servers: [oops\n").unwrap();
        assert!(matches!(mcp_doctor_scope(crate::mcp::load(root, "p")), Some(Err(_))));
        std::fs::write(root.join("profiles/p/mcp.yaml"), "servers:\n  loki: {url: http://x, tools: {q: {}}}\n").unwrap();
        assert!(matches!(mcp_doctor_scope(crate::mcp::load(root, "p")), Some(Ok(c)) if c.servers.contains_key("loki")));
    }

    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("profiles/default")).unwrap();
        std::fs::create_dir(tmp.path().join("packages")).unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::copy(
            root.join("profiles/default/profile.yaml"),
            tmp.path().join("profiles/default/profile.yaml"),
        )
        .unwrap();
        tmp
    }

    /// Settings › Workspace shows each repo's member overrides and the team profile's source.
    #[test]
    fn read_lists_repo_overrides_and_the_profile_source() {
        let tmp = fixture();
        std::fs::write(tmp.path().join("profiles/default/repos.yaml"), "r:\n  vcs: local\n  source: src\n  base: main\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("config/local/default")).unwrap();
        std::fs::write(tmp.path().join("config/local/default/repos.yaml"), "r:\n  run_on: local\n  base: main\n").unwrap();
        let v = read(tmp.path()).unwrap();
        assert_eq!(v["repo_info"]["r"]["overrides"], json!(["run_on"]), "base is the team's value, so not an override");
        assert_eq!(v["repo_info"]["r"]["run_on"], "local");
        assert!(v["profile_source"]["dir"].as_str().unwrap().ends_with("profiles/default"));
        assert_eq!((v["member"].clone(), v["forbid"].clone()), (Value::Null, json!([])));
    }

    #[test]
    fn secrets_are_private_not_echoed_and_cannot_inject_other_keys() {
        let tmp = fixture();
        atomic_write(
            &tmp.path().join(".env"),
            b"# preserved\nOTHER=keep\nGITHUB_TOKEN=old\nGITHUB_TOKEN=duplicate\n",
            false,
        )
        .unwrap();
        let before = revision(tmp.path()).unwrap();
        save_secret(tmp.path(), "GITHUB_TOKEN", "example-private-token").unwrap();
        let text = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
        assert!(text.contains("# preserved\nOTHER=keep\n"));
        assert_eq!(text.matches("GITHUB_TOKEN=").count(), 1);
        let exposed = read(tmp.path()).unwrap().to_string();
        assert!(!exposed.contains("example-private-token"));
        assert!(exposed.contains("configured"));
        assert_ne!(before, revision(tmp.path()).unwrap());
        assert!(save_secret(tmp.path(), "GITHUB_TOKEN", "x\nOTHER=injected").is_err());
        assert!(save_secret(tmp.path(), "PATH", "x").is_err());
        assert_eq!(
            text,
            std::fs::read_to_string(tmp.path().join(".env")).unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(tmp.path().join(".env"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        save_secret(tmp.path(), "GITHUB_TOKEN", " \"pasted=tok\"\n").unwrap();
        assert_eq!(config::secrets(tmp.path()).unwrap()["GITHUB_TOKEN"], "pasted=tok");
        save_secret(tmp.path(), "GITHUB_TOKEN", "").unwrap();
        assert!(!config::secrets(tmp.path())
            .unwrap()
            .contains_key("GITHUB_TOKEN"));
    }

    #[tokio::test]
    async fn settings_preserve_repo_commands_and_reject_bad_saves_before_writing() {
        let tmp = fixture();
        let path = tmp.path().join("profiles/default/repos.yaml");
        std::fs::write(&path, "calc:\n  vcs: github\n  workspace: org\n  source: /tmp/calc\n  base: main\n  commands:\n    test: npm test\n").unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let mut data = read(tmp.path()).unwrap();
        let payload = |data: &Value| json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"], "repos": data["repos"]});
        data["app_packages"] = json!([]);
        apply(tmp.path(), &conn, "save", payload(&data))
            .await
            .unwrap();
        assert_eq!(
            profile::load(tmp.path(), "default").unwrap().repos["calc"]
                .commands
                .test
                .as_deref(),
            Some("npm test")
        );
        assert!(
            !profile::load(tmp.path(), "default")
                .unwrap()
                .features()
                .coding
        );
        let before = std::fs::read_to_string(&path).unwrap();
        data["repos"][0]["project"] = "../unsafe".into();
        assert!(apply(tmp.path(), &conn, "save", payload(&data))
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        // The team profile is untouched; the change lives in the personal overlay.
        assert!(document(&tmp.path().join("profiles/default/profile.yaml")).unwrap().get("app_packages").is_none());
        let profile_path = tmp.path().join("config/local/default/profile.yaml");
        assert!(document(&profile_path).unwrap()["app_packages"]
            .as_sequence()
            .unwrap()
            .is_empty());
    }

    /// `apply(action)` on its own thread, started while the test holds `settings_lock`.
    fn apply_on_a_thread(root: &Path, action: &'static str, input: Value) -> std::thread::JoinHandle<Result<Value>> {
        let root = root.to_path_buf();
        std::thread::spawn(move || {
            let conn = crate::db::open(&root.join("state.db")).unwrap();
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(apply(&root, &conn, action, input))
        })
    }

    #[test]
    fn reset_waits_for_the_lock_and_keeps_the_workers() {
        let tmp = fixture();
        let local = tmp.path().join("config/local/default");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("profile.yaml"), "review: {auto: true}\n# mine\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, jobs: 2}\n").unwrap();
        std::fs::write(local.join("repos.yaml"), "calc: {vcs: local, source: /tmp/calc}\n").unwrap();
        assert_eq!(read(tmp.path()).unwrap()["overrides"], true);
        let lock = settings_lock(tmp.path()).unwrap();
        let reset = apply_on_a_thread(tmp.path(), "reset", json!({}));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!reset.is_finished() && local.join("repos.yaml").exists(), "reset waits for settings_lock");
        drop(lock);
        let after = reset.join().unwrap().unwrap();
        assert!(!local.join("repos.yaml").exists());
        let p = profile::load(tmp.path(), "default").unwrap();
        assert!(!p.review.auto, "the overrides are gone");
        assert_eq!(p.workers["desk"].jobs, 2, "the workers stay");
        let text = std::fs::read_to_string(local.join("profile.yaml")).unwrap();
        assert!(text.starts_with("workers:") && !text.contains("review"), "{text}");
        assert_eq!(after["overrides"], false, "a workers-only local file overrides nothing");
        // Without workers, the local layer goes entirely.
        std::fs::write(local.join("profile.yaml"), "review: {auto: true}\n").unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(apply(tmp.path(), &conn, "reset", json!({}))).unwrap();
        assert!(!local.exists());
    }

    #[test]
    fn reset_keeps_remote_access() {
        let tmp = fixture();
        let local = tmp.path().join("config/local/default");
        std::fs::create_dir_all(&local).unwrap();
        let secret = "s".repeat(43);
        std::fs::write(local.join("profile.yaml"), format!("review: {{auto: true}}\nworkers:\n  desk: {{ssh: mrc@desk.lan, root: ~/w, jobs: 2}}\nremote:\n  listen: [\"127.0.0.1:7777\"]\n  relay: {{url: \"wss://relay.example\", secret: {secret}}}\n")).unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let after = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(apply(tmp.path(), &conn, "reset", json!({}))).unwrap();
        let text = std::fs::read_to_string(local.join("profile.yaml")).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(doc["workers"]["desk"]["jobs"], 2);
        assert_eq!(doc["remote"]["relay"]["secret"], secret.as_str());
        assert_eq!(doc["remote"]["listen"][0], "127.0.0.1:7777");
        assert!(!text.contains("review"), "{text}");
        assert_eq!(after["overrides"], false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(local.join("profile.yaml")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_settings_save_reads_the_file_under_the_lock() {
        let tmp = fixture();
        let local = tmp.path().join("config/local/default");
        let data = read(tmp.path()).unwrap();
        let payload = json!({"profile": data["profile"], "app_packages": [], "tracker": data["tracker"], "review_auto": true, "repos": data["repos"]});
        let lock = settings_lock(tmp.path()).unwrap();
        let save = apply_on_a_thread(tmp.path(), "save", payload);
        std::thread::sleep(std::time::Duration::from_millis(300));
        // A `dat worker add` holding the lock meanwhile.
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("profile.yaml"), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n").unwrap();
        drop(lock);
        save.join().unwrap().unwrap();
        let p = profile::load(tmp.path(), "default").unwrap();
        assert!(p.review.auto, "the save landed");
        assert!(p.workers.contains_key("desk"), "and kept the worker added before it took the lock");
    }

    #[tokio::test]
    async fn provider_and_project_are_sufficient_for_new_repositories() {
        let tmp = fixture();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let data = read(tmp.path()).unwrap();
        let mut input = json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"],
            "repos": [{"vcs": "github", "project": "team-a/calc"}, {"vcs": "gitlab", "project": "team-b/calc", "api_url": "https://gitlab.example.com/api/v4"}]});
        apply(tmp.path(), &conn, "save", input.clone()).await.unwrap();
        let profile = profile::load(tmp.path(), "default").unwrap();
        assert_eq!(profile.repos.len(), 2);
        for repo in profile.repos.values() {
            assert!(repo.base.is_empty());
            assert!(repo.source_path().unwrap().starts_with(tmp.path().join("data/repos")));
        }
        assert!(profile.repos.contains_key("calc"));
        let gitlab = &profile.repos["gitlab-team-b-calc"];
        assert_eq!(gitlab.api_url, "https://gitlab.example.com/api/v4");
        assert!(gitlab.source_path().unwrap().starts_with(tmp.path().join("data/repos/gitlab/gitlab-example-com-443")));
        // Machine-specific checkout paths never land in the shared profile.
        assert!(!tmp.path().join("profiles/default/repos.yaml").exists());
        let saved = std::fs::read_to_string(tmp.path().join("config/local/default/repos.yaml")).unwrap();
        assert!(!saved.contains("source"), "{saved}");
        input["repos"][1] = input["repos"][0].clone();
        assert!(apply(tmp.path(), &conn, "save", input).await.is_err());
        assert_eq!(profile::load(tmp.path(), "default").unwrap().repos.len(), 2);
        std::fs::remove_dir_all(tmp.path().join("config/local")).unwrap();
        // A teammate's checkout path that doesn't exist here falls back to a managed clone.
        std::fs::write(tmp.path().join("profiles/default/repos.yaml"),
            "calc:\n  vcs: github\n  project: team-a/calc\n  source: ~/not-on-this-machine/calc\n").unwrap();
        let repo = &profile::load(tmp.path(), "default").unwrap().repos["calc"];
        assert_eq!(repo.source_path().unwrap(), tmp.path().join("data/repos/github/team-a/calc.git"));
        std::fs::write(tmp.path().join("profiles/default/repos.yaml"),
            "calc:\n  vcs: local\n  source: sandbox/calc\n").unwrap();
        let repo = &profile::load(tmp.path(), "default").unwrap().repos["calc"];
        assert_eq!(repo.source_path().unwrap(), tmp.path().join("sandbox/calc"));
    }

    #[tokio::test]
    async fn gitlab_repository_urls_set_the_instance_and_project() {
        let tmp = fixture();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let data = read(tmp.path()).unwrap();
        let mut input = json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"],
            "repos": [{"vcs": "gitlab", "project": "https://gitlab.r2b2.cz/r2b2/ui"},
                {"vcs": "gitlab", "project": " https://gitlab.r2b2.cz/group/subgroup/other.git/ "}]});
        apply(tmp.path(), &conn, "save", input.clone()).await.unwrap();
        let p = profile::load(tmp.path(), "default").unwrap();
        assert_eq!(p.repos["ui"].project, "r2b2/ui");
        assert_eq!(p.repos["ui"].api_url, "https://gitlab.r2b2.cz/api/v4");
        assert_eq!(p.repos["other"].project, "group/subgroup/other");
        for bad in ["http://gitlab.r2b2.cz/r2b2/ui", "https://user:secret@gitlab.r2b2.cz/r2b2/ui", "https://gitlab.r2b2.cz/r2b2/ui?token=secret", "https://gitlab.r2b2.cz/r2b2/ui/-/tree/main", "https://gitlab.r2b2.cz/r2b2/../ui"] {
            input["repos"][0]["project"] = bad.into();
            assert!(apply(tmp.path(), &conn, "save", input.clone()).await.is_err(), "{bad}");
        }
        input["repos"][0]["project"] = "https://gitlab.r2b2.cz/r2b2/ui".into();
        input["repos"][0]["api_url"] = "https://gitlab.com/api/v4".into();
        assert!(apply(tmp.path(), &conn, "save", input).await.is_err());
        assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["ui"].api_url, "https://gitlab.r2b2.cz/api/v4");
    }

    #[tokio::test]
    async fn changing_gitlab_host_replaces_the_previous_checkout() {
        let tmp = fixture();
        let checkout = tmp.path().join("old-checkout");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::write(tmp.path().join("profiles/default/repos.yaml"), format!(
            "calc:\n  vcs: gitlab\n  project: team/calc\n  api_url: https://old.example.com/api/v4\n  source: {}\n  base: main\n", checkout.display())).unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let mut data = read(tmp.path()).unwrap();
        data["repos"][0]["api_url"] = "https://new.example.com/api/v4".into();
        let payload = |d: &Value| json!({"profile": d["profile"], "app_packages": d["app_packages"], "tracker": d["tracker"], "review_auto": d["review_auto"], "repos": d["repos"]});
        apply(tmp.path(), &conn, "save", payload(&data)).await.unwrap();
        let p = profile::load(tmp.path(), "default").unwrap();
        assert_eq!(p.repos["calc"].source_path().unwrap(), tmp.path().join("data/repos/gitlab/new-example-com-443/team/calc.git"));
        assert!(p.repos["calc"].base.is_empty());
        assert!(checkout.join(".git").exists());
        let mut invalid = read(tmp.path()).unwrap();
        invalid["repos"][0]["api_url"] = "https://user:secret@gitlab.example.com/api/v4".into();
        assert!(apply(tmp.path(), &conn, "save", payload(&invalid)).await.is_err());
        assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["calc"].api_url, "https://new.example.com/api/v4");
    }

    #[tokio::test]
    async fn chat_overlay_keeps_the_old_file_when_the_profile_breaks() {
        let tmp = fixture();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let path = profile::overlay_dir(tmp.path(), "default").join("repos.yaml");
        let ok = "calc:\n  vcs: github\n  workspace: me\n  base: main\n";
        apply(tmp.path(), &conn, "overlay", json!({"file": "repos.yaml", "content": ok})).await.unwrap();
        assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["calc"].workspace, "me");
        let bad = "calc: [1, 2]\n";
        assert!(apply(tmp.path(), &conn, "overlay", json!({"file": "repos.yaml", "content": bad})).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ok);
        assert!(apply(tmp.path(), &conn, "overlay", json!({"file": "../../.env", "content": "X=1"})).await.is_err());
    }

    #[tokio::test]
    async fn chat_skill_lands_in_the_skills_folder() {
        let tmp = fixture();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let md = "---\nname: deploy\ndescription: How we deploy\n---\nSteps.\n";
        apply(tmp.path(), &conn, "skill", json!({"name": "deploy", "content": md})).await.unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path().join("skills/deploy/SKILL.md")).unwrap(), md);
        for (name, content) in [("../x", md), ("x", "no frontmatter"), ("x", "---\nname: x\n---\n")] {
            assert!(apply(tmp.path(), &conn, "skill", json!({"name": name, "content": content})).await.is_err(), "{name} {content}");
        }
    }

    /// Settings › Repos › Set token: the value lands in .env, only its key in the personal
    /// repos.yaml, git and the API use it, and `dat settings` shows at most its last 4 characters.
    #[tokio::test]
    async fn a_repo_gets_its_own_token_which_is_never_shown() {
        let tmp = fixture();
        std::fs::write(tmp.path().join("profiles/default/repos.yaml"), "web-app: {vcs: github, project: o/web}
bb: {vcs: bitbucket, project: w/bb}
").unwrap();
        save_secret(tmp.path(), "GITHUB_TOKEN", "ghp_connection_token_c3d4").unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let input = json!({"repo": "web-app", "token": "ghp_repo_own_token_a1b2"});
        let v = apply(tmp.path(), &conn, "repo-token", input).await.unwrap();
        let shown = v.to_string();
        assert!(!shown.contains("ghp_repo_own_token") && !shown.contains("ghp_connection_token"), "no secret value: {shown}");
        assert_eq!(v["repo_info"]["web-app"]["token_secret"], "REPO_WEB_APP_TOKEN");
        let hint = |k: &str| v["secrets"].as_array().unwrap().iter().find(|s| s["key"] == k).unwrap()["hint"].clone();
        assert_eq!((hint("REPO_WEB_APP_TOKEN"), hint("GITHUB_TOKEN")), (json!("a1b2"), json!("c3d4")));
        assert_eq!(v["repo_info"]["web-app"]["overrides"], json!([]), "the token column shows it, not overrides");
        let local = std::fs::read_to_string(tmp.path().join("config/local/default/repos.yaml")).unwrap();
        assert!(local.contains("token_secret: REPO_WEB_APP_TOKEN") && !local.contains("ghp_"), "{local}");
        assert!(!std::fs::read_to_string(tmp.path().join("profiles/default/repos.yaml")).unwrap().contains("token"), "never the team profile");
        let p = profile::load(tmp.path(), "default").unwrap();
        let repo = &p.repos["web-app"];
        assert_eq!(config::git_auth(tmp.path(), "github", "github.com", Some(repo)).unwrap(),
            Some(("x-access-token".into(), "ghp_repo_own_token_a1b2".into())), "git push/fetch for this repo");
        assert_eq!(config::git_auth(tmp.path(), "github", "github.com", None).unwrap().unwrap().1, "ghp_connection_token_c3d4", "other repos keep the connection");
        assert_eq!(config::provider_token(tmp.path(), repo, "github.com").unwrap().as_deref(), Some("ghp_repo_own_token_a1b2"));
        // Bitbucket needs the email; a short value shows no hint at all.
        assert!(apply(tmp.path(), &conn, "repo-token", json!({"repo": "bb", "token": "t"})).await.is_err());
        let v = apply(tmp.path(), &conn, "repo-token", json!({"repo": "bb", "token": "short", "user": "me@x.io"})).await.unwrap();
        assert_eq!(v["repo_info"]["bb"]["user_secret"], "REPO_BB_EMAIL");
        assert!(!v.to_string().contains("me@x.io") && !v.to_string().contains("\"short\""));
        let bb = profile::load(tmp.path(), "default").unwrap().repos["bb"].clone();
        assert_eq!(config::git_auth(tmp.path(), "bitbucket", "bitbucket.org", Some(&bb)).unwrap(), Some(("me@x.io".into(), "short".into())));
        // An empty token goes back to the connection's and removes the repo's keys.
        let v = apply(tmp.path(), &conn, "repo-token", json!({"repo": "web-app", "token": ""})).await.unwrap();
        assert!(v["repo_info"]["web-app"]["token_secret"].is_null());
        assert!(!config::secrets(tmp.path()).unwrap().contains_key("REPO_WEB_APP_TOKEN"));
        assert!(apply(tmp.path(), &conn, "repo-token", json!({"repo": "nope", "token": "x"})).await.is_err());
        assert!(apply(tmp.path(), &conn, "secret", json!({"key": "REPO_BB_TOKEN", "value": "x"})).await.is_err(), "repo keys only via repo-token");
    }

    #[tokio::test]
    async fn deleting_a_credential_removes_it_and_its_token_but_never_the_last() {
        let tmp = fixture();
        save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "sk-ant-work").unwrap();
        save_secret(tmp.path(), "CODEX_TOKEN_HOME", "sk-proj-home").unwrap();
        let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
        let v = apply(tmp.path(), &conn, "credential-remove", json!({"id": "home"})).await.unwrap();
        assert_eq!(v["credentials"].as_array().unwrap().len(), 1);
        assert!(!config::secrets(tmp.path()).unwrap().contains_key("CODEX_TOKEN_HOME"), "the token is deleted");
        let e = apply(tmp.path(), &conn, "credential-remove", json!({"id": "work"})).await.unwrap_err().to_string();
        assert!(e.contains("last enabled credential"), "{e}");
        assert!(config::secrets(tmp.path()).unwrap().contains_key("CLAUDE_TOKEN_WORK"));
        assert!(apply(tmp.path(), &conn, "credential-remove", json!({"id": "gone"})).await.is_err());
        // With an explicit pool the entry goes too (save_secret's pool path).
        save_secret(tmp.path(), "CLAUDE_TOKEN_SPARE", "sk-ant-spare").unwrap();
        atomic_write(&tmp.path().join("config/credentials.yaml"), b"credentials: [{id: work}, {id: spare}]\n", false).unwrap();
        apply(tmp.path(), &conn, "credential-remove", json!({"id": "spare"})).await.unwrap();
        assert_eq!(config::load_credentials(tmp.path()).unwrap().iter().map(|c| c.id.clone()).collect::<Vec<_>>(), ["work"]);
        assert!(!std::fs::read_to_string(tmp.path().join("config/credentials.yaml")).unwrap().contains("spare"));
    }

    #[test]
    fn explicit_pool_accepts_and_removes_new_claude_credentials() {
        let tmp = fixture();
        atomic_write(
            &tmp.path().join("config/credentials.yaml"),
            b"credentials: []\n",
            false,
        )
        .unwrap();
        save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "sk-ant-test").unwrap();
        assert_eq!(config::load_credentials(tmp.path()).unwrap()[0].id, "work");
        save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "").unwrap();
        assert!(config::load_credentials(tmp.path()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn installer_rejects_unsafe_sources_without_fetching() {
        let tmp = fixture();
        for url in [
            "file:///tmp/pkg",
            "ssh://git@github.com/team/pkg",
            "https://user:secret@github.com/team/pkg",
            "https://github.com/team/pkg?token=secret",
        ] {
            assert!(install(tmp.path(), json!({"url": url})).await.is_err());
        }
        assert!(install(
            tmp.path(),
            json!({"url": "https://github.com/team/pkg", "subdir": "../escape"})
        )
        .await
        .is_err());
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;
    fn git(path: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null"
            ])
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }

    #[test]
    fn install_copies_only_validated_blobs_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let root = tmp.path().join("host");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(root.join("profiles/default")).unwrap();
        let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::copy(
            bundle.join("profiles/default/profile.yaml"),
            root.join("profiles/default/profile.yaml"),
        )
        .unwrap();
        git(&source, &["init", "-q"]);
        let package = source.join("packages/custom");
        std::fs::create_dir_all(&package).unwrap();
        let mut manifest: Value = serde_json::from_slice(
            &std::fs::read(bundle.join("packages/opus-light/package.json")).unwrap(),
        )
        .unwrap();
        manifest["id"] = "custom".into();
        std::fs::write(package.join("package.json"), manifest.to_string()).unwrap();
        for file in ["triage.md", "work.md", "review.md"] {
            std::fs::write(package.join(file), "prompt").unwrap();
        }
        std::fs::write(package.join("install.sh"), "must not run or be installed").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "package"]);
        install_checkout(
            &root,
            "https://github.com/team/packages",
            "packages/custom",
            &source,
        )
        .unwrap();
        assert!(root.join("packages/custom/source.json").exists());
        assert!(!root.join("packages/custom/install.sh").exists());
        assert!(install_checkout(
            &root,
            "https://github.com/team/packages",
            "packages/custom",
            &source
        )
        .is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            manifest["id"] = "symlink".into();
            std::fs::write(package.join("package.json"), manifest.to_string()).unwrap();
            std::fs::remove_file(package.join("triage.md")).unwrap();
            symlink("/etc/passwd", package.join("triage.md")).unwrap();
            git(&source, &["add", "."]);
            git(&source, &["commit", "-qm", "bad package"]);
            assert!(install_checkout(
                &root,
                "https://github.com/team/packages",
                "packages/custom",
                &source
            )
            .is_err());
            assert!(!root.join("packages/symlink").exists());
        }
    }
}
