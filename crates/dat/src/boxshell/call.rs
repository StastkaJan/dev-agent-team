use super::*;

#[derive(Deserialize)]
struct Request {
    command: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    /// The client's folder (`/work…`); missing from an old `dat-box`.
    #[serde(default)]
    cwd: Option<String>,
}

/// The box folder for a call from `cwd` (P11): `/work` or `/work/<rel>` is `<mount>/<rel>` of
/// the call's checkout. Anything else, or no `cwd` (an old `dat-box`): the mount, as before.
fn work_dir(cwd: Option<&str>, mount: &str) -> String {
    let rel = cwd.and_then(|c| Path::new(c).strip_prefix("/work").ok())
        .filter(|r| r.components().all(|c| matches!(c, std::path::Component::Normal(_))))
        .and_then(Path::to_str).filter(|r| !r.is_empty());
    rel.map_or_else(|| mount.into(), |r| format!("{mount}/{r}"))
}

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn out_line(bytes: &[u8]) -> String {
    line(json!({"out": String::from_utf8_lossy(bytes)}))
}

/// The call's output on its way to the client: redacted by line, cut at `MAX_STREAM`.
pub(super) struct Out {
    pub(super) red: LineRedactor,
    pub(super) tx: UnboundedSender<String>,
    pub(super) bytes: u64,
    /// Bytes pushed since the redactor last let a line through.
    pub(super) held: usize,
    pub(super) sent: usize,
    pub(super) cut: bool,
}

impl Out {
    pub(super) fn push(&mut self, b: &[u8]) {
        self.bytes += b.len() as u64;
        if self.cut { return; }
        let r = self.red.push(b);
        self.held = if r.is_empty() { self.held + b.len() } else { 0 };
        self.send(&r);
        // A line longer than everything we may send: flush what can't start a secret.
        if self.held > MAX_STREAM {
            let r = self.red.flush();
            self.held = 0;
            self.send(&r);
        }
    }

    pub(super) fn finish(&mut self) {
        if !self.cut { let r = self.red.finish(); self.send(&r); }
    }

    fn send(&mut self, b: &[u8]) {
        if b.is_empty() || self.cut { return; }
        let n = b.len().min(MAX_STREAM - self.sent);
        if n > 0 { let _ = self.tx.send(out_line(&b[..n])); }
        self.sent += n;
        if n < b.len() {
            self.cut = true;
            let _ = self.tx.send(out_line(b"\n[dat] output truncated at 1 MiB; the command's further output was dropped\n"));
        }
    }
}

/// The target's sink, plus box progress as `[dat]` lines to the client. Event data is scrubbed
/// too: stack scrubs what it sends, this is the second line.
pub(super) fn progress_sink(orig: Sink, tx: UnboundedSender<String>, secrets: Vec<String>) -> Sink {
    Arc::new(move |kind: &str, data: Value| {
        let msg = match kind {
            "box_waiting" => Some("waiting for box capacity…".to_string()),
            "box_up" => Some("box up".to_string()),
            "box_failed" => Some("box failed".to_string()),
            _ => None,
        };
        orig(kind, redact_json(data, &secrets));
        if let Some(m) = msg { let _ = tx.send(out_line(redact(&format!("[dat] {m}\n"), &secrets).as_bytes())); }
    })
}

async fn read_request(rd: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> std::result::Result<Request, String> {
    let mut buf = vec![];
    (&mut *rd).take(MAX_REQUEST as u64 + 1).read_until(b'\n', &mut buf).await.map_err(|e| format!("reading the request: {e}"))?;
    if buf.last() != Some(&b'\n') {
        return Err(if buf.len() > MAX_REQUEST { "request over 64 KiB".into() } else { "request must end with a newline".into() });
    }
    let req: Request = serde_json::from_slice(&buf).map_err(|e| format!("bad request: {e}"))?;
    if req.command.trim().is_empty() { return Err("empty command".into()); }
    Ok(req)
}

#[derive(Default)]
pub(super) struct Done {
    pub(super) exit: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) secs: f64,
    pub(super) reverted: Vec<String>,
    pub(super) error: Option<String>,
}

impl Done {
    pub(super) fn line(&self) -> String {
        line(json!({"exit": self.exit, "timed_out": self.timed_out, "secs": self.secs, "reverted": self.reverted, "error": self.error}))
    }
}

/// False when the client is gone or didn't take the bytes within `CALL_GRACE`.
async fn send(wr: &mut tokio::net::unix::OwnedWriteHalf, b: &[u8]) -> bool {
    matches!(tokio::time::timeout(CALL_GRACE, wr.write_all(b)).await, Ok(Ok(())))
}

