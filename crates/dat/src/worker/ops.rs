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
    /// Who may follow, cancel or reuse the op (relay spec §5.3): `key:<id>` for a paired
    /// session; absent for an SSH session, and so for every op a v2 daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Agent jobs on a worker with tmux (ADR 0007): the job's session, `dat-job-<job>`, which
    /// the Terminals screen lists and a restarted daemon follows on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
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

pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Op ids and job ids become path components: 1-128 chars of `[A-Za-z0-9_-]`, no dots.
pub(crate) fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn mtime_secs(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

impl OpStore {
    pub fn new(root: &Path) -> Result<Self> {
        let dir = root.join("data/worker/ops");
        std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        Ok(Self { root: root.to_path_buf(), dir, next: Mutex::new(HashMap::new()), verdict: Mutex::new(()) })
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), "invalid op id {id:?}");
        Ok(self.dir.join(id))
    }

    /// A result too large for one RPC line, stored with its op (deleted with the op dir).
    pub fn blob_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self.path(id)?.join("result.blob"))
    }

    /// False when `id` already exists: the caller answers with its state instead (dedupe).
    /// The op dir appears under its final name complete, by a rename.
    pub fn create(&self, id: &str, meta: &Meta) -> Result<bool> {
        let p = self.path(id)?;
        if let Some(job) = &meta.job {
            ensure!(valid_id(job), "invalid job id {job:?}");
        }
        let _one = self.verdict.lock().unwrap();
        if p.exists() {
            return Ok(false);
        }
        let tmp = self.dir.join(format!(".tmp-{id}"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).with_context(|| tmp.display().to_string())?;
        write_atomic(&tmp.join("meta.json"), &serde_json::to_string(meta)?)?;
        std::fs::write(tmp.join("events.jsonl"), "")?;
        write_atomic(&tmp.join("status"), Status::Running.as_str())?;
        match std::fs::rename(&tmp, &p) {
            Ok(()) => {}
            Err(_) if p.exists() => {
                let _ = std::fs::remove_dir_all(&tmp);
                return Ok(false);
            }
            Err(e) => return Err(e).with_context(|| p.display().to_string()),
        }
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

    /// Counts the newline-terminated events of an op's log; a torn last line (a crash in
    /// the middle of a write) is cut off, so the next append starts on a clean line.
    fn recover(&self, id: &str) -> Result<u64> {
        let p = self.path(id)?.join("events.jsonl");
        let bytes = std::fs::read(&p).unwrap_or_default();
        let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if keep < bytes.len() {
            let f = std::fs::OpenOptions::new().write(true).open(&p)?;
            f.set_len(keep as u64)?;
            f.sync_all()?;
        }
        Ok(bytes[..keep].iter().filter(|b| **b == b'\n').count() as u64)
    }

    pub fn next_seq(&self, id: &str) -> Result<u64> {
        if let Some(n) = self.next.lock().unwrap().get(id) {
            return Ok(*n);
        }
        self.recover(id)
    }

    /// Appends one event and returns its seq. An op with a verdict takes no more events.
    pub fn append(&self, id: &str, data: &Value) -> Result<u64> {
        let p = self.path(id)?.join("events.jsonl");
        let mut next = self.next.lock().unwrap();
        ensure!(!self.status(id)?.is_some_and(Status::terminal), "op {id} is finished");
        let seq = match next.get(id) {
            Some(n) => *n,
            None => self.recover(id)?,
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

    /// A client followed the op at `now` (unix seconds). A deleted op is not an error.
    pub fn touch(&self, id: &str, now: i64) -> Result<()> {
        let p = self.path(id)?;
        if !p.is_dir() {
            return Ok(());
        }
        match write_atomic(&p.join("followed"), &now.to_string()) {
            Err(_) if !p.is_dir() => Ok(()),
            r => r,
        }
    }

    pub(crate) fn ids(&self) -> Result<Vec<String>> {
        let mut ids: Vec<String> = std::fs::read_dir(&self.dir)?
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|id| valid_id(id))
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// Daemon startup: ops still marked running died with the old process (spec §4.3), but
    /// those in `keep` (jobs whose tmux session the new daemon follows on, ADR 0007).
    /// An op dir without a readable meta is failed too, but not reported (no job to clean).
    pub fn fail_running(&self, keep: &[String]) -> Result<Vec<(String, Meta)>> {
        let mut failed = vec![];
        for id in self.ids()? {
            if self.status(&id)? == Some(Status::Running) && !keep.contains(&id) {
                self.finish(&id, &Err(crate::worker::RESTARTED.into()), Status::Failed)?;
                if let Ok(meta) = self.meta(&id) {
                    failed.push((id, meta));
                }
            }
        }
        Ok(failed)
    }

    /// Deletes finished op dirs older than `KEEP_SECS` (and the job dir no remaining op
    /// uses); returns running ops nobody followed for `ABANDON_AFTER_SECS`, or older than
    /// `KEEP_SECS`, for the daemon to cancel and mark abandoned. Running ops are never deleted.
    pub fn cleanup(&self, now: i64) -> Result<Vec<String>> {
        let mut abandoned = vec![];
        let mut deleted_jobs: Vec<String> = vec![];
        let mut kept_jobs: Vec<String> = vec![];
        for id in self.ids()? {
            let p = self.path(&id)?;
            let status = self.status(&id)?.unwrap_or(Status::Running);
            let Ok(meta) = self.meta(&id) else {
                // No readable meta: age by the dir's mtime.
                if mtime_secs(&p).is_some_and(|m| now - m > KEEP_SECS) {
                    let _ = std::fs::remove_dir_all(&p);
                }
                continue;
            };
            let job = meta.job.clone().filter(|j| valid_id(j));
            if status.terminal() && now - meta.created > KEEP_SECS {
                let _ = std::fs::remove_dir_all(&p);
                deleted_jobs.extend(job);
                continue;
            }
            kept_jobs.extend(job);
            if status == Status::Running {
                let followed = std::fs::read_to_string(p.join("followed")).ok()
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(meta.created);
                if now - followed > ABANDON_AFTER_SECS || now - meta.created > KEEP_SECS {
                    abandoned.push(id);
                }
            }
        }
        for job in deleted_jobs.iter().filter(|j| !kept_jobs.contains(j)) {
            let _ = std::fs::remove_dir_all(self.root.join("data/jobs").join(job));
        }
        // Half-created ops from a crash.
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let stale = e.file_name().to_string_lossy().starts_with(".tmp-")
                    && mtime_secs(&e.path()).is_some_and(|m| now - m > 3600);
                if stale {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        Ok(abandoned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn op_owners_are_additive_on_disk() {
        let v2: Meta = serde_json::from_str(r#"{"op":"agent_job","created":5,"job":"j","proxy_key":"k"}"#).unwrap();
        assert_eq!(v2.owner, None, "an op a v2 daemon wrote is an SSH op");
        let text = serde_json::to_string(&v2).unwrap();
        assert!(!text.contains("owner"), "SSH ops keep writing what v2 wrote: {text}");
        let paired = Meta { owner: Some(format!("key:{}", "a".repeat(64))), ..v2 };
        assert!(serde_json::to_string(&paired).unwrap().contains(r#""owner":"key:aaaa"#));
    }

    fn meta(created: i64) -> Meta {
        Meta { op: "agent_job".into(), created, job: Some("K-1-lead-ab".into()), proxy_key: None, owner: None, session: None }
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
        let failed = s.fail_running(&[]).unwrap();
        assert_eq!(failed, vec![("run".to_string(), meta(0))]);
        assert_eq!(s.status("run").unwrap(), Some(Status::Failed));
        assert_eq!(s.result("run").unwrap(), Some(Err(crate::worker::RESTARTED.to_string())));
        assert_eq!(s.status("done").unwrap(), Some(Status::Done));
    }

    #[test]
    fn cleanup_abandons_unfollowed_ops_and_deletes_old_finished_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        let now = 10_000_000;
        let job_dir = tmp.path().join("data/jobs/K-1-lead-ab");
        std::fs::create_dir_all(&job_dir).unwrap();
        s.create("old", &meta(now - KEEP_SECS - 1)).unwrap();
        s.finish("old", &Ok(json!(null)), Status::Done).unwrap();
        s.create("stale", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.create("watched", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.touch("watched", now - 60).unwrap();
        s.create("fresh", &meta(now)).unwrap();
        // Old but still running (and followed): never deleted; shares the job id with "old".
        s.create("ancient", &meta(now - KEEP_SECS - 1)).unwrap();
        s.touch("ancient", now - 60).unwrap();
        assert_eq!(s.cleanup(now).unwrap(), ["ancient", "stale"]);
        assert_eq!(s.status("old").unwrap(), None, "finished op dirs older than 7 days are deleted");
        assert_eq!(s.status("ancient").unwrap(), Some(Status::Running));
        assert!(job_dir.exists(), "a remaining op still uses the job dir");
        assert_eq!(s.status("watched").unwrap(), Some(Status::Running));
        for id in ["ancient", "stale", "watched", "fresh"] {
            s.finish(id, &Err("x".into()), Status::Abandoned).unwrap();
        }
        s.cleanup(now + KEEP_SECS + 10).unwrap();
        assert!(!job_dir.exists(), "the job dir goes with its last op");
    }

    #[test]
    fn a_job_id_cannot_point_outside_data_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        let mut m = meta(0);
        m.job = Some(".".into());
        assert!(s.create("a1", &m).is_err());
    }

    #[test]
    fn a_torn_tail_is_cut_and_finished_ops_take_no_events() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        s.create("a1", &meta(0)).unwrap();
        s.append("a1", &json!(0)).unwrap();
        s.append("a1", &json!(1)).unwrap();
        let events = tmp.path().join("data/worker/ops/a1/events.jsonl");
        use std::io::Write;
        write!(std::fs::OpenOptions::new().append(true).open(&events).unwrap(), "{{\"seq\":2,\"da").unwrap();
        let s2 = OpStore::new(tmp.path()).unwrap();
        assert_eq!(s2.next_seq("a1").unwrap(), 2);
        assert_eq!(s2.append("a1", &json!(2)).unwrap(), 2);
        let got = s2.reader("a1").unwrap().read_new().unwrap();
        assert_eq!(got.iter().map(|(q, _)| *q).collect::<Vec<_>>(), [0, 1, 2]);
        s2.finish("a1", &Ok(json!(null)), Status::Done).unwrap();
        assert!(s2.append("a1", &json!(3)).is_err());
    }

    #[test]
    fn half_created_and_meta_less_dirs_are_tolerated() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        let ops = tmp.path().join("data/worker/ops");
        std::fs::create_dir_all(ops.join("broken")).unwrap();
        std::fs::create_dir_all(ops.join(".tmp-x")).unwrap();
        assert!(s.fail_running(&[]).unwrap().is_empty());
        assert_eq!(s.status("broken").unwrap(), Some(Status::Failed));
        assert!(s.cleanup(4_000_000_000).unwrap().is_empty());
        assert!(!ops.join("broken").exists());
        assert!(!ops.join(".tmp-x").exists());
        s.touch("gone", 1).unwrap();
    }

    #[test]
    fn op_ids_are_plain_file_names() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        assert!(s.create("../escape", &meta(0)).is_err());
        assert!(s.create("a/b", &meta(0)).is_err());
        for bad in [".", "..", ""] {
            assert!(s.create(bad, &meta(0)).is_err(), "{bad:?}");
        }
    }
}
