use super::*;

/// Longest unix socket path `bind` takes (`sun_path` is 108 bytes with its NUL).
pub const MAX_SOCKET_PATH: usize = 107;

/// A new private (0700) directory for job `job_id`'s box shell socket `box.sock`:
/// `<root>/data/jobs/<job_id>.box`, or `<root>/data/b/<random>` when that socket path would be
/// over `MAX_SOCKET_PATH`; an error when both are.
pub fn box_socket_dir(root: &Path, job_id: &str) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let fits = |d: &Path| d.join("box.sock").as_os_str().len() <= MAX_SOCKET_PATH;
    let mut dir = root.join("data/jobs").join(format!("{job_id}.box"));
    if !fits(&dir) {
        dir = root.join("data/b").join(&runner::random_key()?[..8]);
        ensure!(fits(&dir), "the box shell socket path {} is too long for a unix socket (at most {MAX_SOCKET_PATH} bytes): \
            use a shorter dat root (--root)", dir.join("box.sock").display());
    }
    std::fs::create_dir_all(dir.parent().expect("under root"))?;
    // A leftover from a crashed job is replaced.
    if dir.exists() { std::fs::remove_dir_all(&dir)?; }
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// A job's box shell: its gateway, on a socket in a private directory that goes with it.
pub struct BoxShell {
    pub(super) gw: Option<crate::boxshell::Gateway>,
    pub(super) dir: PathBuf,
}

impl BoxShell {
    pub fn sock(&self) -> &Path {
        self.gw.as_ref().expect("open until closed").sock()
    }

    /// `Gateway::shutdown`, then the directory goes.
    pub async fn close(mut self) -> Result<crate::boxshell::Closed> {
        let closed = self.gw.take().expect("closed once").shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
        closed
    }
}

impl Drop for BoxShell {
    fn drop(&mut self) {
        // A cancelled job: the gateway closes itself in the background.
        drop(self.gw.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Closes a job's box shell once its agent is done: `out`, unless the read-only paths could
/// not be put back. Then none of the job's work may stay: the close reset the worktree to HEAD
/// (`boxshell::discard_work`, or left it marked for the next use to retry) and the job fails.
/// For a `glob` role, what the shell put back during the job (each call's restore and the
/// close's) is counted in `out` (S2S-102), so its next job is told (glob layouts spec §5.2).
pub(super) async fn close_shell(shell: BoxShell, out: Result<Outcome>, glob: bool) -> Result<Outcome> {
    let e = match shell.close().await {
        Ok(c) if glob => return out.map(|mut o| { o.restored += c.put_back; o.restored_paths.extend(c.put_back_names); o }),
        Ok(_) => return out,
        Err(e) => e,
    };
    Err(match out {
        Ok(_) => e,
        Err(job) => e.context(format!("the job failed too: {job:#}")),
    })
}
