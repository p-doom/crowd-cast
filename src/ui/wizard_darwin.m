/*
 * Native macOS Setup Wizard
 * Provides a native Cocoa UI for the first-run setup experience
 */

#import <Cocoa/Cocoa.h>
#include <stdatomic.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <UserNotifications/UserNotifications.h>
#include "wizard_darwin.h"

// ============================================================================
// Global State
// ============================================================================

static NSMutableArray<NSDictionary *> *g_available_apps = nil;
static NSMutableSet<NSString *> *g_selected_apps = nil;
static WizardConfig *g_config = nil;
static BOOL g_wizard_running = NO;
// Saved settings seeded by wizard_set_selection / wizard_run, read when the wizard builds
// its checkboxes so a re-run reflects what the user actually has rather than defaults.
static BOOL g_seed_capture_all = NO;
static BOOL g_seed_autostart = YES;

// Append a row for every whitelisted bundle ID that isn't in the available list (the app
// isn't running). Without this the user cannot see their own whitelist: the entries are
// preserved on save but invisible, so they can never deliberately remove one. Rows are
// appended after the running apps and carry a "(not running)" marker.
static void wizard_append_unlisted_apps(NSSet<NSString *> *selected) {
    if (!g_available_apps || selected.count == 0) return;

    NSMutableSet<NSString *> *listed = [[NSMutableSet alloc] init];
    for (NSDictionary *app in g_available_apps) {
        NSString *bundleId = app[@"bundle_id"];
        if (bundleId) [listed addObject:bundleId];
    }

    NSMutableArray<NSString *> *missing = [NSMutableArray array];
    for (NSString *bundleId in selected) {
        if (![listed containsObject:bundleId]) [missing addObject:bundleId];
    }
    [missing sortUsingSelector:@selector(localizedCaseInsensitiveCompare:)];

    for (NSString *bundleId in missing) {
        // Resolve a human name from the installed bundle; fall back to the bundle ID for
        // an app that has since been uninstalled.
        NSString *name = nil;
        NSURL *url = [[NSWorkspace sharedWorkspace] URLForApplicationWithBundleIdentifier:bundleId];
        if (url) {
            NSBundle *bundle = [NSBundle bundleWithURL:url];
            name = bundle.infoDictionary[@"CFBundleDisplayName"] ?: bundle.infoDictionary[@"CFBundleName"];
            if (name.length == 0) {
                name = [[url lastPathComponent] stringByDeletingPathExtension];
            }
        }
        if (name.length == 0) name = bundleId;

        [g_available_apps addObject:@{
            @"bundle_id": bundleId,
            @"name": [NSString stringWithFormat:@"%@ (not running)", name],
            @"pid": @(0),
            @"not_running": @(YES),
        }];
    }
}

// ============================================================================
// Wizard Window Controller
// ============================================================================

@interface WizardWindowController : NSWindowController <NSTableViewDataSource, NSTableViewDelegate>

@property (nonatomic) NSInteger currentStep;
@property (nonatomic, strong) NSView *contentView;
@property (nonatomic, strong) NSButton *backButton;
@property (nonatomic, strong) NSButton *nextButton;
@property (nonatomic, strong) NSButton *cancelButton;
@property (nonatomic, strong) NSProgressIndicator *stepIndicator;
@property (nonatomic, strong) NSTextField *stepLabel;

// Step views
@property (nonatomic, strong) NSView *welcomeView;
@property (nonatomic, strong) NSView *permissionsView;
@property (nonatomic, strong) NSView *appSelectionView;
@property (nonatomic, strong) NSView *autostartView;
@property (nonatomic, strong) NSView *summaryView;

// Permission status labels
@property (nonatomic, strong) NSTextField *screenRecordingStatus;
@property (nonatomic, strong) NSTextField *accessibilityStatus;
@property (nonatomic, strong) NSTextField *notificationsStatus;
@property (nonatomic, strong) NSTimer *permissionTimer;
@property (nonatomic) BOOL allPermissionsGranted;

// App selection
@property (nonatomic, strong) NSTableView *appTableView;
@property (nonatomic, strong) NSButton *captureAllCheckbox;
@property (nonatomic, strong) NSTextField *appSelectionDesc;

// Autostart
@property (nonatomic, strong) NSButton *autostartCheckbox;

// Summary
@property (nonatomic, strong) NSTextField *summaryPermissionsValueField;
@property (nonatomic, strong) NSTextField *summaryCaptureValueField;
@property (nonatomic, strong) NSTextField *summaryAutostartValueField;
@property (nonatomic, strong) NSTextField *summaryAppsLabel;
@property (nonatomic, strong) NSScrollView *summaryAppsScrollView;
@property (nonatomic, strong) NSTextView *summaryAppsTextView;

@end

@implementation WizardWindowController

- (instancetype)init {
    NSRect frame = NSMakeRect(0, 0, 550, 450);
    NSWindow *window = [[NSWindow alloc]
        initWithContentRect:frame
        styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable)
        backing:NSBackingStoreBuffered
        defer:NO];
    
    self = [super initWithWindow:window];
    if (self) {
        _currentStep = 0;
        
        [window setTitle:@"crowd-cast Setup"];
        [window center];
        [window setReleasedWhenClosed:NO];
        
        [self setupUI];
        [self showStep:0];
    }
    return self;
}

- (void)setupUI {
    NSView *mainView = self.window.contentView;
    
    // Content area (top portion)
    _contentView = [[NSView alloc] initWithFrame:NSMakeRect(0, 60, 550, 390)];
    [mainView addSubview:_contentView];
    
    // Bottom bar with buttons
    NSView *bottomBar = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 550, 60)];
    bottomBar.wantsLayer = YES;
    bottomBar.layer.backgroundColor = [[NSColor windowBackgroundColor] CGColor];
    [mainView addSubview:bottomBar];
    
    // Separator line
    NSBox *separator = [[NSBox alloc] initWithFrame:NSMakeRect(0, 59, 550, 1)];
    separator.boxType = NSBoxSeparator;
    [mainView addSubview:separator];
    
    // Cancel button (left)
    _cancelButton = [[NSButton alloc] initWithFrame:NSMakeRect(20, 15, 80, 30)];
    _cancelButton.bezelStyle = NSBezelStyleRounded;
    _cancelButton.title = @"Cancel";
    _cancelButton.target = self;
    _cancelButton.action = @selector(cancelClicked:);
    [bottomBar addSubview:_cancelButton];
    
    // Next button (right)
    _nextButton = [[NSButton alloc] initWithFrame:NSMakeRect(450, 15, 80, 30)];
    _nextButton.bezelStyle = NSBezelStyleRounded;
    _nextButton.title = @"Next";
    _nextButton.keyEquivalent = @"\r";
    _nextButton.target = self;
    _nextButton.action = @selector(nextClicked:);
    [bottomBar addSubview:_nextButton];
    
    // Back button
    _backButton = [[NSButton alloc] initWithFrame:NSMakeRect(360, 15, 80, 30)];
    _backButton.bezelStyle = NSBezelStyleRounded;
    _backButton.title = @"Back";
    _backButton.target = self;
    _backButton.action = @selector(backClicked:);
    [bottomBar addSubview:_backButton];
    
    // Step indicator label
    _stepLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(150, 20, 200, 20)];
    _stepLabel.bezeled = NO;
    _stepLabel.editable = NO;
    _stepLabel.drawsBackground = NO;
    _stepLabel.alignment = NSTextAlignmentCenter;
    _stepLabel.textColor = [NSColor secondaryLabelColor];
    _stepLabel.font = [NSFont systemFontOfSize:12];
    [bottomBar addSubview:_stepLabel];
    
    // Create step views
    [self createWelcomeView];
    [self createPermissionsView];
    [self createAppSelectionView];
    [self createAutostartView];
    [self createSummaryView];
}

// ============================================================================
// Welcome Step
// ============================================================================

