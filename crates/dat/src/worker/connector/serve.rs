use super::*;

/// While connector.sock isn't there, how often daemon.sock is asked, and how long a daemon of
/// this protocol may answer there without serving connector.sock (it binds both at start).
const PROBE_EVERY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };
const NO_CONNECTOR_SOCK: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(10) };

/// The connector of `root` until it fails or is dropped. Every task it starts (accept loops,
/// pumps, the room owner) lives in a `JoinSet` it owns, so dropping the future stops them all
/// and frees the ports and sockets. Without an updater: R1's connector (`run` passes the real one).
#[cfg(test)]
pub async fn serve(root: &Path, listen: Listen, tuning: Tuning) -> Result<()> {
    serve_with(root, listen, tuning, None, None, None).await
}

/// Runs `fut` while spawning every job the connection tasks hand in meanwhile and reaping the tasks that end (a main
/// task's end is the connector's, as in the serving loop).
async fn serving<T>(jobs: &mut mpsc::UnboundedReceiver<Job>, set: &mut tokio::task::JoinSet<()>, main: &HashSet<tokio::task::Id>,
                    fut: impl Future<Output = T>) -> Result<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return Ok(r),
            Some(job) = jobs.recv() => {
                set.spawn(job);
            }
            Some(done) = set.join_next_with_id() => reaped(main, done)?,
        }
    }
}

/// A task of the connector's set ended: an error when it was a main task, else logged if it failed.
fn reaped(main: &HashSet<tokio::task::Id>, done: Result<(tokio::task::Id, ()), tokio::task::JoinError>) -> Result<()> {
    let (id, outcome) = match done {
        Ok((id, ())) => (id, String::from("ended")),
        Err(e) => (e.id(), e.to_string()),
    };
    if main.contains(&id) {
        bail!("a connector task stopped: {outcome}");
    }
    if outcome != "ended" {
        log(&format!("a connection's task failed: {outcome}"));
    }
    Ok(())
}

/// Decision 23's recovery, each half retried every `poll` until it succeeds; a failure is logged when its text
/// changes, never "logged and served on" (the barrier stays closed until `resume` succeeded).
struct Recovery {
    up: Arc<Updater>,
    early: bool,
    said: String,
}

impl Recovery {
    fn note(&mut self, what: &str, e: anyhow::Error) {
        let line = format!("{what}: {e:#}; trying again");
        if line != self.said {
            log(&line);
            self.said = line;
        }
    }

    /// `resume_early`, once.
    async fn early(&mut self) -> bool {
        if !self.early {
            match self.up.resume_early().await {
                Ok(()) => self.early = true,
                Err(e) => self.note("recovering the update", e),
            }
        }
        self.early
    }

    /// `resume_early` (if it hasn't succeeded yet), then `resume`.
    async fn resume(&mut self) -> bool {
        if !self.early().await {
            return false;
        }
        match self.up.resume().await {
            Ok(()) => true,
            Err(e) => {
                self.note("resuming the update", e);
                false
            }
        }
    }
}

/// For this long after the token was stored, a 4411 is retried at `Tuning::token_fresh_retry`.
pub(crate) const TOKEN_FRESH_FOR: Duration = Duration::from_secs(120);

/// Until when (`now` is the clock at `now_s`) a token stored at `set_at` is fresh; None: not (any more).
pub(super) fn token_fresh_until(set_at: Option<i64>, now_s: i64, now: std::time::Instant) -> Option<std::time::Instant> {
    let age = u64::try_from(now_s.saturating_sub(set_at?)).unwrap_or(0);
    TOKEN_FRESH_FOR.checked_sub(Duration::from_secs(age)).filter(|left| !left.is_zero()).map(|left| now + left)
}

