//! Usage counters of the hosted relay (spec §7.4; plan decisions 11-13): per (token id, 6-char room
//! prefix), cumulative for this relay and the UTC day, kept in `admission.json` and posted to the
//! org service, which keeps the maximum it has seen per (relay_id, token_id, room_prefix, day).
//! A day is dropped only once the service stored all of its final report.
use dat_org::clock::Clock;
use dat_org::wire::{UsageCounter, UsageReport};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// The service refuses a counter above 2^53 (exact in every JSON reader): one is never sent.
const MAX_COUNTER: u64 = 1 << 53;
/// Room counters, distinct (token, prefix), a day holds; past it, a token's new prefixes are
/// counted under `OVERFLOW_PREFIX` (one more counter per token at most).
pub const MAX_DAY_COUNTERS: usize = 10_000;
/// Where a day over `MAX_DAY_COUNTERS` counts a token's other rooms: 6 base64url characters
/// (the service takes it as any other prefix).
pub const OVERFLOW_PREFIX: &str = "------";
/// Finished days kept until the service stores them; past it, the oldest is dropped.
pub const MAX_UNSENT_DAYS: usize = 32;
/// Counters a day holds in all, overflow counters included: past it, a token with no counter
/// that day isn't counted (logged once a day). It takes more tokens than rooms on one relay
/// in one day. A restored day over it is dropped whole: never folded, which could count bytes
/// the service already stored twice.
pub const MAX_DAY_TOTAL: usize = 2 * MAX_DAY_COUNTERS;
/// Acknowledged days kept so a clock stepping back into one continues its cumulative counters
/// (the service keeps the maximum per key: starting again from 0 would hide the new bytes).
/// Kept in `admission.json` too.
const MAX_ACKED_DAYS: usize = 2;

/// (token id, room prefix) → [bytes_in, bytes_out, splices]; ordered, so batches are stable.
type Counters = BTreeMap<(String, String), [u64; 3]>;

/// What `Usage` guards.
pub struct Days {
    relay_id: String,
    /// The current UTC day and its counters.
    today: Option<(String, Counters)>,
    /// Finished days, each its final report, until the service stored all of it.
    unsent: Vec<UsageReport>,
    /// Today's counters, as they are now, were stored by the service: not posted again.
    today_stored: bool,
    /// Today went over `MAX_DAY_COUNTERS` (logged once a day).
    today_full: bool,
    /// Today went over `MAX_DAY_TOTAL` (logged once a day).
    today_dropping: bool,
    /// The latest acknowledged days' final counters (`MAX_ACKED_DAYS`).
    acked: Vec<(String, Counters)>,
    /// Bumped by every change: unchanged usage isn't written again.
    rev: u64,
}

/// This relay's usage counters. Cheap to clone; `Debug` prints counts only.
#[derive(Clone)]
pub struct Usage(Arc<Mutex<Days>>);

impl fmt::Debug for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self.lock();
        f.debug_struct("Usage")
            .field("relay_id", &d.relay_id)
            .field("today", &d.today.as_ref().map(|(day, c)| (day, c.len())))
            .field("unsent", &d.unsent.len())
            .finish()
    }
}

fn report(relay_id: &str, day: &str, counters: &Counters) -> UsageReport {
    UsageReport {
        relay_id: relay_id.to_string(),
        day: day.to_string(),
        counters: counters
            .iter()
            .map(|((token_id, room_prefix), [i, o, s])| UsageCounter {
                token_id: token_id.clone(),
                room_prefix: room_prefix.clone(),
                bytes_in: *i,
                bytes_out: *o,
                splices: *s,
            })
            .collect(),
    }
}

/// A report's counters back into the map (a duplicated key keeps the larger values).
fn counters_of(r: UsageReport) -> Counters {
    let mut m = Counters::new();
    for c in r.counters {
        let e = m.entry((c.token_id, c.room_prefix)).or_default();
        for (v, n) in e.iter_mut().zip([c.bytes_in, c.bytes_out, c.splices]) {
            *v = (*v).max(n.min(MAX_COUNTER));
        }
    }
    m
}

