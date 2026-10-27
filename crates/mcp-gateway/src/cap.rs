//! Whole-result cap and secret redaction (spec §3.3, §6).

use base64::Engine;
use serde_json::{json, Value};

pub struct CapInfo {
    pub bytes: usize,
    pub truncated: bool,
}

pub fn cap(result: Value, max: usize, notes: &[String], redactor: &Redactor) -> (Value, CapInfo) {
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
    // Redact before truncating so a secret cannot survive partially across the cut.
    let mut text = redactor.apply(&parts.join("\n"));
    let bytes = text.len();
    let truncated = bytes > max;
    if truncated {
        let at = text.floor_char_boundary(max);
        let cut = match text[..at].rfind('\n') {
            Some(i) if i > 0 => i,
            _ => at,
        };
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

/// Percent-encodes `s`. With `minimal`, RFC 3986 unreserved bytes stay literal; otherwise every
/// byte except ASCII alphanumerics is encoded. `lower` selects lowercase hex digits.
fn percent(s: &str, minimal: bool, lower: bool) -> String {
    s.bytes()
        .map(|b| {
            let unreserved = b.is_ascii_alphanumeric() || b"-._~".contains(&b);
            if (minimal && unreserved) || (!minimal && b.is_ascii_alphanumeric()) {
                (b as char).to_string()
            } else if lower {
                format!("%{b:02x}")
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl Redactor {
    /// Values shorter than 8 bytes are skipped: redacting them would mangle ordinary text.
    pub fn new(secrets: &[String]) -> Self {
        let mut forms = vec![];
        for s in secrets.iter().filter(|s| s.len() >= 8) {
            forms.push(s.clone());
            forms.push(base64::engine::general_purpose::STANDARD.encode(s));
            forms.push(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s));
            for minimal in [true, false] {
                for lower in [false, true] {
                    forms.push(percent(s, minimal, lower));
                }
            }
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

    fn none() -> Redactor { Redactor::new(&[]) }

    #[test]
    fn notes_and_text_pass_through() {
        let (v, info) = cap(json!({"content": [{"type": "text", "text": "a\nb"}]}), 1000, &["limit 2000→500".into()], &none());
        assert_eq!(text_of(&v), "[dat-mcp: limit 2000→500]\na\nb");
        assert!(!info.truncated);
        assert!(v.get("isError").is_none());
    }

    #[test]
    fn truncates_at_line_boundary() {
        let body = (0..1000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (v, info) = cap(json!({"content": [{"type": "text", "text": body}]}), 200, &[], &none());
        let t = text_of(&v);
        assert!(info.truncated && t.len() < 400);
        assert!(t.contains("[dat-mcp: truncated,") && t.contains("narrow the query]"));
        assert!(t.lines().filter(|l| l.starts_with("line")).all(|l| l.len() <= "line 999".len()));
    }

    #[test]
    fn single_long_line_is_cut_at_max() {
        let line = "z".repeat(10 * 1024);
        let (v, info) = cap(json!({"content": [{"type": "text", "text": line}]}), 200, &[], &none());
        let t = text_of(&v);
        assert!(info.truncated);
        let data = &t[..t.find("\n[dat-mcp: truncated").unwrap()];
        assert!(!data.is_empty() && data.len() <= 200);
        assert_eq!(data.len(), 200);
    }

    #[test]
    fn multiline_secret_straddling_cut_is_fully_redacted() {
        let secret = "SECRET-AAAA\nSECRET-BBBB";
        let body = format!("{}\n{}\n{}", "x".repeat(90), secret, "y".repeat(200));
        let (v, info) = cap(json!({"content": [{"type": "text", "text": body}]}), 105, &[], &Redactor::new(&[secret.into()]));
        let t = text_of(&v);
        assert!(info.truncated);
        assert!(!t.contains("SECRET"), "fragment of secret leaked: {t}");
    }

    #[test]
    fn structured_and_binary_parts() {
        let (v, _) = cap(json!({"content": [{"type": "text", "text": "t"}], "structuredContent": {"a": 1}}), 1000, &[], &none());
        assert_eq!(text_of(&v), "t");
        assert!(v.get("structuredContent").is_none());
        let (v, _) = cap(json!({"content": [], "structuredContent": {"a": 1}}), 1000, &[], &none());
        assert_eq!(text_of(&v), "{\"a\":1}");
        let (v, _) = cap(json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "x", "text": "embedded"}},
            {"type": "resource", "resource": {"uri": "y", "blob": "AAAA"}}], "isError": true}), 1000, &[], &none());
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

    #[test]
    fn redacts_minimal_percent_encoding_with_dash_and_slash() {
        let r = Redactor::new(&["abc-def/ghi+jkl".into()]);
        let out = r.apply("x abc-def%2Fghi%2Bjkl y abc-def%2fghi%2bjkl z abc-def/ghi+jkl");
        assert_eq!(out, "x [redacted] y [redacted] z [redacted]");
    }
}
