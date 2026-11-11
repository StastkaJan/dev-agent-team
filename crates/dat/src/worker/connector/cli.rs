//! `dat worker connector relay init|token|show|rekey`, `dat worker pair` and `dat worker controllers`,
//! run on the worker (spec §5.2, §5.5, §5.6, §10.3).
use super::{ctl, files};
use crate::worker::paircode::WorkerCode;
use anyhow::{anyhow, bail, Result};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD};
use base64::Engine as _;
use dat_remote::noise::Keypair;
use dat_remote::server::store;
use std::path::Path;
use std::time::Duration;

/// A member handle never starts with this; a machine handle always does (crates/org's rules).
const MACHINE_HANDLE: &str = "machine-";

/// A token file's content: `-` is stdin (decision 1). Refuses a member token (decision 10). A bare token
/// line carries no handle, so it can't be told apart here: it is taken as a machine token, and the relay
/// admits only a machine token with the relay scope (4411 otherwise). Errors never quote the file.
pub fn read_token_arg(path: &Path) -> Result<dat_org::wire::TokenFile> {
    let name = if path == Path::new("-") { "stdin".to_string() } else { path.display().to_string() };
    let text = crate::org::cli::read_token_text(path)?;
    // read_token_file says where a JSON error is, never what.
    let tf = dat_org::token::read_token_file(&text).map_err(|e| anyhow!("{name}: {e}"))?;
    check_token(&tf).map_err(|e| anyhow!("{name}: {e}"))?;
    Ok(tf)
}

/// A well-formed, unexpired token of the org its file names, and no member's (decision 10).
fn check_token(tf: &dat_org::wire::TokenFile) -> Result<()> {
    let Some(org) = dat_org::token::org_of(&tf.token) else {
        bail!("not a dat org token (dat_org_<org>_<secret>)");
    };
    if tf.org_id.as_deref().is_some_and(|o| o != org) {
        bail!("the token file's org_id is not the token's org: ask an org admin for the machine token's file again");
    }
    if let Some(at) = tf.expires_at.filter(|at| *at <= crate::db::now()) {
        bail!("this token expired {}: an org admin mints a new machine token (`dat org token create --handle <name> --machine --out <f>`)",
              dat_org::day::rfc3339(at));
    }
    if tf.handle.as_deref().is_some_and(|h| !h.starts_with(MACHINE_HANDLE)) {
        bail!("a member token belongs on a laptop: `dat org login`; this worker needs a machine token \
               (`dat org token create --handle <name> --machine --out <f>`)");
    }
    Ok(())
}

/// Printed after storing a token whose file names no handle (a bare token line, or JSON without one).
const UNCHECKED: &str = "warning: the token file names no handle, so it can't be checked here as a machine token; \
                         the relay refuses any other token (close 4411, see `dat worker connector relay show`)";

/// `UNCHECKED`'s line for `tf`, with its leading newline; empty when the file names a handle.
fn unchecked_note(tf: &dat_org::wire::TokenFile) -> String {
    if tf.handle.is_none() { format!("\n{UNCHECKED}") } else { String::new() }
}

/// What to print once a token from `path` is stored: the file is no longer needed (not for stdin).
pub fn token_file_note(path: &Path) -> Option<String> {
    (path != Path::new("-")).then(|| format!("delete {}: the token now lives in relay.json", path.display()))
}

/// Decision 9: Ok for `wss://`, or `ws://` to a loopback host (`127.0.0.1`, `[::1]`, `localhost`).
pub fn token_url_ok(url: &str) -> Result<()> {
    dat_remote::endpoint::check_relay_url(url)?;
    if url.starts_with("wss://") {
        return Ok(());
    }
    let authority = url.strip_prefix("ws://").unwrap_or_default().split('/').next().unwrap_or_default();
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((h, rest)) => (format!("[{h}]"), rest),
            None => (String::new(), ""),
        },
        None => match authority.find(':') {
            Some(i) => (authority[..i].to_string(), &authority[i..]),
            None => (authority.to_string(), ""),
        },
    };
    let port_ok = port.is_empty() || port.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let loopback = ["127.0.0.1", "[::1]"].contains(&host.as_str()) || host.eq_ignore_ascii_case("localhost");
    if !(loopback && port_ok) {
        bail!("a relay token travels only over wss:// (or ws:// to 127.0.0.1, [::1] or localhost)");
    }
    Ok(())
}

/// The stored token's line: its id, the last UTC day it works and the instant it stops; never the token.
fn token_line(cfg: &files::RelayCfg) -> String {
    let exp = |at: i64| format!("valid through {} (expires {})", dat_org::day::last_day(at), dat_org::day::rfc3339(at));
    match (&cfg.token_id, cfg.token_expires_at) {
        (Some(id), Some(at)) => format!("token {id}, {}", exp(at)),
        (Some(id), None) => format!("token {id}, no expiry"),
        (None, Some(at)) => format!("token id unknown, {}", exp(at)),
        (None, None) => "token id and expiry unknown (the file held only the token)".into(),
    }
}

/// The stored relay as `relay init|token|show` print it: the token's line, or the relay's `--allow-room`
/// (decision 3).
fn relay_lines(cfg: &files::RelayCfg, room: &str) -> String {
    let access = if cfg.token.is_some() { token_line(cfg) } else { format!("on the relay: --allow-room {room}") };
    format!("relay {}\nroom {room}\n{access}", cfg.url)
}

