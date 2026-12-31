//! The server's "you may not upload" answers: when to tell the user about them, and how rarely
//! to ask again.
//!
//! Only answers about the account count (signed out, account not linked to a participant).
//! Network errors and server trouble pass by themselves and are not reported.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::warn;

/// Refusals must last this long before the first notification.
const WARN_AFTER_SECS: i64 = 30 * 60;
/// Then remind twice a day.
const WARN_EVERY_SECS: i64 = 12 * 60 * 60;

/// While refused, ask the server again this often: one request in total, not one per recording.
/// The answer is about the account, so the other recordings would get the same one.
pub const ASK_AGAIN_SECS: i64 = 15 * 60;

/// Not tried: the server refuses this account and it is not time to ask again.
#[derive(Debug)]
pub struct UploadsHeld;

impl std::fmt::Display for UploadsHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("uploads are held while the server refuses this account")
    }
}

impl std::error::Error for UploadsHeld {}

/// The upload gate refused this account. The body is `{"message": "...", "reason": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UploadRefused {
    pub reason: String,
    pub message: String,
}

impl UploadRefused {
    /// None unless this is the gate's own answer. A 403 from a proxy or firewall has no reason.
    pub fn from_response(status: u16, body: &str) -> Option<Self> {
        matches!(status, 401 | 403)
            .then(|| serde_json::from_str(body).ok())
            .flatten()
    }

    fn is_signed_out(&self) -> bool {
        self.reason == "sign_in_required"
    }

    /// Title and text of the notification.
    pub fn notification(&self) -> (&'static str, &str) {
        if self.is_signed_out() {
            (
                "Not uploading: sign in",
                "Your recordings are not uploading. Click the crowd-cast icon and choose \
                 \"Sign in with Google\".",
            )
        } else {
            ("Uploads refused", &self.message)
        }
    }
}

impl std::fmt::Display for UploadRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Upload refused ({}): {}", self.reason, self.message)
    }
}

impl std::error::Error for UploadRefused {}

/// Survives restarts: many people never run the app for long enough otherwise.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Episode {
    /// First refusal since the last accepted upload (unix seconds).
    since: i64,
    last_warned: Option<i64>,
    /// Stored so that an app that keeps restarting does not ask again every time.
    #[serde(default)]
    last_refused: i64,
}

#[derive(Default)]
struct Tracker {
    path: Option<PathBuf>,
    episode: Option<Episode>,
    /// Refused since the last accepted upload, in this process.
    refused: bool,
    /// The user just signed in: if this account is refused, say so right away.
    just_signed_in: bool,
    /// While refused: when to ask the server again (unix seconds).
    ask_again_at: Option<i64>,
}

impl Tracker {
    fn load(path: Option<PathBuf>) -> Self {
        let episode: Option<Episode> = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok());
        Self {
            path,
            ask_again_at: episode.as_ref().map(|e| e.last_refused + ASK_AGAIN_SECS),
            episode,
            ..Self::default()
        }
    }

    fn store(&self) {
        let Some(path) = &self.path else { return };
        let result = match &self.episode {
            Some(episode) => serde_json::to_string(episode)
                .map_err(std::io::Error::from)
                .and_then(|json| std::fs::write(path, json)),
            None => match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = result {
            warn!("Failed to store the upload refusal state: {}", e);
        }
    }

    /// Record a refusal. True if the user should be told now.
    fn refused(&mut self, now: i64, refusal: &UploadRefused) -> bool {
        self.refused = true;
        self.ask_again_at = Some(now + ASK_AGAIN_SECS);
        let episode = self.episode.get_or_insert(Episode {
            since: now,
            last_warned: None,
            last_refused: now,
        });
        episode.last_refused = now;
        let due = match episode.last_warned {
            // abs(): a clock that was wrong and got corrected must not silence this for long.
            Some(last) => (now - last).abs() >= WARN_EVERY_SECS,
            None => (now - episode.since).abs() >= WARN_AFTER_SECS,
        };
        let wrong_account = std::mem::take(&mut self.just_signed_in) && !refusal.is_signed_out();
        let warn_now = due || wrong_account;
        if warn_now {
            episode.last_warned = Some(now);
        }
        self.store();
        warn_now
    }

    fn accepted(&mut self) {
        self.just_signed_in = false;
        self.refused = false;
        self.ask_again_at = None;
        if self.episode.take().is_some() {
            self.store();
        }
    }

    /// Seconds until the server may be asked again; 0 if now.
    fn wait_secs(&self, now: i64) -> i64 {
        match self.ask_again_at {
            // More than one interval away means the clock was changed: don't wait for that.
            Some(at) if (1..=ASK_AGAIN_SECS).contains(&(at - now)) => at - now,
            _ => 0,
        }
    }

    /// Whether an upload may be tried now. While refused, this grants one try per interval.
    fn may_try(&mut self, now: i64) -> bool {
        if self.wait_secs(now) > 0 {
            return false;
        }
        if self.ask_again_at.is_some() {
            self.ask_again_at = Some(now + ASK_AGAIN_SECS);
        }
        true
    }

    fn signed_in(&mut self) {
        self.accepted();
        self.just_signed_in = true;
    }
}

static TRACKER: LazyLock<Mutex<Tracker>> = LazyLock::new(|| {
    let path = directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("upload_refused.json"));
    Mutex::new(Tracker::load(path))
});