impl Days {
    /// Makes `day` the current day: the previous day's counters become an unsent report. A day
    /// seen before (the clock stepped back) continues from its unsent counters.
    fn roll(&mut self, day: &str) {
        if self.today.as_ref().is_some_and(|(d, _)| d == day) {
            return;
        }
        self.rev += 1;
        self.today_stored = false;
        self.today_full = false;
        self.today_dropping = false;
        if let Some((d, c)) = self.today.take() {
            if !c.is_empty() {
                self.unsent.push(report(&self.relay_id, &d, &c));
                self.cap_unsent();
            }
        }
        let again = self
            .unsent
            .iter()
            .position(|r| r.day == day && r.relay_id == self.relay_id);
        let counters = match again {
            Some(i) => counters_of(self.unsent.remove(i)),
            None => match self.acked.iter().position(|(d, _)| d == day) {
                Some(i) => self.acked.remove(i).1,
                None => Counters::new(),
            },
        };
        self.today = Some((day.to_string(), counters));
    }

    /// A day the service stored in full: kept among the latest `MAX_ACKED_DAYS`.
    fn acknowledged(&mut self, r: &UsageReport) {
        self.acked.retain(|(d, _)| *d != r.day);
        self.acked.push((r.day.clone(), counters_of(r.clone())));
        self.acked.sort_by(|a, b| b.0.cmp(&a.0));
        self.acked.truncate(MAX_ACKED_DAYS);
    }

    /// At most `MAX_UNSENT_DAYS` unsent days: the oldest go, each with a log line.
    fn cap_unsent(&mut self) {
        while self.unsent.len() > MAX_UNSENT_DAYS {
            let Some(oldest) =
                (0..self.unsent.len()).min_by(|&a, &b| self.unsent[a].day.cmp(&self.unsent[b].day))
            else {
                return;
            };
            let r = self.unsent.remove(oldest);
            eprintln!(
                "admission: usage of {} dropped unsent ({} counters): over {MAX_UNSENT_DAYS} days unsent",
                r.day,
                r.counters.len()
            );
        }
    }
}

impl Usage {
    /// For admission.json: the acknowledged days' counters (`MAX_ACKED_DAYS` at most).
    pub fn acked_state(&self) -> Vec<UsageReport> {
        let d = self.lock();
        d.acked
            .iter()
            .map(|(day, c)| report(&d.relay_id, day, c))
            .collect()
    }

    /// Back from admission.json (after `restore`): the latest `MAX_ACKED_DAYS` of this relay
    /// id. Their counters are baselines the service already holds, kept whatever their size.
    pub fn restore_acked(&self, acked: Vec<UsageReport>) {
        let mut d = self.lock();
        let id = d.relay_id.clone();
        d.acked.clear();
        for r in acked.into_iter().filter(|r| r.relay_id == id) {
            d.acknowledged(&r);
        }
        d.rev += 1;
    }

