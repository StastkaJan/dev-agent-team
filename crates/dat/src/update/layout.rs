//! The asset home (spec §9.3): `releases/<v>/`, the `current` symlink, `update/`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};

use super::manifest::ReleaseInfo;
use super::state::{State, Step};
use super::version::Release;

/// Where an asset tree's `dat` sits below its root.
const DAT_IN_TREE: [&str; 3] = ["target", "release", "dat"];
/// The asset root's name inside `releases/<v>/`.
const TREE: &str = "dev-agent-team";
/// The temporary trees' prefixes in `releases/`: a leading dot, so no such name parses as a release.
const PARTIAL: &str = ".partial-";
const STALE: &str = ".stale-";

/// Whether a `releases/` entry is a temporary tree (`Layout::partial`, `Layout::stale`).
pub fn is_temporary(name: &str) -> bool {
    name.starts_with(PARTIAL) || name.starts_with(STALE)
}

/// The asset home: `~/.local/share/dat-worker` unless the binary or the environment says otherwise (decision 1).
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub home: PathBuf,
}

impl Layout {
    /// Decision 1: `$DAT_WORKER_HOME`, else `$XDG_DATA_HOME/dat-worker`, else `$HOME/.local/share/dat-worker`
    /// (an empty variable counts as unset). A relative `DAT_WORKER_HOME` is an error; a relative `XDG_DATA_HOME` or
    /// `HOME` counts as unset (the XDG spec): the units name the home, and systemd takes only absolute paths.
    /// Only `main` (and `for_process`) call it.
    pub fn from_env() -> anyhow::Result<Layout> {
        Layout::from_vars(&|k| std::env::var_os(k))
    }

    /// `from_env` over the variables `env` gives.
    pub fn from_vars(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<Layout> {
        let var = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(h) = var("DAT_WORKER_HOME").filter(|h| !h.is_absolute()) {
            bail!("DAT_WORKER_HOME={} is not an absolute path: set it to one (a quoted `~` isn't expanded)", h.display());
        }
        let var = |k: &str| var(k).filter(|p| p.is_absolute());
        let home = var("DAT_WORKER_HOME")
            .or_else(|| var("XDG_DATA_HOME").map(|d| d.join("dat-worker")))
            .or_else(|| var("HOME").map(|h| h.join(".local/share/dat-worker")));
        match home {
            Some(home) => Ok(Layout { home }),
            None => bail!("can't find the dat-worker home: set DAT_WORKER_HOME or HOME"),
        }
    }

    /// Decision 1: `<home>` when `exe` (canonicalized) is `<home>/releases/<v>/dev-agent-team/target/release/dat`.
    pub fn of_exe(exe: &Path) -> Option<Layout> {
        let exe = std::fs::canonicalize(exe).ok()?;
        let (releases, _) = release_of(&exe)?;
        if releases.file_name()? != "releases" {
            return None;
        }
        Some(Layout { home: releases.parent()?.to_path_buf() })
    }

    /// `of_exe(current_exe)`, else `from_env()`: what the daemon, the connector and the apply unit use.
    pub fn for_process() -> anyhow::Result<Layout> {
        match std::env::current_exe().ok().and_then(|exe| Layout::of_exe(&exe)) {
            Some(l) => Ok(l),
            None => Layout::from_env(),
        }
    }

    pub fn releases(&self) -> PathBuf {
        self.home.join("releases")
    }

    pub fn release(&self, v: &Release) -> PathBuf {
        self.releases().join(v.as_str())
    }

    /// `releases/.partial-<v>-<owner>`: `owner` is an attempt id, or `local`. The leading dot keeps every temporary
    /// tree out of the release names (`0.2.0-alpha.partial-1` is a valid release); see `is_temporary`.
    pub fn partial(&self, v: &Release, owner: &str) -> PathBuf {
        self.releases().join(format!("{PARTIAL}{v}-{owner}"))
    }

    /// `releases/.stale-<v>`: a differing `releases/<v>` moved aside before its removal.
    pub fn stale(&self, v: &Release) -> PathBuf {
        self.releases().join(format!("{STALE}{v}"))
    }

    pub fn asset_root(&self, v: &Release) -> PathBuf {
        self.release(v).join(TREE)
    }

    pub fn dat(&self, v: &Release) -> PathBuf {
        DAT_IN_TREE.iter().fold(self.asset_root(v), |p, c| p.join(c))
    }

    pub fn current_link(&self) -> PathBuf {
        self.home.join("current")
    }

    /// What the units run: `home/current/dev-agent-team/target/release/dat`.
    pub fn current_dat(&self) -> PathBuf {
        DAT_IN_TREE.iter().fold(self.current_link().join(TREE), |p, c| p.join(c))
    }

    /// `home/update` (0700; created by `state::{write, lock, try_install_lock}`).
    pub fn update_dir(&self) -> PathBuf {
        self.home.join("update")
    }

    pub fn state_json(&self) -> PathBuf {
        self.update_dir().join("state.json")
    }

    pub fn state_lock(&self) -> PathBuf {
        self.update_dir().join("state.lock")
    }

    /// Held by `setup --local` for its whole run (decision 3).
    pub fn install_lock(&self) -> PathBuf {
        self.update_dir().join("install.lock")
    }

    pub fn healthy(&self, attempt: &str) -> PathBuf {
        self.update_dir().join(format!("healthy-{attempt}"))
    }

    /// Created by `dat worker update apply <attempt>` under state.lock before it touches anything (decision 26).
    pub fn apply_started(&self, attempt: &str) -> PathBuf {
        self.update_dir().join(format!("apply-started-{attempt}"))
    }

    /// The release `current` points at (`readlink`), if any: only a `releases/<v>` target, as `swap_current` writes it.
    pub fn current(&self) -> Option<Release> {
        let target = std::fs::read_link(self.current_link()).ok()?;
        let v = Release::parse(target.file_name()?.to_str()?).ok()?;
        (target == Path::new("releases").join(v.as_str())).then_some(v)
    }

    /// Points `current` at `releases/<v>` (relative, so the home can move): a new symlink renamed over the old one.
    pub fn swap_current(&self, v: &Release) -> anyhow::Result<()> {
        let tmp = self.home.join(".current.tmp");
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", tmp.display()));
            }
            _ => {}
        }
        std::os::unix::fs::symlink(format!("releases/{v}"), &tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        std::fs::rename(&tmp, self.current_link())
            .with_context(|| format!("replacing {}", self.current_link().display()))?;
        sync_dir(&self.home)
    }

