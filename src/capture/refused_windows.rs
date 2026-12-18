//! Windows (PDOOM-1977): an in-process memory of the windows WGC refuses to capture, plus the
//! windows that did deliver frames, so follow-focus stays off the former and the dead-source
//! ladder stops restarting the agent over them.
//!
//! Field evidence: Windows Graphics Capture refuses to bind some OWNED dialog windows (Siemens
//! NX `NX_SURFACE_WND_DIALOG`, `#32770` Open dialogs, Origin/Abaqus dialogs). libobs logs
//! `CreateForWindow (0x80070057)` on every bind attempt and the source never gets a frame,
//! while the same app's main window captures fine in the same process. Follow-focus re-pointed
//! the capture to such a dialog whenever it took focus, the dead-source ladder restarted the
//! agent 12s later, and the fresh process bound the same dialog again. The #137 memory
//! (`dead_windows`) is keyed on `title:class:exe`, but NX reuses two dialog windows under a
//! dozen titles, so every new title earned a fresh restart.
//!
//! This memory is keyed on window handle + class instead, and lives for the process lifetime
//! only (a handle means nothing to the next process). A refusal line carries no window handle,
//! so it is attributed to the active source's bound window, and the window is only judged
//! refused once [`REFUSALS_TO_JUDGE`] refusals arrived while it stayed bound without ever
//! delivering a frame. The readiness watchdog re-binds a not-ready source every ~1.5s and each
//! attempt on a refused window logs another refusal, so a real refusal crosses the bar within
//! seconds; a stray line from another app's source (which only re-binds when its own window
//! changes) does not, and any frame resets the count. A window that has delivered frames in
//! this process is never judged: it is demonstrably capturable, and skipping it for the rest of
//! the process would lose recording that works today.

use std::collections::{HashMap, HashSet};

/// Refusals needed during one binding that never delivered a frame to judge its window refused.
pub(crate) const REFUSALS_TO_JUDGE: u32 = 2;

/// Cap on the windows remembered per app as having delivered frames (a few KB at most), so a
/// days-long process that sees thousands of short-lived windows stays bounded.
const READY_WINDOWS_PER_APP: usize = 1024;

/// Refusal bookkeeping for the active source's current binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BindingWatch {
    hwnd: isize,
    /// Refusals attributed to this binding since it last delivered a frame.
    refusals: u32,
    /// This binding has delivered a frame (and no refusal arrived since).
    ready: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RefusedWindows {
    /// `(hwnd, class)` of the windows judged uncapturable in this process.
    refused: HashSet<(isize, String)>,
    /// Per app, windows that delivered frames in this process.
    ready: HashMap<String, HashSet<isize>>,
    /// The global refusal count at the last observation.
    refusals_seen: u64,
    watch: Option<BindingWatch>,
}

impl RefusedWindows {
    /// Feed one poll tick: `app`'s active source is bound to `bound`, and libobs has logged
    /// `refusals_now` window refusals in total. `is_ready` reads whether the source has frames
    /// right now; it is only called after a binding change or a new refusal, so a healthy
    /// binding costs nothing per tick. Returns the bound window the tick it crosses
    /// [`REFUSALS_TO_JUDGE`] (once per binding), unless it delivered frames earlier in this
    /// process; the caller decides whether to [`Self::mark`] it.
    pub(crate) fn observe(
        &mut self,
        app: &str,
        bound: Option<isize>,
        refusals_now: u64,
        is_ready: impl FnOnce() -> bool,
    ) -> Option<isize> {
        let new_refusals = refusals_now.saturating_sub(self.refusals_seen);
        self.refusals_seen = self.refusals_seen.max(refusals_now);
        let Some(hwnd) = bound else {
            self.watch = None;
            return None;
        };
        let watch = match &mut self.watch {
            Some(w) if w.hwnd == hwnd => w,
            slot => slot.insert(BindingWatch {
                hwnd,
                refusals: 0,
                ready: false,
            }),
        };
        if watch.ready && new_refusals == 0 {
            return None;
        }
        if is_ready() {
            // Frames are flowing: whatever was refused, it was not this binding (or it was
            // transient). Start over.
            watch.ready = true;
            watch.refusals = 0;
            let windows = self.ready.entry(app.to_string()).or_default();
            if windows.len() < READY_WINDOWS_PER_APP {
                windows.insert(hwnd);
            }
            return None;
        }
        watch.ready = false;
        let before = watch.refusals;
        watch.refusals = before.saturating_add(u32::try_from(new_refusals).unwrap_or(u32::MAX));
        let crossed = before < REFUSALS_TO_JUDGE && watch.refusals >= REFUSALS_TO_JUDGE;
        (crossed && !self.window_ready(app, hwnd)).then_some(hwnd)
    }

    /// Whether `hwnd` itself delivered frames for `app` earlier in this process.
    pub(crate) fn window_ready(&self, app: &str, hwnd: isize) -> bool {
        self.ready
            .get(app)
            .is_some_and(|windows| windows.contains(&hwnd))
    }

    /// Remember `(hwnd, class)` as uncapturable for the rest of the process. Returns whether it
    /// was new. An unreadable (empty) class is not recorded: the window is already gone.
    pub(crate) fn mark(&mut self, hwnd: isize, class: &str) -> bool {
        !class.is_empty() && self.refused.insert((hwnd, class.to_string()))
    }

    pub(crate) fn is_refused(&self, hwnd: isize, class: &str) -> bool {
        self.refused.contains(&(hwnd, class.to_string()))
    }

