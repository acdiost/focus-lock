import { formatQuote, normalizeQuote } from "./quote.js";

const tauri = window.__TAURI__;

if (!tauri) {
  throw new Error("Tauri API is not available. Ensure withGlobalTauri is enabled.");
}

const { invoke } = tauri.core;
const { listen } = tauri.event;
const { open: shellOpen } = tauri.shell;

// ── i18n ──────────────────────────────────────────────────────────────────────

const STRINGS = {
  zh: {
    appDesc: "番茄时钟 · 休息锁定",
    aboutBtn: "关于",
    langToggle: "EN",
    startBtn: "开始番茄",
    pauseBtn: "暂停",
    resumeBtn: "继续",
    cancelBtn: "取消",
    phaseIdle: "待机",
    phaseFocus: "专注中",
    phaseBreak: "休息锁定",
    statusIdle: "准备开始新的专注轮次",
    statusFocus: "当前是工作阶段，不会锁定屏幕。",
    statusPaused: "已暂停，准备继续专注。",
    statusBreak: "休息阶段已开始，所有屏幕都处于锁定覆盖状态。",
    statusLockPending: "正在恢复休息锁屏，将自动重试；显示成功后开始休息计时。",
    cyclesText: (n) => `今日完成 ${n} 轮`,
    quoteFallback: "“专注一点，世界会安静一些。”",
    settingsHeading: "偏好设置",
    settingsDesc: "调整休息行为与启动偏好。",
    durationLabel: "计时节奏",
    focusShortLabel: "专注",
    breakShortLabel: "休息",
    minuteUnit: "分",
    toggleOnlineQuote: "启用在线一言刷新",
    toggleAutoRestart: "休息结束后自动开始下一轮",
    toggleForceBreak: "强制休息（不可提前结束）",
    toggleLaunchOnLogin: "开机自动启动",
    saveSettingsBtn: "保存设置",
    tasksHeading: "今日重要事项",
    tasksDesc: "最多 3 件，跨天自动清空。",
    taskPlaceholder: (i) => `事项 ${i + 1}`,
    saveTasksBtn: "保存事项",
    quoteLabel: "当前一言",
    closeSettings: "关闭设置",
    closeAbout: "关闭关于",
    aboutVersionPrefix: "版本",
    aboutDesc: "番茄时钟 + 休息强制锁定\n工作时专注，休息时强制离开屏幕。",
    aboutGithub: "在 GitHub 上查看源码",
    lockTag: "放松时间",
    lockStatus: "离开桌面。喝水，站起来，等休息结束。",
    lockTasksHeading: "今日重要事项",
    lockQuoteHeading: "一言",
    lockFallbackTask: "休息结束后，回来处理今天最重要的一件事。",
    muteMediaBtn: "静音",
    unmuteMediaBtn: "恢复声音",
    darkModeBtn: "暗色模式",
    lightModeBtn: "亮色模式",
    endBreakBtn: "提前结束休息",
    waterReminder: "现在去喝一杯水，让眼睛离开屏幕。",
    standReminder: "站起来活动一下，肩颈和腿部都需要切换姿势。",
    toggleStatus: "切换状态",
    errSaveSettings: (e) => `保存设置失败：${e}`,
    errSaveTasks: (e) => `保存事项失败：${e}`,
    errStart: (e) => `启动失败：${e}`,
    errOp: (e) => `操作失败：${e}`,
    errInit: (e) => `初始化失败：${e}`,
    stateRecovered: (details, backup) => `状态文件已损坏，已加载默认设置。原文件保存在 ${backup}。${details}`,
    stateUnavailable: (details) => `无法加载状态文件，已显示默认设置。本次运行无法保存数据。${details}`,
    launchAtLoginError: (details) => `无法更新开机自动启动。可在偏好设置中重试。${details}`,
  },
  en: {
    appDesc: "Pomodoro · Break Lock",
    aboutBtn: "About",
    langToggle: "中文",
    startBtn: "Start",
    pauseBtn: "Pause",
    resumeBtn: "Resume",
    cancelBtn: "Cancel",
    phaseIdle: "Idle",
    phaseFocus: "Focusing",
    phaseBreak: "Break",
    statusIdle: "Ready to start a new focus session.",
    statusFocus: "Focus session in progress.",
    statusPaused: "Paused — ready to resume.",
    statusBreak: "Break started. All screens are locked.",
    statusLockPending: "Restoring break screens. Retrying automatically; the break timer starts once ready.",
    cyclesText: (n) => `Today: ${n} round${n !== 1 ? "s" : ""}`,
    quoteFallback: '"Focus a little, and the world quiets down."',
    settingsHeading: "Preferences",
    settingsDesc: "Adjust break behavior and startup preferences.",
    durationLabel: "Timer durations",
    focusShortLabel: "Focus",
    breakShortLabel: "Break",
    minuteUnit: "min",
    toggleOnlineQuote: "Enable online quote refresh",
    toggleAutoRestart: "Auto-start next round after break",
    toggleForceBreak: "Force break (no early exit)",
    toggleLaunchOnLogin: "Launch on login",
    saveSettingsBtn: "Save Settings",
    tasksHeading: "Today's Focus",
    tasksDesc: "Up to 3 tasks. Auto-cleared each day.",
    taskPlaceholder: (i) => `Task ${i + 1}`,
    saveTasksBtn: "Save Tasks",
    quoteLabel: "Quote",
    closeSettings: "Close settings",
    closeAbout: "Close about",
    aboutVersionPrefix: "Version",
    aboutDesc:
      "Pomodoro timer + forced break lock\nStay focused at work, step away during breaks.",
    aboutGithub: "View source on GitHub",
    lockTag: "Break Time",
    lockStatus: "Step away. Drink water, stand up, wait for the break to end.",
    lockTasksHeading: "Today's Focus",
    lockQuoteHeading: "Quote",
    lockFallbackTask: "When the break ends, come back and tackle the most important thing.",
    muteMediaBtn: "Mute",
    unmuteMediaBtn: "Restore Sound",
    darkModeBtn: "Dark Mode",
    lightModeBtn: "Light Mode",
    endBreakBtn: "End Break Early",
    waterReminder: "Drink a glass of water and look away from the screen.",
    standReminder: "Stand up and move — your neck, shoulders and legs need a reset.",
    toggleStatus: "Toggle status",
    errSaveSettings: (e) => `Failed to save settings: ${e}`,
    errSaveTasks: (e) => `Failed to save tasks: ${e}`,
    errStart: (e) => `Failed to start: ${e}`,
    errOp: (e) => `Operation failed: ${e}`,
    errInit: (e) => `Initialization failed: ${e}`,
    stateRecovered: (details, backup) => `The state file is damaged. Defaults were loaded. The original was saved to ${backup}. ${details}`,
    stateUnavailable: (details) => `The state file could not be loaded. Defaults are shown. Saving is unavailable for this session. ${details}`,
    launchAtLoginError: (details) => `Could not update launch at login. Retry in Preferences. ${details}`,
  },
};

