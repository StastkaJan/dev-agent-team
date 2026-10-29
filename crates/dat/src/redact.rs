//! Scrubs the values of mounted `files:` secrets from output an agent sees.

use std::path::PathBuf;

const MARK: &str = "[redacted]";

/// Secret values found in the source files: `KEY=VALUE`, `key: value` and `"key": "value"`
/// lines. Short, numeric, boolean, path-like and local-host values are not secrets.
/// Unreadable files are skipped. Longest first, deduplicated.
pub fn secrets(files: &[(PathBuf, String)]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (src, _) in files {
        let Ok(bytes) = std::fs::read(src) else { continue };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Some(i) = line.find(['=', ':']) else { continue };
            let v = line[i + 1..].trim().trim_end_matches(',').trim();
            let v = v.trim_matches(|c| c == '"' || c == '\'');
            if keep(v) && !out.iter().any(|s| s == v) {
                out.push(v.to_string());
            }
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

fn keep(v: &str) -> bool {
    v.len() >= 8
        && !v.chars().all(|c| c.is_ascii_digit())
        && !matches!(v, "true" | "false" | "null")
        && !v.starts_with('/')
        && !v.starts_with("./")
        && !v.starts_with("localhost")
        && !v.starts_with("127.")
}

/// Replaces every secret in `text` with `[redacted]` (secrets must be longest first).
pub fn redact(text: &str, secrets: &[String]) -> String {
    secrets.iter().fold(text.to_string(), |t, s| t.replace(s.as_str(), MARK))
}

/// Redacts a byte stream line by line, holding back a partial line so a secret split across
/// chunks is still caught.
pub struct LineRedactor {
    secrets: Vec<String>,
    partial: Vec<u8>,
}

impl LineRedactor {
    pub fn new(secrets: Vec<String>) -> Self {
        Self { secrets, partial: vec![] }
    }

    /// Redacted complete lines of what has arrived so far; the unfinished tail is kept.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let held = self.partial.len();
        self.partial.extend_from_slice(chunk);
        // Only the new bytes can hold a newline: a long unfinished line isn't rescanned per chunk.
        match chunk.iter().rposition(|&b| b == b'\n').map(|i| held + i) {
            Some(i) => {
                let rest = self.partial.split_off(i + 1);
                let done = std::mem::replace(&mut self.partial, rest);
                self.clean(&done)
            }
            None => vec![],
        }
    }

    /// Flushes the unfinished tail, redacted.
    pub fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.partial);
        self.clean(&rest)
    }

    fn clean(&self, bytes: &[u8]) -> Vec<u8> {
        redact(&String::from_utf8_lossy(bytes), &self.secrets).into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_env_neon_and_json_values() {
        let d = std::env::temp_dir().join(format!("dat-redact-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = |n: &str, c: &str| {
            std::fs::write(d.join(n), c).unwrap();
            (d.join(n), n.to_string())
        };
        let files = [
            f(".env", "GITLAB_NPM_TOKEN=glpat-abcdefgh12345\nPORT=8080\nDEBUG=true\n"),
            f("a.neon", "password: s3cr3t-value\npath: /var/www\nhost: localhost\n"),
            f("c.json", "{\n  \"apiKey\": \"k-123456789\",\n}\n"),
        ];
        let got = secrets(&files);
        assert_eq!(got, ["glpat-abcdefgh12345", "s3cr3t-value", "k-123456789"]);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn redacts_across_chunks() {
        let mut r = LineRedactor::new(vec!["glpat-abcdefgh12345".into()]);
        let mut out = r.push(b"token glpat-abcd");
        out.extend(r.push(b"efgh12345 end\n"));
        out.extend(r.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "token [redacted] end\n");
    }
}
