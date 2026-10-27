//! Durable ops on a worker (spec §4.3): `data/worker/ops/<id>/` holds `meta.json` (op name,
//! creation time, job id), `status`, `events.jsonl` (`{"seq":n,"data":…}` lines) and
//! `result`. Op arguments are never stored, so tokens and file contents stay in memory.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A running op no client followed for this long is cancelled and marked abandoned.
pub const ABANDON_AFTER_SECS: i64 = 86_400;
/// Op dirs older than this are deleted.
pub const KEEP_SECS: i64 = 7 * 86_400;

pub type OpResult = std::result::Result<Value, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Cancelled,
    Abandoned,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
            Status::Abandoned => "abandoned",
        }
    }

    fn parse(s: &str) -> Option<Status> {
        [Status::Running, Status::Done, Status::Failed, Status::Cancelled, Status::Abandoned]
            .into_iter()
            .find(|st| st.as_str() == s.trim())
    }

    pub fn terminal(self) -> bool {
        self != Status::Running
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub op: String,
    pub created: i64,
    /// Agent jobs: the job id, whose container `dat-<job>` a restarted daemon removes.
    #[serde(default)]
    pub job: Option<String>,
    /// Agent jobs: the proxy key, whose allowlist file a restarted daemon removes.
    #[serde(default)]
    pub proxy_key: Option<String>,
}

pub struct OpStore {
    root: PathBuf,
    dir: PathBuf,
    /// Next seq per op, so appends don't count lines every time.
    next: Mutex<HashMap<String, u64>>,
    /// Held while a verdict (result, then status) is written.
    verdict: Mutex<()>,
}

/// Reads the events appended since the last call; a half-written last line waits.
pub struct EventReader {
    file: std::io::BufReader<std::fs::File>,
    partial: String,
}

impl EventReader {
    pub fn read_new(&mut self) -> Result<Vec<(u64, Value)>> {
        let mut out = vec![];
        loop {
            let mut line = String::new();
            if self.file.read_line(&mut line)? == 0 {
                return Ok(out);
            }
            if !line.ends_with('\n') {
                self.partial.push_str(&line);
                return Ok(out);
            }
            let full = std::mem::take(&mut self.partial) + &line;
            let v: Value = serde_json::from_str(full.trim()).context("op event")?;
            out.push((v["seq"].as_u64().context("op event without seq")?, v["data"].clone()));
        }
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl OpStore {
    pub fn new(root: &Path) -> Result<Self> {
        let dir = root.join("data/worker/ops");
        std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        Ok(Self { root: root.to_path_buf(), dir, next: Mutex::new(HashMap::new()), verdict: Mutex::new(()) })
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        ensure!(crate::stack::valid_key(id), "invalid op id {id:?}");
        Ok(self.dir.join(id))
    }

    /// False when `id` already exists: the caller answers with its state instead (dedupe).
    pub fn create(&self, id: &str, meta: &Meta) -> Result<bool> {
        let p = self.path(id)?;
        match std::fs::create_dir(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e).with_context(|| p.display().to_string()),
        }
        std::fs::write(p.join("meta.json"), serde_json::to_string(meta)?)?;
        std::fs::write(p.join("events.jsonl"), "")?;
        write_atomic(&p.join("status"), Status::Running.as_str())?;
        self.next.lock().unwrap().insert(id.into(), 0);
        Ok(true)
    }

    pub fn status(&self, id: &str) -> Result<Option<Status>> {
        let p = self.path(id)?;
        if !p.is_dir() {
            return Ok(None);
        }
        // A dir whose status isn't written yet is being created: running.
        Ok(Some(std::fs::read_to_string(p.join("status")).ok().and_then(|s| Status::parse(&s)).unwrap_or(Status::Running)))
    }

    pub fn meta(&self, id: &str) -> Result<Meta> {
        Ok(serde_json::from_str(&std::fs::read_to_string(self.path(id)?.join("meta.json"))?)?)
    }

    pub fn next_seq(&self, id: &str) -> Result<u64> {
        if let Some(n) = self.next.lock().unwrap().get(id) {
            return Ok(*n);
        }
        let text = std::fs::read_to_string(self.path(id)?.join("events.jsonl")).unwrap_or_default();
        Ok(text.lines().count() as u64)
    }

    /// Appends one event and returns its seq.
    pub fn append(&self, id: &str, data: &Value) -> Result<u64> {
        let p = self.path(id)?.join("events.jsonl");
        let mut next = self.next.lock().unwrap();
        let seq = match next.get(id) {
            Some(n) => *n,
            None => std::fs::read_to_string(&p).unwrap_or_default().lines().count() as u64,
        };
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).with_context(|| p.display().to_string())?;
        f.write_all(format!("{}\n", json!({"seq": seq, "data": data})).as_bytes())?;
        next.insert(id.into(), seq + 1);
        Ok(seq)
    }

