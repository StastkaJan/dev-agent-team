//! `dat worker setup <name>` (spec §9), run on the laptop. It checks the worker over its shell,
//! copies this dat there when the versions differ (same arch only), builds dat's images there,
//! and only then (re)starts the daemon: each context goes over the owner's shell to `dat worker
//! setup-image`, never over the RPC, whose laptops may build no image the worker host runs
//! (§11a). An image that fails to build leaves the old daemon running. It never runs `sudo`;
//! it prints the fixes that need it.

use super::client::{transport_secrets, Group, ToolConn};
use super::status::{WorkerStatus, SETUP_IMAGES};
use crate::profile::{self, Profile, Worker};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// One image's build context, as the tar a worker builds it from (`dat.setup=<digest>`).
pub struct Context {
    pub image: String,
    pub tar: Vec<u8>,
    pub digest: String,
}

/// A ustar archive of plain files, reproducible: uid 0, mtime 0, entries in the given order.
/// Names are at most 99 bytes.
pub fn ustar(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    fn octal(h: &mut [u8], at: usize, len: usize, v: u64) {
        let s = format!("{v:0w$o}\0", w = len - 1);
        h[at..at + len].copy_from_slice(s.as_bytes());
    }
    let mut out = Vec::new();
    for (name, mode, data) in files {
        assert!(name.len() < 100, "tar name {name} is too long");
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h, 100, 8, u64::from(*mode));
        octal(&mut h, 108, 8, 0);
        octal(&mut h, 116, 8, 0);
        octal(&mut h, 124, 12, data.len() as u64);
        octal(&mut h, 136, 12, 0);
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// The glibc of the prebuilt images' runtime: Debian bookworm, the `FROM debian:bookworm-slim` of
/// images/mcp/prebuilt.Dockerfile and images/proxy/prebuilt.Dockerfile (keep them in step).
pub const PREBUILT_GLIBC: super::elf::Glibc = super::elf::Glibc::new(2, 36);

/// The newest of `candidates` that is a file (by mtime; on a tie the first).
fn newest(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for p in candidates {
        let Some(t) = std::fs::metadata(&p).ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()) else { continue };
        if best.as_ref().is_none_or(|(b, _)| t > *b) {
            best = Some((t, p));
        }
    }
    best.map(|(_, p)| p)
}

/// This laptop's `bin` for setup image dir `images/<dir>`: beside the Dockerfile of a deb/rpm
/// install; else the newer of the static build (`scripts/build-static.sh`, target/static) and
/// the one beside dat, so neither a stale static build nor a stale one beside dat wins.
fn laptop_binary(root: &Path, dir: &str, bin: &str) -> Result<PathBuf> {
    let own = root.join("images").join(dir).join(bin);
    if own.is_file() {
        return Ok(own);
    }
    let beside = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join(bin)));
    newest([Some(root.join("target/static").join(bin)), beside].into_iter().flatten()).with_context(|| {
        format!("no {bin} binary in images/{dir}, target/static or beside dat: build static ones with `scripts/build-static.sh`")
    })
}

/// This laptop's dat-proxy binary (`laptop_binary`).
pub fn proxy_binary(root: &Path) -> Result<PathBuf> {
    laptop_binary(root, "proxy", "dat-proxy")
}

/// This laptop's dat-mcp binary (`laptop_binary`).
pub fn mcp_binary(root: &Path) -> Result<PathBuf> {
    laptop_binary(root, "mcp", "dat-mcp")
}

/// The binary a prebuilt image's context carries, refused when it needs a newer glibc than
/// the image has (`PREBUILT_GLIBC`): it wouldn't start there. One that isn't an ELF this can
/// read is left to the build.
pub fn prebuilt_binary(root: &Path, image: &str) -> Result<PathBuf> {
    let bin = match image {
        "dat/mcp" => mcp_binary(root),
        _ => proxy_binary(root),
    }?;
    check_glibc(&bin, image)?;
    Ok(bin)
}

fn check_glibc(bin: &Path, image: &str) -> Result<()> {
    if let Ok(Some(need)) = super::elf::glibc_needed(bin) {
        ensure!(need <= PREBUILT_GLIBC, "{} needs glibc {need}, but the {image} image runs Debian bookworm (glibc {PREBUILT_GLIBC}): \
            build static binaries with `scripts/build-static.sh`", bin.display());
    }
    Ok(())
}

/// The build context of setup image `image` from this checkout's `images/`. The prebuilt
/// images (dat/proxy, dat/mcp) get their prebuilt Dockerfile and `bin`, since the worker has
/// no Rust sources.
pub fn context_for(root: &Path, image: &str, bin: &Path) -> Result<Context> {
    let read = |p: &str| std::fs::read(root.join(p)).with_context(|| p.to_string());
    let tar = match image {
        "dat/box" => ustar(&[("Dockerfile", 0o644, &read("images/box/Dockerfile")?)]),
        "dat/egress" => ustar(&[("Dockerfile", 0o644, &read("images/egress/Dockerfile")?)]),
        "dat/agent-base" => ustar(&[
            ("Dockerfile", 0o644, &read("images/agent-base/Dockerfile")?),
            ("dat-box", 0o755, &read("images/agent-base/dat-box")?),
        ]),
        "dat/agent-playwright" => ustar(&[("Dockerfile", 0o644, &read("images/agent-playwright/Dockerfile")?),
            ("browser.mjs", 0o644, &read("images/agent-playwright/browser.mjs")?), ("browser.test.mjs", 0o644, &read("images/agent-playwright/browser.test.mjs")?)]),
        "dat/proxy" => {
            let bin = std::fs::read(bin).with_context(|| bin.display().to_string())?;
            ustar(&[("Dockerfile", 0o644, &read("images/proxy/prebuilt.Dockerfile")?), ("dat-proxy", 0o755, &bin)])
        }
        "dat/mcp" => {
            let bin = std::fs::read(bin).with_context(|| bin.display().to_string())?;
            ustar(&[("Dockerfile", 0o644, &read("images/mcp/prebuilt.Dockerfile")?), ("dat-mcp", 0o755, &bin)])
        }
        other => bail!("{other} is not one of dat's images"),
    };
    Ok(Context { image: image.into(), digest: crate::worker::digest(&tar), tar })
}

/// `s` as one shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A path as one shell word that still expands a leading `~/` (the caller's home) there:
/// `~/bin/dat` → `~/'bin/dat'`. Any other path is quoted whole.
pub fn shell_path(s: &str) -> String {
    match s.strip_prefix("~/") {
        Some(rest) if !rest.is_empty() => format!("~/{}", shell_quote(rest)),
        _ => shell_quote(s),
    }
}

const SHELL_TIMEOUT: Duration = Duration::from_secs(60);
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
/// Connecting may start a daemon, which can take 90 s to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);

/// What setup does about dat's images on the worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ImageMode {
    /// Build each image that is missing or whose `dat.setup` label isn't this laptop's context.
    #[default]
    Build,
    /// Only report them; never build (a worker sharing this machine's Docker keeps its images).
    Check,
}

#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub restart: bool,
    pub systemd: bool,
    pub images: ImageMode,
}

/// What `dat worker setup-labels` reports on the worker: Docker's version and the `dat.setup`
/// label of each of dat's images present ("" for none), as the daemon's status reports them.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Labels {
    pub docker: Option<String>,
    pub images: std::collections::BTreeMap<String, String>,
}