- (void)createWelcomeView {
    _welcomeView = [[NSView alloc] initWithFrame:_contentView.bounds];
    
    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 300, 550, 40)];
    title.stringValue = @"Welcome to crowd-cast";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:24];
    [_welcomeView addSubview:title];
    
    // Description
    NSTextField *desc = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 200, 450, 80)];
    desc.stringValue = @"crowd-cast captures your screen and input data.\n\nThis wizard will help you configure the app.";
    desc.bezeled = NO;
    desc.editable = NO;
    desc.drawsBackground = NO;
    desc.alignment = NSTextAlignmentCenter;
    desc.font = [NSFont systemFontOfSize:14];
    desc.textColor = [NSColor secondaryLabelColor];
    [desc setLineBreakMode:NSLineBreakByWordWrapping];
    [_welcomeView addSubview:desc];
    
    // Setup steps
    NSTextField *steps = [[NSTextField alloc] initWithFrame:NSMakeRect(100, 110, 350, 100)];
    steps.stringValue = @"Setup will:\n\n  1. Request necessary permissions\n  2. Let you select applications to capture\n  3. Configure automatic startup";
    steps.bezeled = NO;
    steps.editable = NO;
    steps.drawsBackground = NO;
    steps.font = [NSFont systemFontOfSize:13];
    steps.textColor = [NSColor labelColor];
    [_welcomeView addSubview:steps];

    // Data notice
    NSTextField *notice = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 20, 450, 75)];
    notice.stringValue = @"CrowdCast records screencasts and keyboard/mouse input only for the applications you select. This data is uploaded for research. You can pause or stop recording at any time from the menu bar.";
    notice.bezeled = NO;
    notice.editable = NO;
    notice.drawsBackground = NO;
    notice.alignment = NSTextAlignmentCenter;
    notice.font = [NSFont systemFontOfSize:11];
    notice.textColor = [NSColor tertiaryLabelColor];
    [notice setLineBreakMode:NSLineBreakByWordWrapping];
    [_welcomeView addSubview:notice];
}

// ============================================================================
// Permissions Step
// ============================================================================

- (void)createPermissionsView {
    _permissionsView = [[NSView alloc] initWithFrame:_contentView.bounds];
    
    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 340, 550, 30)];
    title.stringValue = @"Permissions";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:20];
    [_permissionsView addSubview:title];
    
    // Description
    NSTextField *desc = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 300, 450, 35)];
    desc.stringValue = @"crowd-cast needs the following permissions:";
    desc.bezeled = NO;
    desc.editable = NO;
    desc.drawsBackground = NO;
    desc.alignment = NSTextAlignmentCenter;
    desc.font = [NSFont systemFontOfSize:13];
    desc.textColor = [NSColor secondaryLabelColor];
    [_permissionsView addSubview:desc];
    
    // Screen Recording permission row (y=230)
    _screenRecordingStatus = [self createPermissionRowWithName:@"Screen Recording"
                  description:@"Required to capture your screen"
                            y:230
                 grantAction:@selector(grantScreenRecording:)
                settingsAction:@selector(openScreenRecordingSettings:)];
    
    // Accessibility permission row (y=160)
    _accessibilityStatus = [self createPermissionRowWithName:@"Accessibility"
                  description:@"Required to capture keyboard and mouse"
                            y:160
                 grantAction:@selector(grantAccessibility:)
                settingsAction:@selector(openAccessibilitySettings:)];
    
    // Notifications permission row (y=90)
    _notificationsStatus = [self createPermissionRowWithName:@"Notifications"
                  description:@"For status updates and alerts"
                            y:90
                 grantAction:@selector(grantNotifications:)
                settingsAction:@selector(openNotificationsSettings:)];
    
    // Note
    NSTextField *note = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 10, 450, 70)];
    note.stringValue = @"After granting permissions in System Settings, click \"Restart App\" to apply changes. Screen Recording and Accessibility require an app restart to take effect.";
    note.bezeled = NO;
    note.editable = NO;
    note.drawsBackground = NO;
    note.alignment = NSTextAlignmentCenter;
    note.font = [NSFont systemFontOfSize:11];
    note.textColor = [NSColor tertiaryLabelColor];
    [note setLineBreakMode:NSLineBreakByWordWrapping];
    [_permissionsView addSubview:note];
}

- (NSTextField *)createPermissionRowWithName:(NSString *)name
                description:(NSString *)desc
                          y:(CGFloat)y
               grantAction:(SEL)grantAction
            settingsAction:(SEL)settingsAction {
    
    // Background box
    NSBox *box = [[NSBox alloc] initWithFrame:NSMakeRect(40, y, 470, 60)];
    box.boxType = NSBoxCustom;
    box.fillColor = [NSColor controlBackgroundColor];
    box.borderColor = [NSColor separatorColor];
    box.borderWidth = 1;
    box.cornerRadius = 8;
    box.titlePosition = NSNoTitle;
    [_permissionsView addSubview:box];
    
    // Name label
    NSTextField *nameLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(55, y + 32, 150, 20)];
    nameLabel.stringValue = name;
    nameLabel.bezeled = NO;
    nameLabel.editable = NO;
    nameLabel.drawsBackground = NO;
    nameLabel.font = [NSFont boldSystemFontOfSize:13];
    [_permissionsView addSubview:nameLabel];
    
    // Description label
    NSTextField *descLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(55, y + 12, 250, 18)];
    descLabel.stringValue = desc;
    descLabel.bezeled = NO;
    descLabel.editable = NO;
    descLabel.drawsBackground = NO;
    descLabel.font = [NSFont systemFontOfSize:11];
    descLabel.textColor = [NSColor secondaryLabelColor];
    [_permissionsView addSubview:descLabel];
    
    // Status label
    NSTextField *statusLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(300, y + 32, 80, 20)];
    statusLabel.bezeled = NO;
    statusLabel.editable = NO;
    statusLabel.drawsBackground = NO;
    statusLabel.alignment = NSTextAlignmentRight;
    statusLabel.font = [NSFont systemFontOfSize:12];
    [_permissionsView addSubview:statusLabel];
    
    // Grant button
    NSButton *grantBtn = [[NSButton alloc] initWithFrame:NSMakeRect(385, y + 15, 55, 28)];
    grantBtn.bezelStyle = NSBezelStyleRounded;
    grantBtn.title = @"Grant";
    grantBtn.font = [NSFont systemFontOfSize:11];
    grantBtn.target = self;
    grantBtn.action = grantAction;
    [_permissionsView addSubview:grantBtn];
    
    // Settings button
    NSButton *settingsBtn = [[NSButton alloc] initWithFrame:NSMakeRect(445, y + 15, 55, 28)];
    settingsBtn.bezelStyle = NSBezelStyleRounded;
    settingsBtn.title = @"Open";
    settingsBtn.font = [NSFont systemFontOfSize:11];
    settingsBtn.target = self;
    settingsBtn.action = settingsAction;
    [_permissionsView addSubview:settingsBtn];
    
    return statusLabel;
}

- (void)updatePermissionStatus {
    BOOL screenRecording = wizard_check_screen_recording();
    BOOL accessibility = wizard_check_accessibility();
    BOOL notifications = wizard_check_notifications();
    
    if (screenRecording) {
        _screenRecordingStatus.stringValue = @"Granted";
        _screenRecordingStatus.textColor = [NSColor systemGreenColor];
    } else {
        _screenRecordingStatus.stringValue = @"Required";
        _screenRecordingStatus.textColor = [NSColor systemOrangeColor];
    }
    
    if (accessibility) {
        _accessibilityStatus.stringValue = @"Granted";
        _accessibilityStatus.textColor = [NSColor systemGreenColor];
    } else {
        _accessibilityStatus.stringValue = @"Required";
        _accessibilityStatus.textColor = [NSColor systemOrangeColor];
    }
    
    if (notifications) {
        _notificationsStatus.stringValue = @"Granted";
        _notificationsStatus.textColor = [NSColor systemGreenColor];
    } else {
        _notificationsStatus.stringValue = @"Optional";
        _notificationsStatus.textColor = [NSColor systemOrangeColor];
    }
    
    // Update button state - Screen Recording and Accessibility are required
    BOOL requiredGranted = screenRecording && accessibility;
    _allPermissionsGranted = requiredGranted;
    
    // Update Next button on permissions step
    if (_currentStep == 1) {
        [self updateNextButtonForPermissions];
    }
}

