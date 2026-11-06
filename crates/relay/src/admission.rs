//! Who may own a room: anyone (`Open`), the rooms of an allow-list (`Rooms`, self-hosted), or
//! the holders of an org token in the org service's snapshot (`Tokens`, the hosted relay).
//!
//! A token never reaches this module's state: only its SHA-256 (the snapshot carries hashes,
//! and a bearer is hashed before it is looked up), and nothing here logs a hash or a token.
use crate::usage::{room_prefix, Usage, UsageKey};
use crate::{valid_id, CLOSE_ADMISSION, CLOSE_TOKEN};
use anyhow::Result;
use dat_org::clock::Clock;
use dat_org::wire::{AdmissionToken, RelayQuotas, Snapshot, UsageReport};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{watch, Notify};

#[derive(Clone, Debug, Default)]
pub enum Admission {
    /// Any owner may register any room.
    #[default]
    Open,
    /// Only the listed rooms may register.
    Rooms(AllowList),
    /// An owner needs a live org token (spec §7.3, §7.4).
    Tokens(Tokens),
}

/// The rooms a relay serves. Shared, so it can be replaced while running (SIGHUP).
#[derive(Clone, Debug)]
pub struct AllowList {
    rooms: Arc<RwLock<HashSet<String>>>,
    /// Bumped on every `set`, so live sockets can check whether their room is still listed.
    gen: Arc<watch::Sender<u64>>,
}

impl Default for AllowList {
    fn default() -> Self {
        AllowList::new([])
    }
}

impl AllowList {
    pub fn new(rooms: impl IntoIterator<Item = String>) -> AllowList {
        AllowList {
            rooms: Arc::new(RwLock::new(rooms.into_iter().collect())),
            gen: Arc::new(watch::channel(0).0),
        }
    }

    /// Replace the list; every socket of a room no longer listed is closed at once.
    pub fn set(&self, rooms: impl IntoIterator<Item = String>) {
        *self.rooms.write().unwrap_or_else(|e| e.into_inner()) = rooms.into_iter().collect();
        self.gen.send_modify(|g| *g += 1);
    }

    /// Changes on every `set`.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.gen.subscribe()
    }

    pub fn allows(&self, room: &str) -> bool {
        self.rooms
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(room)
    }

    pub fn len(&self) -> usize {
        self.rooms.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An allow-list file: one room per line; `#` starts a comment; blank lines are skipped.
pub fn parse_rooms(text: &str) -> Result<Vec<String>> {
    let mut rooms = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let room = line.split('#').next().unwrap_or_default().trim();
        if room.is_empty() {
            continue;
        }
        if !valid_id(room) {
            anyhow::bail!(
                "line {}: not a room id (22 base64url chars; `dat remote relay show` prints it)",
                i + 1
            );
        }
        rooms.push(room.to_string());
    }
    Ok(rooms)
}

/// An admitted owner token (never its secret). `Debug` omits the hash.
#[derive(Clone, PartialEq)]
pub struct Pass {
    pub hash: String,
    pub id: String,
    pub org: String,
    pub quotas: RelayQuotas,
    pub expires_at: Option<i64>,
}

impl fmt::Debug for Pass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pass")
            .field("id", &self.id)
            .field("org", &self.org)
            .field("quotas", &self.quotas)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: u16,
    pub reason: &'static str,
}

/// 4411's reason.
pub(crate) const TOKEN_REASON: &str = "token invalid, expired or revoked";
const BAD_TOKEN: Refused = Refused {
    code: CLOSE_TOKEN,
    reason: TOKEN_REASON,
};
const UNAVAILABLE: Refused = Refused {
    code: CLOSE_ADMISSION,
    reason: "admission unavailable",
};

/// The installed snapshot, indexed by token hash.
#[derive(Default)]
struct Loaded {
    fetched_at: Option<i64>,
    snapshot: Option<Snapshot>,
    by_hash: HashMap<String, AdmissionToken>,
}

