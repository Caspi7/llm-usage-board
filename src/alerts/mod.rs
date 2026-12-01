//! Usage forecasts, threshold alerts, and desktop notifications.

use std::collections::HashMap;
use std::io;
use std::thread::JoinHandle;

use chrono::{DateTime, Utc};

/// Returns usage units per hour between two readings in the same quota window.
pub fn burn_rate_per_hour(
    previous_used: f64,
    previous_at: DateTime<Utc>,
    current_used: f64,
    current_at: DateTime<Utc>,
) -> Option<f64> {
    let seconds = (current_at - previous_at).as_seconds_f64();
    if !previous_used.is_finite()
        || !current_used.is_finite()
        || previous_used < 0.0
        || current_used < previous_used
        || seconds <= 0.0
    {
        return None;
    }

    let rate = (current_used - previous_used) / (seconds / 3600.0);
    rate.is_finite().then_some(rate)
}

pub fn format_reset_countdown(reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(reset_at) = reset_at else {
        return "Reset unknown".into();
    };
    if reset_at <= now {
        return "Reset due".into();
    }

    let seconds = (reset_at - now).num_seconds().max(1);
    let days = seconds / 86_400;
    let hours = seconds / 3600 % 24;
    let minutes = seconds / 60 % 60;
    match (days, hours, minutes) {
        (days, hours, _) if days > 0 && hours > 0 => format!("{days}d {hours}h"),
        (days, _, _) if days > 0 => format!("{days}d"),
        (_, hours, minutes) if hours > 0 && minutes > 0 => format!("{hours}h {minutes}m"),
        (_, hours, _) if hours > 0 => format!("{hours}h"),
        (_, _, minutes) if minutes > 0 => format!("{minutes}m"),
        _ => format!("{seconds}s"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertLevel {
    NearLimit,
    Critical,
}

#[derive(Debug, Default)]
pub struct ThresholdEvaluator {
    highest: HashMap<String, AlertLevel>,
}

impl ThresholdEvaluator {
    /// Emits each provider's highest new threshold. Usage below 80% rearms both thresholds.
    pub fn evaluate(&mut self, provider: &str, used: f64, limit: f64) -> Option<AlertLevel> {
        if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
            return None;
        }
        let fraction = used / limit;
        let level = if fraction >= 0.95 {
            AlertLevel::Critical
        } else if fraction >= 0.80 {
            AlertLevel::NearLimit
        } else {
            self.reset_provider(provider);
            return None;
        };
        if self.highest.get(provider).is_some_and(|&last| last >= level) {
            return None;
        }
        self.highest.insert(provider.into(), level);
        Some(level)
    }

    /// Rearms alerts when the provider reports a new quota window.
    pub fn reset_provider(&mut self, provider: &str) {
        self.highest.remove(provider);
    }
}

/// Starts a Windows notification on a worker thread. The handle can report delivery
/// errors from the Windows shell. The caller can drop it to continue immediately.
#[cfg(windows)]
pub fn notify(
    title: impl Into<String>,
    message: impl Into<String>,
    level: AlertLevel,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let title = title.into();
    let message = message.into();
    if message.is_empty() || title.contains('\0') || message.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid notification text"));
    }
    std::thread::Builder::new()
        .name("usage-notification".into())
        .spawn(move || windows_notification::show(&title, &message, level))
}

#[cfg(not(windows))]
pub fn notify(
    _title: impl Into<String>,
    _message: impl Into<String>,
    _level: AlertLevel,
) -> io::Result<JoinHandle<io::Result<()>>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Windows notifications require Windows"))
}

