use super::*;

/// `spawn`; with `host_docker`, what the previous daemon left behind goes too (`remove_stale`),
/// before the socket binds, so no new op can race those leftovers.
#[allow(clippy::too_many_arguments, reason = "each is a test seam of the real daemon's")]
pub(super) async fn serve(root: &Path, name: &str, exec: Arc<dyn Executor>, pipe_exe: PathBuf, host_docker: Option<String>,
               update_state: Option<PathBuf>, dat_release: Option<String>, tmux: Option<Arc<dat_remote::server::term::Tmux>>) -> Result<Handle> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ops = OpStore::new(root)?;
    let given = root.join("data/worktrees");
    std::fs::create_dir_all(&given)?;
    let worktrees = vec![given.clone(), std::fs::canonicalize(&given)?];
    // Jobs whose session runs on (or ended while no daemon read it) are followed on, not failed;
    // only with a host docker, which reads their login back and removes their container.
    let adopting = match (&tmux, &host_docker) {
        (Some(t), Some(_)) => adoptable(root, &ops, t),
        _ => vec![],
    };
    let restarted = ops.fail_running(&adopting.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())?;
    for (_, meta) in &restarted {
        // A lost job's session and its raw output go with it.
        if let (Some(t), Some(name)) = (&tmux, &meta.session) {
            t.kill_job(name);
        }
        if let Some(job) = meta.job.as_ref().filter(|j| crate::worker::ops::valid_id(j)) {
            let _ = std::fs::remove_dir_all(crate::worker::tmux::Spool::of(&root.join("data/jobs").join(job)).dir());
        }
    }
    if let Some(docker) = host_docker.clone() {
        // A box the old daemon froze when it died; first, so the cleanup sees it running.
        thaw(&host_docker, root).await;
        let keep: Vec<String> = adopting.iter().filter_map(|(_, m)| m.job.as_ref().map(|j| format!("dat-{j}"))).collect();
        let (r, lost) = (root.to_path_buf(), restarted.clone());
        tokio::task::spawn_blocking(move || remove_stale_with(&docker, &r, &lost, &keep)).await?;
        stop_crashed_shells(root).await;
    }
    // Box shells' socket dirs and guard stores: no job runs yet.
    crate::boxshell::reap_leftovers(root);
    // A daemon killed while staging left contents no teardown removes; no op runs yet.
    crate::worker::files::sweep_incoming(root);
    // Likewise a host build's context (`data/worker/build/ctx-*`), which holds shipped files.
    crate::worker::images::sweep_contexts(root);
    // Uploads the old daemon was receiving; finished ones wait for their job (spec §4).
    crate::worker::blobs::drop_parts(root);
    let sock = socket_path(root);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("listen on {}", sock.display()))?;
    if let Err(e) = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = std::fs::remove_file(&sock);
        return Err(e).with_context(|| format!("chmod {}", sock.display()));
    }
    let connector = bind_connector(&connector_socket_path(root));
    let daemon = Arc::new(Daemon {
        root: root.to_path_buf(), name: name.into(), exec, ops, pipe_exe,
        live: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()), pipes: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()), principals: Mutex::new(HashMap::new()), revoked: Mutex::new(HashMap::new()), next_session: AtomicU64::new(1), paired_sessions: AtomicU64::new(0),
        drain: Mutex::new(DrainState::default()), running: watch::channel(0).0,
        worktrees, owners_lock: tokio::sync::Mutex::new(()), turns: Mutex::new(HashMap::new()),
        jobs_lock: Mutex::new(()), host_docker, update_state, dat_release,
        files_slots: Slots::new(FILES_AT_ONCE),
        blob_slots: Slots::new(BLOBS_AT_ONCE),
        status_slots: Arc::new(Semaphore::new(STATUS_AT_ONCE)), status_pending: AtomicUsize::new(0),
        #[cfg(test)]
        first_lines: tokio::sync::RwLock::new(()),
        #[cfg(test)]
        refuse_drains: std::sync::atomic::AtomicU32::new(0),
        mcp: Default::default(), mcp_listener: Mutex::new(None), tmux,
    });
    *daemon.mcp_listener.lock().unwrap() = Some(crate::worker::mcp_fwd::listen(daemon.clone())?);
    let mut accept = vec![tokio::spawn(accept_loop(daemon.clone(), listener, Door::Daemon))];
    if let Some(connector) = connector {
        accept.push(tokio::spawn(accept_loop(daemon.clone(), connector, Door::Connector)));
    }
    #[cfg(not(test))]
    drop(accept); // the tasks run on, detached
    let adopted = adopting.into_iter().map(|(id, meta)| {
        daemon.adopt(&id, meta);
        id
    }).collect();
    Ok(Handle { daemon, #[cfg(test)] accept, restarted, adopted })
}

/// `connector.sock`, 0600. `None`, logged and with no socket file left, when it can't be set up
/// (say its path is over `sun_path`'s limit while daemon.sock's isn't): SSH sessions don't need
/// it, so the daemon serves on, and paired use finds no connector.sock.
fn bind_connector(csock: &Path) -> Option<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(csock);
    let bound = UnixListener::bind(csock).with_context(|| format!("listen on {}", csock.display())).and_then(|l| {
        std::fs::set_permissions(csock, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("chmod {}", csock.display()))?;
        Ok(l)
    });
    match bound {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("worker daemon: {e:#}; serving daemon.sock only, without paired laptops");
            let _ = std::fs::remove_file(csock);
            None
        }
    }
}

