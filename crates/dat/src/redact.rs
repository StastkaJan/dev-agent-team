//! Scrubs the values of mounted `files:` secrets from output an agent sees.

use std::path::PathBuf;

const MARK: &str = "[redacted]";

/// Secret values found in the source files: every string of a JSON file (decoded, at any
/// depth); in other files `KEY=VALUE`, `key: value` and `"key": "value"` lines. Short,
/// numeric, boolean, path-like and local-host values are not secrets. Unreadable files are
/// skipped. Each also with `/` as `\/` (PHP's json_encode). Longest first, deduplicated.
pub fn secrets(files: &[(PathBuf, String)]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut add = |v: &str| if keep(v) && !out.iter().any(|s| s == v) { out.push(v.to_string()) };
    for (src, _) in files {
        let Ok(bytes) = std::fs::read(src) else { continue };
        if let Ok(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) = serde_json::from_slice(&bytes) {
            json_strings(&v, &mut add);
            continue;
        }
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Some(i) = line.find(['=', ':']) else { continue };
            let v = line[i + 1..].trim().trim_end_matches(',').trim();
            add(v.trim_matches(|c| c == '"' || c == '\''));
        }
    }
    // Also as PHP's json_encode prints it: `/` as `\/`.
    for s in out.iter().filter(|s| s.contains('/')).map(|s| s.replace('/', "\\/")).collect::<Vec<_>>() {
        if !out.contains(&s) { out.push(s); }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

fn json_strings(v: &serde_json::Value, add: &mut impl FnMut(&str)) {
    match v {
        serde_json::Value::String(s) => {
            add(s);
            // Also as a JSON dump of it would print it, escapes and all.
            let enc = serde_json::Value::String(s.clone()).to_string();
            add(&enc[1..enc.len() - 1]);
        }
        serde_json::Value::Array(a) => a.iter().for_each(|v| json_strings(v, add)),
        serde_json::Value::Object(o) => o.values().for_each(|v| json_strings(v, add)),
        _ => {}
    }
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

/// `redact` on every string in `v`, keys too.
pub fn redact_json(v: serde_json::Value, secrets: &[String]) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::String(s) => Value::String(redact(&s, secrets)),
        Value::Array(a) => Value::Array(a.into_iter().map(|v| redact_json(v, secrets)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (redact(&k, secrets), redact_json(v, secrets))).collect()),
        v => v,
    }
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

    /// Flushes what can't be the start of a secret of a long unfinished line, redacted. Holds
    /// back less than the longest secret (and an unfinished UTF-8 character), so a secret
    /// split across this flush is still caught. Not the end of the stream: that's `finish`.
    pub fn flush(&mut self) -> Vec<u8> {
        let buf = std::mem::take(&mut self.partial);
        let mut out = Vec::with_capacity(buf.len());
        // `lit`: bytes at the end of `out` copied as they were.
        let (mut i, mut lit) = (0, 0);
        'scan: while i < buf.len() {
            let rest = &buf[i..];
            for s in self.secrets.iter().map(String::as_bytes) {
                if rest.starts_with(s) {
                    out.extend_from_slice(MARK.as_bytes());
                    (i, lit) = (i + s.len(), 0);
                    continue 'scan;
                }
                if rest.len() < s.len() && s.starts_with(rest) { break 'scan; }
            }
            out.push(buf[i]);
            (i, lit) = (i + 1, lit + 1);
        }
        let tail = &out[out.len() - lit.min(3)..];
        if let Some(p) = tail.iter().rposition(|b| *b >= 0xC0) {
            let want = match tail[p] { 0xF0.. => 4, 0xE0.. => 3, _ => 2 };
            let k = tail.len() - p;
            if k < want { out.truncate(out.len() - k); i -= k; }
        }
        self.partial = buf[i..].to_vec();
        out
    }

    /// Flushes the unfinished tail, redacted: the end of the stream.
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
    fn collects_decoded_json_strings() {
        let d = tempfile::tempdir().unwrap();
        let f = |n: &str, c: &str| {
            std::fs::write(d.path().join(n), c).unwrap();
            (d.path().join(n), n.to_string())
        };
        let one = f("one.json", r#"{"apiKey":"glpat-abcdefghijklmnopqrstuvwxyz1234567890"}"#);
        assert_eq!(secrets(&[one]), ["glpat-abcdefghijklmnopqrstuvwxyz1234567890"]);
        let many = f("many.json", r#"{"user":"deploy-bot-1","db":{"password":"p4ss-w0rd-xyz","port":5432},"keys":["k-aaaaaaaaaa"],"debug":true}"#);
        assert_eq!(secrets(&[many]), ["p4ss-w0rd-xyz", "k-aaaaaaaaaa", "deploy-bot-1"]);
        let esc = f("esc.json", r#"{"token":"ab\"cd\\ef\u0041gh"}"#);
        let got = secrets(&[esc]);
        assert_eq!(got, [r#"ab\"cd\\efAgh"#, r#"ab"cd\efAgh"#]);
        assert_eq!(redact(r#"value ab"cd\efAgh end"#, &got), "value [redacted] end");
        assert_eq!(redact(r#"{"token":"ab\"cd\\efAgh"}"#, &got), r#"{"token":"[redacted]"}"#);
    }

    /// Final review M7: PHP's json_encode prints `/` as `\/`.
    #[test]
    fn collects_slash_escaped_forms() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".env"), "DSN=https://bot:pa55-word@db.example/app\n").unwrap();
        let got = secrets(&[(d.path().join(".env"), ".env".into())]);
        assert_eq!(got, [r"https:\/\/bot:pa55-word@db.example\/app", "https://bot:pa55-word@db.example/app"]);
        assert_eq!(redact(r#"{"dsn":"https:\/\/bot:pa55-word@db.example\/app"}"#, &got), r#"{"dsn":"[redacted]"}"#);
        assert_eq!(redact("dsn https://bot:pa55-word@db.example/app", &got), "dsn [redacted]");
    }

    #[test]
    fn flush_holds_back_a_possible_secret_start() {
        let mut r = LineRedactor::new(vec!["glpat-abcdefgh12345".into(), "other-secret".into()]);
        assert!(r.push("é glpat-abcdefgh12345 x glpat-ab".as_bytes()).is_empty());
        let mut out = r.flush();
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "é [redacted] x ");
        out.extend(r.push(b"cdefgh12345 \xc3"));
        out.extend(r.flush());
        out.extend(r.push(b"\xa9 other-"));
        out.extend(r.flush());
        out.extend(r.push(b"secret\n"));
        out.extend(r.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "é [redacted] x [redacted] é [redacted]\n");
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