// The manifest enables WindowsAndMessaging but omits the Shell feature.
#[cfg(windows)]
mod windows_notification {
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, HICON, HMENU, IDI_APPLICATION, LoadIconW,
        MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
        WINDOW_EX_STYLE, WS_POPUP,
    };
    use windows::core::{GUID, w};

    use super::*;

    const NIM_ADD: u32 = 0;
    const NIM_MODIFY: u32 = 1;
    const NIM_DELETE: u32 = 2;
    const NIF_ICON: u32 = 0x02;
    const NIF_TIP: u32 = 0x04;
    const NIF_INFO: u32 = 0x10;
    const NIIF_WARNING: u32 = 0x02;
    const NIIF_ERROR: u32 = 0x03;
    const NIIF_RESPECT_QUIET_TIME: u32 = 0x80;

    // ABI layout of shellapi.h's NOTIFYICONDATAW.
    #[repr(C)]
    struct NotifyIconData {
        size: u32,
        window: HWND,
        id: u32,
        flags: u32,
        callback_message: u32,
        icon: HICON,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        timeout_or_version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: GUID,
        balloon_icon: HICON,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *mut NotifyIconData) -> BOOL;
    }

    pub(super) fn show(title: &str, message: &str, level: AlertLevel) -> io::Result<()> {
        // The icon comes from the system. The worker owns and destroys the hidden window.
        let icon = unsafe { LoadIconW(HINSTANCE::default(), IDI_APPLICATION) }?;
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("LLM Usage Board"),
                WS_POPUP,
                0, 0, 0, 0,
                HWND::default(),
                HMENU::default(),
                HINSTANCE::default(),
                None,
            )
        }?;
        let result = show_for_window(window, icon, title, message, level);
        let cleanup = unsafe { DestroyWindow(window) }.map_err(io::Error::from);
        result.and(cleanup)
    }

    fn show_for_window(window: HWND, icon: HICON, title: &str, message: &str, level: AlertLevel) -> io::Result<()> {
        let mut data = NotifyIconData {
            size: std::mem::size_of::<NotifyIconData>() as u32,
            window,
            id: 1,
            flags: NIF_ICON | NIF_TIP,
            callback_message: 0,
            icon,
            tip: wide_text("LLM Usage Board"),
            state: 0,
            state_mask: 0,
            info: wide_text(message),
            timeout_or_version: 0,
            info_title: wide_text(title),
            info_flags: NIIF_RESPECT_QUIET_TIME
                | match level {
                    AlertLevel::NearLimit => NIIF_WARNING,
                    AlertLevel::Critical => NIIF_ERROR,
                },
            guid: GUID::default(),
            balloon_icon: HICON::default(),
        };
        send(NIM_ADD, &mut data)?;
        data.flags = NIF_INFO;
        let result = send(NIM_MODIFY, &mut data);
        if result.is_ok() {
            pump_messages(Duration::from_secs(30));
        }
        let cleanup = send(NIM_DELETE, &mut data);
        result.and(cleanup)
    }

    fn send(message: u32, data: &mut NotifyIconData) -> io::Result<()> {
        // The stack struct stays alive for the call and its size matches the Shell ABI.
        if unsafe { Shell_NotifyIconW(message, data) }.as_bool() {
            Ok(())
        } else {
            Err(io::Error::other(format!("Windows shell rejected notification operation {message}")))
        }
    }

    fn pump_messages(duration: Duration) {
        let deadline = Instant::now() + duration;
        let mut message = MSG::default();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            // These operations only receive and dispatch messages for the calling thread.
            unsafe {
                MsgWaitForMultipleObjectsEx(None, remaining.as_millis() as u32 + 1, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                while PeekMessageW(&mut message, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
        }
    }

    pub(super) fn wide_text<const N: usize>(text: &str) -> [u16; N] {
        let mut buffer = [0; N];
        let mut offset = 0;
        for character in text.chars() {
            let end = offset + character.len_utf16();
            if end >= N {
                break;
            }
            character.encode_utf16(&mut buffer[offset..end]);
            offset = end;
        }
        buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_750_000_000, 0).unwrap()
    }

    #[test]
    fn burn_rate_scales_fractional_hours_and_preserves_zero() {
        let start = now();
        assert_eq!(burn_rate_per_hour(10.0, start, 25.0, start + TimeDelta::minutes(30)), Some(30.0));
        assert_eq!(burn_rate_per_hour(5.0, start, 5.0, start + TimeDelta::milliseconds(1)), Some(0.0));
    }

    #[test]
    fn burn_rate_ignores_invalid_order_resets_and_non_finite_samples() {
        let start = now();
        let later = start + TimeDelta::hours(1);
        for (previous, previous_at, current, current_at) in [
            (10.0, later, 12.0, start),
            (10.0, start, 12.0, start),
            (10.0, start, 1.0, later),
            (-1.0, start, 0.0, later),
            (0.0, start, f64::NAN, later),
            (f64::INFINITY, start, f64::INFINITY, later),
            (0.0, start, f64::MAX, start + TimeDelta::milliseconds(1)),
        ] {
            assert_eq!(burn_rate_per_hour(previous, previous_at, current, current_at), None);
        }
    }

    #[test]
    fn countdown_formats_missing_past_and_future_resets() {
        let now = now();
        assert_eq!(format_reset_countdown(None, now), "Reset unknown");
        for (offset, expected) in [
            (TimeDelta::seconds(-1), "Reset due"),
            (TimeDelta::zero(), "Reset due"),
            (TimeDelta::milliseconds(1), "1s"),
            (TimeDelta::seconds(59), "59s"),
            (TimeDelta::minutes(10), "10m"),
            (TimeDelta::hours(1), "1h"),
            (TimeDelta::minutes(62), "1h 2m"),
            (TimeDelta::days(1), "1d"),
            (TimeDelta::hours(52), "2d 4h"),
        ] {
            assert_eq!(format_reset_countdown(Some(now + offset), now), expected);
        }
    }

    #[test]
    fn thresholds_dedupe_per_provider_and_rearm_on_reset() {
        use AlertLevel::{Critical, NearLimit};
        let mut alerts = ThresholdEvaluator::default();
        for (provider, used, expected) in [
            ("a", 79.99, None),
            ("a", 80.0, Some(NearLimit)),
            ("a", 94.99, None),
            ("b", 100.0, Some(Critical)),
            ("a", 95.0, Some(Critical)),
            ("a", 101.0, None),
            ("a", 85.0, None),
            ("b", 80.0, None),
            ("a", 79.0, None),
            ("a", 95.0, Some(Critical)),
        ] {
            assert_eq!(alerts.evaluate(provider, used, 100.0), expected);
        }
        alerts.reset_provider("b");
        assert_eq!(alerts.evaluate("b", 80.0, 100.0), Some(NearLimit));
    }

    #[test]
    fn invalid_readings_leave_deduplication_state_intact() {
        let mut alerts = ThresholdEvaluator::default();
        assert_eq!(alerts.evaluate("a", 80.0, 100.0), Some(AlertLevel::NearLimit));
        for (used, limit) in [(0.0, 0.0), (0.0, -1.0), (-1.0, 100.0), (f64::NAN, 100.0), (1.0, f64::INFINITY)] {
            assert_eq!(alerts.evaluate("a", used, limit), None);
        }
        assert_eq!(alerts.evaluate("a", 80.0, 100.0), None);
    }

    #[cfg(windows)]
    #[test]
    fn shell_text_is_terminated_and_keeps_surrogate_pairs_intact() {
        use windows_notification::wide_text;
        assert_eq!(wide_text::<3>("a😀"), [b'a' as u16, 0, 0]);
        assert_eq!(wide_text::<4>("a😀z"), [b'a' as u16, 0xd83d, 0xde00, 0]);
        assert_eq!(notify("Usage", "", AlertLevel::Critical).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
