//! PTY attachments: a `tmux attach-session` child on a pty. A reader thread forwards output and
//! stalls while MAX_QUEUED chunks are unsent (backpressure: tmux then stops writing to this
//! client and redraws later); a writer thread feeds input.
use anyhow::{anyhow, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// Output chunks that may sit unsent; past this the reader waits for `sent_one`.
/// Also the input queue: past that, input is refused as "lagging".
pub const MAX_QUEUED: usize = 64;
pub(crate) const CHUNK: usize = 32 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum TermOut {
    Data(u32, Vec<u8>),
    /// "exited": the attach client ended (the session was killed or ended).
    Ended(u32, &'static str),
}

/// Output chunks sent to the loop but not yet sent on; `closing` releases a waiting reader.
#[derive(Default)]
struct Flow {
    queued: usize,
    closing: bool,
}

type Gate = Arc<(Mutex<Flow>, Condvar)>;

fn lock(g: &Gate) -> std::sync::MutexGuard<'_, Flow> {
    g.0.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Attachment {
    master: Box<dyn MasterPty + Send>,
    /// Input for the writer thread, so a pty that stops reading never blocks the caller.
    input: SyncSender<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    flow: Gate,
    _reader: std::thread::JoinHandle<()>,
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl Attachment {
    pub fn spawn(
        argv: &[String],
        cols: u16,
        rows: u16,
        session: u32,
        out: UnboundedSender<TermOut>,
    ) -> Result<Attachment> {
        let (prog, args) = argv.split_first().ok_or_else(|| anyhow!("empty argv"))?;
        let pair = native_pty_system().openpty(size(cols, rows))?;
        let mut cmd = CommandBuilder::new(prog);
        cmd.args(args);
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let (input, inbox) = sync_channel::<Vec<u8>>(MAX_QUEUED);
        std::thread::spawn(move || {
            // Ends when the Attachment drops its sender or the pty is gone.
            while let Ok(data) = inbox.recv() {
                if writer
                    .write_all(&data)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    return;
                }
            }
        });
        let flow: Gate = Arc::default();
        let f = flow.clone();
        let handle = std::thread::spawn(move || {
            let mut buf = vec![0u8; CHUNK];
            loop {
                {
                    // Backpressure: don't read more until the loop has caught up.
                    let mut st = lock(&f);
                    while st.queued >= MAX_QUEUED && !st.closing {
                        st = f.1.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    if st.closing {
                        return;
                    }
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = out.send(TermOut::Ended(session, "exited"));
                        return;
                    }
                    Ok(n) => {
                        lock(&f).queued += 1;
                        if out.send(TermOut::Data(session, buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Attachment {
            master: pair.master,
            input,
            child,
            flow,
            _reader: handle,
        })
    }

    /// Queue input for the pty without blocking. Fails when MAX_QUEUED chunks are waiting
    /// ("lagging": the caller drops the attachment) or the writer is gone ("exited"). Input
    /// can't wait like output does: the caller is the connection loop.
    pub fn write(&self, data: Vec<u8>) -> Result<(), &'static str> {
        self.input.try_send(data).map_err(|e| match e {
            TrySendError::Full(_) => "lagging",
            TrySendError::Disconnected(_) => "exited",
        })
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.master.resize(size(cols, rows))?;
        Ok(())
    }

    /// The connection loop calls this after sending one Data chunk; a stalled reader resumes.
    pub fn sent_one(&self) {
        let mut st = lock(&self.flow);
        st.queued = st.queued.saturating_sub(1);
        drop(st);
        self.flow.1.notify_one();
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        // Release a reader stalled on backpressure; killing the tmux client closes the slave
        // side, which ends one blocked in read.
        lock(&self.flow).closing = true;
        self.flow.1.notify_all();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::term::{stop_test_server, test_socket, Tmux};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    struct Guard {
        tmux: Tmux,
        _dir: tempfile::TempDir,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            stop_test_server(&self.tmux);
        }
    }
    fn guard() -> Guard {
        let dir = tempfile::tempdir().unwrap();
        let tmux = Tmux::new(&test_socket(), dir.path()).unwrap();
        Guard { tmux, _dir: dir }
    }
    macro_rules! need_tmux {
        () => {
            if !Tmux::available() {
                eprintln!("skipping: tmux not available");
                return;
            }
        };
    }

    fn new_sh(g: &Guard) -> (String, Vec<String>) {
        let id = g
            .tmux
            .create(std::env::temp_dir().as_path(), Some("sh"), None)
            .unwrap();
        let argv = g.tmux.attach_argv(&id).unwrap();
        (id, argv)
    }

    /// Reads until `pred` holds on the accumulated output, or the session ends, or 5 s pass.
    fn read_until(
        rx: &mut UnboundedReceiver<TermOut>,
        pred: impl Fn(&str) -> bool,
    ) -> (String, Option<&'static str>) {
        let end = Instant::now() + Duration::from_secs(5);
        let mut acc = String::new();
        while Instant::now() < end {
            match rx.try_recv() {
                Ok(TermOut::Data(_, d)) => {
                    acc.push_str(&String::from_utf8_lossy(&d));
                    if pred(&acc) {
                        return (acc, None);
                    }
                }
                Ok(TermOut::Ended(_, why)) => return (acc, Some(why)),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        (acc, None)
    }

    #[test]
    fn echo_roundtrip() {
        need_tmux!();
        let g = guard();
        let (_, argv) = new_sh(&g);
        let (tx, mut rx) = unbounded_channel();
        let a = Attachment::spawn(&argv, 80, 24, 1, tx).unwrap();
        a.write(b"echo hi-$((1+1))\n".to_vec()).unwrap();
        let (acc, _) = read_until(&mut rx, |s| s.contains("hi-2"));
        assert!(acc.contains("hi-2"), "{acc:?}");
    }

    #[test]
    fn resize_reaches_the_shell() {
        need_tmux!();
        let g = guard();
        let (_, argv) = new_sh(&g);
        let (tx, mut rx) = unbounded_channel();
        let a = Attachment::spawn(&argv, 80, 24, 1, tx).unwrap();
        a.resize(100, 30).unwrap();
        // The shell may not have seen the new size yet: ask again until it has (5 s at most).
        let end = Instant::now() + Duration::from_secs(5);
        let mut acc = String::new();
        while !acc.contains("30 100") && Instant::now() < end {
            a.write(b"stty size\n".to_vec()).unwrap();
            let until = Instant::now() + Duration::from_millis(300);
            while !acc.contains("30 100") && Instant::now() < until {
                match rx.try_recv() {
                    Ok(TermOut::Data(_, d)) => acc.push_str(&String::from_utf8_lossy(&d)),
                    Ok(TermOut::Ended(..)) => panic!("ended: {acc:?}"),
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        }
        assert!(acc.contains("30 100"), "{acc:?}");
    }

    #[test]
    fn kill_session_ends_exited() {
        need_tmux!();
        let g = guard();
        let (id, argv) = new_sh(&g);
        let (tx, mut rx) = unbounded_channel();
        let _a = Attachment::spawn(&argv, 80, 24, 7, tx).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        g.tmux.kill(&id).unwrap();
        let (_, why) = read_until(&mut rx, |_| false);
        assert_eq!(why, Some("exited"));
    }

    #[test]
    fn a_slow_consumer_stalls_the_reader_then_it_resumes() {
        need_tmux!();
        let g = guard();
        let (_, argv) = new_sh(&g);
        let (tx, mut rx) = unbounded_channel();
        let a = Attachment::spawn(&argv, 80, 24, 1, tx).unwrap();
        a.write(b"yes\n".to_vec()).unwrap();
        // Nothing calls sent_one: the reader stops at MAX_QUEUED, with no Ended.
        let drain = |rx: &mut UnboundedReceiver<TermOut>| {
            let mut n = 0;
            while let Ok(o) = rx.try_recv() {
                assert!(matches!(o, TermOut::Data(..)), "{o:?}");
                n += 1;
            }
            n
        };
        let end = Instant::now() + Duration::from_secs(5);
        let mut queued = 0;
        while queued < MAX_QUEUED && Instant::now() < end {
            queued += drain(&mut rx);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(queued, MAX_QUEUED);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(drain(&mut rx), 0, "stalled");
        for _ in 0..10 {
            a.sent_one();
        }
        let end = Instant::now() + Duration::from_secs(3);
        let mut more = 0;
        while more < 10 && Instant::now() < end {
            more += drain(&mut rx);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(more, 10, "output resumes, ten chunks at a time");
        // Dropping during a stall doesn't hang.
        let t = Instant::now();
        drop(a);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn drop_detaches_and_leaves_the_session() {
        need_tmux!();
        let g = guard();
        let (id, argv) = new_sh(&g);
        let (tx, _rx) = unbounded_channel();
        let a = Attachment::spawn(&argv, 80, 24, 1, tx).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(g.tmux.list().unwrap()[0].attached, 1);
        let t = Instant::now();
        drop(a);
        assert!(t.elapsed() < Duration::from_secs(3));
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let l = g.tmux.list().unwrap();
            if l.len() == 1 && l[0].id == id && l[0].attached == 0 {
                break;
            }
            assert!(Instant::now() < end, "{l:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
