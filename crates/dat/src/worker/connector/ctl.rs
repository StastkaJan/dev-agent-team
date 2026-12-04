//! connector-ctl.sock: the owner's CLI and the running connector (spec §4.3): `dat worker
//! pair`'s session (§5.2), `controllers_changed` (§5.5) and `update` (§9.4). JSON lines, one
//! request per session.
use super::{files, log, Ctx};
use crate::worker::proto::{self, Line};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtlMsg {
    /// CLI → connector
    PairWait { replace: bool },
    /// connector → CLI
    Waiting(bool),
    /// An attempt to confirm; its answer names `attempt`.
    PairPending { attempt: u64, controller: String, fingerprint: String },
    /// CLI → connector: taken only while `attempt` is the one being asked.
    PairConfirm { attempt: u64, yes: bool },
    /// connector → CLI: `attempt` ended unanswered (its laptop left, or the code expired).
    PairWithdrawn { attempt: u64 },
    /// connector → CLI: committed; `note` says what the owner should know (a key revoked
    /// a moment ago).
    Paired {
        controller: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// CLI → connector: controllers.json changed; answered `Done(true)` once the removed
    /// keys' connections are closed and cut off from the daemon; `Error` when the file
    /// didn't read (then nobody is admitted, and every connection was cut off).
    ControllersChanged {},
    Done(bool),
    Error(String),
    /// CLI → connector (spec §4.3): start, supersede or cancel an attempt as the owner. `confirmed_current`: the
    /// `current` whose downgrade warning the owner confirmed (`Confirm`).
    Update {
        to: Option<String>,
        allow_downgrade: bool,
        now: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmed_current: Option<String>,
    },
    /// connector → CLI: the downgrade needs the owner's y/N for `current`'s warning (decided under state.lock); the
    /// CLI asks, then sends the request again with `confirmed_current`.
    Confirm { warning: String, current: String },
    /// connector → CLI: the attempt as stored (a `state::Attempt`); an attempt that `--to <current>` cancelled
    /// (decision 24) carries `"cancelled": true`.
    Attempt(serde_json::Value),
}

/// The largest line either side takes.
const LINE_CAP: usize = 64 << 10;
/// How long either side waits for the other's first answer.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);

async fn read_msg(r: &mut BufReader<OwnedReadHalf>) -> Result<Option<CtlMsg>> {
    match proto::read_line_capped(r, LINE_CAP).await? {
        Line::Eof => Ok(None),
        Line::TooLong => bail!("connector-ctl: a line over 64 KiB"),
        Line::Text(l) => serde_json::from_str(&l).map(Some).map_err(|_| anyhow!("connector-ctl: unexpected message")),
    }
}

async fn write_msg(w: &mut OwnedWriteHalf, m: &CtlMsg) -> Result<()> {
    let mut line = serde_json::to_vec(m)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    Ok(())
}

/// The CLI's end of a `pair_wait` session.
pub struct PairSession {
    /// Lines from the connector, read by a task of their own: `next` is cancel-safe.
    lines: mpsc::Receiver<Result<Option<CtlMsg>>>,
    w: OwnedWriteHalf,
    _reader: AbortOnDrop,
}

/// Reads `r` into a channel until EOF or an error (sent last).
fn read_lines(mut r: BufReader<OwnedReadHalf>) -> (mpsc::Receiver<Result<Option<CtlMsg>>>, AbortOnDrop) {
    let (tx, rx) = mpsc::channel(4);
    let reader = tokio::spawn(async move {
        loop {
            let m = read_msg(&mut r).await;
            let end = !matches!(m, Ok(Some(_)));
            if tx.send(m).await.is_err() || end {
                return;
            }
        }
    });
    (rx, AbortOnDrop(reader.abort_handle()))
}

impl PairSession {
    /// "the connector isn't running; `systemctl --user start dat-worker-connector`" when nobody answers.
    pub async fn open(root: &Path, replace: bool) -> Result<PairSession> {
        let Ok(s) = UnixStream::connect(files::ctl_path(root)).await else {
            bail!("the connector isn't running; `systemctl --user start dat-worker-connector`");
        };
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r);
        write_msg(&mut w, &CtlMsg::PairWait { replace }).await?;
        match tokio::time::timeout(ANSWER_LIMIT, read_msg(&mut r)).await {
            Ok(Ok(Some(CtlMsg::Waiting(true)))) => {
                let (lines, reader) = read_lines(r);
                Ok(PairSession { lines, w, _reader: reader })
            }
            Ok(Ok(Some(CtlMsg::Error(e)))) => bail!("{e}"),
            _ => bail!("the connector didn't take the pairing session"),
        }
    }

    /// PairPending, PairWithdrawn, Paired, or None when closed. Cancel-safe.
    pub async fn next(&mut self) -> Result<Option<CtlMsg>> {
        match self.lines.recv().await.transpose()?.flatten() {
            Some(CtlMsg::Error(e)) => bail!("{e}"),
            m => Ok(m),
        }
    }

    /// The owner's answer to `attempt`; ignored by the connector once that attempt is gone.
    pub async fn confirm(&mut self, attempt: u64, yes: bool) -> Result<()> {
        write_msg(&mut self.w, &CtlMsg::PairConfirm { attempt, yes }).await
    }
}

