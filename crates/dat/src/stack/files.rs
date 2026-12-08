use super::*;

pub fn mount_flags_ok(options: &str) -> bool {
    let o: Vec<&str> = options.split(',').collect();
    o.contains(&"nosuid") && o.contains(&"nodev")
}

pub const MOUNT_FIX: &str = "box repos need the worktrees folder on a nosuid,nodev mount (box root writes files as host root): \
    sudo mount --bind -o nosuid,nodev <dir> <dir>, and add `<dir> <dir> none bind,nosuid,nodev 0 0` to /etc/fstab";

pub const SYSBOX_FIX: &str = "install Sysbox (https://github.com/nestybox/sysbox); on Fedora use the static binaries from the Ubuntu .deb and register `sysbox-runc` in /etc/docker/daemon.json";

pub fn mount_ok(dir: &Path) -> anyhow::Result<bool> {
    let out = std::process::Command::new("findmnt").args(["-n", "-o", "OPTIONS", "-T"]).arg(dir).output()?;
    anyhow::ensure!(out.status.success(), "findmnt {} failed", dir.display());
    Ok(mount_flags_ok(String::from_utf8_lossy(&out.stdout).trim()))
}

const MAX_FILES_PER_PATTERN: usize = 50;

/// `files:` patterns → (file in the source checkout, path in the worktree): each match a
/// regular file inside the checkout that the checkout ignores, at most 50 per pattern. The
/// source's half of the rules; `check_branch_ignores` is the run's branch's half.
pub(super) fn resolve_patterns(source: &Path, patterns: &[String]) -> anyhow::Result<Vec<(PathBuf, String)>> {
    if patterns.is_empty() {
        return Ok(vec![]);
    }
    anyhow::ensure!(source.join(".git").exists(), "`files:` needs a working checkout as `source` ({})", source.display());
    let inside = source.canonicalize().with_context(|| source.display().to_string())?;
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for pat in patterns {
        anyhow::ensure!(!pat.starts_with(':'), "files: {pat:?} is a magic git pathspec; list file paths or globs");
        let ls = crate::git::git_cmd(source)?
            .args(["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--", pat]).output()?;
        anyhow::ensure!(ls.status.success(), "git ls-files {pat} in {}", source.display());
        let rels: Vec<String> = String::from_utf8(ls.stdout)?.split('\0').filter(|s| !s.is_empty()).map(String::from).collect();
        // Patterns are pathspecs: a directory matches every ignored file below it.
        anyhow::ensure!(rels.len() <= MAX_FILES_PER_PATTERN, "files: {pat} matched {} files; list files, not directories", rels.len());
        if rels.is_empty() {
            let tracked = crate::git::git_cmd(source)?.args(["ls-files", "--", pat]).output()?;
            anyhow::ensure!(tracked.stdout.is_empty(),
                "files: {pat:?} is tracked by git, so every worktree already has it; remove it from `files:`");
            anyhow::bail!("files: {pat:?} matched nothing ignored in {}", source.display());
        }
        for rel in rels {
            let src = source.join(&rel);
            let meta = std::fs::symlink_metadata(&src).with_context(|| src.display().to_string())?;
            anyhow::ensure!(meta.is_file(), "files: {rel:?} must be a regular file");
            inside_checkout(&inside, &src, &rel)?;
            if !out.iter().any(|(_, r)| r == &rel) { out.push((src, rel)); }
        }
    }
    Ok(out)
}

/// A symlinked directory on the way would leave the checkout (`inside`, canonical). Git never
/// lists a path through one today; this holds even if it did.
pub(super) fn inside_checkout(inside: &Path, src: &Path, rel: &str) -> anyhow::Result<()> {
    let real = src.canonicalize().with_context(|| src.display().to_string())?;
    anyhow::ensure!(real.starts_with(inside), "files: {rel:?} resolves outside {}", inside.display());
    Ok(())
}

/// Each worktree path must still be ignored in the run's branch: a mounted file is never committed.
/// Blocking, and bounded: a fifo rule file is removed first (git would block on it), and git is
/// killed after `guard::GIT_LIMIT`.
pub fn check_branch_ignores(wt: &Path, rels: &[String]) -> anyhow::Result<()> {
    if rels.is_empty() { return Ok(()); }
    crate::boxshell::guard::remove_special_rule_files(wt, rels, false, &Default::default())?;
    for rel in rels {
        let mut cmd = crate::git::git_cmd(wt)?;
        cmd.args(["check-ignore", "-q", "--", rel]);
        let ignored = crate::boxshell::guard::output_within(cmd, crate::boxshell::guard::GIT_LIMIT).context("git check-ignore")?;
        ignore_verdict(ignored.status.code(), &String::from_utf8_lossy(&ignored.stderr), rel)?;
    }
    Ok(())
}

