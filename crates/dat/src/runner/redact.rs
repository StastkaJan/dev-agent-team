use super::*;

/// The only environment variables a job's token may travel in (`Credential::token`): it is
/// set on the host's `docker` process, where `LD_PRELOAD` or `DOCKER_HOST` would be code.
pub const TOKEN_VARS: [&str; 4] = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY", "CODEX_API_KEY", "CODEX_AUTH_JSON"];

pub fn check_token_var(var: &str) -> Result<()> {
    anyhow::ensure!(TOKEN_VARS.contains(&var), "token variable {var:?} is not one of {}", TOKEN_VARS.join(", "));
    Ok(())
}

/// `line` with `secret` (the job's token) blanked, before it is stored or forwarded.
pub fn redact(line: &str, secret: &str) -> String {
    if secret.is_empty() { line.to_string() } else { line.replace(secret, "<redacted>") }
}

/// `text` without the login `secret`, nor, for a JSON login (a ChatGPT auth.json), any of its
/// long string values; then its last `STDERR_TAIL` bytes, from a line start when one is near.
pub(super) fn redact_login(text: &str, secret: &str) -> String {
    fn leaves(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) if s.len() >= 16 => out.push(s.clone()),
            serde_json::Value::Array(a) => a.iter().for_each(|x| leaves(x, out)),
            serde_json::Value::Object(o) => o.values().for_each(|x| leaves(x, out)),
            _ => {}
        }
    }
    let mut secrets = vec![secret.to_string()];
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(secret) {
        leaves(&v, &mut secrets);
    }
    // Longest first: a secret holding another is redacted whole.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let t = secrets.iter().fold(text.to_string(), |t, s| redact(&t, s));
    let t = t.trim();
    if t.len() <= STDERR_TAIL {
        return t.to_string();
    }
    let mut start = t.len() - STDERR_TAIL;
    while !t.is_char_boundary(start) {
        start += 1;
    }
    let tail = &t[start..];
    match tail.find('\n') {
        Some(nl) if nl < STDERR_TAIL / 2 => tail[nl + 1..].to_string(),
        _ => tail.to_string(),
    }
}
