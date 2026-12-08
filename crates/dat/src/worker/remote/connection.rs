use super::*;

impl RemoteExecutor {
    pub fn new(name: &str, root: &Path, transport: Transport, jobs: usize) -> Result<Self> {
        Ok(Self {
            name: name.into(), root: root.to_path_buf(), transport, timing: Timing::default(),
            pipe_exe: std::env::current_exe()?, jobs: Semaphore::new(jobs.max(1)),
            current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()),
            lost_since: Mutex::new(None),
            refs_sent: Mutex::new(HashMap::new()), refs_turns: Mutex::new(HashMap::new()),
            images: tokio::sync::Mutex::new(None), asked: AtomicU64::new(0),
            relay: Arc::new(mcp_relay::Relay::new(root, name, crate::mcp::agent_endpoint())),
            #[cfg(test)]
            before_publish: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    #[cfg(test)]
    pub fn with_pipe_exe(mut self, exe: PathBuf) -> Self {
        self.pipe_exe = exe;
        self
    }

    #[cfg(test)]
    pub fn with_mcp_endpoint(mut self, url: &str) -> Self {
        self.relay = Arc::new(mcp_relay::Relay::new(&self.root, &self.name, url.to_string()));
        self
    }

    /// Who this laptop is to the worker: boxes it starts there are reaped only by it.
    pub fn client_id(&self) -> String {
        crate::worker::client_id(&self.root)
    }

    pub(crate) fn live_conn(&self) -> Option<Arc<Conn>> {
        self.current.lock().unwrap().clone().filter(|c| !c.is_dead())
    }

    /// Drops the connection the way a network failure would.
    pub fn drop_connection(&self) {
        if let Some(c) = self.current.lock().unwrap().take() {
            c.kill();
        }
    }

    pub(super) async fn open(&self) -> Result<Arc<Conn>> {
        type Opened = (BoxRead, BoxWrite, Option<tokio::process::Child>, Option<(PathBuf, String)>, Option<Arc<AtomicU64>>);
        let mut via = None;
        let (r, mut w, child, pid_file, alive): Opened = match &self.transport {
            Transport::Command(argv) => {
                let (prog, rest) = argv.split_first().context("empty worker command")?;
                let mut child = tokio::process::Command::new(prog).args(rest)
                    .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit())
                    .kill_on_drop(true).spawn().with_context(|| format!("start {prog}"))?;
                let dir = self.root.join("data/workers").join(&self.name);
                std::fs::create_dir_all(&dir)?;
                let pid = child.id().unwrap_or(0).to_string();
                std::fs::write(dir.join("rpc.pid"), &pid)?;
                let r = child.stdout.take().context("transport stdout")?;
                let w = child.stdin.take().context("transport stdin")?;
                (Box::new(r), Box::new(w), Some(child), Some((dir.join("rpc.pid"), pid)), None)
            }
            Transport::Paired(t) => {
                let o = crate::worker::paired::open(&self.root, &self.name, &t.entry).await?;
                via = Some(o.via);
                (o.r, o.w, None, None, Some(o.heard))
            }
            #[cfg(test)]
            Transport::Unix(p) => {
                let (r, w) = tokio::net::UnixStream::connect(p).await.with_context(|| p.display().to_string())?.into_split();
                (Box::new(r), Box::new(w), None, None, None)
            }
        };
        let mut r = BufReader::new(r);
        let handshake = async {
            proto::write_msg(&mut w, &Msg::hello(self.client_id())).await?;
            let reply = match tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(&mut r, LINE_MAX)).await.context("no handshake reply")?? {
                Line::Text(l) => l,
                Line::TooLong => bail!("the worker's handshake reply is longer than {LINE_MAX} bytes"),
                Line::Eof => bail!("the worker closed the connection during the handshake"),
            };
            proto::check_hello_reply(&self.name, &proto::decode(&reply)?)
        };
        let agreed = match handshake.await {
            Ok(a) => a,
            Err(e) => {
                if let Some((path, _)) = &pid_file {
                    let _ = std::fs::remove_file(path); // the child dies with this scope
                }
                return Err(e);
            }
        };
        if let Some(via) = via {
            self.record_link(via);
        }
        Ok(Conn::spawn(r, w, agreed.version, child, pid_file, alive, Some(self.relay.clone())))
    }