/// The direct listeners and the relay loop, as tasks of `set` whose end ends the connector.
async fn start_loops(ctx: &Arc<Ctx>, set: &mut tokio::task::JoinSet<()>, main: &mut HashSet<tokio::task::Id>, mut listeners: Vec<TcpListener>,
                     addrs: &[String], relay: Option<files::RelayCfg>, tuning: Tuning) -> Result<()> {
    for a in addrs {
        listeners.push(TcpListener::bind(a).await.with_context(|| format!("connector.listen: {a}"))?);
    }
    let mut on = vec![];
    for l in listeners {
        on.push(l.local_addr().map_or("?".into(), |a| a.to_string()));
        main.insert(set.spawn(accept_loop(ctx.clone(), l)).id());
    }
    let mut room = String::new();
    if let Some(cfg) = relay {
        room = format!("; relay room {} on {}", cfg.room()?, cfg.url);
        let mut headers = vec![(dat_remote::RELAY_SECRET_HEADER.to_string(), cfg.secret.clone())];
        if let Some(t) = &cfg.token {
            headers.push(("Authorization".into(), format!("Bearer {t}")));
        }
        let owner = Owner {
            url: cfg.url.clone(),
            headers,
            paths: ROOM_PATHS,
            ping_every: tuning.relay_ping,
            idle_after: tuning.relay_idle,
            write_timeout: RELAY_WRITE_TIMEOUT,
            backoff_first: tuning.backoff_first,
            backoff_max: tuning.backoff_max,
            slow_codes: vec![RELAY_BAD_ROOM, RELAY_FORBIDDEN, RELAY_REPLACED, dat_relay::CLOSE_QUOTA],
            code_pauses: vec![(dat_relay::CLOSE_TOKEN, tuning.token_retry), (dat_relay::CLOSE_ADMISSION, tuning.admission_retry)],
            early_pauses: token_fresh_until(cfg.token.as_ref().and(cfg.token_set_at), crate::db::now(), std::time::Instant::now())
                .map(|until| vec![(dat_relay::CLOSE_TOKEN, tuning.token_fresh_retry, until)])
                .unwrap_or_default(),
        };
        main.insert(set.spawn(relay_loop(ctx.clone(), Arc::new(owner))).id());
    }
    let on = if on.is_empty() { String::new() } else { format!(" on {}", on.join(", ")) };
    log(&format!("{}{on}{room}", hostname()));
    Ok(())
}

