use super::*;

#[tokio::test]
async fn a_force_push_after_round_one_starts_a_new_pass_on_the_new_head() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let h1 = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    let h2 = w.force_push_pr();
    assert_ne!(h1, h2);
    // My submission was made on h1; the PR is now at h2. Posting it would misplace it:
    // it is refused, my comment is carried, and a new pass starts on h2.
    submit(&app, &key, json!({"verdict": "comment", "head": h1, "comments": [{"file": "f", "line": 1, "text": "mine"}]}));
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewContext);
    assert!(!w.laptop.path().join("data/local/prs/calc/1.review.jsonl").exists(), "nothing posted to the moved PR");
    let stale: Vec<String> = app.db(|c| Ok(c.prepare("SELECT json FROM events WHERE team_id=?1 AND kind='review_stale'")?
        .query_map([&key], |r| r.get(0))?.collect::<Result<_, _>>()?)).unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(serde_json::from_str::<Value>(&stale[0]).unwrap()["reviewed"], json!(h1));
    step_until(&app, &key, IssueState::ReviewLoop).await;
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.since.as_deref()), (2, h2.as_str(), None), "rewritten: a full pass, never mixed");
    // The new pass offers my comment again, anchored on this machine (the checkout is the worker's).
    step_until(&app, &key, IssueState::MyReview).await;
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert!(r.carried.is_empty());
    let c = r.findings.iter().find(|x| x["source"] == "carried").expect("carried finding");
    assert_eq!((c["comment"].as_str(), c["carried_from"].as_str()), (Some("mine"), Some(h1.as_str())));
}

#[tokio::test]
async fn an_incremental_pass_beyond_the_workers_depth_reviews_the_laptops_diff() {
    let w = WorkerRun::new().await;
    let h1 = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    submit(&app, &key, json!({"verdict": "skip", "head": h1}));
    step_until(&app, &key, IssueState::ReviewWatch).await;
    let h2 = w.push_pr(DEFAULT_HISTORY_DEPTH as usize + 5);
    check_now(&app, &key);
    step_until(&app, &key, IssueState::MyReview).await;
    let ctx = app.load(&key).unwrap().2;
    let r = ctx.review.clone().unwrap();
    assert_eq!((r.head.as_str(), r.since.as_deref()), (h2.as_str(), Some(h1.as_str())));
    let snap = App::snapshot(&ctx).unwrap();
    assert_eq!(snap.pass().changed.len(), 1, "the commits touch one file");
    assert_eq!(crate::worker::testing::git(ctx.main.worktree.as_ref().unwrap(), &["rev-parse", "HEAD"]), h2);
}

#[tokio::test]
async fn a_dropped_connection_and_a_daemon_restart_mid_pass_finish_the_same_pass() {
    let mut w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    app.step(&key).await.unwrap();
    app.step(&key).await.unwrap(); // REVIEW_CONTEXT done: generation 1
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewLoop);
    app.remote("w").unwrap().drop_connection();
    w.daemon.take().unwrap().kill();
    w.daemon = Some(WorkerRun::spawn_daemon(w.worker.path(), &w.dat).await);
    step_until(&app, &key, IssueState::MyReview).await;
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert_eq!(r.gen, 1, "no new pass for a lost connection");
    let lost: u32 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE team_id=?1 AND kind='state' AND json_extract(json,'$.to')='ESCALATED'", [&key], |r| r.get(0))?)).unwrap();
    assert_eq!(lost, 0);
}

#[tokio::test]
async fn posting_and_watching_need_no_worker() {
    let mut w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let h1 = w.with_pr();
    let app = w.app_giving_up_after(300);
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    w.daemon.take().unwrap().kill();
    std::fs::remove_file(w.socket()).ok();
    submit(&app, &key, json!({"verdict": "approve", "head": h1, "comments": [{"file": "f", "line": 1, "text": "nice", "source": "me"}]}));
    step_until(&app, &key, IssueState::ReviewWatch).await;
    let posted = std::fs::read_to_string(w.laptop.path().join("data/local/prs/calc/1.review.jsonl")).unwrap();
    assert!(posted.contains("nice"), "{posted}");
    check_now(&app, &key);
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewWatch, "watching never waits for the worker");
}

