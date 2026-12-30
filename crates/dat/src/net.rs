//! Connection failures (roadmap E2): what counts as a lost connection, which a run retries for
//! `OFFLINE_RETRY_SECS` before escalating, and what is a refused login, which escalates at once.
//! Connectors turn their failures into these; `flow::offline` reads them.
use reqwest::StatusCode;

/// The network or the service is at fault, not the run: retried.
#[derive(Debug)]
pub struct Offline(pub String);

/// The service refused our login (401/403): retrying won't help.
#[derive(Debug)]
pub struct LoggedOut(pub String);

impl std::fmt::Display for Offline {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for Offline {}
impl std::fmt::Display for LoggedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "{}: log in again", self.0) }
}
impl std::error::Error for LoggedOut {}

/// One call to a tracker or Git host: past this it is a lost connection, not a hang.
pub const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// CLI stderr (bkt, acli, docker) that means the network is down, lowercase.
pub const NETWORK_PATTERNS: &[&str] = &[
    "dial tcp", "no such host", "lookup ", "connection refused", "connection reset", "i/o timeout",
    "timed out", "tls handshake", "unexpected eof", "network is unreachable", "temporary failure in name resolution",
    "could not resolve host", "502 bad gateway", "503 service unavailable", "504 gateway timeout",
];

/// A non-success HTTP answer: 401/403 is a refused login, 5xx and 429 a lost connection.
pub fn status_error(status: StatusCode, msg: String) -> anyhow::Error {
    match status.as_u16() {
        401 | 403 => LoggedOut(msg).into(),
        429 | 500..=599 => Offline(msg).into(),
        _ => anyhow::anyhow!(msg),
    }
}

/// A failed CLI call, by its stderr.
pub fn cli_error(msg: String, stderr: &str) -> anyhow::Error {
    let s = stderr.to_lowercase();
    if ["401", "403", "unauthorized", "forbidden"].iter().any(|p| s.contains(p)) {
        LoggedOut(msg).into()
    } else if NETWORK_PATTERNS.iter().any(|p| s.contains(p)) {
        Offline(msg).into()
    } else {
        anyhow::anyhow!(msg)
    }
}

/// Anywhere in the chain: our `Offline`, or a reqwest error that never got an answer (connect,
/// timeout, sending the request, reading the body) or got a 5xx/429.
pub fn is_offline(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Offline>() || c.downcast_ref::<reqwest::Error>().is_some_and(|r| {
        r.is_connect() || r.is_timeout() || r.is_request() || r.is_body()
            || r.status().is_some_and(|s| s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_are_classified() {
        let off = |e: anyhow::Error| is_offline(&e);
        assert!(off(status_error(StatusCode::SERVICE_UNAVAILABLE, "bitbucket 503".into())));
        assert!(off(status_error(StatusCode::TOO_MANY_REQUESTS, "bitbucket 429".into())));
        assert!(off(cli_error("bkt api /x".into(), "Error: Get \"https://api.bitbucket.org/x\": dial tcp: lookup api.bitbucket.org")));
        assert!(off(anyhow::Error::new(Offline("docker pull dat/agent-base failed".into())).context("starting the job")));
        let e = status_error(StatusCode::UNAUTHORIZED, "bitbucket 401".into());
        assert!(!off(e));
        let e = cli_error("bkt api /x".into(), "HTTP 401: Unauthorized");
        assert!(e.to_string().ends_with("log in again") && !is_offline(&e));
        assert!(!off(status_error(StatusCode::NOT_FOUND, "bitbucket 404".into())));
        assert!(!off(cli_error("acli jira".into(), "unknown flag --foo")));
    }

    #[tokio::test]
    async fn a_timeout_and_a_refused_connection_are_offline() {
        // A listener that accepts and never answers: the client's timeout fires.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_millis(200)).build().unwrap();
        let e = anyhow::Error::new(http.get(format!("http://{addr}/")).send().await.unwrap_err());
        assert!(is_offline(&e), "{e:#}");
        drop(l);
        let e = anyhow::Error::new(http.get(format!("http://{addr}/")).send().await.unwrap_err());
        assert!(is_offline(&e), "{e:#}");
    }
}
