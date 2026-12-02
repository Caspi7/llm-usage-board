//! Slint UI state models, Windows DWM titlebar theme sync, and system tray controller.

#[cfg(windows)]
pub mod desktop;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fmt;

use chrono::{DateTime, Utc};
use raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle};
use serde::{Deserialize, Serialize};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::alerts::format_reset_countdown;
use crate::core::{ProviderId, ProviderOrigin, UsageSnapshot, UsageStatus};
use crate::storage::SparklinePoint;

/// Persisted 4-mode Fluent UI theme selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UiThemeMode {
    #[default]
    System,
    Light,
    Dark,
    DarkBlue,
}

impl UiThemeMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
            Self::DarkBlue => "dark-blue",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            "dark-blue" | "darkblue" | "dark_blue" => Self::DarkBlue,
            _ => Self::System,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::DarkBlue => "Dark Blue",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::DarkBlue,
            Self::DarkBlue => Self::System,
        }
    }

    pub const fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark | Self::DarkBlue => true,
        }
    }

    /// Exact DWM caption, border, and text colors derived from `fluent-desktop-ui` tokens.
    pub const fn dwm_colors(self, system_dark: bool) -> DwmColors {
        match self {
            Self::DarkBlue => DwmColors {
                immersive_dark: true,
                caption_rgb: 0x14_1F_34, // header-bg Dark Blue
                border_rgb: 0x33_41_5C,  // border Dark Blue
                text_rgb: 0xE2_E8_F0,    // fg Dark Blue
            },
            Self::Dark => DwmColors {
                immersive_dark: true,
                caption_rgb: 0x26_26_2A, // header-bg Dark
                border_rgb: 0x44_44_4B,  // border Dark
                text_rgb: 0xF4_F4_F6,    // fg Dark
            },
            Self::Light => DwmColors {
                immersive_dark: false,
                caption_rgb: 0xF6_F7_FA, // header-bg Light
                border_rgb: 0xD6_D8_E0,  // border Light
                text_rgb: 0x18_18_1B,    // fg Light
            },
            Self::System => {
                if system_dark {
                    Self::Dark.dwm_colors(true)
                } else {
                    Self::Light.dwm_colors(false)
                }
            }
        }
    }
}

/// DWM window chrome color specification for a resolved theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DwmColors {
    pub immersive_dark: bool,
    pub caption_rgb: u32,
    pub border_rgb: u32,
    pub text_rgb: u32,
}

impl DwmColors {
    /// Converts `0xRRGGBB` into Win32 `COLORREF` (`0x00BBGGRR`).
    pub const fn rgb_to_colorref(rgb: u32) -> u32 {
        let r = (rgb >> 16) & 0xFF;
        let g = (rgb >> 8) & 0xFF;
        let b = rgb & 0xFF;
        (b << 16) | (g << 8) | r
    }
}

/// Errors produced by UI platform integration (DWM titlebar or system tray).
#[derive(Debug)]
pub enum UiError {
    UnsupportedWindowHandle,
    HandleError(String),
    DwmError(String),
    TrayError(String),
}

impl fmt::Display for UiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedWindowHandle => write!(f, "window handle is not a Win32 HWND"),
            Self::HandleError(msg) => write!(f, "failed to access window handle: {msg}"),
            Self::DwmError(msg) => write!(f, "DWM attribute update failed: {msg}"),
            Self::TrayError(msg) => write!(f, "system tray error: {msg}"),
        }
    }
}

impl std::error::Error for UiError {}

/// Extracts a raw Win32 `HWND` value from any `raw_window_handle::HasWindowHandle` implementor.
pub fn extract_win32_hwnd(handle: &impl HasWindowHandle) -> Result<isize, UiError> {
    let borrowed = handle
        .window_handle()
        .map_err(|err| UiError::HandleError(err.to_string()))?;
    extract_hwnd_from_raw(borrowed.as_raw())
}

/// Extracts a raw Win32 `HWND` value from a `RawWindowHandle`.
pub fn extract_hwnd_from_raw(raw: RawWindowHandle) -> Result<isize, UiError> {
    match raw {
        RawWindowHandle::Win32(win32) => Ok(win32.hwnd.get()),
        _ => Err(UiError::UnsupportedWindowHandle),
    }
}

/// Synchronizes Windows 11 DWM dark mode, caption, border, and text colors using `HasWindowHandle`.
pub fn apply_dwm_theme_to_handle(
    handle: &impl HasWindowHandle,
    mode: UiThemeMode,
    system_dark: bool,
) -> Result<(), UiError> {
    let hwnd = extract_win32_hwnd(handle)?;
    apply_dwm_theme_hwnd(hwnd, mode, system_dark)
}

/// Synchronizes Windows 11 DWM chrome colors using a `RawWindowHandle`.
pub fn apply_dwm_theme_raw(
    raw: RawWindowHandle,
    mode: UiThemeMode,
    system_dark: bool,
) -> Result<(), UiError> {
    let hwnd = extract_hwnd_from_raw(raw)?;
    apply_dwm_theme_hwnd(hwnd, mode, system_dark)
}

