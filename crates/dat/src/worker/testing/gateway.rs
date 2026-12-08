use super::*;

/// `mcp::Gateway` without Docker: every server healthy, one fixed prefetch result.
pub(crate) struct FakeGateway {
    prefetch: Value,
    seen: Mutex<Vec<(String, String, String)>>,
}

impl FakeGateway {
    pub fn new(prefetch: Value) -> FakeGateway {
        FakeGateway { prefetch, seen: Mutex::new(vec![]) }
    }

    pub fn prefetches(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl crate::mcp::Gateway for FakeGateway {
    fn ready<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, need: &'a [&'a String])
        -> BoxFut<'a, std::collections::BTreeMap<String, String>> {
        Box::pin(async move { Ok(need.iter().map(|s| ((*s).clone(), "ok".to_string())).collect()) })
    }

    fn prefetch<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> BoxFut<'a, Value> {
        self.seen.lock().unwrap().push((set.into(), job.into(), role.into()));
        Box::pin(async move { Ok(self.prefetch.clone()) })
    }
}

/// One forwarder request on `sock`, as `dat-mcp forward` makes it.
pub(crate) async fn fwd_call(sock: &Path, key: &str, server: &str, body: &Value) -> dat_core::mcp::FwdReply {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let req = dat_core::mcp::FwdRequest { server: server.into(),
        headers: vec![("authorization".into(), format!("Bearer {key}")), ("content-type".into(), "application/json".into())],
        body: B64.encode(body.to_string()) };
    crate::worker::mcp_fwd::ask(sock, &req).await.unwrap()
}

/// What `FakeHttp` answers each request with.
#[derive(Clone, Copy)]
pub(crate) enum HttpMode {
    /// `{"jsonrpc":"2.0","id":<the request's>,"result":{"echo":<request body length>}}`
    Echo,
    /// A result padded to this many bytes.
    Big(usize),
    /// Reads the request, never answers.
    Hang,
    /// An MCP server with this many tools: answers `initialize` and `tools/list`.
    Tools(usize),
}

/// One request `FakeHttp` read.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A fake gateway agent listener: a tiny HTTP/1.1 server on `127.0.0.1:0`.
pub(crate) struct FakeHttp {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeHttp {
    pub async fn start(mode: HttpMode) -> FakeHttp {
        use tokio::io::AsyncReadExt;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = l.accept().await else { return };
                let s = s.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut r = tokio::io::BufReader::new(r);
                    let mut first = String::new();
                    r.read_line(&mut first).await.unwrap();
                    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
                    let mut headers = vec![];
                    loop {
                        let mut h = String::new();
                        r.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        let (n, v) = h.split_once(':').unwrap();
                        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                    let len: usize = headers.iter().find(|(n, _)| n == "content-length").map_or(0, |(_, v)| v.parse().unwrap());
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).await.unwrap();
                    let id = serde_json::from_slice::<Value>(&body).map(|v| v["id"].clone()).unwrap_or(Value::Null);
                    s.lock().unwrap().push(Seen { path, headers, body: body.clone() });
                    let out = match mode {
                        HttpMode::Hang => return std::future::pending::<()>().await,
                        HttpMode::Echo => json!({"jsonrpc": "2.0", "id": id, "result": {"echo": body.len()}}).to_string(),
                        HttpMode::Big(n) => json!({"jsonrpc": "2.0", "id": id, "result": {"pad": "y".repeat(n)}}).to_string(),
                        HttpMode::Tools(n) => {
                            let method = serde_json::from_slice::<Value>(&body).map(|v| v["method"].clone()).unwrap_or(Value::Null);
                            let result = match method.as_str() {
                                Some("initialize") => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fake", "version": "0"}}),
                                Some("tools/list") => json!({"tools": (0..n).map(|i| json!({"name": format!("t{i}"), "inputSchema": {"type": "object"}}))
                                    .collect::<Vec<_>>()}),
                                _ => json!({}),
                            };
                            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
                        }
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: no\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
                    let _ = w.write_all(head.as_bytes()).await;
                    let _ = w.write_all(out.as_bytes()).await;
                });
            }
        });
        FakeHttp { url, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// Runs the MCP calls a test job's input asks for (`mcp_calls`: `{server, body, after_ms?}`;
/// `mcp_parallel` for all at once) through the forwarder socket `sock` with the job's key, and
/// returns each reply body.
pub(crate) async fn mcp_calls(sock: &Path, spec: &JobSpec) -> Vec<Value> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let Some(m) = spec.mcp.as_ref() else { return vec![] };
    let calls: Vec<Value> = spec.input["mcp_calls"].as_array().cloned().unwrap_or_default();
    let one = |c: Value| {
        let (sock, key) = (sock.to_path_buf(), m.key.clone());
        async move {
            if let Some(ms) = c["after_ms"].as_u64() {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let r = fwd_call(&sock, &key, c["server"].as_str().unwrap_or("loki"), &c["body"]).await;
            serde_json::from_slice(&B64.decode(&r.body).unwrap_or_default()).unwrap_or(Value::Null)
        }
    };
    if spec.input["mcp_parallel"] == true {
        // All in flight together; results in input order.
        let handles: Vec<_> = calls.into_iter().map(|c| tokio::spawn(one(c))).collect();
        let mut out = vec![];
        for h in handles {
            out.push(h.await.unwrap_or(Value::Null));
        }
        out
    } else {
        let mut out = vec![];
        for c in calls {
            out.push(one(c).await);
        }
        out
    }
}
