//! dat side of the MCP gateway (spec §4.3): mcp.yaml, validation, gateway lifecycle, grants, prefetch, login.

use crate::config::Agent;
use anyhow::{bail, Result};
use dat_core::mcp::{Auth, GatewayConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub fn load(root: &Path, profile: &str) -> Result<GatewayConfig> {
    let (_, merged) = crate::profile::layered(root, profile, "mcp.yaml")?;
    Ok(serde_yaml::from_value(merged)?)
}

/// Role references checked at job start (spec §5): `*` expands to every listed tool.
pub fn resolve_tools(cfg: &GatewayConfig, a: &Agent) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (s, t) in &a.mcp {
        let Some(sc) = cfg.servers.get(s) else { bail!("{}: unknown MCP server/tool {s}:{t}", a.role) };
        let tools: Vec<String> = if t == "*" { sc.tools.keys().cloned().collect() }
            else if sc.tools.contains_key(t) { vec![t.clone()] }
            else { bail!("{}: unknown MCP server/tool {s}:{t}", a.role) };
        let e = out.entry(s.clone()).or_default();
        e.extend(tools);
        e.sort();
        e.dedup();
    }
    if let Some(p) = &a.prefetch {
        if !cfg.prefetch.contains_key(p) { bail!("{}: unknown prefetch set {p}", a.role) }
    }
    Ok(out)
}

pub fn validate(cfg: &GatewayConfig, secrets: &HashMap<String, String>) -> Vec<String> {
    let mut problems = vec![];
    for (name, s) in &cfg.servers {
        if !dat_core::mcp::valid_key(name) { problems.push(format!("server name {name:?}: letters, digits and - only")); }
        if let Auth::Bearer(k) = &s.auth {
            if secrets.get(k).is_none_or(|v| v.is_empty()) { problems.push(format!("{name}: {k} missing in .env")); }
        }
    }
    for (set, entries) in &cfg.prefetch {
        for e in entries {
            if !cfg.servers.get(&e.server).is_some_and(|s| s.tools.contains_key(&e.tool)) {
                problems.push(format!("prefetch {set}.{}: unknown {}:{}", e.name, e.server, e.tool));
            }
        }
    }
    problems
}

const GATEWAY: &str = "dat-mcp";
const OUT_NET: &str = "dat-mcp-out";
const HOST: &str = "http://127.0.0.1:8781";

fn dir(root: &Path, sub: &str) -> std::path::PathBuf {
    root.join("data/mcp").join(sub)
}

pub fn gateway_args(root: &Path, uid_gid: &str, image_id: &str) -> Vec<String> {
    let v = |sub: &str, target: &str, mode: &str| ["-v".to_string(), format!("{}:{target}:{mode}", dir(root, sub).display())];
    let mut a: Vec<String> = ["run", "-d", "--name", GATEWAY, "--restart", "unless-stopped", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--memory", "512m", "--cpus", "1", "--user", uid_gid,
        "--label", &format!("dat.mcp.image={image_id}"), "--network", OUT_NET, "-p", "127.0.0.1:8781:8781"]
        .map(String::from).to_vec();
    a.extend(v("etc", "/etc/dat-mcp", "ro"));
    a.extend(v("grants", "/grants", "ro"));
    a.extend(v("oauth", "/oauth", "rw"));
    a.extend(v("audit", "/audit", "rw"));
    a.push("dat/mcp".into());
    a
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn host_token(root: &Path) -> Result<String> {
    let p = dir(root, "etc/host.token");
    if let Ok(t) = std::fs::read_to_string(&p) {
        return Ok(t.trim().to_string());
    }
    std::fs::create_dir_all(p.parent().unwrap())?;
    let t = crate::runner::random_key()?;
    write_atomic(&p, t.as_bytes())?;
    Ok(t)
}

pub fn write_grant(root: &Path, key: &str, g: &dat_core::mcp::Grant) -> Result<()> {
    if !dat_core::mcp::valid_key(key) {
        bail!("bad grant key");
    }
    let d = dir(root, "grants");
    std::fs::create_dir_all(&d)?;
    write_atomic(&d.join(format!("{key}.json")), &serde_json::to_vec(g)?)
}

pub fn sweep_expired_grants(root: &Path, now: u64) -> Result<usize> {
    let mut n = 0;
    for e in std::fs::read_dir(dir(root, "grants")).into_iter().flatten().flatten() {
        let g: Option<dat_core::mcp::Grant> = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
        if g.is_none_or(|g| g.expires <= now) {
            std::fs::remove_file(e.path())?;
            n += 1;
        }
    }
    Ok(n)
}

fn unexpired_grants(root: &Path, now: u64) -> bool {
    std::fs::read_dir(dir(root, "grants")).into_iter().flatten().flatten().any(|e| {
        std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<dat_core::mcp::Grant>(&b).ok()).is_some_and(|g| g.expires > now)
    })
}

