//! Win32 positioning, z-order, Alt+Tab exclusion, and native WM_NCHITTEST drag/resize for the desktop widget.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::storage::{WindowPosition, WindowSize};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, FindWindowExW, FindWindowW, GWL_EXSTYLE, GWL_STYLE,
    GWLP_HWNDPARENT, GWLP_WNDPROC, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT,
    HTTOPRIGHT, HWND_BOTTOM, HWND_TOPMOST, IsIconic, IsWindowVisible, PostMessageW, SC_MINIMIZE,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SPI_GETWORKAREA, STYLESTRUCT, SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetWindowPos, ShowWindow, SystemParametersInfoW,
    WINDOWPOS, WM_EXITSIZEMOVE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_STYLECHANGING,
    WM_SYSCOMMAND, WM_WINDOWPOSCHANGING, WNDPROC, WS_CHILD, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    WS_MINIMIZEBOX,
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
    static LAST_WIDGET_BOUNDS: RefCell<Option<(WindowPosition, WindowSize)>> = const { RefCell::new(None) };
}

/// Returns and clears the bounds recorded when the user finished dragging or resizing.
pub fn take_last_widget_bounds() -> Option<(WindowPosition, WindowSize)> {
    LAST_WIDGET_BOUNDS.with(|slot| slot.borrow_mut().take())
}

/// Finds the Windows Desktop host (`WorkerW` or `Progman` containing `SHELLDLL_DefView`)
/// so the widget can be owned by the desktop and survive Show Desktop (`Win+D`).
fn find_desktop_owner() -> Option<HWND> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), None).ok()?;
        if FindWindowExW(progman, HWND::default(), w!("SHELLDLL_DefView"), None).is_ok() {
            return Some(progman);
        }
        let mut worker = HWND::default();
        while let Ok(next) = FindWindowExW(HWND::default(), worker, w!("WorkerW"), None) {
            if next.0.is_null() {
                break;
            }
            if FindWindowExW(next, HWND::default(), w!("SHELLDLL_DefView"), None).is_ok() {
                return Some(next);
            }
            worker = next;
        }
        Some(progman)
    }
}

/// Pins a top-level widget to the desktop, excludes it from Alt+Tab/Taskbar, and installs native drag/resize.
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

        if let Some(desktop) = find_desktop_owner() {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, desktop.0 as isize);
        }

        if !ORIGINAL_PROCS.with(|procs| procs.borrow().contains_key(&hwnd_raw)) {
            let previous = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, widget_wndproc as *const () as _);
            if previous != 0 {
                let previous = std::mem::transmute::<isize, WNDPROC>(previous as isize);
                ORIGINAL_PROCS.with(|procs| procs.borrow_mut().insert(hwnd_raw, previous));
            }
        }

        // Remove WS_EX_APPWINDOW and set WS_EX_TOOLWINDOW so it never appears in Taskbar or Alt+Tab.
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

    if message == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize {
        return LRESULT(0);
    }

    if message == WM_STYLECHANGING && wparam.0 == GWL_EXSTYLE.0 as usize && lparam.0 != 0 {
        // Prevent winit/Windows from re-adding WS_EX_APPWINDOW.
        let ss = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
        ss.styleNew = (ss.styleNew | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0;
    }

    if message == WM_NCHITTEST {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
            let x = (lparam.0 as i32 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 as i32 >> 16) & 0xFFFF) as i16 as i32;
            let lx = x - rect.left;
            let ly = y - rect.top;
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;

            const BORDER: i32 = 7;
            const CORNER: i32 = 14;
            const HEADER_H: i32 = 44;
            const BUTTONS_W: i32 = 148;

            if lx >= 0 && ly >= 0 && lx <= w && ly <= h {
                if lx >= w - CORNER && ly >= h - CORNER {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if lx <= CORNER && ly >= h - CORNER {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if lx <= CORNER && ly <= CORNER {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if lx >= w - CORNER && ly <= CORNER {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if lx <= BORDER {
                    return LRESULT(HTLEFT as isize);
                }
                if lx >= w - BORDER {
                    return LRESULT(HTRIGHT as isize);
                }
                if ly >= h - BORDER {
                    return LRESULT(HTBOTTOM as isize);
                }
                if ly <= 4 {
                    return LRESULT(HTTOP as isize);
                }
                if ly < HEADER_H && lx < w - BUTTONS_W {
                    return LRESULT(HTCAPTION as isize);
                }
            }
        }
    }

    let previous = ORIGINAL_PROCS.with(|procs| procs.borrow().get(&hwnd_raw).copied());
    let Some(previous) = previous else {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    let result = unsafe { CallWindowProcW(previous, hwnd, message, wparam, lparam) };
    if message == WM_WINDOWPOSCHANGING && lparam.0 != 0 {
        let position = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
        position.hwndInsertAfter = HWND_BOTTOM;
    } else if message == WM_EXITSIZEMOVE {
        LAST_WIDGET_BOUNDS.with(|slot| *slot.borrow_mut() = window_bounds(hwnd_raw));
    } else if message == WM_NCDESTROY {
        ORIGINAL_PROCS.with(|procs| procs.borrow_mut().remove(&hwnd_raw));
    }
    result
}

fn window_bounds(hwnd_raw: isize) -> Option<(WindowPosition, WindowSize)> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut bounds) }.ok()?;
    let size = WindowSize {
        width: bounds.right - bounds.left,
        height: bounds.bottom - bounds.top,
    };
    (size.width > 0 && size.height > 0 && !unsafe { IsIconic(hwnd) }.as_bool())
        .then_some((WindowPosition { x: bounds.left, y: bounds.top }, size))
}

