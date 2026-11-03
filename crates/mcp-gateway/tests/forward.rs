use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{FwdReply, FwdRequest};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// A fake worker daemon on `sock`: records each request; `answer` makes the reply (None: hang up).
fn fake_daemon(sock: &Path, answer: fn(&FwdRequest) -> Option<FwdReply>) -> Arc<Mutex<Vec<FwdRequest>>> {
    let seen = Arc::new(Mutex::new(vec![]));
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = l.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.unwrap();
            let req: FwdRequest = serde_json::from_str(&line).unwrap();
            let reply = answer(&req);
            s.lock().unwrap().push(req);
            if let Some(rep) = reply {
                w.write_all(format!("{}\n", serde_json::to_string(&rep).unwrap()).as_bytes()).await.unwrap();
            }
        }
    });
    seen
}

async fn serve(sock: PathBuf) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, dat_mcp::forward::router(sock)).await.unwrap() });
    url
}

fn echo(req: &FwdRequest) -> Option<FwdReply> {
    let v: Value = serde_json::from_slice(&B64.decode(&req.body).unwrap()).unwrap();
    Some(FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into()), ("set-cookie".into(), "x".into())],
        body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"server": req.server}}).to_string()) })
}

#[tokio::test]
async fn a_post_goes_to_the_daemon_with_only_the_allowed_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let seen = fake_daemon(&sock, echo);
    let url = serve(sock).await;
    let resp = reqwest::Client::new().post(format!("{url}/loki")).bearer_auth("k1")
        .header("Mcp-Protocol-Version", "2025-06-18").header("Cookie", "c").header("X-Other", "o")
        .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"})).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("set-cookie").is_none(), "reply headers are filtered too");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["result"]["server"], "loki");
    let req = seen.lock().unwrap()[0].clone();
    let names: Vec<String> = req.headers.iter().map(|(n, _)| n.to_ascii_lowercase()).collect();
    assert!(names.contains(&"authorization".into()) && names.contains(&"mcp-protocol-version".into()));
    assert!(!names.iter().any(|n| n == "cookie" || n == "x-other" || n == "host"), "{names:?}");
}

#[tokio::test]
async fn the_forwarder_answers_what_it_can_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let url = serve(tmp.path().join("none.sock")).await;
    let c = reqwest::Client::new();
    assert_eq!(c.get(format!("{url}/loki")).send().await.unwrap().status().as_u16(), 405, "no server→client stream");
    // No daemon: the call never left.
    let v: Value = c.post(format!("{url}/loki")).bearer_auth("k").json(&json!({"jsonrpc": "2.0", "id": 9, "method": "x"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(9), json!(dat_core::mcp::NOT_MADE)));
    // Over 16 MiB is refused before anything is sent.
    let big = vec![b'x'; dat_core::mcp::FWD_BODY_MAX + 1];
    assert_eq!(c.post(format!("{url}/loki")).body(big).send().await.unwrap().status().as_u16(), 413);
}

#[tokio::test]
async fn a_daemon_that_hangs_up_after_the_request_means_outcome_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let seen = fake_daemon(&sock, |_| None);
    let url = serve(sock).await;
    let v: Value = reqwest::Client::new().post(format!("{url}/loki")).bearer_auth("k")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(seen.lock().unwrap().len(), 1, "sent once, never again");
}

#[tokio::test]
async fn probe_initializes_and_counts_the_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    fake_daemon(&sock, |req| {
        let v: Value = serde_json::from_slice(&B64.decode(&req.body).unwrap()).unwrap();
        let result = match v["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "f", "version": "0"}}),
            Some("tools/list") => json!({"tools": [{"name": "a", "inputSchema": {}}, {"name": "b", "inputSchema": {}}]}),
            _ => json!({}),
        };
        Some(FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": result}).to_string()) })
    });
    let url = serve(sock).await;
    assert_eq!(dat_mcp::forward::probe(&format!("{url}/loki"), "k").await.unwrap(), 2);
}

/// A daemon that answers every connection with `reply`, raw, then hangs up.
fn raw_daemon(sock: &Path, reply: Vec<u8>) {
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = l.accept().await.unwrap();
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut line = String::new();
                let (r, mut w) = stream.split();
                BufReader::new(r).read_line(&mut line).await.unwrap();
                let _ = w.write_all(&reply).await;
            });
        }
    });
}

async fn call(url: &str) -> Value {
    reqwest::Client::new().post(format!("{url}/loki")).bearer_auth("k")
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call"})).send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn other_methods_and_bad_server_names_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let url = serve(tmp.path().join("none.sock")).await;
    let c = reqwest::Client::new();
    assert_eq!(c.delete(format!("{url}/loki")).send().await.unwrap().status().as_u16(), 405);
    assert_eq!(c.post(format!("{url}/lo_ki")).body("{}").send().await.unwrap().status().as_u16(), 404);
}

#[tokio::test]
async fn a_reply_line_that_is_garbled_unterminated_or_too_long_means_outcome_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let mut long = vec![b'x'; dat_core::mcp::FWD_LINE_MAX + 1];
    long.push(b'\n');
    for (i, reply) in [b"not json\n".to_vec(), br#"{"status":200,"headers":[],"body":""}"#.to_vec(), long].into_iter().enumerate() {
        let sock = tmp.path().join(format!("fwd{i}.sock"));
        raw_daemon(&sock, reply);
        let v = call(&serve(sock).await).await;
        assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(3), json!(dat_core::mcp::OUTCOME_UNKNOWN)), "reply {i}");
    }
}

fn short(socket: PathBuf) -> axum::Router {
    let ms = std::time::Duration::from_millis(300);
    dat_mcp::forward::router_with(socket, dat_mcp::forward::Waits { body: ms, connect: ms, send: ms, answer: ms })
}

#[tokio::test]
async fn a_body_that_stalls_is_408_and_never_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let seen = fake_daemon(&sock, echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, short(sock)).await.unwrap() });
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"POST /loki HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n{\"id\":").await.unwrap();
    let mut head = vec![0u8; 12];
    tokio::io::AsyncReadExt::read_exact(&mut s, &mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 408");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_daemon_that_never_reads_means_outcome_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let mut held = vec![];
        loop { held.push(l.accept().await.unwrap().0); }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, short(sock)).await.unwrap() });
    // Big enough that the socket buffer fills and the write stalls.
    let body = json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"pad": "x".repeat(8 << 20)}});
    let v: Value = reqwest::Client::new().post(format!("{url}/loki")).json(&body).send().await.unwrap().json().await.unwrap();
    assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(4), json!(dat_core::mcp::OUTCOME_UNKNOWN)));
}
