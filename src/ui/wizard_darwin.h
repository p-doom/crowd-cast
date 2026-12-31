/*
 * Native macOS Setup Wizard
 * Provides a native Cocoa UI for the first-run setup experience
 */

#ifndef WIZARD_DARWIN_H
#define WIZARD_DARWIN_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stdint.h>
#include <stdbool.h>

// App info structure passed from Rust
typedef struct {
    const char *bundle_id;
    const char *name;
    uint32_t pid;
} WizardAppInfo;

// Configuration structure for wizard results
typedef struct {
    bool capture_all;
    bool enable_autostart;
    // Selected app bundle IDs - array of C strings
    const char **selected_apps;
    size_t selected_apps_count;
    // Output flags
    bool completed;
    bool cancelled;
} WizardConfig;

// Set the list of available apps for selection
// apps: Array of WizardAppInfo structures
// count: Number of apps in the array
void wizard_set_apps(const WizardAppInfo *apps, size_t count);

// Seed the picker with the selection the user already saved, so a re-run of the wizard
// shows their actual state instead of an empty checklist (a re-run then saving would
// otherwise replace the whole whitelist with whatever happens to be ticked).
// Whitelisted apps that aren't running get their own pre-ticked row, marked
// "(not running)", so the user can see and deliberately remove them.
// Must be called AFTER wizard_set_apps, which clears the selection.
// apps: Array of bundle IDs; count: how many; capture_all: the saved full-screen setting
void wizard_set_selection(const char *const *apps, size_t count, bool capture_all);

// Run the setup wizard
// config: Pointer to WizardConfig that will be filled with results
// Returns: 0 on success, -1 on error
int wizard_run(WizardConfig *config);

// Free any memory allocated by the wizard for selected_apps
void wizard_free_result(WizardConfig *config);

// Check accessibility permission status
// Returns: 1 if granted, 0 if denied
int wizard_check_accessibility(void);

// Check screen recording permission status
// Returns: 1 if granted, 0 if denied
int wizard_check_screen_recording(void);

// Request accessibility permission (shows system prompt)
// Returns: 1 if granted after prompt, 0 if denied
int wizard_request_accessibility(void);

// Request screen recording permission (shows system prompt)
// Returns: 1 if granted after prompt, 0 if denied
int wizard_request_screen_recording(void);

// Open System Preferences to Accessibility pane
void wizard_open_accessibility_settings(void);

// Open System Preferences to Screen Recording pane
void wizard_open_screen_recording_settings(void);

// Check notification permission status
// Returns: 1 if granted, 0 if denied
int wizard_check_notifications(void);

// Request notification permission (shows system prompt)
void wizard_request_notifications(void);

// Open System Preferences to Notifications pane
void wizard_open_notifications_settings(void);

// ============================================================================
// App Selection Panel (standalone, shown from tray menu)
// ============================================================================

// Result structure for the app selection panel
typedef struct {
    bool capture_all;
    const char **selected_apps;
    size_t selected_apps_count;
    bool saved;  // true if user clicked Save, false if cancelled
} AppSelectionResult;

// Show the app selection panel (blocks until closed)
// current_apps/current_count: currently selected bundle IDs
// capture_all: current capture_all setting
// result: filled on return
void show_app_selection_panel(
    const char **current_apps,
    size_t current_count,
    bool capture_all,
    AppSelectionResult *result
);

// Free memory allocated by the panel for selected_apps
void app_selection_free_result(AppSelectionResult *result);

// ============================================================================
// Two-button question (sign-in dialogs)
// ============================================================================

// Show an alert with two buttons; `primary` is the default. Blocks the calling thread until it is
// answered, so do not call it on the main thread. Returns 1 if the user chose
// `primary`, 0 for `secondary`, -1 if it was dismissed or could not be shown.
int show_question_alert(const char *title, const char *text, const char *primary,
                        const char *secondary);

// Dismiss every alert that show_question_alert still shows. Any thread.
void dismiss_question_alerts(void);

// ============================================================================
// System Restart Alert (shown when SCK is broken at system level)
// ============================================================================

// Show a modal alert telling the user to restart their Mac.
// Blocks until the user dismisses it.
void show_restart_mac_alert(void);

#ifdef __cplusplus
}
#endif

#endif /* WIZARD_DARWIN_H */
