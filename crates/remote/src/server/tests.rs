use super::*;

fn ctx(dir: &Path, allowed: &[u8]) -> Ctx {
    let set: HashSet<Vec<u8>> = [allowed.to_vec()].into();
    let (allowed_tx, allowed) = watch::channel(set);
    Ctx {
        host: Arc::new(Host::new(dir.to_path_buf())),
        dir: dir.to_path_buf(),
        key: Keypair::generate(),
        tuning: Tuning {
            poll_every: Duration::from_secs(3),
            write_timeout: Duration::from_secs(15),
            ping_every: Duration::from_secs(30),
            idle_after: Duration::from_secs(90),
        },
        terms: None,
        allowed_tx,
        allowed,
        events: broadcast::channel(4).0,
        handshakes: Arc::new(Semaphore::new(1)),
        per_ip: Arc::default(),
        stamps: std::sync::Mutex::default(),
        generations: std::sync::Mutex::default(),
        refusals: std::sync::Mutex::new(Refusals::new(Instant::now())),
        refreshing: std::sync::Mutex::new(()),
        sessions: Arc::default(),
    }
}

/// A peer whose input never stops: every recv is ready at once. On its 100th frame it has
/// the host publish an event; after `total` frames it hangs up. Sends are logged with the
/// number of frames received by then.
struct Flood {
    n: usize,
    total: usize,
    events: broadcast::Sender<(String, Value)>,
    sent: Arc<std::sync::Mutex<Vec<(usize, Frame)>>>,
}

impl FrameIo for Flood {
    async fn send(&mut self, f: &Frame) -> Result<()> {
        self.sent.lock().unwrap().push((self.n, f.clone()));
        Ok(())
    }
    async fn recv(&mut self) -> Result<Option<Frame>> {
        self.n += 1;
        if self.n == 100 {
            let _ = self.events.send(("inbox-changed".into(), json!(1)));
        }
        Ok((self.n <= self.total).then(|| Frame::Term {
            session: 9,
            data: b"x".to_vec(),
        }))
    }
}

#[tokio::test]
async fn endless_input_does_not_starve_events() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path(), b"k");
    let sent = Arc::new(std::sync::Mutex::new(vec![]));
    let f = Flood {
        n: 0,
        total: 10_000,
        events: c.events.clone(),
        sent: sent.clone(),
    };
    device(&c, f, None).await.unwrap();
    let ev = Frame::Json(json!({"event": "inbox-changed", "payload": 1}));
    let sent = sent.lock().unwrap();
    let at = sent.iter().find(|(_, s)| *s == ev).map(|(n, _)| *n);
    assert_eq!(
        at,
        Some(100),
        "the event goes out in the pass after it was published"
    );
}

#[test]
fn the_newest_stamp_wins_even_if_its_connection_starts_first() {
    let dir = tempfile::tempdir().unwrap();
    let key = b"phone".to_vec();
    let c = ctx(dir.path(), &key);
    let (older, newer) = ([1u8; 12], [2u8; 12]);
    c.check(&key, &older).unwrap();
    c.check(&key, &newer).unwrap();
    // The newer connection reaches its loop first; the older one arrives late and must leave.
    let g = c.generation(&key).unwrap();
    assert_eq!(*g.borrow(), newer);
    assert_eq!(c.check(&key, &older), Err("replayed handshake"));
    assert_eq!(c.check(b"other", &[3u8; 12]), Err("unknown device"));
    assert_eq!(*c.generation(&key).unwrap().borrow(), newer);
}

#[test]
fn the_relay_state_logs_a_line_only_when_it_changes() {
    use crate::room::Event;
    let dir = tempfile::tempdir().unwrap();
    let lines = || {
        std::fs::read_to_string(dir.path().join("remote.log"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let taken = || Event::Closed {
        code: RELAY_REPLACED,
        reason: String::new(),
        registered: true,
    };
    let mut state = RelayState::default();
    state.on(dir.path(), &taken());
    state.on(dir.path(), &taken());
    assert_eq!(lines(), 1, "the same takeover twice is one line");
    state.on(dir.path(), &Event::Connected);
    state.on(dir.path(), &taken());
    assert_eq!(lines(), 3, "connected, then taken over again");
    let log = std::fs::read_to_string(dir.path().join("remote.log")).unwrap();
    assert!(log.contains("relay: another host took this room over"));
    assert!(log.contains("relay connected"));
}

#[test]
fn refusal_lines_are_rate_limited_per_window() {
    let t0 = Instant::now();
    let mut r = Refusals::new(t0);
    let n: usize = (0..25)
        .map(|i| r.note(t0, Some(format!("refused {i}"))).len())
        .sum();
    assert_eq!(n, REFUSALS_PER_WINDOW as usize);
    assert!(r.note(t0 + Duration::from_secs(30), None).is_empty());
    let later = r.note(t0 + REFUSAL_WINDOW, Some("refused again".into()));
    assert_eq!(later, ["… 5 refusals not logged", "refused again"]);
    assert!(
        r.note(t0 + 3 * REFUSAL_WINDOW, None).is_empty(),
        "nothing dropped, nothing to say"
    );
}
