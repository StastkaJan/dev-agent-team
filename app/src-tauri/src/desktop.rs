//! Desktop only: tray, inbox notifications, and the typed wrappers of the dat-api commands a
//! phone doesn't get (ARCHITECTURE.md §12).

use crate::commands::{self, AppBackend};
use crate::terms::{self, AppTerms, LocalConn, Terms};
use base64::Engine;
use dat_api::{ActionUsage, Host, ModelUsage, QuotaSample, UsagePoint};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

/// The dat root this app serves.
fn host() -> &'static Arc<Host> {
    static HOST: std::sync::OnceLock<Arc<Host>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| Arc::new(Host::detect()))
}

#[tauri::command]
fn usage(since: i64) -> Result<Vec<ModelUsage>, String> { host().usage(since) }

#[tauri::command]
fn usage_actions(since: i64) -> Result<Vec<ActionUsage>, String> { host().usage_actions(since) }

#[tauri::command]
fn usage_series(since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String> { host().usage_series(since, bucket, offset) }

#[tauri::command]
fn quota_series(since: i64) -> Result<Vec<QuotaSample>, String> { host().quota_series(since) }

/// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
#[tauri::command]
fn log_ui_error(message: String) { host().log_ui_error(message) }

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

/// Streams `dat worker add --pair=- --json` (the code on its stdin) into `on_event`; returns
/// the final `{"done": true, "ok": …}` line (`"cancelled": true` once `attempt` was cancelled).
#[tauri::command]
async fn worker_pair(name: String, attempt: String, code: String, jobs: u32, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().worker_pair(name, attempt, code, jobs, move |e| { let _ = on_event.send(e); }).await
}

/// Cancels pairing `attempt` of `name`, started or not yet.
#[tauri::command]
fn worker_pair_cancel(name: String, attempt: String) -> Result<(), String> { host().worker_pair_cancel(name, attempt) }

/// `dat worker add --update-endpoints=<code> -- <name>`.
#[tauri::command]
async fn worker_update_endpoints(name: String, code: String) -> Result<String, String> { host().worker_update_endpoints(name, code).await }

/// Open config file: the active profile's local file in the system editor, made first if
/// missing (as `{}`: an empty overlay would replace the whole profile).
#[tauri::command]
fn open_config(app: AppHandle) -> Result<String, String> {
    let file = host().local_profile_file_ensured()?;
    app.opener().open_path(file.display().to_string(), None::<&str>).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}

/// Source checkout: `scripts/update.sh` in its own session (it restarts this app), in a login
/// shell so cargo and pnpm are on PATH; output in data/update.log.
#[tauri::command]
fn update_dat() -> Result<String, String> {
    let root = &host().root;
    if !root.join(".git").exists() || !root.join("scripts/update.sh").is_file() {
        return Err("Only a source checkout updates itself; install the new release package instead.".into());
    }
    let path = root.join("data/update.log");
    let log = std::fs::File::create(&path).map_err(|e| e.to_string())?;
    std::process::Command::new("setsid").args(["bash", "-lc", "exec scripts/update.sh"]).current_dir(root)
        .stdin(std::process::Stdio::null()).stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log)
        .spawn().map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

/// Live usage via `dat creds --refresh` (one tiny Haiku call per credential).
#[tauri::command]
async fn refresh_creds() -> Result<(), String> { host().refresh_creds().await }

#[tauri::command]
async fn mcp_status() -> Result<Value, String> { host().mcp_status().await }

#[tauri::command]
async fn mcp_login_origins(server: String) -> Result<Vec<String>, String> { host().mcp_login_origins(server).await }

#[tauri::command]
async fn mcp_add(name: String, url: String, auth: String, token: String) -> Result<(), String> { host().mcp_add(name, url, auth, token).await }

#[tauri::command]
async fn mcp_tools(server: String) -> Result<Value, String> { host().mcp_tools(server).await }

#[tauri::command]
async fn mcp_allow(server: String, tools: Vec<String>) -> Result<(), String> { host().mcp_allow(server, tools).await }

#[tauri::command]
async fn mcp_login(server: String, origins: Vec<String>, on_url: tauri::ipc::Channel<String>) -> Result<(), String> {
    host().mcp_login(server, origins, move |u| { let _ = on_url.send(u); }).await
}

/// My tickets from the tracker with their team state.
#[tauri::command]
async fn tickets() -> Result<Value, String> { host().tickets().await }

/// One ticket with description and every comment.
#[tauri::command]
async fn ticket(key: String) -> Result<Value, String> { host().ticket(key).await }

#[tauri::command]
async fn start_ticket(key: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>, host: Option<String>, peers: Option<String>, no_peers: Option<bool>, route: Option<String>) -> Result<(), String> {
    self::host().start_ticket(key, package, subagents, instructions, host, peers, no_peers, route).await
}

#[tauri::command]
async fn start_chat(summary: String, conversation: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>, host: Option<String>) -> Result<String, String> {
    self::host().start_chat(summary, conversation, package, subagents, instructions, host).await
}

#[tauri::command]
async fn chat_providers() -> Result<Value, String> { host().chat_providers().await }

#[tauri::command]
async fn chat_skills() -> Result<Value, String> { host().chat_skills().await }

/// Streams a chat reply's deltas to `on_event`; dat holds the tokens and API keys, the app doesn't.
#[tauri::command]
async fn chat(request: Value, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().chat(request, move |e| { let _ = on_event.send(e); }).await
}

#[tauri::command]
fn chat_stop() { host().chat_stop() }

#[tauri::command]
async fn remote_devices() -> Result<Value, String> { host().remote_devices().await.map(with_fingerprints) }

#[tauri::command]
async fn remote_pair() -> Result<Value, String> { host().remote_pair().await }

#[tauri::command]
async fn remote_revoke(name: String) -> Result<(), String> { host().remote_revoke(name).await }

/// `dat remote devices --json` plus each device's key fingerprint.
fn with_fingerprints(mut devices: Value) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD;
    for d in devices.as_array_mut().into_iter().flatten() {
        if let Some(key) = d["pubkey"].as_str().and_then(|k| b64.decode(k).ok()) {
            d["fingerprint"] = dat_remote::noise::fingerprint(&key).into();
        }
    }
    devices
}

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