/// The stack's `files:` as (file to mount, path in the worktree): patterns from the source
/// checkout, then each `{path, from}` entry's own `from` file (absolute, private), which
/// replaces any checkout copy of that path.
pub fn resolve_source_files(source: &Path, stack: &Stack) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let patterns: Vec<String> = stack.files.iter().filter_map(|f| match f {
        crate::profile::FileEntry::Pattern(p) => Some(p.clone()),
        _ => None,
    }).collect();
    let mut out = resolve_patterns(source, &patterns)?;
    for (path, from) in stack.mapped() {
        anyhow::ensure!(from.is_absolute(), "files: {path:?} `from` {} must be an absolute path (is HOME set?)", from.display());
        crate::profile::check_from_file(&from)?;
        out.retain(|(_, r)| r != &path);
        out.push((from, path));
    }
    Ok(out)
}

/// Both halves on one machine: the source checkout's files, still ignored in the worktree.
pub fn resolve_files(source: &Path, wt: &Path, stack: &Stack) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let files = resolve_source_files(source, stack)?;
    check_branch_ignores(wt, &files.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;
    Ok(files)
}

/// `git check-ignore -q` exit code: 0 ignored, 1 not ignored, anything else (128: not a
/// repository, bad path) is a real error, not "not ignored".
pub(super) fn ignore_verdict(code: Option<i32>, stderr: &str, rel: &str) -> anyhow::Result<()> {
    match code {
        Some(0) => Ok(()),
        Some(1) => anyhow::bail!("files: {rel:?} is not ignored in the run's branch; it would be committed"),
        _ => anyhow::bail!("git check-ignore failed for {rel:?}: {}", stderr.trim()),
    }
}

/// `docker inspect -f` template for the source of the mount at `mount`.
pub(super) fn mount_source_format(mount: &str) -> String {
    format!("{{{{range .Mounts}}}}{{{{if eq .Destination \"{mount}\"}}}}{{{{.Source}}}}{{{{end}}}}{{{{end}}}}")
}

/// `docker run` arguments for the teardown fixer: a throwaway box that sweeps a worktree the host can't.
pub(super) fn fixer_args(key: &str, wt: &str, uid: u32, gid: u32) -> Vec<String> {
    ["run", "--rm", "--name"].map(String::from).into_iter()
        .chain([format!("dat-fix-{key}")])
        .chain(["--runtime=sysbox-runc", "--network", "none", "-v"].map(String::from))
        .chain([format!("{wt}:/work")])
        .chain(["--entrypoint", "sh", BOX_IMAGE, "-c"].map(String::from))
        .chain([sweep_script(uid, gid, &["/work"])]).collect()
}

/// Run in the box as box root: worktree files back to the host user, no setuid/setgid.
/// `-xdev` skips the read-only `files:` mounts.
pub fn sweep_script(uid: u32, gid: u32, roots: &[&str]) -> String {
    let r = roots.join(" ");
    format!("find {r} -xdev ! -user {uid} -exec chown -h {uid}:{gid} {{}} + ; find {r} -xdev -perm /6000 -exec chmod u-s,g-s {{}} + ; true")
}

/// Prints the first file not owned by the host user; empty = clean.
pub fn owner_check_script(uid: u32, roots: &[&str]) -> String {
    let r = roots.join(" ");
    format!("find {r} -xdev ! -user {uid} -print -quit")
}

/// Prints the first setuid/setgid file; empty = clean.
pub fn setuid_check(roots: &[&str]) -> String {
    format!("find {} -xdev -perm /6000 -print -quit", roots.join(" "))
}

/// Inner daemon back to images only: no containers, volumes or networks from a previous run.
/// Chained with `&&` so the first failing step becomes the exit status.
pub const RESET_SCRIPT: &str = "c=$(docker ps -aq) && { [ -z \"$c\" ] || docker rm -f $c >/dev/null; } && docker volume prune -af >/dev/null && docker network prune -f >/dev/null";

/// `proxy` boxes: Docker writes `ndots:0` into the box's resolv.conf; inner containers inherit
/// it, and an inner resolver with ndots set never forwards single-label names, so `dat-proxy`
/// would not resolve there. Rewritten in place: it is a bind mount.
pub const RESOLV_FIX: &str = "r=$(sed 's/ ndots:0//' /etc/resolv.conf) && printf '%s\\n' \"$r\" > /etc/resolv.conf";

/// `text` (docker or compose diagnostics about box `key`) without the values of the files the
/// box mounted, read from the box dir, not from the worktree or the compose file the agent may
/// have changed. When those can't be read, nothing of `text` is shown.
pub fn scrub(root: &Path, key: &str, text: &str) -> String {
    match mounted_secrets(root, key) {
        Ok(s) => crate::redact::redact(text, &s),
        Err(e) => format!("[diagnostic withheld: {e:#}]"),
    }
}

