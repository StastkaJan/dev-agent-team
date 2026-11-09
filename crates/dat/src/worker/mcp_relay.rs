//! The laptop's side of a worker's live MCP calls (run host spec §6.2). `RemoteExecutor`
//! registers each MCP op's grant before Start. Each `McpCall` the worker sends is checked
//! against it (op, key, server), sent to this machine's gateway agent listener
//! (`mcp::agent_endpoint`, 127.0.0.1:8782) and answered with one `McpReply` on the same
//! connection. Nothing is retried and nothing is stored; logs name IDs only. The laptop sends
//! the grant's own key and no other Authorization header, and its client ignores proxy
//! settings (the key goes to 127.0.0.1 only).

use super::proto::{self, McpCall, McpReply, Msg};
use super::remote::Conn;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp as m;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

struct Auth {
    grant: String,
    key: String,
    servers: Vec<String>,
    deadlines: BTreeMap<String, u64>,
    slots: Arc<Semaphore>,
    live: AtomicBool,
    /// The grant's expiry once live (0 before). `activate_worker_grant` writes no grant file
    /// for an expired grant, so the relay refuses calls past it itself.
    expires: AtomicU64,
}

pub struct Relay {
    root: PathBuf,
    worker: String,
    endpoint: String,
    http: reqwest::Client,
    auths: Mutex<HashMap<String, Arc<Auth>>>,
    /// Held while a grant is made live and while one is revoked, so a revoke can't be undone
    /// by a call that checked its auth just before. Taken before `auths`, never after.
    gate: Mutex<()>,
}

impl Relay {
    pub fn new(root: &Path, worker: &str, endpoint: String) -> Relay {
        // `no_proxy`: the bearer key must not go through a proxy from HTTP(S)_PROXY.
        let http = reqwest::Client::builder().no_proxy().build().expect("a reqwest client");
        Relay { root: root.into(), worker: worker.into(), endpoint, http, auths: Mutex::new(HashMap::new()), gate: Mutex::new(()) }
    }

    #[cfg(test)]
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Binds grant record `grant` to `op` and answers `op`'s calls under it from now on.
    pub fn register(&self, op: &str, grant: &str) -> anyhow::Result<()> {
        let _gate = self.gate.lock().unwrap();
        let g = crate::mcp::bind_worker_grant(&self.root, grant, op)?;
        let live = g.expires.is_some();
        // A restored grant that was live already gets its file back if it went missing.
        if live {
            crate::mcp::activate_worker_grant(&self.root, grant, crate::db::now() as u64)?;
        }
        self.auths.lock().unwrap().insert(op.into(), Arc::new(Auth { grant: grant.into(), key: g.key, servers: g.tools.keys().cloned().collect(),
            deadlines: g.deadlines, slots: Arc::new(Semaphore::new(super::mcp_fwd::IN_FLIGHT)), live: AtomicBool::new(live),
            expires: AtomicU64::new(g.expires.unwrap_or(0)) }));
        Ok(())
    }

    /// The worker started op `op`'s job: its grant's expiry runs from now.
    pub fn started(&self, op: &str) {
        let Some(a) = self.auths.lock().unwrap().get(op).cloned() else { return };
        self.activate(op, &a);
    }

    /// Makes `a` live, unless `op` was revoked (or re-registered) meanwhile: the check and the
    /// write are one step under `gate`, and so is `revoke`, so a revoke always wins. The
    /// grant's expiry, or `None` when `op` no longer holds `a` or it couldn't be made live.
    fn activate(&self, op: &str, a: &Arc<Auth>) -> Option<u64> {
        let _gate = self.gate.lock().unwrap();
        if !self.auths.lock().unwrap().get(op).is_some_and(|cur| Arc::ptr_eq(cur, a)) {
            return None;
        }
        if !a.live.swap(true, Ordering::SeqCst) {
            match crate::mcp::activate_worker_grant(&self.root, &a.grant, crate::db::now() as u64) {
                Ok(g) => a.expires.store(g.expires.unwrap_or(0), Ordering::SeqCst),
                Err(e) => {
                    eprintln!("worker {}: MCP grant {} of op {op}: {e:#}", self.worker, a.grant);
                    a.live.store(false, Ordering::SeqCst); // the next call or `started` tries again
                    return None;
                }
            }
        }
        Some(a.expires.load(Ordering::SeqCst))
    }

    /// Forgets `op` and ends its grant: the gateway refuses its key from now on.
    pub fn revoke(&self, op: &str) {
        let _gate = self.gate.lock().unwrap();
        self.auths.lock().unwrap().remove(op);
        // A record whose grant file couldn't go stays for a later revoke (it logs); `op` is
        // forgotten here either way, so the relay refuses its calls.
        crate::mcp::revoke_worker_op(&self.root, op);
    }