pub fn run() {
    let terms: AppTerms = Terms::new(LocalConn::new(host().root.join("data/remote/local.sock")));
    tauri::Builder::default()
        .manage(AppBackend::Local(host().clone()))
        .manage(terms)
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .invoke_handler(commands::shared_handler![
            refresh_creds, mcp_status, mcp_login_origins, mcp_login, mcp_add, mcp_tools, mcp_allow, open_url, tickets, start_ticket, start_chat, ticket, log_ui_error,
            chat, chat_stop, chat_providers, chat_skills, settings, settings_action, worker_status, worker_check,
            worker_setup, worker_pair, worker_pair_cancel, worker_update_endpoints, open_config, update_dat, usage, usage_actions, usage_series, quota_series,
            terms::term_roots, terms::term_list, terms::term_creds, terms::term_new, terms::term_kill, terms::term_attach,
            terms::term_input, terms::term_input_bytes, terms::term_resize, terms::term_detach,
            terms::term_reset, remote_devices, remote_pair, remote_revoke,
        ])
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
            if !cfg!(debug_assertions) {
                run_serve();
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while running dev-agent-team")
        .run(|_, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(mut c) = SERVE.lock().unwrap().take() {
                    let _ = c.kill();
                }
            }
        });
}

/// The `dat serve` this app started; killed when the app quits.
static SERVE: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

/// Keeps `dat serve` running while the app runs, so opening the app (an AppImage, the tarball)
/// is all it takes. The dat binary next to this one serves this app's root; when one already
/// runs (the systemd unit), the new one exits at once on its lock and is retried later.
// ponytail: a crashed app leaves its serve running; PR_SET_PDEATHSIG if that bites.
fn run_serve() {
    let Some(dat) = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat"))).filter(|d| d.is_file()) else { return };
    let root = host().root.clone();
    std::thread::spawn(move || loop {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(root.join("data/serve.log"));
        let mut cmd = std::process::Command::new("bash");
        // Login shell: PATH from the profile for docker, git, gh, glab (as the systemd unit).
        cmd.args(["-lc", "exec \"$0\" --root \"$1\" serve"]).arg(&dat).arg(&root).stdin(std::process::Stdio::null());
        if let Ok(log) = log {
            if let Ok(out) = log.try_clone() { cmd.stdout(out); }
            cmd.stderr(log);
        }
        match cmd.spawn() {
            Ok(child) => {
                *SERVE.lock().unwrap() = Some(child);
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let mut guard = SERVE.lock().unwrap();
                    match guard.as_mut().map(|c| c.try_wait()) {
                        Some(Ok(None)) => continue,
                        None => return, // the app is quitting
                        _ => { guard.take(); break; }
                    }
                }
            }
            Err(e) => eprintln!("starting {}: {e}", dat.display()),
        }
        std::thread::sleep(Duration::from_secs(15));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn devices_get_their_fingerprints() {
        let key = base64::engine::general_purpose::STANDARD.encode([0xab; 32]);
        let v = with_fingerprints(json!([{"name": "pixel", "pubkey": key}, {"name": "odd", "pubkey": "!"}]));
        assert_eq!(v[0]["fingerprint"], dat_remote::noise::fingerprint(&[0xab; 32]));
        assert!(v[1].get("fingerprint").is_none());
    }
}