/// Synchronizes Windows 11 DWM titlebar attributes directly for a Win32 `HWND`.
#[cfg(windows)]
pub fn apply_dwm_theme_hwnd(
    hwnd_raw: isize,
    mode: UiThemeMode,
    system_dark: bool,
) -> Result<(), UiError> {
    use core::mem::size_of;
    use windows::Win32::Foundation::{BOOL, COLORREF, HWND};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DwmSetWindowAttribute,
    };

    if hwnd_raw == 0 {
        return Err(UiError::UnsupportedWindowHandle);
    }

    let colors = mode.dwm_colors(system_dark);
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let dark_mode = BOOL::from(colors.immersive_dark);
    let caption = COLORREF(DwmColors::rgb_to_colorref(colors.caption_rgb));
    let border = COLORREF(DwmColors::rgb_to_colorref(colors.border_rgb));
    let text = COLORREF(DwmColors::rgb_to_colorref(colors.text_rgb));

    // SAFETY: `hwnd` is a valid Win32 window handle and each attribute pointer/size matches the Win32 DWM ABI.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_mode as *const BOOL).cast(),
            size_of::<BOOL>() as u32,
        )
        .map_err(|err| UiError::DwmError(err.to_string()))?;

        // Caption, border, and text color attributes require Windows 11 22H2+; ignore unsupported older builds.
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&caption as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            (&text as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn apply_dwm_theme_hwnd(
    _hwnd_raw: isize,
    _mode: UiThemeMode,
    _system_dark: bool,
) -> Result<(), UiError> {
    Ok(())
}

/// Discovers the top-level Win32 window created on the current UI thread as a `Win32WindowHandle`.
#[cfg(windows)]
pub fn find_current_thread_window() -> Option<Win32WindowHandle> {
    use core::num::NonZeroIsize;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, IsWindowVisible};

    #[derive(Default)]
    struct SearchState {
        visible: isize,
        any: isize,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if hwnd.0.is_null() {
            return BOOL(1);
        }
        // SAFETY: `lparam` points to stack-allocated `SearchState` for the duration of `EnumThreadWindows`.
        let state = unsafe { &mut *(lparam.0 as *mut SearchState) };
        let raw = hwnd.0 as isize;
        if state.any == 0 {
            state.any = raw;
        }
        // SAFETY: `hwnd` is a valid enumerated window handle from `EnumThreadWindows`.
        if unsafe { IsWindowVisible(hwnd).as_bool() } {
            state.visible = raw;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = SearchState::default();
    let tid = unsafe { GetCurrentThreadId() };
    let lparam = LPARAM((&mut state as *mut SearchState) as isize);
    unsafe {
        let _ = EnumThreadWindows(tid, Some(enum_proc), lparam);
    }

    let chosen = if state.visible != 0 { state.visible } else { state.any };
    NonZeroIsize::new(chosen).map(Win32WindowHandle::new)
}

#[cfg(not(windows))]
pub fn find_current_thread_window() -> Option<Win32WindowHandle> {
    None
}

/// Finds the current UI thread's Win32 window and applies DWM theme colors to it.
pub fn sync_current_thread_window_dwm(
    mode: UiThemeMode,
    system_dark: bool,
) -> Result<(), UiError> {
    let win32 = find_current_thread_window().ok_or(UiError::UnsupportedWindowHandle)?;
    apply_dwm_theme_raw(RawWindowHandle::Win32(win32), mode, system_dark)
}

/// Restores and focuses the current UI thread's main window (for tray activation).
#[cfg(windows)]
pub fn show_current_thread_window() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, SetForegroundWindow, ShowWindow};

    let Some(win32) = find_current_thread_window() else {
        return false;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(not(windows))]
pub fn show_current_thread_window() -> bool {
    false
}

/// Hides the current UI thread's main window to the system tray.
#[cfg(windows)]
pub fn hide_current_thread_window() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

    let Some(win32) = find_current_thread_window() else {
        return false;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    true
}

#[cfg(not(windows))]
pub fn hide_current_thread_window() -> bool {
    false
}

/// Detects Windows OS dark-mode preference (`AppsUseLightTheme == 0`) without flashing a console.
#[cfg(windows)]
pub fn detect_system_dark_mode() -> bool {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "AppsUseLightTheme",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(output) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.contains("0x0") && !stdout.contains("0x1")
}

#[cfg(not(windows))]
pub fn detect_system_dark_mode() -> bool {
    false
}

/// User-triggered actions originating from the Windows notification area icon or context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ToggleTaskbarMonitor,
    ShowWindow,
    OpenDashboard,
    RefreshAll,
    OpenProviders,
    Exit,
}

const TRAY_ICON_SIZE: u32 = 32;

/// System tray controller owning the live provider icons and their shared context menu.
pub struct TrayController {
    // None is the default app icon, shown only when there are no provider rows.
    icons: RefCell<HashMap<Option<ProviderId>, TrayIcon>>,
    menu: Menu,
    default_tooltip: String,
    monitor_id: MenuId,
    show_id: MenuId,
    dashboard_id: MenuId,
    refresh_id: MenuId,
    providers_id: MenuId,
    exit_id: MenuId,
}

impl TrayController {
    /// Creates the Windows system tray icon and its menu.
    pub fn new(tooltip: &str) -> Result<Self, UiError> {
        let monitor_item = MenuItem::new("Taskbar Monitor (5h / Weekly)", true, None);
        let show_item = MenuItem::new("Desktop Widget", true, None);
        let dashboard_item = MenuItem::new("Open Dashboard", true, None);
        let refresh_item = MenuItem::new("Refresh Now", true, None);
        let providers_item = MenuItem::new("Configure Providers", true, None);
        let exit_item = MenuItem::new("Exit", true, None);

        let monitor_id = monitor_item.id().clone();
        let show_id = show_item.id().clone();
        let dashboard_id = dashboard_item.id().clone();
        let refresh_id = refresh_item.id().clone();
        let providers_id = providers_item.id().clone();
        let exit_id = exit_item.id().clone();

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        let menu = Menu::with_items(&[
            &monitor_item,
            &show_item,
            &dashboard_item,
            &sep1,
            &refresh_item,
            &providers_item,
            &sep2,
            &exit_item,
        ])
        .map_err(|err| UiError::TrayError(err.to_string()))?;

        let icon = build_tray_icon(&menu, build_tray_app_icon(TRAY_ICON_SIZE)?, tooltip)?;

        Ok(Self {
            icons: RefCell::new(HashMap::from([(None, icon)])),
            menu,
            default_tooltip: tooltip.into(),
            monitor_id,
            show_id,
            dashboard_id,
            refresh_id,
            providers_id,
            exit_id,
        })
    }

    /// Updates the default app icon's tooltip while it is visible.
    pub fn set_tooltip(&self, tooltip: &str) -> Result<(), UiError> {
        if let Some(icon) = self.icons.borrow().get(&None) {
            icon.set_tooltip(Some(tooltip))
                .map_err(|err| UiError::TrayError(err.to_string()))?;
        }
        Ok(())
    }

    /// Synchronizes the live tray icons with the supplied provider rows.
    pub fn sync_provider_icons(&mut self, rows: &[UiBoardRow]) -> Result<(), UiError> {
        Self::sync_icons(
            self.icons.get_mut(),
            &self.menu,
            &self.default_tooltip,
            rows,
        )
    }

    /// Synchronizes icons for callers that hold a shared reference to the controller.
    pub fn set_usage_icon(&self, rows: &[UiBoardRow]) -> Result<(), UiError> {
        Self::sync_icons(
            &mut self.icons.borrow_mut(),
            &self.menu,
            &self.default_tooltip,
            rows,
        )
    }

