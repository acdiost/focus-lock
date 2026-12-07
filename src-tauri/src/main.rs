#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(unexpected_cfgs)]

use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

#[cfg(target_os = "macos")]
use std::collections::HashMap;

use chrono::Local;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tauri::{
    Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

type AppHandle = tauri::AppHandle<tauri::Wry>;

const STATE_FILE_NAME: &str = "state.json";
const LOCK_PREFIX: &str = "lock-screen-";
const ONLINE_QUOTE_ENDPOINT: &str = "https://v1.hitokoto.cn/?encode=json";
static SYSTEM_MUTE_OPERATION: tauri::async_runtime::Mutex<()> =
    tauri::async_runtime::Mutex::const_new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    focus_minutes: u64,
    break_minutes: u64,
    enable_online_quote: bool,
    auto_restart: bool,
    #[serde(default)]
    launch_on_login: bool,
    #[serde(default = "default_true")]
    force_break: bool,
    #[serde(default)]
    language: String,
}

fn default_true() -> bool { true }

impl Default for Settings {
    fn default() -> Self {
        Self {
            focus_minutes: 25,
            break_minutes: 5,
            enable_online_quote: true,
            auto_restart: false,
            launch_on_login: false,
            force_break: true,
            language: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Quote {
    text: String,
    author: Option<String>,
    source: String,
    fetched_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistentState {
    settings: Settings,
    today_date: String,
    today_tasks: Vec<String>,
    #[serde(default)]
    task_statuses: Vec<String>,
    quote_cache: Option<Quote>,
    completed_cycles: u32,
}

impl Default for PersistentState {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            today_date: today_string(),
            today_tasks: vec![String::new(); 3],
            task_statuses: vec!["none".to_string(); 3],
            quote_cache: None,
            completed_cycles: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Idle,
    Focus,
    Break,
}

#[derive(Debug, Clone)]
struct RuntimeState {
    phase: Phase,
    remaining_seconds: u64,
    total_seconds: u64,
    paused: bool,
    last_tick: Instant,
    lock_setup_pending: bool,
    lock_setup_error: Option<String>,
    current_quote: Quote,
    closing_lock_windows: HashSet<String>,
    #[cfg(any(target_os = "windows", test))]
    lock_window_epoch: u64,
    next_lock_generation: u64,
    lock_setup_failures: u32,
    ready_lock_windows: HashSet<String>,
    focus_lock_window: Option<String>,
    snapshot_revision: u64,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            remaining_seconds: 0,
            total_seconds: 0,
            paused: false,
            last_tick: Instant::now(),
            lock_setup_pending: false,
            lock_setup_error: None,
            current_quote: local_quote_for_seed(0),
            closing_lock_windows: HashSet::new(),
            #[cfg(any(target_os = "windows", test))]
            lock_window_epoch: 0,
            next_lock_generation: 0,
            lock_setup_failures: 0,
            ready_lock_windows: HashSet::new(),
            focus_lock_window: None,
            snapshot_revision: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    revision: u64,
    phase: Phase,
    remaining_seconds: u64,
    total_seconds: u64,
    paused: bool,
    lock_setup_pending: bool,
    lock_setup_error: Option<String>,
    completed_cycles: u32,
    today_date: String,
    settings: Settings,
    today_tasks: Vec<String>,
    task_statuses: Vec<String>,
    quote: Quote,
    state_load_warning: Option<StateLoadWarning>,
    launch_at_login_error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartConfig {
    focus_minutes: u64,
    break_minutes: u64,
}

#[derive(Debug, Deserialize)]
struct HitokotoResponse {
    hitokoto: String,
    from: Option<String>,
    from_who: Option<String>,
}

#[derive(Default)]
struct AppState {
    persistent: Mutex<PersistentState>,
    runtime: Mutex<RuntimeState>,
    last_tray_menu: Mutex<(u64, String)>,
    quote_client: OnceLock<Option<Client>>,
    quote_refresh: tauri::async_runtime::Mutex<()>,
    launch_at_login_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StateLoadWarning {
    details: String,
    backup_path: Option<String>,
}

struct StateStorage {
    file: Result<PathBuf, String>,
    warning: Option<StateLoadWarning>,
}

fn today_string() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn writable_state_file(app: &AppHandle) -> std::io::Result<&Path> {
    app.state::<StateStorage>().inner().file.as_deref()
        .map_err(|error| std::io::Error::other(error.clone()))
}

fn ensure_date_fresh(persistent: &mut PersistentState, today: &str) -> bool {
    let mut changed = false;
    if persistent.today_date != today {
        persistent.today_date = today.to_string();
        persistent.today_tasks = vec![String::new(); 3];
        persistent.task_statuses = vec!["none".to_string(); 3];
        persistent.completed_cycles = 0;
        changed = true;
    }
    changed |= persistent.today_tasks.len() != 3;
    changed |= persistent.task_statuses.len() != 3;
    persistent.today_tasks.resize(3, String::new());
    persistent.task_statuses.resize(3, "none".to_string());
    changed
}

fn ensure_today_fresh(persistent: &mut PersistentState) -> bool {
    ensure_date_fresh(persistent, &today_string())
}

fn record_completed_cycle_for_date(persistent: &mut PersistentState, today: &str) {
    ensure_date_fresh(persistent, today);
    persistent.completed_cycles = persistent.completed_cycles.saturating_add(1);
}

fn record_completed_cycle(persistent: &mut PersistentState) {
    record_completed_cycle_for_date(persistent, &today_string());
}

fn load_persistent_state(file: tauri::Result<PathBuf>) -> (PersistentState, StateStorage) {
    let file = match file {
        Ok(file) => file,
        Err(error) => return unavailable_state(error.to_string()),
    };

    let (state, warning) = match fs::read(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (PersistentState::default(), None),
        Err(error) => return unavailable_state(format!("{}: {error}", file.display())),
        Ok(contents) => match serde_json::from_slice::<PersistentState>(&contents) {
            Ok(mut state) => {
                if ensure_today_fresh(&mut state) {
                    if let Err(error) = write_persistent_state(&file, &state) {
                        eprintln!("failed to update loaded state {}: {error}", file.display());
                    }
                }
                (state, None)
            }
            Err(error) => {
                let backup = file.with_added_extension(format!(
                    "corrupt-{}-{}", Local::now().timestamp_nanos_opt().unwrap_or_default(), std::process::id(),
                ));
                if let Err(backup_error) = fs::rename(&file, &backup) {
                    return unavailable_state(format!(
                        "{}: {error}. Failed to move it to {}: {backup_error}",
                        file.display(), backup.display(),
                    ));
                }
                (PersistentState::default(), Some(StateLoadWarning {
                    details: error.to_string(),
                    backup_path: Some(backup.display().to_string()),
                }))
            }
        },
    };
    (state, StateStorage { file: Ok(file), warning })
}

fn unavailable_state(details: String) -> (PersistentState, StateStorage) {
    let warning = Some(StateLoadWarning { details: details.clone(), backup_path: None });
    (PersistentState::default(), StateStorage { file: Err(details), warning })
}

fn persist_state(app: &AppHandle, state: &PersistentState) -> tauri::Result<()> {
    write_persistent_state(writable_state_file(app)?, state)
}

fn write_persistent_state(file: &Path, state: &PersistentState) -> tauri::Result<()> {
    write_atomic_file(file, &serde_json::to_vec_pretty(state)?)?;
    Ok(())
}

fn write_atomic_file(file: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = file.with_added_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let mut output = fs::File::create(&temp)?;
        output.write_all(data)?;
        output.sync_all()?;
        drop(output);
        fs::rename(&temp, file)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn local_quote_seed() -> usize {
    today_string()
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize))
}

fn local_quotes() -> &'static [(&'static str, &'static str)] {
    &[
        ("先完成最重要的一件事，剩下的噪音会自己退后。", "Focus Lock"),
        ("专注不是压榨自己，而是替注意力清场。", "Focus Lock"),
        ("屏幕之外的几分钟休息，会换回来更长的稳定输出。", "Focus Lock"),
        ("不要把休息当中断，它是下一段专注的准备动作。", "Focus Lock"),
        ("今天真正重要的事情，通常不会超过三件。", "Focus Lock"),
        ("把目光从像素里拔出来，身体才会跟上你的节奏。", "Focus Lock"),
        ("好的节奏不是一直冲刺，而是知道什么时候停下来。", "Focus Lock"),
    ]
}

fn local_quote_for_seed(seed: usize) -> Quote {
    let quotes = local_quotes();
    let (text, author) = quotes[seed % quotes.len()];
    Quote {
        text: text.to_string(),
        author: Some(author.to_string()),
        source: "local".to_string(),
        fetched_at: None,
    }
}

fn build_snapshot(app: &AppHandle) -> Snapshot {
    let state = app.state::<AppState>();
    let mut persistent = state.persistent.lock().unwrap();
    if ensure_today_fresh(&mut persistent) {
        let _ = persist_state(app, &persistent);
    }
    let mut runtime = state.runtime.lock().unwrap();
    runtime.snapshot_revision += 1;
    let launch_at_login_error = state.launch_at_login_error.lock().unwrap().clone();
    Snapshot {
        revision: runtime.snapshot_revision,
        phase: runtime.phase,
        remaining_seconds: runtime.remaining_seconds,
        total_seconds: runtime.total_seconds,
        paused: runtime.paused,
        lock_setup_pending: runtime.lock_setup_pending,
        lock_setup_error: runtime.lock_setup_error.clone(),
        completed_cycles: persistent.completed_cycles,
        today_date: persistent.today_date.clone(),
        settings: persistent.settings.clone(),
        today_tasks: persistent.today_tasks.clone(),
        task_statuses: persistent.task_statuses.clone(),
        quote: runtime.current_quote.clone(),
        state_load_warning: app.state::<StateStorage>().warning.clone(),
        launch_at_login_error,
    }
}

fn refresh_daily_state(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let mut persistent = state.persistent.lock().unwrap();
    if !ensure_today_fresh(&mut persistent) {
        return false;
    }
    if let Err(error) = persist_state(app, &persistent) {
        eprintln!("failed to persist daily rollover: {error}");
    }
    true
}

fn build_tray_menu(
    app: &AppHandle,
    phase: Phase,
    paused: bool,
    cycles: u32,
    force_break: bool,
    tasks: &[(String, String)],
    lang: &str,
) -> tauri::Result<Menu<tauri::Wry>> {
    let en = lang == "en";

    let cycle_suffix = if cycles > 0 {
        if en {
            let unit = if cycles == 1 { "round" } else { "rounds" };
            format!(" · Today: {} {}", cycles, unit)
        } else {
            format!(" · 今日 {} 轮", cycles)
        }
    } else {
        String::new()
    };

    let status = match phase {
        Phase::Idle => format!("Focus Lock · {}{}", if en { "Idle" } else { "待机" }, cycle_suffix),
        Phase::Focus if paused => format!("{}{}", if en { "Paused" } else { "专注暂停" }, cycle_suffix),
        Phase::Focus => format!("{}{}", if en { "Focusing" } else { "专注中" }, cycle_suffix),
        Phase::Break => format!("{}{}", if en { "Break" } else { "休息中" }, cycle_suffix),
    };

    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(app, "status", &status, false, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;

    let has_tasks = tasks.iter().any(|(t, _)| !t.is_empty());
    if has_tasks {
        for (slot, (text, status_str)) in tasks.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let icon = match status_str.as_str() {
                "doing" => "◑",
                "done" => "✓",
                _ => "○",
            };
            let chars_count = text.chars().count();
            let label_text: String = text.chars().take(16).collect();
            let label_text = if chars_count > 16 { format!("{}…", label_text) } else { label_text };
            menu.append(&MenuItem::with_id(
                app,
                format!("task_{}", slot),
                format!("{} {}", icon, label_text),
                true,
                None::<&str>,
            )?)?;
        }
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }

    match phase {
        Phase::Idle => {
            menu.append(&MenuItem::with_id(app, "start", if en { "Start" } else { "开始番茄" }, true, None::<&str>)?)?;
        }
        Phase::Focus if paused => {
            menu.append(&MenuItem::with_id(app, "resume", if en { "Resume" } else { "继续专注" }, true, None::<&str>)?)?;
            menu.append(&MenuItem::with_id(app, "cancel", if en { "Cancel Round" } else { "取消本轮" }, true, None::<&str>)?)?;
        }
        Phase::Focus => {
            menu.append(&MenuItem::with_id(app, "pause", if en { "Pause" } else { "暂停专注" }, true, None::<&str>)?)?;
            menu.append(&MenuItem::with_id(app, "cancel", if en { "Cancel Round" } else { "取消本轮" }, true, None::<&str>)?)?;
        }
        Phase::Break if !force_break => {
            menu.append(&MenuItem::with_id(app, "end_break", if en { "End Break Early" } else { "提前结束休息" }, true, None::<&str>)?)?;
        }
        Phase::Break => {}
    }

    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "show", if en { "Show Window" } else { "显示主窗口" }, true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "about", if en { "About Focus Lock" } else { "关于 Focus Lock" }, true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", if en { "Quit" } else { "退出" }, true, None::<&str>)?)?;

    Ok(menu)
}

fn update_tray_menu(app: &AppHandle, snapshot: Snapshot) -> tauri::Result<()> {
    let state = app.state::<AppState>();
    let mut last_menu = state.last_tray_menu.lock().unwrap();
    if snapshot.revision <= last_menu.0 {
        return Ok(());
    }
    last_menu.0 = snapshot.revision;

    let tasks: Vec<_> = snapshot.today_tasks.into_iter().zip(snapshot.task_statuses).collect();
    let phase = snapshot.phase;
    let paused = snapshot.paused;
    let cycles = snapshot.completed_cycles;
    let force_break = snapshot.settings.force_break;
    let language = snapshot.settings.language;
    let new_key = format!("{phase:?}|{paused}|{cycles}|{force_break}|{language}|{tasks:?}");
    if new_key == last_menu.1 {
        return Ok(());
    }

    if let Some(tray) = app.tray_by_id("main-tray") {
        let menu = build_tray_menu(app, phase, paused, cycles, force_break, &tasks, &language)?;
        tray.set_menu(Some(menu))?;
        last_menu.1 = new_key;
    }
    Ok(())
}

fn emit_snapshot(app: &AppHandle) {
    let snapshot = build_snapshot(app);
    let _ = app.emit("pomodoro://state", &snapshot);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(error) = update_tray_menu(&handle, snapshot) {
            eprintln!("failed to update tray menu: {error}");
        }
    });
}

// ── Launch at login ─────────────────────────────────────

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn ignore_missing(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn update_launch_file(path: &Path, contents: Option<&str>) -> tauri::Result<()> {
    let result = match contents {
        Some(contents) => write_atomic_file(path, contents.as_bytes()),
        None => ignore_missing(fs::remove_file(path)),
    };
    result.map_err(|error| std::io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    Ok(())
}

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
fn apply_launch_at_login(app: &AppHandle, enable: bool) -> tauri::Result<()> {
    let plist_path = app.path().home_dir()?.join("Library/LaunchAgents/com.acdiost.focuslock.plist");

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

#[cfg(target_os = "windows")]
fn apply_launch_at_login(_app: &AppHandle, enable: bool) -> tauri::Result<()> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;

    const RUN_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run";
    let user = RegKey::predef(HKEY_CURRENT_USER);
    let run_key = match user.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE) {
        Ok(key) => key,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !enable {
                return Ok(());
            }
            user.create_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?.0
        }
        Err(error) => return Err(error.into()),
    };

    if enable {
        let exe = std::env::current_exe()?;
        let mut command = std::ffi::OsString::with_capacity(exe.as_os_str().len() + 2);
        command.push("\"");
        command.push(exe);
        command.push("\"");
        run_key.set_value("Focus Lock", &command)?;
    } else {
        ignore_missing(run_key.delete_value("Focus Lock"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn apply_launch_at_login(app: &AppHandle, enable: bool) -> tauri::Result<()> {
    let desktop_path = app.path().config_dir()?.join("autostart/com.acdiost.focuslock.desktop");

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

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn apply_launch_at_login(_app: &AppHandle, enable: bool) -> tauri::Result<()> {
    if enable {
        return Err(std::io::Error::other("Launch at login is unavailable on this platform").into());
    }
    Ok(())
}

fn current_quote(persistent: &PersistentState) -> Quote {
    persistent
        .quote_cache
        .as_ref()
        .filter(|quote| !quote.text.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| local_quote_for_seed(local_quote_seed()))
}

#[cfg(target_os = "macos")]
const MACOS_LOCK_COLLECTION_BEHAVIOR: u64 = 1 | 256 | (1 << 18);

#[cfg(target_os = "macos")]
const MACOS_LOCK_WINDOW_LEVEL: i64 = 1000;

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct MacosLockPanel {
    panel: usize,
    delegate: usize,
    source_window: usize,
}

#[cfg(target_os = "macos")]
static MACOS_LOCK_PANELS: OnceLock<Mutex<HashMap<String, MacosLockPanel>>> = OnceLock::new();

#[cfg(target_os = "macos")]
static MACOS_PANEL_DELEGATE_CLASS: OnceLock<usize> = OnceLock::new();

#[cfg(target_os = "macos")]
fn macos_lock_panels() -> &'static Mutex<HashMap<String, MacosLockPanel>> {
    MACOS_LOCK_PANELS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "macos")]
fn macos_lock_panel_class() -> &'static objc::runtime::Class {
    use objc::{sel, sel_impl};
    use objc::declare::ClassDecl;
    use objc::runtime::{Class, Object, Sel, BOOL, YES};
    use std::sync::LazyLock;

    extern "C" fn can_become_key(_panel: &Object, _selector: Sel) -> BOOL {
        YES
    }

    static CLASS: LazyLock<usize> = LazyLock::new(|| unsafe {
        let superclass = Class::get("NSPanel").expect("NSPanel class is unavailable");
        let mut declaration = ClassDecl::new("FocusLockPanel", superclass)
            .expect("FocusLockPanel is already registered");
        // AppKit's default borderless panel cannot become key.
        declaration.add_method(
            sel!(canBecomeKeyWindow),
            can_become_key as extern "C" fn(&Object, Sel) -> BOOL,
        );
        declaration.register() as *const Class as usize
    });
    unsafe { &*(*CLASS as *const Class) }
}

#[cfg(target_os = "macos")]
extern "C" fn macos_panel_did_resign_key(
    _delegate: &objc::runtime::Object,
    _selector: objc::runtime::Sel,
    notification: *mut objc::runtime::Object,
) {
    use objc::{msg_send, sel, sel_impl};
    use objc::runtime::Object;

    unsafe {
        let panel: *mut Object = msg_send![notification, object];
        if panel.is_null() {
            return;
        }

        // AppKit can post the resignation before it assigns the next key window.
        let retained: *mut Object = msg_send![panel, retain];
        let panel_address = retained as usize;
        dispatch2::DispatchQueue::main().exec_async(move || {
            let panel = panel_address as *mut Object;
            macos_restore_lock_focus(panel);
            let _: () = msg_send![panel, release];
        });
    }
}

#[cfg(target_os = "macos")]
unsafe fn macos_restore_lock_focus(panel: *mut objc::runtime::Object) {
    use objc::{class, msg_send, sel, sel_impl};
    use objc::runtime::Object;

    let ns_app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
    let key_window: *mut Object = msg_send![ns_app, keyWindow];
    let key_is_lock = {
        let panels = macos_lock_panels().lock().unwrap();
        if !panels.values().any(|entry| entry.panel == panel as usize) {
            return;
        }
        panels.values().any(|entry| entry.panel == key_window as usize)
    };
    let active: i8 = msg_send![ns_app, isActive];
    if key_is_lock && active != 0 {
        return;
    }

    let target = if key_is_lock { key_window } else { panel };
    let visible: i8 = msg_send![target, isVisible];
    if visible != 0 {
        let _: () = msg_send![target, setCollectionBehavior: MACOS_LOCK_COLLECTION_BEHAVIOR];
        let _: () = msg_send![target, setLevel: MACOS_LOCK_WINDOW_LEVEL];
        let _: () = msg_send![target, orderFrontRegardless];
        if active == 0 {
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: 1_i8];
        }
        let _: () = msg_send![target, makeKeyWindow];
    }
}

#[cfg(target_os = "macos")]
fn macos_panel_delegate_class() -> &'static objc::runtime::Class {
    let class_ptr = MACOS_PANEL_DELEGATE_CLASS.get_or_init(|| unsafe {
        use objc::{sel, sel_impl};
        use objc::declare::ClassDecl;
        use objc::runtime::Class;

        let superclass = Class::get("NSObject").expect("NSObject class is unavailable");
        let mut declaration = ClassDecl::new("FocusLockPanelDelegate", superclass)
            .expect("FocusLockPanelDelegate is already registered");
        declaration.add_method(
            sel!(windowDidResignKey:),
            macos_panel_did_resign_key
                as extern "C" fn(
                    &objc::runtime::Object,
                    objc::runtime::Sel,
                    *mut objc::runtime::Object,
                ),
        );
        declaration.register() as *const Class as usize
    });
    unsafe { &*(*class_ptr as *const objc::runtime::Class) }
}

struct SetupCleanupGuard<F: FnOnce()> {
    cleanup: Option<F>,
}

impl<F: FnOnce()> SetupCleanupGuard<F> {
    fn new(cleanup: F) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    fn commit(mut self) {
        self.cleanup.take();
    }
}

impl<F: FnOnce()> Drop for SetupCleanupGuard<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MacPoint {
    x: f64,
    y: f64,
}

#[cfg(target_os = "macos")]
unsafe impl objc::Encode for MacPoint {
    fn encode() -> objc::Encoding {
        unsafe { objc::Encoding::from_str("{CGPoint=dd}") }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MacSize {
    width: f64,
    height: f64,
}

#[cfg(target_os = "macos")]
unsafe impl objc::Encode for MacSize {
    fn encode() -> objc::Encoding {
        unsafe { objc::Encoding::from_str("{CGSize=dd}") }
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MacRect {
    origin: MacPoint,
    size: MacSize,
}

#[cfg(target_os = "macos")]
unsafe impl objc::Encode for MacRect {
    fn encode() -> objc::Encoding {
        unsafe { objc::Encoding::from_str("{CGRect={CGPoint=dd}{CGSize=dd}}") }
    }
}

// Synchronously hide the macOS menu bar and dock before any lock window is shown.
// Blocks the calling (timer) thread until the main thread has applied the options.
// Presentation flags 186 =
// HideDock(2)|HideMenuBar(8)|DisableAppleMenu(16)|DisableProcessSwitching(32)|DisableSessionTermination(128)
#[cfg(target_os = "macos")]
fn macos_hide_chrome_sync(app: &AppHandle) -> tauri::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    app.run_on_main_thread(move || unsafe {
        #[allow(unused_imports)]
        use objc::{class, msg_send, sel, sel_impl};
        use objc::runtime::Object;
        let ns_app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        // Accessory applications are eligible to place overlay windows in
        // full-screen Spaces owned by other applications. Merely hiding the
        // Dock does not change a regular application's activation policy.
        let _: i8 = msg_send![ns_app, setActivationPolicy: 1_i64];
        let _: () = msg_send![ns_app, setPresentationOptions: 186_u64];
        let _ = tx.send(());
    })?;
    rx.recv().map_err(|_| tauri::Error::FailedToReceiveMessage)
}

#[cfg(not(target_os = "macos"))]
fn macos_hide_chrome_sync(_app: &AppHandle) -> tauri::Result<()> {
    Ok(())
}

// Configure and show all lock windows in a single main-thread dispatch.
// Called after macos_hide_chrome_sync so the menu bar is already gone.
// Window level 1000 = NSScreenSaverWindowLevel.
// Collection behavior 262401 = CanJoinAllSpaces(1)|FullScreenAuxiliary(256)
//                            |CanJoinAllApplications(262144).
// CanJoinAllApplications (macOS 13+) is the flag that permits system overlays
// to join full-screen Spaces owned by other applications. CanJoinAllSpaces on
// its own does not cross that application boundary.
// Background #fdf9f5 matches the CSS lock-shell background exactly.
#[cfg(target_os = "macos")]
fn macos_show_locks(app: &AppHandle, generation: u64, labels: Vec<String>) -> tauri::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel::<tauri::Result<()>>();
    let app2 = app.clone();
    app.run_on_main_thread(move || unsafe {
        #[allow(unused_imports)]
        use objc::{class, msg_send, sel, sel_impl};
        use objc::runtime::Object;

        let result = (|| -> tauri::Result<()> {
            let state = app2.state::<AppState>();
            if !lock_setup_is_current(&state.runtime.lock().unwrap(), generation) {
                return Err(lock_setup_error("lock setup cancelled"));
            }

            let bg: *mut Object = msg_send![class!(NSColor),
                colorWithRed: 0.992_f64
                green:        0.976_f64
                blue:         0.961_f64
                alpha:        1.0_f64];

            // Phase 1: configure all windows before any becomes visible.
            let mut panels: Vec<MacosLockPanel> = Vec::new();
            for label in &labels {
                let window = app2.get_webview_window(label).ok_or_else(|| {
                    tauri::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("lock window {label} disappeared during setup"),
                    ))
                })?;
                let tauri_window = window.ns_window()? as *mut Object;

                // Tauri creates NSWindow instances. AppKit only consistently admits
                // floating NSPanel instances into another application's full-screen
                // Space, so move the existing WKWebView into a native panel.
                let frame: MacRect = msg_send![tauri_window, frame];
                let content: *mut Object = msg_send![tauri_window, contentView];
                let panel: *mut Object = msg_send![macos_lock_panel_class(), alloc];
                let panel: *mut Object = msg_send![panel, init];
                if panel.is_null() {
                    return Err(tauri::Error::Io(std::io::Error::other(
                        "failed to create macOS lock panel",
                    )));
                }
                let delegate: *mut Object = msg_send![macos_panel_delegate_class(), new];
                let _: () = msg_send![panel, setStyleMask: 0_u64];
                let _: () = msg_send![panel, setFrame: frame display: 0_i8];
                let _: () = msg_send![panel, setContentView: content];
                let _: () = msg_send![panel, setDelegate: delegate];
                let _: () = msg_send![panel, setFloatingPanel: 1_i8];
                let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: 0_i8];
                let _: () = msg_send![panel, setReleasedWhenClosed: 0_i8];
                let _: () = msg_send![panel, setBackgroundColor: bg];
                let _: () = msg_send![panel, setOpaque: 1_i8];
                let _: () = msg_send![panel, setHidesOnDeactivate: 0_i8];
                let _: () =
                    msg_send![panel, setCollectionBehavior: MACOS_LOCK_COLLECTION_BEHAVIOR];
                let _: () = msg_send![panel, setLevel: MACOS_LOCK_WINDOW_LEVEL];
                let _: () = msg_send![tauri_window, orderOut: std::ptr::null::<Object>()];
                let _: *mut Object = msg_send![tauri_window, retain];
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
                let ptr = panel.panel as *mut Object;
                let _: () = msg_send![ptr, orderFrontRegardless];
            }

            // A key window cannot take keyboard focus while its application is
            // inactive, so activate only after the lock windows are visible.
            let ns_app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: 1_i8];

            // Phase 3: keyboard focus on the primary monitor's window.
            if let Some(panel) = panels.first() {
                let ptr = panel.panel as *mut Object;
                let _: () = msg_send![ptr, makeKeyWindow];
            }
            Ok(())
        })();
        let _ = tx.send(result);
    })?;
    rx.recv().map_err(|_| tauri::Error::FailedToReceiveMessage)?
}