struct Inner {
    clock: Clock,
    /// Seconds after the last fetch during which new rooms are still admitted.
    fail_open: i64,
    sweep: Duration,
    snap: RwLock<Loaded>,
    /// Bumped whenever a token may have stopped being valid: owner sockets re-check theirs.
    gen: watch::Sender<u64>,
    /// The clock at the previous `sweep`.
    swept: Mutex<i64>,
    /// This relay's usage counters and its id in usage reports (decisions 11-13); the id is
    /// random until `load_state` restores one.
    usage: Usage,
    /// The entries the last install dropped (token id, field): each is logged once per change.
    dropped: Mutex<HashSet<(String, &'static str)>>,
    /// Held while `admission.json` is written (decision 12).
    save: Mutex<()>,
    /// Snapshot fetches started (periodic or on demand).
    fetches: AtomicU64,
    /// Whether a fetch loop runs for this relay (`run_tokens`): only then is a refresh asked.
    fetcher: AtomicBool,
    /// On-demand refreshes asked for an unknown token.
    refresh: Mutex<Refresh>,
    /// Wakes the fetch loop for an asked refresh.
    wanted: Notify,
    /// The newest refresh number a finished fetch (started after it was asked) covered.
    served: watch::Sender<u64>,
}

/// The on-demand refreshes: the last one's clock, and how many were asked.
#[derive(Default)]
struct Refresh {
    last: Option<i64>,
    asked: u64,
}

/// Unknown tokens ask a snapshot fetch at most once per this many seconds, whoever asks.
const REFRESH_EVERY: i64 = 10;
/// How long an unknown token's registration waits for the asked fetch before its 4411.
const REFRESH_WAIT: Duration = Duration::from_secs(5);

/// Why `check` refused: an unknown token may be one minted after the last fetch.
enum Check {
    Refused(Refused),
    Unknown,
}

/// 16 random bytes, base64url (decision 12).
fn new_relay_id() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("os randomness");
    B64.encode(b)
}

/// The hosted relay's view of the org service. Cheap to clone; `Debug` prints counts only.
#[derive(Clone)]
pub struct Tokens(Arc<Inner>);

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let l = self.read();
        f.debug_struct("Tokens")
            .field("tokens", &l.by_hash.len())
            .field("fetched_at", &l.fetched_at)
            .finish()
    }
}

/// The token of an `Authorization: Bearer <token>` value, when it is a well-formed org token.
fn bearer_of(authorization: Option<&str>) -> Option<&str> {
    authorization
        .and_then(|v| v.trim().split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim())
        .filter(|t| dat_org::token::org_of(t).is_some())
}

/// The first quota field that is 0, if any (decision 20).
fn zero_quota(q: &RelayQuotas) -> Option<&'static str> {
    [
        ("rooms_per_token", q.rooms_per_token as u64),
        ("rooms_per_org", q.rooms_per_org as u64),
        ("splices_per_room", q.splices_per_room as u64),
        ("room_rate", q.room_rate),
        ("room_burst", q.room_burst),
        ("dials_per_ip_per_min", q.dials_per_ip_per_min as u64),
        ("pending_per_ip", q.pending_per_ip as u64),
    ]
    .into_iter()
    .find(|(_, v)| *v == 0)
    .map(|(name, _)| name)
}

/// A dat-org id: `prefix` (`t` for a token, `o` for an org) + 12 lowercase base32 characters.
fn org_style_id(s: &str, prefix: u8) -> bool {
    let b = s.as_bytes();
    b.len() == 13
        && b[0] == prefix
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(c))
}

/// Why an entry can't be served (a malformed id or org, decision 20's zero quota), if so.
fn unusable(t: &AdmissionToken) -> Option<&'static str> {
    if !org_style_id(&t.id, b't') {
        Some("id")
    } else if !org_style_id(&t.org, b'o') {
        Some("org")
    } else {
        zero_quota(&t.quotas)
    }
}

