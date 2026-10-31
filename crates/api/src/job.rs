//! Job transcripts: a job's input, outcome and the stream turned into displayable entries.

use crate::Host;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, Debug)]
pub struct Entry {
    /// init | text | thinking | tool | result | done | error
    pub kind: &'static str,
    pub title: String,
    pub body: String,
    pub is_error: bool,
}

#[derive(Serialize, Debug)]
pub struct JobView {
    pub id: String,
    pub input: Value,
    /// job_finished event data (role, output, cost, tokens, error); null while running.
    pub finished: Value,
    pub entries: Vec<Entry>,
    pub next: usize,
    /// A cap stopped this read before the end: ask again from `next` right away.
    pub more: bool,
}

const MAX_BODY: usize = 4000;
/// Caps for one `job` call: input.json, one transcript line, and the transcript read.
const MAX_INPUT: u64 = 1 << 20;
const MAX_LINE: usize = 1 << 20;
const MAX_ENTRIES: usize = 2000;
const MAX_STREAM: usize = 4 << 20;

fn clip(s: &str) -> String {
    if s.len() <= MAX_BODY {
        return s.to_string();
    }
    let end = (0..=MAX_BODY).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    format!("{}\n… ({} more chars)", &s[..end], s.len() - end)
}

/// The argument that says what a tool call does, for the one-line title.
fn tool_title(name: &str, input: &Value) -> String {
    let key = ["file_path", "command", "pattern", "path", "url", "description"]
        .iter()
        .find_map(|k| input[*k].as_str());
    match key {
        Some(v) => format!("{name}: {}", v.lines().next().unwrap_or("")),
        None => name.to_string(),
    }
}

pub(crate) fn entries(line: &str) -> Vec<Entry> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
    let e = |kind, title: String, body: String, is_error| Entry { kind, title, body, is_error };
    let blocks = || v["message"]["content"].as_array().cloned().unwrap_or_default();
    match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => vec![e("init", format!("started · {}", v["model"].as_str().unwrap_or("")),
            format!("tools: {}", v["tools"].as_array().map(|t| t.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()), false)],
        Some("assistant") => blocks()
            .iter()
            .filter_map(|b| match b["type"].as_str() {
                Some("text") => Some(e("text", "says".into(), clip(b["text"].as_str().unwrap_or("")), v["is_api_error_message"] == true)),
                Some("thinking") => b["thinking"].as_str().filter(|t| !t.is_empty())
                    .map(|t| e("thinking", "thinks".into(), clip(t), false)),
                Some("tool_use") => Some(e("tool", tool_title(b["name"].as_str().unwrap_or("tool"), &b["input"]),
                    clip(&serde_json::to_string_pretty(&b["input"]).unwrap_or_default()), false)),
                _ => None,
            })
            .collect(),
        Some("user") => blocks()
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                let text = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                    _ => String::new(),
                };
                e("result", "result".into(), clip(&text), b["is_error"] == true)
            })
            .collect(),
        Some("result") => vec![e("done", format!("finished · {} turns · ${:.4}", v["num_turns"], v["total_cost_usd"].as_f64().unwrap_or(0.0)),
            String::new(), v["is_error"] == true)],
        // `codex exec --json`
        Some("thread.started") => vec![e("init", "started · codex".into(), String::new(), false)],
        Some("item.started") if v["item"]["type"] == "command_execution" =>
            vec![e("tool", tool_title("Shell", &v["item"]), String::new(), false)],
        Some("item.completed") => {
            let i = &v["item"];
            let text = |k: &str| clip(i[k].as_str().unwrap_or(""));
            match i["type"].as_str() {
                Some("agent_message") => vec![e("text", "says".into(), text("text"), false)],
                Some("reasoning") => vec![e("thinking", "thinks".into(), text("text"), false)],
                Some("command_execution") => vec![e("result", "result".into(), text("aggregated_output"), i["status"] == "failed")],
                _ => vec![],
            }
        }
        Some("turn.completed") => vec![e("done", format!("finished · {} output tokens", v["usage"]["output_tokens"]), String::new(), false)],
        Some("turn.failed") => vec![e("error", "failed".into(), clip(v["error"]["message"].as_str().unwrap_or("")), true)],
        _ => vec![],
    }
}

