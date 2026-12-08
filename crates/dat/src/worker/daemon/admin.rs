use super::*;

impl Daemon {
    /// An admin session (plan decision 2): `first`, then any further `admin` lines.
    ///
    /// Replies, for R2's parser: every request line gets exactly one reply, `{"ok":…}` or
    /// `{"error":…}`, in the order the requests came, so a client pairs them by count:
    /// - `cancel_principal`: `{"ok":{"cancelled":N}}`;
    /// - an accepted drain: `{"ok":{"drain":"held"}}` (needed mode), followed at once by
    ///   `{"drained":true}`, or `{"ok":{"drain":"waiting"}}` (`if_idle`);
    /// - a refused drain, a bad or unknown request: `{"error":"admin: …"}` (or the decode error).
    ///
    /// `{"running":N}` and `{"drained":true}` are pushes, never replies: the drain's watcher
    /// sends `running` once after the drain's reply and at each change, and `drained` when an
    /// `if_idle` drain is granted (always after a `running: 0`). Pushes may fall between later
    /// replies; they are told apart by kind.
    pub(super) async fn admin_session(self: Arc<Self>, sid: u64, first: Value, mut r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Msg>(OUT_CAP);
        let (writer, close) = spawn_writer(w, rx);
        if !self.add_task(sid, writer.abort_handle()) {
            return Ok(());
        }
        self.handle_admin(sid, first, &tx).await;
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await? {
                Line::Eof => return Ok(()),
                Line::Text(line) => match proto::decode(&line) {
                    Ok(Msg::Admin(req)) => self.handle_admin(sid, req, &tx).await,
                    Ok(_) => { let _ = tx.send(Msg::Error("admin: unknown request".into())).await; }
                    Err(e) => { let _ = tx.send(Msg::Error(format!("{e:#}"))).await; }
                },
                Line::TooLong => {
                    // Written before `end_session` aborts the writer.
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        let _ = tx.send(too_long()).await;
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

    async fn handle_admin(self: &Arc<Self>, sid: u64, req: Value, tx: &mpsc::Sender<Msg>) {
        // A panic a test can inject: what a bug's `unwrap` would do to the session task.
        #[cfg(test)]
        if req.get("panic_for_test").is_some() {
            panic!("an admin request panicked (injected by a test)");
        }
        if let Some(p) = req.get("cancel_principal") {
            let reply = match p.as_str().filter(|p| proto::is_key_principal(p)) {
                Some(p) => Msg::Ok(json!({"cancelled": self.cancel_principal(p)})),
                None => Msg::Error("admin: cancel_principal takes a key: principal".into()),
            };
            let _ = tx.send(reply).await;
        } else if req.get("running").is_some() {
            // Decision 20: the apply unit waits for this to reach 0 before any restart.
            let n = self.live.lock().unwrap().len();
            let _ = tx.send(Msg::Ok(json!({"running": n}))).await;
        } else if let Some(d) = req.get("drain") {
            if let Err(e) = self.start_drain(sid, d.clone(), tx).await {
                let _ = tx.send(Msg::Error(format!("admin: {e:#}"))).await;
            }
        } else {
            let _ = tx.send(Msg::Error("admin: unknown request".into())).await;
        }
    }

    /// Ends `p`'s sessions, then cancels its running ops (plan decision 10); how many.
    /// Decision 10 keeps no deny list. What it adds is a tombstone, bounded to `REVOKED_FOR`:
    /// a connector may have written `via` + `hello` + `start` for `p` before the key was removed,
    /// and those lines can still wait unread in a connector.sock connection, with no entry in
    /// `principals` yet. A `via` naming `p` within the window is refused `forbidden:`; after it,
    /// the same key is taken again as normal (a re-pairing of the same laptop).
    pub(super) fn cancel_principal(&self, p: &str) -> usize {
        let ids: Vec<u64> = {
            let principals = self.principals.lock().unwrap();
            let mut revoked = self.revoked.lock().unwrap();
            let now = tokio::time::Instant::now();
            revoked.retain(|_, until| *until > now);
            revoked.insert(p.to_string(), now + REVOKED_FOR);
            principals.iter().filter(|(_, c)| *c == p).map(|(id, _)| *id).collect()
        };
        for id in ids {
            self.end_session(id);
        }
        // No `start` is between its drain check and its `live` insert while this is held, the
        // sessions it could come from are gone, and the tombstone refuses a `via` not read yet:
        // the snapshot is every op `p` will have.
        let _gate = self.drain.lock().unwrap();
        let live: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let mut n = 0;
        for id in live {
            match self.ops.meta(&id) {
                Ok(m) if m.owner.as_deref() == Some(p) => match self.cancel(&id) {
                    Ok(true) => n += 1,
                    Ok(false) => {} // it ended on its own since the snapshot
                    Err(e) => eprintln!("worker daemon: cancel_principal: op {id}: {e:#}"),
                },
                Ok(_) => {}
                Err(e) => eprintln!("worker daemon: cancel_principal: op {id}: {e:#}"),
            }
        }
        eprintln!("worker daemon: cancel_principal {p}: {n} running ops cancelled");
        n
    }

    /// Sets (needed mode) or waits for (`if_idle`) this session's drain, then pushes the
    /// running count at once and on each change, granting a waiting drain once it is 0.
    ///
    /// The count is `live`, and "no op runs" isn't strictly "no op work runs": `stop` removes a
    /// cancelled op from `live` and aborts its task at once, but abort doesn't stop a
    /// `spawn_blocking` closure, so a `box_files` staging copy (or a blob's `finish`, a result's
    /// `spill`) may still run when `Running(0)` goes out. A restart then cuts it short, and the
    /// next daemon's start-up sweeps (`files::sweep_incoming`, `blobs::drop_parts`) take what it
    /// left half-done. R2 may count in-flight blocking work in `running` if it needs the strict
    /// form.
    async fn start_drain(self: &Arc<Self>, sid: u64, d: Value, tx: &mpsc::Sender<Msg>) -> Result<()> {
        let req: DrainReq = serde_json::from_value(d).context("drain")?;
        #[cfg(test)]
        if self.refuse_drains.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            bail!("drain refused by the test hook");
        }
        let n = req.to.chars().count();
        ensure!(n > 0 && n <= 64 && !req.to.chars().any(char::is_control), "drain: `to` is 1 to 64 printable characters");
        {
            let mut g = self.drain.lock().unwrap();
            if let Some((s, _)) = g.held.as_ref().or(g.waiting.as_ref()) {
                bail!("{}", if *s == sid { "this session already holds a drain" } else { "a drain is already held by another admin session" });
            }
            if req.if_idle {
                g.waiting = Some((sid, req.to));
            } else {
                g.held = Some((sid, req.to));
            }
        }
        // The request's reply, before the watcher can push anything (M2).
        let _ = tx.send(Msg::Ok(json!({"drain": if req.if_idle { "waiting" } else { "held" }}))).await;
        if !req.if_idle {
            let _ = tx.send(Msg::Drained(true)).await;
        }
        let (this, tx) = (self.clone(), tx.clone());
        let mut rx = self.running.subscribe();
        let watcher = tokio::spawn(async move {
            loop {
                rx.borrow_and_update();
                // The count the grant was decided on: `Running(0)` always comes before `Drained`.
                let (n, granted) = this.try_grant(sid);
                if tx.send(Msg::Running(n as u64)).await.is_err() {
                    return;
                }
                if granted && tx.send(Msg::Drained(true)).await.is_err() {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        });
        self.add_task(sid, watcher.abort_handle()); // aborted if the session ended: its drain is cleared
        Ok(())
    }

    /// The running count, and whether `sid`'s waiting `if_idle` drain was granted on it (only
    /// at 0), both under `start`'s locks.
    fn try_grant(&self, sid: u64) -> (usize, bool) {
        let mut g = self.drain.lock().unwrap();
        let n = self.live.lock().unwrap().len();
        if n > 0 || g.waiting.as_ref().is_none_or(|(s, _)| *s != sid) {
            return (n, false);
        }
        g.held = g.waiting.take();
        (n, true)
    }
}