/// `names` with box `key`'s mounted values redacted; `None` (withhold them) when its mounted
/// files can't be read.
pub fn scrub_names(root: &Path, key: &str, names: &[String]) -> Option<Vec<String>> {
    let s = mounted_secrets(root, key).ok()?;
    Some(names.iter().map(|n| crate::redact::redact(n, &s)).collect())
}

/// How to get a box whose mounted files can't be read for redaction going again.
fn down_hint(key: &str) -> String {
    format!("fix the file or run `dat stack down {key}`, and the next box mounts today's `files:`")
}

/// `data/boxes/<key>/mounted.json`: the files box `key` mounted at its start (on a worker, its
/// copies in `files/`), for redaction that doesn't depend on today's `files:` resolving.
pub(super) fn mounted_list(root: &Path, key: &str) -> PathBuf {
    box_dir(root, key).join("mounted.json")
}

/// Secret values of the files box `key` mounted: `mounted.json`, and the worker copies of a box
/// made before that file existed. No box dir: none.
pub(super) fn mounted_secrets(root: &Path, key: &str) -> Result<Vec<String>> {
    crate::redact::secrets(&mounted_files(root, key)?).with_context(|| down_hint(key))
}

/// What box `key` mounted. No box dir: nothing. A box dir without `mounted.json` (a box made
/// before it existed) is an error, unless it has its worker copies: nothing says what it mounted.
fn mounted_files(root: &Path, key: &str) -> Result<Vec<(PathBuf, String)>> {
    if !valid_key(key) { return Ok(vec![]); }
    let dir = box_dir(root, key);
    let copies: Vec<(PathBuf, String)> = std::fs::read_dir(dir.join("files")).into_iter().flatten().flatten().map(|e| (e.path(), String::new())).collect();
    let mut files: Vec<(PathBuf, String)> = match std::fs::read(mounted_list(root, key)) {
        Ok(b) => serde_json::from_slice::<Vec<PathBuf>>(&b).context("mounted.json")?.into_iter().map(|p| (p, String::new())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(!dir.join("state.json").exists() || dir.join("files").exists(),
                "box {key} has no list of the files it mounted (made by an older dat): `dat stack down {key}` rebuilds it");
            vec![]
        }
        Err(e) => return Err(e).context("mounted.json"),
    };
    files.extend(copies);
    Ok(files)
}

