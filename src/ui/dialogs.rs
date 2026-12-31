//! Native two-button questions, used by the sign-in flow. macOS and Windows only.

use std::sync::Mutex;
use tracing::info;

/// The titles of the questions on screen.
static OPEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Whether any question is on screen.
pub fn any_open() -> bool {
    !OPEN.lock().unwrap().is_empty()
}

/// Ask a question and pass on the answer: true if the user chose `primary`. Runs on its own
/// thread: the tray loop handles unlocks and updates, and must not wait for an answer that may
/// take hours. A question that is already open is not asked twice.
pub fn ask_in_background(
    title: &'static str,
    text: String,
    primary: &'static str,
    secondary: &'static str,
    on_answer: impl FnOnce(bool) + Send + 'static,
) {
    {
        let mut open = OPEN.lock().unwrap();
        if open.contains(&title) {
            info!("\"{}\" is already being asked", title);
            return;
        }
        open.push(title);
    }
    std::thread::spawn(move || {
        let answer = ask(title, &text, primary, secondary);
        OPEN.lock().unwrap().retain(|t| *t != title);
        let Some(chose_primary) = answer else {
            info!("\"{}\" was not answered", title);
            return;
        };
        let choice = if chose_primary { primary } else { secondary };
        info!("\"{}\" was answered with \"{}\"", title, choice);
        on_answer(chose_primary);
    });
}

/// Close open questions before this process ends. On macOS the system shows them, so they could
/// stay on screen with nobody left to act on the answer. On Windows they end with the process.
pub fn dismiss_all() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn dismiss_question_alerts();
        }
        unsafe { dismiss_question_alerts() }
    }
}

/// Show the question and wait for the answer. None if it was closed without one.
#[cfg(target_os = "macos")]
fn ask(title: &str, text: &str, primary: &str, secondary: &str) -> Option<bool> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    extern "C" {
        fn show_question_alert(
            title: *const c_char,
            text: *const c_char,
            primary: *const c_char,
            secondary: *const c_char,
        ) -> c_int;
    }
    let c = |s: &str| CString::new(s.replace('\0', "")).expect("no NUL left");
    let (title, text, primary, secondary) = (c(title), c(text), c(primary), c(secondary));
    let answer = unsafe {
        show_question_alert(
            title.as_ptr(),
            text.as_ptr(),
            primary.as_ptr(),
            secondary.as_ptr(),
        )
    };
    (answer >= 0).then_some(answer == 1)
}

/// Show the question and wait for the answer. None if it was closed without one.
/// Windows message boxes only have fixed Yes/No labels, so the text explains them.
///
/// MB_TOPMOST | MB_SETFOREGROUND: the first box opens before the tray exists and, after a
/// fresh install, in a process relaunched by the hidden OBS bootstrap updater, so a plain box
/// can land behind the browser or installer and look like it never appeared (#189).
#[cfg(target_os = "windows")]
fn ask(title: &str, text: &str, primary: &str, secondary: &str) -> Option<bool> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    };
    let title = HSTRING::from(title);
    let text = HSTRING::from(format!("{text}\n\nYes: {primary}\nNo: {secondary}"));
    let choice = unsafe {
        MessageBoxW(
            HWND::default(),
            &text,
            &title,
            MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    // 0: the box could not be shown.
    (choice.0 != 0).then_some(choice == IDYES)
}
