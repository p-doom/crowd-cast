//! System tray application
//!
//! Business logic for the tray UI: engine command dispatch, updater scheduling,
//! auth flow, settings panel. Platform-specific rendering is handled by
//! implementations of `PlatformTray`.

use anyhow::Result;
use image::imageops::FilterType;
use image::RgbaImage;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

use super::platform_tray::{
    PlatformTray, PlatformTrayPoll, TrayAction, TrayDisplayState, TrayIconPaths, TrayIconState,
};
use super::UpdaterController;
use crate::sync::{EngineCommand, EngineStatus};

// ---------------------------------------------------------------------------
// Globals shared with main.rs
// ---------------------------------------------------------------------------

/// Set when the user explicitly quits via the tray menu.
/// Read by `main.rs` after the tray loop exits to decide the process exit code.
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Why the last sign-in failed, for the tray loop to show (it knows if recording waits for it).
static SIGN_IN_FAILURE: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);

/// The user confirmed the sign-out. The tray loop does it, so that it cannot overtake or be
/// overtaken by the loop's own "signed in" message to the engine.
#[cfg(any(target_os = "macos", target_os = "windows"))]
static SIGN_OUT_CONFIRMED: AtomicBool = AtomicBool::new(false);

/// Sign in on a background thread, so the browser round trip never blocks the caller. The tray
/// loop picks up the result: `auth::take_auth_changed` on success, `SIGN_IN_FAILURE` otherwise.
pub fn start_sign_in(
    auth: std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>,
    runtime: std::sync::Arc<tokio::runtime::Runtime>,
) {
    super::sign_in_prompt::forget_later();
    std::thread::spawn(move || match runtime.block_on(crate::auth::sign_in(&auth)) {
        Ok(state) => info!("Sign-in successful: {}", state.email),
        Err(e) if e.is::<crate::auth::SignInSuperseded>() => info!("Sign-in stopped: {}", e),
        Err(e) => {
            error!("Sign-in failed: {:#}", e);
            *SIGN_IN_FAILURE.lock().unwrap() = Some(e);
        }
    });
}

/// [`start_sign_in`] for a dialog that may have been open for a while: the user can have signed
/// in, or started to, from the menu since.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn start_sign_in_unless_done(
    auth: std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>,
    runtime: std::sync::Arc<tokio::runtime::Runtime>,
) {
    let signed_in = runtime.block_on(auth.lock()).is_authenticated();
    if !signed_in && !crate::auth::sign_in_in_progress() {
        start_sign_in(auth, runtime);
    }
}

