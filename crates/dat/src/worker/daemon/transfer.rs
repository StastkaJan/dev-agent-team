use super::*;

/// How long a chunk may wait for a tunnel's local end before that tunnel fails. The session's
/// reader waits meanwhile (backpressure to the laptop), so this stays well below the laptop's
/// silence limit.
pub(super) const TUNNEL_STALL: Duration = Duration::from_millis(if cfg!(test) { 1_000 } else { 15_000 });

/// How long `box_files` waits for each chunk, and for a free shipment slot, before it fails.
pub(super) const FILES_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });
/// A shipment's whole transfer, from its first chunk, and its wait for the key's turn: 8 MiB
/// takes seconds on a LAN, so a laptop that trickles can't hold its buffer for long. On a
/// `key:` session the transfer deadline scales with size (`deadline_for`); the turn wait doesn't.
pub(super) const FILES_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 120 });
/// `box_files` shipments buffered at once on this worker, all laptops together: each holds at
/// most `files::MAX_TOTAL_BYTES` (8 MiB), so 32 MiB in all.
pub(super) const FILES_AT_ONCE: usize = 4;
/// A `blob_put` upload's whole transfer: up to 256 MiB, streamed to disk. Scaled with size on
/// a `key:` session (`deadline_for`).
pub(super) const BLOB_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 600 });
/// `blob_put` uploads at once on this worker, all laptops together.
pub(super) const BLOBS_AT_ONCE: usize = 4;
/// Half the supported 1 Mbit/s floor (spec §6.2); 256 KiB/s in tests.
const SCALE_RATE: u64 = if cfg!(test) { 256 << 10 } else { RELEASE_SCALE_RATE };
/// `SCALE_RATE` in a release build: the laptop's `PAIRED_RATE` is pinned to it.
pub(crate) const RELEASE_SCALE_RATE: u64 = 64 << 10;
/// Local finishing or staging after a receive, at most (spec §6.2's margin).
pub(super) const FINISH_MARGIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// `max(base, base64 bytes of raw / rate)`.
pub(super) fn scaled_by(base: Duration, raw_bytes: u64, rate: u64) -> Duration {
    base.max(Duration::from_secs((raw_bytes.div_ceil(3) * 4).div_ceil(rate)))
}

/// `scaled_by(base, raw, SCALE_RATE)` on a `key:` session; `base` on an SSH one.
pub(super) fn deadline_for(me: &Session, base: Duration, raw_bytes: u64) -> Duration {
    if me.paired { scaled_by(base, raw_bytes, crate::worker::scale_rate(SCALE_RATE)) } else { base }
}

/// How long a slot can be held: the first-chunk wait, the receive, a `box_files` turn wait, the finish.
pub(super) fn slot_lifetime(receive: Duration, turn: bool) -> Duration {
    FILES_WAIT + receive + if turn { FILES_DEADLINE } else { Duration::ZERO } + FINISH_MARGIN
}

/// A counted set of transfer slots that remembers when each holder is done at the latest, so a
/// `key:` session can wait for a slow holder instead of giving up after `FILES_WAIT`.
pub(crate) struct Slots {
    pub(super) sem: Arc<Semaphore>,
    /// Holder id -> when its slot is free at the latest.
    pub(super) holders: Mutex<HashMap<u64, tokio::time::Instant>>,
    next: AtomicU64,
}

/// A held slot: frees the permit and its holder entry when dropped.
pub(crate) struct SlotGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    slots: Arc<Slots>,
    id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.slots.holders.lock().unwrap().remove(&self.id);
    }
}

impl Slots {
    pub(crate) fn new(n: usize) -> Arc<Slots> {
        Arc::new(Slots { sem: Arc::new(Semaphore::new(n)), holders: Mutex::new(HashMap::new()), next: AtomicU64::new(0) })
    }

