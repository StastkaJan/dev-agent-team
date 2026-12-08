use super::*;

/// ADR 0024: the third run with a kept finding of one rule_key in one repo raises one
/// guardrail_proposal, labelled when the findings come from reviews of others' PRs; `start run`
/// enqueues the guardrail run, and the key never proposes again.
#[tokio::test]
async fn three_runs_with_one_rule_key_raise_one_guardrail_proposal() {
    let (_tmp, app, _, _) = root();
    let f = json!({"claim": "x is never used", "rule_key": "structure/dead-code"});
    for (i, run) in ["R-1", "R-2", "R-2", "R-3"].iter().enumerate() {
        let ctx = if *run == "R-1" { r#"{"review":{}}"# } else { "{}" };
        app.db(|c| {
            c.execute("INSERT OR IGNORE INTO issues (key, state, created_at, updated_at, ctx) VALUES (?1, 'DONE', 0, 0, ?2)", params![run, ctx])?;
            c.execute("INSERT INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant, verdict_severity, status)
                VALUES (?1, ?2, 'calc', 'lead', ?3, 1, 1, 'major', 'kept')", params![format!("f{i}"), run, f.to_string()])?;
            Ok(())
        }).unwrap();
        app.guardrail_check(run, Some("calc"), &f).unwrap();
    }
    app.guardrail_check("R-3", Some("calc"), &f).unwrap();
    let cards: Vec<(String, String)> = app.db(|c| {
        let mut s = c.prepare("SELECT id, title FROM inbox WHERE kind='guardrail_proposal'")?;
        let r = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert!(cards[0].1.contains("structure/dead-code in 3 runs") && cards[0].1.contains("reviews of others' PRs"), "{}", cards[0].1);
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='start run' WHERE id=?1", [&cards[0].0])?; Ok(()) }).unwrap();
    app.guardrail_answers().unwrap();
    let (key, desc): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT key, json_extract(ctx, '$.issue.description') FROM issues WHERE key LIKE 'GUARD-%'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert!(desc.starts_with("Repo: calc") && desc.contains("baseline"), "{key}: {desc}");
    app.guardrail_check("R-3", Some("calc"), &f).unwrap();
    let n: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM inbox WHERE kind='guardrail_proposal'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 1, "never twice");
}

/// ADR 0036: a GUARD- run's PR adding a baseline raises one cleanup_proposal per repo and rule;
/// `create run` enqueues a CLEANUP- run, whose shrinking PR raises the next card.
#[tokio::test]
async fn a_guard_runs_baseline_raises_one_cleanup_proposal() {
    let (_tmp, app, _, _) = root();
    let diff = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\nnew file mode 100644\n--- /dev/null\n\
        +++ b/checks/baseline/unwrap.txt\n@@ -0,0 +1,2 @@\n+src/a.rs:x.unwrap()\n+src/b.rs:y.unwrap()\n";
    app.cleanup_check("R-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-2", "calc", diff).unwrap();
    let cards = |app: &App| app.db(|c| {
        let mut s = c.prepare("SELECT id, title, json_extract(body_json, '$.entries') FROM inbox WHERE kind='cleanup_proposal' ORDER BY rowid")?;
        let r: Vec<(String, String, i64)> = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    let first = cards(&app);
    assert_eq!(first.len(), 1, "once per repo and rule: {first:?}");
    assert!(first[0].1.contains("calc: unwrap baseline (2 left)"), "{}", first[0].1);
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='create run' WHERE id=?1", [&first[0].0])?; Ok(()) }).unwrap();
    app.cleanup_answers().unwrap();
    let (key, desc): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT key, json_extract(ctx, '$.issue.description') FROM issues WHERE key LIKE 'CLEANUP-%'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert!(desc.starts_with("Repo: calc") && desc.contains("`unwrap`") && desc.contains("up to 30"), "{key}: {desc}");
    // The cleanup run shrinks the baseline: the next slice gets its card.
    let shrink = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\n--- a/checks/baseline/unwrap.txt\n\
        +++ b/checks/baseline/unwrap.txt\n@@ -1,2 +1 @@\n-src/a.rs:x.unwrap()\n src/b.rs:y.unwrap()\n";
    app.cleanup_check(&key, "calc", shrink).unwrap();
    app.cleanup_check(&key, "calc", shrink).unwrap();
    let after = cards(&app);
    assert_eq!(after.len(), 2, "{after:?}");
    assert_eq!(after[1].2, 1, "{after:?}");
}

/// ADR 0009: a job that fails the same call 3 times records a `failure_loop`, lists it in
/// `job_finished.loops`, and when it ran out of turns its error names the loop and gives the next
/// attempt a one-line hint.
#[tokio::test]
async fn a_repeated_failing_call_is_recorded_and_hinted_after_running_out_of_turns() {
    let (_tmp, mut app, _, _) = root();
    let call = |i: usize| [
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": format!("t{i}"), "name": "Bash", "input": {"command": "npm test"}}]}}).to_string(),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": format!("t{i}"), "is_error": true, "content": "Exit code 1\nnpm: not found"}]}}).to_string(),
    ];
    let lines: Vec<String> = (0..3).flat_map(call).collect();
    app.local = Some(Scripted::with("issue", None, json!({"scout": {"_lines": lines, "_out_of_turns": true}})));
    let mut ctx = Ctx::default();
    let e = app.agent_job("CALC-1", &mut ctx, "scout", json!({}), false).await.unwrap_err();
    let oot = e.downcast_ref::<OutOfTurns>().expect("out of turns");
    assert!(e.to_string().ends_with("it hit the failing call `Bash: npm test` 3 times"), "{e}");
    assert_eq!(oot.hints().collect::<Vec<_>>(), ["Your previous run hit the failing call `Bash: npm test` 3 times; change approach instead of repeating it."]);
    let (pattern, loops): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT json_extract(l.json, '$.pattern'), json_extract(f.json, '$.loops') FROM events l JOIN events f ON f.job_id = l.job_id AND f.kind = 'job_finished'
         WHERE l.kind = 'failure_loop'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert_eq!(pattern, "the failing call `Bash: npm test`");
    assert_eq!(serde_json::from_str::<Value>(&loops).unwrap(), json!([{"pattern": pattern, "times": 3}]));
}