/// Moves the widget by a screen-coordinate delta and returns its resulting bounds.
pub fn move_window_by(hwnd_raw: isize, dx: i32, dy: i32) -> Option<(WindowPosition, WindowSize)> {
    let (pos, _) = window_bounds(hwnd_raw)?;
    set_window_bounds(
        hwnd_raw,
        pos.x.saturating_add(dx),
        pos.y.saturating_add(dy),
        None,
    );
    window_bounds(hwnd_raw)
}

/// Moves and optionally resizes the widget without activating it.
pub fn set_window_bounds(hwnd_raw: isize, x: i32, y: i32, size: Option<WindowSize>) {
    let hwnd = HWND(hwnd_raw as *mut _);
    let (width, height, flags) = match size {
        Some(size) => (size.width, size.height, SWP_NOACTIVATE | SWP_NOZORDER),
        None => (0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER),
    };
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_BOTTOM, x, y, width, height, flags);
    }
}

/// Places the widget 20 pixels from the top and right edges of the primary work area.
pub fn default_widget_position(width: i32, _height: i32) -> (i32, i32) {
    const MARGIN: i32 = 20;
    let mut work_area = RECT::default();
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
    x.saturating_add(width) > vx + min_visible
        && x < vx + vw - min_visible
        && y.saturating_add(height) > vy + min_visible
        && y < vy + vh - min_visible
}

/// Initiates native Win32 caption dragging on a frameless widget window.
pub fn begin_native_drag(hwnd_raw: isize) {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
    }
}

/// Returns the bottom-right taskbar-anchored `(x, y)` for a compact flyout window.
pub fn taskbar_flyout_position(width: i32, height: i32) -> (i32, i32) {
    const MARGIN: i32 = 8;
    let mut work_area = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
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
            work_area.bottom = GetSystemMetrics(SM_CYSCREEN);
        }
    }
    let x = work_area.right.saturating_sub(MARGIN).saturating_sub(width.max(0));
    let y = work_area.bottom.saturating_sub(MARGIN).saturating_sub(height.max(0));
    (x.max(work_area.left), y.max(work_area.top))
}

/// Configures a taskbar monitor flyout as an always-on-top tool window above the taskbar/tray.
pub fn position_taskbar_flyout(hwnd_raw: isize, width: i32, height: i32) {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId() {
            return;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let tool_style = (ex_style | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0;
        if ex_style != tool_style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, tool_style as _);
        }
        let (x, y) = taskbar_flyout_position(width, height);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
    }
}

/// Initiates native Win32 edge/corner resizing on a frameless widget window.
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
    unsafe {
        let _ = ReleaseCapture();
        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(hit_test as usize), LPARAM(0));
    }
}