/// Unix seconds to `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's civil_from_days).
fn time_rfc3339(secs: i128) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i128::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn resolve_relative(args: &serde_json::Map<String, serde_json::Value>, l: &dat_core::mcp::Limits, now: u64) -> serde_json::Map<String, serde_json::Value> {
    let mut out = args.clone();
    let Some(t) = &l.time_range else { return out };
    for name in [&t.start, &t.end] {
        let Some(s) = args.get(name).and_then(|v| v.as_str()) else { continue };
        let secs = if s == "now" {
            Some(now as i128)
        } else {
            s.strip_prefix('-').and_then(|d| dat_core::mcp::parse_duration(d).ok()).map(|d| now as i128 - d as i128)
        };
        if let Some(secs) = secs {
            let v = match t.unit {
                dat_core::mcp::TimeUnit::Ns => (secs * 1_000_000_000).to_string(),
                dat_core::mcp::TimeUnit::Ms => (secs * 1_000).to_string(),
                dat_core::mcp::TimeUnit::S => secs.to_string(),
                dat_core::mcp::TimeUnit::Rfc3339 => time_rfc3339(secs),
            };
            out.insert(name.clone(), v.into());
        }
    }
    out
}

fn docker(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

/// Cross-process lock: dat serve, dat run, dat mcp login and the app are separate processes.
fn lock(root: &Path) -> Result<std::fs::File> {
    for sub in ["etc", "grants", "oauth", "audit"] {
        std::fs::create_dir_all(dir(root, sub))?;
    }
    let f = std::fs::File::create(dir(root, ".lock"))?;
    f.lock()?; // released on drop
    Ok(f)
}

pub async fn ensure_gateway(root: &Path, cfg: &GatewayConfig) -> Result<()> {
    let _lock = lock(root)?;
    crate::runner::ensure_network(root)?;
    if !docker(&["network", "inspect", OUT_NET])?.status.success() {
        docker(&["network", "create", OUT_NET])?;
    }
    // etc/: config and secrets (only the names cfg references)
    let env = crate::config::secrets(root)?;
    let secrets: BTreeMap<&str, &str> = cfg.servers.values().filter_map(|s| match &s.auth {
        Auth::Bearer(k) => env.get(k).map(|v| (k.as_str(), v.as_str())),
        _ => None,
    }).collect();
    write_atomic(&dir(root, "etc/gateway.json"), &serde_json::to_vec(cfg)?)?;
    write_atomic(&dir(root, "etc/secrets.json"), &serde_json::to_vec(&secrets)?)?;
    host_token(root)?;
    let image = String::from_utf8(docker(&["image", "inspect", "-f", "{{.Id}}", "dat/mcp"])?.stdout)?.trim().to_string();
    if image.is_empty() {
        bail!("image dat/mcp missing (see `dat doctor`)");
    }
    let label = String::from_utf8(docker(&["inspect", "-f", "{{index .Config.Labels \"dat.mcp.image\"}} {{.State.Running}}", GATEWAY])?.stdout)?;
    let (have, running) = label.trim().split_once(' ').unwrap_or(("", "false"));
    let now = crate::db::now() as u64;
    if !have.is_empty() && have != image {
        if unexpired_grants(root, now) {
            eprintln!("dat-mcp: restart pending (new image), jobs still running");
        } else {
            docker(&["rm", "-f", GATEWAY])?;
        }
    }
    let exists = docker(&["inspect", GATEWAY])?.status.success();
    if !exists {
        let uid_gid = format!("{}:{}", crate::runner::id("-u")?, crate::runner::id("-g")?);
        let out = std::process::Command::new("docker").args(gateway_args(root, &uid_gid, &image)).output()?;
        if !out.status.success() && !String::from_utf8_lossy(&out.stderr).contains("is already in use") {
            bail!("starting dat-mcp: {}", String::from_utf8_lossy(&out.stderr));
        }
        docker(&["network", "connect", "--alias", GATEWAY, crate::runner::NETWORK, GATEWAY])?;
    } else if running != "true" {
        docker(&["start", GATEWAY])?;
    }
    reload(root).await?;
    if !unexpired_grants(root, now) && !docker(&["exec", GATEWAY, "getent", "hosts", "example.com"])?.status.success() {
        docker(&["restart", GATEWAY])?;
        reload(root).await?;
    }
    Ok(())
}

async fn host_call(root: &Path, method: reqwest::Method, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let mut r = reqwest::Client::new().request(method, format!("{HOST}{path}")).bearer_auth(host_token(root)?);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await?;
    let status = resp.status();
    let v: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        bail!("dat-mcp {path}: {status} {}", v["error"].as_str().unwrap_or_default());
    }
    Ok(v)
}

