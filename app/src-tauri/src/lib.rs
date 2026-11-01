//! The dev-agent-team app: the desktop app over this machine's dat root, and the Android app
//! over a paired host. The commands they share live in `commands` and `terms`.

pub mod commands;
#[cfg(not(target_os = "android"))]
mod desktop;
#[cfg(target_os = "android")]
mod phone;
pub mod phone_core;
pub mod terms;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(not(target_os = "android"))]
    desktop::run();
    #[cfg(target_os = "android")]
    phone::run();
}
