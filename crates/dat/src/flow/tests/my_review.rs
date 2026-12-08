use super::*;

/// A local-VCS review of `calc` PR 7 waiting in MY_REVIEW. The checkout `src` has `feature`
/// at the reviewed head (a.txt: one → two); the PR record points at `feature`.
struct ReviewFixture { _tmp: tempfile::TempDir, app: App, key: String, src: PathBuf, prs: PathBuf }

fn review_fixture() -> ReviewFixture {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("calc");
    std::fs::create_dir_all(&src).unwrap();
    sh_git(&src, &["init", "-q", "-b", "master"]);
    std::fs::write(src.join("a.txt"), "one\n").unwrap();
    sh_git(&src, &["add", "."]);
    sh_git(&src, &["commit", "-qm", "base"]);
    let base = sh_git(&src, &["rev-parse", "HEAD"]);
    sh_git(&src, &["checkout", "-qb", "feature"]);
    std::fs::write(src.join("a.txt"), "two\n").unwrap();
    sh_git(&src, &["commit", "-qam", "change"]);
    let head = sh_git(&src, &["rev-parse", "HEAD"]);
    profile::test_bundle(tmp.path(), "{}\n", &format!("calc:\n  vcs: local\n  source: {}\n  base: master\n", src.display()));
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let prs = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&prs).unwrap();
    std::fs::write(prs.join("7.json"), json!({"pr": {"id": 7, "url": "local://calc/pr/7"}, "branch": "feature", "state": "OPEN"}).to_string()).unwrap();
    let info = crate::vcs::PrInfo { id: 7, state: "OPEN".into(), head: head.clone(), branch: "feature".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    let (_, _, mut ctx) = app.load(&key).unwrap();
    let r = ctx.review.as_mut().unwrap();
    r.head = head;
    r.merge_base = base;
    r.findings = vec![json!({"file": "a.txt", "line": 1, "comment": "team says", "anchor": "line", "severity": "nit"})];
    ctx.main.worktree = Some(src.clone());
    app.save_unchecked(&key, IssueState::Detected, IssueState::MyReview, None, &ctx).unwrap();
    ReviewFixture { _tmp: tmp, app, key, src, prs }
}

impl ReviewFixture {
    /// A submission as the app makes it: on this pass's head unless `answer` names one
    /// (`"head": null` = an old app's, without one).
    fn submit(&self, id: &str, mut answer: Value) {
        if answer.get("head").is_none() {
            answer["head"] = json!(self.app.load(&self.key).unwrap().2.review.unwrap().head);
        }
        self.app.db(|c| {
            c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES (?1, ?2, 'review', 'answered', ?3, 0)",
                params![id, self.key, answer.to_string()])?;
            Ok(())
        }).unwrap();
    }
    fn row_state(&self, kind: &str) -> Vec<String> {
        self.app.db(|c| {
            let mut s = c.prepare("SELECT state FROM inbox WHERE team_id=?1 AND kind=?2 ORDER BY created_at, id")?;
            let rows: Vec<String> = s.query_map(params![self.key, kind], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        }).unwrap()
    }
    fn posted(&self) -> Vec<Value> {
        std::fs::read_to_string(self.prs.join("7.review.jsonl")).unwrap_or_default()
            .lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
    fn set_state(&self, s: IssueState) {
        self.app.db(|c| { c.execute("UPDATE issues SET state=?2 WHERE key=?1", params![self.key, state_str(s)])?; Ok(()) }).unwrap();
    }
}

#[tokio::test]
async fn a_review_replies_on_an_open_earlier_comment_and_skips_a_repeated_draft() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    let r = ctx.review.as_mut().unwrap();
    r.previous = vec![json!({"id": "p1", "file": "a.txt", "line": 1, "text": "team says", "vcs_id": "c1", "thread_id": "c1"})];
    r.previous_status.insert("p1".into(), json!({"status": "open", "note": "not fixed"}));
    // The kept finding repeats p1; its comment is the draft's text.
    r.findings[0]["comment"] = json!("team says");
    f.app.save_ctx(&f.key, &ctx).unwrap();
    f.submit("sub-1", json!({"verdict": "comment", "summary": "",
        "comments": [{"file": "a.txt", "line": 1, "text": "team says", "source": "team"}],
        "previous_actions": [{"id": "p1", "action": "reply", "text": "Still not addressed: overflow."}]}));
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::ReviewWatch);
    let posted = f.posted();
    assert_eq!(posted, [json!({"reply_to": "c1", "text": "Still not addressed: overflow."})], "a reply, no new comment");
    let deduped: i64 = f.app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='comment_deduped'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(deduped, 1);
}

