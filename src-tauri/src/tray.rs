use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};

use crate::commands::{begin_focus, emit_snapshot, pause_round, resume_round};
use crate::platform::{macos_refresh_main_window, system_language};
use crate::state::{
    ensure_today_fresh, writable_state_file, write_task_status, AppHandle, AppState,
    PersistentState, Phase, Snapshot,
};
use crate::timer::{cancel_round, exit_break};

pub fn resolve_language(
    configured: &str,
    fallback: impl FnOnce() -> &'static str,
) -> &'static str {
    match configured {
        "en" => "en",
        "zh" => "zh",
        _ => fallback(),
    }
}

pub fn effective_language(configured: &str) -> &'static str {
    resolve_language(configured, system_language)
}

pub fn build_tray_menu(
    app: &AppHandle,
    phase: Phase,
    paused: bool,
    cycles: u32,
    force_break: bool,
    tasks: &[(String, String)],
    lang: &str,
) -> tauri::Result<Menu<tauri::Wry>> {
    let en = effective_language(lang) == "en";
    let in_break = phase == Phase::Break;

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
        Phase::Idle => format!(
            "Focus Lock · {}{}",
            if en { "Idle" } else { "待机" },
            cycle_suffix
        ),
        Phase::Focus if paused => {
            format!("{}{}", if en { "Paused" } else { "专注暂停" }, cycle_suffix)
        }
        Phase::Focus => format!("{}{}", if en { "Focusing" } else { "专注中" }, cycle_suffix),
        Phase::Break => format!("{}{}", if en { "Break" } else { "休息中" }, cycle_suffix),
    };

    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(
        app,
        "status",
        &status,
        false,
        None::<&str>,
    )?)?;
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
            let label_text = if chars_count > 16 {
                format!("{}…", label_text)
            } else {
                label_text
            };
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
            menu.append(&MenuItem::with_id(
                app,
                "start",
                if en { "Start" } else { "开始番茄" },
                true,
                None::<&str>,
            )?)?;
        }
        Phase::Focus if paused => {
            menu.append(&MenuItem::with_id(
                app,
                "resume",
                if en { "Resume" } else { "继续专注" },
                true,
                None::<&str>,
            )?)?;
            menu.append(&MenuItem::with_id(
                app,
                "cancel",
                if en { "Cancel Round" } else { "取消本轮" },
                true,
                None::<&str>,
            )?)?;
        }
        Phase::Focus => {
            menu.append(&MenuItem::with_id(
                app,
                "pause",
                if en { "Pause" } else { "暂停专注" },
                true,
                None::<&str>,
            )?)?;
            menu.append(&MenuItem::with_id(
                app,
                "cancel",
                if en { "Cancel Round" } else { "取消本轮" },
                true,
                None::<&str>,
            )?)?;
        }
        Phase::Break if !force_break => {
            menu.append(&MenuItem::with_id(
                app,
                "end_break",
                if en {
                    "End Break Early"
                } else {
                    "提前结束休息"
                },
                true,
                None::<&str>,
            )?)?;
        }
        Phase::Break => {}
    }

    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(
        app,
        "show",
        if en { "Show Window" } else { "显示主窗口" },
        !in_break,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "about",
        if en {
            "About Focus Lock"
        } else {
            "关于 Focus Lock"
        },
        !in_break,
        None::<&str>,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(
        app,
        "quit",
        if en { "Quit" } else { "退出" },
        true,
        None::<&str>,
    )?)?;

    Ok(menu)
}

pub fn update_tray_menu(app: &AppHandle, snapshot: Snapshot) -> tauri::Result<()> {
    let state = app.state::<AppState>();
    let mut last_menu = state.last_tray_menu.lock().unwrap();
    if snapshot.revision <= last_menu.0 {
        return Ok(());
    }
    last_menu.0 = snapshot.revision;

    let tasks: Vec<_> = snapshot
        .today_tasks
        .into_iter()
        .zip(snapshot.task_statuses)
        .collect();
    let phase = snapshot.phase;
    let paused = snapshot.paused;
    let cycles = snapshot.completed_cycles;
    let force_break = snapshot.settings.force_break;
    let language = effective_language(&snapshot.settings.language);
    let new_key = format!("{phase:?}|{paused}|{cycles}|{force_break}|{language}|{tasks:?}");
    if new_key == last_menu.1 {
        return Ok(());
    }

    if let Some(tray) = app.tray_by_id("main-tray") {
        let menu = build_tray_menu(app, phase, paused, cycles, force_break, &tasks, language)?;
        tray.set_menu(Some(menu))?;
        last_menu.1 = new_key;
    }
    Ok(())
}

pub fn show_main_window(app: &AppHandle) -> bool {
    {
        let state = app.state::<AppState>();
        let runtime = state.runtime.lock().unwrap();
        if runtime.phase == Phase::Break {
            return false;
        }
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        macos_refresh_main_window(app, true);
        let _ = window.set_focus();
        return true;
    }
    false
}

pub fn setup_tray(
    app: &mut tauri::App,
    app_handle: &AppHandle,
    persistent: &PersistentState,
) -> tauri::Result<()> {
    let initial_tasks: Vec<_> = persistent
        .today_tasks
        .iter()
        .cloned()
        .zip(persistent.task_statuses.iter().cloned())
        .collect();
    let initial_menu = build_tray_menu(
        app_handle,
        Phase::Idle,
        false,
        persistent.completed_cycles,
        persistent.settings.force_break,
        &initial_tasks,
        &persistent.settings.language,
    )?;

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
            .on_menu_event(move |_app, event| match event.id.as_ref() {
                "start" => {
                    let state = tray_app.state::<AppState>();
                    let (focus_min, break_min) = {
                        let p = state.persistent.lock().unwrap();
                        (p.settings.focus_minutes, p.settings.break_minutes)
                    };
                    let _ = begin_focus(&tray_app, focus_min, break_min);
                }
                "pause" => {
                    let _ = pause_round(&tray_app);
                }
                "resume" => {
                    let _ = resume_round(&tray_app);
                }
                "cancel" => {
                    cancel_round(&tray_app);
                }
                "end_break" => {
                    exit_break(&tray_app, true);
                }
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
                            if let Err(error) = writable_state_file(&tray_app)
                                .map_err(tauri::Error::from)
                                .and_then(|file| {
                                    write_task_status(file, &mut persistent, index, next.to_string())
                                })
                            {
                                eprintln!("failed to save task status: {error}");
                            }
                        }
                        drop(persistent);
                        emit_snapshot(&tray_app);
                    }
                }
                "show" => {
                    show_main_window(&tray_app);
                }
                "about" if show_main_window(&tray_app) => {
                    let _ = tray_app.emit("open://about", ());
                }
                "quit" => tray_app.exit(0),
                _ => {}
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
    Ok(())
}
