//! Windows: one agent per user session.
//!
//! Nothing stopped a second launch, and on Windows 11 the tray icon starts out in the
//! taskbar's hidden-icons overflow, so participants who couldn't see the agent started it
//! again. In December 2026, 46% of Windows recorders ran two or more agents at once on some
//! day (up to 19). Every copy recorded the same screen and keystrokes, and the copies that
//! didn't quit for an update kept its installer from replacing their files (PDOOM-1973).
//!
//! The guard is a named mutex in the session's `Local\` namespace: it exists while any agent
//! of this session holds it open. A launch that finds it waits briefly (a Quit followed
//! straight away by a new start), then tells the user the agent is already running and
//! exits. The agent's own relaunches (the watchdog restart, the post-setup relaunch) wait
//! longer for the process they replace, and start anyway if it never goes away, so a stuck
//! old process can't leave the user with no agent at all.

use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::CreateMutexW;

/// Set by a process for the replacement it spawns (see `restart_process` in
/// `sync/engine.rs`), so the replacement waits for it instead of reporting a duplicate.
pub const HANDOFF_ENV: &str = "CROWD_CAST_RESTART_HANDOFF";

const MUTEX_NAME: &str = "Local\\crowd-cast-agent";

/// How long a relaunch waits for the process it replaces before starting anyway.
pub const HANDOFF_WAIT: Duration = Duration::from_secs(60);

/// How long any other launch waits for a running agent to go away (covers a Quit followed
/// straight away by a new start) before treating it as a duplicate.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(5);

const POLL: Duration = Duration::from_millis(250);

/// Become this session's agent. Returns true once this process holds the instance mutex,
/// which stays open for the rest of the process; false if another agent held it for all of
/// `wait`. If the mutex can't be created at all, returns true: the guard must never be the
/// reason an agent doesn't run.
pub fn acquire(wait: Duration) -> bool {
    acquire_named(MUTEX_NAME, wait)
}

fn acquire_named(name: &str, wait: Duration) -> bool {
    let name = HSTRING::from(name);
    let start = Instant::now();
    loop {
        match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
            Ok(handle) => {
                if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
                    // Deliberately never closed: the open handle is what marks this process
                    // as the session's agent, until the process exits.
                    return true;
                }
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
            Err(e) => {
                tracing::warn!("Single-instance check unavailable ({e}); starting anyway");
                return true;
            }
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// End this process right away, without the normal exit path (no DLL teardown, which can
/// deadlock after a hung OBS call). Waits briefly first so the log writer can flush the lines
/// that explain the exit.
pub fn terminate_current_process(code: u32) -> ! {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    std::thread::sleep(Duration::from_millis(200));
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), code);
    }
    // TerminateProcess on the current process does not return; fall back just in case.
    std::process::exit(code as i32)
}

/// Tell the user who just started crowd-cast that it is already running, and where to find
/// it. Blocks until the message is dismissed.
pub fn show_already_running() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    };
    let title = HSTRING::from("crowd-cast");
    let content = HSTRING::from(
        "crowd-cast is already running.\n\n\
         Its icon is in the notification area of the taskbar, next to the clock. \
         If you don't see it, click the ^ arrow to show hidden icons.",
    );
    unsafe {
        MessageBoxW(
            HWND::default(),
            &content,
            &title,
            MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::acquire_named;
    use std::time::Duration;

    fn unique_name(tag: &str) -> String {
        format!("Local\\crowd-cast-agent-test-{tag}-{}", std::process::id())
    }

    #[test]
    fn first_launch_becomes_the_agent() {
        assert!(acquire_named(&unique_name("first"), Duration::ZERO));
    }

    #[test]
    fn second_launch_sees_the_running_agent() {
        let name = unique_name("second");
        assert!(acquire_named(&name, Duration::ZERO));
        // The first acquire keeps its handle open for the life of the (test) process.
        assert!(!acquire_named(&name, Duration::from_millis(300)));
    }
}
