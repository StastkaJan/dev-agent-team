use super::*;

pub(crate) fn save_secret(root: &Path, key: &str, value: &str) -> Result<()> {
    ensure!(
        SECRET_KEYS.contains(&key)
            || chat_keys().any(|k| *k == key)
            || [config::CLAUDE_PREFIX, config::CODEX_PREFIX, "MCP_", REPO_PREFIX].iter().any(|p| key
                .strip_prefix(p)
                .is_some_and(|s| !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))),
        "unsupported secret key"
    );
    // Pastes often bring a trailing newline, or quotes from an `export X="..."` line.
    let value = value.trim();
    let value = ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(value)
        .trim();
    ensure!(
        !value
            .chars()
            .any(|c| c.is_control() || c == '\'' || c == '"')
            && value.trim() == value,
        "use a single-line token or email without quotes or surrounding spaces"
    );
    let path = root.join(".env");
    let old = if path.exists() {
        std::fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let mut lines: Vec<&str> = old
        .lines()
        .filter(|line| line.split_once('=').is_none_or(|(k, _)| k.trim() != key))
        .collect();
    let entry = format!("{key}={value}");
    if !value.is_empty() {
        lines.push(&entry);
    }
    atomic_write(&path, format!("{}\n", lines.join("\n")).as_bytes(), true)?;
    crate::connections::forget(root);
    let pool_path = root.join("config/credentials.yaml");
    if let (Some((id, _)), true) = (config::token_id(key), pool_path.exists()) {
        let mut pool = document(&pool_path)?;
        let entries = pool["credentials"]
            .as_sequence_mut()
            .context("invalid credential pool")?;
        let matches_key = |entry: &serde_yaml::Value| {
            entry["id"].as_str().is_some_and(|e| e == id)
        };
        if value.is_empty() {
            entries.retain(|entry| !matches_key(entry));
        } else if !entries.iter().any(matches_key) {
            entries.push(serde_yaml::to_value(json!({"id": id}))?);
        }
        atomic_write(&pool_path, serde_yaml::to_string(&pool)?.as_bytes(), false)?;
    }
    Ok(())
}
