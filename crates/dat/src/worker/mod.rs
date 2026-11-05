//! LAN workers (docs/superpowers/specs/2026-10-27-lan-workers-design.md): the RPC between the
//! laptop's `dat serve` and `dat worker daemon` on another machine.

pub mod ops;
pub mod blobs;
pub mod cli;
pub mod connector;
#[allow(dead_code)] // used by Tasks 5-6
pub mod paircode;
pub mod client;
pub mod daemon;
pub mod files;
pub mod images;
#[allow(dead_code)] // the laptop side (open_client, client_pump): used by Tasks 5-6 and R1c
pub mod link;
pub mod pipe;
#[cfg(test)]
pub(crate) mod testing;
pub mod proto;
pub mod remote;
pub mod setup;
pub mod stale;
pub mod status;
pub mod tunnel;

/// Result text of ops the daemon failed at startup; the laptop maps it to `WorkerRestarted`.
pub const RESTARTED: &str = "WorkerRestarted: the worker's dat daemon restarted while this op ran";

/// The worker's daemon restarted while an op ran: the laptop redoes the job from its checkpoint.
#[derive(Debug)]
pub struct WorkerRestarted;

impl std::fmt::Display for WorkerRestarted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(RESTARTED)
    }
}
impl std::error::Error for WorkerRestarted {}

/// The worker speaks another protocol version; never retried.
#[derive(Debug)]
pub struct VersionMismatch {
    pub worker: String,
    pub theirs: u32,
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "update dat on {}: it speaks protocol {}, this dat speaks {}", self.worker, self.theirs, proto::VERSION)
    }
}
impl std::error::Error for VersionMismatch {}

/// No connection to the worker for longer than the reconnect limit (Plan 3 turns this into
/// WAITING_WORKER; in Plan 1 the run escalates).
#[derive(Debug)]
pub struct WorkerLost {
    pub worker: String,
    pub secs: u64,
    pub last: String,
}

impl std::fmt::Display for WorkerLost {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "worker {} unreachable for {} s: {}", self.worker, self.secs, self.last)
    }
}
impl std::error::Error for WorkerLost {}

/// This machine's name, for the handshake.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

/// FNV-1a 64 of `bytes` as 16 hex digits: the local profile file's revision (settings) and a
/// setup context's `dat.setup` label. The same on every build and machine, unlike `DefaultHasher`.
pub fn digest(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// This build's version: the crate version plus a digest of this binary, so setup copies a
/// rebuild with an unchanged crate version too, and restarts a daemon running an older one.
pub fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        let v = env!("CARGO_PKG_VERSION");
        std::env::current_exe().and_then(std::fs::read).map_or(v.into(), |b| format!("{v}+{}", digest(&b)))
    })
}

/// Who this laptop is to a worker (`hello`): boxes it starts there are reaped only by it.
pub fn client_id(root: &std::path::Path) -> String {
    format!("{}:{}", hostname(), root.display())
}

/// A remote call ended with a verdict about its op (a result, a failure, a daemon restart),
/// not with a lost connection: only then may the laptop forget the op.
pub fn settled_err(e: &anyhow::Error) -> bool {
    e.downcast_ref::<WorkerLost>().is_none() && e.downcast_ref::<VersionMismatch>().is_none()
}
