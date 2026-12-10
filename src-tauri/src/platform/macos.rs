use std::{
    collections::{HashMap, HashSet},
    ffi::{c_char, CStr},
    sync::{LazyLock, Mutex, OnceLock},
};

use objc2::{
    class, msg_send,
    rc::autoreleasepool,
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
    sel, Encode, Encoding,
};
use tauri::Manager;

use crate::platform::{locale_to_language, run_media_command, update_launch_file};
use crate::state::{AppHandle, AppState};
use crate::timer::{lock_setup_error, lock_setup_is_current};

// CanJoinAllSpaces(1) | FullScreenAuxiliary(256)
const MACOS_LOCK_COLLECTION_BEHAVIOR_BASE: u64 = 1 | 256;
// CanJoinAllApplications (macOS 13.0+)
const MACOS_LOCK_COLLECTION_BEHAVIOR_JOIN_ALL_APPS: u64 = 1 << 18;
// NSScreenSaverWindowLevel
const MACOS_LOCK_WINDOW_LEVEL: i64 = 1000;

#[repr(C)]
#[derive(Clone, Copy)]
struct MacPoint {
    x: f64,
    y: f64,
}

unsafe impl Encode for MacPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MacSize {
    width: f64,
    height: f64,
}

unsafe impl Encode for MacSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MacRect {
    origin: MacPoint,
    size: MacSize,
}

unsafe impl Encode for MacRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[MacPoint::ENCODING, MacSize::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsVersion {
    major: isize,
    minor: isize,
    patch: isize,
}

unsafe impl Encode for OsVersion {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[isize::ENCODING, isize::ENCODING, isize::ENCODING],
    );
}

#[derive(Clone, Copy)]
struct MacosLockPanel {
    panel: usize,
    delegate: usize,
    source_window: usize,
}

static MACOS_LOCK_PANELS: OnceLock<Mutex<HashMap<String, MacosLockPanel>>> = OnceLock::new();
static MACOS_COLLECTION_BEHAVIOR: OnceLock<u64> = OnceLock::new();
static MACOS_SYSTEM_LANGUAGE: OnceLock<&'static str> = OnceLock::new();

fn macos_lock_panels() -> &'static Mutex<HashMap<String, MacosLockPanel>> {
    MACOS_LOCK_PANELS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Computes the `NSWindowCollectionBehavior` flags supported by the running
/// macOS version. `CanJoinAllApplications` (`1 << 18`) requires macOS 13+;
/// omitting it on macOS 10.15-12 avoids an invalid-argument exception.
pub fn macos_lock_collection_behavior() -> u64 {
    *MACOS_COLLECTION_BEHAVIOR.get_or_init(|| {
        autoreleasepool(|_| unsafe {
            let process_info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            let min_version = OsVersion {
                major: 13,
                minor: 0,
                patch: 0,
            };
            let is_macos_13_or_newer: Bool =
                msg_send![process_info, isOperatingSystemAtLeastVersion: min_version];
            if is_macos_13_or_newer.as_bool() {
                MACOS_LOCK_COLLECTION_BEHAVIOR_BASE | MACOS_LOCK_COLLECTION_BEHAVIOR_JOIN_ALL_APPS
            } else {
                MACOS_LOCK_COLLECTION_BEHAVIOR_BASE
            }
        })
    })
}

pub fn system_language() -> &'static str {
    MACOS_SYSTEM_LANGUAGE.get_or_init(|| {
        autoreleasepool(|_| unsafe {
            let languages: *mut AnyObject = msg_send![class!(NSLocale), preferredLanguages];
            if !languages.is_null() {
                let count: usize = msg_send![languages, count];
                if count > 0 {
                    let first: *mut AnyObject = msg_send![languages, objectAtIndex: 0usize];
                    if !first.is_null() {
                        let utf8: *const c_char = msg_send![first, UTF8String];
                        if !utf8.is_null() {
                            if let Ok(locale) = CStr::from_ptr(utf8).to_str() {
                                return locale_to_language(locale);
                            }
                        }
                    }
                }
            }
            if let Ok(lang) = std::env::var("LC_ALL").or_else(|_| std::env::var("LANG")) {
                return locale_to_language(&lang);
            }
            "en"
        })
    })
}

