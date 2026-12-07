//! Agent jobs in tmux sessions (ADR 0007, first step; docs/parts/compute-units.md). A worker's
//! agent `docker run` runs in session `dat-job-<job>` on the `dat` tmux server, the one
//! `dat remote serve`'s terminals use: the job outlives its daemon, a restarted daemon follows it
//! on by name (`runner::adopt`), and the Terminals screen lists it, read-only. The container's
//! output goes to files in the job's spool, which the daemon reads as it read the pipes.

use super::setup::shell_quote;
use anyhow::{anyhow, Result};
use dat_remote::server::term::Tmux;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;

/// The tmux server (`-L`): `dat remote serve`'s, so its Terminals list shows the jobs.
pub const SOCKET: &str = "dat";

/// A job's container runs in a session; `adoptable`: a restarted daemon may follow it on (no box
/// shell, glob guard or MCP route, which live only in the daemon that started it).
#[derive(Clone)]
pub struct Host {
    pub tmux: Arc<Tmux>,
    pub adoptable: bool,
}

/// The daemon's tmux at `bin`. None, with a warning, when it is missing: jobs then run as the
/// daemon's children, as before ADR 0007.
pub fn probe(root: &Path, bin: &Path) -> Option<Arc<Tmux>> {
    if !Tmux::available_at(bin) {
        eprintln!("worker daemon: tmux 2.9 or newer is missing, so agent jobs can't be attached and a daemon restart fails them: install tmux");
        return None;
    }
    match Tmux::new(SOCKET, &root.join("data/worker/tmux")) {
        Ok(t) => Some(Arc::new(t.with_bin(bin))),
        Err(e) => {
            eprintln!("worker daemon: tmux: {e:#}; agent jobs run without sessions");
            None
        }
    }
}

/// `<job dir>/session`: `run.sh` (the session's command), `env` (the logins, 0600, removed by
/// the session as it starts), `out` and `err` (the container's), `exit` (its exit code, written
/// last) and `adopt.json` (absent: a restarted daemon can't follow the job on).
pub struct Spool(PathBuf);

impl Spool {
    pub fn of(job_dir: &Path) -> Spool {
        Spool(job_dir.join("session"))
    }
    pub fn dir(&self) -> &Path {
        &self.0
    }
    pub fn out(&self) -> PathBuf {
        self.0.join("out")
    }
    pub fn err(&self) -> PathBuf {
        self.0.join("err")
    }
    pub fn exit(&self) -> PathBuf {
        self.0.join("exit")
    }
    pub fn env(&self) -> PathBuf {
        self.0.join("env")
    }
    pub fn run(&self) -> PathBuf {
        self.0.join("run.sh")
    }
    pub fn adopt(&self) -> PathBuf {
        self.0.join("adopt.json")
    }
}

/// What a restarted daemon needs to follow a job on: the login's variable (the value it reads
/// back from the container, never from a file of ours) and when the job times out (unix seconds).
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Adopt {
    pub token_var: String,
    pub deadline: i64,
}

/// `run.sh`: takes the logins from the env file and removes it, runs `docker args…` with its
/// stdout and stderr in the spool, then writes the exit code (by a rename, so it is whole).
/// Meanwhile the pane shows `transcript`, the redacted stream the daemon writes.
pub fn script(spool: &Spool, transcript: &Path, docker: &str, args: &[String]) -> String {
    let q = |p: &Path| shell_quote(&p.display().to_string());
    let exit = spool.exit();
    let cmd: Vec<String> = std::iter::once(docker).chain(args.iter().map(String::as_str)).map(shell_quote).collect();
    format!(
        ". {env}; rm -f {env}\ntail -n 0 -F {transcript} 2>/dev/null & t=$!\n{cmd} >{out} 2>{err}\nc=$?\nkill $t 2>/dev/null\nprintf '%s\\n' \"$c\" >{tmp} && mv {tmp} {exit}\n",
        env = q(&spool.env()), transcript = q(transcript), cmd = cmd.join(" "), out = q(&spool.out()), err = q(&spool.err()),
        tmp = q(&exit.with_extension("tmp")), exit = q(&exit),
    )
}

/// The env file's text: one `export VAR='value'` line per pair.
fn env_text(env: &[(&str, &str)]) -> String {
    env.iter().map(|(k, v)| format!("export {k}={}\n", shell_quote(v))).collect()
}

