//! The allowlisted calls a paired phone may make, mapped onto dat-api.
use dat_api::Host;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;

/// Deserialize `args[key]`; a missing key reads as null.
fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| format!("bad argument {key}: {e}"))
}

fn json<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

/// Run a sync dat-api call off the async threads.
async fn blocking<T, F>(host: Arc<Host>, f: F) -> Result<Value, String>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(&Host) -> Result<T, String> + Send + 'static,
{
    let v = tokio::task::spawn_blocking(move || f(&host))
        .await
        .map_err(|e| e.to_string())??;
    json(v)
}

/// One allowlisted call onto dat-api; sync dat-api methods run in spawn_blocking.
pub async fn dispatch(host: Arc<Host>, call: &str, args: Value) -> Result<Value, String> {
    match call {
        "inbox" => blocking(host, |h| h.inbox()).await,
        "issues" => blocking(host, |h| h.issues()).await,
        "creds" => blocking(host, |h| h.creds()).await,
        "answer" => {
            let (id, text): (String, String) = (arg(&args, "id")?, arg(&args, "text")?);
            blocking(host, move |h| h.answer(id, text)).await
        }
        "issue_detail" => {
            let key: String = arg(&args, "key")?;
            blocking(host, move |h| h.issue_detail(key)).await
        }
        "job" => {
            let (id, from): (String, usize) = (arg(&args, "id")?, arg(&args, "from")?);
            blocking(host, move |h| h.job(id, from)).await
        }
        "findings" => {
            let key: Option<String> = arg(&args, "key")?;
            blocking(host, move |h| h.findings(key)).await
        }
        "submit_review" => {
            let (key, verdict, summary, comments, head, previous): (String, String, String, Value, Option<String>, Option<Value>) = (
                arg(&args, "key")?,
                arg(&args, "verdict")?,
                arg(&args, "summary")?,
                arg(&args, "comments")?,
                arg(&args, "head")?,
                arg(&args, "previous_actions")?,
            );
            let opened: Option<Value> = arg(&args, "opened")?;
            blocking(host, move |h| {
                h.submit_review(key, verdict, summary, comments, head, previous, opened)
            })
            .await
        }
        "cached" => {
            let name: String = arg(&args, "name")?;
            blocking(host, move |h| Ok(h.cached(name))).await
        }
        "log_ui_error" => {
            // One bounded line per report: a phone can't flood or forge lines in the log.
            let message: String = arg::<String>(&args, "message")?
                .chars()
                .take(crate::MAX_UI_ERROR)
                .map(|c| if c == '\n' || c == '\r' { '⏎' } else { c })
                .collect();
            blocking(host, move |h| {
                h.log_ui_error(format!("[remote] {message}"));
                Ok(())
            })
            .await
        }
        "review" => json(host.review(arg(&args, "key")?).await?),
        "review_requests" => json(host.review_requests().await?),
        "review_preview" => json(host.review_preview(arg(&args, "repo")?, arg(&args, "id")?).await?),
        "submit_pr_review" => {
            host.submit_pr_review(arg(&args, "repo")?, arg(&args, "id")?, arg(&args, "verdict")?, arg(&args, "comments")?, arg(&args, "head")?).await?;
            Ok(Value::Null)
        }
        "packages" => json(host.packages().await?),
        "app_packages" => json(host.app_packages().await?),
        "start_review" => {
            host.start_review(
                arg(&args, "repo")?,
                arg(&args, "id")?,
                arg(&args, "package")?,
                arg(&args, "subagents")?,
                arg(&args, "claude")?,
                arg(&args, "codex")?,
                arg(&args, "instructions")?,
                arg(&args, "host")?,
            )
            .await?;
            Ok(Value::Null)
        }
        "connections" => json(host.connections(arg(&args, "fresh")?).await?),
        "hosts" => json(host.hosts(arg(&args, "repo")?, arg(&args, "review")?).await?),
        "move_run" => {
            host.move_run(arg(&args, "key")?, arg(&args, "host")?).await?;
            Ok(Value::Null)
        }
        "stop_action" => {
            host.stop_action(arg(&args, "key")?).await?;
            Ok(Value::Null)
        }
        _ => Err("not allowed remotely".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dat_api::testing::TestHost;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn allowlisted_calls_reach_dat_api() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
        let host = Arc::new(dat_api::Host::with_bin(
            t.host.root.clone(),
            t.host.bin.clone(),
        ));
        assert_eq!(
            dispatch(host.clone(), "inbox", json!({})).await.unwrap()[0]["id"],
            "q1"
        );
        assert_eq!(
            dispatch(host.clone(), "answer", json!({"id": "q1", "text": "yes"}))
                .await
                .unwrap(),
            json!(null)
        );
        assert_eq!(
            dispatch(host.clone(), "answer", json!({"id": "q1", "text": "again"}))
                .await
                .unwrap_err(),
            "q1 is no longer open"
        );
        assert!(dispatch(host.clone(), "answer", json!({"id": 5}))
            .await
            .unwrap_err()
            .starts_with("bad argument id"));
        assert_eq!(
            dispatch(host.clone(), "findings", json!({})).await.unwrap(),
            json!([])
        );
        assert_eq!(
            dispatch(host.clone(), "cached", json!({"name": "tickets"}))
                .await
                .unwrap(),
            json!(null)
        );
        t.fake_dat(r#"shift 2; [ "$*" = "stop -- T-1" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        assert_eq!(
            dispatch(host.clone(), "stop_action", json!({"key": "T-1"}))
                .await
                .unwrap(),
            json!(null)
        );
        let long = format!("line one\nline two\r\n{}", "x".repeat(5000));
        dispatch(host.clone(), "log_ui_error", json!({"message": long}))
            .await
            .unwrap();
        let log = std::fs::read_to_string(t.host.root.join("data/app-ui-errors.log")).unwrap();
        let line = log.lines().last().unwrap();
        assert_eq!(log.lines().count(), 1, "one line: {log}");
        assert!(line.contains("[remote] line one⏎line two⏎⏎xxx"), "{line}");
        assert_eq!(
            line.split("[remote] ").nth(1).unwrap().chars().count(),
            4000
        );
        for denied in [
            "settings_action",
            "worker_setup",
            "chat",
            "start_ticket",
            "open_config",
            "nope",
        ] {
            assert_eq!(
                dispatch(host.clone(), denied, json!({})).await.unwrap_err(),
                "not allowed remotely",
                "{denied}"
            );
        }
    }

    #[tokio::test]
    async fn the_host_choice_reaches_dat() {
        let t = TestHost::new();
        let host = Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
        t.fake_dat(r#"shift 2; [ "$*" = "review --package=team --on=local -- calc 7" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        dispatch(host.clone(), "start_review", json!({"repo": "calc", "id": 7, "host": "local"})).await.unwrap();
        t.fake_dat(r#"shift 2; [ "$*" = "review --package=team -- calc 7" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        dispatch(host.clone(), "start_review", json!({"repo": "calc", "id": 7})).await.unwrap();
        t.fake_dat(r#"shift 2; [ "$*" = "move --on=desk -- T-1" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        assert_eq!(dispatch(host.clone(), "move_run", json!({"key": "T-1", "host": "desk"})).await.unwrap(), json!(null));
        t.fake_dat(r#"shift 2; [ "$*" = "hosts --json --repo=calc" ] || { echo "Error: got $*" >&2; exit 1; }; echo '{"hosts":[]}'"#);
        assert_eq!(dispatch(host, "hosts", json!({"repo": "calc"})).await.unwrap(), json!({"hosts": []}));
    }

    #[tokio::test]
    async fn every_remote_command_has_an_arm() {
        let t = TestHost::new();
        let host = Arc::new(dat_api::Host::with_bin(
            t.host.root.clone(),
            t.host.bin.clone(),
        ));
        t.fake_dat("echo '{}'");
        for c in crate::REMOTE_COMMANDS {
            let r = dispatch(host.clone(), c, json!({})).await;
            assert_ne!(
                r.as_ref().err().map(String::as_str),
                Some("not allowed remotely"),
                "{c}"
            );
        }
    }
}
