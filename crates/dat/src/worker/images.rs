//! Host images on a worker (spec §6.2). An image for a `preload_images` entry with a `context`
//! is looked up by `dat.context=<tree of the context at the run's base commit>`. If there is
//! none, the worker builds one from its own bare repo, never from the branch:
//! `git archive <base>:<context>` plus the shipped `files:` under the context, piped to
//! `docker build -`. Builds are tagged `<image>:dat-<tree>`, so `<image>:latest` and the
//! worker owner's other tags never move, and only the newest three are kept per image.

use crate::profile::PreloadImage;
use anyhow::{anyhow, ensure, Context, Result};
use std::collections::BTreeMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `dat.context` versions dat keeps per image (spec §6.2).
pub const KEEP_VERSIONS: usize = 3;
const BUILD_TIMEOUT: Duration = Duration::from_secs(3600);
/// Shipped-file lines shorter than this stay in build logs: too common to hide anything.
const REDACT_MIN: usize = 4;

/// Characters in a laptop-named image: room for `:dat-<tree>` and the lock file's `.lock`.
const MAX_IMAGE_NAME: usize = 200;

/// A local image name a laptop may name: a lowercase repository path of non-empty parts, none
/// of them `.` or `..`, no tag or digest (dat adds `:latest` or `:dat-<tree>`), never an option.
pub fn check_image_name(image: &str) -> Result<()> {
    let ok = image.len() <= MAX_IMAGE_NAME && !image.starts_with(['-', '.'])
        && image.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
        && image.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/".contains(&b));
    ensure!(ok, "preload image {image:?} is not a local image name (lowercase letters, digits, `._-/`, no tag, at most {MAX_IMAGE_NAME} characters)");
    // dat's own images (and their build locks, `data/worker/build/<image with _>.lock`) are
    // setup's: a laptop's preload never tags or contends for them.
    let lock = image.replace('/', "_");
    ensure!(!super::status::SETUP_IMAGES.iter().any(|s| *s == image || s.replace('/', "_") == lock),
        "preload image {image:?} is reserved for dat's own images ({}): rename it", super::status::SETUP_IMAGES.join(", "));
    Ok(())
}

/// A `preload_images` entry from a laptop: a local image name, and for a built one a context of
/// plain relative parts (or `.`) and build-arg names a Dockerfile `ARG` can have.
pub fn check_entry(entry: &PreloadImage) -> Result<()> {
    check_image_name(entry.image())?;
    if let PreloadImage::Built { context, build_args, .. } = entry {
        let c = context.trim_end_matches('/');
        let plain = c == "." || (!c.starts_with('/') && c.split('/').all(|p| !p.is_empty() && p != "." && p != ".."));
        ensure!(plain && !c.contains(':') && !c.chars().any(char::is_control), "preload context {context:?} is not a plain relative path in the repository");
        for (k, v) in build_args {
            let name = k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            ensure!(name && v.len() <= 4096 && !v.contains('\0'), "build arg {k:?} is not a valid ARG name, or its value is not plain text");
        }
    }
    Ok(())
}

/// The path in a tree-ish: `.` is the repository's root.
fn tree_path(context: &str) -> &str {
    match context.trim_end_matches('/') {
        "." => "",
        c => c,
    }
}

/// The tree-ish of the context at `base`. After `<rev>:` everything is a path (a `^{tree}`
/// there would name a file), so the root is `<base>^{tree}`.
fn tree_rev(base: &str, context: &str) -> String {
    match tree_path(context) {
        "" => format!("{base}^{{tree}}"),
        p => format!("{base}:{p}"),
    }
}

/// The tree id of the context at `base` in the worker's bare repo: the image's `dat.context` label.
pub fn context_tree(bare: &Path, base: &str, context: &str) -> Result<String> {
    ensure!(crate::git::valid_sha(base), "{base:?} is not a commit id");
    let git = |args: &[&str]| dat_core::git::hardened().arg("--git-dir").arg(bare).args(args).output();
    let missing = || anyhow!("context {context} is not a directory at {base} in this worker's copy");
    let out = git(&["rev-parse", "--verify", "-q", &tree_rev(base, context)])?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !crate::git::valid_sha(&id) {
        return Err(missing());
    }
    let kind = git(&["cat-file", "-t", &id])?;
    ensure!(kind.status.success() && String::from_utf8_lossy(&kind.stdout).trim() == "tree", missing());
    Ok(id)
}

pub fn dat_tag(tree: &str) -> String {
    format!("dat-{}", &tree[..tree.len().min(12)])
}

/// The shipped files under `context`, as (staged file, path inside the context).
pub fn under_context(files: &[(PathBuf, String)], context: &str) -> Vec<(PathBuf, String)> {
    let prefix = match tree_path(context) {
        "" => String::new(),
        c => format!("{c}/"),
    };
    files.iter().filter_map(|(p, rel)| Some((p.clone(), rel.strip_prefix(&prefix)?.to_string()))).collect()
}

/// `git archive` of the context at `base`, with each extra `(file, dir prefix)` added under its
/// own basename. A `--prefix` before an `--add-file` places that file; the last, empty one is
/// the tracked files'. `--format=tar` is git's built-in writer: no `tar.<format>.command`
/// from any config runs.
pub fn archive_args(base: &str, context: &str, extra: &[(PathBuf, String)], out: &Path) -> Vec<String> {
    let mut a = vec!["archive".to_string(), "--format=tar".into(), format!("--output={}", out.display())];
    for (path, prefix) in extra {
        a.push(format!("--prefix={prefix}"));
        a.push(format!("--add-file={}", path.display()));
    }
    a.extend(["--prefix=".to_string(), tree_rev(base, context)]);
    a
}