impl Labels {
    /// On the worker, with `docker` from PATH (as `setup-image` builds with it).
    pub async fn gather(root: &Path) -> Labels {
        let f = super::status::gather(Some("docker"), root).await;
        Labels { docker: f.docker, images: f.setup_labels }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// The script that runs `dat worker setup-labels` on the worker. `root` goes in unquoted, as
/// in the probe; `dat` is quoted (`shell_path`).
pub fn labels_script(dat: &str, root: &str) -> String {
    format!("{} --root {root} worker setup-labels", shell_path(dat))
}

/// What the probe script learned about the worker.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub os: String,
    pub arch: String,
    pub home: String,
    /// `command -v <dat>`, resolved.
    pub dat_path: Option<String>,
    /// Its `--version`, without the `dat ` prefix.
    pub dat_version: Option<String>,
    /// The worker root, resolved; `None` before it exists.
    pub root: Option<String>,
    /// The daemon's socket exists (a daemon may run).
    pub socket: bool,
    /// `$HOME` resolved (`/home` may be a link to `/var/home`), as `dat_path` is.
    pub home_real: Option<String>,
}

/// Eight lines; `-` for what isn't there. `root` goes in unquoted: it passed `Worker::check`,
/// and a `~/…` root must expand. `dat` is quoted here (`shell_path`).
pub fn probe_script(dat: &str, root: &str) -> String {
    let d = shell_path(dat);
    format!("uname -s; uname -m; echo \"$HOME\"; \
        p=$(command -v {d} 2>/dev/null) && readlink -f \"$p\" || echo -; \
        v=$({d} --version 2>/dev/null) && echo \"$v\" | head -n 1 || echo -; \
        (cd {root} 2>/dev/null && pwd -P) || echo -; \
        test -S {root}/data/worker/daemon.sock && echo socket || echo -; \
        (cd \"$HOME\" 2>/dev/null && pwd -P) || echo -")
}

pub fn parse_probe(out: &str) -> Result<Probe> {
    let l: Vec<&str> = out.lines().map(str::trim).collect();
    ensure!(l.len() == 8, "the worker answered {} lines where 8 were expected: does its login shell print something for ssh commands?", l.len());
    let opt = |s: &str| (s != "-" && !s.is_empty()).then(|| s.to_string());
    Ok(Probe {
        os: l[0].into(), arch: l[1].into(), home: l[2].into(), dat_path: opt(l[3]),
        dat_version: opt(l[4]).map(|v| v.strip_prefix("dat ").unwrap_or(&v).to_string()),
        root: opt(l[5]), socket: l[6] == "socket", home_real: opt(l[7]),
    })
}

#[derive(Debug, PartialEq)]
pub enum DatPlan {
    UpToDate,
    /// Copy this laptop's dat to this path on the worker.
    Copy(String),
    /// Setup can't; the text says what to do.
    Refuse(String),
}

/// dat at `version` on the worker: copied only for the same `arch`, and only to
/// `~/.local/bin/dat` or under the worker root (spec §9). A dat found in `~/.local/bin` (as
/// `$HOME` reads or resolved, since `dat_path` is resolved) is replaced by a copy at
/// `~/.local/bin/dat` itself, never at what a link there points to.
pub fn plan_dat(p: &Probe, version: &str, arch: &str, exe: &str) -> DatPlan {
    if p.dat_version.as_deref() == Some(version) {
        return DatPlan::UpToDate;
    }
    let have = p.dat_version.as_deref().map_or("no dat".to_string(), |v| format!("dat {v}"));
    if p.arch != arch {
        return DatPlan::Refuse(format!("the worker has {have} and is {}, this laptop's dat {version} is {arch}: install dat {version} for {} on the worker yourself", p.arch, p.arch));
    }
    if !p.home.starts_with('/') {
        return DatPlan::Refuse("the worker's $HOME is not set for ssh commands, so setup has nowhere to put dat".into());
    }
    let bin = |home: &str| format!("{}/.local/bin/", home.trim_end_matches('/'));
    let local_dat = format!("{}dat", bin(&p.home));
    let in_local_bin = |path: &str| [Some(&p.home), p.home_real.as_ref()].into_iter().flatten().any(|h| path.starts_with(&bin(h)));
    let under_root = |path: &str| p.root.as_ref().is_some_and(|r| path.starts_with(&format!("{}/", r.trim_end_matches('/'))));
    match &p.dat_path {
        None => DatPlan::Copy(local_dat),
        Some(path) if in_local_bin(path) => DatPlan::Copy(local_dat),
        Some(path) if under_root(path) => DatPlan::Copy(path.clone()),
        Some(path) => DatPlan::Refuse(format!("the worker has {have} at {path}, outside ~/.local/bin and the worker root, so setup doesn't replace it: \
            install dat {version} there yourself (this laptop's is {exe})")),
    }
}

/// What the worker's running daemon answered before setup touched it.
#[derive(Debug, Clone, PartialEq)]
pub enum Daemon {
    Answered { version: String, ops: usize },
    /// No status answer: an older dat (another protocol, or no `status`), or a stuck daemon.
    Silent,
}

#[derive(Debug, PartialEq)]
pub enum DaemonPlan {
    Keep,
    Stop,
    /// Stale but busy or silent: it keeps running; the text says how to restart it.
    Warn(String),
}

/// Whether setup stops the worker's running daemon, so that the next connection starts the
/// worker's dat. `asked` is `None` with `--restart`, which always stops it. Otherwise a daemon
/// that runs another dat than `here` (the worker's dat now), predates a `copied` dat, or can't
/// answer is stopped when idle; a busy or silent one is left running, with the advice.
pub fn daemon_plan(name: &str, here: &str, copied: bool, asked: Option<&Daemon>) -> DaemonPlan {
    let restart = format!("`dat worker setup {name} --restart` restarts it (its running ops fail, and their laptops redo those jobs)");
    match asked {
        None => DaemonPlan::Stop,
        Some(Daemon::Answered { version, ops }) if copied || version != here => match ops {
            0 => DaemonPlan::Stop,
            n => DaemonPlan::Warn(format!("the daemon still runs dat {version}, the worker's dat is now {here}, and {n} op(s) run: {restart}")),
        },
        Some(Daemon::Answered { .. }) => DaemonPlan::Keep,
        Some(Daemon::Silent) => DaemonPlan::Warn(format!("the running daemon doesn't answer dat {here} (an older dat?): {restart}")),
    }
}

/// stdin to `dest`, mode 0755, renamed into place.
pub fn copy_script(dest: &str) -> String {
    let d = shell_quote(dest);
    format!("set -e; t={d}.dat-setup.$$; mkdir -p \"$(dirname {d})\"; cat > \"$t\"; chmod 755 \"$t\"; mv -f \"$t\" {d}")
}

/// Stops the root's daemon if its pid file names one whose command line has the root.
pub fn stop_daemon_script(root: &str) -> String {
    format!("r=$(cd {root} 2>/dev/null && pwd -P) || exit 0; p=$(cat \"$r/data/worker/daemon.pid\" 2>/dev/null) || exit 0; \
        case $p in ''|*[!0-9]*) exit 0;; esac; tr '\\0' '\\n' < /proc/$p/cmdline 2>/dev/null | grep -qxF -- \"$r\" || exit 0; \
        kill \"$p\"; for i in 1 2 3 4 5 6 7 8 9 10; do kill -0 \"$p\" 2>/dev/null || exit 0; sleep 1; done; \
        echo 'the old daemon did not stop within 10 s' >&2; exit 1")
}

/// `Environment=DAT_WORKER_HOME=<home>` under `[Service]`, for a layout install (decision 1).
fn home_env(home: Option<&str>) -> String {
    home.map(|h| format!("Environment=DAT_WORKER_HOME={h}\n")).unwrap_or_default()
}

pub fn systemd_unit(dat: &str, root: &str, home: Option<&str>) -> String {
    let env = home_env(home);
    format!("[Unit]\nDescription=dat worker daemon for {root}\n\n[Service]\n{env}ExecStart={dat} --root {root} worker daemon\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n")
}

/// dat-worker-connector.service: wants and follows dat-worker.service, never starts the daemon itself.
pub fn connector_unit(dat: &str, root: &str, home: Option<&str>) -> String {
    let env = home_env(home);
    format!("[Unit]\nDescription=dat worker connector for {root}\nWants=dat-worker.service network-online.target\nAfter=dat-worker.service network-online.target\nStartLimitIntervalSec=0\n\n\
         [Service]\n{env}ExecStart={dat} --root {root} worker connector serve\nRestart=on-failure\nRestartSec=5\n\n\
         [Install]\nWantedBy=default.target\n")
}

/// Installs `unit` as ~/.config/systemd/user/dat-worker.service unless a different one is there.
pub fn systemd_script(unit: &str) -> String {
    format!("set -e; command -v systemctl >/dev/null || {{ echo 'no systemctl on the worker' >&2; exit 1; }}; \
        d=\"$HOME/.config/systemd/user\"; mkdir -p \"$d\"; f=\"$d/dat-worker.service\"; n=$(mktemp); printf '%s' {u} > \"$n\"; \
        if [ -e \"$f\" ] && ! cmp -s \"$n\" \"$f\"; then rm -f \"$n\"; echo \"$f exists and differs; remove it or edit it by hand\" >&2; exit 1; fi; \
        mv -f \"$n\" \"$f\"; systemctl --user daemon-reload; systemctl --user enable --now dat-worker.service", u = shell_quote(unit))
}

/// `script` in the worker's shell, its stdout; or the last lines of its stderr as the error, a
/// `command:` worker's arguments redacted. Its process group dies with it or on the timeout.
async fn sh(w: &Worker, script: &str, stdin: Option<&Path>, limit: Duration) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let argv = w.shell_argv(script).context("this worker's `command:` gives setup no shell")?;
    let (prog, rest) = argv.split_first().context("empty shell command")?;
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(rest).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
    match stdin {
        Some(p) => cmd.stdin(std::fs::File::open(p)?),
        None => cmd.stdin(Stdio::null()),
    };
    let mut child = cmd.spawn().context("can't start the worker's shell")?;
    let (mut o, mut e) = (child.stdout.take().context("stdout")?, child.stderr.take().context("stderr")?);
    let mut child = Group(child);
    let run = async {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (a, b) = tokio::join!(o.read_to_end(&mut out), e.read_to_end(&mut err));
        a?;
        b?;
        let status = child.0.wait().await?;
        anyhow::Ok((status, out, err))
    };
    let (status, out, err) = tokio::time::timeout(limit, run).await.map_err(|_| anyhow!("no answer within {} s", limit.as_secs()))??;
    if !status.success() {
        let mut err = String::from_utf8_lossy(&err).into_owned();
        for s in transport_secrets(w) {
            err = crate::runner::redact(&err, &s);
        }
        let err = super::cli::clean(&err);
        let tail: Vec<&str> = err.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect();
        bail!("{} ({})", if tail.is_empty() { "failed".to_string() } else { tail.join(" / ") }, status);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The steps as they happen; `ok` turns false at the first `fail`.
struct Steps<'a> {
    emit: &'a mut dyn FnMut(Value),
    ok: bool,
}

impl Steps<'_> {
    fn put(&mut self, step: &str, state: &str, detail: &str) {
        if state == "fail" {
            self.ok = false;
        }
        (self.emit)(json!({"step": step, "state": state, "detail": detail}));
    }
    fn run(&mut self, step: &str, d: &str) { self.put(step, "run", d) }
    fn ok(&mut self, step: &str, d: &str) { self.put(step, "ok", d) }
    fn warn(&mut self, step: &str, d: &str) { self.put(step, "warn", d) }
    fn fail(&mut self, step: &str, d: &str) { self.put(step, "fail", d) }
    fn info(&mut self, step: &str, d: &str) { self.put(step, "info", d) }
}

