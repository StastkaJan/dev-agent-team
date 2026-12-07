//! LAN workers (docs/superpowers/specs/2026-10-27-lan-workers-design.md): the RPC between the
//! laptop's `dat serve` and `dat worker daemon` on another machine.

pub mod ops;
pub mod paired;
pub mod blobs;
pub mod cli;
pub mod connector;
pub mod paircode;
pub mod client;
pub mod daemon;
pub mod e2e;
pub mod elf;
pub mod files;
pub mod images;
#[allow(dead_code)] // the laptop side (open_client, pair_client, unpair_client, client_pump): R1c uses it
pub mod link;
pub mod mcp_fwd;
pub mod mcp_relay;
pub mod pipe;
#[cfg(test)]
pub(crate) mod testing;
pub mod proto;
pub mod remote;
pub mod setup;
pub mod stale;
pub mod status;
pub mod tmux;
pub mod tunnel;

/// Tests: the paired scaling rate both sides read (the laptop's `PAIRED_RATE`, the daemon's
/// `SCALE_RATE`), 256 KiB/s unless a test sets the release 64 KiB/s (`release_scaling`); that
/// also lifts the laptop's tunnel caps to their release values. Process-wide: a test that sets
/// it runs alone (R1c Task 7b).
#[cfg(test)]
pub(crate) static TEST_SCALE_RATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(256 << 10);

/// The release scaling rate (half the 1 Mbit/s floor), as `TEST_SCALE_RATE` may be set to.
#[cfg(test)]
pub(crate) const RELEASE_SCALE_RATE: u64 = daemon::RELEASE_SCALE_RATE;

/// The paired scaling rate in bytes/s: `default` (the caller's constant), or `TEST_SCALE_RATE` under test.
pub(crate) fn scale_rate(default: u64) -> u64 {
    #[cfg(test)]
    {
        let _ = default;
        TEST_SCALE_RATE.load(std::sync::atomic::Ordering::SeqCst)
    }
    #[cfg(not(test))]
    default
}

/// Whether a test asked for the release scaling (and caps).
#[cfg(test)]
pub(crate) fn release_scaling() -> bool {
    TEST_SCALE_RATE.load(std::sync::atomic::Ordering::SeqCst) == RELEASE_SCALE_RATE
}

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

/// The worker's protocol range and ours don't overlap; never retried.
#[derive(Debug)]
pub struct VersionMismatch {
    pub worker: String,
    pub theirs: proto::Range,
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "update dat on {}: it speaks protocol {}, this dat speaks {}", self.worker, self.theirs, proto::SUPPORTED)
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

/// Nothing reaches the worker now (dial failure, 4404, 4429): wait.
#[derive(Debug)]
pub struct WorkerOffline {
    pub worker: String,
    pub why: String,
}

impl std::fmt::Display for WorkerOffline {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "worker {} offline ({})", self.worker, self.why)
    }
}
impl std::error::Error for WorkerOffline {}

/// The worker is updating. `why` reads after "<worker> is" ("updating dat to X, waiting for 1 job").
/// `op` is the op id whose `start` the daemon refused (no such op was created); `None` at the
/// connector hello.
#[derive(Debug)]
pub struct WorkerUpdating {
    pub worker: String,
    pub why: String,
    pub op: Option<String>,
}

impl std::fmt::Display for WorkerUpdating {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} is {}", self.worker, self.why)
    }
}
impl std::error::Error for WorkerUpdating {}

/// The worker's key isn't the pinned one (msg2 failed, or 4401 `key mismatch`). `direct`: the
/// entry has no relay, and this is what answered at its direct address (Claude F8: more likely
/// another machine on the worker's old address than a re-keyed worker).
#[derive(Debug)]
pub struct KeyMismatch {
    pub worker: String,
    pub direct: Option<String>,
}

impl std::fmt::Display for KeyMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let w = &self.worker;
        let repair = format!("(`dat worker pair` on {w}, then `dat worker add {w} --pair <code> --replace-key` here)");
        match &self.direct {
            Some(at) => write!(f, "another machine answers at {at}, not {w}: if {w} moved, take its new address \
                (`dat worker pair --endpoints` on {w}, then `dat worker add {w} --update-endpoints <code>` here); if {w} was re-keyed, re-pair {repair}"),
            None => write!(f, "{w}'s key changed or the relay connected another machine; re-pair if the worker was re-keyed {repair}"),
        }
    }
}
impl std::error::Error for KeyMismatch {}

