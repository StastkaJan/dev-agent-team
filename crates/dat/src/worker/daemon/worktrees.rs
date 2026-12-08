use super::*;

/// Staged files of a key with no box, untouched this long, go at the next reap.
const STAGED_STALE: Duration = Duration::from_secs(3600);
/// Staged files and box file copies of a key with no box container, untouched this long, go
/// at the daemon's hourly cleanup, whoever owns the key: a laptop that never comes back sends
/// no reap, and every other laptop's reap keeps its keys.
const FILES_ORPHANED: Duration = Duration::from_secs(24 * 3600);

impl Daemon {
    /// The laptop names worktrees by path; only a run's own may be touched: a real directory
    /// right in `data/worktrees`, named by a box key (`key`, when the op names one too), of
    /// a run no other laptop owns. Anything below one is the agent's to plant symlinks in.
    pub(super) async fn own_worktree(&self, wt: &Path, key: Option<&str>, client: &str) -> Result<String> {
        let not = || format!("{} is not a worktree of this worker", wt.display());
        let plain = wt.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        let up = |p: &Path, n: usize| -> Option<PathBuf> { p.ancestors().nth(n).map(Path::to_path_buf) };
        let in_worktrees = |p: Option<PathBuf>| p.is_some_and(|p| self.worktrees.contains(&p));
        let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        // `data/worktrees/<key>`, or a peer's: `data/worktrees/peers/<repo>/<key>`.
        let peer = plain && wt.parent().and_then(Path::file_name).and_then(|n| n.to_str()).is_some_and(crate::peers::name_ok)
            && wt.ancestors().nth(2).and_then(Path::file_name).is_some_and(|n| n == "peers")
            && in_worktrees(up(wt, 3));
        ensure!(plain && (peer || in_worktrees(wt.parent().map(Path::to_path_buf))), not());
        let name = wt.file_name().and_then(|n| n.to_str()).filter(|n| crate::stack::valid_key(n) && *n != "chat").ok_or_else(|| anyhow!(not()))?;
        ensure!(real_dir(wt) && (!peer || [1, 2].iter().all(|n| up(wt, *n).is_some_and(|p| real_dir(&p)))), not());
        if let Some(k) = key {
            ensure!(k == name, "{} is not the worktree of {k}", wt.display());
        }
        self.claim(name, client).await?;
        Ok(name.to_string())
    }

    /// Waits for `key`'s turn; agent jobs and gates on one worktree run one after the other.
    pub(super) async fn turn(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self.turns.lock().unwrap().entry(key.to_string()).or_default().clone();
        lock.lock_owned().await
    }