#[cfg(target_os = "macos")]
fn macos_close_panels(app: &AppHandle) -> HashSet<String> {
    let panels: Vec<(String, MacosLockPanel)> =
        macos_lock_panels().lock().unwrap().drain().collect();
    let labels = panels
        .iter()
        .map(|(label, _)| label.clone())
        .collect::<HashSet<_>>();
    let app2 = app.clone();
    if app
        .run_on_main_thread(move || unsafe {
            use objc::runtime::Object;
            #[allow(unused_imports)]
            use objc::{msg_send, sel, sel_impl};
            for (label, lock_panel) in panels {
                let panel = lock_panel.panel as *mut Object;
                let delegate = lock_panel.delegate as *mut Object;
                let source_window = lock_panel.source_window as *mut Object;
                let _: () = msg_send![panel, setDelegate: std::ptr::null::<Object>()];
                let content: *mut Object = msg_send![panel, contentView];
                if !content.is_null() {
                    let _: () = msg_send![source_window, setContentView: content];
                }
                let _: () = msg_send![panel, orderOut: std::ptr::null::<Object>()];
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

#[cfg(not(target_os = "macos"))]
fn macos_close_panels(_app: &AppHandle) -> HashSet<String> {
    HashSet::new()
}

#[cfg(target_os = "macos")]
fn macos_lock_end(app: &AppHandle) {
    let _ = app.run_on_main_thread(|| unsafe {
        #[allow(unused_imports)]
        use objc::{class, msg_send, sel, sel_impl};
        use objc::runtime::Object;
        let ns_app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![ns_app, setPresentationOptions: 0_u64];
        let _: i8 = msg_send![ns_app, setActivationPolicy: 0_i64];
    });
}

#[cfg(not(target_os = "macos"))]
fn macos_lock_end(_app: &AppHandle) {}

// Stores the X11 Display pointer (as usize) while a keyboard grab is active.
// Zero means no grab. Guarded by a Mutex so grab/ungrab are serialized.
#[cfg(target_os = "linux")]
static LINUX_X11_GRAB: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

// Grab all keyboard input at the X11 level so window-manager shortcuts like
// Alt+Tab never reach the WM during a break. owner_events=True means our own
// windows still receive key events normally. No-op on pure Wayland (no DISPLAY).
#[cfg(target_os = "linux")]
fn linux_keyboard_grab() {
    if std::env::var("DISPLAY").is_err() { return; }
    unsafe {
        let display = x11::xlib::XOpenDisplay(std::ptr::null());
        if display.is_null() { return; }
        let screen = x11::xlib::XDefaultScreen(display);
        let root   = x11::xlib::XRootWindow(display, screen);
        for _ in 0..5 {
            let rc = x11::xlib::XGrabKeyboard(
                display, root, 1,
                x11::xlib::GrabModeAsync, x11::xlib::GrabModeAsync,
                x11::xlib::CurrentTime,
            );
            if rc == 0 { // GrabSuccess
                x11::xlib::XFlush(display);
                *LINUX_X11_GRAB.lock().unwrap() = display as usize;
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        x11::xlib::XCloseDisplay(display);
    }
}

#[cfg(target_os = "linux")]
fn linux_keyboard_ungrab() {
    let ptr = { let mut g = LINUX_X11_GRAB.lock().unwrap(); let v = *g; *g = 0; v };
    if ptr != 0 {
        unsafe {
            let d = ptr as *mut x11::xlib::Display;
            x11::xlib::XUngrabKeyboard(d, x11::xlib::CurrentTime);
            x11::xlib::XFlush(d);
            x11::xlib::XCloseDisplay(d);
        }
    }
}

#[cfg(target_os = "windows")]
fn close_lock_windows(app: &AppHandle) {
    // Keep WebView2 lock windows alive between rounds. Repeatedly destroying and
    // recreating them races WebView2's asynchronous teardown on Windows, which
    // can leave later breaks without a window to show.
    for window in app
        .webview_windows()
        .into_iter()
        .filter(|(label, _)| label.starts_with(LOCK_PREFIX))
        .map(|(_, window)| window)
    {
        let _ = window.hide();
    }
}

#[cfg(not(target_os = "windows"))]
fn close_lock_windows(app: &AppHandle) {
    #[cfg(target_os = "linux")]
    linux_keyboard_ungrab();

    let labels: Vec<String> = app
        .webview_windows()
        .keys()
        .filter(|label| label.starts_with(LOCK_PREFIX))
        .cloned()
        .collect();

    // Window close requests are delivered asynchronously. Remember the exact
    // windows we asked to close instead of using a global boolean that can be
    // reset by the next break before an old request reaches the event loop.
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        runtime.closing_lock_windows.extend(labels.iter().cloned());
    }

    let panel_labels = macos_close_panels(app);
    for label in labels {
        if panel_labels.contains(&label) {
            continue;
        }
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.close();
        }
    }

    macos_lock_end(app);
}

fn lock_window_label(generation: u64, monitor_index: usize) -> String {
    format!("{LOCK_PREFIX}{generation}-{monitor_index}")
}

#[cfg(target_os = "windows")]
fn active_lock_window_label(epoch: u64, monitor_index: usize) -> String {
    // Stable labels let each monitor reuse the same hidden WebView2 window on
    // every healthy break. Recovery changes the epoch so a replacement never
    // waits for an unhealthy window's asynchronous teardown.
    windows_lock_window_label(epoch, monitor_index)
}

#[cfg(any(target_os = "windows", test))]
fn windows_lock_window_label(epoch: u64, monitor_index: usize) -> String {
    if epoch == 0 {
        format!("{LOCK_PREFIX}windows-{monitor_index}")
    } else {
        format!("{LOCK_PREFIX}windows-{epoch}-{monitor_index}")
    }
}

#[cfg(any(target_os = "windows", test))]
fn prepare_windows_lock_recovery(
    runtime: &mut RuntimeState,
    labels: impl IntoIterator<Item = String>,
) -> HashSet<String> {
    runtime.lock_window_epoch = runtime.lock_window_epoch.wrapping_add(1);
    runtime.focus_lock_window = None;
    // Repeating destroy requests can race a Destroyed event and reintroduce a
    // closing marker after the window has already disappeared.
    labels.into_iter()
        .filter(|label| runtime.closing_lock_windows.insert(label.clone()))
        .collect()
}

fn reconcile_closing_lock_windows(runtime: &mut RuntimeState, live_labels: &HashSet<String>) {
    // A delayed or missed callback must not leave an absent window marked as
    // closing forever. Keep authorization for windows that still exist.
    runtime.closing_lock_windows.retain(|label| live_labels.contains(label));
}

#[cfg(not(target_os = "windows"))]
fn active_lock_window_label(generation: u64, monitor_index: usize) -> String {
    lock_window_label(generation, monitor_index)
}

fn should_prevent_lock_close(runtime: &RuntimeState, label: &str) -> bool {
    runtime.phase == Phase::Break && !runtime.closing_lock_windows.contains(label)
}

#[cfg(any(not(target_os = "macos"), test))]
fn should_reassert_lock_focus(runtime: &RuntimeState, label: &str) -> bool {
    runtime.phase == Phase::Break && runtime.focus_lock_window.as_deref() == Some(label)
}

fn lock_setup_error(message: impl Into<String>) -> tauri::Error {
    tauri::Error::Io(std::io::Error::other(message.into()))
}

#[cfg(target_os = "windows")]
fn windows_is_on_current_virtual_desktop(
    window: &tauri::WebviewWindow<tauri::Wry>,
) -> tauri::Result<bool> {
    use windows::Win32::{
        System::Com::{CoCreateInstance, CLSCTX_ALL},
        UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager},
    };

    let _apartment = WindowsComApartment::initialize().map_err(lock_setup_error)?;
    unsafe {
        let manager: IVirtualDesktopManager =
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).map_err(|error| {
                lock_setup_error(format!("failed to open virtual desktop manager: {error}"))
            })?;
        manager
            .IsWindowOnCurrentVirtualDesktop(window.hwnd()?)
            .map(|on_current| on_current.as_bool())
            .map_err(|error| lock_setup_error(format!("failed to locate lock window desktop: {error}")))
    }
}

#[cfg(target_os = "windows")]
fn windows_current_virtual_desktop_id() -> tauri::Result<windows::core::GUID> {
    use windows::Win32::{
        System::Com::{CoCreateInstance, CLSCTX_ALL},
        UI::{
            Shell::{IVirtualDesktopManager, VirtualDesktopManager},
            WindowsAndMessaging::GetForegroundWindow,
        },
    };

    let _apartment = WindowsComApartment::initialize().map_err(lock_setup_error)?;
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return Err(lock_setup_error(
                "cannot determine the active Windows virtual desktop",
            ));
        }
        let manager: IVirtualDesktopManager =
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).map_err(|error| {
                lock_setup_error(format!("failed to open virtual desktop manager: {error}"))
            })?;
        manager.GetWindowDesktopId(foreground).map_err(|error| {
            lock_setup_error(format!("failed to read active virtual desktop: {error}"))
        })
    }
}

