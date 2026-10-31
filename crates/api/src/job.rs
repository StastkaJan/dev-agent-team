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
    /// Byte offset in the stream to pass back as `from` (opaque to the caller).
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
    /// A job's input, outcome and transcript from byte `from` of its stream on (poll while
    /// running; `next` is where the following call continues).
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
            Ok(f) => read_stream(f, from as u64, !finished.is_null()).map_err(|e| e.to_string())?,
            Err(_) => (vec![], 0, false),
        };
        Ok(JobView { id, input, finished, entries, next: next as usize, more })
    }
}

/// The file, unless it's missing or over `max` bytes.
fn read_capped(path: &std::path::Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(max + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= max).then_some(buf)
}

/// Bytes read from transcript files (tests check the per-call budget with it).
#[cfg(test)]
static READ_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A transcript file whose reads tests can count.
struct Counted(std::fs::File);

impl std::io::Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        #[cfg(test)]
        READ_BYTES.fetch_add(n as u64, std::sync::atomic::Ordering::SeqCst);
        Ok(n)
    }
}

/// One record of a transcript as read: its bytes when kept and within MAX_LINE (+1 for a
/// `\r`), its length without the line end, the bytes it took, and whether it ended in `\n`.
struct Record {
    bytes: Vec<u8>,
    len: u64,
    consumed: u64,
    newline: bool,
}

/// The next record of `r`, read in the reader's chunks; None when `r` has nothing left.
fn next_record(r: &mut impl std::io::BufRead, keep: bool) -> std::io::Result<Option<Record>> {
    let mut rec = Record { bytes: Vec::new(), len: 0, consumed: 0, newline: false };
    let mut last = None;
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let (take, newline) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        let content = &chunk[..take - usize::from(newline)];
        last = content.last().copied().or(last);
        rec.len += content.len() as u64;
        if keep && rec.len <= MAX_LINE as u64 + 1 {
            rec.bytes.extend_from_slice(content);
        } else {
            rec.bytes = Vec::new();
        }
        r.consume(take);
        rec.consumed += take as u64;
        if newline {
            rec.newline = true;
            break;
        }
    }
    if rec.consumed == 0 {
        return Ok(None);
    }
    if rec.newline && last == Some(b'\r') {
        rec.len -= 1;
        rec.bytes.pop();
    }
    Ok(Some(rec))
}

fn error_entry(title: String) -> Entry {
    Entry { kind: "error", title, body: String::new(), is_error: true }
}

fn too_long(len: u64) -> Entry {
    error_entry(format!("transcript line too long ({len}+ bytes)"))
}

/// A record's entries, at most MAX_ENTRIES (the last one then says how many were left out).
fn record_entries(bytes: &[u8]) -> Vec<Entry> {
    let mut out = entries(&String::from_utf8_lossy(bytes));
    if out.len() > MAX_ENTRIES {
        let left_out = out.len() - (MAX_ENTRIES - 1);
        out.truncate(MAX_ENTRIES - 1);
        out.push(error_entry(format!("… {left_out} more entries in this record")));
    }
    out
}