/// 4401 `unknown controller`: the worker no longer accepts this laptop (removed, never paired,
/// or its controllers.json is unreadable: it fails closed). A 4401 comes before Noise, so a
/// relay could send it too (spec §7.1): the text says so.
#[derive(Debug)]
pub struct Unpaired {
    pub worker: String,
}

impl std::fmt::Display for Unpaired {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let w = &self.worker;
        write!(f, "{w} no longer accepts this laptop (or the relay refused the dial): pair again (`dat worker pair` on {w}, then `dat worker add {w} --pair <code>` here)")
    }
}
impl std::error::Error for Unpaired {}

/// 4401 `clock skew`: the connector refused this laptop's handshake stamp.
#[derive(Debug)]
pub struct ClockSkew {
    pub worker: String,
}

impl std::fmt::Display for ClockSkew {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "this laptop's clock is off from {}'s by more than 10 min (or the relay refused the dial): turn on time sync on both (`timedatectl set-ntp true`)", self.worker)
    }
}
impl std::error::Error for ClockSkew {}

/// Any other connector `refuse` kind (spec §8), with its text.
#[derive(Debug)]
#[allow(dead_code)] // `worker` and `kind`: used by Task 3 and R1d
pub struct WorkerRefused {
    pub worker: String,
    pub kind: String,
    pub text: String,
    /// The op whose `start` the daemon refused `repair:` (R2c decision 2): it was never created. `None` for a
    /// connector refusal of the hello.
    pub op: Option<String>,
}

impl std::fmt::Display for WorkerRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for WorkerRefused {}

/// This laptop root's own key for paired workers (`paired::laptop_key`) can't be used: no
/// wait fixes that, so it escalates, naming the file (Claude F6).
#[derive(Debug)]
pub struct LaptopKey {
    pub path: String,
    pub detail: String,
}

impl std::fmt::Display for LaptopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "this laptop's key for paired workers ({}) can't be used: {}; fix or restore that file \
            (a new key means pairing each worker again)", self.path, self.detail)
    }
}
impl std::error::Error for LaptopKey {}

/// The daemon's `forbidden:`: escalate (a bug or an attack).
#[derive(Debug)]
pub struct Forbidden {
    pub worker: String,
    pub detail: String,
}

impl std::fmt::Display for Forbidden {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "worker {} refused: {} {} (a bug or an attack: this laptop asked for another laptop's op)", self.worker, proto::FORBIDDEN, self.detail)
    }
}
impl std::error::Error for Forbidden {}

/// A remote call ended with a verdict about its op (a result, a failure, a daemon restart),
/// not with a lost connection: only then may the laptop forget the op. None of the paired
/// transport's errors is one (spec §6.5): each leaves the op where it was.
pub fn settled_err(e: &anyhow::Error) -> bool {
    !(e.is::<WorkerLost>() || e.is::<VersionMismatch>() || e.is::<WorkerOffline>() || e.is::<WorkerUpdating>()
        || e.is::<KeyMismatch>() || e.is::<Unpaired>() || e.is::<ClockSkew>() || e.is::<WorkerRefused>() || e.is::<Forbidden>()
        || e.is::<LaptopKey>())
}

/// Returned at once by `RemoteExecutor::conn`, an Inbox escalation in Flow (spec §6.5).
pub fn escalates(e: &anyhow::Error) -> bool {
    e.is::<VersionMismatch>() || e.is::<KeyMismatch>() || e.is::<Unpaired>() || e.is::<ClockSkew>()
        || e.is::<WorkerRefused>() || e.is::<Forbidden>() || e.is::<LaptopKey>()
}

/// The op id a start-time `WorkerUpdating` or `WorkerRefused` (`repair:`) names: that op was never created. Flow forgets
/// `ctx.remote_op` only when this is **its** op, never for a `blob_get` or fetch-back the
/// call made on the way.
pub fn refused_op(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<WorkerUpdating>().and_then(|u| u.op.as_deref())
        .or_else(|| e.downcast_ref::<WorkerRefused>().and_then(|r| r.op.as_deref()))
}

/// Flow forgets the run's op `op` after `e`: a verdict about it, or a refused `start` of that
/// very op (no op was created, spec §6.5).
pub fn forgets(op: Option<&str>, e: &anyhow::Error) -> bool {
    settled_err(e) || (op.is_some() && refused_op(e) == op)
}