/// `serve`, with the worker's updater (`None`: a checkout, and R1's tests) and the hello's judge (`None`: R1's
/// answer, R1's tests only), handing its `Ctx` to `ready` once the loops are up (tests reload controllers through it). Without an updater the loops start once the daemon answers.
/// With one (decision 23): `resume_early` first, then the listeners and the relay loop behind the closed admission
/// barrier, then the daemon wait; once the daemon answers, `resume` (retried every `poll`), then the barrier opens
/// and the health-marker task starts.
pub(crate) async fn serve_with(root: &Path, listen: Listen, tuning: Tuning, ready: Option<oneshot::Sender<Arc<Ctx>>>,
                               update: Option<Arc<Updater>>, judge: Option<Arc<Judge>>) -> Result<()> {
    let dir = files::dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&files::key_path(root))?;
    // Decision 9: a token (a hand-edited relay.json) goes only to wss:// or a loopback ws://; else no relay loop.
    let relay = files::relay(root)?.filter(|cfg| {
        let refused = cfg.token.is_some() && cli::token_url_ok(&cfg.url).is_err();
        if refused {
            log("relay.json has a token for a non-wss URL; run `dat worker connector relay init <wss url> --force`");
        }
        !refused
    });
    let (listeners, addrs) = match listen {
        Listen::Bound(l) => (l, vec![]),
        Listen::FromProfile => (vec![], files::listen(root)?),
    };
    let relay_token = relay.as_ref().filter(|c| c.token.is_some()).map_or((None, None), |c| (c.token_id.clone(), c.token_expires_at));
    if let (id, Some(at)) = (&relay_token.0, relay_token.1) {
        let now = crate::db::now();
        if relay_token_note(id.as_deref(), Some(at), now).is_some() {
            log(&relay_token_log(id.as_deref(), at, now));
        }
    }
    if relay.is_none() && listeners.is_empty() && addrs.is_empty() {
        bail!("nothing to serve: run `dat worker connector relay init <url>`, or set connector.listen in config/local/worker/profile.yaml");
    }
    // Held while the connector runs: no other connector unlinks its socket. Bound before the
    // first read of controllers.json, so a `controllers_changed` from now on is one more refresh
    // (a `controllers rm` meanwhile never hears "the connector isn't running").
    let (ctl_listener, _ctl_lock) = bind_ctl(root)?;
    let (spawn, mut jobs) = mpsc::unbounded_channel::<Job>();
    let ctx = Arc::new(Ctx {
        root: root.to_path_buf(),
        key,
        allowed: watch::channel(Allowed::new()).0,
        replay: Mutex::new(files::Replay::new()),
        gates: Gates::new(MAX_HANDSHAKES, MAX_HANDSHAKES_PER_ORIGIN),
        pairings: Gates::new(MAX_PAIRINGS, MAX_PAIRINGS_PER_ORIGIN),
        refusals: Mutex::new(Refusals::new(std::time::Instant::now())),
        tuning,
        refreshing: Mutex::new(()),
        waiter: Mutex::new(None),
        secrets: Mutex::new(HashMap::new()),
        live: Mutex::new(HashMap::new()),
        left: Mutex::new(HashMap::new()),
        next_conn: AtomicU64::new(0),
        spawn,
        update: update.clone(),
        ready: watch::channel(update.is_none()).0,
        judge,
        relay_token,
    });
    let c = ctx.clone();
    // An unreadable file was logged, and admits nobody until it reads again.
    let _ = tokio::task::spawn_blocking(move || c.refresh()).await?;
    let mut set = tokio::task::JoinSet::new();
    let mut main = HashSet::new();
    main.insert(set.spawn(ctl::accept_loop(ctx.clone(), ctl_listener)).id());
    let mut recovery = update.map(|up| Recovery { up, early: false, said: String::new() });
    // A bad `update:` in the worker profile is logged now, and again whenever it changes (decision 18).
    if let Some(r) = &recovery {
        r.up.settings();
    }
    let mut loops = Some((listeners, relay));
    let mut ready = ready;
    if let Some(r) = recovery.as_mut() {
        serving(&mut jobs, &mut set, &main, r.early()).await?;
        let (l, relay) = loops.take().expect("the loops start once");
        start_loops(&ctx, &mut set, &mut main, l, &addrs, relay, tuning).await?;
        if let Some(r) = ready.take() {
            let _ = r.send(ctx.clone());
        }
    }
    // The daemon is dat-worker.service's: wait for it, never start it (nor restart it: that
    // ends its jobs). The owner's commands are served meanwhile. A daemon that runs but can't
    // serve this connector is reported, not waited on.
    let sock = connector_socket_path(root);
    let mut said = false;
    let mut probed: Option<Instant> = None;
    let mut no_sock_since: Option<Instant> = None;
    while UnixStream::connect(&sock).await.is_err() {
        if !said {
            log("waiting for the daemon (dat-worker.service)");
            said = true;
        }
        if probed.is_none_or(|t| t.elapsed() >= PROBE_EVERY) {
            probed = Some(Instant::now());
            let seen = probe_daemon(root).await;
            if let Some(why) = incompatible(&seen) {
                bail!("{why}");
            }
            if matches!(seen, DaemonSeen::Speaks(v, _) if v == proto::VERSION) {
                if no_sock_since.get_or_insert_with(Instant::now).elapsed() >= NO_CONNECTOR_SOCK {
                    bail!("the dat worker daemon running for this root serves no connector.sock; {RESTART_DAEMON}");
                }
            } else {
                no_sock_since = None;
            }
        }
        // A `resume_early` that failed is retried while the daemon is awaited (the apply it relaunches needs none).
        if let Some(r) = recovery.as_mut() {
            serving(&mut jobs, &mut set, &main, r.early()).await?;
        }
        serving(&mut jobs, &mut set, &main, tokio::time::sleep(tuning.daemon_poll)).await?;
    }
    if let Some((l, relay)) = loops.take() {
        start_loops(&ctx, &mut set, &mut main, l, &addrs, relay, tuning).await?;
    }
    if let Some(mut r) = recovery {
        while !serving(&mut jobs, &mut set, &main, r.resume()).await? {
            serving(&mut jobs, &mut set, &main, tokio::time::sleep(r.up.tuning.poll)).await?;
        }
        if !r.said.is_empty() {
            log("the update resumed");
        }
        ctx.ready.send_replace(true);
        let up = r.up.clone();
        set.spawn(async move { up.healthy_marker().await });
    }
    if let Some(r) = ready {
        let _ = r.send(ctx.clone());
    }
    loop {
        tokio::select! {
            Some(job) = jobs.recv() => {
                set.spawn(job);
            }
            Some(done) = set.join_next_with_id() => reaped(&main, done)?,
        }
    }
}

