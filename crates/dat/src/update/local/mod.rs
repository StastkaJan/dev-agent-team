//! `dat worker setup --local` (spec §9.3): installs the release (or checkout) this binary runs from for one
//! state root, in five steps (exclusion, which daemon, build first, quiesce, install), every one reported.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _};
use serde_json::{json, Value};

use crate::executor::BoxFut;
use crate::update::drain::{drain_if_idle, take_daemon_lock, which_daemon, Quiet, Seen};
use crate::update::install::{check_source, copy_release, differing_units, exec_root, retain, unit_home, units, write_units, Differing};
use crate::update::layout::{Install, Layout};
use crate::update::manifest::ReleaseInfo;
use crate::update::stage::{contexts, drop_tags, mismatched, promote, stage};
use crate::update::state::{self, Locked, State};
use crate::update::sys::{Docker, Systemd, CONNECTOR_UNIT, DAEMON_UNIT, UPDATE_UNIT};
use crate::update::version::Release;
use crate::worker::connector::DaemonSeen;
use crate::worker::setup::{Context, ImageMode};
use crate::worker::status::{Check, SETUP_IMAGES};

mod exclusion;
mod build;
mod install;

#[derive(Debug, Clone)]
pub struct LocalOpts {
    pub images: ImageMode,
    pub allow_downgrade: bool,
    pub yes: bool,
    /// Decision 18: how long the restarted daemon has to answer `hello`.
    pub restart_wait: Duration,
}

/// What `setup --local` installs (decision 5): the running binary's tree and release.
#[derive(Debug, Clone)]
pub struct Source {
    pub asset_root: PathBuf,
    /// The running binary, canonical: what a checkout's units run (`target/debug/dat`, `cargo run`'s).
    pub exe: PathBuf,
    /// `own_release_info(asset_root)`: `None` for a checkout (dev build).
    pub release: Option<(Release, ReleaseInfo)>,
}

/// What `setup --local` talks to; `main` builds the real one, tests the fakes.
pub struct LocalEnv<'a> {
    /// The state root (`--root`).
    pub root: &'a Path,
    pub layout: &'a Layout,
    /// `main`: current_exe's asset root and `own_release_info`; tests inject it.
    pub source: Source,
    /// Step 0's machine checks (`status::gather` + `status::checks` in `main`); tests return fixed rows, so no
    /// test runs the host's `docker`.
    pub preflight: &'a (dyn Fn(&Path) -> BoxFut<'_, Vec<Check>> + Send + Sync),
    /// Decision 18's check after the restart: the daemon's hello (`probe_daemon` in `main`).
    pub daemon_answer: &'a (dyn Fn(&Path) -> BoxFut<'_, DaemonSeen> + Send + Sync),
    pub docker: &'a dyn Docker,
    pub systemd: &'a dyn Systemd,
    /// Decision 14, before anything stops: is `pid` the daemon of the root (`check_daemon` in `main`)?
    pub daemon_check: &'a (dyn Fn(u32, &Path) -> anyhow::Result<()> + Send + Sync),
    /// Decision 14's SIGTERM to that drained daemon outside systemd (`signal_daemon` in `main`): tests record it.
    pub signal: &'a (dyn Fn(u32, &Path) -> anyhow::Result<()> + Send + Sync),
    /// The y/N prompts (decision 11): `None` without a terminal.
    pub ask: Option<&'a mut (dyn FnMut(&str) -> bool + Send)>,
    /// `{"step","state","detail"}` and `{"log"}` lines, as `setup::run` emits them.
    pub emit: &'a mut (dyn FnMut(serde_json::Value) + Send),
}

/// What a failure after step 4 stopped the units says (decision 15).
const STOPPED: &str = "the worker is stopped: run this again, or `systemctl --user start dat-worker dat-worker-connector`";
/// How long the stopped daemon has to let daemon.lock go (decision 14).
const DAEMON_STOP_WAIT: Duration = Duration::from_secs(30);

/// A refusal or failure, already reported through `emit`.
struct Refused;
type Go<T> = Result<T, Refused>;

/// The steps as they happen, as `setup::run` reports them.
struct Steps<'a> {
    emit: &'a mut (dyn FnMut(Value) + Send),
}

