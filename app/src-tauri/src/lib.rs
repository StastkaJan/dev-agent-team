//! The dev-agent-team app: the desktop app over this machine's dat root, and the Android app
//! over a paired host. The commands they share live in `commands` and `terms`.

pub mod commands;
#[cfg(not(target_os = "android"))]
mod desktop;
#[cfg(target_os = "android")]
pub mod phone_core;
pub mod terms;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(not(target_os = "android"))]
    desktop::run();
    // Placeholder until the phone wiring (Plan 4, Task 3): the shared commands, all "not paired".
    #[cfg(target_os = "android")]
    tauri::Builder::default()
        .manage(commands::AppBackend::Remote(std::sync::Arc::new(phone_core::PhoneCore)))
        .manage(terms::AppTerms::new(phone_core::RemoteConn))
        .invoke_handler(commands::shared_handler![
            terms::term_roots, terms::term_list, terms::term_new, terms::term_kill, terms::term_attach,
            terms::term_input, terms::term_input_bytes, terms::term_resize, terms::term_detach,
            terms::term_reset,
        ])
        .run(tauri::generate_context!())
        .expect("error while running dev-agent-team");
}
