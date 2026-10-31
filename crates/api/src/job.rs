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
}

const MAX_BODY: usize = 4000;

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
        let input = std::fs::read_to_string(dir.join("input.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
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
        let text = std::fs::read_to_string(dir.join("stream.jsonl")).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let entries = lines.iter().skip(from).flat_map(|l| entries(l)).collect();
        Ok(JobView { id, input, finished, entries, next: lines.len() })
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
        assert_eq!(t.host.job("../x".into(), 0).unwrap_err(), "bad job id");
    }
}