// ── State ──────────────────────────────────────────────────────────────────────

const state = {
  snapshot: null,
  reminderIndex: 0,
  reminderTimer: null,
  lang: "zh",
  appVersion: "",
  systemMuted: null,
  mutePending: false,
  muteError: null,
  darkMode: false,
};

let T = STRINGS.zh;

// Dirty flags: when set, applySettings / applyTasks skip overwriting the form
// so edits-in-progress are not stomped by the per-second state push.
let durationDirty = false;
let preferencesDirty = false;
let durationRevision = 0;
let preferencesRevision = 0;
let tasksDirty = false;
let settingsSavedBeforeClose = false;
let muteRevision = 0;
let lastRenderedLockTasksKey = "";

// ── Elements ───────────────────────────────────────────────────────────────────

const els = {
  appShell: document.querySelector("#app-shell"),
  lockShell: document.querySelector("#lock-shell"),
  langBtn: document.querySelector("#lang-btn"),
  settingsBtn: document.querySelector("#settings-btn"),
  settingsDialog: document.querySelector("#settings-dialog"),
  settingsClose: document.querySelector("#settings-close"),
  settingsError: document.querySelector("#settings-error"),
  stateLoadWarning: document.querySelector("#state-load-warning"),
  launchAtLoginError: document.querySelector("#launch-at-login-error"),
  actionError: document.querySelector("#action-error"),
  phasePill: document.querySelector("#phase-pill"),
  cycleText: document.querySelector("#cycle-text"),
  countdown: document.querySelector("#countdown"),
  statusText: document.querySelector("#status-text"),
  quoteCard: document.querySelector("#quote-card"),
  quoteAuthor: document.querySelector("#quote-author"),
  focusMinutes: document.querySelector("#focus-minutes"),
  breakMinutes: document.querySelector("#break-minutes"),
  onlineQuote: document.querySelector("#online-quote"),
  autoRestart: document.querySelector("#auto-restart"),
  forceBreak: document.querySelector("#force-break"),
  launchOnLogin: document.querySelector("#launch-on-login"),
  endBreakBtn: document.querySelector("#end-break-btn"),
  taskInputs: [0, 1, 2].map((index) => document.querySelector(`#task-${index}`)),
  statusBtns: [0, 1, 2].map((index) =>
    document.querySelector(`.status-btn[data-index="${index}"]`)
  ),
  startBtn: document.querySelector("#start-btn"),
  pauseBtn: document.querySelector("#pause-btn"),
  resumeBtn: document.querySelector("#resume-btn"),
  cancelBtn: document.querySelector("#cancel-btn"),
  saveSettingsBtn: document.querySelector("#save-settings-btn"),
  saveTasksBtn: document.querySelector("#save-tasks-btn"),
  lockTime: document.querySelector("#lock-time"),
  lockDate: document.querySelector("#lock-date"),
  lockCountdown: document.querySelector("#lock-countdown"),
  lockStatus: document.querySelector("#lock-status"),
  lockTasks: document.querySelector("#lock-tasks"),
  lockQuote: document.querySelector("#lock-quote"),
  lockReminder: document.querySelector("#lock-reminder"),
  muteMediaBtn: document.querySelector("#mute-media-btn"),
  muteError: document.querySelector("#mute-error"),
  darkModeBtn: document.querySelector("#dark-mode-btn"),
};

