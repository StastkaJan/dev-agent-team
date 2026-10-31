//! Commands backed by the dat CLI, and the app's local files (cache, UI error log).

use crate::Host;
use serde_json::Value;

impl Host {
    /// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
    pub fn log_ui_error(&self, message: String) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join("data/app-ui-errors.log")) {
            let _ = writeln!(f, "[{}] {}", crate::now(), message.trim());
        }
    }

    /// Last result of a slow list (tickets, review requests), so tabs open instantly.
    fn cache_path(&self, name: &str) -> std::path::PathBuf {
        let profile = self.active_profile();
        if profile.is_empty() || !profile.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return self.root.join("data/cache/invalid-profile.json");
        }
        self.root.join("data/cache").join(profile).join(format!("{name}.json"))
    }

    pub(crate) fn save_cache(&self, name: &str, v: &Value) {
        let p = self.cache_path(name);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, v.to_string());
    }

    pub fn cached(&self, name: String) -> Option<Value> {
        if !matches!(name.as_str(), "tickets" | "review_requests") {
            return None;
        }
        serde_json::from_str(&std::fs::read_to_string(self.cache_path(&name)).ok()?).ok()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_known_lists_are_cached() {
        let t = crate::testing::TestHost::new();
        t.host.save_cache("tickets", &serde_json::json!([1]));
        assert_eq!(t.host.cached("tickets".into()), Some(serde_json::json!([1])));
        assert_eq!(t.host.cached("../etc".into()), None);
        assert!(t.dir.path().join("data/cache/default/tickets.json").is_file());
    }
}
