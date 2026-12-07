//! The commands the desktop and the phone share: every remote-allowlisted command
//! (`dat_remote::REMOTE_COMMANDS` except `log_ui_error`), each forwarding its arguments by name
//! to an `AppBackend`. The desktop runs them through the host's own dispatch table, the phone
//! sends them to the host, so the argument names match on both by construction.

use serde_json::{json, Value};
use tauri::State;

/// Where the shared commands go.
pub enum AppBackend {
    /// This machine's dat root, through the same table the remote server uses.
    #[cfg(not(target_os = "android"))]
    Local(std::sync::Arc<dat_api::Host>),
    /// The paired host.
    #[cfg(target_os = "android")]
    Remote(std::sync::Arc<crate::phone_core::PhoneCore>),
}

impl AppBackend {
    pub async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        match self {
            #[cfg(not(target_os = "android"))]
            AppBackend::Local(host) => dat_remote::server::dispatch::dispatch(host.clone(), name, args).await,
            #[cfg(target_os = "android")]
            AppBackend::Remote(core) => core.call(name, args).await,
        }
    }
}

/// One `#[tauri::command]` per entry, plus `SHARED` (their names) and `shared_handler!`, which
/// is `tauri::generate_handler!` over all of them and the commands passed to it. The leading
/// `($)` hands `shared_handler!` a `$` of its own.
macro_rules! remote_commands {
    (($d:tt) $($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            #[tauri::command]
            #[allow(clippy::too_many_arguments)] // start_review: the frontend passes each by name
            pub async fn $name(backend: State<'_, AppBackend>, $($arg: $ty),*) -> Result<Value, String> {
                backend.call(stringify!($name), json!({ $(stringify!($arg): $arg),* })).await
            }
        )*

        /// The names `remote_commands!` generated a command for.
        pub const SHARED: &[&str] = &[$(stringify!($name)),*];

        macro_rules! shared_handler {
            ($d($d extra:path),* $d(,)?) => {
                tauri::generate_handler![$(crate::commands::$name,)* $d($d extra),*]
            };
        }
        pub(crate) use shared_handler;
    };
}

remote_commands! {
    ($)
    inbox();
    answer(id: String, text: String);
    issues();
    creds();
    issue_detail(key: String);
    job(id: String, from: usize);
    review(key: String);
    submit_review(key: String, verdict: String, summary: String, comments: Value, head: Option<String>, previous_actions: Option<Value>, opened: Option<Value>);
    findings(key: Option<String>);
    review_requests();
    review_preview(repo: String, id: u64);
    submit_pr_review(repo: String, id: u64, verdict: String, comments: Value, head: String);
    start_review(repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>, host: Option<String>);
    hosts(repo: Option<String>, review: Option<bool>);
    connections(fresh: Option<bool>);
    move_run(key: String, host: String);
    stop_action(key: String);
    packages();
    app_packages();
    cached(name: String);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_shared_commands_are_the_remote_ones_but_log_ui_error() {
        let shared: BTreeSet<&str> = SHARED.iter().copied().chain(["log_ui_error"]).collect();
        let remote: BTreeSet<&str> = dat_remote::REMOTE_COMMANDS.iter().copied().collect();
        assert_eq!(shared, remote);
        assert_eq!(SHARED.len() + 1, dat_remote::REMOTE_COMMANDS.len(), "no duplicates");
    }

    /// The JSON the frontend got from the typed wrappers these commands replaced.
    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn local_answers_what_the_typed_wrappers_did() {
        let t = dat_api::testing::TestHost::new();
        t.sql(r#"INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{"question": "why?"}', 'open', 1)"#);
        let host = std::sync::Arc::new(dat_api::Host::with_bin(t.host.root.clone(), t.host.bin.clone()));
        let b = AppBackend::Local(host.clone());
        fn typed<T: serde::Serialize>(v: Result<T, String>) -> Result<Value, String> {
            v.map(|v| serde_json::to_value(v).unwrap())
        }

        let inbox = b.call("inbox", json!({})).await;
        assert_eq!(inbox, typed(host.inbox()));
        assert_eq!(inbox.unwrap()[0]["id"], "q1");

        assert_eq!(b.call("findings", json!({"key": null})).await, typed(host.findings(None)));
        assert_eq!(b.call("findings", json!({"key": "T-1"})).await, typed(host.findings(Some("T-1".into()))));

        assert_eq!(b.call("answer", json!({"id": "q1", "text": "because"})).await, Ok(Value::Null));
        // Both refusals word it the same way.
        let again = b.call("answer", json!({"id": "q1", "text": "again"})).await.unwrap_err();
        assert_eq!(again, host.answer("q1".into(), "again".into()).unwrap_err());
        let missing = b.call("answer", json!({"id": "nope", "text": "x"})).await.unwrap_err();
        assert_eq!(missing, host.answer("nope".into(), "x".into()).unwrap_err());

        assert_eq!(b.call("cached", json!({"name": "tickets"})).await, typed(Ok(host.cached("tickets".into()))));
    }
}
