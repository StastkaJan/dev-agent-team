use super::*;

/// `fut`, with a panic in it as `Err(())`: a panicking op still finishes (failed), so its
/// followers hear, instead of waiting for the hourly cleanup. The panic hook already printed it.
struct CatchPanic<F>(std::pin::Pin<Box<F>>);

impl<F: std::future::Future> std::future::Future for CatchPanic<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
        let fut = self.get_mut().0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(p) => p.map(Ok),
            Err(_) => std::task::Poll::Ready(Err(())),
        }
    }
}

impl Daemon {
    pub(super) async fn handle(self: &Arc<Self>, me: &Session, msg: Msg) {
        match msg {
            Msg::Start { id, op, args } => {
                let reply = self.start(me, id, op, args);
                me.send(reply).await;
            }
            // Its owner is checked in `follow_inner`, once the op exists (M4).
            Msg::Follow { id, from_seq } => {
                // A laptop that reconnected follows its op again: its MCP calls go here now.
                // Only its owner's session (spec §5.3): `rebind` also matches the principal.
                if !matches!(self.may_touch(&id, me), Ok(Some(false))) {
                    self.mcp.rebind(&id, me);
                }
                match me.follows.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let (this, tx, client, paired) = (self.clone(), me.tx.clone(), me.client.clone(), me.paired);
                        tokio::spawn(async move {
                            this.follow(id, from_seq, tx, &client, paired).await;
                            drop(permit);
                        });
                    }
                    // Tagged with the id, so the caller waiting on it hears; the op itself runs on.
                    Err(_) => {
                        let err = format!("follow refused: this connection already runs {MAX_FOLLOWS} follows");
                        me.send(Msg::Result { id, ok: None, err: Some(err) }).await
                    }
                }
            }
            Msg::McpReply(r) => {
                // A late reply's blob would sit until the hourly sweep: delete it now (owner = this laptop).
                if let Some(b) = self.mcp.reply(me.id, r) {
                    let (root, client) = (self.root.clone(), me.client.clone());
                    tokio::task::spawn_blocking(move || {
                        let _ = crate::worker::blobs::take(&root, &b, &client);
                    });
                }
            }
            Msg::Cancel { id } if matches!(self.may_touch(&id, me), Ok(Some(false))) => {
                me.send(Msg::Error(format!("cancel {id}: {} op {id} belongs to another laptop", proto::FORBIDDEN))).await
            }
            Msg::Cancel { id } => {
                if let Err(e) = self.cancel(&id) {
                    me.send(Msg::Error(format!("cancel {id}: {e:#}"))).await;
                }
            }
            Msg::Ping(n) => me.send(Msg::Pong(n)).await,
            Msg::Chunk { id, seq, b64, eof } => self.chunk_in(me, &id, seq, &b64, eof).await,
            Msg::Status(args) => self.status(me, args).await,
            other => me.send(Msg::Error(format!("unexpected message {other:?}"))).await,
        }
    }

    /// Starts `op` unless `id` is known; either way answers with the op's state.
    fn start(self: &Arc<Self>, me: &Session, id: String, op: String, args: Value) -> Msg {
        if let Some(known) = self.dedupe(&id, me) {
            return known;
        }
        // Held until the op is in `live`, so neither an `if_idle` grant nor `cancel_principal`'s
        // snapshot falls between this check and the insert.
        let gate = self.drain.lock().unwrap();
        // `cancel_principal` ends a revoked principal's sessions before it takes the gate: a
        // start already read off one of them creates nothing.
        if !self.sessions.lock().unwrap().contains_key(&me.id) {
            return Msg::Started { id, status: "error: the session ended".into(), seq: 0 };
        }
        if let Some((_, to)) = &gate.held {
            return Msg::Started { id, status: format!("error: {}", proto::updating_text(to, self.live.lock().unwrap().len())), seq: 0 };
        }
        // The on-disk gate (decision 1), under the same drain guard: an apply in progress, a rollback away from
        // this release, or a repair of it refuses every new op. The small blocking read under the drain mutex is
        // deliberate: it keeps the check and the op's creation atomic against a drain or `cancel_principal`.
        if let Some(p) = &self.update_state {
            if let Some(text) = crate::worker::daemon::gate(p, &self.root, self.dat_release.as_deref(), self.live.lock().unwrap().len()) {
                return Msg::Started { id, status: format!("error: {text}"), seq: 0 };
            }
        }
        // Recorded for a restarted daemon's cleanup, so only names it may use; `run_op` refuses
        // the job when they aren't valid.
        let mut args = args;
        let (job, proxy_key) = match op.as_str() {
            "agent_job" => {
                // The proxy key names an allowlist file of this worker: the daemon picks it, so
                // no laptop can name (or overwrite) another job's.
                let key = match crate::runner::random_key() {
                    Ok(k) => k,
                    Err(e) => return Msg::Started { id, status: format!("error: proxy key: {e:#}"), seq: 0 },
                };
                if let Some(o) = args.as_object_mut() {
                    o.insert("proxy_key".into(), json!(key));
                }
                // Only a job id this laptop owns goes into the meta a restart cleans up after;
                // `run_op` fails the op otherwise.
                let job = args["id"].as_str().filter(|j| crate::worker::ops::valid_id(j) && self.claim_job(j, &me.client).is_ok());
                (job.map(String::from), Some(key))
            }
            _ => (None, None),
        };
        let session = job.as_deref().filter(|_| self.tmux.is_some()).and_then(dat_remote::server::term::job_session);
        let meta = Meta { op: op.clone(), created: crate::db::now(), job, proxy_key, owner: me.paired.then(|| me.client.clone()), session };
        match self.ops.create(&id, &meta) {
            Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
            // A racing create of the same id: whose it is decides the answer, as above.
            Ok(false) => return self.dedupe(&id, me).unwrap_or_else(|| self.started(&id)),
            Ok(true) => {}
        }
        let (notify, _) = watch::channel(0u64);
        // An MCP job's laptop connection is tracked from here, before anything it awaits: a
        // reconnect's Follow during the wait is what its route starts with (spec §6.2).
        let follower = (op == "agent_job" && !args["worker_mcp"].is_null()).then(|| self.mcp.follow(&id, me));
        let mut live = self.live.lock().unwrap();
        let (this, owner, task_id) = (self.clone(), me.clone(), id.clone());
        let task = tokio::spawn(async move {
            let _follower = follower;
            let run = this.clone().run_op(task_id.clone(), op, args, owner);
            this.op_task(task_id, run).await;
        });
        live.insert(id.clone(), Live { notify, task: task.abort_handle() });
        self.running.send_replace(live.len());
        drop(live);
        drop(gate);
        self.started(&id)
    }

    /// Runs op `id` to its verdict: stored (spilled when large), its followers woken, out of `live`.
    async fn op_task(self: Arc<Self>, id: String, run: impl std::future::Future<Output = Result<Value>>) {
        let result: OpResult = match CatchPanic(Box::pin(run)).await {
            Ok(r) => r.map_err(|e| format!("{e:#}")),
            // Without the payload: it could quote anything, the job's token among it.
            Err(()) => Err("the op panicked on the worker; its daemon log says where".into()),
        };
        let result = match result {
            Ok(v) => self.spill(&id, v).await,
            e => e,
        };
        let status = if result.is_ok() { Status::Done } else { Status::Failed };
        if let Err(e) = self.ops.finish(&id, &result, status) {
            eprintln!("worker daemon: op {id}: {e:#}");
        }
        let mut live = self.live.lock().unwrap();
        if let Some(l) = live.remove(&id) {
            l.notify.send_replace(u64::MAX);
        }
        self.running.send_replace(live.len());
    }

    /// Follows on agent op `id`, whose job a previous daemon started in a tmux session (ADR 0007):
    /// its stdout past the lines the op already holds becomes the op's next events, its end the
    /// op's verdict. Follow, cancel and status treat it as any running op. What the old daemon
    /// held in memory is gone: the job's worktree turn (a gate on its worktree no longer waits).
    pub(super) fn adopt(self: &Arc<Self>, id: &str, meta: Meta) {
        let (Some(tmux), Some(docker), Some(job)) = (self.tmux.clone(), self.host_docker.clone(), meta.job.clone()) else { return };
        let seen = self.ops.reader(id).and_then(|mut r| r.read_new()).map_or(0, |ev| ev.iter().filter(|(_, d)| d.get("line").is_some()).count());
        let allow = self.root.join("data/proxy/allow").join(meta.proxy_key.as_deref().filter(|k| crate::stack::valid_key(k)).unwrap_or("-"));
        let job_dir = self.root.join("data/jobs").join(&job);
        let emit = self.emitter(id);
        let run = async move {
            let out = crate::runner::adopt(&docker, tmux, &job_dir, &job, seen, allow, |line, _| emit(json!({"line": line}))).await
                .with_context(|| crate::worker::RESTARTED)?;
            Ok(serde_json::to_value(out)?)
        };
        let mut live = self.live.lock().unwrap();
        let (notify, _) = watch::channel(0u64);
        let task = tokio::spawn(self.clone().op_task(id.to_string(), run));
        live.insert(id.to_string(), Live { notify, task: task.abort_handle() });
        self.running.send_replace(live.len());
    }

    /// A result over `BLOB_INLINE_MAX` goes to the op's `result.blob`; the op's result names it.
    /// Only a spilled result leaves the runtime (write and hash): any other result is stored as
    /// soon as its op returns, so ops waiting on its turn still see it first.
    async fn spill(&self, id: &str, v: Value) -> OpResult {
        let text = serde_json::to_string(&v).map_err(|e| e.to_string())?;
        if text.len() <= proto::BLOB_INLINE_MAX {
            return Ok(v);
        }
        if text.len() as u64 > proto::BLOB_MAX {
            return Err(format!("the result of {} bytes is over the 256 MiB limit", text.len()));
        }
        let path = self.ops.blob_path(id).map_err(|e| format!("{e:#}"))?;
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            crate::worker::ops::write_atomic(&path, &text).map_err(|e| format!("storing the result: {e:#}"))?;
            Ok(proto::blob_result(&proto::BlobRef::of(&id, text.as_bytes())))
        }).await.unwrap_or_else(|e| Err(format!("storing the result: {e}")))
    }

    /// `start` of an id that exists: its state for a session that may touch it, `forbidden:`
    /// otherwise. `None` when there is no such op yet.
    fn dedupe(&self, id: &str, me: &Session) -> Option<Msg> {
        match self.may_touch(id, me) {
            Ok(Some(true)) => Some(self.started(id)),
            Ok(Some(false)) => Some(Msg::Started { id: id.into(), status: format!("error: {} op {id} belongs to another laptop", proto::FORBIDDEN), seq: 0 }),
            Ok(None) => None,
            Err(e) => Some(Msg::Started { id: id.into(), status: format!("error: {e:#}"), seq: 0 }),
        }
    }

    /// `Ok(None)` when the op doesn't exist; `Ok(Some(false))` when `me` may not touch it.
    pub(super) fn may_touch(&self, id: &str, me: &Session) -> Result<Option<bool>> {
        if self.ops.status(id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(op_access(self.ops.meta(id)?.owner.as_deref(), &me.client, me.paired)))
    }

    fn started(&self, id: &str) -> Msg {
        let status = match self.ops.status(id) {
            Ok(Some(s)) => s.as_str().to_string(),
            Ok(None) => "error: unknown op".into(),
            Err(e) => format!("error: {e:#}"),
        };
        Msg::Started { id: id.into(), status, seq: self.ops.next_seq(id).unwrap_or(0) }
    }

    /// Stores an event of op `id` and wakes its followers.
    pub fn emit(&self, id: &str, data: Value) -> Result<()> {
        let seq = self.ops.append(id, &data)?;
        if let Some(l) = self.live.lock().unwrap().get(id) {
            l.notify.send_replace(seq + 1);
        }
        Ok(())
    }

    pub(super) fn emitter(self: &Arc<Self>, id: &str) -> impl Fn(Value) + Send + Sync + 'static {
        let (d, id) = (self.clone(), id.to_string());
        move |data| {
            if let Err(e) = d.emit(&id, data) {
                eprintln!("worker daemon: op {id}: event lost: {e:#}");
            }
        }
    }

    pub(super) fn box_sink(self: &Arc<Self>, id: &str) -> crate::stack::Sink {
        let emit = self.emitter(id);
        Arc::new(move |kind: &str, data: Value| emit(json!({"box": kind, "data": data})))
    }

    /// Stored events from `from`, then live ones, then the result, for principal `client`.
    pub(super) async fn follow(self: Arc<Self>, id: String, from: u64, out: mpsc::Sender<Msg>, client: &str, paired: bool) {
        if let Err(e) = self.follow_inner(&id, from, &out, client, paired).await {
            let _ = out.send(Msg::Result { id, ok: None, err: Some(format!("{e:#}")) }).await;
        }
    }

    async fn follow_inner(&self, id: &str, from: u64, out: &mpsc::Sender<Msg>, client: &str, paired: bool) -> Result<()> {
        let mut rx = self.live.lock().unwrap().get(id).map(|l| l.notify.subscribe());
        ensure!(self.ops.status(id)?.is_some(), "unknown op {id}");
        // Here, not before the follow is spawned: the op exists, so its owner is the one it streams.
        // An unreadable meta goes on, as the pre-check let it (the ledger's ruling).
        if let Ok(meta) = self.ops.meta(id) {
            ensure!(op_access(meta.owner.as_deref(), client, paired), "{} op {id} belongs to another laptop", proto::FORBIDDEN);
        }
        let _ = self.ops.touch(id, crate::db::now());
        let mut reader = self.ops.reader(id)?;
        loop {
            // Status first: once it is terminal, every event is already on disk.
            let status = self.ops.status(id)?;
            for (seq, data) in reader.read_new()? {
                if seq >= from && out.send(Msg::Event { id: id.into(), seq, data }).await.is_err() {
                    return Ok(());
                }
            }
            if let Some(s) = status.filter(|s| s.terminal()) {
                let (ok, err) = match self.ops.result(id)? {
                    Some(Ok(v)) => (Some(v), None),
                    Some(Err(e)) => (None, Some(e)),
                    None => (None, Some(format!("op {id} ended ({}) without a result", s.as_str()))),
                };
                let _ = self.ops.touch(id, crate::db::now());
                let _ = out.send(Msg::Result { id: id.into(), ok, err }).await;
                return Ok(());
            }
            let woke = match rx.as_mut() {
                Some(rx) => tokio::select! {
                    r = rx.changed() => r.is_ok(),
                    _ = out.closed() => return Ok(()),
                },
                None => tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => true,
                    _ = out.closed() => return Ok(()),
                },
            };
            if !woke {
                rx = None; // the op task is gone; its status settles the loop
            }
        }
    }

    /// True when the op was running here and this stopped it.
    pub(super) fn cancel(&self, id: &str) -> Result<bool> {
        self.stop(id, Status::Cancelled, "cancelled")
    }

    /// Hourly cleanup: a running op no client followed for 24 h (spec §4.3).
    pub fn abandon(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Abandoned, "abandoned: no client followed it for 24 h").map(drop)
    }

    /// `finish` keeps the first verdict under its lock, so this can't mix with the op's own.
    /// True when `id` was in `live` and this removed it.
    fn stop(&self, id: &str, status: Status, why: &str) -> Result<bool> {
        let live = {
            let mut live = self.live.lock().unwrap();
            let l = live.remove(id);
            self.running.send_replace(live.len());
            l
        };
        if let Some(l) = &live {
            l.task.abort(); // drops the executor's future: containers and processes go with it
        }
        self.ops.finish(id, &Err(why.into()), status)?;
        let was_live = live.is_some();
        if let Some(l) = live {
            l.notify.send_replace(u64::MAX);
        }
        Ok(was_live)
    }
}