    pub fn new(relay_id: String) -> Usage {
        Usage(Arc::new(Mutex::new(Days {
            relay_id,
            today: None,
            unsent: Vec::new(),
            today_stored: false,
            today_full: false,
            today_dropping: false,
            acked: Vec::new(),
            rev: 0,
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Days> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn relay_id(&self) -> String {
        self.lock().relay_id.clone()
    }

    /// Adds to (token, prefix)'s counters for `day`; a new day moves the old day's counters to
    /// `unsent` first. A day already holding `MAX_DAY_COUNTERS` counts a new prefix under
    /// (token, `OVERFLOW_PREFIX`); one holding `MAX_DAY_TOTAL` takes no new counter.
    pub fn add(
        &self,
        day: &str,
        token_id: &str,
        room_prefix: &str,
        bytes_in: u64,
        bytes_out: u64,
        splices: u64,
    ) {
        let mut d = self.lock();
        d.roll(day);
        d.rev += 1;
        d.today_stored = false;
        let Days {
            today,
            today_full,
            today_dropping,
            ..
        } = &mut *d;
        let Some((day, counters)) = today.as_mut() else {
            return;
        };
        let mut key = (token_id.to_string(), room_prefix.to_string());
        if counters.len() >= MAX_DAY_COUNTERS && !counters.contains_key(&key) {
            if !*today_full {
                *today_full = true;
                eprintln!(
                    "admission: usage of {day} holds {MAX_DAY_COUNTERS} counters; each token's other rooms count under {OVERFLOW_PREFIX}"
                );
            }
            key.1 = OVERFLOW_PREFIX.to_string();
            if counters.len() >= MAX_DAY_TOTAL && !counters.contains_key(&key) {
                if !*today_dropping {
                    *today_dropping = true;
                    eprintln!(
                        "admission: usage of {day} holds {MAX_DAY_TOTAL} counters; tokens without one are not counted today"
                    );
                }
                return;
            }
        }
        let e = counters.entry(key).or_default();
        for (v, n) in e.iter_mut().zip([bytes_in, bytes_out, splices]) {
            *v = v.saturating_add(n).min(MAX_COUNTER);
        }
    }

    /// Bumped by every change of the counters or of what is unsent.
    pub fn rev(&self) -> u64 {
        self.lock().rev
    }

    /// The reports to post now: every unsent day, then today's cumulative counters (rolled
    /// over to `day` first; a day with no counters posts nothing).
    pub fn reports(&self, day: &str) -> Vec<UsageReport> {
        let mut d = self.lock();
        d.roll(day);
        let mut out = d.unsent.clone();
        if let Some((day, c)) = d.today.as_ref().filter(|(_, c)| !c.is_empty()) {
            out.push(report(&d.relay_id, day, c));
        }
        out
    }

    /// What a reporting round posts: `reports`, less today's when the service already stored
    /// it as it is now. Today first (the one that grows), then the unsent days, oldest first.
    pub fn to_post(&self, day: &str) -> Vec<UsageReport> {
        let mut out = self.reports(day);
        let d = self.lock();
        if d.today_stored {
            if let Some((t, _)) = &d.today {
                out.retain(|r| r.day != *t);
            }
        }
        let today = |r: &UsageReport| r.day == day;
        out.sort_by(|a, b| today(b).cmp(&today(a)).then_with(|| a.day.cmp(&b.day)));
        out
    }

    /// A report was stored by the service: an unsent day is dropped when `r` is all of it;
    /// today's stays (it grows), and isn't posted again until it changes.
    pub fn sent(&self, r: &UsageReport) {
        let mut d = self.lock();
        let before = d.unsent.len();
        d.unsent.retain(|u| u != r);
        if d.unsent.len() != before {
            d.rev += 1;
            d.acknowledged(r);
        }
        let is_today = d
            .today
            .as_ref()
            .is_some_and(|(day, c)| report(&d.relay_id, day, c) == *r);
        if is_today {
            d.today_stored = true;
        }
    }

    /// For admission.json: (relay id, today's report, the unsent days).
    pub fn to_state(&self) -> (String, Option<UsageReport>, Vec<UsageReport>) {
        let d = self.lock();
        let today = d.today.as_ref().map(|(day, c)| report(&d.relay_id, day, c));
        (d.relay_id.clone(), today, d.unsent.clone())
    }

    /// Back from admission.json; today's report becomes the current day (rolled over by the
    /// next `add` or `reports` when the day has changed since). The file is untrusted (and its
    /// size bounded by `load_state`): an unsent day over `MAX_DAY_TOTAL` counters is dropped
    /// whole, with a log line, and at most `MAX_UNSENT_DAYS` unsent days are kept. Today is
    /// kept whatever its size: its counters are baselines the service already holds the
    /// maximum of (dropped, they would restart from 0 and hide new bytes); `add` then gives it
    /// no new key past the caps.
    pub fn restore(&self, relay_id: String, today: Option<UsageReport>, unsent: Vec<UsageReport>) {
        let fits = |r: &UsageReport| {
            let ok = r.counters.len() <= MAX_DAY_TOTAL;
            if !ok {
                eprintln!(
                    "admission: saved usage of {} dropped: {} counters, over {MAX_DAY_TOTAL}",
                    r.day.escape_debug().take(16).collect::<String>(),
                    r.counters.len()
                );
            }
            ok
        };
        let mut d = self.lock();
        d.relay_id = relay_id;
        d.unsent = unsent.into_iter().filter(|r| fits(r)).collect();
        d.cap_unsent();
        d.today = today.map(|r| (r.day.clone(), counters_of(r)));
        d.today_stored = false;
        d.today_full = false;
        d.today_dropping = false;
        d.rev += 1;
    }
}

/// `r` in reports of at most `n` counters each (at least one), in order.
pub(crate) fn batches(r: &UsageReport, n: usize) -> Vec<UsageReport> {
    r.counters
        .chunks(n.max(1))
        .map(|c| UsageReport {
            relay_id: r.relay_id.clone(),
            day: r.day.clone(),
            counters: c.to_vec(),
        })
        .collect()
}

/// The 6 characters of a room id that leave the relay (spec §7.4).
pub(crate) fn room_prefix(room: &str) -> String {
    room.chars().take(6).collect()
}

/// What one pair's bytes are counted to (`Tokens` mode).
pub(crate) struct UsageKey {
    pub usage: Usage,
    pub clock: Clock,
    pub token_id: String,
    pub room_prefix: String,
}

impl UsageKey {
    pub(crate) fn add(&self, bytes_in: u64, bytes_out: u64, splices: u64) {
        let day = dat_org::day::utc_day((self.clock)());
        self.usage.add(
            &day,
            &self.token_id,
            &self.room_prefix,
            bytes_in,
            bytes_out,
            splices,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dat_org::wire::{UsageCounter, UsageReport};

    const D1: &str = "2030-03-17";
    const D2: &str = "2030-03-18";

    fn counter(token: &str, prefix: &str, i: u64, o: u64, s: u64) -> UsageCounter {
        UsageCounter {
            token_id: token.into(),
            room_prefix: prefix.into(),
            bytes_in: i,
            bytes_out: o,
            splices: s,
        }
    }

    #[test]
    fn counters_are_cumulative_per_day_and_token_and_prefix() {
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 10, 1, 1);
        u.add(D1, "t1", "AAAAAA", 5, 2, 0);
        u.add(D1, "t1", "BBBBBB", 7, 0, 1);
        u.add(D1, "t2", "AAAAAA", 1, 1, 1);
        let r = u.reports(D1);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].relay_id.as_str(), r[0].day.as_str()), ("relay1", D1));
        assert_eq!(
            r[0].counters,
            vec![
                counter("t1", "AAAAAA", 15, 3, 1),
                counter("t1", "BBBBBB", 7, 0, 1),
                counter("t2", "AAAAAA", 1, 1, 1),
            ]
        );
        // Posting doesn't reset them: the next report is cumulative.
        u.sent(&r[0]);
        u.add(D1, "t1", "AAAAAA", 1, 0, 0);
        assert_eq!(
            u.reports(D1)[0].counters[0],
            counter("t1", "AAAAAA", 16, 3, 1)
        );
    }

    #[test]
    fn a_report_is_split_into_batches() {
        let u = Usage::new("relay1".into());
        for i in 0..2500 {
            u.add(D1, "t1", &format!("P{i:05}"), 1, 1, 1);
        }
        u.add(D2, "t1", "AAAAAA", 1, 0, 0);
        let rs = u.reports(D2);
        let day1 = rs[0].clone();
        assert_eq!(day1.day, D1);
        let b = batches(&day1, 1000);
        assert_eq!(
            b.iter().map(|b| b.counters.len()).collect::<Vec<_>>(),
            vec![1000, 1000, 500]
        );
        assert!(b.iter().all(|b| b.relay_id == "relay1" && b.day == D1));
        let back: Vec<_> = b.iter().flat_map(|b| b.counters.clone()).collect();
        assert_eq!(back, day1.counters);
        // A stored batch is not the day: the day stays unsent until the whole report is stored.
        u.sent(&b[0]);
        u.sent(&b[1]);
        assert_eq!(u.reports(D2).len(), 2);
        u.sent(&day1);
        assert_eq!(u.reports(D2).len(), 1);
        assert!(
            batches(&day1, 0).len() == 2500,
            "a batch holds at least one counter"
        );
    }

    #[test]
    fn a_day_change_moves_counters_to_unsent_until_sent() {
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 3, 0, 1);
        u.add(D2, "t1", "AAAAAA", 4, 0, 0);
        let rs = u.reports(D2);
        assert_eq!(
            rs.iter().map(|r| r.day.as_str()).collect::<Vec<_>>(),
            vec![D1, D2]
        );
        assert_eq!(rs[0].counters, vec![counter("t1", "AAAAAA", 3, 0, 1)]);
        assert_eq!(rs[1].counters, vec![counter("t1", "AAAAAA", 4, 0, 0)]);
        u.sent(&rs[0]);
        assert_eq!(u.reports(D2), vec![rs[1].clone()]);
        u.sent(&rs[1]);
        assert_eq!(u.reports(D2), vec![rs[1].clone()], "today's stays");
        // `reports` rolls over too, with nothing added on the new day.
        let d3 = "2030-03-19";
        let rs = u.reports(d3);
        assert_eq!(rs.len(), 1, "an empty day posts nothing");
        assert_eq!(rs[0].day, D2);
    }

    #[test]
    fn a_report_changed_after_it_was_taken_stays_unsent() {
        // Counters added between `reports` and `sent` (the day rolled over while posting): the stored report
        // is not the day's final one, which is posted again.
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 3, 0, 0);
        let taken = u.reports(D1).remove(0);
        u.add(D1, "t1", "AAAAAA", 1, 0, 0);
        u.add(D2, "t1", "AAAAAA", 1, 0, 0);
        u.sent(&taken);
        let rs = u.reports(D2);
        assert_eq!(rs.len(), 2);
        assert_eq!(rs[0].counters[0].bytes_in, 4);
    }

    fn day(i: i64) -> String {
        dat_org::day::utc_day(1_900_000_000 + i * 86_400)
    }

    #[test]
    fn a_day_holds_at_most_max_day_counters_then_each_token_overflows() {
        let u = Usage::new("relay1".into());
        for i in 0..MAX_DAY_COUNTERS {
            u.add(D1, "t1", &format!("P{i:05}"), 1, 0, 0);
        }
        // Past the cap, a known counter still grows; new prefixes fold per token.
        u.add(D1, "t1", "P00000", 1, 0, 0);
        for p in ["XXXXX1", "XXXXX2", "XXXXX3"] {
            u.add(D1, "t1", p, 2, 0, 1);
        }
        u.add(D1, "t2", "XXXXX1", 5, 0, 1);
        let r = u.reports(D1).remove(0);
        assert_eq!(r.counters.len(), MAX_DAY_COUNTERS + 2);
        let find = |t: &str, p: &str| {
            r.counters
                .iter()
                .find(|c| c.token_id == t && c.room_prefix == p)
                .cloned()
        };
        assert_eq!(find("t1", "P00000").unwrap().bytes_in, 2);
        assert_eq!(
            find("t1", OVERFLOW_PREFIX),
            Some(counter("t1", OVERFLOW_PREFIX, 6, 0, 3))
        );
        assert_eq!(
            find("t2", OVERFLOW_PREFIX),
            Some(counter("t2", OVERFLOW_PREFIX, 5, 0, 1))
        );
        assert!(find("t1", "XXXXX1").is_none());
        // A new day starts empty.
        u.add(D2, "t1", "XXXXX1", 1, 0, 0);
        assert_eq!(
            u.reports(D2)[1].counters,
            vec![counter("t1", "XXXXX1", 1, 0, 0)]
        );
    }

    #[test]
    fn at_most_max_unsent_days_are_kept_the_oldest_go() {
        let u = Usage::new("relay1".into());
        let n = MAX_UNSENT_DAYS as i64 + 8;
        for i in 0..n {
            u.add(&day(i), "t1", "AAAAAA", 1, 0, 0);
        }
        let rs = u.reports(&day(n));
        assert_eq!(rs.len(), MAX_UNSENT_DAYS);
        assert_eq!(rs[0].day, day(8), "the 8 oldest were dropped");
        assert_eq!(rs.last().unwrap().day, day(n - 1));
        // A restored file is capped too.
        let (id, today, mut unsent) = u.to_state();
        let mut older = rs[0].clone();
        older.day = day(-1);
        unsent.push(older);
        let v = Usage::new("x".into());
        v.restore(id, today, unsent);
        let back = v.reports(&day(n));
        assert_eq!(back.len(), MAX_UNSENT_DAYS);
        assert!(back.iter().all(|r| r.day != day(-1)));
    }

    #[test]
    fn a_stored_today_is_not_posted_again_until_it_changes() {
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 1, 0, 0);
        u.add(D2, "t1", "AAAAAA", 2, 0, 0);
        // Today first, then the unsent days.
        let rs = u.to_post(D2);
        assert_eq!(
            rs.iter().map(|r| r.day.as_str()).collect::<Vec<_>>(),
            vec![D2, D1]
        );
        u.sent(&rs[0]);
        let rev = u.rev();
        assert_eq!(
            u.to_post(D2),
            vec![rs[1].clone()],
            "today is stored as it is"
        );
        assert_eq!(u.rev(), rev, "taking reports changes nothing");
        assert_eq!(u.reports(D2).len(), 2, "reports still lists today");
        u.sent(&rs[1]);
        assert!(u.to_post(D2).is_empty());
        assert_ne!(u.rev(), rev, "an unsent day went");
        let rev = u.rev();
        u.add(D2, "t1", "AAAAAA", 1, 0, 0);
        assert_ne!(u.rev(), rev);
        assert_eq!(u.to_post(D2)[0].counters[0].bytes_in, 3);
        // An older report of today doesn't count as today's stored.
        u.sent(&rs[0]);
        assert_eq!(u.to_post(D2).len(), 1);
    }