#[tokio::test]
async fn a_second_laptop_cannot_take_a_review_checkout_another_owns() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::ReviewLoop).await;
    // Another root, so another laptop id.
    let other = crate::worker::remote::RemoteExecutor::new("w", &w.laptop.path().join("other"),
        crate::worker::remote::Transport::Unix(w.socket()), 1).unwrap();
    let exec: &dyn Executor = &other;
    let e = exec.forget(&key).await.unwrap_err().to_string();
    assert!(e.contains("belongs to another laptop"), "{e}");
    assert!(app.load(&key).unwrap().2.main.worktree.unwrap().exists());
}

/// Spec §9 "local dat and a worker on the same Docker" (pre-flight F25): reviews use no
/// boxes, so it comes down to two roots on one machine holding checkouts of the same key.
#[tokio::test]
async fn forgetting_a_workers_review_leaves_this_machines_checkout_of_the_same_key() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let mine = w.laptop.path().join("data/worktrees/calc-pr1");
    git::prepare_detached(&w.src, &mine, &w.base).unwrap();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    assert_eq!(key, "calc-pr1");
    step_until(&app, &key, IssueState::ReviewLoop).await;
    let exec: Arc<dyn Executor> = app.remote("w").unwrap();
    exec.forget(&key).await.unwrap();
    assert!(!app.load(&key).unwrap().2.main.worktree.unwrap().exists(), "the worker's checkout is gone");
    assert!(mine.exists(), "the worker root's forget never touches the laptop root");
}

/// ADR 0040: the implementer on a `uat:` repo gets the browser on the ticket's site; other roles,
/// reviews, repos without `uat:` and box repos don't.
#[test]
fn the_implementer_opens_the_tickets_site_in_a_browser() {
    let repo = |y: &str| serde_yaml::from_str::<profile::Repo>(y).unwrap();
    let site = repo("vcs: local\nuat: {local: {serve_at: 'https://uat.invalid/'}, hosts: ['*'], allow_hosts: [cdn.test], block_hosts: [analytics.test], debug_param: dbg=1}");
    let issue: Issue = serde_json::from_value(json!({"key": "K-1", "summary": "The chat button covers the footer",
        "description": "Website: https://www.site.test/ and https://analytics.test/x"})).unwrap();
    let ctx = Ctx { issue: Some(issue), fields: [("testing_url".to_string(), "https://m.site.test/a".to_string())].into(), ..Default::default() };
    let run = |ctx: &Ctx, role: &str, repo: &profile::Repo| {
        let (mut a, mut input) = (crate::config::test_agent(role), json!({}));
        site_browser(ctx, repo, &mut a, &mut input).unwrap();
        (a, input)
    };
    let (a, input) = run(&ctx, "implementer", &site);
    assert_eq!(a.image, runner::BROWSER_IMAGE);
    assert_eq!(input["browser"]["pages"], json!(["https://m.site.test/a?dbg=1", "https://www.site.test/?dbg=1"]));
    assert_eq!(input["browser"]["any_page"], true);
    assert!(["cdn.test", "m.site.test", "www.site.test"].iter().all(|h| a.egress.iter().any(|e| e == h)), "{:?}", a.egress);
    assert!(!a.egress.iter().any(|e| e == "analytics.test"), "{:?}", a.egress);
    assert!(input["site"].as_str().unwrap().contains("mcp__browser__"));

    let untouched = |(a, input): (Agent, Value)| a.image != runner::BROWSER_IMAGE && input.get("browser").is_none();
    assert!(untouched(run(&ctx, "chunk_reviewer", &site)));
    assert!(untouched(run(&ctx, "implementer", &repo("vcs: local"))));
    assert!(untouched(run(&ctx, "implementer", &repo("vcs: local\nuat: {local: {serve_at: x}}\nstack: {compose: c.yml, service: app}"))));
    assert!(untouched(run(&Ctx { review: Some(Default::default()), ..ctx.clone() }, "implementer", &site)));
    assert!(untouched(run(&Ctx::default(), "implementer", &site)));
}
