use super::*;

#[test]
fn the_tmux_row_covers_missing_old_and_current() {
    let row = |v| super::super::tmux_row(v);
    let missing = row(None);
    assert_eq!((missing["ok"].as_bool(), missing["warn"].as_bool()), (Some(true), Some(true)));
    assert!(missing["detail"].as_str().unwrap().contains("install tmux"));
    assert_eq!(row(Some("tmux 3.4"))["detail"], "tmux 3.4");
    assert_eq!(row(Some("tmux next-3.5"))["ok"], true);
    assert_eq!(row(Some("tmux 2.8"))["ok"], false);
    assert_eq!(row(Some("tmux 2.9a"))["ok"], true);
    assert_eq!(row(Some("garbage"))["warn"], true);
}

#[test]
fn subnets_are_scanned_out_of_prepare_and_overlap_is_cidr_aware() {
    let p = prepare_subnets("docker network create --subnet 10.20.0.0/16 a && docker network create --subnet=\"172.30.1.0/24\" b; x --subnet");
    assert_eq!(p, ["10.20.0.0/16", "172.30.1.0/24"]);
    assert!(cidr_overlap("10.20.0.0/16", "10.20.5.0/24") && cidr_overlap("10.20.5.0/24", "10.20.0.0/16"));
    assert!(cidr_overlap("10.0.0.0/8", "10.255.255.255/32") && cidr_overlap("0.0.0.0/0", "192.168.1.0/24"));
    assert!(!cidr_overlap("10.20.0.0/16", "10.21.0.0/16") && !cidr_overlap("172.30.1.0/24", "172.30.2.0/24"));
    assert!(!cidr_overlap("fd00::/8", "fd00::/8") && !cidr_overlap("bogus", "10.0.0.0/8") && !cidr_overlap("10.0.0.0/33", "10.0.0.0/8"));
    let hit = subnet_collisions(&["172.30.1.0/24".into()], &[("dat-agents".into(), "172.30.0.0/16".into()), ("dat-box-K".into(), "10.9.0.0/24".into())]);
    assert_eq!(hit, [("172.30.1.0/24".to_string(), "dat-agents (172.30.0.0/16)".to_string())]);
}

#[test]
fn box_memory_must_fit_the_budget() {
    let repo: profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, memory: 10g}").unwrap();
    let stack = repo.stack.unwrap();
    assert!(box_memory_check(&stack, 16 << 30, "e2e").unwrap().0);
    let (fits, detail) = box_memory_check(&stack, 8 << 30, "e2e").unwrap();
    assert!(!fits);
    assert!(detail.contains("config/local/e2e/profile.yaml") && detail.contains("lower stack.memory"), "{detail}");
}

#[test]
fn agent_shell_warns_what_agents_can_read_and_checks_from_files() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let from = d.path().join("box.env.local");
    std::fs::write(&from, "X=1\n").unwrap();
    let stack = |yaml: &str| serde_yaml::from_str::<profile::Repo>(yaml).unwrap().stack.unwrap();
    let yaml = format!("vcs: local\nstack: {{compose: c.yml, service: app, agent_shell: true, files: [{{path: .env.local, from: {}}}, \"a/*.yaml\"]}}", from.display());
    let s = stack(&yaml);
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o644)).unwrap();
    let rows = agent_shell_rows("atlas", &s);
    let w = rows.iter().find(|r| r["warn"] == true).expect("warn row");
    assert_eq!(w["name"], "Agent shell (atlas)");
    let detail = w["detail"].as_str().unwrap();
    assert!(detail.contains("agents can read") && detail.contains(".env.local") && detail.contains("a/*.yaml"), "{detail}");
    let f = rows.iter().find(|r| r["ok"] == false).expect("FIX row");
    assert!(f["detail"].as_str().unwrap().contains("mode 0600 or 0400"), "{f}");
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(agent_shell_rows("atlas", &s).iter().all(|r| r["ok"] == true));
    let off = stack("vcs: local\nstack: {compose: c.yml, service: app, files: [.env.local]}");
    assert!(agent_shell_rows("atlas", &off).is_empty());
}

#[test]
fn doctor_mcp_rows_follow_the_profile_mcp_yaml() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("profiles/p")).unwrap();
    // no mcp.yaml (or no servers): no rows, whatever agents.yaml says
    assert!(mcp_doctor_scope(crate::mcp::load(root, "p")).is_none());
    std::fs::write(root.join("profiles/p/mcp.yaml"), "servers: {}\n").unwrap();
    assert!(mcp_doctor_scope(crate::mcp::load(root, "p")).is_none());
    std::fs::write(root.join("profiles/p/mcp.yaml"), "servers: [oops\n").unwrap();
    assert!(matches!(mcp_doctor_scope(crate::mcp::load(root, "p")), Some(Err(_))));
    std::fs::write(root.join("profiles/p/mcp.yaml"), "servers:\n  loki: {url: http://x, tools: {q: {}}}\n").unwrap();
    assert!(matches!(mcp_doctor_scope(crate::mcp::load(root, "p")), Some(Ok(c)) if c.servers.contains_key("loki")));
}

#[test]
fn a_repo_whose_reviews_skip_its_checks_is_listed_until_decided() {
    let row = |commands: &str| review_checks_row("web", &serde_yaml::from_str(&format!("vcs: local\ncommands: {{{commands}}}")).unwrap());
    let r = row("test: t, setup_host: npm ci").expect("undecided");
    assert_eq!((r["name"].as_str(), r["warn"].as_bool()), (Some("Review checks (web)"), Some(true)));
    assert!(r["detail"].as_str().unwrap().contains("commands.setup_host_in_reviews"));
    for decided in ["test: t, setup_host: npm ci, setup_host_in_reviews: true", "test: t, setup_host: npm ci, setup_host_in_reviews: false",
        "test: t", "setup_host: npm ci"] {
        assert!(row(decided).is_none(), "{decided}");
    }
}
