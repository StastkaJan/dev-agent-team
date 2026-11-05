//! `update/state.json` (spec §9.4 "Attempt states") and the locks beside it.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::layout::{sync_dir, Layout};
use super::version::Release;

/// `update/state.json`: the source of truth for `current` and `previous` (decision 19). Versions are release
/// strings; `read` refuses a file whose versions, attempt id or staged tags are malformed (decision 22).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The state root this install serves (decision 2).
    pub root: Option<PathBuf>,
    pub current: Option<String>,
    pub previous: Option<String>,
    pub attempt: Option<Attempt>,
    /// Release → why it failed.
    pub failed: BTreeMap<String, String>,
    /// Release → why it needs a manual install (decision 2).
    pub manual: BTreeMap<String, String>,
    pub repair: Option<Repair>,
    /// The last release a controller's hello named (decision 2).
    pub asked: Option<String>,
    /// Top-level fields a later release added: kept and written back, never erased by an older build (decision 22).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Repair {
    pub version: String,
    pub why: String,
}

/// One attempt (spec §9.4). R2c moves it; R2b only reads `attempt.is_some()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub id: String,
    pub to: String,
    pub from: String,
    pub step: Step,
    pub mode: Mode,
    pub by: By,
    /// Unix seconds; the 6 h transient bound counts from it (spec §9.4 "Superseding").
    pub started_at: i64,
    /// `<image>:staging-<id>` tags this attempt created (spec §9.4 step 2).
    #[serde(default)]
    pub staged: Vec<String>,
    /// A return to the retained `previous` (no download).
    #[serde(default)]
    pub back: bool,
    #[serde(default)]
    pub waiting_for: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Fetching,
    Building,
    Draining,
    Applying,
    /// The apply unit is restarting `from` after `to` failed (R2c decision 19); a re-run of `apply` finishes it.
    RollingBack,
    /// A step a later release added (decision 22): an open attempt, never a broken file.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Optional,
    Needed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Controller,
    Owner,
}

/// A missing file is the default; a file that doesn't parse, or fails decision 22, is an error (never a silent reset).
pub fn read(l: &Layout) -> anyhow::Result<State> {
    read_path(&l.state_json())
}