/// A service or repo name that can't pass for a flag or a path.
fn name_ok(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The service a call runs in: `None` for the stack's own (named or not), so its `user` and
/// `workdir` apply; else the name, checked so it can't pass for a `docker compose` flag.
fn call_service(asked: Option<&str>, default: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(s) = asked else { return Ok(None) };
    if !name_ok(s) { return Err(format!("bad service name {s:?}: letters, digits, `_`, `.` and `-` only")); }
    Ok((Some(s) != default).then(|| s.to_string()))
}

fn add_error(d: &mut Done, e: String) {
    d.error = Some(match d.error.take() { Some(prev) => format!("{prev}; {e}"), None => e });
}

/// One connection; `_slot` is its place among `MAX_CONNECTIONS`.
pub(super) async fn serve(conn: UnixStream, ctx: Arc<Ctx>, _slot: tokio::sync::OwnedSemaphorePermit) {
    let (rd, mut wr) = conn.into_split();
    let mut rd = BufReader::new(rd);
    let read = tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut rd)).await
        .unwrap_or_else(|_| Err(format!("no request within {} s", REQUEST_TIMEOUT.as_secs())));
    // The default service is the named repo's own; an unknown repo is `stack::shell`'s to refuse.
    let parsed = read.and_then(|r| {
        if let Some(n) = r.repo.as_deref() {
            if !name_ok(n) { return Err(format!("bad repo name {n:?}: letters, digits, `_`, `.` and `-` only")); }
        }
        // No `--repo`: the job's own checkout (its target).
        let peer = r.repo.as_deref().or(ctx.target.target.as_deref()).filter(|n| *n != ctx.target.repo_name);
        let stack = match peer {
            Some(n) => ctx.target.peers.iter().find(|p| p.repo_name == n).and_then(|p| p.repo.stack.as_ref()),
            None => ctx.target.repo.stack.as_ref(),
        };
        let workdir = work_dir(r.cwd.as_deref(), &peer.map_or_else(|| "/work".to_string(), stack::peer_mount));
        let default = stack.and_then(|s| s.service.clone());
        Ok((call_service(r.service.as_deref(), default.as_deref())?, default, workdir, r))
    });
    let (req, service, default, workdir) = match parsed {
        Ok((service, default, workdir, r)) => (r, service, default, workdir),
        Err(e) => { send(&mut wr, Done { error: Some(e), ..Done::default() }.line().as_bytes()).await; return; }
    };
    ctx.called.store(true, std::sync::atomic::Ordering::SeqCst);
    // What the call runs in, by name, for the event.
    let svc_name = service.clone().or(default);
    // Queued calls wait here, before anything is recorded or run.
    let _turn = ctx.turn.lock().await;
    let started = Instant::now();
    let t = &ctx.target;
    let (tx, mut rx) = unbounded_channel::<String>();
    let mut d = Done::default();
    let (mut secrets_, mut output_bytes, mut gone) = (vec![], 0, false);
    let found = secrets_off_runtime(t).await;
    match found {
        Err(e) => d.error = Some(format!("{e:#}")),
        Ok(s) => {
            secrets_ = s;
            *ctx.secrets.lock().unwrap() = secrets_.clone();
            let out = Arc::new(Mutex::new(Out { red: LineRedactor::new(secrets_.clone()), tx: tx.clone(), bytes: 0, held: 0, sent: 0, cut: false }));
            let o = out.clone();
            let call = ShellCall {
                target: Target { sink: progress_sink(t.sink.clone(), tx.clone(), secrets_.clone()), ..t.clone() },
                repo: req.repo.clone(),
                service: service.clone(),
                workdir: Some(workdir.clone()),
                command: req.command.clone(),
                timeout: Duration::from_secs(req.timeout.map_or(DEFAULT_TIMEOUT.as_secs(), |s| s.clamp(1, MAX_TIMEOUT.as_secs()))),
                on_out: Box::new(move |b| o.lock().unwrap().push(b)),
            };
            // `None`: the client went away or stopped reading. Dropping `run` cancels the call
            // (stack::shell kills it, then sweeps, then frees the key lock). The command's own
            // timeout is stack::shell's: waiting for the lock or a box start doesn't count.
            let res = {
                let mut run = (ctx.run)(call);
                let mut probe = [0u8; 256];
                loop {
                    tokio::select! {
                        Some(l) = rx.recv() => if !send(&mut wr, l.as_bytes()).await { break None },
                        r = rd.read(&mut probe) => if !matches!(r, Ok(1..)) { break None },
                        r = &mut run => break Some(r),
                    }
                }
            };
            output_bytes = { let mut o = out.lock().unwrap(); o.finish(); o.bytes };
            match res {
                None => { gone = true; d.error = Some("cancelled: the client disconnected or stopped reading".into()); }
                Some(Ok(r)) => { d.exit = r.exit; d.timed_out = r.timed_out; d.secs = r.secs; }
                Some(Err(e)) => d.error = Some(format!("{e:#}")),
            }
            // A cancelled call frees the key lock only once it is killed: restore after that.
            let lock = stack::lock_key(&t.root, &t.key).await;
            if let Err(e) = &lock { add_error(&mut d, format!("box lock: {e:#}")); }
            let (own, others, err) = restore(&ctx).await;
            drop(lock);
            ctx.put_back.lock().unwrap().extend(own.iter().cloned());
            ctx.call_secrets.lock().unwrap().extend(secrets_.iter().cloned());
            d.reverted = shown_paths(&[own, others].concat(), &secrets_);
            if let Some(e) = err { add_error(&mut d, format!("restoring read-only paths: {e:#}")); }
        }
    }
    if d.secs == 0.0 { d.secs = started.elapsed().as_secs_f64(); }
    d.error = d.error.map(|e| redact(&e, &secrets_));
    (t.sink)("box_exec", json!({
        "job_id": ctx.job_id, "repo": req.repo, "service": svc_name.map(|s| redact(&s, &secrets_)),
        "command": redact(&req.command, &secrets_).chars().take(MAX_EVENT_COMMAND).collect::<String>(),
        "exit": d.exit, "timed_out": d.timed_out, "secs": d.secs, "output_bytes": output_bytes, "reverted": d.reverted,
    }));
    if gone { return; }
    drop(tx);
    let mut rest = String::new();
    while let Ok(l) = rx.try_recv() { rest.push_str(&l); }
    rest.push_str(&d.line());
    // The next call may start while this client takes its tail.
    drop(_turn);
    send(&mut wr, rest.as_bytes()).await;
}
