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
}
