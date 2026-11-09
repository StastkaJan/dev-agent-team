//! The phone's link to its paired hosts: the pairing, the saved hosts (one of them active), and
//! a `Remote` that keeps the connection to the active one. Compiled on every target (the desktop
//! tests it); only the Android app uses it. No lock here is held across an await.

use crate::terms::TermConn;
use anyhow::Context;
use dat_remote::client::{self, TermStream};
use dat_remote::endpoint::Endpoints;
use dat_remote::noise::Keypair;
use dat_remote::pair::PairCode;
use dat_remote::remote::{Remote, Status};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Weak,
};
use tokio::sync::{broadcast, watch};

const NOT_PAIRED: &str = "not paired";
const HOSTS_FILE: &str = "hosts.json";
/// The single host of older apps; moved into `hosts.json` on open.
const LEGACY_FILE: &str = "host.json";
const KEY_FILE: &str = "phone.key";
const UNREADABLE: &str = "the saved host was unreadable; pair again";

/// A host this phone is paired with: an entry of `hosts.json` (or the whole of a legacy `host.json`).
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct PairedHost {
    /// Empty when the host is reached through the relay only.
    #[serde(default)]
    pub addr: String,
    /// base64, 32 bytes; also the host's id on the phone.
    pub host_pubkey: String,
    pub host_name: String,
    pub device_name: String,
    /// The relay's URL and the host's room on it (hosts paired before the relay have neither).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
}

impl PairedHost {
    fn endpoints(&self) -> Endpoints {
        Endpoints::new(&self.addr, self.relay.as_deref(), self.room.as_deref())
    }
}

/// What `hosts.json` holds: the paired hosts in pairing order, and the id of the one in use.
#[derive(Clone, Serialize, Deserialize, Default, PartialEq, Debug)]
struct Hosts {
    #[serde(default)]
    active: Option<String>,
    hosts: Vec<PairedHost>,
}

impl Hosts {
    fn active(&self) -> Option<&PairedHost> {
        let id = self.active.as_deref()?;
        self.hosts.iter().find(|h| h.host_pubkey == id)
    }

    fn listed(&self) -> Vec<SavedHost> {
        let hosts = self.hosts.iter();
        hosts
            .map(|h| SavedHost {
                id: h.host_pubkey.clone(),
                host_name: h.host_name.clone(),
                device_name: h.device_name.clone(),
                active: self.active.as_deref() == Some(h.host_pubkey.as_str()),
            })
            .collect()
    }
}

/// A saved host as the UI lists it (the `remote-hosts` event).
#[derive(Clone, Serialize, PartialEq, Debug)]
pub struct SavedHost {
    /// The host's base64 public key.
    pub id: String,
    pub host_name: String,
    pub device_name: String,
    pub active: bool,
}

/// What the UI shows as the connection state (the `remote-status` event).
#[derive(Clone, Serialize, PartialEq, Debug)]
pub struct PhoneStatus {
    pub state: &'static str,
    pub detail: Option<String>,
    pub host_name: Option<String>,
    /// The active host's id; None when unpaired.
    pub host_id: Option<String>,
    /// "direct" or "relay" while connected.
    pub via: Option<&'static str>,
    /// Goes up with every status sent, so the UI can tell a stale answer from a newer event.
    pub seq: u64,
}

impl PhoneStatus {
    fn unpaired() -> PhoneStatus {
        PhoneStatus { state: "unpaired", detail: None, host_name: None, host_id: None, via: None, seq: 0 }
    }

    fn of(s: &Status, host: &PairedHost) -> PhoneStatus {
        let (state, detail) = match s {
            Status::Connecting => ("connecting", None),
            Status::Connected(_) => ("connected", None),
            Status::Reconnecting { attempt, why: None } => ("reconnecting", Some(format!("attempt {attempt}"))),
            Status::Reconnecting { attempt, why: Some(w) } => ("reconnecting", Some(format!("attempt {attempt}: {w}"))),
            Status::Refused(r) => ("refused", Some(r.clone())),
            Status::Incompatible(m) => ("incompatible", Some(m.clone())),
        };
        let via = match s {
            Status::Connected(v) => Some(v.as_str()),
            _ => None,
        };
        PhoneStatus {
            state,
            detail,
            host_name: Some(host.host_name.clone()),
            host_id: Some(host.host_pubkey.clone()),
            via,
            seq: 0,
        }
    }
}

