//! tmux-backed terminal sessions and the cwd allowlist.
//!
//! Every tmux invocation uses `-L <socket> -f <conf>` and runs without `TMUX`/`TMUX_PANE`.
//! Ids are validated against `^dat-[0-9]+$` before they reach an argv. Sessions named
//! `dat-job-<job>` are a worker's agent jobs (ADR 0007): listed and attachable read-only, never
//! killed from here (the job's cancel does that).

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CONF: &str = "set -g status off\nset -g prefix None\nunbind-key -a\nset -g history-limit 20000\nset -g window-size latest\nset -g mouse on\n";
const UNKNOWN: &str = "unknown terminal";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TermInfo {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub created: i64,
    pub attached: u32,
    /// A worker's agent job (`dat-job-…`): attach shows it read-only; it can't be closed here.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub job: bool,
}

pub struct Tmux {
    socket: String,
    conf: PathBuf,
    bin: PathBuf,
}

/// Prefix of a worker agent job's session name (`job_session`).
pub const JOB_PREFIX: &str = "dat-job-";

fn valid_id(id: &str) -> bool {
    id.strip_prefix("dat-")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A job session's name: `dat-job-` and 1-128 of `[A-Za-z0-9_-]` (the worker's job ids).
fn valid_job(id: &str) -> bool {
    id.strip_prefix(JOB_PREFIX).is_some_and(|j| {
        (1..=128).contains(&j.len()) && j.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// The session of worker agent job `job`; None when the id can't name one.
pub fn job_session(job: &str) -> Option<String> {
    Some(format!("{JOB_PREFIX}{job}")).filter(|n| valid_job(n))
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A user value as one tmux argv item: tmux reads a trailing `;` as a command separator, and
/// `\;` as a literal `;`.
fn tmux_arg(s: &str) -> String {
    match s.strip_suffix(';') {
        Some(rest) => format!("{rest}\\;"),
        None => s.to_string(),
    }
}

/// A user value tmux expands formats in (`new-session -c`): `#` doubled, then as `tmux_arg`.
fn tmux_fmt(s: &str) -> String {
    tmux_arg(&s.replace('#', "##"))
}

/// Shells that take `-lc <script>` the POSIX way.
const POSIX_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];

/// The one argv item that runs `command`, then the user's login shell. The command runs in a
/// login shell (the user's PATH, also under systemd): the user's `shell` when it is POSIX-ish,
/// else `/bin/sh`. The user's text only ever appears inside the single-quoted script.
fn command_line(shell: Option<&str>, command: &str) -> String {
    let shell = shell.filter(|s| !s.is_empty());
    let after = shell.unwrap_or("/bin/sh");
    let script = format!("{command}; exec {} -l", sh_quote(after));
    let posix = shell.filter(|s| {
        Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| POSIX_SHELLS.contains(&n))
    });
    match posix {
        Some(sh) => format!("{} -lc {}", sh_quote(sh), sh_quote(&script)),
        None => format!("/bin/sh -lc {}", sh_quote(&script)),
    }
}

/// `path` with `dir` first (and nowhere else). None when PATH can't hold `dir` (a `:` in it).
fn path_with(dir: &Path, path: Option<&std::ffi::OsStr>) -> Option<std::ffi::OsString> {
    let rest = path.into_iter().flat_map(std::env::split_paths).filter(|p| p != dir);
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(rest)).ok()
}

/// (major, minor) from `tmux -V` output ("tmux 3.4", "tmux 2.9a"). "next-3.5" and "master"
/// builds count as newest. Anything else gives None.
pub fn tmux_version(output: &str) -> Option<(u32, u32)> {
    let ver = output.trim().trim_start_matches("tmux").trim();
    if ver.starts_with("next-") || ver == "master" {
        return Some((u32::MAX, 0));
    }
    let mut parts = ver.split('.');
    let major = parts.next().and_then(num_prefix)?;
    let minor = parts.next().and_then(num_prefix).unwrap_or(0);
    Some((major, minor))
}

fn num_prefix(p: &str) -> Option<u32> {
    p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
}

impl Tmux {
    /// Writes `<dir>/tmux.conf`.
    pub fn new(socket: &str, dir: &Path) -> Result<Tmux> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let conf = dir.join("tmux.conf");
        std::fs::write(&conf, CONF).with_context(|| format!("writing {}", conf.display()))?;
        Ok(Tmux {
            socket: socket.to_string(),
            conf,
            bin: PathBuf::from("tmux"),
        })
    }

    /// This tmux binary instead of `tmux` on PATH (tests use a fake one).
    pub fn with_bin(mut self, bin: &Path) -> Tmux {
        self.bin = bin.to_path_buf();
        self
    }

    /// tmux on PATH and at least 2.9.
    pub fn available() -> bool {
        Self::available_at(Path::new("tmux"))
    }

    /// `available` for the tmux binary `bin`.
    pub fn available_at(bin: &Path) -> bool {
        let Ok(out) = Command::new(bin)
            .arg("-V")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        tmux_version(&String::from_utf8_lossy(&out.stdout)).is_some_and(|v| v >= (2, 9))
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.bin);
        c.arg("-L").arg(&self.socket).arg("-f").arg(&self.conf);
        c.env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::null());
        // The tmux server takes the environment of the first client, and every terminal
        // takes the server's: `dat` in a terminal is the dat serving it, on PATH or not.
        let own_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
        if let Some(path) = own_dir.and_then(|d| path_with(&d, std::env::var_os("PATH").as_deref())) {
            c.env("PATH", path);
        }
        c
    }

    /// Runs tmux; Ok(stdout) or Err(stderr trimmed).
    pub(crate) fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = self
            .cmd()
            .args(args)
            .output()
            .map_err(|e| format!("tmux: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    fn no_server(err: &str) -> bool {
        err.contains("no server running") || err.contains("error connecting")
    }

    pub fn list(&self) -> Result<Vec<TermInfo>, String> {
        let fmt = "#{session_name}\t#{@title}\t#{@cwd}\t#{@created}\t#{session_attached}";
        let out = match self.run(&["list-sessions", "-F", fmt]) {
            Ok(o) => o,
            Err(e) if Self::no_server(&e) => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let mut v: Vec<TermInfo> = out
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                let job = f.first().is_some_and(|id| valid_job(id));
                if f.len() != 5 || !(job || valid_id(f[0])) {
                    return None;
                }
                Some(TermInfo {
                    id: f[0].to_string(),
                    title: if job { format!("job {}", &f[0][JOB_PREFIX.len()..]) } else { f[1].to_string() },
                    cwd: f[2].to_string(),
                    created: f[3].parse().unwrap_or(0),
                    attached: f[4].parse().unwrap_or(0),
                    job,
                })
            })
            .collect();
        v.sort_by_key(|t| (t.job, t.id["dat-".len()..].parse::<u64>().unwrap_or(0), t.id.clone()));
        Ok(v)
    }

    /// Starts job session `name` (`job_session`) running `shell_cmd` (tmux's `sh -c`) in `cwd`;
    /// it ends when the command does.
    pub fn start_job(&self, name: &str, cwd: &Path, shell_cmd: &str) -> Result<(), String> {
        if !valid_job(name) {
            return Err(UNKNOWN.into());
        }
        let cwd = tmux_fmt(cwd.to_str().ok_or("cwd is not valid UTF-8")?);
        let created = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()).to_string();
        self.run(&["new-session", "-d", "-s", name, "-c", &cwd, "-x", "80", "-y", "24", &tmux_arg(shell_cmd)])?;
        self.run(&["set-option", "-t", &format!("={name}:"), "--", "@created", &created]).map(|_| ())
    }

    /// Whether session `name` exists. A tmux that doesn't answer counts as gone.
    pub fn has_session(&self, name: &str) -> bool {
        self.run(&["has-session", "-t", &format!("={name}")]).is_ok()
    }

    /// Ends job session `name` and what runs in it; a session already gone is no error.
    pub fn kill_job(&self, name: &str) {
        if valid_job(name) {
            let _ = self.run(&["kill-session", "-t", &format!("={name}")]);
        }
    }

    pub fn create(
        &self,
        cwd: &Path,
        command: Option<&str>,
        title: Option<&str>,
    ) -> Result<String, String> {
        let shell = std::env::var("SHELL").ok();
        let shell_cmd = command.map(|c| command_line(shell.as_deref(), c));
        self.create_raw(cwd, shell_cmd, title.or(command))
    }

    /// A session running `shell_cmd` as is (tmux's `sh -c`), or the default shell without one.
    /// It ends when the command does. The title defaults to the folder's name.
    pub fn create_raw(
        &self,
        cwd: &Path,
        shell_cmd: Option<String>,
        title: Option<&str>,
    ) -> Result<String, String> {
        let cwd_s = cwd.to_str().ok_or("cwd is not valid UTF-8")?;
        let cwd_arg = tmux_fmt(cwd_s);
        let mut id = String::new();
        let mut last = String::from("could not allocate a terminal id");
        for _ in 0..5 {
            let next = self
                .list()?
                .iter()
                .filter_map(|t| t.id["dat-".len()..].parse::<u64>().ok())
                .max()
                .map_or(1, |n| n + 1);
            id = format!("dat-{next}");
            let mut args = vec![
                "new-session",
                "-d",
                "-s",
                &id,
                "-c",
                &cwd_arg,
                "-x",
                "80",
                "-y",
                "24",
            ];
            let arg = shell_cmd.as_deref().map(tmux_arg);
            if let Some(s) = &arg {
                args.push(s);
            }
            match self.run(&args) {
                Ok(_) => {
                    last.clear();
                    break;
                }
                Err(e) => last = e,
            }
        }
        if !last.is_empty() {
            return Err(last);
        }
        let title = clean(
            &title
                .map(str::to_string)
                .unwrap_or_else(|| {
                    cwd.file_name()
                        .map_or_else(|| cwd_s.to_string(), |n| n.to_string_lossy().into_owned())
                }),
        );
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            .to_string();
        if let Err(e) = self.set_meta(&id, &title, cwd_s, &created) {
            let _ = self.run(&["kill-session", "-t", &format!("={id}")]);
            return Err(e);
        }
        Ok(id)
    }

    /// Sets the user options. `=id:` makes tmux match the session name exactly (no prefix match).
    fn set_meta(&self, id: &str, title: &str, cwd: &str, created: &str) -> Result<(), String> {
        let target = format!("={id}:");
        for (k, v) in [("@title", title), ("@cwd", cwd), ("@created", created)] {
            self.run(&["set-option", "-t", &target, "--", k, &tmux_arg(&clean(v))])?;
        }
        Ok(())
    }

    pub fn kill(&self, id: &str) -> Result<(), String> {
        if valid_job(id) {
            return Err("this is an agent job's session: cancel the job to stop it".into());
        }
        if !valid_id(id) {
            return Err(UNKNOWN.into());
        }
        match self.run(&["kill-session", "-t", &format!("={id}")]) {
            Ok(_) => Ok(()),
            Err(e) if Self::no_server(&e) || e.contains("can't find session") => {
                Err(UNKNOWN.into())
            }
            Err(e) => Err(e),
        }
    }

    /// argv for `tmux -L s -f conf attach-session -t =id` (for pty.rs); `-r` (read-only) for
    /// a job's session, whose keys would reach the job's `docker run`.
    pub fn attach_argv(&self, id: &str) -> Result<Vec<String>, String> {
        let job = valid_job(id);
        if !job && !valid_id(id) {
            return Err(UNKNOWN.into());
        }
        let mut argv: Vec<String> = [
            &*self.bin.to_string_lossy(),
            "-L",
            &self.socket,
            "-f",
            &self.conf.to_string_lossy(),
            "attach-session",
            "-t",
            &format!("={id}"),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if job {
            argv.push("-r".into());
        }
        Ok(argv)
    }

    /// Stops this socket's tmux server (tests).
    pub fn kill_server(&self) {
        let _ = self.run(&["kill-server"]);
    }
}

