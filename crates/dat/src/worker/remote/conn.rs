use super::*;

/// A tunnel's queue between the reader and the tunnel's (bounded) local end.
struct Fwd {
    tx: mpsc::UnboundedSender<Option<Vec<u8>>>,
    queued: Arc<AtomicUsize>,
    /// Bytes taken for the tunnel so far (`TUNNEL_TOTAL_MAX`).
    total: u64,
    task: tokio::task::AbortHandle,
}

impl Fwd {
    fn spawn(out: mpsc::Sender<Option<Vec<u8>>>) -> Fwd {
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let q = queued.clone();
        let task = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                let (n, end) = (item.as_ref().map_or(0, Vec::len), item.is_none());
                if out.send(item).await.is_err() {
                    return;
                }
                q.fetch_sub(n, Ordering::SeqCst);
                if end {
                    return;
                }
            }
        });
        Fwd { tx, queued, total: 0, task: task.abort_handle() }
    }
}

/// One connection to a worker daemon; dead for good once any of its tasks ends.
pub struct Conn {
    /// The protocol version the hello agreed (ADR 0017): a message that changes within the
    /// supported range branches on it.
    #[allow(dead_code)] // one version is supported today
    pub version: u32,
    tx: mpsc::Sender<Msg>,
    /// Op id → its followers: a call, and a cancel waiting for the op to end.
    pub(super) subs: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<Msg>>>>,
    starts: Mutex<HashMap<String, oneshot::Sender<Msg>>>,
    /// Status ask id → its waiting caller (`ask_status`).
    pub(super) asks: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    /// Tunnel id → the local end's input (`None` closes it).
    pub(crate) tunnels: Mutex<HashMap<String, mpsc::Sender<Option<Vec<u8>>>>>,
    fwds: Mutex<HashMap<String, Fwd>>,
    pub(super) follows: Semaphore,
    dead: AtomicBool,
    heard_ms: AtomicU64,
    /// A paired transport's clock: the ms (unix) of the last message that decrypted, which
    /// also counts the connector's pings and bytes of a line still arriving (spec §6.2).
    alive: Option<Arc<AtomicU64>>,
    /// A paired transport: write and blob deadlines scale with size, and the silence limit
    /// is `PAIRED_SILENCE_LIMIT` (spec §6.2).
    scaled: bool,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    child: Mutex<Option<tokio::process::Child>>,
    /// The transport's pid file and the pid in it.
    pid_file: Option<(PathBuf, String)>,
    /// Answers the worker's `McpCall`s; `None` only logs them.
    relay: Option<Arc<mcp_relay::Relay>>,
}