impl Steps<'_> {
    fn put(&mut self, step: &str, state: &str, detail: &str) {
        (self.emit)(json!({"step": step, "state": state, "detail": detail}));
    }
    fn run(&mut self, step: &str, d: &str) { self.put(step, "run", d) }
    fn ok(&mut self, step: &str, d: &str) { self.put(step, "ok", d) }
    fn warn(&mut self, step: &str, d: &str) { self.put(step, "warn", d) }
    fn info(&mut self, step: &str, d: &str) { self.put(step, "info", d) }
    fn fail(&mut self, step: &str, d: &str) -> Refused {
        self.put(step, "fail", d);
        Refused
    }
    fn check<T>(&mut self, step: &str, r: anyhow::Result<T>) -> Go<T> {
        r.map_err(|e| self.fail(step, &format!("{e:#}")))
    }
}

/// The staged tags of this run: removed when it ends, however it ends (decision 20).
struct Staged<'a> {
    docker: &'a dyn Docker,
    tags: std::sync::Mutex<Vec<String>>,
}

impl Staged<'_> {
    fn add(&self, tag: &str) {
        self.tags.lock().unwrap_or_else(|e| e.into_inner()).push(tag.to_string());
    }
    fn list(&self) -> Vec<String> {
        self.tags.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn drop_all(&self) {
        let tags = std::mem::take(&mut *self.tags.lock().unwrap_or_else(|e| e.into_inner()));
        drop_tags(self.docker, &tags);
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        self.drop_all();
    }
}

/// Decision 20: the first 8 hex digits of SHA-256 of `<uid>:<canonical layout home>`.
pub(crate) fn namespace(l: &Layout) -> String {
    use sha2::Digest;
    let home = std::fs::canonicalize(&l.home).unwrap_or_else(|_| l.home.clone());
    let uid = rustix::process::getuid().as_raw();
    let hash = sha2::Sha256::digest(format!("{uid}:{}", home.display()).as_bytes());
    hash.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a `/proc/<pid>/cmdline` is a `dat … --root <dir> … worker daemon` whose `<dir>` (`--root <dir>` or `--root=<dir>`,
/// relative to the process's `cwd`) is `root` once both are canonical: the daemon may have been started with a path
/// through a symlink (`/home` → `/var/home`).
fn names_root(cmdline: &[u8], root: &Path, cwd: &Path) -> bool {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let args: Vec<&OsStr> = cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(OsStr::from_bytes).collect();
    let mut named = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if *a == "--root" {
            named = it.next().copied();
        } else if let Some(v) = a.as_bytes().strip_prefix(b"--root=") {
            named = Some(OsStr::from_bytes(v));
        }
    }
    let Some(named) = named else { return false };
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(&cwd.join(named)) == canon(root) && args.windows(2).any(|w| w[0] == "worker" && w[1] == "daemon")
}

/// Decision 14's check: `pid` is the dat worker daemon of `root` (its cmdline names it).
pub fn check_daemon(pid: u32, root: &Path) -> anyhow::Result<()> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).with_context(|| format!("reading /proc/{pid}/cmdline"))?;
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap_or_else(|_| PathBuf::from("/"));
    if !names_root(&cmdline, root, &cwd) {
        bail!("process {pid} isn't the dat worker daemon of {}; stop that daemon by hand and run this again", root.display());
    }
    Ok(())
}

/// Decision 14: SIGTERM to the drained daemon `pid`, only when its cmdline (still) names `root`.
pub fn signal_daemon(pid: u32, root: &Path) -> anyhow::Result<()> {
    check_daemon(pid, root)?;
    let p = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw).context("not a process id")?;
    rustix::process::kill_process(p, rustix::process::Signal::TERM).with_context(|| format!("signalling process {pid}"))
}

/// Spec §9.3: `Ok(true)` installed (or, with `--images check`, nothing to do); `Ok(false)` a refusal or
/// failure that changed nothing live (or, after step 4, says what it left); every step reported through `emit`.
pub async fn setup_local(env: LocalEnv<'_>, o: &LocalOpts) -> anyhow::Result<bool> {
    let LocalEnv { root, layout, source, preflight, daemon_answer, docker, systemd, daemon_check, signal, ask, emit } = env;
    let mut s = Steps { emit };
    let root = match std::fs::canonicalize(root) {
        Ok(r) => r,
        Err(e) => {
            s.fail("root", &format!("{}: {e}", root.display()));
            return Ok(false);
        }
    };
    let worker = crate::worker::connector::cli::code_name(&crate::worker::hostname());
    let mut r = Run { s, root, layout, source, docker, systemd, daemon_check, signal, ask, o: o.clone(), worker, stopped: false };
    Ok(r.go(preflight, daemon_answer).await.unwrap_or(false))
}