/// A fresh room secret for `url`, kept private (0600). An existing relay stays unless `force`; a
/// token stays across `force` (with its id and expiry) unless `token` is a new one (decision 3).
/// A stored token needs a URL `token_url_ok` takes (decision 9).
pub fn relay_init(root: &Path, url: &str, force: bool, token: Option<&dat_org::wire::TokenFile>) -> Result<String> {
    dat_remote::endpoint::check_relay_url(url)?;
    if let Some(tf) = token {
        check_token(tf)?;
    }
    let url = url.trim_end_matches('/');
    dat_remote::server::store::ensure_dir(&files::dir(root))?;
    let shown = {
        let _l = dat_remote::server::store::lock(&files::dir(root))?;
        let old = files::relay(root)?;
        if let (Some(old), false) = (&old, force) {
            let room = old.room().unwrap_or_else(|_| "?".into());
            bail!("a relay is set already (room {room}); --force makes a new room, and every laptop then needs \
                   `dat worker add <name> --update-endpoints <code>` from `dat worker pair --endpoints`");
        }
        let kept = token.is_none() && old.as_ref().is_some_and(|o| o.token.is_some());
        let (token, token_id, token_expires_at, token_set_at) = match (token, old) {
            (Some(tf), _) => (Some(tf.token.clone()), tf.id.clone(), tf.expires_at, Some(crate::db::now())),
            (None, Some(o)) => (o.token, o.token_id, o.token_expires_at, o.token_set_at),
            (None, None) => (None, None, None, None),
        };
        if token.is_some() {
            token_url_ok(url).map_err(|e| match kept {
                true => anyhow!("{e}; relay.json keeps its token across --force: for a token-free relay, remove {} \
                                 and run `dat worker connector relay init <url>`", files::dir(root).join("relay.json").display()),
                false => e,
            })?;
        }
        let secret = URL_SAFE_NO_PAD.encode(dat_remote::noise::random32());
        let cfg = files::RelayCfg { url: url.to_string(), secret, token, token_id, token_expires_at, token_set_at };
        let room = cfg.room()?;
        files::write_relay(root, &cfg)?;
        relay_lines(&cfg, &room)
    };
    let note = token.map(unchecked_note).unwrap_or_default();
    Ok(format!("{shown}{note}\n{}", restart_connector(root)))
}

/// Replaces the token, keeps the URL, room and secret, and restarts the connector (decision 4).
pub fn relay_token(root: &Path, token: &dat_org::wire::TokenFile) -> Result<String> {
    check_token(token)?;
    let shown = {
        let _l = dat_remote::server::store::lock(&files::dir(root))?;
        let Some(mut cfg) = files::relay(root)? else {
            bail!("no relay configured: run `dat worker connector relay init <url> --token-file <f>` first");
        };
        token_url_ok(&cfg.url)?;
        let room = cfg.room()?;
        cfg.token = Some(token.token.clone());
        cfg.token_id = token.id.clone();
        cfg.token_expires_at = token.expires_at;
        cfg.token_set_at = Some(crate::db::now());
        files::write_relay(root, &cfg)?;
        relay_lines(&cfg, &room)
    };
    Ok(format!("{shown}{}\n{}", unchecked_note(token), restart_connector(root)))
}

use crate::update::layout::{Install, Layout};
use crate::update::sys::{RealSystemd, Systemd, CONNECTOR_UNIT, DAEMON_UNIT};

/// What `dat worker connector --systemd` says on a layout install, having changed nothing (decision 24).
const MANAGED_BY_SETUP: &str = "this worker's units are managed by `dat worker setup --local`";

/// The user's real systemd, for the commands that run on the worker (never built by a test).
fn real_systemd() -> RealSystemd {
    RealSystemd { home: std::env::var_os("HOME").map(Into::into).unwrap_or_default() }
}

/// `systemctl --user restart dat-worker-connector.service` when that unit serves `root` and is
/// active; else the line to print. Tests never run `systemctl` (they must not restart a developer's
/// real unit).
pub fn restart_connector(root: &Path) -> String {
    if cfg!(test) {
        return "restart the connector (`dat worker connector serve`)".to_string();
    }
    restart_connector_on(&real_systemd(), root)
}

/// `restart_connector` on `sys`. The unit file is read first: one whose ExecStart names another root (or
/// none) is left alone, and systemd isn't asked anything.
fn restart_connector_on(sys: &dyn Systemd, root: &Path) -> String {
    let by_hand = "restart the connector (`dat worker connector serve`)".to_string();
    let Ok(unit) = std::fs::read_to_string(sys.unit_dir().join(CONNECTOR_UNIT)) else {
        return by_hand;
    };
    let same = |r: &str| {
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        canon(Path::new(r)) == canon(root)
    };
    match crate::update::install::exec_root(&unit) {
        Some(r) if same(r) => {}
        _ => return format!("{by_hand}; the user unit {CONNECTOR_UNIT} serves another root, left alone"),
    }
    if !sys.is_active(CONNECTOR_UNIT) {
        return by_hand;
    }
    if sys.systemctl(&["restart", CONNECTOR_UNIT]).is_ok() {
        "restarted dat-worker-connector".into()
    } else {
        format!("`systemctl --user restart {CONNECTOR_UNIT}` failed: {by_hand}")
    }
}

/// The units' text, paths checked as `dat remote serve --systemd` checks them; without touching systemd.
pub fn units(root: &Path, dat: &Path) -> Result<Vec<(&'static str, String)>> {
    crate::update::install::units(root, dat, None)
}