#[cfg(target_os = "windows")]
fn windows_move_to_virtual_desktop(
    window: &tauri::WebviewWindow<tauri::Wry>,
    desktop_id: &windows::core::GUID,
) -> tauri::Result<()> {
    use windows::Win32::{
        System::Com::{CoCreateInstance, CLSCTX_ALL},
        UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager},
    };

    let _apartment = WindowsComApartment::initialize().map_err(lock_setup_error)?;
    unsafe {
        let manager: IVirtualDesktopManager =
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).map_err(|error| {
                lock_setup_error(format!("failed to open virtual desktop manager: {error}"))
            })?;
        manager
            .MoveWindowToDesktop(window.hwnd()?, desktop_id)
            .map_err(|error| {
                lock_setup_error(format!(
                    "failed to move lock window to active virtual desktop: {error}"
                ))
            })?;
    }
    Ok(())
}

fn sync_lock_windows(
    app: &AppHandle,
    lock_generation: u64,
    monitors: Vec<tauri::Monitor>,
) -> tauri::Result<()> {
    let live_labels = app.webview_windows().into_keys().collect();
    let label_generation = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if !lock_setup_is_current(&runtime, lock_generation) {
            return Err(lock_setup_error("lock setup cancelled"));
        }
        reconcile_closing_lock_windows(&mut runtime, &live_labels);
        runtime.focus_lock_window = None;
        #[cfg(target_os = "windows")]
        { runtime.lock_window_epoch }
        #[cfg(not(target_os = "windows"))]
        { lock_generation }
    };
    close_lock_windows(app);

    // On macOS: hide menu bar and dock before any window is created so there is
    // no frame where the system chrome is visible behind the lock windows.
    macos_hide_chrome_sync(app)?;
    let setup_guard = SetupCleanupGuard::new(|| close_lock_windows(app));

    let mut labels: Vec<String> = Vec::new();
    #[cfg(target_os = "windows")]
    let mut current_virtual_desktop = None;
    for (index, monitor) in monitors.into_iter().enumerate() {
        // Windows uses a stable label to reuse WebView2 windows between rounds.
        // Other platforms keep generation-based labels so asynchronous teardown
        // from an old break cannot collide with a newly created window.
        let label = active_lock_window_label(label_generation, index);
        let size = monitor.size();
        let position = monitor.position();
        {
            let state = app.state::<AppState>();
            let runtime = state.runtime.lock().unwrap();
            if !lock_setup_is_current(&runtime, lock_generation) {
                return Err(lock_setup_error("lock setup cancelled"));
            }
            if runtime.closing_lock_windows.contains(&label) {
                return Err(lock_setup_error(format!("waiting for {label} to be destroyed")));
            }
        }
        let window = if let Some(window) = app.get_webview_window(&label) {
            window
        } else {
            let window = WebviewWindowBuilder::new(
                app,
                label.clone(),
                WebviewUrl::App("index.html#lock".into()),
            )
            .decorations(false)
            .resizable(false)
            .skip_taskbar(true)
            .visible_on_all_workspaces(true)
            .visible(false)
            .title("Focus Lock Break")
            .shadow(false)
            .inner_size(1.0, 1.0)
            .position(0.0, 0.0)
            .build()
            .map_err(|error| lock_setup_error(format!("failed to create {label}: {error}")))?;
            #[cfg(target_os = "windows")]
            window.with_webview(|webview| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
                use windows::core::Interface;

                // WebView2 can process refresh shortcuts before the page sees them.
                let result = webview.controller().CoreWebView2()
                    .and_then(|webview| webview.Settings())
                    .and_then(|settings| settings.cast::<ICoreWebView2Settings3>())
                    .and_then(|settings| settings.SetAreBrowserAcceleratorKeysEnabled(false));
                if let Err(error) = result {
                    eprintln!("failed to disable lock window browser shortcuts: {error}");
                }
            })?;
            window
        };

        // Correct with exact physical-pixel values: avoids 1-2px rounding errors
        // caused by dividing physical coords by a fractional scale factor, which
        // on Windows dual-monitor setups with mismatched DPI causes edge flicker.
        window.set_size(*size)
            .map_err(|error| lock_setup_error(format!("failed to resize {label}: {error}")))?;
        window.set_position(*position)
            .map_err(|error| lock_setup_error(format!("failed to position {label}: {error}")))?;

        // Tauri does not implement visible_on_all_workspaces on Windows. Move
        // each persistent WebView2 window to the desktop that is active now.
        #[cfg(target_os = "windows")]
        if !windows_is_on_current_virtual_desktop(&window)? {
            // Recreated windows need this check too: after an unhealthy WebView
            // is retired, its replacement can belong to the main window's old
            // desktop instead of the desktop currently in use.
            // A window already on this desktop needs no move. In particular,
            // GetForegroundWindow can be null while Windows changes activation;
            // that must not abort an otherwise valid break on this desktop.
            let desktop_id = match current_virtual_desktop {
                Some(desktop_id) => desktop_id,
                None => {
                    let desktop_id = windows_current_virtual_desktop_id()?;
                    current_virtual_desktop = Some(desktop_id);
                    desktop_id
                }
            };
            windows_move_to_virtual_desktop(&window, &desktop_id)?;
        }

        // tao applies these operations asynchronously on macOS. Do not move
        // the WebView into its NSPanel until the source NSWindow has the final
        // monitor frame, otherwise the panel permanently inherits the 1x1
        // bootstrap frame while tao later resizes only the hidden old window.
        #[cfg(target_os = "macos")]
        for _ in 0..50 {
            let size_ready = window.outer_size().map(|actual| actual == *size).unwrap_or(false);
            let position_ready = window
                .outer_position()
                .map(|actual| actual == *position)
                .unwrap_or(false);
            if size_ready && position_ready {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // On non-macOS platforms, use Tauri's window APIs directly.
        #[cfg(not(target_os = "macos"))]
        {
            window.set_always_on_top(true)?;
            window.show()?;
            window.unminimize()?;
            // On Linux, _NET_WM_STATE_ABOVE is not enough to cover dock/panel windows
            // (_NET_WM_WINDOW_TYPE_DOCK). Setting fullscreen triggers
            // _NET_WM_STATE_FULLSCREEN which X11/Mutter places above all panels.
            #[cfg(target_os = "linux")]
            window.set_fullscreen(true)?;

            // Getter requests are processed after the show/topmost requests, so
            // they also verify that an asynchronously reused window became live.
            if !window.is_visible()? {
                return Err(lock_setup_error(format!(
                    "lock window {label} did not become visible"
                )));
            }
            if !window.is_always_on_top()? {
                return Err(lock_setup_error(format!(
                    "lock window {label} did not become topmost"
                )));
            }
        }

        labels.push(label);
    }

    // A visible native window does not prove that its WebView is alive.
    // Probe each page after its listeners and initial snapshot are ready.
    // Allow cold WebViews and previously hidden pages time to initialize when
    // the machine is busy or has just resumed. Rest time remains paused.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let ready = {
            let state = app.state::<AppState>();
            let runtime = state.runtime.lock().unwrap();
            if !lock_setup_is_current(&runtime, lock_generation) {
                return Err(lock_setup_error("lock setup cancelled"));
            }
            labels.iter().all(|label| runtime.ready_lock_windows.contains(label))
        };
        if ready { break; }
        if Instant::now() >= deadline {
            return Err(lock_setup_error(format!("lock page readiness timed out: {}", labels.join(", "))));
        }
        for label in &labels {
            if let Some(window) = app.get_webview_window(label) {
                window.eval(format!("window.__focusLockReady?.({lock_generation})"))
                    .map_err(|error| lock_setup_error(format!("failed to probe {label}: {error}")))?;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    let focus_label = labels.first().cloned();
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if !lock_setup_is_current(&runtime, lock_generation) {
            return Err(lock_setup_error("lock setup cancelled"));
        }
        runtime.focus_lock_window = focus_label.clone();
    }

    // Only one window can own keyboard focus. Let the first monitor's lock
    // window claim it after every display overlay is already visible.
    #[cfg(not(target_os = "macos"))]
    if let Some(label) = focus_label {
        let window = app.get_webview_window(&label).ok_or_else(|| {
            lock_setup_error(format!(
                "focus lock window {label} disappeared during setup"
            ))
        })?;
        window.set_focus()?;
    }

    // On macOS: configure NSWindow level + show all windows in one main-thread
    // dispatch so no intermediate state is visible.
    #[cfg(target_os = "macos")]
    macos_show_locks(app, lock_generation, labels)?;

    // On Linux/X11 grab the keyboard after all lock windows are visible so
    // Alt+Tab and other WM shortcuts are intercepted before reaching the WM.
    #[cfg(target_os = "linux")]
    linux_keyboard_grab();

    setup_guard.commit();
    Ok(())
}

