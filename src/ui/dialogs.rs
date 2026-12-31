//! Native two-button questions, used by the sign-in flow. macOS and Windows only.

use std::sync::Mutex;
use tracing::info;
#[cfg(target_os = "windows")]
use tracing::warn;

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
/// The flags alone were not enough: on a test machine the box was behind other windows and not
/// topmost, so [`keep_on_top`] checks it while it is open.
#[cfg(target_os = "windows")]
fn ask(title: &str, text: &str, primary: &str, secondary: &str) -> Option<bool> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        KillTimer, MessageBoxW, SetTimer, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST,
        MB_YESNO,
    };
    let title = HSTRING::from(title);
    let text = HSTRING::from(format!("{text}\n\nYes: {primary}\nNo: {secondary}"));
    let choice = unsafe {
        // The message box handles this thread's messages while it is open, timers included.
        let timer = SetTimer(HWND::default(), 0, 250, Some(keep_on_top));
        if timer == 0 {
            warn!("Could not start the check that keeps the question on top");
        }
        let choice = MessageBoxW(
            HWND::default(),
            &text,
            &title,
            MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
        );
        if timer != 0 {
            let _ = KillTimer(HWND::default(), timer);
        }
        choice
    };
    // 0: the box could not be shown.
    (choice.0 != 0).then_some(choice == IDYES)
}

/// Timer callback in the thread that shows a message box: put the box back on top if it is not
/// topmost. Does not activate it, so it never takes the keyboard from someone who is typing.
#[cfg(target_os = "windows")]
unsafe extern "system" fn keep_on_top(
    _: windows::Win32::Foundation::HWND,
    _: u32,
    _: usize,
    _: u32,
) {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::EnumThreadWindows;
    let _ = EnumThreadWindows(GetCurrentThreadId(), Some(raise_message_box), LPARAM(0));
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn raise_message_box(
    hwnd: windows::Win32::Foundation::HWND,
    _: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::BOOL {
    use std::cell::Cell;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowLongW, IsWindowVisible, SetWindowPos,
        GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WS_EX_TOPMOST,
    };
    thread_local! {
        // Each question has its own thread, so these are per question.
        static SEEN: Cell<bool> = const { Cell::new(false) };
        static RAISED: Cell<bool> = const { Cell::new(false) };
    }

    // "#32770" is the system's class for dialogs. The thread can own other, hidden windows.
    let mut class = [0u16; 16];
    let len = GetClassNameW(hwnd, &mut class) as usize;
    if String::from_utf16_lossy(&class[..len]) != "#32770" || !IsWindowVisible(hwnd).as_bool() {
        return true.into();
    }

    let topmost = || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
    let was_topmost = topmost();
    if !SEEN.replace(true) {
        info!(
            "Question is on screen (topmost: {}, foreground: {})",
            was_topmost,
            GetForegroundWindow() == hwnd
        );
    }
    if !was_topmost {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let result = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
        // Once per question: this runs four times a second.
        if !RAISED.replace(true) {
            warn!(
                "Question was not topmost; raised it (result: {:?}, topmost now: {})",
                result,
                topmost()
            );
        }
    }
    true.into()
}