/// Check if the user explicitly quit via the tray menu.
pub fn was_quit_requested() -> bool {
    QUIT_REQUESTED.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Prepare-for-update logic (pure business logic, no platform dependency)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrepareForUpdateAction {
    Wait,
    SendCommand,
    ClearRequest,
}

fn status_blocks_immediate_update(status: &EngineStatus) -> bool {
    matches!(
        status,
        EngineStatus::Capturing { .. }
            | EngineStatus::RecordingBlocked
            | EngineStatus::Uploading { .. }
    )
}

fn status_needs_prepare_for_update(status: &EngineStatus) -> bool {
    matches!(
        status,
        EngineStatus::Capturing { .. } | EngineStatus::Paused | EngineStatus::RecordingBlocked
    )
}

fn next_prepare_for_update_action(
    request_pending: bool,
    last_status: Option<&EngineStatus>,
) -> PrepareForUpdateAction {
    if !request_pending {
        return PrepareForUpdateAction::Wait;
    }

    match last_status {
        Some(status) if status_needs_prepare_for_update(status) => {
            PrepareForUpdateAction::SendCommand
        }
        Some(_) => PrepareForUpdateAction::ClearRequest,
        None => PrepareForUpdateAction::Wait,
    }
}

// ---------------------------------------------------------------------------
// Bug report helpers
// ---------------------------------------------------------------------------

/// Issue tracker targeted by the "Report Bug…" menu item.
const BUG_REPORT_ISSUES_URL: &str = "https://github.com/p-doom/crowd-cast/issues/new";

/// Build the prefilled GitHub new-issue URL for the "Report Bug…" menu item.
/// Pure function (all environment data passed in) so URL encoding is testable.
fn build_bug_report_url(version: &str, os: &str, arch: &str, log_dir: &str) -> String {
    let title = format!("[Bug] <describe the issue> (agent v{}, {})", version, os);
    let body = format!(
        "## Description\n\n\
         <!-- What happened? What did you expect to happen? -->\n\n\
         ## Environment\n\n\
         - Agent version: {}\n\
         - Platform: {} ({})\n\
         - Log directory: `{}`\n\n\
         Please attach recent log files from the log directory above.\n",
        version, os, arch, log_dir
    );
    format!(
        "{}?title={}&body={}",
        BUG_REPORT_ISSUES_URL,
        urlencoding::encode(&title),
        urlencoding::encode(&body),
    )
}

/// Gather the current agent/environment details and build the issue URL.
fn bug_report_url() -> String {
    // Prefer the full build version stamped in by CI (matches the updater's
    // version handling); fall back to the Cargo version for dev builds.
    let version = option_env!("CROWD_CAST_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    let log_dir = crate::logging::get_log_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unavailable".to_string());
    build_bug_report_url(
        version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &log_dir,
    )
}

/// Open a URL in the user's default browser. Failures are logged, never fatal.
fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    // NOTE: do NOT use `cmd /C start <url>` — cmd treats `&` as a command
    // separator and would truncate the URL at `&body=`. rundll32 takes the
    // full URL as a single argument with no shell parsing (same approach as
    // the OAuth flow in src/auth/oauth.rs).
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if let Err(e) = result {
        warn!("Failed to open {} in browser: {}", url, e);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    warn!("No URL opener available on this platform; visit {}", url);
}

/// Same dashboard the sign-in success page links (src/auth/oauth.rs).
#[cfg(target_os = "windows")]
const DASHBOARD_URL: &str = "https://pdoom.org/crowd_cast_dashboard.html";

// ---------------------------------------------------------------------------
// Auth display helper
// ---------------------------------------------------------------------------

/// Compute the display strings for the auth section of the tray menu.
/// `None` while a token refresh holds the auth lock: "not known right now" must not be shown as
/// "signed out", because a click on the menu item does what its label says.
fn compute_auth_display(
    auth: &Option<std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>>,
) -> Option<AuthDisplay> {
    let Some(auth) = auth else {
        return Some(AuthDisplay {
            account_text: String::new(),
            sign_action_text: "Sign in (not configured)".to_string(),
            signed_in: false,
            stored: false,
        });
    };
    let mgr = auth.try_lock().ok()?;
    Some(match mgr.email() {
        Some(email) => AuthDisplay {
            account_text: if crate::upload::refusal::is_refused() {
                format!("Uploads refused for {}", email)
            } else {
                format!("Signed in as {}", email)
            },
            sign_action_text: "Sign out".to_string(),
            signed_in: true,
            stored: mgr.is_stored(),
        },
        None => AuthDisplay::signed_out(),
    })
}

/// What the account section of the tray menu shows.
struct AuthDisplay {
    account_text: String,
    sign_action_text: String,
    signed_in: bool,
    /// The login survives a restart.
    stored: bool,
}

impl AuthDisplay {
    fn signed_out() -> Self {
        Self {
            account_text: "Not uploading: sign in".to_string(),
            sign_action_text: "Sign in with Google".to_string(),
            signed_in: false,
            stored: false,
        }
    }
}

// ---------------------------------------------------------------------------
// TrayApp
// ---------------------------------------------------------------------------

/// System tray application — owns a platform tray and drives the event loop.
pub struct TrayApp {
    cmd_tx: mpsc::Sender<EngineCommand>,
    status_rx: broadcast::Receiver<EngineStatus>,
    platform_tray: Box<dyn PlatformTray>,
    updater: UpdaterController,
    last_updater_can_check: Option<bool>,
    last_status: Option<EngineStatus>,
    pending_prepare_for_update: bool,
    last_update_check: std::time::Instant,
    uploads_paused: bool,
    auth: Option<std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>>,
    auth_runtime: Option<std::sync::Arc<tokio::runtime::Runtime>>,
    // Cached display state for auth
    auth_display: AuthDisplay,
    /// The last sign-out, which may still wait for the auth lock.
    sign_out_thread: Option<std::thread::JoinHandle<()>>,
    /// A sign-in was running when the loop last looked.
    signing_in: bool,
    /// A new install that records only after its first sign-in.
    first_sign_in_required: bool,
    last_sign_in_reminder_check: std::time::Instant,
}

impl TrayApp {
    /// Create a new tray application with channels for engine communication
    pub fn new(
        cmd_tx: mpsc::Sender<EngineCommand>,
        status_rx: broadcast::Receiver<EngineStatus>,
        auth: Option<std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>>,
        auth_runtime: Option<std::sync::Arc<tokio::runtime::Runtime>>,
        first_sign_in_required: bool,
    ) -> Result<Self> {
        info!("Initializing system tray UI");

        let icon_paths = get_icon_paths()?;
        let platform_tray = create_platform_tray(&icon_paths)?;
        let updater = UpdaterController::new();

        // Compute initial auth display state
        let auth_display = compute_auth_display(&auth).unwrap_or_else(AuthDisplay::signed_out);
        // Look again from the tray loop, which also tells the engine if we are signed in. That
        // covers a sign-in whose process ended before the engine heard of it.
        crate::auth::mark_auth_changed();

        let uploads_paused = directories::ProjectDirs::from("dev", "crowd-cast", "agent")
            .and_then(|p| std::fs::read_to_string(p.data_dir().join("uploads_paused")).ok())
            .map(|s| s.trim() == "true")
            .unwrap_or(false);

        info!("System tray created");

        Ok(Self {
            cmd_tx,
            status_rx,
            platform_tray,
            updater,
            last_updater_can_check: None,
            last_status: None,
            pending_prepare_for_update: false,
            last_update_check: std::time::Instant::now(),
            uploads_paused,
            auth,
            auth_runtime,
            auth_display,
            sign_out_thread: None,
            signing_in: false,
            first_sign_in_required,
            last_sign_in_reminder_check: std::time::Instant::now(),
        })
    }

    /// Compute the full display state from current TrayApp state.
    fn compute_display_state(&self) -> TrayDisplayState {
        let (status_text, icon_state, can_start, can_stop) = match &self.last_status {
            Some(EngineStatus::Idle) => {
                ("Status: Idle".to_string(), TrayIconState::Idle, true, false)
            }
            Some(EngineStatus::Capturing { event_count }) => (
                format!("Status: Capturing ({} events)", event_count),
                TrayIconState::Recording,
                false,
                true,
            ),
            Some(EngineStatus::Paused) => (
                "Status: Idle (paused)".to_string(),
                TrayIconState::Idle,
                false,
                true,
            ),
            Some(EngineStatus::RecordingBlocked) => (
                "Status: Recording (no capture sources)".to_string(),
                TrayIconState::Blocked,
                false,
                true,
            ),
            Some(EngineStatus::SignInRequired) => (
                "Status: Sign in to start recording".to_string(),
                TrayIconState::Blocked,
                false,
                false,
            ),
            Some(EngineStatus::WaitingForOBS) => (
                "Status: Waiting for OBS...".to_string(),
                TrayIconState::Blocked,
                true,
                false,
            ),
            Some(EngineStatus::Uploading { chunk_id }) => (
                format!("Status: Uploading {}", chunk_id),
                TrayIconState::Idle,
                true,
                false,
            ),
            Some(EngineStatus::Error(msg)) => (
                format!("Status: Error - {}", truncate_str(msg, 30)),
                TrayIconState::Idle,
                true,
                false,
            ),
            None => ("Status: Idle".to_string(), TrayIconState::Idle, true, false),
        };

        TrayDisplayState {
            icon_state,
            status_text,
            account_text: self.auth_display.account_text.clone(),
            sign_action_text: self.auth_display.sign_action_text.clone(),
            auth_action_enabled: self.auth.is_some(),
            can_start,
            can_stop,
            uploads_text: if self.uploads_paused {
                "Resume Uploads".to_string()
            } else {
                "Pause Uploads".to_string()
            },
            can_check_updates: self.updater.can_check_for_updates(),
        }
    }

    /// Push current display state to the platform tray.
    fn refresh_display(&mut self) {
        let state = self.compute_display_state();
        self.platform_tray.update(&state);
    }

    /// Initialize and run the tray application event loop (blocks until quit)
    pub fn run(mut self) -> Result<()> {
        info!("Starting system tray event loop");

        self.platform_tray.init()?;

        QUIT_REQUESTED.store(false, Ordering::SeqCst);

        self.updater.start();
        if let Some(reason) = self.updater.reason() {
            info!("Updater unavailable: {}", reason);
        }

        // Push initial display state (includes uploads_paused, auth, updater)
        self.refresh_display();
        let mut restart_requested = false;

        loop {
            // Check for engine status updates (non-blocking)
            match self.status_rx.try_recv() {
                Ok(status) => {
                    self.update_status(&status);
                }
                Err(broadcast::error::TryRecvError::Lagged(n)) => {
                    warn!("Missed {} status updates", n);
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    // No updates, that's fine
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    info!("Status channel closed, exiting tray");
                    break;
                }
            }

            // Run one iteration of the platform event loop
            match self.platform_tray.poll() {
                PlatformTrayPoll::None => {}

                PlatformTrayPoll::Exit => {
                    info!("Tray loop signaled exit");
                    break;
                }

                PlatformTrayPoll::RequestRestart => {
                    restart_requested = true;
                }

                PlatformTrayPoll::Action(action) => match action {
                    TrayAction::Quit => {
                        info!("Quit requested via tray menu");
                        QUIT_REQUESTED.store(true, Ordering::SeqCst);
                        let _ = self.cmd_tx.try_send(EngineCommand::Shutdown);
                        break;
                    }
                    TrayAction::StartRecording => {
                        info!("Start recording requested via tray");
                        if let Err(e) = self.cmd_tx.try_send(EngineCommand::StartRecording) {
                            error!("Failed to send start recording command: {}", e);
                        }
                    }
                    TrayAction::StopRecording => {
                        info!("Stop recording requested via tray");
                        if let Err(e) = self.cmd_tx.try_send(EngineCommand::StopRecording) {
                            error!("Failed to send stop recording command: {}", e);
                        }
                    }
                    TrayAction::Panic => {
                        warn!("Panic button pressed via tray");
                        if let Err(e) = self.cmd_tx.try_send(EngineCommand::Panic) {
                            error!("Failed to send panic command: {}", e);
                        }
                    }
                    TrayAction::ToggleUploads => {
                        self.uploads_paused = !self.uploads_paused;
                        if self.uploads_paused {
                            info!("Uploads paused by user");
                            let _ = self.cmd_tx.try_send(EngineCommand::PauseUploads);
                        } else {
                            info!("Uploads resumed by user");
                            let _ = self.cmd_tx.try_send(EngineCommand::ResumeUploads);
                        }
                        self.refresh_display();
                    }
                    TrayAction::SignIn => {
                        self.handle_sign_in();
                    }
                    #[cfg(target_os = "windows")]
                    TrayAction::OpenDashboard => {
                        info!("Dashboard requested via tray");
                        open_url(DASHBOARD_URL);
                    }
                    TrayAction::Settings => {
                        self.show_settings_panel();
                    }
                    TrayAction::CheckForUpdates => {
                        if let Err(e) = self.updater.check_for_updates() {
                            warn!("Failed to check for updates: {}", e);
                        }
                        self.last_update_check = std::time::Instant::now();
                    }
                    TrayAction::ReportBug => {
                        info!("Bug report requested via tray");
                        open_url(&bug_report_url());
                    }
                },
            }

            // Not during a sign-in: a restart would kill it (PDOOM-2050). The request is only
            // reported once and leaving this loop ends the process, so keep it until then.
            if restart_requested && !crate::auth::sign_in_in_progress() {
                self.platform_tray.prepare_for_restart();
                let _ = self.cmd_tx.try_send(EngineCommand::RestartProcess);
                break;
            }

            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if SIGN_OUT_CONFIRMED.swap(false, Ordering::SeqCst) {
                self.sign_out();
            }

            // Signed in, signed out, or Google rejected the saved login. Not while a sign-out
            // still waits for the lock: we would look signed in and resume the recording.
            let signing_out = self
                .sign_out_thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished());
            if !signing_out && crate::auth::take_auth_changed() {
                if self.update_auth_display() {
                    self.refresh_display();
                    if self.auth_display.signed_in {
                        self.first_sign_in_required = false;
                        let stored = self.auth_display.stored;
                        if let Err(e) = self.cmd_tx.try_send(EngineCommand::SignedIn { stored }) {
                            error!("Failed to tell the engine about the sign-in: {}", e);
                        }
                    }
                }
            }

            let failure = SIGN_IN_FAILURE.lock().unwrap().take();
            if let Some(failure) = failure {
                self.show_sign_in_failure(failure);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            self.remind_to_sign_in();

            // Periodic background update check (bypasses Sparkle's scheduler
            // which relies on NSUserDefaults that may not persist).
            const UPDATE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);
            if self.last_update_check.elapsed() >= UPDATE_CHECK_INTERVAL {
                if self.updater.can_check_for_updates() {
                    info!("Scheduled background update check");
                    self.updater.check_for_updates_in_background();
                }
                self.last_update_check = std::time::Instant::now();
            }

            let signing_in = crate::auth::sign_in_in_progress();
            if signing_in != self.signing_in {
                self.signing_in = signing_in;
                self.update_updater_busy();
            }

            // Handle deferred auto-update install requests.
            self.pending_prepare_for_update |= self.updater.take_prepare_for_update_request();
            let prepare_action = next_prepare_for_update_action(
                self.pending_prepare_for_update,
                self.last_status.as_ref(),
            );

            // On Windows, WinSparkle launches the installer *first* and only then
            // asks the app to quit — and, unlike macOS Sparkle, it never terminates
            // the process itself. The installer is already running and waiting to
            // replace this exe, so we must clean-stop and exit promptly or its
            // Restart Manager step can't close us ("Setup was unable to close all
            // applications"). Any actionable state takes the same path as a tray
            // Quit: send Shutdown (flush segment + stop OBS), then break and exit.
            #[cfg(target_os = "windows")]
            match prepare_action {
                PrepareForUpdateAction::SendCommand | PrepareForUpdateAction::ClearRequest => {
                    info!("Auto-update staged an installer; shutting down to apply it");
                    crate::INTENTIONAL_EXIT.store(true, Ordering::SeqCst);
                    let _ = self.cmd_tx.try_send(EngineCommand::Shutdown);
                    break;
                }
                PrepareForUpdateAction::Wait => {}
            }

            // On macOS, Sparkle terminates (and relaunches) the app for us, so we
            // only need a clean stop while recording; otherwise just clear it.
            // Not during a sign-in; the request stays pending until it ends.
            #[cfg(not(target_os = "windows"))]
            match prepare_action {
                _ if self.signing_in => {}
                PrepareForUpdateAction::SendCommand => {
                    info!("Auto-update requested a clean stop before install");
                    // Mark as intentional so main exits with 0 (no KeepAlive restart)
                    crate::INTENTIONAL_EXIT.store(true, Ordering::SeqCst);
                    match self.cmd_tx.try_send(EngineCommand::PrepareForUpdate) {
                        Ok(()) => {
                            self.pending_prepare_for_update = false;
                        }
                        Err(e) => {
                            warn!("Failed to queue prepare-for-update command: {}", e);
                        }
                    }
                }
                PrepareForUpdateAction::ClearRequest => {
                    self.pending_prepare_for_update = false;
                    if self
                        .last_status
                        .as_ref()
                        .is_some_and(|status| !status_blocks_immediate_update(status))
                    {
                        self.updater.set_busy(false);
                    }
                }
                PrepareForUpdateAction::Wait => {}
            }

            // Refresh display if updater availability changed
            let can_check = self.updater.can_check_for_updates();
            if self.last_updater_can_check != Some(can_check) {
                self.last_updater_can_check = Some(can_check);
                self.refresh_display();
            }

            // Small sleep to prevent busy loop when no events
            std::thread::sleep(std::time::Duration::from_millis(16));
        }

        info!("Tray event loop exited");
        Ok(())
    }

    /// Process a new engine status: update internal state and refresh the display.
    fn update_status(&mut self, status: &EngineStatus) {
        self.last_status = Some(status.clone());

        self.update_updater_busy();

        self.refresh_display();

        debug!(
            "Tray status updated: {}",
            match status {
                EngineStatus::Idle => "Idle".to_string(),
                EngineStatus::Capturing { event_count } =>
                    format!("Capturing ({} events)", event_count),
                EngineStatus::Paused => "Paused".to_string(),
                EngineStatus::RecordingBlocked => "RecordingBlocked".to_string(),
                EngineStatus::WaitingForOBS => "WaitingForOBS".to_string(),
                EngineStatus::SignInRequired => "SignInRequired".to_string(),
                EngineStatus::Uploading { chunk_id } => format!("Uploading {}", chunk_id),
                EngineStatus::Error(msg) => format!("Error: {}", msg),
            }
        );
    }

    /// Refresh the cached auth display from the auth manager. False if that is locked right now:
    /// the cached state may be outdated, and the tray loop looks again next round.
    fn update_auth_display(&mut self) -> bool {
        let Some(display) = compute_auth_display(&self.auth) else {
            crate::auth::mark_auth_changed();
            return false;
        };
        self.auth_display = display;
        true
    }

    /// Tell the updater whether it must wait: for the recording, or for a sign-in, which the
    /// restart after an update would kill.
    fn update_updater_busy(&self) {
        let status_blocks = self
            .last_status
            .as_ref()
            .is_some_and(status_blocks_immediate_update);
        self.updater.set_busy(status_blocks || self.signing_in);
    }

    /// The menu item was clicked: sign out or in, whichever its label said. Both run on a
    /// background thread, because a token refresh can hold the auth lock for a while and the
    /// tray must stay responsive.
    fn handle_sign_in(&mut self) {
        let (Some(auth), Some(rt)) = (self.auth.clone(), self.auth_runtime.clone()) else {
            warn!("Auth not configured — cannot sign in");
            return;
        };

        if self.auth_display.signed_in {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            super::dialogs::ask_in_background(
                "Sign out of crowd-cast?",
                "Recording stops, and nothing uploads until you sign in again.".to_string(),
                "Sign Out",
                "Cancel",
                |sign_out| SIGN_OUT_CONFIRMED.store(sign_out, Ordering::SeqCst),
            );
            // Linux has no dialog here, so it signs out as before and keeps recording.
            #[cfg(target_os = "linux")]
            self.sign_out();
            return;
        }

        start_sign_in(auth, rt);
    }

    fn sign_out(&mut self) {
        let (Some(auth), Some(rt)) = (self.auth.clone(), self.auth_runtime.clone()) else {
            return;
        };
        info!("Signing out...");
        crate::auth::AuthManager::delete_saved_login();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Err(e) = self.cmd_tx.try_send(EngineCommand::SignedOut) {
            error!("Failed to stop recording for the sign-out: {}", e);
        }
        self.sign_out_thread = Some(std::thread::spawn(move || {
            rt.block_on(async { auth.lock().await.logout() })
        }));
    }

    /// Tell the user a sign-in failed and offer another try.
    fn show_sign_in_failure(&self, failure: anyhow::Error) {
        let waiting = matches!(self.last_status, Some(EngineStatus::SignInRequired));
        #[cfg(target_os = "linux")]
        {
            let _ = (failure, waiting); // no dialogs here; start_sign_in logged the reason
            super::notifications::show_sign_in_failed_notification();
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let text = format!(
                "{}.\n\n{}",
                failure,
                if waiting {
                    "crowd-cast starts recording once you are signed in."
                } else {
                    "Recordings only upload while you are signed in."
                }
            );
            if let (Some(auth), Some(rt)) = (self.auth.clone(), self.auth_runtime.clone()) {
                super::dialogs::ask_in_background(
                    "Google sign-in did not work",
                    text,
                    "Try Again",
                    "Later",
                    move |try_again| {
                        if try_again {
                            start_sign_in_unless_done(auth, rt);
                        } else {
                            super::sign_in_prompt::remember_later();
                        }
                    },
                );
            }
        }
    }

    /// Repeat the sign-in question while a new install still waits for its first sign-in. A PC
    /// that only sleeps can run for days without a launch that would ask.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn remind_to_sign_in(&mut self) {
        const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
        if !self.first_sign_in_required || self.last_sign_in_reminder_check.elapsed() < CHECK_EVERY
        {
            return;
        }
        self.last_sign_in_reminder_check = std::time::Instant::now();
        if self.auth_display.signed_in
            || crate::auth::sign_in_in_progress()
            || super::dialogs::any_open()
            || !super::sign_in_prompt::is_due()
        {
            return;
        }
        if let (Some(auth), Some(rt)) = (self.auth.clone(), self.auth_runtime.clone()) {
            super::sign_in_prompt::ask(auth, rt, true, || {});
        }
    }

    fn show_settings_panel(&self) {
        let config = match crate::config::Config::load() {
            Ok(c) => c,
            Err(e) => {
                error!("Failed to load config for settings panel: {}", e);
                return;
            }
        };

        let result = match super::app_selector::show_panel(
            &config.capture.target_apps,
            config.capture.capture_all,
        ) {
            Ok(r) => r,
            Err(e) => {
                error!("Settings panel error: {}", e);
                return;
            }
        };

        if !result.saved {
            return;
        }

        // Save to config file
        let mut config = config;
        config.capture.target_apps = result.selected_apps.clone();
        config.capture.capture_all = result.capture_all;
        if let Err(e) = config.save() {
            error!("Failed to save config: {}", e);
            return;
        }

        // Tell the engine to reload
        if let Err(e) = self.cmd_tx.try_send(EngineCommand::ReloadTargetApps {
            target_apps: result.selected_apps,
            capture_all: result.capture_all,
        }) {
            error!("Failed to send reload command: {}", e);
        }
    }
}