struct Run<'a> {
    s: Steps<'a>,
    /// Canonical.
    root: PathBuf,
    layout: &'a Layout,
    source: Source,
    docker: &'a dyn Docker,
    systemd: &'a dyn Systemd,
    daemon_check: &'a (dyn Fn(u32, &Path) -> anyhow::Result<()> + Send + Sync),
    signal: &'a (dyn Fn(u32, &Path) -> anyhow::Result<()> + Send + Sync),
    ask: Option<&'a mut (dyn FnMut(&str) -> bool + Send)>,
    o: LocalOpts,
    /// The name laptops see (decision 17).
    worker: String,
    /// Something of this worker was stopped (a unit, or the daemon by pid): failures from here on say so (decision 15).
    stopped: bool,
}

/// Step 2's answer that step 4 acts on.
enum Running {
    /// No daemon. Its daemon.lock isn't held through the build (an SSH-spawned daemon, or a unit restarting after a
    /// crash, would exit on it): step 4 asks again.
    None,
    /// A daemon with `admin`.
    Drainable,
}

/// Step 1's holdings: both update locks and the state they guard.
struct Held {
    _install: Locked,
    _state: Locked,
    state: State,
    /// A rebuilt broken state with more than one other release: retention keeps every release (decision 23).
    keep_all: bool,
}

/// Step 3's result for step 5.
struct Built {
    ctxs: Vec<Context>,
    units: Vec<(&'static str, String)>,
    mode: Differing,
}

type Preflight<'f> = dyn Fn(&Path) -> BoxFut<'_, Vec<Check>> + Send + Sync + 'f;
type Answer<'f> = dyn Fn(&Path) -> BoxFut<'_, DaemonSeen> + Send + Sync + 'f;


impl Run<'_> {
    async fn go(&mut self, preflight: &Preflight<'_>, daemon_answer: &Answer<'_>) -> Go<bool> {
        // 0. Checks.
        let source_ctxs = self.checks(preflight).await?;
        if self.o.images == ImageMode::Check {
            return self.report_images(&source_ctxs);
        }
        // 1. Exclusion.
        let held = self.exclusion().await?;
        // 2. Which daemon.
        let seen = self.which().await?;
        // 3. Build first.
        let staged = Staged { docker: self.docker, tags: Default::default() };
        let built = self.build_first(&held.state, source_ctxs, &staged).await?;
        if matches!(seen, Running::Drainable) {
            if let Some(v) = self.up_to_date(&held.state, &built, &staged) {
                // Only when the running daemon is that release: units started without a daemon-reload after a killed
                // run may still run an older one, which only the full path replaces.
                let runs = matches!(daemon_answer(&self.root).await, Ok(DaemonSeen::Speaks(_, Some(r))) if r == v.as_str());
                if runs {
                    self.s.ok("install", &format!("{v} is installed and up to date; the worker keeps running"));
                    return Ok(true);
                }
            }
        }
        // 4. Quiesce.
        let daemon_lock = self.quiesce(seen).await?;
        // 5. Install.
        self.install(held, daemon_lock, &staged, built, daemon_answer).await
    }

    /// Step 0: the machine's checks, the source tree, one root per Unix user. Returns the source's contexts.
    async fn checks(&mut self, preflight: &Preflight<'_>) -> Go<Vec<Context>> {
        let rows = preflight(&self.root).await;
        let rows = self.s.check("checks", rows)?;
        let mut docker_ok = false;
        // Images are this command's own business, below.
        for c in rows.iter().filter(|c| !c.name.starts_with("Image ")) {
            self.s.put(&c.name, if !c.ok { "fail" } else if c.warn { "warn" } else { "ok" }, &c.detail);
            docker_ok |= c.name == "Docker" && c.ok;
        }
        if !docker_ok {
            return Err(Refused);
        }
        let tree = self.source.asset_root.clone();
        match &self.source.release {
            Some((v, _)) => {
                let checked = check_source(&tree);
                self.s.check("source", checked)?;
                let v = v.clone();
                self.s.ok("source", &format!("release {v} from {}", tree.display()));
            }
            None => self.s.info("source", &format!("a checkout at {}: it gets no updater (spec §9.3)", tree.display())),
        }
        let ctxs = contexts(&Install::Checkout { asset_root: tree });
        let ctxs = self.s.check("source", ctxs)?;
        // Unlocked: step 1 checks the state's root again under the lock.
        if let Ok(st) = state::read(self.layout) {
            self.same_root(st.root.as_deref())?;
        }
        self.same_root(None)?;
        self.same_home()?;
        Ok(ctxs)
    }