/// The files a new box mounts, decided before admission: resolved from the source checkout
/// here, or on a worker the staged ones the laptop shipped. Either way, the run's branch must
/// still ignore each one.
pub fn box_files(t: &Target, cs: &[Checkout]) -> Result<Vec<Vec<(PathBuf, String)>>> {
    anyhow::ensure!(cs.len() == t.peers.len() + 1, "box files: {} checkouts for {} repositories", cs.len(), t.peers.len() + 1);
    let c = &cs[0];
    let primary = match (&t.shipped, t.repo.source_path()) {
        (Some(sh), _) => {
            let staged = crate::worker::files::verify_staged(&sh.staged, &sh.files)?;
            check_branch_ignores(&c.wt, &staged.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;
            staged
        }
        (None, Some(src)) => resolve_files(&src, &c.wt, &c.stack)?,
        (None, None) if c.stack.patterns().is_empty() => vec![],
        (None, None) => bail!("`files:` needs the repository's `source` checkout"),
    };
    let mut all = vec![primary];
    // A peer's files: from its own source checkout, still ignored in its worktree (spec §6.1);
    // on a worker, the ones the laptop shipped for it.
    for (c, p) in cs[1..].iter().zip(&t.peers) {
        let peer = |e: anyhow::Error| anyhow::anyhow!("peer {}: {e:#}", c.repo);
        let files = match (&t.shipped, p.repo.source_path()) {
            (Some(_), _) => {
                let staged = crate::worker::files::verify_staged(&crate::worker::files::staged_peer_dir(&t.root, &t.key, &c.repo)?, &p.files).map_err(peer)?;
                check_branch_ignores(&c.wt, &staged.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>()).map_err(peer)?;
                staged
            }
            (None, Some(src)) => resolve_files(&src, &c.wt, &c.stack).map_err(peer)?,
            (None, None) if c.stack.patterns().is_empty() => vec![],
            (None, None) => bail!("peer {}: `files:` needs the repository's `source` checkout", c.repo),
        };
        all.push(files);
    }
    Ok(all)
}

/// Secret values to scrub from what the box prints: of the files a new box would mount and,
/// on a worker, of the copies the running box mounted at its start (`mount_files`), which a
/// later shipment doesn't change.
///
/// When today's `files:` don't resolve (a moved checkout file, a branch that un-ignores one)
/// but the box is up, the files it mounted are enough: they are what it can print. A mounted
/// file that can't be read is an error.
pub fn box_secrets(t: &Target) -> Result<Vec<String>> {
    // No list (an older box): today's files, which a reuse rebuilds it with (`ensure`).
    let mounted = mounted_files(&t.root, &t.key).unwrap_or_default();
    let files = match checkouts(t).and_then(|cs| box_files(t, &cs)) {
        Ok(f) => [f.concat(), mounted].concat(),
        Err(e) if mounted_list(&t.root, &t.key).exists() => {
            eprintln!("{}: `files:` don't resolve ({}); redacting what the box mounted", box_name(&t.key), scrub(&t.root, &t.key, &format!("{e:#}")));
            mounted
        }
        Err(e) => return Err(e),
    };
    crate::redact::secrets(&files).with_context(|| down_hint(&t.key))
}

/// What the box mounts. On a worker: copies in `data/boxes/<key>/files` (dir 0700, files their
/// shipped mode), which teardown removes with the box dir (spec §6.1). Here: the source
/// checkout's files. A worker re-verifies the staging under the caller's staging lock, so the
/// copies are exactly the gate's manifest.
pub(super) fn mount_files(t: &Target, dir: &Path, files: &[(PathBuf, String)]) -> Result<Vec<(PathBuf, String)>> {
    let Some(sh) = &t.shipped else { return Ok(files.to_vec()) };
    let staged = crate::worker::files::verify_staged(&sh.staged, &sh.files)?;
    if staged.is_empty() {
        return Ok(vec![]);
    }
    let into = dir.join("files");
    // Exclusive: a fresh box dir has none, and mkdir never follows a symlink planted there.
    std::fs::create_dir(&into).with_context(|| format!("create {}", into.display()))?;
    crate::worker::files::copy_into(&staged, &sh.files, &into)
}

/// A worker's copies of peer `p`'s shipped files, `data/boxes/<key>/files-peers/<repo>`: as the
/// primary's (`mount_files`). Here, the files are mounted where they are.
pub(super) fn mount_peer_files(t: &Target, dir: &Path, p: &PeerTarget, files: &[(PathBuf, String)]) -> Result<Vec<(PathBuf, String)>> {
    if t.shipped.is_none() { return Ok(files.to_vec()); }
    let staged = crate::worker::files::verify_staged(&crate::worker::files::staged_peer_dir(&t.root, &t.key, &p.repo_name)?, &p.files)?;
    if staged.is_empty() {
        return Ok(vec![]);
    }
    use std::os::unix::fs::DirBuilderExt;
    let parent = dir.join("files-peers");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&parent).with_context(|| format!("create {}", parent.display()))?;
    anyhow::ensure!(std::fs::symlink_metadata(&parent)?.is_dir(), "{} must be a directory", parent.display());
    let into = parent.join(&p.repo_name);
    std::fs::create_dir(&into).with_context(|| format!("create {}", into.display()))?;
    crate::worker::files::copy_into(&staged, &p.files, &into)
}

/// First file under `wt` not owned by `uid` or with setuid/setgid, as seen by the host user.
/// A non-zero exit (e.g. a root-owned directory we cannot traverse) counts as dirty.
pub(super) fn host_dirty(wt: &Path, uid: u32) -> Result<Option<String>> {
    let out = std::process::Command::new("find").arg(wt)
        .args(["(", "!", "-user", &uid.to_string(), "-o", "-perm", "/6000", ")", "-print", "-quit"]).output()?;
    let first = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !first.is_empty() { return Ok(Some(first)); }
    if !out.status.success() {
        return Ok(Some(format!("{} (host check failed: {})", wt.display(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(None)
}

/// Removes the empty mount-point files Docker created for `files:`. Agents can rewrite the
/// worktree, so nothing here follows a symlink: no component of `rel` may be one, and the
/// parent must canonicalize to a path inside the worktree.
pub(super) fn remove_placeholders(wt: &Path, rels: &[String]) {
    let Ok(root) = wt.canonicalize() else { return };
    for rel in rels {
        let rel = Path::new(rel);
        if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) { continue; }
        let mut at = wt.to_path_buf();
        let no_links = rel.components().all(|c| {
            at.push(c);
            std::fs::symlink_metadata(&at).is_ok_and(|m| !m.file_type().is_symlink())
        });
        let p = wt.join(rel);
        let inside = p.parent().and_then(|d| d.canonicalize().ok()).is_some_and(|d| d.starts_with(&root));
        if no_links && inside && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0) {
            let _ = std::fs::remove_file(&p);
        }
    }
}