    /// Decision 19: re-points `current` at `state.current` when they differ (idempotent). Does nothing while an
    /// attempt is applying or rolling back (the apply unit owns the link), including a step this build doesn't know.
    pub fn follow_state(&self, s: &State) -> anyhow::Result<()> {
        if s.attempt.as_ref().is_some_and(|a| matches!(a.step, Step::Applying | Step::RollingBack | Step::Unknown)) {
            return Ok(());
        }
        let Some(want) = &s.current else { return Ok(()) };
        let want = Release::parse(want).context("update/state.json: current")?;
        if self.current().as_ref() == Some(&want) {
            return Ok(());
        }
        if !self.release(&want).is_dir() {
            bail!("update/state.json names current {want}, but {} is missing", self.release(&want).display());
        }
        self.swap_current(&want)
    }

    /// `releases/<v>/release.json` (decision 4), if it is there and parses.
    pub fn release_info(&self, v: &Release) -> Option<ReleaseInfo> {
        let text = std::fs::read(self.release(v).join("release.json")).ok()?;
        serde_json::from_slice(&text).ok()
    }
}

/// `<x>` for `<x>/target/release/dat`.
fn tree_of(exe: &Path) -> Option<&Path> {
    let mut p = exe;
    for c in DAT_IN_TREE.iter().rev() {
        if p.file_name()? != *c {
            return None;
        }
        p = p.parent()?;
    }
    Some(p)
}

/// For a canonical `<releases>/<v>/dev-agent-team/target/release/dat`: `<releases>` (any name) and `<v>`.
fn release_of(exe: &Path) -> Option<(&Path, Release)> {
    let tree = tree_of(exe)?;
    if tree.file_name()? != TREE {
        return None;
    }
    let release = tree.parent()?;
    let v = Release::parse(release.file_name()?.to_str()?).ok()?;
    Some((release.parent()?, v))
}

/// Makes a rename inside `dir` durable.
pub(crate) fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
}

/// What runs: a release of this layout, or anything else (a checkout).
#[derive(Debug, Clone, PartialEq)]
pub enum Install {
    Layout { layout: Layout, version: Release },
    Checkout { asset_root: PathBuf },
}

impl Install {
    /// Decision 6, for the binary at `exe` (canonicalized here): a layout install when it is
    /// `<layout>/releases/<v>/dev-agent-team/target/release/dat` (the shape `Layout::of_exe` accepts); else a
    /// checkout whose asset root is three levels up.
    pub fn of_exe(exe: &Path, layout: &Layout) -> Install {
        let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let releases = std::fs::canonicalize(layout.releases()).unwrap_or_else(|_| layout.releases());
        match release_of(&exe) {
            Some((r, version)) if r == releases => Install::Layout { layout: layout.clone(), version },
            _ => Install::Checkout { asset_root: exe.ancestors().nth(3).unwrap_or(Path::new("/")).to_path_buf() },
        }
    }

    pub fn asset_root(&self) -> PathBuf {
        match self {
            Install::Layout { layout, version } => layout.asset_root(version),
            Install::Checkout { asset_root } => asset_root.clone(),
        }
    }

    /// The dat-proxy that dat/proxy's context is built from (`asset_root/target/release/dat-proxy`).
    pub fn proxy_bin(&self) -> PathBuf {
        self.asset_root().join("target/release/dat-proxy")
    }