- (void)updateNextButtonForPermissions {
    if (_allPermissionsGranted) {
        _nextButton.title = @"Next";
        _nextButton.bezelStyle = NSBezelStyleRounded;
    } else {
        _nextButton.title = @"Restart App";
        _nextButton.bezelStyle = NSBezelStyleRounded;
        // Make it more prominent with blue color
        if (@available(macOS 11.0, *)) {
            _nextButton.hasDestructiveAction = NO;
            _nextButton.bezelColor = [NSColor systemBlueColor];
        }
    }
}

- (void)grantScreenRecording:(id)sender {
    wizard_request_screen_recording();
    [self updatePermissionStatus];
}

- (void)grantAccessibility:(id)sender {
    wizard_request_accessibility();
    [self updatePermissionStatus];
}

- (void)grantNotifications:(id)sender {
    wizard_request_notifications();
    // Notifications request is async, update status after a short delay
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.5 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        [self updatePermissionStatus];
    });
}

- (void)openScreenRecordingSettings:(id)sender {
    wizard_open_screen_recording_settings();
}

- (void)openAccessibilitySettings:(id)sender {
    wizard_open_accessibility_settings();
}

- (void)openNotificationsSettings:(id)sender {
    wizard_open_notifications_settings();
}

- (void)restartApp {
    // Get the path to the current app bundle
    NSString *appPath = [[NSBundle mainBundle] bundlePath];
    
    // Use NSTask to relaunch after a short delay
    NSTask *task = [[NSTask alloc] init];
    task.launchPath = @"/bin/sh";
    task.arguments = @[@"-c", [NSString stringWithFormat:@"sleep 0.5 && open '%@'", appPath]];
    [task launch];
    
    // Quit the current app
    [NSApp terminate:nil];
}

- (void)startPermissionTimer {
    [self stopPermissionTimer];
    _permissionTimer = [NSTimer scheduledTimerWithTimeInterval:1.0
                                                        target:self
                                                      selector:@selector(updatePermissionStatus)
                                                      userInfo:nil
                                                       repeats:YES];
    [self updatePermissionStatus];
}

- (void)stopPermissionTimer {
    if (_permissionTimer) {
        [_permissionTimer invalidate];
        _permissionTimer = nil;
    }
}

// ============================================================================
// App Selection Step
// ============================================================================

- (void)createAppSelectionView {
    _appSelectionView = [[NSView alloc] initWithFrame:_contentView.bounds];
    
    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 320, 550, 30)];
    title.stringValue = @"Select Applications";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:20];
    [_appSelectionView addSubview:title];
    
    // Description
    _appSelectionDesc = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 280, 450, 35)];
    _appSelectionDesc.stringValue = @"Choose which applications to capture. Input will only be recorded when a selected app is active.";
    _appSelectionDesc.bezeled = NO;
    _appSelectionDesc.editable = NO;
    _appSelectionDesc.drawsBackground = NO;
    _appSelectionDesc.alignment = NSTextAlignmentCenter;
    _appSelectionDesc.font = [NSFont systemFontOfSize:13];
    _appSelectionDesc.textColor = [NSColor secondaryLabelColor];
    [_appSelectionDesc setLineBreakMode:NSLineBreakByWordWrapping];
    [_appSelectionView addSubview:_appSelectionDesc];
    
    // Capture all checkbox
    _captureAllCheckbox = [[NSButton alloc] initWithFrame:NSMakeRect(50, 245, 450, 22)];
    _captureAllCheckbox.buttonType = NSButtonTypeSwitch;
    _captureAllCheckbox.title = @"Record entire screen";
    _captureAllCheckbox.font = [NSFont boldSystemFontOfSize:13];
    _captureAllCheckbox.target = self;
    _captureAllCheckbox.action = @selector(captureAllChanged:);
    // Reflect the saved setting; a re-run must not silently flip the user back to per-app.
    _captureAllCheckbox.state = g_seed_capture_all ? NSControlStateValueOn : NSControlStateValueOff;
    [_appSelectionView addSubview:_captureAllCheckbox];
    
    // Scroll view for app table
    NSScrollView *scrollView = [[NSScrollView alloc] initWithFrame:NSMakeRect(50, 30, 450, 200)];
    scrollView.hasVerticalScroller = YES;
    scrollView.hasHorizontalScroller = NO;
    scrollView.autohidesScrollers = YES;
    scrollView.borderType = NSBezelBorder;
    
    // Table view
    _appTableView = [[NSTableView alloc] initWithFrame:scrollView.bounds];
    _appTableView.dataSource = self;
    _appTableView.delegate = self;
    _appTableView.rowHeight = 28;
    _appTableView.allowsMultipleSelection = NO;
    _appTableView.headerView = nil;
    _appTableView.usesAlternatingRowBackgroundColors = YES;
    _appTableView.selectionHighlightStyle = NSTableViewSelectionHighlightStyleNone;
    
    // Checkbox column
    NSTableColumn *checkColumn = [[NSTableColumn alloc] initWithIdentifier:@"check"];
    checkColumn.width = 30;
    checkColumn.minWidth = 30;
    checkColumn.maxWidth = 30;
    [_appTableView addTableColumn:checkColumn];
    
    // Name column
    NSTableColumn *nameColumn = [[NSTableColumn alloc] initWithIdentifier:@"name"];
    nameColumn.width = 200;
    nameColumn.title = @"Application";
    [_appTableView addTableColumn:nameColumn];
    
    // Bundle ID column
    NSTableColumn *bundleColumn = [[NSTableColumn alloc] initWithIdentifier:@"bundle"];
    bundleColumn.width = 200;
    bundleColumn.title = @"Bundle ID";
    [_appTableView addTableColumn:bundleColumn];
    
    scrollView.documentView = _appTableView;
    [_appSelectionView addSubview:scrollView];

    // Sync the table's enabled state and the description with the seeded checkbox above.
    [self captureAllChanged:_captureAllCheckbox];
}

- (void)captureAllChanged:(id)sender {
    BOOL enabled = (_captureAllCheckbox.state == NSControlStateValueOn);
    _appTableView.enabled = !enabled;
    if (enabled) {
        _appTableView.alphaValue = 0.5;
        _appSelectionDesc.stringValue = @"Everything visible on screen will be recorded, regardless of which app is active.";
    } else {
        _appTableView.alphaValue = 1.0;
        _appSelectionDesc.stringValue = @"Choose which applications to capture. Input will only be recorded when a selected app is active.";
    }
}

// NSTableViewDataSource
- (NSInteger)numberOfRowsInTableView:(NSTableView *)tableView {
    return g_available_apps ? g_available_apps.count : 0;
}

