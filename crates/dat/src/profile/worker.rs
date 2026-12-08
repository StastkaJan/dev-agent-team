use super::*;

/// A LAN worker this laptop can run issue-track runs on (spec §7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    /// `user@host[:port]`; required unless `command` is set.
    #[serde(default)]
    pub ssh: Option<String>,
    /// The dat root on the worker: absolute or `~/…`.
    pub root: String,
    /// Agent jobs at once on that worker.
    #[serde(default = "three")]
    pub jobs: usize,
    /// No new runs; existing runs finish (placement honours it, Plan 3).
    #[serde(default)]
    pub drain: bool,
    /// Instead of ssh: argv of a process speaking the RPC on stdio, e.g. a loopback
    /// `[dat, worker, rpc, --root, /tmp/w]`. Replaces the transport entirely (tests, unusual setups).
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Reached through its connector instead of ssh (relay spec §10.1); written by pairing.
    #[serde(default)]
    pub paired: Option<Paired>,
}

/// A worker reached through its connector (relay spec §10.1): pinned at pairing, never edited by hand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paired {
    /// The worker's static key, base64 of 32 bytes: the pin.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<String>,
}

impl Paired {
    pub fn key_bytes(&self) -> Option<[u8; 32]> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(&self.key).ok()?.try_into().ok()
    }

    pub fn endpoints(&self) -> dat_remote::endpoint::Endpoints {
        dat_remote::endpoint::Endpoints::new(self.direct.as_deref().unwrap_or(""), self.relay.as_deref(), self.room.as_deref())
    }
}

fn three() -> usize {
    3
}

/// `s` as one word for both a POSIX shell and fish: single-quoted runs, with each `'` and `\`
/// outside them as `\'` and `\\` (fish reads a backslash inside single quotes, sh doesn't).
pub(crate) fn login_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' | '\\' => {
                out.push('\'');
                out.push('\\');
                out.push(c);
                out.push('\'');
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// `user@host[:port]` → (`user@host`, port). Nothing ssh could read as an option gets through.
fn parse_ssh(s: &str) -> Result<(String, Option<u16>)> {
    let usage = || format!("`ssh` {s:?}: use user@host[:port]");
    anyhow::ensure!(!s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_whitespace() || c.is_control()), usage());
    let (user, rest) = s.split_once('@').with_context(usage)?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0).with_context(|| format!("`ssh` {s:?}: bad port"))?)),
        None => (rest, None),
    };
    let plain = |t: &str, extra: char| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == extra);
    anyhow::ensure!(plain(user, '_') && plain(host, '.') && !host.starts_with('-') && !user.starts_with('-'), usage());
    Ok((format!("{user}@{host}"), port))
}

/// Where the transport's `dat` sits in a `command:`: the last argument named `dat` (by file
/// name) before the first `worker` `rpc` pair. Not the first: an ssh key may be `/keys/dat`.
fn command_dat(c: &[String]) -> Option<usize> {
    let rpc = c.windows(2).position(|p| p[0] == "worker" && p[1] == "rpc")?;
    (0..rpc).rev().find(|&i| Path::new(&c[i]).file_name().is_some_and(|f| f == "dat"))
}

impl Worker {
    pub fn check(&self, name: &str) -> Result<()> {
        // Names become data/workers/<name> on this machine.
        anyhow::ensure!(crate::worker::ops::valid_id(name), "worker name {name:?}: use letters, digits, `-` and `_`");
        anyhow::ensure!(name != crate::host::LOCAL, "worker name \"local\" is reserved for this machine: rename the worker (and any run_on that names it)");
        if let Some(p) = &self.paired {
            anyhow::ensure!(self.ssh.is_none() && self.command.is_none(), "`paired` workers take no `ssh` or `command`: pairing replaced them");
            anyhow::ensure!(p.key_bytes().is_some(), "`paired.key` must be a 32-byte key (base64)");
            match (&p.relay, &p.room) {
                (Some(u), Some(r)) => {
                    dat_remote::endpoint::check_relay_url(u).map_err(|e| anyhow::anyhow!("`paired.relay`: {e}"))?;
                    anyhow::ensure!(dat_remote::endpoint::valid_room(r), "`paired.room` is not a relay room");
                }
                (None, None) => {}
                _ => anyhow::bail!("`paired.relay` and `paired.room` come together"),
            }
            anyhow::ensure!(p.relay.is_some() || p.direct.is_some(), "`paired` needs a relay or a direct address");
            if let Some(d) = &p.direct {
                anyhow::ensure!(!d.is_empty() && !d.chars().any(|c| c.is_whitespace() || c.is_control()), "`paired.direct` must be host:port");
            }
            // The root comes from the worker's pairing reply and never reaches a shell.
            anyhow::ensure!(self.root.starts_with('/') && !self.root.chars().any(char::is_control), "`root` must be absolute: {:?}", self.root);
        } else {
            if let Some(s) = &self.ssh {
                parse_ssh(s)?;
            }
            match &self.command {
                Some(c) => anyhow::ensure!(c.first().is_some_and(|p| !p.is_empty()), "`command` must not be empty"),
                None => anyhow::ensure!(self.ssh.is_some(), "set `ssh: user@host[:port]`"),
            }
            // The root goes through the worker's login shell (ssh), so it stays shell-safe.
            let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~');
            anyhow::ensure!(
                (self.root.starts_with('/') || self.root.starts_with("~/")) && self.root.chars().all(safe) && !self.root.split('/').any(|c| c == "..")
                    // At least one real directory: never the worker's home or `/` itself.
                    && self.root.split('/').skip(1).any(|c| !c.is_empty() && c != "."),
                "`root` must be a directory below `/` or `~/`, without spaces or shell characters: {:?}", self.root
            );
        }
        anyhow::ensure!(self.jobs >= 1, "`jobs` must be at least 1");
        Ok(())
    }