    fn sync_icons(
        icons: &mut HashMap<Option<ProviderId>, TrayIcon>,
        menu: &Menu,
        default_tooltip: &str,
        rows: &[UiBoardRow],
    ) -> Result<(), UiError> {
        if rows.is_empty() {
            if let Entry::Vacant(entry) = icons.entry(None) {
                entry.insert(build_tray_icon(
                    menu,
                    build_tray_app_icon(TRAY_ICON_SIZE)?,
                    default_tooltip,
                )?);
            }
            icons.retain(|provider, _| provider.is_none());
            return Ok(());
        }

        // Keep existing icons registered until all new icons have been created.
        let mut active_providers = HashSet::new();
        let mut new_icons = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let provider = Some(row.provider_id);
            if !active_providers.insert(provider) {
                continue;
            }
            let rgba = generate_single_provider_tray_icon_rgba(row, index, TRAY_ICON_SIZE);
            let icon = Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
                .map_err(|err| UiError::TrayError(err.to_string()))?;
            let tooltip = format_provider_tray_tooltip(row);
            if let Some(tray_icon) = icons.get(&provider) {
                tray_icon
                    .set_icon(Some(icon))
                    .map_err(|err| UiError::TrayError(err.to_string()))?;
                tray_icon
                    .set_tooltip(Some(&tooltip))
                    .map_err(|err| UiError::TrayError(err.to_string()))?;
            } else {
                new_icons.push((provider, build_tray_icon(menu, icon, &tooltip)?));
            }
        }
        icons.extend(new_icons);
        icons.retain(|provider, _| active_providers.contains(provider));
        Ok(())
    }

    /// Drains pending tray icon and context menu events without blocking the UI thread.
    pub fn poll_events(&self) -> Vec<TrayCommand> {
        let mut commands = Vec::new();

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            match event {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => {
                    commands.push(TrayCommand::OpenDashboard);
                }
                _ => {}
            }
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.monitor_id {
                commands.push(TrayCommand::ToggleTaskbarMonitor);
            } else if event.id == self.show_id {
                commands.push(TrayCommand::ShowWindow);
            } else if event.id == self.dashboard_id {
                commands.push(TrayCommand::OpenDashboard);
            } else if event.id == self.refresh_id {
                commands.push(TrayCommand::RefreshAll);
            } else if event.id == self.providers_id {
                commands.push(TrayCommand::OpenProviders);
            } else if event.id == self.exit_id {
                commands.push(TrayCommand::Exit);
            }
        }

        commands
    }
}

fn build_tray_icon(menu: &Menu, icon: Icon, tooltip: &str) -> Result<TrayIcon, UiError> {
    TrayIconBuilder::new()
        .with_menu(Box::new(menu.clone()))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip)
        .with_icon(icon)
        .build()
        .map_err(|err| UiError::TrayError(err.to_string()))
}

fn format_provider_tray_tooltip(row: &UiBoardRow) -> String {
    if row.primary_label == "Status" {
        return format!("{} {}", row.provider, row.status_text);
    }

    let primary_label = match row.primary_label.as_str() {
        "5h" => "5hr",
        "Weekly" => "Wk",
        label => label,
    };
    let primary_percent = row.primary_ratio * 100.0;
    let mut tooltip = format!("{} {primary_label} {primary_percent:.0}%", row.provider);
    if row.has_secondary {
        let secondary_percent = row.secondary_ratio * 100.0;
        tooltip.push_str(&format!(" Wk {secondary_percent:.0}%"));
    }
    tooltip
}

/// Formats a concise Windows system-tray tooltip summarizing 5h / Weekly usage across active providers.
pub fn format_tray_tooltip(rows: &[UiBoardRow]) -> String {
    if rows.is_empty() {
        return "LLM Usage Board — No active providers".into();
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|row| {
            if row.primary_label != "Status" {
                let p_pct = (row.primary_ratio * 100.0).round();
                if row.has_secondary {
                    let s_pct = (row.secondary_ratio * 100.0).round();
                    format!("{}: {} {:.0}% · W {:.0}%", row.provider, row.primary_label, p_pct, s_pct)
                } else {
                    format!("{}: {} {:.0}%", row.provider, row.primary_label, p_pct)
                }
            } else {
                format!("{}: {}", row.provider, row.status_text)
            }
        })
        .collect();
    let full = format!("LLM Usage — {}", parts.join(" | "));
    if full.chars().count() <= 120 {
        full
    } else {
        let truncated: String = full.chars().take(117).collect();
        format!("{truncated}...")
    }
}

/// Generates the square RGBA app icon.
pub fn generate_app_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let margin = (s * 0.06).max(1.0);
    let corner_r = s * 0.22;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = ((y * size + x) * 4) as usize;

            if !inside_rounded_box(fx, fy, margin, margin, s - margin * 2.0, s - margin * 2.0, corner_r) {
                continue;
            }

            // Fluent Emerald Green gradient rounded square (#16a34a -> #15803d)
            let span = (s - margin * 2.0).max(1.0);
            let t = (((fx - margin) + (fy - margin)) / (2.0 * span)).clamp(0.0, 1.0);
            let r = (0x16 as f32 + (0x15 as f32 - 0x16 as f32) * t).round() as u8;
            let g = (0xA3 as f32 + (0x80 as f32 - 0xA3 as f32) * t).round() as u8;
            let b = (0x4A as f32 + (0x3D as f32 - 0x4A as f32) * t).round() as u8;
            let mut pixel = [r, g, b, 0xFFu8];

            // Three ascending pure-white usage bars (#ffffff)
            let bar_w = (s * 0.14).max(2.0);
            let b1_x = s * 0.22;
            let b2_x = s * 0.43;
            let b3_x = s * 0.64;
            let bottom = s * 0.78;

            let in_bar1 = fx >= b1_x && fx <= b1_x + bar_w && fy >= s * 0.50 && fy <= bottom;
            let in_bar2 = fx >= b2_x && fx <= b2_x + bar_w && fy >= s * 0.34 && fy <= bottom;
            let in_bar3 = fx >= b3_x && fx <= b3_x + bar_w && fy >= s * 0.22 && fy <= bottom;

            if in_bar1 || in_bar2 || in_bar3 {
                pixel = [0xFFu8, 0xFFu8, 0xFFu8, 0xFFu8];
            }

            rgba[idx..idx + 4].copy_from_slice(&pixel);
        }
    }

    rgba
}

