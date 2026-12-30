use super::*;

#[test]
fn a_repo_without_layout_gets_the_default_dirs() {
    let r: super::super::Repo = serde_yaml::from_str("vcs: local").unwrap();
    assert_eq!(r.expand("{src}|{tests}"), "src|tests");
}

/// Glob layouts spec §3: a value is a glob when it holds `*`, `?` or `[`; only `tests` may
/// be one, and then `src` is '.'.
#[test]
fn glob_layouts_are_detected_and_checked() {
    let layout = |src: &str, tests: &str| super::super::Layout { src: src.into(), tests: tests.into() };
    for g in ["**/*_test.go", "src/?.spec.ts", "t[0-9]/x"] { assert!(super::super::is_glob(g), "{g}"); }
    for d in ["tests", "backend/tests", "."] { assert!(!super::super::is_glob(d), "{d}"); }
    assert_eq!(layout(".", "**/*_test.go").tests_glob(), Some("**/*_test.go"));
    assert_eq!(layout("src", "tests").tests_glob(), None);
    for ok in [layout("src", "tests"), layout(".", "tests"), layout(".", "**/*_test.go"), layout(".", "**/*.test.ts")] {
        ok.check().unwrap();
    }
    for (bad, why) in [(layout("src/*", "tests"), "'.'"), (layout("src", "**/*_test.go"), "'.'"),
        (layout("**/*.go", "**/*_test.go"), "'.'"), (layout(".", "/abs/*_test.go"), "relative"),
        (layout(".", "../*_test.go"), "relative"), (layout(".", "a:b/*_test.go"), "relative"), (layout(".", "x/*,x"), "relative")] {
        let e = bad.check().unwrap_err().to_string();
        assert!(e.contains(why), "{bad:?}: {e}");
    }
    // Grill round 1, J: `*` doesn't cross `/` in a pathspec glob: one without `/` would only
    // match the root. Refused, with the glob that means "anywhere".
    let e = layout(".", "*.test.ts").check().unwrap_err().to_string();
    assert!(e.contains("**/*.test.ts"), "{e}");
    // Grill round 1, K: a directory layout with `?` or `[` in a name loads as before.
    for dirs in [layout("app", "spec[1]"), layout("src?", "tests"), layout("[x]", "t")] {
        dirs.check().unwrap();
        assert_eq!(dirs.tests_glob(), None, "{dirs:?}");
    }
    assert_eq!(layout(".", "spec[1]/x").tests_glob(), Some("spec[1]/x"), "with src '.' it is a glob");
    let tmp = tempfile::tempdir().unwrap();
    test_bundle(tmp.path(), "{}\n", "go: {vcs: local, layout: {src: pkg, tests: '**/*_test.go'}}\n");
    let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
    assert!(e.contains("repository go") && e.contains("layout"), "{e}");
}

/// Glob layouts spec §3–4: role paths expand to typed paths; the test author's `{src}` is
/// normalised to `mode: ro` with the tests writable; `{tests}/qa` is the top-level `qa`.
#[test]
fn workspace_paths_expand_on_a_glob_layout() {
    use crate::config::{Workspace, WsPath};
    let ws = |mode: &str, ro: &[&str], w: &[&str]| Workspace { mode: mode.into(),
        readonly: ro.iter().map(|s| WsPath::from(*s)).collect(), writable: w.iter().map(|s| WsPath::from(*s)).collect() };
    let go: super::super::Repo = serde_yaml::from_str("vcs: local\nlayout: {src: '.', tests: '**/*_test.go'}").unwrap();
    let g = || WsPath::Glob("**/*_test.go".into());
    let implementer = go.workspace(&ws("rw", &["{tests}"], &[])).unwrap();
    assert_eq!((implementer.mode.as_str(), implementer.readonly, implementer.writable), ("rw", vec![g()], vec![]));
    let author = go.workspace(&ws("rw", &["{src}"], &[])).unwrap();
    assert_eq!((author.mode.as_str(), author.readonly, author.writable), ("ro", vec![], vec![g()]));
    let qa = go.workspace(&ws("ro", &[], &["{tests}/qa"])).unwrap();
    assert_eq!((qa.mode.as_str(), qa.writable), ("ro", vec![WsPath::Dir("qa".into())]));
    assert_eq!(go.expand_path(&"{src}".into()).unwrap(), WsPath::AllBut("**/*_test.go".into()));
    assert_eq!(go.expand_path(&"docs".into()).unwrap(), WsPath::Dir("docs".into()));
    for (bad, why) in [(ws("rw", &["{tests}/fixtures"], &[]), "can't be built"), (ws("rw", &["{src}/x"], &[]), "can't be built"),
        (ws("rw", &["{src}", "docs"], &[]), "only path"), (ws("ro", &[], &["{src}"]), "glob may only"),
        (ws("ro", &["{tests}"], &[]), "glob may only"), (ws("rw", &[], &["{tests}"]), "glob may only")] {
        let e = go.workspace(&bad).unwrap_err().to_string();
        assert!(e.contains(why), "{bad:?}: {e}");
    }
    assert!(go.expand_path(&WsPath::Glob("x*".into())).is_err(), "globs come only from the layout");
    // Directory layouts: as today, textual.
    let dirs: super::super::Repo = serde_yaml::from_str("vcs: local\nlayout: {src: app, tests: spec}").unwrap();
    let w = dirs.workspace(&ws("ro", &[], &["{tests}/qa"])).unwrap();
    assert_eq!(w.writable, vec![WsPath::Dir("spec/qa".into())]);
    assert_eq!(dirs.workspace(&ws("rw", &["{src}"], &[])).unwrap().readonly, vec![WsPath::Dir("app".into())]);
    // Load time: a role path a glob layout can't build names the repo and the role.
    let tmp = tempfile::tempdir().unwrap();
    test_bundle(tmp.path(), "{}\n", "go: {vcs: local, layout: {src: '.', tests: '**/*_test.go'}}\ncalc: {vcs: local}\n");
    let p = load(tmp.path(), "t").unwrap();
    let agent = |w: Workspace| crate::config::Agent { workspace: w, ..crate::config::test_agent("r") };
    super::super::check_layouts(&p, &[("implementer".to_string(), agent(ws("rw", &["{tests}"], &[])))].into()).unwrap();
    let e = format!("{:#}", super::super::check_layouts(&p, &[("qa2".to_string(), agent(ws("ro", &[], &["{tests}/fixtures"])))].into()).unwrap_err());
    assert!(e.contains("repository go") && e.contains("role qa2"), "{e}");
}

