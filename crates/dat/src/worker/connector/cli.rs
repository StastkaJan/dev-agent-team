//! `dat worker connector relay init|show` and `dat worker pair`, run on the worker (spec §5.2, §10.3).
use super::{ctl, files};
use crate::worker::paircode::WorkerCode;
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD};
use base64::Engine as _;
use dat_remote::noise::Keypair;
use dat_remote::server::store;
use std::path::Path;
use std::time::Duration;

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

/// `dat worker pair`'s options (decisions 10, 14).
pub struct PairOpts {
    pub replace: bool,
    /// Only the worker's endpoints (spec §5.4): no secret, nothing changes on the worker.
    pub endpoints_only: bool,
    /// The direct address in the code; else the first `connector.listen` entry a laptop can dial.
    pub direct: Option<String>,
    pub json: bool,
}

/// How long a pairing code lives.
const PAIR_SECS: i64 = 300;

/// A wildcard host (or no host) is no address a laptop can dial.
fn wildcard(a: &str) -> bool {
    let host = a.rsplit_once(':').map_or(a, |(h, _)| h);
    matches!(host.trim_matches(|c| c == '[' || c == ']'), "" | "0.0.0.0" | "::")
}

/// The code `dat worker pair` prints, its pending pairing written when it's a pairing code.
pub fn make_code(root: &Path, o: &PairOpts, now: i64) -> Result<WorkerCode> {
    let dir = files::dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&files::key_path(root))?;
    let (relay, room) = match files::relay(root)? {
        Some(c) => (Some(c.url.clone()), Some(c.room()?)),
        None => (None, None),
    };
    let direct = match &o.direct {
        Some(d) => Some(d.clone()),
        None => files::listen(root)?.into_iter().find(|a| !wildcard(a)),
    };
    if relay.is_none() && direct.is_none() {
        bail!("no way to reach this worker: run `dat worker connector relay init <url>`, or pass --direct <ip:port> \
               (or set connector.listen in config/local/worker/profile.yaml to an address laptops can dial)");
    }
    let mut code = WorkerCode { worker_pubkey: B64.encode(&key.public), secret: None, exp: None, relay, room, direct, name: crate::worker::hostname() };
    if !o.endpoints_only {
        let have = files::controllers(&dir).list()?;
        if let (Some(c), false) = (have.first(), o.replace) {
            bail!("{} has a controller already ({}): `dat worker pair --replace` pairs another laptop and revokes it", code.name, c.name);
        }
        code.secret = Some(B64.encode(dat_remote::noise::random32()));
        code.exp = Some(now + PAIR_SECS);
    }
    // A code the laptop would refuse (a hostname it can't take, a bad --direct) fails here.
    WorkerCode::decode(&code.encode())?;
    if let (Some(secret), Some(exp)) = (&code.secret, code.exp) {
        files::write_pending(root, &files::Pending { secret: secret.clone(), exp, replace: o.replace })?;
    }
    Ok(code)
}

/// Removes pairing.json when `dat worker pair` ends, however it ends.
struct RemovePending<'a>(&'a Path);

impl Drop for RemovePending<'_> {
    fn drop(&mut self) {
        if let Err(e) = files::remove_pending(self.0) {
            eprintln!("pairing.json: {e:#}");
        }
    }
}

/// One line of output: JSON with `--json`, else the text.
fn say(o: &PairOpts, json: serde_json::Value, text: &str) {
    use std::io::Write;
    if o.json {
        println!("{json}");
    } else {
        print!("{text}");
    }
    let _ = std::io::stdout().flush();
}