#[tokio::test]
async fn a_failed_post_keeps_my_review() {
    let f = review_fixture();
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    // The forge is down: the comment can't be written.
    std::fs::create_dir(f.prs.join("7.review.jsonl")).unwrap();
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::Escalated);
    assert_eq!(f.row_state("review"), ["answered"], "the submission outlives the outage");

    std::fs::remove_dir(f.prs.join("7.review.jsonl")).unwrap();
    f.set_state(IssueState::MyReview);
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::ReviewWatch);
    assert_eq!(f.row_state("review"), ["closed"]);
    assert_eq!(f.posted().len(), 1);
}

#[test]
fn a_state_save_waits_for_another_connections_write() {
    let f = review_fixture();
    let (state, prev, mut ctx) = f.app.load(&f.key).unwrap();
    // Another writer (an executor's event sink, the API) holds the write lock and commits
    // while the save is under way: the save must wait for it, not fail on a stale snapshot.
    let other = db::open(&f._tmp.path().join("data/state.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    db::event(&other, Some(&f.key), None, "job_log", &json!({})).unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        other.execute_batch("COMMIT").unwrap();
    });
    ctx.note = Some("saved".into());
    f.app.save_unchecked(&f.key, state, IssueState::ReviewWatch, prev, &ctx).unwrap();
    writer.join().unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!((state, ctx.note.as_deref()), (IssueState::ReviewWatch, Some("saved")));
}

fn stale_events(f: &ReviewFixture) -> Vec<Value> {
    f.app.db(|c| {
        let mut s = c.prepare("SELECT json FROM events WHERE team_id=?1 AND kind='review_stale'")?;
        let rows: Vec<String> = s.query_map([&f.key], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows.iter().map(|j| serde_json::from_str(j).unwrap()).collect())
    }).unwrap()
}

#[tokio::test]
async fn a_moved_pr_refuses_the_post_and_keeps_my_comments() {
    let f = review_fixture();
    let h1 = f.app.load(&f.key).unwrap().2.review.unwrap().head;
    // The author pushes again: the PR is now at h2, my submission was made on h1.
    std::fs::write(f.src.join("b.txt"), "new\n").unwrap();
    sh_git(&f.src, &["add", "."]);
    sh_git(&f.src, &["commit", "-qm", "more"]);
    f.submit("sub-1", json!({"verdict": "approve", "summary": "", "head": h1,
        "comments": [{"file": "a.txt", "line": 1, "text": "mine"}, {"file": "a.txt", "line": 1, "text": " "}]}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, mut ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::ReviewContext);
    assert!(f.posted().is_empty(), "nothing goes to a PR that moved");
    assert_eq!(f.row_state("review"), ["closed"]);
    let ev = stale_events(&f);
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["reviewed"], json!(h1));
    assert_eq!(ev[0]["kept"], 1);
    assert_eq!(ev[0]["verdict"], "approve");
    let r = ctx.review.as_ref().unwrap();
    assert_eq!(r.carried, [json!({"file": "a.txt", "line": 1, "text": "mine", "from": h1})]);

    assert_eq!(f.app.draft_ready(&f.key, &mut ctx).unwrap(), IssueState::MyReview);
    let r = ctx.review.as_ref().unwrap();
    assert!(r.carried.is_empty());
    let c = r.findings.iter().find(|x| x["source"] == "carried").expect("carried finding");
    assert_eq!(c["comment"], "mine");
    assert_eq!(c["carried_from"], json!(h1));
    assert_eq!(c["anchor"], "line");
    assert_eq!(c["severity"], "nit");
}

#[tokio::test]
async fn a_submission_from_an_earlier_pass_returns_to_my_review() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    f.app.db(|c| {
        c.execute("INSERT INTO inbox (id, team_id, kind, state, created_at) VALUES ('old-card', ?1, 'pr_review', 'open', 0)", [&f.key])?;
        Ok(())
    }).unwrap();
    ctx.inbox = Some("old-card".into());
    f.app.save_ctx(&f.key, &ctx).unwrap();
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "head": "0ld",
        "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::MyReview);
    assert!(f.posted().is_empty());
    assert_eq!(f.row_state("review"), ["closed"]);
    assert_eq!(f.row_state("pr_review"), ["closed", "open"], "a fresh card replaces the old one");
    assert_eq!(stale_events(&f).len(), 1);
    let r = ctx.review.unwrap();
    assert!(r.carried.is_empty());
    assert!(r.findings.iter().any(|x| x["source"] == "carried" && x["comment"] == "mine" && x["carried_from"] == "0ld"));
}