/// A path a unit file's `ExecStart=` takes as one word.
fn unit_word(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'))
}

/// Step 3 of `run`: each of dat's images that is missing or not built from this laptop's
/// context is built (or, with `--images check`, reported). The labels come from the worker's
/// shell (`setup-labels`), not from its daemon, which may be about to restart. False when an
/// image that runs are judged by (`stale::expected`) couldn't be checked or built: the daemon
/// then stays as it is. One this laptop has no context for fails its step but doesn't count.
async fn images(s: &mut Steps<'_>, root: &Path, w: &Worker, name: &str, dat: &str, probe: &Probe, opts: &Opts) -> bool {
    let judged = super::stale::expected(root, name);
    let labels = sh(w, &labels_script(dat, &w.root), None, SHELL_TIMEOUT).await
        .and_then(|o| serde_json::from_str::<Labels>(o.trim()).context("an answer setup can't read"));
    let labels = match labels {
        Ok(l) => l,
        Err(e) => {
            s.fail("images", &format!("couldn't read the worker's images: {e:#}"));
            return judged.is_empty();
        }
    };
    if !labels.docker.as_deref().is_some_and(crate::runner::docker_supported) {
        s.fail("images", "skipped: Docker isn't usable on the worker (see below)");
        return judged.is_empty();
    }
    let mut ok = true;
    for image in SETUP_IMAGES {
        let step = format!("image {image}");
        let prebuilt = super::stale::PREBUILT.contains(image);
        let ctx = if prebuilt && probe.arch != std::env::consts::ARCH {
            let (bin, src) = match *image {
                "dat/mcp" => ("dat-mcp", "images/mcp/Dockerfile"),
                _ => ("dat-proxy", "images/proxy/Dockerfile"),
            };
            Err(anyhow!("this laptop's {bin} is {}, the worker is {}: build {image} there from a dat checkout \
                (`docker build -f {src} -t {image} .`)", std::env::consts::ARCH, probe.arch))
        } else {
            let bin = if prebuilt { prebuilt_binary(root, image) } else { Ok(PathBuf::new()) };
            bin.and_then(|bin| context_for(root, image, &bin))
        };
        let ctx = match ctx {
            Ok(c) => c,
            Err(e) => {
                s.fail(&step, &format!("{e:#}"));
                ok &= !judged.contains_key(*image);
                continue;
            }
        };
        // Serve judges a prebuilt image by the digest setup last built from (`stale::prebuilt_digest`).
        let digest = ctx.digest.clone();
        let done = |s: &mut Steps<'_>, detail: &str| {
            if prebuilt {
                super::stale::record_prebuilt_digest(root, name, image, &digest);
            }
            s.ok(&step, detail);
        };
        let label = labels.images.get(*image);
        if label.is_some_and(|l| *l == ctx.digest) {
            done(s, "up to date");
            continue;
        }
        let what = if label.is_some() { "out of date" } else { "missing" };
        if opts.images == ImageMode::Check {
            s.warn(&step, &format!("{what}: `dat worker setup {name} --images build` builds it"));
            continue;
        }
        s.run(&step, &format!("{what}: building on the worker ({} KiB context)", ctx.tar.len() >> 10));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let build = async move {
            let log = |l: &str| {
                let _ = tx.send(l.to_string());
            };
            build_on(w, &ctx, &log).await
            // `tx` goes here, which ends the forwarding below.
        };
        let emit = &mut s.emit;
        let forward = async {
            while let Some(l) = rx.recv().await {
                emit(json!({"log": l}));
            }
        };
        let (built, ()) = tokio::join!(build, forward);
        match built {
            Ok(()) => done(s, "built"),
            Err(e) => {
                s.fail(&step, &format!("{e:#}"));
                ok &= !judged.contains_key(*image);
            }
        }
    }
    ok
}