fn inside_rounded_box(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> bool {
    if px < x || px > x + w || py < y || py > y + h {
        return false;
    }
    let cx = if px < x + r {
        x + r
    } else if px > x + w - r {
        x + w - r
    } else {
        return true;
    };
    let cy = if py < y + r {
        y + r
    } else if py > y + h - r {
        y + h - r
    } else {
        return true;
    };
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy <= r * r
}

fn build_tray_app_icon(size: u32) -> Result<Icon, UiError> {
    let rgba = generate_app_icon_rgba(size);
    Icon::from_rgba(rgba, size, size).map_err(|err| UiError::TrayError(err.to_string()))
}

/// Draws a rounded capsule with vertical 5hr and weekly gauges for one provider.
pub fn generate_single_provider_tray_icon_rgba(
    row: &UiBoardRow,
    index: usize,
    size: u32,
) -> Vec<u8> {
    let size = size as usize;
    let mut rgba = vec![0; size * size * 4];
    let colors = if index.is_multiple_of(2) {
        [[0x16, 0xA3, 0x4A, 0xFF], [0x84, 0xCC, 0x16, 0xFF]]
    } else {
        [[0x02, 0x84, 0xC7, 0xFF], [0x38, 0xBD, 0xF8, 0xFF]]
    };
    let ratios = if row.primary_label == "Status" {
        [0.0, 0.0]
    } else {
        [
            row.primary_ratio.clamp(0.0, 1.0),
            if row.has_secondary {
                row.secondary_ratio.clamp(0.0, 1.0)
            } else {
                0.0
            },
        ]
    };

    // Use a full-bleed 32-unit drawing area so the capsule and bars are as large as Windows allows.
    let scale = TRAY_ICON_SIZE as f32 / size.max(1) as f32;
    let gauge_top = 3.0;
    let gauge_height = 26.0;
    for (offset, pixel) in rgba.chunks_exact_mut(4).enumerate() {
        let x = ((offset % size) as f32 + 0.5) * scale;
        let y = ((offset / size) as f32 + 0.5) * scale;
        if !inside_rounded_box(x, y, 0.5, 0.5, 31.0, 31.0, 6.5) {
            continue;
        }

        let mut color = if inside_rounded_box(x, y, 1.5, 1.5, 29.0, 29.0, 5.5) {
            [0x0F, 0x17, 0x2A, 0xFF]
        } else {
            [0x64, 0x74, 0x8B, 0xFF]
        };
        for (gauge, left) in [4.0, 17.0].into_iter().enumerate() {
            if inside_rounded_box(x, y, left, gauge_top, 11.0, gauge_height, 4.5) {
                let fill = ratios[gauge];
                color = if fill > 0.0 && y >= gauge_top + gauge_height * (1.0 - fill) {
                    colors[gauge]
                } else {
                    [0x33, 0x41, 0x55, 0xFF]
                };
                break;
            }
        }
        pixel.copy_from_slice(&color);
    }
    rgba
}

/// Generates a 32x32 RGBA system tray icon showing vertical 5hr / Wk pill bars matching the sketch.
pub fn generate_tray_bars_icon_rgba(rows: &[UiBoardRow], size: u32) -> Vec<u8> {
    let live: Vec<&UiBoardRow> = rows
        .iter()
        .filter(|r| r.primary_label != "Status")
        .take(2)
        .collect();
    if live.is_empty() {
        return generate_app_icon_rgba(size);
    }

    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let margin = (s * 0.04).max(1.0);
    let corner_r = s * 0.22;

    // Pair 1: green + lime; Pair 2: blue + light-blue
    let (bars, colors): (Vec<f32>, Vec<[u8; 4]>) = if live.len() >= 2 {
        (
            vec![
                live[0].primary_ratio.clamp(0.0, 1.0),
                if live[0].has_secondary { live[0].secondary_ratio.clamp(0.0, 1.0) } else { live[0].primary_ratio.clamp(0.0, 1.0) },
                live[1].primary_ratio.clamp(0.0, 1.0),
                if live[1].has_secondary { live[1].secondary_ratio.clamp(0.0, 1.0) } else { live[1].primary_ratio.clamp(0.0, 1.0) },
            ],
            vec![
                [0x16, 0xA3, 0x4A, 0xFF],
                [0x84, 0xCC, 0x16, 0xFF],
                [0x02, 0x84, 0xC7, 0xFF],
                [0x38, 0xBD, 0xF8, 0xFF],
            ],
        )
    } else {
        (
            vec![
                live[0].primary_ratio.clamp(0.0, 1.0),
                if live[0].has_secondary { live[0].secondary_ratio.clamp(0.0, 1.0) } else { live[0].primary_ratio.clamp(0.0, 1.0) },
            ],
            vec![
                [0x16, 0xA3, 0x4A, 0xFF],
                [0x84, 0xCC, 0x16, 0xFF],
            ],
        )
    };

    let count = bars.len() as f32;
    let inner_left = s * 0.14;
    let inner_right = s * 0.86;
    let gap = if bars.len() == 4 { s * 0.05 } else { s * 0.10 };
    let bar_w = ((inner_right - inner_left) - gap * (count - 1.0)) / count;
    let top_y = s * 0.16;
    let bot_y = s * 0.84;
    let bar_h = bot_y - top_y;
    let bar_r = (bar_w * 0.35).max(1.5);

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = ((y * size + x) * 4) as usize;

            if !inside_rounded_box(fx, fy, margin, margin, s - margin * 2.0, s - margin * 2.0, corner_r) {
                continue;
            }
            // Dark slate background + subtle cyan/sky border
            let in_inner = inside_rounded_box(fx, fy, margin + 1.2, margin + 1.2, s - (margin + 1.2) * 2.0, s - (margin + 1.2) * 2.0, (corner_r - 1.0).max(1.0));
            let mut pixel = if in_inner {
                [0x0F, 0x17, 0x2A, 0xFF]
            } else {
                [0x38, 0xBD, 0xF8, 0xFF]
            };

            for (i, &ratio) in bars.iter().enumerate() {
                let bx = inner_left + (i as f32) * (bar_w + gap);
                if inside_rounded_box(fx, fy, bx, top_y, bar_w, bar_h, bar_r) {
                    let fill_top = bot_y - bar_h * ratio;
                    pixel = if fy >= fill_top {
                        colors[i]
                    } else {
                        [0x33, 0x41, 0x55, 0xFF]
                    };
                    break;
                }
            }

            rgba[idx..idx + 4].copy_from_slice(&pixel);
        }
    }
    rgba
}