/// How long the CLI waits for `controllers_changed`'s answer: the connector cuts each removed
/// key's connections off from the daemon first, within its drain limit.
const CHANGED_LIMIT: Duration = Duration::from_secs(super::DRAIN_LIMIT.as_secs() + 10);

/// Tell a running connector to re-read controllers.json; Ok(false) when none runs. Returns
/// once the connections of every key no longer listed are closed (4401) and their daemon
/// sessions ended, so the caller's `cancel_principal` comes after them.
pub async fn notify_changed(root: &Path) -> Result<bool> {
    let Ok(s) = UnixStream::connect(files::ctl_path(root)).await else { return Ok(false) };
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    write_msg(&mut w, &CtlMsg::ControllersChanged {}).await?;
    match tokio::time::timeout(CHANGED_LIMIT, read_msg(&mut r)).await {
        Ok(Ok(Some(CtlMsg::Done(true)))) => Ok(true),
        Ok(Ok(Some(CtlMsg::Error(e)))) => bail!("the connector: {e}"),
        Ok(Err(e)) => Err(e),
        Ok(Ok(_)) => bail!("the connector closed connector-ctl.sock without confirming"),
        Err(_) => bail!("the connector didn't confirm in {} s", CHANGED_LIMIT.as_secs()),
    }
}

/// How long the CLI waits for `update`'s answer: the request waits up to 10 s for state.lock.
const UPDATE_LIMIT: Duration = Duration::from_secs(30);

/// The connector's answer to `update`.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateAnswer {
    /// The attempt as stored (`"cancelled": true` for a cancellation).
    Attempt(serde_json::Value),
    /// Ask the owner `warning`, then send again with `confirmed_current: Some(current)`.
    Confirm { warning: String, current: String },
}

#[cfg(test)]
impl UpdateAnswer {
    /// The attempt; panics on a `Confirm`.
    pub(crate) fn attempt(self) -> serde_json::Value {
        match self {
            UpdateAnswer::Attempt(a) => a,
            other => panic!("{other:?}"),
        }
    }
}

/// `dat worker update`'s request (spec §4.3): the attempt as stored, a confirmation to ask, or the connector's refusal.
pub async fn request_update(root: &Path, to: Option<String>, allow_downgrade: bool, now: bool, confirmed_current: Option<String>)
    -> Result<UpdateAnswer> {
    let Ok(s) = UnixStream::connect(files::ctl_path(root)).await else {
        bail!("the connector isn't running; `systemctl --user start dat-worker-connector`");
    };
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    write_msg(&mut w, &CtlMsg::Update { to, allow_downgrade, now, confirmed_current }).await?;
    match tokio::time::timeout(UPDATE_LIMIT, read_msg(&mut r)).await {
        Ok(Ok(Some(CtlMsg::Attempt(a)))) => Ok(UpdateAnswer::Attempt(a)),
        Ok(Ok(Some(CtlMsg::Confirm { warning, current }))) => Ok(UpdateAnswer::Confirm { warning, current }),
        Ok(Ok(Some(CtlMsg::Error(e)))) => bail!("{e}"),
        Ok(Err(e)) => Err(e),
        Ok(Ok(_)) => bail!("the connector closed connector-ctl.sock without answering the update"),
        Err(_) => bail!("the connector didn't answer the update in {} s", UPDATE_LIMIT.as_secs()),
    }
}

