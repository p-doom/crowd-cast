//! The question that asks the user to sign in with Google, and when to repeat it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tracing::warn;

/// After "Later": twice a day while nothing records without the sign-in.
const REMIND_EVERY: Duration = Duration::from_secs(12 * 60 * 60);

/// The last "Later" in this process, in case the file could not be written.
static LATER: Mutex<Option<SystemTime>> = Mutex::new(None);

/// Its age is the time since the user last answered "Later".
fn later_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("sign_in_prompted"))
}

/// Whether to ask (again): the user did not answer "Later" within the last 12 hours.
pub fn is_due() -> bool {
    let saved = later_path().and_then(|p| saved_later(&p));
    is_over(saved) && is_over(*LATER.lock().unwrap())
}

fn saved_later(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn is_over(later: Option<SystemTime>) -> bool {
    later
        // A time in the future (the clock was changed) counts as over.
        .and_then(|later| later.elapsed().ok())
        .map_or(true, |age| age >= REMIND_EVERY)
}

/// The user answered "Later".
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn remember_later() {
    *LATER.lock().unwrap() = Some(SystemTime::now());
    let Some(path) = later_path() else {
        return;
    };
    if let Err(e) = std::fs::write(&path, "") {
        warn!("Could not store when to ask about the sign-in again: {}", e);
    }
}

/// The user started a sign-in, so an earlier "Later" no longer counts: if a restart cuts the
/// sign-in off, the next launch asks at once.
pub fn forget_later() {
    *LATER.lock().unwrap() = None;
    if let Some(path) = later_path() {
        forget_at(&path);
    }
}

fn forget_at(path: &Path) {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!("Could not reset when to ask about the sign-in: {}", e)
        }
        _ => {}
    }
}

/// Ask the user to sign in. "Later" is always possible, so nobody is stuck in a dialog when their
/// sign-in fails. If `required`, nothing records until they sign in; the tray says so.
/// `on_answer` runs after either answer, but not if the app ends first.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn ask(
    auth: std::sync::Arc<tokio::sync::Mutex<crate::auth::AuthManager>>,
    runtime: std::sync::Arc<tokio::runtime::Runtime>,
    required: bool,
    on_answer: impl FnOnce() + Send + 'static,
) {
    let text = format!(
        "Use the Google account linked to your participation. Your recordings only upload \
         while you are signed in.\n\n{}",
        if required {
            "crowd-cast starts recording once you are signed in."
        } else {
            "You can also sign in later from the crowd-cast icon."
        }
    );
    super::dialogs::ask_in_background(
        "Sign in to crowd-cast",
        text,
        "Sign In",
        "Later",
        move |sign_in| {
            on_answer();
            if sign_in {
                super::start_sign_in_unless_done(auth, runtime);
            } else {
                remember_later();
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_12_hours_after_later_or_at_once_after_a_started_sign_in() {
        let path = std::env::temp_dir().join(format!("cc-later-{}", uuid::Uuid::new_v4()));
        assert!(is_over(saved_later(&path)));
        let file = std::fs::File::create(&path).unwrap();
        assert!(!is_over(saved_later(&path)));
        file.set_modified(SystemTime::now() - REMIND_EVERY)
            .unwrap();
        assert!(is_over(saved_later(&path)));
        file.set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        assert!(is_over(saved_later(&path)));

        file.set_modified(SystemTime::now()).unwrap();
        assert!(!is_over(saved_later(&path)));
        forget_at(&path);
        assert!(is_over(saved_later(&path)));
        forget_at(&path); // nothing there is fine
    }

    #[test]
    fn later_counts_even_if_it_could_not_be_saved() {
        assert!(is_over(None));
        assert!(!is_over(Some(SystemTime::now())));
        assert!(is_over(Some(SystemTime::now() - REMIND_EVERY)));
    }
}
