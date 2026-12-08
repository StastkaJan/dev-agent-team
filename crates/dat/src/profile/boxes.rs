use super::*;

/// Project-defined runtime for gates, run in a Sysbox box (stack.rs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stack {
    pub compose: Option<String>,
    pub dockerfile: Option<String>,
    /// Compose service the gate commands run in.
    pub service: Option<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    #[serde(default)]
    pub preload_images: Vec<PreloadImage>,
    /// Gitignored files from the source checkout, mounted read-only into the box only.
    #[serde(default)]
    pub files: Vec<FileEntry>,
    /// Agents run shell commands in the box through a per-job socket (needs `compose`).
    #[serde(default)]
    pub agent_shell: bool,
    /// Shell run in the box as box root before `compose up`.
    pub prepare: Option<String>,
    #[serde(default = "box_memory")]
    pub memory: String,
    #[serde(default = "box_cpus")]
    pub cpus: f64,
    #[serde(default = "two")]
    pub max_boxes: usize,
    /// How the box reaches the internet. The repo's `egress:` is the box allowlist in
    /// `proxy` mode; in both modes it is the agent containers' allowlist.
    #[serde(default)]
    pub network: NetworkMode,
    /// Commits of history a worker fetches the first time (spec §5); default 20.
    #[serde(default)]
    pub history_depth: Option<u32>,
    /// Compose service → container dirs kept between runs (e.g. a package manager's cache),
    /// bind-mounted from the repo's box cache volume.
    #[serde(default)]
    pub cache: BTreeMap<String, Vec<String>>,
}

/// A `stack.files` entry: a git-ignored pattern from the checkout, or one file from outside it
/// (`from`, `~` expanded) mounted at `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileEntry {
    Pattern(String),
    Mapped { path: String, from: String },
}

impl Stack {
    /// Every entry's repo-relative path or glob.
    pub fn patterns(&self) -> Vec<String> {
        self.files.iter().map(|f| match f { FileEntry::Pattern(p) | FileEntry::Mapped { path: p, .. } => p.clone() }).collect()
    }

    /// The `{path, from}` entries, `from` with a leading `~` expanded.
    pub fn mapped(&self) -> Vec<(String, PathBuf)> {
        let home = std::env::var("HOME").unwrap_or_default();
        self.files.iter().filter_map(|f| match f {
            FileEntry::Mapped { path, from } => Some((path.clone(), match from.strip_prefix("~/") {
                Some(rest) => Path::new(&home).join(rest),
                None if from == "~" => PathBuf::from(&home),
                None => PathBuf::from(from),
            })),
            FileEntry::Pattern(_) => None,
        }).collect()
    }
}

/// A `files: {from}` source must be a regular file only its owner can touch, and dat must be
/// able to read it: its values are redacted from what the box prints.
pub fn check_from_file(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::metadata(p).with_context(|| format!("files `from` {}", p.display()))?;
    anyhow::ensure!(m.is_file(), "files `from` {} must be a regular file", p.display());
    let mode = m.permissions().mode() & 0o777;
    anyhow::ensure!(mode == 0o600 || mode == 0o400, "files `from` {} must have mode 0600 or 0400", p.display());
    std::fs::File::open(p).with_context(|| format!("files `from` {}: dat can't read it", p.display()))?;
    Ok(())
}

/// `stack.network`. `proxy`: through dat-proxy, allowlisted hosts only (registries plus the
/// repo's `egress:`). `open`: the public internet through a per-box egress container, with
/// private and host addresses dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Proxy,
    Open,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PreloadImage {
    Plain(String),
    /// Image built from `context`; a branch that changes the context builds it in its box.
    Built { image: String, context: String, #[serde(default)] build_args: BTreeMap<String, String> },
}

impl PreloadImage {
    pub fn image(&self) -> &str {
        match self {
            Self::Plain(i) | Self::Built { image: i, .. } => i,
        }
    }
}

/// Per-machine box limits; set them in the local profile layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Boxes {
    /// Total `stack.memory` of running boxes, e.g. `16g`. Default: half of RAM.
    pub memory_budget: Option<String>,
    pub max: usize,
}

impl Default for Boxes {
    fn default() -> Self {
        Self { memory_budget: None, max: 2 }
    }
}

impl Boxes {
    pub fn check(&self) -> Result<()> {
        if let Some(b) = &self.memory_budget { parse_bytes(b).context("`memory_budget`")?; }
        anyhow::ensure!(self.max >= 1, "`max` must be at least 1");
        Ok(())
    }
}

/// `512m`, `1.5g`, `2048` (bytes).
pub fn parse_bytes(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, unit) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => s.split_at(i),
        None => (s.as_str(), ""),
    };
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => anyhow::bail!("size {s:?}: use k, m or g"),
    };
    let n: f64 = num.parse().with_context(|| format!("size {s:?}"))?;
    anyhow::ensure!(n > 0.0, "size {s:?} must be positive");
    Ok((n * mult as f64) as u64)
}

fn box_memory() -> String {
    "8g".into()
}
fn box_cpus() -> f64 {
    4.0
}
fn two() -> usize {
    2
}
