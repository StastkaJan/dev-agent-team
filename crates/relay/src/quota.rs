//! Relay limits (spec §7.3): dials per room per source IP (hosted), a room's token bucket, and
//! a self-hosted room's bytes per UTC day.
use crate::usage::UsageKey;
use anyhow::{bail, Context};
use dat_org::clock::Clock;
use dat_org::wire::RelayQuotas;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// The span of the dial-rate window.
const WINDOW: Duration = Duration::from_secs(60);
/// Below this many windows a sweep of stale ones isn't worth it.
const SWEEP_FLOOR: usize = 64;

/// One (room, ip_key)'s recent dial instants (oldest first) and its dialers waiting now.
#[derive(Default)]
struct Window {
    times: VecDeque<Instant>,
    pending: usize,
}

impl Window {
    fn prune(&mut self, now: Instant) {
        while self
            .times
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= WINDOW)
        {
            self.times.pop_front();
        }
    }

    fn is_empty(&self) -> bool {
        self.times.is_empty() && self.pending == 0
    }
}

/// Dials per (room, ip_key): a 60 s window of dial instants and the number waiting (decision 7).
#[derive(Default)]
pub(crate) struct DialRates {
    by: HashMap<(String, IpAddr), Window>,
    /// Windows kept after the last sweep of stale ones; the next sweep runs at twice as many.
    swept: usize,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl DialRates {
    /// Ok(a guard that frees the pending slot on drop) or Err(()) → 4429. `ip` is already an
    /// `ip_key`.
    pub(crate) fn admit(
        this: &Arc<Mutex<DialRates>>,
        room: &str,
        ip: IpAddr,
        q: &RelayQuotas,
        now: Instant,
    ) -> Result<DialGuard, ()> {
        let mut d = locked(this);
        // Bounded memory: windows nobody dialed through for a minute go, amortised.
        if d.by.len() >= SWEEP_FLOOR.max(2 * d.swept) {
            d.by.retain(|_, w| {
                w.prune(now);
                !w.is_empty()
            });
            d.swept = d.by.len();
        }
        let key = (room.to_string(), ip);
        let w = d.by.entry(key.clone()).or_default();
        w.prune(now);
        if w.times.len() >= q.dials_per_ip_per_min as usize
            || w.pending >= q.pending_per_ip as usize
        {
            if w.is_empty() {
                d.by.remove(&key);
            }
            return Err(());
        }
        w.times.push_back(now);
        w.pending += 1;
        Ok(DialGuard {
            rates: this.clone(),
            key,
        })
    }
}

/// A dialer's place among its (room, ip)'s waiting ones.
pub(crate) struct DialGuard {
    rates: Arc<Mutex<DialRates>>,
    key: (String, IpAddr),
}

impl Drop for DialGuard {
    /// Removes the pending count; drops the window once it holds nothing.
    fn drop(&mut self) {
        let mut d = locked(&self.rates);
        if let Some(w) = d.by.get_mut(&self.key) {
            w.pending = w.pending.saturating_sub(1);
            w.prune(Instant::now());
            if w.is_empty() {
                d.by.remove(&self.key);
            }
        }
    }
}

/// A room's rate: bytes per second sustained, and the burst (spec §7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate {
    pub per_sec: u64,
    pub burst: u64,
}

