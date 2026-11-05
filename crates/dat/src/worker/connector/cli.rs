//! `dat worker connector relay init|show`, run on the worker (spec §10.3).
use super::files;
use anyhow::{bail, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use std::path::Path;

/// A fresh room secret for `url`, kept private (0600). An existing relay stays unless `force`; a
/// token stays across `force`.
pub fn relay_init(root: &Path, url: &str, force: bool) -> Result<String> {
    dat_remote::endpoint::check_relay_url(url)?;
    let url = url.trim_end_matches('/');
    dat_remote::server::store::ensure_dir(&files::dir(root))?;
    let _l = dat_remote::server::store::lock(&files::dir(root))?;
    let old = files::relay(root)?;
    if let (Some(old), false) = (&old, force) {
        let room = old.room().unwrap_or_else(|_| "?".into());
        bail!("a relay is set already (room {room}); --force makes a new room, and every laptop then needs \
               `dat worker add <name> --update-endpoints <code>` from `dat worker pair --endpoints`");
    }
    let secret = URL_SAFE_NO_PAD.encode(dat_remote::noise::random32());
    let cfg = files::RelayCfg { url: url.to_string(), secret, token: old.and_then(|o| o.token) };
    let room = cfg.room()?;
    files::write_relay(root, &cfg)?;
    Ok(format!(
        "relay {url}\nroom {room}\non the relay: --allow-room {room}\nrestart the connector (`systemctl --user restart dat-worker-connector`)"
    ))
}

/// The URL, the room and the last relay event; never the secret or the token.
pub fn relay_show(root: &Path) -> Result<String> {
    let Some(cfg) = files::relay(root)? else {
        bail!("no relay configured: run `dat worker connector relay init <url>`");
    };
    let room = cfg.room()?;
    let mut out = format!("relay {}\nroom {room}\non the relay: --allow-room {room}", cfg.url);
    if let Ok(b) = std::fs::read(files::dir(root).join("connector-state.json")) {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) {
            let r = &v["relay"];
            if let Some(event) = r["event"].as_str() {
                let at = r["at"].as_i64().map_or("?".to_string(), |t| t.to_string());
                out.push_str(&format!("\nlast relay event: {event} at {at}"));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_init_makes_a_room_and_show_never_prints_the_secret() {
        let d = tempfile::tempdir().unwrap();
        let out = relay_init(d.path(), "wss://relay.example/", false).unwrap();
        let cfg = super::super::files::relay(d.path()).unwrap().unwrap();
        assert_eq!(cfg.url, "wss://relay.example");
        let room = cfg.room().unwrap();
        assert!(out.contains(&format!("--allow-room {room}")), "{out}");
        assert!(relay_init(d.path(), "wss://relay.example", false).unwrap_err().to_string().contains("--force"));
        let shown = relay_show(d.path()).unwrap();
        assert!(shown.contains(&room) && !shown.contains(&cfg.secret), "{shown}");
        let again = relay_init(d.path(), "wss://relay.example", true).unwrap();
        assert!(!again.contains(&room), "--force makes a new room");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.path().join("data/worker/relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