// ---------------------------------------------------------------------------
// Platform tray factory
// ---------------------------------------------------------------------------

fn create_platform_tray(icon_paths: &TrayIconPaths) -> Result<Box<dyn PlatformTray>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(super::tray_macos::MacOSTray::new(icon_paths)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(super::tray_windows::WindowsTray::new(icon_paths)?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(super::tray_linux::LinuxTray::new(icon_paths)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = icon_paths;
        Ok(Box::new(super::platform_tray::StubTray))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{
        build_bug_report_url, next_prepare_for_update_action, status_blocks_immediate_update,
        status_needs_prepare_for_update, PrepareForUpdateAction,
    };
    use crate::sync::EngineStatus;

    #[test]
    fn bug_report_url_encodes_title_and_body() {
        let url = build_bug_report_url(
            "1.0.6.1099",
            "macos",
            "aarch64",
            "/Users/test/Library/Logs/crowd-cast",
        );

        assert!(url.starts_with("https://github.com/p-doom/crowd-cast/issues/new?title="));
        // Exactly one raw `&` (the title/body query separator); everything else
        // (spaces, newlines, `#`, backticks) must be percent-encoded.
        assert_eq!(url.matches('&').count(), 1);
        assert!(url.contains("&body="));
        for raw in [' ', '\n', '#', '`', '<', '>'] {
            assert!(!url.contains(raw), "unencoded {:?} in {}", raw, url);
        }

        // The body must survive a decode round-trip with all metadata intact.
        let body_encoded = url.split("&body=").nth(1).unwrap();
        let body = urlencoding::decode(body_encoded).unwrap();
        assert!(body.contains("Agent version: 1.0.6.1099"));
        assert!(body.contains("Platform: macos (aarch64)"));
        assert!(body.contains("`/Users/test/Library/Logs/crowd-cast`"));

        let title_encoded = url
            .split("?title=")
            .nth(1)
            .unwrap()
            .split("&body=")
            .next()
            .unwrap();
        let title = urlencoding::decode(title_encoded).unwrap();
        assert!(title.contains("agent v1.0.6.1099"));
        assert!(title.contains("macos"));
    }

    #[test]
    fn update_blocking_statuses_match_policy() {
        assert!(status_blocks_immediate_update(&EngineStatus::Capturing {
            event_count: 1
        }));
        assert!(status_blocks_immediate_update(
            &EngineStatus::RecordingBlocked
        ));
        assert!(status_blocks_immediate_update(&EngineStatus::Uploading {
            chunk_id: "chunk".into(),
        }));

        assert!(!status_blocks_immediate_update(&EngineStatus::Idle));
        assert!(!status_blocks_immediate_update(
            &EngineStatus::WaitingForOBS
        ));
        assert!(!status_blocks_immediate_update(
            &EngineStatus::SignInRequired
        ));
        assert!(!status_blocks_immediate_update(&EngineStatus::Error(
            "boom".into()
        )));
    }

    #[test]
    fn prepare_for_update_only_targets_active_recording_states() {
        assert!(status_needs_prepare_for_update(&EngineStatus::Capturing {
            event_count: 1
        }));
        assert!(status_needs_prepare_for_update(&EngineStatus::Paused));
        assert!(status_needs_prepare_for_update(
            &EngineStatus::RecordingBlocked
        ));

        assert!(!status_needs_prepare_for_update(&EngineStatus::Idle));
        assert!(!status_needs_prepare_for_update(
            &EngineStatus::WaitingForOBS
        ));
        assert!(!status_needs_prepare_for_update(&EngineStatus::Uploading {
            chunk_id: "chunk".into(),
        }));
    }

    #[test]
    fn prepare_for_update_action_is_one_shot_and_status_driven() {
        assert_eq!(
            next_prepare_for_update_action(true, Some(&EngineStatus::Capturing { event_count: 1 })),
            PrepareForUpdateAction::SendCommand
        );
        assert_eq!(
            next_prepare_for_update_action(true, Some(&EngineStatus::Paused)),
            PrepareForUpdateAction::SendCommand
        );
        assert_eq!(
            next_prepare_for_update_action(true, Some(&EngineStatus::Idle)),
            PrepareForUpdateAction::ClearRequest
        );
        assert_eq!(
            next_prepare_for_update_action(
                true,
                Some(&EngineStatus::Uploading {
                    chunk_id: "chunk".into(),
                })
            ),
            PrepareForUpdateAction::ClearRequest
        );
        assert_eq!(
            next_prepare_for_update_action(true, None),
            PrepareForUpdateAction::Wait
        );
        assert_eq!(
            next_prepare_for_update_action(false, Some(&EngineStatus::Idle)),
            PrepareForUpdateAction::Wait
        );
    }
}

// ---------------------------------------------------------------------------
// Icon generation (cross-platform)
// ---------------------------------------------------------------------------

/// Truncate a string to a maximum length, adding ellipsis if needed
fn truncate_str(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}...", &s[..max_len.saturating_sub(3)])
    }
}