// NSTableViewDelegate
- (NSView *)tableView:(NSTableView *)tableView viewForTableColumn:(NSTableColumn *)tableColumn row:(NSInteger)row {
    if (row >= (NSInteger)g_available_apps.count) return nil;
    
    NSDictionary *app = g_available_apps[row];
    NSString *identifier = tableColumn.identifier;
    CGFloat rowHeight = tableView.rowHeight;
    CGFloat checkboxSize = 18.0;
    CGFloat checkboxY = floor((rowHeight - checkboxSize) / 2.0);
    CGFloat textHeight = 17.0;
    CGFloat textY = floor((rowHeight - textHeight) / 2.0);
    
    if ([identifier isEqualToString:@"check"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        CGFloat checkboxX = floor((tableColumn.width - checkboxSize) / 2.0);
        NSButton *checkbox = [[NSButton alloc] initWithFrame:NSMakeRect(checkboxX, checkboxY, checkboxSize, checkboxSize)];
        checkbox.buttonType = NSButtonTypeSwitch;
        checkbox.title = @"";
        checkbox.tag = row;
        checkbox.target = self;
        checkbox.action = @selector(appCheckboxChanged:);
        
        NSString *bundleId = app[@"bundle_id"];
        checkbox.state = [g_selected_apps containsObject:bundleId] ? NSControlStateValueOn : NSControlStateValueOff;
        
        [container addSubview:checkbox];
        return container;
    } else if ([identifier isEqualToString:@"name"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(0, textY, tableColumn.width, textHeight)];
        field.stringValue = app[@"name"] ?: @"Unknown";
        field.bezeled = NO;
        field.editable = NO;
        field.drawsBackground = NO;
        field.font = [NSFont systemFontOfSize:12];
        // Whitelisted but not running: greyed so it reads as "kept, not currently capturable".
        field.textColor = [app[@"not_running"] boolValue] ? [NSColor secondaryLabelColor] : [NSColor labelColor];
        field.lineBreakMode = NSLineBreakByTruncatingTail;
        field.autoresizingMask = NSViewWidthSizable;
        [container addSubview:field];
        return container;
    } else if ([identifier isEqualToString:@"bundle"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(0, textY, tableColumn.width, textHeight)];
        field.stringValue = app[@"bundle_id"] ?: @"";
        field.bezeled = NO;
        field.editable = NO;
        field.drawsBackground = NO;
        field.font = [NSFont systemFontOfSize:11];
        field.textColor = [NSColor secondaryLabelColor];
        field.lineBreakMode = NSLineBreakByTruncatingTail;
        field.autoresizingMask = NSViewWidthSizable;
        [container addSubview:field];
        return container;
    }
    
    return nil;
}

- (void)appCheckboxChanged:(id)sender {
    NSButton *checkbox = (NSButton *)sender;
    NSInteger row = checkbox.tag;
    [self setAppSelectedForRow:row selected:(checkbox.state == NSControlStateValueOn)];
}

- (void)setAppSelectedForRow:(NSInteger)row selected:(BOOL)selected {
    if (row < 0 || row >= (NSInteger)g_available_apps.count) return;

    NSDictionary *app = g_available_apps[row];
    NSString *bundleId = app[@"bundle_id"];
    if (!bundleId) return;

    if (selected) {
        [g_selected_apps addObject:bundleId];
    } else {
        [g_selected_apps removeObject:bundleId];
    }
}

- (void)tableViewSelectionDidChange:(NSNotification *)notification {
    NSTableView *tableView = notification.object;
    if (tableView != _appTableView) return;

    NSInteger row = tableView.selectedRow;
    if (row < 0 || _captureAllCheckbox.state == NSControlStateValueOn) return;

    BOOL clickedCheckColumn = NO;
    NSInteger clickedColumn = tableView.clickedColumn;
    if (clickedColumn >= 0 && clickedColumn < (NSInteger)tableView.tableColumns.count) {
        NSTableColumn *column = tableView.tableColumns[clickedColumn];
        clickedCheckColumn = [column.identifier isEqualToString:@"check"];
    }

    if (!clickedCheckColumn) {
        NSDictionary *app = g_available_apps[row];
        NSString *bundleId = app[@"bundle_id"];
        BOOL currentlySelected = bundleId && [g_selected_apps containsObject:bundleId];
        [self setAppSelectedForRow:row selected:!currentlySelected];
        NSIndexSet *rowIndexes = [NSIndexSet indexSetWithIndex:row];
        NSIndexSet *columnIndexes = [NSIndexSet indexSetWithIndexesInRange:NSMakeRange(0, tableView.numberOfColumns)];
        [tableView reloadDataForRowIndexes:rowIndexes columnIndexes:columnIndexes];
    }

    [tableView deselectAll:nil];
}

// ============================================================================
// Autostart Step
// ============================================================================

- (void)createAutostartView {
    _autostartView = [[NSView alloc] initWithFrame:_contentView.bounds];
    
    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 320, 550, 30)];
    title.stringValue = @"Automatic Startup";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:20];
    [_autostartView addSubview:title];
    
    // Description
    NSTextField *desc = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 260, 450, 50)];
    desc.stringValue = @"Would you like crowd-cast to start automatically when you log in?";
    desc.bezeled = NO;
    desc.editable = NO;
    desc.drawsBackground = NO;
    desc.alignment = NSTextAlignmentCenter;
    desc.font = [NSFont systemFontOfSize:14];
    desc.textColor = [NSColor secondaryLabelColor];
    [_autostartView addSubview:desc];
    
    // Autostart checkbox in a box
    NSBox *box = [[NSBox alloc] initWithFrame:NSMakeRect(100, 150, 350, 80)];
    box.boxType = NSBoxCustom;
    box.fillColor = [NSColor controlBackgroundColor];
    box.borderColor = [NSColor separatorColor];
    box.borderWidth = 1;
    box.cornerRadius = 8;
    box.titlePosition = NSNoTitle;
    [_autostartView addSubview:box];
    
    _autostartCheckbox = [[NSButton alloc] initWithFrame:NSMakeRect(120, 175, 310, 22)];
    _autostartCheckbox.buttonType = NSButtonTypeSwitch;
    _autostartCheckbox.title = @"Start crowd-cast on login";
    _autostartCheckbox.font = [NSFont boldSystemFontOfSize:13];
    // Seeded from the saved "start on login" preference (defaults on for a first run), so a
    // re-opened wizard shows the user's actual state instead of silently re-enabling it.
    _autostartCheckbox.state = g_seed_autostart ? NSControlStateValueOn : NSControlStateValueOff;
    [_autostartView addSubview:_autostartCheckbox];
    
    NSTextField *autostartDesc = [[NSTextField alloc] initWithFrame:NSMakeRect(140, 155, 280, 18)];
    autostartDesc.stringValue = @"Recommended for continuous data collection";
    autostartDesc.bezeled = NO;
    autostartDesc.editable = NO;
    autostartDesc.drawsBackground = NO;
    autostartDesc.font = [NSFont systemFontOfSize:11];
    autostartDesc.textColor = [NSColor secondaryLabelColor];
    [_autostartView addSubview:autostartDesc];
}

// ============================================================================
// Summary Step
// ============================================================================