fn escape_plist_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        escaped.push_str(match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&apos;",
            '\r' => "&#13;",
            _ => {
                escaped.push(ch);
                continue;
            }
        });
    }
    escaped
}

pub fn apply_launch_at_login(app: &AppHandle, enable: bool) -> tauri::Result<()> {
    let plist_path = app
        .path()
        .home_dir()?
        .join("Library/LaunchAgents/com.acdiost.focuslock.plist");

    if enable {
        let exe = std::env::current_exe()?;
        let exe_str = escape_plist_path(&exe.to_string_lossy());
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>com.acdiost.focuslock</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{exe_str}</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<true/>\n\
             \t<key>KeepAlive</key>\n\
             \t<false/>\n\
             </dict>\n\
             </plist>\n"
        );
        update_launch_file(&plist_path, Some(&plist))
    } else {
        update_launch_file(&plist_path, None)
    }
}

fn macos_lock_panel_class() -> &'static AnyClass {
    extern "C-unwind" fn can_become_key(_panel: &AnyObject, _selector: Sel) -> Bool {
        Bool::YES
    }

    static CLASS: LazyLock<&'static AnyClass> = LazyLock::new(|| {
        let superclass = AnyClass::get(c"NSPanel").expect("NSPanel class is unavailable");
        let mut builder = ClassBuilder::new(c"FocusLockPanel", superclass)
            .expect("FocusLockPanel is already registered");
        // AppKit's default borderless panel cannot become key.
        unsafe {
            builder.add_method(
                sel!(canBecomeKeyWindow),
                can_become_key as extern "C-unwind" fn(_, _) -> _,
            );
        }
        builder.register()
    });
    *CLASS
}

extern "C-unwind" fn macos_panel_did_resign_key(
    _delegate: &AnyObject,
    _selector: Sel,
    notification: *mut AnyObject,
) {
    unsafe {
        if notification.is_null() {
            return;
        }
        let panel: *mut AnyObject = msg_send![notification, object];
        if panel.is_null() {
            return;
        }

        // AppKit can post the resignation before it assigns the next key window.
        let retained: *mut AnyObject = msg_send![panel, retain];
        let panel_address = retained as usize;
        dispatch2::DispatchQueue::main().exec_async(move || {
            let panel = panel_address as *mut AnyObject;
            macos_restore_lock_focus(panel);
            let _: () = msg_send![panel, release];
        });
    }
}

unsafe fn macos_restore_lock_focus(panel: *mut AnyObject) {
    let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    let key_window: *mut AnyObject = msg_send![ns_app, keyWindow];
    let key_is_lock = {
        let panels = macos_lock_panels().lock().unwrap();
        if !panels.values().any(|entry| entry.panel == panel as usize) {
            return;
        }
        panels
            .values()
            .any(|entry| entry.panel == key_window as usize)
    };
    let active: Bool = msg_send![ns_app, isActive];
    if key_is_lock && active.as_bool() {
        return;
    }

    let target = if key_is_lock { key_window } else { panel };
    let visible: Bool = msg_send![target, isVisible];
    if visible.as_bool() {
        let behavior = macos_lock_collection_behavior();
        let _: () = msg_send![target, setCollectionBehavior: behavior];
        let _: () = msg_send![target, setLevel: MACOS_LOCK_WINDOW_LEVEL];
        let _: () = msg_send![target, orderFrontRegardless];
        if !active.as_bool() {
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: Bool::YES];
        }
        let _: () = msg_send![target, makeKeyWindow];
    }
}

fn macos_panel_delegate_class() -> &'static AnyClass {
    static CLASS: LazyLock<&'static AnyClass> = LazyLock::new(|| {
        let superclass = AnyClass::get(c"NSObject").expect("NSObject class is unavailable");
        let mut builder = ClassBuilder::new(c"FocusLockPanelDelegate", superclass)
            .expect("FocusLockPanelDelegate is already registered");
        unsafe {
            builder.add_method(
                sel!(windowDidResignKey:),
                macos_panel_did_resign_key as extern "C-unwind" fn(_, _, _),
            );
        }
        builder.register()
    });
    *CLASS
}

