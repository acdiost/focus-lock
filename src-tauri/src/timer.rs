use std::{
    collections::HashSet,
    thread,
    time::{Duration, Instant},
};

use chrono::Local;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

use crate::commands::emit_snapshot;
#[cfg(target_os = "linux")]
use crate::platform::{linux_keyboard_grab, linux_keyboard_ungrab};
#[cfg(target_os = "macos")]
use crate::platform::macos_show_locks;
#[cfg(not(target_os = "windows"))]
use crate::platform::{macos_close_panels, macos_lock_end};
use crate::platform::macos_hide_chrome_sync;
#[cfg(target_os = "windows")]
use crate::platform::windows::{
    windows_current_virtual_desktop_id, windows_is_on_current_virtual_desktop,
    windows_move_to_virtual_desktop,
};
use crate::quote::{current_quote, refresh_online_quote};
use crate::state::{
    build_snapshot, persist_state, record_completed_cycle, refresh_daily_state,
    write_lock_error_log, AppHandle, AppState, Phase, RuntimeState, Settings, SetupCleanupGuard,
    Snapshot, LOCK_PREFIX,
};
use crate::tray::show_main_window;

#[derive(Debug, PartialEq, Eq)]
pub enum TimerAction {
    None,
    Emit,
    EnterBreak,
    ExitBreak,
    RetryBreakLock,
}

#[derive(Debug)]
pub enum LockSetupOutcome {
    Ready,
    Cancelled,
    Failed(tauri::Error),
}

pub fn lock_setup_error(message: impl Into<String>) -> tauri::Error {
    tauri::Error::Io(std::io::Error::other(message.into()))
}

#[cfg(target_os = "windows")]
pub fn close_lock_windows(app: &AppHandle) {
    // Revoke focus-reassertion eligibility before hiding so WindowEvent::Focused(false)
    // triggered by hide() cannot re-show overlays that are being cleaned up.
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        runtime.focus_lock_window = None;
        runtime.focus_reassert_seq = runtime.focus_reassert_seq.wrapping_add(1);
    }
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
pub fn close_lock_windows(app: &AppHandle) {
    #[cfg(target_os = "linux")]
    linux_keyboard_ungrab(app);

    let labels: Vec<String> = app
        .webview_windows()
        .keys()
        .filter(|label| label.starts_with(LOCK_PREFIX))
        .cloned()
        .collect();

    // Window close requests are delivered asynchronously. Remember the exact
    // windows we asked to close instead of using a global boolean that can be
    // reset by the next break before an old request reaches the event loop.
    // Also revoke focus reassertion before closing so Focus(false) cannot race cleanup.
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        runtime.focus_lock_window = None;
        #[cfg(not(target_os = "macos"))]
        {
            runtime.focus_reassert_seq = runtime.focus_reassert_seq.wrapping_add(1);
        }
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

#[cfg(any(not(target_os = "windows"), test))]
pub fn lock_window_label(generation: u64, monitor_index: usize) -> String {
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
pub fn windows_lock_window_label(epoch: u64, monitor_index: usize) -> String {
    if epoch == 0 {
        format!("{LOCK_PREFIX}windows-{monitor_index}")
    } else {
        format!("{LOCK_PREFIX}windows-{epoch}-{monitor_index}")
    }
}

#[cfg(any(target_os = "windows", test))]
pub fn prepare_windows_lock_recovery(
    runtime: &mut RuntimeState,
    labels: impl IntoIterator<Item = String>,
) -> HashSet<String> {
    runtime.lock_window_epoch = runtime.lock_window_epoch.wrapping_add(1);
    runtime.focus_lock_window = None;
    runtime.healthy_lock_windows.clear();
    // Repeating destroy requests can race a Destroyed event and reintroduce a
    // closing marker after the window has already disappeared.
    labels
        .into_iter()
        .filter(|label| runtime.closing_lock_windows.insert(label.clone()))
        .collect()
}

#[cfg(any(target_os = "windows", test))]
pub fn has_unready_windows_lock_windows(
    runtime: &RuntimeState,
    live_labels: impl IntoIterator<Item = String>,
) -> bool {
    live_labels.into_iter().any(|label| {
        label.starts_with(LOCK_PREFIX)
            && !runtime.closing_lock_windows.contains(&label)
            && !runtime.healthy_lock_windows.contains(&label)
    })
}

#[cfg(any(target_os = "windows", test))]
pub fn claim_windows_lock_for_reuse(runtime: &mut RuntimeState, label: &str) -> bool {
    runtime.healthy_lock_windows.remove(label)
}

#[cfg(target_os = "windows")]
fn retire_windows_lock_windows(app: &AppHandle) {
    let windows: Vec<_> = app
        .webview_windows()
        .into_iter()
        .filter(|(label, _)| label.starts_with(LOCK_PREFIX))
        .collect();
    if windows.is_empty() {
        return;
    }
    let to_destroy = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        runtime.focus_reassert_seq = runtime.focus_reassert_seq.wrapping_add(1);
        prepare_windows_lock_recovery(&mut runtime, windows.iter().map(|(label, _)| label.clone()))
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
            state
                .runtime
                .lock()
                .unwrap()
                .closing_lock_windows
                .remove(&label);
        }
    }
}

