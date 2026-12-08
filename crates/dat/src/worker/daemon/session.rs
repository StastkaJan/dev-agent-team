use super::*;

/// `end_session` however a session task ends: returned, panicked, or aborted (even before its
/// first poll, since the task owns it from the start). No drain, principal or tunnel outlives it.
struct EndOnDrop(Arc<Daemon>, u64);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end_session(self.1);
    }
}

pub(super) fn too_long() -> Msg {
    Msg::Error(format!("rpc: line longer than {LINE_MAX} bytes; closing the session"))
}

/// A session's opening line (`what` names it in errors), within `HELLO_TIMEOUT`; `None` at EOF.
/// An over-long one is answered, and ends the session.
async fn first_line(r: &mut BufReader<OwnedReadHalf>, w: &mut OwnedWriteHalf, what: &str) -> Result<Option<String>> {
    let line = tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(r, LINE_MAX))
        .await
        .map_err(|_| anyhow!("no {what} within {} s", HELLO_TIMEOUT.as_secs()))?;
    match line? {
        Line::Eof => Ok(None),
        Line::Text(l) => Ok(Some(l)),
        Line::TooLong => {
            proto::write_msg(w, &too_long()).await?;
            let _ = w.shutdown().await;
            drain(r).await;
            bail!("{what} longer than {LINE_MAX} bytes");
        }
    }
}

/// A session's writer task: writes `rx` to `w` until the queue closes or a write fails. Sending
/// `true` on the returned `close` makes it write what is queued already, then shut `w`.
pub(super) fn spawn_writer(mut w: OwnedWriteHalf, mut rx: mpsc::Receiver<Msg>) -> (tokio::task::JoinHandle<()>, watch::Sender<bool>) {
    let (close, mut closing) = watch::channel(false);
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = closing.changed() => {
                    while let Ok(m) = rx.try_recv() {
                        if proto::write_msg(&mut w, &m).await.is_err() {
                            return;
                        }
                    }
                    let _ = w.shutdown().await;
                    return;
                }
                m = rx.recv() => match m {
                    Some(m) if proto::write_msg(&mut w, &m).await.is_ok() => {}
                    _ => return,
                },
            }
        }
    });
    (writer, close)
}

/// Writes the refusal `text`, then closes the session; the peer reads it before the close.
async fn refuse(r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf, text: String) -> Result<()> {
    proto::write_msg(&mut w, &Msg::Error(text)).await?;
    let _ = w.shutdown().await;
    drain(r).await;
    Ok(())
}

/// Discards what the peer still sends, briefly: closing a unix socket with unread input
/// resets the connection, and the peer would lose the error it was just sent.
pub(super) async fn drain<R: AsyncRead + Unpin>(r: R) {
    let _ = tokio::time::timeout(Duration::from_secs(1), tokio::io::copy(&mut r.take(LINE_MAX as u64), &mut tokio::io::sink())).await;
}

impl Daemon {
    /// The running count (`live.len()`), for tests outside this module.
    #[cfg(test)]
    pub(crate) fn running_count(&self) -> usize {
        self.live.lock().unwrap().len()
    }

    /// `blob_put` slots free now.
    #[cfg(test)]
    pub(crate) fn blob_slots_free(&self) -> usize {
        self.blob_slots.sem.available_permits()
    }

    /// Paired sessions opened so far: a `via` whose second line was a `hello`.
    #[cfg(test)]
    pub(crate) fn sessions_opened(&self) -> u64 {
        self.paired_sessions.load(Ordering::SeqCst)
    }

    pub(super) fn open_session(self: Arc<Self>, stream: UnixStream, door: Door) {
        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        let this = self.clone();
        // Registered before the task can run: an `end_session` (its own, or `cancel_principal`'s)
        // always finds it, and nothing re-creates the entry afterwards (`add_task`).
        let mut sessions = self.sessions.lock().unwrap();
        let end = EndOnDrop(self.clone(), id);
        let task = tokio::spawn(async move {
            let _end = end;
            if let Err(e) = this.clone().session(id, stream, door).await {
                eprintln!("worker daemon: session {id}: {e:#}");
            }
        });
        sessions.insert(id, vec![task.abort_handle()]);
    }

    /// Adds a task to live session `sid`; false (and the task aborted) once it ended.
    pub(super) fn add_task(&self, sid: u64, task: AbortHandle) -> bool {
        match self.sessions.lock().unwrap().get_mut(&sid) {
            Some(tasks) => {
                tasks.push(task);
                true
            }
            None => {
                task.abort();
                false
            }
        }
    }

    /// Idempotent, and safe while a panic unwinds (`EndOnDrop`).
    pub(super) fn end_session(&self, id: u64) {
        let tasks = unpoisoned(&self.sessions).remove(&id);
        if let Some(tasks) = tasks {
            tasks.iter().for_each(AbortHandle::abort); // the writer goes with the reader
        }
        unpoisoned(&self.principals).remove(&id);
        let lifted = {
            let mut d = unpoisoned(&self.drain);
            if d.waiting.as_ref().is_some_and(|(s, _)| *s == id) {
                d.waiting = None;
            }
            let held = d.held.as_ref().is_some_and(|(s, _)| *s == id);
            if held {
                d.held = None;
            }
            held
        };
        if lifted {
            eprintln!("worker daemon: drain lifted (its admin session ended)");
        }
        // Tunnels never outlive their connection: both gits fail, the laptop starts a new op.
        unpoisoned(&self.pipes).retain(|_, (_, s)| *s != id);
        unpoisoned(&self.tunnels).retain(|_, t| t.owner != Some(id) && t.op_session != id);
        // Its MCP calls in flight hear "outcome unknown"; its routes wait for their laptop.
        self.mcp.session_ended(id);
    }

