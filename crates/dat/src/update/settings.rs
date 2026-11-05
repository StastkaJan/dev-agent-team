//! `update:` in the worker profile (spec §10.2).

use std::path::Path;

use super::fetch::DEFAULT_SOURCE;

/// What `update:` says (decision 18). `problem` is why `auto` is off although the file may not say so.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateSettings {
    pub auto: bool,
    pub source: String,
    pub problem: Option<String>,
}

/// `<root>/config/local/worker/profile.yaml`'s `update:` (spec §10.2); re-read at each step and hello. Decision 18:
/// a source that isn't `https://` or loopback `http://`, or a profile that doesn't parse, turns automatic updates off.
#[allow(dead_code)] // used by Task 3
pub fn read(root: &Path) -> UpdateSettings {
    let p = root.join("config/local/worker/profile.yaml");
    let default = || UpdateSettings { auto: true, source: DEFAULT_SOURCE.to_string(), problem: None };
    let off = |problem: String| UpdateSettings { auto: false, source: DEFAULT_SOURCE.to_string(), problem: Some(problem) };
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return default(),
        Err(e) => return off(format!("{}: {e}", p.display())),
    };
    let doc: serde_yaml::Value = match serde_yaml::from_str(&text) {
        Ok(d) => d,
        Err(e) => return off(format!("{} doesn't parse: {e}", p.display())),
    };
    let Some(u) = doc.get("update") else { return default() };
    if !u.is_mapping() && !u.is_null() {
        return off("update must be a mapping".into());
    }
    let auto = match u.get("auto") {
        None | Some(serde_yaml::Value::Null) => true,
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(_) => return off("update.auto must be true or false".into()),
    };
    let source = match u.get("source") {
        None | Some(serde_yaml::Value::Null) => DEFAULT_SOURCE.to_string(),
        Some(serde_yaml::Value::String(s)) => s.trim().trim_end_matches('/').to_string(),
        Some(_) => return off("update.source must be a string".into()),
    };
    if let Err(why) = check_source(&source) {
        return off(format!("update.source {source:?}: {why}"));
    }
    UpdateSettings { auto, source, problem: None }
}

/// `https://`, or `http://` whose parsed host is exactly `127.0.0.1` or `[::1]` (a prefix match would accept
/// `http://127.0.0.1.evil.com/`).
fn check_source(source: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(source).map_err(|e| e.to_string())?;
    match (url.scheme(), url.host_str()) {
        ("https", Some(_)) => Ok(()),
        ("http", Some("127.0.0.1" | "[::1]")) => Ok(()),
        _ => Err("must be https://, or http:// to 127.0.0.1 or [::1]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(profile: Option<&str>) -> UpdateSettings {
        let d = tempfile::tempdir().unwrap();
        if let Some(p) = profile {
            let f = d.path().join("config/local/worker/profile.yaml");
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, p).unwrap();
        }
        read(d.path())
    }

    #[test]
    fn no_file_means_automatic_from_the_default_source() {
        assert_eq!(with(None), UpdateSettings { auto: true, source: DEFAULT_SOURCE.into(), problem: None });
        assert!(with(Some("connector:\n  listen: []\n")).auto);
    }

    #[test]
    fn auto_false_turns_it_off_without_a_problem() {
        let s = with(Some("update:\n  auto: false\n"));
        assert!(!s.auto && s.problem.is_none());
    }

    #[test]
    fn a_source_is_https_or_loopback_http_by_its_parsed_host() {
        for bad in ["ftp://x", "http://example.com", "http://127.0.0.1.evil.com/", "http://127.0.0.1@evil.com/", "http://[::2]/", "nonsense"] {
            let s = with(Some(&format!("update:\n  source: {bad}\n")));
            assert!(!s.auto && s.problem.is_some(), "{bad}");
        }
        for good in ["http://127.0.0.1:8000/r", "http://[::1]:8000/r", "https://mirror.example/dat/"] {
            let s = with(Some(&format!("update:\n  source: {good}\n")));
            assert!(s.auto && s.problem.is_none(), "{good}");
            assert_eq!(s.source, good.trim_end_matches('/'));
        }
    }

    #[test]
    fn a_profile_that_does_not_parse_is_off() {
        let s = with(Some("update: [unclosed\n"));
        assert!(!s.auto && s.problem.is_some());
        let s = with(Some("update:\n  auto: maybe\n"));
        assert!(!s.auto && s.problem.is_some());
        let s = with(Some("update: false\n"));
        assert!(!s.auto && s.problem.is_some());
    }
}