/// The laptop's text for a connector `refuse` (spec §8's rows): `WorkerUpdating` for
/// `updating`, `WorkerRefused` for every other kind.
pub fn refusal(worker: &str, r: &link::Refuse) -> anyhow::Error {
    let s = |k: &str| r.extra.get(k).and_then(|v| v.as_str()).map(String::from);
    let on = |k: &str| r.extra.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let version = s("version").unwrap_or_else(|| "the new release".into());
    let w = worker;
    let text = match r.kind.as_str() {
        "updating" => {
            let why = match s("to") {
                Some(to) => {
                    let mut why = format!("updating dat to {to}");
                    if let Some(n) = r.extra.get("waiting_for").and_then(|v| v.as_u64()) {
                        why += &format!(", waiting for {n} {}", if n == 1 { "job" } else { "jobs" });
                    } else if on("fetching") {
                        why += if on("retrying") { " (retrying download)" } else { " (downloading)" };
                    } else if on("building") {
                        why += if on("retrying") { " (retrying image build)" } else { " (building images)" };
                    }
                    why
                }
                None => "being updated by its owner (installing dat there)".into(),
            };
            return WorkerUpdating { worker: w.into(), why, op: None }.into();
        }
        "no_updater" => format!("{w} runs dat from a checkout without self-update; its owner must update it there"),
        "images_missing" => format!("{w}'s images don't match its dat release; its owner runs `dat worker setup --local` there"),
        "auto_update_off" => format!("{w}'s owner must run `dat worker update`"),
        "update_failed" => match s("why").as_deref() {
            Some("manual repair") => format!("{w} needs a manual repair after updating to {version}; its owner must run \
                `dat worker setup --local` from {version}'s release tarball there"),
            why => format!("{w} couldn't update to {version}: {}; its owner must run `dat worker update --to {version}` there to retry",
                why.unwrap_or("unknown cause")),
        },
        "manual_update" => format!("{w}'s owner must install {version} by hand there: `dat worker update --to {version}`, \
            or `dat worker setup --local` from {version}'s tarball when its updater is too old"),
        "laptop_older" => format!("update dat on this laptop to {}, or {w}'s owner runs `dat worker update --to {} --allow-downgrade`",
            s("version").unwrap_or_else(|| format!("{w}'s release")), link::release().unwrap_or_else(|| "<this laptop's release>".into())),
        "no_release" => format!("this laptop runs a development build; install the same build on {w} by hand \
            (with this laptop's `dat-proxy` when both share an arch)"),
        kind => format!("{w} refused this laptop: {kind}: {}", r.detail),
    };
    WorkerRefused { worker: w.into(), kind: r.kind.clone(), text, op: None }.into()
}

/// The daemon's `updating: <to>, waiting for <N> jobs` (also as `error: updating: …` in a
/// `Started` status) for the start of `op`, which the daemon did not create.
pub fn updating_at_start(worker: &str, op: &str, daemon_text: &str) -> WorkerUpdating {
    let rest = daemon_text.split_once(proto::UPDATING).map_or(daemon_text, |(_, r)| r).trim_start();
    WorkerUpdating { worker: worker.into(), why: format!("updating dat to {rest}"), op: Some(op.into()) }
}