    /// A re-run without the first run's `DAT_WORKER_HOME` would install a second layout for this root: refused when
    /// the daemon unit names another home whose state.json serves this root.
    fn same_home(&mut self) -> Go<()> {
        let Ok(text) = std::fs::read_to_string(self.systemd.unit_dir().join(DAEMON_UNIT)) else { return Ok(()) };
        let Some(theirs) = unit_home(&text).map(PathBuf::from) else { return Ok(()) };
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if canon(&theirs) == canon(&self.layout.home) {
            return Ok(());
        }
        match state::read(&Layout { home: theirs.clone() }) {
            Ok(st) if st.root.as_deref() == Some(self.root.as_path()) => Err(self.s.fail("home", &format!(
                "this worker is installed in {} ({DAEMON_UNIT} names it), not {}: run this again with DAT_WORKER_HOME={}",
                theirs.display(), self.layout.home.display(), theirs.display()))),
            _ => Ok(()),
        }
    }

    /// Spec §4.1: refuses when `state_root` (or, with `None`, an existing unit) names another root.
    fn same_root(&mut self, state_root: Option<&Path>) -> Go<()> {
        let mut first = state_root.filter(|r| *r != self.root).map(|r| r.display().to_string());
        if state_root.is_none() {
            for name in [DAEMON_UNIT, CONNECTOR_UNIT] {
                let Ok(text) = std::fs::read_to_string(self.systemd.unit_dir().join(name)) else { continue };
                if let Some(theirs) = exec_root(&text).filter(|r| Path::new(r) != self.root) {
                    first = Some(theirs.to_string());
                    break;
                }
            }
        }
        match first {
            Some(first) => Err(self.s.fail("root",
                &format!("this Unix user's worker root is {first}; a second root needs another Unix user (spec §4.1)"))),
            None => Ok(()),
        }
    }

    /// `--images check` (decision 10): each image of the source tree against its live tag (and `:dat-<v>`).
    fn report_images(&mut self, ctxs: &[Context]) -> Go<bool> {
        let kept = self.source.release.as_ref().map(|(v, _)| v.image_tag());
        let mut all = true;
        for c in ctxs {
            let step = format!("image {}", c.image);
            let docker = self.docker;
            let how = |tag: &str| -> anyhow::Result<Option<String>> {
                Ok(match docker.label(tag)? {
                    Some(l) if l == c.digest => None,
                    Some(_) => Some(format!("{tag} out of date")),
                    None => Some(format!("{tag} missing")),
                })
            };
            let live = how(&c.image);
            let live = self.s.check(&step, live)?;
            let retained = match &kept {
                Some(k) => {
                    let r = how(&format!("{}:{k}", c.image));
                    self.s.check(&step, r)?
                }
                None => None,
            };
            let wrong: Vec<String> = [live, retained].into_iter().flatten().collect();
            if wrong.is_empty() {
                self.s.ok(&step, "up to date");
            } else {
                all = false;
                self.s.warn(&step, &format!("{}: `dat worker setup --local` builds it", wrong.join(", ")));
            }
        }
        Ok(all)
    }

    /// Asks `q` (decision 11): `--yes` answers it; without a terminal it is refused, never assumed.
    fn confirm(&mut self, step: &str, q: &str) -> Go<()> {
        if self.o.yes {
            return Ok(());
        }
        match self.ask.as_mut() {
            None => Err(self.s.fail(step, &format!("{q} needs an answer: run this in a terminal, or add --yes"))),
            Some(ask) => {
                if ask(q) {
                    return Ok(());
                }
                Err(self.s.fail(step, "answered no; nothing changed"))
            }
        }
    }
}

#[cfg(test)]
mod tests;