    /// Answers `call` off the connection's reader task, on the same connection.
    pub fn spawn(self: &Arc<Self>, conn: Arc<Conn>, call: McpCall) {
        let this = self.clone();
        tokio::spawn(async move {
            let reply = this.answer(&conn, call).await;
            let _ = conn.send(Msg::McpReply(reply)).await;
        });
    }

    fn refused(&self, call: &McpCall, why: &str) -> McpReply {
        eprintln!("worker {}: MCP call refused: op {:?} request {:?} server {:?}: {why}", self.worker, call.op, call.req, call.server);
        McpReply::rpc(&call.req, &B64.decode(&call.body).unwrap_or_default(), m::REFUSED, &format!("dat: {why}"))
    }

    pub(crate) async fn answer(&self, conn: &Arc<Conn>, call: McpCall) -> McpReply {
        let Some(auth) = self.auths.lock().unwrap().get(&call.op).cloned() else {
            return self.refused(&call, "this job has no MCP grant on the laptop");
        };
        // Exactly one Authorization header, and it is the grant's key. The request is rebuilt
        // below with that key alone, so nothing else the worker sent can ride along.
        let authorizations = call.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("authorization")).count();
        if authorizations != 1 || m::bearer(&call.headers) != Some(auth.key.as_str()) || !auth.servers.contains(&call.server) {
            return self.refused(&call, "this call doesn't match the job's MCP grant");
        }
        let Ok(_slot) = auth.slots.clone().try_acquire_owned() else {
            return self.refused(&call, "at most 4 MCP calls at once per job");
        };
        match self.activate(&call.op, &auth) {
            Some(expires) if expires > crate::db::now() as u64 => {}
            _ => return self.refused(&call, "the job's MCP grant has expired or was revoked"),
        }
        // One deadline for the whole exchange, blobs included, while it holds its slot: the
        // server's timeout + 30 s (spec §6.2). Past it the gateway request never starts.
        let until = tokio::time::Instant::now() + Duration::from_secs(auth.deadlines.get(&call.server).copied().unwrap_or(89));
        let body = match &call.blob {
            None => match B64.decode(&call.body) {
                Ok(b) => b,
                Err(_) => return self.refused(&call, "a malformed MCP request"),
            },
            // Dropped at the deadline: its tunnel closes and its op is cancelled.
            Some(r) => match tokio::time::timeout_at(until, conn.download_blob(&self.worker, serde_json::json!({"blob": r}), r)).await {
                Ok(Ok(Some(b))) => b,
                _ => return McpReply::rpc(&call.req, b"", m::NOT_MADE, m::NOT_MADE_TEXT),
            },
        };
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return McpReply::rpc(&call.req, &body, m::NOT_MADE, m::NOT_MADE_TEXT);
        }
        let mut rq = self.http.post(format!("{}/{}", self.endpoint, call.server))
            .header(reqwest::header::HOST, "127.0.0.1").bearer_auth(&auth.key).timeout(left).body(body.clone());
        for (n, v) in call.headers.iter().filter(|(n, _)| m::fwd_request_header(n) && !n.eq_ignore_ascii_case("authorization")) {
            rq = rq.header(n.as_str(), v.as_str());
        }
        let resp = match rq.send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                eprintln!("worker {}: MCP request {}: the gateway's agent listener isn't answering", self.worker, call.req);
                return McpReply::rpc(&call.req, &body, m::NOT_MADE, "dat: the laptop's MCP gateway isn't answering; this MCP call was not made.");
            }
            Err(_) => return McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        };
        let status = resp.status().as_u16();
        let headers: Vec<(String, String)> = resp.headers().iter().filter(|(n, _)| m::fwd_reply_header(n.as_str()))
            .filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
        let Some(answer) = read_capped(resp, m::FWD_BODY_MAX).await else {
            return McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT);
        };
        if answer.len() <= proto::BLOB_INLINE_MAX {
            return McpReply { req: call.req, status, headers, body: B64.encode(&answer), blob: None };
        }
        // Dropped at the deadline: its upload stops and its op is cancelled.
        match tokio::time::timeout_at(until, conn.upload_blob(&self.worker, Arc::new(answer))).await {
            Ok(Ok(Some(r))) => McpReply { req: call.req, status, headers, body: String::new(), blob: Some(r) },
            _ => McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        }
    }
}

/// The response body; `None` when it is over `max` bytes or breaks off.
async fn read_capped(mut resp: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) if out.len() + chunk.len() <= max => out.extend_from_slice(&chunk),
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => return Some(out),
        }
    }
}