- (void)createSummaryView {
    _summaryView = [[NSView alloc] initWithFrame:_contentView.bounds];
    
    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 320, 550, 30)];
    title.stringValue = @"Setup Complete";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:20];
    [_summaryView addSubview:title];
    
    // Description
    NSTextField *desc = [[NSTextField alloc] initWithFrame:NSMakeRect(50, 280, 450, 30)];
    desc.stringValue = @"Here's a summary of your configuration:";
    desc.bezeled = NO;
    desc.editable = NO;
    desc.drawsBackground = NO;
    desc.alignment = NSTextAlignmentCenter;
    desc.font = [NSFont systemFontOfSize:13];
    desc.textColor = [NSColor secondaryLabelColor];
    [_summaryView addSubview:desc];
    
    // Summary box
    NSBox *box = [[NSBox alloc] initWithFrame:NSMakeRect(80, 55, 390, 205)];
    box.boxType = NSBoxCustom;
    box.fillColor = [NSColor controlBackgroundColor];
    box.borderColor = [NSColor separatorColor];
    box.borderWidth = 1;
    box.cornerRadius = 8;
    box.titlePosition = NSNoTitle;
    [_summaryView addSubview:box];

    // Fixed summary rows
    NSTextField *permLabel = [self createSummaryLabel:@"Permissions:" y:225 bold:YES];
    [_summaryView addSubview:permLabel];
    _summaryPermissionsValueField = [self createSummaryValue:@"" y:225];
    [_summaryView addSubview:_summaryPermissionsValueField];

    NSTextField *captureLabel = [self createSummaryLabel:@"Capture Mode:" y:198 bold:YES];
    [_summaryView addSubview:captureLabel];
    _summaryCaptureValueField = [self createSummaryValue:@"" y:198];
    [_summaryView addSubview:_summaryCaptureValueField];

    NSTextField *autostartLabel = [self createSummaryLabel:@"Start on Login:" y:171 bold:YES];
    [_summaryView addSubview:autostartLabel];
    _summaryAutostartValueField = [self createSummaryValue:@"" y:171];
    [_summaryView addSubview:_summaryAutostartValueField];

    _summaryAppsLabel = [self createSummaryLabel:@"Selected Apps:" y:144 bold:YES];
    [_summaryView addSubview:_summaryAppsLabel];

    _summaryAppsScrollView = [[NSScrollView alloc] initWithFrame:NSMakeRect(120, 82, 300, 52)];
    _summaryAppsScrollView.hasVerticalScroller = YES;
    _summaryAppsScrollView.hasHorizontalScroller = NO;
    _summaryAppsScrollView.autohidesScrollers = YES;
    _summaryAppsScrollView.borderType = NSBezelBorder;

    _summaryAppsTextView = [[NSTextView alloc] initWithFrame:_summaryAppsScrollView.bounds];
    _summaryAppsTextView.editable = NO;
    _summaryAppsTextView.selectable = NO;
    _summaryAppsTextView.drawsBackground = NO;
    _summaryAppsTextView.font = [NSFont systemFontOfSize:11];
    _summaryAppsTextView.textContainerInset = NSMakeSize(2, 3);
    _summaryAppsTextView.verticallyResizable = YES;
    _summaryAppsTextView.horizontallyResizable = NO;
    _summaryAppsTextView.autoresizingMask = NSViewWidthSizable;
    _summaryAppsTextView.maxSize = NSMakeSize(CGFLOAT_MAX, CGFLOAT_MAX);
    _summaryAppsTextView.textContainer.containerSize = NSMakeSize(_summaryAppsScrollView.contentSize.width, CGFLOAT_MAX);
    _summaryAppsTextView.textContainer.widthTracksTextView = YES;
    _summaryAppsTextView.textContainer.lineFragmentPadding = 0;

    _summaryAppsScrollView.documentView = _summaryAppsTextView;
    [_summaryView addSubview:_summaryAppsScrollView];
}

- (void)updateSummaryView {
    BOOL allGranted = wizard_check_screen_recording() && wizard_check_accessibility();
    _summaryPermissionsValueField.stringValue = allGranted ? @"All granted" : @"Some missing";
    _summaryPermissionsValueField.textColor = allGranted ? [NSColor systemGreenColor] : [NSColor systemOrangeColor];
    
    NSString *captureValue;
    if (_captureAllCheckbox.state == NSControlStateValueOn) {
        captureValue = @"All applications";
    } else if (g_selected_apps.count == 0) {
        captureValue = @"No apps selected";
    } else {
        captureValue = [NSString stringWithFormat:@"%lu application(s)", (unsigned long)g_selected_apps.count];
    }
    _summaryCaptureValueField.stringValue = captureValue;
    _summaryCaptureValueField.textColor = [NSColor labelColor];

    _summaryAutostartValueField.stringValue = _autostartCheckbox.state == NSControlStateValueOn ? @"Yes" : @"No";
    _summaryAutostartValueField.textColor = [NSColor labelColor];

    BOOL showSelectedApps = (_captureAllCheckbox.state != NSControlStateValueOn && g_selected_apps.count > 0);
    _summaryAppsLabel.hidden = !showSelectedApps;
    _summaryAppsScrollView.hidden = !showSelectedApps;

    if (showSelectedApps) {
        NSMutableArray<NSString *> *selectedAppNames = [NSMutableArray array];
        NSMutableSet<NSString *> *seenBundleIds = [NSMutableSet set];

        // Keep summary ordering stable by following available app order first.
        for (NSDictionary *app in g_available_apps) {
            NSString *bundleId = app[@"bundle_id"];
            if (bundleId && [g_selected_apps containsObject:bundleId]) {
                [selectedAppNames addObject:(app[@"name"] ?: bundleId)];
                [seenBundleIds addObject:bundleId];
            }
        }

        // Include selected bundle IDs that are no longer present in the app list.
        NSMutableArray<NSString *> *extraBundleIds = [NSMutableArray array];
        for (NSString *bundleId in g_selected_apps) {
            if (![seenBundleIds containsObject:bundleId]) {
                [extraBundleIds addObject:bundleId];
            }
        }
        [extraBundleIds sortUsingSelector:@selector(localizedCaseInsensitiveCompare:)];
        [selectedAppNames addObjectsFromArray:extraBundleIds];

        NSMutableArray<NSString *> *lines = [NSMutableArray arrayWithCapacity:selectedAppNames.count];
        for (NSString *name in selectedAppNames) {
            [lines addObject:[NSString stringWithFormat:@"- %@", name]];
        }
        _summaryAppsTextView.string = [lines componentsJoinedByString:@"\n"];
        [_summaryAppsTextView scrollRangeToVisible:NSMakeRange(0, 0)];
    } else {
        _summaryAppsTextView.string = @"";
    }
}

- (NSTextField *)createSummaryLabel:(NSString *)text y:(CGFloat)y bold:(BOOL)bold {
    NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(100, y, 150, 18)];
    field.stringValue = text;
    field.bezeled = NO;
    field.editable = NO;
    field.drawsBackground = NO;
    field.font = bold ? [NSFont boldSystemFontOfSize:12] : [NSFont systemFontOfSize:12];
    return field;
}

- (NSTextField *)createSummaryValue:(NSString *)text y:(CGFloat)y {
    NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(250, y, 200, 18)];
    field.stringValue = text;
    field.bezeled = NO;
    field.editable = NO;
    field.drawsBackground = NO;
    field.font = [NSFont systemFontOfSize:12];
    return field;
}

// ============================================================================
// Navigation
// ============================================================================

- (void)showStep:(NSInteger)step {
    // Remove current step view
    for (NSView *subview in [_contentView.subviews copy]) {
        [subview removeFromSuperview];
    }
    
    // Stop permission timer if leaving permissions step
    if (_currentStep == 1) {
        [self stopPermissionTimer];
    }
    
    _currentStep = step;
    
    // Add new step view
    NSView *stepView = nil;
    switch (step) {
        case 0: stepView = _welcomeView; break;
        case 1: stepView = _permissionsView; break;
        case 2: stepView = _appSelectionView; break;
        case 3: stepView = _autostartView; break;
        case 4: stepView = _summaryView; break;
    }
    
    if (stepView) {
        stepView.frame = _contentView.bounds;
        [_contentView addSubview:stepView];
    }
    
    // Update buttons
    _backButton.hidden = (step == 0);
    
    // Reset button color
    if (@available(macOS 11.0, *)) {
        _nextButton.bezelColor = nil;
    }
    
    if (step == 4) {
        _nextButton.title = @"Finish";
        [self updateSummaryView];
    } else if (step == 1) {
        // Permissions step - button text depends on permission state
        [self updateNextButtonForPermissions];
    } else {
        _nextButton.title = @"Next";
    }
    
    // Update step label
    _stepLabel.stringValue = [NSString stringWithFormat:@"Step %ld of 5", (long)(step + 1)];
    
    // Start permission timer if on permissions step
    if (step == 1) {
        [self startPermissionTimer];
    }
    
    // Reload table if on app selection step
    if (step == 2) {
        [_appTableView reloadData];
    }
}

- (void)backClicked:(id)sender {
    if (_currentStep > 0) {
        [self showStep:_currentStep - 1];
    }
}

- (void)nextClicked:(id)sender {
    // On permissions step, if not all required permissions granted, restart app
    if (_currentStep == 1 && !_allPermissionsGranted) {
        [self restartApp];
        return;
    }
    
    if (_currentStep < 4) {
        [self showStep:_currentStep + 1];
    } else {
        // Finish - save config and close
        [self finishWizard];
    }
}

- (void)stopModalNow {
    [NSApp stopModal];
}

