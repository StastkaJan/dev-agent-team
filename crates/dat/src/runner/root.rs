use super::*;

/// Docker label of the containers a dat root starts: a loopback worker shares the laptop's
/// Docker, and each side cleans up only its own.
pub fn root_label(root: &Path) -> String {
    format!("dat.root={}", root.display())
}

/// Label holding the root's id (`root_id`): two roots with one path (in different mount
/// namespaces, on one Docker) still tell their containers apart.
pub const ROOT_ID_LABEL: &str = "dat.root-id";

/// `docker ps --format` columns `<root id>\t<root path>`, for `root_match_columns`; the path
/// goes last, since it may hold spaces.
pub const PS_ROOT_COLUMNS: &str = "{{.Label \"dat.root-id\"}}\t{{.Label \"dat.root\"}}";

/// This root's random id, from `<root>/data/root-id`, created once: the file appears complete
/// (a hard link of a written temp file), and of two creators the first one wins.
pub fn root_id(root: &Path) -> Result<String> {
    let path = root.join("data/root-id");
    let read = || std::fs::read_to_string(&path).map(|s| s.trim().to_string());
    if let Ok(id) = read() {
        if !id.is_empty() {
            return Ok(id);
        }
    }
    std::fs::create_dir_all(root.join("data"))?;
    let tmp = root.join(format!("data/.root-id.{}", random_key()?));
    std::fs::write(&tmp, random_key()?)?;
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
    }
    let id = read().with_context(|| format!("read {}", path.display()))?;
    anyhow::ensure!(!id.is_empty(), "{} is empty", path.display());
    Ok(id)
}

/// `--label` arguments naming `root` on a container: its path, and its id when it has one.
pub fn root_labels(root: &Path) -> Vec<String> {
    let mut args = vec!["--label".to_string(), root_label(root)];
    match root_id(root) {
        Ok(id) => args.extend(["--label".to_string(), format!("{ROOT_ID_LABEL}={id}")]),
        Err(e) => eprintln!("root id of {}: {e:#}; labelling by path only", root.display()),
    }
    args
}

/// Whose a container is, by its `dat.root-id` and `dat.root` labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootMatch {
    Ours,
    Theirs,
    /// Neither label: each caller keeps its own rule for those.
    Unlabelled,
}

/// An id label decides alone; without one, the canonical absolute `dat.root` path does (a
/// relative one never matches). Empty and `<no value>` (`index` of a missing label) are none.
pub fn root_match(root: &Path, id: &str, path: &str) -> RootMatch {
    let blank = |s: &str| matches!(s.trim(), "" | "<no value>");
    if !blank(id) {
        return if root_id(root).is_ok_and(|ours| ours == id.trim()) { RootMatch::Ours } else { RootMatch::Theirs };
    }
    if blank(path) {
        return RootMatch::Unlabelled;
    }
    let label = Path::new(path.trim_end_matches(['\r', '\n']));
    if !label.is_absolute() {
        return RootMatch::Theirs;
    }
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.components().collect());
    if canon(label) == canon(root) { RootMatch::Ours } else { RootMatch::Theirs }
}

/// `root_match` of a `<root id>\t<root path>` column pair (`PS_ROOT_COLUMNS`); without a tab,
/// the text is the path alone.
pub fn root_match_columns(root: &Path, cols: &str) -> RootMatch {
    let (id, path) = cols.split_once('\t').unwrap_or(("", cols));
    root_match(root, id, path)
}