/// `512K`, `8M`, `1G`, or plain bytes; binary units.
pub fn parse_size(s: &str) -> anyhow::Result<u64> {
    let (digits, shift) = match s.as_bytes().last() {
        Some(b'K') => (&s[..s.len() - 1], 10),
        Some(b'M') => (&s[..s.len() - 1], 20),
        Some(b'G') => (&s[..s.len() - 1], 30),
        _ => (s, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        bail!("a size is a number of bytes with an optional K, M or G suffix, not {s:?}");
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .with_context(|| format!("size {s:?} is too large"))
}

/// A size flag that must be more than 0.
pub fn parse_positive_size(s: &str) -> anyhow::Result<u64> {
    match parse_size(s)? {
        0 => bail!("must be more than 0"),
        n => Ok(n),
    }
}

/// `--room-rate`: a positive size per second, with a burst of 8× (decision 10).
pub fn parse_rate(s: &str) -> anyhow::Result<Rate> {
    let per_sec = parse_positive_size(s)?;
    let burst = per_sec
        .checked_mul(8)
        .with_context(|| format!("rate {s:?} is too large"))?;
    Ok(Rate { per_sec, burst })
}

/// A bucket's level and its configuration.
struct Level {
    /// Tokens (negative while in debt).
    tokens: f64,
    /// When they were last refilled.
    at: Instant,
    rate: f64,
    burst: f64,
}

impl Level {
    /// Refill up to `now` at the current rate.
    fn refill(&mut self, now: Instant) {
        self.tokens = (self.tokens
            + now.saturating_duration_since(self.at).as_secs_f64() * self.rate)
            .min(self.burst);
        self.at = self.at.max(now);
    }
}

/// A token bucket shared by every pair of a room, both directions (decision 9).
pub struct Bucket {
    state: Mutex<Level>,
    /// Bumped by `set_rate`: a waiting taker recomputes its wait at the new rate.
    changed: tokio::sync::watch::Sender<u64>,
    /// Takers wait in turn (tokio's mutex is FIFO): a stream of small messages can't keep a
    /// large one waiting for ever.
    turn: tokio::sync::Mutex<()>,
}

impl Bucket {
    /// Starts full; `None` when `per_sec` or `burst` is 0 (decision 9). Positive values are used
    /// as given.
    pub fn new(r: Rate) -> Option<Bucket> {
        if r.per_sec == 0 || r.burst == 0 {
            return None;
        }
        Some(Bucket {
            state: Mutex::new(Level {
                tokens: r.burst as f64,
                at: Instant::now(),
                rate: r.per_sec as f64,
                burst: r.burst as f64,
            }),
            turn: tokio::sync::Mutex::new(()),
            changed: tokio::sync::watch::channel(0).0,
        })
    }

    /// A new registration's rate (decision 5: quotas apply from the next registration), for
    /// every pair of the room from `now`. The level carries over: refilled at the old rate up to
    /// `now`, then capped at the new burst; a debt stays. A zero field is ignored.
    pub(crate) fn set_rate(&self, r: Rate, now: Instant) {
        if r.per_sec == 0 || r.burst == 0 {
            return;
        }
        let mut l = locked(&self.state);
        l.refill(now);
        l.rate = r.per_sec as f64;
        l.burst = r.burst as f64;
        l.tokens = l.tokens.min(l.burst);
        drop(l);
        self.changed.send_modify(|g| *g += 1);
    }

    /// Waits until `n` bytes may pass. A `set_rate` while waiting recomputes the wait at the
    /// new rate (subscribed before the first reserve: no change is missed).
    pub async fn take(&self, n: usize) {
        let _turn = self.turn.lock().await;
        let mut changed = self.changed.subscribe();
        while let Some(wait) = self.reserve(n, Instant::now()) {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = changed.changed() => {}
            }
        }
    }

    /// At `now`: charges all of `n` once the bucket holds `min(n, burst)` (the level may go
    /// negative: later takers pay the debt) and answers None, else how long to wait first.
    fn reserve(&self, n: usize, now: Instant) -> Option<Duration> {
        let mut l = locked(&self.state);
        l.refill(now);
        let (n, need) = (n as f64, (n as f64).min(l.burst));
        if l.tokens >= need {
            l.tokens -= n;
            return None;
        }
        // At most (2 × the largest message) / rate: finite and small enough for a Duration.
        Some(Duration::from_secs_f64((need - l.tokens) / l.rate))
    }
}

/// Rooms a day's byte records hold at most.
const MAX_DAY_ROOMS: usize = 100_000;

/// A self-hosted relay's bytes per room for one UTC day. Only that day's rooms are held: the
/// first charge of a new day drops them all (decision 19), whichever room it is for.
pub(crate) struct DayMap {
    day: String,
    rooms: HashMap<String, u64>,
    /// At most this many rooms. A day's record is never dropped before the day ends (that
    /// would reset its cap): once full, a room without a record counts as at its cap (no new
    /// dialer, 4429; a pair's next message closes it) until UTC midnight.
    max: usize,
}

impl Default for DayMap {
    fn default() -> Self {
        DayMap::with_max(MAX_DAY_ROOMS)
    }
}

impl DayMap {
    pub(crate) fn with_max(max: usize) -> DayMap {
        DayMap {
            day: String::new(),
            rooms: HashMap::new(),
            max: max.max(1),
        }
    }

    /// The day holds `max` rooms, none of them `room`.
    fn full_without(&self, room: &str) -> bool {
        self.rooms.len() >= self.max && !self.rooms.contains_key(room)
    }

    /// Makes `today` the map's day: an older day's records go.
    fn roll(&mut self, today: &str) {
        if self.day != today {
            self.rooms.clear();
            self.day = today.to_string();
        }
    }
}

pub(crate) type DayBytes = Arc<Mutex<DayMap>>;

/// One room's daily byte cap (decision 10).
pub(crate) struct Daily {
    days: DayBytes,
    room: String,
    cap: u64,
    clock: Clock,
}

impl Daily {
    pub(crate) fn new(days: DayBytes, room: &str, cap: u64, clock: Clock) -> Daily {
        Daily {
            days,
            room: room.to_string(),
            cap,
            clock,
        }
    }

    fn today(&self) -> String {
        dat_org::day::utc_day((self.clock)())
    }

    /// Counts `n` bytes; false once today's bytes are over the cap.
    pub(crate) fn add(&self, n: u64) -> bool {
        let today = self.today();
        let mut days = locked(&self.days);
        days.roll(&today);
        if days.full_without(&self.room) {
            return false;
        }
        let e = days.rooms.entry(self.room.clone()).or_insert(0);
        *e = e.saturating_add(n);
        *e <= self.cap
    }

    /// Whether today's bytes reached the cap: new dialers wait for UTC midnight.
    pub(crate) fn at_cap(&self) -> bool {
        let today = self.today();
        let days = locked(&self.days);
        days.day == today
            && (days.full_without(&self.room)
                || days.rooms.get(&self.room).is_some_and(|b| *b >= self.cap))
    }
}

/// What one pair's bytes are charged to.
pub(crate) struct Charge {
    pub bucket: Option<Arc<Bucket>>,
    /// Self-hosted: the room's daily cap.
    pub daily: Option<Daily>,
    /// Hosted: the owner token's usage counters for the room's prefix (decision 11).
    pub usage: Option<UsageKey>,
    /// Bytes carried to the room's owner, and from it.
    pub to_owner: AtomicU64,
    pub from_owner: AtomicU64,
    /// The room's: woken when one of its pairs goes over the daily cap, so the others close too.
    capped: Arc<Notify>,
}

impl Charge {
    pub(crate) fn new(
        bucket: Option<Arc<Bucket>>,
        daily: Option<Daily>,
        usage: Option<UsageKey>,
        capped: Arc<Notify>,
    ) -> Charge {
        Charge {
            bucket,
            daily,
            usage,
            to_owner: AtomicU64::new(0),
            from_owner: AtomicU64::new(0),
            capped,
        }
    }

    /// Waits for the bucket, counts the bytes (and, hosted, the owner token's usage: `bytes_in`
    /// to the owner, `bytes_out` from it), Err(()) once the daily cap is reached (the message is
    /// then not to be forwarded, nor counted).
    pub(crate) async fn take(&self, n: usize, to_owner: bool) -> Result<(), ()> {
        if let Some(b) = &self.bucket {
            b.take(n).await;
        }
        if let Some(d) = &self.daily {
            if !d.add(n as u64) {
                self.capped.notify_waiters();
                return Err(());
            }
        }
        let count = if to_owner {
            &self.to_owner
        } else {
            &self.from_owner
        };
        count.fetch_add(n as u64, Ordering::Relaxed);
        if let Some(u) = &self.usage {
            let n = n as u64;
            if to_owner {
                u.add(n, 0, 0);
            } else {
                u.add(0, n, 0);
            }
        }
        Ok(())
    }

    /// Resolves once a pair of the room went over its daily cap; never without a cap.
    pub(crate) async fn capped(&self) {
        match &self.daily {
            Some(_) => self.capped.notified().await,
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(per_min: u32, pending: u32) -> RelayQuotas {
        RelayQuotas {
            dials_per_ip_per_min: per_min,
            pending_per_ip: pending,
            ..RelayQuotas::default()
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn the_window_slides() {
        let d = Arc::new(Mutex::new(DialRates::default()));
        let q = q(3, 10);
        let t0 = Instant::now();
        let a = ip("192.0.2.1");
        for i in 0..3 {
            drop(DialRates::admit(&d, "r", a, &q, t0 + Duration::from_secs(i)).unwrap());
        }
        assert!(DialRates::admit(&d, "r", a, &q, t0 + Duration::from_secs(10)).is_err());
        // Other rooms and other IPs have their own windows.
        assert!(DialRates::admit(&d, "s", a, &q, t0 + Duration::from_secs(10)).is_ok());
        assert!(DialRates::admit(&d, "r", ip("192.0.2.2"), &q, t0).is_ok());
        // The first dial leaves the window at t0 + 60 s: one more fits, then not.
        assert!(DialRates::admit(&d, "r", a, &q, t0 + Duration::from_secs(59)).is_err());
        assert!(DialRates::admit(&d, "r", a, &q, t0 + Duration::from_secs(60)).is_ok());
        assert!(DialRates::admit(&d, "r", a, &q, t0 + Duration::from_secs(60)).is_err());
    }

    #[test]
    fn pending_is_freed_on_drop() {
        let d = Arc::new(Mutex::new(DialRates::default()));
        let q = q(30, 2);
        let t0 = Instant::now();
        let a = ip("192.0.2.1");
        let g1 = DialRates::admit(&d, "r", a, &q, t0).unwrap();
        let _g2 = DialRates::admit(&d, "r", a, &q, t0).unwrap();
        assert!(DialRates::admit(&d, "r", a, &q, t0).is_err());
        drop(g1);
        let _g3 = DialRates::admit(&d, "r", a, &q, t0).unwrap();
        assert!(DialRates::admit(&d, "r", a, &q, t0).is_err());
    }

    #[test]
    fn stale_windows_are_dropped() {
        let d = Arc::new(Mutex::new(DialRates::default()));
        let q = q(30, 4);
        let t0 = Instant::now();
        for i in 0..200u8 {
            drop(DialRates::admit(&d, &format!("r{i}"), ip("192.0.2.1"), &q, t0).unwrap());
        }
        let later = t0 + WINDOW;
        for i in 0..200u8 {
            drop(DialRates::admit(&d, &format!("s{i}"), ip("192.0.2.1"), &q, later).unwrap());
        }
        // The first 200 windows went stale and were swept along the way.
        assert!(locked(&d).by.len() < 300, "{}", locked(&d).by.len());
    }

    fn secs(n: f64) -> Duration {
        Duration::from_secs_f64(n)
    }

    #[test]
    fn a_zero_rate_or_burst_gives_no_bucket() {
        assert!(Bucket::new(Rate {
            per_sec: 0,
            burst: 10
        })
        .is_none());
        assert!(Bucket::new(Rate {
            per_sec: 10,
            burst: 0
        })
        .is_none());
        assert!(Bucket::new(Rate {
            per_sec: 1,
            burst: 1
        })
        .is_some());
        // `--room-rate 0` is refused by the flag's parser.
        assert!(parse_rate("0").is_err());
        assert_eq!(
            parse_rate("1K").unwrap(),
            Rate {
                per_sec: 1024,
                burst: 8192
            }
        );
    }

    #[test]
    fn a_full_bucket_passes_the_burst_then_paces() {
        let b = Bucket::new(Rate {
            per_sec: 1000,
            burst: 4000,
        })
        .unwrap();
        let t0 = Instant::now();
        assert_eq!(b.reserve(4000, t0), None, "the burst passes at once");
        let wait = b.reserve(2000, t0).expect("then it waits");
        assert!(wait >= secs(1.999) && wait <= secs(2.001), "{wait:?}");
        assert!(b.reserve(2000, t0 + secs(1.5)).is_some(), "not yet");
        assert_eq!(b.reserve(2000, t0 + secs(2.0)), None);
    }

    #[test]
    fn a_message_larger_than_the_burst_is_charged_in_full() {
        let b = Bucket::new(Rate {
            per_sec: 1000,
            burst: 4000,
        })
        .unwrap();
        let t0 = Instant::now();
        assert_eq!(b.reserve(10_000, t0), None, "a full bucket lets it pass");
        // 6000 of debt, then 1000 for the next: 7 s.
        let wait = b.reserve(1000, t0).expect("the debt is paid first");
        assert!(wait >= secs(6.999), "{wait:?}");
        assert!(b.reserve(1000, t0 + secs(6.9)).is_some());
        assert_eq!(b.reserve(1000, t0 + secs(7.0)), None);
    }

    #[test]
    fn a_new_rate_applies_at_once_and_keeps_the_level_and_debt() {
        let b = Bucket::new(Rate {
            per_sec: 1000,
            burst: 4000,
        })
        .unwrap();
        let t0 = Instant::now();
        // Full (4000): a lower burst clamps the level, it never refills it.
        b.set_rate(
            Rate {
                per_sec: 100,
                burst: 500,
            },
            t0,
        );
        assert_eq!(b.reserve(500, t0), None);
        let wait = b.reserve(100, t0).expect("the new rate refills");
        assert!(wait >= secs(0.999) && wait <= secs(1.001), "{wait:?}");
        // In debt: a higher rate keeps the debt, refilled at the new rate from now on.
        assert_eq!(
            b.reserve(1000, t0 + secs(5.0)),
            None,
            "full again: 500 below 0"
        );
        b.set_rate(
            Rate {
                per_sec: 1000,
                burst: 4000,
            },
            t0 + secs(5.0),
        );
        let wait = b.reserve(1000, t0 + secs(5.0)).expect("the debt stays");
        assert!(wait >= secs(1.499) && wait <= secs(1.501), "{wait:?}");
        // A zero field is ignored (a hosted room never gets one).
        b.set_rate(
            Rate {
                per_sec: 0,
                burst: 0,
            },
            t0 + secs(5.0),
        );
        assert!(b.reserve(1000, t0 + secs(6.5)).is_none());
    }

    #[tokio::test]
    async fn a_new_rate_wakes_a_waiting_take() {
        let b = Arc::new(
            Bucket::new(Rate {
                per_sec: 1,
                burst: 100,
            })
            .unwrap(),
        );
        b.take(100).await;
        // At 1 B/s the next 100 B wait 100 s.
        let waiter = tokio::spawn({
            let b = b.clone();
            async move { b.take(100).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        b.set_rate(
            Rate {
                per_sec: 1 << 20,
                burst: 1 << 20,
            },
            Instant::now(),
        );
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the waiter still sleeps on the old rate")
            .unwrap();
    }

    #[tokio::test]
    async fn take_waits_for_the_bucket() {
        let b = Bucket::new(Rate {
            per_sec: 10_000,
            burst: 1000,
        })
        .unwrap();
        let t0 = std::time::Instant::now();
        b.take(1000).await;
        assert!(t0.elapsed() < secs(0.05), "a full bucket doesn't wait");
        b.take(1000).await;
        assert!(t0.elapsed() >= secs(0.09), "{:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn a_large_message_is_not_starved_by_small_ones() {
        let b = Bucket::new(Rate {
            per_sec: 20_000,
            burst: 1000,
        })
        .unwrap();
        b.take(1000).await;
        // One leg keeps taking 100 B the moment they are there; the other wants the whole
        // burst, 50 ms of refill. Served in order, it passes after the small ones queued
        // before it.
        let small = async {
            loop {
                b.take(100).await;
            }
        };
        let large = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::task::yield_now().await;
            b.take(1000).await
        });
        tokio::select! {
            r = large => r.expect("the large message starved"),
            () = small => unreachable!(),
        }
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("8M").unwrap(), 8 << 20);
        assert_eq!(parse_size("512K").unwrap(), 512 << 10);
        assert_eq!(parse_size("1G").unwrap(), 1 << 30);
        assert_eq!(parse_size("123").unwrap(), 123);
        for bad in ["8MB", "-1", "", "M", "1.5M", "99999999999G", " 1"] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_daily_cap_counts_per_room_and_resets_at_utc_midnight() {
        use dat_org::clock::TestClock;
        // One minute before a UTC midnight.
        let clock = TestClock::new(1_900_108_800 - 60);
        let days = DayBytes::default();
        let a = Daily::new(days.clone(), "a", 100, clock.clock());
        let b = Daily::new(days.clone(), "b", 100, clock.clock());
        assert!(a.add(60) && !a.at_cap());
        assert!(a.add(40) && a.at_cap(), "exactly the cap passes");
        assert!(!a.add(1), "a byte beyond it doesn't");
        assert!(b.add(10) && !b.at_cap(), "rooms are counted apart");
        clock.advance(60);
        assert!(!a.at_cap(), "a new UTC day");
        assert!(a.add(100));
        // The other room's older day went with the rollover (decision 19).
        assert_eq!(locked(&days).rooms.len(), 1);
    }

    #[test]
    fn a_new_day_drops_every_older_record_whichever_room_is_charged() {
        use dat_org::clock::TestClock;
        let clock = TestClock::new(1_900_108_800 - 60);
        let days = DayBytes::default();
        for r in ["a", "b", "c"] {
            assert!(Daily::new(days.clone(), r, 100, clock.clock()).add(10));
        }
        clock.advance(60);
        // A room never seen before is the first charged on the new day.
        assert!(Daily::new(days.clone(), "new", 100, clock.clock()).add(1));
        assert_eq!(
            locked(&days).rooms.keys().cloned().collect::<Vec<_>>(),
            vec!["new".to_string()]
        );
    }

    #[test]
    fn a_full_day_refuses_new_rooms_and_never_frees_an_exhausted_one() {
        use dat_org::clock::TestClock;
        let clock = TestClock::new(1_900_108_800 - 3600);
        let days: DayBytes = Arc::new(Mutex::new(DayMap::with_max(2)));
        let room = |r: &str| Daily::new(days.clone(), r, 1, clock.clock());
        // `a` is over its cap of 1 byte; `b` is under it.
        assert!(!room("a").add(2) && room("a").at_cap());
        assert!(room("b").add(0) && !room("b").at_cap());
        // The day is full: a new room is refused (no dialer, no byte), and nothing it does
        // frees a record.
        for _ in 0..3 {
            assert!(room("c").at_cap());
            assert!(!room("c").add(1));
        }
        assert!(room("a").at_cap() && !room("a").add(0));
        assert!(room("b").add(1), "a tracked room goes on");
        assert_eq!(locked(&days).rooms.len(), 2);
        // Until UTC midnight.
        clock.advance(3600);
        assert!(!room("c").at_cap() && room("c").add(1));
    }
}