- (void)cancelClicked:(id)sender {
    g_config->cancelled = YES;
    g_config->completed = NO;
    [self stopPermissionTimer];
    
    // Close window immediately so user sees feedback
    [self.window orderOut:nil];
    
    // Stop modal - use dispatch_async to ensure it runs on main thread after current event
    dispatch_async(dispatch_get_main_queue(), ^{
        [self stopModalNow];
    });
}

- (void)finishWizard {
    g_config->capture_all = (_captureAllCheckbox.state == NSControlStateValueOn);
    g_config->enable_autostart = (_autostartCheckbox.state == NSControlStateValueOn);
    g_config->completed = YES;
    g_config->cancelled = NO;
    
    // Copy selected apps
    if (g_selected_apps.count > 0 && !g_config->capture_all) {
        NSArray *apps = [g_selected_apps allObjects];
        const char **appArray = (const char **)malloc(sizeof(char *) * apps.count);
        for (NSUInteger i = 0; i < apps.count; i++) {
            appArray[i] = strdup([apps[i] UTF8String]);
        }
        g_config->selected_apps = appArray;
        g_config->selected_apps_count = apps.count;
    } else {
        g_config->selected_apps = NULL;
        g_config->selected_apps_count = 0;
    }
    
    [self stopPermissionTimer];
    
    // Close window immediately so user sees feedback
    [self.window orderOut:nil];
    
    // Stop modal - use dispatch_async to ensure it runs on main thread after current event
    dispatch_async(dispatch_get_main_queue(), ^{
        [self stopModalNow];
    });
}

- (void)windowWillClose:(NSNotification *)notification {
    // Only handle if not already processed by finish/cancel
    if (!g_config->completed && !g_config->cancelled) {
        g_config->cancelled = YES;
        [self stopPermissionTimer];
        [NSApp stopModal];
    }
}

@end

// ============================================================================
// C Interface Implementation
// ============================================================================

void wizard_set_apps(const WizardAppInfo *apps, size_t count) {
    if (!g_available_apps) {
        g_available_apps = [[NSMutableArray alloc] init];
    }
    [g_available_apps removeAllObjects];
    
    if (!g_selected_apps) {
        g_selected_apps = [[NSMutableSet alloc] init];
    }
    [g_selected_apps removeAllObjects];
    
    for (size_t i = 0; i < count; i++) {
        NSDictionary *app = @{
            @"bundle_id": apps[i].bundle_id ? [NSString stringWithUTF8String:apps[i].bundle_id] : @"",
            @"name": apps[i].name ? [NSString stringWithUTF8String:apps[i].name] : @"Unknown",
            @"pid": @(apps[i].pid)
        };
        [g_available_apps addObject:app];
    }
}

void wizard_set_selection(const char *const *apps, size_t count, bool capture_all) {
    if (!g_selected_apps) {
        g_selected_apps = [[NSMutableSet alloc] init];
    }
    [g_selected_apps removeAllObjects];

    for (size_t i = 0; i < count; i++) {
        if (apps[i]) {
            [g_selected_apps addObject:[NSString stringWithUTF8String:apps[i]]];
        }
    }
    g_seed_capture_all = capture_all ? YES : NO;

    // Give the apps that aren't running their own rows so the whole whitelist is visible.
    wizard_append_unlisted_apps(g_selected_apps);
}

int wizard_run(WizardConfig *config) {
    if (g_wizard_running) {
        return -1;
    }
    
    g_wizard_running = YES;
    g_config = config;

    // The caller seeds enable_autostart with the saved "start on login" preference; capture
    // it before the reset below, so the checkbox can reflect the user's actual state rather
    // than defaulting back on. (Mirrors wizard_run in src/ui/wizard_linux.c.)
    g_seed_autostart = config->enable_autostart ? YES : NO;

    // Initialize config
    config->capture_all = false;
    config->enable_autostart = true;
    config->selected_apps = NULL;
    config->selected_apps_count = 0;
    config->completed = false;
    config->cancelled = false;
    
    @autoreleasepool {
        // Ensure NSApplication is initialized
        NSApplication *app = [NSApplication sharedApplication];
        // Use Accessory policy - allows windows without dock icon
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        
        // Create and show wizard
        WizardWindowController *wizard = [[WizardWindowController alloc] init];
        
        // Set up window delegate to handle close
        [[NSNotificationCenter defaultCenter] addObserver:wizard
                                                 selector:@selector(windowWillClose:)
                                                     name:NSWindowWillCloseNotification
                                                   object:wizard.window];
        
        [wizard.window makeKeyAndOrderFront:nil];
        [app activateIgnoringOtherApps:YES];
        
        // Run modal
        [app runModalForWindow:wizard.window];
        
        [[NSNotificationCenter defaultCenter] removeObserver:wizard];
        
        // Properly close the window (not just hide it) to release graphics resources
        [wizard.window close];
        
        // Drain pending events to reset run loop state before OBS initialization.
        NSEvent *event;
        while ((event = [app nextEventMatchingMask:NSEventMaskAny
                                         untilDate:nil
                                            inMode:NSDefaultRunLoopMode
                                           dequeue:YES])) {
            [app sendEvent:event];
        }
        
        // Reset activation policy to Prohibited (no UI) - OBS will set up its own state
        [app setActivationPolicy:NSApplicationActivationPolicyProhibited];
    }
    
    g_wizard_running = NO;
    g_config = NULL;
    
    return config->completed ? 0 : -1;
}

void wizard_free_result(WizardConfig *config) {
    if (config->selected_apps) {
        for (size_t i = 0; i < config->selected_apps_count; i++) {
            free((void *)config->selected_apps[i]);
        }
        free((void *)config->selected_apps);
        config->selected_apps = NULL;
        config->selected_apps_count = 0;
    }
}

// ============================================================================
// Standalone App Selection Panel
// ============================================================================

@interface AppSelectionPanelController : NSWindowController <NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate>
@property (nonatomic, strong) NSTableView *tableView;
@property (nonatomic, strong) NSButton *captureAllCheckbox;
@property (nonatomic, strong) NSTextField *descLabel;
@property (nonatomic, strong) NSMutableSet<NSString *> *selectedApps;
@property (nonatomic) BOOL saved;
@end

@implementation AppSelectionPanelController

