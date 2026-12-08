use super::*;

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
pub(super) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// What a form loaded, so a save can tell the file changed since: a digest of the profile's
/// name and the file's bytes, or of the name and "missing". Two profiles never share one.
pub(super) fn workers_revision(profile: &str, bytes: Option<&[u8]>) -> String {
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
pub(super) fn local_kept(path: &Path, bytes: &[u8]) -> Result<serde_yaml::Mapping> {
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
pub(super) fn has_overrides(dir: &Path) -> bool {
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