/// Takes `l`'s connections for as long as the daemon runs, each a session through `door`.
async fn accept_loop(d: Arc<Daemon>, l: UnixListener, door: Door) {
    loop {
        match l.accept().await {
            Ok((stream, _)) => d.clone().open_session(stream, door),
            Err(e) => {
                eprintln!("worker daemon: accept: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Decision 1's gate for a daemon of `root` at `release`: `None` admits; `Some(text)` is the
/// refusal (`updating: …` or `repair: …`, decision 2). No file admits.
pub(crate) fn gate(state_json: &Path, root: &Path, release: Option<&str>, live: usize) -> Option<String> {
    use crate::update::state::Step;
    let s = match crate::update::state::read_path(state_json) {
        Ok(s) => s,
        Err(e) => return Some(format!("{} update/state.json on {} can't be read: {e:#}; its owner runs `dat worker setup --local` \
            from a release tarball there, which sets the file aside", proto::REPAIR, crate::worker::hostname())),
    };
    if let Some(theirs) = &s.root {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if canon(theirs) != canon(root) {
            return None; // another state root's install (round-1 cd-M8)
        }
    }
    // A dev build (`release` None) is gated by (a) and unknown steps only; (b) and (c) never match it, which is
    // fine: only release tarballs populate a layout.
    if let Some(a) = &s.attempt {
        match a.step {
            Step::Applying => return Some(proto::updating_text(&a.to, live)),
            Step::RollingBack if release == Some(a.to.as_str()) => return Some(proto::updating_text(&a.to, live)),
            // A newer release's step: it may be an apply this build can't tell apart, so fail closed (D23).
            Step::Unknown => return Some(proto::updating_text(&a.to, live)),
            _ => {}
        }
    }
    match &s.repair {
        Some(r) if release == Some(r.version.as_str()) => Some(format!("{} {} needs a manual repair on {}: its owner runs \
            `dat worker setup --local` from a release tarball there", proto::REPAIR, r.version, crate::worker::hostname())),
        _ => None,
    }
}

/// `data/worker/daemon.lock`, held: `None` when another daemon of `root` holds it.
pub(crate) fn lock_root(root: &Path) -> Result<Option<std::fs::File>> {
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("daemon.lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("lock data/worker/daemon.lock"),
    }
}

/// `dat worker daemon`: one per worker root; a second one exits at once. The lock is taken
/// before anything opens the op store, so two stores never share a root.
pub async fn run(root: &Path) -> Result<()> {
    let Some(_lock) = lock_root(root)? else {
        eprintln!("dat worker daemon already runs for {}", root.display());
        return Ok(());
    };
    // Config first: a daemon that can't start leaves no pid file naming a dead process.
    let exec = Arc::new(LocalExecutor { root: root.to_path_buf(), boxes: worker_boxes(root)?, owned_only: true });
    let pipe_exe = std::env::current_exe()?;
    let pid_file = root.join("data/worker/daemon.pid");
    std::fs::write(&pid_file, std::process::id().to_string())?;
    // Decision 3: the asset home of this binary, else the environment's (`Layout::from_env`, by default
    // `~/.local/share/dat-worker`), so a checkout's daemon is gated too; no findable home, or a relative `DAT_WORKER_HOME`, means no gate.
    let update_state = crate::update::layout::Layout::for_process().ok().map(|l| l.state_json());
    let tmux = crate::worker::tmux::probe(root, Path::new("tmux"));
    let handle = match serve(root, &crate::worker::hostname(), exec, pipe_exe, Some("docker".into()), update_state, crate::worker::link::release(), tmux).await {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&pid_file);
            return Err(e);
        }
    };
    for (id, meta) in &handle.restarted {
        eprintln!("op {id} ({}) failed: the daemon restarted", meta.op);
    }
    for id in &handle.adopted {
        eprintln!("op {id} (agent_job) runs on in its tmux session: followed on");
    }
    eprintln!("dat worker daemon: {} on {}", crate::worker::hostname(), socket_path(root).display());
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        thaw(&handle.daemon.host_docker, root).await;
        crate::worker::blobs::sweep(root, crate::db::now());
        match handle.daemon.ops.cleanup(crate::db::now()) {
            Ok(ids) => {
                for id in ids {
                    if let Err(e) = handle.daemon.abandon(&id) {
                        eprintln!("abandon op {id}: {e:#}");
                    }
                }
            }
            Err(e) => eprintln!("op cleanup: {e:#}"),
        }
        match tokio::task::spawn_blocking(crate::stack::list).await {
            Ok(Ok(boxes)) => handle.daemon.drop_orphaned_files(&boxes.into_iter().map(|b| b.key).collect::<Vec<_>>()).await,
            Ok(Err(e)) => eprintln!("files cleanup: listing boxes: {e:#}"),
            Err(e) => eprintln!("files cleanup: {e}"),
        }
    }
}

/// Unpauses this root's boxes that a late `docker pause` or a dead daemon left frozen
/// (`runner::thaw_stranded`; never unlabelled ones, which may be a laptop's). As on the laptop,
/// at start and on every reap: a frozen box fails every gate exec into it.
pub(super) async fn thaw(docker: &Option<String>, root: &Path) {
    let Some(docker) = docker.clone() else { return };
    let r = root.to_path_buf();
    let thawed = tokio::task::spawn_blocking(move || crate::runner::thaw_stranded_with(&docker, &r, false, crate::runner::FREEZE.call)).await;
    match thawed {
        Ok(boxes) => boxes.iter().for_each(|b| eprintln!("worker daemon: thawed {b}: it was left frozen")),
        Err(e) => eprintln!("worker daemon: thaw of frozen boxes: {e}"),
    }
}

/// Running agent ops of a previous daemon whose job can be followed on: a session that runs (or
/// ended, its exit code written) and an `adopt.json` (`runner::start_session`).
fn adoptable(root: &Path, ops: &OpStore, tmux: &dat_remote::server::term::Tmux) -> Vec<(String, Meta)> {
    let Ok(ids) = ops.ids() else { return vec![] };
    ids.into_iter().filter(|id| ops.status(id).ok().flatten() == Some(Status::Running)).filter_map(|id| {
        let meta = ops.meta(&id).ok()?;
        let (name, job) = (meta.session.as_ref()?, meta.job.as_ref().filter(|j| crate::worker::ops::valid_id(j))?);
        let spool = crate::worker::tmux::Spool::of(&root.join("data/jobs").join(job));
        (meta.op == "agent_job" && spool.adopt().is_file() && (spool.exit().exists() || tmux.has_session(name))).then_some((id, meta))
    }).collect()
}

/// What a killed daemon leaves behind (its `ContainerCleanup`s never ran): this root's agent and
/// gate containers, all stale since no op runs yet, and the allowlists of the agent jobs it lost.
/// Only this root's: a loopback laptop shares the Docker and the allowlist dir.
/// Containers named in `keep` (followed-on jobs') stay.
pub(super) fn remove_stale_with(docker: &str, root: &Path, restarted: &[(String, Meta)], keep: &[String]) {
    let limit = crate::runner::FREEZE.call;
    // By root id, else by the canonical absolute path (`runner::root_match`). A container
    // without either label is never this cleanup's to remove.
    let format = format!("{{{{.Names}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
    let ps = ["ps", "-a", "--filter", "label=dat.job", "--format", &format];
    let listed = match crate::runner::docker_output_sync(docker, &ps, limit) {
        Some((st, out)) if st.success() => Some(out),
        Some((st, _)) => {
            eprintln!("worker daemon: docker ps failed ({st}); stale containers stay");
            None
        }
        None => {
            eprintln!("worker daemon: docker ps did not finish; stale containers stay");
            None
        }
    };
    if let Some(out) = listed {
        for line in out.lines() {
            let (id, cols) = line.split_once('\t').unwrap_or((line, ""));
            if id.is_empty() || keep.iter().any(|k| k == id) || crate::runner::root_match_columns(root, cols) != crate::runner::RootMatch::Ours {
                continue;
            }
            match crate::runner::docker_output_sync(docker, &["rm", "-f", id], limit) {
                Some((st, _)) if st.success() => eprintln!("worker daemon: removed stale container {id}"),
                _ => eprintln!("worker daemon: could not remove stale container {id}"),
            }
        }
    }
    for (_, meta) in restarted {
        if let Some(key) = meta.proxy_key.as_ref().filter(|k| crate::stack::valid_key(k)) {
            let _ = std::fs::remove_file(root.join("data/proxy/allow").join(key));
        }
    }
    // Gates the dead daemon ran in this root's boxes run on in there, untimed.
    crate::stack::stop_all_leftover_gates_with(docker, root, false, LEFTOVER_GATES_LIMIT);
}

/// Box shells the dead daemon never closed may have left writers in their boxes: stopped
/// before any op uses those worktrees again (`boxshell::stop_after_crash`).
async fn stop_crashed_shells(root: &Path) {
    for (key, wt) in crashed_shells(root) {
        if let Err(err) = crate::boxshell::stop_after_crash(root, &key, &wt).await {
            eprintln!("worker daemon: stopping the box a crashed box shell of {key} left: {err:#}");
        }
    }
}

/// Each `<key>.box-shell` marker's run key and worktree: beside `data/worktrees/<key>`, and beside
/// a writable peer's `data/worktrees/peers/<repo>/<key>`.
pub(super) fn crashed_shells(root: &Path) -> Vec<(String, PathBuf)> {
    let top = root.join("data/worktrees");
    let peers = std::fs::read_dir(top.join("peers")).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path());
    std::iter::once(top.clone()).chain(peers).flat_map(|dir| {
        std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(move |e| {
            let key = e.file_name().to_str()?.strip_suffix(".box-shell")?.to_string();
            Some((key.clone(), dir.join(key)))
        })
    }).collect()
}

/// Each box's stop of leftover gates: a kill pass per inner container, a second apart.
const LEFTOVER_GATES_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

/// The worker owner's box limits (spec §9): `boxes:` in `<root>/config/local/worker/profile.yaml`.
/// The laptop can't raise them.
pub fn worker_boxes(root: &Path) -> Result<Boxes> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(Boxes::default());
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    let boxes: Boxes = match doc.get("boxes") {
        Some(b) => serde_yaml::from_value(b.clone()).with_context(|| format!("{}: boxes", p.display()))?,
        None => Boxes::default(),
    };
    boxes.check().with_context(|| format!("{}: boxes", p.display()))?;
    Ok(boxes)
}

/// The worker owner's cap on agent jobs at once (spec §4.4, §9): `jobs_max` beside `boxes:`.
/// Reported in status; Plan 3 enforces it.
pub fn worker_jobs_max(root: &Path) -> Result<Option<usize>> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(None);
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    match doc.get("jobs_max") {
        None => Ok(None),
        Some(v) => {
            let n: usize = serde_yaml::from_value(v.clone()).with_context(|| format!("{}: jobs_max", p.display()))?;
            ensure!(n >= 1, "{}: jobs_max must be at least 1", p.display());
            Ok(Some(n))
        }
    }
}