async fn reload(root: &Path) -> Result<()> {
    let mut last = None;
    for _ in 0..20 {
        match host_call(root, reqwest::Method::POST, "/reload", None).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    Err(last.unwrap())
}

pub async fn health(root: &Path) -> Result<BTreeMap<String, String>> {
    Ok(serde_json::from_value(host_call(root, reqwest::Method::GET, "/healthz", None).await?)?)
}

pub async fn prefetch(root: &Path, cfg: &GatewayConfig, set: &str, job: &str, role: &str) -> Result<serde_json::Value> {
    // relative times resolved here, in each tool's unit; the gateway passes prefetch args through
    let _lock = lock(root)?;
    let mut c = cfg.clone();
    let now = crate::db::now() as u64;
    for e in c.prefetch.get_mut(set).into_iter().flatten() {
        if let Some(t) = cfg.servers.get(&e.server).and_then(|s| s.tools.get(&e.tool)) {
            e.args = resolve_relative(&e.args, &t.limits, now);
        }
    }
    write_atomic(&dir(root, "etc/gateway.json"), &serde_json::to_vec(&c)?)?;
    reload(root).await?;
    host_call(root, reqwest::Method::POST, &format!("/prefetch/{set}"), Some(serde_json::json!({"job": job, "role": role}))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GatewayConfig {
        serde_yaml::from_str("servers:\n  loki:\n    url: http://x\n    auth: {bearer: MCP_LOKI_TOKEN}\n    tools: {q: {}, l: {}}\nprefetch:\n  snap: [{as: a, server: loki, tool: q}]").unwrap()
    }

    #[test]
    fn resolves_and_validates() {
        let mut a = crate::config::test_agent("log_checker");
        a.mcp = vec![("loki".into(), "*".into())];
        a.prefetch = Some("snap".into());
        assert_eq!(resolve_tools(&cfg(), &a).unwrap()["loki"], ["l", "q"]);
        a.mcp = vec![("loki".into(), "nope".into())];
        assert!(resolve_tools(&cfg(), &a).unwrap_err().to_string().contains("log_checker: unknown MCP server/tool loki:nope"));
        a.mcp = vec![];
        a.prefetch = Some("missing".into());
        assert!(resolve_tools(&cfg(), &a).is_err());
        let problems = validate(&cfg(), &Default::default());
        assert!(problems.iter().any(|p| p.contains("MCP_LOKI_TOKEN")));
    }

    #[test]
    fn layered_mcp_yaml() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("profiles/p")).unwrap();
        std::fs::create_dir_all(d.path().join("config/local/p")).unwrap();
        std::fs::write(d.path().join("profiles/p/mcp.yaml"), "servers:\n  loki: {url: http://team, tools: {q: {}}}").unwrap();
        std::fs::write(d.path().join("config/local/p/mcp.yaml"), "servers:\n  loki: {url: http://mine}").unwrap();
        assert_eq!(load(d.path(), "p").unwrap().servers["loki"].url, "http://mine");
        assert!(load(d.path(), "none").unwrap().servers.is_empty());
    }

    #[test]
    fn gateway_args_are_hardened() {
        let a = gateway_args(Path::new("/r"), "1000:1000", "sha256:abc").join(" ");
        for want in ["--user 1000:1000", "--read-only", "--cap-drop ALL", "--security-opt no-new-privileges",
            "--memory 512m", "--cpus 1", "--network dat-mcp-out", "-p 127.0.0.1:8781:8781", "-v /r/data/mcp/etc:/etc/dat-mcp:ro",
            "-v /r/data/mcp/grants:/grants:ro", "-v /r/data/mcp/oauth:/oauth:rw", "-v /r/data/mcp/audit:/audit:rw",
            "--label dat.mcp.image=sha256:abc", "--restart unless-stopped"] {
            assert!(a.contains(want), "{want}");
        }
        assert!(!a.contains(" -e "), "no env: secrets live in etc/");
    }

    #[test]
    fn grants_and_sweep() {
        let d = tempfile::tempdir().unwrap();
        let g = |exp| dat_core::mcp::Grant { job: "j".into(), role: "r".into(), tools: Default::default(), max_calls: 1, expires: exp };
        write_grant(d.path(), "live", &g(200)).unwrap();
        write_grant(d.path(), "dead", &g(50)).unwrap();
        assert!(write_grant(d.path(), "../x", &g(200)).is_err());
        assert_eq!(sweep_expired_grants(d.path(), 100).unwrap(), 1);
        assert!(d.path().join("data/mcp/grants/live.json").exists());
        assert!(!d.path().join("data/mcp/grants/dead.json").exists());
    }

    #[test]
    fn relative_prefetch_times() {
        let l: dat_core::mcp::Limits = serde_json::from_value(serde_json::json!({"time_range":
            {"start": "start", "end": "end", "unit": "ns", "max": "6h", "default": "1h"}})).unwrap();
        let args = serde_json::json!({"start": "-7d", "end": "now", "query": "q"}).as_object().unwrap().clone();
        let r = resolve_relative(&args, &l, 1_000_000);
        assert_eq!(r["end"], "1000000000000000");
        assert_eq!(r["start"], ((1_000_000 - 7 * 86400) as i128 * 1_000_000_000).to_string());
        assert_eq!(r["query"], "q");
    }

    #[test]
    fn rfc3339_formatting() {
        assert_eq!(time_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(time_rfc3339(1_800_000_000), "2027-01-15T08:00:00Z");
    }

    #[test]
    fn host_token_is_created_once_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let t = host_token(d.path()).unwrap();
        assert_eq!(t.len(), 32);
        assert_eq!(host_token(d.path()).unwrap(), t);
        let m = std::fs::metadata(d.path().join("data/mcp/etc/host.token")).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o600);
    }
}