pub struct PhoneCore {
    dir: PathBuf,
    key: Keypair,
    remote: Mutex<Option<Arc<Remote>>>,
    hosts: Mutex<Hosts>,
    /// The saved hosts as the UI lists them, sent on every change of the list or the active one.
    listed: watch::Sender<Vec<SavedHost>>,
    status: watch::Sender<PhoneStatus>,
    /// Tagged with the generation of the Remote they came from.
    events: broadcast::Sender<(u64, String, Value)>,
    /// Serializes `pair`, `select` and `forget`, so a forget during a pair undoes it.
    pairing: tokio::sync::Mutex<()>,
    /// Bumped (under the `remote` lock) whenever the Remote is replaced or dropped, so the
    /// forwarders of an old Remote can't touch the status or the events any more.
    generation: Arc<AtomicU64>,
}

impl PhoneCore {
    /// Loads the key (created on first use) and `hosts.json` (or a legacy `host.json`, moved
    /// into it); connects to the active host if there is one. An unreadable key is set aside
    /// with the hosts paired to it, and the phone starts unpaired under a new key; an unreadable
    /// host list is set aside too. An active host that can't be connected to stops being the
    /// active one, the others stay. Saving here never fails the open. Needs a tokio runtime
    /// when paired.
    pub fn open(dir: &Path) -> anyhow::Result<Arc<PhoneCore>> {
        std::fs::create_dir_all(dir)?;
        let key_path = dir.join(KEY_FILE);
        let (key, bad_key) = match Keypair::load_or_create(&key_path) {
            Ok(k) => (k, false),
            Err(_) if key_path.exists() => {
                // Kept for diagnosis, like an unreadable hosts.json.
                std::fs::rename(&key_path, dir.join("phone.key.bad"))?;
                set_aside(dir, HOSTS_FILE)?;
                set_aside(dir, LEGACY_FILE)?;
                (Keypair::load_or_create(&key_path)?, true)
            }
            Err(e) => return Err(e),
        };
        // The file the hosts came from, set aside if they turn out unreadable.
        let mut from = HOSTS_FILE;
        let mut unreadable = false;
        let mut hosts = match std::fs::read(dir.join(HOSTS_FILE)) {
            Ok(b) => serde_json::from_slice::<Hosts>(&b).unwrap_or_else(|_| {
                unreadable = true;
                Hosts::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::read(dir.join(LEGACY_FILE)) {
                Ok(b) => {
                    from = LEGACY_FILE;
                    match serde_json::from_slice::<PairedHost>(&b) {
                        Ok(h) => Hosts { active: Some(h.host_pubkey.clone()), hosts: vec![h] },
                        Err(_) => {
                            unreadable = true;
                            Hosts::default()
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Hosts::default(),
                Err(e) => return Err(e.into()),
            },
            Err(e) => return Err(e.into()),
        };
        if hosts.active().is_none() {
            hosts.active = None;
        }
        let core = Arc::new(PhoneCore {
            dir: dir.into(),
            key,
            remote: Mutex::new(None),
            listed: watch::channel(hosts.listed()).0,
            hosts: Mutex::new(hosts.clone()),
            status: watch::channel(PhoneStatus::unpaired()).0,
            events: broadcast::channel(64).0,
            pairing: tokio::sync::Mutex::new(()),
            generation: Arc::new(AtomicU64::new(0)),
        });
        let mut dropped = false;
        if let Some(h) = hosts.active().cloned() {
            if core.connect(&h).is_err() {
                dropped = true;
                hosts.active = None;
                core.set_hosts(hosts.clone());
            }
        }
        if bad_key {
            core.set_status(PhoneStatus {
                detail: Some("this phone's key was unreadable; pair again".into()),
                ..PhoneStatus::unpaired()
            });
        } else if unreadable {
            // Kept for diagnosis; the app starts unpaired instead of failing.
            let _ = set_aside(dir, from);
            core.set_status(PhoneStatus { detail: Some(UNREADABLE.into()), ..PhoneStatus::unpaired() });
        } else {
            if dropped {
                core.set_status(PhoneStatus { detail: Some(UNREADABLE.into()), ..PhoneStatus::unpaired() });
            }
            if from == LEGACY_FILE || dropped {
                // On failure the old file stays, and the next launch tries again.
                match core.save(&hosts) {
                    Ok(()) if from == LEGACY_FILE => {
                        if let Err(e) = std::fs::remove_file(dir.join(LEGACY_FILE)) {
                            eprintln!("phone: can't remove {LEGACY_FILE}: {e}");
                        }
                    }
                    Ok(()) => {}
                    Err(e) => eprintln!("phone: can't save {HOSTS_FILE}: {e}"),
                }
            }
        }
        Ok(core)
    }

    /// Starts a Remote for `h`, replacing (and stopping) any other.
    fn connect(self: &Arc<Self>, h: &PairedHost) -> anyhow::Result<()> {
        use base64::Engine;
        let host_key = base64::engine::general_purpose::STANDARD.decode(&h.host_pubkey).context("host key")?;
        anyhow::ensure!(host_key.len() == 32, "host key is {} bytes, not 32", host_key.len());
        let eps = h.endpoints();
        anyhow::ensure!(eps.direct.is_some() || eps.relay.is_some(), "the saved host has no address");
        let remote = Arc::new(Remote::start(eps, self.key.clone(), host_key));
        let (st, ev) = (remote.status(), remote.events());
        let generation = {
            let mut slot = self.remote.lock().unwrap();
            let g = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(old) = slot.replace(remote) {
                old.stop();
            }
            self.set_status(PhoneStatus::of(&Status::Connecting, h));
            g
        };
        tokio::spawn(forward_status(Arc::downgrade(self), generation, h.clone(), st));
        tokio::spawn(forward_events(Arc::downgrade(self), generation, ev));
        Ok(())
    }

    /// Stops the connection, if any, and shows the phone unpaired.
    fn disconnect(&self, detail: Option<String>) {
        let mut slot = self.remote.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(old) = slot.take() {
            old.stop();
        }
        self.set_status(PhoneStatus { detail, ..PhoneStatus::unpaired() });
    }

    /// Sends `s` as the status, numbered after the one before.
    fn set_status(&self, mut s: PhoneStatus) {
        self.status.send_modify(|cur| {
            s.seq = cur.seq + 1;
            *cur = s;
        });
    }

    fn save(&self, hosts: &Hosts) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(hosts)?;
        write_private(&self.dir.join(HOSTS_FILE), &json)
    }

    fn set_hosts(&self, hosts: Hosts) {
        self.listed.send_replace(hosts.listed());
        *self.hosts.lock().unwrap() = hosts;
    }

    /// Saves `next` and connects to its active host. If that host can't be connected to, the
    /// old list comes back (the old link was left running). The caller holds `pairing`.
    fn switch(self: &Arc<Self>, next: Hosts) -> Result<PhoneStatus, String> {
        let h = next.active().cloned().ok_or("no active host")?;
        let prev = self.hosts.lock().unwrap().clone();
        self.save(&next).map_err(|e| format!("can't save the host: {e}"))?;
        self.set_hosts(next);
        if let Err(e) = self.connect(&h) {
            let _ = self.save(&prev);
            self.set_hosts(prev);
            return Err(format!("{e:#}"));
        }
        Ok(self.status.borrow().clone())
    }

    /// Pairs with the host in `code`, adds it to the saved hosts (replacing an older pairing
    /// with the same host) and makes it the active one. The error is fit for the UI.
    pub async fn pair(self: &Arc<Self>, code: &str, name: &str) -> Result<PhoneStatus, String> {
        let code = PairCode::decode(code)?;
        // The host decides whether a code is still good; the phone's clock may be off.
        let _one_at_a_time = self.pairing.lock().await;
        let r = client::pair(&code, &self.key, name).await.map_err(|e| {
            let text = format!("{e:#}");
            if text.contains("refused the pairing") || text.contains("closing handshake") {
                "this pairing code has expired or was already used".to_string()
            } else {
                text
            }
        })?;
        let h = PairedHost {
            addr: code.addr.clone(),
            host_pubkey: code.host_pubkey.clone(),
            host_name: r.host_name,
            device_name: r.device_name,
            relay: code.relay.clone(),
            room: code.room.clone(),
        };
        let mut next = self.hosts.lock().unwrap().clone();
        next.active = Some(h.host_pubkey.clone());
        match next.hosts.iter_mut().find(|x| x.host_pubkey == h.host_pubkey) {
            Some(x) => *x = h,
            None => next.hosts.push(h),
        }
        self.switch(next)
    }

    /// Makes the saved host `id` the active one and connects to it.
    pub async fn select(self: &Arc<Self>, id: &str) -> Result<PhoneStatus, String> {
        let _one_at_a_time = self.pairing.lock().await;
        let mut next = self.hosts.lock().unwrap().clone();
        if !next.hosts.iter().any(|h| h.host_pubkey == id) {
            return Err("unknown host".into());
        }
        // Already the one connected to (not just marked active, as after a failed connect).
        if next.active.as_deref() == Some(id) && self.status.borrow().host_id.as_deref() == Some(id) {
            return Ok(self.status.borrow().clone());
        }
        next.active = Some(id.into());
        self.switch(next)
    }

    /// Removes the saved host `id` (the phone key stays). If it was the active one, connects to
    /// the first host left (none is active if that fails), or goes unpaired. Waits for a pair
    /// in flight, then can undo it. An unknown id is not an error.
    pub async fn forget(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let _one_at_a_time = self.pairing.lock().await;
        let mut next = self.hosts.lock().unwrap().clone();
        let Some(i) = next.hosts.iter().position(|h| h.host_pubkey == id) else {
            return Ok(());
        };
        next.hosts.remove(i);
        let was_active = next.active.as_deref() == Some(id);
        if was_active {
            next.active = next.hosts.first().map(|h| h.host_pubkey.clone());
        }
        self.save(&next).map_err(|e| format!("can't forget the host: {e}"))?;
        let fallback = next.active().cloned();
        self.set_hosts(next.clone());
        if was_active {
            match fallback {
                Some(h) => {
                    if self.connect(&h).is_err() {
                        self.disconnect(Some(UNREADABLE.into()));
                        next.active = None;
                        // The host is forgotten either way; a failed save only leaves it active on disk.
                        let _ = self.save(&next);
                        self.set_hosts(next);
                    }
                }
                None => self.disconnect(None),
            }
        }
        Ok(())
    }

    /// The saved hosts, in pairing order.
    pub fn hosts(&self) -> watch::Receiver<Vec<SavedHost>> {
        self.listed.subscribe()
    }

    pub fn status(&self) -> watch::Receiver<PhoneStatus> {
        self.status.subscribe()
    }

    /// Host events by name, plus an `inbox-changed` (null payload) on every transition to Connected.
    pub fn events(&self) -> CoreEvents {
        self.subscribe_events()
    }

    /// Like a broadcast receiver, but when the link is already Connected the first event is a
    /// synthetic `inbox-changed`, so a late subscriber still refreshes.
    pub fn subscribe_events(&self) -> CoreEvents {
        // Under the `remote` lock, so the generation and the status go together.
        let _slot = self.remote.lock().unwrap();
        let rx = self.events.subscribe();
        let g = self.generation.load(Ordering::SeqCst);
        let pending = (self.status.borrow().state == "connected").then(|| (g, "inbox-changed".to_string(), Value::Null));
        CoreEvents { pending, rx, generation: self.generation.clone() }
    }

    pub async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        let r = self.remote().ok_or(NOT_PAIRED)?;
        r.call(name, args).await
    }

    /// The current connection, if paired.
    pub fn remote(&self) -> Option<Arc<Remote>> {
        self.remote.lock().unwrap().clone()
    }

    pub fn kick(&self) {
        if let Some(r) = self.remote() {
            r.kick();
        }
    }
}

/// A subscription to the core's events. Events of a Remote that has since been replaced (another
/// host, or a new pairing) are dropped.
pub struct CoreEvents {
    pending: Option<(u64, String, Value)>,
    rx: broadcast::Receiver<(u64, String, Value)>,
    generation: Arc<AtomicU64>,
}

impl CoreEvents {
    pub async fn recv(&mut self) -> Result<(String, Value), broadcast::error::RecvError> {
        self.recv_tagged().await.map(|(_, name, payload)| (name, payload))
    }

    /// Like `recv`, with the generation of the Remote the event came from: a new one means
    /// another link, maybe to another host.
    pub async fn recv_tagged(&mut self) -> Result<(u64, String, Value), broadcast::error::RecvError> {
        loop {
            let e = match self.pending.take() {
                Some(e) => e,
                None => self.rx.recv().await?,
            };
            if e.0 == self.generation.load(Ordering::SeqCst) {
                return Ok(e);
            }
        }
    }
}

/// Mirrors one Remote's status into the core's, with the synthetic `inbox-changed` on Connected.
async fn forward_status(core: Weak<PhoneCore>, generation: u64, host: PairedHost, mut st: watch::Receiver<Status>) {
    let mut last = Status::Connecting;
    loop {
        let now = st.borrow_and_update().clone();
        let Some(core) = core.upgrade() else { return };
        {
            // Under the `remote` lock, so it can't interleave with a forget or a replacement.
            let _slot = core.remote.lock().unwrap();
            if core.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            core.set_status(PhoneStatus::of(&now, &host));
            if now.is_connected() && !last.is_connected() {
                let _ = core.events.send((generation, "inbox-changed".into(), Value::Null));
            }
        }
        last = now;
        drop(core);
        if st.changed().await.is_err() {
            return;
        }
    }
}

/// Re-sends the host's events from one Remote.
async fn forward_events(core: Weak<PhoneCore>, generation: u64, mut ev: broadcast::Receiver<(String, Value)>) {
    loop {
        match ev.recv().await {
            Ok((name, payload)) => {
                let Some(core) = core.upgrade() else { return };
                // Under the `remote` lock, like the status.
                let _slot = core.remote.lock().unwrap();
                if core.generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                let _ = core.events.send((generation, name, payload));
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Whether an `inbox-changed` payload (the count) from the Remote of `generation` should
/// notify: only a count above the last one seen from that same Remote. Returns that, and the
/// (generation, count) to remember; a payload that isn't a count keeps the count, but only
/// within one generation.
pub fn should_notify(last: Option<(u64, u64)>, generation: u64, payload: &Value) -> (bool, Option<(u64, u64)>) {
    let last = last.filter(|(g, _)| *g == generation);
    match payload.as_u64() {
        Some(n) => (n > last.map_or(0, |(_, c)| c), Some((generation, n))),
        None => (false, last),
    }
}

/// A UI error report as the phone sends it: at most `MAX_UI_ERROR` characters.
pub fn clip_ui_error(text: String) -> String {
    match text.char_indices().nth(dat_remote::MAX_UI_ERROR) {
        Some((end, _)) => text[..end].to_string(),
        None => text,
    }
}

/// Renames `name` in `dir` to `<name>.bad`, if it exists.
fn set_aside(dir: &Path, name: &str) -> std::io::Result<()> {
    match std::fs::rename(dir.join(name), dir.join(format!("{name}.bad"))) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Atomic, mode 0600.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The terminals' link on the phone: the core's current `Remote`.
pub struct RemoteConn(pub Arc<PhoneCore>);

impl RemoteConn {
    fn remote(&self) -> Result<Arc<Remote>, String> {
        self.0.remote().ok_or_else(|| NOT_PAIRED.to_string())
    }
}

impl TermConn for RemoteConn {
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.0.call(name, args).await
    }

    async fn attach(&self, id: &str, cols: u16, rows: u16) -> Result<TermStream, String> {
        self.remote()?.term_attach(id, cols, rows).await
    }

    async fn input(&self, session: u32, data: Vec<u8>) -> Result<(), String> {
        self.remote()?.term_input(session, data)
    }

    async fn resize(&self, session: u32, cols: u16, rows: u16) -> Result<(), String> {
        self.remote()?.term_resize(session, cols, rows).await
    }

    async fn detach(&self, session: u32) -> Result<(), String> {
        self.remote()?.term_detach(session).await
    }

    async fn events(&self) -> Result<broadcast::Receiver<(String, Value)>, String> {
        self.remote().map(|r| r.events())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ui_errors_are_clipped_before_they_leave_the_phone() {
        let huge = "é".repeat(1 << 20);
        let clipped = clip_ui_error(huge);
        assert_eq!(clipped.chars().count(), dat_remote::MAX_UI_ERROR);
        assert_eq!(dat_remote::MAX_UI_ERROR, 4000);
        assert_eq!(clip_ui_error("short\nline".into()), "short\nline");
    }

    #[test]
    fn notifies_only_for_a_higher_count() {
        assert_eq!(should_notify(None, 1, &json!(2)), (true, Some((1, 2))));
        assert_eq!(should_notify(Some((1, 2)), 1, &json!(2)), (false, Some((1, 2))));
        assert_eq!(should_notify(Some((1, 2)), 1, &json!(1)), (false, Some((1, 1))));
        assert_eq!(should_notify(Some((1, 1)), 1, &json!(3)), (true, Some((1, 3))));
        assert_eq!(should_notify(Some((1, 1)), 1, &json!("x")), (false, Some((1, 1))));
        assert_eq!(should_notify(None, 1, &Value::Null), (false, None));
    }

    #[test]
    fn another_link_starts_the_count_over() {
        // Host A had 5 waiting; B's first count is measured against nothing, not A's 5.
        assert_eq!(should_notify(Some((1, 5)), 2, &json!(3)), (true, Some((2, 3))));
        assert_eq!(should_notify(Some((1, 5)), 2, &json!(0)), (false, Some((2, 0))));
        // B's connect (null payload) drops A's count, so B's later 2 is news.
        let (_, last) = should_notify(Some((1, 5)), 2, &Value::Null);
        assert_eq!(last, None);
        assert_eq!(should_notify(last, 2, &json!(2)), (true, Some((2, 2))));
    }

    #[tokio::test]
    async fn events_of_a_replaced_link_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let core = PhoneCore::open(dir.path()).unwrap();
        let mut ev = core.subscribe_events();
        let g = core.generation.load(Ordering::SeqCst);
        // Queued by the old link, then the link is replaced before they're read.
        core.events.send((g, "inbox-changed".into(), json!(4))).unwrap();
        core.disconnect(None);
        let g2 = core.generation.load(Ordering::SeqCst);
        core.events.send((g2, "inbox-changed".into(), json!(1))).unwrap();
        assert_eq!(ev.recv_tagged().await.unwrap(), (g2, "inbox-changed".to_string(), json!(1)));
    }

    #[test]
    fn every_status_has_a_higher_seq() {
        let dir = tempfile::tempdir().unwrap();
        let core = PhoneCore::open(dir.path()).unwrap();
        let a = core.status.borrow().seq;
        core.disconnect(None);
        let b = core.status.borrow().seq;
        core.disconnect(None);
        assert!(a < b && b < core.status.borrow().seq);
    }
}
