//! Synchronization engine
//!
//! Coordinates input capture with recording state and filters input
//! based on the frontmost application. Manages libobs recording with
//! HEVC hardware encoding (VideoToolbox on macOS) when available.
//!
//! Supports segmented recording for progressive upload - recordings are
//! split into fixed-duration segments that are uploaded and deleted
//! immediately to minimize storage overhead.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::capture::{
    get_display_uuid, get_frontmost_app, get_main_display_resolution, CaptureContext,
    DisplayChangeEvent, DisplayMonitor, RecordingSession,
};
use crate::config::Config;
use crate::data::{
    CompletedChunk, ContextEvent, EventType, InputEvent, InputEventBuffer, MetadataEvent,
    UNCAPTURED_APP_ID, UNKNOWN_APP_ID,
};
use crate::input::{create_input_backend, InputBackend};
use crate::installer::permissions::describe_missing_permissions;
use crate::ui::notifications::{
    is_authorized as notifications_authorized, show_idle_paused_notification,
    show_idle_resumed_notification, show_low_disk_notification,
    show_permissions_missing_notification, show_recording_paused_notification,
    show_recording_resumed_notification, show_recording_started_notification,
    show_recording_stopped_notification, NotificationAction,
};
use crate::upload::Uploader;

use super::{EngineCommand, EngineStatus};

/// Warn when free space on the recording volume drops below this. crowd-cast's
/// own files stay small (uploads delete them), so this mostly catches the disk
/// filling from other things, which would otherwise silently stop recording.
const LOW_DISK_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
/// How often to check free space (it's a syscall, so don't run it every poll).
const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// How often to re-check the captured source resolution for changes. Resolution
/// changes are rare (app switch / window resize), so this need not run every poll.
const SOURCE_RES_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Wall-clock gap between consecutive poll ticks above which we treat the process as having been
/// frozen by a system suspend (Windows/Linux) — far longer than any real poll interval or hitch,
/// so only a genuine sleep/resume trips it. On trip, an in-progress recording is restarted fresh.
#[cfg(not(target_os = "macos"))]
const WAKE_RESTART_GAP: Duration = Duration::from_secs(60);

/// Aspect ratio (width / height), or 0.0 when the height is unknown.
fn aspect_ratio(width: u32, height: u32) -> f64 {
    if height == 0 {
        0.0
    } else {
        width as f64 / height as f64
    }
}

/// Free bytes available to the caller on the volume containing `path`, or None
/// if it can't be determined (e.g. the path doesn't exist).
#[cfg(target_os = "windows")]
fn free_space_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_avail)
}

/// Free bytes available on the volume containing `path` (unix), or None on error.
#[cfg(not(target_os = "windows"))]
fn free_space_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    let rc = unsafe { libc::statfs(cpath.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    Some((stat.f_bavail as u64).saturating_mul(stat.f_bsize as u64))
}

/// Restart the current process with a clean OBS context.
/// Uses a fresh process on macOS so AppKit/ControlCenter also get a fresh
/// status-item identity. Falls back to Unix exec on other platforms.
fn restart_process() -> ! {
    info!("Restarting process for fresh OBS context...");
    save_pending_sign_out();

    // Intentional, logged restart; clear the "run in progress" marker so the relaunched
    // process does not misread this handoff as an unclean exit (PDOOM-1448, part 3). Runs
    // before the macOS branch below, which never returns. A no-op off Windows.
    crate::crash::clear_run_marker();

    #[cfg(all(target_os = "macos", not(no_tray)))]
    {
        restart_macos_process();
    }

    let exe = std::env::current_exe().expect("Failed to get current executable path");
    let args: Vec<String> = std::env::args().skip(1).collect();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe).args(&args).exec();
        // exec() only returns on error
        error!("exec failed: {}", err);
        std::process::exit(1);
    }

    #[cfg(not(unix))]
    {
        // The replacement waits for this process to exit before it starts recording, instead
        // of reporting itself as a second agent (single_instance_win.rs).
        std::process::Command::new(&exe)
            .args(&args)
            .env(crate::single_instance_win::HANDOFF_ENV, "1")
            .spawn()
            .expect("Failed to restart process");
        // End this process outright instead of std::process::exit. A restart usually follows a
        // hung OBS call, and the normal exit then often never finished (DLL teardown): the old
        // process lived on for hours, still holding the recording file and the encoder, and the
        // next stop hung too (PDOOM-1552). Everything the replacement needs (segment manifest,
        // recording state) is already on disk.
        crate::single_instance_win::terminate_current_process(0);
    }
}

/// Exponential-backoff schedule for tray-watchdog restarts. The pre-#108
/// watchdog retried forever with no spacing (the self-healing that kept the
/// tray alive across wake glitches) but on a persistently-detaching status-item
/// host that became a restart storm and an ANR. A hard cap (6/hour) fixed the
/// storm but ABANDONED the tray for the rest of the window when a rough wake
/// burned the budget — users saw the icon gone for up to an hour. Backoff keeps
/// both properties: restarts never stop (a wake detach is fixed by exactly one
/// restart, and even a stubborn detach heals within [`RESTART_BACKOFF_MAX`]),
/// while the steady-state storm rate (~4/hour) is far below even the old cap.
/// The first restart in a quiet window fires immediately; each subsequent one
/// within [`RESTART_HISTORY_WINDOW`] must wait twice as long as the last,
/// starting at [`RESTART_BACKOFF_BASE`]. History ages out after a quiet window,
/// resetting the backoff. Shared by the macOS tray watchdog and the
/// macOS/Windows dead-capture-source escalation.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
const RESTART_BACKOFF_BASE: u64 = 15;

/// Ceiling for the backoff gap between watchdog restarts (15 minutes).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
const RESTART_BACKOFF_MAX: u64 = 900;

/// Sliding window over which restart history is kept for backoff computation.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
const RESTART_HISTORY_WINDOW: Duration = Duration::from_secs(3600);

/// Wait (bounded) for the display configuration to hold still after a change
/// event. Settled = two consecutive reads of the active display list, 800ms
/// apart, that are identical, non-empty, and whose main display has a
/// resolvable UUID (the exact input SCK source creation needs).
///
/// Returns `true` if it settled, `false` if it gave up after ~8s of continued
/// flux. Callers that only do an in-place reinit can ignore the result (failing
/// open is no worse than recreating straight into the flux). Callers that RESTART
/// must gate on `true`: restarting mid-flux is what crashed SCK init and
/// crash-looped historically (#56), so during sustained flux they fall back to
/// the non-crashing in-place path instead.
#[cfg(target_os = "macos")]
async fn wait_for_displays_to_settle() -> bool {
    use core_graphics::display::CGDisplay;

    let read_displays = || CGDisplay::active_displays().unwrap_or_default();

    let mut prev = read_displays();
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let cur = read_displays();
        let main_resolvable =
            !cur.is_empty() && crate::capture::get_display_uuid(CGDisplay::main().id).is_some();
        if main_resolvable && cur == prev {
            return true;
        }
        debug!(
            "display set still settling ({} -> {} displays, main uuid ok: {})",
            prev.len(),
            cur.len(),
            main_resolvable
        );
        prev = cur;
    }
    warn!("display set did not settle within ~8s; proceeding with in-place reinit (no restart)");
    false
}

/// What the capture watchdog should do about a not-ready active source. Pure (no OBS, no
/// I/O) so the decision is unit-tested directly — the caller supplies the facts.
///
/// The state is PER-APP: `dead_for` is how long THIS app's source has been *continuously*
/// not-ready, and `already_restarted` / `already_alerted` are that app's own flags — never a
/// global signal. That is what lets a partial wedge (one app dead while others record fine)
/// still restart-once-and-alert for the broken app, WITHOUT a different working app resetting
/// its state. `preconditions_met` folds in the caller's gating (a live, unpaused session).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
#[derive(Debug, PartialEq, Eq)]
enum DeadSourceAction {
    /// Not dead long enough, or preconditions unmet — do nothing.
    Wait,
    /// First failure for this app — restart the process for a fresh capture context.
    Restart,
    /// Already restarted for this app and still dead — surface the restart-your-machine alert
    /// (macOS: first restart replayd and the process, at most once an hour; see
    /// [`reset_replayd`]).
    Alert,
    /// Already restarted AND alerted for this app — sit tight (no restart, no re-alert).
    Hold,
    /// The app has no capturable window at all (Windows) — pause recording, never restart:
    /// a fresh process cannot conjure a window, and recording black meanwhile is worse than
    /// pausing (the source stays probed and recording auto-resumes when a window appears).
    PauseOnly,
}

/// How long an app's source must be continuously dead with NO capturable window before we
/// pause recording. Shorter than the escalation threshold: pausing is cheap and reversible
/// (auto-resumes when the window is back), so it need not wait out transient blips as long
/// as a process restart must.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
const DEAD_PAUSE_AFTER: Duration = Duration::from_secs(5);

/// Decision table, in precedence order:
/// 1. preconditions unmet → Wait (a restart would wrongly un-pause; nothing to recover).
/// 2. window-less and dead ≥ [`DEAD_PAUSE_AFTER`] → PauseOnly. A window-less app is not a
///    wedge: the app is running but enumerates zero capturable windows, so restarting cannot
///    conjure one — we pause instead of recording black (field evidence: PDOOM-1274, Siemens
///    NX `ugraf.exe` in-app tool windows, 2026-08 — PR #134's ladder restarted futilely).
/// 3. window-less but not yet 5s → Wait (give a closing/reopening window a beat).
/// 4. dead < `escalate_after` → Wait.
/// 5. restart → alert → hold ladder, per app (see the enum docs).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn dead_source_action(
    dead_for: Duration,
    preconditions_met: bool,
    escalate_after: Duration,
    window_less: bool,
    already_restarted: bool,
    already_alerted: bool,
) -> DeadSourceAction {
    if !preconditions_met {
        return DeadSourceAction::Wait;
    }
    if window_less {
        return if dead_for >= DEAD_PAUSE_AFTER {
            DeadSourceAction::PauseOnly
        } else {
            DeadSourceAction::Wait
        };
    }
    if dead_for < escalate_after {
        return DeadSourceAction::Wait;
    }
    match (already_restarted, already_alerted) {
        (false, _) => DeadSourceAction::Restart,
        (true, false) => DeadSourceAction::Alert,
        (true, true) => DeadSourceAction::Hold,
    }
}

/// Windows: minimum gap between needs-scene window probes for the same app (see the
/// `needs_scene_window_probe` field — the pending-switch path polls at ~100ms, a window
/// enumeration per tick is waste).
#[cfg(target_os = "windows")]
const NEEDS_SCENE_PROBE_MIN_GAP: Duration = Duration::from_secs(1);

/// Pure throttle lookup for the needs-scene window probe: return the memoized verdict when it
/// is for the same app and younger than `min_gap`, `None` when a fresh probe is due (different
/// app, stale, or no memo). Plain data in/out so the throttle contract is unit-tested without
/// any Win32 calls (same pattern as `sources::should_skip_unresolvable`).
#[cfg(target_os = "windows")]
fn cached_window_probe_verdict(
    memo: &Option<(String, Instant, bool)>,
    app: &str,
    now: Instant,
    min_gap: Duration,
) -> Option<bool> {
    match memo {
        Some((memo_app, probed_at, verdict))
            if memo_app == app && now.saturating_duration_since(*probed_at) < min_gap =>
        {
            Some(*verdict)
        }
        _ => None,
    }
}

/// Windows (PDOOM-1977): which window probe decides "window-less" for the dead-source ladder.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LadderWindowProbe {
    /// The app has a capture source: window-less means nothing the refresh path could bind,
    /// strict or permissive (PDOOM-1274).
    Bindable,
    /// The app has no capture scene yet (it started after the agent): only a STRICT window
    /// lets the scene-creating restart work, so the ladder asks exactly what the needs-scene
    /// gate asks (`needs_scene_restart_blocked_window_less`), and the two never disagree about
    /// whether a restart can help.
    Strict,
}

#[cfg(target_os = "windows")]
fn ladder_window_probe(needs_scene: bool) -> LadderWindowProbe {
    if needs_scene {
        LadderWindowProbe::Strict
    } else {
        LadderWindowProbe::Bindable
    }
}

/// Windows (#137): what the dead-source ladder knows about the WINDOW the dead source is bound
/// to. `dead_source_action` only sees the app; these facts separate "this one window never
/// delivers WGC frames" (an owned dialog, while the same app's main window captures fine) from
/// a wedged capture stack, so the ladder stops telling participants to restart their computer
/// over a single dialog.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DeadWindowFacts {
    /// We already restarted for this window identity (persisted, 24h, cleared once it is
    /// ever ready): it was dead before the restart too.
    restarted_before: bool,
    /// An earlier post-restart Alert for this identity was downgraded (persisted, 24h,
    /// cleared once it is ever ready).
    known_uncapturable: bool,
    /// The bound window is owned (a dialog/palette of a main window).
    owned: bool,
    /// Some source has been ready in this process: the capture stack works here.
    ready_this_process: bool,
    /// This window AND a different window identity each stayed bound and dead for the
    /// escalation threshold with no source ready in between: the stack-wide signature.
    other_window_dead: bool,
    /// This window itself has stayed bound and dead for the escalation threshold. False right
    /// after a re-point: the app's dead clock may then belong to the PREVIOUS window.
    window_stayed_dead: bool,
    /// The in-process alert de-dupe for this app (`capture_alerted_apps`).
    already_alerted: bool,
    /// PDOOM-1977: this process already judged the bound window uncapturable (WGC refused to
    /// bind it; keyed on handle + class, so a retitled dialog is still recognised).
    uncapturable_this_process: bool,
    /// PDOOM-1977: a different window of the same app delivered frames in this process.
    other_window_ready: bool,
    /// PDOOM-1977: the bound window itself delivered frames earlier in this process.
    window_ready_before: bool,
}

/// PDOOM-1977: the bound window is one this process cannot capture, so neither a restart nor
/// the restart-your-machine alert can help: it was refused by WGC, or it is an owned dialog that
/// never delivered a frame while another window of the same app captured fine in this very
/// process (the field shape of NX, `#32770` Open and Origin/Abaqus dialogs, whose restarts were
/// followed by the same dialog dead again). Stack-wide evidence (another window also stayed
/// dead) keeps the latter on the ladder, since that is what a wedge looks like, and so does a
/// dialog that captured earlier in this process (demonstrably capturable).
#[cfg(target_os = "windows")]
fn window_uncapturable_here(facts: &DeadWindowFacts) -> bool {
    facts.uncapturable_this_process
        || (facts.owned
            && facts.other_window_ready
            && !facts.window_ready_before
            && !facts.other_window_dead)
}

/// Windows-only refinement of a `dead_source_action` decision, applied when the bound window's
/// identity is known (otherwise the ladder's decision stands unchanged). Pure; it only ever
/// maps to an existing variant. Decision table:
///
/// - Wait / PauseOnly / Hold: unchanged.
/// - Restart for a window never restarted for (and not known uncapturable): unchanged. This
///   is the restart that cures a real WGC/D3D wedge (the 21h idle-resume incident).
/// - Restart for a window we already restarted for, or know to be uncapturable, within 24h
///   (the per-app marker ages out after 1h, or the app's main window recovered in between):
///   treated as already restarted, i.e. Hold if this app already alerted, otherwise the Alert
///   rules below. This stops the hourly re-restart of the same dead window.
/// - Alert:
///   - another window identity also stayed dead with no source ready in between: Alert
///     (stack-wide evidence beats everything);
///   - a source was ready in this process, or the window is known uncapturable, or it is an
///     owned dialog that was already dead before the restart: PauseOnly (the stack is
///     healthy; it is this window);
///   - this window was only just bound (it has not itself stayed dead for the threshold; the
///     app's dead clock belongs to the previous window): Wait, give it its own threshold;
///   - otherwise (no evidence either way, e.g. an unowned main window dead before and after
///     the restart with nothing ready since): Alert, exactly as today.
/// - PDOOM-1977, ahead of both rows above: Restart or Alert on a window this process cannot
///   capture (`window_uncapturable_here`): PauseOnly. The caller first tries to move the
///   capture to a capturable window of the app instead.
#[cfg(target_os = "windows")]
fn refine_dead_action_for_window(
    action: &DeadSourceAction,
    facts: DeadWindowFacts,
) -> DeadSourceAction {
    let alert_rules = || {
        if facts.other_window_dead {
            DeadSourceAction::Alert
        } else if facts.ready_this_process
            || facts.known_uncapturable
            || (facts.restarted_before && facts.owned)
        {
            DeadSourceAction::PauseOnly
        } else if !facts.window_stayed_dead {
            DeadSourceAction::Wait
        } else {
            DeadSourceAction::Alert
        }
    };
    match action {
        DeadSourceAction::Wait => DeadSourceAction::Wait,
        DeadSourceAction::PauseOnly => DeadSourceAction::PauseOnly,
        DeadSourceAction::Hold => DeadSourceAction::Hold,
        DeadSourceAction::Restart | DeadSourceAction::Alert if window_uncapturable_here(&facts) => {
            DeadSourceAction::PauseOnly
        }
        DeadSourceAction::Restart => {
            if !(facts.restarted_before || facts.known_uncapturable) {
                DeadSourceAction::Restart
            } else if facts.already_alerted {
                DeadSourceAction::Hold
            } else {
                alert_rules()
            }
        }
        DeadSourceAction::Alert => alert_rules(),
    }
}

/// Windows (#137): minimum gap between two dead-window diagnostic log lines.
#[cfg(target_os = "windows")]
const DEAD_WINDOW_DIAG_MIN_GAP: Duration = Duration::from_secs(60);

/// Windows (#137): the small in-process evidence the window refinement needs. All of it is
/// about WINDOWS (identities = bound obs_id), never apps.
#[cfg(target_os = "windows")]
#[derive(Default)]
struct DeadWindowEvidence {
    /// The persisted 24h per-window records, loaded on first use.
    records: Option<crate::capture::dead_windows::WindowRecords>,
    /// Some source has been ready since this process started.
    ready_this_process: bool,
    /// The identity bound at the last dead tick and since when it has been continuously
    /// bound and dead (identity changes and readiness reset it).
    bound_track: Option<(String, Instant)>,
    /// Identities that stayed bound and dead for the escalation threshold with no source
    /// ready since. Cleared whenever any source is ready.
    dead_since_ready: std::collections::HashSet<String>,
    /// Identities already described by the diagnostic line this episode.
    diag_logged: std::collections::HashSet<String>,
    last_diag_at: Option<Instant>,
    /// Identities whose downgrade was already logged this episode.
    downgrade_logged: std::collections::HashSet<String>,
}

#[cfg(target_os = "windows")]
impl DeadWindowEvidence {
    fn records(&mut self) -> &mut crate::capture::dead_windows::WindowRecords {
        self.records
            .get_or_insert_with(crate::capture::dead_windows::load)
    }

    fn store_records(&mut self) {
        if let Some(records) = self.records.as_ref() {
            crate::capture::dead_windows::store(records);
        }
    }

    /// A source is ready (bound to `identity`, when known): the stack works in this process,
    /// any dead-window episode is over, and this identity is not uncapturable after all.
    fn on_ready(&mut self, identity: Option<&str>) {
        self.ready_this_process = true;
        self.bound_track = None;
        self.dead_since_ready.clear();
        self.diag_logged.clear();
        self.downgrade_logged.clear();
        if let Some(id) = identity {
            if self.records().tracks(id) && self.records().clear_ready(id) {
                self.store_records();
            }
        }
    }

    /// A dead tick with `identity` bound. Once one identity has stayed bound and dead for
    /// `stay_dead_after` it counts toward the stack-wide signature. Brief follow-focus flips
    /// never qualify: the identity changes, so its continuity restarts.
    fn note_dead_tick(&mut self, identity: &str, now: Instant, stay_dead_after: Duration) {
        let since = match &self.bound_track {
            Some((id, since)) if id == identity => *since,
            _ => {
                self.bound_track = Some((identity.to_string(), now));
                now
            }
        };
        if now.saturating_duration_since(since) >= stay_dead_after {
            self.dead_since_ready.insert(identity.to_string());
        }
    }
}

/// Fraction of the composited output that must read as capture-black before we treat the
/// recording as blind. Deliberately near-total, with the 3% of headroom sized for what a
/// black app-capture frame still shows: the menu-bar strip and the cursor (~1-2% of pixels).
///
/// This is NOT on its own a proof of a wedge. Sparse real content can also sit above 97% —
/// a full-screen dark terminal showing one prompt line has ink in well under 1% of the
/// probe's pixels (pinned by `black_probe`'s `sparse_real_content_also_reads_as_black`). What
/// separates the two is [`blind_gates_met`]'s "this source has produced real content" gate,
/// not this number.
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLACK_PCT_MIN: f32 = 0.97;

/// How long a source that has never shown real content may stay continuously black, with
/// the user actively working, before we act. The happy path needs no timer at all — the
/// first real frame clears the source within a couple of seconds of the app painting; this
/// deadline only bounds the failure case. 10s is safe ONLY because no restart fires on the
/// timer alone anymore: every action is first confirmed by the second-opinion probe
/// (`run_sck_probe`), which stands down when a fresh stream sees the same black the
/// recording sees (a genuinely black screen) — so the timer being early costs a 2.5s probe,
/// not a restart.
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLIND_REBIND_AFTER: Duration = Duration::from_secs(10);

/// How long a key stands down after the second-opinion probe confirmed the screen is
/// GENUINELY black (not a capture failure). Deliberately a stand-down rather than a
/// permanent all-clear: the screen may paint real content minutes later while the
/// recorder's stream stays wedged, and that must still be caught — just not by re-running
/// a 2.5s probe every few seconds against someone working in a black terminal.
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLIND_PROBE_STANDDOWN: Duration = Duration::from_secs(300);

/// How long past the (post-restart) blind clock the "restart your Mac" alert waits. Split
/// from [`BLIND_REBIND_AFTER`] deliberately: the re-bind is a cheap ~2s blip worth firing
/// aggressively, but the alert is a blocking modal a participant has to read. Red-team
/// review showed a first-ever app launch can legitimately stay black well past a minute
/// (Gatekeeper scan of a fresh download, Rosetta translation, a huge Electron workspace
/// cold-starting), so the modal waits three minutes of GATED post-restart blackness —
/// long past any launch, still same-session for a real wedge.
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLIND_ALERT_AFTER: Duration = Duration::from_secs(180);

/// How recent an input event must be for "the user is actively working" to hold. This is the
/// gate that keeps a locked screen, a stepped-away machine or an about-to-idle session from
/// ever escalating: no input, no restart.
#[cfg(all(target_os = "macos", not(no_tray)))]
const INPUT_RECENT: Duration = Duration::from_secs(30);

/// Ceiling on how much time a single probe sample may add to the blind clock. Samples arrive
/// ~2s apart; a bigger gap means we stopped consuming them (gates unmet, or the video thread
/// stalled), and that time must not be charged to "continuously black".
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLIND_SAMPLE_GAP_MAX: Duration = Duration::from_secs(5);

/// Blind-clock key used when there is no single active app target (capture-all / display
/// mode). Namespaced so it can never collide with a real app id.
#[cfg(all(target_os = "macos", not(no_tray)))]
const BLIND_DISPLAY_KEY: &str = "__display__";

/// Per-key blind clock for the black-output ladder. Kept as an accumulated duration rather
/// than a "since" instant because the clock must FREEZE (not reset) while the gates are
/// unmet — a user who steps away mid-incident shouldn't have the evidence thrown out, but
/// their absence shouldn't count as "actively working through black video" either.
#[cfg(all(target_os = "macos", not(no_tray)))]
struct BlindClock {
    /// Time the output has been black with the gates held.
    blind_for: Duration,
    /// Anchor for the next increment, refreshed on every consumed sample — including ones
    /// that don't count — so a frozen stretch is never retroactively charged to the clock.
    last_sample_at: Instant,
}

/// Whether the black-output ladder is allowed to act right now. Pure so the gating is
/// testable: this is the only thing standing between a legitimately-black screen and a
/// process restart, so it must be exactly the conditions under which black video is
/// definitely wrong — a live, unpaused session that is actually logging input, with the user
/// demonstrably at the machine.
///
/// `screen_locked` is read from the login session rather than inferred from input recency:
/// ScreenCaptureKit legitimately hands us black frames while the screen is locked, and a
/// participant fumbling a password for two minutes must not cost them a recording restart.
///
/// `content_seen_since_sources_built` is the signature gate. The bug this ladder exists for
/// is a source that comes up BLACK AT BIRTH and stays that way; a source that has produced
/// real content since it was created is demonstrably wired up, so a later all-black stretch
/// is the user's screen, not a wedge. Without this, any near-empty black-themed full-screen
/// window (a freshly-cleared terminal, a dark scratch buffer) typed into for two minutes
/// would read as >=97% black and earn an unwarranted restart. Cleared whenever the sources
/// are rebuilt, because "it worked" is a property of the source set that produced it.
#[cfg(all(target_os = "macos", not(no_tray)))]
fn blind_gates_met(
    session_active: bool,
    is_paused: bool,
    capture_enabled: bool,
    since_last_input: Duration,
    screen_locked: bool,
    content_seen_since_sources_built: bool,
) -> bool {
    session_active
        && !is_paused
        && capture_enabled
        && since_last_input <= INPUT_RECENT
        && !screen_locked
        && !content_seen_since_sources_built
}

/// Whether this blind episode has already spent its one automatic restart.
///
/// `marker_present` is the exec-surviving on-disk memory — but it AGES OUT after an hour
/// (see [`read_capture_dead_restart_map`]). A wedge that a restart cannot fix stays
/// continuously black past that hour, so on the marker's expiry the ladder would read the
/// key as a brand-new failure and restart again — an hourly restart-plus-"restart your Mac"
/// modal loop through a participant's session. `latched` is the in-process flag that closes
/// that: once an episode has been seen as already-restarted it stays that way until the
/// output actually recovers (or the process exits).
#[cfg(all(target_os = "macos", not(no_tray)))]
fn blind_restart_consumed(marker_present: bool, latched: bool) -> bool {
    marker_present || latched
}

/// What a fresh, short-lived ScreenCaptureKit stream saw for the same target the recording
/// is keyed to (see `src/capture/sck_probe.m`). This is the second opinion that separates
/// "the recorder's stream is wedged" from "the screen genuinely shows black".
#[cfg(all(target_os = "macos", not(no_tray)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SckProbeVerdict {
    /// Probe failed / timed out / target not visible to SCK — treat as if the probe does
    /// not exist (fail open, proceed on the timer alone).
    Unavailable,
    /// A fresh stream delivered nothing at all — the OS-level wedge signature.
    NoFrames,
    /// A fresh stream delivered frames that are just as black as the recording: the screen
    /// genuinely shows black. Restarting would fix nothing.
    Black,
    /// A fresh stream sees real content while the recording is black: the recorder's own
    /// stream is wedged, and a restart is the proven fix.
    Content,
}

#[cfg(all(target_os = "macos", not(no_tray)))]
fn sck_probe_verdict(raw: std::os::raw::c_int) -> SckProbeVerdict {
    match raw {
        1 => SckProbeVerdict::NoFrames,
        2 => SckProbeVerdict::Black,
        3 => SckProbeVerdict::Content,
        _ => SckProbeVerdict::Unavailable,
    }
}

/// Run the second-opinion probe for `key` (an app bundle id, or the whole display for
/// `__display__`) on `display_uuid` — the display the recording is currently pointed at (the
/// per-app and full-display follow-focus paths move it between monitors; `None` = main display,
/// which is also where a recording sits when the multi-monitor path is off). Probing the same
/// display the recording captures is what makes the verdict comparable: a fresh stream of a
/// DIFFERENT monitor seeing content says nothing about a black recording of this one. Blocks the
/// engine thread for up to ~2.5s — only called at escalation decisions, which are rare by
/// construction.
#[cfg(all(target_os = "macos", not(no_tray)))]
fn run_sck_probe(key: &str, display_uuid: Option<&str>) -> SckProbeVerdict {
    extern "C" {
        fn sck_probe_capture(
            bundle_id: *const std::os::raw::c_char,
            display_uuid: *const std::os::raw::c_char,
            budget_secs: f64,
        ) -> std::os::raw::c_int;
    }
    let c_key = match std::ffi::CString::new(key) {
        Ok(c) => c,
        Err(_) => return SckProbeVerdict::Unavailable,
    };
    let c_display = match display_uuid.map(std::ffi::CString::new) {
        Some(Ok(c)) => Some(c),
        Some(Err(_)) => return SckProbeVerdict::Unavailable,
        None => None,
    };
    let display_ptr = c_display.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    let raw = unsafe { sck_probe_capture(c_key.as_ptr(), display_ptr, 2.5) };
    sck_probe_verdict(raw)
}

/// Segment-metadata dimensions, `(display_width/height, output_width/height)`. `source` is the
/// captured display's raw size, `canvas` the OBS base canvas. With a normalized multi-monitor
/// envelope the frame IS the canvas and the output equals it: an envelope is already in
/// 1080-short-edge space, and re-capping a portrait-tall 1920x1920 envelope to 1080x1080 would
/// describe a video that does not exist (OBS encodes canvas == output on every such path, see
/// `CaptureContext::canvas_and_output_dimensions`). Without an envelope the raw display is
/// reported and its output is 1080-capped, matching `calculate_output_dimensions`. An unreadable
/// canvas (0x0) falls back to the raw display size.
fn metadata_dimensions(
    source: (u32, u32),
    canvas: (u32, u32),
    normalized_envelope: bool,
) -> ((u32, u32), (u32, u32)) {
    let frame = if normalized_envelope && canvas.0 > 0 && canvas.1 > 0 {
        canvas
    } else {
        source
    };
    let output = if normalized_envelope {
        frame
    } else {
        crate::capture::calculate_output_dimensions(frame.0, frame.1, 1080)
    };
    (frame, output)
}

#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn restart_history_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("restart_history"))
}

/// Per-app marker recording which apps we've restarted for to recover a dead capture source.
/// Survives the exec() so the fresh process can tell "already restarted for THIS app, still
/// dead" (→ OS-level wedge, alert) from a first failure (→ try one restart). Keyed per app so
/// a *different* app recovering never clears a still-broken app's "already tried" memory —
/// the fix for the partial-wedge restart loop. Stored as `app<TAB>unix_secs` lines.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn capture_dead_restart_marker_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("capture_dead_restart"))
}

#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the marker as `{app -> unix_secs}`, dropping unparseable and stale (>1h) entries so a
/// long-past wedge never suppresses a genuinely new one for the same app.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn read_capture_dead_restart_map() -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    let Some(path) = capture_dead_restart_marker_path() else {
        return map;
    };
    let now = unix_now_secs();
    if let Ok(contents) = std::fs::read_to_string(&path) {
        for line in contents.lines() {
            let mut parts = line.splitn(2, '\t');
            if let (Some(app), Some(ts)) = (parts.next(), parts.next()) {
                if let Ok(ts) = ts.trim().parse::<u64>() {
                    if now.saturating_sub(ts) <= 3600 {
                        map.insert(app.to_string(), ts);
                    }
                }
            }
        }
    }
    map
}

#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn write_capture_dead_restart_map(map: &std::collections::HashMap<String, u64>) {
    let Some(path) = capture_dead_restart_marker_path() else {
        return;
    };
    if map.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body: String = map.iter().map(|(app, ts)| format!("{app}\t{ts}\n")).collect();
    let _ = std::fs::write(&path, body);
}

/// How long ago we restarted for `app`, or `None` if we haven't (recently).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn capture_dead_restart_age(app: &str) -> Option<Duration> {
    let ts = *read_capture_dead_restart_map().get(app)?;
    Some(Duration::from_secs(unix_now_secs().saturating_sub(ts)))
}

/// Record that we just restarted for `app` (called just before the restart; survives exec).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn note_capture_dead_restart(app: &str) {
    let mut map = read_capture_dead_restart_map();
    map.insert(app.to_string(), unix_now_secs());
    write_capture_dead_restart_map(&map);
}

/// Forget the restart marker for `app` (called once ITS source is healthy again — never
/// because some other app recovered).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn clear_capture_dead_restart(app: &str) {
    let mut map = read_capture_dead_restart_map();
    if map.remove(app).is_some() {
        write_capture_dead_restart_map(&map);
    }
}

/// Windows (PDOOM-1977): drop restart-history timestamps that lie in the future. A restart
/// stamped while the system clock ran ahead (a recorder booted two days fast, logged a
/// `Detected 172384s wall-clock gap`, then the clock was corrected) otherwise reads as "0s since
/// the last one" on every check, and the backoff defers every restart until the clock catches
/// up: one recorder lost 78 minutes that way. A future stamp says nothing trustworthy about
/// when we last restarted, so it is ignored, and the next allowed restart rewrites the file
/// without it. Gated to Windows so macOS, whose tray watchdog shares this backoff, stays
/// bit-identical.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
const DROP_FUTURE_RESTART_TIMESTAMPS: bool = cfg!(target_os = "windows");

/// The restart-history timestamps (one per line in `body`) inside the backoff window ending at
/// `now`: unparseable lines and stamps older than [`RESTART_HISTORY_WINDOW`] are dropped, and
/// so are stamps later than `now` when `drop_future` (see [`DROP_FUTURE_RESTART_TIMESTAMPS`]).
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn recent_restart_timestamps(body: &str, now: u64, drop_future: bool) -> Vec<u64> {
    let cutoff = now.saturating_sub(RESTART_HISTORY_WINDOW.as_secs());
    body.lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .filter(|&ts| ts >= cutoff)
        .filter(|&ts| !drop_future || ts <= now)
        .collect()
}

/// Whether a restart is allowed under the exponential backoff, recording `now`
/// when it is. Reads the restart-history marker file, drops timestamps older
/// than the window, and requires the gap since the most recent restart to be at
/// least `RESTART_BACKOFF_BASE * 2^(n-1)` (capped at [`RESTART_BACKOFF_MAX`])
/// where `n` is the number of restarts in the window. The first restart in a
/// quiet window fires immediately. Never refuses forever — a denied restart is
/// merely deferred until the gap elapses (the watchdog keeps polling and the
/// detach threshold stays crossed, so it retries). Persists across exec()s.
///
/// Fails OPEN: on any file-I/O or path error the restart is allowed (a missing
/// tray icon from an occasional extra restart is fine; being unable to restart
/// at all is worse). Never panics.
///
/// Also refuses while a sign-in is running, because a restart would kill the listener waiting for
/// Google's redirect (PDOOM-2050). A sign-in ends by itself after a few minutes, so this is only
/// for callers that ask again; the others use [`restart_allowed_even_during_sign_in`]. Not logged:
/// some callers ask every second.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn restart_allowed_with_backoff() -> bool {
    !crate::auth::sign_in_in_progress() && restart_allowed_even_during_sign_in()
}

/// [`restart_allowed_with_backoff`] for callers that ask only once: without the restart,
/// recording could stay broken, which is worse than a sign-in the user has to repeat.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn restart_allowed_even_during_sign_in() -> bool {
    let Some(path) = restart_history_path() else {
        return true; // fail open
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Read existing timestamps (one per line), dropping anything unparseable or
    // older than the window. A missing file simply yields an empty history.
    let mut recent: Vec<u64> = std::fs::read_to_string(&path)
        .ok()
        .map(|s| recent_restart_timestamps(&s, now, DROP_FUTURE_RESTART_TIMESTAMPS))
        .unwrap_or_default();

    if let Some(&last) = recent.iter().max() {
        let n = recent.len() as u32;
        let required_gap = RESTART_BACKOFF_BASE
            .saturating_mul(1u64 << (n - 1).min(63))
            .min(RESTART_BACKOFF_MAX);
        let elapsed = now.saturating_sub(last);
        if elapsed < required_gap {
            warn!(
                "restart backoff: {} restart(s) in the last hour, {}s since the last one \
                 (< required {}s); deferring restart (will retry once the gap elapses)",
                n, elapsed, required_gap
            );
            return false;
        }
    }

    recent.push(now);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = recent
        .iter()
        .map(|ts| ts.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if let Err(e) = std::fs::write(&path, serialized) {
        // Fail open: we couldn't persist the new timestamp, but still allow the
        // restart (the backoff just won't count this one).
        warn!("Failed to persist restart history: {}", e);
    }
    true
}

#[cfg(all(target_os = "macos", not(no_tray)))]
fn restart_macos_process() -> ! {
    unsafe {
        crate::ui::tray_ffi::tray_prepare_for_restart();
    }
    crate::ui::dialogs::dismiss_all();
    std::thread::sleep(Duration::from_millis(250));

    let uid = unsafe { libc::getuid() };
    let service = format!("gui/{}/dev.crowd-cast.agent", uid);
    match std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &service])
        .status()
    {
        Ok(status) if status.success() => {
            info!("Requested LaunchAgent restart via launchctl kickstart");
            std::process::exit(0);
        }
        Ok(status) => {
            warn!(
                "launchctl kickstart failed with status {}; falling back to spawning a fresh process",
                status
            );
        }
        Err(e) => {
            warn!(
                "Failed to run launchctl kickstart: {}; falling back to spawning a fresh process",
                e
            );
        }
    }

    let exe = std::env::current_exe().expect("Failed to get current executable path");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(_) => {
            info!("Spawned fresh process for restart");
            std::process::exit(0);
        }
        Err(e) => {
            error!("Failed to spawn fresh process for restart: {}", e);
            std::process::exit(1);
        }
    }
}

/// Whether a capture failure that an automatic restart did not fix first restarts macOS's
/// screen capture service (replayd), once, before the participant is told to restart their Mac.
/// macOS only: replayd is macOS's.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
const REPLAYD_RESET_ENABLED: bool = cfg!(all(target_os = "macos", not(no_tray)));

/// Persisted marker (in the capture-dead map, 1h expiry): replayd was restarted within the hour.
/// One marker for every caller, never cleared on recovery, so replayd is restarted at most once
/// an hour whatever asks for it.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
const REPLAYD_RESET_MARKER: &str = "service:replayd-reset";

/// Whether to restart replayd before telling the participant to restart their Mac: enabled, the
/// app holds Screen Recording permission (without it, capture fails for that reason and
/// restarting replayd would only interrupt other apps' capture), and not done within the hour.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn replayd_reset_due() -> bool {
    REPLAYD_RESET_ENABLED
        && crate::installer::wizard_ffi::check_screen_recording()
        && capture_dead_restart_age(REPLAYD_RESET_MARKER).is_none()
}

/// Restart replayd by killing it; launchd starts it again the next time any app asks for screen
/// capture. The same as `pkill -9 -x replayd` in Terminal: replayd runs as the logged-in user, so
/// no admin rights are needed, and `-U` limits it to this user's. It also ends any other app's
/// screen capture in progress (a screen share, a QuickTime recording), which is why it only runs
/// after a restart did not help, and at most once an hour. Call it right before
/// [`restart_process`], so the fresh process sets up capture against a fresh replayd.
#[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
fn reset_replayd() {
    // Marked before the kill, so a kill that fails still counts against the hourly limit.
    note_capture_dead_restart(REPLAYD_RESET_MARKER);
    #[cfg(target_os = "macos")]
    {
        let uid = unsafe { libc::getuid() }.to_string();
        match std::process::Command::new("/usr/bin/pkill")
            .args(["-9", "-x", "-U", &uid, "replayd"])
            .status()
        {
            Ok(status) if status.success() => {
                warn!("Killed replayd (macOS screen capture service); it restarts on demand");
            }
            // pkill exits 1 when nothing matched.
            Ok(status) if status.code() == Some(1) => {
                info!("replayd was not running; nothing to kill");
            }
            Ok(status) => {
                warn!("pkill replayd failed with status {}", status);
            }
            Err(e) => {
                warn!("Could not run pkill to restart replayd: {}", e);
            }
        }
    }
}

/// Run a blocking OBS call with a watchdog timeout.
///
/// Spawns a background thread that waits `timeout` seconds. If the call
/// completes before the timer, the watchdog is cancelled. If not, the
/// process is restarted to recover from a stuck OBS runtime thread.
///
/// This is a safety net — normal OBS calls take <500ms. A 5-second
/// timeout gives 10x margin while catching genuine hangs.
fn obs_call_with_watchdog<F, T>(f: F, description: &str) -> T
where
    F: FnOnce() -> T,
{
    obs_call_with_watchdog_timeout(f, description, OBS_CALL_TIMEOUT, None)
}

/// Default watchdog timeout for blocking OBS calls (every call and every platform, except the
/// Windows output-stop sites, see [`obs_stop_watchdog`]).
const OBS_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Shortest time armed for a segment that is already full when recording resumes, so the output
/// encodes some frames between the resume and the rotation's stop.
const MIN_SEGMENT_TIME_LEFT: Duration = Duration::from_secs(1);

/// Recording time a segment has left before it is rotated. `recorded` is what it already holds
/// without pauses; `None` (OBS gave no frame time) falls back to the full duration.
fn segment_time_left(duration: Duration, recorded: Option<Duration>) -> Duration {
    duration
        .saturating_sub(recorded.unwrap_or(Duration::ZERO))
        .max(MIN_SEGMENT_TIME_LEFT)
}

/// Watchdog `(timeout, warn_after)` for the output-stop call sites (segment rotation and
/// `stop_recording`). Windows: 15s with a warning at 5s. A Windows stop finishes only once the
/// encoder has drained every frame queued before it, and a healthy stop's tail is close to the
/// old 5s limit (fleet: p99 2.8s, max 5.28s), so 5s restarted the process on stops that were
/// still making progress (#146). Every other platform keeps exactly the 5s default.
fn obs_stop_watchdog() -> (Duration, Option<Duration>) {
    #[cfg(target_os = "windows")]
    {
        (Duration::from_secs(15), Some(OBS_CALL_TIMEOUT))
    }
    #[cfg(not(target_os = "windows"))]
    {
        (OBS_CALL_TIMEOUT, None)
    }
}

/// The watchdog thread's two sleeps: `(Some(warn_after), timeout - warn_after)` when a warning
/// is requested strictly before `timeout`, else `(None, timeout)` (the plain watchdog).
fn watchdog_sleeps(timeout: Duration, warn_after: Option<Duration>) -> (Option<Duration>, Duration) {
    match warn_after {
        Some(w) if w < timeout => (Some(w), timeout - w),
        _ => (None, timeout),
    }
}

/// Windows: set once the engine starts its shutdown (`EngineCommand::Shutdown`), so the stop
/// watchdog exits instead of relaunching the agent. See [`obs_call_with_watchdog_timeout`].
#[cfg(target_os = "windows")]
static SHUTDOWN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// [`obs_call_with_watchdog`] with an explicit `timeout`, and an optional `warn_after` at which a
/// still-running call logs a warning (no restart). `warn_after: None` (or one that is not below
/// `timeout`) behaves exactly like the plain watchdog: one sleep of `timeout`, then restart.
fn obs_call_with_watchdog_timeout<F, T>(
    f: F,
    description: &str,
    timeout: Duration,
    warn_after: Option<Duration>,
) -> T
where
    F: FnOnce() -> T,
{
    let completed = Arc::new(AtomicBool::new(false));
    let completed_clone = completed.clone();
    let desc = description.to_string();

    let (warn_sleep, restart_sleep) = watchdog_sleeps(timeout, warn_after);

    std::thread::spawn(move || {
        if let Some(warn_sleep) = warn_sleep {
            std::thread::sleep(warn_sleep);
            if completed_clone.load(AtomicOrdering::SeqCst) {
                return;
            }
            warn!(
                "OBS call '{}' still running after {:?} (output still flushing); \
                 restarting only if it exceeds {:?}",
                desc, warn_sleep, timeout
            );
        }
        std::thread::sleep(restart_sleep);
        if !completed_clone.load(AtomicOrdering::SeqCst) {
            // Windows: a stop that hangs while the agent is shutting down (Quit, an update, an
            // installer closing us) must end the process, not relaunch it. A relaunched agent
            // undoes the Quit and holds the files an update installer is about to replace
            // (PDOOM-1973). The segment was registered for upload before the stop, so the next
            // launch recovers it.
            #[cfg(target_os = "windows")]
            if SHUTDOWN_IN_PROGRESS.load(AtomicOrdering::SeqCst) {
                error!(
                    "OBS call '{}' hung for {:?} during shutdown — exiting without a restart",
                    desc, timeout
                );
                crate::crash::clear_run_marker();
                std::process::exit(0);
            }
            error!(
                "OBS call '{}' hung for {:?} — restarting process",
                desc, timeout
            );
            restart_process();
        }
    });

    let result = f();
    completed.store(true, AtomicOrdering::SeqCst);
    result
}

/// Whether startup capture setup runs under [`StartupCaptureWatchdog`]. macOS only: the stall it
/// guards against is ScreenCaptureKit's, and Linux setup can legitimately wait on the user in a
/// portal picker dialog.
pub const STARTUP_CAPTURE_WATCHDOG_ENABLED: bool = cfg!(all(target_os = "macos", not(no_tray)));

/// How long startup capture setup may go without a capture source creation returning, counted
/// only while the display is awake, before the process restarts (PDOOM-1782). Fleet, November,
/// starts not following a display change: 6 of 18,918 setup steps took 60s or longer, 4 of them
/// on one Mac that finished each in 72-109s on its own; 2 took 120s or longer.
const STARTUP_SETUP_STALL_LIMIT: Duration = Duration::from_secs(120);

/// A watchdog tick that took longer than this in wall-clock time spanned a system sleep.
const STARTUP_TICK_SPANNED_SLEEP: Duration = Duration::from_secs(5);

/// Persisted marker (in the per-app capture-dead map, 1h expiry): the previous process restarted
/// because its startup capture setup stalled. Cleared once a setup completes.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
const STARTUP_SETUP_STALLED_MARKER: &str = "startup:capture-setup-stalled";

/// Persisted marker: the participant was already notified about stalled startups within the hour.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
const STARTUP_SETUP_ALERTED_MARKER: &str = "alerted:startup:capture-setup-stalled";

/// Watches one startup capture-setup attempt (libobs init + capture source creation) and restarts
/// the process if it stalls (PDOOM-1782).
///
/// The libobs macOS capture plugin waits for ScreenCaptureKit's shareable-content answer with no
/// timeout. A request issued while the Mac is going to sleep (a display-change restart as the lid
/// closes) or while replayd is stuck can go unanswered forever, and the agent then sits there
/// with no tray icon (created after setup) and no relaunch (launchd only relaunches on exit) until
/// the next login. The wait cannot be interrupted, so the watchdog acts from its own thread.
///
/// A stall is [`STARTUP_SETUP_STALL_LIMIT`] with no source creation returning, counted in
/// one-second ticks and only while a display is awake: time asleep (dark wakes included) is not
/// evidence of a hang, and a setup that resumes on wake is left alone. Two independent sleep
/// signals reset the count: a display reported asleep or absent, and a tick that spanned a system
/// sleep (much more wall-clock time than its length). On a stall: restart (under
/// the shared restart backoff). If the previous process also restarted for a stalled startup
/// within the hour, restart replayd along with it (see [`reset_replayd`]); if replayd was already
/// restarted within the hour, notify instead (once an hour) that capture cannot start.
///
/// Arm once per attempt and drop it when the attempt returns, so retry sleeps between attempts
/// never count as a stall. Inert unless [`STARTUP_CAPTURE_WATCHDOG_ENABLED`].
pub struct StartupCaptureWatchdog {
    done: Arc<AtomicBool>,
}

impl StartupCaptureWatchdog {
    pub fn arm() -> Self {
        let done = Arc::new(AtomicBool::new(false));
        if STARTUP_CAPTURE_WATCHDOG_ENABLED {
            let thread_done = done.clone();
            if let Err(e) = std::thread::Builder::new()
                .name("startup-capture-watchdog".into())
                .spawn(move || watch_startup_capture(thread_done))
            {
                warn!("Could not start the startup capture watchdog: {}", e);
            }
        }
        Self { done }
    }
}

impl Drop for StartupCaptureWatchdog {
    fn drop(&mut self) {
        self.done.store(true, AtomicOrdering::SeqCst);
    }
}

/// Call once startup capture setup has completed: the next stalled startup counts as a first one
/// again (restart only, no notification).
pub fn startup_capture_setup_completed() {
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    if STARTUP_CAPTURE_WATCHDOG_ENABLED {
        clear_capture_dead_restart(STARTUP_SETUP_STALLED_MARKER);
        clear_capture_dead_restart(STARTUP_SETUP_ALERTED_MARKER);
    }
}

/// One watchdog tick: the stall clock after a tick of length `tick` that took `wall_elapsed` of
/// wall-clock time. Any progress, a display that is asleep (or absent), or a tick that spanned a
/// system sleep resets it to zero.
fn startup_stall_after_tick(
    stalled_for: Duration,
    progressed: bool,
    display_awake: bool,
    tick: Duration,
    wall_elapsed: Duration,
) -> Duration {
    if progressed || !display_awake || wall_elapsed > STARTUP_TICK_SPANNED_SLEEP {
        Duration::ZERO
    } else {
        stalled_for + tick
    }
}

/// What a stalled startup does besides restarting the process, which it always does.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
#[derive(Debug, PartialEq, Eq)]
enum StartupStallStep {
    /// Nothing else. The first stalled startup: most are a request lost to a Mac going to sleep,
    /// which a plain restart fixes, so replayd is left alone. Also a repeated stall once the
    /// participant was already notified within the hour.
    Restart,
    /// The previous start stalled too, so a plain restart did not fix it: restart replayd first.
    ResetReplaydThenRestart,
    /// The previous start stalled too and replayd cannot be restarted again (already restarted
    /// within the hour, or no Screen Recording permission): tell the participant to restart their
    /// Mac.
    NotifyThenRestart,
}

/// The step for a stalled startup, given whether the previous process also restarted for a
/// stalled startup within the hour, whether [`replayd_reset_due`], and whether the participant
/// was already notified within the hour.
#[cfg_attr(
    not(any(all(target_os = "macos", not(no_tray)), target_os = "windows")),
    allow(dead_code)
)]
fn startup_stall_step(
    previous_start_stalled: bool,
    replayd_reset_due: bool,
    already_notified: bool,
) -> StartupStallStep {
    if !previous_start_stalled {
        StartupStallStep::Restart
    } else if replayd_reset_due {
        StartupStallStep::ResetReplaydThenRestart
    } else if already_notified {
        StartupStallStep::Restart
    } else {
        StartupStallStep::NotifyThenRestart
    }
}

/// Whether a display is awake right now. Asleep or absent (lid closed, dark wake) means a stall
/// clock must not run.
fn any_display_awake() -> bool {
    #[cfg(target_os = "macos")]
    {
        use core_graphics::display::CGDisplay;
        !CGDisplay::active_displays().unwrap_or_default().is_empty()
            && !CGDisplay::main().is_asleep()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

fn watch_startup_capture(done: Arc<AtomicBool>) {
    const TICK: Duration = Duration::from_secs(1);
    let mut last_progress = crate::capture::capture_source_creations_returned();
    let mut stalled_for = Duration::ZERO;
    loop {
        // Wall clock on purpose: it keeps running while the system sleeps.
        let tick_started = std::time::SystemTime::now();
        std::thread::sleep(TICK);
        if done.load(AtomicOrdering::SeqCst) {
            return;
        }
        let wall_elapsed = tick_started.elapsed().unwrap_or(Duration::ZERO);
        let progress = crate::capture::capture_source_creations_returned();
        stalled_for = startup_stall_after_tick(
            stalled_for,
            progress != last_progress,
            any_display_awake(),
            TICK,
            wall_elapsed,
        );
        last_progress = progress;
        if stalled_for >= STARTUP_SETUP_STALL_LIMIT {
            break;
        }
    }
    error!(
        "Startup capture setup made no progress for {}s with the display awake (screen capture \
         is not answering) — restarting process",
        STARTUP_SETUP_STALL_LIMIT.as_secs()
    );
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    {
        let step = startup_stall_step(
            capture_dead_restart_age(STARTUP_SETUP_STALLED_MARKER).is_some(),
            replayd_reset_due(),
            capture_dead_restart_age(STARTUP_SETUP_ALERTED_MARKER).is_some(),
        );
        match step {
            StartupStallStep::Restart => {}
            StartupStallStep::ResetReplaydThenRestart => {
                error!(
                    "Startup capture setup also stalled in the previous process; restarting \
                     replayd (macOS screen capture service) along with this process"
                );
            }
            StartupStallStep::NotifyThenRestart => {
                error!(
                    "Startup capture setup also stalled in the previous process, and replayd \
                     cannot be restarted again (already restarted within the hour, or no Screen \
                     Recording permission); notifying"
                );
                note_capture_dead_restart(STARTUP_SETUP_ALERTED_MARKER);
                crate::ui::show_capture_stuck_notification();
            }
        }
        note_capture_dead_restart(STARTUP_SETUP_STALLED_MARKER);
        // The backoff only ever defers a restart. While deferred, keep waiting in this process
        // (exiting instead would make launchd relaunch it within seconds, a loop), and stand down
        // if the setup finishes after all. 15s between checks: each deferred check logs a line.
        // replayd is killed only together with an actual restart, never while deferred.
        loop {
            if done.load(AtomicOrdering::SeqCst) {
                info!("Startup capture setup finished after all; not restarting");
                return;
            }
            if restart_allowed_with_backoff() {
                if step == StartupStallStep::ResetReplaydThenRestart {
                    reset_replayd();
                }
                restart_process();
            }
            std::thread::sleep(Duration::from_secs(15));
        }
    }
}

/// Persisted recording state — survives restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PersistedRecordingState {
    Recording,
    Stopped,
    /// Stopped by signing out. Unlike `Stopped`, the next sign-in resumes recording.
    SignedOut,
}

fn recording_state_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("recording_state"))
}

/// Whether this is a Wayland session (vs X11). Used to runtime-gate Wayland-portal-specific
/// logic on Linux, since one binary serves both session types.
#[cfg(target_os = "linux")]
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

fn read_recording_state() -> Option<PersistedRecordingState> {
    let path = recording_state_path()?;
    let content = std::fs::read_to_string(&path).ok()?;
    match content.trim() {
        "recording" | "paused" => Some(PersistedRecordingState::Recording),
        "stopped" => Some(PersistedRecordingState::Stopped),
        "signed_out" => Some(PersistedRecordingState::SignedOut),
        _ => None,
    }
}

/// When the user signed out, if recording is still stopped because of that.
pub fn signed_out_at() -> Option<std::time::SystemTime> {
    if read_recording_state() != Some(PersistedRecordingState::SignedOut) {
        return None;
    }
    std::fs::metadata(recording_state_path()?)
        .ok()?
        .modified()
        .ok()
}

/// Whether a sign-in starts recording. `waited`: it was held back for a first sign-in.
/// `stopped_by_sign_out`: stopped by a sign-out in this process, which counts even if that could
/// not be saved. Never against the user's own Stop.
fn sign_in_starts_recording(
    saved: PersistedRecordingState,
    waited: bool,
    stopped_by_sign_out: bool,
) -> bool {
    match saved {
        PersistedRecordingState::SignedOut => true,
        PersistedRecordingState::Recording => waited || stopped_by_sign_out,
        PersistedRecordingState::Stopped => stopped_by_sign_out,
    }
}

/// A sign-out that could not be saved. Until it is, a restart would find the old state and record
/// someone who signed out, so [`save_pending_sign_out`] keeps trying.
static SIGN_OUT_UNSAVED: AtomicBool = AtomicBool::new(false);

fn write_recording_state(state: PersistedRecordingState) {
    let Some(path) = recording_state_path() else {
        return;
    };
    let result = write_recording_state_to(&path, state);
    // Any later state replaces a sign-out that is still waiting.
    let unsaved_sign_out = result.is_err() && state == PersistedRecordingState::SignedOut;
    SIGN_OUT_UNSAVED.store(unsaved_sign_out, AtomicOrdering::SeqCst);
    if let Err(e) = result {
        warn!("Failed to persist recording state {:?}: {}", state, e);
    }
}

fn write_recording_state_to(path: &Path, state: PersistedRecordingState) -> std::io::Result<()> {
    let s = match state {
        PersistedRecordingState::Recording => "recording",
        PersistedRecordingState::Stopped => "stopped",
        PersistedRecordingState::SignedOut => "signed_out",
    };
    // On Windows a virus scanner or backup can hold the file for a moment.
    let mut tries_left = 4;
    loop {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(path, s) {
            Err(_) if tries_left > 0 => {
                tries_left -= 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

/// Try again to save a sign-out. Does nothing if none is waiting.
fn save_pending_sign_out() {
    if SIGN_OUT_UNSAVED.load(AtomicOrdering::SeqCst) {
        write_recording_state(PersistedRecordingState::SignedOut);
    }
}

fn uploads_paused_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("uploads_paused"))
}

fn read_uploads_paused() -> bool {
    uploads_paused_path()
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

fn write_uploads_paused(paused: bool) {
    let Some(path) = uploads_paused_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, if paused { "true" } else { "false" });
}

// --- Pending uploads manifest (persists upload queue across restarts) ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingUploadEntry {
    chunk_id: String,
    session_id: String,
    video_path: Option<PathBuf>,
    input_path: PathBuf,
    buffered_at_epoch_s: u64,
    /// Version that recorded the segment. Entries written before 1.0.10 have none.
    #[serde(default = "last_version_without_note")]
    recorder_version: String,
}

const RECORDER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Recorders up to this version stored no version with their waiting segments.
fn last_version_without_note() -> String {
    "1.0.9".to_string()
}

/// Since when the installed version runs here and which one ran before it. Tells which version
/// recorded a finished segment that has no manifest entry: its events file is written when the
/// segment ends, so a file older than `since_epoch_s` is from the previous version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VersionNote {
    version: String,
    since_epoch_s: u64,
    previous_version: String,
}

impl VersionNote {
    /// The note for `version` running at `now_epoch_s`, given the note found on disk.
    fn update(found: Option<Self>, version: &str, now_epoch_s: u64) -> Self {
        match found {
            Some(note) if note.version == version => note,
            other => Self {
                version: version.to_string(),
                since_epoch_s: now_epoch_s,
                previous_version: other
                    .map(|note| note.version)
                    .unwrap_or_else(last_version_without_note),
            },
        }
    }

    fn version_at(&self, epoch_s: u64) -> &str {
        if epoch_s < self.since_epoch_s {
            &self.previous_version
        } else {
            &self.version
        }
    }

    /// Read the note, and write it anew on the first start of a version.
    fn load() -> Self {
        let path = directories::ProjectDirs::from("dev", "crowd-cast", "agent")
            .map(|p| p.data_dir().join("recorder_version.json"));
        let found: Option<Self> = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok());
        let now_epoch_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let note = Self::update(found.clone(), RECORDER_VERSION, now_epoch_s);
        if found.as_ref() != Some(&note) {
            if let (Some(path), Ok(json)) = (path, serde_json::to_string(&note)) {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(e) = std::fs::write(&path, json) {
                    warn!("Failed to write the recorder version note: {}", e);
                }
            }
        }
        note
    }
}

fn pending_uploads_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("pending_uploads.json"))
}

fn read_pending_uploads() -> Vec<PendingUploadEntry> {
    pending_uploads_path()
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_pending_uploads(entries: &[PendingUploadEntry]) {
    let Some(path) = pending_uploads_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string(entries) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                warn!("Failed to write pending uploads manifest: {}", e);
            }
        }
        Err(e) => warn!("Failed to serialize pending uploads: {}", e),
    }
}

fn append_pending_upload(entry: PendingUploadEntry) {
    let mut entries = read_pending_uploads();
    entries.push(entry);
    write_pending_uploads(&entries);
}

fn remove_pending_upload(chunk_id: &str) {
    let mut entries = read_pending_uploads();
    let before = entries.len();
    entries.retain(|e| e.chunk_id != chunk_id);
    if entries.len() != before {
        write_pending_uploads(&entries);
    }
}

fn remove_pending_uploads(chunk_ids: &[String]) {
    if chunk_ids.is_empty() {
        return;
    }

    let mut entries = read_pending_uploads();
    if retain_unpurged_pending_uploads(&mut entries, chunk_ids) {
        write_pending_uploads(&entries);
    }
}

fn retain_unpurged_pending_uploads(
    entries: &mut Vec<PendingUploadEntry>,
    chunk_ids: &[String],
) -> bool {
    let before = entries.len();
    entries.retain(|e| !chunk_ids.contains(&e.chunk_id));
    entries.len() != before
}

/// Move everything in the legacy Temp recordings folder into `new_dir` and repoint the upload
/// manifest at the moved files (PDOOM-1473). Both folders live under the user profile on the
/// same drive, so each move is a rename, not a copy. A file that cannot be moved stays where it
/// is and keeps its manifest path, so nothing is lost; the next launch tries again.
#[cfg(target_os = "windows")]
pub(crate) fn migrate_legacy_recordings_dir(legacy_dir: &Path, new_dir: &Path) {
    if legacy_dir == new_dir || !legacy_dir.is_dir() {
        return;
    }
    if let Err(e) = std::fs::create_dir_all(new_dir) {
        warn!("Cannot create recordings dir {:?}: {}; leaving recordings in {:?}", new_dir, e, legacy_dir);
        return;
    }
    let Ok(entries) = std::fs::read_dir(legacy_dir) else {
        return;
    };
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut failed = 0usize;
    for entry in entries.flatten() {
        let from = entry.path();
        if !from.is_file() {
            continue;
        }
        let to = new_dir.join(entry.file_name());
        if to.exists() {
            continue;
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => moved.push((from, to)),
            Err(e) => {
                failed += 1;
                warn!("Could not move {:?} to {:?}: {}", from, to, e);
            }
        }
    }
    if moved.is_empty() && failed == 0 {
        let _ = std::fs::remove_dir(legacy_dir);
        return;
    }
    let mut pending = read_pending_uploads();
    let mut repointed = 0usize;
    let remap = |p: &mut PathBuf, moved: &[(PathBuf, PathBuf)]| -> bool {
        if let Some((_, to)) = moved.iter().find(|(from, _)| from == p) {
            *p = to.clone();
            true
        } else {
            false
        }
    };
    for e in pending.iter_mut() {
        let mut hit = remap(&mut e.input_path, &moved);
        if let Some(v) = e.video_path.as_mut() {
            hit |= remap(v, &moved);
        }
        if hit {
            repointed += 1;
        }
    }
    if repointed > 0 {
        write_pending_uploads(&pending);
    }
    info!(
        "Moved {} recording file(s) from {:?} to {:?} ({} queued upload(s) repointed, {} file(s) left behind)",
        moved.len(),
        legacy_dir,
        new_dir,
        repointed,
        failed
    );
    if failed == 0 {
        let _ = std::fs::remove_dir(legacy_dir);
    }
}

/// Finished segments on disk that no manifest entry points at. A finished segment is written
/// as `input_<session>_seg<NNNN>.msgpack` (plus, normally, `recording_<same>.mp4`) and put in
/// the manifest in the same breath, so such a pair without an entry means an earlier build
/// dropped it — the retry give-up that used to remove entries after two hours, or a manifest
/// write that failed. Adopting them on startup turns every such loss that still has its files
/// into a plain late upload.
///
/// `_partial_` flush files belong to the segment currently recording and are skipped; so is a
/// video with no events file (a segment killed mid-recording has nothing to upload it under).
fn adopt_orphaned_segments(
    dir: &Path,
    known_chunk_ids: &HashSet<String>,
    version_note: &VersionNote,
) -> Vec<PendingUploadEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut adopted = Vec::new();
    for entry in entries.flatten() {
        let input_path = entry.path();
        let Some(stem) = input_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("input_"))
            .and_then(|n| n.strip_suffix(".msgpack"))
        else {
            continue;
        };
        if stem.contains("_partial_") || known_chunk_ids.contains(stem) {
            continue;
        }
        let Some(seg_at) = stem.rfind("_seg") else {
            continue;
        };
        let video_path = dir.join(format!("recording_{stem}.mp4"));
        let buffered_at_epoch_s = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        adopted.push(PendingUploadEntry {
            chunk_id: stem.to_string(),
            session_id: stem[..seg_at].to_string(),
            video_path: video_path.exists().then_some(video_path),
            input_path,
            buffered_at_epoch_s,
            recorder_version: version_note.version_at(buffered_at_epoch_s).to_string(),
        });
    }
    adopted.sort_by(|a, b| a.chunk_id.cmp(&b.chunk_id));
    adopted
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusKind {
    Idle,
    Capturing,
    RecordingBlocked,
    WaitingForOBS,
    SignInRequired,
    Uploading,
    Error,
}

impl StatusKind {
    fn from_status(status: &EngineStatus) -> Self {
        match status {
            EngineStatus::Idle => Self::Idle,
            EngineStatus::Capturing { .. } => Self::Capturing,
            EngineStatus::Paused => Self::Idle,
            EngineStatus::RecordingBlocked => Self::RecordingBlocked,
            EngineStatus::WaitingForOBS => Self::WaitingForOBS,
            EngineStatus::SignInRequired => Self::SignInRequired,
            EngineStatus::Uploading { .. } => Self::Uploading,
            EngineStatus::Error(_) => Self::Error,
        }
    }
}

/// A completed segment ready for upload
#[derive(Debug)]
struct CompletedSegment {
    /// The completed chunk with video path and events
    chunk: CompletedChunk,
    /// Path to the input events file
    input_path: PathBuf,
}

#[derive(Debug)]
enum UploadMessage {
    StartSession(String),
    Segment(CompletedSegment),
}

/// Result sent back from a spawned upload task
struct UploadResult {
    chunk_id: String,
    segment: CompletedSegment,
    attempts: u32,
    first_failed_at: Instant,
    result: Result<()>,
}

#[derive(Debug)]
struct RetryItem {
    segment: CompletedSegment,
    attempts: u32,
    first_failed_at: Instant,
    next_attempt_at: Instant,
}

#[derive(Debug)]
struct RetryEntry {
    next_attempt_at: Instant,
    sequence: u64,
    item: RetryItem,
}

impl Ord for RetryEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse for min-heap behavior.
        other
            .next_attempt_at
            .cmp(&self.next_attempt_at)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for RetryEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RetryEntry {
    fn eq(&self, other: &Self) -> bool {
        self.next_attempt_at == other.next_attempt_at && self.sequence == other.sequence
    }
}

impl Eq for RetryEntry {}

#[derive(Debug, Clone)]
struct PendingAppSwitch {
    target_app: Option<String>,
    scheduled_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingCaptureWatchdog {
    expected_app: String,
    deadline: Instant,
    attempt: u32,
}

#[derive(Debug)]
struct PendingInputTransition {
    target_app: String,
    events: Vec<InputEvent>,
}

const CAPTURING_STATUS_INTERVAL: Duration = Duration::from_secs(1);
/// In-memory ceiling for the not-ready transition input buffer. On Windows/Linux this is a SPILL
/// threshold, not a drop cap (PDOOM-1406): when the buffer reaches it, the burst is spilled into the
/// recording buffer rather than discarded, so a capture source that stays not-ready for a long time
/// (a wedged WGC/remote-desktop source can sit black for hours) never silently loses input. Kept
/// large enough that an ordinary brief transition still clusters at video-ready in one flush, and
/// small enough that the held burst is trivial memory (~4096 * a few dozen bytes ~= a few hundred
/// KB) before it spills.
#[cfg(not(target_os = "macos"))]
const MAX_TRANSITION_INPUT_EVENTS: usize = 4096;
/// macOS keeps the original fixed drop cap (bit-identical): events past this are dropped until video
/// is ready. The spill-instead-of-drop behavior is tracked as the macOS sibling to PDOOM-1406.
#[cfg(target_os = "macos")]
const MAX_TRANSITION_INPUT_EVENTS: usize = 512;

/// How long a finished segment is held before upload, so the panic button
/// ("delete last 10 minutes") can still retract it.
const UPLOAD_BUFFER_DELAY: Duration = Duration::from_secs(600);

/// Whether a segment that fails to upload is held — in the retry queue and the on-disk
/// manifest — until it succeeds, instead of being dropped after a two-hour retry window, and
/// whether finished segment files with no manifest entry are adopted on startup. Live on macOS
/// and Windows; Linux keeps the two-hour give-up until it has been exercised on Linux hardware.
/// On Windows the give-up silently lost ~1,000 segments across 26 users in two weeks, mostly on
/// slow or interrupted uplinks (PDOOM-1473). The code compiles and is checked on every platform.
const HOLD_SEGMENTS_UNTIL_UPLOADED: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// The synchronization engine coordinates recording and input capture
pub struct SyncEngine {
    /// Configuration
    config: Config,
    /// Capture context for libobs operations
    capture_ctx: CaptureContext,
    /// Input backend
    input_backend: Box<dyn InputBackend>,
    /// Shared secure-input gate consulted by the input backend; flips on while a
    /// password field is focused (Linux). See src/input/secure/.
    secure_state: Arc<crate::input::secure::SecureInputState>,
    /// Command receiver
    cmd_rx: mpsc::Receiver<EngineCommand>,
    /// Status broadcaster
    status_tx: broadcast::Sender<EngineStatus>,
    /// Input event buffer
    event_buffer: InputEventBuffer,
    /// Whether input capture is currently enabled
    capture_enabled: bool,
    /// Whether recording is currently paused (both video and keylog)
    is_paused: bool,
    /// Last known frontmost app
    last_frontmost_app: Option<String>,
    /// Current recording session
    current_session: Option<RecordingSession>,
    /// OBS timestamp at recording start (nanoseconds). Shifted forward on resume from a
    /// pause so input-event timestamps stay aligned with the video PTS (see `pause_start_ns`).
    recording_start_ns: Option<u64>,
    /// OBS frame-time clock captured at the moment recording was paused (nanoseconds), or None
    /// when not paused. OBS's frame-time clock keeps advancing while a recording is paused, but
    /// the file accrues no frames, so on resume we add (now - pause_start_ns) to
    /// `recording_start_ns` — keeping `current_recording_elapsed_us()` matched to the seamless
    /// video timeline rather than drifting ahead by the pause duration.
    pause_start_ns: Option<u64>,
    /// Output directory for chunks
    output_dir: PathBuf,
    /// Display monitor for detecting display hotplug events (macOS)
    display_monitor: DisplayMonitor,
    /// Main session ID (persists across all segments)
    main_session_id: Option<String>,
    /// Current segment index (0-based)
    segment_index: u32,
    /// Channel for completed segments to upload
    upload_tx: mpsc::UnboundedSender<UploadMessage>,
    /// Buffer for completed segments — held for 10 minutes before uploading
    /// so the panic button can delete recent recordings without a backend call.
    upload_buffer: std::collections::VecDeque<(Instant, CompletedSegment)>,
    /// Uploader instance
    uploader: Uploader,
    /// Segment duration in seconds (cached from config)
    segment_duration_secs: u64,
    /// Whether to delete files after upload
    delete_after_upload: bool,
    /// Shared flag to pause/resume uploads from the tray
    uploads_paused: Arc<AtomicBool>,
    /// Upload receiver (taken once when run() starts)
    upload_rx: Option<mpsc::UnboundedReceiver<UploadMessage>>,
    /// Notification action receiver (taken once when run() starts)
    notification_rx: Option<mpsc::UnboundedReceiver<NotificationAction>>,
    /// Last time an input event was recorded (buffered for upload)
    last_recorded_action_time: Instant,
    /// When the recording was last restarted for a resume-from-suspend. Debounces the two resume
    /// signals (the OS power event and the wall-clock-gap fallback) that can both fire for a single
    /// resume. Windows/Linux only — macOS restarts the whole process on unlock instead.
    #[cfg(not(target_os = "macos"))]
    last_resume_restart_at: Option<Instant>,
    /// Whether we're currently auto-paused due to idle (vs user-initiated pause)
    idle_paused: bool,
    /// Windows: the session is locked. Recording is paused and input is dropped until unlock
    /// (PDOOM-1930).
    #[cfg(target_os = "windows")]
    session_locked: bool,
    /// Windows: this process set up its capture while the session was locked, so restart for
    /// a fresh capture at unlock. A capture created on the lock screen recorded black after
    /// unlock until the next restart (PDOOM-1930).
    #[cfg(target_os = "windows")]
    restart_on_unlock: bool,
    /// Windows: when the lock state was last re-checked while locked (see poll_session_lock).
    #[cfg(target_os = "windows")]
    last_lock_check: Instant,
    /// Whether we're currently auto-paused because the active capture source is dead /
    /// window-less (PDOOM-1274/913). Distinct from `idle_paused` on purpose: an idle pause is
    /// resumed by user input (`resume_from_idle`), but a dead-capture pause must resume ONLY
    /// when the source is ready again (the watchdog's Ok(true) tick) — input while the app is
    /// window-less must not un-pause into black video. Not cfg-gated: Linux simply never sets
    /// it (its dead-source handling stops recording via `capture_lost` instead).
    capture_dead_paused: bool,
    /// A new install that has not signed in yet: `start_recording` does nothing but say so.
    waiting_for_first_sign_in: bool,
    /// Signing out stopped the recording; see `PersistedRecordingState::SignedOut`. Kept here
    /// too, because saving the state can fail (a full disk).
    stopped_by_sign_out: bool,
    /// When `save_pending_sign_out` last ran.
    last_sign_out_save: Instant,
    /// Idle timeout duration (cached from config, Duration::ZERO means disabled)
    idle_timeout: Duration,
    /// Whether to pause uploads during idle
    pause_uploads_on_idle: bool,
    /// Last broadcast status kind (used to dedupe noisy status broadcasts)
    last_status_kind: Option<StatusKind>,
    /// Last time a capturing status was broadcast (for throttling)
    last_capturing_status_at: Option<Instant>,
    /// Whether the macOS single-active-app capture strategy is enabled
    single_active_app_capture: bool,
    /// Whether to blank the video when a non-target app is frontmost
    blank_video_on_untracked_app: bool,
    /// Timeout for the active-source readiness watchdog
    capture_watchdog_timeout: Duration,
    /// Pending app source switch awaiting application
    pending_app_switch: Option<PendingAppSwitch>,
    /// Pending active-source readiness watchdog
    pending_capture_watchdog: Option<PendingCaptureWatchdog>,
    /// Windows: memoized `(app, probed_at, window_less)` verdict of the needs-scene window
    /// probe in `apply_pending_app_switch`. That path runs on the ~100ms poll cadence while a
    /// pending switch is parked on a window-less app, and a full window enumeration per tick
    /// is a guaranteed-miss waste — so the verdict is reused for ~1s (same coarse rate as
    /// `sources::UNRESOLVABLE_RETRY_TICKS`).
    #[cfg(target_os = "windows")]
    needs_scene_window_probe: Option<(String, Instant, bool)>,
    /// Windows: the app we last warned about skipping a needs-scene restart for (window-less),
    /// so the skip warns once per window-less episode instead of every poll tick.
    #[cfg(target_os = "windows")]
    needs_scene_no_window_warned: Option<String>,
    /// Last time the macOS canvas convergence check ran (throttled to ~1s).
    #[cfg(target_os = "macos")]
    last_canvas_convergence_check: Option<std::time::Instant>,
    /// Segment rotation timer — fires every `segment_duration_secs` to split
    /// the recording into manageable chunks. Stored as a struct field so that
    /// every code path that starts/stops recording (including display recovery)
    /// automatically gets the timer in the right state.
    segment_timer: Option<tokio::time::Interval>,
    /// Input events buffered while waiting for a tracked app's video to become ready
    pending_input_transition: Option<PendingInputTransition>,
    /// Running count of transition input events spilled into the recording buffer this process
    /// because the transition buffer filled while capture stayed not-ready (PDOOM-1406). Spilling
    /// retains the events instead of dropping them; this total makes the volume visible in logs
    /// (a wedged NX box shed ~697k events to the old silent-drop path). Windows/Linux only; macOS
    /// keeps the original drop path and never spills, so this looks unused there.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    transition_spill_total: u64,
    /// Last application context emitted into the raw event stream
    last_emitted_context: Option<String>,
    /// Number of buffered non-context input events for O(1) status updates
    buffered_non_context_event_count: usize,
    /// Whether any capture source has ever been ready during this session
    any_source_ever_ready: bool,
    /// PER-APP: when each app's active capture source was first seen not-ready, keyed by the
    /// app's canonical id. An entry is cleared only when THAT app's source becomes ready again
    /// — never because a different app is fine — so a partial wedge (one app dead while others
    /// record) still escalates for the broken app. macOS + Windows: the escalation is a
    /// fresh-context process restart, the cure for a wedged SCK stack (macOS) and equally for
    /// a wedged WGC/D3D stack (Windows: a 2026-07-23 idle-resume left window capture
    /// never-ready for 21 hours, recording black video, while a fresh process captured the
    /// same window fine — the in-place refresh loop alone never recovers that). Linux must
    /// not restart (tears down the tray).
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    capture_dead_since: std::collections::HashMap<String, Instant>,
    /// PER-APP: apps for which the restart-your-machine alert has already been shown this
    /// process (so we don't re-alert every watchdog tick). The persisted "already restarted"
    /// memory lives in the marker file; this is only the in-process alert de-dupe.
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    capture_alerted_apps: std::collections::HashSet<String>,
    /// Windows (#137): per-WINDOW evidence for `refine_dead_action_for_window`.
    #[cfg(target_os = "windows")]
    dead_window_evidence: DeadWindowEvidence,
    /// PER-KEY blind clocks for the black-output ladder (PDOOM-1298). A source that comes up
    /// black-but-valid-sized passes every readiness check the dead-source watchdog makes, so
    /// this runs as a PARALLEL ladder driven by the output blackness probe instead of by
    /// source dimensions. Keyed by active video target (or `__display__` in capture-all mode)
    /// for the same reason the dead clock is: one blind app must not be cleared by another
    /// app recording fine.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_since: std::collections::HashMap<String, BlindClock>,
    /// PER-KEY: keys for which the "restart your Mac" alert has already been shown for a
    /// blind output this process (in-process de-dupe; the persisted "already restarted"
    /// memory lives in the `black:`-namespaced marker file).
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_alerted_keys: std::collections::HashSet<String>,
    /// PER-KEY: keys whose capture has produced real (non-black) content since the CURRENT
    /// source set was built. Two jobs: it lets the recovery path clear a `black:` restart
    /// marker left behind by the PREVIOUS process (where there is no blind clock to clear)
    /// without re-reading the marker file on every sample, and it is the gate that keeps the
    /// ladder to its actual bug — a source that never worked — instead of firing on a user
    /// whose own screen went black (see [`blind_gates_met`]). Cleared when the sources are
    /// rebuilt.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_content_seen: std::collections::HashSet<String>,
    /// PER-KEY: keys whose current blind episode has already consumed its one automatic
    /// restart. In-process (not the marker file) precisely because the marker expires after
    /// an hour while a wedge does not — see [`blind_restart_consumed`].
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_restarted_keys: std::collections::HashSet<String>,
    /// Sequence number of the last blackness sample consumed. A stalled video thread must
    /// read as "no new evidence", not as ongoing blackness, so samples are only ever counted
    /// once.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    last_black_probe_seq: u64,
    /// Last time the black-output ladder logged its Hold state (throttles the warning to
    /// once per [`BLIND_HOLD_WARN_EVERY`] while an unrecoverable wedge persists).
    #[cfg(all(target_os = "macos", not(no_tray)))]
    last_blind_hold_warn: Option<Instant>,
    /// Last time the black-output ladder logged an ordinary blackness observation. Only
    /// escalations used to log a percentage, which meant participant logs carried no data
    /// about the *non*-escalating majority — exactly what tuning [`BLACK_PCT_MIN`] needs.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    last_blind_observe_log: Option<Instant>,
    /// Whether the blind ladder has already surfaced its user-facing escalation (modal or
    /// permission notification) this process. Per-KEY de-dupe alone still allows a systemic
    /// wedge (everything black) to pop one modal per key — one actionable prompt per process
    /// is the useful amount.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_alert_surfaced: bool,
    /// PER-KEY: until when the black-output ladder stands down because the second-opinion
    /// probe confirmed the screen is genuinely black (see [`BLIND_PROBE_STANDDOWN`]).
    #[cfg(all(target_os = "macos", not(no_tray)))]
    blind_probe_standdown: std::collections::HashMap<String, Instant>,
    /// Whether we've already shown the "restart your Mac" alert this session
    restart_alert_shown: bool,
    /// Linux: set when a previously-ready capture source dies mid-recording (e.g. the user
    /// closes the portal ScreenCast session via the system "stop sharing" control). While
    /// set, recording is stopped and start is refused until setup is re-run (the portal
    /// session must be re-established).
    #[cfg(target_os = "linux")]
    capture_lost: bool,
    /// Linux: when the active source first started reporting "not ready" mid-recording,
    /// used to debounce transient blips before declaring the capture lost.
    #[cfg(target_os = "linux")]
    capture_loss_since: Option<Instant>,
    /// Linux: whether the *current* capture source has reported ready at least once. Lets
    /// the loss check distinguish a fresh source's startup `(0,0)` (warmup, ignore) from a
    /// previously-live source going `(0,0)` (a real portal teardown). Reset when capture is
    /// (re)established or invalidated.
    #[cfg(target_os = "linux")]
    capture_was_ready: bool,
    /// Linux: the single-active capture target the liveness check last observed. A change
    /// means a focus-driven scene switch occurred — the freshly-shown source resumes from
    /// pause and reports `(0,0)` briefly, which is not a teardown — so readiness tracking is
    /// reset on change to grant the new source the same warm-up grace a startup source gets.
    #[cfg(target_os = "linux")]
    last_alive_target: Option<String>,
    /// Native display resolution (logical points) — updated on display change
    display_resolution: (u32, u32),
    /// Whether we've already warned about low disk space (re-armed once it recovers)
    low_disk_warned: bool,
    /// Last time we checked free disk space (throttles the syscall)
    last_disk_check: Instant,
    /// Native resolution of the captured source at the last metadata emit, used to
    /// detect changes so a fresh metadata event is logged when it changes
    last_logged_source_dims: Option<(u32, u32)>,
    /// UUID of the display captured at the last metadata emit (macOS multi-monitor), so a
    /// follow-focus switch to a same-resolution display still re-emits the layout timeline.
    last_logged_active_display: Option<String>,
    /// Last time the captured source resolution was checked for changes
    last_source_res_check: Instant,
}

impl SyncEngine {
    /// Create a new sync engine
    pub fn new(
        config: Config,
        capture_ctx: CaptureContext,
        cmd_rx: mpsc::Receiver<EngineCommand>,
        status_tx: broadcast::Sender<EngineStatus>,
        notification_rx: mpsc::UnboundedReceiver<NotificationAction>,
        auth: Option<Arc<tokio::sync::Mutex<crate::auth::AuthManager>>>,
    ) -> Result<Self> {
        let output_dir = config.recording_output_directory();

        let (upload_tx, upload_rx) = mpsc::unbounded_channel();
        let uploader = Uploader::new(&config, auth);
        let waiting_for_first_sign_in = config.capture.sign_in_required;
        let segment_duration_secs = config.recording.segment_duration_secs;
        let delete_after_upload = config.upload.delete_after_upload;

        // Activity-gated capture settings
        let idle_timeout_secs = config.capture.idle_timeout_secs;
        let idle_timeout = if idle_timeout_secs > 0 {
            Duration::from_secs(idle_timeout_secs)
        } else {
            Duration::ZERO // Disabled
        };
        let pause_uploads_on_idle = config.capture.pause_uploads_on_idle;
        #[cfg(target_os = "linux")]
        let single_active_app_capture = crate::capture::is_single_active_capable()
            && !config.capture.effective_target_apps().is_empty();
        #[cfg(target_os = "windows")]
        let single_active_app_capture = config.capture.single_active_app_capture
            && crate::capture::is_single_active_capable()
            && !config.capture.effective_target_apps().is_empty();
        // macOS is left bit-identical (raw target_apps) from this Windows box; the macOS half is
        // tracked as a sibling to PDOOM-1418 for the macOS owner to route through
        // effective_target_apps() if the macOS settings UI can produce the contradictory config.
        #[cfg(target_os = "macos")]
        let single_active_app_capture = config.capture.single_active_app_capture
            && crate::capture::is_single_active_capable()
            && !config.capture.target_apps.is_empty();
        let blank_video_on_untracked_app = config.capture.blank_video_on_untracked_app;
        let capture_watchdog_timeout =
            Duration::from_millis(config.capture.capture_watchdog_timeout_ms);
        // Windows/Linux: capture_all wins and the saved list is ignored for per-app switching.
        #[cfg(not(target_os = "macos"))]
        if config.capture.capture_all && !config.capture.target_apps.is_empty() {
            info!(
                "capture.capture_all=true; ignoring the saved target_apps list for per-app video \
switching. The whole-screen choice wins, so recording stays full-screen; the list is kept in config \
and returns to effect when capture_all is unticked."
            );
        }
        // macOS keeps its prior warning verbatim (bit-identical) pending the sibling ticket.
        #[cfg(target_os = "macos")]
        if config.capture.capture_all && single_active_app_capture {
            warn!(
                "capture.capture_all=true with non-empty target_apps and single_active_app_capture enabled \
will still drive video switching from the frontmost app. This configuration is ambiguous and may capture \
unintended app video."
            );
        }

        let secure_state = Arc::new(crate::input::secure::SecureInputState::new());

        // Record the real display resolution into segment metadata (input coordinates are
        // normalized against it downstream). Linux fails closed rather than recording a guessed
        // size; macOS/Windows fall back to 1080p to match prior shipped behavior.
        #[cfg(target_os = "linux")]
        let display_resolution = get_main_display_resolution()
            .map_err(|e| anyhow::anyhow!("display resolution detection failed: {e}"))?;
        #[cfg(not(target_os = "linux"))]
        let display_resolution = get_main_display_resolution().unwrap_or((1920, 1080));

        Ok(Self {
            config,
            capture_ctx,
            secure_state: secure_state.clone(),
            input_backend: create_input_backend(secure_state)?,
            cmd_rx,
            status_tx,
            event_buffer: InputEventBuffer::new(),
            capture_enabled: false,
            is_paused: false,
            last_frontmost_app: None,
            current_session: None,
            recording_start_ns: None,
            pause_start_ns: None,
            output_dir,
            display_monitor: DisplayMonitor::new(),
            main_session_id: None,
            segment_index: 0,
            upload_tx,
            uploader,
            segment_duration_secs,
            delete_after_upload,
            uploads_paused: Arc::new(AtomicBool::new(read_uploads_paused())),
            upload_buffer: std::collections::VecDeque::new(),
            upload_rx: Some(upload_rx),
            notification_rx: Some(notification_rx),
            last_recorded_action_time: Instant::now(),
            #[cfg(not(target_os = "macos"))]
            last_resume_restart_at: None,
            idle_paused: false,
            #[cfg(target_os = "windows")]
            session_locked: false,
            #[cfg(target_os = "windows")]
            restart_on_unlock: false,
            #[cfg(target_os = "windows")]
            last_lock_check: Instant::now(),
            capture_dead_paused: false,
            waiting_for_first_sign_in,
            stopped_by_sign_out: false,
            last_sign_out_save: Instant::now(),
            idle_timeout,
            pause_uploads_on_idle,
            last_status_kind: None,
            last_capturing_status_at: None,
            single_active_app_capture,
            blank_video_on_untracked_app,
            capture_watchdog_timeout,
            pending_app_switch: None,
            pending_capture_watchdog: None,
            #[cfg(target_os = "windows")]
            needs_scene_window_probe: None,
            #[cfg(target_os = "windows")]
            needs_scene_no_window_warned: None,
            #[cfg(target_os = "macos")]
            last_canvas_convergence_check: None,
            segment_timer: None,
            pending_input_transition: None,
            transition_spill_total: 0,
            last_emitted_context: None,
            buffered_non_context_event_count: 0,
            any_source_ever_ready: false,
            #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
            capture_dead_since: std::collections::HashMap::new(),
            #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
            capture_alerted_apps: std::collections::HashSet::new(),
            #[cfg(target_os = "windows")]
            dead_window_evidence: DeadWindowEvidence::default(),
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_since: std::collections::HashMap::new(),
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_alerted_keys: std::collections::HashSet::new(),
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_content_seen: std::collections::HashSet::new(),
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_restarted_keys: std::collections::HashSet::new(),
            #[cfg(all(target_os = "macos", not(no_tray)))]
            last_black_probe_seq: 0,
            #[cfg(all(target_os = "macos", not(no_tray)))]
            last_blind_hold_warn: None,
            #[cfg(all(target_os = "macos", not(no_tray)))]
            last_blind_observe_log: None,
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_alert_surfaced: false,
            #[cfg(all(target_os = "macos", not(no_tray)))]
            blind_probe_standdown: std::collections::HashMap::new(),
            restart_alert_shown: false,
            #[cfg(target_os = "linux")]
            capture_lost: false,
            #[cfg(target_os = "linux")]
            capture_loss_since: None,
            #[cfg(target_os = "linux")]
            capture_was_ready: false,
            #[cfg(target_os = "linux")]
            last_alive_target: None,
            display_resolution,
            low_disk_warned: false,
            last_disk_check: Instant::now(),
            last_logged_source_dims: None,
            last_logged_active_display: None,
            last_source_res_check: Instant::now(),
        })
    }

    fn send_status(&mut self, status: EngineStatus) {
        self.send_status_internal(status, false);
    }

    fn send_status_force(&mut self, status: EngineStatus) {
        self.send_status_internal(status, true);
    }

    fn send_status_internal(&mut self, status: EngineStatus, force: bool) {
        // Always log error statuses in full: the tray truncates the message, so this is the
        // only place the complete text is recoverable.
        if let EngineStatus::Error(msg) = &status {
            error!("engine error status: {}", msg);
        }
        let status_kind = StatusKind::from_status(&status);
        let now = Instant::now();

        let should_send = if force {
            true
        } else {
            match status_kind {
                // Capturing can be noisy from polling; dedupe and throttle it.
                StatusKind::Capturing => {
                    self.last_status_kind != Some(StatusKind::Capturing)
                        || self.last_capturing_status_at.map_or(true, |last| {
                            now.duration_since(last) >= CAPTURING_STATUS_INTERVAL
                        })
                }
                // RecordingBlocked can also spam while a non-target app is frontmost.
                StatusKind::RecordingBlocked => {
                    self.last_status_kind != Some(StatusKind::RecordingBlocked)
                }
                _ => true,
            }
        };

        if !should_send {
            return;
        }

        if status_kind == StatusKind::Capturing {
            self.last_capturing_status_at = Some(now);
        }
        self.last_status_kind = Some(status_kind);
        let _ = self.status_tx.send(status);
    }

    /// Arm (or, when paused or not recording, disarm) the segment rotation timer.
    ///
    /// Also called on every resume. A resume keeps writing to the same file, so only the time the
    /// segment has left is armed. Arming the full duration made each pause extend the segment by
    /// up to another 5 minutes. The recorded time excludes pauses, and is about zero right after
    /// a start, which arms the full duration.
    fn reset_segment_timer(&mut self) {
        if self.segment_duration_secs > 0 && self.current_session.is_some() && !self.is_paused {
            let duration = Duration::from_secs(self.segment_duration_secs);
            let recorded = self
                .current_recording_elapsed_us()
                .map(Duration::from_micros);
            self.segment_timer = Some(tokio::time::interval_at(
                Instant::now() + segment_time_left(duration, recorded),
                duration,
            ));
        } else {
            self.segment_timer = None;
        }
    }

    /// Buffer a completed segment for delayed upload (10-minute hold).
    fn buffer_segment_for_upload(&mut self, segment: CompletedSegment, segment_id: String) {
        if self.uploader.is_configured() {
            info!("Buffering segment {} for delayed upload", segment_id);
            append_pending_upload(PendingUploadEntry {
                chunk_id: segment.chunk.chunk_id.clone(),
                session_id: segment.chunk.session_id.clone(),
                video_path: segment.chunk.video_path.clone(),
                input_path: segment.input_path.clone(),
                buffered_at_epoch_s: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                recorder_version: segment.chunk.recorder_version.clone(),
            });
            self.upload_buffer.push_back((Instant::now(), segment));
        }
    }

    /// Graduate buffered segments older than 10 minutes to the upload task.
    fn graduate_upload_buffer(&mut self) {
        let now = Instant::now();

        while let Some((created_at, _)) = self.upload_buffer.front() {
            if now.duration_since(*created_at) >= UPLOAD_BUFFER_DELAY {
                let (_, segment) = self.upload_buffer.pop_front().unwrap();
                let chunk_id = segment.chunk.chunk_id.clone();
                info!("Graduating segment {} from upload buffer", chunk_id);
                if let Err(e) = self.upload_tx.send(UploadMessage::Segment(segment)) {
                    error!("Failed to send graduated segment: {}", e);
                }
            } else {
                break;
            }
        }
    }

    /// Flush all buffered segments to the upload task immediately (for graceful shutdown).
    fn flush_upload_buffer(&mut self) {
        let count = self.upload_buffer.len();
        if count > 0 {
            info!("Flushing {} buffered segment(s) to upload queue", count);
        }
        while let Some((_, segment)) = self.upload_buffer.pop_front() {
            let chunk_id = segment.chunk.chunk_id.clone();
            if let Err(e) = self.upload_tx.send(UploadMessage::Segment(segment)) {
                error!("Failed to flush segment {}: {}", chunk_id, e);
            }
        }
    }

    /// Panic: delete all buffered segments from disk and remove them from the manifest.
    fn purge_upload_buffer(&mut self) {
        let count = self.upload_buffer.len();
        if count > 0 {
            info!("Panic: deleting {} buffered segment(s)", count);
        }
        let mut purged_chunk_ids = Vec::with_capacity(count);
        while let Some((_, segment)) = self.upload_buffer.pop_front() {
            if let Some(ref video_path) = segment.chunk.video_path {
                if let Err(e) = std::fs::remove_file(video_path) {
                    warn!("Failed to delete video {:?}: {}", video_path, e);
                } else {
                    debug!("Deleted video: {:?}", video_path);
                }
            }
            if let Err(e) = std::fs::remove_file(&segment.input_path) {
                warn!("Failed to delete input {:?}: {}", segment.input_path, e);
            } else {
                debug!("Deleted input: {:?}", segment.input_path);
            }
            purged_chunk_ids.push(segment.chunk.chunk_id);
        }
        remove_pending_uploads(&purged_chunk_ids);
    }

    fn active_video_target(&self) -> Option<&str> {
        self.capture_ctx.active_capture_app()
    }

    fn current_recording_elapsed_us(&self) -> Option<u64> {
        let start_ns = self.recording_start_ns?;
        let current_ns = self.capture_ctx.get_video_frame_time().ok()?;
        Some(current_ns.saturating_sub(start_ns) / 1000)
    }

    fn clear_pending_input_transition(&mut self) {
        self.pending_input_transition = None;
    }

    fn reset_pending_input_transition(&mut self, target_app: &str) {
        if let Some(pending) = &self.pending_input_transition {
            if pending.target_app != target_app && !pending.events.is_empty() {
                debug!(
                    "Discarding {} buffered transition input event(s) for stale target '{}'",
                    pending.events.len(),
                    pending.target_app
                );
            }
        }

        self.pending_input_transition = Some(PendingInputTransition {
            target_app: target_app.to_string(),
            events: Vec::new(),
        });
    }

    fn should_buffer_transition_input(
        &self,
        should_capture: bool,
        desired_target: Option<&str>,
    ) -> bool {
        self.single_active_app_capture
            && should_capture
            && self.current_session.is_some()
            && !self.is_paused
            && desired_target.is_some()
            && !self.capture_enabled
            // The switch waits for the sign-in to end (see `apply_pending_app_switch`). What is
            // typed until then, maybe a password, belongs to no video.
            && !(cfg!(target_os = "linux") && crate::auth::sign_in_in_progress())
    }

    fn buffer_transition_input_event(&mut self, target_app: &str, event: InputEvent) {
        let needs_reset = self
            .pending_input_transition
            .as_ref()
            .map(|pending| pending.target_app != target_app)
            .unwrap_or(true);
        if needs_reset {
            self.reset_pending_input_transition(target_app);
        }

        // macOS keeps the original bit-identical behavior: warn once at the cap, then drop events
        // until video is ready. The spill-instead-of-drop path below is Windows/Linux only
        // (PDOOM-1406); the macOS half is tracked as its sibling.
        #[cfg(target_os = "macos")]
        {
            if let Some(pending) = self.pending_input_transition.as_mut() {
                if pending.events.len() >= MAX_TRANSITION_INPUT_EVENTS {
                    if pending.events.len() == MAX_TRANSITION_INPUT_EVENTS {
                        warn!(
                            "Transition input buffer for '{}' reached {} events; dropping additional events until video is ready",
                            pending.target_app, MAX_TRANSITION_INPUT_EVENTS
                        );
                    }
                    return;
                }
                pending.events.push(event);
            }
        }

        // Windows/Linux: the transition buffer holds input while a tracked app's video is not yet
        // ready, then replays it once video comes up (or drains it at segment rotation). On a
        // machine where capture stays not-ready for a long stretch (a wedged WGC/remote-desktop
        // source can sit black for hours) heavy input dwarfs any fixed in-memory cap. The old code
        // SILENTLY DROPPED everything past MAX_TRANSITION_INPUT_EVENTS, corrupting the paired
        // input/video dataset (one NX box shed ~697k events this way). Instead of dropping, spill
        // the buffered burst into the recording buffer using the same timestamp remap the
        // segment-rotation drain uses, then keep buffering. This bounds the transition buffer to
        // MAX_TRANSITION_INPUT_EVENTS while retaining every event; the spilled events ride the
        // normal segment-finalization path and are re-sorted by timestamp there. Worst-case memory
        // stays bounded because the recording buffer is itself drained on every segment rotation
        // (the wall-clock segment timer keeps firing through a wedge while recording is unpaused).
        #[cfg(not(target_os = "macos"))]
        {
            let at_capacity = self
                .pending_input_transition
                .as_ref()
                .map(|pending| pending.events.len() >= MAX_TRANSITION_INPUT_EVENTS)
                .unwrap_or(false);
            if at_capacity {
                let spilled = self.drain_pending_transition_events_for_persistence();
                let spilled_count = spilled.len();
                for spilled_event in spilled {
                    self.buffer_input_event(spilled_event);
                }
                // spilled_count is 0 only when the drain could not map timestamps (recording time
                // unavailable); that path logs its own drop reason, so avoid a misleading spill line.
                if spilled_count > 0 {
                    self.transition_spill_total = self
                        .transition_spill_total
                        .saturating_add(spilled_count as u64);
                    warn!(
                        "Transition input buffer for '{}' filled at {} events while video was not ready; \
spilled {} event(s) into the recording buffer to avoid data loss ({} spilled this session)",
                        target_app,
                        MAX_TRANSITION_INPUT_EVENTS,
                        spilled_count,
                        self.transition_spill_total
                    );
                }
                // The drain above took the buffer; re-establish it for this target so the incoming
                // event and any further burst keep accumulating.
                self.reset_pending_input_transition(target_app);
            }

            if let Some(pending) = self.pending_input_transition.as_mut() {
                pending.events.push(event);
            }
        }
    }

    fn flush_pending_input_transition(&mut self, desired_target: Option<&str>) {
        if !self.capture_enabled {
            return;
        }

        let Some(target_app) = desired_target else {
            self.clear_pending_input_transition();
            return;
        };

        let matches_target = self
            .pending_input_transition
            .as_ref()
            .map(|pending| pending.target_app == target_app)
            .unwrap_or(false);
        if !matches_target {
            if self.pending_input_transition.is_some() {
                self.clear_pending_input_transition();
            }
            return;
        }

        let Some(flush_elapsed_us) = self.current_recording_elapsed_us() else {
            debug!(
                "Deferring flush of buffered transition input for '{}' because recording time is unavailable",
                target_app
            );
            return;
        };

        let Some(pending) = self.pending_input_transition.take() else {
            return;
        };

        if pending.events.is_empty() {
            return;
        }

        let last_raw_timestamp = pending
            .events
            .last()
            .map(|event| event.timestamp_us)
            .unwrap_or(0);
        let buffered_count = pending.events.len();

        for event in pending.events {
            let delta_us = last_raw_timestamp.saturating_sub(event.timestamp_us);
            self.buffer_input_event(InputEvent {
                timestamp_us: flush_elapsed_us.saturating_sub(delta_us),
                event: event.event,
            });
        }

        self.last_recorded_action_time = Instant::now();
        debug!(
            "Flushed {} buffered transition input event(s) for '{}'",
            buffered_count, target_app
        );
    }

    fn rearm_capture_recovery_if_needed(
        &mut self,
        should_capture: bool,
        desired_target: Option<&str>,
    ) {
        let Some(target_app) = desired_target else {
            return;
        };

        // A dead-capture pause is the one paused state the watchdog itself must keep watching
        // (its Ok(true) is what resumes us) — so let it re-arm; every other pause still blocks
        // re-arming. Belt-and-suspenders with the NoCapturableWindow re-schedule in
        // run_capture_watchdog: covers a watchdog cleared by the stale-app path mid-pause.
        if !(self.single_active_app_capture
            && should_capture
            && self.current_session.is_some()
            && (!self.is_paused || self.capture_dead_paused))
        {
            return;
        }

        if self.pending_app_switch.is_some() {
            return;
        }

        if self.capture_ctx.active_capture_app() != Some(target_app) {
            return;
        }

        if self
            .pending_capture_watchdog
            .as_ref()
            .map(|pending| pending.expected_app == target_app)
            .unwrap_or(false)
        {
            return;
        }

        match self.capture_ctx.active_source_is_ready() {
            // Ready with no watchdog pending. The watchdog's own Ok(true) arm is the normal
            // resume route, but it can only run if a watchdog is armed — and every path that
            // clears one mid-pause (the stale-app path above, a switch that lands back on the
            // same app) leaves nothing to re-arm it, because Ok(false) is the only arm that
            // schedules. A dead-capture pause reaching this point would then never resume:
            // video AND keylog off, silently, until something unrelated re-armed a watchdog.
            // Resume here too rather than relying on that. Success is read back from
            // `is_paused` (resume_recording keeps it set when source prep or the OBS resume
            // call fails); on failure re-arm the watchdog so the next ready tick retries.
            Ok(true) => {
                if self.capture_dead_paused {
                    info!(
                        "Capture source for '{}' is ready again with no watchdog pending; \
                         resuming the dead-capture pause",
                        target_app
                    );
                    self.resume_recording();
                    if !self.is_paused {
                        self.capture_dead_paused = false;
                        // Prevent an instant idle-pause (no input was recorded while paused)…
                        self.last_recorded_action_time = Instant::now();
                        // …and re-arm segment rotation now, mirroring the watchdog's resume.
                        self.reset_segment_timer();
                    } else {
                        warn!(
                            "Resume after dead-capture pause for '{}' did not stick; re-arming \
                             the watchdog to retry",
                            target_app
                        );
                        self.schedule_capture_watchdog(target_app, 0);
                    }
                }
            }
            Ok(false) => self.schedule_capture_watchdog(target_app, 0),
            Err(e) => {
                debug!(
                    "Unable to inspect readiness for '{}'; deferring recovery re-arm: {}",
                    target_app, e
                );
            }
        }
    }

    async fn apply_due_app_switch(&mut self) {
        let should_apply = self
            .pending_app_switch
            .as_ref()
            .map(|pending| pending.scheduled_at <= Instant::now())
            .unwrap_or(false);

        if should_apply {
            self.apply_pending_app_switch().await;
        }
    }

    fn schedule_app_switch(&mut self, target_app: Option<String>) {
        if !self.single_active_app_capture {
            return;
        }

        if self.active_video_target() == target_app.as_deref() {
            self.pending_app_switch = None;
            return;
        }

        if self
            .pending_app_switch
            .as_ref()
            .map(|pending| pending.target_app.as_deref() == target_app.as_deref())
            .unwrap_or(false)
        {
            return;
        }

        let scheduled_at = Instant::now();
        info!("Queueing active capture switch to {:?}", target_app);
        self.pending_app_switch = Some(PendingAppSwitch {
            target_app,
            scheduled_at,
        });
    }

    fn schedule_capture_watchdog(&mut self, expected_app: &str, attempt: u32) {
        if !self.single_active_app_capture || self.capture_watchdog_timeout.is_zero() {
            self.pending_capture_watchdog = None;
            return;
        }

        self.pending_capture_watchdog = Some(PendingCaptureWatchdog {
            expected_app: expected_app.to_string(),
            deadline: Instant::now() + self.capture_watchdog_timeout,
            attempt,
        });
    }

    fn clear_capture_watchdog(&mut self) {
        self.pending_capture_watchdog = None;
    }

    fn desired_video_target_for_frontmost(
        &self,
        frontmost_app: Option<&str>,
        should_capture: bool,
    ) -> Option<String> {
        if !self.single_active_app_capture {
            return None;
        }

        match frontmost_app {
            Some(app) if should_capture => Some(app.to_string()),
            Some(_) if self.blank_video_on_untracked_app => None,
            Some(_) => self.active_video_target().map(|app| app.to_string()),
            None => self.active_video_target().map(|app| app.to_string()),
        }
    }

    fn should_enable_capture_for_target(
        &self,
        should_capture: bool,
        desired_target: Option<&str>,
    ) -> bool {
        if !(should_capture && self.current_session.is_some() && !self.is_paused) {
            return false;
        }

        if !self.single_active_app_capture {
            return true;
        }

        if self
            .pending_app_switch
            .as_ref()
            .map(|pending| pending.target_app.as_deref() != desired_target)
            .unwrap_or(false)
        {
            return false;
        }

        if self.capture_ctx.active_capture_app() != desired_target {
            return false;
        }

        let Some(app) = desired_target else {
            return false;
        };

        match self.capture_ctx.active_source_is_ready() {
            Ok(ready) => ready,
            Err(e) => {
                debug!(
                    "Treating active capture source for '{}' as not ready while gating input capture: {}",
                    app, e
                );
                false
            }
        }
    }

    fn update_capture_enabled(&mut self, should_capture: bool, desired_target: Option<&str>) {
        let was_capturing = self.capture_enabled;
        self.capture_enabled =
            self.should_enable_capture_for_target(should_capture, desired_target);

        if self.capture_enabled {
            self.flush_pending_input_transition(desired_target);
        } else if !self.should_buffer_transition_input(should_capture, desired_target) {
            self.clear_pending_input_transition();
        }

        if self.capture_enabled {
            self.any_source_ever_ready = true;
        }

        if self.capture_enabled != was_capturing {
            if self.capture_enabled {
                debug!("Input capture enabled");
            } else {
                debug!("Input capture disabled");
            }
        }
    }

    fn refresh_capture_enabled_from_frontmost(&mut self) {
        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target =
            self.desired_video_target_for_frontmost(frontmost_app.as_deref(), should_capture);
        self.update_capture_enabled(should_capture, desired_target.as_deref());
    }

    async fn sync_single_active_capture_state_for_input(&mut self) -> (bool, Option<String>) {
        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target =
            self.desired_video_target_for_frontmost(frontmost_app.as_deref(), should_capture);

        if self.single_active_app_capture && self.current_session.is_some() {
            // GNOME Wayland follow-focus: re-point the focused target app's capture to the
            // window the user is actually on (a within-app window switch, a window created
            // after capture started, or an app launched after startup) before any scene
            // switch. No-op off GNOME dynamic capture.
            #[cfg(target_os = "linux")]
            self.gnome_follow_focus(frontmost_app.as_deref(), should_capture);
            // Multi-monitor per-app placement: position + scale the active app's window for the
            // monitor it sits on (1080-short-edge normalized; see monitor_layout.rs — same rule
            // as Windows, output == canvas so nothing is re-capped downstream).
            // Session-agnostic (GNOME extension geometry / X11 RandR); de-duped and a no-op off
            // single-active mode or until the source has dimensions.
            #[cfg(target_os = "linux")]
            self.capture_ctx.apply_monitor_fit_to_active();
            self.schedule_app_switch(desired_target.clone());
            self.apply_due_app_switch().await;
            self.rearm_capture_recovery_if_needed(should_capture, desired_target.as_deref());
        }

        self.update_capture_enabled(should_capture, desired_target.as_deref());
        (should_capture, desired_target)
    }

    fn adjust_input_event_timestamp(&self, event: InputEvent) -> InputEvent {
        if let Some(elapsed_us) = self.current_recording_elapsed_us() {
            InputEvent {
                timestamp_us: elapsed_us,
                ..event
            }
        } else {
            event
        }
    }

    fn drain_pending_transition_events_for_persistence(&mut self) -> Vec<InputEvent> {
        let Some(flush_elapsed_us) = self.current_recording_elapsed_us() else {
            if let Some(pending) = self.pending_input_transition.take() {
                warn!(
                    "Dropping {} buffered transition input event(s) for '{}' because recording time is unavailable",
                    pending.events.len(),
                    pending.target_app
                );
            }
            return Vec::new();
        };

        let Some(pending) = self.pending_input_transition.take() else {
            return Vec::new();
        };

        if pending.events.is_empty() {
            return Vec::new();
        }

        let last_raw_timestamp = pending
            .events
            .last()
            .map(|event| event.timestamp_us)
            .unwrap_or(0);
        let mut remapped = Vec::with_capacity(pending.events.len());

        for event in pending.events {
            let delta_us = last_raw_timestamp.saturating_sub(event.timestamp_us);
            remapped.push(InputEvent {
                timestamp_us: flush_elapsed_us.saturating_sub(delta_us),
                event: event.event,
            });
        }

        remapped
    }

    fn prepare_active_capture_target(
        &mut self,
        frontmost_app: Option<&str>,
        should_capture: bool,
        reason: &str,
    ) -> Result<Option<String>> {
        if !self.single_active_app_capture {
            return Ok(None);
        }

        let desired_target = self.desired_video_target_for_frontmost(frontmost_app, should_capture);

        self.capture_ctx
            .switch_active_app_capture(desired_target.as_deref())
            .map_err(|e| anyhow::anyhow!("{}: {}", reason, e))?;
        self.invalidate_black_memory_after_switch(desired_target.as_deref());

        if desired_target.is_none() {
            self.clear_capture_watchdog();
        }

        Ok(desired_target)
    }

    fn frontmost_capture_state(&mut self) -> (Option<String>, bool) {
        let frontmost = get_frontmost_app();
        let bundle_id = frontmost.as_ref().map(|a| a.bundle_id.clone());
        let should_capture = match bundle_id.as_deref() {
            Some(id) => self.config.should_capture_app(id),
            None => self.config.capture.capture_all,
        };

        if bundle_id != self.last_frontmost_app {
            debug!(
                "Frontmost app changed: {:?} (capture: {})",
                bundle_id, should_capture
            );
            self.last_frontmost_app = bundle_id.clone();
        }

        (bundle_id, should_capture)
    }

    /// GNOME Wayland follow-focus: keep the focused target app's capture bound to the window
    /// the user actually has focused. Reads the focus snapshot (focused window title/pid) and
    /// asks the capture context to create-or-re-point the app's node source accordingly. A
    /// no-op unless GNOME dynamic capture is active and a *target* app is frontmost. Idempotent
    /// and cheap (an unchanged focus short-circuits before any D-Bus call), so it's safe to
    /// call every poll tick — that's what makes within-app window switches follow focus.
    #[cfg(target_os = "linux")]
    fn gnome_follow_focus(&mut self, frontmost: Option<&str>, should_capture: bool) {
        if !should_capture || !self.capture_ctx.is_gnome_dynamic() {
            return;
        }
        let Some(bundle) = frontmost else { return };
        let Some(focus) = crate::capture::focus::snapshot() else {
            return;
        };
        // The frontmost target and the focus snapshot are both derived from the focus provider;
        // guard against a transient mismatch so we never bind one app to another's window.
        if !focus.app_id.eq_ignore_ascii_case(bundle) {
            return;
        }
        // The focus provider gives the exact focused window-id; without it we can't bind (e.g.
        // no window focused, or the focus extension predates window-id reporting) — skip.
        let Some(window_id) = focus.window_id else {
            return;
        };
        if let Err(e) = self
            .capture_ctx
            .gnome_ensure_focused_window(bundle, window_id)
        {
            // Surfaced at WARN (not DEBUG): a bind failure means this app won't be captured.
            // gnome_ensure_focused_window de-duplicates by window-id, so this fires at most once
            // per focused window rather than every poll.
            warn!("GNOME follow-focus bind for '{}' failed: {}", bundle, e);
        }
    }

    async fn apply_pending_app_switch(&mut self) {
        let Some(pending) = self.pending_app_switch.take() else {
            return;
        };

        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target =
            self.desired_video_target_for_frontmost(frontmost_app.as_deref(), should_capture);
        if desired_target != pending.target_app {
            info!(
                "Skipping stale active capture switch to {:?}; current desired target is {:?}",
                pending.target_app, desired_target
            );
            self.schedule_app_switch(desired_target.clone());
            self.update_capture_enabled(should_capture, desired_target.as_deref());
            return;
        }

        let target_app = desired_target;

        // GNOME Wayland follow-focus: bind/re-point the target app's capture to its focused
        // window before activating it, so a freshly-focused (or just-launched) target app gets
        // its scene lazily instead of via the process restart below.
        #[cfg(target_os = "linux")]
        self.gnome_follow_focus(frontmost_app.as_deref(), should_capture);

        // SCK sources only work when created before the OBS context's first
        // recording. If a tracked app wasn't running at startup, it has no
        // scene. The only reliable fix is to restart the process so all
        // currently-running apps get scenes in a fresh OBS context. GNOME dynamic capture
        // binds late-appearing apps lazily (see gnome_follow_focus), so it never restarts.
        if let Some(app) = target_app.as_deref() {
            if self.capture_ctx.needs_scene_for_app(app) && !self.capture_ctx.is_gnome_dynamic() {
                // Windows: this restart has NO backoff, and setup_capture in the fresh process
                // resolves the app's window to create its scene — for a window-less app that
                // fails again, and the loop restarts unboundedly (PDOOM-1274: part of Martin's
                // 40 restarts/day under Siemens NX). Probe first and SKIP while window-less,
                // leaving the pending switch parked so later ticks retry; once a window
                // appears the probe passes and the restart below proceeds (and is then
                // legitimate: it creates the missing scene). macOS/Linux: unchanged.
                #[cfg(target_os = "windows")]
                if self.needs_scene_restart_blocked_window_less(app) {
                    // Re-park to retry ~1s later. Reusing `pending` verbatim would keep its
                    // original, now-elapsed `scheduled_at`, making the pending-switch select arm
                    // (`sleep_until`) instantly ready on every loop iteration — a 100%-CPU spin
                    // (thousands of frontmost queries/sec) for the whole window-less episode.
                    // Bump the deadline to the probe cadence so it retries at ~1s instead.
                    self.pending_app_switch = Some(PendingAppSwitch {
                        target_app: target_app.clone(),
                        scheduled_at: Instant::now() + NEEDS_SCENE_PROBE_MIN_GAP,
                    });
                    // The frontmost app can't be captured yet; without pausing, recording keeps
                    // running against the PREVIOUS app's scene — wrong content for the whole
                    // episode (keylog is already gated off, but the video is not). Pause instead.
                    // Resume happens when the window appears (the restart below then fires) or the
                    // user switches to a capturable app (that switch schedules a watchdog that
                    // resumes on Ok(true)).
                    self.pause_for_dead_capture(app);
                    self.update_capture_enabled(should_capture, target_app.as_deref());
                    return;
                }
                // Windows: backoff-gate the restart itself. The probe above passes on any
                // bindable window, including a PERMISSIVE candidate that may be transient (a
                // modal dialog, a toolwindow-styled popup) — if it closes during the seconds
                // the restart takes, the fresh process's setup_capture finds nothing, the app
                // parks window-less again, and the next qualifying flash would restart again:
                // one full process restart per flash, unbounded (adversarial review of PR
                // #141; strict candidates are long-lived main windows, so pre-#141 this
                // couldn't repeat fast). The shared backoff (15s doubling to 15min) caps the
                // storm; on defer, park exactly like the window-less skip and retry.
                #[cfg(target_os = "windows")]
                if !restart_allowed_with_backoff() {
                    warn!(
                        "App '{}' needs a scene-creating restart but the restart backoff \
                         deferred it; parking the switch to retry",
                        app
                    );
                    self.pending_app_switch = Some(PendingAppSwitch {
                        target_app: target_app.clone(),
                        scheduled_at: Instant::now() + NEEDS_SCENE_PROBE_MIN_GAP,
                    });
                    self.pause_for_dead_capture(app);
                    self.update_capture_enabled(should_capture, target_app.as_deref());
                    return;
                }
                // Signing in opens the browser. If that is a tracked app without a scene,
                // restarting now would kill the sign-in (PDOOM-2050), so wait until it is over.
                // Windows waits in the backoff check above.
                #[cfg(not(target_os = "windows"))]
                if crate::auth::sign_in_in_progress() {
                    self.pending_app_switch = Some(PendingAppSwitch {
                        target_app: target_app.clone(),
                        scheduled_at: Instant::now() + Duration::from_secs(1),
                    });
                    #[cfg(all(target_os = "macos", not(no_tray)))]
                    {
                        self.pause_for_dead_capture(app);
                        self.update_capture_enabled(should_capture, target_app.as_deref());
                    }
                    // Linux has no such pause. Treat the app like an untracked one instead, or
                    // the video keeps showing the previous app.
                    #[cfg(not(all(target_os = "macos", not(no_tray))))]
                    {
                        if let Err(e) = self.capture_ctx.switch_active_app_capture(None) {
                            warn!("Failed to blank the capture during the sign-in: {}", e);
                        }
                        self.update_capture_enabled(false, None);
                    }
                    return;
                }
                info!(
                    "App '{}' wasn't running at startup — restarting to create its capture source",
                    app
                );
                self.stop_recording().await.ok();
                restart_process();
            }
        }

        match self
            .capture_ctx
            .switch_active_app_capture(target_app.as_deref())
        {
            Ok(switched) => {
                if switched {
                    info!("Applied active capture switch to {:?}", target_app);
                }
                self.invalidate_black_memory_after_switch(target_app.as_deref());
                // A switch actually completed, so no window-less episode is parked anymore. Clear
                // the once-per-episode warning latch; it is otherwise only reset when the SAME
                // app's window returns, so an episode that ends by switching away would silence
                // the log for the next one (PDOOM-1274).
                #[cfg(target_os = "windows")]
                {
                    self.needs_scene_no_window_warned = None;
                }
                if let Some(app) = target_app.as_deref() {
                    self.schedule_capture_watchdog(app, 0);
                } else {
                    // Switching to a blank/untracked target: a dead-capture pause was tied to the
                    // PREVIOUS (dead) app, and switching to None schedules no watchdog to carry the
                    // auto-resume — so a lingering pause would strand the whole session (video +
                    // keylog off, silently) until the user happened back onto a tracked app. We are
                    // no longer showing the dead source, so release the pause here and let the
                    // normal untracked-blank state govern (PDOOM-1274 macOS review: Hold-arm pause
                    // + this pre-existing "None target clears the watchdog" path could deadlock the
                    // only resume route). Applies on Windows too (PauseOnly pause + untracked switch).
                    if self.capture_dead_paused {
                        self.resume_recording();
                        if !self.is_paused {
                            self.capture_dead_paused = false;
                            self.last_recorded_action_time = Instant::now();
                        }
                    }
                    self.clear_capture_watchdog();
                }
                self.update_capture_enabled(should_capture, target_app.as_deref());
                self.rearm_capture_recovery_if_needed(should_capture, target_app.as_deref());
            }
            Err(e) => {
                error!(
                    "Failed to apply active capture switch to {:?}: {}",
                    target_app, e
                );
                self.update_capture_enabled(should_capture, target_app.as_deref());
                self.send_status_force(EngineStatus::Error(format!(
                    "Capture source switch failed: {}",
                    e
                )));
            }
        }
    }

    /// Windows: whether the needs-scene process restart in `apply_pending_app_switch` must be
    /// skipped because `app` currently has no capturable window (restarting cannot conjure one
    /// — the fresh process would fail scene creation and restart again, unbounded, PDOOM-1274).
    /// The underlying window enumeration is throttled through `needs_scene_window_probe`
    /// (~1s per app) because the pending-switch path re-runs every ~100ms poll tick while the
    /// switch stays parked. Warns once per window-less episode, per app.
    #[cfg(target_os = "windows")]
    fn needs_scene_restart_blocked_window_less(&mut self, app: &str) -> bool {
        let now = Instant::now();
        let window_less = match cached_window_probe_verdict(
            &self.needs_scene_window_probe,
            app,
            now,
            NEEDS_SCENE_PROBE_MIN_GAP,
        ) {
            Some(verdict) => verdict,
            None => {
                // STRICT windows only: scene creation in the fresh process is strict-only
                // (permissive obs_ids don't work at creation, see find_window_obs_id_for_app),
                // so a restart for a permissive-only app would fail to create the scene and
                // burn a restart for nothing. Such an app parks + pauses here until a strict
                // window appears.
                let verdict = !self.capture_ctx.active_app_has_strict_window(app);
                self.needs_scene_window_probe = Some((app.to_string(), now, verdict));
                verdict
            }
        };
        if window_less {
            if self.needs_scene_no_window_warned.as_deref() != Some(app) {
                warn!(
                    "App '{}' needs a capture scene but has no strict-capturable window; \
                     skipping the scene-creating restart until one appears (PDOOM-1274)",
                    app
                );
                self.needs_scene_no_window_warned = Some(app.to_string());
            }
        } else if self.needs_scene_no_window_warned.as_deref() == Some(app) {
            // Window is back: re-arm the once-per-episode warning for a future recurrence.
            self.needs_scene_no_window_warned = None;
        }
        window_less
    }

    /// macOS + Windows: recover an active capture source that has been dead too long by
    /// restarting for a fresh OBS context — the only thing that reliably rebinds a wedged
    /// capture stack. On macOS that is a wedged ScreenCaptureKit source (an in-place
    /// `obs_source_update` or same-context recreate does not cure it; the screen-unlock and
    /// `needs_scene_for_app` paths restart for the same reason); in the field a source that
    /// came up not-ready (0-dim) after a monitor-connect display flap stayed dead, dropping
    /// input, until a MANUAL crowd-cast restart cured it. On Windows the same failure shape
    /// exists in the WGC/D3D stack: a 2026-07-23 idle-resume left window capture never-ready
    /// for 21 hours (35k+ in-place refreshes, none helped, recordings were black) while a
    /// fresh process captured the very same window immediately.
    ///
    /// All state is PER-APP (keyed to the active app), so a *partial* wedge — one app dead
    /// while others record fine — still restarts once and alerts for the broken app, and a
    /// *different* app working never resets it (the bug that caused the restart loop: a working
    /// app's Ok(true) used to wipe the global "already tried" state). One restart per app: the
    /// per-app marker survives the restart, so if the fresh process is still dead for the same
    /// app we treat it as an OS-level wedge, alert once, and hold — no more restarts for that
    /// app until ITS source recovers. macOS adds one step before the alert: restart replayd and
    /// the process once more, at most once an hour (see [`reset_replayd`]).
    ///
    /// Returns true if it handled the tick (restart deferred / alert / hold). On an actual
    /// restart the process is replaced (exec on macOS, spawn+exit on Windows) and this never
    /// returns.
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    async fn maybe_escalate_dead_source(
        &mut self,
        watchdog: &PendingCaptureWatchdog,
        surface_failure: bool,
    ) -> bool {
        // How long an app's source must be continuously dead before we act.
        const ESCALATE_AFTER: Duration = Duration::from_secs(12);

        let app = watchdog.expected_app.clone();
        let now = Instant::now();
        // Windows: probe whether the app has ANY capturable window right now. A window-less
        // app (Siemens NX opening an in-app tool window enumerates zero top-level windows,
        // PDOOM-1274) is exempt from every restart path — a fresh process cannot conjure a
        // window — and instead pauses recording after DEAD_PAUSE_AFTER. macOS/Linux have no
        // window-less failure shape, so they always pass false.
        //
        // An app with no capture scene yet has no source at all, and the needs-scene path owns
        // it: that path only restarts once a STRICT window exists (scene creation binds nothing
        // else). Ask the same question here (PDOOM-1977); asking "any bindable window" let a
        // permissive-only window (a splash, a tool window) through, so this ladder restarted
        // 12s after the needs-scene path had declined to.
        #[cfg(target_os = "windows")]
        let window_less = match ladder_window_probe(self.capture_ctx.needs_scene_for_app(&app)) {
            LadderWindowProbe::Strict => self.needs_scene_restart_blocked_window_less(&app),
            LadderWindowProbe::Bindable => !self.capture_ctx.active_app_has_capturable_window(&app),
        };
        #[cfg(not(target_os = "windows"))]
        let window_less = false;

        // Per-app dead clock: starts when THIS app first fails a readiness check, cleared only
        // when THIS app becomes ready (the Ok(true) arm). Untouched by other apps.
        //
        // While the app is WINDOW-LESS the clock is clamped to DEAD_PAUSE_AFTER: a window-less
        // span is not evidence of a wedge (there was nothing to bind), so it must not count
        // toward ESCALATE_AFTER. Without the clamp, the tick where a bindable window finally
        // appears would see dead_for already past the escalation threshold and fire a Restart
        // (or, post-restart, the "restart your machine" alert) BEFORE the refresh on that very
        // tick could bind the new window in-place — a deterministic false escalation for any
        // window-less episode ≥ 12s (adversarial review of PR #141). Clamped, not cleared:
        // PauseOnly's own >= DEAD_PAUSE_AFTER threshold must keep holding through the episode.
        let dead_since = *self.capture_dead_since.entry(app.clone()).or_insert(now);
        let mut dead_for = now.saturating_duration_since(dead_since);
        if window_less && dead_for > DEAD_PAUSE_AFTER {
            if let Some(clamped) = now.checked_sub(DEAD_PAUSE_AFTER) {
                self.capture_dead_since.insert(app.clone(), clamped);
            }
            dead_for = DEAD_PAUSE_AFTER;
        }

        // "Already restarted for this app" is the mere PRESENCE of its marker — it persists
        // until this app's OWN source recovers (Ok(true) clears it), not a time window. An
        // earlier cut aged this out after 180s, which re-restarted a continuously-dead app
        // every few minutes (caught dogfooding: Firefox restarted twice under a persistent
        // wedge). The read layer prunes markers older than 1h purely as an orphan guard, so a
        // marathon wedge re-restarts at most hourly — otherwise it's one restart per wedge.
        let already_restarted = capture_dead_restart_age(&app).is_some();
        let already_alerted = self.capture_alerted_apps.contains(&app);
        // Precondition: a live, unpaused session. Deliberately NOT `any_source_ever_ready` —
        // "no sources" must self-heal even from a dead-at-startup process (an unlock-restart
        // landing mid display-churn); the restart→alert→hold ladder is the loop guard.
        let action = dead_source_action(
            dead_for,
            surface_failure,
            ESCALATE_AFTER,
            window_less,
            already_restarted,
            already_alerted,
        );
        // Windows (#137): refine the per-app decision with what is known about the bound
        // WINDOW, so one never-delivering dialog no longer reaches the reboot prompt (see
        // refine_dead_action_for_window). macOS: no refinement, decision unchanged.
        #[cfg(target_os = "windows")]
        let (action, dead_window, moved_off_uncapturable) = self.refine_dead_action_windows(
            &app,
            action,
            surface_failure && !window_less,
            now,
            ESCALATE_AFTER,
            already_alerted,
        );
        // PDOOM-1977: the capture moved off a window this process cannot capture, to one of the
        // app's capturable windows. The dead time belongs to the window we left, so restart the
        // clock, and skip this tick's refresh (it would only re-bind the window just bound).
        #[cfg(target_os = "windows")]
        if moved_off_uncapturable {
            self.capture_dead_since.remove(&app);
            return true;
        }

        match action {
            DeadSourceAction::Wait => false,
            // Window-less app: pause instead of recording black (PDOOM-1274). Return false so
            // the caller falls through to refresh_active_capture_source — the refresh keeps the
            // 1.5s readiness probe alive (its NoCapturableWindow error re-schedules the
            // watchdog, see run_capture_watchdog), which is what auto-resumes us on recovery.
            DeadSourceAction::PauseOnly => {
                self.pause_for_dead_capture(&app);
                false
            }
            // Already restarted AND alerted for this app — sit tight; only ITS own recovery
            // (Ok(true)) clears the state and re-arms. The ladder is exhausted, so also stop
            // recording black while we hold (PDOOM-913 part A); after the pause,
            // surface_failure goes false on later ticks → Wait → falls through to the refresh,
            // which keeps the readiness probe alive — expected.
            DeadSourceAction::Hold => {
                self.pause_for_dead_capture(&app);
                true
            }
            // macOS, before the restart-your-Mac alert: restart replayd (macOS screen capture
            // service) and this process, at most once an hour. The app's marker is renewed, so a
            // fresh process still dead for this app comes back to Alert and, with replayd already
            // restarted, alerts. Not marked alerted here, so a deferred restart is retried.
            DeadSourceAction::Alert if replayd_reset_due() => {
                if restart_allowed_with_backoff() {
                    error!(
                        "Capture source for '{}' still dead after an automatic restart; \
                         restarting replayd (macOS screen capture service) and this process \
                         before prompting for a machine restart",
                        app
                    );
                    note_capture_dead_restart(&app);
                    self.input_backend.stop();
                    self.stop_recording().await.ok();
                    reset_replayd();
                    restart_process(); // replaces the process — never returns
                }
                warn!(
                    "Capture source for '{}' still dead after an automatic restart; replayd \
                     restart deferred by backoff, will retry",
                    app
                );
                true
            }
            DeadSourceAction::Alert => {
                self.capture_alerted_apps.insert(app.clone());
                error!(
                    "Capture source for '{}' still dead after an automatic restart — likely a \
                     system-level wedge; prompting for a machine restart",
                    app
                );
                #[cfg(target_os = "macos")]
                {
                    extern "C" {
                        fn show_restart_mac_alert();
                    }
                    unsafe {
                        show_restart_mac_alert();
                    }
                }
                #[cfg(target_os = "windows")]
                crate::ui::show_capture_stuck_notification();
                true
            }
            DeadSourceAction::Restart => {
                // First failure for this app: restart for a fresh context, if the shared backoff
                // allows. Stamp the per-app marker FIRST so the fresh process knows we tried.
                if restart_allowed_with_backoff() {
                    warn!(
                        "Active capture source for '{}' dead for {}s; restarting for a fresh capture context",
                        app,
                        dead_for.as_secs()
                    );
                    note_capture_dead_restart(&app);
                    // Windows (#137): also remember WHICH window we restarted for (24h), so
                    // the fresh process can tell it was already dead before the restart.
                    #[cfg(target_os = "windows")]
                    if let Some(identity) = dead_window.as_deref() {
                        let now_secs = crate::capture::dead_windows::unix_now_secs();
                        let evidence = &mut self.dead_window_evidence;
                        if evidence.records().insert(
                            crate::capture::dead_windows::RecordKind::Restarted,
                            identity,
                            now_secs,
                        ) {
                            evidence.store_records();
                        }
                    }
                    self.input_backend.stop();
                    self.stop_recording().await.ok();
                    restart_process(); // replaces the process — never returns
                }
                warn!(
                    "Capture source for '{}' dead for {}s but restart deferred by backoff; will retry",
                    app,
                    dead_for.as_secs()
                );
                true
            }
        }
    }

    /// Windows (#137): gather the bound window's facts, apply `refine_dead_action_for_window`,
    /// and do the refinement's own bookkeeping. Returns the refined action plus the bound
    /// window's identity (the Restart arm records it). `track` is "preconditions met and the
    /// app has a window": only then does a dead tick count as a window staying dead. The third
    /// value is true when the capture was moved off a window this process cannot capture
    /// (PDOOM-1977): the tick is handled, nothing else is to be done.
    ///
    /// Side effects, all window-scoped: one rate-limited diagnostic line per dead-with-window
    /// episode; on a downgraded Alert, the identity is remembered as uncapturable (24h) and the
    /// "can't record this window" notification is shown at most once per identity per day.
    /// A downgraded Alert deliberately does NOT enter `capture_alerted_apps`, so a later real
    /// stack-wide wedge of the same app can still alert.
    #[cfg(target_os = "windows")]
    fn refine_dead_action_windows(
        &mut self,
        app: &str,
        action: DeadSourceAction,
        track: bool,
        now: Instant,
        stay_dead_after: Duration,
        already_alerted: bool,
    ) -> (DeadSourceAction, Option<String>, bool) {
        use crate::capture::dead_windows::{identity_of, unix_now_secs, RecordKind};

        let Some((hwnd, obs_id)) = self.capture_ctx.active_bound_window() else {
            self.dead_window_evidence.bound_track = None;
            return (action, None, false);
        };
        let identity = identity_of(&obs_id);
        let evidence = &mut self.dead_window_evidence;
        if !track {
            evidence.bound_track = None;
            return (action, Some(identity), false);
        }
        evidence.note_dead_tick(&identity, now, stay_dead_after);

        if !matches!(
            action,
            DeadSourceAction::Restart | DeadSourceAction::Alert | DeadSourceAction::Hold
        ) {
            return (action, Some(identity), false);
        }

        // One diagnostic line per dead-with-window episode (per identity, reset when any
        // source is ready), at most one per minute, so the remaining WGC-level reason a titled
        // visible window never delivers frames can be found from shipped logs.
        let diag_due = !evidence.diag_logged.contains(&identity)
            && evidence
                .last_diag_at
                .is_none_or(|at| now.saturating_duration_since(at) >= DEAD_WINDOW_DIAG_MIN_GAP);
        if diag_due {
            evidence.diag_logged.insert(identity.clone());
            evidence.last_diag_at = Some(now);
            warn!(
                "Dead-window diagnostic for '{}': {} identity={:?}",
                app,
                crate::capture::win_enum::describe_bound_window(hwnd),
                identity
            );
        }

        if action == DeadSourceAction::Hold {
            return (action, Some(identity), false);
        }

        let now_secs = unix_now_secs();
        // Stack-wide signature: THIS window and a different one have each stayed bound and
        // dead for the threshold with no source ready in between. Requiring this window too
        // keeps a single not-ready tick right after a re-point (follow-focus moving from the
        // dead dialog back to the healthy main window) from reading as a second dead window.
        let window_stayed_dead = evidence.dead_since_ready.contains(&identity);
        let other_window_dead =
            window_stayed_dead && evidence.dead_since_ready.iter().any(|id| *id != identity);
        let ready_this_process = evidence.ready_this_process;
        let records = evidence.records();
        let facts = DeadWindowFacts {
            restarted_before: records.has(RecordKind::Restarted, &identity, now_secs),
            known_uncapturable: records.has(RecordKind::Uncapturable, &identity, now_secs),
            owned: crate::capture::win_enum::window_owner(hwnd) != 0,
            ready_this_process,
            other_window_dead,
            window_stayed_dead,
            already_alerted,
            uncapturable_this_process: self.capture_ctx.window_known_uncapturable(hwnd),
            other_window_ready: self.capture_ctx.app_had_other_ready_window(app, hwnd),
            window_ready_before: self.capture_ctx.window_was_ready(app, hwnd),
        };
        let refined = refine_dead_action_for_window(&action, facts);

        // PDOOM-1977: a window this process cannot capture. Remember it (handle + class, not
        // the title NX churns) so follow-focus never re-points onto it again, and move the
        // capture to a capturable window of the app right away: the app keeps being recorded,
        // with no restart, no pause and no notification. Only when the app has no such window
        // does the PauseOnly below stand.
        if refined == DeadSourceAction::PauseOnly && window_uncapturable_here(&facts) {
            if !facts.uncapturable_this_process {
                self.capture_ctx.judge_window_uncapturable(
                    hwnd,
                    "an owned window that stayed dead while another window of the app \
                     captured fine in this process",
                );
            }
            if self.capture_ctx.fall_back_from_uncapturable_window() {
                return (DeadSourceAction::Wait, Some(identity), true);
            }
        }

        if refined == DeadSourceAction::Wait {
            // Only just bound: the app's dead clock belongs to the previous window.
            debug!(
                "Capture source for '{}' not ready on just-bound window {:?}; giving it its own \
                 threshold before escalating (#137)",
                app, identity
            );
        } else if refined != action {
            if !evidence.downgrade_logged.contains(&identity) {
                evidence.downgrade_logged.insert(identity.clone());
                warn!(
                    "Capture source for '{}' is dead on window {:?}, but this looks like that \
                     one window, not the capture stack ({:?}); {:?} instead of {:?} (#137)",
                    app, identity, facts, refined, action
                );
            }
            if refined == DeadSourceAction::PauseOnly {
                let records = evidence.records();
                let newly_uncapturable =
                    records.insert(RecordKind::Uncapturable, &identity, now_secs);
                let notify = records.insert(RecordKind::Notified, &identity, now_secs);
                if newly_uncapturable || notify {
                    evidence.store_records();
                }
                if notify {
                    crate::ui::show_window_uncapturable_notification();
                }
            }
        }
        (refined, Some(identity), false)
    }

    /// Pause recording (video + keylog, the idle-pause machinery) because the active capture
    /// source is dead/window-less — every frame recorded meanwhile is black (PDOOM-1274/913).
    /// Sets `capture_dead_paused` (NOT `idle_paused`: `resume_from_idle` keys on `idle_paused`,
    /// and user input must not resume this pause — only the watchdog seeing the source ready
    /// again does). No-op when there is no session or we are already paused (an idle/user pause
    /// stays owned by its initiator).
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    fn pause_for_dead_capture(&mut self, app: &str) {
        if self.current_session.is_none() || self.is_paused {
            return;
        }
        warn!(
            "Capture source for '{}' is dead/window-less; pausing recording instead of \
             recording black — PDOOM-1274/913",
            app
        );
        // Window-less telemetry (Windows; None elsewhere): describe the app's raw windows and
        // the current foreground window, so a participant's shipped logs answer the "what shape
        // is the uncapturable window" question passively — no diagnostic session needed. Once
        // per pause episode by construction (this fn no-ops while already paused).
        if let Some(diag) = self.capture_ctx.windowless_diagnostic(app) {
            warn!("Window-less diagnostic for '{}': {}", app, diag);
        }
        // Set the flag BEFORE pausing, mirroring how the idle path sets `idle_paused` first:
        // `pause_recording` and the resume paths read it to attribute the pause to the
        // dead-capture machinery (auto-resume eligibility; see `capture_dead_paused`).
        self.capture_dead_paused = true;
        if !self.pause_recording() {
            // The pause did not take (PDOOM-1450). A dead/window-less source encodes no new
            // frame, which is exactly the condition obs_output_pause() rejects, so this path is
            // especially prone to it. We are still recording (black) but the keylog stays
            // aligned; drop the dead-capture pause claim and let the watchdog retry on its next
            // tick, by which point a frame has usually passed and the pause is accepted.
            warn!("Dead-capture pause did not take; will retry on the next watchdog tick");
            self.capture_dead_paused = false;
        }
    }

    /// Forget that `app` has ever shown content, after a switch that may have restarted its
    /// ScreenCaptureKit stream (idle-source parking, PDOOM-1421).
    ///
    /// The black-output ladder only escalates while `!content_seen_since_sources_built`, and
    /// `blind_content_seen` is otherwise cleared only on a full source rebuild. A source we park
    /// and unpark is never rebuilt, so without this it stays remembered as healthy and a stream
    /// that comes back black would get no second opinion, no self-restart and no prompt — the
    /// watchdog would sleep through exactly the regression it exists to catch.
    ///
    /// Deliberately unconditional on whether an unpark actually happened: re-arming a key that
    /// was already live only costs one probe, while missing one costs silent data loss.
    fn invalidate_black_memory_after_switch(&mut self, app: Option<&str>) {
        // Body gated, signature not, so the two call sites need no cfg of their own
        // (`blind_content_seen` only exists on macOS tray builds).
        #[cfg(all(target_os = "macos", not(no_tray)))]
        {
            if !self.capture_ctx.parks_idle_sources() {
                return;
            }
            if let Some(app) = app {
                // Forget that it worked, and drop any stale black clock so the 10s threshold is
                // measured from the next reading rather than from before the disturbance.
                let seen = self.blind_content_seen.remove(app);
                let clock = self.blind_since.remove(app).is_some();
                if seen || clock {
                    debug!(
                        "Re-armed black-output detection for '{}' (its stream may have restarted)",
                        app
                    );
                }
                // Deliberately NOT clearing `blind_alerted_keys` / `blind_restarted_keys`, even
                // though the healthy-reading path above clears them alongside these two. Those
                // two record what remediation this app has already had. Resetting them on every
                // app switch would let a genuinely wedged app loop restart → switch → restart
                // and never reach the reboot prompt at the top of the ladder. Re-arming
                // *detection* is the goal here; forgetting the *response* is not.
            }
        }
        #[cfg(not(all(target_os = "macos", not(no_tray))))]
        let _ = app;
    }

    /// The black-output ladder (PDOOM-1298): recover from a capture source that is producing
    /// BLACK frames at valid dimensions.
    ///
    /// WHY this exists alongside the dead-source watchdog: that watchdog's readiness test is
    /// `width > 0 && height > 0`, which a black-but-alive SCK source passes forever. Sources
    /// created at a transitional moment (an app that just launched, a display-change/unlock
    /// restart) came up black for GPU-heavy apps and recorded hours of silent black video,
    /// with every existing health check green. A process restart against the settled app
    /// captures fine, so this reuses the same restart→alert→hold ladder, driven by the
    /// composited-output blackness probe instead of by source dimensions.
    ///
    /// Nothing here is allowed to act unless the user is demonstrably working through it
    /// (see [`blind_gates_met`]) — an unattended machine showing a black screen is not a bug.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    async fn check_output_blindness(&mut self) {
        /// Throttle for the Hold-state warning (an already-restarted, already-alerted wedge
        /// keeps sampling black; log it occasionally, not every 2s).
        const BLIND_HOLD_WARN_EVERY: Duration = Duration::from_secs(300);
        /// Throttle for the routine "here is what the probe is reading" line. Cheap enough
        /// to leave on in shipped builds, which is the point: it is the only way to build a
        /// real-world distribution of `pct_black` for sessions that never escalate.
        const BLIND_OBSERVE_LOG_EVERY: Duration = Duration::from_secs(300);

        let Some((pct_black, seq)) = crate::capture::black_probe::output_black_stats() else {
            return;
        };
        // Only ever count a sample once: if the video thread stalls, the last reading must
        // not keep accumulating as if it were fresh evidence.
        if seq == self.last_black_probe_seq {
            return;
        }
        self.last_black_probe_seq = seq;

        let key = self
            .active_video_target()
            .unwrap_or(BLIND_DISPLAY_KEY)
            .to_string();
        let marker_key = format!("black:{key}");
        let now = Instant::now();

        // Routine visibility: without this, only already-escalated outliers ever reach a
        // participant's log file and there is no field data to retune the thresholds with.
        if self
            .last_blind_observe_log
            .is_none_or(|t| t.elapsed() >= BLIND_OBSERVE_LOG_EVERY)
        {
            self.last_blind_observe_log = Some(now);
            // info!, not debug!: the default shipped log filter drops debug, and the whole
            // point of this line is building a field distribution from participant logs.
            info!(
                "black probe: output {:.1}% black for '{}' (escalation threshold {:.0}%)",
                pct_black * 100.0,
                key,
                BLACK_PCT_MIN * 100.0
            );
        }

        if pct_black < BLACK_PCT_MIN {
            // Real content is reaching the output — this key is healthy. Clear its blind
            // clock, its alert/restart de-dupes and its restart marker (the marker may have
            // been written by the PREVIOUS process just before the recovery restart, which
            // is why a first healthy sample counts even with no clock to clear).
            let was_blind = self.blind_since.remove(&key).is_some();
            let first_healthy = self.blind_content_seen.insert(key.clone());
            if was_blind || first_healthy {
                self.blind_alerted_keys.remove(&key);
                self.blind_restarted_keys.remove(&key);
                self.blind_probe_standdown.remove(&key);
                clear_capture_dead_restart(&marker_key);
                clear_capture_dead_restart(&format!("alerted:{marker_key}"));
            }
            if was_blind {
                info!(
                    "Capture content recovered for '{}' — output no longer black ({:.1}%)",
                    key,
                    pct_black * 100.0
                );
            }
            return;
        }

        let gates = blind_gates_met(
            self.current_session.is_some(),
            self.is_paused,
            self.capture_enabled,
            self.last_recorded_action_time.elapsed(),
            unsafe { crate::ui::tray_ffi::tray_screen_is_locked() },
            self.blind_content_seen.contains(&key),
        );

        // Standing down after a confirmed genuinely-black screen: don't charge the clock,
        // don't probe again yet. Expired entries are dropped so the ladder re-arms.
        if let Some(until) = self.blind_probe_standdown.get(&key) {
            if now < *until {
                self.blind_since.remove(&key);
                return;
            }
            self.blind_probe_standdown.remove(&key);
        }

        let clock = self.blind_since.entry(key.clone()).or_insert(BlindClock {
            blind_for: Duration::ZERO,
            last_sample_at: now,
        });
        // Charge at most one sample interval, so a stretch where we weren't consuming samples
        // (gates unmet, stalled video thread) freezes the clock instead of jumping it.
        let delta = now
            .saturating_duration_since(clock.last_sample_at)
            .min(BLIND_SAMPLE_GAP_MAX);
        clock.last_sample_at = now;
        if gates {
            clock.blind_for += delta;
        }
        let blind_for = clock.blind_for;

        // "Already restarted for this key" is the presence of its `black:`-namespaced marker,
        // which survives the exec — so a fresh process that is STILL blind for the same key
        // knows not to restart again — LATCHED in-process, because the marker ages out after
        // an hour and an unfixable wedge does not (see [`blind_restart_consumed`]).
        let already_restarted = blind_restart_consumed(
            capture_dead_restart_age(&marker_key).is_some(),
            self.blind_restarted_keys.contains(&key),
        );
        if already_restarted {
            self.blind_restarted_keys.insert(key.clone());
        }
        let already_alerted = self.blind_alerted_keys.contains(&key);
        // Two deadlines, one ladder: the cheap self-heal (restart) fires fast, the modal
        // (alert) waits for the post-restart bind to have had a fair chance. Which one
        // applies is exactly "has this episode already spent its restart".
        let threshold = if already_restarted {
            BLIND_ALERT_AFTER
        } else {
            BLIND_REBIND_AFTER
        };
        // `window_less` is false here by construction: the black-output ladder only runs for a
        // source with VALID dimensions that is producing black frames (it has a window), which is
        // categorically not the window-less case, so restart stays the right cure (PDOOM-1298).
        let action = dead_source_action(
            blind_for,
            gates,
            threshold,
            false,
            already_restarted,
            already_alerted,
        );

        match action {
            // PauseOnly is unreachable here: this ladder passes `window_less = false` (a
            // black-but-alive source has a window), and only a window-less input yields
            // PauseOnly. Handled alongside Wait as a defensive no-op rather than a panic.
            DeadSourceAction::Wait | DeadSourceAction::PauseOnly => {}
            DeadSourceAction::Hold => {
                let due = self
                    .last_blind_hold_warn
                    .is_none_or(|t| t.elapsed() >= BLIND_HOLD_WARN_EVERY);
                if due {
                    self.last_blind_hold_warn = Some(now);
                    warn!(
                        "Capture output for '{}' still {:.1}% black after a restart and an alert \
                         ({}s) — holding",
                        key,
                        pct_black * 100.0,
                        blind_for.as_secs()
                    );
                }
            }
            DeadSourceAction::Alert => {
                // Same second opinion before bothering a human: if a fresh stream sees the
                // same black the recording sees, the screen is genuinely black — no popup.
                let probe_display = self.capture_ctx.active_display_uuid();
                match run_sck_probe(&key, probe_display.as_deref()) {
                    SckProbeVerdict::Black => {
                        self.blind_since.remove(&key);
                        self.blind_probe_standdown
                            .insert(key.clone(), now + BLIND_PROBE_STANDDOWN);
                        info!(
                            "Screen for '{}' is genuinely black (fresh stream agrees) — \
                             suppressing the restart-your-Mac prompt",
                            key
                        );
                        return;
                    }
                    verdict => {
                        info!(
                            "Second-opinion capture probe for '{}' before alert: {:?}",
                            key, verdict
                        );
                    }
                }
                self.blind_alerted_keys.insert(key.clone());
                error!(
                    "Capture output for '{}' is {:.1}% black after {}s and an automatic restart \
                     — likely a system-level capture wedge; prompting for a machine restart",
                    key,
                    pct_black * 100.0,
                    blind_for.as_secs()
                );
                // One user-facing prompt per process across ALL keys, AND at most about one
                // per hour across processes: the on-disk marker below survives our own
                // restarts, and its reader prunes entries older than an hour. Without it, a
                // machine that restarts on every display change would re-show the popup 180s
                // into each new process for as long as the black state persists.
                let alert_marker = format!("alerted:{marker_key}");
                if !self.blind_alert_surfaced && capture_dead_restart_age(&alert_marker).is_none()
                {
                    self.blind_alert_surfaced = true;
                    note_capture_dead_restart(&alert_marker);
                    extern "C" {
                        fn CGPreflightScreenCaptureAccess() -> bool;
                        fn show_restart_mac_alert();
                    }
                    // A revoked/never-granted Screen Recording permission produces exactly
                    // this black-forever signature, and no Mac restart will fix it — route
                    // that case to the permission prompt instead of the reboot modal.
                    if unsafe { CGPreflightScreenCaptureAccess() } {
                        unsafe { show_restart_mac_alert() };
                    } else {
                        warn!(
                            "Screen Recording permission is not granted — showing the \
                             permission notification instead of the restart-your-Mac alert"
                        );
                        crate::ui::show_permissions_missing_notification(
                            "crowd-cast does not have Screen Recording permission, so \
                             recordings are black. Open System Settings > Privacy & \
                             Security > Screen Recording and enable CrowdCast.",
                        );
                    }
                }
            }
            DeadSourceAction::Restart => {
                // Second opinion before acting: open a fresh, short-lived SCK stream for the
                // same target and compare. A fresh stream seeing CONTENT while the recording
                // is black proves the recorder's stream is wedged (restart fixes it — the
                // manually-verified cure). A fresh stream seeing the SAME black means the
                // screen genuinely shows black (an empty pure-#000 terminal): nothing is
                // broken, so mark the key as genuine content and stand down entirely. No
                // frames at all is the OS-wedge signature — restart once, then the popup's
                // "restart your Mac" advice is actually right. Probe failure = fail open,
                // proceed on the timer alone as before.
                let probe_display = self.capture_ctx.active_display_uuid();
                let verdict = run_sck_probe(&key, probe_display.as_deref());
                info!(
                    "Second-opinion capture probe for '{}': {:?} (recording {:.1}% black)",
                    key,
                    verdict,
                    pct_black * 100.0
                );
                if verdict == SckProbeVerdict::Black {
                    self.blind_since.remove(&key);
                    self.blind_probe_standdown
                        .insert(key.clone(), now + BLIND_PROBE_STANDDOWN);
                    info!(
                        "Screen for '{}' is genuinely black (fresh stream agrees) — not a \
                         capture failure; standing down for {}s",
                        key,
                        BLIND_PROBE_STANDDOWN.as_secs()
                    );
                    return;
                }
                // First blind episode for this key: restart for a fresh capture context (the
                // proven cure), if the shared backoff allows. Stamp the marker FIRST so the
                // fresh process knows we already tried.
                if restart_allowed_with_backoff() {
                    error!(
                        "Capture output for '{}' has been {:.1}% black for {}s while recording \
                         — restarting for a fresh capture context",
                        key,
                        pct_black * 100.0,
                        blind_for.as_secs()
                    );
                    note_capture_dead_restart(&marker_key);
                    self.input_backend.stop();
                    self.stop_recording().await.ok();
                    restart_process(); // replaces the process — never returns
                }
                warn!(
                    "Capture output for '{}' {:.1}% black for {}s but restart deferred by \
                     backoff; will retry",
                    key,
                    pct_black * 100.0,
                    blind_for.as_secs()
                );
            }
        }
    }

    async fn run_capture_watchdog(&mut self) {
        let Some(watchdog) = self.pending_capture_watchdog.clone() else {
            return;
        };
        // `capture_dead_paused` is the engine's OWN pause; unlike an idle/user pause it must not
        // freeze the ladder. Otherwise, if the window returns but the source is genuinely wedged
        // (the exact WGC/D3D failure #134 exists for), we would sit paused forever: the escalation
        // that cures it never runs, and the Ok(true) resume never comes. Treating our own pause as
        // "still surfacing failure" lets a window-present-but-dead source climb the restart ladder
        // out of the pause; a still-window-less source just re-hits PauseOnly (a no-op re-pause).
        let surface_failure =
            self.current_session.is_some() && (!self.is_paused || self.capture_dead_paused);

        if self.capture_ctx.active_capture_app() != Some(watchdog.expected_app.as_str()) {
            debug!(
                "Skipping stale capture watchdog for '{}' (active target is {:?})",
                watchdog.expected_app,
                self.capture_ctx.active_capture_app()
            );
            self.clear_capture_watchdog();
            self.refresh_capture_enabled_from_frontmost();
            return;
        }

        match self.capture_ctx.active_source_is_ready() {
            Ok(true) => {
                if let Ok(Some((width, height))) = self.capture_ctx.active_source_dimensions() {
                    debug!(
                        "Active capture source for '{}' is ready at {}x{}",
                        watchdog.expected_app, width, height
                    );
                }
                self.any_source_ever_ready = true;
                // THIS app's source is live again — clear only ITS per-app state (dead clock,
                // restart marker, alerted flag). Deliberately scoped to `expected_app`: a
                // different app recovering must NOT reset a still-broken app's "already tried /
                // alerted" state, or a partial wedge would restart-loop.
                #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
                {
                    self.capture_dead_since.remove(watchdog.expected_app.as_str());
                    self.capture_alerted_apps
                        .remove(watchdog.expected_app.as_str());
                    clear_capture_dead_restart(&watchdog.expected_app);
                }
                // Windows (#137): the stack works in this process, and whichever window is
                // bound is not uncapturable after all (forget its 24h records).
                #[cfg(target_os = "windows")]
                {
                    let identity = self
                        .capture_ctx
                        .active_bound_window()
                        .map(|(_, obs_id)| crate::capture::dead_windows::identity_of(&obs_id));
                    self.dead_window_evidence.on_ready(identity.as_deref());
                }
                // Auto-resume a dead-capture pause: the source is ready again, so recording is
                // no longer black. Success is read back from `is_paused` (`resume_recording`
                // keeps it set when the source prep or the OBS resume call fails, see its early
                // returns); on failure keep the watchdog armed so the next ready tick retries.
                if self.capture_dead_paused {
                    info!(
                        "Capture source for '{}' is ready again; resuming the dead-capture pause",
                        watchdog.expected_app
                    );
                    self.resume_recording();
                    if !self.is_paused {
                        self.capture_dead_paused = false;
                        // Prevent an instant idle-pause (no input was recorded while paused)…
                        self.last_recorded_action_time = Instant::now();
                        // …and re-arm segment rotation now: the input-arm re-arm in the select
                        // loop only fires on the NEXT input event, which may be a while.
                        self.reset_segment_timer();
                    } else {
                        warn!(
                            "Resume after dead-capture pause for '{}' did not stick; will retry \
                             on the next ready tick",
                            watchdog.expected_app
                        );
                        self.schedule_capture_watchdog(
                            &watchdog.expected_app,
                            watchdog.attempt + 1,
                        );
                        self.refresh_capture_enabled_from_frontmost();
                        return;
                    }
                }
                self.clear_capture_watchdog();
                self.refresh_capture_enabled_from_frontmost();
            }
            Ok(false) => {
                // Log at warn for early attempts, debug for subsequent to avoid spam.
                // The check_capture_health() alert at 180s is the backstop for
                // sources that never become ready.
                if watchdog.attempt < 3 {
                    warn!(
                        "Active capture source for '{}' is not ready yet; refreshing (attempt {})",
                        watchdog.expected_app,
                        watchdog.attempt + 1,
                    );
                } else if watchdog.attempt % 20 == 0 {
                    warn!(
                        "Active capture source for '{}' still not ready (attempt {})",
                        watchdog.expected_app,
                        watchdog.attempt + 1,
                    );
                }

                // macOS + Windows: once a source has been continuously dead long enough,
                // escalate to a fresh-context process restart (the proven cure for a wedged
                // SCK or WGC/D3D stack) — see maybe_escalate_dead_source. If it handles the
                // tick (restarted, or surfaced the restart-your-machine alert after a restart
                // didn't help), stop here.
                #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
                if self.maybe_escalate_dead_source(&watchdog, surface_failure).await {
                    self.schedule_capture_watchdog(&watchdog.expected_app, watchdog.attempt + 1);
                    self.refresh_capture_enabled_from_frontmost();
                    return;
                }

                match self.capture_ctx.refresh_active_capture_source() {
                    Ok(_) => {
                        self.schedule_capture_watchdog(
                            &watchdog.expected_app,
                            watchdog.attempt + 1,
                        );
                        self.refresh_capture_enabled_from_frontmost();
                    }
                    Err(e) => {
                        // Windows: "no capturable window" is an expected, self-healing state
                        // (PDOOM-1274), not a refresh failure. Keep the readiness probe ALIVE by
                        // re-scheduling instead of clearing — this is the primary keep-alive
                        // through a dead-capture pause (`rearm_capture_recovery_if_needed`
                        // refuses every OTHER pause; its capture_dead_paused carve-out only
                        // backstops a watchdog cleared by the stale-app path) — and skipping the
                        // Error status silences the ~1.6s EngineStatus::Error churn of a
                        // window-less period. All other refresh errors keep today's behavior.
                        #[cfg(target_os = "windows")]
                        if e.downcast_ref::<crate::capture::NoCapturableWindow>().is_some() {
                            debug!(
                                "No capturable window for '{}' yet; keeping the readiness probe \
                                 alive (attempt {})",
                                watchdog.expected_app,
                                watchdog.attempt + 1
                            );
                            self.schedule_capture_watchdog(
                                &watchdog.expected_app,
                                watchdog.attempt + 1,
                            );
                            self.refresh_capture_enabled_from_frontmost();
                            return;
                        }
                        self.clear_capture_watchdog();
                        error!(
                            "Failed to refresh active capture source for '{}': {}",
                            watchdog.expected_app, e
                        );
                        if surface_failure {
                            self.send_status_force(EngineStatus::Error(format!(
                                "Capture source refresh failed: {}",
                                e
                            )));
                        }
                        self.refresh_capture_enabled_from_frontmost();
                    }
                }
            }
            Err(e) => {
                self.clear_capture_watchdog();
                error!("Failed to inspect active capture source readiness: {}", e);
                if surface_failure {
                    self.send_status_force(EngineStatus::Error(format!(
                        "Capture source watchdog failed: {}",
                        e
                    )));
                }
                self.refresh_capture_enabled_from_frontmost();
            }
        }
    }

    fn buffered_input_event_count(&self) -> usize {
        self.buffered_non_context_event_count
    }

    fn buffer_input_event(&mut self, event: InputEvent) {
        self.event_buffer.push(event);
        self.buffered_non_context_event_count += 1;
    }

    fn clear_event_buffer(&mut self) {
        self.event_buffer.clear();
        self.buffered_non_context_event_count = 0;
    }

    fn drain_event_buffer(&mut self) -> Vec<InputEvent> {
        let events = self.event_buffer.drain();
        self.buffered_non_context_event_count = 0;
        events
    }

    fn current_context_app_id(&self, should_capture: bool) -> &str {
        match self.last_frontmost_app.as_deref() {
            Some(app_id) if should_capture => app_id,
            Some(_) => UNCAPTURED_APP_ID,
            None => UNKNOWN_APP_ID,
        }
    }

    fn current_capture_timestamp_us(&self) -> u64 {
        match self.recording_start_ns {
            Some(start_ns) => {
                self.capture_ctx
                    .get_video_frame_time()
                    .unwrap_or(start_ns)
                    .saturating_sub(start_ns)
                    / 1000
            }
            None => 0,
        }
    }

    fn push_context_event(&mut self, app_id: String, timestamp_us: u64) {
        self.event_buffer.push(InputEvent {
            timestamp_us,
            event: EventType::ContextChanged(ContextEvent {
                app_id: app_id.clone(),
            }),
        });
        self.last_emitted_context = Some(app_id);
    }

    /// Emit a metadata event describing the current recording geometry: the
    /// canvas, the encoded output, and the native size of the captured source.
    /// Emitted at the start of each segment and whenever the captured source's
    /// resolution changes (see `log_source_resolution_changes`).
    fn emit_metadata_event(&mut self, timestamp_us: u64) {
        // For full-screen display capture, the recorded resolution must be the *captured*
        // monitor — on Wayland the portal lets the user pick which output, and only the live
        // capture source knows that choice (a display probe like `get_main_display_resolution`
        // can't tell which monitor was selected, and would report e.g. the largest output).
        // Read it straight from the captured source, which carries the negotiated stream size.
        // No-op on X11 full-screen / macOS (source dims already equal the probe). Per-app
        // capture keeps `display_resolution` for now (pending the per-window framing follow-up).
        if self.config.capture.target_apps.is_empty() {
            if let Ok(Some((w, h))) = self.capture_ctx.active_source_dimensions() {
                if w > 0 && h > 0 {
                    self.display_resolution = (w, h);
                }
            }
        }
        // Multi-monitor layout (macOS): the display currently captured + the full arrangement.
        // Empty/None off the feature, so this is inert on other platforms / flag off.
        let (active_display, displays) = self.capture_ctx.capture_layout_metadata();

        // The recorded frame is the normalized envelope CANVAS whenever a multi-monitor path is
        // active — per-app follow-focus reports `displays`; full-display follow-focus (macOS with
        // the flag on, Windows always) reports via `display_capture_uses_canvas_dimensions` —
        // otherwise the raw main display. See `metadata_dimensions` for the output rule.
        let normalized_envelope =
            !displays.is_empty() || self.capture_ctx.display_capture_uses_canvas_dimensions();
        let ((dw, dh), (ow, oh)) = metadata_dimensions(
            self.display_resolution,
            self.capture_ctx.canvas_dimensions(),
            normalized_envelope,
        );
        let (sw, sh) = self
            .capture_ctx
            .active_source_dimensions()
            .ok()
            .flatten()
            .unwrap_or((0, 0));
        self.last_logged_source_dims = Some((sw, sh));
        // Track via active_display_uuid() (the same source log_source_resolution_changes compares
        // against) rather than the resolved active_display's uuid, so the re-emit change check
        // can never disagree with what was logged (e.g. a cached display no longer in the list).
        self.last_logged_active_display = self.capture_ctx.active_display_uuid();
        let utc_now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        self.event_buffer.push(InputEvent {
            timestamp_us,
            event: EventType::Metadata(MetadataEvent {
                display_width: dw,
                display_height: dh,
                display_aspect: aspect_ratio(dw, dh),
                output_width: ow,
                output_height: oh,
                output_aspect: aspect_ratio(ow, oh),
                source_width: sw,
                source_height: sh,
                source_aspect: aspect_ratio(sw, sh),
                timestamp_utc: utc_now,
                active_display,
                displays,
                platform: std::env::consts::OS.to_string(),
                capture_mode: self.capture_ctx.capture_mode().to_string(),
            }),
        });
    }

    /// Emit a fresh metadata event when the captured source's native resolution
    /// changes (app switch or window resize), so every resolution and aspect ratio
    /// seen during a recording is logged, not just the one present at segment start.
    fn log_source_resolution_changes(&mut self) {
        if self.current_session.is_none() || self.is_paused {
            return;
        }
        if self.last_source_res_check.elapsed() < SOURCE_RES_CHECK_INTERVAL {
            return;
        }
        self.last_source_res_check = Instant::now();

        let Some((w, h)) = self.capture_ctx.active_source_dimensions().ok().flatten() else {
            return;
        };
        if w == 0 || h == 0 {
            return;
        }
        // Re-emit when the source resolution changed OR the follow-focus active display changed
        // (the latter catches a switch between two same-resolution monitors, which the source-dim
        // check alone would miss).
        let dims_changed = self.last_logged_source_dims != Some((w, h));
        let display_changed = self.capture_ctx.active_display_uuid() != self.last_logged_active_display;
        if dims_changed || display_changed {
            self.emit_metadata_event(self.current_capture_timestamp_us());
        }
    }

    fn emit_context_snapshot(&mut self, should_capture: bool, timestamp_us: u64) {
        let app_id = self.current_context_app_id(should_capture).to_string();
        self.push_context_event(app_id, timestamp_us);
    }

    fn maybe_emit_context_transition(&mut self, should_capture: bool) {
        if self.current_session.is_none() {
            return;
        }

        if self.last_emitted_context.as_deref() == Some(self.current_context_app_id(should_capture))
        {
            return;
        }

        let app_id = self.current_context_app_id(should_capture).to_string();
        self.push_context_event(app_id, self.current_capture_timestamp_us());
    }

    /// Spawn background task for uploading completed segments.
    ///
    /// Uploads run concurrently (up to MAX_CONCURRENT_UPLOADS) so that one
    /// slow or failing upload does not block the entire pipeline.
    fn spawn_upload_task(
        mut upload_rx: mpsc::UnboundedReceiver<UploadMessage>,
        uploader: Uploader,
        delete_after_upload: bool,
        uploads_paused: Arc<AtomicBool>,
    ) {
        const BASE_RETRY_BACKOFF: Duration = Duration::from_secs(30);
        // Upper bound on the wait between attempts. Where segments are held until uploaded
        // there is no give-up, so this alone governs how fast a machine drains once it is back
        // online — fifteen minutes, with the jitter below spreading the reconnect burst.
        // Elsewhere the previous two-hour cap and two-hour give-up window still apply.
        const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(if HOLD_SEGMENTS_UNTIL_UPLOADED {
            15 * 60
        } else {
            2 * 60 * 60
        });
        const MAX_RETRY_WINDOW: Duration = Duration::from_secs(2 * 60 * 60);
        const UPLOAD_PAUSE_NOTIFY_THRESHOLD: usize = 50;
        const MAX_CONCURRENT_UPLOADS: usize = 3;

        tokio::spawn(async move {
            let mut retry_queue: BinaryHeap<RetryEntry> = BinaryHeap::new();
            let mut sequence: u64 = 0;
            let mut active_session_id: Option<String> = None;
            let mut upload_pause_last_notified_count = 0;

            // Semaphore limits concurrent uploads
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_UPLOADS));

            // Channel for receiving upload results from spawned tasks
            let (result_tx, mut result_rx) = mpsc::unbounded_channel::<UploadResult>();

            fn jitter_multiplier(chunk_id: &str, attempts: u32) -> f64 {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                chunk_id.hash(&mut hasher);
                attempts.hash(&mut hasher);
                let hash = hasher.finish();
                let bucket = (hash % 401) as f64;
                0.8 + (bucket / 1000.0)
            }

            fn backoff_for_attempt(attempt: u32) -> Duration {
                let exp = 1u32
                    .checked_shl(attempt.saturating_sub(1))
                    .unwrap_or(u32::MAX);
                BASE_RETRY_BACKOFF
                    .checked_mul(exp)
                    .unwrap_or(MAX_RETRY_BACKOFF)
                    .min(MAX_RETRY_BACKOFF)
            }

            /// Spawn a concurrent upload task. Acquires a semaphore permit,
            /// performs the upload, cleans up files, and sends the result back.
            fn spawn_upload(
                uploader: Uploader,
                segment: CompletedSegment,
                chunk_id: String,
                attempts: u32,
                first_failed_at: Option<Instant>,
                delete_after_upload: bool,
                semaphore: Arc<tokio::sync::Semaphore>,
                result_tx: mpsc::UnboundedSender<UploadResult>,
            ) {
                tokio::spawn(async move {
                    // Acquire a permit — blocks if MAX_CONCURRENT_UPLOADS are in flight
                    let _permit = semaphore.acquire().await.expect("semaphore closed");

                    let result = async {
                        // Checked here, after waiting for the permit: a refusal that came in
                        // meanwhile applies to every upload still in line.
                        if !crate::upload::refusal::may_try() {
                            return Err(crate::upload::refusal::UploadsHeld.into());
                        }
                        uploader.upload(&segment.chunk).await?;

                        if delete_after_upload {
                            if let Some(ref video_path) = segment.chunk.video_path {
                                if let Err(e) = tokio::fs::remove_file(video_path).await {
                                    warn!("Failed to delete video file {:?}: {}", video_path, e);
                                } else {
                                    debug!("Deleted video file: {:?}", video_path);
                                }
                            }
                            if let Err(e) = tokio::fs::remove_file(&segment.input_path).await {
                                warn!(
                                    "Failed to delete input file {:?}: {}",
                                    segment.input_path, e
                                );
                            } else {
                                debug!("Deleted input file: {:?}", segment.input_path);
                            }
                        }

                        Ok::<(), anyhow::Error>(())
                    }
                    .await;

                    let _ = result_tx.send(UploadResult {
                        chunk_id,
                        segment,
                        attempts,
                        first_failed_at: first_failed_at.unwrap_or_else(Instant::now),
                        result,
                    });
                });
            }

            loop {
                // While the server refuses the account, nothing is worth retrying before the next
                // time we may ask.
                let next_retry_at = retry_queue.peek().map(|entry| {
                    match crate::upload::refusal::held_for() {
                        Some(wait) => entry.next_attempt_at.max(Instant::now() + wait),
                        None => entry.next_attempt_at,
                    }
                });

                tokio::select! {
                    // Branch 1: New segments from the graduation buffer
                    Some(msg) = upload_rx.recv() => {
                        match msg {
                            UploadMessage::StartSession(session_id) => {
                                active_session_id = Some(session_id);
                            }
                            UploadMessage::Segment(segment) => {
                                let chunk_id = segment.chunk.chunk_id.clone();
                                let segment_session_id = segment.chunk.session_id.clone();
                                if active_session_id.as_ref() != Some(&segment_session_id) {
                                    active_session_id = Some(segment_session_id);
                                }

                                // If uploads are paused, queue the segment for later
                                if uploads_paused.load(AtomicOrdering::SeqCst) {
                                    info!("Uploads paused, queuing segment {} for later", chunk_id);
                                    let now = Instant::now();
                                    sequence = sequence.wrapping_add(1);
                                    retry_queue.push(RetryEntry {
                                        next_attempt_at: now,
                                        sequence,
                                        item: RetryItem {
                                            segment,
                                            attempts: 0,
                                            first_failed_at: now,
                                            next_attempt_at: now,
                                        },
                                    });
                                    let queued_count = retry_queue.len();
                                    // Re-arm after each threshold-sized increase while uploads
                                    // remain paused.
                                    if queued_count.saturating_sub(upload_pause_last_notified_count)
                                        >= UPLOAD_PAUSE_NOTIFY_THRESHOLD
                                    {
                                        upload_pause_last_notified_count = queued_count;
                                        warn!("{} segments waiting to upload. Resume uploads from the tray menu.", queued_count);
                                        crate::ui::notifications::show_upload_queue_warning_notification(queued_count);
                                    }
                                    continue;
                                }

                                upload_pause_last_notified_count = 0;
                                info!("Background upload starting for segment {}", chunk_id);
                                spawn_upload(
                                    uploader.clone(),
                                    segment,
                                    chunk_id,
                                    0,
                                    None,
                                    delete_after_upload,
                                    semaphore.clone(),
                                    result_tx.clone(),
                                );
                            }
                        }
                    }

                    // Branch 2: Results from completed upload tasks
                    Some(upload_result) = result_rx.recv() => {
                        let UploadResult { chunk_id, segment, attempts, first_failed_at, result } = upload_result;
                        match result {
                            Ok(()) => {
                                info!("Successfully uploaded segment {}", chunk_id);
                                remove_pending_upload(&chunk_id);
                            }
                            // The server refuses the account, not this segment. Keep it due, so
                            // it goes as soon as uploads are released, and don't count an attempt.
                            // Linux still gives up two hours after the first failure.
                            Err(e)
                                if e.is::<crate::upload::refusal::UploadsHeld>()
                                    || e.is::<crate::upload::refusal::UploadRefused>() =>
                            {
                                if let Some(refused) =
                                    e.downcast_ref::<crate::upload::refusal::UploadRefused>()
                                {
                                    error!("Segment {} not accepted: {}", chunk_id, refused);
                                    if crate::upload::refusal::record_refused(refused) {
                                        let (title, text) = refused.notification();
                                        crate::ui::notifications::show_message_notification(
                                            title, text,
                                        );
                                    }
                                }
                                let now = Instant::now();
                                sequence = sequence.wrapping_add(1);
                                retry_queue.push(RetryEntry {
                                    next_attempt_at: now,
                                    sequence,
                                    item: RetryItem {
                                        segment,
                                        attempts,
                                        first_failed_at,
                                        next_attempt_at: now,
                                    },
                                });
                            }
                            Err(e) => {
                                let attempt = attempts + 1;
                                error!(
                                    "Failed to upload segment {}: {:#} (attempt {}, retry queue: {})",
                                    chunk_id, e, attempt, retry_queue.len()
                                );
                                let mut delay = backoff_for_attempt(attempt);
                                delay = delay.mul_f64(jitter_multiplier(&chunk_id, attempt));
                                if delay > MAX_RETRY_BACKOFF {
                                    delay = MAX_RETRY_BACKOFF;
                                }
                                crate::upload::refusal::record_no_answer(delay);
                                let now = Instant::now();
                                let retry_item = RetryItem {
                                    segment,
                                    attempts: attempt,
                                    first_failed_at,
                                    next_attempt_at: now + delay,
                                };
                                sequence = sequence.wrapping_add(1);
                                retry_queue.push(RetryEntry {
                                    next_attempt_at: retry_item.next_attempt_at,
                                    sequence,
                                    item: retry_item,
                                });
                            }
                        }
                    }

                    // The account is accepted again (or the user signed in): everything that
                    // waited goes now, not after its own backoff.
                    _ = crate::upload::refusal::released() => {
                        info!("Uploads released, {} segment(s) waiting", retry_queue.len());
                        let now = Instant::now();
                        retry_queue = retry_queue
                            .into_iter()
                            .map(|mut entry| {
                                entry.next_attempt_at = now;
                                entry.item.next_attempt_at = now;
                                entry
                            })
                            .collect();
                    }

                    // Branch 3: Retry timer fires
                    _ = async {
                        if uploads_paused.load(AtomicOrdering::SeqCst) {
                            // Poll periodically so we notice when uploads resume
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            return;
                        }
                        match next_retry_at {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let now = Instant::now();
                        if uploads_paused.load(AtomicOrdering::SeqCst) {
                            continue;
                        }
                        // While refused, send a single segment to ask with.
                        let held = crate::upload::refusal::held_for();
                        if held.is_some_and(|wait| !wait.is_zero()) {
                            continue;
                        }
                        let mut allowed = if held.is_some() { 1 } else { usize::MAX };
                        while allowed > 0
                            && retry_queue.peek().map(|entry| entry.next_attempt_at <= now).unwrap_or(false)
                        {
                            let entry = retry_queue.pop().expect("retry queue peeked");
                            let mut item = entry.item;
                            let chunk_id = item.segment.chunk.chunk_id.clone();

                            // Held segments retry for as long as their files exist, so a file
                            // that vanished underneath us (Windows Storage Sense clearing Temp,
                            // a user cleanup) must not turn into a retry every 15 minutes
                            // forever (PDOOM-1473). No events file: nothing left to upload
                            // under, drop it. Video gone but events present: upload the keylog
                            // alone rather than failing on the missing video every attempt.
                            if HOLD_SEGMENTS_UNTIL_UPLOADED {
                                if !item.segment.input_path.exists() {
                                    warn!(
                                        "Dropping held segment {}: its events file {:?} is gone",
                                        chunk_id, item.segment.input_path
                                    );
                                    remove_pending_upload(&chunk_id);
                                    continue;
                                }
                                if item
                                    .segment
                                    .chunk
                                    .video_path
                                    .as_ref()
                                    .is_some_and(|p| !p.exists())
                                {
                                    warn!(
                                        "Video file for held segment {} is gone; uploading its events only",
                                        chunk_id
                                    );
                                    item.segment.chunk.video_path = None;
                                }
                            }

                            // Off macOS the previous behaviour stands: two hours after the
                            // first failure the segment is dropped from the manifest.
                            if !HOLD_SEGMENTS_UNTIL_UPLOADED
                                && now.duration_since(item.first_failed_at) >= MAX_RETRY_WINDOW
                            {
                                warn!(
                                    "Giving up on segment {} after {} attempts (retry window exceeded)",
                                    chunk_id, item.attempts
                                );
                                remove_pending_upload(&chunk_id);
                                continue;
                            }

                            allowed -= 1;
                            info!(
                                "Retrying upload for segment {} (attempt {})",
                                chunk_id,
                                item.attempts + 1
                            );

                            spawn_upload(
                                uploader.clone(),
                                item.segment,
                                chunk_id,
                                item.attempts,
                                Some(item.first_failed_at),
                                delete_after_upload,
                                semaphore.clone(),
                                result_tx.clone(),
                            );
                        }
                    }
                }
            }
        });
    }

    /// Run the engine main loop
    pub async fn run(&mut self) -> Result<()> {
        let session_id = self.config.session_id();
        info!("Sync engine starting for session: {}", session_id);

        // Spawn background upload task (must be done inside async context)
        if let Some(upload_rx) = self.upload_rx.take() {
            Self::spawn_upload_task(
                upload_rx,
                self.uploader.clone(),
                self.delete_after_upload,
                self.uploads_paused.clone(),
            );
        }

        // Ship app log files to S3 (best-effort) so participant issues can
        // be debugged without manually collecting logs. Every 5 minutes —
        // segment-upload freshness — but on our OWN timer, NOT hooked to
        // segment uploads: segments only flow while recording works, and
        // broken-capture states are exactly what the logs are for. Ticks
        // where the log didn't grow upload nothing, so the fast cadence is
        // free on idle machines. Gated on the same uploads-paused switch as
        // segment uploads; a pass skipped while paused runs on the next tick.
        if self.uploader.is_configured() {
            if let Some(shipper) = crate::upload::LogShipper::new(self.uploader.clone()) {
                info!("Log shipping to S3 enabled (5-minute cadence)");
                let paused = self.uploads_paused.clone();
                tokio::spawn(async move {
                    // Give startup (segment recovery, capture init) a head start.
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    loop {
                        let mut wait = 300;
                        if !paused.load(AtomicOrdering::SeqCst) && !shipper.run_once().await {
                            wait = crate::upload::refusal::ASK_AGAIN_SECS as u64;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                    }
                });
            }
        }

        // Take notification receiver for the main loop
        let mut notification_rx = self.notification_rx.take();

        // Ensure output directory exists
        std::fs::create_dir_all(&self.output_dir)?;

        // Start input capture (events go to a channel)
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        self.input_backend.start(input_tx.clone())?;

        // Secure-input gating (Linux: AT-SPI password-field detection). Updates
        // `secure_state` (read by the input backend) and injects Redacted markers into
        // the input stream. No-op on other platforms / when disabled.
        if self.config.security.gating_enabled {
            crate::input::secure::spawn(
                self.secure_state.clone(),
                input_tx,
                self.config.security.enable_accessibility,
            );
        }

        // Start the follow-focus provider (Linux): a background thread that tracks which
        // window is focused (the GNOME focus extension / EWMH on X11), consumed by
        // get_frontmost_app() to gate input capture by app. wlroots has no provider: it
        // records full-screen (capture-all), with no app gating.
        #[cfg(target_os = "linux")]
        crate::capture::focus::ensure_started();

        // Main polling interval
        let poll_interval = Duration::from_millis(self.config.capture.poll_interval_ms);
        let mut poll_timer = tokio::time::interval(poll_interval);

        // Broadcast initial status
        self.send_status_force(EngineStatus::Idle);

        let desired_state = self.desired_recording_state();

        match desired_state {
            PersistedRecordingState::Recording => {
                info!("Restoring recording state: {:?}", desired_state);
                if let Err(e) = self.start_recording().await {
                    error!("Failed to start recording: {}", e);
                    self.send_status_force(EngineStatus::Error(format!(
                        "Recording start failed: {}",
                        e
                    )));
                } else {
                    self.reset_segment_timer();
                }
            }
            PersistedRecordingState::Stopped | PersistedRecordingState::SignedOut => {
                info!("Recording state: {:?} (not auto-starting)", desired_state);
                if desired_state == PersistedRecordingState::SignedOut {
                    self.send_status_force(EngineStatus::SignInRequired);
                }
            }
        }

        // Windows: started while the session is locked (a restart after waking, before the user
        // unlocked). Pause, and restart at unlock so the capture is set up on the desktop
        // instead of the lock screen (PDOOM-1930).
        #[cfg(target_os = "windows")]
        if crate::crash_win::session_is_locked() == Some(true) {
            info!("Session is locked at startup; pausing until unlock, then restarting for a fresh capture");
            self.restart_on_unlock = true;
            self.handle_session_locked();
        }

        // Recover pending uploads from previous session
        if self.uploader.is_configured() {
            let mut pending = read_pending_uploads();
            // Loaded on every start, not only when files are adopted: the first start of a
            // version is what it records.
            let version_note = VersionNote::load();
            // Only when uploads delete their files is "still on disk" a proxy for "not yet
            // uploaded"; with delete_after_upload off every finished segment would be
            // re-adopted and re-uploaded on each restart.
            let adopted = if HOLD_SEGMENTS_UNTIL_UPLOADED && self.delete_after_upload {
                let known: HashSet<String> = pending.iter().map(|e| e.chunk_id.clone()).collect();
                adopt_orphaned_segments(&self.output_dir, &known, &version_note)
            } else {
                Vec::new()
            };
            if !adopted.is_empty() {
                warn!(
                    "Adopted {} orphaned segment(s) from {:?} into the upload queue (no manifest entry pointed at them)",
                    adopted.len(),
                    self.output_dir
                );
                pending.extend(adopted);
                write_pending_uploads(&pending);
            }
            if !pending.is_empty() {
                let mut recovered = 0;
                let mut cleaned = 0;
                let mut still_held = 0;
                for entry in &pending {
                    let input_exists = entry.input_path.exists();
                    if !input_exists {
                        warn!(
                            "Dropping segment {} from the upload manifest: its events file {:?} is gone",
                            entry.chunk_id, entry.input_path
                        );
                        cleaned += 1;
                        continue;
                    }

                    let video_exists = entry
                        .video_path
                        .as_ref()
                        .map(|p| p.exists())
                        .unwrap_or(true);

                    let events: Vec<InputEvent> =
                        match std::fs::read(&entry.input_path).and_then(|bytes| {
                            rmp_serde::from_slice(&bytes).map_err(|e| {
                                std::io::Error::new(std::io::ErrorKind::InvalidData, e)
                            })
                        }) {
                            Ok(events) => events,
                            Err(e) => {
                                warn!(
                                    "Failed to read events for segment {}: {}",
                                    entry.chunk_id, e
                                );
                                cleaned += 1;
                                continue;
                            }
                        };

                    let start_time_us = events.first().map(|e| e.timestamp_us).unwrap_or(0);
                    let end_time_us = events.last().map(|e| e.timestamp_us).unwrap_or(0);

                    let chunk = CompletedChunk {
                        chunk_id: entry.chunk_id.clone(),
                        session_id: entry.session_id.clone(),
                        video_path: entry.video_path.clone().filter(|_| video_exists),
                        events,
                        start_time_us,
                        end_time_us,
                        recorder_version: entry.recorder_version.clone(),
                    };

                    let segment = CompletedSegment {
                        chunk,
                        input_path: entry.input_path.clone(),
                    };

                    // A segment still inside the panic hold goes back into the upload
                    // buffer with its remaining hold time, so a panic press shortly
                    // after a restart can still retract it.
                    let age_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        .saturating_sub(entry.buffered_at_epoch_s);
                    if age_secs < UPLOAD_BUFFER_DELAY.as_secs() {
                        let buffered_at = Instant::now()
                            .checked_sub(Duration::from_secs(age_secs))
                            .unwrap_or_else(Instant::now);
                        self.upload_buffer.push_back((buffered_at, segment));
                        recovered += 1;
                        still_held += 1;
                        continue;
                    }

                    if let Err(e) = self.upload_tx.send(UploadMessage::Segment(segment)) {
                        error!(
                            "Failed to re-queue recovered segment {}: {}",
                            entry.chunk_id, e
                        );
                    } else {
                        recovered += 1;
                    }
                }

                if recovered > 0 {
                    info!(
                        "Recovered {} pending upload(s) from previous session",
                        recovered
                    );
                }
                if still_held > 0 {
                    info!(
                        "{} recovered segment(s) still inside the 10-minute panic hold — resuming their hold instead of uploading now",
                        still_held
                    );
                }
                if cleaned > 0 {
                    // Remove entries for segments we couldn't recover
                    let valid: Vec<_> = pending
                        .into_iter()
                        .filter(|e| {
                            e.input_path.exists()
                                && std::fs::read(&e.input_path)
                                    .and_then(|b| {
                                        rmp_serde::from_slice::<Vec<InputEvent>>(&b).map_err(|e| {
                                            std::io::Error::new(std::io::ErrorKind::InvalidData, e)
                                        })
                                    })
                                    .is_ok()
                        })
                        .collect();
                    write_pending_uploads(&valid);
                    info!("Cleaned {} unrecoverable segment(s) from manifest", cleaned);
                }
            }
        }

        // Wall-clock anchor for resume-from-suspend detection (Windows/Linux). Initialized after
        // all startup work (OBS install/bootstrap can take minutes on first run) so the first
        // poll tick doesn't read that as a freeze. macOS uses its restart-on-unlock path instead.
        #[cfg(not(target_os = "macos"))]
        let mut last_poll_wall = std::time::SystemTime::now();

        loop {
            tokio::select! {
                // Handle commands
                Some(cmd) = self.cmd_rx.recv() => {
                    match cmd {
                        EngineCommand::StartRecording => {
                            if let Err(e) = self.start_recording().await {
                                error!("Failed to start recording: {}", e);
                                self.send_status_force(EngineStatus::Error(format!(
                                    "Start recording failed: {}",
                                    e
                                )));
                            } else {
                                write_recording_state(PersistedRecordingState::Recording);
                                self.reset_segment_timer();
                            }
                        }
                        EngineCommand::StopRecording => {
                            // Windows: persist Stopped before stopping OBS. A stop that hangs
                            // makes the watchdog restart the process before the write below runs,
                            // and the restarted process read "recording" and started again, so
                            // the participant's Stop did nothing (PDOOM-1971).
                            #[cfg(target_os = "windows")]
                            write_recording_state(PersistedRecordingState::Stopped);
                            self.stopped_by_sign_out = false; // their own Stop counts now
                            self.stop_recording().await?;
                            write_recording_state(PersistedRecordingState::Stopped);
                            self.reset_segment_timer();
                        }
                        EngineCommand::PrepareForUpdate => {
                            info!("Preparing for update install");
                            self.stop_recording().await?;
                            self.reset_segment_timer();
                        }
                        EngineCommand::RefreshCaptureSource => {
                            if let Err(e) = self.capture_ctx.refresh_active_capture_source() {
                                error!("Failed to refresh active capture source: {}", e);
                                self.send_status_force(EngineStatus::Error(format!(
                                    "Capture source refresh failed: {}",
                                    e
                                )));
                            } else if let Some(app) =
                                self.capture_ctx.active_capture_app().map(|app| app.to_string())
                            {
                                self.schedule_capture_watchdog(&app, 0);
                                self.refresh_capture_enabled_from_frontmost();
                            } else {
                                self.clear_capture_watchdog();
                                self.refresh_capture_enabled_from_frontmost();
                            }
                        }
                        EngineCommand::ReloadTargetApps { target_apps, capture_all } => {
                            info!(
                                "Reloading target apps: capture_all={}, apps={:?}",
                                capture_all, target_apps
                            );
                            // Config is already persisted to disk by the tray before sending
                            // this command.
                            //
                            // Capture whether recording was active BEFORE stopping, so the
                            // in-place Linux reload below can resume it. (The restart path
                            // resumes via the persisted recording state, which this transient
                            // stop does not overwrite — see write_recording_state call sites.)
                            #[cfg(target_os = "linux")]
                            let was_recording = self.current_session.is_some();

                            self.stop_recording().await.ok();

                            // macOS/Windows: restart for a fresh OBS context. On macOS,
                            // ScreenCaptureKit sources only work reliably when created before
                            // the context's first recording, so a fresh process is the only
                            // dependable way to switch capture targets.
                            #[cfg(not(target_os = "linux"))]
                            restart_process();

                            // Linux: reload capture sources in the LIVE OBS context instead of
                            // restarting. restart_process() exec()s the process, which tears
                            // down the StatusNotifierItem tray with no clean SNI handoff — and
                            // the host typically won't re-render the re-registered item — so the
                            // tray icon vanishes on every settings change. OBS can swap
                            // scenes/sources within the running context, so an in-place re-setup
                            // suffices here and keeps the tray alive.
                            #[cfg(target_os = "linux")]
                            {
                                self.config.capture.target_apps = target_apps;
                                self.config.capture.capture_all = capture_all;
                                self.capture_ctx.set_single_active_app_capture(
                                    self.config.capture.single_active_app_capture,
                                );

                                // setup_capture is called WITHOUT obs_call_with_watchdog: on
                                // Wayland it drives the xdg-desktop-portal picker, which blocks
                                // on user interaction far past the 5s watchdog (whose timeout
                                // would restart_process() and defeat this fix). block_in_place
                                // keeps the async runtime healthy while it blocks. Mirrors the
                                // startup path in main.rs.
                                let reload = {
                                    let target_apps = self.config.capture.target_apps.clone();
                                    let restore_tokens =
                                        self.config.capture.restore_tokens.clone();
                                    let ctx = &mut self.capture_ctx;
                                    tokio::task::block_in_place(|| {
                                        ctx.setup_capture(&target_apps, &restore_tokens)
                                    })
                                };

                                match reload {
                                    Ok(()) => {
                                        // A freshly (re)created source must warm up again before
                                        // the capture-loss watchdog can declare it dead (Wayland
                                        // reports 0x0 until the portal negotiates).
                                        self.capture_lost = false;
                                        self.capture_loss_since = None;
                                        self.capture_was_ready = false;
                                        self.refresh_capture_enabled_from_frontmost();
                                        if was_recording {
                                            if let Err(e) = self.start_recording().await {
                                                error!(
                                                    "Failed to resume recording after capture reload: {}",
                                                    e
                                                );
                                            }
                                        }
                                        info!("Capture reloaded in place (no process restart)");
                                    }
                                    Err(e) => {
                                        error!("Failed to reload capture sources: {}", e);
                                        self.send_status_force(EngineStatus::Error(format!(
                                            "Failed to reload capture: {}",
                                            e
                                        )));
                                    }
                                }
                            }
                        }
                        EngineCommand::PauseUploads => {
                            info!("Uploads paused");
                            self.uploads_paused.store(true, AtomicOrdering::SeqCst);
                            write_uploads_paused(true);
                        }
                        EngineCommand::ResumeUploads => {
                            info!("Uploads resumed");
                            self.uploads_paused.store(false, AtomicOrdering::SeqCst);
                            write_uploads_paused(false);
                        }
                        EngineCommand::Panic => {
                            warn!("PANIC: deleting recent recordings");
                            // Purge the held segments FIRST. This touches only finished files and
                            // the manifest, while the OBS stop below can hang (the watchdog then
                            // restarts the process after 5 s). Purging after the stop would leave
                            // the last 10 minutes in the manifest for the relaunch to upload —
                            // exactly what the participant asked to delete.
                            self.purge_upload_buffer();
                            // Remember whether recording was meant to be running before the
                            // delete. A participant who pressed Stop earlier and then uses this
                            // button to clean up must stay stopped: unconditionally restarting
                            // here (and persisting Recording) turned "Delete last 10 minutes" into
                            // a start button (GitHub issue 160, PDOOM-1482). "Meant to be running"
                            // is the persisted state the Start/Stop handlers write, OR a live
                            // session: the session can be gone while the state still says
                            // recording (a failed start or rotation restart, the pre-update stop),
                            // and there the restart below is the only recovery the participant can
                            // reach. An idle or dead-capture pause keeps its session, so it counts
                            // as active and the fresh session re-pauses on its own.
                            let was_active = self.current_session.is_some()
                                || matches!(
                                    read_recording_state(),
                                    Some(PersistedRecordingState::Recording)
                                );
                            // The file can still say "recording" if the sign-out was not saved.
                            let was_active = was_active && !self.stopped_by_sign_out;
                            if self.current_session.is_some() {
                                let session = obs_call_with_watchdog(
                                    || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
                                    "panic: stop_recording",
                                )?;
                                if let Some(session) = session {
                                    if let Err(e) = std::fs::remove_file(&session.output_path) {
                                        warn!("Failed to delete video {:?}: {}", session.output_path, e);
                                    }
                                    let seg_id = self.current_segment_id();
                                    let prefix = format!("input_{}", seg_id);
                                    if let Ok(entries) = std::fs::read_dir(&self.output_dir) {
                                        for entry in entries.flatten() {
                                            let name = entry.file_name();
                                            if name.to_string_lossy().starts_with(&prefix) {
                                                let _ = std::fs::remove_file(entry.path());
                                            }
                                        }
                                    }
                                }
                                self.current_session = None;
                                self.recording_start_ns = None;
                                self.segment_timer = None;
                                self.clear_event_buffer();
                            }
                            if was_active {
                                write_recording_state(PersistedRecordingState::Recording);
                                if let Err(e) = self.start_recording().await {
                                    error!("Failed to restart recording after panic: {}", e);
                                }
                            } else {
                                info!("Panic delete finished; recording was stopped and stays stopped");
                            }
                        }
                        EngineCommand::SwitchToDisplay { display_id } => {
                            info!("User requested switch to display {}", display_id);
                            self.switch_to_display(display_id);
                        }
                        EngineCommand::RestartProcess => {
                            // Bound the restart RATE, never the total. A wedged macOS status-item
                            // host (ControlCenter) can drive a restart storm through this command
                            // (status-item-lost / screen unlock → RestartProcess); exponential
                            // backoff spaces the retries out (30s → 1m → … → 15m ceiling) instead
                            // of abandoning the tray like the old hard cap did. A deferred request
                            // is retried automatically: the watchdog keeps polling and the detach
                            // threshold stays crossed, so RestartProcess fires again once the gap
                            // elapses. Checked BEFORE stop_recording so a deferred request never
                            // tears down the live session — a briefly stale tray icon is
                            // acceptable, stopping recording is not. Non-macOS / no_tray builds
                            // are never deferred.
                            #[cfg(all(target_os = "macos", not(no_tray)))]
                            let restart_ok = restart_allowed_with_backoff();
                            #[cfg(not(all(target_os = "macos", not(no_tray))))]
                            let restart_ok = true;
                            if restart_ok {
                                info!("Restart requested — exec()ing for fresh capture sources");
                                self.input_backend.stop();
                                self.stop_recording().await.ok();
                                restart_process();
                            } else {
                                // The watchdog re-sends RestartProcess every ~2s while the item
                                // stays detached; log the deferral at most once per minute.
                                #[cfg(all(target_os = "macos", not(no_tray)))]
                                {
                                    use std::sync::atomic::{AtomicU64, Ordering};
                                    static LAST_DEFER_WARN: AtomicU64 = AtomicU64::new(0);
                                    let now_s = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_secs())
                                        .unwrap_or(0);
                                    let last = LAST_DEFER_WARN.load(Ordering::Relaxed);
                                    if now_s.saturating_sub(last) >= 60 {
                                        LAST_DEFER_WARN.store(now_s, Ordering::Relaxed);
                                        warn!("Restart deferred by backoff; continuing to record (tray icon may be stale until the next retry).");
                                    }
                                }
                            }
                        }
                        #[cfg(target_os = "windows")]
                        EngineCommand::SessionLocked => self.handle_session_locked(),
                        #[cfg(target_os = "windows")]
                        EngineCommand::SessionUnlocked => self.handle_session_unlocked().await,
                        EngineCommand::ResumeFromSuspend => {
                            // Primary resume signal from the OS power-event listeners (Windows/
                            // Linux). Restart the recording fresh so keylog and video re-zero
                            // together. macOS never sends this (it uses RestartProcess on unlock),
                            // so the body is gated off there.
                            #[cfg(not(target_os = "macos"))]
                            if self.current_session.is_some() {
                                self.restart_recording_after_resume(
                                    "System resumed from suspend (OS power event)",
                                )
                                .await;
                            }
                        }
                        EngineCommand::SignedIn { stored } => self.handle_signed_in(stored).await,
                        EngineCommand::SignedOut => self.handle_signed_out().await,
                        EngineCommand::Shutdown => {
                            info!("Shutdown command received");
                            save_pending_sign_out();
                            #[cfg(target_os = "windows")]
                            SHUTDOWN_IN_PROGRESS.store(true, AtomicOrdering::SeqCst);
                            self.input_backend.stop();
                            self.stop_recording().await?;
                            self.flush_upload_buffer();
                            break;
                        }
                    }
                }

                // Handle notification actions (informational only - display switch is automatic)
                Some(action) = async {
                    match notification_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match action {
                        NotificationAction::Dismissed => {
                            debug!("User acknowledged display change notification");
                        }
                    }
                }

                // Handle input events
                Some(event) = input_rx.recv() => {
                    let was_paused = self.is_paused;
                    self.handle_input_event(event).await;
                    if was_paused && !self.is_paused {
                        self.reset_segment_timer();
                    }
                }

                // Poll frontmost app and check for display changes
                _ = poll_timer.tick() => {
                    if self.last_sign_out_save.elapsed() >= Duration::from_secs(10) {
                        self.last_sign_out_save = Instant::now();
                        save_pending_sign_out();
                    }

                    #[cfg(target_os = "windows")]
                    self.poll_session_lock().await;

                    // Windows/Linux resume-from-suspend handling. The poll loop ticks every
                    // poll_interval (~100ms); a tick that is wildly late in WALL-CLOCK terms means
                    // the process was frozen — i.e. the system slept. A recording that straddles a
                    // suspend has corrupt timestamps (unlike an idle pause, a suspend issues no
                    // obs_output_pause, so the video isn't seamless and the keylog can't be safely
                    // re-baselined against it). So on resume we start a FRESH recording: keylog and
                    // video re-zero together, guaranteeing alignment, and start_recording re-prepares
                    // capture sources that may have gone stale across the sleep. macOS handles this
                    // via its restart-on-unlock path, so this is gated off there.
                    #[cfg(not(target_os = "macos"))]
                    {
                        let now = std::time::SystemTime::now();
                        let gap = now.duration_since(last_poll_wall).unwrap_or(Duration::ZERO);
                        last_poll_wall = now;
                        if gap >= WAKE_RESTART_GAP && self.current_session.is_some() {
                            // Fallback path. The OS power-event listener (EngineCommand::
                            // ResumeFromSuspend — see src/resume_linux.rs and the Windows power
                            // callback in main.rs) is the primary resume signal and catches
                            // suspends of ANY length; this wall-clock gap only trips if that event
                            // was missed (e.g. headless / no logind / registration failed).
                            self.restart_recording_after_resume(&format!(
                                "Detected {}s wall-clock gap (likely a missed system-resume event)",
                                gap.as_secs()
                            ))
                            .await;
                            // The rest of this tick would operate on the just-replaced session;
                            // skip it and let the next tick proceed against the fresh recording.
                            continue;
                        }
                    }

                    // Windows: an encoder that failed to encode leaves the recording dead;
                    // restart into the next encoder instead of waiting for a hung stop
                    // (PDOOM-1940). Returns only when not restarting.
                    #[cfg(target_os = "windows")]
                    self.check_encode_failure().await;

                    self.poll_frontmost_app().await;
                    // Windows follow-focus: if the foreground window changed to a different
                    // window of the SAME active app, re-point the window_capture source to it
                    // in-place (deduped on HWND). Runs before the monitor fit so the fit derives
                    // geometry from whatever window ends up bound. No-op elsewhere.
                    #[cfg(target_os = "windows")]
                    if self.capture_ctx.apply_focused_window_to_active() {
                        // PDOOM-1977: it moved the capture off a window WGC cannot capture. The
                        // app's dead clock ran on that window, so restart it: otherwise a
                        // watchdog tick landing in the new window's first black frames would read
                        // the old window's dead time and restart the agent.
                        if let Some(app) = self.capture_ctx.active_capture_app() {
                            self.capture_dead_since.remove(app);
                        }
                    }
                    // Monitor fit + follow-focus for the active source: Windows/Linux place the
                    // per-app window at its on-monitor position; macOS fits the per-app or the
                    // full-display source into the canvas and retargets it to the display holding
                    // the focused window.
                    self.capture_ctx.apply_monitor_fit_to_active();
                    self.check_display_changes().await;
                    self.graduate_upload_buffer();
                    self.check_capture_health();
                    // Parallel to check_capture_health: catches the source that IS ready and
                    // IS producing frames, but produces only black ones (PDOOM-1298).
                    #[cfg(all(target_os = "macos", not(no_tray)))]
                    self.check_output_blindness().await;
                    self.check_low_disk_space();
                    self.log_source_resolution_changes();
                    #[cfg(target_os = "linux")]
                    self.check_capture_alive().await;
                }

                // Apply a queued app-driven capture source switch
                _ = async {
                    match &self.pending_app_switch {
                        Some(pending) => tokio::time::sleep_until(pending.scheduled_at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.apply_pending_app_switch().await;
                }

                // Handle segment rotation (if enabled)
                _ = async {
                    match self.segment_timer.as_mut() {
                        Some(timer) => timer.tick().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.current_session.is_some() && !self.is_paused {
                        info!("Segment duration reached, rotating to new segment...");
                        if let Err(e) = self.rotate_segment().await {
                            error!("Failed to rotate segment: {}", e);
                        }
                    } else if self.is_paused {
                        // Keep timer disarmed while paused so pause state is stable.
                        self.reset_segment_timer();
                    }
                }


                // Verify that a newly switched active app source has started producing frames
                _ = async {
                    match &self.pending_capture_watchdog {
                        Some(pending) => tokio::time::sleep_until(pending.deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.run_capture_watchdog().await;
                }

                // Handle idle timeout (recorded-action-gated capture)
                _ = async {
                    // Only run idle timer if:
                    // - Idle timeout is enabled (non-zero)
                    // - Not already paused (either manually or idle-paused)
                    // - Recording is active
                    if self.idle_timeout.is_zero() || self.is_paused || self.current_session.is_none() {
                        std::future::pending::<()>().await
                    } else {
                        let deadline = self.last_recorded_action_time + self.idle_timeout;
                        tokio::time::sleep_until(deadline).await
                    }
                } => {
                    let was_paused = self.is_paused;
                    self.handle_idle_timeout();
                    if !was_paused && self.is_paused {
                        self.reset_segment_timer();
                    }
                }
            }
        }

        info!("Sync engine stopped");
        Ok(())
    }

    /// Rotate to a new recording segment
    ///
    /// This stops the current recording, queues it for upload, and starts
    /// a new recording segment. Used for progressive upload to minimize
    /// storage overhead.
    async fn rotate_segment(&mut self) -> Result<()> {
        if self.current_session.is_none() {
            debug!("No recording in progress, skipping segment rotation");
            return Ok(());
        }
        if self.is_paused {
            debug!("Skipping segment rotation while paused");
            return Ok(());
        }

        let main_session_id = self
            .main_session_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No main session ID set"))?;

        info!(
            "Rotating segment {} for session {}",
            self.segment_index, main_session_id
        );

        // Disable input capture during rotation to prevent events without corresponding video
        self.capture_enabled = false;

        // Flush current events and get video path
        let video_path = self.current_session.as_ref().map(|s| s.output_path.clone());
        let segment_id = self.current_segment_id();

        // Collect all events: partial flush files + remaining buffer
        let events = self.collect_segment_events(&segment_id).await?;
        let start_time_us = events.first().map(|e| e.timestamp_us).unwrap_or(0);
        let end_time_us = events.last().map(|e| e.timestamp_us).unwrap_or(0);

        // Save combined input events to disk
        let input_path = self
            .output_dir
            .join(format!("input_{}.msgpack", segment_id));
        let bytes = rmp_serde::to_vec(&events)?;
        tokio::fs::write(&input_path, bytes).await?;

        info!("Saved {} events to {:?}", events.len(), input_path);

        // On Windows/Linux, register the completed segment for upload BEFORE stopping OBS. The
        // libobs output-stop below can hang (encoder flush / MP4 finalization wedges on Windows,
        // ~8.7% of rotations); when it does, the watchdog restarts the whole process. Persisting
        // the pending-upload manifest entry first lets the restart's recovery pass re-queue the
        // segment (video and input are already on disk) instead of orphaning it. Previously this
        // ran only AFTER stop returned, so a hung stop dropped the segment and lost it (PDOOM-1413).
        // macOS keeps the original order (register after stop) to stay bit-identical; tracked as the
        // macOS sibling to PDOOM-1413.
        let chunk = CompletedChunk {
            chunk_id: segment_id.clone(),
            session_id: main_session_id.clone(),
            events,
            video_path: video_path.clone(),
            start_time_us,
            end_time_us,
            recorder_version: RECORDER_VERSION.to_string(),
        };
        let segment = CompletedSegment { chunk, input_path };

        // Buffer for delayed upload (10-minute hold for panic button). Windows/Linux: before stop.
        #[cfg(not(target_os = "macos"))]
        self.buffer_segment_for_upload(segment, segment_id);

        // Stop the current recording. If this hangs, the watchdog restarts the process and the
        // segment registered above (Windows/Linux) is recovered on the next launch rather than
        // destroyed.
        let (stop_timeout, stop_warn_after) = obs_stop_watchdog();
        let _session = obs_call_with_watchdog_timeout(
            || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
            "rotate_segment: stop_recording",
            stop_timeout,
            stop_warn_after,
        )?;

        // macOS: original order, register the segment after stop.
        #[cfg(target_os = "macos")]
        self.buffer_segment_for_upload(segment, segment_id);

        // Clear recording state before starting new segment
        // This ensures we're in a consistent non-recording state if start fails
        self.current_session = None;
        self.recording_start_ns = None;

        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target = self.prepare_active_capture_target(
            frontmost_app.as_deref(),
            should_capture,
            "Failed to switch active capture source before segment rotation",
        )?;
        // Re-apply the monitor fit before the new segment's first frame. Deduped, so this is a
        // no-op unless a source was rebuilt (rebuilds clear the fit cache) or focus moved to
        // another display since the last poll — either way the segment must not open with an
        // untransformed source.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.capture_ctx.apply_monitor_fit_to_active();

        // Increment segment index
        self.segment_index += 1;

        // Start new recording segment
        let new_segment_id = self.current_segment_id();
        let session = match self.capture_ctx.start_recording(new_segment_id) {
            Ok(session) => session,
            Err(e) => {
                // Failed to start new segment - leave capture disabled and in non-recording state
                error!("Failed to start new segment after rotation: {}", e);
                self.main_session_id = None;
                self.segment_index = 0;
                self.send_status_force(EngineStatus::Error(format!(
                    "Segment rotation failed: {}",
                    e
                )));
                return Err(e);
            }
        };

        info!(
            "Started new segment {}: session={}, output={:?}",
            self.segment_index, session.session_id, session.output_path
        );

        self.recording_start_ns = Some(session.start_time_ns);
        self.pause_start_ns = None;
        self.current_session = Some(session);

        self.emit_metadata_event(0);
        self.emit_context_snapshot(should_capture, 0);
        if let Some(app) = desired_target.as_deref() {
            self.schedule_capture_watchdog(app, 0);
        }
        self.update_capture_enabled(should_capture, desired_target.as_deref());
        if self.capture_enabled {
            self.send_status_force(EngineStatus::Capturing { event_count: 0 });
        } else {
            self.send_status_force(EngineStatus::RecordingBlocked);
        }

        Ok(())
    }

    /// Get the current segment ID (main_session_id + segment_index)
    fn current_segment_id(&self) -> String {
        match &self.main_session_id {
            Some(id) => format!("{}_seg{:04}", id, self.segment_index),
            None => format!("unknown_seg{:04}", self.segment_index),
        }
    }

    /// Collect all events for a segment, including partial flush files and buffer
    ///
    /// This reads any partial flush files for the segment, combines them with
    /// the remaining buffer events, and cleans up the partial files.
    async fn collect_segment_events(&mut self, segment_id: &str) -> Result<Vec<InputEvent>> {
        let mut all_events = Vec::new();

        // Find and read all partial flush files for this segment
        let partial_prefix = format!("input_{}_partial_", segment_id);
        let mut partial_files = Vec::new();

        if let Ok(mut entries) = tokio::fs::read_dir(&self.output_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let file_name = entry.file_name();
                let file_name_str = file_name.to_string_lossy();
                if file_name_str.starts_with(&partial_prefix) && file_name_str.ends_with(".msgpack")
                {
                    partial_files.push(entry.path());
                }
            }
        }

        // Sort partial files by name (which includes timestamp) to maintain order
        partial_files.sort();

        // Read and combine events from partial files
        for partial_path in &partial_files {
            match tokio::fs::read(partial_path).await {
                Ok(bytes) => match rmp_serde::from_slice::<Vec<InputEvent>>(&bytes) {
                    Ok(events) => {
                        debug!(
                            "Loaded {} events from partial file {:?}",
                            events.len(),
                            partial_path
                        );
                        all_events.extend(events);
                    }
                    Err(e) => {
                        warn!("Failed to parse partial file {:?}: {}", partial_path, e);
                    }
                },
                Err(e) => {
                    warn!("Failed to read partial file {:?}: {}", partial_path, e);
                }
            }
        }

        // Add remaining events from buffer
        let buffer_events = self.drain_event_buffer();
        debug!("Adding {} events from buffer", buffer_events.len());
        all_events.extend(buffer_events);

        let transition_events = self.drain_pending_transition_events_for_persistence();
        debug!(
            "Adding {} events from transition buffer",
            transition_events.len()
        );
        all_events.extend(transition_events);

        // Clean up partial files
        for partial_path in partial_files {
            if let Err(e) = tokio::fs::remove_file(&partial_path).await {
                warn!("Failed to delete partial file {:?}: {}", partial_path, e);
            }
        }

        // Sort all events by timestamp to ensure proper order
        all_events.sort_by_key(|e| e.timestamp_us);

        Ok(all_events)
    }

    /// Restart the in-progress recording as a fresh segment after a system resume (Windows/Linux).
    ///
    /// A recording that straddled a suspend has corrupt timestamps: unlike an idle pause, a suspend
    /// issues no `obs_output_pause`, so the video isn't seamless and the keylog (timestamped off the
    /// OBS frame clock) can't be safely re-baselined against it. Starting fresh re-zeroes keylog and
    /// video together (guaranteed alignment) and re-prepares capture sources that may have gone stale
    /// across the sleep. macOS gets the same effect from its restart-on-unlock path, so this — and
    /// both its callers — are gated off there.
    #[cfg(not(target_os = "macos"))]
    async fn restart_recording_after_resume(&mut self, reason: &str) {
        // Debounce: the OS power event and the wall-clock-gap fallback can both fire for a single
        // resume (within ~1s, given the ~100ms poll interval). A short window collapses those two
        // into one restart; it's deliberately short so a genuine second suspend isn't swallowed
        // (a missed resume would drift — the bug we're fixing — whereas an extra restart is benign).
        if let Some(at) = self.last_resume_restart_at {
            if at.elapsed() < Duration::from_secs(10) {
                debug!("Ignoring duplicate resume signal ({reason}); restarted {:?} ago", at.elapsed());
                return;
            }
        }
        self.last_resume_restart_at = Some(Instant::now());
        warn!("{reason}; starting a fresh recording to keep keylog↔video aligned");

        // Windows (#146): never gracefully stop an output that spanned a suspend. QPC keeps
        // advancing through sleep, so on wake libobs queues one duplicate frame per missed
        // interval (~108,000 after an hour) and the MP4 muxer completes a stop only once all of
        // them are encoded; the stop then outlives the watchdog and the process restarts anyway,
        // as an ERROR. Instead persist the segment exactly as `stop_recording` does before its
        // OBS stop (events file + upload manifest entry), keep the persisted state `Recording`
        // so the fresh process resumes recording, and restart deliberately. The abandoned MP4 is
        // left in the same state a hung stop leaves it (hybrid MP4, fragments already on disk),
        // which recovery uploads. If the restart backoff refuses, fall through to the graceful
        // path below, unchanged.
        #[cfg(target_os = "windows")]
        if restart_allowed_even_during_sign_in() {
            info!(
                "Resume after suspend: skipping OBS stop (frame backlog), restarting for a fresh context"
            );
            self.input_backend.stop();
            if let Err(e) = self.persist_segment_without_stopping_output().await {
                error!("Resume restart: failed to persist the current segment: {}", e);
            }
            if !self.stopped_by_sign_out {
                write_recording_state(PersistedRecordingState::Recording);
            }
            restart_process(); // spawns a replacement and exits; never returns
        }

        if let Err(e) = self.stop_recording().await {
            error!("Resume restart: stop_recording failed: {}", e);
        }
        self.reset_segment_timer();
        match self.start_recording().await {
            Ok(()) => self.reset_segment_timer(),
            Err(e) => {
                error!("Resume restart: start_recording failed: {}", e);
                self.send_status_force(EngineStatus::Error(format!(
                    "Restart after resume failed: {}",
                    e
                )));
            }
        }
    }

    /// Windows: the pre-OBS-stop half of [`Self::stop_recording`], for a recording whose output is
    /// about to be abandoned by a deliberate process restart (see `restart_recording_after_resume`).
    /// Writes the segment's events file and registers the segment in the upload manifest exactly
    /// as `stop_recording` does before it stops OBS (PDOOM-1413 order), so the fresh process's
    /// recovery pass re-queues it. Leaves the OBS output and all in-memory recording state
    /// untouched: the caller restarts the process next.
    #[cfg(target_os = "windows")]
    async fn persist_segment_without_stopping_output(&mut self) -> Result<()> {
        if self.current_session.is_none() {
            return Ok(());
        }

        let video_path = self.current_session.as_ref().map(|s| s.output_path.clone());
        let segment_id = self.current_segment_id();
        let events = self.collect_segment_events(&segment_id).await?;

        if !events.is_empty() || video_path.is_some() {
            let start_time_us = events.first().map(|e| e.timestamp_us).unwrap_or(0);
            let end_time_us = events.last().map(|e| e.timestamp_us).unwrap_or(0);

            let input_path = self
                .output_dir
                .join(format!("input_{}.msgpack", segment_id));
            let bytes = rmp_serde::to_vec(&events)?;
            tokio::fs::write(&input_path, bytes).await?;

            info!("Saved {} events to {:?}", events.len(), input_path);

            if self.uploader.is_configured() {
                let main_session_id = self.main_session_id.clone().unwrap_or_default();
                let chunk = CompletedChunk {
                    chunk_id: segment_id.clone(),
                    session_id: main_session_id,
                    events,
                    video_path,
                    start_time_us,
                    end_time_us,
                    recorder_version: RECORDER_VERSION.to_string(),
                };

                let segment = CompletedSegment { chunk, input_path };
                self.buffer_segment_for_upload(segment, segment_id);
            }
        }
        Ok(())
    }

    /// Windows: act on a video encoder that started but then failed to encode (PDOOM-1940).
    /// libobs stops the output at the failed frame, so the recording is dead from there, and
    /// stopping it gracefully tends to hang until the stop watchdog restarts the process. The
    /// failure is already saved (see `encoder_fallback`), so restart now the way a resume does
    /// (segment persisted, no OBS stop) and the fresh process starts with the next encoder
    /// option. Restarts only when the failure was newly saved: at most once per option, and
    /// never into the same encoder again.
    #[cfg(target_os = "windows")]
    async fn check_encode_failure(&mut self) {
        let Some(failure) = crate::capture::take_encode_failure() else {
            return;
        };
        if self.current_session.is_none() {
            info!(
                "Encoder {} failed to encode with no recording running; not restarting",
                failure.encoder_id
            );
            return;
        }
        if !failure.restart_helps {
            error!(
                "Encoder {} failed to encode, but a restart would start with it again; not restarting",
                failure.encoder_id
            );
            return;
        }
        warn!(
            "Encoder {} failed to encode; remembering it as broken for {} days and restarting with the next encoder",
            failure.encoder_id,
            crate::capture::FAILED_ENCODER_TTL_DAYS
        );
        self.input_backend.stop();
        if let Err(e) = self.persist_segment_without_stopping_output().await {
            error!("Encoder failure restart: failed to persist the current segment: {}", e);
        }
        if !self.stopped_by_sign_out {
            write_recording_state(PersistedRecordingState::Recording);
        }
        restart_process(); // spawns a replacement and exits; never returns
    }

    /// The user is signed in. Start recording if it was waiting for that: a new install's first
    /// sign-in, or the return after signing out. Never against the user's own Stop.
    async fn handle_signed_in(&mut self, stored: bool) {
        let was_waiting = std::mem::take(&mut self.waiting_for_first_sign_in);
        if was_waiting {
            info!("First sign-in done; recording is no longer held back");
            if !stored {
                // Signed out again after a restart, so the next launch must still wait.
                warn!("The login could not be saved; keeping the first sign-in required");
            } else if let Err(e) = self.config.clear_sign_in_required() {
                // Harmless: the next launch finds the login and clears it again.
                warn!("Failed to save that the first sign-in is done: {:#}", e);
            }
        }
        let stopped_by_sign_out = std::mem::take(&mut self.stopped_by_sign_out);
        let saved = self.desired_recording_state();
        let start = sign_in_starts_recording(saved, was_waiting, stopped_by_sign_out);
        if start && !was_waiting {
            info!("Signed in again; resuming the recording that signing out stopped");
            write_recording_state(PersistedRecordingState::Recording);
        }
        if start {
            if let Err(e) = self.start_recording().await {
                error!("Failed to start recording after sign-in: {}", e);
                self.send_status_force(EngineStatus::Error(format!(
                    "Failed to start recording: {}",
                    e
                )));
            } else {
                self.reset_segment_timer();
            }
        } else if was_waiting {
            self.send_status_force(EngineStatus::Idle);
        }
    }

    /// The user signed out on purpose: stop recording, because nothing would upload.
    async fn handle_signed_out(&mut self) {
        if self.desired_recording_state() != PersistedRecordingState::Recording {
            return; // already stopped by the user; a later sign-in must not start it
        }
        info!("Signed out; recording stops until the next sign-in");
        // Before the stop, which can hang and restart the process (PDOOM-1971).
        write_recording_state(PersistedRecordingState::SignedOut);
        self.stopped_by_sign_out = true;
        if let Err(e) = self.stop_recording().await {
            error!("Failed to stop recording after sign-out: {}", e);
        }
        // It gives up before it stops OBS if it cannot save the input events (a full disk). The
        // user was told that recording stops, so stop it without them.
        if self.current_session.is_some() {
            let stopped = obs_call_with_watchdog(
                || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
                "sign-out: stop_recording",
            );
            if let Err(e) = stopped {
                error!("Recording could not be stopped after sign-out: {}", e);
                self.send_status_force(EngineStatus::Error(format!(
                    "Recording could not be stopped: {}",
                    e
                )));
                return;
            }
            self.clear_session();
        }
        self.reset_segment_timer();
        self.send_status_force(EngineStatus::SignInRequired);
    }

    /// Forget the session after its OBS output has stopped.
    fn clear_session(&mut self) {
        self.current_session = None;
        self.recording_start_ns = None;
        self.main_session_id = None;
        self.segment_index = 0;
        self.is_paused = false;
        self.idle_paused = false;
        // Never strand the dead-capture flag across a manual stop or a suspend/resume restart
        // (it must only ever describe the CURRENT recording's pause).
        self.capture_dead_paused = false;
        self.pending_app_switch = None;
        self.segment_timer = None;
        self.clear_capture_watchdog();
        self.clear_pending_input_transition();
        self.last_emitted_context = None;

        // Clear the original display since we're no longer recording
        self.display_monitor.clear_original_display();
    }

    /// Whether recording should be running: the state from the last run, or
    /// autostart_on_launch for fresh installs (no persisted state).
    fn desired_recording_state(&self) -> PersistedRecordingState {
        read_recording_state().unwrap_or(if self.config.recording.autostart_on_launch {
            PersistedRecordingState::Recording
        } else {
            PersistedRecordingState::Stopped
        })
    }

    /// Start recording
    async fn start_recording(&mut self) -> Result<()> {
        if self.current_session.is_some() {
            warn!("Recording already in progress");
            return Ok(());
        }

        // Not an error: `handle_signed_in` starts the recording.
        if self.waiting_for_first_sign_in {
            info!("Recording waits for the first Google sign-in");
            self.send_status_force(EngineStatus::SignInRequired);
            return Ok(());
        }

        // Linux: refuse to (re)start once the capture session was closed externally — the
        // portal ScreenCast session is gone and must be re-established via setup. Fail
        // closed rather than start into a dead stream.
        #[cfg(target_os = "linux")]
        if self.capture_lost {
            let message = "Recording not started: the screen-capture session was closed. \
                Re-run setup (crowd-cast --setup) to choose what to capture again."
                .to_string();
            warn!("{}", message);
            self.send_status_force(EngineStatus::Error(message.clone()));
            crate::ui::notify_linux::notify("crowd-cast: cannot record", &message).await;
            return Err(anyhow::anyhow!("{}", message));
        }

        let missing = describe_missing_permissions();
        if !missing.is_empty() {
            let details = missing.join(" ");
            let message = format!("Recording not started. {}", details);
            warn!("{}", message);
            self.send_status_force(EngineStatus::Error(message.clone()));
            if self.config.recording.notify_on_start_stop && notifications_authorized() {
                show_permissions_missing_notification(&message);
            }
            return Err(anyhow::anyhow!("{}", message));
        }

        // Follow-focus preflight (Linux): when capturing by app (not capture-all), recording
        // requires a live focus provider — otherwise input could be recorded against the
        // wrong app or while an unconsented app is focused. No fallback: fail closed. The
        // wizard hard-gates this at setup; this is the runtime backstop (e.g. the GNOME
        // extension isn't loaded yet, or a relogin is still pending).
        #[cfg(target_os = "linux")]
        {
            let follow_focus =
                !self.config.capture.capture_all && !self.config.capture.target_apps.is_empty();
            // Grace for the provider thread to connect on a cold start before failing closed.
            if follow_focus && !crate::capture::focus::is_live() {
                for _ in 0..15 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if crate::capture::focus::is_live() {
                        break;
                    }
                }
            }
            if follow_focus && !crate::capture::focus::is_live() {
                let message = "Recording not started: no follow-focus provider is available \
                    for this session, so per-app capture can't be done safely. On GNOME, \
                    install the crowd-cast focus extension and log out and back in (see the \
                    setup wizard); on other compositors, ensure a supported session."
                    .to_string();
                warn!("{}", message);
                self.send_status_force(EngineStatus::Error(message.clone()));
                if self.config.recording.notify_on_start_stop && notifications_authorized() {
                    show_permissions_missing_notification(&message);
                }
                return Err(anyhow::anyhow!("{}", message));
            }
        }

        info!("Starting recording...");

        // Ensure capture sources are set up
        if !self.capture_ctx.is_capture_setup() {
            self.capture_ctx.setup_capture(
                &self.config.capture.target_apps,
                &self.config.capture.restore_tokens,
            )?;
        }

        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target = self.prepare_active_capture_target(
            frontmost_app.as_deref(),
            should_capture,
            "Failed to initialize active capture source before recording start",
        )?;
        // Fit the freshly built source before the first frame: a rebuilt display or app source is
        // pinned to the main display and untransformed until this runs (see
        // `apply_monitor_fit_to_active`), and the first poll tick is up to a second away.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        self.capture_ctx.apply_monitor_fit_to_active();

        // Generate a main session ID (persists across all segments)
        let main_session_id = uuid::Uuid::new_v4().to_string();
        self.main_session_id = Some(main_session_id.clone());
        self.segment_index = 0;
        let _ = self
            .upload_tx
            .send(UploadMessage::StartSession(main_session_id.clone()));

        // Record the current display as the "original" display for recovery purposes
        let current_displays = self.display_monitor.current_display_ids();
        if let Some(&display_id) = current_displays.first() {
            if let Some(uuid) = get_display_uuid(display_id) {
                self.display_monitor.set_original_display(display_id, uuid);
            }
        }

        // Generate segment ID for first segment
        let segment_id = self.current_segment_id();

        // Start libobs recording with HEVC hardware encoding
        let session = self.capture_ctx.start_recording(segment_id)?;

        let segment_info = if self.config.recording.segment_duration_secs > 0 {
            format!(
                " (segmented, {}s per segment)",
                self.config.recording.segment_duration_secs
            )
        } else {
            String::new()
        };

        // Recording is live from here — attach the blackness probe for exactly this window
        // (its raw-video tap costs a per-frame CPU download, so it must not outlive the
        // recording; see set_black_probe_active).
        #[cfg(all(target_os = "macos", not(no_tray)))]
        self.capture_ctx.set_black_probe_active(true);

        info!(
            "Recording started: main_session={}, segment={}, output={:?}{}",
            main_session_id, self.segment_index, session.output_path, segment_info
        );

        // Store the OBS timestamp for event synchronization
        self.recording_start_ns = Some(session.start_time_ns);
        self.pause_start_ns = None;
        self.current_session = Some(session);
        self.clear_event_buffer();
        self.clear_pending_input_transition();
        self.is_paused = false; // Ensure not paused when starting
        self.idle_paused = false; // Ensure not idle-paused when starting
        self.capture_dead_paused = false; // Fresh recording owns a fresh pause state
        self.last_recorded_action_time = Instant::now(); // Reset recorded-action timer

        self.emit_metadata_event(0);
        self.emit_context_snapshot(should_capture, 0);
        if let Some(app) = desired_target.as_deref() {
            self.schedule_capture_watchdog(app, 0);
        }
        self.update_capture_enabled(should_capture, desired_target.as_deref());
        if self.capture_enabled {
            self.send_status_force(EngineStatus::Capturing { event_count: 0 });
        } else {
            self.send_status_force(EngineStatus::RecordingBlocked);
        }

        self.reset_segment_timer();

        if self.config.recording.notify_on_start_stop && notifications_authorized() {
            show_recording_started_notification();
        }

        Ok(())
    }

    /// Stop recording
    async fn stop_recording(&mut self) -> Result<()> {
        // No recording, no probe: detach before tearing anything down so the raw-video
        // download never outlives the frames it was watching. Idempotent if never attached.
        #[cfg(all(target_os = "macos", not(no_tray)))]
        self.capture_ctx.set_black_probe_active(false);

        if self.current_session.is_none() {
            debug!("No recording in progress");
            return Ok(());
        }

        info!("Stopping recording...");

        // Save any buffered events with final video path
        let video_path = self.current_session.as_ref().map(|s| s.output_path.clone());
        let segment_id = self.current_segment_id();

        // Collect all events: partial flush files + remaining buffer
        let events = self.collect_segment_events(&segment_id).await?;

        if !events.is_empty() || video_path.is_some() {
            let start_time_us = events.first().map(|e| e.timestamp_us).unwrap_or(0);
            let end_time_us = events.last().map(|e| e.timestamp_us).unwrap_or(0);

            // Save combined input events to disk
            let input_path = self
                .output_dir
                .join(format!("input_{}.msgpack", segment_id));
            let bytes = rmp_serde::to_vec(&events)?;
            tokio::fs::write(&input_path, bytes).await?;

            info!("Saved {} events to {:?}", events.len(), input_path);

            // Windows/Linux: register the final segment for upload BEFORE stopping OBS. As in
            // rotate_segment, a hung output-stop triggers a watchdog process restart; persisting the
            // manifest entry first lets recovery re-queue the segment on the next launch instead of
            // losing it (PDOOM-1413). macOS keeps the original order (stop, then register) to stay
            // bit-identical; tracked as the macOS sibling to PDOOM-1413.
            #[cfg(not(target_os = "macos"))]
            {
                if self.uploader.is_configured() {
                    let main_session_id = self.main_session_id.clone().unwrap_or_default();
                    let chunk = CompletedChunk {
                        chunk_id: segment_id.clone(),
                        session_id: main_session_id,
                        events,
                        video_path,
                        start_time_us,
                        end_time_us,
                        recorder_version: RECORDER_VERSION.to_string(),
                    };

                    let segment = CompletedSegment { chunk, input_path };
                    self.buffer_segment_for_upload(segment, segment_id);
                }

                // Stop libobs recording. The watchdog restarts the process if OBS hangs; the segment
                // registered above is then recovered on the next launch rather than destroyed.
                let (stop_timeout, stop_warn_after) = obs_stop_watchdog();
                let session = obs_call_with_watchdog_timeout(
                    || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
                    "stop_recording: with_upload",
                    stop_timeout,
                    stop_warn_after,
                )?;
                if let Some(session) = session {
                    info!(
                        "Recording stopped: session={}, output={:?}",
                        session.session_id, session.output_path
                    );
                }
            }

            // macOS: original order, stop first, then queue the segment for upload.
            #[cfg(target_os = "macos")]
            {
                let session = obs_call_with_watchdog(
                    || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
                    "stop_recording: with_upload",
                )?;
                if let Some(session) = session {
                    info!(
                        "Recording stopped: session={}, output={:?}",
                        session.session_id, session.output_path
                    );
                }

                if self.uploader.is_configured() {
                    let main_session_id = self.main_session_id.clone().unwrap_or_default();
                    let chunk = CompletedChunk {
                        chunk_id: segment_id.clone(),
                        session_id: main_session_id,
                        events,
                        video_path,
                        start_time_us,
                        end_time_us,
                        recorder_version: RECORDER_VERSION.to_string(),
                    };

                    let segment = CompletedSegment { chunk, input_path };
                    self.buffer_segment_for_upload(segment, segment_id);
                }
            }
        } else {
            // Just stop recording without upload
            let (stop_timeout, stop_warn_after) = obs_stop_watchdog();
            let session = obs_call_with_watchdog_timeout(
                || tokio::task::block_in_place(|| self.capture_ctx.stop_recording()),
                "stop_recording: without_upload",
                stop_timeout,
                stop_warn_after,
            )?;
            if let Some(session) = session {
                info!(
                    "Recording stopped: session={}, output={:?}",
                    session.session_id, session.output_path
                );
            }
        }

        self.clear_session();

        self.send_status_force(EngineStatus::Idle);

        // A Linux portal-session death stops recording with `capture_lost` set, and the
        // dead-source handler (`check_capture_alive`) emits its own, more actionable toast in
        // that case — so skip the generic one here to avoid a double notification.
        // `capture_lost` is a Linux-only field, so off Linux this is always false.
        #[cfg(target_os = "linux")]
        let capture_lost = self.capture_lost;
        #[cfg(not(target_os = "linux"))]
        let capture_lost = false;
        if self.config.recording.notify_on_start_stop && notifications_authorized() && !capture_lost
        {
            show_recording_stopped_notification();
        }

        Ok(())
    }

    /// Pause recording (both video capture and keylog)
    ///
    /// Pauses the OBS video output and disables input event capture.
    ///
    /// Returns `true` when the output is genuinely paused (confirmed by reading OBS's real
    /// pause state back), `false` when OBS refused the pause and the output is still running.
    /// On a `false` return the caller MUST NOT treat the recording as paused: the video file
    /// keeps advancing, so the keylog is left running and no resume offset is applied, keeping
    /// the two aligned. Pretending the pause took is exactly the PDOOM-1450 corruption.
    fn pause_recording(&mut self) -> bool {
        if self.current_session.is_none() {
            warn!("Cannot pause - no recording in progress");
            return false;
        }

        // macOS keeps the original behavior (bit-identical; the macOS half of PDOOM-1450 is tracked
        // as a sibling): the black probe detaches here, before the pause attempt, and the pause
        // intent sticks even if OBS reports an error. A paused output writes no frames, so black
        // output proves nothing and the probe's per-frame download is pure cost (idle pauses can
        // last a whole night).
        #[cfg(all(target_os = "macos", not(no_tray)))]
        self.capture_ctx.set_black_probe_active(false);

        info!("Pausing recording (video and keylog)...");

        // Pause the video recording — watchdog restarts the process if OBS hangs.
        let result = obs_call_with_watchdog(
            || tokio::task::block_in_place(|| self.capture_ctx.pause_recording()),
            "pause_recording",
        );

        // macOS: original behavior, mark paused even if OBS erred (the intent to pause sticks).
        #[cfg(target_os = "macos")]
        if let Err(e) = &result {
            error!("Failed to pause video recording: {}", e);
        }

        // Windows/Linux (PDOOM-1450): obs_output_pause() returns false ("Output failed to pause")
        // WITHOUT pausing when the output is not active, lacks OBS_OUTPUT_CAN_PAUSE, or a video
        // encoder's pause_can_start() is false because no frame has been encoded since the last
        // resume (a static window delivering no new WGC frame, or a stalled encoder). Read the
        // output's REAL state back rather than trusting our intent: if OBS did not actually pause,
        // the file keeps advancing, so stopping the keylog and shifting recording_start_ns on
        // resume would misalign every later event by the length of this false pause. Logging both
        // the call result and the read-back makes the fleet count meaningful.
        #[cfg(not(target_os = "macos"))]
        {
            let actually_paused = self.capture_ctx.is_output_paused().unwrap_or(false);
            match (&result, actually_paused) {
                (Ok(()), true) => {
                    debug!("Video recording paused (obs_output_paused() confirmed)");
                }
                (Err(e), true) => {
                    // The call reported an error but the output is genuinely paused (e.g. a benign
                    // pause-signal hiccup). Safe to proceed as a real pause.
                    warn!(
                        "pause_recording returned an error but obs_output_paused() reads paused; treating as paused: {}",
                        e
                    );
                }
                (Ok(()), false) => {
                    // No error surfaced, yet the output is not paused (e.g. there was no active
                    // output to pause). Do not fabricate a pause.
                    error!(
                        "pause_recording reported success but obs_output_paused() reads NOT paused; leaving video and keylog running so they stay aligned (PDOOM-1450)"
                    );
                    return false;
                }
                (Err(e), false) => {
                    // Genuinely failed: OBS refused the pause and the output is still running. Do
                    // not pretend; keep video and keylog both running and aligned. The caller
                    // retries on its next tick, by which point a frame has usually been encoded and
                    // the pause is accepted.
                    error!(
                        "Failed to pause video recording and obs_output_paused() confirms it is NOT paused; leaving recording running so the keylog stays aligned (PDOOM-1450): {}",
                        e
                    );
                    return false;
                }
            }
        }

        // The output is genuinely paused past this point (Windows/Linux confirmed by read-back;
        // macOS by intent, matching prior behavior).

        // Capture the frame-time clock at pause. On resume we add the elapsed pause to
        // recording_start_ns, because OBS's clock advances while paused but the recording
        // file does not — without this, post-resume event timestamps drift ahead of the video.
        self.pause_start_ns = self.capture_ctx.get_video_frame_time().ok();

        // A paused output writes no frames, so every live capture stream is pure cost — and an
        // idle pause can last all night. Park all of them, frontmost included; resume re-targets
        // through `switch_active_app_capture`, which unparks what it needs (PDOOM-1421). Same
        // argument the black probe already makes for itself a few lines above.
        self.capture_ctx.park_all_sources_for_pause();

        self.is_paused = true;
        self.capture_enabled = false;

        self.send_status_force(EngineStatus::Paused);

        // When the pause is idle-initiated, `handle_idle_timeout` shows the more specific
        // "Recording paused (idle)" toast itself, so skip the generic one to avoid a double.
        // (`idle_paused` is set true before `pause_recording()` runs; it's false for a user pause.)
        // A dead-capture pause DOES toast (Mihir's call): it stops video AND keylog, and the tray
        // icon is not a trustworthy fallback signal — it reports "Capturing" from session-open +
        // events alone, so it read healthy through four days of 100%-black recordings in the field.
        // Not telling the participant recording stopped is the worse failure than a stray toast.
        if self.config.recording.notify_on_start_stop
            && notifications_authorized()
            && !self.idle_paused
        {
            show_recording_paused_notification();
        }

        info!("Recording paused");
        true
    }

    /// Resume recording (both video capture and keylog)
    fn resume_recording(&mut self) {
        if self.current_session.is_none() {
            warn!("Cannot resume - no recording in progress");
            return;
        }

        if !self.is_paused {
            debug!("Recording not paused");
            return;
        }

        info!("Resuming recording (video and keylog)...");

        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target = match self.prepare_active_capture_target(
            frontmost_app.as_deref(),
            should_capture,
            "Failed to switch active capture source before resuming recording",
        ) {
            Ok(target) => target,
            Err(e) => {
                error!("{}", e);
                self.send_status_force(EngineStatus::Error(e.to_string()));
                return;
            }
        };

        // Resume the video recording — watchdog restarts the process if OBS hangs.
        let result = obs_call_with_watchdog(
            || tokio::task::block_in_place(|| self.capture_ctx.resume_recording()),
            "resume_recording",
        );
        if let Err(e) = result {
            error!("Failed to resume video recording: {}", e);
            return;
        }

        self.is_paused = false;

        // Frames are actually being written again — re-attach the blackness probe. AFTER the
        // success checks above: a failed resume stays paused, and a paused output must not
        // keep paying the probe's per-frame download (red-team finding).
        #[cfg(all(target_os = "macos", not(no_tray)))]
        self.capture_ctx.set_black_probe_active(true);

        // Pause-drift correction: OBS's frame-time clock kept advancing while paused, but the
        // recording file accrued no frames, so the video timeline is seamless across the pause.
        // Shift recording_start_ns forward by the pause duration so current_recording_elapsed_us()
        // (which times every input event) stays matched to the video PTS instead of running ahead.
        // Must happen before the emit_context_snapshot below, which timestamps the first event.
        if let Some(pause_start) = self.pause_start_ns.take() {
            if let Ok(now) = self.capture_ctx.get_video_frame_time() {
                if let Some(start) = self.recording_start_ns.as_mut() {
                    let pause_ns = now.saturating_sub(pause_start);
                    *start = start.saturating_add(pause_ns);
                    debug!(
                        "Resumed after {} ms pause; shifted recording start to keep keylog↔video aligned",
                        pause_ns / 1_000_000
                    );
                }
            }
        }

        self.emit_context_snapshot(should_capture, self.current_capture_timestamp_us());
        if let Some(app) = desired_target.as_deref() {
            self.schedule_capture_watchdog(app, 0);
        }
        self.update_capture_enabled(should_capture, desired_target.as_deref());

        if self.capture_enabled {
            self.send_status_force(EngineStatus::Capturing {
                event_count: self.buffered_input_event_count(),
            });
        } else {
            self.send_status_force(EngineStatus::RecordingBlocked);
        }

        // Same dedup as pause: on idle-resume, `resume_from_idle` shows "Recording resumed" itself
        // (after this returns), so skip the generic one here. `idle_paused` is still true during
        // this call — it's cleared only once `resume_recording()` returns. A dead-capture resume
        // toasts, pairing with its pause toast so the participant sees recording come back.
        if self.config.recording.notify_on_start_stop
            && notifications_authorized()
            && !self.idle_paused
        {
            show_recording_resumed_notification();
        }

        // Here rather than only at the callers, so no resume path can leave the segment without
        // a rotation timer (the timer is disarmed while paused).
        self.reset_segment_timer();

        info!("Recording resumed");
    }

    /// Switch to a specific display (called from notification action or command)
    fn switch_to_display(&mut self, display_id: u32) {
        // Update the original display to the new one
        if let Some(uuid) = get_display_uuid(display_id) {
            self.display_monitor.set_original_display(display_id, uuid);

            // Fully recreate sources for the new display (more reliable than in-place update)
            match self.capture_ctx.fully_recreate_sources() {
                Ok(count) => {
                    info!(
                        "Successfully switched to display {} ({} sources recreated)",
                        display_id, count
                    );
                    // Fresh sources: re-arm the black-output ladder like the sibling
                    // display-change rebuild paths do — old clocks must not escalate the
                    // new sources, and old good behavior must not vouch for them.
                    #[cfg(all(target_os = "macos", not(no_tray)))]
                    {
                        self.blind_since.clear();
                        self.blind_content_seen.clear();
                        self.blind_alerted_keys.clear();
                        self.blind_restarted_keys.clear();
                    }
                    if let Some(app) = self
                        .capture_ctx
                        .active_capture_app()
                        .map(|app| app.to_string())
                    {
                        self.schedule_capture_watchdog(&app, 0);
                    } else {
                        self.clear_capture_watchdog();
                    }
                    self.refresh_capture_enabled_from_frontmost();
                }
                Err(e) => {
                    error!("Failed to switch to display {}: {}", display_id, e);
                }
            }
        } else {
            error!("Failed to get UUID for display {}", display_id);
        }
    }

    /// Check for display configuration changes and handle appropriately
    ///
    /// On macOS, when displays are disconnected and reconnected, ScreenCaptureKit
    /// caches stale display IDs. This method detects such changes and either:
    /// Check if screen capture is fundamentally broken (SCK system-level failure).
    ///
    /// If recording has been active for 60+ seconds and no source has ever become
    /// ready, SCK is likely broken at the system level (e.g., after sleep/wake on
    /// certain macOS configurations). Shows a modal alert telling the user to
    /// restart their Mac.
    fn check_capture_health(&mut self) {
        const CAPTURE_HEALTH_TIMEOUT: Duration = Duration::from_secs(180);

        if self.restart_alert_shown
            || self.any_source_ever_ready
            || self.is_paused
            || self.current_session.is_none()
        {
            return;
        }

        // Check if recording has been active long enough
        let Some(start_ns) = self.recording_start_ns else {
            return;
        };
        let current_ns = self.capture_ctx.get_video_frame_time().unwrap_or(start_ns);
        let elapsed = Duration::from_nanos(current_ns.saturating_sub(start_ns));
        if elapsed < CAPTURE_HEALTH_TIMEOUT {
            return;
        }

        error!(
            "No capture source has become ready in {:?} since recording started — \
             screen capture appears broken at the system level",
            elapsed
        );
        self.restart_alert_shown = true;

        #[cfg(target_os = "macos")]
        {
            extern "C" {
                fn show_restart_mac_alert();
            }
            unsafe {
                show_restart_mac_alert();
            }
        }
    }

    /// Linux: detect a capture source dying *mid-recording* (it was healthy, then stopped
    /// producing frames) — e.g. the user closes the portal ScreenCast session via the
    /// system "stop sharing" control, or the portal/PipeWire stream is torn down. Unlike
    /// `check_capture_health` (which only catches "never became ready" at startup), this
    /// catches loss after the source had been ready. On confirmed loss it stops recording,
    /// flags `capture_lost` (so a restart is refused until setup re-establishes the portal
    /// session), and notifies the user. macOS has its own source-recovery path, so this is
    /// Linux-only.
    #[cfg(target_os = "linux")]
    async fn check_capture_alive(&mut self) {
        // Short debounce: long enough to ride out a single transient blip, short enough to
        // catch a portal teardown before the user can react and click again. (The old 3s
        // grace lost that race during rapid use, so `capture_lost` was often never set.)
        const CAPTURE_LOSS_DEBOUNCE: Duration = Duration::from_millis(300);

        // Wayland-only: detects xdg-desktop-portal ScreenCast teardown (the system "stop
        // sharing" control). X11 XSHM/XComposite has no such session, so it's a no-op.
        // (Compile-time cfg(linux) + this runtime guard == Wayland.)
        if !is_wayland_session() || self.capture_lost {
            return;
        }

        // Only while actively recording. Outside recording a source may legitimately report
        // 0x0 (e.g. the stream idles), which would false-trigger; and the short debounce
        // already wins the race against rapid clicking, so watching the idle state isn't
        // needed. `capture_was_ready` resets here so each recording re-derives it.
        if self.current_session.is_none() || self.is_paused {
            self.capture_loss_since = None;
            self.capture_was_ready = false;
            self.last_alive_target = None;
            return;
        }

        // Single-active (scene-per-app) capture changes the active source on every focus
        // switch, and neither kind of switch is a teardown:
        //   * focusing an untracked app shows the blank scene (no active source) by design
        //     (`blank_video_on_untracked_app`) — recording legitimately continues blank;
        //   * focusing another tracked app shows a source that resumes from pause and reports
        //     `(0,0)` for a moment.
        // So skip the blank case entirely, and when the target changes reset readiness so the
        // freshly-shown source gets the same warm-up grace a startup source gets. A genuine
        // teardown of the *currently active, already-ready* app's source is still caught below
        // (its target is unchanged, `capture_was_ready` is true, and it goes `(0,0)`).
        if self.single_active_app_capture {
            let active_target = self.capture_ctx.active_capture_app().map(|s| s.to_string());
            if active_target.is_none() {
                self.capture_loss_since = None;
                self.capture_was_ready = false;
                self.last_alive_target = None;
                return;
            }
            if active_target != self.last_alive_target {
                self.last_alive_target = active_target;
                self.capture_loss_since = None;
                self.capture_was_ready = false;
                return;
            }
        }

        // Assume alive on a query error (never false-stop on a transient query failure).
        let ready = self.capture_ctx.active_source_is_ready().unwrap_or(true);
        if ready {
            self.capture_was_ready = true;
            self.capture_loss_since = None;
            return;
        }
        // Not ready, but only a *loss* if this source had become ready — otherwise it's a
        // fresh source still warming up (Wayland sources report 0x0 until the portal
        // negotiates), which must not be misread as a teardown.
        if !self.capture_was_ready {
            return;
        }
        let since = *self.capture_loss_since.get_or_insert_with(Instant::now);
        if since.elapsed() < CAPTURE_LOSS_DEBOUNCE {
            return;
        }

        // Confirmed: a previously-live capture source is now dead (portal session closed).
        warn!("Capture source died (screen-share session closed) — stopping and invalidating");
        self.capture_lost = true;
        self.capture_loss_since = None;
        self.capture_was_ready = false;
        self.stop_recording().await.ok();
        write_recording_state(PersistedRecordingState::Stopped);
        self.send_status_force(EngineStatus::Error(
            "Screen capture was stopped — recording ended.".to_string(),
        ));
        // Invalidate the dead source so it can never be silently reused; the next start must
        // re-establish it (and is refused by the `capture_lost` gate until setup is re-run).
        self.capture_ctx.teardown_capture();
        crate::ui::notify_linux::notify(
            "crowd-cast: recording stopped",
            "The screen capture session was closed, so recording has ended. Re-run setup \
             (crowd-cast --setup) to choose what to capture again.",
        )
        .await;
    }

    /// Reinitialize capture after a display change (in-place, no process restart).
    ///
    /// Uses in-place source recreation to avoid SIGSEGV crashes that occur when
    /// creating SCK sources in a fresh OBS context after sleep/wake. Sources may
    /// initially report 0x0 dimensions — the watchdog retries indefinitely until
    /// SCK delivers frames.
    async fn check_display_changes(&mut self) {
        // Check if display configuration changed (macOS only, no-op on other platforms)
        let Some(event) = self.display_monitor.check_for_changes() else {
            // No change event — but verify the canvas still matches the live display set.
            // Change detection compares against its own last snapshot; if that snapshot and
            // the canvas were built from mode reads taken at different instants during
            // display-attach flux (observed live: a monitor reattaching mid-rotation), the
            // canvas is wrong while the detector sees "no change" forever. Converge instead
            // of trusting history. Throttled to ~1s; skipped mid-reinit windows by the same
            // settle-gated reinit path it triggers.
            #[cfg(target_os = "macos")]
            {
                let now = std::time::Instant::now();
                let due = self
                    .last_canvas_convergence_check
                    .map(|t| now.duration_since(t) >= Duration::from_secs(1))
                    .unwrap_or(true);
                if due {
                    self.last_canvas_convergence_check = Some(now);
                    if let Some(expected) = self.capture_ctx.expected_canvas() {
                        let actual = self.capture_ctx.canvas_dimensions();
                        if actual != (0, 0) && expected != actual {
                            warn!(
                                "Canvas diverged from display set ({}x{} in use vs {}x{} expected); reinitializing",
                                actual.0, actual.1, expected.0, expected.1
                            );
                            let settled = wait_for_displays_to_settle().await;
                            // Prefer a fresh-context restart once settled (same rationale as
                            // the event path); execs when settled, else in-place this pass.
                            #[cfg(no_tray)]
                            let _ = settled;
                            #[cfg(not(no_tray))]
                            if settled {
                                self.restart_for_display_change().await;
                            }
                            let restart_recording = self.current_session.is_some();
                            self.reinitialize_capture_for_display_change(restart_recording)
                                .await;
                            // This path rebuilds the very sources the blackness probe taps,
                            // then returns without reaching the re-arm block below — so
                            // re-arm the black-output ladder here too, or a clock built
                            // against the OLD sources escalates the instant the new ones
                            // come up. (`capture_dead_since` has the same gap at this call
                            // site; left alone deliberately — changing the existing
                            // dead-source watchdog's behavior is out of scope here.)
                            #[cfg(not(no_tray))]
                            {
                                self.blind_since.clear();
                                self.blind_content_seen.clear();
                                // Fresh source generation, fresh restart/alert budget (the
                                // exec-surviving marker still throttles cross-process).
                                self.blind_alerted_keys.clear();
                                self.blind_restarted_keys.clear();
                            }
                        }
                    }
                }
            }
            return;
        };

        // Settle-gate: at wake the display list flaps for a few seconds, and
        // recreating SCK sources mid-flux is what crashed the mac-capture plugin
        // (CFUUIDCreateString on a display UUID that doesn't resolve at that
        // instant — the "gone after wake" incident). Wait for the display set to
        // hold still before tearing sources down; recording keeps running while
        // we wait. Bounded and fail-open: after ~8s we proceed regardless, which
        // is no worse than the old behavior.
        #[cfg(target_os = "macos")]
        let settled = wait_for_displays_to_settle().await;
        // `settled` drives the restart below, which is compiled out under `no_tray`.
        #[cfg(all(target_os = "macos", no_tray))]
        let _ = settled;

        // macOS: once the display set has *settled*, re-bind capture via a fresh OBS context —
        // the reliable cure for ScreenCaptureKit (an in-place recreate leaves sources 0-dim:
        // the Firefox-dead-after-lid regression). Fires on EVERY settled display change (lid
        // open/close, dock, resolution change). Gated on `settled` because restarting into
        // continued flux is what crash-looped SCK init historically (#56); if it never settles
        // we fall through to the non-crashing in-place reinit instead. AllDisconnected is
        // excluded (nothing to capture — wait for reconnection). Execs — never returns.
        // Non-macOS keeps the in-place path (a restart tears down the SNI tray on Linux).
        #[cfg(all(target_os = "macos", not(no_tray)))]
        if settled && !matches!(event, DisplayChangeEvent::AllDisconnected) {
            self.restart_for_display_change().await;
        }

        // Reached on non-macOS, on macOS AllDisconnected, or when the backoff deferred the
        // restart above. Re-arm the per-app dead clocks so the watchdog gives the reinitialized
        // sources the full grace period before escalating. (Per-app restart markers are left
        // alone — a display change doesn't prove any wedge is resolved; only an app's own
        // recovery clears its marker.)
        #[cfg(all(target_os = "macos", not(no_tray)))]
        {
            self.capture_dead_since.clear();
            // Same re-arm for the black-output ladder: the sources are being rebuilt, so a
            // blind clock accumulated against the OLD ones must not escalate the instant the
            // new ones come up. (Restart markers are left alone, as above.) The in-process
            // restart/alert de-dupes reset with the source generation too.
            self.blind_since.clear();
            self.blind_alerted_keys.clear();
            self.blind_restarted_keys.clear();
            // "This source has produced real content" is a fact about the source set that
            // produced it, and that set is being torn down — a display-change/unlock rebuild
            // is one of the moments that births a black-at-birth source, so the ladder has to
            // re-arm rather than stay disabled by the old sources' good behavior.
            self.blind_content_seen.clear();
        }

        let restart_recording = self.current_session.is_some();

        match event {
            DisplayChangeEvent::OriginalReturned {
                display_id,
                uuid: _,
                display_name,
            } => {
                // Same display returned (e.g., wake from sleep) — light reinit
                // (same resolution expected, just recreate sources in-place).
                info!(
                    "Original display '{}' (id={}) returned, reinitializing sources in-place",
                    display_name, display_id
                );

                if restart_recording {
                    self.stop_recording().await.ok();
                }

                match self.capture_ctx.fully_recreate_sources() {
                    Ok(count) => {
                        info!(
                            "Recreated {} source(s) for display '{}'",
                            count, display_name
                        );
                        if let Ok(res) = get_main_display_resolution() {
                            self.display_resolution = res;
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to recreate sources for display '{}': {}",
                            display_name, e
                        );
                    }
                }

                if restart_recording {
                    if let Err(e) = self.start_recording().await {
                        error!("Failed to restart recording after display change: {}", e);
                    }
                }
            }

            DisplayChangeEvent::SwitchedToNew {
                from_id,
                from_name,
                to_id,
                to_name,
                to_uuid: _,
            } => {
                // Different display — reset video resolution and recreate sources.
                info!(
                    "Display changed: '{}' (id={}) -> '{}' (id={}), reinitializing in-place",
                    from_name, from_id, to_name, to_id
                );

                self.reinitialize_capture_for_display_change(restart_recording)
                    .await;
            }

            DisplayChangeEvent::AllDisconnected => {
                info!("All displays disconnected, waiting for reconnection...");
            }
        }
    }

    /// macOS: restart the process for a fresh capture context after a *settled* display change.
    /// A fresh OBS context is the only reliable way to re-bind ScreenCaptureKit sources — an
    /// in-place recreate leaves them 0-dim (the Firefox-dead-after-lid regression). This
    /// restores the original behavior (#43); #56 reverted it because restarting mid-flux
    /// crashed SCK init and crash-looped. That trigger is handled by the caller's settle-gate:
    /// it only reports settled once the display set is stable AND the main-display UUID is
    /// resolvable — exactly the input SCK init needs — so a settled restart can't hit it.
    ///
    /// Deliberately NOT rate-limited by `restart_allowed_with_backoff` (unlike the dead-source
    /// path): we WANT to restart on every settled display change — every lid open/close, dock,
    /// resolution change — reliable capture over smoothness, and the backoff was what fell back
    /// to the broken in-place path when it deferred. Dropping it is safe here because (a) the
    /// settle-gate prevents the mid-flux crash, (b) its two-read requirement already rate-limits
    /// this to ~once per 1.6s, and (c) these are CLEAN restarts (exit 0), which never count
    /// toward launchd's crash throttle — so no number of them can strand the app the way #56's
    /// crash (exit 1) loops did. Execs — never returns.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    async fn restart_for_display_change(&mut self) {
        info!("Display change settled — restarting for a fresh capture context");
        self.input_backend.stop();
        self.stop_recording().await.ok();
        restart_process(); // exec()s — never returns
    }

    /// Stop-if-recording -> reset video/canvas + recreate sources -> restart. Shared by the
    /// display-change events and the macOS canvas convergence check.
    async fn reinitialize_capture_for_display_change(&mut self, restart_recording: bool) {
        if restart_recording {
            self.stop_recording().await.ok();
        }

        let reset_ok = match self.capture_ctx.reset_video_and_recreate_sources() {
            Ok(()) => {
                info!("Reset video and recreated sources");
                if let Ok(res) = get_main_display_resolution() {
                    self.display_resolution = res;
                }
                true
            }
            Err(e) => {
                error!("Failed to reset video: {}", e);
                false
            }
        };

        let mut recording_restored = true;
        if restart_recording {
            if let Err(e) = self.start_recording().await {
                error!("Failed to restart recording after display change: {}", e);
                recording_restored = false;
            }
        }

        // Windows: a failed in-place reinit wedges the OBS video pipeline. `obs_reset_video()`
        // returning an error (its output/encoder was still active, e.g. a display flapping fast
        // enough that the previous teardown had not finished) leaves the context in a state
        // where every later `output.start()` fails — recording stays silently off indefinitely,
        // through auto-start AND the tray button, until the process is manually restarted
        // (PDOOM-1422: a 2-monitor sleep/DP bounce cost ~19h of recording, recovered instantly by
        // a restart). A fresh process reliably clears it — the same cure the dead-source ladder
        // uses (#134). Backoff-guarded (shared budget) so a still-flapping display re-firing this
        // handler cannot restart-loop. macOS/Linux keep today's log-and-continue behaviour: the
        // display-change path is stable there, so we do not perturb it (Windows-only by request).
        #[cfg(target_os = "windows")]
        if (!reset_ok || !recording_restored) && restart_allowed_even_during_sign_in() {
            error!(
                "Display-change reinit failed to restore capture (reset_ok={reset_ok}, \
                 recording_restored={recording_restored}); restarting for a fresh OBS context \
                 (PDOOM-1422)"
            );
            self.input_backend.stop();
            self.stop_recording().await.ok();
            restart_process(); // spawns a replacement and exits — never returns
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (reset_ok, recording_restored);
    }

    /// Windows: the session was locked. Pause the recording like an idle pause, so the first
    /// input after unlock resumes it; until then input is dropped (handle_input_event).
    /// Before this the lock screen was recorded, including password entry, until the 120 s
    /// idle pause (PDOOM-1930).
    #[cfg(target_os = "windows")]
    fn handle_session_locked(&mut self) {
        if self.session_locked {
            return;
        }
        self.session_locked = true;
        self.last_lock_check = Instant::now();
        if self.current_session.is_none() || self.is_paused {
            info!("Session locked");
            return;
        }
        info!("Session locked; pausing recording");
        self.idle_paused = true;
        if !self.pause_recording() {
            // Same as a failed idle pause: still recording, so don't claim the pause. Input
            // stays dropped while locked, and poll_session_lock retries the pause.
            warn!("Pause on lock did not take; still recording, input dropped until unlock");
            self.idle_paused = false;
        }
    }

    /// Windows: the session was unlocked. If this process set up its capture while locked,
    /// restart for a fresh one (PDOOM-1930); otherwise the next input resumes recording.
    #[cfg(target_os = "windows")]
    async fn handle_session_unlocked(&mut self) {
        if !self.session_locked {
            return;
        }
        self.session_locked = false;
        if self.restart_on_unlock {
            info!("Session unlocked; restarting for a capture set up on the desktop (PDOOM-1930)");
            self.input_backend.stop();
            self.stop_recording().await.ok();
            restart_process(); // spawns a replacement and exits; never returns
        }
        info!("Session unlocked; recording resumes on the next input");
    }

    /// Windows: while locked, re-check the lock state every 2 s, so a missed unlock
    /// notification can't keep the recording paused. An unknown state counts as unlocked.
    #[cfg(target_os = "windows")]
    async fn poll_session_lock(&mut self) {
        if !self.session_locked || self.last_lock_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_lock_check = Instant::now();
        if crate::crash_win::session_is_locked() != Some(true) {
            info!("Session no longer locked (unlock seen by polling)");
            self.handle_session_unlocked().await;
            return;
        }
        // Still locked. If the pause on lock did not take (OBS refuses a pause before the
        // first frame is encoded, PDOOM-1450), try again rather than record the lock screen
        // until the idle timeout.
        if self.current_session.is_some() && !self.is_paused {
            self.idle_paused = true;
            if self.pause_recording() {
                info!("Recording paused on the second try while locked");
            } else {
                self.idle_paused = false;
            }
        }
    }

    /// Handle idle timeout - pause recording when user is inactive
    ///
    /// Called when no input event has been recorded
    /// for the configured idle_timeout duration. Pauses both video recording
    /// and input capture to save resources and storage.
    fn handle_idle_timeout(&mut self) {
        // Don't pause if already paused or no recording in progress
        if self.current_session.is_none() || self.is_paused {
            return;
        }

        info!(
            "No recorded actions for {:?}, pausing capture...",
            self.idle_timeout
        );

        self.idle_paused = true;
        // pause_recording() skips its generic "Recording paused" toast while
        // `idle_paused` is set (see the !idle_paused gate there), so the
        // idle-specific toast below is the only one the user sees.
        if self.pause_recording() {
            if self.config.recording.notify_on_start_stop && notifications_authorized() {
                show_idle_paused_notification();
            }
        } else {
            // OBS refused the pause and it did not take (PDOOM-1450): the output is still
            // recording and the keylog is still aligned to it, so do NOT claim an idle pause
            // (no toast, no `idle_paused` intent, no `is_paused`). Push the idle deadline out
            // by treating now as the last recorded action, so the next attempt fires one idle
            // interval from here instead of spinning against a deadline already in the past.
            // The false pause clears once a frame is encoded, so a later retry succeeds.
            warn!(
                "Idle pause did not take; staying in recording state and retrying after the \
                 next idle interval"
            );
            self.idle_paused = false;
            self.last_recorded_action_time = Instant::now();
        }
    }

    /// Resume recording after idle-pause when user activity is detected
    ///
    /// Called when any user input is detected while in idle-paused state.
    /// Resumes video recording and input capture.
    fn resume_from_idle(&mut self) {
        if !self.idle_paused {
            return;
        }

        info!("User activity detected, resuming capture from idle...");

        // resume_recording() skips its generic "Recording resumed" toast while
        // `idle_paused` is still set (see the !idle_paused gate there), so the
        // idle-specific toast below is the only one the user sees.
        self.resume_recording();
        if self.is_paused {
            return;
        }
        self.idle_paused = false;
        self.last_recorded_action_time = Instant::now();

        if self.config.recording.notify_on_start_stop && notifications_authorized() {
            show_idle_resumed_notification();
        }
    }

    /// Warn (once per low-disk episode) if free space on the recording volume is
    /// running out. Recording into a full disk fails silently, so surface it.
    fn check_low_disk_space(&mut self) {
        if self.current_session.is_none() {
            return;
        }
        if self.last_disk_check.elapsed() < DISK_CHECK_INTERVAL {
            return;
        }
        self.last_disk_check = Instant::now();

        let dir = self
            .config
            .recording
            .output_directory
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("crowd-cast-recordings"));
        let Some(free) = free_space_bytes(&dir) else {
            return;
        };

        if free < LOW_DISK_THRESHOLD_BYTES {
            if !self.low_disk_warned {
                self.low_disk_warned = true;
                let free_mb = free / (1024 * 1024);
                warn!(
                    "Low disk space: {} MB free on the recording volume; recording may stop soon",
                    free_mb
                );
                if notifications_authorized() {
                    show_low_disk_notification(free_mb);
                }
            }
        } else if self.low_disk_warned {
            self.low_disk_warned = false;
            info!("Disk space recovered above the low-space threshold");
        }
    }

    /// Poll the frontmost application and update capture state
    async fn poll_frontmost_app(&mut self) {
        // Ignore the agent's own app being frontmost (our Settings/wizard window
        // has focus): that's the user in our UI, not leaving their tracked app,
        // so hold the poll's capture/status state. Windows tray and menu clicks
        // never reach here: the provider masks our hidden tray window and keeps
        // reporting the previous app (filter_self in frontmost.rs), which also
        // protects the frontmost_capture_state callers that bypass this poll
        // guard (segment rotation, recording start/resume, app switches).
        if get_frontmost_app()
            .map(|a| crate::config::is_agent_self(&a.bundle_id))
            .unwrap_or(false)
        {
            return;
        }
        // Keep app tracking fresh even while paused so state is accurate on resume.
        let (frontmost_app, should_capture) = self.frontmost_capture_state();
        let desired_target =
            self.desired_video_target_for_frontmost(frontmost_app.as_deref(), should_capture);
        if self.single_active_app_capture && self.current_session.is_some() {
            // GNOME Wayland follow-focus: re-point the focused target app's capture to the
            // window the user is actually on (a within-app window switch, a window created
            // after capture started, or an app launched after startup) before any scene
            // switch. No-op off GNOME dynamic capture.
            #[cfg(target_os = "linux")]
            self.gnome_follow_focus(frontmost_app.as_deref(), should_capture);
            // Multi-monitor per-app placement: position + scale the active app's window for the
            // monitor it sits on (1080-short-edge normalized; see monitor_layout.rs — same rule
            // as Windows, output == canvas so nothing is re-capped downstream).
            // Session-agnostic (GNOME extension geometry / X11 RandR); de-duped and a no-op off
            // single-active mode or until the source has dimensions.
            #[cfg(target_os = "linux")]
            self.capture_ctx.apply_monitor_fit_to_active();
            self.schedule_app_switch(desired_target.clone());
            self.apply_due_app_switch().await;
            self.rearm_capture_recovery_if_needed(should_capture, desired_target.as_deref());
        }

        // Don't update capture state if paused.
        if self.is_paused {
            return;
        }

        // Update capture state (only capture if recording, the app is allowed, and video is ready)
        let is_recording = self.current_session.is_some();
        if is_recording {
            self.maybe_emit_context_transition(should_capture);
        }
        self.update_capture_enabled(should_capture, desired_target.as_deref());

        // Update status
        if is_recording {
            if self.capture_enabled {
                self.send_status(EngineStatus::Capturing {
                    event_count: self.buffered_input_event_count(),
                });
            } else if !self.is_paused {
                self.send_status(EngineStatus::RecordingBlocked);
            }
            // If paused, don't change status - keep showing Paused
        }
    }

    /// Handle an input event
    async fn handle_input_event(&mut self, event: InputEvent) {
        // Windows: nothing typed while the session is locked is recorded (the lock screen takes
        // the password), and it must not resume the paused recording (PDOOM-1930).
        #[cfg(target_os = "windows")]
        if self.session_locked {
            return;
        }

        let mut transition_target = None;

        // Auto-resume from idle only when frontmost app is capturable
        if self.idle_paused {
            let (should_capture, desired_target) =
                self.sync_single_active_capture_state_for_input().await;
            if should_capture {
                self.resume_from_idle();
                self.update_capture_enabled(should_capture, desired_target.as_deref());
                if self.should_buffer_transition_input(should_capture, desired_target.as_deref()) {
                    transition_target = desired_target;
                }
            } else {
                return;
            }
        } else if self.single_active_app_capture
            && self.current_session.is_some()
            && (self.pending_app_switch.is_some()
                || self.pending_capture_watchdog.is_some()
                || !self.capture_enabled
                || !matches!(&event.event, EventType::MouseMove(_)))
        {
            let (should_capture, desired_target) =
                self.sync_single_active_capture_state_for_input().await;
            if self.should_buffer_transition_input(should_capture, desired_target.as_deref()) {
                transition_target = desired_target;
            }
        }

        // Track user activity for idle detection when on a tracked app.
        // Uses should_capture (frontmost app is tracked) rather than capture_enabled
        // (which also requires source readiness). This way:
        // - On a tracked app with source not ready: timestamp updates, no spurious idle
        // - On an untracked app: timestamp goes stale, idle fires after timeout
        if self.current_session.is_some()
            && self
                .config
                .should_capture_app(self.last_frontmost_app.as_deref().unwrap_or(""))
        {
            self.last_recorded_action_time = Instant::now();
        }

        // Only buffer events if capture is enabled
        if !self.capture_enabled {
            if let Some(target_app) = transition_target.as_deref() {
                self.buffer_transition_input_event(target_app, event);
            }
            return;
        }

        let adjusted_event = self.adjust_input_event_timestamp(event);

        self.buffer_input_event(adjusted_event);

        // Check if buffer should be flushed (e.g., every N events or time interval)
        if self.event_buffer.len() >= 10000 {
            if let Err(e) = self.flush_event_buffer().await {
                error!("Failed to flush event buffer: {}", e);
            }
        }
    }

    /// Flush the event buffer to disk (for periodic flushing during long segments)
    ///
    /// This drains the buffer to bound memory usage. Events are saved to numbered
    /// partial files that will be combined with the main segment file at rotation.
    async fn flush_event_buffer(&mut self) -> Result<()> {
        if self.event_buffer.is_empty() {
            return Ok(());
        }

        // Generate a unique partial file name using timestamp to allow multiple flushes
        let segment_id = self.current_segment_id();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let flush_path = self.output_dir.join(format!(
            "input_{}_partial_{}.msgpack",
            segment_id, timestamp
        ));

        // Drain the buffer to bound memory usage
        let events = self.drain_event_buffer();
        let event_count = events.len();
        let bytes = rmp_serde::to_vec(&events)?;
        tokio::fs::write(&flush_path, bytes).await?;

        debug!(
            "Partial flush: {} events to {:?} (buffer cleared)",
            event_count, flush_path
        );

        Ok(())
    }
}

/// Create command and status channels for the engine
pub fn create_engine_channels() -> (
    mpsc::Sender<EngineCommand>,
    mpsc::Receiver<EngineCommand>,
    broadcast::Sender<EngineStatus>,
    broadcast::Receiver<EngineStatus>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (status_tx, status_rx) = broadcast::channel(16);
    (cmd_tx, cmd_rx, status_tx, status_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_the_recording_state_waits_for_a_blocked_file() {
        let dir = std::env::temp_dir().join(format!("cc-state-{}", uuid::Uuid::new_v4()));
        let path = dir.join("recording_state");
        // A directory in its place makes the write fail.
        std::fs::create_dir_all(&path).unwrap();
        let state = PersistedRecordingState::SignedOut;
        assert!(write_recording_state_to(&path, state).is_err());
        let blocked = path.clone();
        let unblock = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            std::fs::remove_dir(blocked).unwrap();
        });
        write_recording_state_to(&path, state).unwrap();
        unblock.join().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "signed_out");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn signing_in_resumes_what_signing_out_stopped_but_not_a_stop() {
        use PersistedRecordingState::{Recording, SignedOut, Stopped};
        assert!(sign_in_starts_recording(SignedOut, false, false)); // after a restart
        assert!(sign_in_starts_recording(Recording, true, false)); // the first sign-in
        // "signed_out" could not be saved, so the file has the old state or is empty.
        assert!(sign_in_starts_recording(Recording, false, true));
        assert!(sign_in_starts_recording(Stopped, false, true));
        // The user's own Stop, and the "signed in" that every start sends.
        assert!(!sign_in_starts_recording(Stopped, false, false));
        assert!(!sign_in_starts_recording(Stopped, true, false));
        assert!(!sign_in_starts_recording(Recording, false, false));
    }

    // Startup capture watchdog decisions (PDOOM-1782). Pure functions only: arming the real
    // watchdog in a test would spawn a thread that restarts the installed agent after 60s.
    mod startup_capture_watchdog {
        use super::*;

        const TICK: Duration = Duration::from_secs(1);

        const LIMIT_TICKS: usize = 120;

        /// One tick: (progressed, display_awake, wall-clock seconds the tick took).
        type Tick = (bool, bool, u64);
        const AWAKE: Tick = (false, true, 1);
        const ASLEEP: Tick = (false, false, 1);

        /// Run the stall clock over a sequence of ticks.
        fn run(ticks: &[Tick]) -> Duration {
            ticks
                .iter()
                .fold(Duration::ZERO, |stalled, &(progressed, awake, wall)| {
                    startup_stall_after_tick(
                        stalled,
                        progressed,
                        awake,
                        TICK,
                        Duration::from_secs(wall),
                    )
                })
        }

        fn ticks(parts: &[(Tick, usize)]) -> Vec<Tick> {
            parts
                .iter()
                .flat_map(|&(t, n)| std::iter::repeat(t).take(n))
                .collect()
        }

        #[test]
        fn limit_matches_the_tick_count() {
            assert_eq!(STARTUP_SETUP_STALL_LIMIT, TICK * LIMIT_TICKS as u32);
        }

        #[test]
        fn stall_counts_awake_ticks_without_progress() {
            assert_eq!(
                run(&ticks(&[(AWAKE, LIMIT_TICKS)])),
                STARTUP_SETUP_STALL_LIMIT
            );
            assert!(run(&ticks(&[(AWAKE, LIMIT_TICKS - 1)])) < STARTUP_SETUP_STALL_LIMIT);
        }

        #[test]
        fn progress_resets_the_stall() {
            // A slow but progressing setup (one source just under the limit apart) never stalls.
            let progressed: Tick = (true, true, 1);
            let mut all = Vec::new();
            for _ in 0..10 {
                all.extend(ticks(&[(AWAKE, LIMIT_TICKS - 2), (progressed, 1)]));
            }
            assert_eq!(run(&all), Duration::ZERO);
        }

        #[test]
        fn asleep_display_resets_the_stall() {
            // Lid closed partway through: the ticks before sleep do not carry over to the wake.
            assert_eq!(
                run(&ticks(&[(AWAKE, 100), (ASLEEP, 1), (AWAKE, 50)])),
                Duration::from_secs(50)
            );
            // Asleep for any length of time never reaches the limit.
            assert_eq!(run(&ticks(&[(ASLEEP, 10_000)])), Duration::ZERO);
        }

        #[test]
        fn a_tick_that_spanned_a_system_sleep_resets_the_stall() {
            // Even if the display were wrongly reported awake during dark wakes, each sleep
            // between them shows up as one long tick and resets the count.
            let spanned_sleep: Tick = (false, true, 900);
            let dark_wake = ticks(&[(AWAKE, 40), (spanned_sleep, 1)]);
            let night: Vec<Tick> = std::iter::repeat(dark_wake).take(50).flatten().collect();
            assert_eq!(run(&night), Duration::ZERO);
            // Five wall seconds is still an ordinary (slow) tick.
            let slow: Tick = (false, true, 5);
            assert_eq!(run(&ticks(&[(slow, 3)])), Duration::from_secs(3));
        }

        #[test]
        fn stuck_after_wake_still_stalls() {
            // The 2026-11-13 shape: request issued in a dark wake, lid opened hours later, no
            // answer ever. Once awake for the limit, the watchdog fires.
            let woke: Tick = (false, true, 3_600);
            assert_eq!(
                run(&ticks(&[(ASLEEP, 600), (woke, 1), (AWAKE, LIMIT_TICKS)])),
                STARTUP_SETUP_STALL_LIMIT
            );
        }

        #[test]
        fn first_stall_only_restarts() {
            // Most first stalls are a request lost to a Mac going to sleep: replayd is fine.
            for replayd_due in [false, true] {
                for notified in [false, true] {
                    assert_eq!(
                        startup_stall_step(false, replayd_due, notified),
                        StartupStallStep::Restart
                    );
                }
            }
        }

        #[test]
        fn repeated_stall_restarts_replayd_before_notifying() {
            // The restarted process stalled too: restart replayd first.
            assert_eq!(
                startup_stall_step(true, true, false),
                StartupStallStep::ResetReplaydThenRestart
            );
            // replayd already restarted within the hour: notify.
            assert_eq!(
                startup_stall_step(true, false, false),
                StartupStallStep::NotifyThenRestart
            );
            // ...once.
            assert_eq!(
                startup_stall_step(true, false, true),
                StartupStallStep::Restart
            );
        }

        #[test]
        fn markers_are_distinct_and_not_app_ids() {
            // All share the per-app capture-dead map with bundle ids and process names, which
            // never contain ':'.
            let markers = [
                STARTUP_SETUP_STALLED_MARKER,
                STARTUP_SETUP_ALERTED_MARKER,
                REPLAYD_RESET_MARKER,
            ];
            for (i, a) in markers.iter().enumerate() {
                assert!(a.contains(':'));
                for b in &markers[i + 1..] {
                    assert_ne!(a, b);
                }
            }
        }
    }

    // The dead-source escalation decision (dead_source_action) is macOS-only; gate its tests.
    // Per-app STATE isolation (dead clock / alerted set / restart marker keyed by app) is a
    // call-site property; these tests cover the pure decision the call sites feed.
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    mod escalation {
        use super::*;

        const AFTER: Duration = Duration::from_secs(12);
        fn dead(secs: u64) -> Duration {
            Duration::from_secs(secs)
        }

        #[test]
        fn waits_until_dead_long_enough() {
            // Below the threshold → do nothing, regardless of the other flags.
            assert_eq!(
                dead_source_action(dead(11), true, AFTER, false, false, false),
                DeadSourceAction::Wait
            );
            // At/over the threshold, first failure for this app → restart.
            assert_eq!(
                dead_source_action(dead(12), true, AFTER, false, false, false),
                DeadSourceAction::Restart
            );
        }

        #[test]
        fn never_acts_when_preconditions_unmet() {
            // No live/unpaused session → Wait even if dead for ages (a restart would wrongly
            // un-pause; with no session there is nothing to recover) — at any escalation stage.
            assert_eq!(
                dead_source_action(dead(300), false, AFTER, false, false, false),
                DeadSourceAction::Wait
            );
            assert_eq!(
                dead_source_action(dead(300), false, AFTER, false, true, false),
                DeadSourceAction::Wait
            );
        }

        #[test]
        fn restart_then_alert_then_hold() {
            // The loop guard, per app: first failure restarts; still-dead-after-restart alerts
            // ONCE; then holds — never restarting or re-alerting for that app again until its
            // own source recovers (which the call site detects and clears its state).
            assert_eq!(
                dead_source_action(dead(12), true, AFTER, false, false, false),
                DeadSourceAction::Restart
            );
            assert_eq!(
                dead_source_action(dead(12), true, AFTER, false, true, false),
                DeadSourceAction::Alert
            );
            assert_eq!(
                dead_source_action(dead(9999), true, AFTER, false, true, true),
                DeadSourceAction::Hold
            );
        }

        #[test]
        fn window_less_never_restarts_or_alerts() {
            // A window-less app is exempt from EVERY restart/alert path — a fresh process
            // cannot conjure a window (PDOOM-1274, Siemens NX tool windows) — at any ladder
            // stage and however long dead.
            assert_eq!(
                dead_source_action(dead(60), true, AFTER, true, false, false),
                DeadSourceAction::PauseOnly
            );
            assert_eq!(
                dead_source_action(dead(60), true, AFTER, true, true, false),
                DeadSourceAction::PauseOnly
            );
            assert_eq!(
                dead_source_action(dead(60), true, AFTER, true, true, true),
                DeadSourceAction::PauseOnly
            );
        }

        #[test]
        fn window_less_pauses_after_threshold() {
            // Give a closing/reopening window a beat (< DEAD_PAUSE_AFTER → Wait), then pause.
            assert_eq!(
                dead_source_action(dead(4), true, AFTER, true, false, false),
                DeadSourceAction::Wait
            );
            assert_eq!(
                dead_source_action(dead(5), true, AFTER, true, false, false),
                DeadSourceAction::PauseOnly
            );
            assert_eq!(
                dead_source_action(dead(9999), true, AFTER, true, false, false),
                DeadSourceAction::PauseOnly
            );
        }

        #[test]
        fn window_less_respects_preconditions() {
            // Preconditions stay the FIRST guard: no live/unpaused session → never PauseOnly
            // (pausing again while already paused would be meaningless anyway).
            assert_eq!(
                dead_source_action(dead(60), false, AFTER, true, false, false),
                DeadSourceAction::Wait
            );
        }
    }

    // Windows (#137): the per-window refinement of the dead-source ladder. Pure table tests
    // plus replays of the field sequences through a small model of the engine glue (per-app
    // marker, in-process alert de-dupe, persisted per-window records, process restarts).
    #[cfg(target_os = "windows")]
    mod window_refinement {
        use super::*;
        use crate::capture::dead_windows::{RecordKind, WindowRecords};

        const AFTER: Duration = Duration::from_secs(12);

        /// No evidence, with the bound window having stayed dead for the threshold (the
        /// normal situation at an escalation tick).
        fn facts() -> DeadWindowFacts {
            DeadWindowFacts {
                window_stayed_dead: true,
                ..DeadWindowFacts::default()
            }
        }

        #[test]
        fn wait_pause_and_hold_pass_through() {
            let all = DeadWindowFacts {
                restarted_before: true,
                known_uncapturable: true,
                owned: true,
                ready_this_process: true,
                other_window_dead: true,
                window_stayed_dead: true,
                already_alerted: true,
                uncapturable_this_process: true,
                other_window_ready: true,
                window_ready_before: true,
            };
            for a in [
                DeadSourceAction::Wait,
                DeadSourceAction::PauseOnly,
                DeadSourceAction::Hold,
            ] {
                for f in [facts(), all] {
                    let expected = match a {
                        DeadSourceAction::Wait => DeadSourceAction::Wait,
                        DeadSourceAction::PauseOnly => DeadSourceAction::PauseOnly,
                        _ => DeadSourceAction::Hold,
                    };
                    assert_eq!(refine_dead_action_for_window(&a, f), expected);
                }
            }
        }

        #[test]
        fn first_restart_for_a_window_is_always_kept() {
            // The real-wedge cure: even with every "healthy" signal, a window never restarted
            // for still gets its one restart.
            for f in [
                facts(),
                DeadWindowFacts {
                    owned: true,
                    ready_this_process: true,
                    ..facts()
                },
                DeadWindowFacts {
                    other_window_dead: true,
                    already_alerted: true,
                    ..facts()
                },
            ] {
                assert_eq!(
                    refine_dead_action_for_window(&DeadSourceAction::Restart, f),
                    DeadSourceAction::Restart
                );
            }
        }

        #[test]
        fn repeat_restart_for_the_same_window_is_treated_as_already_restarted() {
            let healthy = DeadWindowFacts {
                restarted_before: true,
                ready_this_process: true,
                ..facts()
            };
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Restart, healthy),
                DeadSourceAction::PauseOnly
            );
            let uncapturable = DeadWindowFacts {
                known_uncapturable: true,
                ..facts()
            };
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Restart, uncapturable),
                DeadSourceAction::PauseOnly
            );
            // Already alerted in this process (a kept Alert): sit tight, no hourly re-restart.
            let alerted = DeadWindowFacts {
                restarted_before: true,
                already_alerted: true,
                ..facts()
            };
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Restart, alerted),
                DeadSourceAction::Hold
            );
            // No evidence: the Alert a second restart would have led to anyway.
            let none = DeadWindowFacts {
                restarted_before: true,
                ..facts()
            };
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Restart, none),
                DeadSourceAction::Alert
            );
        }

        #[test]
        fn alert_table() {
            let alert = |f| refine_dead_action_for_window(&DeadSourceAction::Alert, f);
            // Healthy-stack evidence → pause instead of the reboot prompt.
            assert_eq!(
                alert(DeadWindowFacts {
                    ready_this_process: true,
                    ..facts()
                }),
                DeadSourceAction::PauseOnly
            );
            assert_eq!(
                alert(DeadWindowFacts {
                    known_uncapturable: true,
                    ..facts()
                }),
                DeadSourceAction::PauseOnly
            );
            assert_eq!(
                alert(DeadWindowFacts {
                    restarted_before: true,
                    owned: true,
                    ..facts()
                }),
                DeadSourceAction::PauseOnly
            );
            // Stack-wide evidence beats every healthy signal.
            assert_eq!(
                alert(DeadWindowFacts {
                    restarted_before: true,
                    owned: true,
                    known_uncapturable: true,
                    ready_this_process: true,
                    other_window_dead: true,
                    ..facts()
                }),
                DeadSourceAction::Alert
            );
            // No evidence either way → today's Alert: an unowned main window dead before and
            // after the restart with nothing ready since, or an owned window whose restart was
            // for a different window, or no facts at all.
            for f in [
                DeadWindowFacts {
                    restarted_before: true,
                    ..facts()
                },
                DeadWindowFacts {
                    owned: true,
                    ..facts()
                },
                facts(),
            ] {
                assert_eq!(alert(f), DeadSourceAction::Alert);
            }
            // A window only just bound (the app's dead clock belongs to the previous window):
            // wait for its own threshold instead of alerting on borrowed time.
            assert_eq!(
                alert(DeadWindowFacts {
                    window_stayed_dead: false,
                    ..facts()
                }),
                DeadSourceAction::Wait
            );
            // ...but healthy evidence still pauses it and stack-wide evidence cannot apply.
            assert_eq!(
                alert(DeadWindowFacts {
                    window_stayed_dead: false,
                    ready_this_process: true,
                    ..facts()
                }),
                DeadSourceAction::PauseOnly
            );
        }

        /// A small model of the engine glue around the two pure decisions, mirroring
        /// `maybe_escalate_dead_source`, `refine_dead_action_windows` and the Ok(true) arm.
        /// Restarts are modelled by `restart()`, which keeps only what survives a process
        /// restart (the per-app marker and the per-window records).
        struct Sim {
            app_marker: bool,
            alerted: bool,
            records: WindowRecords,
            ready_this_process: bool,
            dead_since_ready: std::collections::HashSet<String>,
            now: u64,
            restarts: u32,
            reboot_alerts: u32,
            gentle_notices: u32,
        }

        impl Sim {
            fn new() -> Self {
                Self {
                    app_marker: false,
                    alerted: false,
                    records: WindowRecords::default(),
                    ready_this_process: false,
                    dead_since_ready: Default::default(),
                    now: 1_800_000_000,
                    restarts: 0,
                    reboot_alerts: 0,
                    gentle_notices: 0,
                }
            }

            fn restart(&mut self) {
                self.alerted = false;
                self.ready_this_process = false;
                self.dead_since_ready.clear();
            }

            /// The app's source became ready while bound to `window`.
            fn ready(&mut self, window: &str) {
                self.app_marker = false;
                self.alerted = false;
                self.ready_this_process = true;
                self.dead_since_ready.clear();
                self.records.clear_ready(window);
            }

            /// One escalation tick with `window` bound and dead past the threshold (it has
            /// stayed bound that long). Returns the action the engine takes.
            fn dead_tick(&mut self, window: &str, owned: bool) -> DeadSourceAction {
                self.tick(window, owned, true)
            }

            /// A not-ready tick on a window that was only JUST bound (a re-point), so it has
            /// not stayed dead for the threshold itself.
            fn blip_tick(&mut self, window: &str, owned: bool) -> DeadSourceAction {
                self.tick(window, owned, false)
            }

            fn tick(&mut self, window: &str, owned: bool, stayed: bool) -> DeadSourceAction {
                if stayed {
                    self.dead_since_ready.insert(window.to_string());
                }
                let action =
                    dead_source_action(AFTER, true, AFTER, false, self.app_marker, self.alerted);
                let f = DeadWindowFacts {
                    restarted_before: self.records.has(RecordKind::Restarted, window, self.now),
                    known_uncapturable: self.records.has(
                        RecordKind::Uncapturable,
                        window,
                        self.now,
                    ),
                    owned,
                    ready_this_process: self.ready_this_process,
                    other_window_dead: self.dead_since_ready.contains(window)
                        && self.dead_since_ready.iter().any(|w| w != window),
                    window_stayed_dead: self.dead_since_ready.contains(window),
                    already_alerted: self.alerted,
                    // The #137 ladder on its own: no in-process window evidence (PDOOM-1977's
                    // facts are replayed in `pdoom_1977_*` below).
                    uncapturable_this_process: false,
                    other_window_ready: false,
                    window_ready_before: false,
                };
                let refined = refine_dead_action_for_window(&action, f);
                match refined {
                    DeadSourceAction::Restart => {
                        self.app_marker = true;
                        self.records.insert(RecordKind::Restarted, window, self.now);
                        self.restarts += 1;
                        self.restart();
                    }
                    DeadSourceAction::Alert => {
                        self.alerted = true;
                        self.reboot_alerts += 1;
                    }
                    DeadSourceAction::PauseOnly if refined != action => {
                        self.records.insert(RecordKind::Uncapturable, window, self.now);
                        if self.records.insert(RecordKind::Notified, window, self.now) {
                            self.gentle_notices += 1;
                        }
                    }
                    _ => {}
                }
                refined
            }
        }

        const MAIN: &str = "Project - Mechanical:ATL#3A0000000007643AF0:AnsysWBU.exe";
        const SOLUTION: &str = "Ansys Workbench Solution Status:#2232770:AnsysWBU.exe";
        const MESH: &str = "Ansys Workbench Mesh Status:#2232770:AnsysWBU.exe";
        const NX_MAIN: &str = "Designcenter Modeling:Afx#3A0000000180000000:ugraf.exe";
        const EDGE_BLEND: &str = "Edge Blend:NX_SURFACE_WND_DIALOG:ugraf.exe";
        const ASSEMBLY: &str = "Assembly Minimally Load - Lightweight:#2232770:ugraf.exe";

        /// The 5 Ansys and 2 NX field sequences: an owned dialog that never delivers frames,
        /// restart, the fresh process re-binds it. None may reach the reboot prompt.
        #[test]
        fn field_sequences_never_prompt_for_a_reboot() {
            for (main, dialog) in [
                (MAIN, SOLUTION),
                (MAIN, MESH),
                (MAIN, MESH),
                (MAIN, SOLUTION),
                (MAIN, MESH),
                (NX_MAIN, ASSEMBLY),
                (NX_MAIN, EDGE_BLEND),
            ] {
                let mut s = Sim::new();
                s.ready(main); // the app recorded fine before the dialog
                assert_eq!(s.dead_tick(dialog, true), DeadSourceAction::Restart);
                // Fresh process: the dialog is re-bound (it has focus) and stays dead.
                assert_eq!(s.dead_tick(dialog, true), DeadSourceAction::PauseOnly);
                // Every later tick keeps pausing; no reboot prompt, one gentle notice.
                for _ in 0..10 {
                    assert_eq!(s.dead_tick(dialog, true), DeadSourceAction::PauseOnly);
                }
                assert_eq!((s.restarts, s.reboot_alerts, s.gentle_notices), (1, 0, 1));
                // Follow-focus re-points to the main window; a tick can land before its first
                // frame. That is not a second dead window (and the app's dead clock belongs to
                // the dialog): it waits for the main window's own threshold, no reboot prompt.
                assert_eq!(s.blip_tick(main, false), DeadSourceAction::Wait);
                assert_eq!(s.reboot_alerts, 0);
                // Back on the main window: ready, resume. The dialog stays remembered.
                s.ready(main);
                assert!(s.records.has(RecordKind::Uncapturable, dialog, s.now));
                // The dialog again later (a new instance, same identity): no restart at all.
                assert_eq!(s.dead_tick(dialog, true), DeadSourceAction::PauseOnly);
                assert_eq!((s.restarts, s.reboot_alerts, s.gentle_notices), (1, 0, 1));
            }
        }

        /// The NX flip pattern: after a kept Alert-free pause the main window recovers (which
        /// clears the per-app marker), then the same dialog dies again. Previously a second
        /// restart (and in the next process the reboot prompt); now it pauses.
        #[test]
        fn same_dialog_after_main_window_recovery_does_not_restart_again() {
            let mut s = Sim::new();
            assert_eq!(s.dead_tick(EDGE_BLEND, true), DeadSourceAction::Restart);
            s.ready(NX_MAIN);
            assert_eq!(s.dead_tick(EDGE_BLEND, true), DeadSourceAction::PauseOnly);
            assert_eq!((s.restarts, s.reboot_alerts), (1, 0));
        }

        /// The 1h prune of the per-app marker: a window dead for over an hour used to restart
        /// (and re-alert) every hour. The per-window record (24h) stops that.
        #[test]
        fn hourly_marker_expiry_does_not_restart_the_same_window_again() {
            let mut s = Sim::new();
            s.ready(MAIN);
            assert_eq!(s.dead_tick(MESH, true), DeadSourceAction::Restart);
            assert_eq!(s.dead_tick(MESH, true), DeadSourceAction::PauseOnly);
            s.app_marker = false; // the marker aged out an hour later
            assert_eq!(s.dead_tick(MESH, true), DeadSourceAction::PauseOnly);
            assert_eq!((s.restarts, s.reboot_alerts), (1, 0));
            // Same for a KEPT alert (unowned window, stack wedge): Hold, not a re-restart.
            let mut w = Sim::new();
            assert_eq!(w.dead_tick(MAIN, false), DeadSourceAction::Restart);
            assert_eq!(w.dead_tick(MAIN, false), DeadSourceAction::Alert);
            w.app_marker = false;
            assert_eq!(w.dead_tick(MAIN, false), DeadSourceAction::Hold);
            assert_eq!((w.restarts, w.reboot_alerts), (1, 1));
        }

        /// A real stack-wide wedge (the 21h incident class) where the restart does NOT cure
        /// it and everything stays dead: Restart, then the reboot Alert, exactly as before.
        #[test]
        fn stack_wide_wedge_restarts_then_alerts() {
            // Unowned main window, nothing ready after the restart.
            let mut s = Sim::new();
            s.ready(MAIN); // healthy before the wedge
            assert_eq!(s.dead_tick(MAIN, false), DeadSourceAction::Restart);
            assert_eq!(s.dead_tick(MAIN, false), DeadSourceAction::Alert);
            assert_eq!(s.dead_tick(MAIN, false), DeadSourceAction::Hold);
            assert_eq!((s.restarts, s.reboot_alerts), (1, 1));

            // A dialog was bound when the wedge hit: it pauses first, but as soon as a second
            // window also stays dead with nothing ready in between, the Alert fires.
            let mut d = Sim::new();
            assert_eq!(d.dead_tick(SOLUTION, true), DeadSourceAction::Restart);
            assert_eq!(d.dead_tick(SOLUTION, true), DeadSourceAction::PauseOnly);
            assert_eq!(d.dead_tick(MAIN, false), DeadSourceAction::Alert);
            assert_eq!((d.restarts, d.reboot_alerts), (1, 1));
        }

        /// A restart that cures the wedge: the window is ready in the fresh process, its
        /// records are forgotten, and a later wedge of the same window restarts again.
        #[test]
        fn cured_restart_is_unchanged() {
            let mut s = Sim::new();
            assert_eq!(s.dead_tick(MAIN, false), DeadSourceAction::Restart);
            s.ready(MAIN);
            assert!(!s.records.tracks(MAIN));
            assert_eq!(s.dead_tick(MAIN, false), DeadSourceAction::Restart);
            assert_eq!((s.restarts, s.reboot_alerts), (2, 0));
        }

        #[test]
        fn dead_tick_tracking_ignores_brief_flips() {
            let mut e = DeadWindowEvidence::default();
            let t0 = Instant::now();
            // Dialog and main window alternate faster than the threshold: neither qualifies.
            for i in 0..20u64 {
                let w = if i % 2 == 0 { EDGE_BLEND } else { NX_MAIN };
                e.note_dead_tick(w, t0 + Duration::from_millis(1500 * i), AFTER);
            }
            assert!(e.dead_since_ready.is_empty());
            // One identity continuously bound and dead for the threshold qualifies.
            let t1 = t0 + Duration::from_secs(100);
            e.note_dead_tick(EDGE_BLEND, t1, AFTER);
            e.note_dead_tick(EDGE_BLEND, t1 + AFTER, AFTER);
            assert!(e.dead_since_ready.contains(EDGE_BLEND));
            // Any ready source ends the episode.
            e.records = Some(WindowRecords::default());
            e.on_ready(Some(NX_MAIN));
            assert!(e.dead_since_ready.is_empty() && e.ready_this_process);
        }

        /// PDOOM-1977: a window this process judged uncapturable (WGC refused it) never
        /// restarts the agent or reaches the reboot prompt, whatever else is known; the
        /// non-escalating actions pass through.
        #[test]
        fn pdoom_1977_uncapturable_window_never_restarts_or_alerts() {
            let refused = DeadWindowFacts {
                uncapturable_this_process: true,
                ..facts()
            };
            for f in [
                refused,
                DeadWindowFacts {
                    owned: true,
                    ..refused
                },
                DeadWindowFacts {
                    other_window_dead: true,
                    already_alerted: true,
                    ..refused
                },
                DeadWindowFacts {
                    window_stayed_dead: false,
                    ..refused
                },
            ] {
                for a in [DeadSourceAction::Restart, DeadSourceAction::Alert] {
                    assert_eq!(
                        refine_dead_action_for_window(&a, f),
                        DeadSourceAction::PauseOnly
                    );
                }
                assert_eq!(
                    refine_dead_action_for_window(&DeadSourceAction::Wait, f),
                    DeadSourceAction::Wait
                );
                assert_eq!(
                    refine_dead_action_for_window(&DeadSourceAction::Hold, f),
                    DeadSourceAction::Hold
                );
            }
        }

        /// PDOOM-1977: an owned dialog that stays dead while another window of the same app
        /// captured fine in this process is that dialog, not the stack: no restart, no alert.
        /// Everything that does not match that shape keeps today's ladder.
        #[test]
        fn pdoom_1977_dead_owned_dialog_with_a_live_sibling_does_not_restart() {
            let dialog = DeadWindowFacts {
                owned: true,
                other_window_ready: true,
                ..facts()
            };
            for a in [DeadSourceAction::Restart, DeadSourceAction::Alert] {
                assert_eq!(
                    refine_dead_action_for_window(&a, dialog),
                    DeadSourceAction::PauseOnly
                );
            }
            // A dead UNOWNED main window is the wedge signature: its restart is kept.
            assert_eq!(
                refine_dead_action_for_window(
                    &DeadSourceAction::Restart,
                    DeadWindowFacts {
                        owned: false,
                        ..dialog
                    }
                ),
                DeadSourceAction::Restart
            );
            // No other window of the app ever captured here: the first restart is kept (#137).
            assert_eq!(
                refine_dead_action_for_window(
                    &DeadSourceAction::Restart,
                    DeadWindowFacts {
                        other_window_ready: false,
                        ..dialog
                    }
                ),
                DeadSourceAction::Restart
            );
            // The dialog itself captured earlier in this process: it is capturable, so its
            // dead spell is treated as before (restart), never as an uncapturable window.
            assert_eq!(
                refine_dead_action_for_window(
                    &DeadSourceAction::Restart,
                    DeadWindowFacts {
                        window_ready_before: true,
                        ..dialog
                    }
                ),
                DeadSourceAction::Restart
            );
            // Stack-wide evidence (another window also stayed dead) keeps the ladder too.
            let wedge = DeadWindowFacts {
                other_window_dead: true,
                ..dialog
            };
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Restart, wedge),
                DeadSourceAction::Restart
            );
            assert_eq!(
                refine_dead_action_for_window(&DeadSourceAction::Alert, wedge),
                DeadSourceAction::Alert
            );
        }

        /// PDOOM-1977 field replay: NX reuses two dialog windows under a dozen titles, so the
        /// title-keyed #137 memory sees a brand-new window every time, and each one earned a
        /// fresh restart (83 NX restarts, 42 followed by NX dead again within 10 minutes). With
        /// the in-process facts (the main window captured fine; the dialog handle was judged
        /// uncapturable once), none of them restarts or prompts for a reboot.
        #[test]
        fn pdoom_1977_nx_dialogs_under_churning_titles_never_restart() {
            const TITLES: [&str; 12] = [
                "Edge Blend",
                "Extrude",
                "Revolve",
                "Chamfer",
                "Hole",
                "Shell",
                "Draft",
                "Trim Body",
                "Unite",
                "Subtract",
                "Pattern Feature",
                "Mirror Feature",
            ];
            let mut judged_handles = std::collections::HashSet::new();
            let (mut restarts, mut alerts) = (0, 0);
            let mut records = WindowRecords::default();
            for (i, title) in TITLES.iter().enumerate() {
                let identity = format!("{title}:NX_SURFACE_WND_DIALOG:ugraf.exe");
                let hwnd = if i % 2 == 0 { 0x2_0000 } else { 0x3_0000 };
                let action = dead_source_action(AFTER, true, AFTER, false, false, false);
                let f = DeadWindowFacts {
                    restarted_before: records.has(RecordKind::Restarted, &identity, 0),
                    known_uncapturable: records.has(RecordKind::Uncapturable, &identity, 0),
                    owned: true,
                    ready_this_process: true,
                    uncapturable_this_process: judged_handles.contains(&hwnd),
                    other_window_ready: true,
                    ..facts()
                };
                match refine_dead_action_for_window(&action, f) {
                    DeadSourceAction::Restart => {
                        restarts += 1;
                        records.insert(RecordKind::Restarted, &identity, 0);
                    }
                    DeadSourceAction::Alert => alerts += 1,
                    DeadSourceAction::PauseOnly => {
                        judged_handles.insert(hwnd);
                    }
                    other => panic!("unexpected {other:?} for {identity}"),
                }
            }
            assert_eq!((restarts, alerts), (0, 0));
            assert_eq!(judged_handles.len(), 2);

            // Before PDOOM-1977 (no in-process facts) every new title restarted the agent.
            let mut records = WindowRecords::default();
            let mut restarts = 0;
            for title in TITLES {
                let identity = format!("{title}:NX_SURFACE_WND_DIALOG:ugraf.exe");
                let action = dead_source_action(AFTER, true, AFTER, false, false, false);
                let f = DeadWindowFacts {
                    restarted_before: records.has(RecordKind::Restarted, &identity, 0),
                    owned: true,
                    ready_this_process: true,
                    ..facts()
                };
                if refine_dead_action_for_window(&action, f) == DeadSourceAction::Restart {
                    restarts += 1;
                    records.insert(RecordKind::Restarted, &identity, 0);
                }
            }
            assert_eq!(restarts, TITLES.len());
        }
    }

    // Windows: throttle contract of the needs-scene window probe (pure, no Win32 — same style
    // as the escalation tests above).
    #[cfg(target_os = "windows")]
    mod needs_scene_probe {
        use super::*;

        #[test]
        fn fresh_probe_when_no_memo() {
            assert_eq!(
                cached_window_probe_verdict(&None, "ugraf", Instant::now(), NEEDS_SCENE_PROBE_MIN_GAP),
                None
            );
        }

        #[test]
        fn reuses_recent_verdict_for_same_app() {
            let now = Instant::now();
            let memo = Some(("ugraf".to_string(), now, true));
            assert_eq!(
                cached_window_probe_verdict(&memo, "ugraf", now, NEEDS_SCENE_PROBE_MIN_GAP),
                Some(true)
            );
        }

        #[test]
        fn different_app_probes_immediately() {
            // A real target change must never be delayed by another app's memo.
            let now = Instant::now();
            let memo = Some(("ugraf".to_string(), now, true));
            assert_eq!(
                cached_window_probe_verdict(&memo, "nx", now, NEEDS_SCENE_PROBE_MIN_GAP),
                None
            );
        }

        #[test]
        fn stale_memo_probes_again() {
            let then = Instant::now();
            let memo = Some(("ugraf".to_string(), then, true));
            let later = then + NEEDS_SCENE_PROBE_MIN_GAP;
            assert_eq!(
                cached_window_probe_verdict(&memo, "ugraf", later, NEEDS_SCENE_PROBE_MIN_GAP),
                None
            );
        }

        /// The dead-source ladder's window-less verdict for an app, given which probe it uses
        /// and what windows the app has: strict-enumeration windows, and windows only the
        /// permissive resolver can bind (a splash or tool window).
        fn ladder_window_less(needs_scene: bool, strict: bool, permissive: bool) -> bool {
            match ladder_window_probe(needs_scene) {
                // `needs_scene_restart_blocked_window_less`: !app_has_strict_window.
                LadderWindowProbe::Strict => !strict,
                // !app_has_capturable_window: strict OR permissive.
                LadderWindowProbe::Bindable => !(strict || permissive),
            }
        }

        /// PDOOM-1977: an app with no capture scene is the needs-scene path's. The ladder must
        /// restart for it exactly when that path would (a strict window exists), and never
        /// over a permissive-only window, which the needs-scene path declines and the ladder
        /// used to restart for 12s later anyway.
        #[test]
        fn ladder_and_needs_scene_gate_agree_on_sceneless_apps() {
            const AFTER: Duration = Duration::from_secs(12);
            for (strict, permissive) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let gate_allows_restart = strict;
                let window_less = ladder_window_less(true, strict, permissive);
                for dead_secs in [12, 60, 3600] {
                    let action = dead_source_action(
                        Duration::from_secs(dead_secs),
                        true,
                        AFTER,
                        window_less,
                        false,
                        false,
                    );
                    assert_eq!(
                        action == DeadSourceAction::Restart,
                        gate_allows_restart,
                        "strict={strict} permissive={permissive} dead={dead_secs}s: {action:?}"
                    );
                }
            }
            // The field case: permissive-only window, no scene. Pause, never restart.
            assert_eq!(
                dead_source_action(
                    Duration::from_secs(60),
                    true,
                    AFTER,
                    ladder_window_less(true, false, true),
                    false,
                    false
                ),
                DeadSourceAction::PauseOnly
            );
        }

        /// An app WITH a scene keeps the PDOOM-1274 probe: a permissive window it can re-bind
        /// is not window-less.
        #[test]
        fn apps_with_a_scene_keep_the_bindable_probe() {
            assert_eq!(ladder_window_probe(false), LadderWindowProbe::Bindable);
            assert!(!ladder_window_less(false, false, true));
            assert!(ladder_window_less(false, false, false));
        }
    }

    // PDOOM-1977 (Windows): restart-history timestamps in the future (a clock that ran ahead and
    // was corrected) no longer defer every restart. Pure parse, both modes pinned.
    #[cfg(any(all(target_os = "macos", not(no_tray)), target_os = "windows"))]
    mod restart_history {
        use super::*;

        const NOW: u64 = 1_800_000_000;

        #[test]
        fn keeps_the_window_and_drops_garbage() {
            let body = format!(
                "{}\n{}\nnot a number\n\n{}\n",
                NOW - 10,
                NOW - RESTART_HISTORY_WINDOW.as_secs() - 1,
                NOW - RESTART_HISTORY_WINDOW.as_secs()
            );
            for drop_future in [false, true] {
                assert_eq!(
                    recent_restart_timestamps(&body, NOW, drop_future),
                    vec![NOW - 10, NOW - RESTART_HISTORY_WINDOW.as_secs()]
                );
            }
        }

        #[test]
        fn future_stamps_are_dropped_on_windows_only() {
            // The field case: restarts stamped while the clock ran ~2 days ahead.
            let body = format!("{}\n{}\n{}\n", NOW - 30, NOW + 172_384, NOW);
            assert_eq!(
                recent_restart_timestamps(&body, NOW, true),
                vec![NOW - 30, NOW]
            );
            // Unchanged where the gate is off (macOS keeps its behavior).
            assert_eq!(
                recent_restart_timestamps(&body, NOW, false),
                vec![NOW - 30, NOW + 172_384, NOW]
            );
            assert_eq!(DROP_FUTURE_RESTART_TIMESTAMPS, cfg!(target_os = "windows"));
        }

        #[test]
        fn a_history_entirely_in_the_future_reads_as_quiet() {
            let body = format!("{}\n{}\n", NOW + 172_000, NOW + 172_384);
            assert!(recent_restart_timestamps(&body, NOW, true).is_empty());
        }
    }

    // The black-output ladder (PDOOM-1298) reuses `dead_source_action` for its
    // restart→alert→hold semantics; what is NEW and worth pinning is the gating that decides
    // whether a black frame counts as evidence at all.
    #[cfg(all(target_os = "macos", not(no_tray)))]
    mod blind_escalation {
        use super::*;

        fn secs(s: u64) -> Duration {
            Duration::from_secs(s)
        }

        #[test]
        fn gates_require_an_active_user_and_a_live_unpaused_session() {
            // The happy case: recording, not paused, logging input, user just typed,
            // unlocked, and this source has never once produced content.
            assert!(blind_gates_met(true, false, true, secs(1), false, false));
            // No session / paused / not logging input → a black frame proves nothing.
            assert!(!blind_gates_met(false, false, true, secs(1), false, false));
            assert!(!blind_gates_met(true, true, true, secs(1), false, false));
            assert!(!blind_gates_met(true, false, false, secs(1), false, false));
        }

        #[test]
        fn gates_close_once_input_goes_stale() {
            // A stepped-away machine legitimately shows black; only recent input makes black
            // video definitely wrong. Boundary is inclusive.
            assert!(blind_gates_met(true, false, true, INPUT_RECENT, false, false));
            assert!(!blind_gates_met(
                true,
                false,
                true,
                INPUT_RECENT + secs(1),
                false,
                false
            ));
        }

        #[test]
        fn a_locked_screen_never_escalates() {
            // SCK hands us black frames while the screen is locked, and typing at the login
            // window still counts as input — so lock state has to be asked for directly.
            assert!(!blind_gates_met(true, false, true, secs(1), true, false));
        }

        #[test]
        fn a_source_that_has_ever_worked_never_escalates() {
            // The bug is a source that is black AT BIRTH. Once real content has come through
            // the current source set, an all-black stretch is the user's screen (a cleared
            // full-screen terminal, a dark scratch buffer) — not a wedge.
            assert!(!blind_gates_met(true, false, true, secs(1), false, true));
        }

        #[test]
        fn one_restart_per_episode_even_after_the_marker_expires() {
            // The marker file drops entries older than an hour. A wedge a restart can't fix
            // stays black straight through that expiry, so without the in-process latch the
            // ladder would read it as a fresh failure and restart again — every hour, each
            // time re-showing the "restart your Mac" modal.
            //
            // Episode timeline for one continuously-black key:
            let latch = |marker, latched| {
                dead_source_action(
                    secs(9999), // blind_for only ever grows once past the threshold
                    true,
                    BLIND_ALERT_AFTER, // an already-restarted episode runs on the alert deadline
                    false,             // window_less: a black-but-alive source has a window
                    blind_restart_consumed(marker, latched),
                    latched, // alerted implies we had already seen "restarted"
                )
            };
            // t=0: no marker, nothing latched → the one automatic restart.
            assert_eq!(
                dead_source_action(
                    secs(9999),
                    true,
                    BLIND_REBIND_AFTER,
                    false,
                    blind_restart_consumed(false, false),
                    false
                ),
                DeadSourceAction::Restart
            );
            // Fresh process, marker present, still black → alert (and latch it).
            assert_eq!(
                dead_source_action(
                    secs(9999),
                    true,
                    BLIND_ALERT_AFTER,
                    false,
                    blind_restart_consumed(true, false),
                    false
                ),
                DeadSourceAction::Alert
            );
            // t>1h: the marker has aged out, but the latch has not → hold, never restart.
            assert_eq!(latch(false, true), DeadSourceAction::Hold);
            assert_ne!(latch(false, true), DeadSourceAction::Restart);
        }

        #[test]
        fn blind_ladder_escalates_restart_then_alert_then_hold() {
            // Same decision fn as the dead-source ladder, fed the blind clock — but with the
            // split deadlines: the cheap restart fires at BLIND_REBIND_AFTER, while the
            // "restart your Mac" popup waits the much longer BLIND_ALERT_AFTER post-restart.
            assert_eq!(
                dead_source_action(
                    BLIND_REBIND_AFTER - secs(1),
                    true,
                    BLIND_REBIND_AFTER,
                    false,
                    false,
                    false
                ),
                DeadSourceAction::Wait
            );
            assert_eq!(
                dead_source_action(
                    BLIND_REBIND_AFTER,
                    true,
                    BLIND_REBIND_AFTER,
                    false,
                    false,
                    false
                ),
                DeadSourceAction::Restart
            );
            // A restarted episode is judged against the LONGER alert deadline: post-restart
            // black shorter than the deadline is still Wait, not an instant modal — sized
            // for first-launch realities like a Gatekeeper scan or a huge cold workspace.
            assert_eq!(
                dead_source_action(
                    BLIND_ALERT_AFTER - secs(1),
                    true,
                    BLIND_ALERT_AFTER,
                    false,
                    true,
                    false
                ),
                DeadSourceAction::Wait
            );
            assert_eq!(
                dead_source_action(
                    BLIND_ALERT_AFTER,
                    true,
                    BLIND_ALERT_AFTER,
                    false,
                    true,
                    false
                ),
                DeadSourceAction::Alert
            );
            assert_eq!(
                dead_source_action(secs(9999), true, BLIND_ALERT_AFTER, false, true, true),
                DeadSourceAction::Hold
            );
            // Gates unmet → Wait no matter how long the clock says.
            assert_eq!(
                dead_source_action(secs(9999), false, BLIND_REBIND_AFTER, false, false, false),
                DeadSourceAction::Wait
            );
        }
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crowd-cast-test-{}-{}", name, std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn make_test_segment(dir: &PathBuf, name: &str) -> CompletedSegment {
        let video_path = dir.join(format!("{}.mp4", name));
        let input_path = dir.join(format!("{}.msgpack", name));
        std::fs::write(&video_path, b"fake video").unwrap();
        std::fs::write(&input_path, b"fake input").unwrap();

        CompletedSegment {
            chunk: crate::data::CompletedChunk {
                session_id: "test-session".to_string(),
                chunk_id: name.to_string(),
                video_path: Some(video_path),
                events: vec![],
                start_time_us: 0,
                end_time_us: 1000,
                recorder_version: RECORDER_VERSION.to_string(),
            },
            input_path,
        }
    }

    #[test]
    fn purge_upload_buffer_deletes_files() {
        let dir = test_dir("purge");
        let seg1 = make_test_segment(&dir, "seg1");
        let seg2 = make_test_segment(&dir, "seg2");

        let video1 = seg1.chunk.video_path.clone().unwrap();
        let input1 = seg1.input_path.clone();
        let video2 = seg2.chunk.video_path.clone().unwrap();
        let input2 = seg2.input_path.clone();

        assert!(video1.exists());
        assert!(input1.exists());
        assert!(video2.exists());
        assert!(input2.exists());

        let mut buffer: std::collections::VecDeque<(Instant, CompletedSegment)> =
            std::collections::VecDeque::new();
        buffer.push_back((Instant::now(), seg1));
        buffer.push_back((Instant::now(), seg2));

        // Purge
        while let Some((_, segment)) = buffer.pop_front() {
            if let Some(ref video_path) = segment.chunk.video_path {
                let _ = std::fs::remove_file(video_path);
            }
            let _ = std::fs::remove_file(&segment.input_path);
        }

        assert!(!video1.exists());
        assert!(!input1.exists());
        assert!(!video2.exists());
        assert!(!input2.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_keeps_unpurged_pending_entries() {
        let mut entries = ["keep-1", "purge-1", "keep-2", "purge-2"]
            .into_iter()
            .map(|chunk_id| PendingUploadEntry {
                chunk_id: chunk_id.to_string(),
                session_id: "test-session".to_string(),
                video_path: None,
                input_path: PathBuf::from(format!("{chunk_id}.json")),
                buffered_at_epoch_s: 1,
                recorder_version: RECORDER_VERSION.to_string(),
            })
            .collect();
        let chunk_ids = vec!["purge-1".to_string(), "purge-2".to_string()];

        assert!(retain_unpurged_pending_uploads(&mut entries, &chunk_ids));
        assert!(!entries.is_empty());
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.chunk_id.as_str())
                .collect::<Vec<_>>(),
            vec!["keep-1", "keep-2"]
        );
    }

    #[test]
    fn adopts_orphaned_segment_files_and_skips_live_and_known_ones() {
        let dir = test_dir("adopt-orphans");
        let touch = |name: &str| std::fs::write(dir.join(name), b"x").unwrap();
        // events + video → adopted with the video
        touch("input_aaaa_seg0001.msgpack");
        touch("recording_aaaa_seg0001.mp4");
        // events only (video already purged) → adopted keylog-only
        touch("input_aaaa_seg0002.msgpack");
        // flush files of the segment currently recording, and its video → skipped
        touch("input_bbbb_seg0003_partial_1700000000.msgpack");
        touch("recording_bbbb_seg0003.mp4");
        // already in the manifest → skipped
        touch("input_cccc_seg0004.msgpack");
        touch("recording_cccc_seg0004.mp4");
        let known: HashSet<String> = ["cccc_seg0004".to_string()].into_iter().collect();

        let note = VersionNote::update(None, RECORDER_VERSION, 0);
        let adopted = adopt_orphaned_segments(&dir, &known, &note);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            adopted
                .iter()
                .map(|e| e.chunk_id.as_str())
                .collect::<Vec<_>>(),
            vec!["aaaa_seg0001", "aaaa_seg0002"]
        );
        assert_eq!(adopted[0].session_id, "aaaa");
        assert!(adopted[0]
            .video_path
            .as_deref()
            .is_some_and(|p| p.ends_with("recording_aaaa_seg0001.mp4")));
        assert!(adopted[1].video_path.is_none());
        assert!(adopted[0].input_path.ends_with("input_aaaa_seg0001.msgpack"));
        assert!(adopted.iter().all(|e| e.buffered_at_epoch_s > 0));
    }

    #[test]
    fn segments_are_held_until_uploaded_on_macos_and_windows() {
        assert_eq!(
            HOLD_SEGMENTS_UNTIL_UPLOADED,
            cfg!(any(target_os = "macos", target_os = "windows"))
        );
    }

    #[test]
    fn adopting_from_a_missing_directory_yields_nothing() {
        let dir = test_dir("adopt-missing").join("does-not-exist");
        let note = VersionNote::update(None, RECORDER_VERSION, 0);
        assert!(adopt_orphaned_segments(&dir, &HashSet::new(), &note).is_empty());
    }

    #[test]
    fn waiting_segment_of_1_0_9_keeps_that_version_after_the_update() {
        // A manifest exactly as 1.0.9 wrote it: no version field.
        let old = r#"[{"chunk_id":"aaaa_seg0001","session_id":"aaaa","video_path":null,
            "input_path":"input_aaaa_seg0001.msgpack","buffered_at_epoch_s":1}]"#;
        let entries: Vec<PendingUploadEntry> = serde_json::from_str(old).unwrap();
        assert_eq!(entries[0].recorder_version, "1.0.9");
        // Rewritten by this version (it rewrites the whole manifest), it still says 1.0.9.
        let json = serde_json::to_string(&entries).unwrap();
        let again: Vec<PendingUploadEntry> = serde_json::from_str(&json).unwrap();
        assert_eq!(again, entries);
    }

    #[test]
    fn version_note_changes_only_on_the_first_start_of_a_version() {
        let first = VersionNote::update(None, "1.0.10", 1000);
        assert_eq!(first.previous_version, "1.0.9");
        assert_eq!(first.version_at(999), "1.0.9");
        assert_eq!(first.version_at(1000), "1.0.10");
        assert_eq!(VersionNote::update(Some(first.clone()), "1.0.10", 5000), first);
        let next = VersionNote::update(Some(first), "1.0.11", 9000);
        assert_eq!(next.version_at(8999), "1.0.10");
        assert_eq!(next.version_at(9000), "1.0.11");
    }

    #[test]
    fn orphaned_file_from_before_the_update_gets_the_old_version() {
        let dir = test_dir("adopt-version");
        std::fs::write(dir.join("input_aaaa_seg0001.msgpack"), b"x").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let adopt = |since| {
            let note = VersionNote::update(None, "1.0.10", since);
            adopt_orphaned_segments(&dir, &HashSet::new(), &note)[0]
                .recorder_version
                .clone()
        };
        let (updated_after, updated_before) = (adopt(now + 100), adopt(now - 100));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(updated_after, "1.0.9");
        assert_eq!(updated_before, "1.0.10");
    }

    #[test]
    fn purge_with_empty_chunk_ids_keeps_manifest_unchanged() {
        let mut entries = vec![PendingUploadEntry {
            chunk_id: "keep".to_string(),
            session_id: "test-session".to_string(),
            video_path: None,
            input_path: PathBuf::from("keep.json"),
            buffered_at_epoch_s: 1,
            recorder_version: RECORDER_VERSION.to_string(),
        }];
        let original = entries.clone();

        assert!(!retain_unpurged_pending_uploads(&mut entries, &[]));
        assert_eq!(entries, original);
    }

    #[test]
    fn upload_pause_persistence_roundtrip() {
        let dir = test_dir("pause-persist");
        let path = dir.join("uploads_paused");

        assert!(!path.exists());

        std::fs::write(&path, "true").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "true");

        std::fs::write(&path, "false").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim() == "true",
            false
        );

        std::fs::write(&path, "true").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim() == "true",
            true
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn graduate_buffer_respects_delay() {
        let dir = test_dir("graduate");
        let seg_old = make_test_segment(&dir, "old");
        let seg_new = make_test_segment(&dir, "new");

        let mut buffer: std::collections::VecDeque<(Instant, CompletedSegment)> =
            std::collections::VecDeque::new();

        // Old segment: created 20 minutes ago
        buffer.push_back((Instant::now() - Duration::from_secs(1200), seg_old));
        // New segment: created just now
        buffer.push_back((Instant::now(), seg_new));

        let delay = Duration::from_secs(600);
        let now = Instant::now();
        let mut graduated = vec![];

        while let Some((created_at, _)) = buffer.front() {
            if now.duration_since(*created_at) >= delay {
                let (_, segment) = buffer.pop_front().unwrap();
                graduated.push(segment.chunk.chunk_id.clone());
            } else {
                break;
            }
        }

        assert_eq!(graduated.len(), 1);
        assert_eq!(graduated[0], "old");
        assert_eq!(buffer.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    mod segment_time_left {
        use super::super::{segment_time_left, MIN_SEGMENT_TIME_LEFT};
        use std::time::Duration;

        const FULL: Duration = Duration::from_secs(300);

        #[test]
        fn fresh_segment_gets_the_full_duration() {
            assert_eq!(segment_time_left(FULL, Some(Duration::ZERO)), FULL);
        }

        #[test]
        fn resume_gets_only_what_is_left() {
            // Paused after 2:22 of recording: 2:38 left, not another 5:00.
            assert_eq!(
                segment_time_left(FULL, Some(Duration::from_secs(142))),
                Duration::from_secs(158)
            );
        }

        #[test]
        fn many_pauses_still_add_up_to_one_duration() {
            let mut recorded = Duration::ZERO;
            for _ in 0..4 {
                let stretch = Duration::from_secs(70);
                assert!(stretch < segment_time_left(FULL, Some(recorded)));
                recorded += stretch;
            }
            assert_eq!(recorded + segment_time_left(FULL, Some(recorded)), FULL);
        }

        #[test]
        fn full_or_overfull_segment_rotates_almost_at_once() {
            for secs in [299_500, 300_000, 4_000_000] {
                assert_eq!(
                    segment_time_left(FULL, Some(Duration::from_millis(secs))),
                    MIN_SEGMENT_TIME_LEFT
                );
            }
        }

        #[test]
        fn unknown_recorded_time_falls_back_to_the_full_duration() {
            assert_eq!(segment_time_left(FULL, None), FULL);
        }
    }

    // #146: the output-stop watchdog. Windows waits 15s and warns at 5s; every other platform
    // keeps the plain 5s watchdog with no warning.
    mod stop_watchdog {
        use super::*;

        #[test]
        fn default_watchdog_is_five_seconds() {
            assert_eq!(OBS_CALL_TIMEOUT, Duration::from_secs(5));
        }

        #[cfg(target_os = "windows")]
        #[test]
        fn windows_stop_waits_15s_and_warns_at_5s() {
            assert_eq!(
                obs_stop_watchdog(),
                (Duration::from_secs(15), Some(Duration::from_secs(5)))
            );
        }

        #[cfg(not(target_os = "windows"))]
        #[test]
        fn other_platforms_keep_the_plain_5s_stop_watchdog() {
            assert_eq!(obs_stop_watchdog(), (Duration::from_secs(5), None));
        }

        #[test]
        fn no_warning_sleeps_the_whole_timeout_once() {
            let t = Duration::from_secs(5);
            assert_eq!(watchdog_sleeps(t, None), (None, t));
        }

        #[test]
        fn warning_splits_the_timeout() {
            assert_eq!(
                watchdog_sleeps(Duration::from_secs(15), Some(Duration::from_secs(5))),
                (Some(Duration::from_secs(5)), Duration::from_secs(10))
            );
        }

        #[test]
        fn warning_not_before_timeout_is_ignored() {
            let t = Duration::from_secs(5);
            assert_eq!(watchdog_sleeps(t, Some(t)), (None, t));
            assert_eq!(watchdog_sleeps(t, Some(Duration::from_secs(9))), (None, t));
        }

        #[test]
        fn the_stop_schedule_always_totals_its_timeout() {
            let (timeout, warn_after) = obs_stop_watchdog();
            let (warn_sleep, restart_sleep) = watchdog_sleeps(timeout, warn_after);
            assert_eq!(warn_sleep.unwrap_or(Duration::ZERO) + restart_sleep, timeout);
            assert_eq!(warn_sleep, warn_after);
        }

        #[test]
        fn a_fast_call_returns_its_value_without_restarting() {
            // Long timeout so the watchdog thread can never fire during the test run.
            let v = obs_call_with_watchdog_timeout(
                || 42,
                "test: fast call",
                Duration::from_secs(600),
                Some(Duration::from_secs(300)),
            );
            assert_eq!(v, 42);
        }
    }
}

#[cfg(test)]
mod metadata_dimension_tests {
    use super::metadata_dimensions;

    #[test]
    fn raw_display_is_reported_native_and_output_is_capped_to_1080() {
        // Single 4K display, multi-monitor path off: the frame is the display itself and the
        // encoder caps it to 1080p, so the metadata must say the same.
        assert_eq!(
            metadata_dimensions((3840, 2160), (3840, 2160), false),
            ((3840, 2160), (1920, 1080))
        );
    }

    #[test]
    fn envelope_is_reported_as_the_canvas_and_never_recapped() {
        // Landscape + portrait monitors: the envelope is a 1920x1920 square and OBS encodes
        // exactly that. Capping to 1080 would describe a 1080x1080 video that does not exist.
        assert_eq!(
            metadata_dimensions((3840, 2160), (1920, 1920), true),
            ((1920, 1920), (1920, 1920))
        );
    }

    #[test]
    fn unreadable_canvas_falls_back_to_the_display_size() {
        // Canvas not yet known (0x0): report the display rather than a zero frame; output still
        // follows the envelope rule because that is what OBS was configured with.
        assert_eq!(
            metadata_dimensions((2560, 1440), (0, 0), true),
            ((2560, 1440), (2560, 1440))
        );
    }
}
