//! Host-side logic behind the app's commands, shared by the desktop app and `dat remote`.

#[cfg(any(test, feature = "testing"))]
pub mod testing;

mod db;
pub use db::*;
mod job;
pub use job::*;
mod cli;
pub use cli::Connection;
mod review;
pub use review::*;
mod watch;
pub use watch::*;

use std::path::{Path, PathBuf};
use std::time::Duration;

/// One dat root on this machine, and the `dat` binary that serves it.
pub struct Host {
    pub root: PathBuf,
    pub bin: PathBuf,
}

impl Host {
    /// Bundle root: DAT_ROOT, else ~/.local/share/dev-agent-team for a deb/rpm install, else
    /// the checkout this binary sits in (target/release/…), else the checkout it was built from.
    pub fn detect() -> Host {
        let root = std::env::var_os("DAT_ROOT").map(PathBuf::from)
            .or_else(dat_core::install::installed_root)
            .or_else(|| std::env::current_exe().ok()?.ancestors().find(|d| d.join("profiles/default/profile.yaml").is_file()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")));
        Host::new(root)
    }

    pub fn new(root: PathBuf) -> Host {
        let bin = dat_bin(&root);
        Host { root, bin }
    }

    pub fn with_bin(root: PathBuf, bin: PathBuf) -> Host {
        Host { root, bin }
    }

    pub fn open(&self) -> Result<rusqlite::Connection, String> {
        let path = self.root.join("data/state.db");
        let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("{}: {e} (has `dat serve` run yet?)", path.display()))?;
        c.busy_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
        Ok(c)
    }

    /// Run the orchestrator CLI; it holds the tracker credentials, the app doesn't.
    pub async fn dat(&self, args: Vec<String>) -> Result<String, String> {
        self.dat_input(args, None).await
    }

    pub async fn dat_input(&self, args: Vec<String>, input: Option<String>) -> Result<String, String> {
        let (root, bin) = (self.root.clone(), self.bin.clone());
        let writes_settings = input.is_some() && args.first().is_some_and(|a| a == "settings");
        let out = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            use std::process::{Command, Stdio};
            static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = if writes_settings { Some(SETTINGS_WRITE.lock().unwrap()) } else { None };
            let mut child = Command::new(bin).arg("--root").arg(root).args(args)
                .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
                .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
            if let Some(input) = input {
                child.stdin.take().unwrap().write_all(input.as_bytes())?;
            }
            child.wait_with_output()
        }).await.map_err(|e| e.to_string())?.map_err(|e: std::io::Error| e.to_string())?;
        if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).into_owned()) }
        else { Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("Error: ").to_string()) }
    }

    /// `dat` whose stdout is one JSON value.
    pub async fn dat_json(&self, args: Vec<String>) -> Result<serde_json::Value, String> {
        serde_json::from_str(&self.dat(args).await?).map_err(|e| e.to_string())
    }

    /// DAT_PROFILE, else config/active_profile, else `default`.
    pub fn active_profile(&self) -> String {
        std::env::var("DAT_PROFILE").ok().filter(|p| !p.is_empty())
            .or_else(|| std::fs::read_to_string(self.root.join("config/active_profile")).ok())
            .unwrap_or_else(|| "default".into())
            .trim().to_string()
    }
}

fn dat_bin(root: &Path) -> PathBuf {
    // DAT_BIN: this app's own dat when it runs on another checkout's data root (whose
    // target/release/dat may be an older build without the commands this app calls).
    if let Some(p) = std::env::var_os("DAT_BIN").map(PathBuf::from).filter(|p| p.exists()) {
        return p;
    }
    // A deb/rpm install puts dat next to dat-app in /usr/bin.
    let sibling = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat")));
    ["target/release/dat", "target/debug/dat"].iter().map(|p| root.join(p)).chain(sibling)
        .find(|p| p.exists()).unwrap_or_else(|| PathBuf::from("dat"))
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use testing::TestHost;

    #[test]
    fn a_missing_db_says_serve_has_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = Host::with_bin(dir.path().into(), "dat".into()).open().unwrap_err();
        assert!(e.contains("has `dat serve` run yet?"), "{e}");
    }

    #[tokio::test]
    async fn dat_gets_the_root_and_args_and_reports_stderr() {
        let t = TestHost::new();
        // Each arg is printed NUL-terminated, so its boundaries show.
        t.fake_dat(&format!(r#"[ "$1" = --root ] && [ "$2" = '{}' ] || exit 9; shift 2
if [ "$1" = fail ]; then echo "Error: nope" >&2; exit 1; fi
if [ "$1" = stdin ]; then cat; exit 0; fi
if [ "$1" = json ]; then echo 1; exit 0; fi
for a in "$@"; do printf '%s\0' "$a"; done"#, t.dir.path().display()));
        let out = t.host.dat(vec!["a".into(), "b c".into(), "d\ne".into(), "".into()]).await.unwrap();
        assert_eq!(out.split_terminator('\0').collect::<Vec<_>>(), ["a", "b c", "d\ne", ""]);
        assert_eq!(t.host.dat(vec!["fail".into()]).await.unwrap_err(), "nope");
        assert_eq!(t.host.dat_input(vec!["stdin".into()], Some("hi".into())).await.unwrap(), "hi");
        assert_eq!(t.host.dat_json(vec!["json".into()]).await.unwrap(), serde_json::json!(1));
    }

    #[test]
    fn active_profile_comes_from_the_root() {
        let t = TestHost::new();
        assert_eq!(t.host.active_profile(), "default");
        std::fs::create_dir_all(t.dir.path().join("config")).unwrap();
        std::fs::write(t.dir.path().join("config/active_profile"), "e2e\n").unwrap();
        assert_eq!(t.host.active_profile(), "e2e");
    }
}
