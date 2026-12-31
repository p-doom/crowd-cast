//! Synchronization engine - coordinates input capture with recording state

mod engine;

pub use engine::{
    create_engine_channels, signed_out_at, startup_capture_setup_completed, StartupCaptureWatchdog,
    SyncEngine,
};
#[cfg(target_os = "windows")]
pub(crate) use engine::migrate_legacy_recordings_dir;

/// Commands that can be sent to the sync engine
#[derive(Debug, Clone)]
pub enum EngineCommand {
    /// Manually start recording
    StartRecording,
    /// Manually stop recording
    StopRecording,
    /// Stop recording cleanly so a pending auto-update can install
    PrepareForUpdate,
    /// Recreate the active capture source
    RefreshCaptureSource,
    /// Reload target apps (user changed settings via UI)
    ReloadTargetApps {
        target_apps: Vec<String>,
        capture_all: bool,
    },
    /// Pause uploads (segments accumulate on disk)
    PauseUploads,
    /// Resume uploads (drain the pending queue)
    ResumeUploads,
    /// Panic: delete current + buffered recordings
    Panic,
    /// User requested switch to a specific display (from notification action)
    SwitchToDisplay { display_id: u32 },
    /// Restart the process (exec) for fresh capture sources after unlock
    RestartProcess,
    /// System resumed from a suspend (Windows/Linux): restart the recording fresh so the keylog
    /// and video re-zero together. Sent by the OS power-event listeners (the primary, duration-
    /// independent resume signal); the engine's wall-clock-gap check is the fallback. macOS uses
    /// `RestartProcess` via its restart-on-unlock path instead, so it never sends this.
    ResumeFromSuspend,
    /// Windows: the session was locked (pause recording, drop input; PDOOM-1930).
    #[cfg(target_os = "windows")]
    SessionLocked,
    /// Windows: the session was unlocked.
    #[cfg(target_os = "windows")]
    SessionUnlocked,
    /// The user is signed in with Google. Also sent once at startup, so it must be harmless when
    /// nothing changed.
    SignedIn {
        /// Whether the login is saved and survives a restart
        stored: bool,
    },
    /// The user chose to sign out: stop recording until they sign in again
    SignedOut,
    /// Shutdown the engine
    Shutdown,
}

/// Status updates from the sync engine
#[derive(Debug, Clone)]
pub enum EngineStatus {
    /// Engine is idle (not capturing)
    Idle,
    /// Engine is capturing input
    Capturing {
        /// Number of events captured in current chunk
        event_count: usize,
    },
    /// Recording is paused (both video and keylog)
    Paused,
    /// Recording is active but sources are not working
    RecordingBlocked,
    /// Recording waits for the first Google sign-in
    SignInRequired,
    /// Waiting for libobs to be ready
    WaitingForOBS,
    /// Engine is uploading a chunk
    Uploading {
        /// Chunk ID being uploaded
        chunk_id: String,
    },
    /// An error occurred
    Error(String),
}