/// Entries from byte `from` of a transcript: at most MAX_ENTRIES of them and MAX_STREAM bytes
/// read. Returns them, the byte to continue from, and whether a cap stopped the call before
/// the end. A call starting inside a record drops the rest of it; a last line without its
/// newline waits for it while the job runs.
fn read_stream(mut file: std::fs::File, from: u64, finished: bool) -> std::io::Result<(Vec<Entry>, u64, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    // Bytes appended during the call wait for the next one.
    let len = file.metadata()?.len();
    if from >= len {
        return Ok((vec![], len, false));
    }
    // The byte before `from` says whether the call starts inside a record.
    file.seek(SeekFrom::Start(from.saturating_sub(1)))?;
    let mut file = Counted(file);
    let mut budget = MAX_STREAM as u64;
    let mut inside = false;
    if from > 0 {
        let mut before = [0u8];
        file.read_exact(&mut before)?;
        inside = before[0] != b'\n';
        budget -= 1;
    }
    let mut r = std::io::BufReader::new(file.take(budget.min(len - from)));
    let mut pos = from;
    let mut out = Vec::new();
    if inside {
        if let Some(rec) = next_record(&mut r, false)? {
            pos += rec.consumed;
            if !rec.newline && pos < len {
                return Ok((out, pos, true));
            }
        }
    }
    loop {
        if out.len() >= MAX_ENTRIES {
            return Ok((out, pos, pos < len));
        }
        // None: the budget is used up (or the file ends) between records.
        let Some(rec) = next_record(&mut r, true)? else { return Ok((out, pos, pos < len)) };
        let end = pos + rec.consumed;
        // Without its newline yet, one more byte may be the `\r` of a CRLF.
        let oversized = rec.len > MAX_LINE as u64 + u64::from(!rec.newline);
        if !rec.newline && end < len {
            // The budget ran out inside this record: an oversized one is skipped from here on,
            // any other is read again whole.
            if oversized {
                out.push(too_long(rec.len));
                return Ok((out, end, true));
            }
            return Ok((out, pos, true));
        }
        if !rec.newline && !finished {
            // A half-written last line.
            if oversized {
                out.push(too_long(rec.len));
                return Ok((out, end, false));
            }
            return Ok((out, pos, false));
        }
        let new = if oversized { vec![too_long(rec.len)] } else { record_entries(&rec.bytes) };
        if !out.is_empty() && out.len() + new.len() > MAX_ENTRIES {
            return Ok((out, pos, true));
        }
        out.extend(new);
        pos = end;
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


    fn text_line(text: &str) -> String {
        format!("{}\n", serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}))
    }

    /// A TestHost with job j1's dir; the stream file's path.
    fn job_dir() -> (crate::testing::TestHost, std::path::PathBuf) {
        let t = crate::testing::TestHost::new();
        let dir = t.dir.path().join("data/jobs/j1");
        std::fs::create_dir_all(&dir).unwrap();
        (t, dir.join("stream.jsonl"))
    }

    fn finish(t: &crate::testing::TestHost) {
        t.sql(r#"INSERT INTO events (ts, job_id, kind, json) VALUES (1, 'j1', 'job_finished', '{"role":"scout"}')"#);
    }

    /// Every page from `from` until `more` is false: the entries, the pages' (from, next), and
    /// the bytes read from the file.
    fn read_all(t: &crate::testing::TestHost, mut from: usize) -> (Vec<Entry>, Vec<(usize, usize)>, u64) {
        READ_BYTES.store(0, std::sync::atomic::Ordering::SeqCst);
        let (mut all, mut pages) = (Vec::new(), Vec::new());
        loop {
            let v = t.host.job("j1".into(), from).unwrap();
            assert!(v.entries.len() <= MAX_ENTRIES);
            pages.push((from, v.next));
            all.extend(v.entries);
            from = v.next;
            if !v.more { break; }
        }
        (all, pages, READ_BYTES.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[test]
    fn job_reads_the_transcript_from_a_cursor() {
        let (t, stream) = job_dir();
        std::fs::write(stream.with_file_name("input.json"), r#"{"role":"scout"}"#).unwrap();
        let (a, b) = (text_line("a"), text_line("b"));
        std::fs::write(&stream, format!("{a}{b}")).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.input["role"].as_str(), v.entries.len(), v.next, v.more), (Some("scout"), 2, a.len() + b.len(), false));
        assert!(v.finished.is_null());
        let v = t.host.job("j1".into(), v.next).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (0, a.len() + b.len(), false));
        std::fs::write(&stream, format!("{a}{b}{}", text_line("c"))).unwrap();
        let v = t.host.job("j1".into(), a.len() + b.len()).unwrap();
        assert_eq!((v.entries.len(), v.entries[0].body.as_str()), (1, "c"));
        assert_eq!(t.host.job("../x".into(), 0).unwrap_err(), "bad job id");
        // Past the end: nothing, and `next` is the file length.
        let len = std::fs::metadata(&stream).unwrap().len() as usize;
        let v = t.host.job("j1".into(), usize::MAX).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (0, len, false));
        // A missing transcript.
        std::fs::remove_file(&stream).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (0, 0, false));
    }

    #[test]
    fn a_big_transcript_is_read_once_in_bounded_pages() {
        let (t, stream) = job_dir();
        // Small records: the entry cap pages them.
        std::fs::write(&stream, (0..4100).map(|i| text_line(&i.to_string())).collect::<String>()).unwrap();
        let size = std::fs::metadata(&stream).unwrap().len();
        let (all, pages, read) = read_all(&t, 0);
        assert_eq!((all.len(), pages.len()), (4100, 3));
        assert!(all.iter().enumerate().all(|(i, e)| e.body == i.to_string()));
        assert!(read >= size && read <= size + pages.len() as u64 * 8193, "read {read} of {size}");
        // 700 kB records: the 4 MiB budget pages them; a record cut by it is read again whole.
        let big = text_line(&"x".repeat(700_000));
        std::fs::write(&stream, big.repeat(20)).unwrap();
        let size = std::fs::metadata(&stream).unwrap().len();
        let (all, pages, read) = read_all(&t, 0);
        assert_eq!(all.len(), 20);
        assert!(pages.iter().all(|(from, next)| next - from <= MAX_STREAM && next > from), "{pages:?}");
        assert_eq!(pages.last().unwrap().1 as u64, size);
        assert!(read <= size + pages.len() as u64 * (big.len() as u64 + 8193), "read {read} of {size} in {} pages", pages.len());
    }

    #[test]
    fn a_giant_record_costs_one_budget_per_call() {
        let (t, stream) = job_dir();
        let giant = "x".repeat(64 << 20);
        std::fs::write(&stream, &giant).unwrap();
        drop(giant);
        READ_BYTES.store(0, std::sync::atomic::Ordering::SeqCst);
        let v = t.host.job("j1".into(), 0).unwrap();
        assert!(READ_BYTES.load(std::sync::atomic::Ordering::SeqCst) <= MAX_STREAM as u64);
        assert_eq!((v.entries.len(), v.entries[0].kind, v.more), (1, "error", true));
        assert!(v.entries[0].title.starts_with("transcript line too long (") && v.entries[0].title.ends_with("+ bytes)"), "{}", v.entries[0].title);
        let (rest, _, read) = read_all(&t, v.next);
        assert!(rest.is_empty(), "{rest:?}");
        assert!(read <= (64 << 20) + MAX_STREAM as u64, "{read}");
        // Its end, and a record after it, are read once the newline comes.
        std::fs::write(&stream, format!("{}\n{}", "x".repeat(64 << 20), text_line("after"))).unwrap();
        let (all, _, _) = read_all(&t, 0);
        assert_eq!((all.len(), all[0].kind, all[1].body.as_str()), (2, "error", "after"));
    }

    #[test]
    fn one_record_gives_at_most_a_page_of_entries() {
        let (t, stream) = job_dir();
        let blocks: Vec<Value> = (0..5000).map(|i| serde_json::json!({"type": "text", "text": i.to_string()})).collect();
        let line = format!("{}\n", serde_json::json!({"type": "assistant", "message": {"content": blocks}}));
        std::fs::write(&stream, format!("{}{line}", text_line("first"))).unwrap();
        // The page stops before the record that doesn't fit, then takes it whole.
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (1, text_line("first").len(), true));
        let v = t.host.job("j1".into(), v.next).unwrap();
        assert_eq!((v.entries.len(), v.more), (2000, false));
        assert_eq!(v.entries[1998].body, "1998");
        let last = &v.entries[1999];
        assert_eq!((last.kind, last.title.as_str()), ("error", "… 3001 more entries in this record"));
    }

    #[test]
    fn a_half_written_line_waits_for_its_newline() {
        let (t, stream) = job_dir();
        let a = text_line("a");
        let b = text_line("b");
        std::fs::write(&stream, format!("{a}{}", &b[..b.len() - 1])).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (1, a.len(), false));
        std::fs::write(&stream, format!("{a}{b}")).unwrap();
        let v = t.host.job("j1".into(), v.next).unwrap();
        assert_eq!((v.entries.len(), v.entries[0].body.as_str(), v.next), (1, "b", a.len() + b.len()));
        // Once the job finished, a last line without a newline is read.
        std::fs::write(&stream, format!("{a}{}", &b[..b.len() - 1])).unwrap();
        finish(&t);
        let v = t.host.job("j1".into(), a.len()).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (1, a.len() + b.len() - 1, false));
    }

    #[test]
    fn records_over_a_mib_are_not_parsed() {
        let (t, stream) = job_dir();
        // Exactly MAX_LINE without its CRLF: parsed.
        let pad = text_line("").len() - 1;
        let exact = text_line(&"x".repeat(MAX_LINE - pad));
        let exact = format!("{}\r\n", exact.trim_end());
        assert_eq!(exact.len(), MAX_LINE + 2);
        let long = text_line(&"x".repeat(MAX_LINE));
        std::fs::write(&stream, format!("{exact}{long}{}", text_line("after"))).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        let kinds: Vec<_> = v.entries.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["text", "error", "text"]);
        assert_eq!(v.entries[1].title, format!("transcript line too long ({}+ bytes)", long.len() - 1));
        assert_eq!(v.entries[2].body, "after");
        // The same line still waiting for its `\n` (the `\r` is there) is not too long either.
        std::fs::write(&stream, &exact[..exact.len() - 1]).unwrap();
        let v = t.host.job("j1".into(), 0).unwrap();
        assert_eq!((v.entries.len(), v.next, v.more), (0, 0, false));
        std::fs::write(&stream, &exact).unwrap();
        assert_eq!(t.host.job("j1".into(), 0).unwrap().entries[0].kind, "text");
        std::fs::write(stream.with_file_name("input.json"), serde_json::json!({"role": "x".repeat(1 << 20)}).to_string()).unwrap();
        assert!(t.host.job("j1".into(), 0).unwrap().input.is_null());
    }
}