async fn refresh_online_quote(app: AppHandle) {
    let state = app.state::<AppState>();
    let Ok(_refresh) = state.quote_refresh.try_lock() else { return };
    {
        let persistent = state.persistent.lock().unwrap();
        let cache_fresh = persistent
            .quote_cache
            .as_ref()
            .filter(|quote| !quote.text.trim().is_empty())
            .and_then(|quote| quote.fetched_at.as_deref())
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
            .is_some_and(|fetched| Local::now().signed_duration_since(fetched).num_hours() < 24);
        if !persistent.settings.enable_online_quote || cache_fresh {
            return;
        }
    }

    let Some(client) = state.quote_client.get_or_init(|| {
        Client::builder().timeout(Duration::from_secs(3)).build().ok()
    }) else {
        return;
    };

    let response = match client.get(ONLINE_QUOTE_ENDPOINT).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return,
    };

    let payload = match response.json::<HitokotoResponse>().await {
        Ok(payload) if !payload.hitokoto.trim().is_empty() => payload,
        _ => return,
    };

    let quote = Quote {
        text: payload.hitokoto,
        author: payload.from_who.or(payload.from),
        source: "online".to_string(),
        fetched_at: Some(Local::now().to_rfc3339()),
    };

    {
        let mut persistent = state.persistent.lock().unwrap();
        if !persistent.settings.enable_online_quote {
            return;
        }
        persistent.quote_cache = Some(quote.clone());
        let _ = persist_state(&app, &persistent);
        let mut runtime = state.runtime.lock().unwrap();
        runtime.current_quote = quote;
    }
    emit_snapshot(&app);
}

fn begin_focus(app: &AppHandle, focus_minutes: u64, break_minutes: u64) -> Result<Snapshot, String> {
    let state = app.state::<AppState>();
    {
        let mut persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase != Phase::Idle {
            return Err("A focus or break session is already running".to_string());
        }
        ensure_today_fresh(&mut persistent);
        let previous_durations = (persistent.settings.focus_minutes, persistent.settings.break_minutes);
        persistent.settings.focus_minutes = focus_minutes.clamp(1, 180);
        persistent.settings.break_minutes = break_minutes.clamp(1, 60);
        if let Err(error) = persist_state(app, &persistent) {
            (persistent.settings.focus_minutes, persistent.settings.break_minutes) = previous_durations;
            return Err(error.to_string());
        }
        start_focus_runtime(&mut runtime, focus_minutes);
    }
    emit_snapshot(app);
    Ok(build_snapshot(app))
}

fn start_focus_runtime(runtime: &mut RuntimeState, focus_minutes: u64) {
    runtime.next_lock_generation = runtime.next_lock_generation.wrapping_add(1);
    runtime.lock_setup_failures = 0;
    runtime.lock_setup_error = None;
    runtime.focus_lock_window = None;
    runtime.lock_setup_pending = false;
    runtime.phase = Phase::Focus;
    runtime.remaining_seconds = focus_minutes.clamp(1, 180) * 60;
    runtime.total_seconds = runtime.remaining_seconds;
    runtime.paused = false;
    runtime.last_tick = Instant::now();
}

fn finish_break_runtime(runtime: &mut RuntimeState, settings: &Settings, early: bool) -> bool {
    if runtime.phase != Phase::Break
        || (early && settings.force_break)
        || (!early && (runtime.lock_setup_pending || runtime.remaining_seconds != 0))
    {
        return false;
    }
    if settings.auto_restart {
        start_focus_runtime(runtime, settings.focus_minutes);
    } else {
        reset_to_idle(runtime);
    }
    true
}

fn reset_to_idle(runtime: &mut RuntimeState) {
    runtime.next_lock_generation = runtime.next_lock_generation.wrapping_add(1);
    runtime.focus_lock_window = None;
    runtime.phase = Phase::Idle;
    runtime.lock_setup_pending = false;
    runtime.lock_setup_error = None;
    runtime.remaining_seconds = 0;
    runtime.total_seconds = 0;
    runtime.paused = false;
    runtime.last_tick = Instant::now();
}

fn cancel_round_runtime(runtime: &mut RuntimeState, settings: &Settings) -> bool {
    if runtime.phase == Phase::Idle || (runtime.phase == Phase::Break && settings.force_break) {
        return false;
    }
    reset_to_idle(runtime);
    true
}

fn transition_to_break(app: &AppHandle) {
    {
        let state = app.state::<AppState>();
        let mut persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase != Phase::Focus || runtime.paused || runtime.remaining_seconds != 0 {
            return;
        }
        record_completed_cycle(&mut persistent);
        let _ = persist_state(app, &persistent);
        runtime.phase = Phase::Break;
        runtime.remaining_seconds = persistent.settings.break_minutes * 60;
        runtime.total_seconds = runtime.remaining_seconds;
        runtime.paused = false;
        runtime.last_tick = Instant::now();
        runtime.current_quote = current_quote(&persistent);
        runtime.lock_setup_pending = true;
        runtime.lock_setup_failures = 0;
        runtime.lock_setup_error = None;
    }
    emit_snapshot(app);
    try_setup_break_lock(app);
    emit_snapshot(app);
    tauri::async_runtime::spawn(refresh_online_quote(app.clone()));
}

fn complete_lock_setup_attempt(runtime: &mut RuntimeState, succeeded: bool) {
    if runtime.phase == Phase::Break && runtime.lock_setup_pending {
        runtime.lock_setup_pending = !succeeded;
        // Failed setup must not consume rest time. Start the full countdown
        // only once the overlays are ready, and space retries five seconds apart.
        runtime.last_tick = Instant::now();
    }
}

fn lock_setup_is_current(runtime: &RuntimeState, generation: u64) -> bool {
    runtime.phase == Phase::Break && runtime.lock_setup_pending && runtime.next_lock_generation == generation
}

#[tauri::command]
fn lock_window_ready(window: tauri::WebviewWindow, generation: u64) {
    let state = window.state::<AppState>();
    let mut runtime = state.runtime.lock().unwrap();
    if window.label().starts_with(LOCK_PREFIX) && lock_setup_is_current(&runtime, generation) {
        runtime.ready_lock_windows.insert(window.label().to_string());
    }
}