/// Writes the units into `dir`, after checking every one. An existing dat-worker.service for the
/// same root is kept; for another root, and any differing or unreadable unit, it is an error
/// (spec §4.1: one worker root per Unix user).
fn write_units(dir: &Path, units: &[(&'static str, String)]) -> Result<Vec<String>> {
    crate::update::install::write_units(dir, units, crate::update::install::Differing::Keep)
}

/// Writes both user units, enables and starts them, and says whether linger is on. A running
/// daemon of another protocol is reported first, and nothing is touched.
pub async fn systemd(root: &Path, dat: &Path) -> Result<String> {
    let seen = super::probe_daemon(root).await;
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    let sys = RealSystemd { home: home.into() };
    let layout = crate::update::layout::Layout::for_process()?;
    let mut out = systemd_with(root, dat, &layout, &seen, &sys)?;
    if out == [MANAGED_BY_SETUP] {
        return Ok(MANAGED_BY_SETUP.into());
    }
    out.push(linger_line(sys.linger()).into());
    Ok(out.join("\n"))
}

/// What the owner is told about linger (spec §4.1 "Boot"), here and by `setup --local`.
pub(crate) fn linger_line(linger: Option<bool>) -> &'static str {
    match linger {
        Some(true) => "linger is on",
        Some(false) => "without linger the worker goes offline when you log out: `loginctl enable-linger $USER`",
        None => "can't tell whether linger is on: check it yourself (`loginctl enable-linger <user>`), or the worker goes offline when you log out",
    }
}

/// `systemd`'s units and `systemctl` runs, with what daemon.sock said (`seen`) and the systemd
/// given: tests pass a fake and touch no real service.
fn systemd_with(root: &Path, dat: &Path, layout: &Layout, seen: &super::DaemonSeen, sys: &dyn Systemd) -> Result<Vec<String>> {
    // Decision 24: a layout install's units carry its home and run `current`; only setup writes them.
    if matches!(Install::of_exe(dat, layout), Install::Layout { .. }) {
        return Ok(vec![MANAGED_BY_SETUP.into()]);
    }
    // `enable --now` leaves a running daemon as it is: one that can't serve connector.sock
    // would keep the connector waiting.
    if let Some(why) = super::incompatible(seen) {
        bail!("{why}; then run `dat worker connector --systemd` again");
    }
    let units = units(root, dat)?;
    let mut out = write_units(&sys.unit_dir(), &units)?;
    for args in [&["daemon-reload"][..], &["enable", "--now", DAEMON_UNIT, CONNECTOR_UNIT]] {
        sys.systemctl(args)?;
    }
    out.push(format!("{DAEMON_UNIT} and {CONNECTOR_UNIT} enabled"));
    Ok(out)
}

fn fingerprint_of(d: &store::Device) -> String {
    B64.decode(&d.pubkey).map_or_else(|_| "?".into(), |k| dat_remote::noise::fingerprint(&k))
}

/// `dat worker controllers`'s output: a row per controller, or with `json` the list without
/// keys (spec §5.5).
pub fn controllers_text(root: &Path, json: bool) -> Result<String> {
    let list = files::controllers(&files::dir(root)).list()?;
    if json {
        let v: Vec<_> = list
            .iter()
            .map(|d| serde_json::json!({"name": d.name, "fingerprint": fingerprint_of(d), "paired_at": d.paired_at, "last_seen": d.last_seen}))
            .collect();
        return Ok(serde_json::to_string(&v)?);
    }
    if list.is_empty() {
        return Ok("no controllers: pair a laptop with `dat worker pair`".into());
    }
    let rows: Vec<String> = list
        .iter()
        .map(|d| {
            let seen = d.last_seen.map_or_else(|| "never".into(), crate::remote_cli::local_time);
            format!("{}  {}  paired {}  last seen {seen}", d.name, fingerprint_of(d), crate::remote_cli::local_time(d.paired_at))
        })
        .collect();
    Ok(rows.join("\n"))
}

/// `dat worker controllers [--json]`: name, fingerprint, paired_at, last_seen.
pub fn controllers(root: &Path, json: bool) -> Result<()> {
    println!("{}", controllers_text(root, json)?);
    Ok(())
}

/// What telling the connector about a changed controllers.json came to.
async fn tell_connector(root: &Path) -> String {
    match ctl::notify_changed(root).await {
        Ok(true) => "the connector closed its connections".into(),
        Ok(false) => "the connector isn't running; it reads the file when it starts".into(),
        Err(e) => format!("the connector didn't confirm ({e:#}): {}", restart_connector(root)),
    }
}

/// Cancels each key's running ops (spec §5.5) unless `keep_ops`, appending what happened to
/// `out`. Called after `tell_connector`: the connector has cut the keys off from the daemon.
async fn cancel_ops(root: &Path, keys: &[Vec<u8>], keep_ops: bool, out: &mut Vec<String>) -> Result<()> {
    if keep_ops {
        if !keys.is_empty() {
            let whose = if keys.len() == 1 { "its" } else { "their" };
            out.push(format!("{whose} ops run on until they end or are abandoned after 24 h"));
        }
        return Ok(());
    }
    for k in keys {
        match cancel_principal(root, &crate::worker::proto::key_principal(k)).await {
            Ok(Some(n)) => out.push(format!("cancelled {n} running op(s) of {}", dat_remote::noise::fingerprint(k))),
            Ok(None) => {
                out.push("no daemon runs, so none of its ops do".into());
                break;
            }
            Err(e) => bail!("{}\ncancelling the ops of {} failed: {e:#}", out.join("\n"), dat_remote::noise::fingerprint(k)),
        }
    }
    Ok(())
}

/// `dat worker controllers rm <name> [--keep-ops]` (spec §5.5, §4.3): removes the key (and its
/// pairing's retry record) under the store lock, has a running connector close and cut off its
/// connections, then cancels its ops. Works with the connector stopped too.
pub async fn controllers_rm(root: &Path, name: &str, keep_ops: bool) -> Result<String> {
    let dir = files::dir(root);
    let (key, fp) = {
        let _l = store::lock(&dir)?;
        let recs = files::controllers(&dir);
        let Some(d) = recs.list()?.into_iter().find(|d| d.name == name) else {
            bail!("no controller {name}: `dat worker controllers` lists them");
        };
        let key = B64.decode(&d.pubkey).map_err(|_| anyhow!("controllers.json: {name}'s key is malformed"))?;
        recs.remove_key_locked(&key)?;
        files::forget_used_locked(root, Some(std::slice::from_ref(&d.pubkey)), crate::db::now())?;
        (key, fingerprint_of(&d))
    };
    let mut out = vec![format!("removed {name} ({fp})"), tell_connector(root).await];
    cancel_ops(root, &[key], keep_ops, &mut out).await?;
    Ok(out.join("\n"))
}

/// `dat worker connector rekey [--keep-ops] --yes` (spec §5.6): every controller goes as with
/// `controllers rm`, then a new worker key, which the connector serves once restarted. Without
/// `yes` it only says what it would remove (decision 11).
pub async fn rekey(root: &Path, keep_ops: bool, yes: bool) -> Result<String> {
    let dir = files::dir(root);
    if !yes {
        let names: Vec<String> = files::controllers(&dir).list()?.into_iter().map(|d| d.name).collect();
        let who = if names.is_empty() { "there are none".to_string() } else { names.join(", ") };
        let ops = if keep_ops { "" } else { " and cancels their running ops" };
        bail!("rekey makes a new worker key and removes every controller ({who}){ops}; every laptop then pairs again. Pass --yes to go ahead");
    }
    let (keys, fp) = {
        let _l = store::lock(&dir)?;
        let recs = files::controllers(&dir);
        let mut keys = vec![];
        for d in recs.list()? {
            if let Ok(k) = B64.decode(&d.pubkey) {
                recs.remove_key_locked(&k)?;
                keys.push(k);
            }
        }
        files::forget_used_locked(root, None, crate::db::now())?;
        // An open code carries the old key.
        files::remove_pending_locked(root)?;
        match std::fs::remove_file(files::key_path(root)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let k = Keypair::load_or_create(&files::key_path(root))?;
        (keys, dat_remote::noise::fingerprint(&k.public))
    };
    let mut out = vec![format!("removed {} controller(s); new worker key {fp}", keys.len()), tell_connector(root).await];
    cancel_ops(root, &keys, keep_ops, &mut out).await?;
    let root_owned = root.to_path_buf();
    out.push(tokio::task::spawn_blocking(move || restart_connector(&root_owned)).await?);
    out.push("every laptop pairs again (`dat worker pair`)".into());
    Ok(out.join("\n"))
}

/// The longest relay event `relay show` prints, in characters (the connector writes it, from a relay's
/// close reason).
const EVENT_MAX: usize = 160;

/// What to do about a relay close, by its code (spec §8).
fn close_fix(code: u64) -> Option<&'static str> {
    Some(match code {
        4411 => "an org admin mints a new machine token; then `dat worker connector relay token --token-file <f>`",
        4412 => "none needed; the relay can't reach its org service, and the connector retries every 60 s",
        4402 => "too many rooms for this token or org: stop another connector using it, or ask an org admin",
        _ => return None,
    })
}

/// URL, room, the token's id and expiry (never the token), and the last close with its fix; never the
/// secret.
pub fn relay_show(root: &Path) -> Result<String> {
    let Some(cfg) = files::relay(root)? else {
        bail!("no relay configured: run `dat worker connector relay init <url>`");
    };
    let room = cfg.room()?;
    let mut out = relay_lines(&cfg, &room);
    if let Ok(b) = std::fs::read(files::dir(root).join("connector-state.json")) {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) {
            let r = &v["relay"];
            if let Some(event) = r["event"].as_str() {
                let event = crate::worker::cli::field(event);
                let event = match event.char_indices().nth(EVENT_MAX) {
                    Some((at, _)) => format!("{}…", &event[..at]),
                    None => event,
                };
                let at = r["at"].as_i64().map_or("?".to_string(), |t| t.to_string());
                out.push_str(&format!("\nlast relay event: {event} at {at}"));
                if let Some(fix) = r["code"].as_u64().and_then(close_fix) {
                    out.push_str(&format!("\nfix: {fix}"));
                }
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
    /// The direct address in the code; else the first `connector.listen` entry a laptop can dial,
    /// or this machine's tailnet IP on a wildcard entry's port.
    pub direct: Option<String>,
    pub json: bool,
}

/// How long a pairing code lives.
const PAIR_SECS: i64 = 300;
/// How long `pair` waits past its deadline for the commit of a laptop it said yes to: the
/// commit may first cut a replaced controller off from the daemon (up to the drain limit).
const YES_GRACE: Duration = Duration::from_secs(45);

/// The worker's name in its codes and pairing replies: the hostname in `valid_id`'s alphabet
/// (`desk.lan` → `desk-lan`): anything else becomes `-`, runs collapse, the ends are trimmed,
/// at most 128 chars; `worker` when nothing is left.
pub fn code_name(host: &str) -> String {
    let mut out = String::new();
    for c in host.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' };
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    let name: String = out.trim_matches('-').chars().take(128).collect();
    let name = name.trim_end_matches('-').to_string();
    if name.is_empty() {
        "worker".into()
    } else {
        name
    }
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
        None => crate::tailscale::dialable(&files::listen(root)?),
    };
    if relay.is_none() && direct.is_none() {
        bail!("no way to reach this worker: run `dat worker connector relay init <url>`, or pass --direct <ip:port> \
               (or bring Tailscale up for a 0.0.0.0 listener, or set connector.listen in config/local/worker/profile.yaml to an address laptops can dial)");
    }
    let mut code = WorkerCode { worker_pubkey: B64.encode(&key.public), secret: None, exp: None, relay, room, direct, name: code_name(&crate::worker::hostname()) };
    if !o.endpoints_only {
        let have = files::controllers(&dir).list()?;
        if let (Some(c), false) = (have.first(), o.replace) {
            bail!("{} has a controller already ({}): `dat worker pair --replace` pairs another laptop and revokes it", code.name, c.name);
        }
        code.secret = Some(B64.encode(dat_remote::noise::random32()));
        code.exp = Some(now + PAIR_SECS);
    }
    // A code the laptop would refuse (a bad --direct) fails here.
    WorkerCode::decode(&code.encode())?;
    if let (Some(secret), Some(exp)) = (&code.secret, code.exp) {
        files::write_pending(root, &files::Pending { secret: secret.clone(), exp, replace: o.replace })?;
    }
    Ok(code)
}

/// Removes this `dat worker pair`'s code (pairing.json while it holds `secret`) when it ends,
/// however it ends; a newer one's code stays.
struct RemovePending<'a> {
    root: &'a Path,
    secret: String,
}

impl Drop for RemovePending<'_> {
    fn drop(&mut self) {
        if let Err(e) = files::remove_pending_if(self.root, &self.secret) {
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

/// The owner's answers: stdin's lines, read on a thread of its own (a read left waiting never
/// holds up the exit). The channel closes at EOF.
pub struct Answers {
    rx: tokio::sync::mpsc::Receiver<String>,
    /// stdin is a terminal: its pending input can be flushed.
    tty: bool,
}

impl Answers {
    /// Starts reading stdin: before the code is printed, so nothing typed is left unread.
    pub fn stdin() -> Answers {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        std::thread::spawn(move || {
            for l in std::io::stdin().lines() {
                let Ok(l) = l else { return };
                if tx.blocking_send(l).is_err() {
                    return;
                }
            }
        });
        Answers { rx, tty: std::io::IsTerminal::is_terminal(&std::io::stdin()) }
    }

    #[cfg(test)]
    pub fn from_channel(rx: tokio::sync::mpsc::Receiver<String>) -> Answers {
        Answers { rx, tty: false }
    }

    /// Drops everything typed so far: the lines read, and on a terminal the line being typed.
    fn discard(&mut self) {
        if self.tty {
            let _ = rustix::termios::tcflush(std::io::stdin(), rustix::termios::QueueSelector::IFlush);
        }
        while self.rx.try_recv().is_ok() {}
    }
}

/// When `pair` gives up: the code's end, or later for the commit of a laptop it said yes to,
/// while that attempt lives.
struct Deadline {
    end: tokio::time::Instant,
    /// The attempt said yes to, and when.
    yes: Option<(u64, tokio::time::Instant)>,
}

impl Deadline {
    fn until(&self) -> tokio::time::Instant {
        self.yes.map_or(self.end, |(_, t)| self.end.max(t + YES_GRACE))
    }

    fn said_yes(&mut self, attempt: u64, now: tokio::time::Instant) {
        self.yes = Some((attempt, now));
    }

    /// `attempt` was withdrawn: a yes to it commits nothing.
    fn ended(&mut self, attempt: u64) {
        if self.yes.is_some_and(|(a, _)| a == attempt) {
            self.yes = None;
        }
    }

    /// A new prompt: one attempt is asked at a time, so the one said yes to ended uncommitted.
    fn prompt(&mut self) {
        self.yes = None;
    }
}

/// The owner's y/N line for one attempt: the fingerprint first, at a place the laptop's own
/// name can't take, and the name quoted (spec §5.2 step 4: the fingerprint is the check).
pub(super) fn confirm_prompt(controller: &str, fingerprint: &str) -> String {
    format!("laptop key {fingerprint} (calls itself {controller:?}): pair it? [y/N] ")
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
    pair_with(root, o, until, Answers::stdin()).await
}

/// `pair_until` with the owner's answers from `answers`.
pub async fn pair_with(root: &Path, o: PairOpts, until: i64, mut answers: Answers) -> Result<()> {
    // Before the code is written: a stopped connector fails fast.
    let mut s = ctl::PairSession::open(root, o.replace).await?;
    let code = make_code(root, &o, crate::db::now())?;
    // Only once the code exists, and bound to it.
    let _rm = RemovePending { root, secret: code.secret.clone().unwrap_or_default() };
    let end = until.min(code.exp.unwrap_or(until));
    print_code(&o, &code);
    let end = tokio::time::Instant::now() + Duration::from_secs(end.saturating_sub(crate::db::now()).max(0) as u64);
    let mut deadline = Deadline { end, yes: None };
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    // The attempt the owner is being asked about; an answer names it.
    let mut asking: Option<u64> = None;
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline.until()) => bail!("no laptop paired before the code expired"),
            _ = &mut ctrl_c => bail!("cancelled"),
            m = s.next() => match m? {
                Some(ctl::CtlMsg::PairPending { attempt, controller, fingerprint }) => {
                    // Input typed before this prompt answers nothing.
                    answers.discard();
                    deadline.prompt();
                    asking = Some(attempt);
                    let j = serde_json::json!({"pending": {"attempt": attempt, "controller": controller, "fingerprint": fingerprint}});
                    say(&o, j, &confirm_prompt(&controller, &fingerprint));
                }
                Some(ctl::CtlMsg::PairWithdrawn { attempt }) => {
                    deadline.ended(attempt);
                    if asking == Some(attempt) {
                        asking = None;
                        let j = serde_json::json!({"withdrawn": {"attempt": attempt}});
                        say(&o, j, "\nthat laptop left before your answer; waiting for another attempt\n");
                    }
                }
                Some(ctl::CtlMsg::Paired { controller, note }) => {
                    let text = match &note {
                        Some(n) => format!("paired {controller}\n{n}\n"),
                        None => format!("paired {controller}\n"),
                    };
                    say(&o, serde_json::json!({"paired": {"controller": controller, "note": note}}), &text);
                    return Ok(());
                }
                Some(_) => {}
                None => bail!("the connector ended the pairing session (did it restart?)"),
            },
            l = answers.rx.recv(), if asking.is_some() => {
                let Some(l) = l else { bail!("stdin closed before an answer") };
                let yes = matches!(l.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                let attempt = asking.take().expect("asking");
                s.confirm(attempt, yes).await?;
                if yes {
                    deadline.said_yes(attempt, tokio::time::Instant::now());
                }
            }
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
    fn a_wildcard_listener_pairs_on_the_tailnet_ip_when_tailscale_is_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\"]\n").unwrap();
        let o = |direct: Option<&str>| PairOpts { replace: false, endpoints_only: true, direct: direct.map(Into::into), json: true };
        // No Tailscale, no relay: nothing to put in the code.
        assert!(make_code(d.path(), &o(None), 0).unwrap_err().to_string().contains("no way to reach this worker"));
        crate::tailscale::FAKE.with(|f| *f.borrow_mut() = Some("100.74.0.9".into()));
        assert_eq!(make_code(d.path(), &o(None), 0).unwrap().direct.as_deref(), Some("100.74.0.9:7790"));
        assert_eq!(make_code(d.path(), &o(Some("192.168.1.5:7790")), 0).unwrap().direct.as_deref(), Some("192.168.1.5:7790"));
    }

    #[test]
    fn write_units_checks_everything_before_writing() {
        let (d, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let u = units(d.path(), Path::new("/usr/bin/dat")).unwrap();
        assert!(write_units(d.path(), &u).unwrap().is_empty());
        assert!(write_units(d.path(), &u).unwrap().is_empty());
        let (daemon, conn) = (d.path().join("dat-worker.service"), d.path().join("dat-worker-connector.service"));
        // same root, edited: kept, with a note
        std::fs::write(&daemon, format!("{}# mine\n", u[0].1)).unwrap();
        assert_eq!(write_units(d.path(), &u).unwrap().len(), 1);
        assert!(std::fs::read_to_string(&daemon).unwrap().ends_with("# mine\n"));
        // another root: refused, naming that root
        let u2 = units(other.path(), Path::new("/usr/bin/dat")).unwrap();
        let e = write_units(d.path(), &u2).unwrap_err().to_string();
        assert!(e.contains(d.path().to_str().unwrap()) && e.contains("one worker root"), "{e}");
        // a refused connector unit leaves nothing half-written
        let fresh = tempfile::tempdir().unwrap();
        std::fs::write(fresh.path().join("dat-worker-connector.service"), "mine").unwrap();
        assert!(write_units(fresh.path(), &u).is_err());
        assert!(!fresh.path().join("dat-worker.service").exists());
        // an unreadable (not UTF-8) unit is a conflict, left as it is
        std::fs::write(&conn, [0xff, 0xfe]).unwrap();
        assert!(write_units(d.path(), &u).is_err());
        assert_eq!(std::fs::read(&conn).unwrap(), [0xff, 0xfe]);
    }

    /// `--systemd` beside a running older daemon writes nothing and runs no systemctl: it says
    /// how to restart the daemon instead (that ends its jobs, so it's the owner's call).
    #[test]
    fn systemd_beside_an_older_daemon_says_so_and_touches_nothing() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sys = crate::update::testing::FakeSystemd::new(home.path().join(".config/systemd/user"));
        let layout = Layout { home: home.path().join("dat-worker") };
        let seen = super::super::DaemonSeen::Speaks(2, None);
        let e = systemd_with(root.path(), Path::new("/usr/bin/dat"), &layout, &seen, &sys).unwrap_err().to_string();
        assert!(e.contains("an older dat worker daemon is running for this root") && e.contains("systemctl --user restart dat-worker"), "{e}");
        assert!(sys.calls.lock().unwrap().is_empty() && !home.path().join(".config").exists());
        let seen = super::super::DaemonSeen::Speaks(crate::worker::proto::VERSION, None);
        systemd_with(root.path(), Path::new("/usr/bin/dat"), &layout, &seen, &sys).unwrap();
        assert_eq!(*sys.calls.lock().unwrap(), ["systemctl daemon-reload", "systemctl enable --now dat-worker.service dat-worker-connector.service"]);
        assert!(home.path().join(".config/systemd/user/dat-worker-connector.service").exists());
    }

    /// Decision 24: on a layout install `--systemd` writes no unit and runs no systemctl, and says
    /// who manages the units; a checkout's `--systemd` still writes today's units.
    #[test]
    fn systemd_on_a_layout_install_changes_nothing() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let sys = crate::update::testing::FakeSystemd::new(home.path().join(".config/systemd/user"));
        let layout = Layout { home: home.path().join("dat-worker") };
        let v = crate::update::version::Release::parse("0.2.0").unwrap();
        std::fs::create_dir_all(layout.dat(&v).parent().unwrap()).unwrap();
        std::fs::write(layout.dat(&v), "").unwrap();
        layout.swap_current(&v).unwrap();
        let seen = super::super::DaemonSeen::Speaks(crate::worker::proto::VERSION, None);
        for dat in [layout.current_dat(), layout.dat(&v)] {
            let out = systemd_with(root.path(), &dat, &layout, &seen, &sys).unwrap();
            assert_eq!(out, [MANAGED_BY_SETUP]);
            assert_eq!(out[0], "this worker's units are managed by `dat worker setup --local`");
        }
        // Even beside an older daemon: nothing to say but that.
        let old = super::super::DaemonSeen::Speaks(2, None);
        assert_eq!(systemd_with(root.path(), &layout.current_dat(), &layout, &old, &sys).unwrap(), [MANAGED_BY_SETUP]);
        assert!(sys.calls.lock().unwrap().is_empty() && !home.path().join(".config").exists());
        // A checkout's units are today's text: no Environment= line.
        let u = units(root.path(), Path::new("/usr/bin/dat")).unwrap();
        assert!(u.iter().all(|(_, t)| !t.contains("Environment=")));
    }

    #[test]
    fn units_refuse_paths_a_unit_cannot_take() {
        let d = tempfile::tempdir().unwrap();
        assert!(units(Path::new("/home/o/my worker"), Path::new("/usr/bin/dat")).is_err());
        let u = units(d.path(), Path::new("/usr/bin/dat")).unwrap();
        assert_eq!(u.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["dat-worker.service", "dat-worker-connector.service"]);
    }

    #[test]
    fn relay_init_makes_a_room_and_show_never_prints_the_secret() {
        let d = tempfile::tempdir().unwrap();
        let out = relay_init(d.path(), "wss://relay.example/", false, None).unwrap();
        let cfg = super::super::files::relay(d.path()).unwrap().unwrap();
        assert_eq!(cfg.url, "wss://relay.example");
        let room = cfg.room().unwrap();
        assert!(out.contains(&format!("--allow-room {room}")), "{out}");
        assert!(relay_init(d.path(), "wss://relay.example", false, None).unwrap_err().to_string().contains("--force"));
        let shown = relay_show(d.path()).unwrap();
        assert!(shown.contains(&room) && !shown.contains(&cfg.secret), "{shown}");
        let again = relay_init(d.path(), "wss://relay.example", true, None).unwrap();
        assert!(!again.contains(&room), "--force makes a new room");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.path().join("data/worker/relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(again.contains("restart the connector (`dat worker connector serve`)"), "tests never run systemctl: {again}");
    }

    fn token_file(expires_at: Option<i64>) -> dat_org::wire::TokenFile {
        dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                   org_id: Some("oaaaaaaaaaaaa".into()), handle: Some("machine-desk".into()), expires_at }
    }

    #[test]
    fn init_with_a_token_keeps_it_and_prints_no_allow_room() {
        let d = tempfile::tempdir().unwrap();
        let tf = token_file(Some(1_900_000_000));
        let out = relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
        assert!(!out.contains("--allow-room") && out.contains("token tabcdefghijkl"), "{out}");
        let cfg = files::relay(d.path()).unwrap().unwrap();
        assert_eq!((cfg.token.as_deref(), cfg.token_id.as_deref(), cfg.token_expires_at), (Some(tf.token.as_str()), Some("tabcdefghijkl"), Some(1_900_000_000)));
        // --force makes a new room and keeps the token with its id and expiry.
        let room = cfg.room().unwrap();
        relay_init(d.path(), "wss://relay.example", true, None).unwrap();
        let again = files::relay(d.path()).unwrap().unwrap();
        assert_ne!(again.room().unwrap(), room);
        assert_eq!((again.token, again.token_id, again.token_expires_at), (cfg.token, cfg.token_id, cfg.token_expires_at));
        // A new token file on --force replaces the token, its id and its expiry.
        let other = dat_org::wire::TokenFile { id: None, expires_at: None, ..token_file(None) };
        relay_init(d.path(), "wss://relay.example", true, Some(&other)).unwrap();
        let third = files::relay(d.path()).unwrap().unwrap();
        assert_eq!((third.token.as_deref(), third.token_id, third.token_expires_at), (Some(other.token.as_str()), None, None));
    }

    /// The connector retries a 4411 every 15 s for 2 min after this (the relay may not have the token yet).
    #[test]
    fn storing_a_token_records_when() {
        let d = tempfile::tempdir().unwrap();
        let set_at = |d: &Path| files::relay(d).unwrap().unwrap().token_set_at;
        relay_init(d.path(), "wss://relay.example", false, None).unwrap();
        assert_eq!(set_at(d.path()), None, "no token");
        relay_init(d.path(), "wss://relay.example", true, Some(&token_file(None))).unwrap();
        let first = set_at(d.path()).expect("init --token-file records it");
        assert!((crate::db::now() - first).abs() <= 2, "{first}");
        // --force without a token file keeps the token and its time.
        let mut cfg = files::relay(d.path()).unwrap().unwrap();
        cfg.token_set_at = Some(first - 1000);
        files::write_relay(d.path(), &cfg).unwrap();
        relay_init(d.path(), "wss://relay.example", true, None).unwrap();
        assert_eq!(set_at(d.path()), Some(first - 1000));
        relay_token(d.path(), &token_file(None)).unwrap();
        let swapped = set_at(d.path()).expect("relay token records it");
        assert!((crate::db::now() - swapped).abs() <= 2, "{swapped}");
    }

    #[test]
    fn a_token_travels_only_over_wss_or_loopback() {
        let d = tempfile::tempdir().unwrap();
        let e = relay_init(d.path(), "ws://relay.example", false, Some(&token_file(None))).unwrap_err().to_string();
        assert!(e.contains("wss://"), "{e}");
        assert!(files::relay(d.path()).unwrap().is_none());
        relay_init(d.path(), "ws://127.0.0.1:9", false, Some(&token_file(None))).unwrap(); // loopback: tests, local operator
        assert!(relay_init(d.path(), "ws://relay.example", true, None).is_err(), "--force keeping a token onto ws://");
        let plain = tempfile::tempdir().unwrap();
        relay_init(plain.path(), "ws://relay.example", false, None).unwrap(); // token-free self-hosted: unchanged
        assert!(relay_token(plain.path(), &token_file(None)).is_err(), "a token onto an existing ws:// relay");
        for ok in ["wss://relay.example", "ws://localhost:7", "ws://[::1]:7/x", "ws://127.0.0.1"] {
            assert!(token_url_ok(ok).is_ok(), "{ok}");
        }
        for bad in ["ws://relay.example", "ws://127.0.0.1.evil.example", "ws://localhost.evil:7", "ws://10.0.0.1:7", "ws://user@relay.example"] {
            assert!(token_url_ok(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_member_token_file_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("alice.token");
        let tf = dat_org::wire::TokenFile { handle: Some("alice".into()), ..token_file(None) };
        std::fs::write(&p, serde_json::to_vec(&tf).unwrap()).unwrap();
        assert!(read_token_arg(&p).unwrap_err().to_string().contains("dat org login"));
        let machine = token_file(None);
        std::fs::write(&p, serde_json::to_vec(&machine).unwrap()).unwrap();
        assert_eq!(read_token_arg(&p).unwrap().token, machine.token);
    }

    #[test]
    fn a_token_file_error_never_echoes_the_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t");
        let secret = dat_org::token::new_token("oaaaaaaaaaaaa");
        // A value of the wrong type: serde would quote it in its message.
        std::fs::write(&p, format!(r#"{{"token":"{secret}","expires_at":"{secret}"}}"#)).unwrap();
        let e = format!("{:#}", read_token_arg(&p).unwrap_err());
        assert!(!e.contains(&secret) && e.contains(&p.display().to_string()), "{e}");
        assert!(format!("{:#}", read_token_arg(&d.path().join("missing")).unwrap_err()).contains("missing"));
    }

    /// The user's connector unit is restarted only when it serves this root: `relay token` for root B must
    /// not restart root A's connector (and leave B's on the old token).
    #[test]
    fn only_this_roots_connector_unit_is_restarted() {
        use crate::update::testing::FakeSystemd;
        let d = tempfile::tempdir().unwrap();
        let (mine, other) = (d.path().join("mine"), d.path().join("other"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let sys = FakeSystemd::new(d.path().join("units"));
        std::fs::create_dir_all(&sys.unit_dir).unwrap();
        sys.active.lock().unwrap().insert(CONNECTOR_UNIT.into());
        let unit = |root: &Path| crate::worker::setup::connector_unit("/usr/bin/dat", &root.display().to_string(), None);
        std::fs::write(sys.unit_dir.join(CONNECTOR_UNIT), unit(&other)).unwrap();
        let out = restart_connector_on(&sys, &mine);
        assert!(out.contains("serves another root") && out.contains("worker connector serve"), "{out}");
        assert!(sys.calls.lock().unwrap().is_empty(), "nothing restarted: {:?}", sys.calls.lock().unwrap());
        std::fs::remove_file(sys.unit_dir.join(CONNECTOR_UNIT)).unwrap();
        assert!(restart_connector_on(&sys, &mine).contains("worker connector serve"), "no unit: by hand");
        assert!(sys.calls.lock().unwrap().is_empty());
        std::fs::write(sys.unit_dir.join(CONNECTOR_UNIT), unit(&mine)).unwrap();
        assert_eq!(restart_connector_on(&sys, &mine), "restarted dat-worker-connector");
        assert_eq!(*sys.calls.lock().unwrap(), [format!("systemctl restart {CONNECTOR_UNIT}")]);
    }

    #[test]
    fn relay_token_keeps_the_room_and_secret() {
        let d = tempfile::tempdir().unwrap();
        assert!(relay_token(d.path(), &token_file(None)).unwrap_err().to_string().contains("relay init"));
        relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
        let before = files::relay(d.path()).unwrap().unwrap();
        let new = dat_org::wire::TokenFile { id: Some("tnewnewnewnew".into()), ..token_file(Some(2_000_000_000)) };
        let out = relay_token(d.path(), &new).unwrap();
        assert!(out.contains("restart the connector"), "{out}");
        assert!(!out.contains(&new.token), "{out}");
        let after = files::relay(d.path()).unwrap().unwrap();
        assert_eq!((after.secret, after.url), (before.secret, before.url));
        assert_eq!((after.token, after.token_id.as_deref()), (Some(new.token.clone()), Some("tnewnewnewnew")));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(files::dir(d.path()).join("relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn show_names_the_token_and_the_last_close_with_its_fix_but_never_secrets() {
        let d = tempfile::tempdir().unwrap();
        let tf = token_file(Some(1_900_000_000));
        relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
        std::fs::write(files::dir(d.path()).join("connector-state.json"),
            r#"{"relay":{"event":"closed 4411 token invalid, expired or revoked","code":4411,"at":5}}"#).unwrap();
        let out = relay_show(d.path()).unwrap();
        assert!(out.contains("token tabcdefghijkl, valid through 2030-03-17 (expires 2030-03-17T17:46:40Z)"), "{out}");
        let midnight = dat_org::day::day_start("2030-03-18").unwrap();
        let cfg = files::RelayCfg { url: "wss://r".into(), secret: "s".into(), token: Some("x".into()), token_id: Some("t1".into()), token_expires_at: Some(midnight), token_set_at: None };
        assert_eq!(token_line(&cfg), "token t1, valid through 2030-03-17 (expires 2030-03-18T00:00:00Z)");
        assert!(out.contains("closed 4411") && out.contains("relay token --token-file"), "{out}");
        assert!(!out.contains("--allow-room"), "{out}");
        let cfg = files::relay(d.path()).unwrap().unwrap();
        assert!(!out.contains(&tf.token) && !out.contains(&cfg.secret));
        // A hostile event text is one line without control characters.
        std::fs::write(files::dir(d.path()).join("connector-state.json"),
            "{\"relay\":{\"event\":\"closed 4412 x\\u001b[2J\\nfix: lies\",\"code\":4412,\"at\":5}}").unwrap();
        let out = relay_show(d.path()).unwrap();
        assert!(!out.contains('\u{1b}') && out.lines().filter(|l| l.starts_with("fix:")).count() == 1, "{out}");
        assert!(out.contains("retries every 60 s"), "{out}");
    }

    #[test]
    fn a_bare_token_file_has_unknown_id_and_expiry() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t");
        std::fs::write(&p, format!("{}\n", dat_org::token::new_token("oaaaaaaaaaaaa"))).unwrap();
        let tf = read_token_arg(&p).unwrap();
        let out = relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
        assert!(out.contains("can't be checked here") && out.contains("4411"), "a bare line is taken with a warning: {out}");
        assert!(relay_show(d.path()).unwrap().contains("token id and expiry unknown"));
        // A JSON file without a handle: the same warning, from relay token too.
        let out = relay_token(d.path(), &dat_org::wire::TokenFile { handle: None, ..token_file(None) }).unwrap();
        assert!(out.contains("can't be checked here"), "{out}");
        // A machine token's file names its handle: no warning.
        assert!(!relay_token(d.path(), &token_file(None)).unwrap().contains("can't be checked here"));
        std::fs::write(&p, "not a token").unwrap();
        assert!(read_token_arg(&p).is_err());
    }

    #[test]
    fn an_expired_or_foreign_token_file_is_refused_before_storing() {
        let d = tempfile::tempdir().unwrap();
        let past = dat_org::wire::TokenFile { expires_at: Some(crate::db::now() - 1), ..token_file(None) };
        let e = relay_init(d.path(), "wss://relay.example", false, Some(&past)).unwrap_err().to_string();
        assert!(e.contains("expired"), "{e}");
        assert!(files::relay(d.path()).unwrap().is_none());
        let foreign = dat_org::wire::TokenFile { org_id: Some("obbbbbbbbbbbb".into()), ..token_file(None) };
        let e = relay_init(d.path(), "wss://relay.example", false, Some(&foreign)).unwrap_err().to_string();
        assert!(e.contains("org"), "{e}");
        assert!(files::relay(d.path()).unwrap().is_none());
        relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
        let before = files::relay(d.path()).unwrap().unwrap();
        assert!(relay_token(d.path(), &past).is_err() && relay_token(d.path(), &foreign).is_err());
        assert_eq!(files::relay(d.path()).unwrap().unwrap().token, before.token, "nothing stored");
        let p = d.path().join("past.json");
        std::fs::write(&p, serde_json::to_vec(&past).unwrap()).unwrap();
        assert!(read_token_arg(&p).is_err());
    }

    #[test]
    fn force_onto_ws_with_a_token_says_how_to_drop_it() {
        let d = tempfile::tempdir().unwrap();
        relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
        let e = relay_init(d.path(), "ws://relay.example", true, None).unwrap_err().to_string();
        let path = files::dir(d.path()).join("relay.json");
        assert!(e.contains(&format!("remove {}", path.display())) && e.contains("relay init"), "{e}");
        // As it says: without relay.json, a token-free relay on ws:// is R1's.
        std::fs::remove_file(&path).unwrap();
        relay_init(d.path(), "ws://relay.example", false, None).unwrap();
    }

    #[test]
    fn delete_the_token_file_but_not_stdin() {
        assert_eq!(token_file_note(Path::new("-")), None);
        assert_eq!(token_file_note(Path::new("/tmp/m.json")).as_deref(), Some("delete /tmp/m.json: the token now lives in relay.json"));
    }

    /// An old `dat worker pair`, paused before its cleanup while the next one wrote its code,
    /// leaves that code alone.
    #[test]
    fn an_old_pairs_cleanup_leaves_a_newer_code_alone() {
        let d = tempfile::tempdir().unwrap();
        let p = |secret: &str| files::Pending { secret: secret.into(), exp: i64::MAX, replace: false };
        files::write_pending(d.path(), &p("old")).unwrap();
        let old = RemovePending { root: d.path(), secret: "old".into() };
        files::write_pending(d.path(), &p("new")).unwrap();
        drop(old);
        assert_eq!(files::pending(d.path(), 0).map(|p| p.secret).as_deref(), Some("new"));
        drop(RemovePending { root: d.path(), secret: "new".into() });
        assert!(files::pending(d.path(), 0).is_none(), "its own code goes with it");
    }

    /// A yes waits past the code's end for its commit, but not once its attempt was withdrawn.
    #[test]
    fn only_a_live_yes_extends_the_wait() {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut d = Deadline { end, yes: None };
        assert_eq!(d.until(), end);
        let t = end - Duration::from_secs(1);
        d.said_yes(1, t);
        assert_eq!(d.until(), t + YES_GRACE);
        d.ended(2);
        assert_eq!(d.until(), t + YES_GRACE, "another attempt's end changes nothing");
        d.ended(1);
        assert_eq!(d.until(), end, "a yes to a withdrawn attempt doesn't extend the wait");
        d.said_yes(3, t);
        d.prompt();
        assert_eq!(d.until(), end, "a new prompt means the yes'd attempt ended");
    }
}
