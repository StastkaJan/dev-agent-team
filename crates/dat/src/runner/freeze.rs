use super::*;

/// Time limits of the box freeze around an agent start.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FreezeLimits {
    /// Each `docker inspect`, `pause` and `rm`.
    pub call: std::time::Duration,
    /// The agent container's create and start, while the box is frozen.
    pub start: std::time::Duration,
    /// The synchronous `docker unpause` of a dropped freeze.
    pub unpause: std::time::Duration,
    /// Pulling a missing agent image, before anything is frozen.
    pub pull: std::time::Duration,
}

pub(crate) const FREEZE: FreezeLimits = FreezeLimits {
    call: std::time::Duration::from_secs(15),
    start: std::time::Duration::from_secs(30),
    unpause: std::time::Duration::from_secs(30),
    pull: std::time::Duration::from_secs(15 * 60),
};

/// `docker inspect` format of a box: running, paused, and the dat root that started it.
/// The root columns are `<id>\t<path>` (`root_match_columns`).
pub(crate) const BOX_STATE: &str = "{{.State.Running}} {{.State.Paused}} {{index .Config.Labels \"dat.root-id\"}}\t{{index .Config.Labels \"dat.root\"}}";

/// Boxes a `BoxFreeze` of this process holds paused (armed before the pause, cleared once the
/// unpause ran, whatever it answered). `thaw_stranded` leaves these alone.
pub(crate) static ACTIVE_FREEZES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// A box's root labels (`root_match_columns`) are `root`'s, or it has none (a box from before
/// the label, when there was only one root).
fn root_label_is(cols: &str, root: &str) -> bool {
    root_match_columns(Path::new(root), cols) != RootMatch::Theirs
}

/// Unpauses this root's paused boxes that no freeze of this process holds: frozen by a dat
/// that crashed or was killed mid-freeze, or by a `docker pause` the daemon handled after its
/// freeze had already given up and unpaused. Returns the boxes it thawed. Sync, each docker
/// call bounded.
/// `unlabelled`: boxes without root labels count as this root's (a worker daemon passes false:
/// it never touches those).
pub fn thaw_stranded(root: &Path, unlabelled: bool) -> Vec<String> {
    thaw_stranded_with("docker", root, unlabelled, FREEZE.call)
}

pub(crate) fn thaw_stranded_with(docker: &str, root: &Path, unlabelled: bool, limit: std::time::Duration) -> Vec<String> {
    let format = format!("{{{{.Names}}}}\t{PS_ROOT_COLUMNS}");
    let Some((st, out)) = docker_output_sync(docker, &["ps", "--filter", "label=dat.box", "--filter", "status=paused",
        "--format", &format], limit) else { return vec![] };
    if !st.success() {
        return vec![];
    }
    let mut thawed = vec![];
    for line in out.lines() {
        let (name, cols) = line.split_once('\t').unwrap_or((line, ""));
        let ours = match root_match_columns(root, cols) {
            RootMatch::Ours => true,
            RootMatch::Theirs => false,
            RootMatch::Unlabelled => unlabelled,
        };
        if !name.starts_with("dat-box-") || !ours || ACTIVE_FREEZES.lock().unwrap().contains(name) {
            continue;
        }
        if docker_output_sync(docker, &["unpause", name], limit).is_some_and(|(st, _)| st.success()) {
            thawed.push(name.to_string());
        }
    }
    thawed
}

struct BoxState {
    running: bool,
    paused: bool,
    /// Started by this dat root: its `dat.root` label, or none (a box from before the label).
    ours: bool,
}

/// `None`: no such box.
async fn box_state(docker: &str, name: &str, root: &str, limit: std::time::Duration) -> Result<Option<BoxState>> {
    let out = docker_call(docker, &["inspect", "-f", BOX_STATE, name], limit).await?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.trim().splitn(3, ' ');
    let (running, paused) = (it.next() == Some("true"), it.next() == Some("true"));
    // No label: the box predates it, when there was only one root, so it is this root's.
    let ours = root_label_is(it.next().unwrap_or_default(), root);
    Ok(Some(BoxState { running, paused, ours }))
}

/// Whether `image` is on this machine (run preflight, ADR 0032).
pub(crate) async fn image_present(image: &str) -> Result<bool> {
    Ok(docker_call("docker", &["image", "inspect", image], FREEZE.call).await?.status.success())
}

