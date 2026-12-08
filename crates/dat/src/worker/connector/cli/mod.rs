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
mod tests;
