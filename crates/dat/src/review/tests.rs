use serde_json::json;

#[test]
fn review_checks_run_only_where_they_can() {
    use super::review_checks_skip;
    let repo = |y: &str| serde_yaml::from_str::<crate::profile::Repo>(&format!("vcs: local\n{y}")).unwrap();
    assert_eq!(review_checks_skip(&repo(""), false), Some(vec![]), "no checks: nothing shown");
    assert_eq!(review_checks_skip(&repo("commands: {test: t}"), false), None);
    assert_eq!(review_checks_skip(&repo("commands: {test: t}"), true), None, "a worker runs plain checks");
    let host = repo("commands: {test: t, setup_host: npm ci}");
    let allowed = repo("commands: {test: t, setup_host: npm ci, setup_host_in_reviews: true}");
    let refused = repo("commands: {test: t, setup_host: npm ci, setup_host_in_reviews: false}");
    assert_eq!(review_checks_skip(&allowed, false), None);
    for (repo, worker, why) in [(&host, false, "setup_host_in_reviews: true"), (&refused, false, "setup_host_in_reviews: true"),
        (&host, true, "on a worker"), (&allowed, true, "on a worker")] {
        let skipped = review_checks_skip(repo, worker).unwrap();
        assert!(skipped[0]["ok"].is_null() && skipped[0]["tail"].as_str().unwrap().contains(why), "{skipped:?}");
    }
    assert_eq!(review_checks_skip(&repo("commands: {setup_host: npm ci}"), false), Some(vec![]), "no checks: nothing shown");
}

#[test]
fn earlier_comments_carry_until_addressed_and_never_post_twice() {
    use super::*;
    // Pass 1 posted one comment; pass 2 starts with it as p1.
    let posted = vec![json!({"file": "a.rs", "line": 10, "text": "x can overflow", "vcs_id": "41", "thread_id": "41"})];
    let prev = carry_previous(&[], &BTreeMap::new(), posted);
    assert_eq!(prev[0]["id"], "p1");
    // A reviewer says it's still open; nothing else posted: it stays p1 and shows as open.
    let mut r = Review { previous: prev.clone(), ..Default::default() };
    r.previous_status.insert("p1".into(), json!({"status": "open", "note": "still unchecked"}));
    let open = open_previous(&r);
    assert_eq!((open.len(), open[0]["note"].as_str()), (1, Some("still unchecked")));
    // An unedited team draft at a nearby line repeats it: dropped. Member text, or an edit, posts.
    r.findings = vec![json!({"file": "a.rs", "line": 12, "comment": "x can overflow here"})];
    let draft = json!({"file": "a.rs", "line": 12, "text": "x can overflow here", "source": "team"});
    assert_eq!(duplicate_of_open(&r, &draft, Some(12)).as_deref(), Some("p1"));
    let edited = json!({"file": "a.rs", "line": 12, "text": "x can overflow here, see #12", "source": "team"});
    assert_eq!(duplicate_of_open(&r, &edited, Some(12)), None);
    let mine = json!({"file": "a.rs", "line": 12, "text": "x can overflow here"});
    assert_eq!(duplicate_of_open(&r, &mine, Some(12)), None);
    assert_eq!(duplicate_of_open(&r, &draft, Some(20)), None, "more than 3 lines away");
    // Addressed: gone next pass; a new posted comment is renumbered after the open ones.
    r.previous_status.insert("p1".into(), json!({"status": "addressed"}));
    let next = carry_previous(&r.previous, &r.previous_status, vec![json!({"file": "b.rs", "line": 1, "text": "new"})]);
    assert_eq!(next.len(), 1);
    assert_eq!((next[0]["id"].as_str(), next[0]["file"].as_str()), (Some("p1"), Some("b.rs")));
}

use super::*;

#[test]
fn preview_shows_code_without_changing_checkout_or_review_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git").current_dir(source).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(source.join("code.rs"), "old\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "base"]);
    let base = run(&["rev-parse", "HEAD"]);
    run(&["checkout", "-qb", "feature"]);
    std::fs::write(source.join("code.rs"), "new\n").unwrap();
    run(&["commit", "-qam", "change"]);
    run(&["checkout", "-q", "main"]);
    run(&["update-ref", "refs/dat/repo-pr7/1/head", &base]);
    let before = run(&["show-ref"]);
    let (diff, head) = preview_diff(source, "feature", "main").unwrap();
    assert_eq!(head, run(&["rev-parse", "feature"]));
    assert!(diff.contains("-old\n+new"));
    assert_eq!(run(&["show-ref"]), before);
    assert_eq!(run(&["branch", "--show-current"]), "main");
    assert_eq!(std::fs::read_to_string(source.join("code.rs")).unwrap(), "old\n");
    assert!(preview_diff(source, "feature", "missing").is_err());
    assert_eq!(run(&["show-ref"]), before, "failed previews clean partial pins too");
}