/// Pulls `image` unless it is here, so a slow pull never happens while a box is frozen.
pub(super) async fn ensure_image(docker: &str, image: &str, limits: FreezeLimits) -> Result<()> {
    anyhow::ensure!(!image.starts_with('-') && !image.chars().any(char::is_whitespace), "agent image {image:?} is not an image name");
    if docker_call(docker, &["image", "inspect", image], limits.call).await?.status.success() {
        return Ok(());
    }
    // A failed pull is the registry's or the network's fault (ADR 0029): retried, not escalated.
    if !docker_call(docker, &["pull", image], limits.pull).await?.status.success() {
        return Err(crate::net::Offline(format!("docker pull {image} failed")).into());
    }
    Ok(())
}

/// The run's box (`dat-box-<key>`, the worktree's name), paused while an agent container is
/// created: the box mounts the worktree read-write, and a process in it could otherwise swap a
/// workspace path for a symlink between `check_workspace` and docker resolving the bind
/// source. Armed before `docker pause` runs; dropping it unpauses (synchronously, bounded), so
/// an error, panic, hang or cancel never leaves the box frozen.
pub(crate) struct BoxFreeze {
    pub(crate) docker: String,
    pub(crate) paused: Option<String>,
    pub(crate) unpause_limit: std::time::Duration,
}

impl BoxFreeze {
    pub(super) fn none(docker: &str, limits: FreezeLimits) -> Self {
        Self { docker: docker.into(), paused: None, unpause_limit: limits.unpause }
    }

    /// Pauses `name` if it is running, not paused already, and this root's (`root`: the
    /// `dat.root` label value); two roots sharing one Docker never freeze each other's boxes.
    pub(super) async fn pause(docker: &str, name: &str, root: &str, limits: FreezeLimits) -> Result<Self> {
        let mut f = Self::none(docker, limits);
        match box_state(docker, name, root, limits.call).await? {
            Some(s) if s.running && !s.paused && s.ours => {}
            _ => return Ok(f),
        }
        // Armed first: a cancel or timeout in the middle of the pause still unpauses (an
        // unpause of a box that isn't paused is harmless).
        f.paused = Some(name.into());
        ACTIVE_FREEZES.lock().unwrap().insert(name.into());
        if !docker_call(docker, &["pause", name], limits.call).await?.status.success() {
            match box_state(docker, name, root, limits.call).await? {
                Some(s) if s.paused => {} // frozen all the same
                Some(s) if s.running => anyhow::bail!("docker pause {name} failed: the run's box can't be frozen while the agent starts"),
                _ => f.disarm(), // gone
            }
        }
        Ok(f)
    }

    fn disarm(&mut self) {
        if let Some(name) = self.paused.take() {
            ACTIVE_FREEZES.lock().unwrap().remove(&name);
        }
    }

    /// Unpauses, then drops the box from `ACTIVE_FREEZES` even if docker answered "not
    /// paused": a pause the daemon handles after this is thawed by the next `thaw_stranded`.
    pub(crate) fn unpause(&mut self) {
        if let Some(name) = self.paused.take() {
            docker_call_sync(&self.docker, &["unpause", &name], self.unpause_limit);
            ACTIVE_FREEZES.lock().unwrap().remove(&name);
        }
    }
}

impl Drop for BoxFreeze {
    fn drop(&mut self) {
        self.unpause();
    }
}

/// An agent's `docker run` until its container runs. Dropped before that (a cancel), it
/// removes the container and waits for the process, retrying the removal once it is gone;
/// it is declared after the `BoxFreeze`, so all of this happens before the box thaws.
pub(super) struct Starting<'a> {
    pub(super) docker: &'a str,
    pub(super) name: &'a str,
    pub(super) proc: Option<Proc>,
    pub(super) limit: std::time::Duration,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        let Some(mut proc) = self.proc.take() else { return };
        docker_call_sync(self.docker, &["rm", "-f", self.name], self.limit);
        let until = std::time::Instant::now() + self.limit;
        while !proc.exited() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        proc.kill_now();
        docker_call_sync(self.docker, &["rm", "-f", self.name], self.limit);
    }
}

/// Waits until `container` runs or ended (its mounts are resolved then) or the `docker run`
/// process is gone (true), or `limit` passed (false). The deadline bounds every poll too.
pub(super) async fn wait_started(docker: &str, container: &str, child: &mut Proc, limit: std::time::Duration) -> bool {
    let until = std::time::Instant::now() + limit;
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        let out = docker_call(docker, &["inspect", "-f", "{{.State.Status}}", container], left).await;
        if out.is_ok_and(|o| matches!(String::from_utf8_lossy(&o.stdout).trim(), "running" | "paused" | "exited" | "dead"))
            || child.exited()
        {
            return true;
        }
        tokio::time::sleep(left.min(std::time::Duration::from_millis(100))).await;
    }
}
