//! connector-ctl.sock: `dat worker pair`'s session with the running connector (spec §5.2).
//! JSON lines, one request per session.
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
    PairPending { controller: String, fingerprint: String },
    /// CLI → connector
    PairConfirm { yes: bool },
    /// connector → CLI: committed
    Paired { controller: String },
    /// CLI → connector (Task 6)
    ControllersChanged {},
    Done(bool),
    Error(String),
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
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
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
            Ok(Ok(Some(CtlMsg::Waiting(true)))) => Ok(PairSession { r, w }),
            Ok(Ok(Some(CtlMsg::Error(e)))) => bail!("{e}"),
            _ => bail!("the connector didn't take the pairing session"),
        }
    }

    /// PairPending, Paired, or None when closed.
    pub async fn next(&mut self) -> Result<Option<CtlMsg>> {
        match read_msg(&mut self.r).await? {
            Some(CtlMsg::Error(e)) => bail!("{e}"),
            m => Ok(m),
        }
    }

    pub async fn confirm(&mut self, yes: bool) -> Result<()> {
        write_msg(&mut self.w, &CtlMsg::PairConfirm { yes }).await
    }
}

/// What a pairing attempt hands the open `pair_wait` session.
pub(super) enum ToCli {
    /// Ask the owner; `answer` gets the y/N (dropped: no answer, a no).
    Pending { controller: String, fingerprint: String, answer: oneshot::Sender<bool> },
    /// The commit is done: say so, and the session ends.
    Paired { controller: String },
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
        // `controllers_changed` is Task 6's, `update` R2's.
        _ => {
            let _ = write_msg(&mut w, &CtlMsg::Error("unknown request".into())).await;
        }
    }
}

/// Registers the waiter, then relays attempts to the CLI and its answers back until either
/// side ends the session. A pending attempt's answer is dropped with it: a no.
async fn pair_wait(ctx: &Arc<Ctx>, mut r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) {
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
    let (lines_tx, mut lines) = mpsc::channel(4);
    let reader = tokio::spawn(async move {
        loop {
            let m = read_msg(&mut r).await;
            let end = !matches!(m, Ok(Some(_)));
            if lines_tx.send(m).await.is_err() || end {
                return;
            }
        }
    });
    let _reader = AbortOnDrop(reader.abort_handle());
    let mut current: Option<oneshot::Sender<bool>> = None;
    loop {
        tokio::select! {
            a = asks.recv() => match a {
                Some(ToCli::Pending { controller, fingerprint, answer }) => {
                    current = Some(answer);
                    if write_msg(&mut w, &CtlMsg::PairPending { controller, fingerprint }).await.is_err() {
                        break;
                    }
                }
                Some(ToCli::Paired { controller }) => {
                    // Free before the CLI hears it, so its next `dat worker pair` finds no waiter.
                    clear(ctx, id);
                    let _ = write_msg(&mut w, &CtlMsg::Paired { controller }).await;
                    break;
                }
                None => break,
            },
            m = lines.recv() => match m {
                Some(Ok(Some(CtlMsg::PairConfirm { yes }))) => {
                    if let Some(a) = current.take() {
                        let _ = a.send(yes);
                    }
                }
                _ => break,
            },
        }
    }
    reader.abort();
    let _ = reader.await;
}

/// Aborts the task when dropped (the connector stopped mid-session).
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
