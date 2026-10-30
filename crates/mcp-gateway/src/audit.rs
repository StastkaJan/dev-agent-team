//! Audit JSONL per job (spec §6).

use dat_core::mcp::valid_key;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct Audit {
    dir: PathBuf,
    /// (unix minute, lines written to _unknown in it)
    unknown: Mutex<(u64, u32)>,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

impl Audit {
    pub fn new(dir: PathBuf) -> Self { Audit { dir, unknown: Mutex::new((0, 0)) } }

    pub fn write(&self, job: Option<&str>, mut line: serde_json::Value) {
        line["ts"] = now().into();
        let file = match job.filter(|j| valid_key(j)) {
            Some(j) => format!("{j}.jsonl"),
            None => {
                let mut u = self.unknown.lock().unwrap();
                let minute = now() / 60;
                if u.0 != minute { *u = (minute, 0); }
                if u.1 >= 60 { return; }
                u.1 += 1;
                "_unknown.jsonl".into()
            }
        };
        let f = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join(file));
        // One write_all per line: O_APPEND keeps concurrent lines from interleaving.
        if let Ok(mut f) = f { let _ = f.write_all(format!("{line}\n").as_bytes()); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_per_job_and_rate_limits_unknown() {
        let d = tempfile::tempdir().unwrap();
        let a = Audit::new(d.path().into());
        a.write(Some("j1"), serde_json::json!({"status": "ok"}));
        a.write(Some("../evil"), serde_json::json!({"status": "ok"}));
        for _ in 0..100 { a.write(None, serde_json::json!({"status": "no_grant"})); }
        let j1 = std::fs::read_to_string(d.path().join("j1.jsonl")).unwrap();
        assert_eq!(j1.lines().count(), 1);
        let unknown = std::fs::read_to_string(d.path().join("_unknown.jsonl")).unwrap();
        assert_eq!(unknown.lines().count(), 60); // the invalid job id and the 100 unknowns share the minute's 60
    }
}