const isLockView = window.location.hash.startsWith("#lock");
const LOCK_THEME_KEY = "focus-lock-lock-theme";

// ── i18n helpers ───────────────────────────────────────────────────────────────

function effectiveLang(snapshot) {
  const configured = snapshot?.settings?.language;
  if (configured === "en" || configured === "zh") return configured;
  if (snapshot?.effectiveLanguage === "en" || snapshot?.effectiveLanguage === "zh") {
    return snapshot.effectiveLanguage;
  }
  return navigator.language.startsWith("zh") ? "zh" : "en";
}

function localeTag(lang = state.lang) {
  return lang === "en" ? "en-US" : "zh-CN";
}

function updateLockClock() {
  if (!isLockView || !els.lockTime || !els.lockDate) return;
  const now = new Date();
  const locale = localeTag();
  els.lockTime.textContent = now.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" });
  els.lockDate.textContent = now.toLocaleDateString(locale, {
    year: "numeric",
    month: "long",
    day: "numeric",
    weekday: "long",
  });
}

function showActionError(message) {
  if (!els.actionError) return;
  els.actionError.textContent = message;
  els.actionError.hidden = false;
}

function clearActionError() {
  if (!els.actionError) return;
  els.actionError.textContent = "";
  els.actionError.hidden = true;
}

function setLang(lang) {
  state.lang = lang;
  T = STRINGS[lang] || STRINGS.zh;
  document.documentElement.lang = lang === "en" ? "en" : "zh-CN";
  applyI18n();
  if (isLockView) updateLockClock();
}

