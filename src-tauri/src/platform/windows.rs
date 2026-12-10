use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
use winreg::RegKey;

use crate::platform::{ignore_missing, locale_to_language};
use crate::state::AppHandle;
use crate::timer::lock_setup_error;

#[link(name = "kernel32")]
extern "system" {
    fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
}

pub fn system_language() -> &'static str {
    let mut buf = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len > 1 {
        let locale = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
        return locale_to_language(&locale);
    }
    "en"
}

pub fn apply_launch_at_login(_app: &AppHandle, enable: bool) -> tauri::Result<()> {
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

pub struct WindowsComApartment {
    should_uninitialize: bool,
}

impl WindowsComApartment {
    pub fn initialize() -> Result<Self, String> {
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
                "failed to initialize Windows COM: {}",
                windows::core::Error::from_hresult(result)
            ))
        }
    }
}

impl Drop for WindowsComApartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

pub fn windows_is_on_current_virtual_desktop(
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
            .map_err(|error| {
                lock_setup_error(format!("failed to locate lock window desktop: {error}"))
            })
    }
}

/// Discovers the active virtual desktop GUID.
///
/// First attempts to read the desktop of the foreground window; if that fails
/// or yields `GUID_NULL` (for example on an empty virtual desktop, taskbar,
/// Start menu, pinned window, or elevated process window), falls back to a
/// transient process-owned popup window created on the current desktop.
pub fn windows_current_virtual_desktop_id() -> tauri::Result<windows::core::GUID> {
    use windows::core::{w, GUID, PCWSTR};
    use windows::Win32::{
        System::Com::{CoCreateInstance, CLSCTX_ALL},
        UI::{
            Shell::{IVirtualDesktopManager, VirtualDesktopManager},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GetForegroundWindow, ShowWindow, SW_SHOWNOACTIVATE,
                WS_EX_NOACTIVATE, WS_POPUP,
            },
        },
    };

    let _apartment = WindowsComApartment::initialize().map_err(lock_setup_error)?;
    unsafe {
        let manager: IVirtualDesktopManager =
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).map_err(|error| {
                lock_setup_error(format!("failed to open virtual desktop manager: {error}"))
            })?;

        let zero_guid = GUID::default();
        let foreground = GetForegroundWindow();
        if !foreground.0.is_null() {
            if let Ok(desktop_id) = manager.GetWindowDesktopId(foreground) {
                if desktop_id != zero_guid {
                    return Ok(desktop_id);
                }
            }
        }

        // Fallback: create a 0x0 non-toolwindow popup owned by this process so
        // Windows associates it with the active virtual desktop even when the
        // foreground is empty desktop, taskbar, or an elevated window.
        let probe = CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            PCWSTR::null(),
            WS_POPUP,
            -32000,
            -32000,
            0,
            0,
            None,
            None,
            None,
            None,
        )
        .map_err(|error| {
            lock_setup_error(format!(
                "failed to create virtual desktop probe window: {error}"
            ))
        })?;
        let _ = ShowWindow(probe, SW_SHOWNOACTIVATE);
        let probe_result = manager.GetWindowDesktopId(probe);
        let _ = DestroyWindow(probe);

        let desktop_id = probe_result.map_err(|error| {
            lock_setup_error(format!("failed to read active virtual desktop: {error}"))
        })?;
        if desktop_id == zero_guid {
            return Err(lock_setup_error(
                "Windows reported an empty active virtual desktop identifier",
            ));
        }
        Ok(desktop_id)
    }
}

pub fn windows_move_to_virtual_desktop(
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

/// Returns the label of the live lock window that owns the OS foreground window
/// (either directly or as an ancestor of a child WebView2 HWND), if any.
pub fn windows_focused_lock_label(app: &AppHandle) -> Option<String> {
    use tauri::Manager;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsChild};

    let foreground = unsafe { GetForegroundWindow() };
    if foreground.0.is_null() {
        return None;
    }

    app.webview_windows()
        .into_iter()
        .filter(|(label, _)| label.starts_with(crate::state::LOCK_PREFIX))
        .find_map(|(label, window)| {
            window
                .hwnd()
                .ok()
                .filter(|&hwnd| {
                    hwnd == foreground || unsafe { IsChild(hwnd, foreground).as_bool() }
                })
                .map(|_| label)
        })
}

pub fn platform_set_system_mute(muted: bool) -> Result<(), String> {
    with_windows_audio_endpoint(|endpoint| unsafe { endpoint.SetMute(muted, std::ptr::null()) })
}

pub fn platform_get_system_mute() -> Result<bool, String> {
    with_windows_audio_endpoint(|endpoint| unsafe {
        endpoint.GetMute().map(|muted| muted.as_bool())
    })
}

fn with_windows_audio_endpoint<T>(
    operation: impl FnOnce(&IAudioEndpointVolume) -> windows::core::Result<T>,
) -> Result<T, String> {
    use windows::Win32::{
        Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator},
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