/// connector-ctl.sock, 0600 (a stale one is removed first), and the lock that makes it this
/// connector's: two connectors starting at once never unlink each other's socket.
pub(super) fn bind_ctl(root: &Path) -> Result<(tokio::net::UnixListener, std::fs::File)> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt};
    let p = files::ctl_path(root);
    let lp = files::ctl_lock_path(root);
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&lp).with_context(|| lp.display().to_string())?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("another connector is serving this root ({} is held)", lp.display()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e).with_context(|| lp.display().to_string()),
    }
    // Only a dead socket is removed: a live one is another connector's.
    match std::os::unix::net::UnixStream::connect(&p) {
        Ok(_) => bail!("another connector is serving this root ({} answers)", p.display()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {}
        Err(e) => return Err(e).with_context(|| p.display().to_string()),
    }
    match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| p.display().to_string()),
        _ => {}
    }
    let l = tokio::net::UnixListener::bind(&p).with_context(|| p.display().to_string())?;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    Ok((l, lock))
}

/// `dat worker connector serve`: always with a judge (R2d decision 13), with an updater on a layout install.
pub async fn run(root: &Path) -> Result<()> {
    // The self-update harness's failing release (R2d decision 12); nothing outside a DAT_E2E_HOOKS=1 build.
    crate::worker::e2e::connector_fault()?;
    let update = real_updater(root);
    let (r, up) = (root.to_path_buf(), update.clone());
    let judge = tokio::task::spawn_blocking(move || real_judge(r, up)).await?;
    serve_with(root, Listen::FromProfile, Tuning::default(), None, update, Some(Arc::new(judge))).await
}

/// The updater's judge, or a checkout's (no updater): its install, the process's layout (for `installing`) and the
/// real docker.
fn real_judge(root: PathBuf, update: Option<Arc<Updater>>) -> Judge {
    use crate::update::{layout::{Install, Layout}, sys::RealDocker};
    if let Some(up) = update {
        return Judge::of(&up);
    }
    let layout = Layout::for_process().unwrap_or_else(|_| Layout { home: "/nonexistent/dat-worker".into() });
    let install = match std::env::current_exe() {
        Ok(exe) => Install::of_exe(&exe, &layout),
        Err(_) => Install::Checkout { asset_root: "/nonexistent".into() },
    };
    Judge::new(root, install, layout, Arc::new(RealDocker { docker: "docker".into() }), None)
}

/// The updater of a layout install (this binary is `<home>/releases/<v>/…/dat`), over the real docker, systemd and
/// HTTPS. A checkout's connector has none (R2d still judges its hellos).
fn real_updater(root: &Path) -> Option<Arc<Updater>> {
    use crate::update::{engine::{Running, UpdateTuning}, fetch::Http, keys, layout::{Install, Layout}, sys::{RealDocker, RealSystemd}};
    let layout = match Layout::for_process() {
        Ok(l) => l,
        Err(e) => {
            log(&format!("no self-update: {e:#}"));
            return None;
        }
    };
    let exe = std::env::current_exe().ok()?;
    let install = Install::of_exe(&exe, &layout);
    if !matches!(install, Install::Layout { .. }) {
        return None;
    }
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        log("no self-update: HOME is not set, and the user units live under it");
        return None;
    };
    Some(Arc::new(Updater {
        root: root.to_path_buf(),
        layout,
        install,
        docker: Arc::new(RealDocker { docker: "docker".into() }),
        systemd: Arc::new(RealSystemd { home: home.into() }),
        fetch: Arc::new(Http),
        keys: keys::trusted(),
        // DAT_E2E_GIVE_UP_SECS shortens the 6 h bound in a DAT_E2E_HOOKS=1 build only (R2d decision 12).
        tuning: match crate::worker::e2e::give_up() {
            Some(give_up) => UpdateTuning { give_up, ..UpdateTuning::default() },
            None => UpdateTuning::default(),
        },
        now: Arc::new(crate::db::now),
        running: Running::default(),
    }))
}
