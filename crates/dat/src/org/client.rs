//! `OrgClient`: the org service's API (spec §7.5) with R3a's wire types.
use super::files;
use anyhow::{bail, Context, Result};
use dat_org::wire::*;
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::Path;
use std::time::Duration;

/// The largest answer read from the service; no §7.5 body comes near it.
const BODY_CAP: usize = 1 << 20;

/// A non-2xx answer: the service's `ApiError` body, or `http: <status>` when the body isn't one.
#[derive(Debug)]
pub struct OrgError {
    pub status: u16,
    pub body: ErrorBody,
}

impl std::fmt::Display for OrgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.body.code, self.body.message)?;
        if !self.body.live.is_empty() {
            let live: Vec<String> = self
                .body
                .live
                .iter()
                .map(|t| {
                    let used = t.last_used_at.map_or("never used".to_string(), |at| {
                        format!("last used {}", dat_org::day::rfc3339(at))
                    });
                    format!("{} (created by {}, {used})", t.id, t.created_by)
                })
                .collect();
            write!(f, " live tokens: {}", live.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for OrgError {}

/// `http` is built with `.no_proxy()` and `.redirect(Policy::none())` (decision 7).
pub struct OrgClient {
    url: String,
    token: String,
    http: reqwest::Client,
}

/// Decision 7: `https://`, or `http://` on 127.0.0.1, [::1] or localhost; no credentials, query or fragment.
fn check_url(url: &str) -> Result<String> {
    let u = Url::parse(url).with_context(|| format!("org url {url:?}"))?;
    let Some(host) = u.host_str() else { bail!("org url {url:?}: no host") };
    let loopback = matches!(host, "127.0.0.1" | "[::1]" | "localhost");
    match u.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => bail!("org url {url:?}: use https:// (http:// only on 127.0.0.1, [::1] or localhost)"),
        s => bail!("org url {url:?}: scheme {s} (use https://)"),
    }
    if !u.username().is_empty() || u.password().is_some() || u.query().is_some() || u.fragment().is_some() {
        bail!("org url {url:?}: no credentials, query or fragment");
    }
    Ok(url.trim_end_matches('/').to_string())
}

impl OrgClient {
    /// Decision 7's URL check; trailing `/` trimmed.
    pub fn new(url: &str, token: &str) -> Result<OrgClient> {
        let url = check_url(url)?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(OrgClient { url, token: token.to_string(), http })
    }

    /// From org.json and the stored token, read under the store lock (decision 12); a token of another org
    /// than org.json's is an error.
    pub fn from_root(root: &Path) -> Result<OrgClient> {
        let (l, token) = files::linked_and_token(root)?;
        let Some(l) = l else {
            bail!("this install is not linked to an org: `dat org login --url <url> --token-file <file>`")
        };
        let Some(token) = token else {
            bail!("logged out of {}: `dat org login --url {} --token-file <file>`", l.org_name, l.url)
        };
        if dat_org::token::org_of(&token) != Some(l.org_id.as_str()) {
            bail!(
                "the stored token is not of org {} ({}): `dat org logout --forget`, then `dat org login`",
                l.org_name,
                l.org_id
            );
        }
        OrgClient::new(&l.url, &token)
    }

    /// The service URL, trailing `/` trimmed.
    pub fn url(&self) -> &str {
        &self.url
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut u = Url::parse(&self.url)?;
        u.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("org url {}: cannot be a base", self.url))?
            .pop_if_empty()
            .extend(segments);
        Ok(u)
    }

    async fn call<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        u: Url,
        body: Option<&B>,
    ) -> Result<T> {
        let what = format!("{method} {}", u.path());
        let mut req = self.http.request(method, u).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("org service {}: {}", self.url, e.without_url()))?;
        let status = resp.status();
        let mut resp = resp;
        if resp.content_length().is_some_and(|n| n > BODY_CAP as u64) {
            bail!("org service {}: {what}: answer over 1 MiB, refused", self.url);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| anyhow::anyhow!("org service {}: {what}: {}", self.url, e.without_url()))?
        {
            if bytes.len() + chunk.len() > BODY_CAP {
                bail!("org service {}: {what}: answer over 1 MiB, refused", self.url);
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let body = serde_json::from_slice::<ApiError>(&bytes).map(|a| a.error).unwrap_or_else(|_| ErrorBody {
                code: "http".into(),
                message: status.to_string(),
                live: Vec::new(),
            });
            return Err(OrgError { status: status.as_u16(), body }.into());
        }
        serde_json::from_slice(&bytes).with_context(|| format!("org service {}: {what}: unexpected answer", self.url))
    }

    pub async fn whoami(&self) -> Result<Whoami> {
        self.call::<(), _>(Method::GET, self.endpoint(&["v1", "whoami"])?, None).await
    }
}

impl OrgClient {
    pub async fn mint(&self, r: &MintRequest) -> Result<Minted> {
        self.call(Method::POST, self.endpoint(&["v1", "tokens"])?, Some(r)).await
    }

    pub async fn mint_self(&self, r: &SelfRequest) -> Result<Minted> {
        self.call(Method::POST, self.endpoint(&["v1", "tokens", "self"])?, Some(r)).await
    }