pub fn reconcile_closing_lock_windows(runtime: &mut RuntimeState, live_labels: &HashSet<String>) {
    // A delayed or missed callback must not leave an absent window marked as
    // closing forever. Keep authorization for windows that still exist.
    runtime
        .closing_lock_windows
        .retain(|label| live_labels.contains(label));
}

#[cfg(not(target_os = "windows"))]
fn active_lock_window_label(generation: u64, monitor_index: usize) -> String {
    lock_window_label(generation, monitor_index)
}

pub fn should_prevent_lock_close(runtime: &RuntimeState, label: &str) -> bool {
    runtime.phase == Phase::Break && !runtime.closing_lock_windows.contains(label)
}

#[cfg(any(not(target_os = "macos"), test))]
pub fn should_reassert_lock_focus(runtime: &RuntimeState, label: &str) -> bool {
    runtime.phase == Phase::Break
        && !runtime.lock_setup_pending
        && !runtime.closing_lock_windows.contains(label)
        && runtime.focus_lock_window.as_deref() == Some(label)
}

#[cfg(any(not(target_os = "macos"), test))]
pub fn update_active_lock_focus(runtime: &mut RuntimeState, label: &str) -> bool {
    if runtime.phase == Phase::Break
        && !runtime.lock_setup_pending
        && !runtime.closing_lock_windows.contains(label)
        && label.starts_with(LOCK_PREFIX)
    {
        runtime.focus_lock_window = Some(label.to_string());
        #[cfg(not(target_os = "macos"))]
        {
            runtime.focus_reassert_seq = runtime.focus_reassert_seq.wrapping_add(1);
        }
        true
    } else {
        false
    }
}

/// Reconciles the tracked active lock overlay against whichever lock overlay
/// actually holds OS focus. Records the focused overlay when one already has
/// focus (e.g., if a secondary display gained focus before setup completed),
/// and returns `true` only when no lock overlay holds focus and `target_label`
/// should be restored.
#[cfg(any(not(target_os = "macos"), test))]
pub fn reconcile_lock_focus(
    runtime: &mut RuntimeState,
    target_label: &str,
    focused_lock_label: Option<&str>,
) -> bool {
    if !should_reassert_lock_focus(runtime, target_label) {
        return false;
    }
    if let Some(focused_label) = focused_lock_label {
        if !runtime.closing_lock_windows.contains(focused_label)
            && focused_label.starts_with(LOCK_PREFIX)
        {
            if focused_label != target_label {
                update_active_lock_focus(runtime, focused_label);
            }
            return false;
        }
    }
    true
}

#[cfg(not(target_os = "macos"))]
fn focused_lock_window_label(app: &AppHandle) -> Option<String> {
    #[cfg(target_os = "windows")]
    if let Some(label) = crate::platform::windows::windows_focused_lock_label(app) {
        return Some(label);
    }
    app.webview_windows()
        .into_iter()
        .filter(|(label, _)| label.starts_with(LOCK_PREFIX))
        .find_map(|(label, window)| window.is_focused().unwrap_or(false).then_some(label))
}

