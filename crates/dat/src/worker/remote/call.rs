use super::*;

impl RemoteExecutor {
    pub(super) fn seq_file(&self, id: &str) -> PathBuf {
        self.root.join("data/workers/ops").join(format!("{id}.seq"))
    }

    pub(super) fn load_state(&self, id: &str) -> Result<OpState> {
        let p = self.seq_file(id);
        match std::fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).with_context(|| p.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OpState::default()),
            Err(e) => Err(anyhow::Error::new(e).context(p.display().to_string())),
        }
    }

    pub(super) fn save_state(&self, id: &str, st: &OpState) -> Result<()> {
        let p = self.seq_file(id);
        std::fs::create_dir_all(p.parent().unwrap_or(&self.root))?;
        crate::worker::ops::write_atomic(&p, &serde_json::to_string(st)?).with_context(|| p.display().to_string())
    }

    fn clear_seq(&self, id: &str) {
        if let Err(e) = self.remove_seq(id) {
            eprintln!("worker {}: {e:#}", self.name);
        }
    }

    pub(super) fn remove_seq(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.seq_file(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::new(e).context(self.seq_file(id).display().to_string())),
            _ => Ok(()),
        }
    }

    fn verdict(&self, v: Verdict) -> Result<Value> {
        match v {
            Verdict::Ok(v) => Ok(v),
            Verdict::Err(e) => Err(remote_error(&self.name, &e)),
        }
    }

    /// One attempt on `conn`: the worker's verdict, `Ok(None)` when the connection died
    /// first, the daemon's refusal (`updating:`, `forbidden:`: never a verdict, spec §6.5), or
    /// an error of this side's own (the op still runs then).
    #[allow(clippy::too_many_arguments)]
    async fn call_on(&self, conn: &Arc<Conn>, id: &str, op: &str, args: &Value, gate: &mut SeqGate, mut state: Option<&mut OpState>,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<Option<u64>> + Send)) -> Result<Option<Verdict>> {
        let from_seq = gate.next;
        let verdict = conn.op_once(&self.name, id, op, args, from_seq, &mut |conn, seq, data| {
            if gate.accept(seq)? {
                let offset = on_event(conn, data)?;
                if let Some(st) = state.as_deref_mut() {
                    st.next = gate.next;
                    if offset.is_some() {
                        st.offset = offset;
                    }
                    self.save_state(id, st)?;
                }
            }
            Ok(())
        }).await?;
        Ok(verdict.map(|v| match v {
            Ok(v) => Verdict::Ok(v),
            Err(e) => Verdict::Err(e),
        }))
    }

    /// `call`, with `keep` storing the result until `ack` (agent jobs, which are resumed).
    async fn call_inner(&self, id: &str, op: &str, args: &Value, keep: bool,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<Option<u64>> + Send)) -> Result<Value> {
        let mut state = self.load_state(id)?;
        if let Some(v) = state.result.take() {
            return self.inline(self.verdict(v)?).await;
        }
        let mut gate = SeqGate::new(state.next);
        let mut guard = CancelGuard { exec: self, id, armed: true };
        loop {
            let conn = match self.conn().await {
                Ok(c) => c,
                Err(e) => {
                    // Lost or mismatched, not a verdict: the op may still run, so keep its seq.
                    guard.armed = false;
                    return Err(e);
                }
            };
            // An error here is this side's: the guard cancels the op on the worker. A refusal
            // is returned as it is, on the same connection: no cancel, no kill, no retry.
            let r = self.call_on(&conn, id, op, args, &mut gate, Some(&mut state), on_event).await;
            if r.as_ref().is_err_and(refused) {
                guard.armed = false;
            }
            match r? {
                Some(v) => {
                    guard.armed = false;
                    if keep {
                        state.result = Some(v.clone());
                        self.save_state(id, &state)?;
                        // A confirmed finish or failure ends the op's MCP grant now (run host spec
                        // §6.2), not at the `ack`: the stored result covers a crash before then.
                        self.relay.revoke(id);
                    } else {
                        self.clear_seq(id);
                    }
                    return self.inline(self.verdict(v)?).await;
                }
                None => {
                    conn.kill();
                    tokio::time::sleep(self.timing.base).await; // then resume on a new connection
                }
            }
        }
    }

    /// Starts op `op` as `id` (a no-op if the worker knows it) and follows it to its result,
    /// across reconnects. `on_event` sees each event once, in seq order (spec §4.3).
    pub async fn call(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        self.call_inner(id, op, args, false, &mut |c, v| on_event(c, v).map(|()| None)).await
    }

    /// `dat worker check`'s MCP row (run host spec §6.2): a probe on the worker, through its
    /// forwarder, this connection and the relay, to this laptop's gateway, under grant `m`.
    pub async fn mcp_probe(&self, server: &str, m: &crate::runner::McpJob) -> Result<usize> {
        let grant = m.grant.as_deref().context("a probe needs a worker grant")?;
        let op = runner::random_key()?;
        self.relay.register(&op, grant)?;
        let args = json!({"mcp": crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() },
            "server": server});
        // Never resumed: a dropped probe cancels its worker op.
        let res = self.call_once(&op, "mcp_probe", &args, |_, _| Ok(())).await;
        self.relay.revoke(&op);
        Ok(res?["tools"].as_u64().unwrap_or(0) as usize)
    }

    /// Like `call`, on one connection only: ops whose tunnels die with their connection are
    /// never resumed. A dropped connection or caller cancels the op.
    pub async fn call_once(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let mut guard = CancelGuard { exec: self, id, armed: true };
        let conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                guard.armed = false;
                return Err(e);
            }
        };
        let mut gate = SeqGate::new(0);
        let r = self.call_on(&conn, id, op, args, &mut gate, None, &mut |c, v| on_event(c, v).map(|()| None)).await;
        if r.as_ref().is_err_and(refused) {
            guard.armed = false;
        }
        match r? {
            Some(v) => {
                guard.armed = false;
                self.inline(self.verdict(v)?).await
            }
            None => {
                conn.kill();
                Err(Transient(format!("worker {}: the connection dropped during {op}", self.name)).into())
            }
        }
    }

    /// `v`, or the value a `{"$blob": …}` result stands for, fetched and checked.
    async fn inline(&self, v: Value) -> Result<Value> {
        match proto::as_blob_result(&v) {
            None => Ok(v),
            Some(r) => Ok(serde_json::from_slice(&self.get_blob(&r).await?)?),
        }
    }

    /// Uploads `data` as a new blob (three attempts, each a new blob id); its ref.
    pub async fn put_blob(&self, data: Arc<Vec<u8>>) -> Result<proto::BlobRef> {
        ensure!(data.len() as u64 <= proto::BLOB_MAX, "worker {}: {} bytes is over the 256 MiB blob limit", self.name, data.len());
        let mut last = None;
        for _ in 0..3 {
            let conn = self.conn().await?;
            match conn.upload_blob(&self.name, data.clone()).await {
                Ok(Some(r)) => return Ok(r),
                Ok(None) => {
                    conn.kill();
                    last = Some(anyhow::anyhow!("worker {}: the connection dropped during blob_put", self.name));
                }
                Err(e) if e.downcast_ref::<Transient>().is_some() => last = Some(anyhow::anyhow!("worker {}: {e:#}", self.name)),
                // The daemon's refusal (`updating:`, `repair:`, `forbidden:`), as it is: the caller retags it.
                Err(e) if refused(&e) => return Err(e),
                // A refusal (size, digest, slots): another attempt can't help.
                Err(e) => return Err(remote_error(&self.name, &format!("{e:#}"))),
            }
            eprintln!("worker {}: uploading a blob failed, retrying: {:#}", self.name, last.as_ref().expect("set above"));
        }
        Err(last.expect("three attempts").context(format!("worker {}: uploading a blob failed three times", self.name)))
    }

    /// A stored result blob, through a tunnel named by a new op; size and digest checked.
    pub async fn get_blob(&self, r: &proto::BlobRef) -> Result<Vec<u8>> {
        r.check()?;
        let mut last = None;
        for _ in 0..3 {
            let conn = self.conn().await?;
            match conn.download_blob(&self.name, json!({"op": r.id}), r).await {
                Ok(Some(b)) => return Ok(b),
                Ok(None) => {
                    conn.kill();
                    last = Some(anyhow::anyhow!("worker {}: the connection dropped during blob_get", self.name));
                }
                Err(e) if e.downcast_ref::<Transient>().is_some() => last = Some(anyhow::anyhow!("worker {}: {e:#}", self.name)),
                // The daemon's refusal (a drain's `updating:`): a wait naming this `blob_get`, as it is.
                Err(e) if refused(&e) => return Err(e),
                Err(e) => return Err(remote_error(&self.name, &format!("{e:#}"))),
            }
        }
        Err(last.expect("three attempts"))
    }

    pub(super) async fn simple<T: DeserializeOwned>(&self, op: &str, args: Value) -> Result<T> {
        let id = runner::random_key()?;
        let v = self.call(&id, op, &args, |_, _| Ok(())).await?;
        serde_json::from_value(v).with_context(|| format!("worker {}: {op} reply", self.name))
    }

    /// Follows agent op `op` (new or known) into job `job`'s transcript on this machine. Its
    /// result stays in the op's seq file until `ack`: a restart before the caller stored it
    /// gets it again without asking the worker. Its box shell's events go to `sink`.
    /// `big_input`, a new job's input over `BLOB_INLINE_MAX`, goes up as `input_blob` only once
    /// a job slot is held: a job queued here never leaves an unclaimed blob for the worker's
    /// hourly sweep (spec §4).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn follow_job(&self, op: &str, job: &str, mut args: Value, big_input: Option<Vec<u8>>, on_line: LineSink<'_>,
        sink: &crate::stack::Sink, unstarted: Option<&UnstartedMcp<'_>>) -> Result<Outcome> {
        let mut state = self.load_state(op)?;
        if let Some(v) = state.result.take() {
            // A restart came between storing this verdict and revoking: its grant goes now.
            self.relay.revoke(op);
            return Ok(serde_json::from_value(self.inline(self.verdict(v)?).await?)?);
        }
        let _slot = self.jobs.acquire().await?;
        if let Some(input) = big_input {
            // The job starts only with a complete, checked input. A retry before launch uploads
            // again (a new op); a resume after launch never does (the op is known).
            // A drain's refusal here names `op`, which was never created either (spec §6.5).
            args["input_blob"] = serde_json::to_value(self.put_blob(Arc::new(input)).await.map_err(|e| retag(e, op))?)?;
        }
        let dir = self.root.join("data/jobs").join(job);
        std::fs::create_dir_all(&dir)?;
        let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stream.jsonl"))?;
        let len = transcript.metadata()?.len();
        match state.offset {
            Some(off) if len > off => transcript.set_len(off)?, // a line written but never recorded
            Some(_) => {}
            None => {
                state.offset = Some(len);
                self.save_state(op, &state)?;
            }
        }
        // From here `call_inner`'s `CancelGuard` (and so `cancel_or_defer`) owns the op's end.
        if let Some(u) = unstarted {
            u.disarm();
        }
        let out = self.call_inner(op, "agent_job", &args, true, &mut |_, data| {
            use std::io::Write;
            if data.get("mcp").is_some_and(|v| v == "started") {
                self.relay.started(op);
                return Ok(None);
            }
            if let Some(lost) = data.get("refs_missing").and_then(Value::as_array) {
                // The worker lost these `/refs` copies: the next sync sends them again.
                let mut sent = self.refs_sent.lock().unwrap();
                for name in lost.iter().filter_map(Value::as_str) {
                    sent.remove(name);
                }
                return Ok(None);
            }
            if data.get("box").is_some() {
                forward_box(sink, data);
                return Ok(None);
            }
            let line = one_line(data["line"].as_str().unwrap_or_default());
            writeln!(transcript, "{line}")?;
            transcript.sync_data()?;
            on_line(&line, &parse_line(&line));
            Ok(Some(transcript.metadata()?.len()))
        }).await?;
        Ok(serde_json::from_value(out)?)
    }

    /// An outcome or an error after which the run forgets agent op `op` (`forgets`: a settled
    /// error, or the daemon's refusal of `op`'s own start, so no op was created) ends its MCP
    /// grant first (run host spec §6.2): after that, no recorded op would lead a restarted
    /// serve to it. A lost worker's error, or a wait on another op, keeps it: the op runs on.
    pub(super) fn revoke_if_settled(&self, op: &str, out: &Result<Outcome>) {
        if out.as_ref().err().is_none_or(|e| crate::worker::forgets(Some(op), e)) {
            self.relay.revoke(op);
        }
    }
}