// Synchronously hide the macOS menu bar and dock before any lock window is shown.
// Blocks the calling (timer) thread until the main thread has applied the options.
// Presentation flags 186 =
// HideDock(2)|HideMenuBar(8)|DisableAppleMenu(16)|DisableProcessSwitching(32)|DisableSessionTermination(128)
pub fn macos_hide_chrome_sync(app: &AppHandle) -> tauri::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    app.run_on_main_thread(move || unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        // Accessory applications are eligible to place overlay windows in
        // full-screen Spaces owned by other applications. Merely hiding the
        // Dock does not change a regular application's activation policy.
        let _: Bool = msg_send![ns_app, setActivationPolicy: 1_isize];
        let _: () = msg_send![ns_app, setPresentationOptions: 186_u64];
        let _ = tx.send(());
    })?;
    rx.recv().map_err(|_| tauri::Error::FailedToReceiveMessage)
}

// Configure and show all lock windows in a single main-thread dispatch.
// Called after macos_hide_chrome_sync so the menu bar is already gone.
// Window level 1000 = NSScreenSaverWindowLevel.
// Background #fdf9f5 matches the CSS lock-shell background exactly.
pub fn macos_show_locks(
    app: &AppHandle,
    generation: u64,
    labels: Vec<String>,
) -> tauri::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel::<tauri::Result<()>>();
    let app2 = app.clone();
    app.run_on_main_thread(move || unsafe {
        let result = (|| -> tauri::Result<()> {
            let state = app2.state::<AppState>();
            if !lock_setup_is_current(&state.runtime.lock().unwrap(), generation) {
                return Err(lock_setup_error("lock setup cancelled"));
            }

            let bg: *mut AnyObject = msg_send![
                class!(NSColor),
                colorWithRed: 0.992_f64,
                green: 0.976_f64,
                blue: 0.961_f64,
                alpha: 1.0_f64
            ];
            let behavior = macos_lock_collection_behavior();

            // Phase 1: configure all windows before any becomes visible.
            let mut panels: Vec<MacosLockPanel> = Vec::new();
            for label in &labels {
                let window = app2.get_webview_window(label).ok_or_else(|| {
                    tauri::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("lock window {label} disappeared during setup"),
                    ))
                })?;
                let tauri_window = window.ns_window()? as *mut AnyObject;

                // Tauri creates NSWindow instances. AppKit only consistently admits
                // floating NSPanel instances into another application's full-screen
                // Space, so move the existing WKWebView into a native panel.
                let frame: MacRect = msg_send![tauri_window, frame];
                let content: *mut AnyObject = msg_send![tauri_window, contentView];
                let panel: *mut AnyObject = msg_send![macos_lock_panel_class(), alloc];
                let panel: *mut AnyObject = msg_send![panel, init];
                if panel.is_null() {
                    return Err(tauri::Error::Io(std::io::Error::other(
                        "failed to create macOS lock panel",
                    )));
                }
                let delegate: *mut AnyObject = msg_send![macos_panel_delegate_class(), new];
                if delegate.is_null() {
                    let _: () = msg_send![panel, release];
                    return Err(tauri::Error::Io(std::io::Error::other(
                        "failed to create macOS lock panel delegate",
                    )));
                }
                let _: () = msg_send![panel, setStyleMask: 0_u64];
                let _: () = msg_send![panel, setFrame: frame, display: Bool::NO];
                if !content.is_null() {
                    let _: () = msg_send![panel, setContentView: content];
                }
                let _: () = msg_send![panel, setDelegate: delegate];
                let _: () = msg_send![panel, setFloatingPanel: Bool::YES];
                let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: Bool::NO];
                let _: () = msg_send![panel, setReleasedWhenClosed: Bool::NO];
                let _: () = msg_send![panel, setBackgroundColor: bg];
                let _: () = msg_send![panel, setOpaque: Bool::YES];
                let _: () = msg_send![panel, setHidesOnDeactivate: Bool::NO];
                let _: () = msg_send![panel, setCollectionBehavior: behavior];
                let _: () = msg_send![panel, setLevel: MACOS_LOCK_WINDOW_LEVEL];
                let _: () = msg_send![tauri_window, orderOut: std::ptr::null::<AnyObject>()];
                let _: *mut AnyObject = msg_send![tauri_window, retain];
                let lock_panel = MacosLockPanel {
                    panel: panel as usize,
                    delegate: delegate as usize,
                    source_window: tauri_window as usize,
                };
                macos_lock_panels()
                    .lock()
                    .unwrap()
                    .insert(label.clone(), lock_panel);
                panels.push(lock_panel);
            }

            // Phase 2: place the auxiliary windows in the current full-screen Space
            // before activating the application. Activating while they are hidden
            // can make AppKit switch to the main window's ordinary Space instead.
            for panel in &panels {
                let ptr = panel.panel as *mut AnyObject;
                let _: () = msg_send![ptr, orderFrontRegardless];
            }

            // A key window cannot take keyboard focus while its application is
            // inactive, so activate only after the lock windows are visible.
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: Bool::YES];

            // Phase 3: keyboard focus on the primary monitor's window.
            if let Some(panel) = panels.first() {
                let ptr = panel.panel as *mut AnyObject;
                let _: () = msg_send![ptr, makeKeyWindow];
            }
            Ok(())
        })();
        let _ = tx.send(result);
    })?;
    rx.recv().map_err(|_| tauri::Error::FailedToReceiveMessage)?
}