#[tokio::test]
async fn a_git_error_while_drafting_keeps_carried_comments() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    let r = ctx.review.as_mut().unwrap();
    let base = std::mem::replace(&mut r.merge_base, "no-such-rev".into());
    r.carried = vec![json!({"file": "a.txt", "line": 1, "text": "mine", "from": "0ld"}),
                     json!({"file": "b.txt", "line": 2, "text": "also mine", "from": "0ld"})];
    assert!(f.app.draft_ready(&f.key, &mut ctx).is_err());
    // `step` saves the ctx it escalates with.
    f.app.save_ctx(&f.key, &ctx).unwrap();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(ctx.review.as_ref().unwrap().carried.len(), 2, "the failure loses none of my comments");

    // Retry once git works again.
    ctx.review.as_mut().unwrap().merge_base = base;
    assert_eq!(f.app.draft_ready(&f.key, &mut ctx).unwrap(), IssueState::MyReview);
    let r = ctx.review.unwrap();
    assert!(r.carried.is_empty());
    let texts: Vec<_> = r.findings.iter().filter(|x| x["source"] == "carried").map(|x| x["comment"].clone()).collect();
    assert_eq!(texts, [json!("mine"), json!("also mine")]);
}

#[tokio::test]
async fn a_worker_review_drafts_carried_comments_from_this_machine() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    // The checkout is on the worker; this machine has the pinned pass in its source.
    ctx.main.source = Some(f.src.clone());
    ctx.main.worktree = Some("/on/the/worker/calc-pr7".into());
    crate::host::set_host(&mut ctx, Host::Worker("w".into()));
    ctx.review.as_mut().unwrap().carried = vec![json!({"file": "a.txt", "line": 1, "text": "mine", "from": "0ld"}),
                                                json!({"file": "z.txt", "line": 1, "text": "gone", "from": "0ld"})];
    assert_eq!(f.app.draft_ready(&f.key, &mut ctx).unwrap(), IssueState::MyReview);
    let r = ctx.review.unwrap();
    assert!(r.carried.is_empty());
    let anchors: Vec<_> = r.findings.iter().filter(|x| x["source"] == "carried").map(|x| (x["comment"].clone(), x["anchor"].clone())).collect();
    assert_eq!(anchors, [(json!("mine"), json!("line")), (json!("gone"), json!("outside_diff"))]);
}

#[tokio::test]
async fn a_pr_closed_while_posting_leaves_its_cleanup_with_the_done() {
    let f = review_fixture();
    // Submitted while watching: the watch posts it, and `post_review` finds the PR merged.
    f.set_state(IssueState::ReviewWatch);
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    std::fs::write(f.prs.join("7.json"), json!({"pr": {"id": 7, "url": "local://calc/pr/7"}, "branch": "feature", "state": "MERGED"}).to_string()).unwrap();
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::Done);
    assert!(f.posted().is_empty());
    assert_eq!(f.row_state("review"), ["closed"]);
    // `finish_review` wrote the DONE, so the step's own save of it adds no second row.
    let rows = f.app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!(rows.iter().map(|r| (r.key.as_str(), r.host.as_str())).collect::<Vec<_>>(), [(f.key.as_str(), "local")]);
}

#[tokio::test]
async fn a_retried_stale_refusal_carries_my_comments_once() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    let base = std::mem::replace(&mut ctx.review.as_mut().unwrap().merge_base, "no-such-rev".into());
    f.app.save_ctx(&f.key, &ctx).unwrap();
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "head": "0ld",
        "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, mut ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::Escalated);
    assert_eq!(f.row_state("review"), ["answered"]);

    ctx.review.as_mut().unwrap().merge_base = base;
    f.app.save_ctx(&f.key, &ctx).unwrap();
    f.set_state(IssueState::MyReview);
    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::MyReview);
    let r = ctx.review.unwrap();
    assert_eq!(r.findings.iter().filter(|x| x["source"] == "carried").count(), 1);
}

