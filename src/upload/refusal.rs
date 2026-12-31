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

/// If a login was sent but not accepted, the next request gets a new token from Google. That often
/// helps (the clock was changed, the server could not check the token for a moment), so the first
/// time ask again this soon.
const NEW_TOKEN_RETRY_SECS: i64 = 30;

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
    /// Which sign-in the request belonged to, see [`current_sign_in`].
    #[serde(skip)]
    pub sign_in: u64,
    /// The request carried a login, so the app shows "signed in".
    #[serde(skip)]
    pub had_token: bool,
}

impl UploadRefused {
    /// None unless this is the gate's own answer. A 403 from a proxy or firewall has no reason.
    pub fn from_response(status: u16, body: &str) -> Option<Self> {
        matches!(status, 401 | 403)
            .then(|| serde_json::from_str(body).ok())
            .flatten()
    }

    pub fn is_signed_out(&self) -> bool {
        self.reason == "sign_in_required"
    }

    /// Title and text of the notification.
    pub fn notification(&self) -> (&'static str, &str) {
        if self.is_signed_out() && self.had_token {
            (
                "Not uploading: sign in again",
                "Your recordings are not uploading. Click the crowd-cast icon, choose \
                 \"Sign out\", then \"Sign in with Google\".",
            )
        } else if self.is_signed_out() {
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
    /// When the one early try with a new token is due or was made, see [`NEW_TOKEN_RETRY_SECS`].
    #[serde(default)]
    new_token_retry_at: Option<i64>,
}

impl Episode {
    /// When to ask again after the refusal at `last_refused`.
    fn ask_again_at(&self) -> i64 {
        match self.new_token_retry_at {
            // Not made yet. Other requests that were already on their way with the old token are
            // refused too, and must not cancel it. Further away than that means the clock was set
            // back after the retry.
            Some(at) if (1..=NEW_TOKEN_RETRY_SECS).contains(&(at - self.last_refused)) => at,
            _ => self.last_refused + ASK_AGAIN_SECS,
        }
    }
}

#[derive(Default)]
struct Tracker {
    path: Option<PathBuf>,
    episode: Option<Episode>,
    /// Counts the sign-ins in this process.
    sign_in: u64,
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
            ask_again_at: episode.as_ref().map(Episode::ask_again_at),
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

    /// Refused since the last accepted upload or sign-in.
    fn is_refused(&self) -> bool {
        self.episode.is_some()
    }

    /// Record a refusal. True if the user should be told now.
    fn refused(&mut self, now: i64, refusal: &UploadRefused) -> bool {
        if refusal.sign_in != self.sign_in {
            return false; // sent before the user signed in again
        }
        let episode = self.episode.get_or_insert(Episode {
            since: now,
            last_warned: None,
            last_refused: now,
            new_token_retry_at: None,
        });
        episode.last_refused = now;
        // Once per series of refusals, or a device that is always refused would ask twice as often.
        if refusal.is_signed_out() && refusal.had_token && episode.new_token_retry_at.is_none() {
            episode.new_token_retry_at = Some(now + NEW_TOKEN_RETRY_SECS);
        }
        self.ask_again_at = Some(episode.ask_again_at());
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

    /// A try ended without an answer about the account (no internet, server trouble). Try again
    /// after `secs`, the usual wait for such an error, instead of the full interval.
    fn no_answer(&mut self, now: i64, secs: i64) {
        if let Some(at) = &mut self.ask_again_at {
            *at = now + secs.clamp(1, ASK_AGAIN_SECS);
        }
    }

    fn signed_in(&mut self) {
        self.accepted();
        self.sign_in += 1;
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
    let was_refused = tracker.is_refused();
    let warn_now = tracker.refused(chrono::Utc::now().timestamp(), refusal);
    if tracker.is_refused() != was_refused {
        crate::auth::mark_auth_changed(); // the tray's account line shows it
    }
    warn_now
}

/// Woken when held uploads may go: the server accepted one, or the user signed in.
static RELEASED: Notify = Notify::const_new();

/// The gate accepted an upload that was sent with login number `sign_in`.
pub fn record_accepted(sign_in: u64) {
    let mut tracker = TRACKER.lock().unwrap();
    if sign_in != tracker.sign_in {
        return; // sent before the user signed in again
    }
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

/// An upload failed without a refusal; its own next try is in `delay`.
pub fn record_no_answer(delay: Duration) {
    TRACKER
        .lock()
        .unwrap()
        .no_answer(chrono::Utc::now().timestamp(), delay.as_secs() as i64);
}

/// While the server refuses this account: how long until the next try. None otherwise.
pub fn held_for() -> Option<Duration> {
    let tracker = TRACKER.lock().unwrap();
    tracker.ask_again_at?;
    let secs = tracker.wait_secs(chrono::Utc::now().timestamp());
    Some(Duration::from_secs(secs as u64))
}

/// Number of the current sign-in. An answer to a request from an earlier one says nothing about
/// the account signed in now.
pub fn current_sign_in() -> u64 {
    TRACKER.lock().unwrap().sign_in
}

/// Whether the server refuses this account, as far as we know.
pub fn is_refused() -> bool {
    TRACKER.lock().unwrap().is_refused()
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
            sign_in: 0,
            had_token: false,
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
        assert!(!t.is_refused());
        assert!(!t.refused(T0 + HOUR, &r));
    }

    #[test]
    fn a_refused_new_account_is_reported_at_once_but_only_once() {
        let at_sign_in = |sign_in, reason| UploadRefused {
            sign_in,
            ..refusal(reason)
        };
        let mut t = Tracker::default();
        t.signed_in();
        // The answer to a request from before the sign-in neither counts nor uses this up.
        assert!(!t.refused(T0, &at_sign_in(0, "not_accepted")));
        assert!(!t.is_refused());
        assert!(t.refused(T0, &at_sign_in(1, "not_accepted")));
        assert!(!t.refused(T0 + HOUR, &at_sign_in(1, "not_accepted")));
        t.signed_in();
        assert!(!t.refused(T0, &at_sign_in(2, "sign_in_required")));
    }

    #[test]
    fn the_text_fits_the_menu() {
        let mut r = refusal("sign_in_required");
        assert!(!r.notification().1.contains("Sign out"));
        r.had_token = true;
        assert!(r.notification().1.contains("Sign out"));
        r.reason = "not_accepted".into();
        assert_eq!(r.notification().1, "why");
    }

    #[test]
    fn while_refused_one_try_per_interval() {
        let mut t = Tracker::default();
        assert!(t.may_try(T0) && t.may_try(T0));
        t.refused(T0, &refusal("sign_in_required"));
        assert!(!t.may_try(T0 + ASK_AGAIN_SECS - 1));
        assert!(t.may_try(T0 + ASK_AGAIN_SECS));
        assert!(!t.may_try(T0 + ASK_AGAIN_SECS));
        // That try found no internet, which says nothing about the account.
        t.no_answer(T0 + ASK_AGAIN_SECS, 30);
        assert!(!t.may_try(T0 + ASK_AGAIN_SECS + 29));
        assert!(t.may_try(T0 + ASK_AGAIN_SECS + 30));
        // A clock set back by a day must not hold uploads for a day.
        assert!(t.may_try(T0 - 24 * HOUR));
        t.signed_in();
        t.no_answer(T0, 30);
        assert!(t.may_try(T0) && t.may_try(T0));
        // A late refusal of the previous login holds nothing back.
        t.refused(T0, &refusal("sign_in_required"));
        assert!(t.may_try(T0) && t.may_try(T0));
    }

    #[test]
    fn a_refused_token_gets_one_early_retry_per_series() {
        let path = std::env::temp_dir().join(format!("cc-refused-{}", uuid::Uuid::new_v4()));
        let mut r = refusal("sign_in_required");
        r.had_token = true;
        let mut t = Tracker::load(Some(path.clone()));
        t.refused(T0, &r);
        // Another request that was on its way with the same token.
        t.refused(T0 + 2, &r);
        assert!(!t.may_try(T0 + 29));
        assert!(Tracker::load(Some(path.clone())).may_try(T0 + 30));
        assert!(t.may_try(T0 + 30));
        assert!(!t.may_try(T0 + 31));
        // The new token is refused too: from now on the normal interval, also after a restart.
        t.refused(T0 + 31, &r);
        assert!(!t.may_try(T0 + 31 + ASK_AGAIN_SECS - 1));
        assert!(!Tracker::load(Some(path.clone())).may_try(T0 + 100));
        assert!(t.may_try(T0 + 31 + ASK_AGAIN_SECS));
        t.refused(T0 + 31 + ASK_AGAIN_SECS, &r);
        assert!(!t.may_try(T0 + 100 + ASK_AGAIN_SECS));
        // The clock is set back by two hours: one try, then the normal interval again.
        let back = T0 - 2 * HOUR;
        assert!(t.may_try(back));
        t.refused(back, &r);
        assert!(!t.may_try(back + ASK_AGAIN_SECS - 1));
        assert!(t.may_try(back + ASK_AGAIN_SECS));
        // After an accepted upload a new series starts.
        t.accepted();
        t.refused(T0 + HOUR, &r);
        assert!(t.may_try(T0 + HOUR + 30));

        // No new token can help an account that is not accepted, or without a login.
        for (reason, had_token) in [("not_accepted", true), ("sign_in_required", false)] {
            let mut t = Tracker::default();
            t.refused(
                T0,
                &UploadRefused {
                    had_token,
                    ..refusal(reason)
                },
            );
            assert!(!t.may_try(T0 + 30));
        }
        let _ = std::fs::remove_file(path);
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