pub fn macos_close_panels(app: &AppHandle) -> HashSet<String> {
    let panels: Vec<(String, MacosLockPanel)> =
        macos_lock_panels().lock().unwrap().drain().collect();
    let labels = panels
        .iter()
        .map(|(label, _)| label.clone())
        .collect::<HashSet<_>>();
    let app2 = app.clone();
    if app
        .run_on_main_thread(move || unsafe {
            for (label, lock_panel) in panels {
                let panel = lock_panel.panel as *mut AnyObject;
                let delegate = lock_panel.delegate as *mut AnyObject;
                let source_window = lock_panel.source_window as *mut AnyObject;
                let _: () = msg_send![panel, setDelegate: std::ptr::null::<AnyObject>()];
                let content: *mut AnyObject = msg_send![panel, contentView];
                if !content.is_null() {
                    let _: () = msg_send![source_window, setContentView: content];
                }
                let _: () = msg_send![panel, orderOut: std::ptr::null::<AnyObject>()];
                let _: () = msg_send![panel, close];
                let _: () = msg_send![panel, release];
                let _: () = msg_send![delegate, release];
                let _: () = msg_send![source_window, release];

                // Restore the WKWebView before closing its Tauri source window.
                // Keeping both operations in one main-thread task prevents WebKit
                // teardown from racing the native NSPanel cleanup.
                if let Some(window) = app2.get_webview_window(&label) {
                    let _ = window.close();
                }
            }
        })
        .is_ok()
    {
        labels
    } else {
        HashSet::new()
    }
}

pub fn macos_lock_end(app: &AppHandle) {
    let _ = app.run_on_main_thread(|| unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![ns_app, setPresentationOptions: 0_u64];
        let _: Bool = msg_send![ns_app, setActivationPolicy: 0_isize];
    });
}

pub fn macos_refresh_main_window(app: &AppHandle, activate: bool) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if activate {
            let _: Bool = msg_send![ns_app, setActivationPolicy: 0_isize];
        }

        if let Some(window) = app2.get_webview_window("main") {
            let _ = window.eval(
                "document.documentElement.style.transform='translateZ(0)';\
                 requestAnimationFrame(()=>document.documentElement.style.transform='');",
            );
            if let Ok(ns_window) = window.ns_window() {
                let ns_window = ns_window as *mut AnyObject;
                let content: *mut AnyObject = msg_send![ns_window, contentView];
                if !content.is_null() {
                    let _: () = msg_send![content, setNeedsDisplay: Bool::YES];
                    let _: () = msg_send![content, displayIfNeeded];
                }
                if activate {
                    let _: () = msg_send![ns_window, orderFrontRegardless];
                    let _: () = msg_send![
                        ns_window,
                        makeKeyAndOrderFront: std::ptr::null::<AnyObject>()
                    ];
                }
            }
        }

        if activate {
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: Bool::YES];
        }
    });
}

pub fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    let script = if muted {
        "set volume output muted true"
    } else {
        "set volume output muted false"
    };
    run_media_command("osascript", &["-e", script]).map(|_| ())
}

pub fn platform_get_system_mute() -> Result<bool, String> {
    let output = run_media_command("osascript", &["-e", "output muted of (get volume settings)"])?;
    match String::from_utf8_lossy(&output).trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("macOS did not report the output mute state".to_string()),
    }
}
