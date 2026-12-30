//! Scrubs the values of mounted `files:` secrets from output an agent sees.

use std::path::PathBuf;

const MARK: &str = "[redacted]";

/// Secret values found in the source files: every string of a JSON file (decoded, at any
/// depth); in other files `KEY=VALUE`, `key: value` and `"key": "value"` lines, a quoted value
/// that runs over several lines included. Short, numeric, boolean, path-like, local-host and
/// plain-word values are not secrets. A multi-line value also counts line by line, so output
/// redacted a line at a time still catches it. Each also with `/` as `\/` (PHP's json_encode).
/// Longest first, deduplicated. A file that can't be read is an error: its values would go
/// unredacted.
pub fn secrets(files: &[(PathBuf, String)]) -> anyhow::Result<Vec<String>> {
    use anyhow::Context;
    let mut out: Vec<String> = vec![];
    let mut add = |v: &str| {
        if !keep(v) { return; }
        let mut one = |v: &str| if !out.iter().any(|s| s == v) { out.push(v.to_string()) };
        one(v);
        if v.contains('\n') {
            // Every long line of a secret is one, path-like or not (a PEM body line may start
            // with `/`); PEM armour lines are no secret.
            for l in v.lines().map(str::trim).filter(|l| l.len() >= 8 && !l.starts_with("-----")) { one(l); }
        }
    };
    for (src, _) in files {
        let bytes = std::fs::read(src).with_context(|| format!("reading {} for redaction", src.display()))?;
        if let Ok(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) = serde_json::from_slice(&bytes) {
            json_strings(&v, &mut add);
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut lines = text.lines();
        while let Some(line) = lines.next() {
            let Some(i) = line.find(['=', ':']) else { continue };
            let raw = line[i + 1..].trim();
            let v = match raw.chars().next().filter(|q| matches!(q, '"' | '\'')) {
                // Up to its closing quote; a comment may follow.
                Some(q) => match close_quote(raw, q) {
                    Some(end) => raw[1..end].to_string(),
                    // `KEY="-----BEGIN …`: it runs on to the line that holds its closing quote.
                    None => {
                        let mut v = raw[1..].to_string();
                        for more in lines.by_ref() {
                            v.push('\n');
                            match close_quote(&format!("{q}{more}"), q) {
                                Some(end) => { v.push_str(&more[..end - 1]); break; }
                                None => v.push_str(more.trim_end()),
                            }
                        }
                        v
                    }
                },
                // Unquoted: a ` #` starts a comment.
                None => raw.split(" #").next().unwrap_or_default().trim().trim_end_matches(',').trim().to_string(),
            };
            add(&v);
        }
    }
    // Also as PHP's json_encode prints it: `/` as `\/`.
    for s in out.iter().filter(|s| s.contains('/')).map(|s| s.replace('/', "\\/")).collect::<Vec<_>>() {
        if !out.contains(&s) { out.push(s); }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    Ok(out)
}

/// Where the quote `q` that opens `s` closes: the next `q` not escaped by a backslash (in
/// double quotes only, as in dotenv and YAML).
fn close_quote(s: &str, q: char) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' if q == '"' => escaped = true,
            _ if c == q => return Some(i),
            _ => {}
        }
    }
    None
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

