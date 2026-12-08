use super::*;

pub(super) type Ws = WebSocketStream<TcpStream>;

/// What a data socket hands to the phone task waiting for it. Holding the guard keeps the
/// host's slot (its IP's, or its token's) for as long as the pair lives.
pub(super) struct Handoff {
    pub(super) ws: Ws,
    pub(super) _guard: Guard,
    /// `Tokens` mode: the token the data socket presented, the room's owner token when it came.
    /// The pair belongs to it (its revocation ends the pair, its usage counts the pair), not to
    /// the token the dialer was announced under: after a same-org takeover (a rotation) the new
    /// token's data socket carries the pair. Pairs spliced before a takeover stay with the old
    /// token, whose data socket carries them.
    pub(super) pass: Option<Pass>,
}

/// An open socket's slot: per client IP, or, for an admitted owner in `Tokens` mode, per token
/// (decision 8). Only held, never read: dropping it gives the slot back.
pub(super) enum Guard {
    Ip { _slot: IpGuard },
    Token { _slot: TokenGuard },
}

pub(super) struct Room {
    pub(super) gen: u64,
    /// Dropping this sender tells the control task it was replaced.
    pub(super) control: mpsc::Sender<String>,
    pub(super) pending: HashMap<String, oneshot::Sender<Handoff>>,
    /// The owner's token in `Tokens` mode.
    pub(super) pass: Option<Pass>,
    /// What outlives this registration: the room's reservations (`State::per_room`).
    pub(super) shared: Arc<PerRoom>,
}

/// Index of the live `PerRoom`s by room id.
pub(super) type PerRooms = Arc<Mutex<HashMap<String, Weak<PerRoom>>>>;

/// A room's state that outlives one owner registration: it lives while the room is registered
/// or any of its dialers' tasks runs, so a takeover or a reconnect of the owner finds the pairs
/// that are still open (decision 6). Keyed by room id in `State::per_room`.
pub(super) struct PerRoom {
    room: String,
    /// Dialers admitted and not yet ended, waiting, handed off or spliced (decision 6).
    pub(super) reserved: AtomicUsize,
    /// The token bucket every pair of the room shares (decision 9), made by the registration
    /// that created this `PerRoom` and kept by a takeover or a reconnect.
    pub(super) bucket: Option<Arc<Bucket>>,
    /// Woken when a pair of the room goes over the daily cap: the others close too.
    pub(super) capped: Arc<Notify>,
    /// `Tokens` mode: (token id, org) of the room's latest owner. The room counts against both
    /// quotas while this lives, registered or not: a room whose control socket ended still
    /// holds its pairs, and so its bucket.
    pub(super) owner: Mutex<Option<(String, String)>>,
    index: PerRooms,
}

impl Drop for PerRoom {
    fn drop(&mut self) {
        let mut index = locked(&self.index);
        // A newer entry for the room (one registered after this one died) stays.
        if index.get(&self.room).is_some_and(|w| w.strong_count() == 0) {
            index.remove(&self.room);
        }
    }
}

/// One dialer's place in its room's `reserved` count, from admission to the end of its task.
pub(super) struct SpliceSlot(pub(super) Arc<PerRoom>);

impl SpliceSlot {
    pub(super) fn new(shared: &Arc<PerRoom>) -> SpliceSlot {
        shared.reserved.fetch_add(1, Ordering::Relaxed);
        SpliceSlot(shared.clone())
    }
}

impl Drop for SpliceSlot {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct State {
    pub(super) limits: Limits,
    pub(super) rooms: Mutex<HashMap<String, Room>>,
    ips: Mutex<HashMap<IpAddr, usize>>,
    /// Upgrades in progress per TCP peer.
    upgrading: Mutex<HashMap<IpAddr, usize>>,
    pub(super) gen: AtomicU64,
    pub(super) upgrades: Arc<Semaphore>,
    /// Open sockets per owner token id (decision 8).
    pub(super) tokens_open: Mutex<HashMap<String, usize>>,
    /// Dials per room and source IP (decision 7).
    pub(super) dials: Arc<Mutex<DialRates>>,
    /// Each room's `PerRoom` while anything holds it.
    pub(super) per_room: PerRooms,
    /// Self-hosted: each room's bytes today (decision 10); outlives the rooms.
    day_bytes: DayBytes,
}

pub(super) fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A slot in one of the per-IP counts; dropping it gives the slot back.
pub(super) struct IpGuard {
    state: Arc<State>,
    ip: IpAddr,
    upgrade: bool,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut ips = locked(self.state.count(self.upgrade));
        if let Some(n) = ips.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                ips.remove(&self.ip);
            }
        }
    }
}

/// A slot in a token's open-socket count; dropping it gives the slot back.
pub(super) struct TokenGuard {
    state: Arc<State>,
    id: String,
}

impl Drop for TokenGuard {
    fn drop(&mut self) {
        let mut open = locked(&self.state.tokens_open);
        if let Some(n) = open.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.id);
            }
        }
    }
}

/// The most sockets a token's owner may hold open (decision 8): every room it may own, each with
/// its control socket, its waiting dialers' and its spliced pairs' data sockets.
pub(super) fn token_cap(pass: &Pass, max_pending: usize) -> usize {
    let q = &pass.quotas;
    (q.rooms_per_token as usize).saturating_mul(
        1usize
            .saturating_add(max_pending)
            .saturating_add(q.splices_per_room as usize),
    )
}