impl Conn {
    pub(super) fn spawn(r: BufReader<BoxRead>, w: BoxWrite, version: u32, child: Option<tokio::process::Child>, pid_file: Option<(PathBuf, String)>,
        alive: Option<Arc<AtomicU64>>, relay: Option<Arc<mcp_relay::Relay>>) -> Arc<Conn> {
        let (tx, rx) = mpsc::channel(crate::worker::daemon::OUT_CAP);
        let conn = Arc::new(Conn {
            version, tx, subs: Mutex::new(HashMap::new()), starts: Mutex::new(HashMap::new()), asks: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()),
            fwds: Mutex::new(HashMap::new()), follows: Semaphore::new(FOLLOWS),
            dead: AtomicBool::new(false), heard_ms: AtomicU64::new(now_ms()), scaled: alive.is_some(), alive, tasks: Mutex::new(vec![]), child: Mutex::new(child),
            pid_file, relay,
        });
        let (c1, c2, c3) = (conn.clone(), conn.clone(), conn.clone());
        let reader = tokio::spawn(async move {
            c1.read(r).await;
            c1.kill();
        });
        let writer = tokio::spawn(async move {
            c2.write(w, rx).await;
            c2.kill();
        });
        // Apart from the writer: a write blocked on a hung peer can't hide the silence.
        let limit = if conn.scaled { PAIRED_SILENCE_LIMIT } else { SILENCE_LIMIT };
        let watchdog = tokio::spawn(async move {
            loop {
                tokio::time::sleep(PING_EVERY).await;
                let silent = now_ms().saturating_sub(c3.last_heard());
                if silent > limit.as_millis() as u64 {
                    eprintln!("worker connection: silent for {:.1} s, reconnecting", silent as f32 / 1000.0);
                    c3.kill();
                    return;
                }
            }
        });
        conn.tasks.lock().unwrap().extend([reader.abort_handle(), writer.abort_handle(), watchdog.abort_handle()]);
        conn
    }

    /// The line clock and (paired) the decrypted-message clock, in ms (unix).
    #[cfg(test)]
    pub(crate) fn clocks(&self) -> (u64, Option<u64>) {
        (self.heard_ms.load(Ordering::SeqCst), self.alive.as_ref().map(|a| a.load(Ordering::SeqCst)))
    }

    /// When the worker was last heard from: a whole line, or (paired) any message that decrypted.
    fn last_heard(&self) -> u64 {
        let line = self.heard_ms.load(Ordering::SeqCst);
        self.alive.as_ref().map_or(line, |a| line.max(a.load(Ordering::SeqCst)))
    }

    /// Every line is capped at `LINE_MAX`: an over-long one ends this connection (only).
    async fn read(self: &Arc<Self>, mut r: BufReader<BoxRead>) {
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await {
                Ok(Line::Text(line)) => {
                    self.heard_ms.store(now_ms(), Ordering::SeqCst);
                    match proto::decode(&line) {
                        Ok(m) => self.route(m),
                        Err(e) => eprintln!("worker connection: {e:#}"),
                    }
                }
                Ok(Line::TooLong) => {
                    eprintln!("worker connection: a line longer than {LINE_MAX} bytes; reconnecting");
                    return;
                }
                Ok(Line::Eof) | Err(_) => return,
            }
        }
    }

    async fn write(&self, mut w: BoxWrite, mut rx: mpsc::Receiver<Msg>) {
        use tokio::io::AsyncWriteExt;
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await; // the first tick fires at once
        let mut n = 0u64;
        loop {
            let m = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => return,
                },
                _ = ping.tick() => {
                    n += 1;
                    Msg::Ping(n)
                }
            };
            let mut line = proto::encode(&m);
            line.push('\n');
            let deadline = write_deadline(line.len(), self.scaled);
            let write = async {
                w.write_all(line.as_bytes()).await?;
                w.flush().await
            };
            match tokio::time::timeout(deadline, write).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(_) => {
                    eprintln!("worker connection: a write stalled for {} s, reconnecting", deadline.as_secs_f32());
                    return;
                }
            }
        }
    }

    /// Never waits: a slow consumer must not stall the other ops on this connection.
    fn route(self: &Arc<Self>, m: Msg) {
        match m {
            Msg::Started { ref id, .. } => {
                let waiting = self.starts.lock().unwrap().remove(id);
                if let Some(tx) = waiting {
                    let _ = tx.send(m);
                }
            }
            Msg::Event { ref id, .. } | Msg::Result { ref id, .. } => {
                if let Some(subs) = self.subs.lock().unwrap().get_mut(id) {
                    subs.retain(|tx| tx.send(m.clone()).is_ok());
                }
            }
            Msg::Chunk { id, b64, eof, .. } => self.tunnel_chunk(id, &b64, eof),
            Msg::Capacity(v) => {
                let waiting = v.get("id").and_then(Value::as_u64).and_then(|id| self.asks.lock().unwrap().remove(&id));
                if let Some(tx) = waiting {
                    let _ = tx.send(v);
                }
            }
            Msg::McpCall(call) => match &self.relay {
                Some(r) => r.spawn(self.clone(), call),
                None => eprintln!("worker connection: an MCP call (request {}) on a connection without a relay", call.req),
            },
            Msg::Error(e) => {
                eprintln!("worker: {e}");
                // The daemon's answer to a cancel names its op: whoever confirms that cancel hears it.
                if let Some((op, _)) = e.strip_prefix("cancel ").and_then(|r| r.split_once(": ")) {
                    if let Some(subs) = self.subs.lock().unwrap().get_mut(op) {
                        subs.retain(|tx| tx.send(Msg::Error(e.clone())).is_ok());
                    }
                }
            }
            _ => {}
        }
    }

    fn tunnel_chunk(&self, id: String, b64: &str, eof: bool) {
        let mut fwds = self.fwds.lock().unwrap();
        if !fwds.contains_key(&id) {
            let Some(out) = self.tunnels.lock().unwrap().get(&id).cloned() else { return };
            fwds.insert(id.clone(), Fwd::spawn(out));
        }
        let f = fwds.get_mut(&id).expect("inserted above");
        if eof {
            let _ = f.tx.send(None); // the forwarder delivers what is queued, then the close
            fwds.remove(&id);
            self.tunnels.lock().unwrap().remove(&id);
            return;
        }
        let bytes = match proto::unb64(b64) {
            Ok(b) => b,
            Err(e) => return self.fail_tunnel(&mut fwds, &id, &format!("{e:#}")),
        };
        let (bytes_max, total_max) = tunnel_caps();
        if f.queued.load(Ordering::SeqCst) + bytes.len() > bytes_max {
            return self.fail_tunnel(&mut fwds, &id, &format!("its local end is over {} MiB behind", bytes_max >> 20));
        }
        f.total += bytes.len() as u64;
        if f.total > total_max {
            return self.fail_tunnel(&mut fwds, &id, &format!("the worker sent over {} MiB through it", total_max >> 20));
        }
        f.queued.fetch_add(bytes.len(), Ordering::SeqCst);
        let _ = f.tx.send(Some(bytes));
    }

    /// Ends one tunnel: its local end sees the channel close without an eof, the worker a cancel.
    fn fail_tunnel(&self, fwds: &mut HashMap<String, Fwd>, id: &str, why: &str) {
        eprintln!("worker tunnel {id}: {why}");
        if let Some(f) = fwds.remove(id) {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().remove(id);
        let _ = self.tx.try_send(Msg::Cancel { id: id.into() });
    }

    /// Forgets tunnel `id`: its local end's input closes, and chunks still queued for it go.
    pub(crate) fn close_tunnel(&self, id: &str) {
        if let Some(f) = self.fwds.lock().unwrap().remove(id) {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().remove(id);
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub(crate) async fn send(&self, m: Msg) -> bool {
        !self.is_dead() && self.tx.send(m).await.is_ok()
    }

    pub(crate) fn sender(&self) -> mpsc::Sender<Msg> {
        self.tx.clone()
    }

    pub(crate) fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            let _ = c.start_kill();
            if let Some((path, pid)) = &self.pid_file {
                // Only ours: a newer connection may have written its own already.
                if std::fs::read_to_string(path).is_ok_and(|p| &p == pid) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        self.follows.close();
        self.subs.lock().unwrap().clear();
        self.starts.lock().unwrap().clear();
        self.asks.lock().unwrap().clear();
        for (_, f) in self.fwds.lock().unwrap().drain() {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().clear();
    }

    pub(crate) fn subscribe(&self, id: &str) -> mpsc::UnboundedReceiver<Msg> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subs.lock().unwrap().entry(id.into()).or_default().push(tx);
        rx
    }

    /// Forgets `id`'s subscriptions whose receiver is gone (drop it first).
    pub(crate) fn unsubscribe(&self, id: &str) {
        let mut subs = self.subs.lock().unwrap();
        if let Some(v) = subs.get_mut(id) {
            v.retain(|tx| !tx.is_closed());
            if v.is_empty() {
                subs.remove(id);
            }
        }
    }

    /// Asks the worker's status (`Msg::Status`, ask `id`) and waits for its `capacity`. A
    /// worker that predates `status` never answers: the caller bounds the wait.
    pub(super) async fn ask_status(&self, id: u64) -> Result<crate::worker::status::Capacity> {
        let (tx, rx) = oneshot::channel();
        self.asks.lock().unwrap().insert(id, tx);
        let args = crate::worker::status::StatusArgs { id, ..Default::default() };
        if !self.send(Msg::Status(serde_json::to_value(args)?)).await {
            self.asks.lock().unwrap().remove(&id);
            bail!("the connection closed");
        }
        let v = rx.await.map_err(|_| anyhow::anyhow!("the connection closed"))?;
        let c: crate::worker::status::Capacity = serde_json::from_value(v).context("a status reply it can't read")?;
        if c.error.contains("already in progress") || c.error.contains("ask again") {
            return Err(StatusRefused(c.error).into());
        }
        ensure!(c.error.is_empty(), "{}", c.error);
        Ok(c)
    }

    /// Sends `start` and waits for its `started`; `None` once the connection is gone.
    pub(crate) async fn start_op(&self, id: &str, op: &str, args: &Value) -> Option<Msg> {
        let (tx, rx) = oneshot::channel();
        self.starts.lock().unwrap().insert(id.into(), tx);
        if !self.send(Msg::Start { id: id.into(), op: op.into(), args: args.clone() }).await {
            return None;
        }
        rx.await.ok()
    }

    /// Runs `op` on this connection only, to its verdict: `None` when the connection died
    /// first, `Some(Err(e))` when the worker's verdict is `e`. The one start, follow
    /// (from `from_seq`), event and result loop: `RemoteExecutor::call_on` and the blob
    /// helpers all run it. `on_event` sees each event with its seq. A `"follow refused"` is
    /// this side's failure (the op runs on), so it is an `Err` here, never the op's verdict;
    /// so is the daemon's refusal (`updating:`, `repair:`, `forbidden:`: spec §6.5) of
    /// worker `who`'s op (`start_refused`, `result_forbidden`).
    #[allow(clippy::type_complexity)]
    pub(crate) async fn op_once(self: &Arc<Self>, who: &str, id: &str, op: &str, args: &Value, from_seq: u64,
        on_event: &mut (dyn FnMut(&Arc<Conn>, u64, &Value) -> Result<()> + Send)) -> Result<Option<Result<Value, String>>> {
        let Ok(_follow) = self.follows.acquire().await else { return Ok(None) };
        let mut sub = Subscription { conn: self, id, rx: self.subscribe(id) };
        let rx = &mut sub.rx;
        async {
            let Some(started) = self.start_op(id, op, args).await else { return Ok(None) };
            if let Msg::Started { status, .. } = &started {
                if let Some(refused) = start_refused(who, id, status) {
                    return Err(refused);
                }
                if let Some(e) = status.strip_prefix("error: ") {
                    return Ok(Some(Err(format!("{op}: {e}"))));
                }
            }
            if !self.send(Msg::Follow { id: id.into(), from_seq }).await {
                return Ok(None);
            }
            while let Some(m) = rx.recv().await {
                match m {
                    Msg::Event { seq, data, .. } => on_event(self, seq, &data)?,
                    Msg::Result { ok, err, .. } => {
                        return match err {
                            // Not about the op, which runs on: this side's failure.
                            Some(e) if e.starts_with("follow refused") => bail!("worker {who}: {e}"),
                            Some(e) => match result_forbidden(who, &e) {
                                Some(refused) => Err(refused),
                                None => Ok(Some(Err(e))),
                            },
                            None => Ok(Some(Ok(ok.unwrap_or(Value::Null)))),
                        };
                    }
                    _ => {}
                }
            }
            Ok(None)
        }.await
    }

    /// Uploads `data` as a new blob on worker `who`'s connection (`blob_put`). `None`: the
    /// connection died first. `Err`: the worker refused it (size, digest, slots; or the
    /// daemon's refusal, typed, with no op to cancel), or its tunnel failed (`Transient`). The
    /// upload's chunks come from its session only, so a dead connection leaves the worker
    /// nothing to finish.
    pub(crate) async fn upload_blob(self: &Arc<Self>, who: &str, data: Arc<Vec<u8>>) -> Result<Option<proto::BlobRef>> {
        ensure!(data.len() as u64 <= proto::BLOB_MAX, "{} bytes is over the 256 MiB blob limit", data.len());
        let r = proto::BlobRef::of(&runner::random_key()?, &data);
        let op = runner::random_key()?;
        let mut cancel = CancelOnDrop { conn: self.clone(), op: op.clone(), armed: true };
        // The attempt's chunk sender: it stops with the attempt, however that ends.
        let mut sender = AbortOnDrop(None);
        let res = self.op_once(who, &op, "blob_put", &serde_json::to_value(&r)?, 0, &mut |conn, _, ev| {
            if let Some(e) = ev.get("tunnel_error") {
                return Err(Transient(format!("the blob tunnel failed: {}", e["error"].as_str().unwrap_or_default())).into());
            }
            if ev["blob"] == "send" {
                ensure!(sender.0.is_none(), "the worker asked for the blob twice");
                let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                sender.0 = Some(tokio::spawn(async move {
                    let mut seq = 0;
                    for piece in data.chunks(FILES_CHUNK) {
                        if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                            return;
                        }
                        seq += 1;
                    }
                    let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                }).abort_handle());
            }
            Ok(())
        }).await;
        drop(sender);
        // The daemon's refusal: no op was created (or it is another laptop's), nothing to cancel.
        if res.as_ref().is_err_and(refused) {
            cancel.armed = false;
        }
        match res? {
            Some(Ok(_)) => {
                cancel.armed = false;
                Ok(Some(r))
            }
            Some(Err(e)) => {
                cancel.armed = false;
                Err(anyhow::anyhow!(e))
            }
            None => Ok(None),
        }
    }

    /// A blob through a tunnel named by a new op (`blob_get` with `args`) on worker `who`'s
    /// connection, size and digest checked. `None`: the connection died first. An incomplete
    /// or changed blob is `Transient`; the daemon's refusal is its typed error.
    pub(crate) async fn download_blob(self: &Arc<Self>, who: &str, args: Value, r: &proto::BlobRef) -> Result<Option<Vec<u8>>> {
        r.check()?;
        let id = runner::random_key()?;
        let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
        self.tunnels.lock().unwrap().insert(id.clone(), tx);
        // A caller that gives up (an MCP call's deadline) leaves neither the tunnel nor the op.
        let _tunnel = CloseTunnel { conn: self, id: &id };
        let mut cancel = CancelOnDrop { conn: self.clone(), op: id.clone(), armed: true };
        let size = r.size;
        let collect = async move {
            let mut out = Vec::new();
            while let Some(Some(b)) = rx.recv().await {
                ensure!((out.len() + b.len()) as u64 <= size, "more bytes than the blob's {size}");
                out.extend_from_slice(&b);
            }
            Ok::<_, anyhow::Error>(out)
        };
        let mut no_events = |_: &Arc<Conn>, _: u64, _: &Value| Ok(());
        let run = async {
            let v = self.op_once(who, &id, "blob_get", &args, 0, &mut no_events).await;
            // No bytes will come (a refusal, a failure): `collect` ends now, not at its deadline.
            if !matches!(v, Ok(Some(Ok(_)))) {
                self.close_tunnel(&id);
            }
            v
        };
        let (bytes, verdict) = tokio::join!(tokio::time::timeout(blob_deadline(r.size, self.scaled), collect), run);
        if verdict.as_ref().is_err_and(refused) {
            cancel.armed = false;
        }
        let verdict = verdict?;
        cancel.armed = false;
        match (verdict, bytes) {
            (Some(Ok(_)), Ok(Ok(b))) if b.len() as u64 == r.size && proto::sha256_hex(&b) == r.sha256 => Ok(Some(b)),
            (Some(Err(e)), _) => Err(anyhow::anyhow!(e)),
            (None, _) => Ok(None),
            _ => Err(Transient(format!("blob {} arrived incomplete or changed", r.id)).into()),
        }
    }
}

/// `op_once`'s subscription to its op's messages, dropped however `op_once` ends.
struct Subscription<'a> {
    conn: &'a Conn,
    id: &'a str,
    rx: mpsc::UnboundedReceiver<Msg>,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        self.rx.close();
        self.conn.unsubscribe(self.id);
    }
}

/// `download_blob`'s tunnel, closed however it ends.
struct CloseTunnel<'a> {
    conn: &'a Conn,
    id: &'a str,
}

impl Drop for CloseTunnel<'_> {
    fn drop(&mut self) {
        self.conn.close_tunnel(self.id);
    }
}

/// Cancels a one-connection op (`upload_blob`, `download_blob`) whose caller went away; best
/// effort, since the op dies with its connection anyway.
struct CancelOnDrop {
    conn: Arc<Conn>,
    op: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.conn.tx.try_send(Msg::Cancel { id: self.op.clone() });
        }
    }
}