/// Whether `v` is worth redacting. Besides the obvious non-secrets: a value of one character
/// class (lower case, upper case, digits or symbols; `-`, `_` and `.` don't count) under 12
/// characters is a plain word (`development`, `database`, `storefront`). Redacting those would
/// hide what the agent needs to read; a token has digits, mixed case or symbols, or is longer.
fn keep(v: &str) -> bool {
    let classes = [v.chars().any(|c| c.is_ascii_lowercase()), v.chars().any(|c| c.is_ascii_uppercase()),
        v.chars().any(|c| c.is_ascii_digit()), v.chars().any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))];
    v.len() >= 8
        && (classes.iter().filter(|c| **c).count() >= 2 || v.len() >= 12)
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
    fn collects_env_yaml_and_json_values() {
        let d = std::env::temp_dir().join(format!("dat-redact-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = |n: &str, c: &str| {
            std::fs::write(d.join(n), c).unwrap();
            (d.join(n), n.to_string())
        };
        let files = [
            f(".env", "GITLAB_NPM_TOKEN=glpat-abcdefgh12345\nPORT=8080\nDEBUG=true\n"),
            f("a.yaml", "password: s3cr3t-value\npath: /var/www\nhost: localhost\n"),
            f("c.json", "{\n  \"apiKey\": \"k-123456789\",\n}\n"),
        ];
        let got = ok_secrets(&files);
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
        assert_eq!(ok_secrets(&[one]), ["glpat-abcdefghijklmnopqrstuvwxyz1234567890"]);
        let many = f("many.json", r#"{"user":"deploy-bot-1","db":{"password":"p4ss-w0rd-xyz","port":5432},"keys":["k-aaaaaaaaaa"],"debug":true}"#);
        assert_eq!(ok_secrets(&[many]), ["p4ss-w0rd-xyz", "k-aaaaaaaaaa", "deploy-bot-1"]);
        let esc = f("esc.json", r#"{"token":"ab\"cd\\ef\u0041gh"}"#);
        let got = ok_secrets(&[esc]);
        assert_eq!(got, [r#"ab\"cd\\efAgh"#, r#"ab"cd\efAgh"#]);
        assert_eq!(redact(r#"value ab"cd\efAgh end"#, &got), "value [redacted] end");
        assert_eq!(redact(r#"{"token":"ab\"cd\\efAgh"}"#, &got), r#"{"token":"[redacted]"}"#);
    }

    /// Final review M7: PHP's json_encode prints `/` as `\/`.
    #[test]
    fn collects_slash_escaped_forms() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".env"), "DSN=https://bot:pa55-word@db.example/app\n").unwrap();
        let got = ok_secrets(&[(d.path().join(".env"), ".env".into())]);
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

    fn ok_secrets(files: &[(PathBuf, String)]) -> Vec<String> {
        secrets(files).unwrap()
    }

    fn file(d: &tempfile::TempDir, name: &str, content: &str) -> (PathBuf, String) {
        std::fs::write(d.path().join(name), content).unwrap();
        (d.path().join(name), name.to_string())
    }

    /// Everything a `LineRedactor` lets through for `chunks`, then `finish`.
    fn stream(secrets: &[String], chunks: &[&str]) -> String {
        let mut r = LineRedactor::new(secrets.to_vec());
        let mut out: Vec<u8> = chunks.iter().flat_map(|c| r.push(c.as_bytes())).collect();
        out.extend(r.finish());
        String::from_utf8(out).unwrap()
    }

    /// PEM armour lines, built so no scanner takes the test for a key.
    fn armour(what: &str, kind: &str) -> String {
        format!("-----{what} {kind}-----")
    }

    /// Grill C-M3/X-9: a multi-line JSON secret (a PEM key) printed decoded, the read split at
    /// one of its newlines, and a multi-line quoted `.env` value: no line of either gets through.
    #[test]
    fn multi_line_secrets_are_redacted_line_by_line() {
        let d = tempfile::tempdir().unwrap();
        let (begin, end) = (armour("BEGIN", "PRIVATE KEY"), armour("END", "PRIVATE KEY"));
        let json = file(&d, "sa.json", &format!(r#"{{"private_key": "{begin}\nsecret-first-line\nsecret-second-line\n{end}\n"}}"#));
        let got = ok_secrets(&[json]);
        let printed = format!("key:\n{begin}\n");
        for chunks in [[printed.as_str(), "secret-first-line\n", "secret-second-line\n"], [printed.as_str(), "secret-first-line\nsecret-sec", "ond-line\n"]] {
            let out = stream(&got, &chunks);
            assert!(!out.contains("secret-first-line") && !out.contains("secret-second-line"), "{out}");
        }
        let (begin, end) = (armour("BEGIN", "RSA PRIVATE KEY"), armour("END", "RSA PRIVATE KEY"));
        let env = file(&d, ".env", &format!("A=1\nKEY=\"{begin}\nMIIEowIBAAKCAQEAx1\nAbCdEfGh0123456789\n{end}\"\nTOKEN=glpat-abcdefgh12345\n"));
        let got = ok_secrets(&[env]);
        let out = stream(&got, &["MIIEowIBAAKCAQEAx1\n", "AbCdEfGh0123", "456789\n", "glpat-abcdefgh12345\n"]);
        assert_eq!(out, "[redacted]\n[redacted]\n[redacted]\n");
        assert!(!got.contains(&begin), "{got:?}");
    }

    /// Grill C-M4: plain words in `.env.local` are not secrets; tokens still are.
    #[test]
    fn plain_words_are_not_secrets() {
        let d = tempfile::tempdir().unwrap();
        let env = file(&d, ".env.local", "APP_ENV=development\nDB_HOST=database\nDB_NAME=storefront\nAPP=MyApplication\n\
            T1=glpat-abcdefgh12345\nT2=deadbeefcafebabe\nT3=dGhpc2lzYXNlY3JldA==\nT4=correcthorsebattery\nT5=Hunter22\n");
        let got = ok_secrets(&[env]);
        for word in ["development", "database", "storefront"] { assert!(!got.iter().any(|s| s == word), "{word}: {got:?}"); }
        for token in ["glpat-abcdefgh12345", "deadbeefcafebabe", "dGhpc2lzYXNlY3JldA==", "correcthorsebattery", "Hunter22", "MyApplication"] {
            assert!(got.iter().any(|s| s == token), "{token}: {got:?}");
        }
    }

    /// Grill X-10: a source file that can't be read fails redaction instead of being skipped.
    #[test]
    fn an_unreadable_file_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let gone = (d.path().join("missing.env"), "missing.env".to_string());
        assert!(secrets(&[gone]).is_err());
    }

    /// Grill round 2 (Codex X-9): a PEM body line may start with `/`; once its value is a
    /// secret, each long line of it is one too, path-like or not.
    #[test]
    fn a_pem_body_line_starting_with_a_slash_is_redacted() {
        let d = tempfile::tempdir().unwrap();
        let (begin, end) = (armour("BEGIN", "PRIVATE KEY"), armour("END", "PRIVATE KEY"));
        let body = "/AbC123xyDEF456ghiJKL789mnoPQR012stuVWX345yzaBCD678efgHIJ901klmN";
        let json = file(&d, "sa.json", &format!(r#"{{"private_key": "{begin}\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n{body}\n{end}\n"}}"#));
        let got = ok_secrets(&[json]);
        let out = stream(&got, &[&format!("{begin}\n"), "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n", &format!("{body}\n")]);
        assert!(!out.contains(body), "{out}");
    }

    /// Grill round 2 (Codex N2): a quoted value with a comment after it is closed on its line;
    /// the next assignment's token is still collected.
    #[test]
    fn a_quoted_value_with_a_comment_does_not_swallow_the_next_line() {
        let d = tempfile::tempdir().unwrap();
        let env = file(&d, ".env", "APP_ENV=\"development\" # local environment\nGITLAB_NPM_TOKEN=glpat-sensitive123456\n");
        let got = ok_secrets(&[env]);
        assert!(got.iter().any(|s| s == "glpat-sensitive123456"), "{got:?}");
        assert_eq!(redact("npm ERR invalid token glpat-sensitive123456", &got), "npm ERR invalid token [redacted]");
        assert!(!got.iter().any(|s| s.contains("development")), "{got:?}");
    }
}
