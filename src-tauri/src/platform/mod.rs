#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use std::collections::HashSet;

#[cfg(not(target_os = "macos"))]
use crate::state::AppHandle;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub fn ignore_missing(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn update_launch_file(path: &Path, contents: Option<&str>) -> tauri::Result<()> {
    let result = match contents {
        Some(contents) => crate::state::write_atomic_file(path, contents.as_bytes()),
        None => ignore_missing(std::fs::remove_file(path)),
    };
    result.map_err(|error| {
        std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
    })?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn run_media_command(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|err| format!("failed to run {program}: {err}"))?;

    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("{program} exited with status {}", output.status)
        } else {
            stderr
        })
    }
}

pub fn locale_to_language(locale: &str) -> &'static str {
    let normalized = locale.trim().to_ascii_lowercase();
    if normalized.starts_with("zh") {
        "zh"
    } else {
        "en"
    }
}

#[cfg(any(target_os = "linux", test))]
pub fn resolve_unix_ctype_language(
    lc_all: Option<&str>,
    lc_ctype: Option<&str>,
    lang: Option<&str>,
) -> &'static str {
    for value in [lc_all, lc_ctype, lang].into_iter().flatten() {
        if !value.trim().is_empty() {
            return locale_to_language(value);
        }
    }
    "en"
}

#[cfg(target_os = "macos")]
pub use macos::{
    apply_launch_at_login, macos_close_panels, macos_hide_chrome_sync, macos_lock_end,
    macos_refresh_main_window, macos_show_locks, platform_get_system_mute,
    platform_set_system_mute, system_language,
};

#[cfg(target_os = "windows")]
pub use windows::{
    apply_launch_at_login, platform_get_system_mute, platform_set_system_mute, system_language,
};

#[cfg(target_os = "linux")]
pub use linux::{
    apply_launch_at_login, linux_keyboard_grab, linux_keyboard_ungrab, platform_get_system_mute,
    platform_set_system_mute, system_language,
};

#[cfg(not(target_os = "macos"))]
pub fn macos_hide_chrome_sync(_app: &AppHandle) -> tauri::Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn macos_close_panels(_app: &AppHandle) -> HashSet<String> {
    HashSet::new()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn macos_lock_end(_app: &AppHandle) {}

#[cfg(not(target_os = "macos"))]
pub fn macos_refresh_main_window(_app: &AppHandle, _activate: bool) {}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn apply_launch_at_login(_app: &AppHandle, enable: bool) -> tauri::Result<()> {
    if enable {
        return Err(
            std::io::Error::other("Launch at login is unavailable on this platform").into(),
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn platform_get_system_mute() -> Result<bool, String> {
    Err("system mute is not supported on this platform".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn platform_set_system_mute(_muted: bool) -> Result<(), String> {
    Err("system mute is not supported on this platform".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn system_language() -> &'static str {
    "en"
}
