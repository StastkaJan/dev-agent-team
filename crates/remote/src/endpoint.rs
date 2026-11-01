//! Where a phone reaches its host: directly, through the relay, or both (direct first).
use crate::ws::{self, WsLink};
use anyhow::{anyhow, bail, Result};
use std::time::Duration;
use tokio_tungstenite::MaybeTlsStream;

/// With a relay to fall back on, a direct dial that takes longer gives way to it.
pub const DIRECT_TIMEOUT: Duration = Duration::from_secs(3);

/// The host's addresses as a phone knows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoints {
    /// `host:port` the phone can dial (tailnet, LAN).
    pub direct: Option<String>,
    /// The relay's URL (`ws://` or `wss://`) and the host's room on it.
    pub relay: Option<(String, String)>,
}

impl From<String> for Endpoints {
    fn from(addr: String) -> Endpoints {
        Endpoints {
            direct: Some(addr),
            relay: None,
        }
    }
}

impl Endpoints {
    /// From a pairing code or a saved host: an empty `addr` is no direct address, and the
    /// relay needs both its URL and the room.
    pub fn new(addr: &str, relay: Option<&str>, room: Option<&str>) -> Endpoints {
        Endpoints {
            direct: (!addr.is_empty()).then(|| addr.to_string()),
            relay: relay.zip(room).map(|(u, r)| (u.to_string(), r.to_string())),
        }
    }
}

/// How the current connection reaches the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Direct,
    Relay,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Direct => "direct",
            Via::Relay => "relay",
        }
    }
}

/// A well-formed relay URL: `ws://` or `wss://`, a host, no query or fragment.
pub fn check_relay_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"))
        .ok_or_else(|| anyhow!("the relay URL must start with ws:// or wss://"))?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || host.starts_with(':') {
        bail!("the relay URL has no host");
    }
    if url.contains(['?', '#']) || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("the relay URL can't have a query, a fragment or spaces");
    }
    Ok(())
}

/// A room id as the relay derives it: 16 bytes, base64url without padding (22 chars).
pub fn valid_room(room: &str) -> bool {
    room.len() == 22
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The phone's socket on the relay: `<relay>/v1/phone/<room>`.
pub fn phone_url(relay: &str, room: &str) -> Result<String> {
    check_relay_url(relay)?;
    if !valid_room(room) {
        bail!("bad relay room");
    }
    Ok(format!("{}/v1/phone/{room}", relay.trim_end_matches('/')))
}

type Link = WsLink<MaybeTlsStream<tokio::net::TcpStream>>;

/// Dials and runs `handshake` direct first (both within `DIRECT_TIMEOUT` when there is a
/// relay to fall back on), then through the relay. `path` is the direct protocol path. The
/// relay is tried when the direct path doesn't connect or its handshake fails (another
/// machine at that address); when both fail the error names both. A host that answers 426
/// (another protocol) isn't tried again through the relay: it is the same host.
pub async fn connect<T, F, Fut>(eps: &Endpoints, path: &str, mut handshake: F) -> Result<(T, Via)>
where
    F: FnMut(Link) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let Some(addr) = &eps.direct else {
        return match &eps.relay {
            Some((url, room)) => Ok((relayed(url, room, &mut handshake).await?, Via::Relay)),
            None => Err(anyhow!("no address to reach the host")),
        };
    };
    let Some((url, room)) = &eps.relay else {
        let link = ws::dial_path(addr, path).await?;
        return Ok((handshake(link).await?, Via::Direct));
    };
    let direct = tokio::time::timeout(DIRECT_TIMEOUT, async {
        let link = ws::dial_path(addr, path).await?;
        handshake(link).await
    })
    .await;
    let d = match direct {
        Ok(Ok(t)) => return Ok((t, Via::Direct)),
        Ok(Err(e)) if upgrade_required(&e) => return Err(e),
        Ok(Err(e)) => e,
        Err(_) => anyhow!("direct connect timed out"),
    };
    match relayed(url, room, &mut handshake).await {
        Ok(t) => Ok((t, Via::Relay)),
        // The host itself turned the device away directly: that refusal is the one to show.
        Err(r) if refused(&d) && !refused(&r) => Err(d.context(format!("relay: {r:#}; direct"))),
        Err(r) => Err(r.context(format!("direct: {d:#}; relay"))),
    }
}

