//! Subscription quota consumed per job. The account only reports window
//! utilization (whole percent) at API calls, so a job's share is estimated: each
//! measured rise between two consecutive readings of a credential is split among
//! that credential's jobs running in that interval, weighted by cost × overlap.
//! A rise with no team job running (my own sessions) is left unallocated.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Sample {
    pub ts: i64,
    pub credential: String,
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
    pub five_hour_reset: Option<i64>,
    pub seven_day_reset: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct JobSpan {
    pub start: i64,
    pub end: i64,
    pub credential: String,
    pub cost: f64,
}

/// Percentage points of the 5 h and weekly window per job, same order as `jobs`.
pub fn per_job(samples: &[Sample], jobs: &[JobSpan]) -> Vec<[f64; 2]> {
    let mut out = vec![[0.0; 2]; jobs.len()];
    let mut by_cred: Vec<&Sample> = samples.iter().collect();
    by_cred.sort_by(|a, b| a.credential.cmp(&b.credential).then(a.ts.cmp(&b.ts)));
    for pair in by_cred.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if a.credential != b.credential {
            continue;
        }
        let rises = [
            rise(a.five_hour, b.five_hour, a.five_hour_reset, b.five_hour_reset),
            rise(a.seven_day, b.seven_day, a.seven_day_reset, b.seven_day_reset),
        ];
        if rises == [0.0, 0.0] {
            continue;
        }
        // Jobs on this credential overlapping (a.ts, b.ts]; a reading at the very
        // start of a job belongs to it too.
        let weights: Vec<(usize, f64)> = jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| j.credential == b.credential && j.start <= b.ts && j.end >= a.ts)
            .map(|(i, j)| {
                let overlap = (j.end.min(b.ts) - j.start.max(a.ts)).max(1) as f64;
                (i, j.cost.max(1e-9) * overlap / (j.end - j.start).max(1) as f64)
            })
            .collect();
        let total: f64 = weights.iter().map(|(_, w)| w).sum();
        for (i, w) in weights {
            for k in 0..2 {
                out[i][k] += rises[k] * w / total;
            }
        }
    }
    out
}

/// Quota per finished job (job id → [5 h, weekly] percentage points), from the
/// orchestrator's state.db. Allocation needs every job, not just one issue's.
pub fn load(c: &rusqlite::Connection) -> rusqlite::Result<std::collections::HashMap<String, [f64; 2]>> {
    let samples: Vec<Sample> = c
        .prepare("SELECT ts, credential_id, five_hour, seven_day, five_hour_reset, seven_day_reset FROM quota_samples")?
        .query_map([], |r| {
            Ok(Sample { ts: r.get(0)?, credential: r.get(1)?, five_hour: r.get(2)?, seven_day: r.get(3)?,
                        five_hour_reset: r.get(4)?, seven_day_reset: r.get(5)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let rows: Vec<(String, JobSpan)> = c
        .prepare(
            "SELECT f.job_id,
                    COALESCE((SELECT MIN(s.ts) FROM events s WHERE s.kind = 'job_started' AND s.job_id = f.job_id), f.ts),
                    f.ts, json_extract(f.json, '$.credential'), COALESCE(json_extract(f.json, '$.cost_usd'), 0)
             FROM events f WHERE f.kind = 'job_finished' AND f.job_id IS NOT NULL
               AND json_extract(f.json, '$.credential') IS NOT NULL",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, JobSpan { start: r.get(1)?, end: r.get(2)?, credential: r.get(3)?, cost: r.get(4)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let spans: Vec<JobSpan> = rows.iter().map(|(_, j)| j.clone()).collect();
    Ok(rows.into_iter().map(|(id, _)| id).zip(per_job(&samples, &spans)).collect())
}

/// Percentage points the window rose from reading a to b (a new window counts from 0).
fn rise(a: Option<f64>, b: Option<f64>, ra: Option<i64>, rb: Option<i64>) -> f64 {
    let Some(b) = b else { return 0.0 };
    let fresh = matches!((ra, rb), (Some(ra), Some(rb)) if rb > ra);
    let d = match a {
        Some(a) if !fresh => (b - a).max(0.0),
        _ => b,
    };
    d * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(ts: i64, five: f64, seven: f64, reset5: i64) -> Sample {
        Sample { ts, credential: "sub-a".into(), five_hour: Some(five), seven_day: Some(seven),
                 five_hour_reset: Some(reset5), seven_day_reset: Some(10_000) }
    }
    fn j(start: i64, end: i64, cost: f64) -> JobSpan {
        JobSpan { start, end, credential: "sub-a".into(), cost }
    }

    #[test]
    fn splits_rises_by_cost_and_overlap() {
        // 100→200: +10 pp 5 h, +2 pp weekly; jobs A ($3) and B ($1) both fully inside.
        // 300→400: +5 pp 5 h with no job running → my own use, unallocated.
        // 400→500: new 5 h window at 4 %; job C fully inside.
        let samples = [s(100, 0.20, 0.50, 1000), s(200, 0.30, 0.52, 1000), s(300, 0.30, 0.52, 1000),
                       s(400, 0.35, 0.52, 1000), s(500, 0.04, 0.52, 2000)];
        let jobs = [j(120, 180, 3.0), j(130, 190, 1.0), j(420, 480, 0.5)];
        let r = per_job(&samples, &jobs);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(r[0][0], 7.5) && close(r[1][0], 2.5));
        assert!(close(r[0][1], 1.5) && close(r[1][1], 0.5));
        assert!(close(r[2][0], 4.0) && close(r[2][1], 0.0));
        assert!(close(r.iter().map(|x| x[0]).sum::<f64>(), 14.0)); // the 5 pp outside rise stays out
    }
}