/// The reason sent with an owner-side close code.
pub(super) fn reason_of(code: u16) -> &'static str {
    match code {
        CLOSE_TOKEN => admission::TOKEN_REASON,
        _ => "room not allowed",
    }
}

/// The log line for a room that `State::dropped` ended.
pub(super) fn dropped_why(code: u16) -> &'static str {
    match code {
        CLOSE_TOKEN => "token no longer valid",
        _ => "room dropped by reload",
    }
}

impl State {
    pub(super) fn new(limits: Limits) -> State {
        State {
            limits,
            rooms: Mutex::new(HashMap::new()),
            ips: Mutex::new(HashMap::new()),
            upgrading: Mutex::new(HashMap::new()),
            gen: AtomicU64::new(0),
            upgrades: Arc::new(Semaphore::new(MAX_UPGRADES)),
            tokens_open: Mutex::new(HashMap::new()),
            dials: Arc::default(),
            per_room: Arc::default(),
            day_bytes: Arc::default(),
        }
    }

    /// `room`'s live `PerRoom` (with its own bucket), or a fresh one with `bucket`.
    pub(super) fn per_room(&self, room: &str, bucket: Option<Bucket>) -> Arc<PerRoom> {
        let mut index = locked(&self.per_room);
        if let Some(p) = index.get(room).and_then(Weak::upgrade) {
            return p;
        }
        let p = Arc::new(PerRoom {
            room: room.to_string(),
            reserved: AtomicUsize::new(0),
            bucket: bucket.map(Arc::new),
            capped: Arc::default(),
            owner: Mutex::new(None),
            index: self.per_room.clone(),
        });
        index.insert(room.to_string(), Arc::downgrade(&p));
        p
    }

    /// Every live `PerRoom` but `room`'s (its own entry, a takeover or a reconnect, never counts
    /// against its quotas). Returned, not inspected under the index lock: dropping the last
    /// holder of one locks the index.
    pub(super) fn live_rooms(&self, room: &str) -> Vec<Arc<PerRoom>> {
        locked(&self.per_room)
            .iter()
            .filter(|(id, _)| id.as_str() != room)
            .filter_map(|(_, w)| w.upgrade())
            .collect()
    }

    /// Self-hosted: `room`'s daily byte cap, if one is set (never in `Tokens` mode).
    pub(super) fn daily(&self, room: &str) -> Option<Daily> {
        if matches!(self.limits.admission, Admission::Tokens(_)) {
            return None;
        }
        let cap = self.limits.room_bytes_per_day?;
        Some(Daily::new(
            self.day_bytes.clone(),
            room,
            cap,
            self.limits.clock.clone(),
        ))
    }

    /// Whether the allow-list lets hosts register `room` (always outside `Rooms` mode).
    pub(super) fn allowed(&self, room: &str) -> bool {
        match &self.limits.admission {
            Admission::Rooms(list) => list.allows(room),
            _ => true,
        }
    }

    /// Resolves with the owner-side close code once `room` (with `pass`) may no longer be
    /// served: 4403 when an allow-list reload dropped it, 4411 when `pass` is no longer valid;
    /// never in `Open` mode.
    /// It checks before it waits, and that order matters: a socket that starts after the
    /// reload (a handoff that landed just before it) is stopped on its first poll.
    /// Each socket decides on its own poll, so a quick drop-and-restore may drop some of the
    /// room's sockets and not others.
    pub(super) async fn dropped(&self, room: &str, pass: Option<&Pass>) -> u16 {
        // Each arm subscribes before its check: a change right after the check still wakes it.
        match (&self.limits.admission, pass) {
            (Admission::Rooms(list), _) => {
                let mut rx = list.subscribe();
                loop {
                    if !list.allows(room) {
                        return CLOSE_FORBIDDEN;
                    }
                    if rx.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
            (Admission::Tokens(t), Some(p)) => {
                let mut rx = t.subscribe();
                loop {
                    if !t.valid(p) {
                        return CLOSE_TOKEN;
                    }
                    if rx.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
            _ => std::future::pending().await,
        }
    }

    fn count(&self, upgrade: bool) -> &Mutex<HashMap<IpAddr, usize>> {
        if upgrade {
            &self.upgrading
        } else {
            &self.ips
        }
    }

    /// An open-socket slot for `ip`.
    pub(super) fn ip_slot(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        self.slot(ip, false, self.limits.max_per_ip)
    }

    /// An upgrade-in-progress slot for the TCP peer `ip`.
    pub(super) fn upgrade_slot(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        self.slot(ip, true, MAX_UPGRADES_PER_IP)
    }

    /// A socket slot for token `id`, under decision 8's cap.
    pub(super) fn token_slot(self: &Arc<Self>, id: &str, cap: usize) -> Option<TokenGuard> {
        let mut open = locked(&self.tokens_open);
        let n = open.entry(id.to_string()).or_insert(0);
        if *n >= cap {
            if *n == 0 {
                open.remove(id);
            }
            return None;
        }
        *n += 1;
        Some(TokenGuard {
            state: self.clone(),
            id: id.to_string(),
        })
    }

    fn slot(self: &Arc<Self>, ip: IpAddr, upgrade: bool, cap: usize) -> Option<IpGuard> {
        let ip = ip_key(ip);
        let mut ips = locked(self.count(upgrade));
        let n = ips.entry(ip).or_insert(0);
        if *n >= cap {
            return None;
        }
        *n += 1;
        Some(IpGuard {
            state: self.clone(),
            ip,
            upgrade,
        })
    }
}
