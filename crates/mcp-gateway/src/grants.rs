//! Per-job grants (spec §5.4). dat writes them; the gateway only reads.

use dat_core::mcp::{valid_key, Grant};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

pub trait GrantStore: Send + Sync {
    fn get(&self, key: &str, now: u64) -> Option<Grant>;
}

pub struct FileGrants(PathBuf);

impl FileGrants {
    pub fn new(dir: PathBuf) -> Self { FileGrants(dir) }
}

impl GrantStore for FileGrants {
    fn get(&self, key: &str, now: u64) -> Option<Grant> {
        if !valid_key(key) { return None; }
        let g: Grant = serde_json::from_slice(&std::fs::read(self.0.join(format!("{key}.json"))).ok()?).ok()?;
        (g.expires > now).then_some(g)
    }
}

/// `mcp_max_calls` per grant key, in memory (a gateway restart resets it; jobs are short).
#[derive(Default)]
pub struct Counters(Mutex<HashMap<String, u32>>);

impl Counters {
    pub fn take(&self, key: &str, max: u32) -> bool {
        let mut m = self.0.lock().unwrap();
        let n = m.entry(key.to_string()).or_default();
        if *n >= max { return false; }
        *n += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_grants_validate_and_expire() {
        let d = tempfile::tempdir().unwrap();
        let g = Grant { job: "j1".into(), role: "r".into(), tools: [("loki".into(), vec!["q".into()])].into(), max_calls: 2, expires: 100 };
        std::fs::write(d.path().join("k1.json"), serde_json::to_vec(&g).unwrap()).unwrap();
        std::fs::write(d.path().join("x.json"), "{}").unwrap();
        let s = FileGrants::new(d.path().into());
        assert_eq!(s.get("k1", 50), Some(g));
        assert_eq!(s.get("k1", 101), None);
        assert_eq!(s.get("../k1", 50), None);
        assert_eq!(s.get("nope", 50), None);
        assert_eq!(s.get("x", 50), None); // unparseable grant
        let c = Counters::default();
        assert!(c.take("k1", 2) && c.take("k1", 2) && !c.take("k1", 2));
    }
}