/// Get the paths to the tray icons for each capture state
fn get_icon_paths() -> Result<TrayIconPaths> {
    let icon_dir = directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.cache_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir());

    std::fs::create_dir_all(&icon_dir)?;
    let ext = if cfg!(target_os = "windows") {
        "ico"
    } else {
        "png"
    };

    let paths = TrayIconPaths {
        idle: icon_dir.join(format!("tray_idle.{}", ext)),
        recording: icon_dir.join(format!("tray_recording.{}", ext)),
        blocked: icon_dir.join(format!("tray_blocked.{}", ext)),
    };

    // Regenerate icons if any are missing or if the app version changed
    let version_file = icon_dir.join("tray_version");
    let current_version = env!("CARGO_PKG_VERSION");
    let cached_version = std::fs::read_to_string(&version_file).unwrap_or_default();
    let needs_create = cached_version.trim() != current_version
        || !paths.idle.exists()
        || !paths.recording.exists()
        || !paths.blocked.exists();

    if needs_create {
        create_tray_icons(&paths)?;
        let _ = std::fs::write(&version_file, current_version);
        info!("Created tray icons in {:?}", icon_dir);
    }

    Ok(paths)
}

fn create_tray_icons(paths: &TrayIconPaths) -> Result<()> {
    let size = 32u32;
    let base = load_base_icon(size);
    let variants: [(TrayIconState, [u8; 4], &PathBuf); 3] = [
        (TrayIconState::Idle, [158, 158, 158, 255], &paths.idle),
        (
            TrayIconState::Recording,
            [76, 175, 80, 255],
            &paths.recording,
        ),
        (TrayIconState::Blocked, [255, 152, 0, 255], &paths.blocked),
    ];

    for (_state, color, path) in variants {
        let mut img = base.clone();
        apply_status_dot(&mut img, color);
        img.save(path)?;
        debug!("Tray icon generated: {:?}", path);
    }

    Ok(())
}

