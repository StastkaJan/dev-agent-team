//! The phone's link to its paired host: the pairing, the saved host, and a `Remote` that keeps
//! the connection. Compiled on every target (the desktop tests it); only the Android app uses it.
//! No lock here is held across an await.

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
const HOST_FILE: &str = "host.json";
const HOST_BAD: &str = "host.json.bad";
const KEY_FILE: &str = "phone.key";

/// The host this phone is paired with: what `host.json` holds.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct PairedHost {
    /// Empty when the host is reached through the relay only.
    #[serde(default)]
    pub addr: String,
    /// base64, 32 bytes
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

/// What the UI shows as the connection state (the `remote-status` event).
#[derive(Clone, Serialize, PartialEq, Debug)]
pub struct PhoneStatus {
    pub state: &'static str,
    pub detail: Option<String>,
    pub host_name: Option<String>,
    /// "direct" or "relay" while connected.
    pub via: Option<&'static str>,
}

impl PhoneStatus {
    fn unpaired() -> PhoneStatus {
        PhoneStatus { state: "unpaired", detail: None, host_name: None, via: None }
    }

    fn of(s: &Status, host: &str) -> PhoneStatus {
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
        PhoneStatus { state, detail, host_name: Some(host.into()), via }
    }
}

pub struct PhoneCore {
    dir: PathBuf,
    key: Keypair,
    remote: Mutex<Option<Arc<Remote>>>,
    host: Mutex<Option<PairedHost>>,
    status: watch::Sender<PhoneStatus>,
    events: broadcast::Sender<(String, Value)>,
    /// Serializes `pair` and `forget`, so a forget during a pair undoes it.
    pairing: tokio::sync::Mutex<()>,
    /// Bumped (under the `remote` lock) whenever the Remote is replaced or dropped, so the
    /// forwarders of an old Remote can't touch the status or the events any more.
    generation: AtomicU64,
}

impl PhoneCore {
    /// Loads the key (created on first use) and `host.json`; starts the connection if paired.
    /// An unreadable key is set aside with the host paired to it, and the phone starts unpaired
    /// under a new key. Needs a tokio runtime when paired.
    pub fn open(dir: &Path) -> anyhow::Result<Arc<PhoneCore>> {
        std::fs::create_dir_all(dir)?;
        let key_path = dir.join(KEY_FILE);
        let (key, bad_key) = match Keypair::load_or_create(&key_path) {
            Ok(k) => (k, false),
            Err(_) if key_path.exists() => {
                // Kept for diagnosis, like an unreadable host.json.
                std::fs::rename(&key_path, dir.join("phone.key.bad"))?;
                match std::fs::rename(dir.join(HOST_FILE), dir.join(HOST_BAD)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                (Keypair::load_or_create(&key_path)?, true)
            }
            Err(e) => return Err(e),
        };
        let mut unreadable = false;
        let host = match std::fs::read(dir.join(HOST_FILE)) {
            Ok(b) => match serde_json::from_slice::<PairedHost>(&b) {
                Ok(h) => Some(h),
                Err(_) => {
                    unreadable = true;
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let core = Arc::new(PhoneCore {
            dir: dir.into(),
            key,
            remote: Mutex::new(None),
            host: Mutex::new(host.clone()),
            status: watch::channel(PhoneStatus::unpaired()).0,
            events: broadcast::channel(64).0,
            pairing: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0),
        });
        if let Some(h) = host {
            if core.connect(&h).is_err() {
                unreadable = true;
                *core.host.lock().unwrap() = None;
            }
        }
        if bad_key {
            core.status.send_replace(PhoneStatus {
                detail: Some("this phone's key was unreadable; pair again".into()),
                ..PhoneStatus::unpaired()
            });
        } else if unreadable {
            // Kept for diagnosis; the app starts unpaired instead of failing.
            let _ = std::fs::rename(dir.join(HOST_FILE), dir.join(HOST_BAD));
            core.status.send_replace(PhoneStatus {
                detail: Some("the saved host was unreadable; pair again".into()),
                ..PhoneStatus::unpaired()
            });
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
            self.status.send_replace(PhoneStatus::of(&Status::Connecting, &h.host_name));
            g
        };
        tokio::spawn(forward_status(Arc::downgrade(self), generation, h.host_name.clone(), st));
        tokio::spawn(forward_events(Arc::downgrade(self), generation, ev));
        Ok(())
    }

    /// Pairs with the host in `code`, saves it and connects. The error is fit for the UI.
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
        let json = serde_json::to_vec_pretty(&h).map_err(|e| e.to_string())?;
        write_private(&self.dir.join(HOST_FILE), &json).map_err(|e| format!("can't save the host: {e}"))?;
        *self.host.lock().unwrap() = Some(h.clone());
        if let Err(e) = self.connect(&h) {
            let _ = std::fs::remove_file(self.dir.join(HOST_FILE));
            *self.host.lock().unwrap() = None;
            return Err(format!("{e:#}"));
        }
        Ok(self.status.borrow().clone())
    }

    /// Unpairs: stops the connection and deletes `host.json` (the phone key stays). Waits for a
    /// pair in flight, then undoes it.
    pub async fn forget(&self) -> Result<(), String> {
        let _one_at_a_time = self.pairing.lock().await;
        match std::fs::remove_file(self.dir.join(HOST_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("can't forget the host: {e}")),
        }
        *self.host.lock().unwrap() = None;
        let mut slot = self.remote.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(old) = slot.take() {
            old.stop();
        }
        self.status.send_replace(PhoneStatus::unpaired());
        Ok(())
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
        let rx = self.events.subscribe();
        let pending = (self.status.borrow().state == "connected").then(|| ("inbox-changed".to_string(), Value::Null));
        CoreEvents { pending, rx }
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

/// A subscription to the core's events.
pub struct CoreEvents {
    pending: Option<(String, Value)>,
    rx: broadcast::Receiver<(String, Value)>,
}

impl CoreEvents {
    pub async fn recv(&mut self) -> Result<(String, Value), broadcast::error::RecvError> {
        match self.pending.take() {
            Some(e) => Ok(e),
            None => self.rx.recv().await,
        }
    }
}

/// Mirrors one Remote's status into the core's, with the synthetic `inbox-changed` on Connected.
async fn forward_status(core: Weak<PhoneCore>, generation: u64, host: String, mut st: watch::Receiver<Status>) {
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
            core.status.send_replace(PhoneStatus::of(&now, &host));
        }
        if now.is_connected() && !last.is_connected() {
            let _ = core.events.send(("inbox-changed".into(), Value::Null));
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
            Ok(e) => {
                let Some(core) = core.upgrade() else { return };
                if core.generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                let _ = core.events.send(e);
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Whether an `inbox-changed` payload (the count) should notify: only a count above the last
/// one seen. Returns that, and the count to remember (unchanged if the payload isn't a count).
pub fn should_notify(last: Option<u64>, payload: &Value) -> (bool, Option<u64>) {
    match payload.as_u64() {
        Some(n) => (n > last.unwrap_or(0), Some(n)),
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
        assert_eq!(should_notify(None, &json!(2)), (true, Some(2)));
        assert_eq!(should_notify(Some(2), &json!(2)), (false, Some(2)));
        assert_eq!(should_notify(Some(2), &json!(1)), (false, Some(1)));
        assert_eq!(should_notify(Some(1), &json!(3)), (true, Some(3)));
        assert_eq!(should_notify(Some(1), &json!("x")), (false, Some(1)));
        assert_eq!(should_notify(None, &Value::Null), (false, None));
    }
}