#[tokio::test]
async fn a_submission_without_a_head_is_treated_as_stale() {
    let f = review_fixture();
    // Saved before submissions named their head: it may be of any earlier pass.
    f.submit("sub-1", json!({"verdict": "approve", "summary": "", "head": null,
        "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    f.submit("sub-2", json!({"verdict": "skip", "summary": "", "head": null, "comments": []}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::MyReview);
    assert!(f.posted().is_empty(), "nothing posted on a guessed head");
    assert_eq!(stale_events(&f).len(), 1);
    let r = ctx.review.unwrap();
    assert!(r.verdict_set.is_none());
    assert!(r.findings.iter().any(|x| x["source"] == "carried" && x["comment"] == "mine"));

    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::MyReview, "a skip without a head doesn't end this pass");
    assert_eq!(f.row_state("review"), ["closed", "closed"]);
    assert!(ctx.review.unwrap().last_reviewed.is_none());
}

#[tokio::test]
async fn a_crash_after_posting_resumes_in_review_watch() {
    let f = review_fixture();
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "comments": [{"file": "a.txt", "line": 1, "text": "mine"}]}));
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    // The posting path runs, then the process dies before `step` saves the next state.
    let next = f.app.my_review(&f.key, &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::ReviewWatch);
    let (state, prev, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::ReviewWatch, "the next state commits with the submission");
    assert_eq!(prev, Some(IssueState::MyReview));
    assert_eq!(f.row_state("review"), ["closed"]);
    assert!(ctx.review.unwrap().last_reviewed.is_some());
    assert_eq!(f.posted().len(), 1);
    // The stepper's own save afterwards doesn't log the transition twice.
    f.app.step(&f.key).await.unwrap();
    let moves: i64 = f.app.db(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM events WHERE team_id=?1 AND kind='state' AND json_extract(json, '$.to')='REVIEW_WATCH'",
        [&f.key], |r| r.get(0))?)).unwrap();
    assert_eq!(moves, 1);
}

#[tokio::test]
async fn a_skip_from_an_earlier_pass_leaves_this_pass_alone() {
    let f = review_fixture();
    f.submit("sub-1", json!({"verdict": "skip", "summary": "", "head": "0ld", "comments": []}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::MyReview, "this pass still waits for my review");
    assert_eq!(f.row_state("review"), ["closed"]);
    assert!(ctx.review.unwrap().last_reviewed.is_none());
    let n: i64 = f.app.db(|c| Ok(c.query_row(
        "SELECT count(*) FROM events WHERE team_id=?1 AND kind='review_ignored'", [&f.key], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 1);
}

/// The author pushes again: the PR moves past the head the fixture reviewed.
fn push_more(f: &ReviewFixture) -> String {
    let h1 = f.app.load(&f.key).unwrap().2.review.unwrap().head;
    std::fs::write(f.src.join("b.txt"), "new\n").unwrap();
    sh_git(&f.src, &["add", "."]);
    sh_git(&f.src, &["commit", "-qm", "more"]);
    h1
}

#[tokio::test]
async fn a_stale_submission_carries_only_my_own_comments() {
    let f = review_fixture();
    let h1 = push_more(&f);
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "head": h1, "comments": [
        {"file": "a.txt", "line": 1, "text": "team says", "source": "team"},
        {"file": "a.txt", "line": 1, "text": "mine", "source": "me"}]}));
    f.app.step(&f.key).await.unwrap();
    let (_, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(ctx.review.unwrap().carried, [json!({"file": "a.txt", "line": 1, "text": "mine", "from": h1})]);
    assert_eq!(stale_events(&f)[0]["kept"], 1);
}

#[tokio::test]
async fn a_crash_after_refusing_a_stale_review_resumes_in_review_context() {
    let f = review_fixture();
    let h1 = push_more(&f);
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "head": h1, "comments": [
        {"file": "a.txt", "line": 1, "text": "mine", "source": "me"}]}));
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    // Refused, then the process dies before `step` saves the next state.
    assert_eq!(f.app.my_review(&f.key, &mut ctx).await.unwrap(), IssueState::ReviewContext);
    let (state, prev, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::ReviewContext);
    assert_eq!(prev, Some(IssueState::MyReview));
    assert_eq!(f.row_state("review"), ["closed"]);
    assert_eq!(ctx.review.unwrap().carried.len(), 1);
}

#[tokio::test]
async fn a_moved_pr_closes_my_review_card() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    let card = f.app.inbox_add(&f.key, "pr_review", "drafted", json!({})).unwrap();
    ctx.inbox = Some(card);
    f.app.save_ctx(&f.key, &ctx).unwrap();
    let h1 = push_more(&f);
    f.submit("sub-1", json!({"verdict": "comment", "summary": "", "head": h1, "comments": []}));
    f.app.step(&f.key).await.unwrap();
    let (state, _, ctx) = f.app.load(&f.key).unwrap();
    assert_eq!(state, IssueState::ReviewContext);
    assert!(ctx.inbox.is_none());
    assert_eq!(f.row_state("pr_review"), ["closed"]);
}

