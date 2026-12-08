use super::*;

/// What `read` needs of a job: a fresh one's, or (`adopt`) one a previous daemon started.
pub(super) struct Reading<'a> {
    pub(super) id: &'a str,
    pub(super) job_dir: &'a Path,
    pub(super) timeout: std::time::Duration,
    /// The login's value.
    pub(super) token: &'a str,
    /// On a worker, a laptop grant's (run host spec §6.2).
    pub(super) mcp_key: Option<&'a str>,
}

impl Reading<'_> {
    pub(super) fn of<'a>(job: &'a Job<'_>) -> Reading<'a> {
        Reading { id: job.id, job_dir: job.job_dir, timeout: std::time::Duration::from_secs(job.agent.timeout_secs),
            token: &job.token.1, mcp_key: job.mcp.map(|m| m.key.as_str()) }
    }

    /// `text` without the job's MCP key.
    fn redact_mcp_key(&self, text: &str) -> String {
        match self.mcp_key {
            Some(k) => redact(text, k),
            None => text.to_string(),
        }
    }
}

/// The agent's `docker run`: this process's child, or (a worker with tmux, ADR 0007) a tmux
/// session with the lines `read` should skip (an adopted job's, already sent).
pub(super) enum Proc {
    Child(tokio::process::Child, StderrTail),
    Session(crate::worker::tmux::Job, usize),
}

impl Proc {
    pub(super) fn exited(&mut self) -> bool {
        match self {
            Proc::Child(c, _) => c.try_wait().is_ok_and(|s| s.is_some()),
            Proc::Session(j, _) => j.ended(),
        }
    }

    /// Kills it without waiting (a session: ends it).
    pub(super) fn kill_now(self) {
        match self {
            Proc::Child(mut c, _) => drop(c.start_kill()),
            Proc::Session(j, _) => drop(j),
        }
    }

    /// Waits up to `limit` for it to end, then kills it.
    pub(super) async fn stop(mut self, limit: std::time::Duration) {
        let until = std::time::Instant::now() + limit;
        while !self.exited() && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        match self {
            Proc::Child(mut c, _) => drop(c.kill().await),
            Proc::Session(j, _) => drop(j),
        }
    }
}

/// The agent's stdout lines: from its pipe, or from a session's `out` file.
enum Lines {
    Pipe(tokio::io::Lines<BufReader<tokio::process::ChildStdout>>),
    Tail(crate::worker::tmux::Tail),
}

impl Lines {
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        match self {
            Lines::Pipe(l) => l.next_line().await,
            Lines::Tail(t) => t.next_line().await,
        }
    }
}

pub(super) async fn read(docker: &str, job: &Reading<'_>, mut proc: Proc, mut on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    let mut lines = match &mut proc {
        Proc::Child(c, _) => Lines::Pipe(BufReader::new(c.stdout.take().expect("invariant: stdout is piped")).lines()),
        Proc::Session(j, skip) => Lines::Tail(j.tail(*skip).await?),
    };

    let mut out = Outcome::default();
    // A result or an API error: the agent said how it ended.
    let mut ended = false;
    // Full transcript for live view and audit; appended across credential retries.
    let mut transcript = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(job.job_dir.join("stream.jsonl"))?;
    let read = async {
        while let Some(line) = lines.next_line().await? {
            use std::io::Write;
            let line = job.redact_mcp_key(&redact(&line, job.token));
            writeln!(transcript, "{line}")?;
            let signal = parse_line(&line);
            on_line(&line, &signal);
            match signal {
                Signal::ApiError { error, status, text } => {
                    ended = true;
                    out.error = Some(classify(error.as_deref(), status, &text));
                    // Claude follows with a `Result` that overrides this; Codex ends here.
                    out.is_error = true;
                    out.text = Some(text);
                }
                Signal::Result { is_error, subtype, cost_usd, structured_output, text, tokens, models, turns } => {
                    ended = true;
                    out.turns = turns;
                    out.is_error = is_error;
                    out.max_turns = subtype == "error_max_turns";
                    out.tokens = tokens;
                    out.models = models;
                    out.cost_usd = cost_usd;
                    out.output = structured_output;
                    out.text = text;
                }
                Signal::Usage(tokens) => out.tokens = tokens,
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    if tokio::time::timeout(job.timeout, read).await.is_err() {
        out.timed_out = true;
        out.is_error = true;
        let _ = tokio::process::Command::new(docker)
            .args(["kill", &format!("dat-{}", job.id)])
            .status()
            .await;
    }
    let code = match &mut proc {
        Proc::Child(child, _) => {
            let status = child.wait().await?;
            match (status.code(), std::os::unix::process::ExitStatusExt::signal(&status)) {
                (Some(c), _) => format!("exit code {c}"),
                (None, Some(s)) => format!("signal {s}"),
                _ => status.to_string(),
            }
        }
        Proc::Session(j, _) => j.wait().await,
    };
    if !ended && !out.timed_out {
        // Gone without a word on stdout (a missing CLI, a refused argument, a crash): its exit
        // and the end of its stderr, which is where it said why.
        let said = match proc {
            Proc::Child(_, stderr) => stderr.finish().await,
            Proc::Session(j, _) => j.stderr(4 * STDERR_TAIL),
        };
        let said = redact_login(&job.redact_mcp_key(&said), job.token);
        out.is_error = true;
        out.text = Some(match said.as_str() {
            "" => format!("the agent ended without a result ({code}, no stderr)"),
            t => format!("the agent ended without a result ({code}); its stderr ends: {t}"),
        });
    }
    if out.is_error && out.error.is_none() && !out.timed_out {
        out.error = Some(ErrorKind::Other);
    }
    Ok(out)
}

/// How much of an agent's stderr a failure quotes: its end.
pub(super) const STDERR_TAIL: usize = 2048;

/// The end of a child's stderr, read as it is written.
pub(super) struct StderrTail {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl StderrTail {
    pub(super) fn spawn(stderr: Option<tokio::process::ChildStderr>) -> Self {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let task = stderr.map(|mut e| {
            let buf = buf.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut chunk = [0u8; 4096];
                while let Ok(n @ 1..) = e.read(&mut chunk).await {
                    let mut b = buf.lock().unwrap();
                    b.extend_from_slice(&chunk[..n]);
                    // Kept at twice the tail: a secret cut at the front is gone with the cut
                    // `redact_login` makes after redacting.
                    if b.len() > 4 * STDERR_TAIL {
                        let cut = b.len() - 2 * STDERR_TAIL;
                        b.drain(..cut);
                    }
                }
            })
        });
        Self { buf, task }
    }

    /// The text read, once the pipe closed, or after a short wait: a process that still holds
    /// it open must not hold the job.
    async fn finish(mut self) -> String {
        if let Some(t) = self.task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), t).await;
        }
        let b = self.buf.lock().unwrap();
        String::from_utf8_lossy(&b).into_owned()
    }
}

impl Drop for StderrTail {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}