fn record_lock_failure(runtime: &mut RuntimeState, error: String) -> bool {
    runtime.lock_setup_failures += 1;
    runtime.lock_setup_error = Some(error);
    if runtime.lock_setup_failures < 3 { return false; }
    runtime.phase = Phase::Idle;
    runtime.lock_setup_pending = false;
    runtime.remaining_seconds = 0;
    runtime.total_seconds = 0;
    runtime.paused = false;
    runtime.focus_lock_window = None;
    true
}

fn finish_lock_setup(runtime: &mut RuntimeState, generation: u64, result: Result<(), String>) -> Option<bool> {
    if !lock_setup_is_current(runtime, generation) {
        return None;
    }
    complete_lock_setup_attempt(runtime, result.is_ok());
    Some(match result {
        Ok(()) => { runtime.lock_setup_error = None; false }
        Err(error) => record_lock_failure(runtime, error),
    })
}

fn defer_lock_setup_for_missing_displays(runtime: &mut RuntimeState, generation: u64, now: Instant) {
    if !lock_setup_is_current(runtime, generation) {
        return;
    }
    // Display enumeration can be empty while the machine is asleep or displays
    // are reconnecting. Wait without exhausting the WebView failure budget or
    // consuming rest time; the timer will check again in five seconds.
    runtime.lock_setup_error = Some("Waiting for displays to become available".to_string());
    runtime.last_tick = now;
}

fn write_lock_error_log(dir: &Path, message: &str) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut file = fs::OpenOptions::new().create(true).append(true)
        .open(dir.join("lock-error.log"))?;
    file.write_all(message.as_bytes())
}

fn try_setup_break_lock(app: &AppHandle) {
    let generation = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase != Phase::Break || !runtime.lock_setup_pending { return; }
        runtime.next_lock_generation = runtime.next_lock_generation.wrapping_add(1);
        runtime.ready_lock_windows.clear();
        runtime.next_lock_generation
    };
    let result = match app.available_monitors() {
        Ok(monitors) if monitors.is_empty() => {
            let state = app.state::<AppState>();
            let mut runtime = state.runtime.lock().unwrap();
            defer_lock_setup_for_missing_displays(&mut runtime, generation, Instant::now());
            return;
        }
        Ok(monitors) => sync_lock_windows(app, generation, monitors),
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        let message = format!("{}: break lock attempt {generation}: {error}\n", Local::now().to_rfc3339());
        eprintln!("{message}");
        if let Ok(dir) = app.path().app_config_dir() {
            let _ = write_lock_error_log(&dir, &message);
        }
        // Retire unhealthy WebViews, including after cancellation. A later round
        // must not reuse one whose initialization or desktop operations failed.
        #[cfg(target_os = "windows")]
        {
            let windows: Vec<_> = app.webview_windows().into_iter()
                .filter(|(label, _)| label.starts_with(LOCK_PREFIX)).collect();
            let to_destroy = {
                let state = app.state::<AppState>();
                let mut runtime = state.runtime.lock().unwrap();
                prepare_windows_lock_recovery(
                    &mut runtime, windows.iter().map(|(label, _)| label.clone())
                )
            };
            for (label, window) in windows {
                if !to_destroy.contains(&label) {
                    continue;
                }
                let _ = window.hide();
                if let Err(error) = window.destroy() {
                    let message = format!(
                        "{}: failed to destroy unhealthy lock window {label}: {error}\n",
                        Local::now().to_rfc3339()
                    );
                    eprintln!("{message}");
                    if let Ok(dir) = app.path().app_config_dir() {
                        let _ = write_lock_error_log(&dir, &message);
                    }
                    // Permit another destruction attempt instead of leaving a
                    // label permanently marked as awaiting a Destroyed event.
                    let state = app.state::<AppState>();
                    state.runtime.lock().unwrap().closing_lock_windows.remove(&label);
                }
            }
        }
    }
    let exhausted = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        finish_lock_setup(&mut runtime, generation, result.map_err(|error| error.to_string()))
    };
    if exhausted != Some(false) {
        close_lock_windows(app);
    }
    if exhausted == Some(true) {
        show_main_window(app);
    }
}

fn exit_break(app: &AppHandle, early: bool) {
    let transitioned = {
        let state = app.state::<AppState>();
        let persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        finish_break_runtime(&mut runtime, &persistent.settings, early)
    };
    if !transitioned {
        return;
    }

    close_lock_windows(app);
    emit_snapshot(app);
}

fn cancel_round(app: &AppHandle) {
    let transitioned = {
        let state = app.state::<AppState>();
        let persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        cancel_round_runtime(&mut runtime, &persistent.settings)
    };
    if !transitioned {
        return;
    }
    close_lock_windows(app);
    emit_snapshot(app);
}

#[derive(Debug, PartialEq, Eq)]
enum TimerAction {
    None,
    Emit,
    EnterBreak,
    ExitBreak,
    RetryBreakLock,
}

fn advance_runtime(runtime: &mut RuntimeState, now: Instant) -> TimerAction {
    if runtime.phase == Phase::Idle || runtime.paused {
        return TimerAction::None;
    }
    let elapsed = now.duration_since(runtime.last_tick).as_secs();
    if runtime.lock_setup_pending {
        return if elapsed >= 5 {
            TimerAction::RetryBreakLock
        } else {
            TimerAction::None
        };
    }
    if elapsed == 0 {
        return TimerAction::None;
    }
    // Preserve fractional elapsed time. Resetting to `now` discards the work
    // between ticks, accumulating drift during long unattended runs.
    runtime.last_tick += Duration::from_secs(elapsed);
    runtime.remaining_seconds = runtime.remaining_seconds.saturating_sub(elapsed);
    if runtime.remaining_seconds == 0 {
        match runtime.phase {
            Phase::Focus => TimerAction::EnterBreak,
            Phase::Break => TimerAction::ExitBreak,
            Phase::Idle => TimerAction::None,
        }
    } else {
        TimerAction::Emit
    }
}

fn tick_runtime(app: &AppHandle) {
    // Date rollover is independent of the timer phase. This must run even when
    // the timer is idle or paused so a hidden Windows window cannot retain the
    // previous day's tasks indefinitely.
    let day_changed = refresh_daily_state(app);

    let action = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();

        advance_runtime(&mut runtime, Instant::now())
    };

    match action {
        TimerAction::None if day_changed => emit_snapshot(app),
        TimerAction::None => {}
        TimerAction::Emit => emit_snapshot(app),
        TimerAction::EnterBreak => transition_to_break(app),
        TimerAction::ExitBreak => exit_break(app, false),
        TimerAction::RetryBreakLock => {
            try_setup_break_lock(app);
            emit_snapshot(app);
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_refresh_main_window(app: &AppHandle, activate: bool) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || unsafe {
        use objc::runtime::Object;
        #[allow(unused_imports)]
        use objc::{class, msg_send, sel, sel_impl};

        let ns_app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        if activate {
            let _: i8 = msg_send![ns_app, setActivationPolicy: 0_i64];
        }

        if let Some(window) = app2.get_webview_window("main") {
            let _ = window.eval(
                "document.documentElement.style.transform='translateZ(0)';\
                 requestAnimationFrame(()=>document.documentElement.style.transform='');",
            );
            if let Ok(ns_window) = window.ns_window() {
                let ns_window = ns_window as *mut Object;
                let content: *mut Object = msg_send![ns_window, contentView];
                if !content.is_null() {
                    let _: () = msg_send![content, setNeedsDisplay: 1_i8];
                    let _: () = msg_send![content, displayIfNeeded];
                }
                if activate {
                    let _: () = msg_send![ns_window, orderFrontRegardless];
                    let _: () =
                        msg_send![ns_window, makeKeyAndOrderFront: std::ptr::null::<Object>()];
                }
            }
        }

        if activate {
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: 1_i8];
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn macos_refresh_main_window(_app: &AppHandle, _activate: bool) {}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        macos_refresh_main_window(app, true);
        let _ = window.set_focus();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_media_command(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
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

#[cfg(target_os = "macos")]
fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    let script = if muted {
        "set volume output muted true"
    } else {
        "set volume output muted false"
    };
    run_media_command("osascript", &["-e", script]).map(|_| ())
}

#[cfg(target_os = "macos")]
fn platform_get_system_mute() -> Result<bool, String> {
    let output = run_media_command("osascript", &["-e", "output muted of (get volume settings)"])?;
    match String::from_utf8_lossy(&output).trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("macOS did not report the output mute state".to_string()),
    }
}

#[cfg(target_os = "windows")]
fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    with_windows_audio_endpoint(|endpoint| unsafe { endpoint.SetMute(muted, std::ptr::null()) })
}

#[cfg(target_os = "windows")]
fn platform_get_system_mute() -> Result<bool, String> {
    with_windows_audio_endpoint(|endpoint| unsafe { endpoint.GetMute().map(|muted| muted.as_bool()) })
}

#[cfg(target_os = "windows")]
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;

#[cfg(target_os = "windows")]
struct WindowsComApartment {
    should_uninitialize: bool,
}

#[cfg(target_os = "windows")]
impl WindowsComApartment {
    fn initialize() -> Result<Self, String> {
        use windows::Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
        };

        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result.is_ok() {
            Ok(Self {
                should_uninitialize: true,
            })
        } else if result == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninitialize: false,
            })
        } else {
            Err(format!(
                "failed to initialize Windows audio COM: {}",
                windows::core::Error::from_hresult(result)
            ))
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsComApartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(target_os = "windows")]
fn with_windows_audio_endpoint<T>(
    operation: impl FnOnce(&IAudioEndpointVolume) -> windows::core::Result<T>,
) -> Result<T, String> {
    use windows::Win32::{
        Media::Audio::{
            eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        },
        System::Com::{CoCreateInstance, CLSCTX_ALL},
    };

    let _apartment = WindowsComApartment::initialize()?;
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|error| {
                format!("failed to create Windows audio device enumerator: {error}")
            })?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .map_err(|error| format!("failed to open the default Windows audio output: {error}"))?;
        let endpoint: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|error| format!("failed to open Windows audio volume control: {error}"))?;
        operation(&endpoint)
            .map_err(|error| format!("failed to access Windows audio mute state: {error}"))
    }
}