function applyI18n() {
  document.querySelectorAll("[data-i18n]").forEach((el) => {
    const val = T[el.dataset.i18n];
    if (val !== undefined) el.textContent = val;
  });
  document.querySelectorAll("[data-i18n-title]").forEach((el) => {
    const val = T[el.dataset.i18nTitle];
    if (val !== undefined) el.title = val;
  });
  document.querySelectorAll("[data-i18n-aria-label]").forEach((el) => {
    const val = T[el.dataset.i18nAriaLabel];
    if (val !== undefined) el.setAttribute("aria-label", val);
  });
  const versionEl = document.querySelector(".about-version");
  if (versionEl && state.appVersion) {
    versionEl.textContent = `${T.aboutVersionPrefix} ${state.appVersion}`;
  }
  if (isLockView) updateMuteUi();
  updateDarkModeUi();
  if (!isLockView && els.taskInputs[0]) {
    els.taskInputs.forEach((input, i) => {
      input.placeholder = T.taskPlaceholder(i);
    });
  }
}

function updateMuteUi() {
  if (!els.muteMediaBtn) return;
  els.muteMediaBtn.textContent = state.systemMuted ? T.unmuteMediaBtn : T.muteMediaBtn;
  els.muteMediaBtn.setAttribute("aria-pressed", String(state.systemMuted === true));
  els.muteMediaBtn.setAttribute("aria-busy", String(state.mutePending));
  els.muteMediaBtn.disabled = state.mutePending || (state.systemMuted === null && state.muteError === null);
  els.muteError.textContent = state.muteError === null ? "" : T.errOp(state.muteError);
  els.muteError.hidden = state.muteError === null;
}

async function syncSystemMute(toggle = false) {
  if (state.mutePending) return;
  const retrying = state.muteError !== null;
  state.mutePending = true;
  state.muteError = null;
  const revision = muteRevision;
  updateMuteUi();
  try {
    if (!toggle || retrying || state.systemMuted === null) {
      const muted = await invoke("get_system_mute");
      if (revision === muteRevision) state.systemMuted = muted;
    }
    if (toggle) await invoke("set_system_mute", { muted: !state.systemMuted });
  } catch (err) {
    state.muteError = String(err);
  } finally {
    state.mutePending = false;
    updateMuteUi();
  }
}

function updateDarkModeUi() {
  els.lockShell.dataset.theme = state.darkMode ? "dark" : "light";
  els.darkModeBtn.textContent = state.darkMode ? T.lightModeBtn : T.darkModeBtn;
  els.darkModeBtn.setAttribute("aria-pressed", String(state.darkMode));
}

function loadLockTheme() {
  try {
    state.darkMode = localStorage.getItem(LOCK_THEME_KEY) === "dark";
  } catch (_) {
    // Keep the toggle usable when browser storage is unavailable.
  }
  updateDarkModeUi();
}

// ── Formatters ─────────────────────────────────────────────────────────────────

