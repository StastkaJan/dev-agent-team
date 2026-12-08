use super::*;

/// `remote:` in the profile: where `dat remote serve` listens.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Remote {
    pub listen: Vec<String>,
    pub max_terminals: usize,
    /// Also take phones through this relay (`dat remote relay init <url>`).
    pub relay: Option<RelayCfg>,
    /// Folders a claude/codex terminal may open in, besides the dat worktrees: each grants the
    /// agent container read and write access to it and everything below. Absolute or `~/`.
    pub agent_terminal_dirs: Vec<String>,
}

impl Default for Remote {
    fn default() -> Self {
        Remote { listen: vec![], max_terminals: 8, relay: None, agent_terminal_dirs: vec![] }
    }
}

impl Remote {
    /// `agent_terminal_dirs` as paths, `~/` expanded against `home`, and the entries that are
    /// not one, each with why. Those are skipped: a typo stops neither `dat remote serve` nor
    /// every agent terminal.
    pub fn agent_dirs(&self, home: Option<&Path>) -> (Vec<PathBuf>, Vec<String>) {
        let (mut dirs, mut bad) = (vec![], vec![]);
        for d in &self.agent_terminal_dirs {
            // Taken as written, never normalized: `p/link/..` is not `p` when link is a symlink.
            if d.split('/').any(|part| part == "." || part == "..") {
                bad.push(format!("{d:?} (has a `.` or `..` part)"));
                continue;
            }
            match d.strip_prefix("~/") {
                Some(rest) => match home {
                    Some(h) => dirs.push(h.join(rest)),
                    None => bad.push(format!("{d:?} (your home folder is unknown)")),
                },
                None if Path::new(d).is_absolute() => dirs.push(PathBuf::from(d)),
                None => bad.push(format!("{d:?} (not absolute or `~/...`)")),
            }
        }
        (dirs, bad)
    }
}

/// HOME, else the home folder of this user's passwd entry (a bare environment has no HOME).
pub fn home_dir() -> Option<PathBuf> {
    home_dirs().into_iter().next()
}

/// HOME and this user's passwd home, when they differ (a script's HOME=/tmp/x, `sudo -E`):
/// the credential folders of both are protected.
pub fn home_dirs() -> Vec<PathBuf> {
    let passwd = || passwd_home(&std::fs::read_to_string("/etc/passwd").ok()?, rustix::process::getuid().as_raw());
    homes_of(std::env::var_os("HOME"), passwd())
}

pub(super) fn homes_of(env: Option<std::ffi::OsString>, passwd: Option<PathBuf>) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = env.filter(|h| !h.is_empty()).map(PathBuf::from).into_iter().collect();
    homes.extend(passwd.filter(|p| !homes.contains(p)));
    homes
}

/// The home folder of `uid` in /etc/passwd's `name:pw:uid:gid:gecos:home:shell` lines.
pub(super) fn passwd_home(passwd: &str, uid: u32) -> Option<PathBuf> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 7 && f[2].parse() == Ok(uid)).then(|| PathBuf::from(f[5]))
    }).filter(|h| h.is_absolute())
}