/// Canonical directories a terminal may start in.
pub struct TermRoots(Vec<PathBuf>);

impl TermRoots {
    pub fn new(candidates: impl IntoIterator<Item = PathBuf>) -> TermRoots {
        let mut v: Vec<PathBuf> = vec![];
        for c in candidates {
            if let Ok(p) = std::fs::canonicalize(&c) {
                if p.is_dir() && !v.contains(&p) {
                    v.push(p);
                }
            }
        }
        TermRoots(v)
    }

    pub fn paths(&self) -> Vec<String> {
        self.0
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    pub fn check(&self, cwd: &str) -> Result<PathBuf, String> {
        std::fs::canonicalize(cwd)
            .ok()
            .filter(|p| p.is_dir())
            .filter(|p| self.0.iter().any(|r| p.starts_with(r)))
            .ok_or_else(|| "cwd is outside the allowed folders".to_string())
    }
}

pub struct TermConfig {
    pub socket: String,
    pub roots: TermRoots,
    pub max: usize,
    /// argv that runs a `claude`/`codex` command line in the agent container, given
    /// `--cwd <dir> -- <command>` after it (`dat agent-term`). None: such terminals are refused.
    pub agent: Option<Vec<String>>,
}

/// Commands that run in the agent container rather than on the host: their first word.
pub const AGENT_COMMANDS: &[&str] = &["claude", "codex"];

/// Whether `command` starts an agent (`AGENT_COMMANDS`).
pub fn is_agent_command(command: &str) -> bool {
    command.split_whitespace().next().is_some_and(|w| AGENT_COMMANDS.contains(&w))
}

/// The shell line that runs `command` through `agent` in `cwd`. `exec`: the session is the
/// agent's and ends with it, never falling back to a host shell.
pub fn agent_line(agent: &[String], cwd: &str, credential: Option<&str>, command: &str) -> String {
    let mut parts: Vec<String> = agent.iter().map(|a| sh_quote(a)).collect();
    parts.extend(["--cwd".into(), sh_quote(cwd)]);
    if let Some(c) = credential {
        parts.extend(["--credential".into(), sh_quote(c)]);
    }
    parts.extend(["--".into(), sh_quote(command)]);
    format!("exec {}", parts.join(" "))
}

/// The launcher's `--check`: whether it would start `command` in `cwd` (the folder, the
/// credential). Asked first, so a refusal is an error where the person asked, not a terminal
/// that ends at once with the reason gone.
fn agent_check(agent: &[String], cwd: &str, credential: Option<&str>, command: &str) -> Result<(), String> {
    agent_check_within(agent, cwd, credential, command, CHECK_TIMEOUT)
}

/// How long the `--check` may take: every term_new waits for it (it runs under `creating`).
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

fn agent_check_within(agent: &[String], cwd: &str, credential: Option<&str>, command: &str, timeout: Duration) -> Result<(), String> {
    let (bin, args) = agent.split_first().ok_or(NO_AGENT)?;
    let mut c = Command::new(bin);
    c.args(args).args(["--check", "--cwd", cwd]);
    if let Some(cred) = credential {
        c.args(["--credential", cred]);
    }
    let mut child = c.args(["--", command]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let mut stderr = child.stderr.take().expect("piped");
    // On a channel, so a process that inherited stderr and lives on can't hold term_new.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut s);
        let _ = tx.send(s);
    });
    let end = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| format!("{bin}: {e}"))? {
            Some(st) => break st,
            None if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("dat gave no answer in {timeout:?} on whether the agent terminal may open (is its database busy?)"));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if status.success() {
        return Ok(());
    }
    let err = rx.recv_timeout(end.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| format!("the agent terminal check failed ({status}) and its message never ended"));
    let err = err.trim();
    Err(err.strip_prefix("Error: ").unwrap_or(err).to_string())
}