function formatDuration(totalSeconds) {
  const mins = Math.floor(totalSeconds / 60);
  const secs = totalSeconds % 60;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

function phaseLabel(phase) {
  if (phase === "focus") return T.phaseFocus;
  if (phase === "break") return T.phaseBreak;
  return T.phaseIdle;
}

function statusCopy(snapshot) {
  if (snapshot.lockSetupError && snapshot.phase === "idle") {
    return state.lang === "en"
      ? `Break screen failed after 3 attempts. Please start again. Error: ${snapshot.lockSetupError}`
      : `休息锁屏连续 3 次失败，已停止本轮，请重新开始。错误：${snapshot.lockSetupError}`;
  }
  if (snapshot.phase === "focus") {
    return snapshot.paused ? T.statusPaused : T.statusFocus;
  }
  if (snapshot.phase === "break") {
    if (!snapshot.lockSetupPending) return T.statusBreak;
    return snapshot.lockSetupError
      ? `${T.statusLockPending} (${snapshot.lockSetupError})`
      : T.statusLockPending;
  }
  return T.statusIdle;
}

function quoteCopy(quote) {
  return formatQuote(quote, T.quoteFallback);
}

function reminderPool() {
  return [T.waterReminder, T.standReminder];
}

// ── Render ─────────────────────────────────────────────────────────────────────

function applySettings(snapshot) {
  if (!durationDirty) {
    els.focusMinutes.value = snapshot.settings.focusMinutes;
    els.breakMinutes.value = snapshot.settings.breakMinutes;
  }
  if (preferencesDirty) return;
  applyPreferenceInputs(snapshot);
}

function applyPreferenceInputs(snapshot) {
  els.onlineQuote.checked = snapshot.settings.enableOnlineQuote;
  els.autoRestart.checked = snapshot.settings.autoRestart;
  els.forceBreak.checked = snapshot.settings.forceBreak;
  els.launchOnLogin.checked = snapshot.settings.launchOnLogin;
}

const STATUS_CYCLE = { none: "doing", doing: "done", done: "none" };
const STATUS_ICON = { none: "○", doing: "◑", done: "✓" };

function applyTasks(snapshot) {
  if (!tasksDirty) {
    els.taskInputs.forEach((input, i) => {
      input.value = snapshot.todayTasks[i] ?? "";
    });
  }
  els.statusBtns.forEach((btn, i) => {
    const savedText = (snapshot.todayTasks[i] ?? "").trim();
    const isSaved = savedText !== "" && els.taskInputs[i].value.trim() === savedText;
    const status = isSaved ? (snapshot.taskStatuses?.[i] ?? "none") : "none";
    btn.dataset.status = status;
    btn.textContent = STATUS_ICON[status] ?? "○";
    btn.disabled = !isSaved;
    btn.closest(".task-item")?.setAttribute("data-status", status);
  });
}

function renderMain(snapshot) {
  els.phasePill.textContent = phaseLabel(snapshot.phase);
  els.cycleText.textContent = T.cyclesText(snapshot.completedCycles);
  const seconds = snapshot.phase === "idle"
    ? snapshot.settings.focusMinutes * 60
    : snapshot.remainingSeconds;
  els.countdown.textContent = formatDuration(seconds);
  els.statusText.textContent = statusCopy(snapshot);
  const quote = normalizeQuote(snapshot.quote);
  els.quoteCard.textContent = quote ? formatQuote({ text: quote.text }, T.quoteFallback) : T.quoteFallback;
  els.quoteAuthor.textContent = quote?.author ? `— ${quote.author}` : "";

  els.startBtn.disabled = snapshot.phase !== "idle";
  els.pauseBtn.disabled = snapshot.phase !== "focus" || snapshot.paused;
  els.resumeBtn.disabled = snapshot.phase !== "focus" || !snapshot.paused;
  els.cancelBtn.disabled = snapshot.phase === "idle" || (snapshot.phase === "break" && snapshot.settings.forceBreak);
}

function renderLock(snapshot) {
  if (snapshot.phase !== "break") return;
  const reminders = reminderPool();
  els.lockCountdown.textContent = formatDuration(snapshot.remainingSeconds);
  els.lockStatus.textContent = snapshot.lockSetupPending ? T.statusLockPending : T.lockStatus;
  els.lockQuote.textContent = quoteCopy(snapshot.quote);
  const rawTasks = snapshot.todayTasks || [];
  const rawStatuses = snapshot.taskStatuses || [];
  const filled = rawTasks
    .map((text, i) => ({ text, status: rawStatuses[i] ?? "none" }))
    .filter((t) => t.text.trim());
  const items = filled.length ? filled : [{ text: T.lockFallbackTask, status: "none" }];
  const tasksKey = JSON.stringify([state.lang, items]);
  if (tasksKey !== lastRenderedLockTasksKey) {
    lastRenderedLockTasksKey = tasksKey;
    els.lockTasks.innerHTML = "";
    items.forEach(({ text, status }) => {
      const li = document.createElement("li");
      li.textContent = text;
      li.dataset.status = status;
      els.lockTasks.appendChild(li);
    });
  }
  els.lockReminder.textContent = reminders[state.reminderIndex % reminders.length];
  els.endBreakBtn.hidden = snapshot.settings.forceBreak !== false;
}

function renderStartupWarnings(snapshot) {
  const warning = snapshot.stateLoadWarning;
  const stateMessage = warning?.backupPath
    ? T.stateRecovered(warning.details, warning.backupPath)
    : warning ? T.stateUnavailable(warning.details) : "";
  const launchMessage = snapshot.launchAtLoginError ? T.launchAtLoginError(snapshot.launchAtLoginError) : "";
  for (const [element, message] of [[els.stateLoadWarning, stateMessage], [els.launchAtLoginError, launchMessage]]) {
    if (element.textContent !== message) element.textContent = message;
    element.hidden = !message;
  }
}

function renderContent(snapshot) {
  if (!isLockView) {
    applySettings(snapshot);
    applyTasks(snapshot);
    renderMain(snapshot);
    renderStartupWarnings(snapshot);
  } else {
    renderLock(snapshot);
  }
}

function render(snapshot) {
  if (state.snapshot && snapshot.revision < state.snapshot.revision) return;
  const previousDate = state.snapshot?.todayDate;
  if (previousDate && snapshot.todayDate && previousDate !== snapshot.todayDate) {
    // A new business day must replace even unsaved values left in the inputs;
    // otherwise the dirty-edit guard would keep yesterday's tasks on screen.
    tasksDirty = false;
  }
  state.snapshot = snapshot;
  const lang = effectiveLang(snapshot);
  if (state.lang !== lang) setLang(lang);
  renderContent(snapshot);
}

// ── Data ───────────────────────────────────────────────────────────────────────

async function loadSnapshot() {
  const snapshot = await invoke("get_snapshot");
  render(snapshot);
}

async function saveSettings({ durationRevisionAtStart, preferencesRevisionAtStart } = {}) {
  if (!state.snapshot) return false;
  els.settingsError.hidden = true;
  clearActionError();
  try {
    const settings = {
      ...readTimerDurations(),
      enableOnlineQuote: els.onlineQuote.checked,
      autoRestart: els.autoRestart.checked,
      forceBreak: els.forceBreak.checked,
      launchOnLogin: els.launchOnLogin.checked,
    };
    await invoke("save_settings", { settings, syncLaunchOnLogin: preferencesRevisionAtStart !== undefined });
    if (durationRevisionAtStart === durationRevision) durationDirty = false;
    if (preferencesRevisionAtStart === preferencesRevision) preferencesDirty = false;
    return true;
  } catch (err) {
    if (els.settingsDialog.open) {
      els.settingsError.textContent = T.errSaveSettings(err);
      els.settingsError.hidden = false;
    } else {
      showActionError(T.errSaveSettings(err));
    }
    return false;
  }
}

function normalizeDuration(input, min, max, fallback) {
  const parsed = input.valueAsNumber;
  const value = Number.isFinite(parsed)
    ? Math.min(max, Math.max(min, Math.round(parsed)))
    : fallback;
  input.value = String(value);
  return value;
}

function readTimerDurations() {
  const settings = state.snapshot?.settings;
  return {
    focusMinutes: normalizeDuration(els.focusMinutes, 1, 180, settings?.focusMinutes ?? 25),
    breakMinutes: normalizeDuration(els.breakMinutes, 1, 60, settings?.breakMinutes ?? 5),
  };
}

async function persistTimerDurations() {
  durationDirty = true;
  await saveSettings({ durationRevisionAtStart: durationRevision });
}

async function saveTasks() {
  clearActionError();
  try {
    const tasks = els.taskInputs.map((input) => input.value.trim());
    await invoke("set_today_tasks", { tasks });
    if (els.taskInputs.every((input, i) => input.value.trim() === tasks[i])) {
      tasksDirty = false;
    }
  } catch (err) {
    showActionError(T.errSaveTasks(err));
  }
}

// ── Events ─────────────────────────────────────────────────────────────────────

function bindEvents() {
  if (!isLockView) {
    els.actionError.addEventListener("click", clearActionError);

    els.langBtn.addEventListener("click", async () => {
      const newLang = state.lang === "zh" ? "en" : "zh";
      els.langBtn.disabled = true;
      clearActionError();
      try {
        await invoke("set_language", { language: newLang });
      } catch (err) {
        showActionError(T.errSaveSettings(err));
      } finally {
        els.langBtn.disabled = false;
      }
    });

    // Mark settings/tasks dirty as soon as the user edits, so per-second
    // render calls don't stomp in-progress changes before the user saves.
    [els.focusMinutes, els.breakMinutes].forEach((el) =>
      el.addEventListener("input", () => {
        durationDirty = true;
        durationRevision += 1;
      })
    );
    [els.focusMinutes, els.breakMinutes].forEach((el) =>
      el.addEventListener("change", persistTimerDurations)
    );
    [els.onlineQuote, els.autoRestart, els.forceBreak, els.launchOnLogin].forEach((el) =>
      el.addEventListener("change", () => {
        preferencesDirty = true;
        preferencesRevision += 1;
      })
    );
    els.taskInputs.forEach((input) =>
      input.addEventListener("input", () => {
        tasksDirty = true;
        if (state.snapshot) applyTasks(state.snapshot);
      })
    );

    els.startBtn.addEventListener("click", async () => {
      clearActionError();
      const revisionAtStart = durationRevision;
      try {
        await invoke("start_pomodoro", { config: readTimerDurations() });
        if (revisionAtStart === durationRevision) durationDirty = false;
      } catch (err) {
        showActionError(T.errStart(err));
      }
    });

    els.pauseBtn.addEventListener("click", async () => {
      clearActionError();
      try { await invoke("pause_pomodoro"); } catch (err) { showActionError(T.errOp(err)); }
    });
    els.resumeBtn.addEventListener("click", async () => {
      clearActionError();
      try { await invoke("resume_pomodoro"); } catch (err) { showActionError(T.errOp(err)); }
    });
    els.cancelBtn.addEventListener("click", async () => {
      clearActionError();
      try { await invoke("cancel_pomodoro"); } catch (err) { showActionError(T.errOp(err)); }
    });
    els.saveSettingsBtn.addEventListener("click", async () => {
      els.saveSettingsBtn.disabled = true;
      const revision = preferencesRevision;
      try {
        if (await saveSettings({ preferencesRevisionAtStart: revision })) {
          if (revision !== preferencesRevision || !els.settingsDialog.open) return;
          settingsSavedBeforeClose = true;
          els.settingsDialog.close();
        }
      } finally {
        els.saveSettingsBtn.disabled = false;
      }
    });
    els.saveTasksBtn.addEventListener("click", saveTasks);

    els.statusBtns.forEach((btn, i) => {
      btn.addEventListener("click", async () => {
        const next = STATUS_CYCLE[btn.dataset.status ?? "none"] ?? "none";
        clearActionError();
        try {
          await invoke("set_task_status", { index: i, status: next });
        } catch (err) {
          showActionError(T.errOp(err));
        }
      });
    });

    const dialog = document.getElementById("about-dialog");
    els.settingsBtn.addEventListener("click", () => {
      if (dialog.open) dialog.close();
      preferencesDirty = false;
      if (state.snapshot) applyPreferenceInputs(state.snapshot);
      els.settingsError.hidden = true;
      els.settingsDialog.showModal();
    });
    els.settingsClose.addEventListener("click", () => els.settingsDialog.close());
    els.settingsDialog.addEventListener("click", (event) => {
      if (event.target === els.settingsDialog) els.settingsDialog.close();
    });
    els.settingsDialog.addEventListener("close", () => {
      if (settingsSavedBeforeClose) {
        settingsSavedBeforeClose = false;
        return;
      }
      preferencesDirty = false;
      if (state.snapshot) applyPreferenceInputs(state.snapshot);
    });
    document.getElementById("about-btn").addEventListener("click", () => {
      if (els.settingsDialog.open) els.settingsDialog.close();
      if (!dialog.open) dialog.showModal();
    });
    document.getElementById("about-close").addEventListener("click", () => dialog.close());
    document.getElementById("about-github").addEventListener("click", () =>
      shellOpen("https://github.com/acdiost/focus-lock/")
    );
    dialog.addEventListener("click", (e) => { if (e.target === dialog) dialog.close(); });
  } else {
    els.darkModeBtn.addEventListener("click", () => {
      state.darkMode = !state.darkMode;
      updateDarkModeUi();
      try {
        localStorage.setItem(LOCK_THEME_KEY, state.darkMode ? "dark" : "light");
      } catch (_) {}
    });
    window.addEventListener("storage", (event) => {
      if (event.key === LOCK_THEME_KEY || event.key === null) loadLockTheme();
    });
    els.endBreakBtn.addEventListener("click", async () => {
      try { await invoke("exit_break_lock"); } catch (_) {}
    });
    els.muteMediaBtn.addEventListener("click", () => {
      void syncSystemMute(true);
    });
    window.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && state.snapshot?.settings.forceBreak === false) {
        event.preventDefault();
        invoke("exit_break_lock").catch(() => {});
        return;
      }
      const refreshShortcut = event.ctrlKey && (event.code === "KeyR" || event.key.toLowerCase() === "r");
      if (["Escape", "F4", "F5"].includes(event.key) || refreshShortcut || event.metaKey || event.altKey) {
        event.preventDefault();
        event.stopPropagation();
      }
    });
    document.addEventListener("contextmenu", (event) => event.preventDefault());
  }
}

