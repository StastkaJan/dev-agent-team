use super::*;

/// Two loopback HTTP/1.1 servers: the first answers every request `307` to the second, which
/// answers `200 {}`. Returns the first's address and how many connections each accepted.
async fn redirecting_server() -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn answer(mut s: tokio::net::TcpStream, reply: String) {
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).await;
        let _ = s.write_all(reply.as_bytes()).await;
        let _ = s.shutdown().await;
    }
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (a, b) = (first.local_addr().unwrap(), second.local_addr().unwrap());
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let f = first_hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = first.accept().await {
            f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{b}/v1/relay/admission\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            tokio::spawn(answer(s, reply));
        }
    });
    let h = hits.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = second.accept().await {
            h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_string();
            tokio::spawn(answer(s, reply));
        }
    });
    (a, first_hits, hits)
}

#[tokio::test]
async fn a_redirect_is_never_followed_with_the_key() {
    let (first, first_hits, second_hits) = redirecting_server().await;
    let t = Tokens::new(dat_relay::system_clock());
    let d = tempfile::tempdir().unwrap();
    let cfg = TokensConfig {
        admission_url: format!("http://{first}/v1/relay/admission"),
        key: "k".into(),
        state_file: d.path().join("admission.json"),
        every: Duration::from_millis(50),
    };
    let j = tokio::spawn(run_tokens(t.clone(), cfg));
    tokio::time::sleep(Duration::from_millis(300)).await;
    j.abort();
    assert!(
        first_hits.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "three fetch rounds"
    );
    assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(t.loaded().is_none());
}

#[tokio::test]
async fn run_tokens_refuses_an_admission_url_that_would_leak_the_key() {
    let t = Tokens::new(dat_relay::system_clock());
    let d = tempfile::tempdir().unwrap();
    let cfg = TokensConfig {
        admission_url: "http://org.invalid/v1/relay/admission".into(),
        key: "k".into(),
        state_file: d.path().join("admission.json"),
        every: Duration::from_millis(50),
    };
    tokio::time::timeout(Duration::from_secs(2), run_tokens(t.clone(), cfg))
        .await
        .expect("returns at once");
    assert!(t.loaded().is_none());
}

#[test]
fn admission_urls_must_be_https_or_loopback() {
    let c = |u: &str| TokensConfig {
        admission_url: u.into(),
        key: "k".into(),
        state_file: "/x".into(),
        every: Duration::from_secs(60),
    };
    assert!(c("https://org.example/v1/relay/admission").check().is_ok());
    assert!(c("http://127.0.0.1:8788/v1/relay/admission")
        .check()
        .is_ok());
    assert!(c("http://[::1]:8788/v1/relay/admission").check().is_ok());
    assert!(c("http://localhost:8788/v1/relay/admission")
        .check()
        .is_ok());
    assert_eq!(
        c("http://127.0.0.1:8788/v1/relay/admission").usage_url(),
        "http://127.0.0.1:8788/v1/relay/usage"
    );
    for bad in [
        "http://org.example/v1/relay/admission",
        "http://127.0.0.1.evil/v1/relay/admission",
        "https://org.example/v1/admission",
        "https://user:pw@org.example/v1/relay/admission",
        "https://org.example/v1/relay/admission?x=1",
        "ftp://127.0.0.1/v1/relay/admission",
        "not a url",
    ] {
        assert!(c(bad).check().is_err(), "{bad}");
    }
    let mut empty = c("https://org.example/v1/relay/admission");
    empty.key = String::new();
    assert!(empty.check().is_err(), "an empty key");
}