#[test]
fn clone_tries_the_managed_token_before_ssh() {
    assert_eq!(clone_attempts("gitlab.example", "g/r", None), [("git@gitlab.example:g/r.git".to_string(), None)]);
    assert_eq!(clone_attempts("gitlab.example", "g/r", Some("!h".into())), [
        ("https://gitlab.example/g/r.git".to_string(), Some("!h".to_string())),
        ("git@gitlab.example:g/r.git".to_string(), None),
    ]);
}

#[test]
fn clone_error_keeps_gits_reason() {
    assert_eq!(clone_error(b"Cloning into bare repository 'x'...\nfatal: Authentication failed for 'https://h/r.git/'\n"),
        "fatal: Authentication failed for 'https://h/r.git/'");
    assert_eq!(clone_error(b"Cloning...\nPermission denied (publickey).\n"), "Permission denied (publickey).");
    assert_eq!(clone_error(b""), "git failed");
}

#[test]
fn repos_round_trip_as_json_for_workers() {
    let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
source: /src/atlas
uat: {url: "https://uat"}
commands: {test: "npm test"}
stack:
  compose: docker-compose.yml
  service: app
  preload_images: [atlas-rabbit, {image: atlas-app, context: _docker/app, build_args: {UID: "1000"}}]
  network: open
  history_depth: 50
"#).unwrap();
    let back: Repo = serde_json::from_value(serde_json::to_value(&repo).unwrap()).unwrap();
    assert_eq!(format!("{back:?}"), format!("{repo:?}"));
    assert_eq!(back.stack.unwrap().history_depth, Some(50));
    let plain: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D}").unwrap();
    assert_eq!(plain.stack.unwrap().history_depth, None);
}

#[test]
fn registries_parse_and_are_checked() {
    let repo: Repo = serde_yaml::from_str("vcs: local\nregistries:\n  - {name: gh, kind: npm, url: 'https://npm.pkg.github.com', secret: NPM_GH, scope: '@acme'}\n  - {name: packagist, kind: composer, url: 'https://repo.packagist.com/acme/', secret: PACKAGIST}\n").unwrap();
    repo.check_registries().unwrap();
    assert_eq!(repo.registries[0], Registry { name: "gh".into(), kind: RegistryKind::Npm, url: "https://npm.pkg.github.com".into(),
        secret: "NPM_GH".into(), scope: Some("@acme".into()) });
    assert_eq!((repo.registries[1].kind, repo.registries[1].scope.as_deref()), (RegistryKind::Composer, None));
    let bad = |entry: &str| serde_yaml::from_str::<Repo>(&format!("vcs: local\nregistries: [{entry}]")).unwrap().check_registries().unwrap_err().to_string();
    assert!(bad("{name: Gh, kind: npm, url: 'https://a.example', secret: S}").contains("lowercase"));
    assert!(bad("{name: a, kind: npm, url: 'http://a.example', secret: S}").contains("https://"));
    assert!(bad("{name: a, kind: npm, url: 'https://u:p@a.example', secret: S}").contains("without credentials"));
    assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: ''}").contains("secret"));
    assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: S, scope: acme}").contains("scope"));
    assert!(bad("{name: a, kind: composer, url: 'https://a.example', secret: S, scope: '@a'}").contains("scope"));
    assert!(bad("{name: a, kind: npm, url: 'https://a.example', secret: S}, {name: a, kind: npm, url: 'https://b.example', secret: T}").contains("twice"));
    assert!(serde_yaml::from_str::<Repo>("vcs: local\nregistries: [{name: a, kind: cargo, url: 'https://a.example', secret: S}]").is_err());
    assert!(serde_yaml::from_str::<Repo>("vcs: local\nregistries: [{name: a, kind: npm, url: 'https://a.example', secret: S, token: x}]").is_err());
    let boxed: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D}\nregistries: [{name: a, kind: npm, url: 'https://a.example', secret: S}]").unwrap();
    assert!(boxed.check_registries().unwrap_err().to_string().contains("stack"));
}
