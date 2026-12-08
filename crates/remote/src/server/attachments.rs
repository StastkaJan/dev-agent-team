use super::*;

/// Run `f` on a blocking thread when there is a runtime (Attachment's Drop waits for its child).
fn off_runtime(f: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => drop(h.spawn_blocking(f)),
        Err(_) => f(),
    }
}

/// One connection's PTY attachments, keyed by session. They live and die with the connection.
#[derive(Default)]
struct Attachments(HashMap<u32, Attachment>);

impl Attachments {
    fn remove(&mut self, session: u32) -> bool {
        match self.0.remove(&session) {
            Some(a) => {
                off_runtime(move || drop(a));
                true
            }
            None => false,
        }
    }
}

impl Drop for Attachments {
    fn drop(&mut self) {
        let all = std::mem::take(&mut self.0);
        if !all.is_empty() {
            off_runtime(move || drop(all));
        }
    }
}

pub(super) fn detached(session: u32, reason: &str) -> Frame {
    json(&Msg::Event {
        event: "term-detached".into(),
        payload: json!({ "session": session, "reason": reason }),
    })
}

/// A connection's terminal state: its attachments and the one channel their output comes on.
pub(super) struct Terminals {
    terms: Option<Arc<Terms>>,
    attached: Attachments,
    /// The server-wide session counter (`Ctx::sessions`).
    next: Arc<AtomicU32>,
    tx: mpsc::UnboundedSender<TermOut>,
    out: mpsc::UnboundedReceiver<TermOut>,
    /// An item a full burst took but didn't send; it goes first.
    held: Option<TermOut>,
}

impl Terminals {
    pub(super) fn new(terms: Option<Arc<Terms>>, next: Arc<AtomicU32>) -> Terminals {
        let (tx, out) = mpsc::unbounded_channel();
        Terminals {
            terms,
            attached: Attachments::default(),
            next,
            tx,
            out,
            held: None,
        }
    }

    /// A `term_*` call: the answer to send now, or None when it was queued on `calls`.
    pub(super) async fn call(
        &mut self,
        id: u64,
        call: &str,
        args: Value,
        calls: &mut JoinSet<Msg>,
    ) -> Option<Msg> {
        let Some(t) = self.terms.clone() else {
            return Some(Msg::Err {
                id,
                err: term::NOT_ENABLED.into(),
            });
        };
        let r = match call {
            "term_attach" => self.attach(t, &args).await,
            "term_resize" => term::arg::<u32>(&args, "session").and_then(|session| {
                let (cols, rows) = term::dims(&args)?;
                match self.attached.0.get(&session) {
                    Some(a) => a.resize(cols, rows).map_err(|e| format!("{e:#}")),
                    None => Ok(()),
                }
                .map(|_| Value::Null)
            }),
            "term_detach" => term::arg::<u32>(&args, "session").map(|session| {
                self.attached.remove(session);
                Value::Null
            }),
            _ => {
                let call = call.to_string();
                calls.spawn(async move {
                    let r = tokio::task::spawn_blocking(move || t.call(&call, &args))
                        .await
                        .unwrap_or_else(|_| Err("internal error".into()));
                    answer(id, r)
                });
                return None;
            }
        };
        Some(answer(id, r))
    }

    /// Spawns the attach client off the async threads. It is in the map before the loop reads
    /// its first output, and the `{session}` answer goes out before that output.
    async fn attach(&mut self, t: Arc<Terms>, args: &Value) -> Result<Value, String> {
        let id: String = term::arg(args, "id")?;
        let (cols, rows) = term::dims(args)?;
        if self.attached.0.len() >= t.max_attached() {
            return Err("too many attached terminals".into());
        }
        let session = loop {
            match self.next.fetch_add(1, Ordering::Relaxed).wrapping_add(1) {
                0 => continue,
                n => break n,
            }
        };
        let tx = self.tx.clone();
        // On a timeout the task runs on; its late Attachment drops on that blocking thread.
        let a = tokio::time::timeout(
            ATTACH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let argv = t.attach_argv(&id)?;
                Attachment::spawn(&argv, cols, rows, session, tx).map_err(|e| format!("{e:#}"))
            }),
        )
        .await
        .map_err(|_| "terminal attach timed out".to_string())?
        .unwrap_or_else(|_| Err("internal error".into()))?;
        // Session numbers wrap after u32::MAX attaches; a live one still holding the reused
        // number is replaced (dropped off the runtime) rather than shadowed.
        if let Some(old) = self.attached.0.insert(session, a) {
            off_runtime(move || drop(old));
        }
        Ok(json!({ "session": session }))
    }

    /// The next output item: one held back by the last burst first, else the channel's.
    /// Cancel-safe: a held item is returned on the first poll.
    pub(super) async fn next_out(&mut self) -> Option<TermOut> {
        match self.held.take() {
            Some(o) => Some(o),
            None => self.out.recv().await,
        }
    }

    pub(super) fn try_next_out(&mut self) -> Option<TermOut> {
        self.held.take().or_else(|| self.out.try_recv().ok())
    }

    /// Up to TERM_BURST frames of output, starting with `first`. Adjacent chunks of one session
    /// go out as one frame of at most MAX_TERM_FRAME bytes: a pty often reads a line at a time,
    /// and one send per line would stall the reader (backpressure) long before the link is full.
    /// Output of a session already dropped (detach, input lagging, ended) is ignored.
    pub(super) async fn output<F: FrameIo>(&mut self, s: &mut F, first: TermOut, wt: Duration) -> Result<()> {
        let mut next = Some(first);
        let mut frames = 0;
        while let Some(o) = next.take() {
            frames += 1;
            match o {
                TermOut::Data(session, mut data) => {
                    let mut chunks = 1;
                    while data.len() + pty::CHUNK <= MAX_TERM_FRAME {
                        match self.out.try_recv() {
                            Ok(TermOut::Data(s2, more)) if s2 == session => {
                                data.extend_from_slice(&more);
                                chunks += 1;
                            }
                            Ok(other) => {
                                next = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if self.attached.0.contains_key(&session) {
                        send(s, &Frame::Term { session, data }, wt).await?;
                        if let Some(a) = self.attached.0.get(&session) {
                            for _ in 0..chunks {
                                a.sent_one();
                            }
                        }
                    }
                }
                TermOut::Ended(session, why) => {
                    if self.attached.remove(session) {
                        send(s, &detached(session, why), wt).await?;
                    }
                }
            }
            if frames >= TERM_BURST {
                // An item already taken goes first next time.
                self.held = next.take();
                break;
            }
            if next.is_none() {
                next = self.out.try_recv().ok();
            }
        }
        Ok(())
    }

    /// Input for a session; unknown sessions are ignored. Some(reason): it was dropped.
    pub(super) fn input(&mut self, session: u32, data: Vec<u8>) -> Option<&'static str> {
        let why = self.attached.0.get(&session)?.write(data).err()?;
        self.attached.remove(session);
        Some(why)
    }
}