/// The `update` request as the owner's (decision 17 for a missing `to`): an `Attempt` or a `Confirm`; `Err` is the
/// text the CLI prints.
async fn update(ctx: &Ctx, to: Option<String>, allow_downgrade: bool, now: bool, confirmed_current: Option<String>) -> Result<CtlMsg, String> {
    use crate::update::{attempt::Request, engine::Outcome, state::{self, By, Mode}, version::Release};
    let Some(up) = ctx.update.as_ref() else { return Err("this worker runs dat from a checkout without self-update".into()) };
    let to = match to {
        Some(to) => to,
        None => state::read(&up.layout).map_err(|e| format!("{e:#}"))?.asked
            .ok_or("no laptop has asked for a release yet: `dat worker update --to <version>`")?,
    };
    let to = Release::parse(&to).map_err(|e| format!("{e:#}"))?;
    let mode = if now { Mode::Needed } else { Mode::Optional };
    let (a, cancelled) = match up.request(Request { to, by: By::Owner, mode, allow_downgrade, confirmed_current }).await? {
        Outcome::Started(a) | Outcome::Upgraded(a) | Outcome::Same(a) => (a, false),
        Outcome::Cancelled(a) => (a, true),
        Outcome::Confirm { warning, current } => return Ok(CtlMsg::Confirm { warning, current }),
    };
    let mut v = serde_json::to_value(&a).map_err(|e| e.to_string())?;
    if cancelled {
        v["cancelled"] = true.into();
    }
    Ok(CtlMsg::Attempt(v))
}

/// An attempt is being confirmed (tests wait for it).
#[cfg(test)]
pub(crate) fn confirming(ctx: &Ctx) -> bool {
    ctx.waiter.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.busy)
}

/// What a pairing attempt hands the open `pair_wait` session.
pub(super) enum ToCli {
    /// Ask the owner; `answer` gets the y/N (dropped: no answer, a no).
    Pending { controller: String, fingerprint: String, answer: oneshot::Sender<bool> },
    /// The commit is done: say so, and the session ends.
    Paired { controller: String, note: Option<String> },
}

/// The open `pair_wait` session, as the connector holds it.
pub(super) struct Waiter {
    id: u64,
    /// An attempt is being confirmed.
    busy: bool,
    tx: mpsc::Sender<ToCli>,
}

/// An attempt's hold on the waiter; frees it for the next attempt when dropped.
pub(super) struct Asking {
    ctx: Arc<Ctx>,
    id: u64,
    pub(super) tx: mpsc::Sender<ToCli>,
}

impl Drop for Asking {
    fn drop(&mut self) {
        if let Some(w) = self.ctx.waiter.lock().unwrap_or_else(|e| e.into_inner()).as_mut().filter(|w| w.id == self.id) {
            w.busy = false;
        }
    }
}

/// The waiter for one attempt, or why there is none.
pub(super) fn ask(ctx: &Arc<Ctx>) -> Result<Asking, String> {
    let mut slot = ctx.waiter.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_mut() {
        None => Err(format!("nobody is confirming on {}: its owner runs `dat worker pair` there", crate::worker::hostname())),
        Some(w) if w.busy => Err("another laptop is being confirmed; try again in a minute".into()),
        Some(w) => {
            w.busy = true;
            Ok(Asking { ctx: ctx.clone(), id: w.id, tx: w.tx.clone() })
        }
    }
}

fn clear(ctx: &Ctx, id: u64) {
    let mut slot = ctx.waiter.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|w| w.id == id) {
        *slot = None;
    }
}

/// Clears the waiter when its session ends, however it ends.
struct Registered<'a>(&'a Ctx, u64);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        clear(self.0, self.1);
    }
}

