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

    /// Step 1: install.lock, state.lock, the state (or decision 23's rebuild), no open attempt, the link
    /// following the state, the sweep of this installation's staging tags, decision 8 and the downgrade check.
    async fn exclusion(&mut self) -> Go<Held> {
        let mut install = state::try_install_lock(self.layout);
        if matches!(install, Ok(None)) {
            // `state::installing` probes by taking the lock for an instant: one short retry.
            tokio::time::sleep(Duration::from_millis(50)).await;
            install = state::try_install_lock(self.layout);
        }
        let Some(install) = self.s.check("exclusion", install)? else {
            return Err(self.s.fail("exclusion", &format!("another `setup --local` runs for {}, or the connector is cleaning up after an \
                update, or an update that ended in repair is still waiting for running jobs before it stops the daemon \
                (`journalctl --user -u dat-worker-update`); try again in a moment", self.layout.home.display())));
        };
        let l = self.layout.clone();
        let locked = tokio::task::spawn_blocking(move || state::lock(&l, Duration::from_secs(5))).await
            .unwrap_or_else(|e| Err(anyhow!("taking update/state.lock: {e}")));
        let state_lock = self.s.check("exclusion", locked)?;
        let (state, keep_all) = match state::read(self.layout) {
            Ok(st) => (st, false),
            Err(e) => self.set_aside(e)?,
        };
        if let Some(a) = &state.attempt {
            return Err(self.s.fail("exclusion", &format!("an update to {} is in progress: `dat worker update status`", a.to)));
        }
        self.same_root(state.root.as_deref())?;
        // A `releases/<current>` removed by hand: its own tarball copies it back in step 3 (step 5's `follow_state`
        // then points the link at it); any other release would install over a current that isn't there.
        let lost = state.current.as_deref().and_then(|c| Release::parse(c).ok()).filter(|c| !self.layout.release(c).is_dir());
        match lost {
            Some(c) if self.source.release.as_ref().is_some_and(|(v, _)| *v == c) => {}
            Some(c) => {
                return Err(self.s.fail("exclusion", &format!("update/state.json names current {c}, but {} is missing: run `setup \
                    --local` from the {c} release tarball (unpacked outside {}) first, which copies it back, or restore {}",
                    self.layout.release(&c).display(), self.layout.home.display(), self.layout.release(&c).display())));
            }
            None => {
                let followed = self.layout.follow_state(&state);
                self.s.check("exclusion", followed)?;
            }
        }
        self.sweep();
        let current = state.current.as_deref().map(Release::parse).transpose();
        let current = self.s.check("exclusion", current)?;
        match (self.source.release.clone(), current) {
            (None, Some(cur)) => {
                return Err(self.s.fail("exclusion", &format!("this worker runs release {cur} with self-update; run `setup --local` from a \
                    release tarball, or remove {} first", self.layout.home.display())));
            }
            (Some((v, _)), Some(cur)) if v < cur => {
                if !self.o.allow_downgrade {
                    return Err(self.s.fail("exclusion", &format!("{v} is older than the installed {cur}: add --allow-downgrade")));
                }
                if self.layout.release_info(&cur).is_some_and(|i| !i.rollback_to_previous) {
                    self.confirm("exclusion", &format!("{cur} doesn't allow going back: {v} can't read what {cur} wrote; install anyway? [y/N]"))?;
                }
            }
            _ => {}
        }
        self.s.ok("exclusion", "holding update/install.lock and update/state.lock");
        Ok(Held { _install: install, _state: state_lock, state, keep_all })
    }

    /// Decision 23: a broken state.json, set aside after a yes and rebuilt from the link and `releases/`.
    fn set_aside(&mut self, e: anyhow::Error) -> Go<(State, bool)> {
        let path = self.layout.state_json();
        if self.source.release.is_none() {
            return Err(self.s.fail("state", &format!("{e:#}: run `setup --local` from a release tarball to set {} aside", path.display())));
        }
        let attempt = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|v| v.get("attempt").is_some_and(|a| !a.is_null()));
        if attempt || self.systemd.is_active(UPDATE_UNIT) {
            return Err(self.s.fail("state", &format!("{e:#}; an update may be running: `dat worker update status`; stop `dat-worker-update` first")));
        }
        self.s.warn("state", &format!("{e:#}"));
        let aside = self.layout.update_dir().join(format!("state.json.broken-{}", unix_now()));
        self.confirm("state", &format!("set {} aside as {} and rebuild it from {}? [y/N]", path.display(),
            aside.display(), self.layout.home.display()))?;
        let moved = std::fs::rename(&path, &aside).with_context(|| format!("moving {} aside", path.display()));
        self.s.check("state", moved)?;
        let current = self.layout.current();
        let others: Vec<Release> = std::fs::read_dir(self.layout.releases()).into_iter().flatten().flatten()
            .filter_map(|e| Release::parse(e.file_name().to_str()?).ok())
            .filter(|r| Some(r) != current.as_ref())
            .collect();
        let st = State {
            root: Some(self.root.clone()),
            current: current.as_ref().map(Release::as_str),
            previous: if others.len() == 1 { Some(others[0].as_str()) } else { None },
            ..Default::default()
        };
        let written = state::write(self.layout, &st);
        self.s.check("state", written)?;
        let name = |v: &Option<String>| v.clone().unwrap_or_else(|| "none".into());
        self.s.ok("state", &format!("set aside as {}; rebuilt: current {}, previous {}{}", aside.display(), name(&st.current),
            name(&st.previous), if others.len() > 1 { "; this run keeps every release" } else { "" }));
        Ok((st, others.len() > 1))
    }

    /// Decision 20: this installation's `staging-local-<ns>-*` tags a killed run left.
    fn sweep(&mut self) {
        let prefix = format!("staging-local-{}-", namespace(self.layout));
        for image in SETUP_IMAGES {
            match self.docker.tags(image, &prefix) {
                Ok(tags) => drop_tags(self.docker, &tags.iter().map(|t| format!("{image}:{t}")).collect::<Vec<_>>()),
                Err(e) => self.s.warn("exclusion", &format!("couldn't list {image}'s staging tags: {e:#}")),
            }
        }
    }

    /// Step 2 (decision 12).
    async fn which(&mut self) -> Go<Running> {
        let seen = which_daemon(&self.root, &self.worker).await;
        match self.s.check("daemon", seen)? {
            Seen::Old(text) => Err(self.s.fail("daemon", &text)),
            Seen::Silent => Err(self.s.fail("daemon", "the daemon didn't answer; run this again")),
            Seen::None(lock) => {
                self.s.ok("daemon", "none runs");
                drop(lock);
                Ok(Running::None)
            }
            Seen::Drainable => {
                self.s.ok("daemon", "running, with self-update");
                Ok(Running::Drainable)
            }
        }
    }

    /// Step 3: the release copied into the layout, its images staged, the unit question asked.
    async fn build_first(&mut self, state: &State, source_ctxs: Vec<Context>, staged: &Staged<'_>) -> Go<Built> {
        let (ctxs, which) = match self.source.release.clone() {
            Some((v, info)) => {
                self.s.run("release", &format!("copying {v} into {}", self.layout.release(&v).display()));
                let copied = copy_release(self.layout, &v, &self.source.asset_root, &info);
                self.s.check("release", copied)?;
                self.s.ok("release", &format!("{v} is in {}", self.layout.release(&v).display()));
                let ctxs = contexts(&Install::Layout { layout: self.layout.clone(), version: v.clone() });
                let ctxs = self.s.check("images", ctxs)?;
                // Decision 21: a re-run builds only the images whose live tag is wrong; step 5 retags the rest.
                let which = if state.current.as_deref() == Some(v.as_str().as_str()) {
                    let m = mismatched(self.docker, &ctxs, |i| i.to_string());
                    Some(self.s.check("images", m)?)
                } else {
                    None
                };
                (ctxs, which)
            }
            None => (source_ctxs, None),
        };
        let suffix = format!("local-{}-{}-{}", namespace(self.layout), unix_now(), std::process::id());
        let n = which.as_ref().map_or(ctxs.len(), Vec::len);
        if n > 0 {
            self.s.run("images", &format!("building {n} image(s) as <image>:staging-{suffix}"));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (docker, root, ctxs_ref, steps) = (self.docker, &self.root, &ctxs, &mut self.s);
        let build = async move {
            let log = move |l: &str| {
                let _ = tx.send(l.to_string());
            };
            let mut record = |t: &str| {
                staged.add(t);
                Ok(())
            };
            stage(docker, root, ctxs_ref, &suffix, which.as_deref(), &mut record, &log).await
            // `log` (and `tx`) go here, which ends the forwarding below.
        };
        let forward = async {
            while let Some(l) = rx.recv().await {
                (steps.emit)(json!({"log": l}));
            }
        };
        let (built, ()) = tokio::join!(build, forward);
        self.s.check("images", built)?;
        self.s.ok("images", &if n > 0 { format!("{n} built") } else { "up to date".to_string() });
        // The unit question comes before step 4 stops anything: a no there leaves the worker as it was.
        let units = match &self.source.release {
            Some(_) => units(&self.root, &self.layout.current_dat(), Some(&self.layout.home)),
            None => units(&self.root, &self.source.exe, None),
        };
        let units = self.s.check("units", units)?;
        let differing = differing_units(&self.systemd.unit_dir(), &units);
        let differing = self.s.check("units", differing)?;
        let mode = if differing.is_empty() {
            Differing::Keep
        } else {
            for (name, old, new) in &differing {
                self.s.info("units", &format!("{name} differs:\n--- now ---\n{old}--- becomes ---\n{new}"));
            }
            self.confirm("units", "replace these units? [y/N]")?;
            Differing::Replace
        };
        Ok(Built { ctxs, units, mode })
    }

    /// A re-run with nothing to do: the source is the installed release, nothing was built, every live and retained
    /// tag is right, the units are as written and running, and step 5 would change no state. Then, if the running
    /// daemon's hello names `v`, steps 4-5 are skipped (no restart for the laptops). `Some(v)` when so. A checkout
    /// is never a no-op (its hello names no release to compare).
    fn up_to_date(&self, st: &State, built: &Built, staged: &Staged<'_>) -> Option<Release> {
        let (v, _) = self.source.release.as_ref()?;
        let installed = st.current.as_deref() == Some(v.as_str().as_str()) && self.layout.current().as_ref() == Some(v)
            && st.root.as_deref() == Some(self.root.as_path()) && st.repair.is_none() && !st.failed.contains_key(&v.as_str());
        let right = |tag: &str, digest: &str| self.docker.label(tag).ok().flatten().as_deref() == Some(digest);
        let images = staged.list().is_empty()
            && built.ctxs.iter().all(|c| right(&c.image, &c.digest) && right(&format!("{}:{}", c.image, v.image_tag()), &c.digest));
        let written = |name: &str| std::fs::read_to_string(self.systemd.unit_dir().join(name)).ok();
        let units = built.units.iter().all(|(name, text)| written(name).as_ref() == Some(text))
            && [DAEMON_UNIT, CONNECTOR_UNIT].iter().all(|u| self.systemd.is_active(u));
        (installed && images && units).then(|| v.clone())
    }

    /// Step 4: no daemon (asked again, and its daemon.lock taken), or an idle drain, both units stopped and
    /// daemon.lock taken.
    async fn quiesce(&mut self, seen: Running) -> Go<std::fs::File> {
        if let Running::None = seen {
            let seen = which_daemon(&self.root, &self.worker).await;
            match self.s.check("quiesce", seen)? {
                Seen::None(lock) => return Ok(lock),
                Seen::Drainable => self.s.info("quiesce", "a daemon started during the build"),
                Seen::Old(text) => return Err(self.s.fail("quiesce", &text)),
                Seen::Silent => return Err(self.s.fail("quiesce", "a daemon started meanwhile and didn't answer; run this again")),
            }
        }
        let to = self.source.release.as_ref().map_or_else(|| "a local install".to_string(), |(v, _)| v.as_str());
        let quiet = drain_if_idle(&self.root, &to).await;
        let drain = match self.s.check("quiesce", quiet)? {
            Quiet::Busy(n) => {
                let why = format!("{} has {n} running jobs; run this again when they end", self.worker);
                return Err(self.s.fail("quiesce", &why));
            }
            Quiet::Granted(drain) => drain,
        };
        let stopped = if self.systemd.is_active(DAEMON_UNIT) {
            let r = self.systemd.systemctl(&["stop", CONNECTOR_UNIT, DAEMON_UNIT]);
            // A failed stop may still have stopped one of them.
            self.stopped = r.is_ok() || !self.systemd.is_active(CONNECTOR_UNIT) || !self.systemd.is_active(DAEMON_UNIT);
            r.map(|()| format!("stopped {CONNECTOR_UNIT} and {DAEMON_UNIT}"))
        } else {
            self.stop_by_pid()
        };
        let stopped = self.after_stop("quiesce", stopped)?;
        let root = self.root.clone();
        let lock = tokio::task::spawn_blocking(move || take_daemon_lock(&root, DAEMON_STOP_WAIT)).await
            .unwrap_or_else(|e| Err(anyhow!("taking daemon.lock: {e}")));
        let lock = self.after_stop("quiesce", lock)?;
        // The drain ends with its daemon; the session closes here.
        drop(drain);
        self.s.ok("quiesce", &format!("drained; {stopped}"));
        Ok(lock)
    }

    /// Decision 14: a daemon outside systemd (an SSH `dat worker rpc` started it), drained and idle.
    /// Its pid is checked before anything stops, so a refusal leaves the connector running.
    fn stop_by_pid(&mut self) -> anyhow::Result<String> {
        let file = self.root.join("data/worker/daemon.pid");
        let pid = std::fs::read_to_string(&file).ok().and_then(|p| p.trim().parse::<u32>().ok())
            .with_context(|| format!("the daemon runs outside systemd and {} names no process: stop it by hand", file.display()))?;
        (self.daemon_check)(pid, &self.root)?;
        if self.systemd.is_active(CONNECTOR_UNIT) {
            let r = self.systemd.systemctl(&["stop", CONNECTOR_UNIT]);
            self.stopped = r.is_ok() || !self.systemd.is_active(CONNECTOR_UNIT);
            r?;
        }
        (self.signal)(pid, &self.root)?;
        self.stopped = true;
        Ok(format!("stopped the daemon outside systemd (pid {pid})"))
    }

    /// `r`, failed with decision 15's text once something was stopped.
    fn after_stop<T>(&mut self, step: &str, r: anyhow::Result<T>) -> Go<T> {
        r.map_err(|e| {
            let tail = if self.stopped { format!("; {STOPPED}") } else { String::new() };
            self.s.fail(step, &format!("{e:#}{tail}"))
        })
    }

    /// Step 5: tags, state, link, retention, units; then daemon.lock and state.lock go and both units restart
    /// (install.lock is held until the restarted daemon answered).
    async fn install(&mut self, held: Held, daemon_lock: std::fs::File, staged: &Staged<'_>, built: Built,
        daemon_answer: &Answer<'_>) -> Go<bool> {
        let r = self.install_files(&held, staged, &built);
        self.after_stop("install", r)?;
        // The daemon needs daemon.lock to start; state.lock guards only the files just written. install.lock stays
        // held through the restart and its check: another `setup --local` that installed and restarted in between
        // would have its admitted job killed by this run's restart. (Rust opens every fd `O_CLOEXEC`, so systemctl
        // inherits none of these locks.)
        let Held { _install: install_lock, _state: state_lock, .. } = held;
        drop(daemon_lock);
        drop(state_lock);
        for args in [&["daemon-reload"][..], &["enable", DAEMON_UNIT, CONNECTOR_UNIT], &["restart", DAEMON_UNIT, CONNECTOR_UNIT]] {
            let r = self.systemd.systemctl(args);
            self.after_stop("restart", r)?;
        }
        let want = self.source.release.as_ref().map(|(v, _)| v.as_str());
        let answered = self.wait_for(daemon_answer, want.as_deref()).await;
        let linger = self.systemd.linger();
        let line = crate::worker::connector::cli::linger_line(linger);
        if linger == Some(true) {
            self.s.ok("linger", line);
        } else {
            self.s.warn("linger", line);
        }
        drop(install_lock);
        answered
    }

    fn install_files(&mut self, held: &Held, staged: &Staged<'_>, built: &Built) -> anyhow::Result<()> {
        let v = self.source.release.as_ref().map(|(v, _)| v.clone());
        let tags = staged.list();
        promote(self.docker, &tags, v.as_ref())?;
        staged.drop_all();
        let mut st = held.state.clone();
        st.root = Some(self.root.clone());
        if let Some(v) = &v {
            // Decision 21: an image whose live tag is right gets its missing or wrong `:dat-<v>`.
            for c in built.ctxs.iter().filter(|c| !tags.iter().any(|t| t.starts_with(&format!("{}:", c.image)))) {
                let kept = format!("{}:{}", c.image, v.image_tag());
                let right = |tag: &str| -> anyhow::Result<bool> { Ok(self.docker.label(tag)?.as_deref() == Some(c.digest.as_str())) };
                if right(&c.image)? && !right(&kept)? {
                    self.docker.tag(&c.image, &kept)?;
                }
            }
            st.repair = None;
            st.failed.remove(&v.as_str());
            if st.current.as_deref() != Some(v.as_str().as_str()) {
                st.previous = st.current.take();
                st.current = Some(v.as_str());
            }
        }
        // The state first, then the link that follows it (decision 19).
        state::write(self.layout, &st)?;
        if let Some(v) = &v {
            self.layout.follow_state(&st)?;
            let previous = st.previous.as_deref().map(Release::parse).transpose()?;
            let keep: Vec<Release> = if held.keep_all {
                std::fs::read_dir(self.layout.releases())?.flatten().filter_map(|e| Release::parse(e.file_name().to_str()?).ok()).collect()
            } else {
                [Some(v.clone()), previous].into_iter().flatten().collect()
            };
            retain(self.layout, self.docker, &keep.iter().collect::<Vec<_>>(), None)?;
            let previous = st.previous.as_deref().map(|p| format!(", previous {p}")).unwrap_or_default();
            self.s.ok("install", &format!("current is {v}{previous}"));
        } else {
            self.s.ok("install", "the checkout's images are live");
        }
        for note in write_units(&self.systemd.unit_dir(), &built.units, built.mode)? {
            self.s.info("units", &note);
        }
        self.s.ok("units", &format!("{DAEMON_UNIT} and {CONNECTOR_UNIT} written"));
        Ok(())
    }

    /// Decision 18: the restarted daemon's hello must name `want` (`None`: a checkout).
    async fn wait_for(&mut self, daemon_answer: &Answer<'_>, want: Option<&str>) -> Go<bool> {
        let until = tokio::time::Instant::now() + self.o.restart_wait;
        loop {
            match daemon_answer(&self.root).await {
                Ok(DaemonSeen::Speaks(_, release)) if release.as_deref() == want => {
                    self.s.ok("restart", &format!("{DAEMON_UNIT} and {CONNECTOR_UNIT} restarted; the daemon answers"));
                    return Ok(true);
                }
                Ok(DaemonSeen::Speaks(..)) => {
                    return Err(self.s.fail("restart", "a daemon started over SSH took this root; stop it when idle and run \
                        `systemctl --user restart dat-worker`"));
                }
                _ if tokio::time::Instant::now() >= until => {
                    return Err(self.s.fail("restart", "the daemon didn't start: `journalctl --user -u dat-worker`"));
                }
                _ => tokio::time::sleep(Duration::from_millis(100).min(self.o.restart_wait)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::install::{copy_release, release_info_for, units};
    use crate::update::layout::Install;
    use crate::update::stage::contexts;
    use crate::update::state::{self, Attempt, By, Mode, Repair, State, Step};
    use crate::update::sys::{CONNECTOR_UNIT, DAEMON_UNIT, UPDATE_UNIT};
    use crate::update::testing::{tree, FakeDocker, FakeSystemd};
    use crate::worker::daemon::{lock_root, socket_path, spawn, Handle};
    use crate::worker::proto::{self, Msg};
    use crate::worker::status::SETUP_IMAGES;
    use crate::worker::testing::{fake_job, Client, FakeExecutor};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    type Daemon = Arc<Mutex<Option<(Handle, std::fs::File)>>>;

    /// Ends the fixture's in-process daemon and lets its daemon.lock go, as a stopped unit would.
    fn end(d: &Daemon) {
        if let Some((h, lock)) = d.lock().unwrap().take() {
            h.kill();
            // Unlock explicitly: a child another test thread forked holds a copy of the fd until its exec.
            let _ = lock.unlock();
            drop(lock);
        }
    }

    struct Fx {
        _dirs: Vec<tempfile::TempDir>,
        root: PathBuf,
        layout: Layout,
        /// The unpacked source tree, outside the home.
        tree: PathBuf,
        src: PathBuf,
        /// The running binary (`src/target/release/dat` unless a test says otherwise).
        exe: PathBuf,
        release: Option<(Release, ReleaseInfo)>,
        docker: Arc<FakeDocker>,
        systemd: FakeSystemd,
        log: Mutex<Vec<Value>>,
        asked: Mutex<Vec<String>>,
        /// What the restarted daemon answers; `None`: the release state.json names, at once.
        answer: Mutex<Option<DaemonSeen>>,
        /// Answered once, before `answer`: the daemon that runs before this run restarts anything.
        first_answer: Mutex<Option<DaemonSeen>>,
        signals: Mutex<Vec<u32>>,
        /// The daemon pid's cmdline names another root.
        foreign: AtomicBool,
        daemon: Daemon,
    }

    fn fixture(release: Option<&str>) -> Fx {
        fixture_with(release, Arc::new(FakeDocker::new()))
    }

    fn fixture_with(release: Option<&str>, docker: Arc<FakeDocker>) -> Fx {
        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let canon = |d: &tempfile::TempDir| std::fs::canonicalize(d.path()).unwrap();
        let (root, home, unpacked) = (canon(&dirs[0]), canon(&dirs[1]), canon(&dirs[2]));
        let src = unpacked.join("dev-agent-team");
        tree(&src);
        let layout = Layout { home: home.join("dat-worker") };
        std::fs::create_dir_all(&layout.home).unwrap();
        let systemd = FakeSystemd::new(home.join("units"));
        systemd.active.lock().unwrap().insert(DAEMON_UNIT.into());
        let release = release.map(|r| (v(r), release_info_for(&v(r), &src).unwrap()));
        Fx {
            _dirs: dirs, root, layout, tree: src.clone(), exe: src.join("target/release/dat"), src, release, docker, systemd,
            log: Mutex::new(vec![]), asked: Mutex::new(vec![]), answer: Mutex::new(None), first_answer: Mutex::new(None), signals: Mutex::new(vec![]),
            foreign: AtomicBool::new(false),
            daemon: Arc::new(Mutex::new(None)),
        }
    }

    fn opts() -> LocalOpts {
        LocalOpts { images: ImageMode::Build, allow_downgrade: false, yes: false, restart_wait: Duration::from_millis(200) }
    }

    fn pass(_: &Path) -> BoxFut<'_, Vec<Check>> {
        Box::pin(async { Ok(vec![Check::ok("Docker", "27.3.1"), Check::ok("Git", "installed")]) })
    }

    fn no_docker(_: &Path) -> BoxFut<'_, Vec<Check>> {
        Box::pin(async { Ok(vec![Check::fail("Docker", "install Docker")]) })
    }

    fn answering<F: for<'p> Fn(&'p Path) -> BoxFut<'p, DaemonSeen> + Send + Sync>(f: F) -> F {
        f
    }

    impl Fx {
        /// Source release `r` from the unpacked tree (or, with `None`, a checkout).
        fn source(&mut self, r: Option<&str>) {
            self.src = self.tree.clone();
            self.exe = self.tree.join("target/release/dat");
            self.release = r.map(|r| (v(r), release_info_for(&v(r), &self.src).unwrap()));
        }

        async fn run(&self, o: &LocalOpts, answer: Option<bool>) -> bool {
            let mut f = |q: &str| {
                self.asked.lock().unwrap().push(q.to_string());
                answer.unwrap_or(false)
            };
            let ask = answer.is_some().then_some(&mut f as &mut (dyn FnMut(&str) -> bool + Send));
            self.run_with(o, ask, &*self.docker).await
        }

        async fn run_with(&self, o: &LocalOpts, ask: Option<&mut (dyn FnMut(&str) -> bool + Send)>, docker: &dyn Docker) -> bool {
            self.run_on(o, ask, docker, &self.systemd).await
        }

        async fn run_on(&self, o: &LocalOpts, ask: Option<&mut (dyn FnMut(&str) -> bool + Send)>, docker: &dyn Docker,
            systemd: &dyn Systemd) -> bool {
            let answer = answering(|_| {
                let first = self.first_answer.lock().unwrap().take();
                let seen = first.or_else(|| self.answer.lock().unwrap().clone()).unwrap_or_else(|| {
                    DaemonSeen::Speaks(proto::VERSION, state::read(&self.layout).ok().and_then(|s| s.current))
                });
                Box::pin(async move { Ok(seen) })
            });
            let check = |pid: u32, root: &Path| {
                if self.foreign.load(Ordering::SeqCst) {
                    anyhow::bail!("process {pid} isn't the dat worker daemon of {}", root.display());
                }
                Ok(())
            };
            let signal = |pid: u32, _root: &Path| {
                self.signals.lock().unwrap().push(pid);
                end(&self.daemon);
                Ok(())
            };
            let mut emit = |line: Value| self.log.lock().unwrap().push(line);
            let ask = ask.map(|a| &mut *a as &mut (dyn FnMut(&str) -> bool + Send));
            let env = LocalEnv {
                root: &self.root, layout: &self.layout,
                source: Source { asset_root: self.src.clone(), exe: self.exe.clone(), release: self.release.clone() },
                preflight: &pass, daemon_answer: &answer, docker, systemd, daemon_check: &check, signal: &signal, ask,
                emit: &mut emit,
            };
            setup_local(env, o).await.unwrap()
        }

        fn text(&self) -> String {
            self.log.lock().unwrap().iter().map(|l| match l.get("log") {
                Some(t) => t.as_str().unwrap_or_default().to_string(),
                None => format!("{} {} {}", l["step"].as_str().unwrap_or_default(), l["state"].as_str().unwrap_or_default(),
                    l["detail"].as_str().unwrap_or_default()),
            }).collect::<Vec<_>>().join("\n")
        }

        fn state(&self) -> State {
            state::read(&self.layout).unwrap()
        }

        fn builds(&self) -> Vec<String> {
            self.docker.calls.lock().unwrap().iter().filter(|c| c.starts_with("build ")).cloned().collect()
        }

        fn staging_tags(&self) -> Vec<String> {
            self.docker.tags.lock().unwrap().keys().filter(|t| t.contains(":staging-")).cloned().collect()
        }

        fn systemctl(&self) -> Vec<String> {
            self.systemd.calls.lock().unwrap().clone()
        }

        fn live(&self) -> Vec<Option<String>> {
            SETUP_IMAGES.iter().map(|i| self.docker.id(i).unwrap()).collect()
        }

        fn digests(&self) -> Vec<(String, String)> {
            contexts(&Install::Checkout { asset_root: self.tree.clone() }).unwrap().into_iter().map(|c| (c.image, c.digest)).collect()
        }

        /// `vs` in the layout as `copy_release` leaves them, each with its `:dat-<v>` tags labelled as the tree
        /// builds them; the live tags at `current`'s; `current` → `current`; state.json `{root, current, previous}`.
        fn installed(&self, vs: &[&str], current: &str, previous: Option<&str>) {
            for r in vs {
                copy_release(&self.layout, &v(r), &self.tree, &release_info_for(&v(r), &self.tree).unwrap()).unwrap();
                for (image, digest) in self.digests() {
                    self.docker.put(&format!("{image}:dat-{r}"), &digest);
                }
            }
            for image in SETUP_IMAGES {
                self.docker.tag(&format!("{image}:dat-{current}"), image).unwrap();
            }
            self.layout.swap_current(&v(current)).unwrap();
            state::write(&self.layout, &State { root: Some(self.root.clone()), current: Some(current.into()),
                previous: previous.map(Into::into), ..Default::default() }).unwrap();
            self.docker.calls.lock().unwrap().clear();
        }

        /// An in-process v3 daemon holding daemon.lock; stopping `dat-worker.service` ends it.
        async fn up(&self) {
            // A fork in another test thread can hold a copy of the previous daemon's lock fd until its exec.
            let mut lock = lock_root(&self.root).unwrap();
            for _ in 0..200 {
                if lock.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                lock = lock_root(&self.root).unwrap();
            }
            let lock = lock.expect("the lock is free");
            let h = spawn(&self.root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap();
            *self.daemon.lock().unwrap() = Some((h, lock));
            let d = self.daemon.clone();
            *self.systemd.on_stop.lock().unwrap() = Some(Box::new(move |u| if u == DAEMON_UNIT { end(&d) }));
        }

        fn unit(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.systemd.unit_dir.join(name)).ok()
        }
    }

    fn start(id: &str) -> Msg {
        Msg::Start { id: id.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }
    }

    /// Retries a `start` every 20 ms, up to 100 times, until it isn't refused `updating:`.
    async fn eventually_admits(c: &mut Client) {
        for n in 1.. {
            c.send(&start(&format!("after{n}"))).await;
            match c.recv().await {
                Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
                Some(Msg::Started { status, .. }) => {
                    assert!(!status.contains("updating:"), "{status}");
                    return;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_first_install_from_a_download_builds_installs_and_starts_both_units() {
        let fx = fixture(Some("0.2.0"));
        assert!(!fx.src.starts_with(&fx.layout.home));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        let copy = fx.layout.asset_root(&v("0.2.0"));
        assert_eq!(std::fs::read(copy.join("target/release/dat")).unwrap(), b"#!dat");
        assert!(fx.src.join("target/release/dat").exists(), "the download stays where it was");
        for (image, digest) in fx.digests() {
            assert_eq!(fx.docker.label(&image).unwrap().as_deref(), Some(digest.as_str()), "{image}");
            assert_eq!(fx.docker.id(&format!("{image}:dat-0.2.0")).unwrap(), fx.docker.id(&image).unwrap(), "{image}");
        }
        assert_eq!(fx.builds().len(), SETUP_IMAGES.len());
        assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        let s = fx.state();
        assert_eq!((s.root.as_deref(), s.current.as_deref(), s.previous.as_deref()), (Some(fx.root.as_path()), Some("0.2.0"), None));
        let home = fx.layout.home.display();
        for name in [DAEMON_UNIT, CONNECTOR_UNIT] {
            let unit = fx.unit(name).expect(name);
            assert!(unit.contains(&format!("ExecStart={home}/current/dev-agent-team/target/release/dat --root {} worker", fx.root.display())), "{unit}");
            assert!(unit.contains(&format!("Environment=DAT_WORKER_HOME={home}\n")), "{unit}");
        }
        let calls = fx.systemctl();
        assert_eq!(calls[calls.len() - 2..], [format!("systemctl enable {DAEMON_UNIT} {CONNECTOR_UNIT}"),
            format!("systemctl restart {DAEMON_UNIT} {CONNECTOR_UNIT}")], "{calls:?}");
        assert!(calls.contains(&"systemctl daemon-reload".to_string()), "{calls:?}");
        assert!(fx.text().contains("linger is on"), "{}", fx.text());
        assert!(!state::installing(&fx.layout), "no lock left held");
    }

    #[tokio::test]
    async fn an_upgrade_from_a_newer_tarball_goes_into_the_layout() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        fx.source(Some("0.3.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(fx.layout.asset_root(&v("0.3.0")).join("target/release/dat").exists());
        assert_eq!(fx.layout.current(), Some(v("0.3.0")));
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.3.0"), Some("0.2.0")));
        assert!(fx.layout.release(&v("0.2.0")).is_dir(), "previous is kept");
    }

    #[tokio::test]
    async fn a_re_run_from_current_copies_nothing() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        let dat = fx.layout.current_dat();
        let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = ino(&dat);
        fx.src = fx.layout.current_link().join("dev-agent-team");
        fx.release = Some((v("0.2.0"), release_info_for(&v("0.2.0"), &fx.src).unwrap()));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(ino(&dat), before, "the same file");
        assert!(!fx.layout.partial(&v("0.2.0"), "local").exists());
        assert!(fx.builds().is_empty(), "{:?}", fx.builds());
    }

    #[tokio::test]
    async fn a_no_op_re_run_restarts_nothing() {
        let fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        // The worker runs the installed release, units and images as this run would leave them.
        fx.up().await;
        fx.systemd.calls.lock().unwrap().clear();
        fx.log.lock().unwrap().clear();
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(fx.systemctl().is_empty(), "{:?}", fx.systemctl());
        assert!(fx.text().contains("0.2.0 is installed and up to date"), "{}", fx.text());
        assert!(fx.builds().is_empty() && fx.daemon.lock().unwrap().is_some());
        let mut c = Client::hello(&socket_path(&fx.root)).await;
        c.send(&start("n1")).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain");
        // The running daemon is another release (a killed run's units started without a daemon-reload): the full path.
        fx.systemd.calls.lock().unwrap().clear();
        *fx.first_answer.lock().unwrap() = Some(DaemonSeen::Speaks(proto::VERSION, Some("0.1.0".into())));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
        assert!(fx.systemctl().iter().any(|c| c.starts_with("systemctl restart")), "{:?}", fx.systemctl());
        fx.up().await;
        fx.systemd.calls.lock().unwrap().clear();
        // A unit that differs is no no-op.
        let edited = fx.unit(CONNECTOR_UNIT).unwrap() + "# edited\n";
        std::fs::write(fx.systemd.unit_dir.join(CONNECTOR_UNIT), edited).unwrap();
        assert!(fx.run(&LocalOpts { yes: true, ..opts() }, None).await, "{}", fx.text());
        assert!(fx.systemctl().iter().any(|c| c.starts_with("systemctl restart")), "{:?}", fx.systemctl());
    }

    #[tokio::test]
    async fn a_re_run_restores_a_missing_retained_tag() {
        let fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.docker.untag("dat/box:dat-0.2.0").unwrap();
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(fx.docker.id("dat/box:dat-0.2.0").unwrap(), fx.docker.id("dat/box").unwrap());
        assert!(fx.docker.id("dat/box").unwrap().is_some());
        assert!(fx.builds().is_empty(), "{:?}", fx.builds());
    }

    #[tokio::test]
    async fn a_crash_between_state_and_symlink_heals() {
        // The state says 0.3.0 (previous 0.2.0), the link still names 0.2.0.
        let mut fx = fixture(Some("0.3.0"));
        fx.installed(&["0.2.0", "0.3.0"], "0.3.0", Some("0.2.0"));
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        fx.source(Some("0.3.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(fx.layout.current(), Some(v("0.3.0")));
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.3.0"), Some("0.2.0")));
        assert!(fx.layout.release(&v("0.2.0")).is_dir() && fx.docker.id("dat/box:dat-0.2.0").unwrap().is_some());

        // The reverse: the link names 0.3.0, the state 0.2.0 (previous 0.1.0): the state wins.
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.1.0", "0.2.0", "0.3.0"], "0.2.0", Some("0.1.0"));
        fx.layout.swap_current(&v("0.3.0")).unwrap();
        fx.source(Some("0.2.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        assert!(fx.layout.release(&v("0.1.0")).is_dir() && fx.docker.id("dat/box:dat-0.1.0").unwrap().is_some(), "previous is kept");
        assert!(!fx.layout.release(&v("0.3.0")).exists() && fx.docker.id("dat/box:dat-0.3.0").unwrap().is_none(), "0.3.0 was never installed");
    }

    #[tokio::test]
    async fn a_deleted_current_release_is_reinstalled_from_its_own_tarball() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        std::fs::remove_dir_all(fx.layout.release(&v("0.2.0"))).unwrap();
        // Another release can't install over it: the message names the way out.
        fx.source(Some("0.3.0"));
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("run `setup --local` from the 0.2.0 release tarball (unpacked outside"), "{}", fx.text());
        assert!(!fx.text().contains("aside"), "setting state.json aside would only switch homes: {}", fx.text());
        assert!(fx.builds().is_empty() && !fx.layout.release(&v("0.3.0")).exists());
        // Its own tarball copies it back first; the link (lost too) then follows.
        std::fs::remove_file(fx.layout.current_link()).unwrap();
        fx.source(Some("0.2.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(fx.layout.dat(&v("0.2.0")).exists());
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
    }

    #[tokio::test]
    async fn leaked_staging_tags_are_swept() {
        let fx = fixture(Some("0.2.0"));
        let ns = namespace(&fx.layout);
        fx.docker.put(&format!("dat/box:staging-local-{ns}-1-2"), "x");
        fx.docker.put("dat/box:staging-local-0badc0de-1-2", "x");
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(fx.staging_tags(), ["dat/box:staging-local-0badc0de-1-2"], "only this installation's");
    }

    #[test]
    fn another_installations_staging_tags_survive() {
        let a = fixture(Some("0.2.0"));
        let b = fixture_with(Some("0.2.0"), a.docker.clone());
        // B pauses at its unit question: its daemon unit names an older binary.
        let old = units(&b.root, Path::new("/old/dat"), None).unwrap();
        std::fs::create_dir_all(&b.systemd.unit_dir).unwrap();
        std::fs::write(b.systemd.unit_dir.join(DAEMON_UNIT), &old[0].1).unwrap();
        let (asked_tx, asked_rx) = std::sync::mpsc::channel::<String>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<bool>();
        let rt = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ns_b = namespace(&b.layout);
        std::thread::scope(|sc| {
            let b = &b;
            let bt = sc.spawn(move || {
                let mut ask = move |q: &str| {
                    asked_tx.send(q.to_string()).unwrap();
                    go_rx.recv().unwrap()
                };
                rt().block_on(b.run_with(&opts(), Some(&mut ask), &*b.docker))
            });
            asked_rx.recv().unwrap();
            let staged_b: Vec<String> = a.staging_tags().into_iter().filter(|t| t.contains(&ns_b)).collect();
            assert_eq!(staged_b.len(), SETUP_IMAGES.len(), "{staged_b:?}");
            assert!(rt().block_on(a.run(&opts(), None)), "{}", a.text());
            for t in &staged_b {
                assert!(a.docker.id(t).unwrap().is_some(), "A removed B's {t}");
            }
            go_tx.send(true).unwrap();
            assert!(bt.join().unwrap(), "{}", b.text());
        });
        assert!(a.staging_tags().is_empty(), "{:?}", a.staging_tags());
    }

    #[tokio::test]
    async fn a_daemon_not_under_systemd_is_stopped_by_pid_after_its_drain() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.systemd.active.lock().unwrap().clear();
        fx.systemd.active.lock().unwrap().insert(CONNECTOR_UNIT.into());
        fx.up().await;
        std::fs::write(fx.root.join("data/worker/daemon.pid"), "4242").unwrap();
        fx.source(Some("0.3.0"));
        // A pid whose cmdline names another root: refused before anything stops.
        fx.foreign.store(true, Ordering::SeqCst);
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("process 4242 isn't the dat worker daemon"), "{}", fx.text());
        assert!(!fx.text().contains("the worker is stopped"), "{}", fx.text());
        assert!(fx.systemctl().is_empty() && fx.signals.lock().unwrap().is_empty(), "{:?}", fx.systemctl());
        assert!(fx.systemd.is_active(CONNECTOR_UNIT));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        // Its own daemon: the connector alone goes by systemctl, the daemon by its pid.
        fx.foreign.store(false, Ordering::SeqCst);
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert_eq!(*fx.signals.lock().unwrap(), [4242]);
        let stops: Vec<String> = fx.systemctl().into_iter().filter(|c| c.starts_with("systemctl stop")).collect();
        assert_eq!(stops, [format!("systemctl stop {CONNECTOR_UNIT}")]);
        assert_eq!(fx.layout.current(), Some(v("0.3.0")));
    }

    /// Delegates to a `FakeDocker` whose `tag` fails: step 5's `promote` fails.
    struct FailTag<'a>(&'a FakeDocker);

    impl Docker for FailTag<'_> {
        fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
            emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
            self.0.build(root, image, tag, digest, tar, emit)
        }
        fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()> { anyhow::bail!("docker tag {src} {dst}: disk full") }
        fn untag(&self, tag: &str) -> anyhow::Result<()> { self.0.untag(tag) }
        fn label(&self, tag: &str) -> anyhow::Result<Option<String>> { self.0.label(tag) }
        fn id(&self, tag: &str) -> anyhow::Result<Option<String>> { self.0.id(tag) }
        fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>> { self.0.tags(image, prefix) }
    }

    #[tokio::test]
    async fn a_failure_after_the_units_stopped_says_the_worker_is_stopped() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        fx.source(Some("0.3.0"));
        assert!(!fx.run_with(&opts(), None, &FailTag(&fx.docker)).await);
        assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
        assert!(fx.text().contains("disk full; the worker is stopped: run this again, or \
            `systemctl --user start dat-worker dat-worker-connector`"), "{}", fx.text());
        assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
        // Nothing ran, so nothing was stopped: the same failure doesn't claim it.
        let fx = fixture(Some("0.2.0"));
        assert!(!fx.run_with(&opts(), None, &FailTag(&fx.docker)).await);
        assert!(fx.text().contains("disk full") && !fx.text().contains("the worker is stopped"), "{}", fx.text());
    }

    #[tokio::test]
    async fn a_broken_state_with_a_live_attempt_is_not_set_aside() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.1.0", "0.2.0"], "0.2.0", Some("0.1.0"));
        let o = LocalOpts { yes: true, ..opts() };
        // The apply unit runs.
        let broken = r#"{"current":"../x"}"#;
        std::fs::write(fx.layout.state_json(), broken).unwrap();
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        assert!(!fx.run(&o, None).await);
        assert!(fx.text().contains("stop `dat-worker-update` first"), "{}", fx.text());
        assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), broken);
        fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
        // Valid JSON whose attempt fails validation.
        let live = r#"{"attempt":{"id":"../a","to":"0.3.0","from":"0.2.0","step":"applying","mode":"needed","by":"owner","started_at":1}}"#;
        std::fs::write(fx.layout.state_json(), live).unwrap();
        assert!(!fx.run(&o, None).await);
        assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), live);
        assert!(fx.builds().is_empty());
        // Neither: rebuilt from the link and the one other release.
        std::fs::write(fx.layout.state_json(), broken).unwrap();
        fx.source(Some("0.2.0"));
        assert!(fx.run(&o, None).await, "{}", fx.text());
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        assert!(fx.layout.release(&v("0.1.0")).is_dir() && fx.docker.id("dat/box:dat-0.1.0").unwrap().is_some());
    }

    #[tokio::test]
    async fn a_broken_state_is_set_aside_after_yes() {
        let fx = fixture(Some("0.2.0"));
        std::fs::create_dir_all(fx.layout.update_dir()).unwrap();
        std::fs::write(fx.layout.state_json(), r#"{"current":"../x"}"#).unwrap();
        assert!(!fx.run(&opts(), Some(false)).await);
        assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), r#"{"current":"../x"}"#);
        assert_eq!(fx.asked.lock().unwrap().len(), 1);
        assert!(!fx.run(&opts(), None).await, "no terminal, no --yes: refused");
        assert!(fx.run(&opts(), Some(true)).await, "{}", fx.text());
        let aside: Vec<_> = std::fs::read_dir(fx.layout.update_dir()).unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with("state.json.broken-")).collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read_to_string(fx.layout.update_dir().join(&aside[0])).unwrap(), r#"{"current":"../x"}"#);
        assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
    }

    #[tokio::test]
    async fn setup_local_during_an_apply_changes_nothing() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0", "0.3.0"], "0.2.0", None);
        let mut s = fx.state();
        s.attempt = Some(Attempt { id: "1-0a0b0c0d".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Applying,
            mode: Mode::Needed, by: By::Controller, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None });
        state::write(&fx.layout, &s).unwrap();
        fx.layout.swap_current(&v("0.3.0")).unwrap();
        fx.source(Some("0.3.0"));
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("an update to 0.3.0 is in progress: `dat worker update status`"), "{}", fx.text());
        assert_eq!(fx.layout.current(), Some(v("0.3.0")), "the apply unit owns the link");
        assert!(fx.builds().is_empty());
    }

    #[tokio::test]
    async fn a_daemon_that_never_answers_is_reported() {
        let fx = fixture(Some("0.2.0"));
        *fx.answer.lock().unwrap() = Some(DaemonSeen::Absent);
        let o = LocalOpts { restart_wait: Duration::from_millis(10), ..opts() };
        assert!(!fx.run(&o, None).await);
        assert!(fx.text().contains("the daemon didn't start: `journalctl --user -u dat-worker`"), "{}", fx.text());
        assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert!(fx.unit(DAEMON_UNIT).is_some() && fx.unit(CONNECTOR_UNIT).is_some());
        // Another release answering: an SSH-started daemon took the root.
        *fx.answer.lock().unwrap() = Some(DaemonSeen::Speaks(proto::VERSION, Some("0.1.0".into())));
        assert!(!fx.run(&o, None).await);
        assert!(fx.text().contains("a daemon started over SSH took this root"), "{}", fx.text());
    }

    #[tokio::test]
    async fn a_package_binary_is_refused() {
        let fx = fixture(Some("0.2.0"));
        std::fs::remove_file(fx.src.join("release/policy.json")).unwrap();
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("a package install has no updater (spec §9.3): run setup --local from the release tarball"), "{}", fx.text());
        assert!(!fx.layout.update_dir().exists() && !fx.layout.releases().exists());
        assert!(fx.docker.calls.lock().unwrap().is_empty() && fx.systemctl().is_empty());
    }

    #[tokio::test]
    async fn a_failed_docker_check_stops_before_anything() {
        let fx = fixture(Some("0.2.0"));
        let answer = answering(|_| Box::pin(async { Ok(DaemonSeen::Absent) }));
        let mut emit = |line: Value| fx.log.lock().unwrap().push(line);
        let env = LocalEnv {
            root: &fx.root, layout: &fx.layout, source: Source { asset_root: fx.src.clone(), exe: fx.exe.clone(), release: fx.release.clone() },
            preflight: &no_docker, daemon_answer: &answer, docker: &*fx.docker, systemd: &fx.systemd, daemon_check: &|_, _| Ok(()), signal: &|_, _| Ok(()), ask: None,
            emit: &mut emit,
        };
        assert!(!setup_local(env, &opts()).await.unwrap());
        assert!(fx.text().contains("Docker fail install Docker"), "{}", fx.text());
        assert!(!fx.layout.update_dir().exists() && fx.docker.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn check_mode_touches_nothing() {
        let fx = fixture(Some("0.2.0"));
        fx.docker.put("dat/box", "stale");
        let o = LocalOpts { images: ImageMode::Check, ..opts() };
        assert!(!fx.run(&o, None).await, "an image to build");
        assert!(fx.text().contains("image dat/box warn"), "{}", fx.text());
        assert!(!fx.layout.releases().exists() && !fx.layout.update_dir().exists());
        assert!(fx.builds().is_empty() && fx.systemctl().is_empty());
        assert!(lock_root(&fx.root).unwrap().is_some(), "daemon.lock is free");
    }

    #[tokio::test]
    async fn the_images_missing_fix_stages_only_the_mismatched_image() {
        let fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.docker.put("dat/egress", "stale");
        let before = fx.live();
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        let builds = fx.builds();
        assert_eq!(builds.len(), 1, "{builds:?}");
        assert!(builds[0].starts_with("build dat/egress:staging-local-"), "{builds:?}");
        for (i, (image, id)) in SETUP_IMAGES.iter().zip(before).enumerate() {
            if *image != "dat/egress" {
                assert_eq!(fx.live()[i], id, "{image} untouched");
            }
        }
        let digest = fx.digests().into_iter().find(|(i, _)| i == "dat/egress").unwrap().1;
        assert_eq!(fx.docker.label("dat/egress").unwrap(), Some(digest));
        assert_eq!(fx.docker.id("dat/egress:dat-0.2.0").unwrap(), fx.docker.id("dat/egress").unwrap());
    }

    #[tokio::test]
    async fn a_busy_worker_is_refused_after_its_build_with_nothing_live_changed() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        let mut c = Client::hello(&socket_path(&fx.root)).await;
        c.send(&Msg::Start { id: "run1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap() }).await;
        c.recv().await;
        let before = fx.live();
        fx.source(Some("0.3.0"));
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("has 1 running jobs; run this again when they end"), "{}", fx.text());
        assert_eq!(fx.builds().len(), SETUP_IMAGES.len(), "built first");
        assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
        assert_eq!(fx.live(), before);
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
        assert!(!fx.systemctl().iter().any(|c| c.starts_with("systemctl stop")), "{:?}", fx.systemctl());
        eventually_admits(&mut c).await;
    }

    #[tokio::test]
    async fn a_failed_build_changes_nothing() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        fx.docker.fail_next("dat/agent-base", &["E: Unable to locate package"]);
        let before = fx.live();
        fx.source(Some("0.3.0"));
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("Unable to locate package"), "{}", fx.text());
        assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
        assert_eq!(fx.live(), before);
        assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
        assert!(fx.unit(DAEMON_UNIT).is_none() && fx.systemctl().is_empty());
        let mut c = Client::hello(&socket_path(&fx.root)).await;
        c.send(&start("n1")).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain");
    }

    #[tokio::test]
    async fn an_idle_v3_daemon_is_drained_stopped_and_replaced() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.up().await;
        let (d, docker, at_stop) = (fx.daemon.clone(), fx.docker.clone(), Arc::new(Mutex::new(None)));
        let seen = at_stop.clone();
        *fx.systemd.on_stop.lock().unwrap() = Some(Box::new(move |u| if u == DAEMON_UNIT {
            *seen.lock().unwrap() = Some(docker.calls.lock().unwrap().clone());
            end(&d);
        }));
        fx.source(Some("0.3.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
        let at_stop = at_stop.lock().unwrap().clone().expect("the daemon unit was stopped");
        assert_eq!(at_stop.iter().filter(|c| c.starts_with("build ")).count(), SETUP_IMAGES.len(), "built before the stop");
        assert!(!at_stop.iter().any(|c| c.starts_with("tag ")), "promoted only after the stop: {at_stop:?}");
        assert!(fx.daemon.lock().unwrap().is_none());
        assert_eq!(fx.layout.current(), Some(v("0.3.0")));
    }

    #[tokio::test]
    async fn an_old_daemon_is_refused_with_the_conversion_procedure() {
        let fx = fixture(Some("0.2.0"));
        let _held = lock_root(&fx.root).unwrap().unwrap();
        let _old = crate::worker::testing::old_daemon(&fx.root, 2);
        assert!(!fx.run(&opts(), None).await);
        let w = crate::worker::connector::cli::code_name(&crate::worker::hostname());
        let text = format!("a dat worker daemon without self-update runs here. On each laptop that uses {w} run `dat worker drain {w}`; \
            when no run there uses {w} and `dat worker status {w}` shows no running job, stop it here \
            (`systemctl --user stop dat-worker`, or end the `dat worker daemon` process) and run this again.");
        assert!(fx.text().contains(&text), "{}", fx.text());
        assert!(fx.builds().is_empty() && !fx.layout.releases().exists());
    }

    #[tokio::test]
    async fn an_open_attempt_refuses() {
        let fx = fixture(Some("0.3.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        let mut s = fx.state();
        s.attempt = Some(Attempt { id: "local".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Building,
            mode: Mode::Optional, by: By::Owner, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None });
        state::write(&fx.layout, &s).unwrap();
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("an update to 0.3.0 is in progress"), "{}", fx.text());
        assert!(fx.builds().is_empty() && !fx.layout.release(&v("0.3.0")).exists());
        assert_eq!(fx.state(), s);
    }

    #[tokio::test]
    async fn repair_is_cleared_by_a_release_install() {
        let fx = fixture(Some("0.2.0"));
        let mut s = State { root: Some(fx.root.clone()), repair: Some(Repair { version: "0.2.0".into(), why: "images".into() }), ..Default::default() };
        s.failed.insert("0.2.0".into(), "health".into());
        s.failed.insert("0.1.5".into(), "health".into());
        state::write(&fx.layout, &s).unwrap();
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        let s = fx.state();
        assert_eq!(s.repair, None);
        assert_eq!(s.failed.keys().collect::<Vec<_>>(), ["0.1.5"]);
    }

    #[tokio::test]
    async fn only_current_and_previous_are_retained() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.1.0", "0.2.0"], "0.2.0", Some("0.1.0"));
        fx.source(Some("0.3.0"));
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        assert!(!fx.layout.release(&v("0.1.0")).exists());
        for image in SETUP_IMAGES {
            assert_eq!(fx.docker.id(&format!("{image}:dat-0.1.0")).unwrap(), None, "{image}");
            assert!(fx.docker.id(&format!("{image}:dat-0.2.0")).unwrap().is_some(), "{image}");
        }
        assert_eq!(fx.state().previous.as_deref(), Some("0.2.0"));
        assert!(fx.layout.release(&v("0.2.0")).is_dir());
    }

    #[tokio::test]
    async fn a_second_root_is_refused_by_name() {
        let fx = fixture(Some("0.2.0"));
        state::write(&fx.layout, &State { root: Some("/first".into()), ..Default::default() }).unwrap();
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("this Unix user's worker root is /first; a second root needs another Unix user (spec §4.1)"), "{}", fx.text());
        assert!(fx.builds().is_empty());
        // The same for a unit naming another root.
        let fx = fixture(Some("0.2.0"));
        let theirs = units(Path::new("/second"), Path::new("/opt/dat"), None).unwrap();
        std::fs::create_dir_all(&fx.systemd.unit_dir).unwrap();
        std::fs::write(fx.systemd.unit_dir.join(DAEMON_UNIT), &theirs[0].1).unwrap();
        assert!(!fx.run(&opts(), None).await);
        assert!(fx.text().contains("this Unix user's worker root is /second"), "{}", fx.text());
        assert!(fx.builds().is_empty() && !fx.layout.update_dir().exists());
    }

    #[tokio::test]
    async fn a_re_run_without_the_first_runs_home_is_refused() {
        let fx = fixture(Some("0.2.0"));
        let elsewhere = tempfile::tempdir().unwrap();
        let first = Layout { home: std::fs::canonicalize(elsewhere.path()).unwrap().join("dw") };
        state::write(&first, &State { root: Some(fx.root.clone()), current: Some("0.2.0".into()), ..Default::default() }).unwrap();
        let theirs = units(&fx.root, &first.current_dat(), Some(&first.home)).unwrap();
        std::fs::create_dir_all(&fx.systemd.unit_dir).unwrap();
        std::fs::write(fx.systemd.unit_dir.join(DAEMON_UNIT), &theirs[0].1).unwrap();
        let o = LocalOpts { yes: true, ..opts() };
        assert!(!fx.run(&o, None).await);
        assert!(fx.text().contains(&format!("DAT_WORKER_HOME={}", first.home.display())), "{}", fx.text());
        assert!(fx.builds().is_empty() && !fx.layout.update_dir().exists() && !fx.layout.releases().exists());
        // A home the unit names that serves another root isn't this root's install.
        state::write(&first, &State { root: Some("/elsewhere".into()), ..Default::default() }).unwrap();
        assert!(fx.run(&o, None).await, "{}", fx.text());
    }

    #[tokio::test]
    async fn a_downgrade_needs_the_flag_and_a_yes_when_rollback_is_off() {
        let mut fx = fixture(Some("0.3.0"));
        fx.installed(&["0.3.0"], "0.3.0", None);
        let json = fx.layout.release(&v("0.3.0")).join("release.json");
        let mut info: ReleaseInfo = serde_json::from_slice(&std::fs::read(&json).unwrap()).unwrap();
        info.rollback_to_previous = false;
        std::fs::write(&json, serde_json::to_vec(&info).unwrap()).unwrap();
        fx.source(Some("0.2.0"));
        assert!(!fx.run(&opts(), Some(true)).await);
        assert!(fx.text().contains("0.2.0 is older than the installed 0.3.0: add --allow-downgrade"), "{}", fx.text());
        assert!(fx.asked.lock().unwrap().is_empty());
        let o = LocalOpts { allow_downgrade: true, ..opts() };
        assert!(!fx.run(&o, Some(false)).await);
        assert!(fx.asked.lock().unwrap()[0].contains("can't read what 0.3.0 wrote"), "{:?}", fx.asked.lock().unwrap());
        assert!(fx.builds().is_empty() && fx.state().current.as_deref() == Some("0.3.0"));
        assert!(fx.run(&o, Some(true)).await, "{}", fx.text());
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.3.0")));
    }

    #[tokio::test]
    async fn a_checkout_install_replaces_its_differing_unit_only_after_yes() {
        let mut fx = fixture(None);
        // A checkout install for this root, from its debug build: the units run that binary.
        fx.exe = fx.src.join("target/debug/dat");
        assert!(fx.run(&opts(), None).await, "{}", fx.text());
        let checkout_unit = fx.unit(DAEMON_UNIT).unwrap();
        assert!(checkout_unit.contains(&format!("ExecStart={}/target/debug/dat --root", fx.src.display())), "{checkout_unit}");
        assert!(!checkout_unit.contains("Environment="), "{checkout_unit}");
        assert_eq!(fx.state(), State { root: Some(fx.root.clone()), ..Default::default() });
        assert!(fx.docker.tags("dat/box", "dat-").unwrap().is_empty(), "no retained tags");
        assert!(fx.docker.id("dat/box").unwrap().is_some());
        // A release over it asks before replacing the units.
        fx.source(Some("0.2.0"));
        assert!(!fx.run(&opts(), Some(false)).await);
        assert_eq!(fx.asked.lock().unwrap().len(), 1);
        assert_eq!(fx.unit(DAEMON_UNIT).unwrap(), checkout_unit);
        assert!(fx.staging_tags().is_empty() && fx.state().current.is_none());
        assert!(fx.run(&opts(), Some(true)).await, "{}", fx.text());
        assert!(fx.unit(DAEMON_UNIT).unwrap().contains("current/dev-agent-team/target/release/dat"));
        // A checkout on a layout worker is refused (decision 8).
        fx.source(None);
        assert!(!fx.run(&opts(), Some(true)).await);
        assert!(fx.text().contains("this worker runs release 0.2.0 with self-update; run `setup --local` from a release tarball, or remove"),
            "{}", fx.text());
    }

    /// Delegates to a `FakeDocker`; the first build waits for `go` after signalling `entered`.
    struct Blocking<'a> {
        inner: &'a FakeDocker,
        entered: tokio::sync::Notify,
        go: tokio::sync::Notify,
        once: AtomicBool,
    }

    impl Docker for Blocking<'_> {
        fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
            emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
            Box::pin(async move {
                if !self.once.swap(true, Ordering::SeqCst) {
                    self.entered.notify_one();
                    self.go.notified().await;
                }
                self.inner.build(root, image, tag, digest, tar, emit).await
            })
        }
        fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()> { self.inner.tag(src, dst) }
        fn untag(&self, tag: &str) -> anyhow::Result<()> { self.inner.untag(tag) }
        fn label(&self, tag: &str) -> anyhow::Result<Option<String>> { self.inner.label(tag) }
        fn id(&self, tag: &str) -> anyhow::Result<Option<String>> { self.inner.id(tag) }
        fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>> { self.inner.tags(image, prefix) }
    }

    #[tokio::test]
    async fn an_incompatible_hello_meanwhile_sees_the_owner_installing() {
        let fx = fixture(Some("0.2.0"));
        let d = Blocking { inner: &fx.docker, entered: Default::default(), go: Default::default(), once: AtomicBool::new(false) };
        let probe = async {
            d.entered.notified().await;
            let during = state::installing(&fx.layout);
            d.go.notify_one();
            during
        };
        let o = opts();
        let (ok, during) = tokio::join!(fx.run_with(&o, None, &d), probe);
        assert!(ok, "{}", fx.text());
        assert!(during, "install.lock is held while building");
        assert!(!state::installing(&fx.layout));
    }

    /// Delegates to a `FakeSystemd`; the first `daemon-reload` signals `entered` and waits for `go`.
    struct PausedReload<'a> {
        inner: &'a FakeSystemd,
        entered: std::sync::mpsc::Sender<()>,
        go: Mutex<std::sync::mpsc::Receiver<()>>,
        once: AtomicBool,
    }

    impl Systemd for PausedReload<'_> {
        fn systemctl(&self, args: &[&str]) -> anyhow::Result<()> {
            if args == ["daemon-reload"] && !self.once.swap(true, Ordering::SeqCst) {
                self.entered.send(()).unwrap();
                self.go.lock().unwrap().recv().unwrap();
            }
            self.inner.systemctl(args)
        }
        fn is_active(&self, unit: &str) -> bool { self.inner.is_active(unit) }
        fn run_transient(&self, unit: &str, env: &[(String, String)], argv: &[String]) -> anyhow::Result<()> {
            self.inner.run_transient(unit, env, argv)
        }
        fn journal_tail(&self, unit: &str, n: usize) -> String { self.inner.journal_tail(unit, n) }
        fn linger(&self) -> Option<bool> { self.inner.linger() }
        fn unit_dir(&self) -> PathBuf { self.inner.unit_dir() }
    }

    /// Installer A has installed its files and is about to restart: B on the same home must not install and
    /// restart in between (A's restart would then kill a job B's daemon admitted).
    #[test]
    fn a_second_installer_waits_out_the_firsts_restart() {
        let fx = fixture(Some("0.2.0"));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let paused = PausedReload { inner: &fx.systemd, entered: entered_tx, go: Mutex::new(go_rx), once: AtomicBool::new(false) };
        let rt = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        std::thread::scope(|sc| {
            let (fx, paused, go_tx) = (&fx, &paused, go_tx);
            let a = sc.spawn(move || rt().block_on(fx.run_on(&opts(), None, &*fx.docker, paused)));
            entered_rx.recv().unwrap();
            let before = fx.systemctl().len();
            assert!(!rt().block_on(fx.run(&LocalOpts { yes: true, ..opts() }, None)), "B ran while A was restarting");
            assert!(fx.text().contains("another `setup --local` runs for"), "{}", fx.text());
            assert_eq!(fx.systemctl().len(), before, "B touched no unit");
            go_tx.send(()).unwrap();
            assert!(a.join().unwrap(), "{}", fx.text());
        });
        assert!(!state::installing(&fx.layout), "A let install.lock go at the end");
    }

    /// No daemon at step 2: daemon.lock isn't held through the build (a daemon may start meanwhile), and one that
    /// did is drained and stopped at step 4 like any other.
    #[tokio::test]
    async fn a_daemon_started_during_the_build_is_drained() {
        let mut fx = fixture(Some("0.2.0"));
        fx.installed(&["0.2.0"], "0.2.0", None);
        fx.source(Some("0.3.0"));
        let d = Blocking { inner: &fx.docker, entered: Default::default(), go: Default::default(), once: AtomicBool::new(false) };
        let probe = async {
            d.entered.notified().await;
            let free = lock_root(&fx.root).unwrap().is_some();
            if free {
                fx.up().await;
            }
            d.go.notify_one();
            free
        };
        let o = opts();
        let (ok, free) = tokio::join!(fx.run_with(&o, None, &d), probe);
        assert!(free, "daemon.lock is free during the build");
        assert!(ok, "{}", fx.text());
        assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
        assert!(fx.daemon.lock().unwrap().is_none(), "drained and stopped");
        assert_eq!(fx.layout.current(), Some(v("0.3.0")));
    }

    #[test]
    fn a_daemon_cmdline_names_the_root_through_a_symlink_or_relative_to_its_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tmp.path()).unwrap().join("worker");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("via");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let line = |args: &[&str]| args.iter().flat_map(|a| a.bytes().chain([0])).collect::<Vec<u8>>();
        let (l, r) = (link.to_str().unwrap(), real.to_str().unwrap());
        let cwd = Path::new("/");
        assert!(names_root(&line(&["/h/dat", "--root", r, "worker", "daemon"]), &real, cwd));
        assert!(names_root(&line(&["/h/dat", "--root", l, "worker", "daemon"]), &real, cwd), "a non-canonical --root");
        assert!(names_root(&line(&["/h/dat", &format!("--root={l}"), "worker", "daemon"]), &real, cwd));
        assert!(names_root(&line(&["dat", "--root", "via", "worker", "daemon"]), &real, tmp.path()), "relative to its cwd");
        assert!(!names_root(&line(&["/h/dat", "--root", tmp.path().to_str().unwrap(), "worker", "daemon"]), &real, cwd));
        assert!(!names_root(&line(&["/h/dat", "--root", r, "worker", "connector", "serve"]), &real, cwd));
        assert!(!names_root(&line(&["/h/dat", r, "worker", "daemon"]), &real, cwd), "no --root");
        // `worker daemon` is the subcommand, not two words anywhere.
        assert!(!names_root(&line(&["/h/dat", "--root", r, "worker", "connector", "daemon"]), &real, cwd));
        assert!(!names_root(&line(&["/h/dat", "--root", r, "daemon", "worker"]), &real, cwd));
    }
}
