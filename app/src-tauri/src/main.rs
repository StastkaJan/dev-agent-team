//! Desktop app: tray, inbox notifications, and the Tauri side of the commands in dat-api
//! (ARCHITECTURE.md §12).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::Value;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
mod terms;

use serde_json::json;
use tauri::State;
use terms::Terms;
use dat_api::{ActionUsage, Cred, Finding, Host, InboxItem, Issue, IssueDetail, ModelUsage, QuotaSample, UsagePoint};

/// The dat root this app serves.
fn host() -> &'static Host {
    static HOST: std::sync::OnceLock<Host> = std::sync::OnceLock::new();
    HOST.get_or_init(Host::detect)
}

#[tauri::command]
fn inbox() -> Result<Vec<InboxItem>, String> { host().inbox() }

/// Same effect as `dat answer`: the orchestrator picks it up on its next tick.
#[tauri::command]
fn answer(id: String, text: String) -> Result<(), String> { host().answer(id, text) }

#[tauri::command]
fn issues() -> Result<Vec<Issue>, String> { host().issues() }

#[tauri::command]
fn creds() -> Result<Vec<Cred>, String> { host().creds() }

#[tauri::command]
fn issue_detail(key: String) -> Result<IssueDetail, String> { host().issue_detail(key) }

/// Picked up by `dat serve` before the issue's next step (§ in-app review).
#[tauri::command]
fn submit_review(key: String, verdict: String, summary: String, comments: Value) -> Result<(), String> { host().submit_review(key, verdict, summary, comments) }

#[tauri::command]
fn findings(key: Option<String>) -> Result<Vec<Finding>, String> { host().findings(key) }

#[tauri::command]
fn usage(since: i64) -> Result<Vec<ModelUsage>, String> { host().usage(since) }

#[tauri::command]
fn usage_actions(since: i64) -> Result<Vec<ActionUsage>, String> { host().usage_actions(since) }

