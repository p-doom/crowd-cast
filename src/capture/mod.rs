//! Embedded libobs capture module
//!
//! This module provides screen capture and recording functionality using
//! libobs directly (embedded), rather than communicating with an external
//! OBS process via WebSocket.
//!
//! Key benefits:
//! - Single binary distribution (no external OBS dependency)
//! - Direct control over capture sources and recording
//! - Ability to fix ScreenCaptureKit issues directly

mod apps;
// The probe itself is platform-neutral (and its luma maths is unit-tested everywhere), but
// only macOS registers it today — the black-output recovery ladder that consumes it is
// macOS-only, and an unread probe would cost every frame a downscale for nothing.
#[cfg_attr(not(all(target_os = "macos", not(no_tray))), allow(dead_code))]
pub(crate) mod black_probe;
mod context;
#[cfg(target_os = "windows")]
mod encoder_fallback;
#[cfg(target_os = "windows")]
pub(crate) mod dead_windows;
#[cfg(target_os = "linux")]
pub(crate) mod focus;
mod frontmost;
#[cfg(target_os = "windows")]
mod obs_log;
#[cfg(target_os = "macos")]
mod mac_geometry;
#[cfg(target_os = "linux")]
pub(crate) mod gnome_screencast;
#[cfg(target_os = "linux")]
pub(crate) mod monitor_layout;
mod recording;
mod recovery;
#[cfg(target_os = "windows")]
mod refused_windows;
mod sources;
#[cfg(target_os = "windows")]
pub(crate) mod win_enum;
#[cfg(target_os = "windows")]
mod window_geometry;
#[cfg(target_os = "linux")]
pub(crate) mod wayland_output;
#[cfg(target_os = "linux")]
pub(crate) mod x11_windows;

/// Whether this is a GNOME Wayland session, where per-app capture goes through the private
/// Mutter ScreenCast API (picker-free) rather than the portal. Cheap env check; the actual
/// availability of the focus extension (which supplies window-ids) is gated at use.
#[cfg(target_os = "linux")]
pub fn is_gnome_wayland() -> bool {
    sources::is_wayland_session() && crate::installer::gnome_focus::is_gnome()
}

/// Before OBS initializes, force the bundled obs-pipewire plugin onto shared-memory buffers when
/// the NVIDIA proprietary driver is active (a DRM `card*` bound to the `nvidia` driver, not the
/// open `nouveau`). OBS cannot import that driver's DMA-BUF screencast frames into its GL context:
/// the texture is black, so recordings are black even though frames are drawn and encoded. The
/// plugin reads `CROWD_CAST_PIPEWIRE_FORCE_SHM` (crowd-cast patch in
/// `packaging/linux/patches/obs-pipewire-connect-node.patch`). No-op off Linux, off that driver,
/// or when already set. Must run before [`CaptureContext::new`]; AMD/Intel keep zero-copy DMA-BUF.
pub fn force_pipewire_shm_if_needed() {
    #[cfg(target_os = "linux")]
    {
        const VAR: &str = "CROWD_CAST_PIPEWIRE_FORCE_SHM";
        if std::env::var_os(VAR).is_some() {
            return;
        }
        let nvidia = std::fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                n.starts_with("card") && !n.contains('-')
            })
            .any(|e| {
                std::fs::read_link(e.path().join("device/driver"))
                    .ok()
                    .and_then(|d| d.file_name().map(|n| n == "nvidia"))
                    .unwrap_or(false)
            });
        if nvidia {
            std::env::set_var(VAR, "1");
            tracing::info!(
                "NVIDIA proprietary driver detected: forcing PipeWire shared-memory capture (DMA-BUF import renders black on this driver)"
            );
        }
    }
}

/// Whether this platform/session can drive the single-active-app capture model (capture
/// only the frontmost tracked app, switching on focus). macOS always can (ScreenCaptureKit
/// per-app). Windows always can (per-window capture + follow focus). Linux can only when the
/// current session has an explicitly supported per-app backend: GNOME Wayland through private
/// Mutter ScreenCast, or pure X11 through XComposite.
pub fn is_single_active_capable() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        crate::installer::requirements::per_app_capture_available()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

pub use apps::{list_capturable_apps, list_running_apps};
pub use context::{CaptureContext, RecordingSession};
#[cfg(target_os = "windows")]
pub use encoder_fallback::{set_video_encoder_override, take_encode_failure, FAILED_ENCODER_TTL_DAYS};
pub use frontmost::{get_frontmost_app, AppInfo};
pub use recording::{
    calculate_output_dimensions, RecordingConfig, RecordingOutput, RecordingOutputBuilder,
    RecordingState, VideoCodecPreference,
};
pub use recovery::{get_display_name, get_display_uuid, DisplayChangeEvent, DisplayMonitor};
pub use sources::{
    capture_source_creations_returned, get_main_display_resolution, get_main_display_uuid,
    ScreenCaptureSource,
};
// Linux/Wayland display-capture restore-token persistence (handled in main): the reserved
// map key and the session predicate used to gate the one-time monitor-pick wait.
#[cfg(target_os = "linux")]
pub(crate) use sources::{is_wayland_session, DISPLAY_CAPTURE_KEY};
// Windows: typed "app has no capturable window" signal — the engine downcasts refresh errors
// to it so a window-less app pauses instead of escalating (PDOOM-1274).
#[cfg(target_os = "windows")]
pub(crate) use sources::NoCapturableWindow;

/// Events emitted by the capture system
#[derive(Debug, Clone)]
pub enum CaptureEvent {
    /// Recording started
    RecordingStarted,
    /// Recording stopped with output file path
    RecordingStopped { path: Option<std::path::PathBuf> },
    /// Capture source state changed
    SourceStateChanged { name: String, active: bool },
    /// All sources recovered after display reconnect
    SourcesRecovered,
}

/// Combined capture state
#[derive(Debug, Clone, Default)]
pub struct CaptureState {
    /// Whether we should be logging input (recording active + sources working)
    pub should_capture: bool,
    /// Current recording state
    pub recording: RecordingStateInfo,
    /// Whether any capture source is active
    pub any_source_active: bool,
}

/// Recording state information
#[derive(Debug, Clone, Default)]
pub struct RecordingStateInfo {
    pub is_recording: bool,
    pub is_paused: bool,
    pub output_path: Option<std::path::PathBuf>,
}
