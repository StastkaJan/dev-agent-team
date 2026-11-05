//! `dat worker connector relay init|show|rekey`, `dat worker pair` and `dat worker controllers`,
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
    Ok(format!("relay {url}\nroom {room}\non the relay: --allow-room {room}\n{}", restart_connector(&real_systemd())))
}

use crate::update::layout::{Install, Layout};
use crate::update::sys::{RealSystemd, Systemd, CONNECTOR_UNIT, DAEMON_UNIT};

/// What `dat worker connector --systemd` says on a layout install, having changed nothing (decision 24).
const MANAGED_BY_SETUP: &str = "this worker's units are managed by `dat worker setup --local`";

/// The user's real systemd, for the commands that run on the worker (never built by a test).
fn real_systemd() -> RealSystemd {
    RealSystemd { home: std::env::var_os("HOME").map(Into::into).unwrap_or_default() }
}

/// `systemctl --user restart dat-worker-connector.service` when that unit is active; else the
/// line to print. Tests never run `systemctl` (they must not restart a developer's real unit).
pub fn restart_connector(sys: &dyn Systemd) -> String {
    let by_hand = "restart the connector (`dat worker connector serve`)".to_string();
    if cfg!(test) || !sys.is_active(CONNECTOR_UNIT) {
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
        Err(e) => format!("the connector didn't confirm ({e:#}): {}", restart_connector(&real_systemd())),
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
    out.push(tokio::task::spawn_blocking(|| restart_connector(&real_systemd())).await?);
    out.push("every laptop pairs again (`dat worker pair`)".into());
    Ok(out.join("\n"))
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
        assert!(again.contains("restart the connector (`dat worker connector serve`)"), "tests never run systemctl: {again}");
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
