use std::{ffi::c_void, path::PathBuf, sync::Mutex, thread, time::Duration};

use tauri::Manager;

use crate::platform::{resolve_unix_ctype_language, run_media_command, update_launch_file};
use crate::state::AppHandle;

extern "C" {
    fn gdk_display_get_default() -> *mut c_void;
    fn gdk_x11_display_get_type() -> usize;
    fn g_type_check_instance_is_a(instance: *mut c_void, iface_type: usize) -> i32;
    fn gdk_x11_display_get_xdisplay(display: *mut c_void) -> *mut x11::xlib::Display;
}

// Tracks whether an X11 keyboard grab is active on GDK's shared X11 Display.
// Guarded by a Mutex so grab/ungrab are serialized. Never XCloseDisplay on
// GDK's owned display connection.
static LINUX_X11_GRAB: Mutex<usize> = Mutex::new(0);

pub fn system_language() -> &'static str {
    // Match WebKitGTK's navigator.language (WTF::platformUserPreferredLanguages),
    // which reads LC_CTYPE via setlocale(LC_CTYPE, nullptr): LC_ALL -> LC_CTYPE -> LANG.
    let lc_all = std::env::var("LC_ALL").ok();
    let lc_ctype = std::env::var("LC_CTYPE").ok();
    let lang = std::env::var("LANG").ok();
    resolve_unix_ctype_language(lc_all.as_deref(), lc_ctype.as_deref(), lang.as_deref())
}

fn desktop_exec_path(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        // Desktop Entry string escaping is decoded before Exec quoting.
        match ch {
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '$' | '`' => {
                quoted.push_str(r"\\");
                quoted.push(ch);
            }
            '\n' => quoted.push_str(r"\n"),
            '\r' => quoted.push_str(r"\r"),
            '\t' => quoted.push_str(r"\t"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

pub fn apply_launch_at_login(app: &AppHandle, enable: bool) -> tauri::Result<()> {
    let desktop_path = app
        .path()
        .config_dir()?
        .join("autostart/com.acdiost.focuslock.desktop");

    if enable {
        let exe = std::env::current_exe()?;
        let env = app.env();
        // The mounted executable disappears when the AppImage exits.
        let exe = match (env.appdir, env.appimage) {
            (Some(mount), Some(image)) if exe.starts_with(&mount) => {
                let image = PathBuf::from(image);
                if !image.is_absolute() || !image.is_file() {
                    return Err(std::io::Error::other("Invalid APPIMAGE path").into());
                }
                image
            }
            _ => exe,
        };
        let exe_str = desktop_exec_path(&exe.to_string_lossy());
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Focus Lock\n\
             Comment=Pomodoro timer with break-time screen lock\n\
             Exec={exe_str}\n\
             Icon=com.acdiost.focuslock\n\
             Hidden=false\n\
             NoDisplay=false\n\
             X-GNOME-Autostart-enabled=true\n"
        );
        update_launch_file(&desktop_path, Some(&content))
    } else {
        update_launch_file(&desktop_path, None)
    }
}

unsafe fn gdk_x11_display() -> *mut x11::xlib::Display {
    let gdk_display = gdk_display_get_default();
    if gdk_display.is_null() {
        return std::ptr::null_mut();
    }
    let x11_type = gdk_x11_display_get_type();
    if x11_type == 0 || g_type_check_instance_is_a(gdk_display, x11_type) == 0 {
        return std::ptr::null_mut();
    }
    gdk_x11_display_get_xdisplay(gdk_display)
}

// Grab all keyboard input on GTK/GDK's own X11 Display connection so window
// manager shortcuts like Alt+Tab never reach the WM during a break, while
// owner_events=True still delivers key events (such as Escape when forceBreak
// is disabled) normally to Focus Lock's own windows. No-op on pure Wayland.
pub fn linux_keyboard_grab(app: &AppHandle) {
    if std::env::var("DISPLAY").is_err() {
        return;
    }
    // Release any previous grab before attempting a new one.
    linux_keyboard_ungrab(app);

    for _ in 0..5 {
        let (tx, rx) = std::sync::mpsc::channel::<Option<usize>>();
        if app
            .run_on_main_thread(move || unsafe {
                let display = gdk_x11_display();
                if display.is_null() {
                    let _ = tx.send(None);
                    return;
                }
                let screen = x11::xlib::XDefaultScreen(display);
                let root = x11::xlib::XRootWindow(display, screen);
                let rc = x11::xlib::XGrabKeyboard(
                    display,
                    root,
                    1,
                    x11::xlib::GrabModeAsync,
                    x11::xlib::GrabModeAsync,
                    x11::xlib::CurrentTime,
                );
                if rc == 0 {
                    x11::xlib::XFlush(display);
                    let _ = tx.send(Some(display as usize));
                } else {
                    let _ = tx.send(Some(0));
                }
            })
            .is_err()
        {
            return;
        }
        match rx.recv() {
            Ok(Some(ptr)) if ptr != 0 => {
                *LINUX_X11_GRAB.lock().unwrap() = ptr;
                return;
            }
            Ok(Some(_)) => {
                thread::sleep(Duration::from_millis(50));
            }
            _ => return,
        }
    }
}

pub fn linux_keyboard_ungrab(app: &AppHandle) {
    let ptr = {
        let mut guard = LINUX_X11_GRAB.lock().unwrap();
        let value = *guard;
        *guard = 0;
        value
    };
    if ptr != 0 {
        let _ = app.run_on_main_thread(move || unsafe {
            let display = ptr as *mut x11::xlib::Display;
            x11::xlib::XUngrabKeyboard(display, x11::xlib::CurrentTime);
            x11::xlib::XFlush(display);
        });
    }
}

pub fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    let value = if muted { "1" } else { "0" };
    let amixer_action = if muted { "mute" } else { "unmute" };
    run_media_command("pactl", &["set-sink-mute", "@DEFAULT_SINK@", value])
        .or_else(|_| run_media_command("amixer", &["-q", "set", "Master", amixer_action]))
        .map(|_| ())
}

pub fn platform_get_system_mute() -> Result<bool, String> {
    if let Ok(output) = run_media_command("pactl", &["get-sink-mute", "@DEFAULT_SINK@"]) {
        match String::from_utf8_lossy(&output).trim() {
            "Mute: yes" => return Ok(true),
            "Mute: no" => return Ok(false),
            _ => {}
        }
    }
    let output = run_media_command("amixer", &["get", "Master"])?;
    let status = String::from_utf8_lossy(&output);
    if status.contains("[on]") {
        Ok(false)
    } else if status.contains("[off]") {
        Ok(true)
    } else {
        Err("Linux audio mixer did not report the output mute state".to_string())
    }
}