#[tauri::command]
fn usage_series(since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String> { host().usage_series(since, bucket, offset) }

#[tauri::command]
fn quota_series(since: i64) -> Result<Vec<QuotaSample>, String> { host().quota_series(since) }

/// A job's input, outcome and transcript from stream offset `from` on (poll while running).
/// It reads files and the DB: off the main thread.
#[tauri::command]
async fn job(id: String, from: usize) -> Result<dat_api::JobView, String> {
    tauri::async_runtime::spawn_blocking(move || host().job(id, from)).await.map_err(|e| e.to_string())?
}

/// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
#[tauri::command]
fn log_ui_error(message: String) { host().log_ui_error(message) }

/// Branch diff for in-app review, straight from the team's worktree.
#[tauri::command]
async fn review(key: String) -> Result<dat_api::Review, String> { host().review(key).await }

/// http(s) → browser; `local://<repo>/pr/<id>` → the sandbox PR's review page.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string());
    }
    let page = host().local_pr_page(&url)?;
    app.opener().open_path(page.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
async fn settings() -> Result<Value, String> { host().settings().await }

#[tauri::command]
async fn settings_action(action: String, input: Value) -> Result<Value, String> { host().settings_action(action, input).await }

/// Live status of every worker (`dat worker status --json`): each within 15 s, in parallel.
#[tauri::command]
async fn worker_status() -> Result<Value, String> { host().worker_status().await }

/// Test connection: `dat worker check --json`, failures in the result.
#[tauri::command]
async fn worker_check(name: String) -> Result<Value, String> { host().worker_check(name).await }

/// Streams `dat worker setup --json` into `on_event`; one setup per worker at a time. Returns
/// the final `{"done": true, "ok": …}` line (with `"error"` when setup couldn't start).
#[tauri::command]
async fn worker_setup(name: String, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().worker_setup(name, move |e| { let _ = on_event.send(e); }).await
}

/// Open config file: the active profile's local file in the system editor, made first if
/// missing (as `{}`: an empty overlay would replace the whole profile).
#[tauri::command]
fn open_config(app: AppHandle) -> Result<String, String> {
    let file = host().local_profile_file_ensured()?;
    app.opener().open_path(file.display().to_string(), None::<&str>).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}

/// Live usage via `dat creds --refresh` (one tiny Haiku call per credential).
#[tauri::command]
async fn refresh_creds() -> Result<(), String> { host().refresh_creds().await }

#[tauri::command]
fn cached(name: String) -> Option<Value> { host().cached(name) }

/// My tickets from the tracker with their team state.
#[tauri::command]
async fn tickets() -> Result<Value, String> { host().tickets().await }

/// One ticket with description and every comment.
#[tauri::command]
async fn ticket(key: String) -> Result<Value, String> { host().ticket(key).await }

/// Open PRs where I'm a reviewer (`{requests, errors}`).
#[tauri::command]
async fn review_requests() -> Result<Value, String> { host().review_requests().await }

#[tauri::command]
async fn start_review(repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>) -> Result<(), String> {
    host().start_review(repo, id, package, subagents, claude, codex, instructions).await
}

#[tauri::command]
async fn stop_action(key: String) -> Result<(), String> { host().stop_action(key).await }

#[tauri::command]
async fn start_ticket(key: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<(), String> {
    host().start_ticket(key, package, subagents, instructions).await
}

#[tauri::command]
async fn start_chat(summary: String, conversation: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<String, String> {
    host().start_chat(summary, conversation, package, subagents, instructions).await
}

#[tauri::command]
async fn chat_providers() -> Result<Value, String> { host().chat_providers().await }

/// Streams a chat reply's deltas to `on_event`; dat holds the tokens and API keys, the app doesn't.
#[tauri::command]
async fn chat(request: Value, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().chat(request, move |e| { let _ = on_event.send(e); }).await
}

#[tauri::command]
fn chat_stop() { host().chat_stop() }

#[tauri::command]
async fn app_packages() -> Result<Value, String> { host().app_packages().await }

#[tauri::command]
async fn packages() -> Result<Value, String> { host().packages().await }

// Host terminals over the local socket. The phone registers the same commands, so one
// Terminals.tsx serves both. They map onto the protocol (dat_remote::TERM_COMMANDS) like this:
// - term_roots, term_list, term_new, term_kill, term_resize and term_detach: the protocol call
//   of that name with the same args;
// - term_attach: takes a Channel and returns the bare session number; the protocol call
//   answers {session} and its output arrives as Frame::Term;
// - term_input and term_input_bytes: Frame::Term input, not calls;
// - term_reset: Tauri only, it detaches this app's sessions with protocol term_detach calls.

#[tauri::command]
async fn term_roots(terms: State<'_, Terms>) -> Result<Value, String> { terms.call("term_roots", json!({})).await }

#[tauri::command]
async fn term_list(terms: State<'_, Terms>) -> Result<Value, String> { terms.call("term_list", json!({})).await }

#[tauri::command]
async fn term_new(terms: State<'_, Terms>, cwd: String, command: Option<String>, title: Option<String>) -> Result<Value, String> {
    let mut args = json!({ "cwd": cwd });
    if let Some(c) = command { args["command"] = c.into(); }
    if let Some(t) = title { args["title"] = t.into(); }
    terms.call("term_new", args).await
}

#[tauri::command]
async fn term_kill(terms: State<'_, Terms>, id: String) -> Result<Value, String> { terms.call("term_kill", json!({ "id": id })).await }

/// Output reaches `on_data` as `{"data": <base64>}`, then once `{"closed": <reason>}`.
/// Shape ruling: the protocol's `term_attach` answers `{session}`; this command returns the bare
/// session number, here and on the phone alike.
#[tauri::command]
async fn term_attach(terms: State<'_, Terms>, id: String, cols: u16, rows: u16, on_data: tauri::ipc::Channel<Value>) -> Result<u32, String> {
    terms.attach(&id, cols, rows, move |v| on_data.send(v).is_ok()).await
}

/// Detach every session this app attached on its current connection. Terminals.tsx calls it
/// on mount, so a reloaded page doesn't leave the old page's attachments behind.
#[tauri::command]
async fn term_reset(terms: State<'_, Terms>) -> Result<(), String> { terms.reset().await }

#[tauri::command]
async fn term_input(terms: State<'_, Terms>, session: u32, data: String) -> Result<(), String> { terms.input(session, data.into_bytes()).await }

/// Raw input bytes (xterm's onBinary), which aren't UTF-8 text.
#[tauri::command]
async fn term_input_bytes(terms: State<'_, Terms>, session: u32, bytes: Vec<u8>) -> Result<(), String> { terms.input(session, bytes).await }

#[tauri::command]
async fn term_resize(terms: State<'_, Terms>, session: u32, cols: u16, rows: u16) -> Result<(), String> { terms.resize(session, cols, rows).await }

#[tauri::command]
async fn term_detach(terms: State<'_, Terms>, session: u32) -> Result<(), String> { terms.detach(session).await }

#[tauri::command]
async fn remote_devices() -> Result<Value, String> { host().remote_devices().await.map(terms::with_fingerprints) }

#[tauri::command]
async fn remote_pair() -> Result<Value, String> { host().remote_pair().await }

#[tauri::command]
async fn remote_revoke(name: String) -> Result<(), String> { host().remote_revoke(name).await }

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Notify on every new inbox item, keep the tray tooltip at the open count.
fn watch_inbox(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut watch = dat_api::InboxWatch::default();
        loop {
            if let Ok(p) = watch.poll(host()).await {
                if p.first && !p.open.is_empty() {
                    let _ = app.notification().builder().title("dev-agent-team")
                        .body(format!("{} item(s) waiting for you", p.open.len())).show();
                }
                for item in &p.new {
                    let _ = app.notification().builder().title(&item.title).body(dat_api::hint(&item.kind)).show();
                }
                if p.changed {
                    let _ = app.emit("inbox-changed", p.open.len());
                    if let Some(tray) = app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(format!("dev-agent-team: {} waiting", p.open.len())));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}

fn main() {
    tauri::Builder::default()
        .manage(Terms::new(host().root.join("data/remote/local.sock")))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .invoke_handler(tauri::generate_handler![inbox, answer, issues, creds, issue_detail, refresh_creds, open_url, tickets, start_ticket, start_chat, stop_action, job, review, submit_review, findings, ticket, log_ui_error, review_requests, start_review, packages, app_packages, chat, chat_stop, chat_providers, settings, settings_action, worker_status, worker_check, worker_setup, open_config, cached, usage, usage_actions, usage_series, quota_series, term_roots, term_list, term_new, term_kill, term_attach, term_input, term_input_bytes, term_resize, term_detach, term_reset, remote_devices, remote_pair, remote_revoke])
        .setup(|app| {
            // Only the release build (pages embedded) may start at login; enabling
            // rewrites the entry to this binary. Dev builds need the vite server.
            if !cfg!(debug_assertions) {
                let _ = app.autolaunch().enable();
            }
            let open_item = MenuItem::with_id(app, "open", "Open", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("icon"))
                .tooltip("dev-agent-team")
                .menu(&Menu::with_items(app, &[&open_item, &quit])?)
                .on_menu_event(|app, e| match e.id.as_ref() {
                    "open" => show_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;
            watch_inbox(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running dev-agent-team");
}