/// `dat worker setup <name>`, each step to `emit` as `{"step", "state", "detail"}` and build
/// output as `{"log"}`; true when no step failed.
pub async fn run(root: &Path, p: &Profile, name: &str, opts: &Opts, emit: &mut dyn FnMut(Value)) -> Result<bool> {
    let w = p.workers.get(name).with_context(|| format!("unknown worker {name}: `dat worker list`"))?;
    let mut s = Steps { emit, ok: true };
    if w.paired.is_some() {
        s.fail("shell", &format!("{name} is a paired worker: set it up on that machine with `dat worker setup --local`"));
        return Ok(false);
    }
    if let Err(e) = w.check(name) {
        s.fail("shell", &format!("{e:#}"));
        return Ok(false);
    }
    let here = super::version();
    let client = super::client_id(root);
    let probe_now = || async { sh(w, &probe_script(&dat_of(w), &w.root), None, SHELL_TIMEOUT).await.and_then(|o| parse_probe(&o)) };
    // 1. A shell on the worker.
    if w.worker_dat().is_none() {
        s.fail("shell", "this worker's `command:` has no `dat … worker rpc` in it, so setup can't run commands there: set it up by hand (docs/MANUAL.md, LAN workers)");
        return Ok(false);
    }
    let dat = dat_of(w);
    s.run("shell", "probing the worker");
    let probe = match probe_now().await {
        Ok(pr) => pr,
        Err(e) => {
            let fix = match w.ssh_args() {
                Some(t) => format!("check `ssh {t} true` works without a password (`ssh-copy-id {t}`)"),
                None => "check that the worker's `command:` works without a prompt".into(),
            };
            s.fail("shell", &format!("{e:#}; {fix}"));
            return Ok(false);
        }
    };
    if probe.os != "Linux" {
        s.fail("shell", &format!("workers run Linux; this one runs {}", probe.os));
        return Ok(false);
    }
    s.ok("shell", &format!("{} {}", probe.os, probe.arch));
    // 2. dat at this laptop's version.
    let exe = std::env::current_exe()?;
    let mut copied = false;
    match plan_dat(&probe, here, std::env::consts::ARCH, &exe.display().to_string()) {
        DatPlan::UpToDate => s.ok("dat", &format!("dat {here} at {}", probe.dat_path.as_deref().unwrap_or("?"))),
        DatPlan::Refuse(why) => {
            s.fail("dat", &why);
            return Ok(false);
        }
        DatPlan::Copy(dest) => {
            s.run("dat", &format!("copying dat {here} to {dest}"));
            if let Err(e) = sh(w, &copy_script(&dest), Some(&exe), COPY_TIMEOUT).await {
                s.fail("dat", &format!("copying to {dest} failed: {e:#}"));
                return Ok(false);
            }
            let again = match probe_now().await {
                Ok(a) => a,
                Err(e) => {
                    s.fail("dat", &format!("copied dat to {dest}, but the worker's shell stopped answering: {e:#}"));
                    return Ok(false);
                }
            };
            if again.dat_version.as_deref() != Some(here) {
                s.fail("dat", &format!("copied dat to {dest}, but `{dat}` on the worker is still {}: put ~/.local/bin on the PATH of ssh commands \
                    (in ~/.bashrc, above its interactive check), or set the worker's `command:` to the full path",
                    again.dat_version.as_deref().map_or("missing".to_string(), |v| format!("dat {v}"))));
                return Ok(false);
            }
            copied = true;
            s.ok("dat", &format!("dat {here} copied to {dest}"));
        }
    }
    // 3. dat's images, built on the worker from this laptop's contexts, piped over the
    // owner's shell (`build_on`), never over the RPC (§11a). They come before the daemon
    // restarts: a run must never start on the new daemon while its images are still old.
    let images_ok = images(&mut s, root, w, name, &dat, &probe, opts).await;
    // 4. The daemon runs the worker's dat: one that runs another (dat was just copied, or a
    // package upgrade replaced it underneath) or can't answer status (an older dat) is
    // restarted, but only once every image built.
    if probe.socket {
        let asked = if opts.restart { None } else {
            let a = tokio::time::timeout(Duration::from_secs(30), async {
                let mut c = ToolConn::connect(root, name, w, &client).await?;
                c.status(&Default::default()).await
            }).await;
            Some(match a {
                Ok(Ok(cap)) => Daemon::Answered { version: cap.version, ops: cap.ops },
                _ => Daemon::Silent,
            })
        };
        match daemon_plan(name, here, copied, asked.as_ref()) {
            DaemonPlan::Keep => {}
            DaemonPlan::Warn(why) => s.warn("daemon", &why),
            DaemonPlan::Stop if !images_ok => s.warn("daemon", &format!("kept the old daemon running: an image above didn't build, \
                and a new daemon would run jobs in old images; fix that, then `dat worker setup {name}{}` again",
                if opts.restart { " --restart" } else { "" })),
            DaemonPlan::Stop => match sh(w, &stop_daemon_script(&w.root), None, SHELL_TIMEOUT).await {
                Ok(_) => s.ok("daemon", "stopped the old daemon"),
                Err(e) => s.warn("daemon", &format!("couldn't stop the old daemon: {e:#}")),
            },
        }
    }
    s.run("daemon", "connecting (this starts the daemon if it isn't running)");
    let mut conn = match tokio::time::timeout(CONNECT_TIMEOUT, ToolConn::connect(root, name, w, &client)).await {
        Err(_) => {
            s.fail("daemon", &format!("no handshake within {} s; see data/worker/daemon.log in the worker root", CONNECT_TIMEOUT.as_secs()));
            return Ok(false);
        }
        Ok(Err(e)) => {
            s.fail("daemon", &format!("{e:#}"));
            return Ok(false);
        }
        Ok(Ok(c)) => c,
    };
    s.ok("daemon", &format!("running; {} ms round trip", conn.rtt.as_millis()));
    // 5. The worker's own checks (its images were reported above).
    let (args, own) = super::status::laptop_needs(root, p);
    let cap = match tokio::time::timeout(CONNECT_TIMEOUT, conn.status(&args)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            s.fail("status", &format!("{e:#}"));
            return Ok(false);
        }
        Err(_) => {
            s.fail("status", &format!("no answer within {} s", CONNECT_TIMEOUT.as_secs()));
            return Ok(false);
        }
    };
    for c in cap.checks.iter().filter(|c| !c.name.starts_with("Image ")) {
        s.put(&c.name, if !c.ok { "fail" } else if c.warn { "warn" } else { "ok" }, &c.detail);
    }
    // 6. A systemd user unit, if asked for.
    if opts.systemd {
        match probe_now().await {
            Err(e) => s.fail("systemd", &format!("the worker's shell stopped answering: {e:#}")),
            Ok(now) => match (now.dat_path, now.root) {
                (Some(d), Some(r)) if unit_word(&d) && unit_word(&r) => match sh(w, &systemd_script(&systemd_unit(&d, &r, None)), None, SHELL_TIMEOUT).await {
                    Ok(_) => s.ok("systemd", "dat-worker.service enabled; `loginctl enable-linger` on the worker keeps it running after you log out"),
                    Err(e) => s.fail("systemd", &format!("{e:#}")),
                },
                _ => s.fail("systemd", "dat's or the root's path has characters a unit file can't take; write the unit by hand"),
            },
        }
    } else {
        s.info("systemd", &format!("optional: `dat worker setup {name} --systemd` runs the daemon as a systemd user unit; \
            `loginctl enable-linger` on the worker keeps it running after you log out"));
    }
    // 7. Where the worker stands now.
    let mut cap = match tokio::time::timeout(CONNECT_TIMEOUT, conn.status(&args)).await {
        Ok(Ok(c)) => c,
        _ => cap,
    };
    cap.repos.extend(own);
    let mut st = WorkerStatus { name: name.into(), drain: w.drain, jobs: w.jobs, reachable: true,
        rtt_ms: Some(conn.rtt.as_millis() as u64), capacity: Some(cap), ..Default::default() };
    st.judge_images(root);
    let state = if s.ok { "ok" } else { "warn" };
    s.put("status", state, &super::status::summary(&st));
    Ok(s.ok)
}

