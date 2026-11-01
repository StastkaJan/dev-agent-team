//! The dev-agent-team app: the desktop app over this machine's dat root, and the Android app
//! over a paired host. The commands they share live in `commands` and `terms`.

pub mod commands;
#[cfg(not(target_os = "android"))]
mod desktop;
pub mod phone_core;
pub mod terms;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(not(target_os = "android"))]
    desktop::run();
    // Placeholder until the phone wiring (Plan 4, Task 3): the shared commands over the core.
    #[cfg(target_os = "android")]
    tauri::Builder::default()
        .setup(|app| {
            use tauri::Manager;
            let _rt = tauri::async_runtime::handle().inner().enter();
            let core = phone_core::PhoneCore::open(&app.path().app_data_dir()?)?;
            app.manage(commands::AppBackend::Remote(core.clone()));
            app.manage(terms::AppTerms::new(phone_core::RemoteConn(core)));
            Ok(())
        })
        .invoke_handler(commands::shared_handler![
            terms::term_roots, terms::term_list, terms::term_new, terms::term_kill, terms::term_attach,
            terms::term_input, terms::term_input_bytes, terms::term_resize, terms::term_detach,
            terms::term_reset,
        ])
        .run(tauri::generate_context!())
        .expect("error while running dev-agent-team");
}