    pub fn reader(&self, id: &str) -> Result<EventReader> {
        let f = std::fs::File::open(self.path(id)?.join("events.jsonl"))?;
        Ok(EventReader { file: std::io::BufReader::new(f), partial: String::new() })
    }

    /// Writes the result, then the status (a terminal status means the result is there).
    /// An op that already has a verdict keeps it; the check and both writes happen under one
    /// lock, so a cancel racing the op's own end can't mix their files.
    pub fn finish(&self, id: &str, result: &OpResult, status: Status) -> Result<()> {
        let _one = self.verdict.lock().unwrap();
        if self.status(id)?.is_some_and(Status::terminal) {
            return Ok(());
        }
        let p = self.path(id)?;
        let v = match result {
            Ok(v) => json!({"ok": v}),
            Err(e) => json!({"err": e}),
        };
        write_atomic(&p.join("result"), &v.to_string())?;
        write_atomic(&p.join("status"), status.as_str())?;
        self.next.lock().unwrap().remove(id);
        Ok(())
    }

    pub fn result(&self, id: &str) -> Result<Option<OpResult>> {
        let Ok(text) = std::fs::read_to_string(self.path(id)?.join("result")) else { return Ok(None) };
        let v: Value = serde_json::from_str(&text)?;
        Ok(Some(match v.get("err").and_then(Value::as_str) {
            Some(e) => Err(e.to_string()),
            None => Ok(v["ok"].clone()),
        }))
    }

    /// A client followed the op at `now` (unix seconds).
    pub fn touch(&self, id: &str, now: i64) -> Result<()> {
        Ok(std::fs::write(self.path(id)?.join("followed"), now.to_string())?)
    }

    fn ids(&self) -> Result<Vec<String>> {
        let mut ids: Vec<String> = std::fs::read_dir(&self.dir)?
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|id| crate::stack::valid_key(id))
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// Daemon startup: ops still marked running died with the old process (spec §4.3).
    pub fn fail_running(&self) -> Result<Vec<(String, Meta)>> {
        let mut failed = vec![];
        for id in self.ids()? {
            if self.status(&id)? == Some(Status::Running) {
                self.finish(&id, &Err(crate::worker::RESTARTED.into()), Status::Failed)?;
                failed.push((id.clone(), self.meta(&id)?));
            }
        }
        Ok(failed)
    }

