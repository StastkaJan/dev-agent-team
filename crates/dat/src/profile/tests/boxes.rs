use super::*;

#[test]
fn boxes_limits_validate() {
    assert!(Boxes::default().check().is_ok());
    assert!(Boxes { memory_budget: Some("16g".into()), max: 1 }.check().is_ok());
    assert!(Boxes { memory_budget: Some("lots".into()), max: 2 }.check().is_err());
    assert!(Boxes { memory_budget: None, max: 0 }.check().unwrap_err().to_string().contains("at least 1"));
}

fn stack_repo(extra: &str) -> Repo {
    serde_yaml::from_str(&format!("vcs: gitlab\nstack:\n  service: app\n{extra}")).unwrap()
}

#[test]
fn stack_files_take_path_from_entries() {
    let r = stack_repo("  compose: c.yml\n  files: [.env.local, {path: .env.box, from: ~/x}]\n");
    r.check_stack().unwrap();
    let s = r.stack.unwrap();
    assert_eq!(s.patterns(), [".env.local", ".env.box"]);
    let m = s.mapped();
    assert_eq!(m.len(), 1);
    assert!(m[0].1.starts_with(std::env::var("HOME").unwrap()));
}

#[test]
fn agent_shell_needs_compose() {
    let e = stack_repo("  dockerfile: D\n  agent_shell: true\n").check_stack().unwrap_err().to_string();
    assert!(e.contains("agent_shell needs `compose`"), "{e}");
    stack_repo("  compose: c.yml\n  agent_shell: true\n").check_stack().unwrap();
}

#[test]
fn mapped_path_has_no_glob() {
    let e = stack_repo("  compose: c.yml\n  files: [{path: 'a/*.env', from: x}]\n").check_stack().unwrap_err().to_string();
    assert!(e.contains("no globs"), "{e}");
}

#[test]
fn from_file_must_be_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("s");
    std::fs::write(&f, "x").unwrap();
    let mode = |m| std::fs::set_permissions(&f, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o644);
    assert!(check_from_file(&f).unwrap_err().to_string().contains("mode 0600 or 0400"));
    mode(0o600);
    check_from_file(&f).unwrap();
    mode(0o400);
    check_from_file(&f).unwrap();
    assert!(check_from_file(d.path()).is_err());
    // Grill X-10: private but unreadable for dat, so never redacted.
    for m in [0o200, 0o000] {
        mode(m);
        assert!(check_from_file(&f).is_err(), "{m:o}");
    }
    mode(0o600);
}

#[test]
fn stack_config_parses_and_validates() {
    let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
stack:
  compose: docker-compose.yml
  service: app
  workdir: /var/docker/backend
  user: "1000"
  preload_images:
    - atlas-rabbit
    - {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: "1000"}}
  files: [.env, "backend/src/*/config/config.local.neon"]
  prepare: mkdir -p .worktrees.d
  memory: 10g
  cpus: 8
"#).unwrap();
    repo.check_stack().unwrap();
    let s = repo.stack.as_ref().unwrap();
    assert_eq!(s.max_boxes, 2);
    assert_eq!(s.preload_images[0], PreloadImage::Plain("atlas-rabbit".into()));
    assert_eq!(s.preload_images[1].image(), "atlas-app");
    assert_eq!(parse_bytes(&s.memory).unwrap(), 10 << 30);
    assert_eq!(s.network, NetworkMode::Proxy, "proxy is the default");

    let bad = |yaml: &str| serde_yaml::from_str::<Repo>(yaml).unwrap().check_stack().unwrap_err().to_string();
    assert!(bad("vcs: local\nstack: {compose: a.yml, dockerfile: Dockerfile, service: app}").contains("exactly one"));
    assert!(bad("vcs: local\nstack: {compose: a.yml}").contains("service"));
    assert!(bad("vcs: local\ncommands: {setup_host: x}\nstack: {dockerfile: Dockerfile}").contains("setup_host"));
    assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, files: [../etc/passwd]}").contains("files"));
    for magic in [":(exclude)x", ":!x", ":/x"] {
        let err = bad(&format!("vcs: local\nstack: {{dockerfile: Dockerfile, files: ['{magic}']}}"));
        assert!(err.contains("pathspec"), "{magic}: {err}");
    }
    for ctx in ["../elsewhere", "_docker/../../x", "/etc", "/abs/context", ""] {
        let err = bad(&format!("vcs: local\nstack: {{dockerfile: Dockerfile, preload_images: [{{image: i, context: '{ctx}'}}]}}"));
        assert!(err.contains("preload_images"), "{ctx:?}: {err}");
    }
    serde_yaml::from_str::<Repo>("vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: i, context: _docker/app}]}").unwrap().check_stack().unwrap();
    assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, memory: lots}").contains("memory"));
    assert!(serde_yaml::from_str::<Repo>("vcs: local\nstack: {dockerfile: D, typo: 1}").is_err());
    let plain: Repo = serde_yaml::from_str("vcs: local").unwrap();
    plain.check_stack().unwrap();
    assert!(plain.registries.is_empty());
    let mode = |m: &str| serde_yaml::from_str::<Repo>(&format!("vcs: local\nstack: {{dockerfile: D, network: {m}}}")).map(|r| r.stack.unwrap().network);
    assert_eq!(mode("proxy").unwrap(), NetworkMode::Proxy);
    assert_eq!(mode("open").unwrap(), NetworkMode::Open);
    for junk in ["direct", "Open", "''", "[open]"] { assert!(mode(junk).is_err(), "{junk} accepted"); }
    serde_yaml::from_str::<Repo>("vcs: local\nstack: {compose: c.yml, service: app, cache: {app: [/root/.cache/composer]}}").unwrap().check_stack().unwrap();
    for p in ["root/.cache", "/", "/a/../etc", "/a:b", "''"] {
        let err = bad(&format!("vcs: local\nstack: {{compose: c.yml, service: app, cache: {{app: ['{p}']}}}}"));
        assert!(err.contains("cache"), "{p:?}: {err}");
    }
    assert!(bad("vcs: local\nstack: {dockerfile: D, cache: {app: [/x]}}").contains("compose"));
    // `egress:` with `open` is fine: it still applies to the agent containers.
    serde_yaml::from_str::<Repo>("vcs: local\negress: [x.example]\nstack: {dockerfile: D, network: open}").unwrap().check_stack().unwrap();
}

#[test]
fn byte_sizes() {
    assert_eq!(parse_bytes("512m").unwrap(), 512 << 20);
    assert_eq!(parse_bytes("1.5g").unwrap(), 3 << 29);
    assert_eq!(parse_bytes("2048").unwrap(), 2048);
    assert!(parse_bytes("").is_err());
    assert!(parse_bytes("8x").is_err());
}
