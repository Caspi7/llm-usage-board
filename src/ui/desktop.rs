//! Win32 positioning and z-order for the desktop widget.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWL_EXSTYLE, GWL_STYLE, GWLP_WNDPROC,
    GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HWND_BOTTOM, IsIconic,
    IsWindowVisible, PostMessageW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETWORKAREA, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetWindowPos, ShowWindow,
    SystemParametersInfoW, WINDOWPOS, WM_NCDESTROY, WM_NCLBUTTONDOWN, WM_WINDOWPOSCHANGING, WNDPROC,
    WS_CHILD, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_MINIMIZEBOX,
};
#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};
#[cfg(target_pointer_width = "32")]
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW as GetWindowLongPtrW, SetWindowLongW as SetWindowLongPtrW,
};

thread_local! {
    // Install and dispatch on each window's owning thread. Never borrow across a Win32 call.
    static ORIGINAL_PROCS: RefCell<HashMap<isize, WNDPROC>> = RefCell::default();
}

/// Pins a top-level widget to the desktop and shows it without activating it.
/// Call this on the thread that owns the window. Repeated calls reuse the subclass.
pub fn pin_to_desktop_bottom(hwnd_raw: isize) {
    let hwnd = HWND(hwnd_raw as *mut _);
    // SAFETY: Win32 validates the handle. Only subclass a top-level window on its owning thread.
    unsafe {
        if GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId() {
            return;
        }
        if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 != 0 {
            return;
        }

        // Apply WS_EX_TOOLWINDOW and clear WS_EX_APPWINDOW first so Explorer removes it from Alt+Tab and Taskbar.
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let widget_style = (ex_style | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0;
        if ex_style != widget_style {
            let was_visible = IsWindowVisible(hwnd).as_bool();
            if was_visible {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, widget_style as _);
            if was_visible {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }

        if !ORIGINAL_PROCS.with(|procs| procs.borrow().contains_key(&hwnd_raw)) {
            let previous = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, widget_wndproc as *const () as _);
            if previous != 0 {
                // A nonzero value returned for GWLP_WNDPROC is passed back through CallWindowProcW.
                let previous = std::mem::transmute::<isize, WNDPROC>(previous as isize);
                ORIGINAL_PROCS.with(|procs| procs.borrow_mut().insert(hwnd_raw, previous));
            }
        }

        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_MINIMIZEBOX.0 != 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !WS_MINIMIZEBOX.0) as _);
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        let _ = SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOACTIVATE
                | SWP_SHOWWINDOW
                | SWP_FRAMECHANGED
                | SWP_NOOWNERZORDER,
        );
    }
}

unsafe extern "system" fn widget_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd_raw = hwnd.0 as isize;
    let previous = ORIGINAL_PROCS.with(|procs| procs.borrow().get(&hwnd_raw).copied());
    let Some(previous) = previous else {
        // SAFETY: The parameters come from Win32 and are forwarded unchanged.
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    // SAFETY: The previous procedure belongs to this HWND. Win32 supplies the message parameters.
    let result = unsafe { CallWindowProcW(previous, hwnd, message, wparam, lparam) };
    if message == WM_WINDOWPOSCHANGING && lparam.0 != 0 {
        // SAFETY: Win32 supplies a writable WINDOWPOS for the duration of this message.
        let position = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
        position.hwndInsertAfter = HWND_BOTTOM;
    } else if message == WM_NCDESTROY {
        ORIGINAL_PROCS.with(|procs| procs.borrow_mut().remove(&hwnd_raw));
    }
    result
}

/// Moves the widget by a screen-coordinate delta and returns its resulting position.
/// An unreadable window position yields `(0, 0)`.
pub fn move_window_by(hwnd_raw: isize, dx: i32, dy: i32) -> (i32, i32) {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut bounds = RECT::default();
    // SAFETY: `bounds` is writable and Win32 validates `hwnd`.
    if unsafe { GetWindowRect(hwnd, &mut bounds) }.is_err() {
        return (0, 0);
    }
    set_window_position(
        hwnd_raw,
        bounds.left.saturating_add(dx),
        bounds.top.saturating_add(dy),
    )
}

/// Moves the widget to screen coordinates without resizing or activating it.
/// Returns the resulting position, or the requested coordinates if Win32 cannot read the window.
pub fn set_window_position(hwnd_raw: isize, x: i32, y: i32) -> (i32, i32) {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut bounds = RECT::default();
    // SAFETY: Win32 validates `hwnd` and `bounds` is writable.
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_BOTTOM, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER);
        match GetWindowRect(hwnd, &mut bounds) {
            Ok(()) => (bounds.left, bounds.top),
            Err(_) => (x, y),
        }
    }
}

/// Places the widget 20 pixels from the top and right edges of the primary work area.
pub fn default_widget_position(width: i32, _height: i32) -> (i32, i32) {
    const MARGIN: i32 = 20;
    let mut work_area = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes a RECT to the supplied pointer.
    unsafe {
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut work_area as *mut RECT).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_err()
        {
            work_area.right = GetSystemMetrics(SM_CXSCREEN);
        }
    }

    let x = work_area.right.saturating_sub(MARGIN).saturating_sub(width.max(0));
    (x.max(work_area.left), work_area.top.saturating_add(MARGIN))
}

/// Returns true if a widget at `(x, y)` with `(width, height)` is visible within the virtual desktop.
pub fn is_on_screen(x: i32, y: i32, width: i32, height: i32) -> bool {
    // SAFETY: GetSystemMetrics has no preconditions.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if vw <= 0 || vh <= 0 {
        return x >= 0 && y >= 0 && x < 4000 && y < 4000;
    }
    let min_visible = 60;
    x + width > vx + min_visible
        && x < vx + vw - min_visible
        && y + height > vy + min_visible
        && y < vy + vh - min_visible
}

/// Initiates native Win32 caption dragging on a frameless widget window.
pub fn begin_native_drag(hwnd_raw: isize) -> Option<(i32, i32)> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut bounds = RECT::default();
    // SAFETY: Win32 validates `hwnd` and `bounds` is writable.
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
        GetWindowRect(hwnd, &mut bounds)
            .ok()
            .map(|()| (bounds.left, bounds.top))
    }
}

/// Initiates native Win32 edge/corner resizing on a frameless widget window.
/// `edge`: 1=Left, 2=Right, 3=Top, 4=Bottom, 5=BottomRight, 6=BottomLeft.
pub fn begin_native_resize(hwnd_raw: isize, edge: i32) {
    let hit_test = match edge {
        1 => HTLEFT,
        2 => HTRIGHT,
        3 => HTTOP,
        4 => HTBOTTOM,
        5 => HTBOTTOMRIGHT,
        6 => HTBOTTOMLEFT,
        _ => return,
    };
    let hwnd = HWND(hwnd_raw as *mut _);
    // SAFETY: Win32 validates `hwnd`.
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(hit_test as usize), LPARAM(0));
    }
}