/// A credential id as `dat agent-term` takes it (its .env key, lowercased with `-`).
fn valid_credential(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The launcher's `--list`: the credentials an agent terminal can run on.
fn agent_creds(agent: &[String]) -> Result<Value, String> {
    let (bin, args) = agent.split_first().ok_or(NO_AGENT)?;
    let out = Command::new(bin).args(args).arg("--list").stdin(Stdio::null()).output()
        .map_err(|e| format!("{bin}: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("bad credential list: {e}"))
}

pub(crate) const NO_AGENT: &str = "claude and codex terminals run in the agent container, which this server can't start";

pub(crate) const NOT_ENABLED: &str = "terminals are not enabled on this host";
const NO_TMUX: &str = "tmux is not installed on the host";

/// The host's terminal calls that don't touch a connection's attachments.
pub(crate) struct Terms {
    tmux: Result<Tmux, String>,
    roots: TermRoots,
    max: usize,
    agent: Option<Vec<String>>,
    /// Serializes `term_new`, so the count check and the create can't interleave.
    creating: std::sync::Mutex<()>,
}

pub(crate) fn arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| format!("bad argument {key}: {e}"))
}

/// cols/rows from a call, clamped to 1..=1000.
pub(crate) fn dims(args: &Value) -> Result<(u16, u16), String> {
    let d = |k| arg::<u64>(args, k).map(|n| n.clamp(1, 1000) as u16);
    Ok((d("cols")?, d("rows")?))
}

impl Terms {
    /// `<dir>/tmux.conf` is written here; tmux itself is looked for once.
    pub(crate) fn new(cfg: TermConfig, dir: &Path) -> Terms {
        let tmux = if Tmux::available() {
            Tmux::new(&cfg.socket, dir).map_err(|e| format!("{e:#}"))
        } else {
            Err(NO_TMUX.into())
        };
        Terms {
            tmux,
            roots: cfg.roots,
            max: cfg.max,
            agent: cfg.agent,
            creating: std::sync::Mutex::new(()),
        }
    }

    /// Attachments one connection may hold: twice the terminal limit.
    pub(crate) fn max_attached(&self) -> usize {
        2 * self.max
    }

    fn tmux(&self) -> Result<&Tmux, String> {
        self.tmux.as_ref().map_err(String::clone)
    }

    /// term_roots, term_list, term_creds, term_new, term_kill. Blocking: run it off the async threads.
    pub(crate) fn call(&self, call: &str, args: &Value) -> Result<Value, String> {
        let tmux = self.tmux()?;
        match call {
            "term_roots" => Ok(serde_json::json!(self.roots.paths())),
            "term_list" => serde_json::to_value(tmux.list()?).map_err(|e| e.to_string()),
            "term_creds" => agent_creds(self.agent.as_ref().ok_or(NO_AGENT)?),
            "term_new" => {
                let cwd = self.roots.check(&arg::<String>(args, "cwd")?)?;
                let command: Option<String> = arg(args, "command")?;
                let title: Option<String> = arg(args, "title")?;
                let credential: Option<String> = arg(args, "credential")?;
                if credential.as_deref().is_some_and(|c| !valid_credential(c)) {
                    return Err("bad argument credential".into());
                }
                let _one = self.creating.lock().unwrap_or_else(|e| e.into_inner());
                if tmux.list()?.iter().filter(|t| !t.job).count() >= self.max {
                    return Err(format!("too many terminals (max {})", self.max));
                }
                let id = match command.as_deref().filter(|c| is_agent_command(c)) {
                    Some(c) => {
                        let agent = self.agent.as_ref().ok_or(NO_AGENT)?;
                        let dir = cwd.to_str().ok_or("cwd is not valid UTF-8")?;
                        agent_check(agent, dir, credential.as_deref(), c.trim())?;
                        tmux.create_raw(&cwd, Some(agent_line(agent, dir, credential.as_deref(), c.trim())), Some(title.as_deref().unwrap_or(c.trim())))?
                    }
                    None => tmux.create(&cwd, command.as_deref(), title.as_deref())?,
                };
                Ok(serde_json::json!({ "id": id }))
            }
            "term_kill" => {
                tmux.kill(&arg::<String>(args, "id")?)?;
                Ok(Value::Null)
            }
            _ => Err("not allowed remotely".into()),
        }
    }

    /// The attach argv for an existing session. Blocking.
    pub(crate) fn attach_argv(&self, id: &str) -> Result<Vec<String>, String> {
        let tmux = self.tmux()?;
        if !tmux.list()?.iter().any(|t| t.id == id) {
            return Err(UNKNOWN.into());
        }
        tmux.attach_argv(id)
    }
}

/// A tmux socket name no other test in this process uses (tests never touch `dat`).
#[cfg(test)]
pub(crate) fn test_socket() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "dat-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

/// Stops a test tmux server and removes its socket file, even when the server already exited
/// (tmux may leave the file behind). Only ever a `dat-test-*` socket.
#[cfg(test)]
pub(crate) fn stop_test_server(t: &Tmux) {
    use std::os::unix::fs::MetadataExt;
    assert!(t.socket.starts_with("dat-test-"), "not a test socket");
    let asked = t
        .run(&["display-message", "-p", "#{socket_path}"])
        .ok()
        .map(|p| PathBuf::from(p.trim()));
    t.kill_server();
    let usual = std::fs::metadata("/proc/self").ok().map(|m| {
        PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
            .join(format!("tmux-{}", m.uid()))
            .join(&t.socket)
    });
    for p in asked.into_iter().chain(usual) {
        if p.file_name().is_some_and(|n| *n == *t.socket) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_serving_binarys_folder_comes_first_on_path() {
        let dir = Path::new("/opt/dat/target/release");
        let path = |p: Option<&str>| path_with(dir, p.map(std::ffi::OsStr::new)).unwrap();
        assert_eq!(path(Some("/usr/bin:/bin")), "/opt/dat/target/release:/usr/bin:/bin");
        // Already on PATH further back (another dat may come first): moved to the front.
        assert_eq!(path(Some("/usr/bin:/opt/dat/target/release")), "/opt/dat/target/release:/usr/bin");
        assert_eq!(path(None), "/opt/dat/target/release");
    }

    #[test]
    fn tmux_versions_parse() {
        assert_eq!(super::tmux_version("tmux 3.4\n"), Some((3, 4)));
        assert_eq!(super::tmux_version("tmux 2.9a"), Some((2, 9)));
        assert_eq!(super::tmux_version("tmux 2.8"), Some((2, 8)));
        assert!(super::tmux_version("tmux next-3.5") >= Some((2, 9)));
        assert_eq!(super::tmux_version("garbage"), None);
    }

    struct Guard {
        tmux: Tmux,
        _dir: tempfile::TempDir,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            stop_test_server(&self.tmux);
        }
    }
    fn guard() -> Guard {
        let dir = tempfile::tempdir().unwrap();
        let tmux = Tmux::new(&test_socket(), dir.path()).unwrap();
        Guard { tmux, _dir: dir }
    }
    macro_rules! need_tmux {
        () => {
            if !Tmux::available() {
                eprintln!("skipping: tmux not available");
                return;
            }
        };
    }

    #[test]
    fn roots_check() {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("file"), "x").unwrap();
        std::os::unix::fs::symlink(out.path(), root.path().join("link")).unwrap();
        let roots = TermRoots::new([
            root.path().to_path_buf(),
            root.path().to_path_buf(),
            "/nonexistent-dat".into(),
        ]);
        assert_eq!(roots.paths().len(), 1);
        let r = |p: &Path| roots.check(p.to_str().unwrap());
        let err = "cwd is outside the allowed folders";
        assert_eq!(r(out.path()).unwrap_err(), err);
        assert_eq!(r(&root.path().join("sub/../..")).unwrap_err(), err);
        assert_eq!(r(&root.path().join("link")).unwrap_err(), err);
        assert_eq!(r(&root.path().join("file")).unwrap_err(), err);
        assert_eq!(r(&root.path().join("missing")).unwrap_err(), err);
        assert_eq!(
            r(&root.path().join("sub")).unwrap(),
            std::fs::canonicalize(root.path().join("sub")).unwrap()
        );
    }

    #[test]
    fn conf_is_exact() {
        let dir = tempfile::tempdir().unwrap();
        Tmux::new("dat-test-conf", dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tmux.conf")).unwrap(),
            "set -g status off\nset -g prefix None\nunbind-key -a\nset -g history-limit 20000\nset -g window-size latest\nset -g mouse on\n"
        );
    }

    #[test]
    fn lifecycle() {
        need_tmux!();
        let g = guard();
        let t = &g.tmux;
        assert_eq!(t.list().unwrap(), vec![]);
        let tmp = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap();
        let id = t.create(&cwd, None, None).unwrap();
        assert_eq!(id, "dat-1");
        let l = t.list().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].title, cwd.file_name().unwrap().to_string_lossy());
        assert_eq!(l[0].cwd, cwd.to_string_lossy());
        assert_eq!(l[0].attached, 0);
        assert!(l[0].created > 1_700_000_000);
        assert_eq!(t.create(&cwd, None, Some("mine")).unwrap(), "dat-2");
        assert_eq!(t.list().unwrap()[1].title, "mine");
        assert_eq!(t.attach_argv("x; rm").unwrap_err(), "unknown terminal");
        assert!(t
            .attach_argv("dat-1")
            .unwrap()
            .contains(&"attach-session".to_string()));
        t.kill("dat-1").unwrap();
        assert_eq!(t.list().unwrap().len(), 1);
        assert_eq!(t.kill("dat-1").unwrap_err(), "unknown terminal");
        assert_eq!(t.kill("x; rm").unwrap_err(), "unknown terminal");
    }

    #[test]
    fn job_sessions_are_listed_attachable_read_only_and_never_killed_here() {
        // A fake tmux: what `list-sessions` prints, every call logged.
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tmux");
        std::fs::write(&bin, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.log\"\ncase \"$*\" in *list-sessions*) printf 'dat-job-j-1\\t\\t/w\\t5\\t0\\ndat-1\\tmine\\t/w\\t6\\t1\\nother\\tx\\t/\\t1\\t0\\n';; esac\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Tmux::new("s", tmp.path()).unwrap().with_bin(&bin);
        assert_eq!(job_session("a.b"), None, "a job id that can't name a session");
        let name = job_session("j-1").unwrap();
        let l = t.list().unwrap();
        assert_eq!(l.iter().map(|x| (x.id.as_str(), x.title.as_str(), x.job)).collect::<Vec<_>>(),
            [("dat-1", "mine", false), ("dat-job-j-1", "job j-1", true)], "terminals first, then jobs; others never");
        let argv = t.attach_argv(&name).unwrap();
        assert!(argv[0].ends_with("/tmux") && argv.ends_with(&["-r".to_string()]), "{argv:?}");
        assert!(!t.attach_argv("dat-1").unwrap().contains(&"-r".to_string()));
        assert!(t.kill(&name).unwrap_err().contains("cancel the job"));
        t.start_job(&name, tmp.path(), "sleep 30;").unwrap();
        t.kill_job(&name);
        t.kill_job("dat-1");
        let log = std::fs::read_to_string(tmp.path().join("tmux.log")).unwrap();
        assert!(log.contains(&format!("new-session -d -s dat-job-j-1 -c {} -x 80 -y 24 sleep 30\\;", tmp.path().display())), "{log}");
        assert!(log.contains("kill-session -t =dat-job-j-1") && !log.contains("=dat-1"), "{log}");
    }

    #[test]
    fn targets_match_names_exactly() {
        need_tmux!();
        let g = guard();
        let t = &g.tmux;
        let tmp = tempfile::tempdir().unwrap();
        for _ in 0..10 {
            t.create(tmp.path(), None, Some("keep")).unwrap();
        }
        for n in 1..=9 {
            t.kill(&format!("dat-{n}")).unwrap();
        }
        let l = t.list().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].id, "dat-10");
        // dat-1 does not exist: it must not touch dat-10 by prefix.
        assert!(t.set_meta("dat-1", "changed", "/x", "1").is_err());
        assert_eq!(t.kill("dat-1").unwrap_err(), "unknown terminal");
        let l = t.list().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].title, "keep");
    }

    #[test]
    fn titles_are_data() {
        need_tmux!();
        let g = guard();
        let tmp = tempfile::tempdir().unwrap();
        g.tmux
            .create(tmp.path(), None, Some("#{session_name}"))
            .unwrap();
        g.tmux.create(tmp.path(), None, Some("-x flag")).unwrap();
        let l = g.tmux.list().unwrap();
        assert_eq!(l[0].title, "#{session_name}");
        assert_eq!(l[1].title, "-x flag");
    }

    #[test]
    fn tmux_env_is_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let t = Tmux::new("dat-test-env", dir.path()).unwrap();
        let c = t.cmd();
        let envs: Vec<_> = c.get_envs().collect();
        for k in ["TMUX", "TMUX_PANE"] {
            assert!(
                envs.iter().any(|(n, v)| *n == k && v.is_none()),
                "{k} not removed"
            );
        }
    }

    #[test]
    fn user_values_are_tmux_safe() {
        assert_eq!(tmux_arg("a;"), "a\\;");
        assert_eq!(tmux_arg("a;b"), "a;b");
        assert_eq!(tmux_fmt("a#{x};"), "a##{x}\\;");
    }

    #[test]
    fn commands_run_in_a_posix_login_shell() {
        let q = |s: &str| sh_quote(s);
        assert_eq!(
            command_line(Some("/bin/zsh"), "claude"),
            format!("'/bin/zsh' -lc {}", q("claude; exec '/bin/zsh' -l"))
        );
        assert_eq!(
            command_line(Some("/usr/bin/fish"), "it's"),
            format!("/bin/sh -lc {}", q("it's; exec '/usr/bin/fish' -l"))
        );
        for none in [None, Some("")] {
            assert_eq!(
                command_line(none, "codex"),
                format!("/bin/sh -lc {}", q("codex; exec '/bin/sh' -l"))
            );
        }
    }

    /// The pane's current directory, as tmux sees it.
    fn pane_path(t: &Tmux, id: &str) -> String {
        let target = format!("={id}:");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let p = t
                .run(&["display-message", "-p", "-t", &target, "#{pane_current_path}"])
                .unwrap();
            if !p.trim().is_empty() || std::time::Instant::now() > end {
                return p.trim().to_string();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    fn odd_folder_names_reach_tmux_verbatim() {
        need_tmux!();
        let g = guard();
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a#{session_name}", "b;"] {
            let dir = std::fs::canonicalize(tmp.path()).unwrap().join(name);
            std::fs::create_dir(&dir).unwrap();
            let id = g.tmux.create(&dir, None, None).unwrap();
            let l = g.tmux.list().unwrap();
            let t = l.iter().find(|t| t.id == id).unwrap();
            assert_eq!(t.cwd, dir.to_str().unwrap(), "{name}");
            assert_eq!(t.title, name);
            assert_eq!(pane_path(&g.tmux, &id), dir.to_str().unwrap(), "{name}");
        }
        g.tmux.create(tmp.path(), None, Some("ends;")).unwrap();
        assert_eq!(g.tmux.list().unwrap()[2].title, "ends;");
    }

    #[test]
    fn agent_commands_are_claude_and_codex() {
        for yes in ["claude", " codex --model x", "claude\t-c"] {
            assert!(is_agent_command(yes), "{yes}");
        }
        for no in ["", "bash", "claudex", "dat status", "echo claude"] {
            assert!(!is_agent_command(no), "{no}");
        }
        let line = agent_line(&["/x/dat".into(), "--root".into(), "/r".into(), "agent-term".into()], "/w/it's", None, "claude -c");
        assert_eq!(line, r"exec '/x/dat' '--root' '/r' 'agent-term' --cwd '/w/it'\''s' -- 'claude -c'");
        let line = agent_line(&["dat".into()], "/w", Some("claude-dev"), "claude");
        assert_eq!(line, "exec 'dat' --cwd '/w' --credential 'claude-dev' -- 'claude'");
        for ok in ["claude-dev", "a_2"] { assert!(valid_credential(ok), "{ok}"); }
        for bad in ["", "a b", "x;y", "../x"] { assert!(!valid_credential(bad), "{bad}"); }
    }

    /// `claude` goes to the launcher, never a host shell; without one it is refused.
    #[test]
    fn agent_terminals_use_the_launcher() {
        need_tmux!();
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let out = cwd.join("argv");
        // `--check` passes, after recording its arguments; the run records them and stays.
        let checked = cwd.join("checked");
        let script = format!("if [ \"$1\" = --check ]; then printf '%s\\n' \"$@\" > {}; exit 0; fi; printf '%s\\n' \"$@\" > {}; sleep 30",
            sh_quote(checked.to_str().unwrap()), sh_quote(out.to_str().unwrap()));
        let cfg = |agent| TermConfig { socket: test_socket(), roots: TermRoots::new([cwd.clone()]), max: 4, agent };
        let terms = Terms::new(cfg(Some(vec!["sh".into(), "-c".into(), script, "launcher".into()])), &cwd.join("t"));
        let args = serde_json::json!({ "cwd": cwd, "command": " claude --resume ", "credential": "claude-dev" });
        let id = terms.call("term_new", &args).unwrap()["id"].as_str().unwrap().to_string();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !out.exists() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let argv = std::fs::read_to_string(&out).unwrap();
        assert_eq!(argv, format!("--cwd\n{}\n--credential\nclaude-dev\n--\nclaude --resume\n", cwd.display()));
        assert_eq!(std::fs::read_to_string(&checked).unwrap(), format!("--check\n{argv}"));
        let bad = serde_json::json!({ "cwd": cwd, "command": "claude", "credential": "a;b" });
        assert_eq!(terms.call("term_new", &bad).unwrap_err(), "bad argument credential");
        let list = terms.call("term_list", &Value::Null).unwrap();
        assert_eq!(list[0]["title"], "claude --resume");
        terms.call("term_kill", &serde_json::json!({ "id": id })).unwrap();
        stop_test_server(terms.tmux().unwrap());

        let none = Terms::new(cfg(None), &cwd.join("t2"));
        assert_eq!(none.call("term_new", &args).unwrap_err(), NO_AGENT);
        assert_eq!(none.call("term_creds", &Value::Null).unwrap_err(), NO_AGENT);
        // A shell still opens on the host.
        let shell = none.call("term_new", &serde_json::json!({ "cwd": cwd })).unwrap();
        assert!(shell["id"].is_string());
        stop_test_server(none.tmux().unwrap());
    }

    /// A folder the launcher refuses is term_new's error, and no terminal opens.
    #[test]
    fn a_refused_agent_terminal_is_an_error_not_a_terminal() {
        need_tmux!();
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let launcher = vec!["sh".into(), "-c".into(), "echo 'Error: /home holds the dat root' >&2; exit 1".into(), "x".into()];
        let cfg = TermConfig { socket: test_socket(), roots: TermRoots::new([cwd.clone()]), max: 4, agent: Some(launcher) };
        let terms = Terms::new(cfg, &cwd.join("t"));
        let err = terms.call("term_new", &serde_json::json!({ "cwd": cwd, "command": "claude" })).unwrap_err();
        assert_eq!(err, "/home holds the dat root");
        assert_eq!(terms.call("term_list", &Value::Null).unwrap(), serde_json::json!([]));
        stop_test_server(terms.tmux().unwrap());
    }

    #[test]
    fn a_check_that_hangs_is_killed_and_an_error() {
        let launcher = vec!["sh".into(), "-c".into(), "exec sleep 30".into(), "x".into()];
        let start = Instant::now();
        let err = agent_check_within(&launcher, "/", None, "claude", Duration::from_millis(300)).unwrap_err();
        assert!(err.starts_with("dat gave no answer in 300ms"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_failed_check_whose_stderr_stays_open_still_returns_in_time() {
        let launcher = vec!["sh".into(), "-c".into(), "sleep 30 & echo 'Error: no' >&2; exit 1".into(), "x".into()];
        let start = Instant::now();
        let err = agent_check_within(&launcher, "/", None, "claude", Duration::from_millis(500)).unwrap_err();
        assert!(err.contains("check failed"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn term_creds_is_the_launchers_list() {
        need_tmux!();
        let dir = tempfile::tempdir().unwrap();
        let launcher = vec!["sh".into(), "-c".into(), r#"[ "$1" = --list ] && echo '[{"id":"c1"}]'"#.into(), "x".into()];
        let cfg = TermConfig { socket: test_socket(), roots: TermRoots::new([dir.path().to_path_buf()]), max: 1, agent: Some(launcher) };
        let terms = Terms::new(cfg, &dir.path().join("t"));
        assert_eq!(terms.call("term_creds", &Value::Null).unwrap(), serde_json::json!([{ "id": "c1" }]));
    }

    #[test]
    fn command_preset_survives_exit() {
        need_tmux!();
        let g = guard();
        let tmp = tempfile::tempdir().unwrap();
        let id = g.tmux.create(tmp.path(), Some("echo 'hi'"), None).unwrap();
        assert_eq!(g.tmux.list().unwrap()[0].title, "echo 'hi'");
        std::thread::sleep(std::time::Duration::from_millis(800));
        let l = g.tmux.list().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].id, id);
    }
}