#[cfg(not(target_os = "macos"))]
pub fn reassert_lock_focus_if_needed(app: &AppHandle, target_label: &str, expected_seq: Option<u64>) {
    let handle_for_main = app.clone();
    let target_label = target_label.to_string();
    let _ = app.run_on_main_thread(move || {
        let focused_lock = focused_lock_window_label(&handle_for_main);
        let should_restore = {
            let state = handle_for_main.state::<AppState>();
            let mut runtime = state.runtime.lock().unwrap();
            expected_seq.is_none_or(|seq| runtime.focus_reassert_seq == seq)
                && reconcile_lock_focus(&mut runtime, &target_label, focused_lock.as_deref())
        };
        if !should_restore {
            return;
        }
        if let Some(target_window) = handle_for_main.get_webview_window(&target_label) {
            let result = (|| -> tauri::Result<()> {
                target_window.show()?;
                target_window.set_always_on_top(true)?;
                // On Linux, Alt+Tab can drop the window out of fullscreen;
                // re-assert it so the panel-cover is restored immediately.
                #[cfg(target_os = "linux")]
                target_window.set_fullscreen(true)?;
                target_window.set_focus()?;
                Ok(())
            })();
            if let Err(error) = result {
                eprintln!("failed to restore lock window {target_label}: {error}");
            }
        }
    });
}

pub fn lock_setup_is_current(runtime: &RuntimeState, generation: u64) -> bool {
    runtime.phase == Phase::Break
        && runtime.lock_setup_pending
        && runtime.next_lock_generation == generation
}

fn check_lock_setup_current(app: &AppHandle, lock_generation: u64) -> bool {
    let state = app.state::<AppState>();
    let runtime = state.runtime.lock().unwrap();
    lock_setup_is_current(&runtime, lock_generation)
}