- (instancetype)initWithCurrentApps:(NSSet<NSString *> *)currentApps captureAll:(BOOL)captureAll {
    NSWindow *window = [[NSWindow alloc]
        initWithContentRect:NSMakeRect(0, 0, 500, 420)
                  styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                    backing:NSBackingStoreBuffered
                      defer:NO];
    window.title = @"CrowdCast Settings";
    [window center];

    self = [super initWithWindow:window];
    if (!self) return nil;

    window.delegate = self;
    _selectedApps = [currentApps mutableCopy];
    _saved = NO;

    NSView *content = window.contentView;

    // Title
    NSTextField *title = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 370, 500, 30)];
    title.stringValue = @"Select Applications";
    title.bezeled = NO;
    title.editable = NO;
    title.drawsBackground = NO;
    title.alignment = NSTextAlignmentCenter;
    title.font = [NSFont boldSystemFontOfSize:18];
    [content addSubview:title];

    // Description
    _descLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(30, 340, 440, 30)];
    _descLabel.bezeled = NO;
    _descLabel.editable = NO;
    _descLabel.drawsBackground = NO;
    _descLabel.alignment = NSTextAlignmentCenter;
    _descLabel.font = [NSFont systemFontOfSize:12];
    _descLabel.textColor = [NSColor secondaryLabelColor];
    [_descLabel setLineBreakMode:NSLineBreakByWordWrapping];
    [content addSubview:_descLabel];

    // Capture all checkbox
    _captureAllCheckbox = [[NSButton alloc] initWithFrame:NSMakeRect(30, 310, 440, 22)];
    _captureAllCheckbox.buttonType = NSButtonTypeSwitch;
    _captureAllCheckbox.title = @"Record entire screen";
    _captureAllCheckbox.font = [NSFont boldSystemFontOfSize:13];
    _captureAllCheckbox.state = captureAll ? NSControlStateValueOn : NSControlStateValueOff;
    _captureAllCheckbox.target = self;
    _captureAllCheckbox.action = @selector(captureAllToggled:);
    [content addSubview:_captureAllCheckbox];

    // Table
    NSScrollView *scrollView = [[NSScrollView alloc] initWithFrame:NSMakeRect(30, 60, 440, 240)];
    scrollView.hasVerticalScroller = YES;
    scrollView.autohidesScrollers = YES;
    scrollView.borderType = NSBezelBorder;

    _tableView = [[NSTableView alloc] initWithFrame:scrollView.bounds];
    _tableView.dataSource = self;
    _tableView.delegate = self;
    _tableView.rowHeight = 28;
    _tableView.headerView = nil;
    _tableView.usesAlternatingRowBackgroundColors = YES;
    _tableView.selectionHighlightStyle = NSTableViewSelectionHighlightStyleNone;

    NSTableColumn *checkCol = [[NSTableColumn alloc] initWithIdentifier:@"check"];
    checkCol.width = 30; checkCol.minWidth = 30; checkCol.maxWidth = 30;
    [_tableView addTableColumn:checkCol];

    NSTableColumn *nameCol = [[NSTableColumn alloc] initWithIdentifier:@"name"];
    nameCol.width = 200; nameCol.title = @"Application";
    [_tableView addTableColumn:nameCol];

    NSTableColumn *bundleCol = [[NSTableColumn alloc] initWithIdentifier:@"bundle"];
    bundleCol.width = 200; bundleCol.title = @"Bundle ID";
    [_tableView addTableColumn:bundleCol];

    scrollView.documentView = _tableView;
    [content addSubview:scrollView];

    // Buttons
    NSButton *cancelBtn = [[NSButton alloc] initWithFrame:NSMakeRect(290, 15, 90, 32)];
    cancelBtn.bezelStyle = NSBezelStyleRounded;
    cancelBtn.title = @"Cancel";
    cancelBtn.target = self;
    cancelBtn.action = @selector(cancelClicked:);
    [content addSubview:cancelBtn];

    NSButton *saveBtn = [[NSButton alloc] initWithFrame:NSMakeRect(390, 15, 90, 32)];
    saveBtn.bezelStyle = NSBezelStyleRounded;
    saveBtn.title = @"Save";
    saveBtn.keyEquivalent = @"\r";
    saveBtn.target = self;
    saveBtn.action = @selector(saveClicked:);
    [content addSubview:saveBtn];

    // Set initial state
    [self updateDescriptionAndTable];

    return self;
}

- (void)updateDescriptionAndTable {
    BOOL enabled = (_captureAllCheckbox.state == NSControlStateValueOn);
    _tableView.enabled = !enabled;
    _tableView.alphaValue = enabled ? 0.5 : 1.0;
    _descLabel.stringValue = enabled
        ? @"Everything visible on screen will be recorded, regardless of which app is active."
        : @"Choose which applications to capture. Input will only be recorded when a selected app is active.";
}

- (void)captureAllToggled:(id)sender {
    [self updateDescriptionAndTable];
}

- (void)saveClicked:(id)sender {
    _saved = YES;
    [NSApp stopModal];
    [self.window close];
}

- (void)cancelClicked:(id)sender {
    _saved = NO;
    [NSApp stopModal];
    [self.window close];
}

- (void)windowWillClose:(NSNotification *)notification {
    [NSApp stopModal];
}

// NSTableViewDataSource
- (NSInteger)numberOfRowsInTableView:(NSTableView *)tableView {
    return g_available_apps ? g_available_apps.count : 0;
}

// NSTableViewDelegate
- (NSView *)tableView:(NSTableView *)tableView viewForTableColumn:(NSTableColumn *)tableColumn row:(NSInteger)row {
    if (row >= (NSInteger)g_available_apps.count) return nil;

    NSDictionary *app = g_available_apps[row];
    NSString *identifier = tableColumn.identifier;
    CGFloat rowHeight = tableView.rowHeight;
    CGFloat textHeight = 17.0;
    CGFloat textY = floor((rowHeight - textHeight) / 2.0);

    if ([identifier isEqualToString:@"check"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        CGFloat checkboxSize = 18.0;
        CGFloat checkboxY = floor((rowHeight - checkboxSize) / 2.0);
        CGFloat checkboxX = floor((tableColumn.width - checkboxSize) / 2.0);
        NSButton *checkbox = [[NSButton alloc] initWithFrame:NSMakeRect(checkboxX, checkboxY, checkboxSize, checkboxSize)];
        checkbox.buttonType = NSButtonTypeSwitch;
        checkbox.title = @"";
        checkbox.tag = row;
        checkbox.target = self;
        checkbox.action = @selector(appCheckboxChanged:);
        NSString *bundleId = app[@"bundle_id"];
        checkbox.state = [_selectedApps containsObject:bundleId] ? NSControlStateValueOn : NSControlStateValueOff;
        [container addSubview:checkbox];
        return container;
    } else if ([identifier isEqualToString:@"name"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(0, textY, tableColumn.width, textHeight)];
        field.stringValue = app[@"name"] ?: @"Unknown";
        field.bezeled = NO; field.editable = NO; field.drawsBackground = NO;
        field.font = [NSFont systemFontOfSize:12];
        field.textColor = [app[@"not_running"] boolValue] ? [NSColor secondaryLabelColor] : [NSColor labelColor];
        field.lineBreakMode = NSLineBreakByTruncatingTail;
        [container addSubview:field];
        return container;
    } else if ([identifier isEqualToString:@"bundle"]) {
        NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, tableColumn.width, rowHeight)];
        NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(0, textY, tableColumn.width, textHeight)];
        field.stringValue = app[@"bundle_id"] ?: @"";
        field.bezeled = NO; field.editable = NO; field.drawsBackground = NO;
        field.font = [NSFont systemFontOfSize:11];
        field.textColor = [NSColor secondaryLabelColor];
        field.lineBreakMode = NSLineBreakByTruncatingTail;
        [container addSubview:field];
        return container;
    }
    return nil;
}

- (void)appCheckboxChanged:(id)sender {
    NSButton *checkbox = (NSButton *)sender;
    NSInteger row = checkbox.tag;
    if (row < 0 || row >= (NSInteger)g_available_apps.count) return;
    NSString *bundleId = g_available_apps[row][@"bundle_id"];
    if (!bundleId) return;
    if (checkbox.state == NSControlStateValueOn) {
        [_selectedApps addObject:bundleId];
    } else {
        [_selectedApps removeObject:bundleId];
    }
}

@end

// C API

void show_app_selection_panel(
    const char **current_apps,
    size_t current_count,
    bool capture_all,
    AppSelectionResult *result
) {
    result->saved = false;
    result->selected_apps = NULL;
    result->selected_apps_count = 0;
    result->capture_all = capture_all;

    @autoreleasepool {
        // Build current selection set
        NSMutableSet<NSString *> *currentSet = [[NSMutableSet alloc] init];
        for (size_t i = 0; i < current_count; i++) {
            if (current_apps[i]) {
                [currentSet addObject:[NSString stringWithUTF8String:current_apps[i]]];
            }
        }

        // Refresh available apps list
        NSArray<NSRunningApplication *> *running = [[NSWorkspace sharedWorkspace] runningApplications];
        if (!g_available_apps) {
            g_available_apps = [[NSMutableArray alloc] init];
        }
        [g_available_apps removeAllObjects];
        NSMutableSet<NSString *> *seen = [[NSMutableSet alloc] init];
        for (NSRunningApplication *app in running) {
            if (app.bundleIdentifier == nil) continue;
            if (app.activationPolicy != NSApplicationActivationPolicyRegular) continue;
            if ([seen containsObject:app.bundleIdentifier]) continue;
            [seen addObject:app.bundleIdentifier];
            [g_available_apps addObject:@{
                @"bundle_id": app.bundleIdentifier,
                @"name": app.localizedName ?: @"Unknown",
                @"pid": @(app.processIdentifier),
            }];
        }
        // Sort by name
        [g_available_apps sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
            return [a[@"name"] localizedCaseInsensitiveCompare:b[@"name"]];
        }];

        // Whitelisted apps that aren't running are kept on save either way (the read-back
        // below is the selection set, not the rows), but without a row the user cannot see
        // or deliberately remove them. Append them after the running apps.
        wizard_append_unlisted_apps(currentSet);

        AppSelectionPanelController *panel = [[AppSelectionPanelController alloc]
            initWithCurrentApps:currentSet captureAll:capture_all];

        [panel.window makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
        [NSApp runModalForWindow:panel.window];

        if (panel.saved) {
            result->saved = true;
            result->capture_all = (panel.captureAllCheckbox.state == NSControlStateValueOn);

            if (!result->capture_all) {
                NSArray<NSString *> *apps = [panel.selectedApps allObjects];
                size_t count = apps.count;
                const char **appArray = (const char **)malloc(sizeof(char *) * count);
                for (size_t i = 0; i < count; i++) {
                    appArray[i] = strdup(apps[i].UTF8String);
                }
                result->selected_apps = appArray;
                result->selected_apps_count = count;
            }
        }
    }
}