impl Tokens {
    /// Fail-open 600 s, sweep every 1 s.
    pub fn new(clock: Clock) -> Tokens {
        Tokens::with_timing(clock, Duration::from_secs(600), Duration::from_secs(1))
    }

    pub fn with_timing(clock: Clock, fail_open: Duration, sweep: Duration) -> Tokens {
        let now = clock();
        Tokens(Arc::new(Inner {
            clock,
            fail_open: i64::try_from(fail_open.as_secs()).unwrap_or(i64::MAX),
            sweep,
            snap: RwLock::new(Loaded::default()),
            gen: watch::channel(0).0,
            swept: Mutex::new(now),
            usage: Usage::new(new_relay_id()),
            dropped: Mutex::new(HashSet::new()),
            save: Mutex::new(()),
            fetches: AtomicU64::new(0),
            fetcher: AtomicBool::new(false),
            refresh: Mutex::new(Refresh::default()),
            wanted: Notify::new(),
            served: watch::channel(0).0,
        }))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Loaded> {
        self.0.snap.read().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.0.gen.send_modify(|g| *g += 1);
    }

    /// A good snapshot fetched at `fetched_at` (unix s); wakes every owner socket to re-check
    /// its token. Entries with a malformed id or org (one would get every usage batch it is in
    /// refused) or whose quotas have a zero field (decision 20) are dropped, each logged
    /// when the previous install didn't drop it too (decision 15); returns how many were
    /// dropped. Both the fetch and `load_state` install through here.
    pub fn install(&self, mut snapshot: Snapshot, fetched_at: i64) -> usize {
        let before = snapshot.tokens.len();
        let mut now_dropped = HashSet::new();
        snapshot.tokens.retain(|t| match unusable(t) {
            Some(field) => {
                now_dropped.insert((t.id.clone(), field));
                false
            }
            None => true,
        });
        let dropped = before - snapshot.tokens.len();
        for line in self.newly_dropped(now_dropped) {
            eprintln!("{line}");
        }
        let by_hash = snapshot
            .tokens
            .iter()
            .map(|t| (t.hash.clone(), t.clone()))
            .collect();
        *self.0.snap.write().unwrap_or_else(|e| e.into_inner()) = Loaded {
            fetched_at: Some(fetched_at),
            snapshot: Some(snapshot),
            by_hash,
        };
        self.wake();
        dropped
    }

    /// The log lines for this install's dropped entries: those the previous install didn't
    /// drop (with the same field), sorted.
    fn newly_dropped(&self, now: HashSet<(String, &'static str)>) -> Vec<String> {
        let mut last = self.0.dropped.lock().unwrap_or_else(|e| e.into_inner());
        let mut lines: Vec<String> = now
            .difference(&last)
            .map(|(id, field)| {
                // An id from the service or the file is untrusted: escaped, so it is one line.
                let id: String = id.escape_debug().take(80).collect();
                match *field {
                    "id" | "org" => format!("admission: dropped token {id}: malformed {field}"),
                    _ => format!("admission: dropped token {id}: quota {field} is 0"),
                }
            })
            .collect();
        lines.sort();
        *last = now;
        lines
    }

    /// The installed snapshot and its fetch time (persisting, Task 2).
    pub fn loaded(&self) -> Option<(Snapshot, i64)> {
        let l = self.read();
        Some((l.snapshot.clone()?, l.fetched_at?))
    }

    /// Decision 2's first two steps for a **control** socket's `Authorization` value: a missing,
    /// future or too old snapshot is 4412 whatever the token; then a missing, malformed, unknown
    /// or expired token is 4411.
    pub fn admit(&self, authorization: Option<&str>) -> Result<Pass, Refused> {
        self.admit_of(self.check(authorization))
    }

    /// `admit`, but a well-formed token the snapshot doesn't hold (one minted after the last
    /// fetch, say) first asks the fetch loop for a refresh, at most once per `REFRESH_EVERY`
    /// whoever asks, and waits up to `REFRESH_WAIT` for it before checking again. When the
    /// limit is reached and no asked fetch is under way, or no fetch loop runs, it is 4411 at
    /// once. Known tokens (live, expired) and the 4412 rules are `admit`'s.
    pub async fn admit_fresh(&self, authorization: Option<&str>) -> Result<Pass, Refused> {
        match self.check(authorization) {
            Err(Check::Unknown) => {}
            r => return self.admit_of(r),
        }
        let mut served = self.0.served.subscribe();
        let Some(n) = self.ask_refresh() else {
            return Err(BAD_TOKEN);
        };
        let _ = tokio::time::timeout(REFRESH_WAIT, served.wait_for(|s| *s >= n)).await;
        self.admit(authorization)
    }

    fn admit_of(&self, r: Result<Pass, Check>) -> Result<Pass, Refused> {
        r.map_err(|c| match c {
            Check::Refused(r) => r,
            Check::Unknown => BAD_TOKEN,
        })
    }

    /// The refresh to wait for: the one under way, or a new one when the last was asked
    /// `REFRESH_EVERY` or more ago (a clock gone back allows one). None: none may be asked.
    fn ask_refresh(&self) -> Option<u64> {
        if !self.0.fetcher.load(Ordering::Relaxed) {
            return None;
        }
        let now = self.now();
        let mut r = self.0.refresh.lock().unwrap_or_else(|e| e.into_inner());
        if r.asked > *self.0.served.borrow() {
            return Some(r.asked);
        }
        if r.last.is_some_and(|l| l <= now && now - l < REFRESH_EVERY) {
            return None;
        }
        r.last = Some(now);
        r.asked += 1;
        self.0.wanted.notify_one();
        Some(r.asked)
    }

    /// A fetch loop runs for this relay from now on: unknown tokens may ask it for a refresh.
    pub(crate) fn has_fetcher(&self) {
        self.0.fetcher.store(true, Ordering::Relaxed);
    }

    /// Resolves when a refresh is asked (a permit is kept while the loop is busy).
    pub(crate) async fn refresh_wanted(&self) {
        self.0.wanted.notified().await
    }

    /// A fetch starts: counted, and it covers every refresh asked so far, whose number is
    /// returned for `fetched`.
    pub(crate) fn fetching(&self) -> u64 {
        self.0.fetches.fetch_add(1, Ordering::Relaxed);
        self.0
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .asked
    }

    /// The fetch that `fetching` returned `covers` for ended (installed or failed): the
    /// registrations waiting for those refreshes check again.
    pub(crate) fn fetched(&self, covers: u64) {
        self.0.served.send_if_modified(|s| {
            let newer = covers > *s;
            if newer {
                *s = covers;
            }
            newer
        });
    }

    fn check(&self, authorization: Option<&str>) -> Result<Pass, Check> {
        let now = self.now();
        let l = self.read();
        // A future fetch time, or one whose age overflows, counts as no fetch (decision 2).
        let fresh = l.fetched_at.is_some_and(|at| {
            at <= now
                && now
                    .checked_sub(at)
                    .is_some_and(|age| age <= self.0.fail_open)
        });
        if !fresh {
            return Err(Check::Refused(UNAVAILABLE));
        }
        let bearer = bearer_of(authorization).ok_or(Check::Refused(BAD_TOKEN))?;
        let e = l
            .by_hash
            .get(&dat_org::token::hash(bearer))
            .ok_or(Check::Unknown)?;
        if e.expires_at.is_some_and(|x| x <= now) {
            return Err(Check::Refused(BAD_TOKEN));
        }
        Ok(Pass {
            hash: e.hash.clone(),
            id: e.id.clone(),
            org: e.org.clone(),
            quotas: e.quotas.clone(),
            expires_at: e.expires_at,
        })
    }

    /// Decision 1, for a **data** socket of a room owned with `pass`: Ok only for that same
    /// token while `valid(pass)`; never 4412 (the snapshot's age doesn't matter here).
    pub fn check_data(&self, authorization: Option<&str>, pass: &Pass) -> Result<(), Refused> {
        let bearer = bearer_of(authorization).ok_or(BAD_TOKEN)?;
        (dat_org::token::hash(bearer) == pass.hash && self.valid(pass))
            .then_some(())
            .ok_or(BAD_TOKEN)
    }

    /// Decision 4: the token is in the current snapshot and, by that snapshot's entry,
    /// unexpired, however old the snapshot is.
    pub fn valid(&self, pass: &Pass) -> bool {
        let now = self.now();
        self.read()
            .by_hash
            .get(&pass.hash)
            .is_some_and(|e| e.expires_at.is_none_or(|x| x > now))
    }

    /// Changes whenever a token may have stopped being valid.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.gen.subscribe()
    }

    /// Wakes every owner socket when a token's `expires_at` passed since the previous sweep.
    pub fn sweep(&self) {
        let now = self.now();
        let prev = std::mem::replace(
            &mut *self.0.swept.lock().unwrap_or_else(|e| e.into_inner()),
            now,
        );
        let expired = self
            .read()
            .by_hash
            .values()
            .any(|e| e.expires_at.is_some_and(|x| prev < x && x <= now));
        if expired {
            self.wake();
        }
    }

    pub fn sweep_every(&self) -> Duration {
        self.0.sweep
    }

    pub fn now(&self) -> i64 {
        (self.0.clock)()
    }

    /// This relay's id in usage reports and `admission.json`.
    pub fn relay_id(&self) -> String {
        self.0.usage.relay_id()
    }

    /// This relay's usage counters.
    pub fn usage(&self) -> Usage {
        self.0.usage.clone()
    }

    /// What a pair of `room`, owned with `pass`, counts its bytes and splices to.
    pub(crate) fn usage_key(&self, pass: &Pass, room: &str) -> UsageKey {
        UsageKey {
            usage: self.usage(),
            clock: self.0.clock.clone(),
            token_id: pass.id.clone(),
            room_prefix: room_prefix(room),
        }
    }

    /// Restores a persisted id with its counters (today's and the unsent days). Anything but
    /// 16 bytes of base64url is ignored (false), and so are the counters with it: posted under
    /// a new id they would be counted twice.
    pub(crate) fn restore_usage(
        &self,
        id: &str,
        today: Option<UsageReport>,
        unsent: Vec<UsageReport>,
    ) -> bool {
        if !valid_id(id) {
            return false;
        }
        self.0.usage.restore(id.to_string(), today, unsent);
        true
    }

    /// How many snapshot fetches the fetch loop has started.
    pub fn fetches(&self) -> u64 {
        self.0.fetches.load(Ordering::Relaxed)
    }

    /// Serialises the writers of `admission.json`.
    pub(crate) fn save_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0.save.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dat_org::clock::TestClock;
    use dat_org::token::hash;

    const T0: i64 = 1_900_000_000;

    fn tok(n: u8) -> String {
        format!(
            "dat_org_oaaaaaaaaaaaa_{}",
            std::iter::repeat_n(char::from(b'a' + n), 52).collect::<String>()
        )
    }

    /// Token `n`'s id: `t` + 12 base32 characters, as dat-org makes them.
    fn tid(n: u8) -> String {
        format!("taaaaaaaaaaa{}", char::from(b'a' + n))
    }

    fn entry(n: u8, expires_at: Option<i64>) -> AdmissionToken {
        AdmissionToken {
            hash: hash(&tok(n)),
            id: tid(n),
            org: "oaaaaaaaaaaaa".into(),
            quotas: RelayQuotas::default(),
            expires_at,
        }
    }

    fn snap(tokens: Vec<AdmissionToken>) -> Snapshot {
        Snapshot {
            issued_at: T0,
            tokens,
        }
    }

    fn auth(n: u8) -> String {
        format!("Bearer {}", tok(n))
    }

    fn code<T: fmt::Debug>(r: Result<T, Refused>) -> u16 {
        r.unwrap_err().code
    }

    #[test]
    fn check_data_ignores_staleness_but_not_revocation() {
        let clock = TestClock::new(T0);
        let t = Tokens::new(clock.clock());
        t.install(snap(vec![entry(1, None), entry(2, None)]), T0);
        let pass = t.admit(Some(&auth(1))).unwrap();
        clock.set(T0 + 10_000);
        assert_eq!(code(t.admit(Some(&auth(1)))), CLOSE_ADMISSION, "stale");
        assert_eq!(t.check_data(Some(&auth(1)), &pass), Ok(()));
        assert_eq!(code(t.check_data(Some(&auth(2)), &pass)), CLOSE_TOKEN);
        assert_eq!(code(t.check_data(None, &pass)), CLOSE_TOKEN);
        t.install(snap(vec![entry(2, None)]), T0 + 10_000);
        assert_eq!(code(t.check_data(Some(&auth(1)), &pass)), CLOSE_TOKEN);
        assert!(!t.valid(&pass));
    }

    #[test]
    fn admit_orders_staleness_before_the_token() {
        let clock = TestClock::new(T0);
        let t = Tokens::new(clock.clock());
        for a in [Some(auth(1)), Some("garbage".into()), None] {
            assert_eq!(code(t.admit(a.as_deref())), CLOSE_ADMISSION, "{a:?}");
        }
        t.install(snap(vec![entry(1, None)]), T0);
        assert_eq!(code(t.admit(Some(&auth(2)))), CLOSE_TOKEN);
        clock.set(T0 + 601);
        assert_eq!(code(t.admit(Some(&auth(2)))), CLOSE_ADMISSION);
        assert_eq!(code(t.admit(Some(&auth(1)))), CLOSE_ADMISSION);
        // An overflowing age is no fetch either.
        t.install(snap(vec![entry(1, None)]), i64::MIN);
        assert_eq!(code(t.admit(Some(&auth(1)))), CLOSE_ADMISSION);
    }

    #[test]
    fn bearer_parsing() {
        let clock = TestClock::new(T0);
        let t = Tokens::new(clock.clock());
        t.install(snap(vec![entry(1, None)]), T0);
        for ok in [format!("Bearer {}", tok(1)), format!("bearer {}", tok(1))] {
            assert_eq!(t.admit(Some(&ok)).unwrap().id, tid(1), "{ok}");
        }
        for bad in [
            format!("Basic {}", tok(1)),
            "Bearer".into(),
            String::new(),
            tok(1),
        ] {
            assert_eq!(code(t.admit(Some(&bad))), CLOSE_TOKEN, "{bad}");
        }
    }

    #[test]
    fn expiry_wakes_on_the_sweep_and_install_always_wakes() {
        let clock = TestClock::new(T0);
        let t = Tokens::new(clock.clock());
        t.install(snap(vec![entry(1, Some(T0 + 5))]), T0);
        let pass = t.admit(Some(&auth(1))).unwrap();
        let mut rx = t.subscribe();
        rx.mark_unchanged();
        t.sweep();
        assert!(!rx.has_changed().unwrap(), "nothing expired");
        clock.set(T0 + 5);
        assert!(!t.valid(&pass));
        t.sweep();
        assert!(rx.has_changed().unwrap());
        rx.mark_unchanged();
        t.install(snap(vec![]), T0 + 5);
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn debug_never_prints_hashes() {
        let t = Tokens::new(TestClock::new(T0).clock());
        t.install(snap(vec![entry(1, None)]), T0);
        let d = format!("{t:?}");
        let longest_hex_run = d
            .split(|c: char| !c.is_ascii_hexdigit())
            .map(str::len)
            .max()
            .unwrap_or(0);
        assert!(longest_hex_run < 64, "{d}");
        assert!(d.contains("tokens: 1"), "{d}");
        let d = format!("{:?}", Admission::Tokens(t));
        assert!(!d.contains(&hash(&tok(1))), "{d}");
    }

    #[test]
    fn pass_debug_omits_the_hash() {
        let t = Tokens::new(TestClock::new(T0).clock());
        t.install(snap(vec![entry(1, None)]), T0);
        let d = format!("{:?}", t.admit(Some(&auth(1))).unwrap());
        assert!(!d.contains(&hash(&tok(1))) && !d.contains("hash"), "{d}");
        assert!(d.contains(&tid(1)), "{d}");
    }

    #[test]
    fn a_relay_id_is_fresh_and_only_a_valid_one_is_restored() {
        let a = Tokens::new(TestClock::new(T0).clock());
        let b = Tokens::new(TestClock::new(T0).clock());
        assert!(valid_id(&a.relay_id()) && a.relay_id() != b.relay_id());
        let before = a.relay_id();
        assert!(!a.restore_usage("short", None, vec![]));
        assert_eq!(a.relay_id(), before);
        assert!(a.restore_usage(&b.relay_id(), None, vec![]));
        assert_eq!(a.relay_id(), b.relay_id());
    }

    #[test]
    fn a_dropped_entry_is_logged_once_per_change() {
        let t = Tokens::new(TestClock::new(T0).clock());
        let set = |v: &[(&str, &'static str)]| {
            v.iter()
                .map(|(id, f)| (id.to_string(), *f))
                .collect::<HashSet<_>>()
        };
        let line = |id: &str, f: &str| format!("admission: dropped token {id}: quota {f} is 0");
        assert_eq!(
            t.newly_dropped(set(&[("a", "room_rate")])),
            vec![line("a", "room_rate")]
        );
        assert!(
            t.newly_dropped(set(&[("a", "room_rate")])).is_empty(),
            "same as before"
        );
        assert_eq!(
            t.newly_dropped(set(&[("a", "room_burst"), ("b", "room_rate")])),
            vec![line("a", "room_burst"), line("b", "room_rate")]
        );
        assert!(t.newly_dropped(set(&[])).is_empty());
        assert_eq!(
            t.newly_dropped(set(&[("a", "room_burst")])),
            vec![line("a", "room_burst")],
            "dropped again after a fix"
        );
    }

    #[test]
    fn entries_with_a_malformed_id_or_org_are_dropped_and_logged_escaped() {
        let t = Tokens::new(TestClock::new(T0).clock());
        let mut forged = entry(2, None);
        forged.id = "t\nadmission: forged line".into();
        let mut no_org = entry(3, None);
        no_org.org = String::new();
        let mut short = entry(4, None);
        short.id = "t1".into();
        let mut upper = entry(5, None);
        upper.org = "oAAAAAAAAAAAA".into();
        assert_eq!(
            t.install(snap(vec![entry(1, None), forged, no_org, short, upper]), T0),
            4
        );
        let (s, _) = t.loaded().unwrap();
        assert_eq!(s.tokens, vec![entry(1, None)]);
        assert_eq!(code(t.admit(Some(&auth(2)))), CLOSE_TOKEN);
        // Each log line is one line, the id escaped.
        let lines = t.newly_dropped(
            [("t\nx".to_string(), "id"), (tid(9), "org")]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            lines,
            vec![
                "admission: dropped token t\\nx: malformed id".to_string(),
                format!("admission: dropped token {}: malformed org", tid(9)),
            ]
        );
    }

    #[test]
    fn loaded_returns_the_filtered_snapshot() {
        let t = Tokens::new(TestClock::new(T0).clock());
        assert!(t.loaded().is_none());
        let mut bad = entry(2, None);
        bad.quotas.pending_per_ip = 0;
        assert_eq!(t.install(snap(vec![entry(1, None), bad]), T0 - 3), 1);
        let (s, at) = t.loaded().unwrap();
        assert_eq!((s.tokens, at), (vec![entry(1, None)], T0 - 3));
    }
}