    /// SSH (`scaled` false): waits `FILES_WAIT`. Paired: waits until the latest holder's end,
    /// at least `FILES_WAIT`, computed once when the wait starts. `lifetime` is how long the
    /// new holder may keep the slot. `Err` is how long it waited in vain.
    pub(crate) async fn acquire(self: &Arc<Self>, scaled: bool, lifetime: Duration) -> Result<SlotGuard, Duration> {
        let now = tokio::time::Instant::now();
        let wait = if scaled {
            let latest = self.holders.lock().unwrap().values().max().copied();
            latest.map_or(FILES_WAIT, |t| t.saturating_duration_since(now).max(FILES_WAIT))
        } else {
            FILES_WAIT
        };
        let Ok(Ok(permit)) = tokio::time::timeout(wait, self.sem.clone().acquire_owned()).await else { return Err(wait) };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.holders.lock().unwrap().insert(id, tokio::time::Instant::now() + lifetime);
        Ok(SlotGuard { _permit: permit, slots: self.clone(), id })
    }
}

/// The laptop's `git_protocol` is ignored, if sent: the tunnel speaks protocol v0 (see `tunnel`).
#[derive(Deserialize)]
pub(super) struct UploadArgs {
    repo: String,
    branch: String,
}

/// Removes a tunnel (and its pending pipe) when its op ends, however it ends.
struct TunnelCleanup<'a> {
    daemon: &'a Daemon,
    id: String,
}

impl Drop for TunnelCleanup<'_> {
    fn drop(&mut self) {
        self.daemon.pipes.lock().unwrap().remove(&self.id);
        self.daemon.tunnels.lock().unwrap().remove(&self.id);
    }
}

#[derive(Deserialize)]
pub(super) struct BoxFilesArgs {
    key: String,
    files: Vec<crate::executor::ShippedFile>,
    /// A peer's files; none: the primary's.
    #[serde(default)]
    repo: Option<String>,
}

impl Daemon {
    /// A git-pipe process git started for a `sync_code` fetch: register its tunnel and tell the
    /// laptop, which starts upload-pack and sends the first chunk. Each pipe id is good once.
    pub(super) fn pipe_session(&self, id: String, git_protocol: String, r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (op, op_session) = self.pipes.lock().unwrap().remove(&id).with_context(|| format!("git-pipe for unknown tunnel {id:?}"))?;
        let (tx, rx) = mpsc::channel(crate::worker::remote::TUNNEL_CAP);
        {
            // Under the tunnels lock: `end_session` either sees this tunnel or ran before the check.
            let mut tunnels = self.tunnels.lock().unwrap();
            ensure!(self.sessions.lock().unwrap().contains_key(&op_session), "tunnel {id}: its session is gone");
            tunnels.insert(id.clone(), Tunnel { to_local: tx, from_local: Some(Box::new(r)), owner: None, op_session, seq_in: SeqGate::new(0), op: op.clone(), budget: None });
        }
        tokio::spawn(tunnel::pump_in(rx, w));
        self.emit(&op, json!({"tunnel": {"id": id, "git_protocol": git_protocol}}))
    }

    /// A bad or stalled chunk fails its tunnel (and so the git using it), never the session.
    /// Only the session the tunnel belongs to can fail it. Its op hears why.
    fn drop_tunnel(&self, session: u64, id: &str, why: &str) {
        let gone = {
            let mut tunnels = self.tunnels.lock().unwrap();
            match tunnels.get(id) {
                Some(t) if t.op_session == session => tunnels.remove(id),
                _ => None,
            }
        };
        if let Some(t) = gone {
            eprintln!("worker daemon: tunnel {id} dropped: {why}");
            let _ = self.emit(&t.op, json!({"tunnel_error": {"id": id, "error": why}}));
        }
    }