    /// Nothing judged yet: callers skip the class lookup entirely (the common case).
    pub(crate) fn is_empty(&self) -> bool {
        self.refused.is_empty()
    }

    /// Whether a window of `app` other than `hwnd` delivered frames in this process.
    pub(crate) fn other_window_ready(&self, app: &str, hwnd: isize) -> bool {
        self.ready
            .get(app)
            .is_some_and(|windows| windows.iter().any(|h| *h != hwnd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NX: &str = "ugraf";
    const MAIN: isize = 0x1_0000;
    const DIALOG: isize = 0x2_0000;

    fn ready() -> bool {
        true
    }

    fn dead() -> bool {
        false
    }

    #[test]
    fn two_refusals_on_a_dead_binding_judge_it_once() {
        let mut r = RefusedWindows::default();
        // Follow-focus re-points to the dialog; the bind is refused.
        assert_eq!(r.observe(NX, Some(DIALOG), 1, dead), None);
        // No new refusal yet.
        assert_eq!(r.observe(NX, Some(DIALOG), 1, dead), None);
        // The watchdog's refresh re-binds it; refused again.
        assert_eq!(r.observe(NX, Some(DIALOG), 2, dead), Some(DIALOG));
        // Judged once per binding, not on every later refusal.
        assert_eq!(r.observe(NX, Some(DIALOG), 3, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 9, dead), None);
    }

    #[test]
    fn a_frame_resets_the_count_so_stray_refusals_never_add_up() {
        let mut r = RefusedWindows::default();
        let mut refusals = 0;
        for _ in 0..50 {
            // A refusal from some other source lands while the binding is briefly dead (a
            // re-point's first frames), then the window delivers frames.
            refusals += 1;
            assert_eq!(r.observe(NX, Some(DIALOG), refusals, dead), None);
            assert_eq!(r.observe(NX, Some(DIALOG), refusals, ready), None);
        }
        assert!(r.other_window_ready(NX, MAIN));
    }

    #[test]
    fn refusals_on_a_live_binding_do_not_count() {
        let mut r = RefusedWindows::default();
        assert_eq!(r.observe(NX, Some(MAIN), 0, ready), None);
        for n in 1..10 {
            assert_eq!(r.observe(NX, Some(MAIN), n, ready), None);
        }
    }

    #[test]
    fn a_binding_change_starts_a_fresh_count() {
        let mut r = RefusedWindows::default();
        assert_eq!(r.observe(NX, Some(DIALOG), 1, dead), None);
        // Focus moved to the main window before the second refusal: the dialog's refusal does
        // not carry over to it, nor back to the dialog's next binding.
        assert_eq!(r.observe(NX, Some(MAIN), 2, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 2, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 3, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 4, dead), Some(DIALOG));
    }

    #[test]
    fn a_window_that_delivered_frames_in_this_process_is_never_judged() {
        let mut r = RefusedWindows::default();
        // The dialog captured fine earlier in this process...
        assert_eq!(r.observe(NX, Some(DIALOG), 0, ready), None);
        assert!(r.window_ready(NX, DIALOG));
        assert_eq!(r.observe(NX, Some(MAIN), 0, ready), None);
        // ...so refusals on a later binding of it never make it uncapturable.
        for n in 1..10 {
            assert_eq!(r.observe(NX, Some(DIALOG), n, dead), None);
        }
        // Another app's record says nothing about this one.
        assert!(!r.window_ready("abaqus", DIALOG));
    }

    #[test]
    fn refusals_while_nothing_is_bound_are_dropped() {
        let mut r = RefusedWindows::default();
        assert_eq!(r.observe(NX, None, 5, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 5, dead), None);
        assert_eq!(r.observe(NX, Some(DIALOG), 6, dead), None);
    }

    #[test]
    fn a_healthy_binding_is_not_probed_every_tick() {
        let mut r = RefusedWindows::default();
        assert_eq!(r.observe(NX, Some(MAIN), 0, ready), None);
        for _ in 0..10 {
            assert_eq!(
                r.observe(NX, Some(MAIN), 0, || panic!("probed a healthy binding")),
                None
            );
        }
    }

    #[test]
    fn memory_is_keyed_on_handle_and_class_not_title() {
        let mut r = RefusedWindows::default();
        assert!(r.is_empty());
        assert!(r.mark(DIALOG, "NX_SURFACE_WND_DIALOG"));
        assert!(!r.mark(DIALOG, "NX_SURFACE_WND_DIALOG"));
        // Whatever title the dialog shows next, it is the same handle and class.
        assert!(r.is_refused(DIALOG, "NX_SURFACE_WND_DIALOG"));
        // A recycled handle with a different class is a different window.
        assert!(!r.is_refused(DIALOG, "#32770"));
        assert!(!r.is_refused(MAIN, "NX_SURFACE_WND_DIALOG"));
        // A window that is already gone (class unreadable) is not recorded.
        assert!(!r.mark(MAIN, ""));
        assert!(!r.is_refused(MAIN, ""));
    }

    #[test]
    fn other_window_ready_is_per_app_and_excludes_the_window_itself() {
        let mut r = RefusedWindows::default();
        assert!(!r.other_window_ready(NX, DIALOG));
        r.observe(NX, Some(DIALOG), 0, ready);
        // Only the dialog itself delivered frames.
        assert!(!r.other_window_ready(NX, DIALOG));
        assert!(r.other_window_ready(NX, MAIN));
        // Another app's windows say nothing about this one.
        assert!(!r.other_window_ready("abaqus", MAIN));
    }
}