/// `read` of the file at `path` (the daemon's gate knows the path, not the layout).
pub fn read_path(path: &Path) -> anyhow::Result<State> {
    let text = match std::fs::read(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let s: State = serde_json::from_slice(&text).with_context(|| format!("{} is broken", path.display()))?;
    s.check().with_context(|| format!("{} is broken", path.display()))?;
    Ok(s)
}

/// Atomic (tmp + fsync + rename), 0600. Refuses a state `read` would call broken, and one whose attempt is at a
/// step this build doesn't know: rewriting it would erase a later build's step (decision 22).
pub fn write(l: &Layout, s: &State) -> anyhow::Result<()> {
    s.check().context("refusing to write update/state.json")?;
    if s.attempt.as_ref().is_some_and(|a| a.step == Step::Unknown) {
        bail!("refusing to write update/state.json: its attempt is at a step this build doesn't know (a later release's); \
               let that release finish it");
    }
    let dir = update_dir(l)?;
    let (path, tmp) = (l.state_json(), dir.join("state.json.tmp"));
    let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(&serde_json::to_vec(s)?).and_then(|()| f.sync_all())
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    sync_dir(&dir)
}

impl State {
    /// Decision 22: every field that feeds a path, a tag or a binary keeps its shape.
    fn check(&self) -> anyhow::Result<()> {
        if let Some(root) = &self.root {
            if !root.is_absolute() {
                bail!("root {} is not absolute", root.display());
            }
        }
        let versions = [&self.current, &self.previous, &self.asked].into_iter().flatten()
            .chain(self.failed.keys())
            .chain(self.manual.keys())
            .chain(self.repair.as_ref().map(|r| &r.version));
        for v in versions {
            Release::parse(v)?;
        }
        if let Some(a) = &self.attempt {
            if !attempt_id(&a.id) {
                bail!("attempt id {:?} is not <unix>-<8 hex> or local", a.id);
            }
            Release::parse(&a.to).context("attempt.to")?;
            Release::parse(&a.from).context("attempt.from")?;
            for tag in &a.staged {
                if !staged_tag(tag, &a.id) {
                    bail!("staged tag {tag:?} is not dat/<name>:staging-{}", a.id);
                }
            }
        }
        Ok(())
    }
}

/// `^[0-9]+-[0-9a-f]{8}$` or `local`.
fn attempt_id(id: &str) -> bool {
    if id == "local" {
        return true;
    }
    let Some((secs, hex)) = id.split_once('-') else { return false };
    !secs.is_empty() && secs.bytes().all(|b| b.is_ascii_digit())
        && hex.len() == 8 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `^dat/[a-z0-9-]+:staging-<id>$`.
fn staged_tag(tag: &str, id: &str) -> bool {
    let Some(rest) = tag.strip_prefix("dat/") else { return false };
    let Some((name, suffix)) = rest.split_once(':') else { return false };
    !name.is_empty() && name.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        && suffix.strip_prefix("staging-") == Some(id)
}

/// `update/`, created 0700.
fn update_dir(l: &Layout) -> anyhow::Result<PathBuf> {
    let dir = l.update_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restricting {}", dir.display()))?;
    Ok(dir)
}

/// A held `flock`, released when the guard drops.
pub struct Locked {
    _f: File,
}

impl Drop for Locked {
    /// Unlocks explicitly: a child forked by another thread holds a copy of the fd until its exec (the fd is
    /// `O_CLOEXEC`), and closing ours alone would leave the lock held through that copy.
    fn drop(&mut self) {
        let _ = self._f.unlock();
    }
}

fn open_lock(l: &Layout, path: &Path) -> anyhow::Result<File> {
    update_dir(l)?;
    OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(path)
        .with_context(|| format!("opening {}", path.display()))
}

fn try_flock(f: File, path: &Path) -> anyhow::Result<Option<Locked>> {
    match f.try_lock() {
        Ok(()) => Ok(Some(Locked { _f: f })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// `update/state.lock` (flock), held while the guard lives. Blocks the thread for up to `wait`
/// (async callers use `spawn_blocking`).
pub fn lock(l: &Layout, wait: Duration) -> anyhow::Result<Locked> {
    let path = l.state_lock();
    let f = open_lock(l, &path)?;
    let deadline = Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Locked { _f: f }),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(TryLockError::WouldBlock) => bail!("update/state.lock is held (another update step runs)"),
            Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("locking {}", path.display())),
        }
    }
}

/// No wait: `Ok(None)` when held (R2d's hello path never blocks on it, round-1 ab-M10).
pub fn try_lock(l: &Layout) -> anyhow::Result<Option<Locked>> {
    let path = l.state_lock();
    try_flock(open_lock(l, &path)?, &path)
}

/// `update/install.lock`: `Ok(None)` when another process holds it.
pub fn try_install_lock(l: &Layout) -> anyhow::Result<Option<Locked>> {
    let path = l.install_lock();
    try_flock(open_lock(l, &path)?, &path)
}

/// The apply unit's startup fence (R2c decision 26, Task 5 step 0): under state.lock, when attempt `id` is open in
/// `applying` or `rolling_back`, creates `update/apply-started-<id>` (idempotent) and returns `true`; otherwise
/// returns `false` (`NotOpen`) and creates nothing. The driver's launch-failure ending holds the same lock across
/// its checks of this marker and its write, so exactly one of them wins.
#[allow(dead_code)] // used by Task 5 (`apply`'s step 0); the engine's tests use it now
pub(crate) fn claim_apply(l: &Layout, id: &str, wait: Duration) -> anyhow::Result<bool> {
    let _held = lock(l, wait)?;
    let s = read(l)?;
    if !s.attempt.as_ref().is_some_and(|a| a.id == id && matches!(a.step, Step::Applying | Step::RollingBack)) {
        return Ok(false);
    }
    let marker = l.apply_started(id);
    OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&marker)
        .with_context(|| format!("creating {}", marker.display()))?;
    sync_dir(&l.update_dir())?;
    Ok(true)
}