/// The `dat` a worker's transport runs (callers check `worker_dat` first).
fn dat_of(w: &Worker) -> String {
    w.worker_dat().unwrap_or_else(|| "dat".into())
}

/// Prints one `{"step","state","detail"}` or `{"log"}` line: as is with `json`, else as text.
pub fn print_step(json: bool, v: &Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if json {
        let _ = writeln!(out, "{v}");
    } else if let Some(l) = v["log"].as_str() {
        let _ = writeln!(out, "      {}", super::cli::clean(l));
    } else {
        let tag = match v["state"].as_str() { Some("ok") => "ok  ", Some("fail") => "FIX ", Some("warn") => "warn", Some("run") => "... ", _ => "    " };
        let _ = writeln!(out, "{tag} {:<22} {}", super::cli::clean(v["step"].as_str().unwrap_or_default()),
            super::cli::clean(v["detail"].as_str().unwrap_or_default()));
    }
    let _ = out.flush();
}

/// `dat worker setup` on the terminal, or as JSON lines ending with `{"done": true, "ok": …}`
/// (with `"error"` when setup couldn't start). With `json` the exit code is 0 either way.
pub async fn run_cli(root: &Path, name: &str, json: bool, opts: Opts) -> Result<bool> {
    let mut print = |v: Value| print_step(json, &v);
    let ran = match profile::load(root, &profile::active_name(root)) {
        Ok(p) => run(root, &p, name, &opts, &mut print).await,
        Err(e) => Err(e),
    };
    match (ran, json) {
        (Ok(ok), true) => {
            println!("{}", json!({"done": true, "ok": ok}));
            Ok(true)
        }
        (Ok(ok), false) => Ok(ok),
        (Err(e), true) => {
            println!("{}", json!({"done": true, "ok": false, "error": format!("{e:#}")}));
            Ok(true)
        }
        (Err(e), false) => Err(e),
    }
}

/// A setup build over the owner's shell, at most: the worker's own build limit plus slack.
const BUILD_ON_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35 * 60);
/// Bytes of the shell's stderr a failed build quotes, at most.
const BUILD_ERR_TAIL: usize = 2048;

/// argv that builds `image` on worker `w` from a context on its stdin, through the owner's
/// shell (`Worker::shell_argv`): `<dat> --root <root> worker setup-image <image> <digest>`. The
/// root goes in unquoted, as in the probe: `Worker::check` keeps it shell-safe, and a `~/…`
/// root must expand there; so does a `~/…` dat (`shell_path`). `None` for an invalid entry or a `command:` with no `dat`.
pub fn build_argv(w: &Worker, image: &str, digest: &str) -> Option<Vec<String>> {
    w.check("setup").ok()?;
    let dat = w.worker_dat()?;
    w.shell_argv(&format!("{} --root {} worker setup-image {} {}", shell_path(&dat), w.root, shell_quote(image), shell_quote(digest)))
}

/// Builds `ctx` on worker `w` over its owner's shell, each build output line to `emit`.
/// A `command:` worker's arguments are redacted from a failure's stderr.
pub async fn build_on(w: &Worker, ctx: &Context, emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    let argv = build_argv(w, &ctx.image, &ctx.digest).context("this worker has no shell setup can use: its `command:` runs no `dat … worker rpc`")?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    build_with(cmd, ctx, &crate::worker::client::transport_secrets(w), emit).await
}

