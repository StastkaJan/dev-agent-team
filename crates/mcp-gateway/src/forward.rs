//! `dat-mcp forward` (run host spec §6.2): on a LAN worker, the endpoint its agents call. Each
//! HTTP POST to `/<server>` goes, as one `FwdRequest` line, to the worker daemon's socket, and
//! its one `FwdReply` line comes back. No config, grants, OAuth or audit: it holds no policy,
//! and nothing is stored. GET (a server→client stream) is 405, as at the gateway.

use axum::extract::{Path as UrlPath, Request};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{self as m, FwdReply, FwdRequest};
use http::{Method, StatusCode};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// How long each step of one call may take.
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    /// Reading the agent's request body.
    pub body: Duration,
    /// Connecting to the daemon's socket.
    pub connect: Duration,
    /// Writing the request line to the daemon.
    pub send: Duration,
    /// The daemon's reply line.
    pub answer: Duration,
}

impl Default for Waits {
    /// 120 s in all. `answer` stays above the daemon's own 95 s wait for the laptop, so the
    /// daemon always answers first.
    fn default() -> Self {
        Waits { body: Duration::from_secs(5), connect: Duration::from_secs(5), send: Duration::from_secs(10), answer: Duration::from_secs(100) }
    }
}

pub fn router(socket: PathBuf) -> axum::Router {
    router_with(socket, Waits::default())
}

pub fn router_with(socket: PathBuf, waits: Waits) -> axum::Router {
    let socket = Arc::new(socket);
    axum::Router::new().route("/{server}", axum::routing::any(move |UrlPath(server): UrlPath<String>, req: Request| {
        let socket = socket.clone();
        async move { forward(&socket, waits, server, req).await }
    }))
}

pub async fn run(socket: PathBuf, listen: SocketAddr) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("dat-mcp: forwarding :{} to {}", listen.port(), socket.display());
    axum::serve(l, router(socket)).await?;
    Ok(())
}

/// Whether the request had left this side when the exchange failed.
enum Failed {
    NotSent,
    Sent,
}

fn rpc(request: &[u8], code: i64, text: &str) -> Response {
    ([(http::header::CONTENT_TYPE, "application/json")], m::rpc_error(request, code, text)).into_response()
}

async fn forward(socket: &Path, waits: Waits, server: String, req: Request) -> Response {
    if req.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if !m::valid_key(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let headers: Vec<(String, String)> = req.headers().iter().filter(|(n, _)| m::fwd_request_header(n.as_str()))
        .filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
    let body = match tokio::time::timeout(waits.body, axum::body::to_bytes(req.into_body(), m::FWD_BODY_MAX)).await {
        Ok(Ok(body)) => body,
        Ok(Err(e)) if too_large(&e) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Ok(Err(_)) => return StatusCode::BAD_REQUEST.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let line = serde_json::to_string(&FwdRequest { server, headers, body: B64.encode(&body) }).expect("serializes");
    match ask(socket, waits, &line).await {
        Ok(r) => respond(r).unwrap_or_else(|| rpc(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT)),
        Err(Failed::NotSent) => rpc(&body, m::NOT_MADE, "dat: the worker's daemon isn't answering; this MCP call was not made."),
        Err(Failed::Sent) => rpc(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
    }
}

/// Whether reading the body failed on `FWD_BODY_MAX` (not a broken or aborted upload).
fn too_large(e: &axum::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        cur = err.source();
    }
    false
}

async fn ask(socket: &Path, waits: Waits, line: &str) -> Result<FwdReply, Failed> {
    let s = tokio::time::timeout(waits.connect, tokio::net::UnixStream::connect(socket)).await
        .map_err(|_| Failed::NotSent)?.map_err(|_| Failed::NotSent)?;
    let (r, mut w) = s.into_split();
    // A stalled write may have handed the daemon most of the line: treat it as sent, never retry.
    tokio::time::timeout(waits.send, w.write_all(format!("{line}\n").as_bytes())).await
        .map_err(|_| Failed::Sent)?.map_err(|_| Failed::NotSent)?;
    let mut buf = Vec::new();
    let mut r = BufReader::new(r).take(m::FWD_LINE_MAX as u64 + 1);
    match tokio::time::timeout(waits.answer, r.read_until(b'\n', &mut buf)).await {
        Ok(Ok(n)) if n > 0 && n <= m::FWD_LINE_MAX && buf.ends_with(b"\n") => serde_json::from_slice(&buf).map_err(|_| Failed::Sent),
        _ => Err(Failed::Sent),
    }
}

fn respond(r: FwdReply) -> Option<Response> {
    let body = B64.decode(&r.body).ok()?;
    let mut resp = Response::builder().status(StatusCode::from_u16(r.status).ok()?);
    for (n, v) in r.headers.iter().filter(|(n, _)| m::fwd_reply_header(n)) {
        resp = resp.header(n.as_str(), v.as_str());
    }
    resp.body(axum::body::Body::from(body)).ok()
}

/// `initialize`, then `tools/list`, at `url` with bearer `key`: the number of tools offered.
pub async fn probe(url: &str, key: &str) -> anyhow::Result<usize> {
    let c = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(60)).build()?;
    let call = |id: u64, method: &str, params: serde_json::Value| {
        c.post(url).bearer_auth(key).header("Accept", "application/json, text/event-stream")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).send()
    };
    let init = serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "dat-probe", "version": "0"}});
    let v: serde_json::Value = call(1, "initialize", init).await?.error_for_status()?.json().await?;
    anyhow::ensure!(v.get("result").is_some(), "initialize: {}", v["error"]["message"].as_str().unwrap_or("no result"));
    let v: serde_json::Value = call(2, "tools/list", serde_json::json!({})).await?.error_for_status()?.json().await?;
    let tools = v["result"]["tools"].as_array()
        .ok_or_else(|| anyhow::anyhow!("tools/list: {}", v["error"]["message"].as_str().unwrap_or("no result")))?;
    Ok(tools.len())
}

/// `dat-mcp forward --socket <path> [--listen <addr>]`.
pub async fn main_forward(args: &[String]) -> anyhow::Result<()> {
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let socket = opt("--socket").ok_or_else(|| anyhow::anyhow!("forward: --socket <path>"))?;
    let listen = opt("--listen").unwrap_or_else(|| "0.0.0.0:8080".into()).parse()?;
    run(socket.into(), listen).await
}

/// `dat-mcp probe <url>`, with the key in `DAT_MCP_KEY` (never in argv).
pub async fn main_probe(args: &[String]) -> anyhow::Result<()> {
    let url = args.first().ok_or_else(|| anyhow::anyhow!("probe: <url>"))?;
    let key = std::env::var("DAT_MCP_KEY").map_err(|_| anyhow::anyhow!("probe: DAT_MCP_KEY is not set"))?;
    match probe(url, &key).await {
        Ok(n) => println!("{}", serde_json::json!({"ok": true, "tools": n})),
        Err(e) => {
            println!("{}", serde_json::json!({"ok": false, "error": format!("{e:#}")}));
            std::process::exit(1);
        }
    }
    Ok(())
}