    pub(super) async fn chunk_in(&self, me: &Session, id: &str, seq: u64, b64: &str, eof: bool) {
        let data = if eof {
            None
        } else {
            match proto::unb64(b64) {
                Ok(d) => Some(d),
                Err(e) => return self.drop_tunnel(me.id, id, &format!("{e:#}")),
            }
        };
        let found = {
            let mut tunnels = self.tunnels.lock().unwrap();
            // Another session's tunnel is no tunnel to this one.
            match tunnels.get_mut(id).filter(|t| t.op_session == me.id) {
                None => None,
                Some(t) => {
                    let fresh = t.seq_in.accept(seq);
                    let mut over = false;
                    if let Ok(true) = fresh {
                        if let Some(r) = t.from_local.take() {
                            t.owner = Some(me.id);
                            tokio::spawn(tunnel::pump_out(id.to_string(), r, me.tx.clone()));
                        }
                        // A capped tunnel counts each chunk before it is queued.
                        if let (Some(left), Some(d)) = (t.budget.as_mut(), &data) {
                            match left.checked_sub(d.len() as u64) {
                                Some(rest) => *left = rest,
                                None => over = true,
                            }
                        }
                    }
                    Some((fresh, t.to_local.clone(), over))
                }
            }
        };
        match found {
            None if !eof => me.send(Msg::chunk_eof(id, 0)).await, // gone: stop the laptop's end
            None | Some((Ok(false), _, _)) => {}
            Some((Ok(true), _, true)) => self.drop_tunnel(me.id, id, "more bytes than its manifest declares"),
            // Waits briefly while the local end is behind: backpressure, through the socket, to
            // the laptop. A local end that stays stuck fails its tunnel alone.
            Some((Ok(true), tx, false)) => match tx.try_send(data) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(data)) => {
                    if let Err(e) = tx.send_timeout(data, TUNNEL_STALL).await {
                        if matches!(e, mpsc::error::SendTimeoutError::Timeout(_)) {
                            self.drop_tunnel(me.id, id, &format!("its local end took nothing for {} ms", TUNNEL_STALL.as_millis()));
                        }
                    }
                }
            },
            Some((Err(e), _, _)) => self.drop_tunnel(me.id, id, &format!("{e:#}")),
        }
    }

    /// Laptop → worker (spec §5): fetch the wanted commits into the bare repo, by the export
    /// refs the laptop made for this attempt, through a tunnel to its upload-pack. Shallow at
    /// `depth` the first time; later fetches send only what git negotiates as missing.
    /// `refs/dat-sync/<sha>` keeps each synced commit reachable. A `/refs` sync (`branches`) goes
    /// to the repository's own copy instead, at depth 1, whose branches it then sets (spec §11a).
    /// Depth 1 is this worker's own rule: the laptop's upload-pack serves any `deepen`, so a
    /// hostile worker could take the exported tips' whole history.
    pub(super) async fn sync(&self, op: &str, spec: SyncSpec, session: u64) -> Result<Value> {
        ensure!(spec.depth >= 1, "sync: depth must be at least 1");
        ensure!(crate::worker::ops::valid_id(&spec.export), "sync: invalid export id {:?}", spec.export);
        for w in &spec.wants {
            commit_id(w)?;
        }
        let local = LocalExecutor::new(&self.root, Default::default());
        // `/refs` copies are shared by every run: one sync of a repository at a time.
        let mut _turn = None;
        let bare = match &spec.branches {
            None => local.bare_repo(&spec.repo)?,
            Some(b) => {
                ensure!(spec.depth == crate::executor::REFS_DEPTH, "refs: depth must be {}", crate::executor::REFS_DEPTH);
                check_ref_branches(b, &spec.wants, &spec.extra)?;
                let dir = local.refs_repo(&spec.repo)?;
                _turn = Some(self.turn(&format!("refs:{}", spec.repo)).await);
                dir
            }
        };
        tunnel::init_bare(&bare)?;
        if spec.branches.is_none() {
            // Commits made here carry the laptop user's identity, as local runs do (spec §11a).
            for (key, value) in [("user.name", &spec.author_name), ("user.email", &spec.author_email)] {
                if let Some(v) = value {
                    tunnel::set_config(&bare, key, v)?;
                }
            }
        }
        let missing: Vec<&String> = spec.wants.iter().filter(|w| !tunnel::has_commit(&bare, w)).collect();
        if !missing.is_empty() {
            let tid = format!("{op}-t");
            ensure!(crate::worker::ops::valid_id(&tid), "sync: op id {op:?} is too long for a tunnel id");
            let _cleanup = TunnelCleanup { daemon: self, id: tid.clone() };
            self.pipes.lock().unwrap().insert(tid.clone(), (op.to_string(), session));
            let url = tunnel::ext_url(&tunnel::pipe_argv(&self.pipe_exe, &socket_path(&self.root), &tid));
            let refspecs: Vec<String> = missing.iter().map(|w| format!("+refs/dat-export/{}/{w}:refs/dat-sync/{w}", spec.export)).collect();
            tunnel::fetch(&bare, &url, &refspecs, Some(spec.depth)).await?;
            for w in &missing {
                ensure!(tunnel::has_commit(&bare, w), "sync: {w} still missing after the fetch");
            }
        }
        if let Some(b) = &spec.branches {
            tunnel::set_origin_branches(&bare, b)?;
            tunnel::set_peer_refs(&bare, &spec.extra)?;
        }
        Ok(json!({"fetched": missing.len()}))
    }

    /// Worker → laptop: upload-pack on the bare repo, showing only the run's branch; its
    /// stdio is tunnel `id` of the session that started the op.
    pub(super) async fn upload_pack(&self, id: &str, a: UploadArgs, owner: Session) -> Result<Value> {
        let bare = LocalExecutor::new(&self.root, Default::default()).bare_repo(&a.repo)?;
        ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", a.repo);
        crate::git::check_branch(&a.branch)?;
        ensure!(crate::worker::ops::valid_id(id), "invalid tunnel id {id:?}");
        let mut child = tunnel::upload_pack_cmd(&bare, &format!("refs/heads/{}", a.branch)).spawn().context("git upload-pack")?;
        let (tx, rx) = mpsc::channel(crate::worker::remote::TUNNEL_CAP);
        let _cleanup = TunnelCleanup { daemon: self, id: id.to_string() };
        self.tunnels.lock().unwrap().insert(id.to_string(), Tunnel {
            to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0), op: id.to_string(), budget: None,
        });
        tokio::spawn(tunnel::pump_in(rx, child.stdin.take().context("upload-pack stdin")?));
        let pump = tokio::spawn(tunnel::pump_out(id.to_string(), child.stdout.take().context("upload-pack stdout")?, owner.tx.clone()));
        let status = child.wait().await;
        let _ = pump.await;
        let status = status?;
        ensure!(status.success(), "git upload-pack exited with {status}");
        Ok(Value::Null)
    }

    /// Laptop → worker `files:` of one box (spec §6.1): names and sizes in the arguments, the
    /// contents as this op's chunks, staged in `data/worker/files/<key>` for the box's next
    /// (re)build. The op is a tunnel of its own session, so no other session can feed it, and
    /// its byte budget is the manifest's total: a chunk past it fails the op before it is
    /// buffered. Nothing of the contents reaches the op's events, result or this log.
    ///
    /// Staging holds `key`'s turn, which a gate holds around `exec.gate`, and its staging lock,
    /// which `stack::ensure` holds around `verify_staged` → `copy_into`: a box is never made of
    /// two shipments. The turn is taken once every byte is here, so a slow laptop never holds it.
    pub(super) async fn box_files(&self, id: &str, a: BoxFilesArgs, owner: Session) -> Result<Value> {
        crate::stack::check_key(&a.key)?;
        crate::worker::files::check_manifest(&a.files)?;
        if let Some(repo) = &a.repo {
            ensure!(crate::peers::name_ok(repo), "peer {repo:?}: invalid repository name");
        }
        ensure!(crate::worker::ops::valid_id(id), "invalid tunnel id {id:?}");
        self.claim(&a.key, &owner.client).await?;
        let total: u64 = a.files.iter().map(|f| f.size).sum();
        // A worker buffers at most `FILES_AT_ONCE` shipments; the slot is held until they are staged.
        let deadline = deadline_for(&owner, FILES_DEADLINE, total);
        let slot = self.files_slots.acquire(owner.paired, slot_lifetime(deadline, true)).await
            .map_err(|wait| anyhow!("box files: {FILES_AT_ONCE} shipments at once already on this worker for {} s; try again later", wait.as_secs()))?;
        let mut data = Vec::new();
        self.receive_chunks(id, &owner, total, json!({"files": "send"}), "box files", deadline, &mut |b| {
            data.extend_from_slice(b);
            Ok(())
        }).await?;
        let turn = tokio::time::timeout(FILES_DEADLINE, self.turn(&a.key)).await
            .map_err(|_| anyhow!("box files: {} stayed busy with a gate or job for {} s", a.key, FILES_DEADLINE.as_secs()))?;
        let staging = self.staging_lock(&a.key).await;
        let (root, key, n) = (self.root.clone(), a.key.clone(), a.files.len());
        let (files, repo) = (a.files, a.repo);
        // Disk work off the runtime. The locks and the slot go with it: they are held until it
        // is done, even if this op is cancelled meanwhile.
        tokio::task::spawn_blocking(move || {
            let _held = (turn, staging, slot);
            match repo {
                Some(repo) => crate::worker::files::stage_peer(&root, &key, &repo, &files, &data),
                None => crate::worker::files::stage(&root, &key, &files, &data),
            }
        }).await??;
        Ok(json!({"files": n, "bytes": total}))
    }

    /// Bytes a laptop ships as chunks of op `id` on `owner`'s session, at most `total`, each
    /// handed to `sink` as it arrives. `ask` goes out as the op's event, and the chunks must come
    /// within `FILES_WAIT` each and `deadline` in all.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn receive_chunks(&self, id: &str, owner: &Session, total: u64, ask: Value, what: &str, deadline_after: Duration,
        sink: &mut (dyn FnMut(&[u8]) -> Result<()> + Send)) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(crate::worker::remote::TUNNEL_CAP);
        let cleanup = TunnelCleanup { daemon: self, id: id.to_string() };
        {
            // Under the tunnels lock: `end_session` either sees this tunnel or ran before the check.
            let mut tunnels = self.tunnels.lock().unwrap();
            ensure!(self.sessions.lock().unwrap().contains_key(&owner.id), "{what}: the session is gone");
            tunnels.insert(id.to_string(), Tunnel {
                to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0),
                op: id.to_string(), budget: Some(total),
            });
        }
        self.emit(id, ask)?;
        // What arrived so far, never what was declared; at most `total` bytes.
        let mut got: u64 = 0;
        // Set by the first chunk: the whole transfer has `deadline_after`, each chunk `FILES_WAIT`.
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let wait = deadline.map_or(FILES_WAIT, |d| d.saturating_duration_since(tokio::time::Instant::now()).min(FILES_WAIT));
            match tokio::time::timeout(wait, rx.recv()).await {
                Err(_) if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) => {
                    bail!("{what}: only {got} of {total} bytes arrived within {} s", deadline_after.as_secs())
                }
                Err(_) => bail!("{what}: nothing arrived for {} s", FILES_WAIT.as_secs()),
                Ok(None) => bail!("{what}: the shipment stopped after {got} of {total} bytes"),
                Ok(Some(None)) => break,
                Ok(Some(Some(bytes))) => {
                    deadline.get_or_insert_with(|| tokio::time::Instant::now() + deadline_after);
                    got += bytes.len() as u64;
                    ensure!(got <= total, "{what}: more than the declared {total} bytes");
                    sink(&bytes)?;
                }
            }
        }
        drop(cleanup); // every byte is here: later chunks find the tunnel gone
        Ok(())
    }
}