void app_selection_free_result(AppSelectionResult *result) {
    if (result->selected_apps) {
        for (size_t i = 0; i < result->selected_apps_count; i++) {
            free((void *)result->selected_apps[i]);
        }
        free((void *)result->selected_apps);
        result->selected_apps = NULL;
        result->selected_apps_count = 0;
    }
}

int wizard_check_accessibility(void) {
    return AXIsProcessTrusted() ? 1 : 0;
}

int wizard_check_screen_recording(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int wizard_request_accessibility(void) {
    NSDictionary *options = @{(__bridge NSString *)kAXTrustedCheckOptionPrompt: @YES};
    return AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)options) ? 1 : 0;
}

int wizard_request_screen_recording(void) {
    return CGRequestScreenCaptureAccess() ? 1 : 0;
}

void wizard_open_accessibility_settings(void) {
    [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"]];
}

void wizard_open_screen_recording_settings(void) {
    [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"]];
}

int wizard_check_notifications(void) {
    __block int result = 0;
    dispatch_semaphore_t semaphore = dispatch_semaphore_create(0);
    
    UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
    [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings * _Nonnull settings) {
        if (settings.authorizationStatus == UNAuthorizationStatusAuthorized) {
            result = 1;
        }
        dispatch_semaphore_signal(semaphore);
    }];
    
    dispatch_semaphore_wait(semaphore, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    return result;
}

void wizard_request_notifications(void) {
    UNUserNotificationCenter *center = [UNUserNotificationCenter currentNotificationCenter];
    [center requestAuthorizationWithOptions:(UNAuthorizationOptionAlert | UNAuthorizationOptionSound)
                          completionHandler:^(BOOL granted, NSError * _Nullable error) {
        if (granted) {
            NSLog(@"[CrowdCast Wizard] Notification permission granted");
        } else {
            NSLog(@"[CrowdCast Wizard] Notification permission denied: %@", error);
        }
    }];
}

void wizard_open_notifications_settings(void) {
    // Open System Preferences to Notifications settings for this app
    NSString *bundleId = [[NSBundle mainBundle] bundleIdentifier];
    if (bundleId) {
        // Try to open notifications settings directly
        NSURL *url = [NSURL URLWithString:[NSString stringWithFormat:@"x-apple.systempreferences:com.apple.preference.notifications?id=%@", bundleId]];
        [[NSWorkspace sharedWorkspace] openURL:url];
    } else {
        // Fallback to general notifications pane
        [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.notifications"]];
    }
}

// ============================================================================
// Two-button question (sign-in dialogs)
// ============================================================================

// The CFUserNotificationRefs on screen. Also the lock around them.
static NSMutableArray *open_question_alerts(void) {
    static NSMutableArray *alerts;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        alerts = [[NSMutableArray alloc] init];
    });
    return alerts;
}

int show_question_alert(const char *title, const char *text, const char *primary,
                        const char *secondary) {
    // Not an NSAlert: that must run on the main thread and would stop the tray loop until it is
    // answered. The system shows this one, and only the calling thread waits.
    @autoreleasepool {
        NSDictionary *content = @{
            (__bridge NSString *)kCFUserNotificationAlertHeaderKey : @(title),
            (__bridge NSString *)kCFUserNotificationAlertMessageKey : @(text),
            (__bridge NSString *)kCFUserNotificationDefaultButtonTitleKey : @(primary),
            (__bridge NSString *)kCFUserNotificationAlternateButtonTitleKey : @(secondary),
        };
        SInt32 error = 0;
        CFUserNotificationRef alert = CFUserNotificationCreate(
            NULL, 0,  // no timeout
            kCFUserNotificationNoteAlertLevel, &error, (__bridge CFDictionaryRef)content);
        if (alert == NULL || error != 0) {
            NSLog(@"[CrowdCast] Could not show a question: error %d", (int)error);
            if (alert != NULL) CFRelease(alert);
            return -1;
        }
        NSMutableArray *open = open_question_alerts();
        @synchronized(open) {
            [open addObject:(__bridge id)alert];
        }
        CFOptionFlags response = kCFUserNotificationCancelResponse;
        SInt32 failed = CFUserNotificationReceiveResponse(alert, 0, &response);
        @synchronized(open) {
            [open removeObjectIdenticalTo:(__bridge id)alert];
        }
        CFRelease(alert);
        if (failed != 0) return -1;
        switch (response & 0x3) {
            case kCFUserNotificationDefaultResponse: return 1;
            case kCFUserNotificationAlternateResponse: return 0;
            default: return -1;
        }
    }
}

void dismiss_question_alerts(void) {
    NSMutableArray *open = open_question_alerts();
    @synchronized(open) {
        for (id alert in open) {
            CFUserNotificationCancel((__bridge CFUserNotificationRef)alert);
        }
    }
}

// ============================================================================
// System Restart Alert
// ============================================================================

// One "restart your Mac" modal in flight at a time, PROCESS-WIDE: three independent
// subsystems can request it (the dead-source ladder, check_capture_health, and the
// black-output ladder), each with its own Rust-side de-dupe that knows nothing about the
// others. Without this guard two distinct failures in one session stack two copies of the
// same focus-stealing critical alert (red-team finding).
static atomic_bool restartAlertInFlight = false;

// Lock state, exported by tray_darwin.m. A modal dispatched while the screen is locked
// would queue behind the lock screen and ambush the participant the instant they unlock.
extern bool tray_screen_is_locked(void);

static void show_restart_mac_alert_when_visible(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (tray_screen_is_locked()) {
            // Try again once the session is plausibly visible; the in-flight guard keeps
            // this to a single waiter, so the retry chain can't accumulate.
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(60 * NSEC_PER_SEC)),
                           dispatch_get_main_queue(), ^{
                show_restart_mac_alert_when_visible();
            });
            return;
        }
        [NSApp activateIgnoringOtherApps:YES];

        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Screen Recording Is Not Working";
        alert.informativeText =
            @"CrowdCast cannot capture your screen. This usually happens "
             "after a display configuration change.\n\n"
             "Try one of these fixes:\n"
             "1. Disconnect and reconnect your monitor\n"
             "2. Log out and back in\n"
             "3. Restart your Mac";
        alert.alertStyle = NSAlertStyleCritical;
        [alert addButtonWithTitle:@"OK"];

        // Make the alert window float above everything
        alert.window.level = NSFloatingWindowLevel;

        [alert runModal];
        atomic_store(&restartAlertInFlight, false);
    });
}

void show_restart_mac_alert(void) {
    if (atomic_exchange(&restartAlertInFlight, true)) {
        return; // one copy is already showing or queued — never stack a second
    }
    show_restart_mac_alert_when_visible();
}