/// ADR 0009 / 0029 E: a `config` rule kept in 3 runs raises one fact card besides the guardrail
/// card; `keep` writes the line to the member's facts file, and the next job on the repo gets it
/// as `repo_facts`.
#[tokio::test]
async fn a_config_rule_kept_in_three_runs_becomes_a_repo_fact_jobs_get() {
    let (tmp, mut app, _, _) = root();
    let f = json!({"claim": "tests ran without the db", "suggestion": "start the db with `make db` before tests", "rule_key": "config/db-first"});
    for (i, run) in ["R-1", "R-2", "R-3", "R-3"].iter().enumerate() {
        app.db(|c| {
            c.execute("INSERT OR IGNORE INTO issues (key, state, created_at, updated_at, ctx) VALUES (?1, 'DONE', 0, 0, '{}')", [run])?;
            c.execute("INSERT INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant, verdict_severity, status)
                VALUES (?1, ?2, 'calc', 'lead', ?3, 1, 1, 'major', 'kept')", params![format!("f{i}"), run, f.to_string()])?;
            Ok(())
        }).unwrap();
        app.guardrail_check(run, Some("calc"), &f).unwrap();
    }
    let cards: Vec<(String, String)> = app.db(|c| {
        let mut s = c.prepare("SELECT id, json_extract(body_json, '$.line') FROM inbox WHERE kind='fact_proposal'")?;
        let r = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    assert_eq!(cards.len(), 1, "once: {cards:?}");
    assert_eq!(cards[0].1, "start the db with `make db` before tests (config/db-first)");
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='\"keep\"' WHERE id=?1", [&cards[0].0])?; Ok(()) }).unwrap();
    app.fact_answers().unwrap();
    let file = std::fs::read_to_string(tmp.path().join("config/local/t/facts/calc.md")).unwrap();
    assert_eq!(file, "- start the db with `make db` before tests (config/db-first)\n");
    let exec = Scripted::new("issue", None);
    app.local = Some(exec.clone());
    let mut ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    app.agent_job("CALC-1", &mut ctx, "scout", json!({}), false).await.unwrap();
    let input = exec.inputs.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(input["repo_facts"], "- start the db with `make db` before tests (config/db-first)");
}