    async fn session(self: Arc<Self>, sid: u64, stream: UnixStream, door: Door) -> Result<()> {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        #[cfg(test)]
        drop(self.first_lines.read().await);
        let what = if door == Door::Connector { "via or admin" } else { "hello" };
        let Some(first) = first_line(&mut r, &mut w, what).await? else { return Ok(()) };
        match (door, proto::decode(&first)?) {
            (Door::Daemon, Msg::Hello { client, .. }) if proto::is_key_principal(&client) => {
                refuse(r, w, format!("{} the client `key:…` names a paired laptop; an SSH session can't", proto::FORBIDDEN)).await
            }
            (Door::Daemon, Msg::Hello { protocol, client, .. }) => self.hello(sid, protocol, client, false, r, w).await,
            (Door::Daemon, Msg::Pipe { id, git_protocol }) => self.pipe_session(id, git_protocol, r, w),
            (Door::Daemon, m @ (Msg::Via { .. } | Msg::Admin(_))) => {
                let what = if matches!(m, Msg::Via { .. }) { "via" } else { "admin" };
                refuse(r, w, format!("{} {what} is taken only on connector.sock", proto::FORBIDDEN)).await
            }
            (Door::Connector, Msg::Via { principal, .. }) if !proto::is_key_principal(&principal) => {
                refuse(r, w, format!("{} a preamble's principal is `key:` and 64 hex digits", proto::FORBIDDEN)).await
            }
            (Door::Connector, Msg::Via { principal, controller }) => {
                // Before any await, under the lock `cancel_principal` takes: a `cancel_principal`
                // from now on ends this session, and one that ran lately left a tombstone.
                let revoked = {
                    let mut principals = self.principals.lock().unwrap();
                    let mut revoked = self.revoked.lock().unwrap();
                    let now = tokio::time::Instant::now();
                    revoked.retain(|_, until| *until > now);
                    let hit = revoked.contains_key(&principal);
                    if !hit {
                        principals.insert(sid, principal.clone());
                    }
                    hit
                };
                if revoked {
                    // The laptop shows this: a re-paired laptop's first minute is refused too.
                    let why = "this laptop was removed from the worker a moment ago; if it was paired again since, try again in a minute";
                    return refuse(r, w, format!("{} {principal} was just revoked: {why}", proto::FORBIDDEN)).await;
                }
                let Some(second) = first_line(&mut r, &mut w, "hello after the preamble").await? else { return Ok(()) };
                match proto::decode(&second) {
                    Ok(Msg::Hello { protocol, client, .. }) => {
                        self.paired_sessions.fetch_add(1, Ordering::SeqCst);
                        // The laptop chose `client`, and maybe `controller` (each up to LINE_MAX): log
                        // at most 200 chars of each, escaped, so neither forges a log line.
                        let shown: String = client.chars().take(200).collect();
                        let controller: String = controller.chars().take(200).collect();
                        eprintln!("worker daemon: session {sid}: {controller:?} ({principal}); its hello names {shown:?}");
                        self.hello(sid, protocol, principal, true, r, w).await
                    }
                    _ => refuse(r, w, "rpc: expected hello after the connector's preamble".into()).await,
                }
            }
            (Door::Connector, Msg::Admin(req)) => self.admin_session(sid, req, r, w).await,
            (Door::Connector, _) => refuse(r, w, "rpc: connector.sock takes via or admin first: a preamble or an admin request".into()).await,
            (Door::Daemon, other) => bail!("expected hello, got {other:?}"),
        }
    }

    /// Answers `hello`; when the laptop's protocol range overlaps ours, serves the session as `principal`.
    async fn hello(self: Arc<Self>, sid: u64, theirs: proto::Range, principal: String, paired: bool, r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) -> Result<()> {
        let (reply, agreed) = proto::hello_reply(theirs, &self.name, self.dat_release.as_deref());
        proto::write_msg(&mut w, &reply).await?;
        let Some(version) = agreed else {
            return Ok(()); // the laptop reports "update dat on <worker>"
        };
        self.rpc_loop(sid, principal, paired, version, r, w).await
    }

    /// Reads and dispatches; a separate writer task drains the session's queue, so a slow
    /// socket never blocks the reader and the reader never blocks the writer.
    /// Every line is capped at `LINE_MAX`: an over-long one ends this session (after an error
    /// the writer delivers), never the daemon.
    async fn rpc_loop(self: Arc<Self>, sid: u64, client: String, paired: bool, version: u32, mut r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Msg>(OUT_CAP);
        let (writer, close) = spawn_writer(w, rx);
        if !self.add_task(sid, writer.abort_handle()) {
            return Ok(()); // ended meanwhile (`cancel_principal`)
        }
        let me = Session { id: sid, client, paired, version, tx, follows: Arc::new(Semaphore::new(MAX_FOLLOWS)), status: Arc::new(Semaphore::new(1)) };
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await? {
                Line::Eof => return Ok(()),
                Line::Text(line) => match proto::decode(&line) {
                    Ok(msg) => self.handle(&me, msg).await,
                    Err(e) => me.send(Msg::Error(format!("{e:#}"))).await,
                },
                Line::TooLong => {
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        me.send(too_long()).await;
                        let _ = close.send(true);
                        let _ = writer.await;
                    })
                    .await;
                    drain(r).await;
                    bail!("a line longer than {LINE_MAX} bytes");
                }
            }
        }
    }
}
