use std::time::Instant;

use tauri::{Emitter, Manager};

use crate::platform::{
    apply_launch_at_login, platform_get_system_mute, platform_set_system_mute,
};
use crate::quote::{current_quote, refresh_online_quote};
use crate::state::{
    build_snapshot, ensure_today_fresh, normalize_task_text, persist_state, writable_state_file,
    write_settings, write_task_status, write_today_tasks, AppHandle, AppState, Phase, Settings,
    Snapshot, StartConfig, LOCK_PREFIX,
};
use crate::timer::{cancel_round, exit_break, lock_setup_is_current, start_focus_runtime};
use crate::tray::{effective_language, update_tray_menu};

static SYSTEM_MUTE_OPERATION: tauri::async_runtime::Mutex<()> =
    tauri::async_runtime::Mutex::const_new(());

pub fn emit_snapshot(app: &AppHandle) -> Snapshot {
    let snapshot = build_snapshot(app);
    let _ = app.emit("pomodoro://state", &snapshot);
    let handle = app.clone();
    let tray_snapshot = snapshot.clone();
    let _ = app.run_on_main_thread(move || {
        if let Err(error) = update_tray_menu(&handle, tray_snapshot) {
            eprintln!("failed to update tray menu: {error}");
        }
    });
    snapshot
}

pub fn begin_focus(
    app: &AppHandle,
    focus_minutes: u64,
    break_minutes: u64,
) -> Result<Snapshot, String> {
    let state = app.state::<AppState>();
    {
        let mut persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase != Phase::Idle {
            return Err("A focus or break session is already running".to_string());
        }
        ensure_today_fresh(&mut persistent);
        let previous_durations = (
            persistent.settings.focus_minutes,
            persistent.settings.break_minutes,
        );
        persistent.settings.focus_minutes = focus_minutes.clamp(1, 180);
        persistent.settings.break_minutes = break_minutes.clamp(1, 60);
        if let Err(error) = persist_state(app, &persistent) {
            (
                persistent.settings.focus_minutes,
                persistent.settings.break_minutes,
            ) = previous_durations;
            return Err(error.to_string());
        }
        start_focus_runtime(&mut runtime, focus_minutes);
    }
    Ok(emit_snapshot(app))
}

pub fn pause_round(app: &AppHandle) -> Snapshot {
    let changed = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase == Phase::Focus && !runtime.paused {
            runtime.paused = true;
            true
        } else {
            false
        }
    };
    if changed {
        emit_snapshot(app)
    } else {
        build_snapshot(app)
    }
}

pub fn resume_round(app: &AppHandle) -> Snapshot {
    let changed = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase == Phase::Focus && runtime.paused {
            runtime.paused = false;
            runtime.last_tick = Instant::now();
            true
        } else {
            false
        }
    };
    if changed {
        emit_snapshot(app)
    } else {
        build_snapshot(app)
    }
}

#[tauri::command]
pub fn get_snapshot(app: AppHandle) -> Snapshot {
    build_snapshot(&app)
}

#[tauri::command]
pub fn lock_window_ready(window: tauri::WebviewWindow, generation: u64) {
    let state = window.state::<AppState>();
    let mut runtime = state.runtime.lock().unwrap();
    if window.label().starts_with(LOCK_PREFIX) && lock_setup_is_current(&runtime, generation) {
        let label = window.label().to_string();
        runtime.ready_lock_windows.insert(label.clone());
        #[cfg(any(target_os = "windows", test))]
        runtime.healthy_lock_windows.insert(label);
    }
}

#[tauri::command]
pub fn start_pomodoro(app: AppHandle, config: Option<StartConfig>) -> Result<Snapshot, String> {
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
pub fn pause_pomodoro(app: AppHandle) -> Snapshot {
    pause_round(&app)
}

#[tauri::command]
pub fn resume_pomodoro(app: AppHandle) -> Snapshot {
    resume_round(&app)
}

#[tauri::command]
pub fn cancel_pomodoro(app: AppHandle) -> Snapshot {
    cancel_round(&app)
}

#[tauri::command]
pub fn set_today_tasks(app: AppHandle, tasks: Vec<String>) -> Result<Vec<String>, String> {
    let state = app.state::<AppState>();
    if tasks.len() > 3 {
        let en = {
            let persistent = state.persistent.lock().unwrap();
            effective_language(&persistent.settings.language) == "en"
        };
        return Err(if en {
            "At most 3 tasks are allowed".to_string()
        } else {
            "今日重要事项最多 3 件".to_string()
        });
    }
    let mut slots: Vec<String> = tasks.iter().map(|t| normalize_task_text(t)).collect();
    slots.resize(3, String::new());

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

#[tauri::command]
pub fn set_task_status(app: AppHandle, index: usize, status: String) -> Result<Snapshot, String> {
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
    Ok(emit_snapshot(&app))
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> Settings {
    let state = app.state::<AppState>();
    let persistent = state.persistent.lock().unwrap();
    persistent.settings.clone()
}

#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    mut settings: Settings,
    sync_launch_on_login: Option<bool>,
) -> Result<Settings, String> {
    let file = writable_state_file(&app).map_err(|error| error.to_string())?;
    let mut should_refresh_quote = false;
    let result = {
        let state = app.state::<AppState>();
        let mut persistent = state.persistent.lock().unwrap();
        let previous_online_quote = persistent.settings.enable_online_quote;
        settings.focus_minutes = settings.focus_minutes.clamp(1, 180);
        settings.break_minutes = settings.break_minutes.clamp(1, 60);
        if settings.language.is_empty() || !matches!(settings.language.as_str(), "zh" | "en") {
            settings.language.clone_from(&persistent.settings.language);
        }
        if sync_launch_on_login == Some(false) {
            settings.launch_on_login = persistent.settings.launch_on_login;
        }
        let mut launch_error = state.launch_at_login_error.lock().unwrap();
        let saved = write_settings(
            file,
            &mut persistent,
            settings,
            &mut launch_error,
            sync_launch_on_login.unwrap_or(false),
            |enable| apply_launch_at_login(&app, enable),
        )
        .map(|()| persistent.settings.clone());

        if saved.is_ok() && previous_online_quote != persistent.settings.enable_online_quote {
            let mut runtime = state.runtime.lock().unwrap();
            runtime.current_quote = current_quote(&persistent);
            should_refresh_quote = persistent.settings.enable_online_quote;
        }
        saved
    };
    emit_snapshot(&app);
    if should_refresh_quote {
        tauri::async_runtime::spawn(refresh_online_quote(app.clone()));
    }
    result
}

#[tauri::command]
pub fn set_language(app: AppHandle, language: String) -> Result<(), String> {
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
pub fn exit_break_lock(app: AppHandle) -> Snapshot {
    exit_break(&app, true)
}

pub async fn run_system_mute_task<T: Send + 'static>(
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
pub async fn get_system_mute() -> Result<bool, String> {
    let (_operation, muted) = run_system_mute_task(platform_get_system_mute).await?;
    Ok(muted)
}

#[tauri::command]
pub async fn set_system_mute(app: AppHandle, muted: bool) -> Result<(), String> {
    let (_operation, ()) =
        run_system_mute_task(move || platform_set_system_mute(muted)).await?;
    app.emit("system-mute://changed", muted)
        .map_err(|error| format!("failed to synchronize system mute state: {error}"))
}