/// Runs `cmd` (a `build_argv`) with `ctx.tar` on its stdin, passing its stdout lines to `emit`.
/// It leads its own process group, killed when this is dropped or times out. A failure quotes
/// the tail of its stderr. Both the lines and the tail have `secrets` redacted.
pub async fn build_with(mut cmd: tokio::process::Command, ctx: &Context, secrets: &[String],
    emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .process_group(0).kill_on_drop(true).spawn().with_context(|| format!("can't start the build of {} on the worker", ctx.image))?;
    let (mut stdin, out, mut err) = (child.stdin.take().context("stdin")?, child.stdout.take().context("stdout")?, child.stderr.take().context("stderr")?);
    let mut child = crate::worker::client::Group(child);
    let lines = std::sync::atomic::AtomicUsize::new(0);
    let run = async {
        let send = async {
            // A worker that refuses early closes its stdin: its exit status tells why.
            let _ = stdin.write_all(&ctx.tar).await;
            drop(stdin);
        };
        let tail = async {
            let (mut tail, mut buf) = (Vec::new(), [0u8; 4096]);
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..n]);
                let cut = tail.len().saturating_sub(BUILD_ERR_TAIL);
                tail.drain(..cut);
            }
            tail
        };
        // Build output lines lose the transport's secrets too, as the stderr tail does.
        let redacted = |l: &str| emit(&secrets.iter().fold(l.to_string(), |l, s| crate::runner::redact(&l, s)));
        let (_, read, tail) = tokio::join!(send, crate::worker::images::pump(out, &redacted, &lines), tail);
        if read.is_err() {
            let _ = child.0.start_kill();
        }
        let status = child.0.wait().await?;
        anyhow::Ok((status, read, tail))
    };
    let (status, read, tail) = tokio::time::timeout(BUILD_ON_TIMEOUT, run).await
        .map_err(|_| anyhow::anyhow!("the build of {} on the worker took over {} min", ctx.image, BUILD_ON_TIMEOUT.as_secs() / 60))??;
    read.context("reading the worker's build output")?;
    if !status.success() {
        let mut text = String::from_utf8_lossy(&tail).into_owned();
        for s in secrets {
            text = crate::runner::redact(&text, s);
        }
        bail!("the build of {} on the worker failed ({status}): {}", ctx.image, text.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connector_unit_is_ordered_after_the_daemon_and_never_starts_it() {
        let u = connector_unit("/usr/bin/dat", "/home/o/dat-worker", None);
        assert!(u.contains("Wants=dat-worker.service") && u.contains("After=dat-worker.service"), "{u}");
        assert!(u.contains("ExecStart=/usr/bin/dat --root /home/o/dat-worker worker connector serve\n"), "{u}");
        assert!(u.contains("Restart=on-failure") && u.contains("WantedBy=default.target"));
    }

    #[test]
    fn setup_contexts_are_plain_reproducible_tars() {
        let files = [("Dockerfile", 0o644, b"FROM x\n".as_slice()), ("dat-proxy", 0o755, b"\x7fELF".as_slice())];
        let a = ustar(&files);
        assert_eq!(a, ustar(&files));
        assert_eq!(a.len() % 512, 0);
        let dir = tempfile::tempdir().unwrap();
        let tar = dir.path().join("c.tar");
        std::fs::write(&tar, &a).unwrap();
        let out = std::process::Command::new("tar").arg("-tvf").arg(&tar).output().unwrap();
        let list = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(list.contains("-rw-r--r--") && list.contains("Dockerfile") && list.contains("-rwxr-xr-x") && list.contains("dat-proxy"), "{list}");
        let x = std::process::Command::new("tar").arg("-xOf").arg(&tar).arg("Dockerfile").output().unwrap();
        assert_eq!(x.stdout, b"FROM x\n");
    }

    #[test]
    fn every_copy_source_of_a_setup_dockerfile_is_in_its_context() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let bin = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(bin.path(), b"proxy").unwrap();
        for image in crate::worker::status::SETUP_IMAGES {
            let tar = context_for(&root, image, bin.path()).unwrap().tar;
            let (mut names, mut off) = (Vec::new(), 0);
            while off + 512 <= tar.len() && tar[off] != 0 {
                let h = &tar[off..off + 512];
                names.push(String::from_utf8_lossy(&h[..100]).trim_end_matches('\0').to_string());
                let size = usize::from_str_radix(String::from_utf8_lossy(&h[124..135]).trim(), 8).unwrap();
                off += 512 + size.div_ceil(512) * 512;
            }
            let dockerfile = {
                let out = tempfile::tempdir().unwrap();
                let f = out.path().join("c.tar");
                std::fs::write(&f, &tar).unwrap();
                let x = std::process::Command::new("tar").arg("-xOf").arg(&f).arg("Dockerfile").output().unwrap();
                String::from_utf8(x.stdout).unwrap()
            };
            for line in dockerfile.lines().map(str::trim) {
                let mut words = line.split_whitespace();
                if !matches!(words.next().map(str::to_ascii_uppercase).as_deref(), Some("COPY" | "ADD")) {
                    continue;
                }
                let args: Vec<&str> = words.collect();
                if args.iter().any(|a| a.starts_with("--from=")) {
                    continue;
                }
                let paths: Vec<&str> = args.into_iter().filter(|a| !a.starts_with("--")).collect();
                let (_dest, sources) = paths.split_last().unwrap();
                for src in sources {
                    let src = src.trim_start_matches("./");
                    let present = src == "." || names.iter().any(|n| n == src || n.starts_with(&format!("{src}/")));
                    assert!(present, "{image}: Dockerfile copies {src}, the context has only {names:?}");
                }
            }
        }
    }

    #[test]
    fn each_setup_image_has_a_context_from_this_checkout() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let bin = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(bin.path(), b"proxy").unwrap();
        for image in crate::worker::status::SETUP_IMAGES {
            let c = context_for(&root, image, bin.path()).unwrap();
            assert_eq!(c.digest, crate::worker::digest(&c.tar), "{image}");
            assert!(c.tar.windows(10).any(|w| w == b"Dockerfile"), "{image}");
        }
        let proxy = context_for(&root, "dat/proxy", bin.path()).unwrap();
        assert!(proxy.tar.windows(9).any(|w| w == b"dat-proxy"));
        assert!(context_for(&root, "ssp-app", bin.path()).is_err());
    }

    #[test]
    fn the_newest_candidate_binary_wins() {
        let dir = tempfile::tempdir().unwrap();
        let (stat, beside, gone) = (dir.path().join("static"), dir.path().join("beside"), dir.path().join("gone"));
        let at = |p: &Path, secs: u64| {
            std::fs::write(p, b"bin").unwrap();
            std::fs::File::options().write(true).open(p).unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
        };
        at(&stat, 1_000);
        at(&beside, 2_000);
        assert_eq!(newest([stat.clone(), beside.clone(), gone.clone()]), Some(beside.clone()), "the fresher build beside dat");
        at(&stat, 3_000);
        assert_eq!(newest([stat.clone(), beside.clone()]), Some(stat.clone()), "a fresh static build");
        at(&beside, 3_000);
        assert_eq!(newest([stat.clone(), beside.clone()]), Some(stat.clone()), "a tie: the first");
        assert_eq!(newest([gone.clone(), dir.path().to_path_buf()]), None, "neither missing files nor directories");
    }

    #[test]
    fn a_binary_needing_a_newer_glibc_than_the_image_is_refused() {
        let root = tempfile::tempdir().unwrap();
        crate::worker::testing::laptop_with_images(root.path());
        let mcp = root.path().join("images/mcp/dat-mcp");
        std::fs::write(&mcp, crate::worker::elf::fixture(&[("libc.so.6", &["GLIBC_2.2.5", "GLIBC_2.38"])])).unwrap();
        let e = format!("{:#}", prebuilt_binary(root.path(), "dat/mcp").unwrap_err());
        assert_eq!(e, format!("{} needs glibc 2.38, but the dat/mcp image runs Debian bookworm (glibc 2.36): \
            build static binaries with `scripts/build-static.sh`", mcp.display()));
        std::fs::write(&mcp, crate::worker::elf::fixture(&[("libc.so.6", &["GLIBC_2.36"])])).unwrap();
        assert_eq!(prebuilt_binary(root.path(), "dat/mcp").unwrap(), mcp, "bookworm's own glibc");
        std::fs::write(&mcp, crate::worker::elf::fixture(&[])).unwrap();
        assert_eq!(prebuilt_binary(root.path(), "dat/mcp").unwrap(), mcp, "a static binary");
        assert_eq!(prebuilt_binary(root.path(), "dat/proxy").unwrap(), root.path().join("images/proxy/dat-proxy"), "not an ELF: left to the build");
    }

    #[test]
    fn the_prebuilt_glibc_is_the_prebuilt_dockerfiles_debian() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(PREBUILT_GLIBC.to_string(), "2.36", "bookworm's glibc");
        for f in ["images/mcp/prebuilt.Dockerfile", "images/proxy/prebuilt.Dockerfile"] {
            let d = std::fs::read_to_string(root.join(f)).unwrap();
            assert!(d.lines().any(|l| l.trim() == "FROM debian:bookworm-slim"), "{f}: a new base needs PREBUILT_GLIBC changed");
        }
    }

    #[test]
    fn the_mcp_context_carries_the_prebuilt_binary() {
        let root = tempfile::tempdir().unwrap();
        crate::worker::testing::laptop_with_images(root.path());
        let bin = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(bin.path(), b"mcp").unwrap();
        let c = context_for(root.path(), "dat/mcp", bin.path()).unwrap();
        assert!(c.tar.windows(7).any(|w| w == b"dat-mcp"));
        assert_ne!(c.digest, context_for(root.path(), "dat/proxy", bin.path()).unwrap().digest);
    }

    /// What `dat` gets when a login shell (`sh` here) runs `remote`, the string ssh sends, with
    /// HOME=/h and `dat` at `dat_rel` under it (a stub that prints its arguments).
    fn remote_args(remote: &str, dat_rel: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join(dat_rel);
        std::fs::create_dir_all(stub.parent().unwrap()).unwrap();
        crate::worker::testing::write_script(&stub, "#!/bin/sh\nprintf '%s|' \"$@\"\n");
        // `~` is /h in the script; the stub lives at <tmp>/<dat_rel>, reached through PATH or HOME.
        let home = tmp.path().to_str().unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(remote).env("HOME", home)
            .env("PATH", format!("{home}:{}", std::env::var("PATH").unwrap_or_default())).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).replace(home, "/h")
    }

    #[test]
    fn setup_builds_through_the_owners_shell() {
        let w: crate::profile::Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
        let a = build_argv(&w, "dat/box", "0123456789abcdef").unwrap();
        // ssh's login shell gets `sh -c <script>`; the inner sh expands the tilde.
        assert_eq!(a.last().unwrap(), "sh -c ''\\''dat'\\'' --root ~/w worker setup-image '\\''dat/box'\\'' '\\''0123456789abcdef'\\'''");
        assert_eq!(remote_args(a.last().unwrap(), "dat"), "--root|/h/w|worker|setup-image|dat/box|0123456789abcdef|", "the tilde expands there");
        assert_eq!(a[..a.len() - 1], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk"]);
        let lo: crate::profile::Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(build_argv(&lo, "dat/egress", "0123456789abcdef").unwrap(),
            ["sh", "-c", "'/x/dat' --root /tmp/w worker setup-image 'dat/egress' '0123456789abcdef'"]);
        let bad: crate::profile::Worker = serde_yaml::from_str("{root: '/tmp/w;rm -rf x', command: [/x/dat, worker, rpc]}").unwrap();
        assert!(build_argv(&bad, "dat/box", "0123456789abcdef").is_none(), "an unchecked root never reaches a shell");
    }

    #[tokio::test]
    async fn setup_refuses_a_paired_worker_and_names_the_local_command() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "workers:\n  desk: {root: /w, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, direct: 'h:1'}}\n", "{}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let mut lines = vec![];
        assert!(!run(tmp.path(), &p, "desk", &Opts::default(), &mut |v| lines.push(v)).await.unwrap());
        let detail = lines.last().unwrap()["detail"].as_str().unwrap().to_string();
        assert!(detail.contains("paired worker") && detail.contains("dat worker setup --local"), "{detail}");
    }

    #[tokio::test]
    async fn a_loopback_worker_builds_a_shipped_context() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::worker::testing::write_script(&bin.join("docker"),
            "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nd=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$d/docker.log\"\ncat > \"$d/ctx.tar\"\necho '#1 step one'\nexit ${FAIL:-0}\n");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let root = tmp.path().join("worker");
        let dat = crate::worker::testing::test_dat_exe();
        let w: crate::profile::Worker = serde_yaml::from_str(&format!("{{root: {r}, command: [{d}, worker, rpc, --root, {r}]}}",
            r = root.display(), d = dat.display())).unwrap();
        let tar = ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]);
        let ctx = Context { image: "dat/agent-base".into(), digest: crate::worker::digest(&tar), tar };
        let cmd = |fail: &str, digest: &str| {
            let a = build_argv(&w, &ctx.image, digest).unwrap();
            let mut c = tokio::process::Command::new(&a[0]);
            c.args(&a[1..]).env("PATH", &path).env("FAIL", fail);
            c
        };
        let got = std::sync::Mutex::new(Vec::new());
        let emit = |l: &str| got.lock().unwrap().push(l.to_string());
        build_with(cmd("0", &ctx.digest), &ctx, &[], &emit).await.unwrap();
        build_with(cmd("0", &ctx.digest), &ctx, &["step one".into()], &emit).await.unwrap();
        assert_eq!(got.into_inner().unwrap(), ["#1 step one", "#1 <redacted>"], "build lines are redacted too");
        assert_eq!(std::fs::read(bin.join("ctx.tar")).unwrap(), ctx.tar, "the context reached docker build's stdin");
        let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
        assert!(log.contains(&format!("--label dat.setup={} ", ctx.digest)) && log.trim_end().ends_with("-t dat/agent-base -"), "{log}");
        let quiet = |_: &str| {};
        let e = build_with(cmd("1", &ctx.digest), &ctx, &["agent-base".into()], &quiet).await.unwrap_err().to_string();
        assert!(e.contains("the build of dat/agent-base on the worker failed") && e.contains("docker build of dat/<redacted> failed"), "{e}");
        let e = build_with(cmd("0", "0123456789abcdef"), &ctx, &[], &quiet).await.unwrap_err().to_string();
        assert!(e.contains("doesn't match its digest"), "{e}");
    }

    fn probe(dat_path: Option<&str>, version: Option<&str>, arch: &str) -> Probe {
        Probe { os: "Linux".into(), arch: arch.into(), home: "/home/u".into(), dat_path: dat_path.map(String::from),
            dat_version: version.map(String::from), root: Some("/home/u/dat-worker".into()), socket: false, home_real: Some("/home/u".into()) }
    }

    #[test]
    fn the_probe_reads_eight_lines() {
        let p = parse_probe("Linux\nx86_64\n/home/u\n/home/u/.local/bin/dat\ndat 0.1.0\n/home/u/dat-worker\nsocket\n/home/u\n").unwrap();
        assert_eq!(p, Probe { socket: true, ..probe(Some("/home/u/.local/bin/dat"), Some("0.1.0"), "x86_64") });
        let none = parse_probe("Linux\naarch64\n/home/u\n-\n-\n-\n-\n-\n").unwrap();
        assert_eq!((none.dat_path, none.dat_version, none.root, none.socket, none.home_real), (None, None, None, false, None));
        assert!(parse_probe("Welcome!\nLinux\n").unwrap_err().to_string().contains("login shell"));
    }

    #[test]
    fn dat_is_copied_only_to_its_own_places_and_for_the_same_arch() {
        let exe = "/laptop/dat";
        assert_eq!(plan_dat(&probe(Some("/usr/bin/dat"), Some("0.1.0"), "x86_64"), "0.1.0", "x86_64", exe), DatPlan::UpToDate);
        assert_eq!(plan_dat(&probe(None, None, "x86_64"), "0.1.0", "x86_64", exe), DatPlan::Copy("/home/u/.local/bin/dat".into()));
        assert_eq!(plan_dat(&probe(Some("/home/u/.local/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe),
            DatPlan::Copy("/home/u/.local/bin/dat".into()));
        assert_eq!(plan_dat(&probe(Some("/home/u/dat-worker/bin/dat"), None, "x86_64"), "0.1.0", "x86_64", exe),
            DatPlan::Copy("/home/u/dat-worker/bin/dat".into()));
        let DatPlan::Refuse(why) = plan_dat(&probe(Some("/usr/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("/usr/bin/dat") && why.contains("doesn't replace it"), "{why}");
        let DatPlan::Refuse(why) = plan_dat(&probe(None, None, "aarch64"), "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("aarch64") && why.contains("x86_64"), "{why}");
        let DatPlan::Refuse(why) = plan_dat(&Probe { home: String::new(), ..probe(None, None, "x86_64") }, "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("$HOME"), "{why}");
    }

    #[test]
    fn dat_in_local_bin_is_replaced_at_local_bin_dat_itself() {
        let exe = "/laptop/dat";
        // `/home` links to `/var/home`: `readlink -f` gives the resolved form.
        let linked = Probe { home_real: Some("/var/home/u".into()), root: Some("/var/home/u/dat-worker".into()),
            ..probe(Some("/var/home/u/.local/bin/dat"), Some("0.0.9"), "x86_64") };
        assert_eq!(plan_dat(&linked, "0.1.0", "x86_64", exe), DatPlan::Copy("/home/u/.local/bin/dat".into()));
        // ~/.local/bin/dat links to a versioned file: the link is replaced, its target kept.
        assert_eq!(plan_dat(&probe(Some("/home/u/.local/bin/dat-0.0.9"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe),
            DatPlan::Copy("/home/u/.local/bin/dat".into()));
        let DatPlan::Refuse(_) = plan_dat(&Probe { home_real: None, ..linked }, "0.1.0", "x86_64", exe) else {
            panic!("without the resolved home, /var/home/u/.local/bin is not known to be ~/.local/bin")
        };
    }

    #[test]
    fn the_copy_replaces_a_link_not_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("dat-0.0.9"), b"old").unwrap();
        std::os::unix::fs::symlink("dat-0.0.9", bin.join("dat")).unwrap();
        let out = std::process::Command::new("sh").arg("-c").arg(copy_script(bin.join("dat").to_str().unwrap()))
            .stdin(std::process::Stdio::piped()).spawn().and_then(|mut c| {
                use std::io::Write;
                c.stdin.take().unwrap().write_all(b"new")?;
                c.wait_with_output()
            }).unwrap();
        assert!(out.status.success());
        assert_eq!(std::fs::read(bin.join("dat-0.0.9")).unwrap(), b"old");
        assert_eq!(std::fs::read(bin.join("dat")).unwrap(), b"new");
        assert!(!std::fs::symlink_metadata(bin.join("dat")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn a_stale_daemon_restarts_even_when_dat_is_current() {
        let at = |v: &str, ops| Daemon::Answered { version: v.into(), ops };
        assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.2.0", 0))), DaemonPlan::Keep, "a current daemon stays");
        assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.2.0", 3))), DaemonPlan::Keep);
        // A package upgrade under a running daemon, or the run after a busy copy: no copy now.
        assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.1.0", 0))), DaemonPlan::Stop);
        assert_eq!(daemon_plan("desk", "0.2.0", true, Some(&at("0.2.0", 0))), DaemonPlan::Stop, "it predates the copy");
        let DaemonPlan::Warn(why) = daemon_plan("desk", "0.2.0", false, Some(&at("0.1.0", 2))) else { panic!() };
        assert!(why.contains("dat 0.1.0") && why.contains("2 op(s)") && why.contains("`dat worker setup desk --restart`"), "{why}");
        let DaemonPlan::Warn(why) = daemon_plan("desk", "0.2.0", false, Some(&Daemon::Silent)) else { panic!() };
        assert!(why.contains("`dat worker setup desk --restart`"), "{why}");
        assert_eq!(daemon_plan("desk", "0.2.0", false, None), DaemonPlan::Stop, "--restart always stops it");
    }

    #[test]
    fn setup_scripts_never_run_sudo() {
        let unit = systemd_unit("/home/u/.local/bin/dat", "/home/u/dat-worker", None);
        assert!(unit.contains("ExecStart=/home/u/.local/bin/dat --root /home/u/dat-worker worker daemon"), "{unit}");
        for s in [probe_script("dat", "~/w"), copy_script("/home/u/.local/bin/dat"), stop_daemon_script("~/w"), systemd_script(&unit)] {
            assert!(!s.contains("sudo"), "{s}");
        }
    }

    #[test]
    fn the_copy_lands_atomically_with_the_exec_bit() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::write(&src, b"#!/bin/sh\necho hi\n").unwrap();
        let dest = tmp.path().join("bin dir/dat");
        let out = std::process::Command::new("sh").arg("-c").arg(copy_script(dest.to_str().unwrap()))
            .stdin(std::fs::File::open(&src).unwrap()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&src).unwrap());
        assert_eq!(std::fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1, "no temp file is left");
    }

    #[test]
    fn the_probe_script_runs_in_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("w");
        std::fs::create_dir_all(&root).unwrap();
        let dat = crate::worker::testing::test_dat_exe();
        let out = std::process::Command::new("sh").arg("-c").arg(probe_script(dat.to_str().unwrap(), root.to_str().unwrap())).output().unwrap();
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(p.os, "Linux");
        assert_eq!(p.arch, std::env::consts::ARCH);
        assert_eq!(p.dat_version.as_deref(), Some(format!("{}+{}", env!("CARGO_PKG_VERSION"), crate::worker::digest(&std::fs::read(&dat).unwrap())).as_str()));
        assert_eq!(p.root.as_deref(), Some(std::fs::canonicalize(&root).unwrap().to_str().unwrap()));
        assert!(!p.socket);
        assert_eq!(p.home_real, std::fs::canonicalize(std::env::var("HOME").unwrap()).ok().map(|h| h.display().to_string()));
    }

    #[test]
    fn a_home_relative_dat_expands_on_the_worker() {
        assert_eq!(shell_path("~/bin/dat"), "~/'bin/dat'");
        assert_eq!(shell_path("/x y/dat"), "'/x y/dat'");
        assert_eq!(shell_path("~"), "'~'");
        assert_eq!(shell_path("~bob/dat"), "'~bob/dat'", "only the caller's own home");
        let w: crate::profile::Worker = serde_yaml::from_str("{root: ~/w, command: [ssh, u@h, ~/bin/dat, worker, rpc]}").unwrap();
        let a = build_argv(&w, "dat/box", "0123456789abcdef").unwrap();
        assert_eq!(a[..2], ["ssh", "u@h"]);
        assert_eq!(a[2], format!("sh -c {}", crate::profile::login_quote("~/'bin/dat' --root ~/w worker setup-image 'dat/box' '0123456789abcdef'")));
        // Through the extra quoting layer, the inner sh still expands both tildes.
        assert_eq!(remote_args(&a[2], "bin/dat"), "--root|/h/w|worker|setup-image|dat/box|0123456789abcdef|");
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_path("~/a b/it's")))
            .env("HOME", "/h").output().unwrap();
        assert_eq!(out.stdout, b"/h/a b/it's");
        assert!(probe_script("~/bin/dat", "~/w").contains("command -v ~/'bin/dat'"));
        assert_eq!(labels_script("~/bin/dat", "~/w"), "~/'bin/dat' --root ~/w worker setup-labels");
    }

    #[test]
    fn shell_quoting_survives_quotes() {
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b \"c\" $x"))).output().unwrap();
        assert_eq!(out.stdout, b"a'b \"c\" $x");
    }
}
