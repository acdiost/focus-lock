#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(unexpected_cfgs)]

mod commands;
mod platform;
mod quote;
mod state;
mod timer;
mod tray;

use std::{thread, time::Duration};

use tauri::{Manager, RunEvent, WindowEvent};

use crate::commands::{
    cancel_pomodoro, emit_snapshot, exit_break_lock, get_settings, get_snapshot, get_system_mute,
    lock_window_ready, pause_pomodoro, resume_pomodoro, save_settings, set_language,
    set_system_mute, set_task_status, set_today_tasks, start_pomodoro,
};
use crate::platform::{apply_launch_at_login, macos_refresh_main_window};
use crate::quote::{current_quote, refresh_online_quote};
use crate::state::{load_persistent_state, AppState, LOCK_PREFIX, STATE_FILE_NAME};
#[cfg(not(target_os = "macos"))]
use crate::timer::{
    reassert_lock_focus_if_needed, should_reassert_lock_focus, update_active_lock_focus,
};
use crate::timer::{close_lock_windows, should_prevent_lock_close, tick_runtime};
use crate::tray::setup_tray;

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(AppState::default())
        .setup(|app| {
            let app_handle = app.handle().clone();
            let file = app
                .path()
                .app_config_dir()
                .map(|directory| directory.join("Focus Lock").join(STATE_FILE_NAME));
            let (persistent, storage) = load_persistent_state(file);
            let launch_error = if storage.warning.is_none() {
                apply_launch_at_login(&app_handle, persistent.settings.launch_on_login)
                    .err()
                    .map(|error| error.to_string())
            } else {
                None
            };
            app.manage(storage);
            let quote = current_quote(&persistent);

            setup_tray(app, &app_handle, &persistent)?;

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
                    #[cfg(target_os = "windows")]
                    runtime.healthy_lock_windows.remove(label);
                }
                #[cfg(not(target_os = "macos"))]
                WindowEvent::Focused(true) if label.starts_with(LOCK_PREFIX) => {
                    let state = app.state::<AppState>();
                    let mut runtime = state.runtime.lock().unwrap();
                    update_active_lock_focus(&mut runtime, label);
                }
                #[cfg(not(target_os = "macos"))]
                WindowEvent::Focused(false) if label.starts_with(LOCK_PREFIX) => {
                    let seq = {
                        let state = app.state::<AppState>();
                        let mut runtime = state.runtime.lock().unwrap();
                        if !should_reassert_lock_focus(&runtime, label) {
                            return;
                        }
                        runtime.focus_reassert_seq = runtime.focus_reassert_seq.wrapping_add(1);
                        runtime.focus_reassert_seq
                    };
                    // Defer reassertion briefly so focus handoff to another display's
                    // lock overlay (or a child WebView2 HWND on Windows) can settle
                    // before checking whether focus actually left our lock screens.
                    let app_handle = app.clone();
                    let target_label = label.to_string();
                    tauri::async_runtime::spawn_blocking(move || {
                        thread::sleep(Duration::from_millis(60));
                        reassert_lock_focus_if_needed(&app_handle, &target_label, Some(seq));
                    });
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
    use std::{
        cell::Cell,
        collections::HashSet,
        fs,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    use chrono::{Local, TimeDelta};

    use crate::commands::run_system_mute_task;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use crate::platform::update_launch_file;
    use crate::platform::{locale_to_language, resolve_unix_ctype_language};
    use crate::quote::{
        current_quote, extract_hitokoto_author, is_quote_cache_fresh, local_quote_for_seed,
        local_quotes, run_coalesced_refresh,
    };
    use crate::state::{
        ensure_date_fresh, load_persistent_state, normalize_task_text,
        record_completed_cycle_for_date, sanitize_persistent_state, write_lock_error_log,
        write_lock_error_log_with_limit, write_persistent_state, write_settings, write_task_status,
        write_today_tasks, PersistentState, Phase, Quote, RuntimeState, Settings,
        SetupCleanupGuard, MAX_TASK_CHARS, STATE_FILE_NAME,
    };
    use crate::timer::{
        advance_runtime, cancel_round_runtime, claim_windows_lock_for_reuse,
        complete_lock_setup_attempt, defer_lock_setup_for_missing_displays, finish_break_runtime,
        finish_lock_setup, has_unready_windows_lock_windows, lock_window_label,
        prepare_windows_lock_recovery, reconcile_closing_lock_windows, reconcile_lock_focus,
        should_prevent_lock_close, should_reassert_lock_focus, start_focus_runtime,
        update_active_lock_focus, windows_lock_window_label, TimerAction,
    };
    use crate::tray::resolve_language;

    #[test]
    fn local_quotes_are_available() {
        assert!(local_quotes().len() >= 3);
        assert!(!local_quote_for_seed(1).text.is_empty());
    }

    #[test]
    fn corrupt_state_is_reported_and_preserved_before_using_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "focus-lock-corrupt-state-{}",
            std::process::id()
        ));
        let _cleanup = SetupCleanupGuard::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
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

    #[test]
    fn loaded_state_sanitizes_invalid_durations_language_and_tasks() {
        let mut state = PersistentState {
            settings: Settings {
                focus_minutes: 0,
                break_minutes: u64::MAX,
                language: "fr".to_string(),
                ..Settings::default()
            },
            today_tasks: vec![
                format!("  {}  ", "a".repeat(MAX_TASK_CHARS + 20)),
                String::new(),
                "ok".to_string(),
            ],
            task_statuses: vec![
                "invalid".to_string(),
                "done".to_string(),
                "doing".to_string(),
            ],
            ..PersistentState::default()
        };

        assert!(sanitize_persistent_state(&mut state));
        assert_eq!(state.settings.focus_minutes, 1);
        assert_eq!(state.settings.break_minutes, 60);
        assert_eq!(state.settings.language, "");
        assert_eq!(state.today_tasks[0].chars().count(), MAX_TASK_CHARS);
        assert_eq!(state.task_statuses, ["none", "none", "doing"]);
        assert!(!sanitize_persistent_state(&mut state));
        assert_eq!(normalize_task_text("  hello  "), "hello");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn launch_at_login_failures_preserve_settings_and_can_be_retried() {
        let dir = std::env::temp_dir().join(format!(
            "focus-lock-launch-error-{}",
            std::process::id()
        ));
        let _cleanup = SetupCleanupGuard::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(STATE_FILE_NAME);
        let launch = dir.join("launch-entry");
        let mut persistent = PersistentState::default();
        write_persistent_state(&file, &persistent).unwrap();
        let original = fs::read(&file).unwrap();
        let mut launch_error = None;
        let settings = Settings {
            launch_on_login: true,
            focus_minutes: 42,
            ..Settings::default()
        };
        let apply = |enable: bool| update_launch_file(&launch, enable.then_some("registered"));

        update_launch_file(&launch, None).unwrap();
        fs::create_dir(&launch).unwrap();
        assert!(update_launch_file(&launch, None).is_err());
        assert!(write_settings(
            &file,
            &mut persistent,
            settings.clone(),
            &mut launch_error,
            true,
            apply
        )
        .is_err());
        assert!(launch_error.as_ref().unwrap().contains("launch-entry"));
        assert!(!persistent.settings.launch_on_login);
        assert_eq!(fs::read(&file).unwrap(), original);

        fs::remove_dir(&launch).unwrap();
        let blocker = file.with_added_extension(format!("{}.tmp", std::process::id()));
        fs::create_dir(&blocker).unwrap();
        assert!(write_settings(
            &file,
            &mut persistent,
            settings.clone(),
            &mut launch_error,
            true,
            apply
        )
        .is_err());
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
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _cleanup = SetupCleanupGuard::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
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
    fn disabling_online_quote_ignores_cached_online_quote() {
        let persistent = PersistentState {
            settings: Settings {
                enable_online_quote: false,
                ..Settings::default()
            },
            quote_cache: Some(Quote {
                text: "Online cached text".to_string(),
                author: Some("Author".to_string()),
                source: "online".to_string(),
                fetched_at: Some(Local::now().to_rfc3339()),
            }),
            ..PersistentState::default()
        };
        let quote = current_quote(&persistent);
        assert_eq!(quote.source, "local");
    }

    #[test]
    fn quote_author_and_freshness_handle_blank_fields_and_clock_skew() {
        assert_eq!(
            extract_hitokoto_author(Some("   ".to_string()), Some("Book".to_string())).as_deref(),
            Some("Book")
        );
        assert_eq!(
            extract_hitokoto_author(Some("".to_string()), Some("  ".to_string())),
            None
        );

        let now = Local::now();
        let future_quote = Quote {
            text: "Future".to_string(),
            author: None,
            source: "online".to_string(),
            fetched_at: Some((now + TimeDelta::hours(2)).to_rfc3339()),
        };
        assert!(!is_quote_cache_fresh(&future_quote, now));

        let recent_quote = Quote {
            text: "Recent".to_string(),
            author: None,
            source: "online".to_string(),
            fetched_at: Some((now - TimeDelta::hours(2)).to_rfc3339()),
        };
        assert!(is_quote_cache_fresh(&recent_quote, now));
    }

    #[test]
    fn tray_language_resolution_uses_system_fallback_only_when_unset() {
        let fallback_calls = Cell::new(0);
        let fallback_en = || {
            fallback_calls.set(fallback_calls.get() + 1);
            "en"
        };
        let fallback_zh = || {
            fallback_calls.set(fallback_calls.get() + 1);
            "zh"
        };

        assert_eq!(resolve_language("zh", fallback_en), "zh");
        assert_eq!(resolve_language("en", fallback_zh), "en");
        // Explicit language settings must not invoke the native locale fallback.
        assert_eq!(fallback_calls.get(), 0);

        assert_eq!(resolve_language("", fallback_en), "en");
        assert_eq!(resolve_language("", fallback_zh), "zh");
        assert_eq!(fallback_calls.get(), 2);

        assert_eq!(locale_to_language("zh-Hans-CN"), "zh");
        assert_eq!(locale_to_language("zh_TW.UTF-8"), "zh");
        assert_eq!(locale_to_language("en_US.UTF-8"), "en");
        assert_eq!(locale_to_language("ja-JP"), "en");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_objc2_helpers_execute_cleanly_on_background_thread() {
        let behavior = crate::platform::macos::macos_lock_collection_behavior();
        assert_eq!(behavior & (1 | 256), 1 | 256);
        let lang = std::thread::spawn(crate::platform::system_language)
            .join()
            .unwrap();
        assert!(matches!(lang, "zh" | "en"));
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
        assert_eq!(
            advance_runtime(&mut runtime, started + Duration::from_secs(10800)),
            TimerAction::EnterBreak
        );
    }

    #[test]
    fn missing_displays_wait_without_exhausting_retries_and_recover() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            remaining_seconds: 300,
            total_seconds: 300,
            lock_setup_pending: true,
            next_lock_generation: 7,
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
            assert_eq!(
                advance_runtime(&mut runtime, checked_at + Duration::from_secs(4)),
                TimerAction::None
            );
            assert_eq!(
                advance_runtime(&mut runtime, checked_at + Duration::from_secs(5)),
                TimerAction::RetryBreakLock
            );
        }
        assert_eq!(finish_lock_setup(&mut runtime, 7, Ok(())), Some(false));
        assert!(runtime.lock_setup_error.is_none());
        assert!(!runtime.lock_setup_pending);
        let ready_at = runtime.last_tick;
        assert_eq!(
            advance_runtime(&mut runtime, ready_at + Duration::from_secs(300)),
            TimerAction::ExitBreak
        );
        assert!(finish_break_runtime(
            &mut runtime,
            &Settings {
                auto_restart: true,
                ..Settings::default()
            },
            false
        ));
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
        defer_lock_setup_for_missing_displays(
            &mut runtime,
            7,
            original_tick + Duration::from_secs(5),
        );
        assert_eq!(runtime.last_tick, original_tick);
        assert!(runtime.lock_setup_error.is_none());

        start_focus_runtime(&mut runtime, 25);
        let focus_started = runtime.last_tick;
        let generation = runtime.next_lock_generation;
        defer_lock_setup_for_missing_displays(
            &mut runtime,
            generation,
            focus_started + Duration::from_secs(5),
        );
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
            assert_eq!(
                finish_lock_setup(&mut runtime, 7, Err("page timeout".into())),
                Some(attempt == 3)
            );
            if attempt < 3 {
                assert_eq!(runtime.remaining_seconds, 180);
                assert_eq!(
                    advance_runtime(
                        &mut runtime.clone(),
                        runtime.last_tick + Duration::from_secs(5)
                    ),
                    TimerAction::RetryBreakLock
                );
            }
        }
        assert_eq!(runtime.phase, Phase::Idle);
        assert!(!runtime.lock_setup_pending);
        assert_eq!(runtime.lock_setup_error.as_deref(), Some("page timeout"));
        assert_eq!(
            advance_runtime(
                &mut runtime.clone(),
                runtime.last_tick + Duration::from_secs(60)
            ),
            TimerAction::None
        );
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
        assert_eq!(
            finish_lock_setup(&mut runtime, 7, Err("old failure".into())),
            None
        );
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
            assert_eq!(
                advance_runtime(&mut runtime, last_tick + Duration::from_secs(4)),
                TimerAction::None
            );
            assert_eq!(
                advance_runtime(&mut runtime, last_tick + Duration::from_secs(5)),
                TimerAction::RetryBreakLock
            );
            assert_eq!(runtime.phase, Phase::Break);
            assert_eq!(runtime.remaining_seconds, 300);
        }

        complete_lock_setup_attempt(&mut runtime, true);
        assert!(!runtime.lock_setup_pending);
        let ready_at = runtime.last_tick;
        assert_eq!(
            advance_runtime(&mut runtime, ready_at + Duration::from_secs(1)),
            TimerAction::Emit
        );
        assert_eq!(runtime.remaining_seconds, 299);
        assert_eq!(
            advance_runtime(&mut runtime, ready_at + Duration::from_secs(300)),
            TimerAction::ExitBreak
        );
        let settings = Settings {
            auto_restart: true,
            ..Settings::default()
        };
        assert!(finish_break_runtime(&mut runtime, &settings, false));
        assert_eq!(runtime.phase, Phase::Focus);
        let focus_started = runtime.last_tick;
        assert_eq!(
            advance_runtime(&mut runtime, focus_started + Duration::from_secs(25 * 60)),
            TimerAction::EnterBreak
        );
    }

    #[test]
    fn forced_break_rejects_manual_exit_and_cancel_even_during_setup() {
        let settings = Settings {
            auto_restart: true,
            ..Settings::default()
        };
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
            let settings = Settings {
                auto_restart,
                force_break: false,
                ..Settings::default()
            };
            assert!(finish_break_runtime(&mut runtime, &settings, true));
            complete_lock_setup_attempt(&mut runtime, false);
            assert!(!runtime.lock_setup_pending);
            let now = runtime.last_tick + Duration::from_secs(5);
            assert_ne!(
                advance_runtime(&mut runtime, now),
                TimerAction::RetryBreakLock
            );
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
                total_seconds: if midnight_phase == Phase::Focus {
                    42 * 60
                } else {
                    8 * 60
                },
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

            if midnight_phase == Phase::Focus {
                let now = runtime.last_tick + Duration::from_secs(30);
                assert_eq!(advance_runtime(&mut runtime, now), TimerAction::EnterBreak);
                record_completed_cycle_for_date(&mut persistent, "2001-01-02");
                runtime.phase = Phase::Break;
                runtime.remaining_seconds = 8 * 60;
            }
            let expected_cycles = u32::from(midnight_phase == Phase::Focus);
            let break_end = runtime.last_tick + Duration::from_secs(runtime.remaining_seconds);
            assert_eq!(
                advance_runtime(&mut runtime, break_end),
                TimerAction::ExitBreak
            );
            assert!(finish_break_runtime(
                &mut runtime,
                &persistent.settings,
                false
            ));
            assert_eq!(runtime.phase, Phase::Focus);
            assert_eq!(runtime.remaining_seconds, 42 * 60);
            assert!(!runtime.paused);
            assert_eq!(persistent.completed_cycles, expected_cycles);

            record_completed_cycle_for_date(&mut persistent, "2001-01-02");
            runtime.phase = Phase::Break;
            runtime.remaining_seconds = 0;
            assert!(finish_break_runtime(
                &mut runtime,
                &persistent.settings,
                false
            ));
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

        assert!(finish_break_runtime(
            &mut runtime,
            &Settings::default(),
            false
        ));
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
        runtime
            .closing_lock_windows
            .insert("lock-screen-windows-2".to_string());
        let live_labels = HashSet::from([closing_label.clone(), live_label.clone()]);

        reconcile_closing_lock_windows(&mut runtime, &live_labels);

        assert_eq!(
            runtime.closing_lock_windows,
            HashSet::from([closing_label.clone()])
        );
        assert!(!should_prevent_lock_close(&runtime, &closing_label));
        assert!(should_prevent_lock_close(&runtime, &live_label));

        reconcile_closing_lock_windows(&mut runtime, &HashSet::from([live_label]));
        assert!(runtime.closing_lock_windows.is_empty());
    }

    #[test]
    fn lock_error_log_preserves_original_failure_across_retries_and_rotates_on_limit() {
        let dir = std::env::temp_dir().join(format!(
            "focus-lock-log-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _cleanup = SetupCleanupGuard::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        let first = "first attempt: lock page readiness timed out\n";
        let retry = "retry: waiting for lock-screen-windows-0 to be destroyed\n";

        write_lock_error_log(&dir, first).unwrap();
        write_lock_error_log(&dir, retry).unwrap();
        let contents = fs::read_to_string(dir.join("lock-error.log")).unwrap();
        assert_eq!(contents, format!("{first}{retry}"));

        write_lock_error_log_with_limit(&dir, "rotated entry\n", 40).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("lock-error.log")).unwrap(),
            "rotated entry\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("lock-error.log.1")).unwrap(),
            format!("{first}{retry}")
        );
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

        let to_destroy =
            prepare_windows_lock_recovery(&mut runtime, [old_label.clone(), new_label.clone()]);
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
        assert_eq!(
            label,
            windows_lock_window_label(runtime.lock_window_epoch, 0)
        );
        assert_ne!(
            label,
            windows_lock_window_label(runtime.lock_window_epoch, 1)
        );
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
    fn only_designated_lock_window_reasserts_focus_and_switches_on_focus_gain() {
        let mut runtime = RuntimeState {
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

        assert!(update_active_lock_focus(&mut runtime, "lock-screen-windows-1"));
        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));
        assert!(should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-1"
        ));
    }

    #[test]
    fn focus_reassertion_and_updates_are_blocked_during_setup_and_closing() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            lock_setup_pending: true,
            ..RuntimeState::default()
        };

        // Showing a window during setup must not register it for focus reassertion.
        assert!(!update_active_lock_focus(
            &mut runtime,
            "lock-screen-windows-0"
        ));
        assert!(runtime.focus_lock_window.is_none());

        runtime.focus_lock_window = Some("lock-screen-windows-0".to_string());
        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));

        runtime.lock_setup_pending = false;
        assert!(should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));

        runtime
            .closing_lock_windows
            .insert("lock-screen-windows-0".to_string());
        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));
        assert!(!update_active_lock_focus(
            &mut runtime,
            "lock-screen-windows-0"
        ));
    }

    #[test]
    fn readiness_focus_reconcile_records_secondary_overlay_and_restores_when_none_focused() {
        let mut runtime = RuntimeState {
            phase: Phase::Break,
            lock_setup_pending: false,
            focus_lock_window: Some("lock-screen-windows-0".to_string()),
            ..RuntimeState::default()
        };

        // If the secondary overlay gained focus while setup was pending,
        // reconciling on completion must record it as the active recovery target
        // without stealing focus back to the primary display.
        assert!(!reconcile_lock_focus(
            &mut runtime,
            "lock-screen-windows-0",
            Some("lock-screen-windows-1")
        ));
        assert_eq!(
            runtime.focus_lock_window.as_deref(),
            Some("lock-screen-windows-1")
        );
        assert!(should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-1"
        ));
        assert!(!should_reassert_lock_focus(
            &runtime,
            "lock-screen-windows-0"
        ));

        // When the secondary overlay later loses focus to an external app,
        // reconcile requests restoring focus to the secondary overlay.
        assert!(reconcile_lock_focus(
            &mut runtime,
            "lock-screen-windows-1",
            None
        ));

        // A closing overlay must not suppress restoration.
        runtime
            .closing_lock_windows
            .insert("lock-screen-windows-0".to_string());
        assert!(reconcile_lock_focus(
            &mut runtime,
            "lock-screen-windows-1",
            Some("lock-screen-windows-0")
        ));
    }

    #[test]
    fn windows_cancel_detects_unready_windows_and_preserves_healthy_windows() {
        let mut runtime = RuntimeState::default();
        let label0 = windows_lock_window_label(0, 0);
        let label1 = windows_lock_window_label(0, 1);

        // Unready window created before cancellation must be flagged for retirement.
        assert!(has_unready_windows_lock_windows(
            &runtime,
            [label0.clone()]
        ));

        // Confirmed ready windows are eligible to stay hidden and reused.
        runtime.healthy_lock_windows.insert(label0.clone());
        assert!(!has_unready_windows_lock_windows(
            &runtime,
            [label0.clone()]
        ));

        // Claiming a reused window immediately invalidates its health marker so
        // cancelling mid-setup before all displays are configured still retires it.
        assert!(claim_windows_lock_for_reuse(&mut runtime, &label0));
        assert!(!claim_windows_lock_for_reuse(&mut runtime, &label0));
        assert!(has_unready_windows_lock_windows(
            &runtime,
            [label0.clone()]
        ));

        // Re-marking label0 healthy while monitor 1 stays unready still flags retirement.
        runtime.healthy_lock_windows.insert(label0.clone());
        assert!(has_unready_windows_lock_windows(
            &runtime,
            [label0.clone(), label1.clone()]
        ));

        // Recovery clears healthy markers and advances the epoch.
        let retired = prepare_windows_lock_recovery(&mut runtime, [label0.clone(), label1.clone()]);
        assert_eq!(retired, HashSet::from([label0.clone(), label1.clone()]));
        assert!(runtime.healthy_lock_windows.is_empty());
        assert!(!has_unready_windows_lock_windows(
            &runtime,
            [label0, label1]
        ));
    }

    #[test]
    fn coalesced_quote_refresh_reruns_when_triggered_while_in_flight() {
        let lock = Arc::new(tauri::async_runtime::Mutex::new(()));
        let pending = Arc::new(AtomicBool::new(false));
        let runs = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
        let release_rx = Arc::new(Mutex::new(release_rx));

        let lock_a = lock.clone();
        let pending_a = pending.clone();
        let runs_a = runs.clone();
        let entered_tx_a = entered_tx.clone();
        let release_rx_a = release_rx.clone();

        tauri::async_runtime::block_on(async move {
            let task_a = tauri::async_runtime::spawn(async move {
                run_coalesced_refresh(&lock_a, &pending_a, || {
                    let runs = runs_a.clone();
                    let entered_tx = entered_tx_a.clone();
                    let release_rx = release_rx_a.clone();
                    async move {
                        let attempt = runs.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            if let Some(tx) = entered_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            let _ = tauri::async_runtime::spawn_blocking(move || {
                                let _ = release_rx.lock().unwrap().recv();
                            })
                            .await;
                        }
                    }
                })
                .await;
            });

            entered_rx.recv().unwrap();

            // Trigger multiple overlapping refreshes while task A still holds the lock.
            for _ in 0..3 {
                let lock_b = lock.clone();
                let pending_b = pending.clone();
                let runs_b = runs.clone();
                run_coalesced_refresh(&lock_b, &pending_b, || {
                    let runs = runs_b.clone();
                    async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .await;
            }

            release_tx.send(()).unwrap();
            task_a.await.unwrap();
            // Initial run + exactly one coalesced rerun.
            assert_eq!(runs.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn linux_ctype_locale_precedence_matches_webkitgtk() {
        assert_eq!(
            resolve_unix_ctype_language(None, Some("zh_CN.UTF-8"), Some("en_US.UTF-8")),
            "zh"
        );
        assert_eq!(
            resolve_unix_ctype_language(None, Some("en_US.UTF-8"), Some("zh_CN.UTF-8")),
            "en"
        );
        assert_eq!(
            resolve_unix_ctype_language(
                Some("en_US.UTF-8"),
                Some("zh_CN.UTF-8"),
                Some("zh_CN.UTF-8")
            ),
            "en"
        );
        assert_eq!(
            resolve_unix_ctype_language(Some(""), Some(""), Some("zh_TW.UTF-8")),
            "zh"
        );
        assert_eq!(resolve_unix_ctype_language(None, None, None), "en");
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