/// True while some process holds install.lock (R2d's hello). Creates nothing: no file means no holder.
#[allow(dead_code)] // used by R2c
pub fn installing(l: &Layout) -> bool {
    let Ok(f) = File::open(l.install_lock()) else { return false };
    matches!(f.try_lock(), Err(TryLockError::WouldBlock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_and_a_broken_file_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        assert_eq!(read(&l).unwrap(), State::default());
        // The brief's id `a1` is not a valid attempt id under decision 22 (`^[0-9]+-[0-9a-f]{8}$` or `local`).
        let s = State {
            root: Some("/home/o/dat-worker".into()), current: Some("0.1.0".into()),
            attempt: Some(Attempt { id: "1-0a0b0c0d".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Draining, mode: Mode::Needed,
                by: By::Controller, started_at: 5, staged: vec!["dat/box:staging-1-0a0b0c0d".into()], back: false, waiting_for: Some(1), last_error: None }),
            ..Default::default()
        };
        write(&l, &s).unwrap();
        let text = std::fs::read_to_string(l.state_json()).unwrap();
        assert!(text.contains(r#""step":"draining""#) && text.contains(r#""mode":"needed""#), "{text}");
        assert_eq!(read(&l).unwrap(), s);
        // Decision 22: fields that would leave their place are a broken file.
        for bad in [r#"{"current":"../../x"}"#, r#"{"attempt":{"id":"../a","to":"0.2.0","from":"0.1.0","step":"draining","mode":"needed","by":"owner","started_at":1}}"#,
                    r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"needed","by":"owner","started_at":1,"staged":["postgres:16"]}}"#,
                    r#"{"previous":"../x"}"#, r#"{"asked":"v0.2.0"}"#, r#"{"failed":{"../x":"why"}}"#, r#"{"manual":{"0.2.0/..":"why"}}"#,
                    r#"{"repair":{"version":"../x","why":"w"}}"#, r#"{"root":"home/o/dat-worker"}"#,
                    r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"needed","by":"owner","started_at":1,"staged":["dat/box:staging-2-0a0b0c0d"]}}"#] {
            std::fs::write(l.state_json(), bad).unwrap();
            assert!(read(&l).is_err(), "{bad}");
        }
        std::fs::write(l.state_json(), "{not json").unwrap();
        assert!(read(&l).is_err());
    }

    #[test]
    fn a_later_step_is_an_open_attempt_not_a_broken_file() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        std::fs::create_dir_all(l.update_dir()).unwrap();
        std::fs::write(l.state_json(), r#"{"attempt":{"id":"local","to":"0.2.0","from":"0.1.0","step":"verifying","mode":"needed","by":"owner","started_at":1},"later":1}"#).unwrap();
        assert_eq!(read(&l).unwrap().attempt.unwrap().step, Step::Unknown);
        let mut s = State { current: Some("v0.1.0".into()), ..Default::default() };
        assert!(write(&l, &s).is_err(), "write refuses what read would call broken");
        s.current = Some("0.1.0".into());
        let mut later = read(&l).unwrap();
        later.current = Some("0.1.0".into());
        let e = write(&l, &later).unwrap_err();
        assert!(format!("{e:#}").contains("step this build doesn't know"), "{e:#}");
        assert!(std::fs::read_to_string(l.state_json()).unwrap().contains("verifying"), "the later build's step survives");
        std::fs::remove_file(l.state_json()).unwrap();
        write(&l, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(l.state_json()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(l.update_dir()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    /// A newer release's additional top-level fields survive an older build's rewrite (decision 22).
    #[test]
    fn a_later_releases_fields_survive_a_rewrite() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        std::fs::create_dir_all(l.update_dir()).unwrap();
        std::fs::write(l.state_json(), r#"{"current":"0.3.0","channel":{"name":"beta"},"pinned":true}"#).unwrap();
        let mut s = read(&l).unwrap();
        s.current = Some("0.2.0".into());
        s.previous = Some("0.3.0".into());
        write(&l, &s).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(l.state_json()).unwrap()).unwrap();
        assert_eq!((v["current"].as_str(), v["previous"].as_str()), (Some("0.2.0"), Some("0.3.0")));
        assert_eq!((&v["channel"], &v["pinned"]), (&serde_json::json!({"name": "beta"}), &serde_json::json!(true)), "{v}");
    }

    #[test]
    fn rolling_back_is_a_known_step_that_round_trips() {
        // R2c decision 19: written by the apply unit, so this build must write and read it.
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let s = State {
            current: Some("0.1.0".into()),
            attempt: Some(Attempt { id: "1-0a0b0c0d".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::RollingBack, mode: Mode::Needed,
                by: By::Owner, started_at: 1, staged: vec![], back: false, waiting_for: None, last_error: None }),
            ..Default::default()
        };
        write(&l, &s).unwrap();
        assert!(std::fs::read_to_string(l.state_json()).unwrap().contains(r#""step":"rolling_back""#));
        assert_eq!(read_path(&l.state_json()).unwrap(), s);
    }

    #[test]
    fn the_state_lock_waits_then_gives_up() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let held = lock(&l, Duration::ZERO).unwrap();
        assert!(try_lock(&l).unwrap().is_none());
        let e = lock(&l, Duration::from_millis(60)).err().unwrap();
        assert!(e.to_string().contains("state.lock is held"), "{e}");
        // A child spawned by another thread can carry a copy of the fd until its exec; dropping the guard
        // must release the lock anyway.
        let inherited = held._f.try_clone().unwrap();
        drop(held);
        assert!(try_lock(&l).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn the_install_lock_is_seen_from_outside() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        assert!(!installing(&l));
        let held = try_install_lock(&l).unwrap().unwrap();
        assert!(installing(&l) && try_install_lock(&l).unwrap().is_none());
        let inherited = held._f.try_clone().unwrap();
        drop(held);
        assert!(!installing(&l));
        drop(inherited);
    }
}