/// Copies the files to `<work>/add/<i>/<name>`: `--add-file` names a file by its own basename,
/// and staged files are named by index. Only regular files (never a symlink) of at most
/// `MAX_FILE_BYTES`, each with its mode within `MODE_MASK`.
fn stage_extra(work: &Path, files: &[(PathBuf, String)]) -> Result<Vec<(PathBuf, String)>> {
    files.iter().enumerate().map(|(i, (src, rel))| {
        let (dir, name) = match rel.rsplit_once('/') {
            Some((d, n)) => (format!("{d}/"), n),
            None => (String::new(), rel.as_str()),
        };
        let (bytes, mode) = crate::worker::files::read_regular(src).with_context(|| format!("shipped {rel:?}"))?;
        ensure!(bytes.len() as u64 <= crate::worker::files::MAX_FILE_BYTES, "shipped {rel:?} is too large");
        let at = work.join("add").join(i.to_string());
        std::fs::create_dir_all(&at)?;
        let dst = at.join(name);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&dst)?;
        std::io::Write::write_all(&mut f, &bytes)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        Ok((dst, dir))
    }).collect()
}

/// Every path tracked under `context` at `base` (blobs, symlinks, submodules), from the root.
fn tracked_paths(bare: &Path, base: &str, context: &str) -> Result<Vec<String>> {
    let mut cmd = dat_core::git::hardened();
    cmd.arg("--literal-pathspecs").arg("--git-dir").arg(bare).args(["ls-tree", "-r", "-z", "--name-only", base]);
    let p = tree_path(context);
    if !p.is_empty() {
        cmd.args(["--", p]);
    }
    let out = cmd.output()?;
    ensure!(out.status.success(), "git ls-tree {base}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|p| !p.is_empty()).map(String::from).collect())
}

/// The first shipped path that is a tracked path, lies under one (a file or symlink), or holds
/// one (a tracked dir): the tar's later entry would shadow the base commit's.
pub fn overlay_conflict(tracked: &[String], shipped: &[String]) -> Option<String> {
    let under = |a: &str, b: &str| a.len() > b.len() && a.starts_with(b) && a.as_bytes()[b.len()] == b'/';
    shipped.iter().find(|s| tracked.iter().any(|t| t == *s || under(s, t) || under(t, s))).cloned()
}

/// Drops build contexts a killed daemon or `setup-image` left (copies of shipped files). The
/// daemon calls it at start, before its socket binds, so none of its builds runs; the image
/// locks stay. A `setup-image` whose docker build already runs keeps reading its (unlinked)
/// file; one caught between writing the file and starting docker fails, to be run again.
pub fn sweep_contexts(root: &Path) {
    let Ok(dir) = std::fs::read_dir(root.join("data/worker/build")) else { return };
    for e in dir.flatten() {
        if e.file_name().to_string_lossy().starts_with("ctx-") {
            let p = e.path();
            let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
    }
}

/// The last `cap` bytes of a build's output, so an hour of `--progress=plain` never sits in memory.
pub struct LogTail {
    buf: std::collections::VecDeque<u8>,
    cap: usize,
    cut: bool,
}

impl LogTail {
    pub fn new(cap: usize) -> Self {
        Self { buf: std::collections::VecDeque::with_capacity(cap), cap, cut: false }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
        if self.buf.len() > self.cap {
            self.buf.drain(..self.buf.len() - self.cap);
            self.cut = true;
        }
    }

    /// The kept text; a line cut at the start is dropped, as it may be half a shipped secret
    /// that redaction would no longer recognise.
    pub fn text(&self) -> String {
        let (a, b) = self.buf.as_slices();
        let text = String::from_utf8_lossy(&[a, b].concat()).into_owned();
        match (self.cut, text.find('\n')) {
            (false, _) => text,
            (true, Some(i)) => text[i + 1..].to_string(),
            (true, None) => String::new(),
        }
    }
}

const LOG_TAIL_BYTES: usize = 64 << 10;

/// The build context: the bare repo's `<base>:<context>` as a tar in `work` (0700), plus the
/// shipped files under the context.
pub fn context_tar(bare: &Path, base: &str, context: &str, files: &[(PathBuf, String)], work: &Path) -> Result<PathBuf> {
    ensure!(crate::git::valid_sha(base), "{base:?} is not a commit id");
    let inside = under_context(files, context);
    if !inside.is_empty() {
        let prefix = match tree_path(context) { "" => String::new(), c => format!("{c}/") };
        let shipped: Vec<String> = inside.iter().map(|(_, r)| format!("{prefix}{r}")).collect();
        if let Some(rel) = overlay_conflict(&tracked_paths(bare, base, context)?, &shipped) {
            anyhow::bail!("shipped file {rel} would replace a path tracked at {base} in the build context {context}: \
                a worker builds the base commit's context, so `files:` may only add untracked paths");
        }
    }
    let extra = stage_extra(work, &inside)?;
    let tar = work.join("context.tar");
    // `tar.umask=022`: entries are 0644 or 0755 (git's default 002 would make them group-writable).
    let out = dat_core::git::hardened().args(["-c", "tar.umask=022", "--git-dir"]).arg(bare)
        .args(archive_args(base, context, &extra, &tar)).output()?;
    ensure!(out.status.success(), "git archive {base}:{context}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(tar)
}

/// `docker build` of a context tar on stdin. No `--network`: the default bridge resolves names
/// on the host, and host networking would show the worker's loopback services to a Dockerfile
/// the laptop chose. No secrets, SSH agents, entitlements or mounts either. `root_labels`
/// (`runner::root_labels`) say which dat root built it.
pub fn docker_build_args(image: &str, tree: &str, build_args: &BTreeMap<String, String>, root_labels: &[String]) -> Vec<String> {
    // `--builder default`: the docker driver on the local daemon, never a remote or
    // container builder the worker's owner selected.
    let mut a: Vec<String> = ["build", "--builder", "default", "--progress=plain", "--label"].map(String::from).to_vec();
    a.push(format!("dat.context={tree}"));
    a.extend(root_labels.iter().cloned());
    a.extend(["-t".into(), format!("{image}:{}", dat_tag(tree))]);
    for (k, v) in build_args {
        a.extend(["--build-arg".into(), format!("{k}={v}")]);
    }
    a.push("-".into());
    a
}

/// A setup context's size, at most: Dockerfiles, plus a dat-proxy binary.
pub const SETUP_CONTEXT_MAX: u64 = 64 << 20;
/// One setup image's build, at most (dat/box pulls docker:dind).
const SETUP_BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Build output lines a setup build passes on, at most.
const SETUP_LOG_LINES: usize = 4000;

/// `docker build` of a setup context on stdin: §6.2's rules (default builder, no network flag,
/// no mounts, secrets or SSH), tagged as dat's own image.
pub fn setup_build_args(_image: &str, tag: &str, digest: &str, root_labels: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["build", "--builder", "default", "--progress=plain", "--label"].map(String::from).to_vec();
    a.push(format!("dat.setup={digest}"));
    a.extend(root_labels.iter().cloned());
    a.extend(["-t".into(), tag.into(), "-".into()]);
    a
}

/// Bytes of one build output line kept, at most; the rest of the line is dropped.
const SETUP_LOG_LINE_BYTES: usize = 4096;

/// Passes `r`'s lines to `emit`, each cut to `SETUP_LOG_LINE_BYTES`, at most `SETUP_LOG_LINES`
/// across the streams sharing `lines`; reads (and drops) the rest so the writer never blocks.
/// A read error ends it with the error: the caller kills the writer.
pub(crate) async fn pump(r: impl tokio::io::AsyncRead + Unpin, emit: &(dyn Fn(&str) + Send + Sync), lines: &std::sync::atomic::AtomicUsize) -> std::io::Result<()> {
    use tokio::io::AsyncBufReadExt;
    let mut r = tokio::io::BufReader::new(r);
    let mut line = Vec::new();
    let flush = |line: &mut Vec<u8>| {
        if lines.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < SETUP_LOG_LINES {
            emit(String::from_utf8_lossy(line).trim_end_matches('\r'));
        }
        line.clear();
    };
    loop {
        let buf = match r.fill_buf().await {
            Ok([]) => break,
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let (part, end) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (&buf[..i], Some(i + 1)),
            None => (buf, None),
        };
        line.extend_from_slice(&part[..part.len().min(SETUP_LOG_LINE_BYTES.saturating_sub(line.len()))]);
        let used = end.unwrap_or(buf.len());
        r.consume(used);
        if end.is_some() {
            flush(&mut line);
        }
    }
    if !line.is_empty() {
        flush(&mut line);
    }
    Ok(())
}

/// Builds setup image `image` from `tar` as `tag`, passing each output line to `emit`.
pub async fn setup_build(docker: &str, root: &Path, image: &str, tag: &str, digest: &str, tar: &Path,
    emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    let mut child = tokio::process::Command::new(docker).args(setup_build_args(image, tag, digest, &crate::runner::root_labels(root)))
        .env_remove("DOCKER_CONTEXT").env_remove("BUILDX_BUILDER")
        .stdin(std::fs::File::open(tar)?).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .kill_on_drop(true).spawn()?;
    let (out, err) = (child.stdout.take().context("build stdout")?, child.stderr.take().context("build stderr")?);
    let lines = std::sync::atomic::AtomicUsize::new(0);
    let run = async {
        let (a, b) = tokio::join!(pump(out, emit, &lines), pump(err, emit, &lines));
        if a.is_err() || b.is_err() {
            // Nobody reads its output any more: it would block on a full pipe.
            let _ = child.start_kill();
        }
        let status = child.wait().await?;
        a.and(b).context("reading docker build's output")?;
        anyhow::Ok(status)
    };
    let status = tokio::time::timeout(SETUP_BUILD_TIMEOUT, run).await
        .map_err(|_| anyhow!("docker build of {image} timed out after {} min", SETUP_BUILD_TIMEOUT.as_secs() / 60))??;
    ensure!(status.success(), "docker build of {image} failed ({status}); its output is above");
    Ok(())
}

/// `data/worker/build` (created, 0700) with `image`'s build lock held: one build of an image at a time.
pub(crate) async fn lock_build_dir(root: &Path, image: &str) -> Result<(PathBuf, std::fs::File)> {
    let dir = root.join("data/worker/build");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let lock = std::fs::File::create(dir.join(format!("{}.lock", image.replace('/', "_"))))?;
    let lock = tokio::task::spawn_blocking(move || lock.lock().map(|_| lock)).await??;
    Ok((dir, lock))
}

/// `dat worker setup-image <image> <digest>` (spec §9), run on the worker through its owner's
/// shell, never through the daemon (§11a: a laptop on the RPC builds no image the worker host
/// runs). Reads the context tar on `input`, at most `SETUP_CONTEXT_MAX`, checks it against
/// `digest`, and builds one of dat's own images from it, labelled `dat.setup=<digest>`, one
/// build of an image at a time. Build output goes to `emit` line by line.
pub async fn setup_image(root: &Path, docker: &str, image: &str, digest: &str, input: impl std::io::Read,
    emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    ensure!(super::status::SETUP_IMAGES.contains(&image), "{image:?} is not one of dat's images");
    ensure!(digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit()), "bad digest {digest:?}: 16 hex digits");
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut input.take(SETUP_CONTEXT_MAX + 1), &mut data).context("reading the context on stdin")?;
    ensure!(data.len() as u64 <= SETUP_CONTEXT_MAX, "the context is over {} MiB", SETUP_CONTEXT_MAX >> 20);
    ensure!(!data.is_empty(), "no context on stdin");
    ensure!(crate::worker::digest(&data) == digest, "the context doesn't match its digest {digest}");
    // The lock `build` takes for the same image: one build of a tag at a time.
    let (dir, _lock) = lock_build_dir(root, image).await?;
    // `ctx-`: a killed run leaves it for the daemon's `sweep_contexts`.
    let tar = tempfile::Builder::new().prefix("ctx-setup-").suffix(".tar").tempfile_in(&dir)?;
    std::fs::write(tar.path(), &data)?;
    drop(data);
    setup_build(docker, root, image, image, digest, tar.path(), emit).await
}

/// From (tag, created) of an image's labelled tags: the `dat-*` tags beyond the newest `keep`.
/// Tags dat didn't make never go.
pub fn prune_plan(mut tags: Vec<(String, String)>, keep: usize) -> Vec<String> {
    tags.retain(|(t, _)| t.starts_with("dat-"));
    tags.sort_by(|a, b| b.1.cmp(&a.1));
    tags.into_iter().skip(keep).map(|(t, _)| t).collect()
}

/// Untags `image`'s older `dat-*` versions this root built (`dat.context` and `dat.root`
/// labels); one still used by a container stays (no `-f`), and `rmi` of a tag never removes
/// another tag of the same image.
pub fn prune(root: &Path, image: &str, keep: usize) -> Result<()> {
    check_image_name(image)?;
    let docker = |args: &[&str]| std::process::Command::new("docker").args(args).output();
    let out = docker(&["images", "--filter", &format!("reference={image}"), "--filter", "label=dat.context",
        "--filter", &format!("label={}", crate::runner::root_label(root)), "--format", "{{.Tag}}"])?;
    ensure!(out.status.success(), "docker images: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut tags = vec![];
    for tag in String::from_utf8_lossy(&out.stdout).lines().filter(|t| t.starts_with("dat-")) {
        let created = docker(&["image", "inspect", "-f", "{{.Created}}", &format!("{image}:{tag}")])?;
        tags.push((tag.to_string(), String::from_utf8_lossy(&created.stdout).trim().to_string()));
    }
    for tag in prune_plan(tags, keep) {
        let _ = docker(&["rmi", &format!("{image}:{tag}")]);
    }
    Ok(())
}

/// `log` without any line (of at least `REDACT_MIN` chars) of the shipped files' `contents`:
/// a Dockerfile that prints a shipped secret must not carry it into an error (spec §4.3).
pub fn redact_contents(log: &str, contents: &[String]) -> String {
    let mut lines: Vec<&str> = contents.iter().flat_map(|c| c.lines()).map(str::trim).filter(|l| l.chars().count() >= REDACT_MIN).collect();
    lines.sort_by_key(|l| std::cmp::Reverse(l.len()));
    lines.dedup();
    lines.iter().fold(log.to_string(), |acc, l| crate::runner::redact(&acc, l))
}

/// This worker's image of `image` for the context at `base`: the labelled one if a build ran
/// meanwhile, else a new build. One build per image at a time (`data/worker/build/<image>.lock`).
/// `files` are the box's verified copies of the shipped files (staged name, worktree path).
pub async fn build(root: &Path, bare: &Path, base: &str, image: &str, context: &str,
    build_args: &BTreeMap<String, String>, files: &[(PathBuf, String)]) -> Result<String> {
    check_entry(&PreloadImage::Built { image: image.into(), context: context.into(), build_args: build_args.clone() })?;
    let tree = context_tree(bare, base, context)?;
    let dir = root.join("data/worker/build");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let lock = std::fs::File::create(dir.join(format!("{}.lock", image.replace('/', "_"))))?;
    let lock = tokio::task::spawn_blocking(move || lock.lock().map(|_| lock)).await??;
    if let Some(id) = crate::stack::host_labelled(image, &tree)? {
        return Ok(id);
    }
    let work = tempfile::Builder::new().prefix("ctx-").tempdir_in(&dir)?;
    let tar = context_tar(bare, base, context, files, work.path())?;
    let contents: Vec<String> = under_context(files, context).iter()
        .filter_map(|(p, _)| crate::worker::files::read_regular(p).ok())
        .map(|(b, _)| String::from_utf8_lossy(&b).into_owned()).collect();
    let mut child = tokio::process::Command::new("docker").args(docker_build_args(image, &tree, build_args, &crate::runner::root_labels(root)))
        .env_remove("DOCKER_CONTEXT").env_remove("BUILDX_BUILDER")
        .stdin(std::fs::File::open(&tar)?).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .kill_on_drop(true).spawn()?;
    let (stdout, stderr) = (child.stdout.take().context("build stdout")?, child.stderr.take().context("build stderr")?);
    let log = std::sync::Mutex::new(LogTail::new(LOG_TAIL_BYTES));
    let drain = |mut r: Box<dyn tokio::io::AsyncRead + Unpin + Send>| {
        let log = &log;
        async move {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 { break; }
                log.lock().unwrap_or_else(|e| e.into_inner()).push(&buf[..n]);
            }
        }
    };
    let run = async {
        tokio::join!(drain(Box::new(stdout)), drain(Box::new(stderr)));
        child.wait().await
    };
    let status = tokio::time::timeout(BUILD_TIMEOUT, run).await
        .map_err(|_| anyhow!("docker build of {image} timed out after {} s", BUILD_TIMEOUT.as_secs()))??;
    drop(work);
    if !status.success() {
        let log = log.lock().unwrap_or_else(|e| e.into_inner()).text();
        let log = crate::gates::tail(&redact_contents(&log, &contents));
        return Err(anyhow!("docker build of {image} from {base}:{context} on this worker failed:\n{log}"));
    }
    let id = crate::stack::host_labelled(image, &tree)?.context("the image built on this worker has no dat.context label")?;
    // Under the lock: two prunes of one image never race.
    if let Err(e) = prune(root, image, KEEP_VERSIONS) {
        eprintln!("worker images: pruning {image}: {e:#}");
    }
    drop(lock);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::PreloadImage;
    use crate::worker::testing::{git, repo_with_commits};

    #[tokio::test]
    async fn setup_build_output_is_cut_per_line() {
        let mut out = b"one\r\n".to_vec();
        out.extend(std::iter::repeat_n(b'x', 3 * SETUP_LOG_LINE_BYTES));
        out.extend(b"\nlast");
        let got = std::sync::Mutex::new(Vec::new());
        let emit = |l: &str| got.lock().unwrap().push(l.to_string());
        pump(out.as_slice(), &emit, &std::sync::atomic::AtomicUsize::new(0)).await.unwrap();
        let got = got.into_inner().unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!((got[0].as_str(), got[1].len(), got[2].as_str()), ("one", SETUP_LOG_LINE_BYTES, "last"));
        let none = |_: &str| panic!("over the line budget");
        pump(b"a\nb\n".as_slice(), &none, &std::sync::atomic::AtomicUsize::new(SETUP_LOG_LINES)).await.unwrap();
    }

    /// A `docker` that logs its args, saves its stdin and prints two lines; `fail` exits 1.
    fn build_docker(dir: &Path, fail: bool) -> String {
        let docker = dir.join("docker");
        crate::worker::testing::write_script(&docker, &format!(
            "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/docker.log\"\ncat > \"$d/ctx.tar\"\necho '#1 step one'\necho '#2 done' >&2\nexit {}\n",
            u8::from(fail)));
        docker.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn setup_image_builds_dats_own_images_from_a_checked_context() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let docker = build_docker(bin.path(), false);
        let tar = crate::worker::setup::ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]);
        let digest = crate::worker::digest(&tar);
        let quiet = |_: &str| {};
        for (image, d, input, why) in [
            ("ssp-app", digest.as_str(), tar.clone(), "not one of dat's images"),
            ("dat/box", "zz", tar.clone(), "bad digest"),
            ("dat/box", "0123456789abcdef", tar.clone(), "doesn't match its digest"),
            ("dat/box", digest.as_str(), Vec::new(), "no context"),
            ("dat/box", digest.as_str(), vec![0u8; SETUP_CONTEXT_MAX as usize + 1], "over 64 MiB"),
        ] {
            let e = setup_image(tmp.path(), &docker, image, d, input.as_slice(), &quiet).await.unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        assert!(!bin.path().join("docker.log").exists(), "nothing was built");
        let got = std::sync::Mutex::new(Vec::new());
        let emit = |l: &str| got.lock().unwrap().push(l.to_string());
        setup_image(tmp.path(), &docker, "dat/egress", &digest, tar.as_slice(), &emit).await.unwrap();
        let mut got = got.into_inner().unwrap();
        got.sort();
        assert_eq!(got, ["#1 step one", "#2 done"]);
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
        assert!(log.starts_with(&format!("build --builder default --progress=plain --label dat.setup={digest} --label dat.root=")), "{log}");
        assert!(log.trim_end().ends_with(" -t dat/egress -") && !log.contains("--network"), "{log}");
        assert_eq!(std::fs::read(bin.path().join("ctx.tar")).unwrap(), tar, "the context goes to docker build's stdin");
        let dir = tmp.path().join("data/worker/build");
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["dat_egress.lock"], "the context goes after the build");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let failing = build_docker(bin.path(), true);
        let e = setup_image(tmp.path(), &failing, "dat/egress", &digest, tar.as_slice(), &quiet).await.unwrap_err().to_string();
        assert!(e.contains("docker build of dat/egress failed"), "{e}");
    }

    #[test]
    fn setup_build_args_tag_what_they_are_told() {
        let a = setup_build_args("dat/box", "dat/box:staging-a1", "0123456789abcdef", &[]);
        assert!(a.ends_with(&["-t".into(), "dat/box:staging-a1".into(), "-".into()]), "{a:?}");
        assert!(a.windows(2).any(|w| w == ["--label", "dat.setup=0123456789abcdef"]), "{a:?}");
    }

    #[tokio::test]
    async fn one_setup_build_of_an_image_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let docker = build_docker(bin.path(), false);
        let tar = crate::worker::setup::ustar(&[("Dockerfile", 0o644, b"FROM x\n".as_slice())]);
        let digest = crate::worker::digest(&tar);
        let dir = tmp.path().join("data/worker/build");
        std::fs::create_dir_all(&dir).unwrap();
        let held = std::fs::File::create(dir.join("dat_box.lock")).unwrap();
        held.lock().unwrap();
        let quiet = |_: &str| {};
        let wait = tokio::time::timeout(Duration::from_millis(300), setup_image(tmp.path(), &docker, "dat/box", &digest, tar.as_slice(), &quiet));
        assert!(wait.await.is_err(), "it waits for the other build of dat/box");
        assert!(!bin.path().join("docker.log").exists());
        drop(held);
        setup_image(tmp.path(), &docker, "dat/box", &digest, tar.as_slice(), &quiet).await.unwrap();
    }

    #[test]
    fn a_starting_daemon_sweeps_context_files_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data/worker/build");
        std::fs::create_dir_all(dir.join("ctx-abc")).unwrap();
        std::fs::write(dir.join("ctx-setup-1.tar"), b"x").unwrap();
        std::fs::write(dir.join("dat_box.lock"), b"").unwrap();
        sweep_contexts(tmp.path());
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["dat_box.lock"]);
    }

    #[test]
    fn laptop_named_images_are_checked() {
        let built = |image: &str, context: &str, args: &[(&str, &str)]| PreloadImage::Built { image: image.into(), context: context.into(),
            build_args: args.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
        assert!(check_entry(&PreloadImage::Plain("ssp-app".into())).is_ok());
        assert!(check_entry(&built("registry.local/team/ssp-assets", "_docker/assets", &[("DOCKER_UID", "1000")])).is_ok());
        assert!(check_entry(&built("app", ".", &[])).is_ok(), "the whole repository");
        let long = "a".repeat(201);
        for bad in ["--privileged", "redis:7", "App", "a b", "img@sha256:00", "/abs", "a//b", "", "a/../b", "a/./b", "a/..", "a/.",
            "registry.example/../x", &long] {
            assert!(check_entry(&PreloadImage::Plain(bad.into())).is_err(), "{bad:?}");
        }
        assert!(check_entry(&PreloadImage::Plain("a".repeat(200))).is_ok(), "200 characters is the cap");
        for ctx in ["../up", "/abs", "a/../b", "a/./b", "", "a:b"] {
            assert!(check_entry(&built("app", ctx, &[])).is_err(), "{ctx:?}");
        }
        for (k, v) in [("A B", "x"), ("1A", "x"), ("--x", "y"), ("OK", "\0")] {
            assert!(check_entry(&built("app", "ctx", &[(k, v)])).is_err(), "{k:?}={v:?}");
        }
    }

    #[test]
    fn a_preload_never_takes_dats_own_image_names() {
        for image in super::super::status::SETUP_IMAGES.iter().copied().chain(["dat_egress", "dat_box"]) {
            let e = check_image_name(image).unwrap_err().to_string();
            assert!(e.contains("reserved for dat's own images"), "{image}: {e}");
            assert!(check_entry(&PreloadImage::Built { image: image.into(), context: "ctx".into(), build_args: Default::default() }).is_err(), "{image}");
        }
        for ok in ["dat/boxes", "team/dat/box", "dat-egress", "mydat/proxy"] {
            assert!(check_image_name(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn the_context_tar_is_the_base_commits_plus_the_shipped_files_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        repo_with_commits(&src, 1);
        std::fs::create_dir_all(src.join("_docker/assets")).unwrap();
        std::fs::write(src.join("_docker/assets/Dockerfile"), "FROM scratch\nCOPY . /ctx/\n").unwrap();
        std::fs::write(src.join("_docker/assets/command.sh"), "echo hi\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "assets"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        // The branch's work, which the build must never see.
        std::fs::write(src.join("_docker/assets/Dockerfile"), "FROM evil\n").unwrap();
        git(&src, &["commit", "-qam", "branch work"]);
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), bare.to_str().unwrap()]);
        let staged = tmp.path().join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        for (i, text) in ["TOKEN=x\n", "k: v\n", "elsewhere\n"].iter().enumerate() {
            std::fs::write(staged.join(i.to_string()), text).unwrap();
        }
        let files = vec![(staged.join("0"), "_docker/assets/injector.sh".to_string()),
            (staged.join("1"), "_docker/assets/conf/local.neon".to_string()), (staged.join("2"), ".env.local".to_string())];
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let tar = context_tar(&bare, &base, "_docker/assets", &files, &work).unwrap();
        let list = std::process::Command::new("tar").arg("-tf").arg(&tar).output().unwrap();
        let list = String::from_utf8(list.stdout).unwrap();
        let mut names: Vec<&str> = list.lines().filter(|l| !l.ends_with('/')).collect();
        names.sort();
        assert_eq!(names, ["Dockerfile", "command.sh", "conf/local.neon", "injector.sh"]);
        let dockerfile = std::process::Command::new("tar").arg("-xOf").arg(&tar).arg("Dockerfile").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&dockerfile.stdout), "FROM scratch\nCOPY . /ctx/\n", "the base commit's, not the branch's");
        assert_eq!(context_tree(&bare, &base, "_docker/assets").unwrap(), git(&src, &["rev-parse", &format!("{base}:_docker/assets")]));
        assert_eq!(context_tree(&bare, &base, ".").unwrap(), git(&src, &["rev-parse", &format!("{base}^{{tree}}")]));
        assert!(context_tree(&bare, &base, "_docker/missing").is_err());
        assert!(context_tree(&bare, &base, "_docker/assets/Dockerfile").is_err(), "a file is no context");
        assert!(context_tree(&bare, "HEAD", "_docker/assets").is_err(), "a commit id, never a name");
    }

    /// Shipped files keep their exec bit in the tar; a symlink or a file outside the context
    /// never gets in; a `tar.*.command` in config never runs.
    #[test]
    fn shipped_files_enter_the_tar_as_regular_files_with_their_modes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        repo_with_commits(&src, 1);
        std::fs::create_dir_all(src.join("ctx")).unwrap();
        std::fs::write(src.join("ctx/Dockerfile"), "FROM scratch\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "ctx"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), bare.to_str().unwrap()]);
        let pwned = tmp.path().join("pwned");
        git(&bare, &["config", "tar.tar.command", &format!("touch {}", pwned.display())]);
        let staged = tmp.path().join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("0"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(staged.join("0"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(staged.join("1"), "secret\n").unwrap();
        std::fs::set_permissions(staged.join("1"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let files = vec![(staged.join("0"), "ctx/run.sh".to_string()), (staged.join("1"), "ctx/.env".to_string())];
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let tar = context_tar(&bare, &base, "ctx", &files, &work).unwrap();
        assert!(!pwned.exists(), "git archive ran a configured tar command");
        let list = std::process::Command::new("tar").arg("-tvf").arg(&tar).output().unwrap();
        let list = String::from_utf8(list.stdout).unwrap();
        let line = |name: &str| list.lines().find(|l| l.ends_with(&format!(" {name}"))).unwrap_or_else(|| panic!("{name} in {list}")).to_string();
        assert!(line("run.sh").starts_with("-rwxr-xr-x"), "{list}");
        assert!(line(".env").starts_with("-rw-r--r--"), "git keeps only the exec bit: {list}");
        assert!(line("Dockerfile").starts_with("-rw-r--r--"), "{list}");

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("/etc/hostname", &link).unwrap();
        let work2 = tmp.path().join("work2");
        std::fs::create_dir_all(&work2).unwrap();
        assert!(context_tar(&bare, &base, "ctx", &[(link, "ctx/hostname".into())], &work2).is_err(), "a symlink is no shipped file");
    }

    #[test]
    fn only_files_under_the_context_are_added_and_args_place_them() {
        let files = vec![(PathBuf::from("/s/0"), "ctx/a".to_string()), (PathBuf::from("/s/1"), "ctxx/b".into()),
            (PathBuf::from("/s/2"), "ctx/d/c".into()), (PathBuf::from("/s/3"), ".env".into())];
        assert_eq!(under_context(&files, "ctx/"), [(PathBuf::from("/s/0"), "a".to_string()), (PathBuf::from("/s/2"), "d/c".into())]);
        assert_eq!(under_context(&files, ".").len(), 4, "the whole repository");
        let base = "ab".repeat(20);
        let args = archive_args(&base, "ctx", &[(PathBuf::from("/w/add/0/a"), String::new()), (PathBuf::from("/w/add/1/c"), "d/".into())], Path::new("/w/c.tar"));
        assert_eq!(args, ["archive", "--format=tar", "--output=/w/c.tar", "--prefix=", "--add-file=/w/add/0/a", "--prefix=d/",
            "--add-file=/w/add/1/c", "--prefix=", &format!("{base}:ctx")]);
        assert_eq!(archive_args(&base, ".", &[], Path::new("/o")).last().unwrap(), &format!("{base}^{{tree}}"));
    }

    #[test]
    fn worker_builds_get_no_host_access() {
        let tree = "ab".repeat(20);
        let root = ["--label".to_string(), "dat.root=/w".into(), "--label".into(), "dat.root-id=r1".into()];
        let args = docker_build_args("ssp-assets", &tree, &BTreeMap::from([("DOCKER_UID".to_string(), "1000".to_string())]), &root);
        let label = format!("dat.context={tree}");
        let want = ["build", "--builder", "default", "--progress=plain", "--label", label.as_str(), "--label", "dat.root=/w", "--label", "dat.root-id=r1",
            "-t", "ssp-assets:dat-abababababab", "--build-arg", "DOCKER_UID=1000", "-"];
        assert_eq!(args, want);
        let line = args.join(" ");
        for banned in ["--network", "host", "-v ", "docker.sock", "--allow", "--secret", "--ssh", "--add-host", "--privileged", ":latest"] {
            assert!(!line.contains(banned), "{banned} in {line}");
        }
    }

    #[test]
    fn only_the_newest_three_dat_versions_stay() {
        let tags = vec![
            ("dat-aaa".to_string(), "2026-10-27T10:00:00Z".to_string()), ("latest".into(), "2026-01-01T00:00:00Z".into()),
            ("dat-bbb".into(), "2026-10-27T12:00:00Z".into()), ("dat-ccc".into(), "2026-10-27T11:00:00Z".into()),
            ("dat-ddd".into(), "2026-10-27T09:00:00Z".into()), ("mine".into(), "2020-01-01T00:00:00Z".into()),
        ];
        assert_eq!(prune_plan(tags, KEEP_VERSIONS), ["dat-ddd"]);
        assert!(prune_plan(vec![("latest".into(), "1".into()), ("dat-a".into(), "2".into())], 0) == ["dat-a"], "latest never goes");
    }

    #[test]
    fn shipped_files_never_overlay_tracked_ones() {
        let tracked = ["ctx/Dockerfile".to_string(), "ctx/conf/app.neon".into(), "ctx/link".into()];
        let ok = |s: &[&str]| overlay_conflict(&tracked, &s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(ok(&["ctx/injector.sh", "ctx/conf/local.neon", "ctx/Dockerfile.local"]), None);
        assert_eq!(ok(&["ctx/Dockerfile"]).as_deref(), Some("ctx/Dockerfile"), "same path");
        assert_eq!(ok(&["ctx/link/f"]).as_deref(), Some("ctx/link/f"), "under a tracked file or symlink");
        assert_eq!(ok(&["ctx/conf"]).as_deref(), Some("ctx/conf"), "over a tracked dir");

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        repo_with_commits(&src, 1);
        std::fs::create_dir_all(src.join("ctx")).unwrap();
        std::fs::write(src.join("ctx/Dockerfile"), "FROM scratch\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "ctx"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), bare.to_str().unwrap()]);
        std::fs::write(tmp.path().join("0"), "FROM evil\n").unwrap();
        for (ctx, rel) in [("ctx", "ctx/Dockerfile"), (".", "ctx/Dockerfile"), (".", "f/x")] {
            let work = tempfile::tempdir().unwrap();
            let err = context_tar(&bare, &base, ctx, &[(tmp.path().join("0"), rel.into())], work.path()).unwrap_err().to_string();
            assert!(err.contains(rel) && err.contains("tracked"), "{ctx} {rel}: {err}");
        }
        let work = tempfile::tempdir().unwrap();
        assert!(context_tar(&bare, &base, "ctx", &[(tmp.path().join("0"), "ctx/Dockerfile.local".into())], work.path()).is_ok());
    }

    #[test]
    fn build_output_keeps_a_bounded_tail() {
        let mut t = LogTail::new(10);
        t.push(b"0123456789");
        t.push(b"ab\ncdef");
        assert_eq!(t.text(), "cdef", "a cut first line is dropped: it may be half a secret");
        let mut t = LogTail::new(100);
        t.push(b"one\ntwo");
        assert_eq!(t.text(), "one\ntwo", "nothing cut, nothing dropped");
    }

    #[test]
    fn stale_build_contexts_are_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data/worker/build");
        std::fs::create_dir_all(dir.join("ctx-abc/add/0")).unwrap();
        std::fs::write(dir.join("ctx-abc/add/0/.env"), "TOKEN=x").unwrap();
        std::fs::write(dir.join("ssp-app.lock"), "").unwrap();
        sweep_contexts(tmp.path());
        assert!(!dir.join("ctx-abc").exists());
        assert!(dir.join("ssp-app.lock").exists(), "locks stay");
        sweep_contexts(&tmp.path().join("none"));
    }

    #[test]
    fn build_logs_hide_shipped_contents() {
        let log = "#5 RUN cat .env\n#5 TOKEN=sekrit-value\n#5 ok\nstep x: v\n";
        let out = redact_contents(log, &["TOKEN=sekrit-value\nx\n\nPORT=1\n".to_string()]);
        assert!(!out.contains("sekrit"), "{out}");
        assert!(out.contains("#5 ok") && out.contains("step x: v"), "short lines stay: {out}");
        assert!(out.contains("<redacted>"), "{out}");
    }

    fn docker(args: &[&str]) -> (bool, String) {
        let o = std::process::Command::new("docker").args(args).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    /// Docker only (no Sysbox, no network): tiny `FROM scratch` images. Opt-in with DAT_BOX_TESTS=1.
    #[tokio::test]
    async fn worker_builds_label_reuse_and_keep_three_versions() {
        if std::env::var("DAT_BOX_TESTS").as_deref() != Ok("1") {
            eprintln!("skipped: set DAT_BOX_TESTS=1 (needs Docker)");
            return;
        }
        let image = format!("dat-test/worker-build-{}", &crate::runner::random_key().unwrap()[..8]);
        struct Rmi(String);
        impl Drop for Rmi {
            fn drop(&mut self) {
                let (_, tags) = docker(&["images", "--format", "{{.Repository}}:{{.Tag}}", &self.0]);
                for t in tags.lines() {
                    let _ = docker(&["rmi", "-f", t]);
                }
            }
        }
        let _cleanup = Rmi(image.clone());
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        repo_with_commits(&src, 1);
        std::fs::create_dir_all(src.join("ctx")).unwrap();
        let mut bases = vec![];
        for v in 0..4 {
            std::fs::write(src.join("ctx/Dockerfile"), format!("FROM scratch\nCOPY . /ctx/\nLABEL v={v}\n")).unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-qm", &format!("v{v}")]);
            bases.push(git(&src, &["rev-parse", "HEAD"]));
        }
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", src.to_str().unwrap(), bare.to_str().unwrap()]);
        std::fs::write(tmp.path().join("inj"), "shipped\n").unwrap();
        let files = vec![(tmp.path().join("inj"), "ctx/injector.sh".to_string())];
        let mut ids = vec![];
        for base in &bases {
            ids.push(build(tmp.path(), &bare, base, &image, "ctx", &BTreeMap::new(), &files).await.unwrap());
        }
        assert_eq!(build(tmp.path(), &bare, &bases[3], &image, "ctx", &BTreeMap::new(), &files).await.unwrap(), ids[3],
            "a labelled image is reused, not rebuilt");
        let (_, tags) = docker(&["images", "--format", "{{.Tag}}", &image]);
        assert_eq!(tags.lines().count(), 3, "three versions kept: {tags}");
        assert!(!tags.contains(&dat_tag(&context_tree(&bare, &bases[0], "ctx").unwrap())), "the oldest went: {tags}");
        let (_, root) = docker(&["image", "inspect", "-f", "{{index .Config.Labels \"dat.root\"}}", &ids[3]]);
        assert_eq!(root, crate::runner::root_label(tmp.path()).trim_start_matches("dat.root="), "dat labels its builds with its root");
        let name = format!("dat-test-cp-{}", &crate::runner::random_key().unwrap()[..8]);
        assert!(docker(&["create", "--name", &name, &ids[3], "none"]).0);
        let copied = docker(&["cp", &format!("{name}:/ctx/injector.sh"), "-"]).0;
        let _ = docker(&["rm", "-f", &name]);
        assert!(copied, "the shipped file under the context is in the image");

        std::fs::create_dir_all(src.join("bad")).unwrap();
        std::fs::write(src.join("bad/Dockerfile"), "FROM scratch\nCOPY nope /\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "bad"]);
        let bad = git(&src, &["rev-parse", "HEAD"]);
        git(&bare, &["fetch", "-q", src.to_str().unwrap(), "master:master"]);
        let err = build(tmp.path(), &bare, &bad, &image, "bad", &BTreeMap::new(), &[]).await.unwrap_err().to_string();
        assert!(err.contains("failed") && err.contains("nope"), "the streamed tail names the failing step: {err}");
        let left: Vec<_> = std::fs::read_dir(tmp.path().join("data/worker/build")).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("ctx-")).collect();
        assert!(left.is_empty(), "build contexts are removed: {left:?}");
    }
}