/// A job's session. Dropped (a cancel, or the job's end) it ends the session and removes the
/// spool, whose raw output may hold what the redacted transcript doesn't.
pub struct Job {
    tmux: Arc<Tmux>,
    name: String,
    spool: Spool,
}

impl Job {
    /// Writes the spool (`env` 0600, the dir 0700), then starts session `name` in `cwd`.
    pub fn start(tmux: Arc<Tmux>, name: &str, cwd: &Path, spool: Spool, script: &str, env: &[(&str, &str)]) -> Result<Job> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let _ = std::fs::remove_dir_all(spool.dir());
        std::fs::create_dir_all(spool.dir())?;
        let job = Job { tmux, name: name.to_string(), spool };
        std::fs::set_permissions(job.spool.dir(), std::fs::Permissions::from_mode(0o700))?;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(job.spool.env())?
            .write_all(env_text(env).as_bytes())?;
        std::fs::write(job.spool.run(), script)?;
        // There before the session, so the tail opens them whatever the shell got to.
        std::fs::write(job.spool.out(), "")?;
        std::fs::write(job.spool.err(), "")?;
        let cmd = format!("/bin/sh {}", shell_quote(&job.spool.run().display().to_string()));
        job.tmux.start_job(name, cwd, &cmd).map_err(|e| anyhow!("tmux: {e}"))?;
        Ok(job)
    }

    /// The session of a job a previous daemon started.
    pub fn adopt(tmux: Arc<Tmux>, name: &str, spool: Spool) -> Job {
        Job { tmux, name: name.to_string(), spool }
    }

    /// The container command ended (its exit code is written), or the session is gone.
    pub fn ended(&self) -> bool {
        self.spool.exit().exists() || !self.tmux.has_session(&self.name)
    }

    /// The container's stdout, line by line, past its first `skip` lines, until it ends.
    pub async fn tail(&self, skip: usize) -> Result<Tail> {
        let file = tokio::fs::File::open(self.spool.out()).await?;
        Ok(Tail { file: tokio::io::BufReader::new(file), buf: String::new(), exit: self.spool.exit(), tmux: self.tmux.clone(),
            name: self.name.clone(), done: false, skip })
    }

    /// Waits for the end; how the container command ended, in `runner::read`'s words.
    pub async fn wait(&self) -> String {
        let mut polls = 0u32;
        loop {
            if let Ok(c) = std::fs::read_to_string(self.spool.exit()) {
                return match c.trim().parse::<i32>() {
                    Ok(n) => format!("exit code {n}"),
                    Err(_) => "an unreadable exit code".into(),
                };
            }
            polls += 1;
            if polls.is_multiple_of(20) && !self.tmux.has_session(&self.name) && !self.spool.exit().exists() {
                return "its tmux session ended without an exit code".into();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The last `max` bytes of the container's stderr.
    pub fn stderr(&self, max: usize) -> String {
        use std::io::{Read, Seek};
        let Ok(mut f) = std::fs::File::open(self.spool.err()) else { return String::new() };
        let len = f.metadata().map_or(0, |m| m.len());
        let _ = f.seek(std::io::SeekFrom::Start(len.saturating_sub(max as u64)));
        let mut b = vec![];
        let _ = f.read_to_end(&mut b);
        String::from_utf8_lossy(&b).into_owned()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.tmux.kill_job(&self.name);
        let _ = std::fs::remove_dir_all(self.spool.dir());
    }
}

/// `Job::tail`: reads `out` as it grows; at its end once the exit code is written, or the
/// session is gone (checked every second, so a lost tmux server can't hang the job).
pub struct Tail {
    file: tokio::io::BufReader<tokio::fs::File>,
    buf: String,
    exit: PathBuf,
    tmux: Arc<Tmux>,
    name: String,
    done: bool,
    skip: usize,
}

impl Tail {
    pub async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let mut polls = 0u32;
        loop {
            let n = self.file.read_line(&mut self.buf).await?;
            if self.buf.ends_with('\n') {
                let mut line = std::mem::take(&mut self.buf);
                line.pop();
                if self.skip > 0 {
                    self.skip -= 1;
                    continue;
                }
                return Ok(Some(line));
            }
            if n > 0 {
                continue;
            }
            if self.done {
                return Ok(Some(std::mem::take(&mut self.buf)).filter(|l| !l.is_empty()));
            }
            // The exit code is written after the last output: one more read takes it all.
            polls += 1;
            if self.exit.exists() || (polls.is_multiple_of(20) && !self.tmux.has_session(&self.name)) {
                self.done = true;
                continue;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// A fake `tmux` for tests: `new-session` runs its command detached (pid in `<dir>/<name>.pid`),
/// `has-session` and `kill-session` use that pid, `-V` says 3.4; every call is logged to `tmux.log`.
#[cfg(test)]
pub(crate) fn fake_tmux(dir: &Path) -> PathBuf {
    const SCRIPT: &str = r#"#!/bin/sh
d=$(dirname "$0")
[ "$1" = -V ] && { printf 'tmux 3.4\n'; exit 0; }
printf '%s\n' "$*" >> "$d/tmux.log"
while [ "$1" = -L ] || [ "$1" = -f ]; do shift 2; done
cmd=$1; shift
name=; cwd=.
while [ $# -gt 1 ]; do
  case "$1" in -s) name=$2; shift 2;; -c) cwd=$2; shift 2;; -t) name=${2#=}; name=${name%:}; shift 2;; -d) shift;; -x|-y) shift 2;; --) shift;; *) break;; esac
done
case "$cmd" in
  new-session) (cd "$cwd" && setsid sh -c "$1" </dev/null >/dev/null 2>&1 & printf '%s\n' $! > "$d/$name.pid"); exit 0;;
  has-session) [ -e "$d/$name.pid" ] && kill -0 "$(cat "$d/$name.pid")" 2>/dev/null; exit $?;;
  kill-session) [ -e "$d/$name.pid" ] && kill -- -"$(cat "$d/$name.pid")" 2>/dev/null; rm -f "$d/$name.pid"; exit 0;;
esac
exit 0
"#;
    let bin = dir.join("tmux");
    super::testing::write_script(&bin, SCRIPT);
    bin
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_script_takes_the_login_from_a_file_and_writes_the_exit_code_last() {
        let spool = Spool::of(Path::new("/r/data/jobs/j 1"));
        let s = script(&spool, Path::new("/r/data/jobs/j 1/stream.jsonl"), "docker", &["run".into(), "it's".into()]);
        assert_eq!(s, "\
. '/r/data/jobs/j 1/session/env'; rm -f '/r/data/jobs/j 1/session/env'
tail -n 0 -F '/r/data/jobs/j 1/stream.jsonl' 2>/dev/null & t=$!
'docker' 'run' 'it'\\''s' >'/r/data/jobs/j 1/session/out' 2>'/r/data/jobs/j 1/session/err'
c=$?
kill $t 2>/dev/null
printf '%s\\n' \"$c\" >'/r/data/jobs/j 1/session/exit.tmp' && mv '/r/data/jobs/j 1/session/exit.tmp' '/r/data/jobs/j 1/session/exit'
");
        assert_eq!(env_text(&[("T", "a'b\nc")]), "export T='a'\\''b\nc'\n");
    }

    #[test]
    fn without_tmux_there_is_no_host() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(probe(tmp.path(), &tmp.path().join("no-tmux")).is_none());
        let fake = fake_tmux(tmp.path());
        assert!(probe(tmp.path(), &fake).is_some());
    }

    #[tokio::test]
    async fn a_session_job_streams_its_output_and_ends_with_its_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let tmux = probe(tmp.path(), &fake_tmux(tmp.path())).unwrap();
        let job_dir = tmp.path().join("job");
        std::fs::create_dir_all(&job_dir).unwrap();
        let docker = tmp.path().join("docker");
        super::super::testing::write_script(&docker, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf 'one %s\\n' \"$T\"; printf 'two\\n'; printf 'oops\\n' >&2; exit 3\n");
        let spool = Spool::of(&job_dir);
        let s = script(&spool, &job_dir.join("stream.jsonl"), &docker.display().to_string(), &[]);
        let job = Job::start(tmux, "dat-job-j1", &job_dir, spool, &s, &[("T", "tok")]).unwrap();
        let mut tail = job.tail(1).await.unwrap();
        assert_eq!(tail.next_line().await.unwrap().as_deref(), Some("two"), "the first line was skipped");
        assert_eq!(tail.next_line().await.unwrap(), None);
        assert_eq!(job.wait().await, "exit code 3");
        assert_eq!(job.stderr(3), "ps\n");
        assert!(!Spool::of(&job_dir).env().exists(), "the session removed the login file");
        drop(job);
        assert!(!Spool::of(&job_dir).dir().exists());
    }
}