impl Host {
    /// A job's input, outcome and transcript from line `from` on (poll while running).
    pub fn job(&self, id: String, from: usize) -> Result<JobView, String> {
        if id.contains('/') || id.contains("..") {
            return Err("bad job id".into());
        }
        let dir = self.root.join("data/jobs").join(&id);
        let input = read_capped(&dir.join("input.json"), MAX_INPUT)
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or(Value::Null);
        let c = self.open()?;
        let mut finished: Value = c
            .query_row("SELECT json FROM events WHERE job_id = ?1 AND kind = 'job_finished' ORDER BY seq DESC LIMIT 1", [&id], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        if finished.is_object() {
            if let Some(q) = dat_core::quota::load(&c).ok().and_then(|m| m.get(&id).copied()) {
                finished["quota"] = serde_json::json!(q);
            }
        }
        let (entries, next, more) = match std::fs::File::open(dir.join("stream.jsonl")) {
            Ok(f) => read_stream(&mut std::io::BufReader::new(f), from).map_err(|e| e.to_string())?,
            Err(_) => (vec![], 0, false),
        };
        Ok(JobView { id, input, finished, entries, next, more })
    }
}

/// The file, unless it's missing or over `max` bytes.
fn read_capped(path: &std::path::Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(max + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= max).then_some(buf)
}

/// One line of a transcript: its text, or just its length when it's over MAX_LINE.
enum Line {
    Text(String),
    TooLong(usize),
}

/// The next line of `r` (without its newline) and the bytes it took; None at EOF. Reads in
/// the reader's chunks: a line is kept only while it's within MAX_LINE (and when `keep`).
fn next_line(r: &mut impl std::io::BufRead, keep: bool) -> std::io::Result<Option<(Line, usize)>> {
    let (mut buf, mut len, mut consumed) = (Vec::new(), 0, 0);
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            if consumed == 0 {
                return Ok(None);
            }
            break;
        }
        let (take, end) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let content = &chunk[..if end { take - 1 } else { take }];
        len += content.len();
        if keep && len <= MAX_LINE {
            buf.extend_from_slice(content);
        } else {
            buf = Vec::new();
        }
        r.consume(take);
        consumed += take;
        if end {
            break;
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
        len -= 1;
    }
    Ok(Some((if len > MAX_LINE { Line::TooLong(len) } else { Line::Text(String::from_utf8_lossy(&buf).into_owned()) }, consumed)))
}