    /// `[-p <port>] user@host` for the fixes dat prints (`ssh-copy-id …`); `None` for `command:`.
    pub fn ssh_args(&self) -> Option<String> {
        if self.command.is_some() || self.paired.is_some() {
            return None;
        }
        let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
        Some(match port {
            Some(p) => format!("-p {p} {target}"),
            None => target,
        })
    }

    /// The `dat` the transport runs on the worker: `dat` over ssh, a `command:`'s own otherwise.
    pub fn worker_dat(&self) -> Option<String> {
        self.paired.is_none().then_some(())?;
        match &self.command {
            None => Some("dat".into()),
            Some(c) => command_dat(c).map(|i| c[i].clone()),
        }
    }

    /// argv that runs `script` in a shell where the transport runs `dat` (setup, spec §9): ssh
    /// with the transport's options, or a `command:`'s part before its `dat … worker rpc`. ssh
    /// hands the remote login shell one string, which may be fish or another non-POSIX shell,
    /// so an ssh prefix gets `sh -c <script>`, the script quoted for both (`login_quote`); no
    /// prefix runs `sh -c` on this machine (loopback); any other prefix runs `sh -c` through
    /// it, as argv. `None` when a `command:` has no such `dat`.
    pub fn shell_argv(&self, script: &str) -> Option<Vec<String>> {
        self.paired.is_none().then_some(())?;
        let remote = || format!("sh -c {}", login_quote(script));
        let Some(c) = &self.command else {
            let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
            let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"].map(String::from).to_vec();
            if let Some(p) = port {
                a.extend(["-p".into(), p.to_string()]);
            }
            a.extend(["--".into(), target, remote()]);
            return Some(a);
        };
        let mut a = c[..command_dat(c)?].to_vec();
        match a.first() {
            Some(p) if Path::new(p).file_name().is_some_and(|f| f == "ssh") => a.push(remote()),
            _ => a.extend(["sh".into(), "-c".into(), script.into()]),
        }
        Some(a)
    }

    /// The transport (spec §4.1): ssh to `dat worker rpc` on the worker, or `command`.
    pub fn transport_argv(&self) -> Vec<String> {
        if let Some(c) = &self.command {
            return c.clone();
        }
        let (target, port) = parse_ssh(self.ssh.as_deref().unwrap_or_default()).unwrap_or_default();
        let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=2"]
            .map(String::from).to_vec();
        if let Some(p) = port {
            a.extend(["-p".into(), p.to_string()]);
        }
        // `--`: the destination is never read as an option.
        a.extend(["--".into(), target, "dat".into(), "worker".into(), "rpc".into(), "--root".into(), self.root.clone()]);
        a
    }

    /// This entry as the YAML a save writes: only the fields that are set, `jobs` always.
    pub fn to_yaml(&self) -> Value {
        let mut m = serde_yaml::Mapping::new();
        if let Some(s) = &self.ssh {
            m.insert("ssh".into(), s.as_str().into());
        }
        m.insert("root".into(), self.root.as_str().into());
        m.insert("jobs".into(), Value::Number(serde_yaml::Number::from(self.jobs as u64)));
        if self.drain {
            m.insert("drain".into(), true.into());
        }
        if let Some(c) = &self.command {
            m.insert("command".into(), Value::Sequence(c.iter().map(|a| a.as_str().into()).collect()));
        }
        if let Some(p) = &self.paired {
            m.insert("paired".into(), serde_yaml::to_value(p).unwrap_or(Value::Null));
        }
        Value::Mapping(m)
    }
}