    #[test]
    fn a_day_holds_at_most_max_day_total_counters_overflow_included() {
        let u = Usage::new("relay1".into());
        for i in 0..MAX_DAY_TOTAL {
            u.add(D1, &format!("t{i}"), "AAAAAA", 1, 0, 0);
        }
        // The first MAX_DAY_COUNTERS tokens hold a room counter, the others an overflow one.
        u.add(D1, "t-new", "AAAAAA", 1, 0, 0);
        u.add(D1, "t0", "BBBBBB", 1, 0, 0);
        u.add(D1, "t0", "AAAAAA", 1, 0, 0);
        let r = u.reports(D1).remove(0);
        assert_eq!(r.counters.len(), MAX_DAY_TOTAL);
        assert!(!r.counters.iter().any(|c| c.token_id == "t-new"), "dropped");
        let t0 = |p: &str| {
            r.counters
                .iter()
                .find(|c| c.token_id == "t0" && c.room_prefix == p)
                .map(|c| c.bytes_in)
        };
        assert_eq!(
            (t0("AAAAAA"), t0("BBBBBB")),
            (Some(2), None),
            "known keys still grow"
        );
    }

    #[test]
    fn a_restored_unsent_day_over_max_day_total_is_dropped_whole_today_is_kept() {
        let big = UsageReport {
            relay_id: "relay1".into(),
            day: D1.into(),
            counters: (0..=MAX_DAY_TOTAL)
                .map(|i| counter(&format!("t{i}"), "AAAAAA", 1, 0, 0))
                .collect(),
        };
        let ok = UsageReport {
            relay_id: "relay1".into(),
            day: "2030-03-16".into(),
            counters: vec![counter("t1", "AAAAAA", 1, 0, 0)],
        };
        let mut big_today = big.clone();
        big_today.day = D2.into();
        let u = Usage::new("x".into());
        u.restore(
            "relay1".into(),
            Some(big_today.clone()),
            vec![big, ok.clone()],
        );
        let rs = u.reports(D2);
        assert_eq!(rs.len(), 2, "only the big unsent day is gone");
        assert_eq!(rs[0], ok);
        assert_eq!(
            (rs[1].day.as_str(), rs[1].counters.len()),
            (D2, big_today.counters.len())
        );
    }