fn print_code(o: &PairOpts, code: &WorkerCode) {
    let text = code.encode();
    let mut j = crate::remote_cli::pair_json(&text, code.exp.unwrap_or(0));
    if code.exp.is_none() {
        if let Some(m) = j.as_object_mut() {
            m.remove("exp");
        }
    }
    let what = if code.is_pairing() {
        "on the laptop: `dat worker add <name> --pair <code>` (valid 5 minutes)"
    } else {
        "on the laptop: `dat worker add <name> --update-endpoints <code>`"
    };
    say(o, j, &format!("{}\n{text}\n{what}\n", crate::remote_cli::qr_text(&text)));
}

/// One line from stdin, on a thread of its own: a read left waiting never holds up the exit.
async fn stdin_line() -> Result<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut l = String::new();
        let _ = tx.send(std::io::stdin().read_line(&mut l).map(|_| l));
    });
    Ok(rx.await.map_err(|_| anyhow!("stdin closed"))??)
}

/// `dat worker pair`: the code, then the owner's y/N for each attempt; deletes pairing.json on every exit.
pub async fn pair(root: &Path, o: PairOpts) -> Result<()> {
    pair_until(root, o, crate::db::now() + PAIR_SECS).await
}

/// `pair`'s loop, ending at `until` (unix seconds) at the latest.
pub async fn pair_until(root: &Path, o: PairOpts, until: i64) -> Result<()> {
    if o.endpoints_only {
        print_code(&o, &make_code(root, &o, crate::db::now())?);
        return Ok(());
    }
    // Before the code is written: a stopped connector fails fast.
    let mut s = ctl::PairSession::open(root, o.replace).await?;
    let _rm = RemovePending(root);
    let code = make_code(root, &o, crate::db::now())?;
    let end = until.min(code.exp.unwrap_or(until));
    print_code(&o, &code);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(end.saturating_sub(crate::db::now()).max(0) as u64);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let expired = || anyhow!("no laptop paired before the code expired");
    loop {
        let m = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return Err(expired()),
            _ = &mut ctrl_c => bail!("cancelled"),
            m = s.next() => m?,
        };
        match m {
            Some(ctl::CtlMsg::PairPending { controller, fingerprint }) => {
                let j = serde_json::json!({"pending": {"controller": controller, "fingerprint": fingerprint}});
                say(&o, j, &format!("pair {controller}, laptop key {fingerprint}? [y/N] "));
                let line = tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => return Err(expired()),
                    _ = &mut ctrl_c => bail!("cancelled"),
                    l = stdin_line() => l?,
                };
                let yes = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                s.confirm(yes).await?;
            }
            Some(ctl::CtlMsg::Paired { controller }) => {
                say(&o, serde_json::json!({"paired": {"controller": controller}}), &format!("paired {controller}\n"));
                return Ok(());
            }
            Some(_) => {}
            None => bail!("the connector ended the pairing session (did it restart?)"),
        }
    }
}

/// `admin cancel_principal` on a fresh connector.sock session: how many ops, or None when no daemon runs.
pub async fn cancel_principal(root: &Path, principal: &str) -> Result<Option<u64>> {
    use crate::worker::proto::{self, Line, Msg};
    let Ok(sock) = tokio::net::UnixStream::connect(crate::worker::daemon::connector_socket_path(root)).await else { return Ok(None) };
    let (r, mut w) = sock.into_split();
    proto::write_msg(&mut w, &Msg::Admin(serde_json::json!({"cancel_principal": principal}))).await?;
    let mut r = tokio::io::BufReader::new(r);
    let line = tokio::time::timeout(Duration::from_secs(10), proto::read_line_capped(&mut r, proto::LINE_MAX))
        .await
        .map_err(|_| anyhow!("the daemon didn't answer cancel_principal in 10 s"))??;
    let Line::Text(l) = line else { bail!("the daemon closed connector.sock without answering cancel_principal") };
    match proto::decode(&l)? {
        Msg::Ok(v) => Ok(Some(v["cancelled"].as_u64().unwrap_or(0))),
        Msg::Error(e) => bail!("cancel_principal: {e}"),
        _ => bail!("cancel_principal: an unexpected answer"),
    }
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
