# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Development (hot-reload)
npm run dev

# Production build
npm run build

# Rust unit tests
cd src-tauri && cargo test
```

The frontend (`src/`) is served directly with no build step — changes to HTML/CSS/JS are reflected immediately in dev mode.

## Architecture

Focus Lock is a Tauri desktop app: a Pomodoro timer that locks all displays during breaks by covering them with full-screen windows showing tasks, quotes, and reminders.

**Frontend** (`src/`) — plain JS (ES modules), no framework, no TypeScript:
- `index.html` — single page with two views: main timer UI and break lock screen
- `app.js` calls Rust via `window.__TAURI__.core.invoke()` and listens for `pomodoro://state` and `system-mute://changed` events.

**Backend** (`src-tauri/src/main.rs`) contains the Rust application logic and unit tests.
- `PersistentState` — serialized to JSON in the OS app config dir; holds settings, tasks, quote cache, completed cycle count; auto-resets daily state when the date changes
- `RuntimeState` — in-memory; holds current phase (`Idle`/`Focus`/`Break`), remaining seconds, pause flag, and current quote
- Background timer thread ticks every second, transitions phases, and emits `pomodoro://state` events to the frontend
- Break lock shows a borderless overlay per display. macOS hosts the WebViews in native panels. Windows hides and reuses healthy overlays between rounds.
- `TrayIconBuilder::with_id("main-tray")` builds the tray. The menu updates as state changes. Quit requests Tauri shutdown, and `RunEvent::Exit` cleans up the lock overlays.

**Tauri commands exposed to the frontend:**
`get_snapshot`, `lock_window_ready`, `start_pomodoro`, `pause_pomodoro`, `resume_pomodoro`, `cancel_pomodoro`, `set_today_tasks`, `set_task_status`, `get_settings`, `save_settings`, `set_language`, `exit_break_lock`, `get_system_mute`, `set_system_mute`

**Quotes** come from `hitokoto.cn` with a 24-hour cache in `PersistentState` and built-in fallback text.

**Tauri config** (`src-tauri/tauri.conf.json`) sets the main window and its minimum size to 370×600. `src-tauri/capabilities/default.json` grants `core:default` and `shell:allow-open`. The CSP is disabled. `Cargo.toml` enables the `tray-icon` and `image-png` features.