    #[test]
    fn a_restored_today_over_the_cap_keeps_counting_its_keys_from_their_values() {
        // Its counters are baselines the service holds the maximum of: dropped, they would
        // start again from 0 and hide new bytes behind it.
        let today = UsageReport {
            relay_id: "relay1".into(),
            day: D1.into(),
            counters: (0..=MAX_DAY_TOTAL)
                .map(|i| counter(&format!("t{i}"), "AAAAAA", 100, 0, 1))
                .collect(),
        };
        let u = Usage::new("x".into());
        u.restore("relay1".into(), Some(today), vec![]);
        u.add(D1, "t5", "AAAAAA", 10, 0, 0);
        u.add(D1, "t-new", "AAAAAA", 10, 0, 0);
        let r = u.to_post(D1).remove(0);
        assert_eq!(
            r.counters.len(),
            MAX_DAY_TOTAL + 1,
            "no new key past the cap"
        );
        let t5 = r.counters.iter().find(|c| c.token_id == "t5").unwrap();
        assert_eq!(t5.bytes_in, 110);
    }

    #[test]
    fn a_clock_stepping_back_into_an_acknowledged_day_continues_its_counters() {
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 100, 0, 1);
        u.add(D2, "t1", "AAAAAA", 1, 0, 0);
        let d1 = u.to_post(D2).pop().unwrap();
        assert_eq!(d1.day, D1);
        u.sent(&d1);
        assert_eq!(u.to_post(D2).len(), 1, "D1 acknowledged");
        // Back into D1: its cumulative counters go on from 100, never below what was stored.
        u.add(D1, "t1", "AAAAAA", 10, 0, 0);
        assert_eq!(
            u.reports(D1).pop().unwrap().counters,
            vec![counter("t1", "AAAAAA", 110, 0, 1)]
        );
    }

    #[test]
    fn state_round_trips() {
        let u = Usage::new("relay1".into());
        u.add(D1, "t1", "AAAAAA", 3, 0, 1);
        u.add(D2, "t1", "AAAAAA", 4, 5, 6);
        let (id, today, unsent) = u.to_state();
        assert_eq!(id, "relay1");
        assert_eq!(today.as_ref().unwrap().day, D2);
        assert_eq!(unsent.len(), 1);
        let v = Usage::new("other".into());
        v.restore(id, today, unsent);
        assert_eq!(v.relay_id(), "relay1");
        assert_eq!(v.reports(D2), u.reports(D2));
        // It continues the day.
        v.add(D2, "t1", "AAAAAA", 1, 0, 0);
        assert_eq!(v.reports(D2)[1].counters[0].bytes_in, 5);
        let empty: (String, Option<UsageReport>, Vec<UsageReport>) =
            Usage::new("x".into()).to_state();
        assert_eq!(empty, ("x".into(), None, vec![]));
    }
}
