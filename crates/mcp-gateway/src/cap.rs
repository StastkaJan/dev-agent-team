//! Whole-result cap and secret redaction (spec §3.3, §6).

use base64::Engine;
use serde_json::{json, Value};

pub struct CapInfo {
    pub bytes: usize,
    pub truncated: bool,
}

pub fn cap(result: Value, max: usize, notes: &[String]) -> (Value, CapInfo) {
    let mut parts: Vec<String> = vec![];
    let mut has_text = false;
    for c in result["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("text") => { has_text = true; parts.push(c["text"].as_str().unwrap_or_default().to_string()) }
            Some("resource") if c["resource"]["text"].is_string() => {
                has_text = true;
                parts.push(c["resource"]["text"].as_str().unwrap().to_string())
            }
            Some(t) => parts.push(format!("[dat-mcp: {t} part omitted]")),
            None => {}
        }
    }
    if !has_text {
        if let Some(s) = result.get("structuredContent").filter(|s| !s.is_null()) {
            parts.push(s.to_string());
        }
    }
    let mut text = parts.join("\n");
    let bytes = text.len();
    let truncated = bytes > max;
    if truncated {
        let cut = text[..text.floor_char_boundary(max)].rfind('\n').unwrap_or(0);
        text.truncate(cut);
        text.push_str(&format!("\n[dat-mcp: truncated, {} KiB → {} KiB; narrow the query]", bytes / 1024, max / 1024));
    }
    if !notes.is_empty() {
        text = format!("[dat-mcp: {}]\n{text}", notes.join("; "));
    }
    let mut out = json!({"content": [{"type": "text", "text": text}]});
    if result["isError"] == true { out["isError"] = true.into(); }
    (out, CapInfo { bytes, truncated })
}

pub struct Redactor(Vec<String>);

impl Redactor {
    /// Values shorter than 8 bytes are skipped: redacting them would mangle ordinary text.
    pub fn new(secrets: &[String]) -> Self {
        let mut forms = vec![];
        for s in secrets.iter().filter(|s| s.len() >= 8) {
            forms.push(s.clone());
            forms.push(base64::engine::general_purpose::STANDARD.encode(s));
            forms.push(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s));
            forms.push(s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.~".contains(&b) { (b as char).to_string() }
                else { format!("%{b:02X}") }).collect());
        }
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        forms.dedup();
        Redactor(forms)
    }

    pub fn apply(&self, text: &str) -> String {
        self.0.iter().fold(text.to_string(), |t, f| t.replace(f.as_str(), "[redacted]"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_of(v: &Value) -> String { v["content"][0]["text"].as_str().unwrap().to_string() }

    #[test]
    fn notes_and_text_pass_through() {
        let (v, info) = cap(json!({"content": [{"type": "text", "text": "a\nb"}]}), 1000, &["limit 2000→500".into()]);
        assert_eq!(text_of(&v), "[dat-mcp: limit 2000→500]\na\nb");
        assert!(!info.truncated);
        assert!(v.get("isError").is_none());
    }

    #[test]
    fn truncates_at_line_boundary() {
        let body = (0..1000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (v, info) = cap(json!({"content": [{"type": "text", "text": body}]}), 200, &[]);
        let t = text_of(&v);
        assert!(info.truncated && t.len() < 400);
        assert!(t.contains("[dat-mcp: truncated,") && t.contains("narrow the query]"));
        assert!(t.lines().filter(|l| l.starts_with("line")).all(|l| l.len() <= "line 999".len()));
    }

    #[test]
    fn structured_and_binary_parts() {
        let (v, _) = cap(json!({"content": [{"type": "text", "text": "t"}], "structuredContent": {"a": 1}}), 1000, &[]);
        assert_eq!(text_of(&v), "t");
        assert!(v.get("structuredContent").is_none());
        let (v, _) = cap(json!({"content": [], "structuredContent": {"a": 1}}), 1000, &[]);
        assert_eq!(text_of(&v), "{\"a\":1}");
        let (v, _) = cap(json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "x", "text": "embedded"}},
            {"type": "resource", "resource": {"uri": "y", "blob": "AAAA"}}], "isError": true}), 1000, &[]);
        assert_eq!(text_of(&v), "[dat-mcp: image part omitted]\nembedded\n[dat-mcp: resource part omitted]");
        assert_eq!(v["isError"], true);
    }

    #[test]
    fn redacts_raw_and_encoded() {
        let r = Redactor::new(&["s3cr3t-token-value".into(), "short".into()]);
        let b64 = base64::engine::general_purpose::STANDARD.encode("s3cr3t-token-value");
        let out = r.apply(&format!("a s3cr3t-token-value b {b64} c s3cr3t%2Dtoken%2Dvalue short"));
        assert_eq!(out, "a [redacted] b [redacted] c [redacted] short");
    }
}