#[cfg(target_os = "linux")]
fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    let value = if muted { "1" } else { "0" };
    let amixer_action = if muted { "mute" } else { "unmute" };
    run_media_command("pactl", &["set-sink-mute", "@DEFAULT_SINK@", value])
        .or_else(|_| run_media_command("amixer", &["-q", "set", "Master", amixer_action]))
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn platform_get_system_mute() -> Result<bool, String> {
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

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn platform_get_system_mute() -> Result<bool, String> {
    Err("system mute is not supported on this platform".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn platform_set_system_mute(_muted: bool) -> Result<(), String> {
    Err("system mute is not supported on this platform".to_string())
}

#[tauri::command]
fn get_snapshot(app: AppHandle) -> Snapshot {
    build_snapshot(&app)
}

#[tauri::command]
fn start_pomodoro(app: AppHandle, config: Option<StartConfig>) -> Result<Snapshot, String> {
    let state = app.state::<AppState>();
    let settings = {
        let persistent = state.persistent.lock().unwrap();
        persistent.settings.clone()
    };
    let cfg = config.unwrap_or(StartConfig {
        focus_minutes: settings.focus_minutes,
        break_minutes: settings.break_minutes,
    });
    begin_focus(&app, cfg.focus_minutes, cfg.break_minutes)
}

#[tauri::command]
fn pause_pomodoro(app: AppHandle) -> Snapshot {
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase == Phase::Focus {
            runtime.paused = true;
        }
    }
    emit_snapshot(&app);
    build_snapshot(&app)
}

#[tauri::command]
fn resume_pomodoro(app: AppHandle) -> Snapshot {
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase == Phase::Focus {
            runtime.paused = false;
            runtime.last_tick = Instant::now();
        }
    }
    emit_snapshot(&app);
    build_snapshot(&app)
}

#[tauri::command]
fn cancel_pomodoro(app: AppHandle) -> Snapshot {
    cancel_round(&app);
    build_snapshot(&app)
}

fn write_today_tasks(file: &Path, persistent: &mut PersistentState, slots: Vec<String>) -> tauri::Result<()> {
    let previous_tasks = std::mem::replace(&mut persistent.today_tasks, slots);
    let mut previous_statuses = [None, None, None];
    for (index, text) in persistent.today_tasks.iter().enumerate() {
        let status = &mut persistent.task_statuses[index];
        if text.is_empty() && status != "none" {
            previous_statuses[index] = Some(std::mem::replace(status, "none".to_string()));
        }
    }

    let result = write_persistent_state(file, persistent);
    if result.is_err() {
        persistent.today_tasks = previous_tasks;
        for (status, previous) in persistent.task_statuses.iter_mut().zip(previous_statuses) {
            if let Some(previous) = previous {
                *status = previous;
            }
        }
    }
    result
}

#[tauri::command]
fn set_today_tasks(app: AppHandle, tasks: Vec<String>) -> Result<Vec<String>, String> {
    if tasks.len() > 3 {
        return Err("今日重要事项最多 3 件".to_string());
    }
    let mut slots: Vec<String> = tasks.into_iter().map(|t| t.trim().to_string()).collect();
    slots.resize(3, String::new());

    let state = app.state::<AppState>();
    let saved = {
        let mut persistent = state.persistent.lock().unwrap();
        ensure_today_fresh(&mut persistent);
        let file = writable_state_file(&app).map_err(|error| error.to_string())?;
        write_today_tasks(file, &mut persistent, slots).map_err(|error| error.to_string())?;
        persistent.today_tasks.clone()
    };
    emit_snapshot(&app);
    Ok(saved)
}

fn write_task_status(
    file: &Path,
    persistent: &mut PersistentState,
    index: usize,
    status: String,
) -> tauri::Result<()> {
    let previous = std::mem::replace(&mut persistent.task_statuses[index], status);
    let result = write_persistent_state(file, persistent);
    if result.is_err() {
        persistent.task_statuses[index] = previous;
    }
    result
}

#[tauri::command]
fn set_task_status(app: AppHandle, index: usize, status: String) -> Result<Snapshot, String> {
    if index < 3 && matches!(status.as_str(), "none" | "doing" | "done") {
        let state = app.state::<AppState>();
        let mut persistent = state.persistent.lock().unwrap();
        ensure_today_fresh(&mut persistent);
        if !persistent.today_tasks[index].is_empty() {
            let file = writable_state_file(&app).map_err(|error| error.to_string())?;
            write_task_status(file, &mut persistent, index, status)
                .map_err(|error| error.to_string())?;
        }
    }
    emit_snapshot(&app);
    Ok(build_snapshot(&app))
}

#[tauri::command]
fn get_settings(app: AppHandle) -> Settings {
    let state = app.state::<AppState>();
    let persistent = state.persistent.lock().unwrap();
    persistent.settings.clone()
}

fn write_settings(
    file: &Path,
    persistent: &mut PersistentState,
    settings: Settings,
    launch_error: &mut Option<String>,
    sync_launch_on_login: bool,
    mut apply_launch: impl FnMut(bool) -> tauri::Result<()>,
) -> Result<(), String> {
    let launch_changed = persistent.settings.launch_on_login != settings.launch_on_login;
    if launch_changed || sync_launch_on_login {
        if let Err(error) = apply_launch(settings.launch_on_login) {
            *launch_error = Some(error.to_string());
            return Err(format!("Launch at login: {error}"));
        }
        *launch_error = None;
    }

    let previous = std::mem::replace(&mut persistent.settings, settings);
    if let Err(error) = write_persistent_state(file, persistent) {
        persistent.settings = previous;
        if launch_changed {
            if let Err(rollback_error) = apply_launch(persistent.settings.launch_on_login) {
                *launch_error = Some(rollback_error.to_string());
                return Err(format!("{error}. Failed to restore launch at login: {rollback_error}"));
            }
        }
        return Err(error.to_string());
    }
    Ok(())
}

#[tauri::command]
fn save_settings(app: AppHandle, mut settings: Settings, sync_launch_on_login: Option<bool>) -> Result<Settings, String> {
    let file = writable_state_file(&app).map_err(|error| error.to_string())?;
    let result = {
        let state = app.state::<AppState>();
        let mut persistent = state.persistent.lock().unwrap();
        settings.focus_minutes = settings.focus_minutes.clamp(1, 180);
        settings.break_minutes = settings.break_minutes.clamp(1, 60);
        if settings.language.is_empty() {
            settings.language.clone_from(&persistent.settings.language);
        }
        if sync_launch_on_login == Some(false) {
            settings.launch_on_login = persistent.settings.launch_on_login;
        }
        let mut launch_error = state.launch_at_login_error.lock().unwrap();
        write_settings(file, &mut persistent, settings, &mut launch_error, sync_launch_on_login.unwrap_or(false), |enable| {
            apply_launch_at_login(&app, enable)
        }).map(|()| persistent.settings.clone())
    };
    emit_snapshot(&app);
    result
}

#[tauri::command]
fn set_language(app: AppHandle, language: String) -> Result<(), String> {
    if !matches!(language.as_str(), "zh" | "en") {
        return Err("Unsupported language".to_string());
    }
    {
        let state = app.state::<AppState>();
        let mut persistent = state.persistent.lock().unwrap();
        let previous = std::mem::replace(&mut persistent.settings.language, language);
        if let Err(error) = persist_state(&app, &persistent) {
            persistent.settings.language = previous;
            return Err(error.to_string());
        }
    }
    emit_snapshot(&app);
    Ok(())
}

#[tauri::command]
fn exit_break_lock(app: AppHandle) -> Snapshot {
    exit_break(&app, true);
    build_snapshot(&app)
}

async fn run_system_mute_task<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<(impl Send, T), String> {
    let operation = SYSTEM_MUTE_OPERATION.lock().await;
    let (operation, result) = tauri::async_runtime::spawn_blocking(move || {
        let result = task();
        (operation, result)
    })
    .await
    .map_err(|error| format!("system mute task failed: {error}"))?;
    Ok((operation, result?))
}

#[tauri::command]
async fn get_system_mute() -> Result<bool, String> {
    let (_operation, muted) = run_system_mute_task(platform_get_system_mute).await?;
    Ok(muted)
}

#[tauri::command]
async fn set_system_mute(app: AppHandle, muted: bool) -> Result<(), String> {
    let (_operation, ()) = run_system_mute_task(move || platform_set_system_mute(muted)).await?;
    app.emit("system-mute://changed", muted)
        .map_err(|error| format!("failed to synchronize system mute state: {error}"))
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(AppState::default())
        .setup(|app| {
            let app_handle = app.handle().clone();
            let file = app.path().app_config_dir().map(|directory| directory.join("Focus Lock").join(STATE_FILE_NAME));
            let (persistent, storage) = load_persistent_state(file);
            let launch_error = if storage.warning.is_none() {
                apply_launch_at_login(&app_handle, persistent.settings.launch_on_login)
                    .err().map(|error| error.to_string())
            } else {
                None
            };
            app.manage(storage);
            let quote = current_quote(&persistent);

            {
                let state = app_handle.state::<AppState>();
                *state.persistent.lock().unwrap() = persistent;
                *state.launch_at_login_error.lock().unwrap() = launch_error;
                let mut runtime = state.runtime.lock().unwrap();
                runtime.current_quote = quote;
            }

            let app_clone = app_handle.clone();
            thread::spawn(move || loop {
                thread::sleep(Duration::from_secs(1));
                tick_runtime(&app_clone);
            });

            let initial_menu = build_tray_menu(&app_handle, Phase::Idle, false, 0, true, &[], "")?;

            // Linux panels (GNOME etc.) are dark; use a white icon so it's visible.
            #[cfg(target_os = "linux")]
            let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray-linux.png"))?;
            #[cfg(not(target_os = "linux"))]
            let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;

            let tray_builder = {
                let tray_app = app_handle.clone();
                TrayIconBuilder::with_id("main-tray")
                    .icon(tray_icon)
                    .menu(&initial_menu)
                    .tooltip("Focus Lock")
                    .on_menu_event(move |_app, event| {
                        match event.id.as_ref() {
                            "start" => {
                                let state = tray_app.state::<AppState>();
                                let (focus_min, break_min) = {
                                    let p = state.persistent.lock().unwrap();
                                    (p.settings.focus_minutes, p.settings.break_minutes)
                                };
                                let _ = begin_focus(&tray_app, focus_min, break_min);
                            }
                            "pause" => {
                                let state = tray_app.state::<AppState>();
                                let mut runtime = state.runtime.lock().unwrap();
                                if runtime.phase == Phase::Focus {
                                    runtime.paused = true;
                                    drop(runtime);
                                    emit_snapshot(&tray_app);
                                }
                            }
                            "resume" => {
                                let state = tray_app.state::<AppState>();
                                let mut runtime = state.runtime.lock().unwrap();
                                if runtime.phase == Phase::Focus {
                                    runtime.paused = false;
                                    runtime.last_tick = Instant::now();
                                    drop(runtime);
                                    emit_snapshot(&tray_app);
                                }
                            }
                            "cancel" => cancel_round(&tray_app),
                            "end_break" => exit_break(&tray_app, true),
                            id if id.starts_with("task_") => {
                                if let Ok(index) = id["task_".len()..].parse::<usize>() {
                                    let state = tray_app.state::<AppState>();
                                    let mut persistent = state.persistent.lock().unwrap();
                                    ensure_today_fresh(&mut persistent);
                                    if index < 3 && !persistent.today_tasks[index].is_empty() {
                                        let next = match persistent.task_statuses[index].as_str() {
                                            "none" => "doing",
                                            "doing" => "done",
                                            _ => "none",
                                        };
                                        if let Err(error) = writable_state_file(&tray_app).map_err(tauri::Error::from)
                                            .and_then(|file| write_task_status(file, &mut persistent, index, next.to_string()))
                                        {
                                            eprintln!("failed to save task status: {error}");
                                        }
                                    }
                                    drop(persistent);
                                    emit_snapshot(&tray_app);
                                }
                            }
                            "show" => show_main_window(&tray_app),
                            "about" => {
                                show_main_window(&tray_app);
                                let _ = tray_app.emit("open://about", ());
                            }
                            "quit" => tray_app.exit(0),
                            _ => {}
                        }
                    })
            };

            let tray_builder = {
                let tray_app2 = app_handle.clone();
                tray_builder.on_tray_icon_event(move |_tray, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        show_main_window(&tray_app2);
                    }
                })
            };

            #[cfg(target_os = "macos")]
            let tray_builder = tray_builder.icon_as_template(true);

            tray_builder.build(app)?;

            tauri::async_runtime::spawn(refresh_online_quote(app_handle.clone()));
            Ok(())
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            let label = window.label();
            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    if label == "main" {
                        api.prevent_close();
                        let _ = window.hide();
                    } else if label.starts_with(LOCK_PREFIX) {
                        let state = app.state::<AppState>();
                        let runtime = state.runtime.lock().unwrap();
                        if should_prevent_lock_close(&runtime, label) {
                            api.prevent_close();
                        }
                    }
                }
                WindowEvent::Destroyed if label.starts_with(LOCK_PREFIX) => {
                    let state = app.state::<AppState>();
                    let mut runtime = state.runtime.lock().unwrap();
                    runtime.closing_lock_windows.remove(label);
                }
                #[cfg(not(target_os = "macos"))]
                WindowEvent::Focused(false) if label.starts_with(LOCK_PREFIX) => {
                    let should_refocus = {
                        let state = app.state::<AppState>();
                        let runtime = state.runtime.lock().unwrap();
                        should_reassert_lock_focus(&runtime, label)
                    };
                    if !should_refocus {
                        return;
                    }
                    let result = (|| -> tauri::Result<()> {
                        window.show()?;
                        window.set_always_on_top(true)?;
                        // On Linux, Alt+Tab can drop the window out of fullscreen;
                        // re-assert it so the panel-cover is restored immediately.
                        #[cfg(target_os = "linux")]
                        window.set_fullscreen(true)?;
                        window.set_focus()?;
                        Ok(())
                    })();
                    if let Err(error) = result {
                        eprintln!("failed to restore lock window {label}: {error}");
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            lock_window_ready,
            start_pomodoro,
            pause_pomodoro,
            resume_pomodoro,
            cancel_pomodoro,
            set_today_tasks,
            set_task_status,
            get_settings,
            save_settings,
            set_language,
            exit_break_lock,
            get_system_mute,
            set_system_mute,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build tauri application")
        .run(|app, event| match event {
            RunEvent::Ready => {
                emit_snapshot(app);
                macos_refresh_main_window(app, false);
            }
            RunEvent::Exit => close_lock_windows(app),
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn local_quotes_are_available() {
        assert!(local_quotes().len() >= 3);
        assert!(!local_quote_for_seed(1).text.is_empty());
    }

    #[test]
    fn corrupt_state_is_reported_and_preserved_before_using_defaults() {
        let dir = std::env::temp_dir().join(format!("focus-lock-corrupt-state-{}", std::process::id()));
        let _cleanup = SetupCleanupGuard::new(|| { let _ = fs::remove_dir_all(&dir); });
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(STATE_FILE_NAME);
        let (_, missing) = load_persistent_state(Ok(path.clone()));
        assert!(missing.warning.is_none());

        let original = b"{ broken json";
        fs::write(&path, original).unwrap();
        let (state, storage) = load_persistent_state(Ok(path.clone()));
        let backup = storage.warning.unwrap().backup_path.unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);
        assert!(!path.exists());
        assert_eq!(state.settings.focus_minutes, 25);
        write_persistent_state(&storage.file.unwrap(), &state).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), original);

        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let (_, unreadable) = load_persistent_state(Ok(path.clone()));
        assert!(unreadable.warning.unwrap().backup_path.is_none());
        assert!(unreadable.file.is_err());
        assert!(path.is_dir());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn launch_at_login_failures_preserve_settings_and_can_be_retried() {
        let dir = std::env::temp_dir().join(format!("focus-lock-launch-error-{}", std::process::id()));
        let _cleanup = SetupCleanupGuard::new(|| { let _ = fs::remove_dir_all(&dir); });
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(STATE_FILE_NAME);
        let launch = dir.join("launch-entry");
        let mut persistent = PersistentState::default();
        write_persistent_state(&file, &persistent).unwrap();
        let original = fs::read(&file).unwrap();
        let mut launch_error = None;
        let settings = Settings { launch_on_login: true, focus_minutes: 42, ..Settings::default() };
        let apply = |enable: bool| update_launch_file(&launch, enable.then_some("registered"));

        update_launch_file(&launch, None).unwrap();
        fs::create_dir(&launch).unwrap();
        assert!(update_launch_file(&launch, None).is_err());
        assert!(write_settings(&file, &mut persistent, settings.clone(), &mut launch_error, true, apply).is_err());
        assert!(launch_error.as_ref().unwrap().contains("launch-entry"));
        assert!(!persistent.settings.launch_on_login);
        assert_eq!(fs::read(&file).unwrap(), original);

        fs::remove_dir(&launch).unwrap();
        let blocker = file.with_added_extension(format!("{}.tmp", std::process::id()));
        fs::create_dir(&blocker).unwrap();
        assert!(write_settings(&file, &mut persistent, settings.clone(), &mut launch_error, true, apply).is_err());
        assert!(!persistent.settings.launch_on_login);
        assert!(!launch.exists());
        assert_eq!(fs::read(&file).unwrap(), original);

        fs::remove_dir(&blocker).unwrap();
        write_settings(&file, &mut persistent, settings, &mut launch_error, true, apply).unwrap();
        let (saved, storage) = load_persistent_state(Ok(file));
        assert!(saved.settings.launch_on_login);
        assert_eq!(saved.settings.focus_minutes, 42);
        assert!(storage.warning.is_none());
        assert_eq!(fs::read_to_string(launch).unwrap(), "registered");
        assert!(launch_error.is_none());
    }

    #[test]
    fn atomic_persist_preserves_saved_state_when_temp_write_fails() {
        let dir = std::env::temp_dir().join(format!(
            "focus-lock-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _cleanup = SetupCleanupGuard::new(|| { let _ = fs::remove_dir_all(&dir); });
        let path = dir.join(STATE_FILE_NAME);
        let blocker = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let mut state = PersistentState::default();
        state.today_tasks[0] = "Saved task".to_string();
        state.task_statuses[0] = "done".to_string();
        write_persistent_state(&path, &state).unwrap();
        let original = fs::read(&path).unwrap();

        fs::create_dir(&blocker).unwrap();
        state.settings.focus_minutes = 42;
        assert!(write_persistent_state(&path, &state).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let edits = vec![String::new(), "New task".to_string(), String::new()];
        assert!(write_today_tasks(&path, &mut state, edits.clone()).is_err());
        assert_eq!(state.today_tasks, ["Saved task", "", ""]);
        assert_eq!(state.task_statuses, ["done", "none", "none"]);
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(write_task_status(&path, &mut state, 0, "none".to_string()).is_err());
        assert_eq!(state.task_statuses[0], "done");
        assert_eq!(fs::read(&path).unwrap(), original);

        fs::remove_dir(&blocker).unwrap();
        write_today_tasks(&path, &mut state, edits).unwrap();
        let saved: PersistentState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.settings.focus_minutes, 42);
        assert_eq!(saved.today_tasks, ["", "New task", ""]);
        assert_eq!(saved.task_statuses, ["none", "none", "none"]);
        assert!(!blocker.exists());
    }

    #[test]
    fn blank_cached_quote_uses_local_copy() {
        let persistent = PersistentState {
            quote_cache: Some(Quote {
                text: " \n ".to_string(),
                author: None,
                source: "online".to_string(),
                fetched_at: Some(Local::now().to_rfc3339()),
            }),
            ..PersistentState::default()
        };
        let quote = current_quote(&persistent);
        assert_eq!(quote.source, "local");
        assert!(!quote.text.trim().is_empty());
    }

    #[test]
    fn stale_tasks_reset_when_date_changes() {
        let mut state = PersistentState {
            today_date: "2001-01-01".to_string(),
            today_tasks: vec!["A".to_string()],
            task_statuses: vec!["doing".to_string()],
            completed_cycles: 3,
            ..PersistentState::default()
        };
        assert!(ensure_date_fresh(&mut state, "2001-01-02"));
        assert_eq!(state.today_date, "2001-01-02");
        assert!(state.today_tasks.iter().all(|t| t.is_empty()));
        assert!(state.task_statuses.iter().all(|status| status == "none"));
        assert_eq!(state.completed_cycles, 0);
    }

    #[test]
    fn same_date_keeps_daily_state() {
        let mut state = PersistentState {
            today_date: "2001-01-02".to_string(),
            today_tasks: vec!["A".to_string(), String::new(), String::new()],
            task_statuses: vec![
                "doing".to_string(),
                "none".to_string(),
                "none".to_string(),
            ],
            completed_cycles: 3,
            ..PersistentState::default()
        };

        assert!(!ensure_date_fresh(&mut state, "2001-01-02"));
        assert_eq!(state.today_tasks[0], "A");
        assert_eq!(state.task_statuses[0], "doing");
        assert_eq!(state.completed_cycles, 3);
    }

    #[test]
    fn first_completed_cycle_after_midnight_counts_for_new_day() {
        let mut state = PersistentState {
            today_date: "2001-01-01".to_string(),
            today_tasks: vec!["Yesterday".to_string(); 3],
            task_statuses: vec!["done".to_string(); 3],
            completed_cycles: 7,
            ..PersistentState::default()
        };

        record_completed_cycle_for_date(&mut state, "2001-01-02");

        assert_eq!(state.today_date, "2001-01-02");
        assert_eq!(state.completed_cycles, 1);
        assert!(state.today_tasks.iter().all(|task| task.is_empty()));
        assert!(state.task_statuses.iter().all(|status| status == "none"));
    }

    #[test]
    fn long_running_timer_preserves_fractional_ticks() {
        let mut runtime = RuntimeState::default();
        start_focus_runtime(&mut runtime, 180);
        let started = runtime.last_tick;

        // Each poll includes 100ms of scheduling/render overhead. Over almost
        // two hours, throwing that fraction away would lose 650 seconds.
        for tick in 1..=6500 {
            let now = started + Duration::from_millis(tick * 1100);
            assert_eq!(advance_runtime(&mut runtime, now), TimerAction::Emit);
            assert_eq!(runtime.remaining_seconds, 10800 - tick * 1100 / 1000);
        }
        assert_eq!(runtime.remaining_seconds, 3650);
        assert_eq!(advance_runtime(&mut runtime, started + Duration::from_secs(10800)), TimerAction::EnterBreak);
    }

    #[test]
    fn missing_displays_wait_without_exhausting_retries_and_recover() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 300,
            total_seconds: 300,
            lock_setup_pending: true,
            next_lock_generation: 7,
            // Missing displays must not turn two earlier real errors into a
            // third failure, or reset their failure history.
            lock_setup_failures: 2,
            ..RuntimeState::default()
        };
        for _ in 0..720 {
            let checked_at = runtime.last_tick + Duration::from_secs(5);
            defer_lock_setup_for_missing_displays(&mut runtime, 7, checked_at);
            assert_eq!(runtime.phase, Phase::Break);
            assert_eq!(runtime.remaining_seconds, 300);
            assert_eq!(runtime.lock_setup_failures, 2);
            assert!(runtime.lock_setup_pending);
            assert_eq!(advance_runtime(&mut runtime, checked_at + Duration::from_secs(4)), TimerAction::None);
            assert_eq!(advance_runtime(&mut runtime, checked_at + Duration::from_secs(5)), TimerAction::RetryBreakLock);
        }
        assert_eq!(finish_lock_setup(&mut runtime, 7, Ok(())), Some(false));
        assert!(runtime.lock_setup_error.is_none());
        assert!(!runtime.lock_setup_pending);
        let ready_at = runtime.last_tick;
        assert_eq!(advance_runtime(&mut runtime, ready_at + Duration::from_secs(300)), TimerAction::ExitBreak);
        assert!(finish_break_runtime(&mut runtime, &Settings { auto_restart: true, ..Settings::default() }, false));
        assert_eq!(runtime.phase, Phase::Focus);
    }

    #[test]
    fn stale_missing_display_result_cannot_delay_a_new_round() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            next_lock_generation: 8,
            lock_setup_pending: true,
            ..RuntimeState::default()
        };
        let original_tick = runtime.last_tick;
        defer_lock_setup_for_missing_displays(&mut runtime, 7, original_tick + Duration::from_secs(5));
        assert_eq!(runtime.last_tick, original_tick);
        assert!(runtime.lock_setup_error.is_none());

        start_focus_runtime(&mut runtime, 25);
        let focus_started = runtime.last_tick;
        let generation = runtime.next_lock_generation;
        defer_lock_setup_for_missing_displays(&mut runtime, generation, focus_started + Duration::from_secs(5));
        assert_eq!(runtime.last_tick, focus_started);
        assert_eq!(runtime.phase, Phase::Focus);
        assert!(!runtime.lock_setup_pending);
        assert!(runtime.lock_setup_error.is_none());
    }

    #[test]
    fn persistent_lock_failure_stops_and_next_round_recovers() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 180,
            total_seconds: 180,
            lock_setup_pending: true,
            next_lock_generation: 7,
            ..RuntimeState::default()
        };
        for attempt in 1..=3 {
            assert_eq!(finish_lock_setup(&mut runtime, 7, Err("page timeout".into())), Some(attempt == 3));
            if attempt < 3 {
                assert_eq!(runtime.remaining_seconds, 180);
                assert_eq!(advance_runtime(&mut runtime.clone(), runtime.last_tick + Duration::from_secs(5)), TimerAction::RetryBreakLock);
            }
        }
        assert_eq!(runtime.phase, Phase::Idle);
        assert!(!runtime.lock_setup_pending);
        assert_eq!(runtime.lock_setup_error.as_deref(), Some("page timeout"));
        assert_eq!(advance_runtime(&mut runtime.clone(), runtime.last_tick + Duration::from_secs(60)), TimerAction::None);
        start_focus_runtime(&mut runtime, 25);
        assert_eq!(runtime.lock_setup_failures, 0);
        assert!(runtime.lock_setup_error.is_none());
        let now = runtime.last_tick + Duration::from_secs(1);
        assert_eq!(advance_runtime(&mut runtime, now), TimerAction::Emit);
        assert_eq!(runtime.remaining_seconds, 1499);
    }

    #[test]
    fn stale_lock_result_cannot_complete_a_later_break() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            lock_setup_pending: true,
            next_lock_generation: 8,
            remaining_seconds: 180,
            ..RuntimeState::default()
        };
        assert_eq!(finish_lock_setup(&mut runtime, 7, Ok(())), None);
        assert_eq!(finish_lock_setup(&mut runtime, 7, Err("old failure".into())), None);
        assert!(runtime.lock_setup_pending);
        assert_eq!(runtime.lock_setup_failures, 0);
        assert_eq!(runtime.remaining_seconds, 180);
        assert_eq!(finish_lock_setup(&mut runtime, 8, Ok(())), Some(false));
        let now = runtime.last_tick + Duration::from_secs(1);
        assert_eq!(advance_runtime(&mut runtime, now), TimerAction::Emit);
        assert_eq!(runtime.remaining_seconds, 179);
    }

    #[test]
    fn failed_lock_setup_retries_without_consuming_break_or_stopping_rotation() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 300,
            total_seconds: 300,
            lock_setup_pending: true,
            ..RuntimeState::default()
        };
        for _ in 0..3 {
            complete_lock_setup_attempt(&mut runtime, false);
            let last_tick = runtime.last_tick;
            assert_eq!(advance_runtime(&mut runtime, last_tick + Duration::from_secs(4)), TimerAction::None);
            assert_eq!(advance_runtime(&mut runtime, last_tick + Duration::from_secs(5)), TimerAction::RetryBreakLock);
            assert_eq!(runtime.phase, Phase::Break);
            assert_eq!(runtime.remaining_seconds, 300);
        }

        complete_lock_setup_attempt(&mut runtime, true);
        assert!(!runtime.lock_setup_pending);
        let ready_at = runtime.last_tick;
        assert_eq!(advance_runtime(&mut runtime, ready_at + Duration::from_secs(1)), TimerAction::Emit);
        assert_eq!(runtime.remaining_seconds, 299);
        assert_eq!(advance_runtime(&mut runtime, ready_at + Duration::from_secs(300)), TimerAction::ExitBreak);
        let settings = Settings { auto_restart: true, ..Settings::default() };
        assert!(finish_break_runtime(&mut runtime, &settings, false));
        assert_eq!(runtime.phase, Phase::Focus);
        let focus_started = runtime.last_tick;
        assert_eq!(advance_runtime(&mut runtime, focus_started + Duration::from_secs(25 * 60)), TimerAction::EnterBreak);
    }

    #[test]
    fn forced_break_rejects_manual_exit_and_cancel_even_during_setup() {
        let settings = Settings { auto_restart: true, ..Settings::default() };
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 300,
            lock_setup_pending: true,
            next_lock_generation: 7,
            ..RuntimeState::default()
        };
        for pending in [true, false] {
            runtime.lock_setup_pending = pending;
            assert!(!finish_break_runtime(&mut runtime, &settings, true));
            assert!(!cancel_round_runtime(&mut runtime, &settings));
            assert_eq!(runtime.phase, Phase::Break);
            assert_eq!(runtime.remaining_seconds, 300);
            assert_eq!(runtime.next_lock_generation, 7);
        }

        let end = runtime.last_tick + Duration::from_secs(300);
        assert_eq!(advance_runtime(&mut runtime, end), TimerAction::ExitBreak);
        assert!(finish_break_runtime(&mut runtime, &settings, false));
        assert_eq!(runtime.phase, Phase::Focus);
        assert!(cancel_round_runtime(&mut runtime, &settings));
        assert_eq!(runtime.phase, Phase::Idle);
    }

    #[test]
    fn ending_pending_break_cancels_retries() {
        for auto_restart in [false, true] {
            let mut runtime = RuntimeState {
                phase: Phase::Break,
                lock_setup_pending: true,
                ..RuntimeState::default()
            };
            let settings = Settings { auto_restart, force_break: false, ..Settings::default() };
            assert!(finish_break_runtime(&mut runtime, &settings, true));
            // A late setup result cannot reactivate a cancelled retry.
            complete_lock_setup_attempt(&mut runtime, false);
            assert!(!runtime.lock_setup_pending);
            let now = runtime.last_tick + Duration::from_secs(5);
            assert_ne!(advance_runtime(&mut runtime, now), TimerAction::RetryBreakLock);
        }
    }

    #[test]
    fn auto_restart_survives_midnight_during_focus_or_break() {
        for midnight_phase in [Phase::Focus, Phase::Break] {
            let mut persistent = PersistentState {
                today_date: "2001-01-01".to_string(),
                today_tasks: vec!["Yesterday".to_string(); 3],
                completed_cycles: 7,
                settings: Settings {
                    auto_restart: true,
                    focus_minutes: 42,
                    break_minutes: 8,
                    ..Settings::default()
                },
                ..PersistentState::default()
            };
            let mut runtime = RuntimeState {
                phase: midnight_phase,
                remaining_seconds: 30,
                total_seconds: if midnight_phase == Phase::Focus { 42 * 60 } else { 8 * 60 },
                ..RuntimeState::default()
            };
            let last_tick = runtime.last_tick;

            assert!(ensure_date_fresh(&mut persistent, "2001-01-02"));
            assert!(persistent.settings.auto_restart);
            assert_eq!(persistent.settings.break_minutes, 8);
            assert_eq!(runtime.phase, midnight_phase);
            assert_eq!(runtime.remaining_seconds, 30);
            assert_eq!(runtime.last_tick, last_tick);
            assert_eq!(persistent.completed_cycles, 0);

            // A focus spanning midnight is counted on the new day; a break
            // spanning midnight must not count yesterday's focus a second time.
            if midnight_phase == Phase::Focus {
                let now = runtime.last_tick + Duration::from_secs(30);
                assert_eq!(advance_runtime(&mut runtime, now), TimerAction::EnterBreak);
                record_completed_cycle_for_date(&mut persistent, "2001-01-02");
                runtime.phase = Phase::Break;
                runtime.remaining_seconds = 8 * 60;
            }
            let expected_cycles = u32::from(midnight_phase == Phase::Focus);
            let break_end = runtime.last_tick + Duration::from_secs(runtime.remaining_seconds);
            assert_eq!(advance_runtime(&mut runtime, break_end), TimerAction::ExitBreak);
            assert!(finish_break_runtime(&mut runtime, &persistent.settings, false));
            assert_eq!(runtime.phase, Phase::Focus);
            assert_eq!(runtime.remaining_seconds, 42 * 60);
            assert!(!runtime.paused);
            assert_eq!(persistent.completed_cycles, expected_cycles);

            // The following full round must also restart, with the new day's
            // counter accumulating instead of being reset on every transition.
            record_completed_cycle_for_date(&mut persistent, "2001-01-02");
            runtime.phase = Phase::Break;
            runtime.remaining_seconds = 0;
            assert!(finish_break_runtime(&mut runtime, &persistent.settings, false));
            assert_eq!(runtime.phase, Phase::Focus);
            assert_eq!(runtime.remaining_seconds, 42 * 60);
            assert_eq!(persistent.completed_cycles, expected_cycles + 1);
        }
    }

    #[test]
    fn finishing_break_auto_starts_next_focus() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 0,
            total_seconds: 300,
            ..RuntimeState::default()
        };
        let settings = Settings {
            focus_minutes: 42,
            auto_restart: true,
            ..Settings::default()
        };

        assert!(finish_break_runtime(&mut runtime, &settings, false));
        assert_eq!(runtime.phase, Phase::Focus);
        assert_eq!(runtime.remaining_seconds, 42 * 60);
        assert_eq!(runtime.total_seconds, 42 * 60);
        assert!(!runtime.paused);
    }

    #[test]
    fn finishing_break_stops_when_auto_restart_is_disabled() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 0,
            total_seconds: 300,
            ..RuntimeState::default()
        };

        assert!(finish_break_runtime(&mut runtime, &Settings::default(), false));
        assert_eq!(runtime.phase, Phase::Idle);
        assert_eq!(runtime.remaining_seconds, 0);
        assert_eq!(runtime.total_seconds, 0);
        assert!(!runtime.paused);
    }

    #[test]
    fn stale_break_completion_does_not_overwrite_current_phase() {
        let mut runtime = RuntimeState {
            phase: Phase::Focus,
            remaining_seconds: 1200,
            total_seconds: 1500,
            ..RuntimeState::default()
        };
        let settings = Settings {
            auto_restart: true,
            ..Settings::default()
        };

        assert!(!finish_break_runtime(&mut runtime, &settings, false));
        assert_eq!(runtime.phase, Phase::Focus);
        assert_eq!(runtime.remaining_seconds, 1200);
        assert_eq!(runtime.total_seconds, 1500);
    }

    #[test]
    fn old_lock_close_stays_authorized_when_next_break_starts() {
        let old_label = lock_window_label(7, 0);
        let new_label = lock_window_label(8, 0);
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            ..RuntimeState::default()
        };
        runtime.closing_lock_windows.insert(old_label.clone());

        assert!(!should_prevent_lock_close(&runtime, &old_label));
        assert!(should_prevent_lock_close(&runtime, &new_label));
        assert_ne!(old_label, new_label);
    }

    #[test]
    fn missing_destroy_event_does_not_block_replacement_lock_window() {
        let label = "lock-screen-windows-0".to_string();
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            ..RuntimeState::default()
        };
        runtime.closing_lock_windows.insert(label.clone());

        reconcile_closing_lock_windows(&mut runtime, &HashSet::new());

        assert!(!runtime.closing_lock_windows.contains(&label));
        assert!(should_prevent_lock_close(&runtime, &label));
    }

    #[test]
    fn pending_destruction_stays_authorized_until_window_disappears() {
        let closing_label = "lock-screen-windows-0".to_string();
        let live_label = "lock-screen-windows-1".to_string();
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            ..RuntimeState::default()
        };
        runtime.closing_lock_windows.insert(closing_label.clone());
        runtime.closing_lock_windows.insert("lock-screen-windows-2".to_string());
        let live_labels = HashSet::from([closing_label.clone(), live_label.clone()]);

        reconcile_closing_lock_windows(&mut runtime, &live_labels);

        assert_eq!(runtime.closing_lock_windows, HashSet::from([closing_label.clone()]));
        assert!(!should_prevent_lock_close(&runtime, &closing_label));
        assert!(should_prevent_lock_close(&runtime, &live_label));

        reconcile_closing_lock_windows(&mut runtime, &HashSet::from([live_label]));
        assert!(runtime.closing_lock_windows.is_empty());
    }

    #[test]
    fn lock_error_log_preserves_original_failure_across_retries() {
        let dir = std::env::temp_dir().join(format!(
            "focus-lock-log-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let first = "first attempt: lock page readiness timed out\n";
        let retry = "retry: waiting for lock-screen-windows-0 to be destroyed\n";

        write_lock_error_log(&dir, first).unwrap();
        write_lock_error_log(&dir, retry).unwrap();
        let contents = fs::read_to_string(dir.join("lock-error.log")).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(contents, format!("{first}{retry}"));
    }

    #[test]
    fn windows_recovery_can_replace_window_whose_destruction_is_stalled() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            ..RuntimeState::default()
        };
        let old_label = windows_lock_window_label(runtime.lock_window_epoch, 0);
        runtime.focus_lock_window = Some(old_label.clone());
        let to_destroy = prepare_windows_lock_recovery(&mut runtime, [old_label.clone()]);
        let new_label = windows_lock_window_label(runtime.lock_window_epoch, 0);

        assert_eq!(to_destroy, HashSet::from([old_label.clone()]));
        assert_ne!(new_label, old_label);
        assert!(!should_prevent_lock_close(&runtime, &old_label));
        assert!(should_prevent_lock_close(&runtime, &new_label));
        assert!(runtime.focus_lock_window.is_none());

        // Another setup failure must not queue destruction of the old window
        // again, even while its asynchronous teardown is still outstanding.
        let to_destroy = prepare_windows_lock_recovery(
            &mut runtime, [old_label.clone(), new_label.clone()]
        );
        assert_eq!(to_destroy, HashSet::from([new_label.clone()]));
        let replacement = windows_lock_window_label(runtime.lock_window_epoch, 0);
        assert_ne!(replacement, old_label);
        assert_ne!(replacement, new_label);
    }

    #[test]
    fn healthy_windows_labels_remain_stable_between_breaks() {
        let mut runtime = RuntimeState::default();
        let label = windows_lock_window_label(runtime.lock_window_epoch, 0);
        runtime.next_lock_generation += 1;
        assert_eq!(label, windows_lock_window_label(runtime.lock_window_epoch, 0));
        assert_ne!(label, windows_lock_window_label(runtime.lock_window_epoch, 1));
    }

    #[test]
    fn lock_close_is_allowed_after_break_transitions_to_focus() {
        let runtime = RuntimeState {
            phase: Phase::Focus,
            ..RuntimeState::default()
        };

        assert!(!should_prevent_lock_close(
            &runtime,
            &lock_window_label(0, 0)
        ));
    }

    #[test]
    fn only_designated_lock_window_reasserts_focus() {
        let runtime = RuntimeState {
            phase: Phase::Break,
            focus_lock_window: Some("lock-screen-windows-0".to_string()),
            ..RuntimeState::default()
        };

        assert!(should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));
        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-1"
        ));
    }

    #[test]
    fn focus_is_not_reasserted_outside_break() {
        let runtime = RuntimeState {
            phase: Phase::Focus,
            focus_lock_window: Some("lock-screen-windows-0".to_string()),
            ..RuntimeState::default()
        };

        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));
    }

    #[test]
    fn setup_cleanup_guard_runs_cleanup_when_not_committed() {
        let cleanup_calls = Cell::new(0);
        {
            let _guard = SetupCleanupGuard::new(|| cleanup_calls.set(cleanup_calls.get() + 1));
        }
        assert_eq!(cleanup_calls.get(), 1);
    }

    #[test]
    fn setup_cleanup_guard_skips_cleanup_after_commit() {
        let cleanup_calls = Cell::new(0);
        {
            let guard = SetupCleanupGuard::new(|| cleanup_calls.set(cleanup_calls.get() + 1));
            guard.commit();
        }
        assert_eq!(cleanup_calls.get(), 0);
    }

    #[test]
    fn mute_backend_error_is_preserved() {
        let result = tauri::async_runtime::block_on(run_system_mute_task(|| {
            Err::<(), _>("audio endpoint unavailable".to_string())
        }));
        let error = result.err().unwrap();
        assert_eq!(error, "audio endpoint unavailable");
    }

    #[test]
    fn system_mute_task_runs_backend_on_blocking_thread() {
        let caller_thread = std::thread::current().id();
        let backend_thread = std::sync::Arc::new(Mutex::new(None));
        let observed_thread = backend_thread.clone();

        let (_operation, muted) = tauri::async_runtime::block_on(run_system_mute_task(move || {
            *observed_thread.lock().unwrap() = Some(std::thread::current().id());
            Ok(true)
        }))
        .unwrap();

        assert!(muted);
        assert_ne!(*backend_thread.lock().unwrap(), Some(caller_thread));
    }
}