fn sync_lock_windows(
    app: &AppHandle,
    lock_generation: u64,
    monitors: Vec<tauri::Monitor>,
) -> LockSetupOutcome {
    #[cfg(target_os = "windows")]
    {
        let needs_retire = {
            let state = app.state::<AppState>();
            let runtime = state.runtime.lock().unwrap();
            if !lock_setup_is_current(&runtime, lock_generation) {
                return LockSetupOutcome::Cancelled;
            }
            has_unready_windows_lock_windows(&runtime, app.webview_windows().into_keys())
        };
        if needs_retire {
            retire_windows_lock_windows(app);
        }
    }

    let live_labels = app.webview_windows().into_keys().collect();
    let label_generation = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if !lock_setup_is_current(&runtime, lock_generation) {
            return LockSetupOutcome::Cancelled;
        }
        reconcile_closing_lock_windows(&mut runtime, &live_labels);
        runtime.focus_lock_window = None;
        #[cfg(target_os = "windows")]
        {
            runtime.lock_window_epoch
        }
        #[cfg(not(target_os = "windows"))]
        {
            lock_generation
        }
    };
    close_lock_windows(app);

    // On macOS: hide menu bar and dock before any window is created so there is
    // no frame where the system chrome is visible behind the lock windows.
    if let Err(error) = macos_hide_chrome_sync(app) {
        return LockSetupOutcome::Failed(error);
    }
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
                return LockSetupOutcome::Cancelled;
            }
            if runtime.closing_lock_windows.contains(&label) {
                return LockSetupOutcome::Failed(lock_setup_error(format!(
                    "waiting for {label} to be destroyed"
                )));
            }
        }
        let window = if let Some(existing) = app.get_webview_window(&label) {
            #[cfg(target_os = "windows")]
            {
                // Invalidate this reused window's health marker as soon as setup
                // selects it, so cancelling before every display finishes setup
                // cannot leave an unverified WebView2 marked healthy for next time.
                let state = app.state::<AppState>();
                let mut runtime = state.runtime.lock().unwrap();
                if !claim_windows_lock_for_reuse(&mut runtime, &label) {
                    return LockSetupOutcome::Failed(lock_setup_error(format!(
                        "lock window {label} is not confirmed ready for reuse"
                    )));
                }
            }
            existing
        } else {
            let window = match WebviewWindowBuilder::new(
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
            {
                Ok(window) => window,
                Err(error) => {
                    return LockSetupOutcome::Failed(lock_setup_error(format!(
                        "failed to create {label}: {error}"
                    )));
                }
            };
            #[cfg(target_os = "windows")]
            if let Err(error) = window.with_webview(|webview| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
                use windows::core::Interface;

                // WebView2 can process refresh shortcuts before the page sees them.
                let result = webview
                    .controller()
                    .CoreWebView2()
                    .and_then(|webview| webview.Settings())
                    .and_then(|settings| settings.cast::<ICoreWebView2Settings3>())
                    .and_then(|settings| settings.SetAreBrowserAcceleratorKeysEnabled(false));
                if let Err(error) = result {
                    eprintln!("failed to disable lock window browser shortcuts: {error}");
                }
            }) {
                return LockSetupOutcome::Failed(error);
            }
            window
        };

        // Correct with exact physical-pixel values: avoids 1-2px rounding errors
        // caused by dividing physical coords by a fractional scale factor, which
        // on Windows dual-monitor setups with mismatched DPI causes edge flicker.
        if let Err(error) = window.set_size(*size) {
            return LockSetupOutcome::Failed(lock_setup_error(format!(
                "failed to resize {label}: {error}"
            )));
        }
        if let Err(error) = window.set_position(*position) {
            return LockSetupOutcome::Failed(lock_setup_error(format!(
                "failed to position {label}: {error}"
            )));
        }

        // Tauri does not implement visible_on_all_workspaces on Windows. Move
        // each persistent WebView2 window to the desktop that is active now.
        #[cfg(target_os = "windows")]
        match windows_is_on_current_virtual_desktop(&window) {
            Ok(true) => {}
            Ok(false) => {
                let desktop_id = match current_virtual_desktop {
                    Some(desktop_id) => desktop_id,
                    None => match windows_current_virtual_desktop_id() {
                        Ok(desktop_id) => {
                            current_virtual_desktop = Some(desktop_id);
                            desktop_id
                        }
                        Err(error) => return LockSetupOutcome::Failed(error),
                    },
                };
                if let Err(error) = windows_move_to_virtual_desktop(&window, &desktop_id) {
                    return LockSetupOutcome::Failed(error);
                }
            }
            Err(error) => return LockSetupOutcome::Failed(error),
        }

        // tao applies these operations asynchronously on macOS. Do not move
        // the WebView into its NSPanel until the source NSWindow has the final
        // monitor frame, otherwise the panel permanently inherits the 1x1
        // bootstrap frame while tao later resizes only the hidden old window.
        #[cfg(target_os = "macos")]
        for _ in 0..50 {
            let size_ready = window
                .outer_size()
                .map(|actual| actual == *size)
                .unwrap_or(false);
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
            if let Err(error) = window.set_always_on_top(true) {
                return LockSetupOutcome::Failed(error);
            }
            if let Err(error) = window.show() {
                return LockSetupOutcome::Failed(error);
            }
            if let Err(error) = window.unminimize() {
                return LockSetupOutcome::Failed(error);
            }
            // On Linux, _NET_WM_STATE_ABOVE is not enough to cover dock/panel windows
            // (_NET_WM_WINDOW_TYPE_DOCK). Setting fullscreen triggers
            // _NET_WM_STATE_FULLSCREEN which X11/Mutter places above all panels.
            #[cfg(target_os = "linux")]
            if let Err(error) = window.set_fullscreen(true) {
                return LockSetupOutcome::Failed(error);
            }

            // Getter requests are processed after the show/topmost requests, so
            // they also verify that an asynchronously reused window became live.
            match window.is_visible() {
                Ok(true) => {}
                Ok(false) => {
                    return LockSetupOutcome::Failed(lock_setup_error(format!(
                        "lock window {label} did not become visible"
                    )));
                }
                Err(error) => return LockSetupOutcome::Failed(error),
            }
            match window.is_always_on_top() {
                Ok(true) => {}
                Ok(false) => {
                    return LockSetupOutcome::Failed(lock_setup_error(format!(
                        "lock window {label} did not become topmost"
                    )));
                }
                Err(error) => return LockSetupOutcome::Failed(error),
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
                return LockSetupOutcome::Cancelled;
            }
            labels
                .iter()
                .all(|label| runtime.ready_lock_windows.contains(label))
        };
        if ready {
            break;
        }
        if Instant::now() >= deadline {
            return LockSetupOutcome::Failed(lock_setup_error(format!(
                "lock page readiness timed out: {}",
                labels.join(", ")
            )));
        }
        for label in &labels {
            if let Some(window) = app.get_webview_window(label) {
                if let Err(error) =
                    window.eval(format!("window.__focusLockReady?.({lock_generation})"))
                {
                    return LockSetupOutcome::Failed(lock_setup_error(format!(
                        "failed to probe {label}: {error}"
                    )));
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    let focus_label = labels.first().cloned();
    {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if !lock_setup_is_current(&runtime, lock_generation) {
            return LockSetupOutcome::Cancelled;
        }
        runtime.focus_lock_window = focus_label.clone();
    }

    // Only one window can own keyboard focus. Let the first monitor's lock
    // window claim it after every display overlay is already visible.
    #[cfg(not(target_os = "macos"))]
    if let Some(label) = focus_label {
        let Some(window) = app.get_webview_window(&label) else {
            return LockSetupOutcome::Failed(lock_setup_error(format!(
                "focus lock window {label} disappeared during setup"
            )));
        };
        if let Err(error) = window.set_focus() {
            return LockSetupOutcome::Failed(error);
        }
    }

    // On macOS: configure NSWindow level + show all windows in one main-thread
    // dispatch so no intermediate state is visible.
    #[cfg(target_os = "macos")]
    if let Err(error) = macos_show_locks(app, lock_generation, labels) {
        if !check_lock_setup_current(app, lock_generation) {
            return LockSetupOutcome::Cancelled;
        }
        return LockSetupOutcome::Failed(error);
    }

    // On Linux/X11 grab the keyboard after all lock windows are visible so
    // Alt+Tab and other WM shortcuts are intercepted before reaching the WM.
    #[cfg(target_os = "linux")]
    {
        if !check_lock_setup_current(app, lock_generation) {
            return LockSetupOutcome::Cancelled;
        }
        linux_keyboard_grab(app);
    }

    if !check_lock_setup_current(app, lock_generation) {
        return LockSetupOutcome::Cancelled;
    }

    setup_guard.commit();
    LockSetupOutcome::Ready
}

pub fn start_focus_runtime(runtime: &mut RuntimeState, focus_minutes: u64) {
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

pub fn finish_break_runtime(runtime: &mut RuntimeState, settings: &Settings, early: bool) -> bool {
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

pub fn reset_to_idle(runtime: &mut RuntimeState) {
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

pub fn cancel_round_runtime(runtime: &mut RuntimeState, settings: &Settings) -> bool {
    if runtime.phase == Phase::Idle || (runtime.phase == Phase::Break && settings.force_break) {
        return false;
    }
    reset_to_idle(runtime);
    true
}

pub fn transition_to_break(app: &AppHandle) {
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
        runtime.remaining_seconds = persistent.settings.break_minutes.clamp(1, 60) * 60;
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

pub fn complete_lock_setup_attempt(runtime: &mut RuntimeState, succeeded: bool) {
    if runtime.phase == Phase::Break && runtime.lock_setup_pending {
        runtime.lock_setup_pending = !succeeded;
        // Failed setup must not consume rest time. Start the full countdown
        // only once the overlays are ready, and space retries five seconds apart.
        runtime.last_tick = Instant::now();
    }
}

pub fn record_lock_failure(runtime: &mut RuntimeState, error: String) -> bool {
    runtime.lock_setup_failures += 1;
    runtime.lock_setup_error = Some(error);
    if runtime.lock_setup_failures < 3 {
        return false;
    }
    runtime.phase = Phase::Idle;
    runtime.lock_setup_pending = false;
    runtime.remaining_seconds = 0;
    runtime.total_seconds = 0;
    runtime.paused = false;
    runtime.focus_lock_window = None;
    true
}

pub fn finish_lock_setup(
    runtime: &mut RuntimeState,
    generation: u64,
    result: Result<(), String>,
) -> Option<bool> {
    if !lock_setup_is_current(runtime, generation) {
        return None;
    }
    complete_lock_setup_attempt(runtime, result.is_ok());
    Some(match result {
        Ok(()) => {
            runtime.lock_setup_error = None;
            false
        }
        Err(error) => record_lock_failure(runtime, error),
    })
}

pub fn defer_lock_setup_for_missing_displays(
    runtime: &mut RuntimeState,
    generation: u64,
    now: Instant,
) {
    if !lock_setup_is_current(runtime, generation) {
        return;
    }
    // Display enumeration can be empty while the machine is asleep or displays
    // are reconnecting. Wait without exhausting the WebView failure budget or
    // consuming rest time; the timer will check again in five seconds.
    runtime.lock_setup_error = Some("Waiting for displays to become available".to_string());
    runtime.last_tick = now;
}

pub fn try_setup_break_lock(app: &AppHandle) {
    let generation = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        if runtime.phase != Phase::Break || !runtime.lock_setup_pending {
            return;
        }
        runtime.next_lock_generation = runtime.next_lock_generation.wrapping_add(1);
        runtime.ready_lock_windows.clear();
        runtime.next_lock_generation
    };
    let outcome = match app.available_monitors() {
        Ok(monitors) if monitors.is_empty() => {
            let state = app.state::<AppState>();
            let mut runtime = state.runtime.lock().unwrap();
            defer_lock_setup_for_missing_displays(&mut runtime, generation, Instant::now());
            return;
        }
        Ok(monitors) => sync_lock_windows(app, generation, monitors),
        Err(error) => LockSetupOutcome::Failed(error),
    };

    let result = match outcome {
        LockSetupOutcome::Ready => Ok(()),
        LockSetupOutcome::Cancelled => {
            // Setup was superseded by user cancellation or another transition.
            // SetupCleanupGuard already hid/closed windows opened during this attempt;
            // avoid logging false errors. On Windows, retire any lock window that
            // did not confirm readiness so the next break never reuses a stuck WebView2.
            #[cfg(target_os = "windows")]
            {
                let needs_retire = {
                    let state = app.state::<AppState>();
                    let runtime = state.runtime.lock().unwrap();
                    has_unready_windows_lock_windows(
                        &runtime,
                        app.webview_windows().into_keys(),
                    )
                };
                if needs_retire {
                    retire_windows_lock_windows(app);
                }
            }
            return;
        }
        LockSetupOutcome::Failed(error) => {
            let message = format!(
                "{}: break lock attempt {generation}: {error}\n",
                Local::now().to_rfc3339()
            );
            eprintln!("{message}");
            if let Ok(dir) = app.path().app_config_dir() {
                let _ = write_lock_error_log(&dir, &message);
            }
            // Retire unhealthy WebViews on real failure. A later round must not
            // reuse one whose initialization or desktop operations failed.
            #[cfg(target_os = "windows")]
            retire_windows_lock_windows(app);
            Err(error.to_string())
        }
    };

    let (exhausted, ready_focus_label) = {
        let state = app.state::<AppState>();
        let mut runtime = state.runtime.lock().unwrap();
        let succeeded = result.is_ok();
        let exhausted = finish_lock_setup(&mut runtime, generation, result);
        let ready_focus = if succeeded && exhausted == Some(false) {
            runtime.focus_lock_window.clone()
        } else {
            None
        };
        (exhausted, ready_focus)
    };
    if exhausted != Some(false) {
        close_lock_windows(app);
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(label) = ready_focus_label {
        // Focus could have slipped away between set_focus() and lock_setup_pending
        // flipping to false (for example while Linux waited on keyboard grab).
        reassert_lock_focus_if_needed(app, &label, None);
    }
    #[cfg(target_os = "macos")]
    let _ = ready_focus_label;
    if exhausted == Some(true) {
        show_main_window(app);
    }
}

pub fn exit_break(app: &AppHandle, early: bool) -> Snapshot {
    let transitioned = {
        let state = app.state::<AppState>();
        let persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        finish_break_runtime(&mut runtime, &persistent.settings, early)
    };
    if !transitioned {
        return build_snapshot(app);
    }

    close_lock_windows(app);
    emit_snapshot(app)
}

pub fn cancel_round(app: &AppHandle) -> Snapshot {
    let transitioned = {
        let state = app.state::<AppState>();
        let persistent = state.persistent.lock().unwrap();
        let mut runtime = state.runtime.lock().unwrap();
        cancel_round_runtime(&mut runtime, &persistent.settings)
    };
    if !transitioned {
        return build_snapshot(app);
    }
    close_lock_windows(app);
    emit_snapshot(app)
}

pub fn advance_runtime(runtime: &mut RuntimeState, now: Instant) -> TimerAction {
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

pub fn tick_runtime(app: &AppHandle) {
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
        TimerAction::None if day_changed => {
            emit_snapshot(app);
        }
        TimerAction::None => {}
        TimerAction::Emit => {
            emit_snapshot(app);
        }
        TimerAction::EnterBreak => transition_to_break(app),
        TimerAction::ExitBreak => {
            exit_break(app, false);
        }
        TimerAction::RetryBreakLock => {
            try_setup_break_lock(app);
            emit_snapshot(app);
        }
    }
}