/// The daemon's `forbidden:` refusal wherever it sits (`error: forbidden: …`, `cancel <id>:
/// forbidden: …`, a bare `forbidden: …`). The daemon's ~60 s tombstone after a removal (`… was
/// just revoked …`) is a wait: a laptop paired again since gets in once it expires, and one
/// that wasn't hears 4401 `unknown controller` then.
pub fn forbidden(worker: &str, text: &str) -> anyhow::Error {
    let detail = text.split_once(proto::FORBIDDEN).map_or(text, |(_, r)| r).trim();
    if detail.contains("was just revoked") {
        return WorkerOffline { worker: worker.into(), why: detail.into() }.into();
    }
    Forbidden { worker: worker.into(), detail: detail.into() }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all_new(w: &str) -> Vec<anyhow::Error> {
        vec![
            WorkerOffline { worker: w.into(), why: "relay unreachable".into() }.into(),
            WorkerUpdating { worker: w.into(), why: "x".into(), op: None }.into(),
            WorkerUpdating { worker: w.into(), why: "x".into(), op: Some("op1".into()) }.into(),
            KeyMismatch { worker: w.into(), direct: None }.into(),
            Unpaired { worker: w.into() }.into(),
            ClockSkew { worker: w.into() }.into(),
            WorkerRefused { worker: w.into(), kind: "no_updater".into(), text: "t".into(), op: None }.into(),
            Forbidden { worker: w.into(), detail: "op x belongs to another laptop".into() }.into(),
            LaptopKey { path: "/l/data/worker/client.key".into(), detail: "Is a directory".into() }.into(),
        ]
    }

    #[test]
    fn no_new_error_is_a_verdict_about_an_op() {
        for e in all_new("desk-pc") {
            assert!(!settled_err(&e), "{e}");
            assert!(!settled_err(&e.context("worker desk-pc: sync")), "through context too");
        }
        assert!(settled_err(&anyhow::anyhow!("worker desk-pc: git: boom")), "a plain failure still is");
    }

    #[test]
    fn escalations_are_exactly_the_spec_rows() {
        let esc: Vec<bool> = all_new("d").iter().map(escalates).collect();
        assert_eq!(esc, [false, false, false, true, true, true, true, true, true]);
        assert!(escalates(&VersionMismatch { worker: "d".into(), theirs: proto::Range::exact(2) }.into()));
        assert!(!escalates(&WorkerLost { worker: "d".into(), secs: 1, last: "x".into() }.into()));
        let errs = all_new("d");
        let nop: Vec<Option<&str>> = errs.iter().map(refused_op).collect();
        assert_eq!(nop, [None, None, Some("op1"), None, None, None, None, None, None]);
    }

    #[test]
    fn only_a_refusal_of_its_own_start_forgets_the_op() {
        let up = |op: &str| -> anyhow::Error { WorkerUpdating { worker: "d".into(), why: "x".into(), op: Some(op.into()) }.into() };
        assert!(forgets(Some("op1"), &up("op1")), "no op was created");
        assert!(forgets(Some("op1"), &up("op1").context("worker d: agent job")), "through context too");
        assert!(!forgets(Some("op1"), &up("blob9")), "a blob_get on the way: the agent op exists");
        assert!(!forgets(Some("big-op"), &up("blob-op")) && forgets(Some("big-op"), &up("big-op")));
        assert!(!forgets(None, &up("op1")));
        assert!(forgets(Some("op1"), &anyhow::anyhow!("boom")), "a verdict still forgets");
        for e in all_new("d").into_iter().filter(|e| refused_op(e).is_none()) {
            assert!(!forgets(Some("op1"), &e), "{e}");
        }
    }

    #[test]
    fn a_repair_refusal_of_a_start_escalates_and_forgets_that_op() {
        // R2c decision 2: no op was created, and no wait fixes a repair.
        let e: anyhow::Error = WorkerRefused { worker: "d".into(), kind: "update_failed".into(), text: "t".into(), op: Some("op1".into()) }.into();
        assert!(escalates(&e) && !settled_err(&e));
        assert_eq!(refused_op(&e), Some("op1"));
        assert!(forgets(Some("op1"), &e) && forgets(Some("op1"), &e.context("worker d: agent job")));
        let blob: anyhow::Error = WorkerRefused { worker: "d".into(), kind: "update_failed".into(), text: "t".into(), op: Some("blob9".into()) }.into();
        assert!(!forgets(Some("op1"), &blob), "a blob_get on the way: the agent op exists");
        let hello = refusal("d", &crate::worker::link::Refuse { kind: "update_failed".into(), detail: "x".into(), extra: Default::default() });
        assert_eq!(hello.downcast_ref::<WorkerRefused>().map(|r| r.op.clone()), Some(None), "a hello refusal names no op");
        assert!(!forgets(Some("op1"), &hello));
    }

    #[test]
    fn a_just_revoked_forbidden_waits_and_any_other_escalates() {
        let t = "forbidden: key:ab was just revoked: this laptop was removed from the worker a moment ago; if it was paired again since, try again in a minute";
        let e = forbidden("desk-pc", t);
        assert!(e.downcast_ref::<WorkerOffline>().is_some_and(|o| o.why.contains("was just revoked")), "{e}");
        assert!(!escalates(&e) && !settled_err(&e));
        for t in ["forbidden: op o1 belongs to another laptop", "cancel o1: forbidden: op o1 belongs to another laptop",
                  "error: forbidden: op o1 belongs to another laptop"] {
            let e = forbidden("desk-pc", t);
            assert_eq!(e.downcast_ref::<Forbidden>().map(|f| f.detail.as_str()), Some("op o1 belongs to another laptop"), "{t}");
            assert_eq!(e.to_string(), "worker desk-pc refused: forbidden: op o1 belongs to another laptop (a bug or an attack: this laptop asked for another laptop's op)");
            assert!(escalates(&e));
        }
    }

    #[test]
    fn refusals_read_as_the_failure_matrix() {
        use crate::worker::link::Refuse;
        let r = |kind: &str, extra: serde_json::Value| Refuse { kind: kind.into(), detail: "d".into(), extra: extra.as_object().unwrap().clone() };
        let text = |kind: &str, extra: serde_json::Value| refusal("desk-pc", &r(kind, extra)).to_string();
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "waiting_for": 2})), "desk-pc is updating dat to 0.1.0-alpha.7, waiting for 2 jobs");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "fetching": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (downloading)");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "building": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (building images)");
        assert_eq!(text("updating", json!({})), "desk-pc is being updated by its owner (installing dat there)");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "fetching": true, "retrying": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (retrying download)");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "building": true, "retrying": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (retrying image build)");
        assert!(refusal("desk-pc", &r("updating", json!({}))).downcast_ref::<WorkerUpdating>().is_some_and(|u| u.op.is_none()));
        assert_eq!(text("no_updater", json!({})), "desk-pc runs dat from a checkout without self-update; its owner must update it there");
        assert_eq!(text("images_missing", json!({})), "desk-pc's images don't match its dat release; its owner runs `dat worker setup --local` there");
        assert_eq!(text("auto_update_off", json!({})), "desk-pc's owner must run `dat worker update`");
        assert_eq!(text("update_failed", json!({"version": "X", "why": "manual repair"})),
            "desk-pc needs a manual repair after updating to X; its owner must run `dat worker setup --local` from X's release tarball there");
        assert!(text("update_failed", json!({"version": "X", "why": "health check"})).starts_with("desk-pc couldn't update to X: health check;"));
        assert!(text("manual_update", json!({"version": "X"})).starts_with("desk-pc's owner must install X by hand there"));
        assert!(text("laptop_older", json!({})).starts_with("update dat on this laptop"));
        assert!(text("no_release", json!({})).starts_with("this laptop runs a development build"));
        assert_eq!(text("something_new", json!({})), "desk-pc refused this laptop: something_new: d");
        let w = refusal("desk-pc", &r("no_updater", json!({})));
        assert_eq!(w.downcast_ref::<WorkerRefused>().map(|x| x.kind.as_str()), Some("no_updater"));
        assert_eq!(Unpaired { worker: "desk-pc".into() }.to_string(),
            "desk-pc no longer accepts this laptop (or the relay refused the dial): pair again (`dat worker pair` on desk-pc, then `dat worker add desk-pc --pair <code>` here)");
        assert_eq!(KeyMismatch { worker: "desk-pc".into(), direct: None }.to_string(),
            "desk-pc's key changed or the relay connected another machine; re-pair if the worker was re-keyed (`dat worker pair` on desk-pc, then `dat worker add desk-pc --pair <code> --replace-key` here)");
        assert_eq!(ClockSkew { worker: "desk-pc".into() }.to_string(),
            "this laptop's clock is off from desk-pc's by more than 10 min (or the relay refused the dial): turn on time sync on both (`timedatectl set-ntp true`)");
        let u = updating_at_start("desk-pc", "op9", "updating: 0.1.0-alpha.7, waiting for 1 job");
        assert_eq!(u.op.as_deref(), Some("op9"));
        assert_eq!(u.why, "updating dat to 0.1.0-alpha.7, waiting for 1 job", "no double space, no name");
        assert_eq!(u.to_string(), "desk-pc is updating dat to 0.1.0-alpha.7, waiting for 1 job");
        let u = updating_at_start("desk-pc", "op9", "error: updating: 0.1.0-alpha.7, waiting for 2 jobs");
        assert_eq!(u.why, "updating dat to 0.1.0-alpha.7, waiting for 2 jobs", "Started.status keeps its `error: `");
    }
}