#[tokio::test]
async fn manual_review_posts_once_and_rejects_invalid_or_stale_comments() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("source");
    std::fs::create_dir(&source).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git").current_dir(&source).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(source.join("code.rs"), "old\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "base"]);
    run(&["checkout", "-qb", "feature"]);
    std::fs::write(source.join("code.rs"), "new\n").unwrap();
    run(&["commit", "-qam", "change"]);
    let head = run(&["rev-parse", "HEAD"]);
    run(&["checkout", "-q", "main"]);
    let mut profile: crate::profile::Profile = serde_yaml::from_str(&format!("name: test\n{}", include_str!("../../../../profiles/default/profile.yaml"))).unwrap();
    let repo = serde_json::from_value(json!({"vcs": "local", "source": source, "base": "main"})).unwrap();
    profile.repos.insert("demo".into(), repo);
    let dir = root.join("data/local/prs/demo");
    std::fs::create_dir_all(&dir).unwrap();
    let record = dir.join("7.json");
    std::fs::write(&record, json!({"pr": {"id": 7, "url": "local://demo/pr/7"}, "branch": "feature", "dest": "main", "state": "OPEN"}).to_string()).unwrap();
    let comment = json!({"file": "code.rs", "line": 1, "text": " Please check this "});
    let submission = |verdict: &str, comments: Value| serde_json::from_value(json!({"head": head, "verdict": verdict, "comments": comments})).unwrap();
    let log = dir.join("7.review.jsonl");
    // Validate every comment before posting the first one.
    assert!(submit_manual(root, &profile, "demo", 7, submission("comment", json!([comment, {"file":"code.rs", "line":99, "text":"invalid"}]))).await.is_err());
    assert!(!log.exists());
    assert!(submit_manual(root, &profile, "demo", 7, submission("unknown", json!([]))).await.is_err());
    assert!(submit_manual(root, &profile, "demo", 7, submission("comment", json!([]))).await.is_err());
    for _ in 0..2 {
        submit_manual(root, &profile, "demo", 7, submission("request_changes", json!([comment]))).await.unwrap();
    }
    let posted = std::fs::read_to_string(&log).unwrap();
    assert_eq!(posted.lines().count(), 1, "retry must not duplicate comments");
    let posted: Value = serde_json::from_str(posted.trim()).unwrap();
    assert_eq!(posted["text"], "Please check this");
    assert_eq!(posted["head"], head);
    let rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(rec["my_review"], "request_changes");
    submit_manual(root, &profile, "demo", 7, submission("approve", json!([]))).await.unwrap();
    let rec: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(rec["my_review"], "approve");
    let lock_path = std::fs::read_dir(root.join("data/reviews/manual")).unwrap()
        .map(|entry| entry.unwrap().path()).find(|path| path.extension().is_some_and(|ext| ext == "lock")).unwrap();
    let lock = std::fs::File::open(lock_path).unwrap();
    // Another test's fork can hold a copy of the submit's lock fd until it execs: retry briefly.
    let mut tries = 0;
    while let Err(e) = lock.try_lock() {
        tries += 1;
        assert!(tries < 200, "{e:?}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(submit_manual(root, &profile, "demo", 7, submission("approve", json!([]))).await.unwrap_err().to_string().contains("already being submitted"));
    drop(lock);
    run(&["checkout", "-q", "feature"]);
    std::fs::write(source.join("code.rs"), "newer\n").unwrap();
    run(&["commit", "-qam", "new head"]);
    run(&["checkout", "-q", "main"]);
    let error = submit_manual(root, &profile, "demo", 7, submission("approve", json!([comment]))).await.unwrap_err();
    assert!(error.to_string().contains("PR changed"));
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    assert!(!root.join("data/state.db").exists(), "manual reviews do not create team runs");
}

#[test]
fn ticket_keys() {
    assert_eq!(ticket_key("feature-APP-6481").as_deref(), Some("APP-6481"));
    assert_eq!(ticket_key("feature/WEB-1814-gateway").as_deref(), Some("WEB-1814"));
    assert_eq!(ticket_key("WEB-1814: port gateway").as_deref(), Some("WEB-1814"));
    assert_eq!(ticket_key("no key here, PL-x"), None);
    // ponytail: key-shaped words match too; the tracker lookup just fails and is ignored.
    assert_eq!(ticket_key("fix UTF-8 bug").as_deref(), Some("UTF-8"));
}

#[test]
fn diff_anchors() {
    let d = "diff --git a/src/a.js b/src/a.js\n--- a/src/a.js\n+++ b/src/a.js\n@@ -10,3 +10,4 @@ fn\n ctx\n-old\n+new1\n+new2\n ctx2\n";
    let m = new_side_lines(d);
    assert_eq!(m["src/a.js"].iter().copied().collect::<Vec<_>>(), vec![10, 11, 12, 13]);
}

#[test]
fn coverage_from_transcript() {
    let s = concat!(
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/work/src/a.js"}}]}}"#, "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"path":"/work/src/b.js"}}]}}"#, "\n",
        "garbage\n"
    );
    assert_eq!(files_read(s).into_iter().collect::<Vec<_>>(), vec!["src/a.js"]);
}

#[test]
fn stop_rule() {
    assert_eq!(stop_after(1, 2, 4, 0, 0), None); // always at least min rounds
    assert_eq!(stop_after(2, 2, 4, 0, 0), Some(false));
    assert_eq!(stop_after(2, 2, 4, 1, 0), None); // still finding
    assert_eq!(stop_after(2, 2, 4, 0, 1), None); // a changed file nobody opened
    assert_eq!(stop_after(4, 2, 4, 2, 0), Some(true)); // cap, saturated
}

#[test]
fn lockfiles_and_security_hints() {
    assert!(ignored("app/package-lock.json") && ignored("dist/player.min.js") && !ignored("src/dist.ts"));
    assert!(security_relevant("+++ b/x\n+window.addEventListener('message', e => el.innerHTML = e.data)"));
    assert!(!security_relevant("-el.innerHTML = x\n+const y = 1"));
}
