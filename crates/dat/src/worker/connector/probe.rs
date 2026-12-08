use super::*;

/// What the daemon of a root says on daemon.sock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DaemonSeen {
    /// Nothing answers there.
    Absent,
    /// It answered `hello` with this protocol version and release (`None`: a dev build, or a daemon older than R2c).
    Speaks(u32, Option<String>),
    /// Something answered, but with no version (an error, or nothing within 2 s).
    Unclear,
}

/// Asks daemon.sock's `hello` which protocol (and release) the running daemon speaks.
pub(crate) async fn probe_daemon(root: &Path) -> DaemonSeen {
    let Ok(sock) = UnixStream::connect(crate::worker::daemon::socket_path(root)).await else { return DaemonSeen::Absent };
    let asked = tokio::time::timeout(Duration::from_secs(2), async move {
        let (r, mut w) = sock.into_split();
        proto::write_msg(&mut w, &Msg::hello("dat-worker-connector")).await.ok()?;
        let mut r = tokio::io::BufReader::new(r);
        let proto::Line::Text(l) = proto::read_line_capped(&mut r, JSON_CAP).await.ok()? else { return None };
        match proto::decode(&l).ok()? {
            Msg::Ok(v) => {
                let version = v["version"].as_u64().and_then(|n| u32::try_from(n).ok())?;
                Some((version, v["release"].as_str().map(String::from)))
            }
            _ => None,
        }
    })
    .await;
    match asked {
        Ok(Some((v, release))) => DaemonSeen::Speaks(v, release),
        _ => DaemonSeen::Unclear,
    }
}

/// How to get a daemon this connector can serve beside: never done for the owner, because a
/// restart ends the daemon's running jobs.
pub(super) const RESTART_DAEMON: &str = "restart it when no job runs: `systemctl --user restart dat-worker` (check `dat worker status` from the laptop first)";

/// Why the running daemon can't take this connector, if it can't.
pub(crate) fn incompatible(seen: &DaemonSeen) -> Option<String> {
    match seen {
        DaemonSeen::Speaks(v, _) if *v != proto::VERSION => {
            let age = if *v < proto::VERSION { "an older" } else { "a newer" };
            Some(format!("{age} dat worker daemon is running for this root (protocol {v}, this connector speaks {}); {RESTART_DAEMON}", proto::VERSION))
        }
        _ => None,
    }
}