fn load_base_icon(size: u32) -> RgbaImage {
    let logo_bytes = include_bytes!("../../assets/logo.png");
    if let Ok(image) = image::load_from_memory(logo_bytes) {
        image
            .resize_exact(size, size, FilterType::Lanczos3)
            .to_rgba8()
    } else {
        create_fallback_icon(size)
    }
}

fn create_fallback_icon(size: u32) -> RgbaImage {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - size as f32 / 2.0;
            let dy = y as f32 - size as f32 / 2.0;
            let dist = (dx * dx + dy * dy).sqrt();
            let radius = size as f32 / 2.0 - 2.0;

            if dist < radius {
                rgba.push(68);
                rgba.push(68);
                rgba.push(68);
                rgba.push(255);
            } else {
                rgba.push(0);
                rgba.push(0);
                rgba.push(0);
                rgba.push(0);
            }
        }
    }

    image::RgbaImage::from_raw(size, size, rgba)
        .unwrap_or_else(|| image::RgbaImage::new(size, size))
}

fn apply_status_dot(img: &mut RgbaImage, color: [u8; 4]) {
    let size = img.width().min(img.height());
    if size == 0 {
        return;
    }

    let radius = size as f32 * 0.18;
    let cx = size as f32 - radius - 2.0;
    let cy = size as f32 - radius - 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            if (dx * dx + dy * dy).sqrt() <= radius {
                img.put_pixel(x, y, image::Rgba(color));
            }
        }
    }
}