    /// `key`'s staged files are written (`box_files`, which holds the key's turn too) or removed
    /// (teardown, forget, reap) under this lock, so a removal never lands before a racing
    /// shipment's rename. Removals don't take the turn: that would wait behind a running job.
    /// The lock lives in `files::staging_lock`, by staging dir, so a worker box's
    /// `stack::ensure` copies the staged files under it too.
    pub(super) async fn staging_lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        crate::worker::files::staging_lock(&self.root.join("data/worker/files").join(key)).await
    }

    /// Drops `key`'s staged files (spec §6.1: they go with the box).
    pub(super) async fn drop_staged(&self, key: &str) {
        let _staging = self.staging_lock(key).await;
        crate::worker::files::remove_staged(&self.root, key);
    }

    /// Staged files no box was made from: keys this reap doesn't keep, without a box dir,
    /// untouched for `STAGED_STALE` (a shipment the gate then refused, or a run that ended).
    pub(super) async fn drop_stale_staged(&self, keep: &[String]) {
        // The primary's staging and the key's peer staging: stale when none of them is fresh.
        let stale = |key: &str| {
            let dirs = ["data/worker/files", "data/worker/files-peers"].map(|d| self.root.join(d).join(key));
            let old = dirs.iter().filter_map(|d| std::fs::symlink_metadata(d).and_then(|m| m.modified()).ok())
                .all(|t| t.elapsed().is_ok_and(|age| age >= STAGED_STALE));
            old && !self.root.join("data/boxes").join(key).exists()
        };
        let mut keys: Vec<String> = ["data/worker/files", "data/worker/files-peers"].iter()
            .flat_map(|d| std::fs::read_dir(self.root.join(d)).into_iter().flatten().flatten())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|k| crate::stack::valid_key(k) && !keep.contains(k))
            .collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let _staging = self.staging_lock(&key).await;
            if stale(&key) {
                crate::worker::files::remove_staged(&self.root, &key);
            }
        }
    }

    /// `FILES_ORPHANED` staged files and box file copies (`data/boxes/<key>/files`) of keys
    /// without a container in `live` and whose turn is free (no job, gate or shipment of the key
    /// runs), under the key's staging lock. Ownership doesn't count: staging is sent again
    /// before every gate, and copies are only read by a box that exists.
    pub(super) async fn drop_orphaned_files(&self, live: &[String]) {
        let old = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= FILES_ORPHANED));
        let names = |dir: &str| -> Vec<String> {
            std::fs::read_dir(self.root.join(dir)).into_iter().flatten().flatten()
                .filter_map(|e| e.file_name().to_str().map(String::from)).collect()
        };
        let mut keys = names("data/worker/files");
        keys.extend(names("data/worker/files-peers"));
        keys.extend(names("data/boxes"));
        keys.sort();
        keys.dedup();
        for key in keys.into_iter().filter(|k| crate::stack::valid_key(k) && !live.contains(k)) {
            let lock = self.turns.lock().unwrap().entry(key.clone()).or_default().clone();
            let Ok(_turn) = lock.try_lock_owned() else { continue };
            let _staging = self.staging_lock(&key).await;
            for dir in [self.root.join("data/worker/files").join(&key), self.root.join("data/worker/files-peers").join(&key),
                self.root.join("data/boxes").join(&key).join("files"), self.root.join("data/boxes").join(&key).join("files-peers")] {
                if old(&dir) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }

    fn owners_dir(&self) -> PathBuf {
        self.root.join("data/worker/owners")
    }

    fn owner_of(&self, key: &str) -> Option<String> {
        std::fs::read_to_string(self.owners_dir().join(key)).ok()
    }

    fn check_owner_locked(&self, key: &str, client: &str) -> Result<()> {
        if let Some(o) = self.owner_of(key) {
            ensure!(o == client, "box/run {key} belongs to another laptop");
        }
        Ok(())
    }

    /// Makes `client` the owner of `key` unless another client is.
    pub(super) async fn claim(&self, key: &str, client: &str) -> Result<()> {
        let _one = self.owners_lock.lock().await;
        self.check_owner_locked(key, client)?;
        if self.owner_of(key).is_none() {
            std::fs::create_dir_all(self.owners_dir())?;
            std::fs::write(self.owners_dir().join(key), client)?;
        }
        Ok(())
    }

    fn worktree_exists(&self, key: &str) -> bool {
        std::fs::symlink_metadata(self.root.join("data/worktrees").join(key)).is_ok()
    }

    /// Frees `key` if `client` owns it; with `always` false only once its worktree is gone.
    pub(super) async fn release(&self, key: &str, client: &str, always: bool) {
        let _one = self.owners_lock.lock().await;
        self.release_locked(key, client, always);
    }

    pub(super) fn release_locked(&self, key: &str, client: &str, always: bool) {
        if self.owner_of(key).as_deref() == Some(client) && (always || !self.worktree_exists(key)) {
            let _ = std::fs::remove_file(self.owners_dir().join(key));
        }
    }

    /// `data/jobs/<job>` is the laptop's that used it first (its `.owner` file).
    pub(super) fn claim_job(&self, job: &str, client: &str) -> Result<()> {
        let _one = self.jobs_lock.lock().unwrap();
        let dir = self.root.join("data/jobs").join(job);
        if let Ok(o) = std::fs::read_to_string(dir.join(".owner")) {
            ensure!(o == client, "job {job} belongs to another laptop");
            return Ok(());
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".owner"), client)?;
        Ok(())
    }

    /// Box key → the client that started it.
    pub(super) fn owners(&self) -> Vec<(String, String)> {
        std::fs::read_dir(self.owners_dir()).into_iter().flatten().flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), std::fs::read_to_string(e.path()).ok()?)))
            .collect()
    }

    /// Agent jobs running here, every laptop's, and those of `client`'s.
    /// Agent jobs running, `client`'s among them, and the tmux sessions of `client`'s.
    pub(super) fn job_counts(&self, client: &str) -> (usize, usize, Vec<String>) {
        let ids: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let (mut all, mut mine, mut sessions) = (0, 0, vec![]);
        for id in ids {
            let Ok(meta) = self.ops.meta(&id) else { continue };
            if meta.op != "agent_job" {
                continue;
            }
            all += 1;
            let owner = |j: &String| std::fs::read_to_string(self.root.join("data/jobs").join(j).join(".owner")).ok();
            if meta.job.as_ref().and_then(owner).is_some_and(|o| o == client) {
                mine += 1;
                sessions.extend(meta.session);
            }
        }
        sessions.sort();
        (all, mine, sessions)
    }
}
