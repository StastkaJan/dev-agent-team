use super::*;

/// What teardown needs to finish after the container is gone; lives in the box dir until the
/// worktree has verified clean.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct State {
    pub(super) wt: String,
    /// `proxy` boxes only; the key names the box's allowlist file.
    pub(super) proxy_key: Option<String>,
    pub(super) managed: bool,
    /// The box's peers, in setup order (spec §6.6); teardown verifies each worktree.
    pub(super) peers: Vec<StatePeer>,
}

/// A peer as its box recorded it. `sha`: the commit checked out, once refresh knows it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatePeer {
    pub(super) repo: String,
    pub(super) wt: String,
    pub(super) sha: Option<String>,
}

impl State {
    /// The mode the box was made with: a proxy key means `proxy`.
    pub(super) fn network(&self) -> NetworkMode {
        if self.proxy_key.is_some() { NetworkMode::Proxy } else { NetworkMode::Open }
    }
}

pub(super) fn write_state(dir: &Path, s: &State) -> Result<()> {
    let mut v = json!({"wt": s.wt, "managed": s.managed});
    if let Some(k) = &s.proxy_key { v["proxy_key"] = json!(k); }
    if !s.peers.is_empty() {
        v["peers"] = s.peers.iter().map(|p| json!({"repo": p.repo, "wt": p.wt, "sha": p.sha})).collect();
    }
    // Atomic (tmp + fsync + rename): an unreadable state.json blocks the box until fixed by hand.
    let (path, tmp) = (dir.join("state.json"), dir.join("state.json.tmp"));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(v.to_string().as_bytes()).and_then(|()| f.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    if let Ok(d) = std::fs::File::open(dir) { let _ = d.sync_all(); }
    Ok(())
}

/// `Ok(None)`: no state.json. One that exists but can't be read is an error, never "no
/// state": it is the only record of the box's worktrees and allowlist.
pub(super) fn read_state(dir: &Path) -> Result<Option<State>> {
    let path = dir.join("state.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    parse_state(&text).map(Some)
        .with_context(|| format!("{} is unreadable; check the box's worktrees yourself, then fix or remove it", path.display()))
}

fn parse_state(text: &str) -> Option<State> {
    let v: Value = serde_json::from_str(text).ok()?;
    Some(State {
        wt: v["wt"].as_str()?.to_string(),
        proxy_key: v["proxy_key"].as_str().filter(|k| !k.is_empty()).map(String::from),
        managed: v["managed"].as_bool().unwrap_or(false),
        // A peer's name goes into sweep paths and file names: a bad one makes the state unreadable.
        peers: match v.get("peers") {
            None => vec![],
            Some(ps) => ps.as_array()?.iter().map(|p| Some(StatePeer {
                repo: p["repo"].as_str().filter(|r| crate::peers::name_ok(r))?.to_string(),
                wt: p["wt"].as_str()?.to_string(),
                sha: p["sha"].as_str().map(String::from),
            })).collect::<Option<_>>()?,
        },
    })
}
