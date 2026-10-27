//! LAN workers (docs/superpowers/specs/2026-10-27-lan-workers-design.md): the RPC between the
//! laptop's `dat serve` and `dat worker daemon` on another machine.

pub mod ops;
pub mod daemon;
#[cfg(test)]
pub(crate) mod testing;
pub mod proto;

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