/// Entries from line `from` on, until MAX_ENTRIES entries or MAX_STREAM bytes; the line to
/// continue from, and whether a cap stopped it before the end.
fn read_stream(r: &mut impl std::io::BufRead, from: usize) -> std::io::Result<(Vec<Entry>, usize, bool)> {
    let mut line_no = 0;
    while line_no < from {
        if next_line(r, false)?.is_none() {
            return Ok((vec![], line_no, false));
        }
        line_no += 1;
    }
    let (mut out, mut bytes) = (Vec::new(), 0);
    loop {
        if out.len() >= MAX_ENTRIES || bytes >= MAX_STREAM {
            return Ok((out, line_no, !r.fill_buf()?.is_empty()));
        }
        let Some((line, consumed)) = next_line(r, true)? else { return Ok((out, line_no, false)) };
        line_no += 1;
        bytes += consumed;
        match line {
            Line::Text(l) => out.extend(entries(&l)),
            Line::TooLong(n) => out.push(Entry { kind: "error", title: format!("transcript line too long ({n} bytes)"), body: String::new(), is_error: true }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_transcript_shows_progress() {
        let kinds = |l: &str| entries(l).iter().map(|e| (e.kind, e.title.clone(), e.is_error)).collect::<Vec<_>>();
        assert_eq!(kinds(r#"{"type":"item.started","item":{"type":"command_execution","command":"cat a.ts","status":"in_progress"}}"#),
            [("tool", "Shell: cat a.ts".into(), false)]);
        assert_eq!(kinds(r#"{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"x","status":"failed"}}"#),
            [("result", "result".into(), true)]);
        assert_eq!(kinds(r#"{"type":"item.completed","item":{"type":"agent_message","text":"hi"}}"#), [("text", "says".into(), false)]);
    }

    #[test]
    fn transcript_entries() {
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"tool_use","name":"Read","input":{"file_path":"/work/src/calc.js"}}]}}"#;
        let e = entries(tool);
        assert_eq!((e[0].kind, e[1].kind, e[1].title.as_str()), ("thinking", "tool", "Read: /work/src/calc.js"));
        let res = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"x"}],"is_error":true}]}}"#;
        let r = &entries(res)[0];
        assert_eq!((r.kind, r.body.as_str(), r.is_error), ("result", "x", true));
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"npm test\nmore"}}]}}"#;
        assert_eq!(entries(bash)[0].title, "Bash: npm test");
        assert!(entries("garbage").is_empty());
        assert!(clip(&"é".repeat(3000)).contains("more chars"));
    }

    #[test]
    fn job_reads_the_transcript_from_a_line() {
        let t = crate::testing::TestHost::new();
        let dir = t.dir.path().join("data/jobs/j1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.json"), r#"{"role":"scout"}"#).unwrap();
        std::fs::write(dir.join("stream.jsonl"), concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"a"}]}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"b"}]}}"#, "\n")).unwrap();
        let v = t.host.job("j1".into(), 1).unwrap();
        assert_eq!((v.input["role"].as_str(), v.entries.len(), v.entries[0].body.as_str(), v.next), (Some("scout"), 1, "b", 2));
        assert!(v.finished.is_null());
        assert!(!v.more);
        assert_eq!(t.host.job("../x".into(), 0).unwrap_err(), "bad job id");
        // Past the end: nothing, and `next` is the real line count.
        let v = t.host.job("j1".into(), 10).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (0, 2, false));
    }

    fn text_line(text: &str) -> String {
        format!("{}\n", serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}))
    }

    #[test]
    fn job_pages_a_big_transcript() {
        let t = crate::testing::TestHost::new();
        let dir = t.dir.path().join("data/jobs/j1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stream.jsonl"), (0..2100).map(|i| text_line(&i.to_string())).collect::<String>()).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (2000, 2000, true));
        let v = t.host.job("j1".into(), v.next).unwrap();
        assert_eq!((v.entries.len(), v.entries[0].body.as_str(), v.next, v.more), (100, "2000", 2100, false));
        // The byte cap: 700 kB lines stop after 4 MiB.
        let big = "x".repeat(700_000);
        std::fs::write(dir.join("stream.jsonl"), (0..8).map(|_| text_line(&big)).collect::<String>()).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (6, 6, true));
        let v = t.host.job("j1".into(), v.next).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (2, 8, false));
    }

    #[test]
    fn oversized_records_are_not_parsed() {
        let t = crate::testing::TestHost::new();
        let dir = t.dir.path().join("data/jobs/j1");
        std::fs::create_dir_all(&dir).unwrap();
        let long = text_line(&"x".repeat(1 << 20));
        std::fs::write(dir.join("stream.jsonl"), format!("{long}{}", text_line("after"))).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (2, 2, false));
        let e = &v.entries[0];
        assert_eq!((e.kind, e.title.clone(), e.is_error), ("error", format!("transcript line too long ({} bytes)", long.len() - 1), true));
        assert_eq!(v.entries[1].body, "after");
        std::fs::write(dir.join("input.json"), serde_json::json!({"role": "x".repeat(1 << 20)}).to_string()).unwrap();
        assert!(t.host.job("j1".into(), 0).unwrap().input.is_null());
    }
}