#[tokio::test]
async fn a_failed_post_from_the_card_keeps_my_review() {
    let f = review_fixture();
    let (_, _, mut ctx) = f.app.load(&f.key).unwrap();
    let card = f.app.inbox_add(&f.key, "pr_review", "drafted", json!({})).unwrap();
    ctx.inbox = Some(card.clone());
    f.app.save_ctx(&f.key, &ctx).unwrap();
    f.app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='post' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
    std::fs::create_dir(f.prs.join("7.review.jsonl")).unwrap();
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::Escalated);
    assert_eq!(f.row_state("review"), ["answered"], "`post` became a pending submission");

    std::fs::remove_dir(f.prs.join("7.review.jsonl")).unwrap();
    f.set_state(IssueState::MyReview);
    f.app.step(&f.key).await.unwrap();
    assert_eq!(f.app.load(&f.key).unwrap().0, IssueState::ReviewWatch);
    assert_eq!(f.row_state("review"), ["closed"]);
    assert_eq!(f.posted().len(), 1);
}

#[tokio::test]
async fn closed_prs_finish_resumed_reviews_without_jobs_or_posts() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    let app = App {
        profile: profile::load(&root, "e2e").unwrap(),
        tracker: Tracker::Local { dir: tmp.path().into() },
        creds: vec![], agents: Default::default(), model_override: None,
        conn: Mutex::new(conn), running: Default::default(),
        sem: tokio::sync::Semaphore::new(1), active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
        cleaning: Default::default(), cleanup_turns: Default::default(), gateway: Arc::new(crate::mcp::Docker), local: None,
        root: tmp.path().into(),
    };
    let dir = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&dir).unwrap();
    let mut id = 0;
    for status in ["MERGED", "DECLINED", "SUPERSEDED"] {
        for state in [IssueState::ReviewContext, IssueState::ReviewLoop,
            IssueState::WaitingQuota, IssueState::MyReview, IssueState::ReviewWatch] {
            id += 1;
            let info = crate::vcs::PrInfo { id, state: "OPEN".into(), ..Default::default() };
            let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
            let (_, _, mut ctx) = app.load(&key).unwrap();
            ctx.inbox = Some(app.inbox_add(&key, "pr_review", "draft", json!({})).unwrap());
                ctx.next_check = db::now() + PR_CHECK_SECS;
            app.save_ctx(&key, &ctx).unwrap();
            app.db(|c| {
                c.execute("UPDATE issues SET state=?2 WHERE key=?1", params![key, state_str(state)])?;
                if matches!(state, IssueState::MyReview | IssueState::ReviewWatch) {
                    c.execute("INSERT OR REPLACE INTO inbox (id, team_id, kind, state, answer_json, created_at)
                        VALUES ('submitted', ?1, 'review', 'answered', ?2, 0)",
                        params![key, json!({"verdict":"approve"}).to_string()])?;
                }
                Ok(())
            }).unwrap();
            std::fs::write(dir.join(format!("{id}.json")), json!({
                "pr": {"id":id,"url":"local://calc/pr/7"}, "state":status,
            }).to_string()).unwrap();
            app.step(&key).await.unwrap();
            let (next, _, ctx) = app.load(&key).unwrap();
            assert_eq!(next, IssueState::Done, "{status}: {state:?}");
            assert!(ctx.inbox.is_none());
            app.db(|c| {
                assert_eq!(c.query_row("SELECT COUNT(*) FROM inbox WHERE state='open'", [], |r| r.get::<_, u32>(0))?, 0);
                assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind IN ('job_started', 'review_posted')", [], |r| r.get::<_, u32>(0))?, 0);
                Ok(())
            }).unwrap();
        }
    }
    let info = crate::vcs::PrInfo { id: 99, state: "OPEN".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    app.db(|c| { c.execute("UPDATE issues SET state='MY_REVIEW' WHERE key=?1", [&key])?; Ok(()) }).unwrap();
    let path = dir.join("99.json");
    std::fs::write(&path, json!({"pr":{"id":99,"url":"local://calc/pr/99"},"state":"OPEN"}).to_string()).unwrap();
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::MyReview);
    std::fs::remove_file(path).unwrap();
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::Escalated);
    // Still failing while escalated: waits on the same card, and `retry` resumes MY_REVIEW.
    let card = app.load(&key).unwrap().2.inbox.unwrap();
    app.step(&key).await.unwrap();
    let (state, prev, ctx) = app.load(&key).unwrap();
    assert_eq!((state, prev, ctx.inbox.as_deref()), (IssueState::Escalated, Some(IssueState::MyReview), Some(card.as_str())));
}

#[tokio::test]
async fn a_lost_connection_counts_as_offline_through_context() {
    let e = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
    assert!(offline(&anyhow::Error::new(e.without_url()).context("PR provider request failed")));
    assert!(!offline(&anyhow::anyhow!("404 Not Found")));
}