    /// The binary prebuilt image `image`'s context carries: `target/release/dat-mcp` for dat/mcp,
    /// else `proxy_bin` (unused by images that carry none).
    pub fn prebuilt_bin(&self, image: &str) -> PathBuf {
        match image {
            "dat/mcp" => self.asset_root().join("target/release/dat-mcp"),
            _ => self.proxy_bin(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Release { Release::parse(s).unwrap() }

    #[test]
    fn current_swaps_atomically_and_reads_back() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        assert_eq!(l.current(), None);
        for r in ["0.1.0", "0.2.0"] {
            std::fs::create_dir_all(l.asset_root(&v(r))).unwrap();
            l.swap_current(&v(r)).unwrap();
            assert_eq!(l.current(), Some(v(r)));
        }
        assert_eq!(std::fs::read_link(l.current_link()).unwrap(), Path::new("releases/0.2.0"), "relative, so the home can move");
        assert!(l.current_dat().ends_with("current/dev-agent-team/target/release/dat"));
        // Only the target swap_current writes names a release.
        for odd in ["/elsewhere/0.2.0", "other/0.2.0", "releases/x/0.2.0", "./releases/0.2.0"] {
            std::fs::remove_file(l.current_link()).unwrap();
            std::os::unix::fs::symlink(odd, l.current_link()).unwrap();
            assert_eq!(l.current(), None, "{odd}");
        }
    }

    #[test]
    fn the_link_follows_the_state_except_under_an_apply() {
        use crate::update::state::{Attempt, By, Mode};
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        for r in ["0.1.0", "0.2.0"] {
            std::fs::create_dir_all(l.asset_root(&v(r))).unwrap();
        }
        l.swap_current(&v("0.2.0")).unwrap();
        let mut s = State { current: Some("0.1.0".into()), ..Default::default() };
        s.attempt = Some(Attempt { id: "local".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Applying, mode: Mode::Needed,
            by: By::Owner, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None });
        l.follow_state(&s).unwrap();
        assert_eq!(l.current(), Some(v("0.2.0")), "the apply unit owns the link");
        s.attempt.as_mut().unwrap().step = Step::RollingBack;
        l.follow_state(&s).unwrap();
        assert_eq!(l.current(), Some(v("0.2.0")), "and keeps it through a rollback");
        s.attempt = None;
        l.follow_state(&s).unwrap();
        l.follow_state(&s).unwrap();
        assert_eq!(l.current(), Some(v("0.1.0")));
        s.current = Some("0.3.0".into());
        assert!(l.follow_state(&s).is_err(), "never a dangling link");
        assert_eq!(l.current(), Some(v("0.1.0")));
    }

    #[test]
    fn a_relative_home_is_refused_or_ignored() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| std::ffi::OsString::from(*v))
        };
        let e = Layout::from_vars(&env(&[("DAT_WORKER_HOME", "~/dat-home"), ("HOME", "/home/o")])).unwrap_err();
        assert!(format!("{e:#}").contains("DAT_WORKER_HOME") && format!("{e:#}").contains("~/dat-home"), "{e:#}");
        // The XDG spec: a relative XDG_DATA_HOME is ignored.
        let l = Layout::from_vars(&env(&[("XDG_DATA_HOME", "data"), ("HOME", "/home/o")])).unwrap();
        assert_eq!(l.home, Path::new("/home/o/.local/share/dat-worker"));
        let l = Layout::from_vars(&env(&[("XDG_DATA_HOME", "/x/data"), ("HOME", "/home/o")])).unwrap();
        assert_eq!(l.home, Path::new("/x/data/dat-worker"));
        // A relative HOME is no home either: an error, never a panic.
        assert!(Layout::from_vars(&env(&[("HOME", "o")])).is_err());
        assert!(Layout::from_vars(&env(&[("XDG_DATA_HOME", "data"), ("HOME", "o")])).is_err());
    }

    #[test]
    fn an_install_is_a_layout_release_only_under_releases() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().join("home") };
        let exe = l.dat(&v("0.1.0"));
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        std::fs::create_dir_all(l.asset_root(&v("0.1.0"))).unwrap();
        l.swap_current(&v("0.1.0")).unwrap();
        let via_current = l.current_dat();
        assert_eq!(Install::of_exe(&via_current, &l), Install::Layout { layout: l.clone(), version: v("0.1.0") });
        let co = d.path().join("checkout/target/release/dat");
        std::fs::create_dir_all(co.parent().unwrap()).unwrap();
        std::fs::write(&co, "").unwrap();
        assert_eq!(Install::of_exe(&co, &l), Install::Checkout { asset_root: std::fs::canonicalize(d.path().join("checkout")).unwrap() });
        // The home comes from the binary, whatever the environment says (decision 1).
        assert_eq!(Layout::of_exe(&via_current), Some(Layout { home: std::fs::canonicalize(d.path().join("home")).unwrap() }));
        assert_eq!(Layout::of_exe(&co), None);
        // A dat that isn't at target/release/dat of a release's tree is no managed install, for both.
        let stray = l.asset_root(&v("0.1.0")).join("bin/debug/dat");
        std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
        std::fs::write(&stray, "").unwrap();
        assert_eq!(Layout::of_exe(&stray), None);
        assert!(matches!(Install::of_exe(&stray, &l), Install::Checkout { .. }), "{:?}", Install::of_exe(&stray, &l));
    }
}
