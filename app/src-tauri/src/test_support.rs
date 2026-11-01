//! Helpers for the terminal tests, shared by the unit tests and the integration tests (which
//! enable the `test-support` feature through the dev-dependency on this crate).

use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// What a recording `send` saw.
pub type Seen = Arc<Mutex<Vec<Value>>>;

/// A `send` (as `Terms::attach` takes it) that records every message and delivers.
pub fn recorder() -> (Seen, impl Fn(Value) -> bool + Send + 'static) {
    let seen = Seen::default();
    let s = seen.clone();
    (seen, move |v| {
        s.lock().unwrap().push(v);
        true
    })
}

/// A recording `send` that also reports when `{closed}` went out.
pub fn closing() -> (
    Seen,
    tokio::sync::oneshot::Receiver<()>,
    impl Fn(Value) -> bool + Send + 'static,
) {
    let (seen, send) = recorder();
    let (done_tx, done) = tokio::sync::oneshot::channel();
    let done_tx = Mutex::new(Some(done_tx));
    (seen, done, move |v: Value| {
        let closed = v.get("closed").is_some();
        let r = send(v);
        if closed {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        r
    })
}

/// A tmux server on its own socket (never the user's or `-L dat`), stopped and its socket
/// file removed on drop.
pub struct Tmux(pub String);

impl Tmux {
    pub fn new() -> Tmux {
        static N: AtomicU32 = AtomicU32::new(0);
        Tmux(format!(
            "dat-test-app-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ))
    }

    pub fn run(&self, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("tmux")
            .arg("-L")
            .arg(&self.0)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl Default for Tmux {
    fn default() -> Tmux {
        Tmux::new()
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self
            .run(&["display-message", "-p", "#{socket_path}"])
            .map(PathBuf::from);
        self.run(&["kill-server"]);
        // tmux may leave the file behind when its server exits on its own.
        let usual = std::fs::metadata("/proc/self").ok().map(|m| {
            PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
                .join(format!("tmux-{}", m.uid()))
                .join(&self.0)
        });
        for p in asked.into_iter().chain(usual) {
            if p.file_name().is_some_and(|n| *n == *self.0) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}