// ── Init ───────────────────────────────────────────────────────────────────────

async function init() {
  loadLockTheme();
  if (isLockView) {
    els.appShell.hidden = true;
    els.lockShell.hidden = false;
  } else {
    els.appShell.hidden = false;
    els.lockShell.hidden = true;
  }

  // Apply system language immediately to avoid a flash of untranslated content.
  setLang(navigator.language.startsWith("zh") ? "zh" : "en");

  // Fetch the authoritative version string from Tauri so the about dialog stays
  // in sync with Cargo.toml without requiring manual edits to the i18n strings.
  try {
    state.appVersion = await tauri.app.getVersion();
    applyI18n();
  } catch (_) {}

  if (isLockView) {
    await listen("system-mute://changed", (event) => {
      muteRevision += 1;
      state.systemMuted = Boolean(event.payload);
      state.muteError = null;
      updateMuteUi();
    });
  }
  await listen("pomodoro://state", (event) => {
    render(event.payload);
  });
  bindEvents();
  await loadSnapshot();
  if (isLockView) {
    updateLockClock();
    setInterval(() => {
      if (state.snapshot?.phase !== "break") return;
      updateLockClock();
    }, 1000);

    state.reminderTimer = setInterval(() => {
      if (state.snapshot?.phase !== "break") return;
      state.reminderIndex += 1;
      const reminders = reminderPool();
      els.lockReminder.textContent = reminders[state.reminderIndex % reminders.length];
    }, 6000);
  }
  if (isLockView) {
    let acknowledgedGeneration = null;
    let probePending = false;
    window.__focusLockReady = async (generation) => {
      if (probePending || acknowledgedGeneration === generation) return;
      probePending = true;
      try {
        await loadSnapshot();
        updateLockClock();
        await invoke("lock_window_ready", { generation });
        acknowledgedGeneration = generation;
        void syncSystemMute();
      } catch (error) {
        console.error("Lock readiness probe failed", error);
      } finally {
        probePending = false;
      }
    };
  }
  if (!isLockView) {
    await listen("open://about", () => {
      if (els.settingsDialog.open) els.settingsDialog.close();
      const aboutDialog = document.getElementById("about-dialog");
      if (!aboutDialog.open) aboutDialog.showModal();
    });
  }
}

init().catch((error) => {
  console.error(error);
  if (!isLockView) {
    showActionError(T.errInit(error));
  }
});