/// The gate refused an upload. True if the user should be told now.
pub fn record_refused(refusal: &UploadRefused) -> bool {
    let mut tracker = TRACKER.lock().unwrap();
    let was_refused = tracker.refused;
    let warn_now = tracker.refused(chrono::Utc::now().timestamp(), refusal);
    if !was_refused {
        crate::auth::mark_auth_changed(); // the tray's account line shows it
    }
    warn_now
}

/// Woken when held uploads may go: an upload was accepted, or the user signed in.
static RELEASED: Notify = Notify::const_new();

/// An upload went through.
pub fn record_accepted() {
    let mut tracker = TRACKER.lock().unwrap();
    let was_held = tracker.ask_again_at.is_some();
    tracker.accepted();
    if was_held {
        crate::auth::mark_auth_changed();
        RELEASED.notify_one();
    }
}

/// The user signed in, maybe with another account: earlier refusals no longer count.
pub fn record_signed_in() {
    TRACKER.lock().unwrap().signed_in();
    RELEASED.notify_one();
}

/// Wait until held uploads may go.
pub async fn released() {
    RELEASED.notified().await
}

/// Whether an upload may be tried now. While refused, only one caller per interval may.
pub fn may_try() -> bool {
    TRACKER.lock().unwrap().may_try(chrono::Utc::now().timestamp())
}

/// While the server refuses this account: how long until the next try. None otherwise.
pub fn held_for() -> Option<Duration> {
    let tracker = TRACKER.lock().unwrap();
    tracker.ask_again_at?;
    let secs = tracker.wait_secs(chrono::Utc::now().timestamp());
    Some(Duration::from_secs(secs as u64))
}

/// Whether the last upload attempt was refused.
pub fn is_refused() -> bool {
    TRACKER.lock().unwrap().refused
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600;
    const T0: i64 = 1_800_000_000;

    fn refusal(reason: &str) -> UploadRefused {
        UploadRefused {
            reason: reason.into(),
            message: "why".into(),
        }
    }

    #[test]
    fn only_the_gates_own_answers_count() {
        let body = r#"{"message":"Sign in","reason":"sign_in_required"}"#;
        assert!(UploadRefused::from_response(401, body).is_some());
        assert!(UploadRefused::from_response(403, r#"{"message":"Forbidden"}"#).is_none());
        assert!(UploadRefused::from_response(403, "<html>").is_none());
        // Trouble that passes by itself, and a malformed request.
        assert!(UploadRefused::from_response(503, body).is_none());
        assert!(UploadRefused::from_response(400, body).is_none());
    }

    #[test]
    fn warns_after_30_minutes_and_then_twice_a_day() {
        let mut t = Tracker::default();
        let r = refusal("sign_in_required");
        assert!(!t.refused(T0, &r));
        assert!(!t.refused(T0 + 29 * 60, &r));
        assert!(t.refused(T0 + 30 * 60, &r));
        assert!(!t.refused(T0 + 12 * HOUR, &r));
        assert!(t.refused(T0 + 30 * 60 + 12 * HOUR, &r));
    }

    #[test]
    fn an_accepted_upload_starts_over() {
        let mut t = Tracker::default();
        let r = refusal("sign_in_required");
        t.refused(T0, &r);
        t.accepted();
        assert!(!t.refused);
        assert!(!t.refused(T0 + HOUR, &r));
    }

    #[test]
    fn a_refused_new_account_is_reported_at_once_but_only_once() {
        let mut t = Tracker::default();
        t.signed_in();
        assert!(t.refused(T0, &refusal("not_accepted")));
        assert!(!t.refused(T0 + HOUR, &refusal("not_accepted")));
        t.signed_in();
        assert!(!t.refused(T0, &refusal("sign_in_required")));
    }

    #[test]
    fn while_refused_one_try_per_interval() {
        let mut t = Tracker::default();
        assert!(t.may_try(T0) && t.may_try(T0));
        t.refused(T0, &refusal("sign_in_required"));
        assert!(!t.may_try(T0 + ASK_AGAIN_SECS - 1));
        assert!(t.may_try(T0 + ASK_AGAIN_SECS));
        assert!(!t.may_try(T0 + ASK_AGAIN_SECS));
        // A clock set back by a day must not hold uploads for a day.
        assert!(t.may_try(T0 - 24 * HOUR));
        t.signed_in();
        assert!(t.may_try(T0) && t.may_try(T0));
    }

    #[test]
    fn a_restart_does_not_ask_again_early() {
        let path = std::env::temp_dir().join(format!("cc-refused-{}", uuid::Uuid::new_v4()));
        Tracker::load(Some(path.clone())).refused(T0, &refusal("not_accepted"));
        let mut t = Tracker::load(Some(path.clone()));
        assert!(!t.may_try(T0 + 60));
        assert!(t.may_try(T0 + ASK_AGAIN_SECS));
        t.accepted();
        // A state file from before `last_refused` existed.
        std::fs::write(&path, format!(r#"{{"since":{T0},"last_warned":null}}"#)).unwrap();
        assert!(Tracker::load(Some(path.clone())).may_try(T0 + 60));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_restart_does_not_reset_the_clock() {
        let path = std::env::temp_dir().join(format!("cc-refused-{}", uuid::Uuid::new_v4()));
        let r = refusal("sign_in_required");
        assert!(!Tracker::load(Some(path.clone())).refused(T0, &r));
        assert!(Tracker::load(Some(path.clone())).refused(T0 + HOUR, &r));
        let mut t = Tracker::load(Some(path.clone()));
        assert!(!t.refused(T0 + 2 * HOUR, &r));
        t.accepted();
        assert!(!path.exists());
    }
}
