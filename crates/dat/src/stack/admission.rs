use super::*;

pub struct Limits {
    pub budget: u64,
    pub max: usize,
}

pub(crate) fn mem_total(meminfo: &str) -> Option<u64> {
    let kb: u64 = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

pub fn limits(b: &crate::profile::Boxes) -> anyhow::Result<Limits> {
    let budget = match &b.memory_budget {
        Some(s) => crate::profile::parse_bytes(s)?,
        None => mem_total(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default()).unwrap_or(8 << 30) / 2,
    };
    Ok(Limits { budget, max: b.max })
}

pub enum Admit {
    /// Cache volume this box leases.
    Volume(String),
    /// Why it has to wait.
    Wait(String),
    /// Why it can never be admitted on this worker.
    Never(String),
}

pub fn gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64)
}

pub fn admit(boxes: &[BoxInfo], repo_name: &str, stack: &Stack, memory: u64, l: &Limits) -> Admit {
    if l.max == 0 || stack.max_boxes == 0 {
        return Admit::Never(format!("boxes.max is {} and {repo_name}'s stack.max_boxes is {}; both must be at least 1", l.max, stack.max_boxes));
    }
    if memory > l.budget {
        return Admit::Never(format!("{repo_name} needs {} but the box memory budget is {}; {}", gib(memory), gib(l.budget), BUDGET_FIX));
    }
    let held = |bs: Vec<&BoxInfo>| {
        let keys: Vec<String> = bs.iter().map(|b| if b.managed { b.key.clone() } else { format!("{} (unmanaged)", b.key) }).collect();
        format!("; held by {}. Unmanaged boxes from `dat stack gate` stay until `dat stack down <key>`", keys.join(", "))
    };
    if boxes.len() >= l.max {
        return Admit::Wait(format!("{} of {} boxes running{}", boxes.len(), l.max, held(boxes.iter().collect())));
    }
    let used: u64 = boxes.iter().map(|b| b.memory).sum();
    if used + memory > l.budget {
        return Admit::Wait(format!("box memory budget: {} in use + {} needed > {}{}", gib(used), gib(memory), gib(l.budget), held(boxes.iter().collect())));
    }
    let mine = || boxes.iter().filter(|b| b.repo == repo_name).collect::<Vec<_>>();
    if mine().len() >= stack.max_boxes {
        return Admit::Wait(format!("{repo_name}: max_boxes {} reached{}", stack.max_boxes, held(mine())));
    }
    let volumes: Vec<String> = (0..stack.max_boxes).map(|n| cache_volume(repo_name, n)).collect();
    match volumes.iter().find(|v| !boxes.iter().any(|b| &b.volume == *v)) {
        Some(v) => Admit::Volume(v.clone()),
        None => Admit::Wait(format!("{repo_name}: all cache volumes leased{}", held(boxes.iter().filter(|b| volumes.contains(&b.volume)).collect()))),
    }
}

/// `dat stack ls`'s machine column for a box on this Docker: this root's (or unlabelled) is
/// `local`; another root's (a worker daemon sharing this Docker) is `other-root`.
pub fn machine(root: &Path, b: &BoxInfo) -> &'static str {
    match crate::runner::root_match_columns(root, &b.root) {
        crate::runner::RootMatch::Theirs => "other-root",
        _ => "local",
    }
}

/// One `dat stack ls` row.
pub fn ls_line(machine: &str, b: &BoxInfo) -> String {
    format!("{machine}\t{}\t{}\t{}\t{}\t{}{}", b.key, b.repo, gib(b.memory), b.volume, if b.running { "running" } else { "stopped" },
        if b.managed { String::new() } else { format!("\t(manual: `dat stack down {}`)", b.key) })
}

/// The machine's box budget, for `dat stack ls`.
pub fn budget_line(boxes: &[BoxInfo], l: &Limits) -> String {
    let used: u64 = boxes.iter().map(|b| b.memory).sum();
    format!("budget {}, used {}, boxes {}/{}", gib(l.budget), gib(used), boxes.len(), l.max)
}

pub const BUDGET_FIX: &str = "set boxes.memory_budget in config/local/<profile>/profile.yaml or lower stack.memory";