    /// Deletes op dirs older than `KEEP_SECS`; returns running ops nobody followed for
    /// `ABANDON_AFTER_SECS`, for the daemon to cancel and mark abandoned.
    pub fn cleanup(&self, now: i64) -> Result<Vec<String>> {
        let mut abandoned = vec![];
        for id in self.ids()? {
            let Ok(meta) = self.meta(&id) else { continue };
            if now - meta.created > KEEP_SECS {
                let _ = std::fs::remove_dir_all(self.path(&id)?);
                if let Some(job) = meta.job.filter(|j| crate::stack::valid_key(j)) {
                    let _ = std::fs::remove_dir_all(self.root.join("data/jobs").join(job));
                }
                continue;
            }
            let followed = std::fs::read_to_string(self.path(&id)?.join("followed")).ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(meta.created);
            if self.status(&id)? == Some(Status::Running) && now - followed > ABANDON_AFTER_SECS {
                abandoned.push(id);
            }
        }
        Ok(abandoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(created: i64) -> Meta {
        Meta { op: "agent_job".into(), created, job: Some("K-1-lead-ab".into()), proxy_key: None }
    }

    #[test]
    fn ops_are_created_once_and_keep_events_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        assert!(s.create("a1", &meta(100)).unwrap());
        assert!(!s.create("a1", &meta(100)).unwrap(), "a known id is not started twice");
        assert_eq!(s.status("a1").unwrap(), Some(Status::Running));
        assert_eq!(s.status("nope").unwrap(), None);
        assert_eq!(s.meta("a1").unwrap(), meta(100));
        let mut r = s.reader("a1").unwrap();
        for i in 0..3 {
            assert_eq!(s.append("a1", &json!({"line": i})).unwrap(), i);
        }
        let got = r.read_new().unwrap();
        assert_eq!(got.iter().map(|(q, _)| *q).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(got[2].1, json!({"line": 2}));
        assert!(r.read_new().unwrap().is_empty());
        // A new store (a restarted daemon) continues the numbering from the file.
        let s2 = OpStore::new(tmp.path()).unwrap();
        assert_eq!(s2.next_seq("a1").unwrap(), 3);
        assert_eq!(s2.append("a1", &json!({})).unwrap(), 3);
        s2.finish("a1", &Ok(json!({"x": 1})), Status::Done).unwrap();
        s2.finish("a1", &Err("late".into()), Status::Failed).unwrap();
        assert_eq!(s2.status("a1").unwrap(), Some(Status::Done), "the first verdict stays");
        assert_eq!(s2.result("a1").unwrap(), Some(Ok(json!({"x": 1}))));
    }

    #[test]
    fn a_half_written_line_waits_for_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        s.create("a1", &meta(0)).unwrap();
        let mut r = s.reader("a1").unwrap();
        let events = tmp.path().join("data/worker/ops/a1/events.jsonl");
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&events).unwrap();
        write!(f, "{{\"seq\":0,\"da").unwrap();
        assert!(r.read_new().unwrap().is_empty());
        writeln!(f, "ta\":{{\"line\":\"x\"}}}}").unwrap();
        assert_eq!(r.read_new().unwrap(), vec![(0, json!({"line": "x"}))]);
    }

    #[test]
    fn a_restart_fails_the_ops_that_were_running() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        s.create("run", &meta(0)).unwrap();
        s.create("done", &meta(0)).unwrap();
        s.finish("done", &Ok(json!(null)), Status::Done).unwrap();
        let failed = s.fail_running().unwrap();
        assert_eq!(failed, vec![("run".to_string(), meta(0))]);
        assert_eq!(s.status("run").unwrap(), Some(Status::Failed));
        assert_eq!(s.result("run").unwrap(), Some(Err(crate::worker::RESTARTED.to_string())));
        assert_eq!(s.status("done").unwrap(), Some(Status::Done));
    }

    #[test]
    fn cleanup_abandons_unfollowed_ops_and_deletes_old_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        let now = 10_000_000;
        s.create("old", &meta(now - KEEP_SECS - 1)).unwrap();
        std::fs::create_dir_all(tmp.path().join("data/jobs/K-1-lead-ab")).unwrap();
        s.create("stale", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.create("watched", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.touch("watched", now - 60).unwrap();
        s.create("fresh", &meta(now)).unwrap();
        assert_eq!(s.cleanup(now).unwrap(), ["stale"]);
        assert_eq!(s.status("old").unwrap(), None, "op dirs older than 7 days are deleted");
        assert!(!tmp.path().join("data/jobs/K-1-lead-ab").exists(), "with the job dir of their transcript");
        assert_eq!(s.status("watched").unwrap(), Some(Status::Running));
    }

    #[test]
    fn op_ids_are_plain_file_names() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        assert!(s.create("../escape", &meta(0)).is_err());
        assert!(s.create("a/b", &meta(0)).is_err());
    }
}
