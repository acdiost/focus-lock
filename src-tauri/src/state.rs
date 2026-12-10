use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Mutex, OnceLock},
    time::Instant,
};

use chrono::Local;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tauri::Manager;

use crate::quote::local_quote_for_seed;

pub type AppHandle = tauri::AppHandle<tauri::Wry>;

pub const STATE_FILE_NAME: &str = "state.json";
pub const LOCK_PREFIX: &str = "lock-screen-";
pub const MAX_TASK_CHARS: usize = 60;
pub const LOCK_ERROR_LOG_MAX_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub focus_minutes: u64,
    pub break_minutes: u64,
    pub enable_online_quote: bool,
    pub auto_restart: bool,
    #[serde(default)]
    pub launch_on_login: bool,
    #[serde(default = "default_true")]
    pub force_break: bool,
    #[serde(default)]
    pub language: String,
}

fn default_true() -> bool {
    true
}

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
pub struct Quote {
    pub text: String,
    pub author: Option<String>,
    pub source: String,
    pub fetched_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentState {
    pub settings: Settings,
    pub today_date: String,
    pub today_tasks: Vec<String>,
    #[serde(default)]
    pub task_statuses: Vec<String>,
    pub quote_cache: Option<Quote>,
    pub completed_cycles: u32,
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
pub enum Phase {
    Idle,
    Focus,
    Break,
}

#[derive(Debug, Clone)]
pub struct RuntimeState {
    pub phase: Phase,
    pub remaining_seconds: u64,
    pub total_seconds: u64,
    pub paused: bool,
    pub last_tick: Instant,
    pub lock_setup_pending: bool,
    pub lock_setup_error: Option<String>,
    pub current_quote: Quote,
    pub closing_lock_windows: HashSet<String>,
    #[cfg(any(target_os = "windows", test))]
    pub lock_window_epoch: u64,
    #[cfg(any(target_os = "windows", test))]
    pub healthy_lock_windows: HashSet<String>,
    pub next_lock_generation: u64,
    pub lock_setup_failures: u32,
    pub ready_lock_windows: HashSet<String>,
    pub focus_lock_window: Option<String>,
    #[cfg(not(target_os = "macos"))]
    pub focus_reassert_seq: u64,
    pub snapshot_revision: u64,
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
            #[cfg(any(target_os = "windows", test))]
            healthy_lock_windows: HashSet::new(),
            next_lock_generation: 0,
            lock_setup_failures: 0,
            ready_lock_windows: HashSet::new(),
            focus_lock_window: None,
            #[cfg(not(target_os = "macos"))]
            focus_reassert_seq: 0,
            snapshot_revision: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub revision: u64,
    pub phase: Phase,
    pub remaining_seconds: u64,
    pub total_seconds: u64,
    pub paused: bool,
    pub lock_setup_pending: bool,
    pub lock_setup_error: Option<String>,
    pub completed_cycles: u32,
    pub today_date: String,
    pub effective_language: String,
    pub settings: Settings,
    pub today_tasks: Vec<String>,
    pub task_statuses: Vec<String>,
    pub quote: Quote,
    pub state_load_warning: Option<StateLoadWarning>,
    pub launch_at_login_error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartConfig {
    pub focus_minutes: u64,
    pub break_minutes: u64,
}

#[derive(Default)]
pub struct AppState {
    pub persistent: Mutex<PersistentState>,
    pub runtime: Mutex<RuntimeState>,
    pub last_tray_menu: Mutex<(u64, String)>,
    pub quote_client: OnceLock<Option<Client>>,
    pub quote_refresh: tauri::async_runtime::Mutex<()>,
    pub quote_refresh_pending: AtomicBool,
    pub launch_at_login_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateLoadWarning {
    pub details: String,
    pub backup_path: Option<String>,
}

pub struct StateStorage {
    pub file: Result<PathBuf, String>,
    pub warning: Option<StateLoadWarning>,
}

pub struct SetupCleanupGuard<F: FnOnce()> {
    cleanup: Option<F>,
}

impl<F: FnOnce()> SetupCleanupGuard<F> {
    pub fn new(cleanup: F) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    pub fn commit(mut self) {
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

pub fn today_string() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn normalize_task_text(text: &str) -> String {
    text.trim().chars().take(MAX_TASK_CHARS).collect()
}

pub fn writable_state_file(app: &AppHandle) -> std::io::Result<&Path> {
    app.state::<StateStorage>()
        .inner()
        .file
        .as_deref()
        .map_err(|error| std::io::Error::other(error.clone()))
}

pub fn sanitize_persistent_state(persistent: &mut PersistentState) -> bool {
    let mut changed = false;

    let clamped_focus = persistent.settings.focus_minutes.clamp(1, 180);
    if persistent.settings.focus_minutes != clamped_focus {
        persistent.settings.focus_minutes = clamped_focus;
        changed = true;
    }

    let clamped_break = persistent.settings.break_minutes.clamp(1, 60);
    if persistent.settings.break_minutes != clamped_break {
        persistent.settings.break_minutes = clamped_break;
        changed = true;
    }

    if !matches!(persistent.settings.language.as_str(), "" | "zh" | "en") {
        persistent.settings.language.clear();
        changed = true;
    }

    if persistent.today_tasks.len() != 3 {
        persistent.today_tasks.resize(3, String::new());
        changed = true;
    }
    if persistent.task_statuses.len() != 3 {
        persistent.task_statuses.resize(3, "none".to_string());
        changed = true;
    }

    for index in 0..3 {
        let normalized = normalize_task_text(&persistent.today_tasks[index]);
        if persistent.today_tasks[index] != normalized {
            persistent.today_tasks[index] = normalized;
            changed = true;
        }
        let status = &mut persistent.task_statuses[index];
        let valid_status = matches!(status.as_str(), "none" | "doing" | "done");
        if !valid_status || (persistent.today_tasks[index].is_empty() && status != "none") {
            *status = "none".to_string();
            changed = true;
        }
    }

    changed
}

pub fn ensure_date_fresh(persistent: &mut PersistentState, today: &str) -> bool {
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

pub fn ensure_today_fresh(persistent: &mut PersistentState) -> bool {
    ensure_date_fresh(persistent, &today_string())
}

pub fn record_completed_cycle_for_date(persistent: &mut PersistentState, today: &str) {
    ensure_date_fresh(persistent, today);
    persistent.completed_cycles = persistent.completed_cycles.saturating_add(1);
}

pub fn record_completed_cycle(persistent: &mut PersistentState) {
    record_completed_cycle_for_date(persistent, &today_string());
}

pub fn load_persistent_state(file: tauri::Result<PathBuf>) -> (PersistentState, StateStorage) {
    let file = match file {
        Ok(file) => file,
        Err(error) => return unavailable_state(error.to_string()),
    };

    let (state, warning) = match fs::read(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (PersistentState::default(), None)
        }
        Err(error) => return unavailable_state(format!("{}: {error}", file.display())),
        Ok(contents) => match serde_json::from_slice::<PersistentState>(&contents) {
            Ok(mut state) => {
                let mut dirty = ensure_today_fresh(&mut state);
                dirty |= sanitize_persistent_state(&mut state);
                if dirty {
                    if let Err(error) = write_persistent_state(&file, &state) {
                        eprintln!("failed to update loaded state {}: {error}", file.display());
                    }
                }
                (state, None)
            }
            Err(error) => {
                let backup = file.with_added_extension(format!(
                    "corrupt-{}-{}",
                    Local::now().timestamp_nanos_opt().unwrap_or_default(),
                    std::process::id(),
                ));
                if let Err(backup_error) = fs::rename(&file, &backup) {
                    return unavailable_state(format!(
                        "{}: {error}. Failed to move it to {}: {backup_error}",
                        file.display(),
                        backup.display(),
                    ));
                }
                (
                    PersistentState::default(),
                    Some(StateLoadWarning {
                        details: error.to_string(),
                        backup_path: Some(backup.display().to_string()),
                    }),
                )
            }
        },
    };
    (
        state,
        StateStorage {
            file: Ok(file),
            warning,
        },
    )
}

fn unavailable_state(details: String) -> (PersistentState, StateStorage) {
    let warning = Some(StateLoadWarning {
        details: details.clone(),
        backup_path: None,
    });
    (
        PersistentState::default(),
        StateStorage {
            file: Err(details),
            warning,
        },
    )
}

pub fn persist_state(app: &AppHandle, state: &PersistentState) -> tauri::Result<()> {
    write_persistent_state(writable_state_file(app)?, state)
}

pub fn write_persistent_state(file: &Path, state: &PersistentState) -> tauri::Result<()> {
    write_atomic_file(file, &serde_json::to_vec_pretty(state)?)?;
    Ok(())
}

pub fn write_atomic_file(file: &Path, data: &[u8]) -> std::io::Result<()> {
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

pub fn write_lock_error_log(dir: &Path, message: &str) -> std::io::Result<()> {
    write_lock_error_log_with_limit(dir, message, LOCK_ERROR_LOG_MAX_BYTES)
}

pub fn write_lock_error_log_with_limit(
    dir: &Path,
    message: &str,
    max_bytes: u64,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join("lock-error.log");
    let incoming_len = message.len() as u64;
    if let Ok(metadata) = fs::metadata(&path) {
        if metadata.len().saturating_add(incoming_len) > max_bytes {
            let rotated = dir.join("lock-error.log.1");
            let _ = fs::rename(&path, &rotated);
        }
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(message.as_bytes())
}

pub fn build_snapshot(app: &AppHandle) -> Snapshot {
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
        effective_language: crate::tray::effective_language(&persistent.settings.language)
            .to_string(),
        settings: persistent.settings.clone(),
        today_tasks: persistent.today_tasks.clone(),
        task_statuses: persistent.task_statuses.clone(),
        quote: runtime.current_quote.clone(),
        state_load_warning: app.state::<StateStorage>().warning.clone(),
        launch_at_login_error,
    }
}

pub fn refresh_daily_state(app: &AppHandle) -> bool {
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

pub fn write_today_tasks(
    file: &Path,
    persistent: &mut PersistentState,
    slots: Vec<String>,
) -> tauri::Result<()> {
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

pub fn write_task_status(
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

pub fn write_settings(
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
                return Err(format!(
                    "{error}. Failed to restore launch at login: {rollback_error}"
                ));
            }
        }
        return Err(error.to_string());
    }
    Ok(())
}