// =============================================================================
// CLEAN UI STATE DATA STRUCTS & CALLBACK TYPES FOR src/main.rs
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiTab {
    #[default]
    Board,
    Providers,
    History,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiTone {
    #[default]
    Neutral,
    Primary,
    Accent,
    Success,
    Warning,
    Danger,
    Drive,
    Imported,
    Teal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiSortColumn {
    #[default]
    Provider,
    ModelTier,
    Used,
    Limit,
    BurnRate,
    Reset,
    Status,
}

/// Stable string key matching `ui/app.slint` sidebar, board, and provider entries.
pub const fn provider_slug(id: ProviderId) -> &'static str {
    match id {
        ProviderId::CodexLocal => "codex",
        ProviderId::AntigravityLocal => "antigravity",
        ProviderId::OpenAI => "openai",
        ProviderId::Anthropic => "anthropic",
        ProviderId::Gemini => "gemini",
        ProviderId::OpenRouter => "openrouter",
        ProviderId::XAI => "xai",
        ProviderId::DeepSeek => "deepseek",
        ProviderId::Mistral => "mistral",
        ProviderId::Groq => "groq",
        ProviderId::GitHubModels => "github-models",
    }
}

pub fn parse_provider_slug(slug: &str) -> Option<ProviderId> {
    match slug.trim().to_ascii_lowercase().as_str() {
        "codex" | "codex-cli" => Some(ProviderId::CodexLocal),
        "antigravity" => Some(ProviderId::AntigravityLocal),
        "openai" => Some(ProviderId::OpenAI),
        "anthropic" => Some(ProviderId::Anthropic),
        "gemini" => Some(ProviderId::Gemini),
        "openrouter" => Some(ProviderId::OpenRouter),
        "xai" => Some(ProviderId::XAI),
        "deepseek" => Some(ProviderId::DeepSeek),
        "mistral" => Some(ProviderId::Mistral),
        "groq" => Some(ProviderId::Groq),
        "github-models" | "github_models" | "github" => Some(ProviderId::GitHubModels),
        _ => None,
    }
}

pub const CLOUD_PROVIDERS_ORDERED: [ProviderId; 9] = [
    ProviderId::OpenAI,
    ProviderId::Anthropic,
    ProviderId::Gemini,
    ProviderId::OpenRouter,
    ProviderId::XAI,
    ProviderId::DeepSeek,
    ProviderId::Mistral,
    ProviderId::Groq,
    ProviderId::GitHubModels,
];

pub const LOCAL_PROVIDERS_ORDERED: [ProviderId; 2] = [
    ProviderId::CodexLocal,
    ProviderId::AntigravityLocal,
];

#[derive(Debug, Clone, PartialEq)]
pub struct UiSidebarProvider {
    pub id: String,
    pub name: String,
    pub origin: ProviderOrigin,
    pub enabled: bool,
    pub connected: bool,
    pub status_text: String,
    pub status_tone: UiTone,
    pub summary_badge: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiBoardRow {
    pub provider_id: ProviderId,
    pub id: String,
    pub provider: String,
    pub origin: ProviderOrigin,
    pub model_tier: String,
    pub used_value: f64,
    pub used_text: String,
    pub limit_value: f64,
    pub limit_text: String,
    pub used_ratio: f32,
    pub primary_label: String,
    pub primary_text: String,
    pub primary_ratio: f32,
    pub has_secondary: bool,
    pub secondary_label: String,
    pub secondary_text: String,
    pub secondary_ratio: f32,
    pub burn_rate_value: f64,
    pub burn_rate_text: String,
    pub reset_seconds: i64,
    pub reset_text: String,
    pub status_rank: u8,
    pub status_text: String,
    pub status_tone: UiTone,
    pub sparkline: Vec<f32>,
    pub sparkline_summary: String,
}

impl UiBoardRow {
    /// Builds a sortable Board row from a live `UsageSnapshot` if the provider is active/configured.
    pub fn from_snapshot(
        snapshot: &UsageSnapshot,
        burn_per_hour: Option<f64>,
        sparkline: Vec<f32>,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        if snapshot.status == UsageStatus::Unconfigured {
            return None;
        }

        let primary = snapshot.limits.first();
        let (used_value, limit_value, used_ratio, used_text, limit_text, model_tier, reset_seconds, reset_text) =
            if let Some(limit) = primary {
                let cap = limit.limit.unwrap_or(0.0);
                let rem = limit.remaining.unwrap_or(0.0);
                let used = if cap > 0.0 { (cap - rem).max(0.0) } else { 0.0 };
                let ratio = if cap > 0.0 {
                    (used / cap).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let effective_reset = limit.reset_at.or_else(|| {
                    snapshot
                        .limits
                        .iter()
                        .filter_map(|l| l.reset_at)
                        .filter(|dt| *dt > now)
                        .min()
                        .or_else(|| snapshot.limits.iter().filter_map(|l| l.reset_at).min())
                });
                let reset_secs = effective_reset
                    .map(|dt| (dt - now).num_seconds())
                    .unwrap_or(i64::MAX);
                let reset = format_reset_countdown(effective_reset, now);
                (
                    used,
                    cap,
                    ratio,
                    format_metric(used, &limit.unit),
                    if cap > 0.0 {
                        format_metric(cap, &limit.unit)
                    } else {
                        "—".into()
                    },
                    limit.name.clone(),
                    reset_secs,
                    reset,
                )
            } else {
                let tier = snapshot
                    .models_returned
                    .map(|n| format!("{n} models"))
                    .unwrap_or_else(|| match snapshot.origin {
                        ProviderOrigin::LocalCli => "Local session".into(),
                        ProviderOrigin::CloudApi => "API ready".into(),
                    });
                (
                    0.0,
                    0.0,
                    0.0,
                    "—".into(),
                    "—".into(),
                    tier,
                    i64::MAX,
                    snapshot
                        .retry_after
                        .map(|d| format!("{}s", d.as_secs()))
                        .unwrap_or_else(|| "—".into()),
                )
            };

        let burn_val = burn_per_hour.unwrap_or(0.0);
        let burn_rate_text = match burn_per_hour {
            Some(rate) => format!("{rate:.1}/h"),
            None => "—".into(),
        };

        let has_live_metrics = !snapshot.limits.is_empty() || snapshot.models_returned.is_some();
        let (status_rank, status_text, status_tone) = match snapshot.status {
            UsageStatus::Online if has_live_metrics => (0, "Online".into(), UiTone::Success),
            UsageStatus::Online => (0, "Detected".into(), UiTone::Neutral),
            UsageStatus::NearLimit => (1, "Near Limit".into(), UiTone::Warning),
            UsageStatus::RateLimited => (2, "Rate Limited".into(), UiTone::Danger),
            UsageStatus::Error => (3, "Error".into(), UiTone::Danger),
            UsageStatus::Unconfigured => (4, "Not Set".into(), UiTone::Neutral),
        };

        let (primary_label, primary_text, primary_ratio) = if let Some(limit) = primary {
            let lbl = short_window_label(limit);
            let reset = format_reset_countdown(limit.reset_at, now);
            let suffix = format_reset_suffix(&reset);
            if limit.unit == "%" {
                let rem = limit.remaining.unwrap_or(0.0).clamp(0.0, 100.0);
                let txt = format!("{rem:.0}% left{suffix}");
                (lbl, txt, (rem / 100.0) as f32)
            } else {
                let txt = format!("{used_text} / {limit_text}{suffix}");
                (lbl, txt, used_ratio)
            }
        } else {
            (
                "Status".into(),
                snapshot
                    .message
                    .clone()
                    .unwrap_or_else(|| model_tier.clone()),
                0.0,
            )
        };

        let (has_secondary, secondary_label, secondary_text, secondary_ratio) =
            if let Some(sec) = snapshot.limits.get(1) {
                let cap = sec.limit.unwrap_or(0.0);
                let rem = sec.remaining.unwrap_or(0.0);
                let reset = format_reset_countdown(sec.reset_at, now);
                let suffix = format_reset_suffix(&reset);
                if sec.unit == "%" {
                    let rem_pct = rem.clamp(0.0, 100.0);
                    let txt = format!("{rem_pct:.0}% left{suffix}");
                    (true, short_window_label(sec), txt, (rem_pct / 100.0) as f32)
                } else {
                    let used = if cap > 0.0 { (cap - rem).max(0.0) } else { 0.0 };
                    let ratio = if cap > 0.0 {
                        (used / cap).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    let u_txt = format_metric(used, &sec.unit);
                    let l_txt = if cap > 0.0 {
                        format_metric(cap, &sec.unit)
                    } else {
                        "—".into()
                    };
                    let txt = format!("{u_txt} / {l_txt}{suffix}");
                    (true, short_window_label(sec), txt, ratio)
                }
            } else {
                (false, String::new(), String::new(), 0.0)
            };

        Some(Self {
            provider_id: snapshot.provider_id,
            id: provider_slug(snapshot.provider_id).into(),
            provider: snapshot.provider_id.display_name().into(),
            origin: snapshot.origin,
            model_tier,
            used_value,
            used_text,
            limit_value,
            limit_text,
            used_ratio,
            primary_label,
            primary_text,
            primary_ratio,
            has_secondary,
            secondary_label,
            secondary_text,
            secondary_ratio,
            burn_rate_value: burn_val,
            burn_rate_text,
            reset_seconds,
            reset_text,
            status_rank,
            status_text,
            status_tone,
            sparkline,
            sparkline_summary: snapshot.message.clone().unwrap_or_default(),
        })
    }
}

fn format_reset_suffix(reset: &str) -> String {
    if reset == "—" || reset == "Reset unknown" {
        String::new()
    } else if reset == "Reset due" {
        " · Ready".into()
    } else {
        format!(" · Reset {reset}")
    }
}

fn short_window_label(limit: &crate::core::RateLimitInfo) -> String {
    if let Some(window) = limit.window {
        let mins = window.as_secs() / 60;
        if mins <= 360 {
            return "5h".into();
        }
        if mins >= 1440 {
            return "Weekly".into();
        }
    }
    let lower = limit.name.to_ascii_lowercase();
    if lower.contains("5h") || lower.contains("primary") {
        "5h".into()
    } else if lower.contains("week") || lower.contains("secondary") {
        "Weekly".into()
    } else {
        limit.name.clone()
    }
}

fn format_metric(value: f64, unit: &str) -> String {
    match unit {
        "usd" | "USD" | "credits" => format!("${value:.2}"),
        "percent" | "%" => format!("{value:.0}%"),
        _ if value >= 1_000_000.0 => format!("{:.2}M", value / 1_000_000.0),
        _ if value >= 1_000.0 => format!("{:.1}k", value / 1_000.0),
        _ => format!("{value:.0}"),
    }
}

/// Masks a raw secret key for safe display in UI models (`sk-a••••1234`).
pub fn mask_api_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".into();
    }
    let prefix: String = chars.iter().take(4).collect();
    let suffix: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{prefix}••••••••{suffix}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCloudKeyConfig {
    pub provider_id: ProviderId,
    pub id: String,
    pub name: String,
    pub env_hint: String,
    pub key_prefix_hint: String,
    pub masked_key: String,
    pub has_saved_key: bool,
    pub enabled: bool,
    pub status_text: String,
    pub status_tone: UiTone,
    pub last_tested: String,
}

/// Returns default UI configuration entries for all 9 Cloud API providers.
pub fn default_cloud_provider_configs() -> Vec<UiCloudKeyConfig> {
    CLOUD_PROVIDERS_ORDERED
        .into_iter()
        .map(|provider_id| {
            let (env_hint, prefix_hint) = match provider_id {
                ProviderId::OpenAI => ("OPENAI_API_KEY", "sk-... or sk-proj-..."),
                ProviderId::Anthropic => ("ANTHROPIC_API_KEY", "sk-ant-..."),
                ProviderId::Gemini => ("GEMINI_API_KEY", "AIza..."),
                ProviderId::OpenRouter => ("OPENROUTER_API_KEY", "sk-or-v1-..."),
                ProviderId::XAI => ("XAI_API_KEY", "xai-..."),
                ProviderId::DeepSeek => ("DEEPSEEK_API_KEY", "sk-..."),
                ProviderId::Mistral => ("MISTRAL_API_KEY", "mistral key"),
                ProviderId::Groq => ("GROQ_API_KEY", "gsk_..."),
                ProviderId::GitHubModels => ("GITHUB_TOKEN", "ghp_... or github_pat_..."),
                _ => ("", ""),
            };
            UiCloudKeyConfig {
                provider_id,
                id: provider_slug(provider_id).into(),
                name: provider_id.display_name().into(),
                env_hint: env_hint.into(),
                key_prefix_hint: prefix_hint.into(),
                masked_key: String::new(),
                has_saved_key: false,
                enabled: false,
                status_text: "Not Set".into(),
                status_tone: UiTone::Neutral,
                last_tested: "Never tested".into(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiLocalCliConfig {
    pub provider_id: ProviderId,
    pub id: String,
    pub name: String,
    pub path_hint: String,
    pub auto_detect: bool,
    pub detected: bool,
    pub status_text: String,
    pub status_tone: UiTone,
    pub detected_detail: String,
}

/// Returns default UI configuration entries for the local CLI monitors.
pub fn default_local_cli_configs() -> Vec<UiLocalCliConfig> {
    LOCAL_PROVIDERS_ORDERED
        .into_iter()
        .map(|provider_id| {
            let (path_hint, detail) = match provider_id {
                ProviderId::CodexLocal => (
                    "~/.codex/ · %CODEX_HOME% · ~/.cache/codex-runtimes/",
                    "Auto-detects local Codex CLI auth & session usage windows",
                ),
                ProviderId::AntigravityLocal => (
                    "~/.gemini/antigravity/",
                    "Auto-detects local Antigravity quota state",
                ),
                _ => ("", ""),
            };
            UiLocalCliConfig {
                provider_id,
                id: provider_slug(provider_id).into(),
                name: provider_id.display_name().into(),
                path_hint: path_hint.into(),
                auto_detect: true,
                detected: false,
                status_text: "Pending Scan".into(),
                status_tone: UiTone::Drive,
                detected_detail: detail.into(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiHistorySeries {
    pub provider_id: ProviderId,
    pub id: String,
    pub provider: String,
    pub origin: ProviderOrigin,
    pub range_24h_total: String,
    pub range_7d_total: String,
    pub peak_burn: String,
    pub avg_burn: String,
    pub bars_24h: Vec<f32>,
    pub bars_7d: Vec<f32>,
    pub status_tone: UiTone,
}

impl UiHistorySeries {
    /// Normalizes 24h and 7d SQLite `SparklinePoint` series into `0.0..=1.0` sparkline bar heights.
    pub fn from_sparklines(
        provider_id: ProviderId,
        points_24h: &[SparklinePoint],
        points_7d: &[SparklinePoint],
        peak_burn: f64,
        avg_burn: f64,
        status_tone: UiTone,
    ) -> Self {
        let total_24h = points_24h.last().map(|p| p.used).unwrap_or(0.0);
        let total_7d = points_7d.last().map(|p| p.used).unwrap_or(0.0);
        Self {
            provider_id,
            id: provider_slug(provider_id).into(),
            provider: provider_id.display_name().into(),
            origin: provider_id.origin(),
            range_24h_total: format_metric(total_24h, ""),
            range_7d_total: format_metric(total_7d, ""),
            peak_burn: format!("{peak_burn:.1}/h"),
            avg_burn: format!("{avg_burn:.1}/h"),
            bars_24h: normalize_sparkline_bars(points_24h, 24),
            bars_7d: normalize_sparkline_bars(points_7d, 14),
            status_tone,
        }
    }
}

/// Normalizes a slice of `SparklinePoint` readings into fixed-bucket `0.0..=1.0` bar heights.
pub fn normalize_sparkline_bars(points: &[SparklinePoint], buckets: usize) -> Vec<f32> {
    if buckets == 0 || points.is_empty() {
        return vec![0.08; buckets];
    }

    let values: Vec<f64> = points
        .iter()
        .map(|p| {
            if p.limit > 0.0 {
                (p.used / p.limit).clamp(0.0, 1.0)
            } else {
                p.used.max(0.0)
            }
        })
        .collect();

    let max_val = values
        .iter()
        .copied()
        .fold(0.0f64, f64::max)
        .max(1e-6);

    (0..buckets)
        .map(|idx| {
            let start = idx * values.len() / buckets;
            let end = ((idx + 1) * values.len() / buckets).max(start + 1).min(values.len());
            let slice = &values[start..end];
            let avg = slice.iter().sum::<f64>() / slice.len() as f64;
            (avg / max_val).clamp(0.08, 1.0) as f32
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UiStatusStrip {
    pub is_polling: bool,
    pub progress: f32,
    pub status_text: String,
    pub progress_detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiUpdateState {
    pub update_available: bool,
    pub current_version: String,
    pub latest_version: String,
    pub sha256_summary: String,
    pub release_notes: String,
    pub downloading: bool,
}

impl Default for UiUpdateState {
    fn default() -> Self {
        Self {
            update_available: false,
            current_version: env!("CARGO_PKG_VERSION").into(),
            latest_version: env!("CARGO_PKG_VERSION").into(),
            sha256_summary: "SHA-256 verified against GitHub Release manifest".into(),
            release_notes: String::new(),
            downloading: false,
        }
    }
}

/// Complete UI state snapshot pushed from application state to the Slint `MainWindow`.
#[derive(Debug, Clone, PartialEq)]
pub struct UiStateSnapshot {
    pub theme: UiThemeMode,
    pub system_dark: bool,
    pub active_tab: UiTab,
    pub status: UiStatusStrip,
    pub sidebar_local: Vec<UiSidebarProvider>,
    pub sidebar_cloud: Vec<UiSidebarProvider>,
    pub board_rows: Vec<UiBoardRow>,
    pub local_configs: Vec<UiLocalCliConfig>,
    pub cloud_configs: Vec<UiCloudKeyConfig>,
    pub history_series: Vec<UiHistorySeries>,
    pub update: UiUpdateState,
    pub connected_summary: String,
    pub burn_summary: String,
    pub last_sync_text: String,
}

impl Default for UiStateSnapshot {
    fn default() -> Self {
        Self {
            theme: UiThemeMode::System,
            system_dark: false,
            active_tab: UiTab::Board,
            status: UiStatusStrip {
                is_polling: false,
                progress: 0.0,
                status_text: "Ready — configure providers or enable local CLI detection".into(),
                progress_detail: String::new(),
            },
            sidebar_local: Vec::new(),
            sidebar_cloud: Vec::new(),
            board_rows: Vec::new(),
            local_configs: default_local_cli_configs(),
            cloud_configs: default_cloud_provider_configs(),
            history_series: Vec::new(),
            update: UiUpdateState::default(),
            connected_summary: "0 connected · 2 local · 9 cloud".into(),
            burn_summary: "Est. burn: $0.00/h".into(),
            last_sync_text: "Last sync: never".into(),
        }
    }
}

/// Normalized UI callback events emitted by `MainWindow` for `src/main.rs` dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    RefreshAll,
    CancelRefresh,
    ThemeChanged(UiThemeMode),
    ToggleSidebarProvider { id: String, enabled: bool },
    SelectProvider(String),
    FilterBoard { query: String, origin_mode: i32 },
    SortBoard { column: UiSortColumn, ascending: bool },
    ActivateBoardRow(String),
    SaveCloudKey { id: String, key: String },
    TestCloudKey { id: String, key: String },
    ClearCloudKey(String),
    ToggleCloudEnabled { id: String, enabled: bool },
    ToggleLocalCli { id: String, auto_detect: bool },
    ScanLocalCli(String),
    DetectAllLocalClis,
    ChangeHistoryWindow(i32),
    RefreshHistory,
    ExportHistoryCsv,
    CheckForUpdates,
    InstallUpdate,
    MinimizeToTray,
    QuitApp,
}

/// Sorts `UiBoardRow` items in-place matching the Slint grid header click state.
pub fn sort_board_rows(rows: &mut [UiBoardRow], column: UiSortColumn, ascending: bool) {
    rows.sort_by(|a, b| {
        let ord = match column {
            UiSortColumn::Provider => a.provider.cmp(&b.provider),
            UiSortColumn::ModelTier => a.model_tier.cmp(&b.model_tier),
            UiSortColumn::Used => a.used_value.total_cmp(&b.used_value),
            UiSortColumn::Limit => a.limit_value.total_cmp(&b.limit_value),
            UiSortColumn::BurnRate => a.burn_rate_value.total_cmp(&b.burn_rate_value),
            UiSortColumn::Reset => a.reset_seconds.cmp(&b.reset_seconds),
            UiSortColumn::Status => a.status_rank.cmp(&b.status_rank),
        };
        if ascending { ord } else { ord.reverse() }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tray_usage_row() -> UiBoardRow {
        let mut snapshot = UsageSnapshot::new(ProviderId::CodexLocal, UsageStatus::Online);
        for (name, remaining) in [("5h Limit", 50.0), ("Weekly Limit", 100.0)] {
            let mut limit = crate::core::RateLimitInfo::new(name, "%");
            limit.limit = Some(100.0);
            limit.remaining = Some(remaining);
            snapshot.limits.push(limit);
        }
        UiBoardRow::from_snapshot(&snapshot, None, vec![], Utc::now()).unwrap()
    }

    fn tray_pixel(rgba: &[u8], x: usize, y: usize) -> [u8; 4] {
        let offset = (y * 32 + x) * 4;
        rgba[offset..offset + 4].try_into().unwrap()
    }

    #[test]
    fn provider_tray_icon_has_transparent_corners_and_scales() {
        let row = tray_usage_row();
        let rgba = generate_single_provider_tray_icon_rgba(&row, 0, 32);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert_eq!(tray_pixel(&rgba, 0, 0), [0; 4]);
        assert_eq!(tray_pixel(&rgba, 1, 1), [0; 4]);
        assert_eq!(tray_pixel(&rgba, 16, 1)[3], 0xFF);
        assert_eq!(
            generate_single_provider_tray_icon_rgba(&row, 0, 16).len(),
            16 * 16 * 4
        );
        assert!(generate_single_provider_tray_icon_rgba(&row, 0, 0).is_empty());
    }

    #[test]
    fn provider_tray_icon_fills_each_gauge_from_bottom_with_alternating_palettes() {
        let row = tray_usage_row();
        let even = generate_single_provider_tray_icon_rgba(&row, 0, 32);
        let odd = generate_single_provider_tray_icon_rgba(&row, 1, 32);
        for (rgba, primary, weekly) in [
            (even, [0x16, 0xA3, 0x4A, 0xFF], [0x84, 0xCC, 0x16, 0xFF]),
            (odd, [0x02, 0x84, 0xC7, 0xFF], [0x38, 0xBD, 0xF8, 0xFF]),
        ] {
            assert_eq!(tray_pixel(&rgba, 9, 15), [0x33, 0x41, 0x55, 0xFF]);
            assert_eq!(tray_pixel(&rgba, 9, 16), primary);
            assert_eq!(tray_pixel(&rgba, 9, 26), primary);
            assert_eq!(tray_pixel(&rgba, 22, 5), weekly);
            assert_eq!(tray_pixel(&rgba, 22, 26), weekly);
        }
    }

    #[test]
    fn provider_tray_icon_leaves_unavailable_gauges_empty() {
        let mut row = tray_usage_row();
        row.has_secondary = false;
        let rgba = generate_single_provider_tray_icon_rgba(&row, 0, 32);
        let empty = [0x33, 0x41, 0x55, 0xFF];
        assert_eq!(tray_pixel(&rgba, 9, 26), [0x16, 0xA3, 0x4A, 0xFF]);
        assert_eq!(tray_pixel(&rgba, 22, 26), empty);

        row.primary_label = "Status".into();
        row.primary_ratio = 1.0;
        row.has_secondary = true;
        let even = generate_single_provider_tray_icon_rgba(&row, 0, 32);
        let odd = generate_single_provider_tray_icon_rgba(&row, 1, 32);
        assert_eq!(even, odd);
        for x in [9, 22] {
            for y in [5, 26] {
                assert_eq!(tray_pixel(&even, x, y), empty);
            }
        }
    }

    #[test]
    fn theme_mode_roundtrip_and_dwm_colors() {
        assert_eq!(UiThemeMode::from_str_lossy("dark-blue"), UiThemeMode::DarkBlue);
        assert_eq!(UiThemeMode::DarkBlue.as_str(), "dark-blue");
        assert!(UiThemeMode::DarkBlue.is_dark(false));
        assert!(!UiThemeMode::System.is_dark(false));
        assert!(UiThemeMode::System.is_dark(true));

        let dark_blue = UiThemeMode::DarkBlue.dwm_colors(false);
        assert!(dark_blue.immersive_dark);
        assert_eq!(DwmColors::rgb_to_colorref(dark_blue.caption_rgb), 0x0034_1F14);
        assert_eq!(DwmColors::rgb_to_colorref(dark_blue.border_rgb), 0x005C_4133);
    }

    #[test]
    fn nine_cloud_and_two_local_defaults_match_provider_ids() {
        let cloud = default_cloud_provider_configs();
        let local = default_local_cli_configs();
        assert_eq!(cloud.len(), 9);
        assert_eq!(local.len(), 2);
        for item in &cloud {
            assert_eq!(parse_provider_slug(&item.id), Some(item.provider_id));
        }
        for item in &local {
            assert_eq!(parse_provider_slug(&item.id), Some(item.provider_id));
        }
    }

    #[test]
    fn unconfigured_snapshot_is_excluded_from_board_rows() {
        let snap = UsageSnapshot::new(ProviderId::OpenAI, UsageStatus::Unconfigured);
        assert!(UiBoardRow::from_snapshot(&snap, None, vec![], Utc::now()).is_none());
    }

    #[test]
    fn api_key_masking_hides_middle_characters() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short"), "••••••••");
        assert_eq!(mask_api_key("sk-proj-12345678abcd"), "sk-p••••••••abcd");
    }

    #[test]
    fn app_icon_rgba_has_exact_dimensions() {
        let rgba = generate_app_icon_rgba(32);
        assert_eq!(rgba.len(), 32 * 32 * 4);
    }

    #[test]
    fn detection_only_snapshot_shows_detected_and_unknown_burn() {
        let mut snap = UsageSnapshot::new(ProviderId::AntigravityLocal, UsageStatus::Online);
        snap.message = Some("Local install detected — no quota API".into());
        let row = UiBoardRow::from_snapshot(&snap, None, vec![], Utc::now()).unwrap();
        assert_eq!(row.status_text, "Detected");
        assert_eq!(row.status_tone, UiTone::Neutral);
        assert_eq!(row.burn_rate_text, "—");
        assert_eq!(row.reset_text, "—");
    }

    #[test]
    fn reset_text_falls_back_to_secondary_limit_when_primary_has_no_reset() {
        let now = Utc::now();
        let mut snap = UsageSnapshot::new(ProviderId::CodexLocal, UsageStatus::Online);
        let mut primary = crate::core::RateLimitInfo::new("5h Limit", "%");
        primary.limit = Some(100.0);
        primary.remaining = Some(100.0);
        let mut secondary = crate::core::RateLimitInfo::new("Weekly Limit", "%");
        secondary.limit = Some(100.0);
        secondary.remaining = Some(49.0);
        secondary.reset_at = Some(now + chrono::TimeDelta::minutes(136));
        snap.limits = vec![primary, secondary];

        let row = UiBoardRow::from_snapshot(&snap, Some(0.0), vec![], now).unwrap();
        assert_eq!(row.burn_rate_text, "0.0/h");
        assert_ne!(row.reset_text, "—");
    }

    #[test]
    fn tray_tooltip_summarizes_5h_and_weekly_and_stays_bounded() {
        let now = Utc::now();
        let mut codex = UsageSnapshot::new(ProviderId::CodexLocal, UsageStatus::Online);
        let mut p = crate::core::RateLimitInfo::new("5h Limit", "%");
        p.limit = Some(100.0);
        p.remaining = Some(100.0);
        let mut s = crate::core::RateLimitInfo::new("Weekly Limit", "%");
        s.limit = Some(100.0);
        s.remaining = Some(49.0);
        codex.limits = vec![p, s];

        let mut ag = UsageSnapshot::new(ProviderId::AntigravityLocal, UsageStatus::Online);
        ag.message = Some("Local install detected — no quota API".into());

        let rows = vec![
            UiBoardRow::from_snapshot(&codex, None, vec![], now).unwrap(),
            UiBoardRow::from_snapshot(&ag, None, vec![], now).unwrap(),
        ];
        let tip = format_tray_tooltip(&rows);
        assert!(tip.contains("Codex: 5h 100% · W 49%"));
        assert!(tip.contains("Antigravity: Detected"));
        assert!(tip.chars().count() <= 120);
        assert_eq!(format_provider_tray_tooltip(&rows[0]), "Codex 5hr 100% Wk 49%");
        assert_eq!(format_provider_tray_tooltip(&rows[1]), "Antigravity Detected");
    }
}