    pub async fn recover(&self, handle: &str, r: &RecoverRequest) -> Result<Minted> {
        self.call(Method::POST, self.endpoint(&["v1", "handles", handle, "recover"])?, Some(r)).await
    }

    pub async fn list(&self) -> Result<TokenList> {
        self.call::<(), _>(Method::GET, self.endpoint(&["v1", "tokens"])?, None).await
    }

    /// `GET /v1/tokens` narrowed: one handle's (`handle`), live only (`live`), admin tokens only (`admin`).
    pub async fn list_where(&self, handle: Option<&str>, live: bool, admin: bool) -> Result<TokenList> {
        let mut u = self.endpoint(&["v1", "tokens"])?;
        {
            let mut q = u.query_pairs_mut();
            if let Some(h) = handle {
                q.append_pair("handle", h);
            }
            if live {
                q.append_pair("live", "true");
            }
            if admin {
                q.append_pair("admin", "true");
            }
        }
        self.call::<(), _>(Method::GET, u, None).await
    }

    /// `GET /v1/tokens/{id}` (admin).
    pub async fn token(&self, id: &str) -> Result<TokenInfo> {
        self.call::<(), _>(Method::GET, self.endpoint(&["v1", "tokens", id])?, None).await
    }

    pub async fn revoke(&self, id: &str, compromised: bool) -> Result<Revoked> {
        let mut u = self.endpoint(&["v1", "tokens", id])?;
        if compromised {
            u.query_pairs_mut().append_pair("compromised", "true");
        }
        self.call::<(), _>(Method::DELETE, u, None).await
    }

    pub async fn usage(&self, from: &str, to: &str) -> Result<UsageList> {
        let mut u = self.endpoint(&["v1", "usage"])?;
        u.query_pairs_mut().append_pair("from", from).append_pair("to", to);
        self.call::<(), _>(Method::GET, u, None).await
    }

    pub async fn audit(&self, since: i64) -> Result<AuditList> {
        let mut u = self.endpoint(&["v1", "audit"])?;
        u.query_pairs_mut().append_pair("since", &since.to_string());
        self.call::<(), _>(Method::GET, u, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Two loopback listeners answering raw HTTP/1.1: the first `307 Location: <second>/v1/whoami`, the second
    /// counts its connections and answers 200.
    async fn redirecting_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (a, b) = (first.local_addr().unwrap(), second.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let answer = |listener: TcpListener, reply: String, hits: Option<Arc<AtomicUsize>>| {
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    if let Some(h) = &hits {
                        h.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(reply.as_bytes()).await;
                    let _ = s.shutdown().await;
                }
            })
        };
        answer(first, format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{b}/v1/whoami\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"), None);
        answer(second, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into(), Some(hits.clone()));
        (a, hits)
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_token() {
        let (first, second_hits) = redirecting_server().await;
        let e = OrgClient::new(&format!("http://{first}"), "dat_org_x").unwrap().whoami().await.unwrap_err();
        assert!(e.to_string().contains("307"), "{e:#}");
        assert_eq!(second_hits.load(Ordering::SeqCst), 0);
    }

    /// A loopback server answering 200 with a `len`-byte body, written in chunks.
    async fn big_body_server(len: usize) -> std::net::SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
                if s.write_all(head.as_bytes()).await.is_err() {
                    continue;
                }
                let chunk = vec![b' '; 64 * 1024];
                let mut left = len;
                while left > 0 {
                    let n = left.min(chunk.len());
                    if s.write_all(&chunk[..n]).await.is_err() {
                        break;
                    }
                    left -= n;
                }
                let _ = s.shutdown().await;
            }
        });
        a
    }

    #[tokio::test]
    async fn an_answer_past_the_body_cap_is_refused() {
        let a = big_body_server(3 << 20).await;
        let e = OrgClient::new(&format!("http://{a}"), "dat_org_x").unwrap().whoami().await.unwrap_err();
        assert!(e.to_string().contains("answer over 1 MiB"), "{e:#}");
    }

    #[test]
    fn org_urls_must_be_https_or_loopback() {
        for ok in ["https://org.example", "http://127.0.0.1:8788/", "http://[::1]:1", "http://localhost:2"] {
            assert!(OrgClient::new(ok, "t").is_ok(), "{ok}");
        }
        for bad in ["http://org.example", "ftp://x", "org.example"] {
            assert!(OrgClient::new(bad, "t").is_err(), "{bad}");
        }
    }

    #[test]
    fn an_error_body_names_its_code_and_the_live_tokens() {
        let e = OrgError {
            status: 409,
            body: ErrorBody {
                code: "handle_live".into(),
                message: "alice has live tokens".into(),
                live: vec![LiveToken { id: "taaaaaaaaaaaa".into(), created_by: "tbbbbbbbbbbbb".into(), last_used_at: None }],
            },
        };
        let s = e.to_string();
        assert!(s.starts_with("handle_live: alice has live tokens"), "{s}");
        assert!(s.contains("live tokens: taaaaaaaaaaaa (created by tbbbbbbbbbbbb, never used)"), "{s}");
    }
}
