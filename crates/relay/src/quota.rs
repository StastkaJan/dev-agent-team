//! Hosted-relay limits on dialers (spec §7.3): dials per room per source IP.
use dat_org::wire::RelayQuotas;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

fn locked(m: &Mutex<DialRates>) -> std::sync::MutexGuard<'_, DialRates> {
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
}
