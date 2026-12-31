//! System tray UI and notifications

pub mod app_selector;
#[cfg(target_os = "windows")]
mod aumid_windows;
/// Shared Ed25519 message construction for the Linux appcast manifest (also `#[path]`-included
/// by `bin/cc-sign-manifest`). Linux-only; the signer binary compiles it standalone.
#[cfg(target_os = "linux")]
pub(crate) mod appcast_sig;
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod dialogs;
pub mod notifications;
#[cfg(target_os = "linux")]
pub mod notify_linux;
mod platform_tray;
pub mod sign_in_prompt;
mod tray;
pub mod tray_ffi;
#[cfg(target_os = "linux")]
mod tray_linux;
#[cfg(target_os = "macos")]
mod tray_macos;
#[cfg(target_os = "windows")]
mod tray_windows;
#[cfg(target_os = "linux")]
pub(crate) mod update_dialog;
mod updater;
#[cfg(target_os = "windows")]
mod updater_windows;
#[cfg(target_os = "linux")]
mod updater_linux;

pub use notifications::{
    init_notifications, is_authorized as notifications_authorized,
    show_capture_resumed_notification, show_display_change_notification,
    show_obs_download_started_notification, show_permissions_missing_notification,
    show_recording_started_notification, show_recording_stopped_notification,
    show_setup_configuring_notification, show_sources_refreshed_notification,
    show_update_completed_notification, show_update_installing_notification, NotificationAction,
};
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use notifications::show_capture_stuck_notification;
#[cfg(target_os = "windows")]
pub use notifications::show_window_uncapturable_notification;
pub use tray::*;
#[cfg(target_os = "linux")]
pub use tray_linux::request_tray_exit;
#[cfg(target_os = "windows")]
pub use tray_windows::request_tray_exit;
pub use updater::UpdaterController;

/// Register the Windows notification identity (AUMID + Start Menu shortcut) so
/// toasts are branded as crowd-cast. No-op error handling inside.
#[cfg(target_os = "windows")]
pub fn register_notification_identity() {
    aumid_windows::register();
}

#[cfg(target_os = "macos")]
pub fn current_app_bundle_path() -> Option<std::path::PathBuf> {
    use std::ffi::OsStr;

    let exe = std::env::current_exe().ok()?;
    let macos_dir = exe.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }

    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }

    let app_dir = contents_dir.parent()?;
    if app_dir.extension() != Some(OsStr::new("app")) {
        return None;
    }

    Some(app_dir.to_path_buf())
}

/// Returns true when running from a macOS .app bundle.
#[cfg(target_os = "macos")]
pub fn is_running_in_app_bundle() -> bool {
    current_app_bundle_path().is_some()
}

/// Non-macOS stub.
#[cfg(not(target_os = "macos"))]
pub fn is_running_in_app_bundle() -> bool {
    false
}

/// Non-macOS stub.
#[cfg(not(target_os = "macos"))]
pub fn current_app_bundle_path() -> Option<std::path::PathBuf> {
    None
}
