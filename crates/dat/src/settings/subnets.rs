/// `--subnet <cidr>` / `--subnet=<cidr>` values in a shell command line (a plain scan: no
/// quoting rules beyond stripping quotes).
pub(crate) fn prepare_subnets(prepare: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut words = prepare.split_whitespace();
    while let Some(w) = words.next() {
        let value = if w == "--subnet" { words.next() } else { w.strip_prefix("--subnet=") };
        if let Some(v) = value {
            found.push(v.trim_matches(|c| c == '"' || c == '\'' || c == ';').to_string());
        }
    }
    found
}

/// IPv4 `a.b.c.d/len` to first and last address. IPv6 and junk give None.
fn cidr_range(cidr: &str) -> Option<(u32, u32)> {
    let (ip, len) = cidr.split_once('/')?;
    let len: u32 = len.parse().ok().filter(|l| *l <= 32)?;
    let addr: std::net::Ipv4Addr = ip.parse().ok()?;
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    let start = u32::from(addr) & mask;
    Some((start, start | !mask))
}

pub(crate) fn cidr_overlap(a: &str, b: &str) -> bool {
    match (cidr_range(a), cidr_range(b)) {
        (Some((a0, a1)), Some((b0, b1))) => a0 <= b1 && b0 <= a1,
        _ => false,
    }
}

/// (prepared subnet, "network (cidr)") pairs that overlap.
pub(crate) fn subnet_collisions(prepared: &[String], existing: &[(String, String)]) -> Vec<(String, String)> {
    prepared.iter().flat_map(|p| existing.iter().filter(|(_, c)| cidr_overlap(p, c)).map(move |(n, c)| (p.clone(), format!("{n} ({c})")))).collect()
}

/// (network, subnet) for `dat-agents` and every `dat-box-*` network.
pub(super) fn existing_box_subnets() -> Vec<(String, String)> {
    let docker = |args: &[&str]| std::process::Command::new("docker").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let names = docker(&["network", "ls", "--format", "{{.Name}}"]);
    let mut subnets = Vec::new();
    for n in names.lines().map(str::trim).filter(|n| *n == crate::runner::NETWORK || n.starts_with("dat-box-")) {
        let cidrs = docker(&["network", "inspect", "-f", "{{range .IPAM.Config}}{{.Subnet}} {{end}}", n]);
        subnets.extend(cidrs.split_whitespace().map(|c| (n.to_string(), c.to_string())));
    }
    subnets
}
