//! Android only: the app over the active one of the paired hosts. The shared commands and the
//! terminals go to that host through `PhoneCore`; this adds pairing, switching and forgetting
//! hosts, the phone's link rule and the host's events.

use crate::commands::{self, AppBackend};
use crate::phone_core::{clip_ui_error, should_notify, PhoneCore, PhoneStatus, RemoteConn, SavedHost};
use crate::terms::{self, AppTerms, Terms};
use serde_json::json;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tauri_plugin_notification::{NotificationExt, PermissionState};
use tauri_plugin_opener::OpenerExt;

fn core(backend: &AppBackend) -> &Arc<PhoneCore> {
    match backend {
        AppBackend::Remote(core) => core,
    }
}

/// Front-end errors go to the host's log (with its `[remote] ` prefix), clipped here so a huge
/// one isn't sent whole. Never fails: an unpaired or offline phone just drops them.
#[tauri::command]
async fn log_ui_error(backend: State<'_, AppBackend>, message: String) -> Result<(), String> {
    let _ = core(&backend)
        .call("log_ui_error", json!({ "message": clip_ui_error(message) }))
        .await;
    Ok(())
}

/// http(s) → browser; a `local://` sandbox PR page lives on the host's disk.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return app
            .opener()
            .open_url(url, None::<&str>)
            .map_err(|e| e.to_string());
    }
    if url.starts_with("local://") {
        return Err("open this link on the host".into());
    }
    Err(format!("can't open {url}"))
}

#[tauri::command]
fn remote_status(backend: State<'_, AppBackend>) -> PhoneStatus {
    core(&backend).status().borrow().clone()
}

/// The saved hosts, in pairing order.
#[tauri::command]
fn remote_hosts(backend: State<'_, AppBackend>) -> Vec<SavedHost> {
    core(&backend).hosts().borrow().clone()
}

#[tauri::command]
async fn remote_pair(
    backend: State<'_, AppBackend>,
    code: String,
    name: String,
) -> Result<PhoneStatus, String> {
    core(&backend).pair(&code, &name).await
}

#[tauri::command]
async fn remote_select(backend: State<'_, AppBackend>, id: String) -> Result<PhoneStatus, String> {
    core(&backend).select(&id).await
}

#[tauri::command]
async fn remote_forget(backend: State<'_, AppBackend>, id: String) -> Result<(), String> {
    core(&backend).forget(&id).await
}

/// "N item(s) waiting for you", asking for the permission first if it isn't settled. The
/// plugin calls block on the Android side, so this runs off the async workers.
fn notify(app: &AppHandle, open: u64) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let n = app.notification();
        let granted = match n.permission_state() {
            Ok(PermissionState::Granted) => true,
            Ok(PermissionState::Denied) => false,
            _ => matches!(n.request_permission(), Ok(PermissionState::Granted)),
        };
        if granted {
            let _ = n
                .builder()
                .title("dev-agent-team")
                .body(format!("{open} item(s) waiting for you"))
                .show();
        }
    });
}

/// The host's events under their own names (and a notification when the inbox grew), every
/// status change as `remote-status` and every change of the saved hosts as `remote-hosts`.
fn forward(app: &AppHandle, core: &Arc<PhoneCore>) {
    let (a, mut events, status) = (app.clone(), core.events(), core.status());
    tauri::async_runtime::spawn(async move {
        // The count seen last, from the host it came from: another host starts over.
        let (mut last, mut host) = (None, None);
        loop {
            match events.recv().await {
                Ok((name, payload)) => {
                    if name == "inbox-changed" {
                        let now = status.borrow().host_id.clone();
                        if now != host {
                            (last, host) = (None, now);
                        }
                        let (yes, seen) = should_notify(last, &payload);
                        last = seen;
                        if yes {
                            notify(&a, seen.unwrap_or_default());
                        }
                    }
                    let _ = a.emit(&name, payload);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    let (a, mut status) = (app.clone(), core.status());
    tauri::async_runtime::spawn(async move {
        loop {
            let now = status.borrow_and_update().clone();
            let _ = a.emit("remote-status", now);
            if status.changed().await.is_err() {
                return;
            }
        }
    });
    let (a, mut hosts) = (app.clone(), core.hosts());
    tauri::async_runtime::spawn(async move {
        loop {
            let now = hosts.borrow_and_update().clone();
            let _ = a.emit("remote-hosts", now);
            if hosts.changed().await.is_err() {
                return;
            }
        }
    });
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_barcode_scanner::init())
        .setup(|app| {
            // The core spawns its connection tasks with tokio::spawn.
            let _rt = tauri::async_runtime::handle().inner().enter();
            let core = PhoneCore::open(&app.path().app_data_dir()?)?;
            let terms: AppTerms = Terms::new(RemoteConn(core.clone()));
            app.manage(AppBackend::Remote(core.clone()));
            app.manage(terms);
            forward(app.handle(), &core);
            Ok(())
        })
        .invoke_handler(commands::shared_handler![
            log_ui_error,
            open_url,
            remote_status,
            remote_hosts,
            remote_pair,
            remote_select,
            remote_forget,
            terms::term_roots,
            terms::term_list,
            terms::term_creds,
            terms::term_new,
            terms::term_kill,
            terms::term_attach,
            terms::term_input,
            terms::term_input_bytes,
            terms::term_resize,
            terms::term_detach,
            terms::term_reset,
        ])
        .build(tauri::generate_context!())
        .expect("error while building dev-agent-team")
        .run(|app, event| {
            // Back from the background: reconnect now instead of waiting out the backoff.
            if let RunEvent::Resumed = event {
                if let Some(backend) = app.try_state::<AppBackend>() {
                    core(&backend).kick();
                }
            }
        });
}
