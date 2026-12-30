//! Native two-button questions, used by the sign-in flow. macOS and Windows only.

/// Ask a question and wait for the answer. True if the user chose `primary`.
/// Blocks, and must run on the main thread.
#[cfg(target_os = "macos")]
pub fn ask(title: &str, text: &str, primary: &str, secondary: &str) -> bool {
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
    unsafe {
        show_question_alert(
            title.as_ptr(),
            text.as_ptr(),
            primary.as_ptr(),
            secondary.as_ptr(),
        ) == 1
    }
}

/// Ask a question and wait for the answer. True if the user chose `primary`.
/// Windows message boxes only have fixed Yes/No labels, so the text explains them.
///
/// MB_TOPMOST | MB_SETFOREGROUND: the first box opens before the tray exists and, after a
/// fresh install, in a process relaunched by the hidden OBS bootstrap updater, so a plain box
/// can land behind the browser or installer and look like it never appeared (#189).
#[cfg(target_os = "windows")]
pub fn ask(title: &str, text: &str, primary: &str, secondary: &str) -> bool {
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
    choice == IDYES
}
