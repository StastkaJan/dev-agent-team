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
mod tests;