    /// `data/workers/<name>/link.json` `{via, at}` (`at` in unix s): how the runs' connection
    /// reaches the worker. Only this executor's connections write it, never a status probe's.
    fn record_link(&self, via: dat_remote::endpoint::Via) {
        let dir = self.root.join("data/workers").join(&self.name);
        let body = json!({ "via": via.as_str(), "at": crate::db::now() }).to_string();
        let tmp = dir.join(format!("link.json.{}.tmp", std::process::id()));
        let r = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, body)).and_then(|_| std::fs::rename(&tmp, dir.join("link.json")));
        if let Err(e) = r {
            let _ = std::fs::remove_file(&tmp);
            eprintln!("worker {}: couldn't write link.json: {e}", self.name);
        }
    }

    /// One handshake within `limit`, outside `conn`'s reconnect loop (run host spec §3.5). A
    /// live connection answers at once; a new one is kept for the next call. A sibling's
    /// connect in progress is waited for within the same limit: the connection it publishes
    /// answers too (a busy worker is not an unreachable one).
    pub async fn probe(&self, limit: Duration) -> Result<()> {
        if self.live_conn().is_some() {
            return Ok(());
        }
        let connect = async {
            let _one = self.connecting.lock().await;
            if self.live_conn().is_some() {
                return Ok(());
            }
            let c = self.open().await?;
            *self.lost_since.lock().unwrap() = None;
            *self.current.lock().unwrap() = Some(c.clone());
            self.resend_pending_cancels(&c);
            Ok(())
        };
        tokio::time::timeout(limit, connect).await
            .map_err(|_| anyhow::anyhow!("worker {}: no handshake within {:.1} s", self.name, limit.as_secs_f32()))?
    }

    /// Whether this worker has the images `needed` (`worker::stale::needed`) as this laptop's
    /// setup builds them: `Some(why)` when one is out of date, or when they couldn't be judged
    /// (its Docker didn't answer), and the worker takes no run. Asks the worker's status over
    /// the run connection (connecting within `limit`); an answer is reused for `IMAGES_FRESH`.
    /// An ask the worker refuses (busy with others) is retried once; refused again, the last
    /// answer stands, however old. A laptop that can judge no image (no `images/`) asks nothing.
    pub async fn images_ready(&self, limit: Duration, needed: &std::collections::BTreeSet<String>) -> Result<Option<String>> {
        use crate::worker::stale::{self, Verdict};
        let expected = stale::expected(&self.root, &self.name);
        if expected.is_empty() {
            return Ok(None);
        }
        let mut last = self.images.lock().await;
        let (cap, asked) = match last.as_ref().filter(|(at, _)| at.elapsed() < IMAGES_FRESH) {
            Some((_, c)) => (c.clone(), false),
            None => {
                let mut r = self.status_once(limit).await;
                if r.as_ref().is_err_and(|e| e.downcast_ref::<StatusRefused>().is_some()) {
                    tokio::time::sleep(STATUS_RETRY).await;
                    r = self.status_once(limit).await;
                }
                match (r, last.as_ref()) {
                    (Ok(c), _) => {
                        *last = Some((Instant::now(), c.clone()));
                        (c, true)
                    }
                    (Err(e), Some((_, c))) if e.downcast_ref::<StatusRefused>().is_some() => (c.clone(), false),
                    (Err(e), _) => return Err(e.context(format!("worker {}: checking its images", self.name))),
                }
            }
        };
        drop(last);
        Ok(match stale::verdict(&expected, &cap) {
            Verdict::Fresh => {
                if asked {
                    stale::save(&self.root, &self.name, &[]);
                }
                None
            }
            Verdict::Stale(all) => {
                if asked {
                    stale::save(&self.root, &self.name, &all);
                }
                let st = stale::only(&all, needed);
                (!st.is_empty()).then(|| stale::why_for(&self.name, &st, matches!(self.transport, Transport::Paired(_))))
            }
            Verdict::Unknown(cause) => Some(stale::unknown_why(&self.name, &cause)),
        })
    }

    /// One status ask over the run connection: the handshake, then the answer, each within `limit`.
    async fn status_once(&self, limit: Duration) -> Result<crate::worker::status::Capacity> {
        self.probe(limit).await?;
        let conn = self.live_conn().context("the connection closed")?;
        let id = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let r = tokio::time::timeout(limit, conn.ask_status(id)).await;
        conn.asks.lock().unwrap().remove(&id);
        r.map_err(|_| anyhow::anyhow!("no status answer within {} s", limit.as_secs()))?
    }

    /// The live connection, or a new one, retried with backoff until `timing.give_up` after
    /// the first failure. Callers that waited share that clock: each tries once more, at most.
    pub(crate) async fn conn(&self) -> Result<Arc<Conn>> {
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let _one = self.connecting.lock().await;
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let mut delay = self.timing.base;
        loop {
            match self.open().await {
                Ok(c) => {
                    *self.lost_since.lock().unwrap() = None;
                    #[cfg(test)]
                    if let Some(hook) = self.before_publish.lock().unwrap().take() {
                        hook(self);
                    }
                    // Published first: a cancel recorded from here on finds the connection,
                    // one recorded before is in the dir the resend reads.
                    *self.current.lock().unwrap() = Some(c.clone());
                    self.resend_pending_cancels(&c);
                    return Ok(c);
                }
                // Spec §6.5: these need a person; waits (offline, updating) are retried below.
                Err(e) if crate::worker::escalates(&e) => return Err(e),
                Err(e) => {
                    let since = *self.lost_since.lock().unwrap().get_or_insert_with(Instant::now);
                    let lost = since.elapsed();
                    if lost >= self.timing.give_up {
                        return Err(WorkerLost { worker: self.name.clone(), secs: lost.as_secs(), last: format!("{e:#}") }.into());
                    }
                    eprintln!("worker {}: {e:#}; retrying in {:.1} s", self.name, delay.as_secs_f32());
                    tokio::time::sleep(delay.min(self.timing.give_up - lost)).await;
                    delay = (delay * 2).min(self.timing.max);
                }
            }
        }
    }

    pub(super) fn pending_dir(&self) -> PathBuf {
        self.root.join("data/workers").join(&self.name).join("pending-cancels")
    }

    /// Every pending cancel again, on a new connection: `Cancel` is idempotent.
    fn resend_pending_cancels(&self, c: &Arc<Conn>) {
        let Ok(dir) = std::fs::read_dir(self.pending_dir()) else { return };
        for op in dir.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|o| crate::worker::ops::valid_id(o)) {
            self.spawn_cancel(c, &op);
        }
    }

    /// Sends `Cancel` for `op` and follows it to its end in the background: only the worker's
    /// result for it settles the pending cancel (and the op's seq). The daemon refusing the
    /// cancel or its follow (`forbidden:`: another controller's op) says nothing about the op
    /// either: both stay, and the pending file holds why (spec §6.5).
    fn spawn_cancel(&self, c: &Arc<Conn>, op: &str) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return }; // the next connect sends it
        let (c, op, pending, seq) = (c.clone(), op.to_string(), self.pending_dir().join(op), self.seq_file(op));
        let name = self.name.clone();
        rt.spawn(async move {
            // Before the cancel goes out: its refusal comes back at once.
            let mut rx = c.subscribe(&op);
            // The cancel itself waits for no follow permit; only its confirmation does.
            let sent = c.send(Msg::Cancel { id: op.clone() }).await;
            let follow = match sent {
                true => c.follows.acquire().await.ok(),
                false => None,
            };
            // Past every event: the follow answers with the op's result alone.
            if follow.is_some() && c.send(Msg::Follow { id: op.clone(), from_seq: u64::MAX }).await {
                while let Some(m) = rx.recv().await {
                    let refusal = match &m {
                        Msg::Error(e) => e.split_once(": ").map(|(_, r)| r).filter(|r| r.starts_with(proto::FORBIDDEN)),
                        Msg::Result { err: Some(e), .. } => Some(e.as_str()).filter(|e| e.starts_with(proto::FORBIDDEN)),
                        _ => None,
                    };
                    if let Some(r) = refusal {
                        let why = format!("{}; the cancel of {op} stays pending (sent again on each connect): the op runs on there \
                            until it ends, or until the worker's owner removes the controller it belongs to (`dat worker controllers rm`)",
                            crate::worker::forbidden(&name, r));
                        eprintln!("{why}");
                        if let Err(e) = std::fs::write(&pending, &why) {
                            eprintln!("worker {name}: {}: {e}", pending.display());
                        }
                        break;
                    }
                    match m {
                        // Says nothing about the op: it stays pending for the next connect.
                        Msg::Result { err: Some(e), .. } if e.starts_with("follow refused") => break,
                        Msg::Result { .. } => {
                            let _ = std::fs::remove_file(&pending);
                            let _ = std::fs::remove_file(&seq);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            drop((rx, follow));
            c.unsubscribe(&op);
        });
    }

    /// Cancels `op` durably: it stays pending until the worker reports the op ended, and goes
    /// out now over a live connection, else on every connect until then. Never waits.
    pub(super) fn cancel_or_defer(&self, op: &str) -> Result<()> {
        // A stop or a stale op ends its MCP grant at once, before the worker even hears.
        self.relay.revoke(op);
        ensure!(crate::worker::ops::valid_id(op), "invalid op id {op:?}");
        std::fs::create_dir_all(self.pending_dir())?;
        std::fs::write(self.pending_dir().join(op), "")?;
        if let Some(c) = self.live_conn() {
            self.spawn_cancel(&c, op);
        }
        Ok(())
    }
}
