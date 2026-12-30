use super::*;

/// ADR 0022: the light routes' bounds default, one may be set alone, `full` has none.
#[test]
fn route_bounds_default_and_override_one_field() {
    use crate::workflow::Route;
    assert_eq!(super::super::Routes::default().bounds(Route::Quick), Some((40, 2)));
    let r: super::super::Routes = serde_yaml::from_str("forbid: [full]\nstandard: {max_diff_lines: 500}\n").unwrap();
    assert_eq!((r.bounds(Route::Standard), r.bounds(Route::Full), r.forbid), (Some((500, 3)), None, vec![Route::Full]));
    assert!(serde_yaml::from_str::<super::super::Routes>("quick: {max_lines: 5}\n").is_err(), "a typo is refused");
}

#[test]
fn run_on_is_personal_and_names_a_machine() {
    use crate::host::Host;
    let tmp = tempfile::tempdir().unwrap();
    let workers = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\n";
    test_bundle(tmp.path(), &format!("{workers}run_on: desk\n"), "atlas: {vcs: local}\ncalc: {vcs: local}\n");
    let local_repos = tmp.path().join("config/local/t/repos.yaml");
    std::fs::write(&local_repos, "atlas: {run_on: lab}\n").unwrap();
    let p = load(tmp.path(), "t").unwrap();
    assert_eq!(p.default_host(Some("atlas")), (Host::Worker("lab".into()), "repo default"));
    assert_eq!(p.default_host(Some("calc")), (Host::Worker("desk".into()), "profile default"));
    assert_eq!(p.default_host(None), (Host::Worker("desk".into()), "profile default"));
    std::fs::write(&local_repos, "atlas: {run_on: local}\n").unwrap();
    assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("atlas")), (Host::Local, "repo default"));

    // The team layers never name machines.
    let team = tmp.path().join("profiles/t/profile.yaml");
    std::fs::write(&team, "run_on: desk\n").unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/t/profile.yaml: run_on belongs in config/local/t/profile.yaml"), "{e}");
    std::fs::remove_file(&team).unwrap();
    let team_repos = tmp.path().join("profiles/t/repos.yaml");
    std::fs::write(&team_repos, "atlas: {vcs: local, run_on: desk}\ncalc: {vcs: local}\n").unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/t/repos.yaml: atlas.run_on belongs in config/local/t/repos.yaml"), "{e}");
    std::fs::write(&team_repos, "atlas: {vcs: local, token_secret: REPO_ATLAS_TOKEN}\ncalc: {vcs: local}\n").unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("atlas.token_secret belongs in config/local/t/repos.yaml"), "a repo's own token is personal: {e}");
    std::fs::write(&team_repos, "atlas: {vcs: local}\ncalc: {vcs: local}\n").unwrap();

    // Only `local` or a configured worker.
    std::fs::write(&local_repos, "atlas: {run_on: gone}\n").unwrap();
    let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
    assert!(e.contains("repository atlas") && e.contains("run_on gone") && e.contains("`local`, desk, lab"), "{e}");

    // Nothing set: this machine.
    std::fs::write(&local_repos, "{}\n").unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), workers).unwrap();
    assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("atlas")), (Host::Local, "profile default"));
}

/// A managed clone made before the repo had its own token: its helper gets `--repo`, so Git
/// asks dat for this repo's token, not the connection's.
#[tokio::test]
async fn an_old_clone_asks_for_the_repos_own_token() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("data/repos/github/o/web.git");
    let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).output().unwrap().status.success());
    git(&["init", "-q", "--bare", source.to_str().unwrap()]);
    git(&["-C", source.to_str().unwrap(), "config", "--add", "credential.helper", "!'dat' git-credential --provider 'github' --host 'github.com'"]);
    std::fs::write(tmp.path().join(".env"), "REPO_WEB_TOKEN=own\n").unwrap();
    let repo: Repo = serde_yaml::from_str(&format!("{{vcs: github, project: o/web, source: {}, token_secret: REPO_WEB_TOKEN}}", source.display())).unwrap();
    repo.ensure_source(tmp.path(), "web").await.unwrap();
    let out = std::process::Command::new("git").args(["-C", source.to_str().unwrap(), "config", "--get-all", "credential.helper"]).output().unwrap();
    let helpers = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(helpers.lines().last().unwrap().ends_with("--repo 'web'"), "{helpers}");
}

#[test]
fn merge_and_render() {
    let mut base: Value = serde_yaml::from_str("a: {x: 1, y: 2}\nb: [1]").unwrap();
    merge(&mut base, serde_yaml::from_str("a: {y: 3}\nb: [2]").unwrap());
    assert_eq!(base, serde_yaml::from_str::<Value>("a: {x: 1, y: 3}\nb: [2]").unwrap());
    let mut d: Value = serde_yaml::from_str("a: {x: 1}").unwrap();
    merge(&mut d, serde_yaml::from_str("a: {x: null}").unwrap());
    assert_eq!(d, serde_yaml::from_str::<Value>("a: {}").unwrap());
    let team: Value = serde_yaml::from_str("r1: {vcs: github, base: main}\nr2: {vcs: gitlab}").unwrap();
    let want: Value = serde_yaml::from_str("r1: {vcs: github, base: dev}\nr3: {vcs: bitbucket}").unwrap();
    let overlay = diff(&team, &want).unwrap();
    assert_eq!(overlay, serde_yaml::from_str::<Value>("r1: {base: dev}\nr3: {vcs: bitbucket}\nr2: null").unwrap());
    let mut merged = team.clone();
    merge(&mut merged, overlay);
    assert_eq!(merged, want);
    assert!(diff(&want, &want).is_none());
    assert_eq!(render("feature-{{issue_key}} {{other}}", &[("issue_key", "PL-1")]), "feature-PL-1 {{other}}");
}

#[test]
fn loads_repo_profiles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let d = load(&root, "default").unwrap();
    assert_eq!(d.tracker.trigger_keyword, "@claude");
    assert!(d.features().coding && d.features().reviews);
    assert!(!load(&root, "e2e").unwrap().repos.is_empty());
}
