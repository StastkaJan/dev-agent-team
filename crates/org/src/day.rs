use anyhow::{anyhow, ensure, Result};

fn civil(unix: i64) -> (i64, i64, i64, i64) {
    let days = unix.div_euclid(86400);
    let rem = unix.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem)
}

/// `YYYY-MM-DD` of a unix time, UTC.
pub fn utc_day(unix: i64) -> String {
    let (y, m, d, _) = civil(unix);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The last UTC day a token expiring at `expires_at` works: `--expires D` stores the midnight after D,
/// and the token is refused from that instant on, so this is D.
pub fn last_day(expires_at: i64) -> String {
    utc_day(expires_at.saturating_sub(1))
}

/// `YYYY-MM-DDTHH:MM:SSZ`.
pub fn rfc3339(unix: i64) -> String {
    let (y, m, d, rem) = civil(unix);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// 00:00:00 UTC of a `YYYY-MM-DD`; Err for anything else.
pub fn day_start(day: &str) -> Result<i64> {
    let bad = || anyhow!("not a YYYY-MM-DD day: {day:?}");
    let b = day.as_bytes();
    ensure!(b.len() == 10 && b[4] == b'-' && b[7] == b'-', bad());
    ensure!(
        b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()),
        bad()
    );
    let y: i64 = day[0..4].parse().map_err(|_| bad())?;
    let m: i64 = day[5..7].parse().map_err(|_| bad())?;
    let d: i64 = day[8..10].parse().map_err(|_| bad())?;
    ensure!((1..=12).contains(&m) && (1..=31).contains(&d), bad());
    // days_from_civil
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let out = (era * 146_097 + doe - 719_468) * 86400;
    ensure!(utc_day(out) == day, bad());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_round_trip_in_utc() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(1_762_387_199), "2025-11-05");
        assert_eq!(utc_day(1_762_387_200), "2025-11-06");
        assert_eq!(day_start("2025-11-06").unwrap(), 1_762_387_200);
        assert_eq!(utc_day(day_start("2028-02-29").unwrap()), "2028-02-29");
        for bad in ["2025-13-01", "2025-11-6", "x", "2025-02-30"] {
            assert!(day_start(bad).is_err(), "{bad}");
        }
        assert_eq!(rfc3339(1_762_387_201), "2025-11-06T00:00:01Z");
    }
}