/// One task per session.
pub(super) async fn accept_loop(ctx: Arc<Ctx>, l: UnixListener) {
    loop {
        match l.accept().await {
            Ok((s, _)) => {
                let c = ctx.clone();
                ctx.spawn(session(c, s));
            }
            Err(e) => {
                log(&format!("connector-ctl.sock: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn session(ctx: Arc<Ctx>, s: UnixStream) {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let first = match tokio::time::timeout(ANSWER_LIMIT, read_msg(&mut r)).await {
        Ok(Ok(Some(m))) => m,
        _ => return,
    };
    match first {
        CtlMsg::PairWait { .. } => pair_wait(&ctx, r, w).await,
        CtlMsg::ControllersChanged {} => {
            let c = ctx.clone();
            let read = tokio::task::spawn_blocking(move || c.refresh()).await.map_err(anyhow::Error::from).and_then(|r| r);
            // A failed read admits nobody: every live connection is cut off here as well.
            ctx.sever_revoked().await;
            let answer = match read {
                Ok(()) => CtlMsg::Done(true),
                Err(e) => CtlMsg::Error(format!("{e:#}; no laptop is admitted until it reads again")),
            };
            let _ = write_msg(&mut w, &answer).await;
        }
        CtlMsg::Update { to, allow_downgrade, now, confirmed_current } => {
            let answer = update(&ctx, to, allow_downgrade, now, confirmed_current).await.unwrap_or_else(CtlMsg::Error);
            let _ = write_msg(&mut w, &answer).await;
        }
        _ => {
            let _ = write_msg(&mut w, &CtlMsg::Error("unknown request".into())).await;
        }
    }
}

/// Registers the waiter, then relays attempts to the CLI and its answers back until either
/// side ends the session. A pending attempt's answer is dropped with it: a no.
async fn pair_wait(ctx: &Arc<Ctx>, r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) {
    let (tx, mut asks) = mpsc::channel(4);
    let id = ctx.next_conn.fetch_add(1, Ordering::SeqCst);
    let taken = {
        let mut slot = ctx.waiter.lock().unwrap_or_else(|e| e.into_inner());
        let taken = slot.is_some();
        if !taken {
            *slot = Some(Waiter { id, busy: false, tx });
        }
        taken
    };
    if taken {
        let _ = write_msg(&mut w, &CtlMsg::Error("another dat worker pair is waiting".into())).await;
        return;
    }
    let _registered = Registered(ctx, id);
    if write_msg(&mut w, &CtlMsg::Waiting(true)).await.is_err() {
        return;
    }
    // Lines are read in a task of their own: a line read is never cut off by the select.
    let (mut lines, _reader) = read_lines(r);
    // The attempt being asked: its id and where its answer goes. An answer is bound to its
    // attempt, so a `y` meant for a laptop that left never confirms the next one.
    let mut current: Option<(u64, oneshot::Sender<bool>)> = None;
    let mut attempts = 0u64;
    loop {
        let gone = async {
            match current.as_mut() {
                Some((_, a)) => a.closed().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // The attempt ended unanswered: its pairing dropped the receiver.
            _ = gone => {
                let Some((attempt, _)) = current.take() else { continue };
                if write_msg(&mut w, &CtlMsg::PairWithdrawn { attempt }).await.is_err() {
                    break;
                }
            }
            a = asks.recv() => match a {
                Some(ToCli::Pending { controller, fingerprint, answer }) => {
                    if let Some((attempt, _)) = current.take() {
                        if write_msg(&mut w, &CtlMsg::PairWithdrawn { attempt }).await.is_err() {
                            break;
                        }
                    }
                    attempts += 1;
                    current = Some((attempts, answer));
                    if write_msg(&mut w, &CtlMsg::PairPending { attempt: attempts, controller, fingerprint }).await.is_err() {
                        break;
                    }
                }
                Some(ToCli::Paired { controller, note }) => {
                    // Free before the CLI hears it, so its next `dat worker pair` finds no waiter.
                    clear(ctx, id);
                    let _ = write_msg(&mut w, &CtlMsg::Paired { controller, note }).await;
                    break;
                }
                None => break,
            },
            m = lines.recv() => match m {
                Some(Ok(Some(CtlMsg::PairConfirm { attempt, yes }))) => {
                    if current.as_ref().is_some_and(|(id, _)| *id == attempt) {
                        if let Some((_, a)) = current.take() {
                            let _ = a.send(yes);
                        }
                    }
                }
                _ => break,
            },
        }
    }
}

/// Aborts the task when dropped (the connector stopped mid-session).
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