/// Dial the relay's phone socket for `room` and run `handshake` over it.
async fn relayed<T, F, Fut>(url: &str, room: &str, handshake: &mut F) -> Result<T>
where
    F: FnMut(Link) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let link = ws::dial_link(&phone_url(url, room)?).await?;
    handshake(link).await
}

/// The handshake was refused by a host (4401), not just lost.
fn refused(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<ws::Refused>().is_some())
}

/// The host answered the upgrade with 426: it speaks another protocol version.
pub(crate) fn upgrade_required(e: &anyhow::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error as WsError;
    e.chain().any(|c| {
        matches!(c.downcast_ref::<WsError>(), Some(WsError::Http(resp)) if resp.status().as_u16() == 426)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_urls_take_ws_and_wss_relays() {
        let room = "AAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(
            phone_url("wss://relay.example.com/", room).unwrap(),
            format!("wss://relay.example.com/v1/phone/{room}")
        );
        assert_eq!(
            phone_url("ws://10.0.0.1:7778/prefix", room).unwrap(),
            format!("ws://10.0.0.1:7778/prefix/v1/phone/{room}")
        );
        for bad in [
            "https://relay.example.com",
            "relay.example.com",
            "wss://",
            "wss://:443",
            "wss://r.example?x=1",
            "wss://r.example#f",
            "wss://r example",
        ] {
            assert!(phone_url(bad, room).is_err(), "{bad}");
        }
        assert!(phone_url("wss://r.example", "short").is_err());
        assert!(phone_url("wss://r.example", "AAAAAAAAAAAAAAAAAAAAA+").is_err());
    }

    #[test]
    fn a_wss_url_makes_a_tls_request() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let url = phone_url("wss://relay.example.com:8443", "AAAAAAAAAAAAAAAAAAAAAA").unwrap();
        let req = url.into_client_request().unwrap();
        assert_eq!(req.uri().scheme_str(), Some("wss"));
        assert_eq!(req.uri().host(), Some("relay.example.com"));
        assert_eq!(req.uri().port_u16(), Some(8443));
        assert_eq!(req.uri().path(), "/v1/phone/AAAAAAAAAAAAAAAAAAAAAA");
    }

    #[tokio::test]
    async fn a_wss_dial_fails_cleanly_against_a_non_tls_server() {
        // Proves the TLS stack (and its crypto provider) is built in: no panic, just an error.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                drop(c);
            }
        });
        use tokio_tungstenite::tungstenite::Error as WsError;
        let r = ws::dial_url(&format!("wss://localhost:{}/v1", addr.port()), &[]).await;
        let e = r.err().expect("no TLS server there");
        // Without TLS built in, tungstenite refuses the URL itself ("TLS support not compiled in").
        assert!(
            !matches!(e.downcast_ref::<WsError>(), Some(WsError::Url(_))),
            "{e:#}"
        );
    }

    #[test]
    fn endpoints_from_a_code_or_a_saved_host() {
        let e = Endpoints::new("", Some("wss://r"), Some("room"));
        assert_eq!(e.direct, None);
        assert_eq!(e.relay, Some(("wss://r".into(), "room".into())));
        let e = Endpoints::new("h:1", Some("wss://r"), None);
        assert_eq!((e.direct.as_deref(), e.relay), (Some("h:1"), None));
        assert_eq!(
            Endpoints::from("h:1".to_string()),
            Endpoints::new("h:1", None, None)
        );
    }
}
