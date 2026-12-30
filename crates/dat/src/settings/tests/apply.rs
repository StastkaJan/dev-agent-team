use super::*;

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("profiles/default")).unwrap();
    std::fs::create_dir(tmp.path().join("packages")).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::copy(
        root.join("profiles/default/profile.yaml"),
        tmp.path().join("profiles/default/profile.yaml"),
    )
    .unwrap();
    tmp
}

/// Settings › Workspace shows each repo's member overrides and the team profile's source.
#[test]
fn read_lists_repo_overrides_and_the_profile_source() {
    let tmp = fixture();
    std::fs::write(tmp.path().join("profiles/default/repos.yaml"), "r:\n  vcs: local\n  source: src\n  base: main\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("config/local/default")).unwrap();
    std::fs::write(tmp.path().join("config/local/default/repos.yaml"), "r:\n  run_on: local\n  base: main\n").unwrap();
    let v = read(tmp.path()).unwrap();
    assert_eq!(v["repo_info"]["r"]["overrides"], json!(["run_on"]), "base is the team's value, so not an override");
    assert_eq!(v["repo_info"]["r"]["run_on"], "local");
    assert!(v["profile_source"]["dir"].as_str().unwrap().ends_with("profiles/default"));
    assert_eq!((v["member"].clone(), v["forbid"].clone()), (Value::Null, json!([])));
}

#[test]
fn secrets_are_private_not_echoed_and_cannot_inject_other_keys() {
    let tmp = fixture();
    atomic_write(
        &tmp.path().join(".env"),
        b"# preserved\nOTHER=keep\nGITHUB_TOKEN=old\nGITHUB_TOKEN=duplicate\n",
        false,
    )
    .unwrap();
    let before = revision(tmp.path()).unwrap();
    save_secret(tmp.path(), "GITHUB_TOKEN", "example-private-token").unwrap();
    let text = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
    assert!(text.contains("# preserved\nOTHER=keep\n"));
    assert_eq!(text.matches("GITHUB_TOKEN=").count(), 1);
    let exposed = read(tmp.path()).unwrap().to_string();
    assert!(!exposed.contains("example-private-token"));
    assert!(exposed.contains("configured"));
    assert_ne!(before, revision(tmp.path()).unwrap());
    assert!(save_secret(tmp.path(), "GITHUB_TOKEN", "x\nOTHER=injected").is_err());
    assert!(save_secret(tmp.path(), "PATH", "x").is_err());
    assert_eq!(
        text,
        std::fs::read_to_string(tmp.path().join(".env")).unwrap()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(tmp.path().join(".env"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    save_secret(tmp.path(), "GITHUB_TOKEN", " \"pasted=tok\"\n").unwrap();
    assert_eq!(config::secrets(tmp.path()).unwrap()["GITHUB_TOKEN"], "pasted=tok");
    save_secret(tmp.path(), "GITHUB_TOKEN", "").unwrap();
    assert!(!config::secrets(tmp.path())
        .unwrap()
        .contains_key("GITHUB_TOKEN"));
}

#[tokio::test]
async fn settings_preserve_repo_commands_and_reject_bad_saves_before_writing() {
    let tmp = fixture();
    let path = tmp.path().join("profiles/default/repos.yaml");
    std::fs::write(&path, "calc:\n  vcs: github\n  workspace: org\n  source: /tmp/calc\n  base: main\n  commands:\n    test: npm test\n").unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let mut data = read(tmp.path()).unwrap();
    let payload = |data: &Value| json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"], "repos": data["repos"]});
    data["app_packages"] = json!([]);
    apply(tmp.path(), &conn, "save", payload(&data))
        .await
        .unwrap();
    assert_eq!(
        profile::load(tmp.path(), "default").unwrap().repos["calc"]
            .commands
            .test
            .as_deref(),
        Some("npm test")
    );
    assert!(
        !profile::load(tmp.path(), "default")
            .unwrap()
            .features()
            .coding
    );
    let before = std::fs::read_to_string(&path).unwrap();
    data["repos"][0]["project"] = "../unsafe".into();
    assert!(apply(tmp.path(), &conn, "save", payload(&data))
        .await
        .is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    // The team profile is untouched; the change lives in the personal overlay.
    assert!(document(&tmp.path().join("profiles/default/profile.yaml")).unwrap().get("app_packages").is_none());
    let profile_path = tmp.path().join("config/local/default/profile.yaml");
    assert!(document(&profile_path).unwrap()["app_packages"]
        .as_sequence()
        .unwrap()
        .is_empty());
}

/// `apply(action)` on its own thread, started while the test holds `settings_lock`.
fn apply_on_a_thread(root: &Path, action: &'static str, input: Value) -> std::thread::JoinHandle<Result<Value>> {
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let conn = crate::db::open(&root.join("state.db")).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(apply(&root, &conn, action, input))
    })
}

#[test]
fn reset_waits_for_the_lock_and_keeps_the_workers() {
    let tmp = fixture();
    let local = tmp.path().join("config/local/default");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("profile.yaml"), "review: {auto: true}\n# mine\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, jobs: 2}\n").unwrap();
    std::fs::write(local.join("repos.yaml"), "calc: {vcs: local, source: /tmp/calc}\n").unwrap();
    assert_eq!(read(tmp.path()).unwrap()["overrides"], true);
    let lock = settings_lock(tmp.path()).unwrap();
    let reset = apply_on_a_thread(tmp.path(), "reset", json!({}));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!reset.is_finished() && local.join("repos.yaml").exists(), "reset waits for settings_lock");
    drop(lock);
    let after = reset.join().unwrap().unwrap();
    assert!(!local.join("repos.yaml").exists());
    let p = profile::load(tmp.path(), "default").unwrap();
    assert!(!p.review.auto, "the overrides are gone");
    assert_eq!(p.workers["desk"].jobs, 2, "the workers stay");
    let text = std::fs::read_to_string(local.join("profile.yaml")).unwrap();
    assert!(text.starts_with("workers:") && !text.contains("review"), "{text}");
    assert_eq!(after["overrides"], false, "a workers-only local file overrides nothing");
    // Without workers, the local layer goes entirely.
    std::fs::write(local.join("profile.yaml"), "review: {auto: true}\n").unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
        .block_on(apply(tmp.path(), &conn, "reset", json!({}))).unwrap();
    assert!(!local.exists());
}

#[test]
fn reset_keeps_remote_access() {
    let tmp = fixture();
    let local = tmp.path().join("config/local/default");
    std::fs::create_dir_all(&local).unwrap();
    let secret = "s".repeat(43);
    std::fs::write(local.join("profile.yaml"), format!("review: {{auto: true}}\nworkers:\n  desk: {{ssh: mrc@desk.lan, root: ~/w, jobs: 2}}\nremote:\n  listen: [\"127.0.0.1:7777\"]\n  relay: {{url: \"wss://relay.example\", secret: {secret}}}\n")).unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let after = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
        .block_on(apply(tmp.path(), &conn, "reset", json!({}))).unwrap();
    let text = std::fs::read_to_string(local.join("profile.yaml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
    assert_eq!(doc["workers"]["desk"]["jobs"], 2);
    assert_eq!(doc["remote"]["relay"]["secret"], secret.as_str());
    assert_eq!(doc["remote"]["listen"][0], "127.0.0.1:7777");
    assert!(!text.contains("review"), "{text}");
    assert_eq!(after["overrides"], false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(local.join("profile.yaml")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn a_settings_save_reads_the_file_under_the_lock() {
    let tmp = fixture();
    let local = tmp.path().join("config/local/default");
    let data = read(tmp.path()).unwrap();
    let payload = json!({"profile": data["profile"], "app_packages": [], "tracker": data["tracker"], "review_auto": true, "repos": data["repos"]});
    let lock = settings_lock(tmp.path()).unwrap();
    let save = apply_on_a_thread(tmp.path(), "save", payload);
    std::thread::sleep(std::time::Duration::from_millis(300));
    // A `dat worker add` holding the lock meanwhile.
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("profile.yaml"), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n").unwrap();
    drop(lock);
    save.join().unwrap().unwrap();
    let p = profile::load(tmp.path(), "default").unwrap();
    assert!(p.review.auto, "the save landed");
    assert!(p.workers.contains_key("desk"), "and kept the worker added before it took the lock");
}

#[tokio::test]
async fn provider_and_project_are_sufficient_for_new_repositories() {
    let tmp = fixture();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let data = read(tmp.path()).unwrap();
    let mut input = json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"],
        "repos": [{"vcs": "github", "project": "team-a/calc"}, {"vcs": "gitlab", "project": "team-b/calc", "api_url": "https://gitlab.example.com/api/v4"}]});
    apply(tmp.path(), &conn, "save", input.clone()).await.unwrap();
    let profile = profile::load(tmp.path(), "default").unwrap();
    assert_eq!(profile.repos.len(), 2);
    for repo in profile.repos.values() {
        assert!(repo.base.is_empty());
        assert!(repo.source_path().unwrap().starts_with(tmp.path().join("data/repos")));
    }
    assert!(profile.repos.contains_key("calc"));
    let gitlab = &profile.repos["gitlab-team-b-calc"];
    assert_eq!(gitlab.api_url, "https://gitlab.example.com/api/v4");
    assert!(gitlab.source_path().unwrap().starts_with(tmp.path().join("data/repos/gitlab/gitlab-example-com-443")));
    // Machine-specific checkout paths never land in the shared profile.
    assert!(!tmp.path().join("profiles/default/repos.yaml").exists());
    let saved = std::fs::read_to_string(tmp.path().join("config/local/default/repos.yaml")).unwrap();
    assert!(!saved.contains("source"), "{saved}");
    input["repos"][1] = input["repos"][0].clone();
    assert!(apply(tmp.path(), &conn, "save", input).await.is_err());
    assert_eq!(profile::load(tmp.path(), "default").unwrap().repos.len(), 2);
    std::fs::remove_dir_all(tmp.path().join("config/local")).unwrap();
    // A teammate's checkout path that doesn't exist here falls back to a managed clone.
    std::fs::write(tmp.path().join("profiles/default/repos.yaml"),
        "calc:\n  vcs: github\n  project: team-a/calc\n  source: ~/not-on-this-machine/calc\n").unwrap();
    let repo = &profile::load(tmp.path(), "default").unwrap().repos["calc"];
    assert_eq!(repo.source_path().unwrap(), tmp.path().join("data/repos/github/team-a/calc.git"));
    std::fs::write(tmp.path().join("profiles/default/repos.yaml"),
        "calc:\n  vcs: local\n  source: sandbox/calc\n").unwrap();
    let repo = &profile::load(tmp.path(), "default").unwrap().repos["calc"];
    assert_eq!(repo.source_path().unwrap(), tmp.path().join("sandbox/calc"));
}

#[tokio::test]
async fn gitlab_repository_urls_set_the_instance_and_project() {
    let tmp = fixture();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let data = read(tmp.path()).unwrap();
    let mut input = json!({"profile": data["profile"], "app_packages": data["app_packages"], "tracker": data["tracker"], "review_auto": data["review_auto"],
        "repos": [{"vcs": "gitlab", "project": "https://gitlab.example.com/r2b2/ui"},
            {"vcs": "gitlab", "project": " https://gitlab.example.com/group/subgroup/other.git/ "}]});
    apply(tmp.path(), &conn, "save", input.clone()).await.unwrap();
    let p = profile::load(tmp.path(), "default").unwrap();
    assert_eq!(p.repos["ui"].project, "r2b2/ui");
    assert_eq!(p.repos["ui"].api_url, "https://gitlab.example.com/api/v4");
    assert_eq!(p.repos["other"].project, "group/subgroup/other");
    for bad in ["http://gitlab.example.com/r2b2/ui", "https://user:secret@gitlab.example.com/r2b2/ui", "https://gitlab.example.com/r2b2/ui?token=secret", "https://gitlab.example.com/r2b2/ui/-/tree/main", "https://gitlab.example.com/r2b2/../ui"] {
        input["repos"][0]["project"] = bad.into();
        assert!(apply(tmp.path(), &conn, "save", input.clone()).await.is_err(), "{bad}");
    }
    input["repos"][0]["project"] = "https://gitlab.example.com/r2b2/ui".into();
    input["repos"][0]["api_url"] = "https://gitlab.com/api/v4".into();
    assert!(apply(tmp.path(), &conn, "save", input).await.is_err());
    assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["ui"].api_url, "https://gitlab.example.com/api/v4");
}

#[tokio::test]
async fn changing_gitlab_host_replaces_the_previous_checkout() {
    let tmp = fixture();
    let checkout = tmp.path().join("old-checkout");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    std::fs::write(tmp.path().join("profiles/default/repos.yaml"), format!(
        "calc:\n  vcs: gitlab\n  project: team/calc\n  api_url: https://old.example.com/api/v4\n  source: {}\n  base: main\n", checkout.display())).unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let mut data = read(tmp.path()).unwrap();
    data["repos"][0]["api_url"] = "https://new.example.com/api/v4".into();
    let payload = |d: &Value| json!({"profile": d["profile"], "app_packages": d["app_packages"], "tracker": d["tracker"], "review_auto": d["review_auto"], "repos": d["repos"]});
    apply(tmp.path(), &conn, "save", payload(&data)).await.unwrap();
    let p = profile::load(tmp.path(), "default").unwrap();
    assert_eq!(p.repos["calc"].source_path().unwrap(), tmp.path().join("data/repos/gitlab/new-example-com-443/team/calc.git"));
    assert!(p.repos["calc"].base.is_empty());
    assert!(checkout.join(".git").exists());
    let mut invalid = read(tmp.path()).unwrap();
    invalid["repos"][0]["api_url"] = "https://user:secret@gitlab.example.com/api/v4".into();
    assert!(apply(tmp.path(), &conn, "save", payload(&invalid)).await.is_err());
    assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["calc"].api_url, "https://new.example.com/api/v4");
}

#[tokio::test]
async fn chat_overlay_keeps_the_old_file_when_the_profile_breaks() {
    let tmp = fixture();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let path = profile::overlay_dir(tmp.path(), "default").join("repos.yaml");
    let ok = "calc:\n  vcs: github\n  workspace: me\n  base: main\n";
    apply(tmp.path(), &conn, "overlay", json!({"file": "repos.yaml", "content": ok})).await.unwrap();
    assert_eq!(profile::load(tmp.path(), "default").unwrap().repos["calc"].workspace, "me");
    let bad = "calc: [1, 2]\n";
    assert!(apply(tmp.path(), &conn, "overlay", json!({"file": "repos.yaml", "content": bad})).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ok);
    assert!(apply(tmp.path(), &conn, "overlay", json!({"file": "../../.env", "content": "X=1"})).await.is_err());
}

#[tokio::test]
async fn chat_skill_lands_in_the_skills_folder() {
    let tmp = fixture();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let md = "---\nname: deploy\ndescription: How we deploy\n---\nSteps.\n";
    apply(tmp.path(), &conn, "skill", json!({"name": "deploy", "content": md})).await.unwrap();
    assert_eq!(std::fs::read_to_string(tmp.path().join("skills/deploy/SKILL.md")).unwrap(), md);
    for (name, content) in [("../x", md), ("x", "no frontmatter"), ("x", "---\nname: x\n---\n")] {
        assert!(apply(tmp.path(), &conn, "skill", json!({"name": name, "content": content})).await.is_err(), "{name} {content}");
    }
}

/// Settings › Repos › Set token: the value lands in .env, only its key in the personal
/// repos.yaml, git and the API use it, and `dat settings` shows at most its last 4 characters.
#[tokio::test]
async fn a_repo_gets_its_own_token_which_is_never_shown() {
    let tmp = fixture();
    std::fs::write(tmp.path().join("profiles/default/repos.yaml"), "web-app: {vcs: github, project: o/web}
bb: {vcs: bitbucket, project: w/bb}
").unwrap();
    save_secret(tmp.path(), "GITHUB_TOKEN", "ghp_connection_token_c3d4").unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let input = json!({"repo": "web-app", "token": "ghp_repo_own_token_a1b2"});
    let v = apply(tmp.path(), &conn, "repo-token", input).await.unwrap();
    let shown = v.to_string();
    assert!(!shown.contains("ghp_repo_own_token") && !shown.contains("ghp_connection_token"), "no secret value: {shown}");
    assert_eq!(v["repo_info"]["web-app"]["token_secret"], "REPO_WEB_APP_TOKEN");
    let hint = |k: &str| v["secrets"].as_array().unwrap().iter().find(|s| s["key"] == k).unwrap()["hint"].clone();
    assert_eq!((hint("REPO_WEB_APP_TOKEN"), hint("GITHUB_TOKEN")), (json!("a1b2"), json!("c3d4")));
    assert_eq!(v["repo_info"]["web-app"]["overrides"], json!([]), "the token column shows it, not overrides");
    let local = std::fs::read_to_string(tmp.path().join("config/local/default/repos.yaml")).unwrap();
    assert!(local.contains("token_secret: REPO_WEB_APP_TOKEN") && !local.contains("ghp_"), "{local}");
    assert!(!std::fs::read_to_string(tmp.path().join("profiles/default/repos.yaml")).unwrap().contains("token"), "never the team profile");
    let p = profile::load(tmp.path(), "default").unwrap();
    let repo = &p.repos["web-app"];
    assert_eq!(config::git_auth(tmp.path(), "github", "github.com", Some(repo)).unwrap(),
        Some(("x-access-token".into(), "ghp_repo_own_token_a1b2".into())), "git push/fetch for this repo");
    assert_eq!(config::git_auth(tmp.path(), "github", "github.com", None).unwrap().unwrap().1, "ghp_connection_token_c3d4", "other repos keep the connection");
    assert_eq!(config::provider_token(tmp.path(), repo, "github.com").unwrap().as_deref(), Some("ghp_repo_own_token_a1b2"));
    // Bitbucket needs the email; a short value shows no hint at all.
    assert!(apply(tmp.path(), &conn, "repo-token", json!({"repo": "bb", "token": "t"})).await.is_err());
    let v = apply(tmp.path(), &conn, "repo-token", json!({"repo": "bb", "token": "short", "user": "me@x.io"})).await.unwrap();
    assert_eq!(v["repo_info"]["bb"]["user_secret"], "REPO_BB_EMAIL");
    assert!(!v.to_string().contains("me@x.io") && !v.to_string().contains("\"short\""));
    let bb = profile::load(tmp.path(), "default").unwrap().repos["bb"].clone();
    assert_eq!(config::git_auth(tmp.path(), "bitbucket", "bitbucket.org", Some(&bb)).unwrap(), Some(("me@x.io".into(), "short".into())));
    // An empty token goes back to the connection's and removes the repo's keys.
    let v = apply(tmp.path(), &conn, "repo-token", json!({"repo": "web-app", "token": ""})).await.unwrap();
    assert!(v["repo_info"]["web-app"]["token_secret"].is_null());
    assert!(!config::secrets(tmp.path()).unwrap().contains_key("REPO_WEB_APP_TOKEN"));
    assert!(apply(tmp.path(), &conn, "repo-token", json!({"repo": "nope", "token": "x"})).await.is_err());
    assert!(apply(tmp.path(), &conn, "secret", json!({"key": "REPO_BB_TOKEN", "value": "x"})).await.is_err(), "repo keys only via repo-token");
}

#[tokio::test]
async fn a_new_token_clears_the_refusal_of_the_old_one() {
    let tmp = fixture();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let state = |id: &str, s: &str| crate::db::save_cred_state(&conn, &crate::db::CredState { id: id.into(), state: s.into(), until: Some(9), ..Default::default() }).unwrap();
    state("work", "invalid");
    state("home", "exhausted");
    for key in ["CLAUDE_TOKEN_WORK", "CLAUDE_TOKEN_HOME"] {
        apply(tmp.path(), &conn, "secret", json!({"key": key, "value": "sk-ant-new"})).await.unwrap();
    }
    let now = |id: &str| { let s = crate::db::cred_state(&conn, id).unwrap(); (s.state, s.until) };
    assert_eq!(now("work"), ("available".into(), None));
    assert_eq!(now("home"), ("exhausted".into(), Some(9)), "the plan's quota is the same with a new token");
}

#[tokio::test]
async fn deleting_a_credential_removes_it_and_its_token_but_never_the_last() {
    let tmp = fixture();
    save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "sk-ant-work").unwrap();
    save_secret(tmp.path(), "CODEX_TOKEN_HOME", "sk-proj-home").unwrap();
    let conn = crate::db::open(&tmp.path().join("state.db")).unwrap();
    let v = apply(tmp.path(), &conn, "credential-remove", json!({"id": "home"})).await.unwrap();
    assert_eq!(v["credentials"].as_array().unwrap().len(), 1);
    assert!(!config::secrets(tmp.path()).unwrap().contains_key("CODEX_TOKEN_HOME"), "the token is deleted");
    let e = apply(tmp.path(), &conn, "credential-remove", json!({"id": "work"})).await.unwrap_err().to_string();
    assert!(e.contains("last enabled credential"), "{e}");
    assert!(config::secrets(tmp.path()).unwrap().contains_key("CLAUDE_TOKEN_WORK"));
    assert!(apply(tmp.path(), &conn, "credential-remove", json!({"id": "gone"})).await.is_err());
    // With an explicit pool the entry goes too (save_secret's pool path).
    save_secret(tmp.path(), "CLAUDE_TOKEN_SPARE", "sk-ant-spare").unwrap();
    atomic_write(&tmp.path().join("config/credentials.yaml"), b"credentials: [{id: work}, {id: spare}]\n", false).unwrap();
    apply(tmp.path(), &conn, "credential-remove", json!({"id": "spare"})).await.unwrap();
    assert_eq!(config::load_credentials(tmp.path()).unwrap().iter().map(|c| c.id.clone()).collect::<Vec<_>>(), ["work"]);
    assert!(!std::fs::read_to_string(tmp.path().join("config/credentials.yaml")).unwrap().contains("spare"));
}

#[test]
fn explicit_pool_accepts_and_removes_new_claude_credentials() {
    let tmp = fixture();
    atomic_write(
        &tmp.path().join("config/credentials.yaml"),
        b"credentials: []\n",
        false,
    )
    .unwrap();
    save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "sk-ant-test").unwrap();
    assert_eq!(config::load_credentials(tmp.path()).unwrap()[0].id, "work");
    save_secret(tmp.path(), "CLAUDE_TOKEN_WORK", "").unwrap();
    assert!(config::load_credentials(tmp.path()).unwrap().is_empty());
}

#[tokio::test]
async fn installer_rejects_unsafe_sources_without_fetching() {
    let tmp = fixture();
    for url in [
        "file:///tmp/pkg",
        "ssh://git@github.com/team/pkg",
        "https://user:secret@github.com/team/pkg",
        "https://github.com/team/pkg?token=secret",
    ] {
        assert!(install(tmp.path(), json!({"url": url})).await.is_err());
    }
    assert!(install(
        tmp.path(),
        json!({"url": "https://github.com/team/pkg", "subdir": "../escape"})
    )
    .await
    .is_err());
}
