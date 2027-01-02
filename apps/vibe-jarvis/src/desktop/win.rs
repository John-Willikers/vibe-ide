//! [`WindowBackend`] in plain Win32: `EnumWindows` for the list (the
//! alt-tab rules: visible, not a tool window, not owned unless it asks
//! for a taskbar button, not cloaked, not the shell), `ShowWindowAsync`
//! for the actions (posted, so a hung app never holds this thread; one
//! `IsHungAppWindow` reports isn't touched at all), and the foreground
//! dance for `bring_up`: Windows only lets the app the user is in hand
//! the foreground over, so a tray app first tries `SetForegroundWindow`,
//! then attaches its input to the foreground window's thread
//! (`AttachThreadInput`, not when that one is hung) and tries again, then
//! sends a lone synthetic ALT key-up (which counts as our input, and
//! presses nothing in any app; if the user is physically holding ALT at
//! that instant, it counts as letting go of it) and tries once more; the
//! z-order move is `SetWindowPos(SWP_ASYNCWINDOWPOS)`. If Windows still
//! refuses, the
//! window's taskbar button flashes (`FlashWindowEx`) and the result says
//! so. Every action is checked afterwards: a full-screen game that stays
//! in front after `SW_MINIMIZE` is reported as such, not as done.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_MENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx, GW_OWNER, GWL_EXSTYLE,
    GWL_STYLE, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindow, GetWindowLongW,
    GetWindowPlacement, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_TOP, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible,
    IsZoomed, MSG, PM_NOREMOVE, PeekMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SWP_ASYNCWINDOWPOS, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
    WINDOWPLACEMENT, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

use super::{Action, Outcome, Shown, WindowBackend, WindowInfo};

/// How long a window gets to react before it's checked.
const SETTLE: Duration = Duration::from_millis(250);
/// How long a minimized full-screen game gets to let go.
const LET_GO: Duration = Duration::from_millis(700);

/// The shell's own windows (the desktop, the taskbars).
const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
];

/// The real desktop.
pub struct Win32;

fn hwnd_of(id: u64) -> HWND {
    id as usize as HWND
}

fn id_of(hwnd: HWND) -> u64 {
    hwnd as usize as u64
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: `lparam` is the `Vec` `list` passed, alive for the call.
    let out = unsafe { &mut *(lparam as *mut Vec<HWND>) };
    out.push(hwnd);
    1
}

fn wide_to_string(buf: &[u16]) -> String {
    String::from_utf16_lossy(buf)
}

/// A window's title.
pub(crate) unsafe fn title(hwnd: HWND) -> String {
    // SAFETY: plain Win32 calls on a window handle; the buffer is sized.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        wide_to_string(&buf[..n.max(0) as usize])
    }
}

/// A window's class name.
pub(crate) unsafe fn class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: the buffer's length is passed.
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    wide_to_string(&buf[..n.max(0) as usize])
}

/// Process `pid`'s executable ("" when Windows won't say).
pub(crate) fn exe_path(pid: u32) -> String {
    // SAFETY: the handle is checked and closed; the buffer's length is
    // passed and updated by the call.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return String::new();
        }
        wide_to_string(&buf[..len as usize])
    }
}

/// Hidden by DWM (another virtual desktop, a suspended UWP app).
unsafe fn cloaked(hwnd: HWND) -> bool {
    let mut v: u32 = 0;
    // SAFETY: `v` is a u32, as DWMWA_CLOAKED fills.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut v as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr == 0 && v != 0
}

fn covers(r: &RECT, m: &RECT) -> bool {
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

/// Whether it covers its whole monitor (for a minimized one: where it
/// comes back to). A maximized window with a title bar is maximized, not
/// full screen, even when the taskbar hides itself.
unsafe fn fullscreen(hwnd: HWND, minimized: bool, maximized: bool) -> bool {
    // SAFETY: plain Win32 calls; every struct's size is set first.
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if mon.is_null() || GetMonitorInfoW(mon, &mut mi) == 0 {
            return false;
        }
        let mut r = RECT::default();
        if minimized {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp) == 0 {
                return false;
            }
            // Work-area coordinates: moved to the screen's.
            r = wp.rcNormalPosition;
            let (dx, dy) = (
                mi.rcWork.left - mi.rcMonitor.left,
                mi.rcWork.top - mi.rcMonitor.top,
            );
            r.left += dx;
            r.right += dx;
            r.top += dy;
            r.bottom += dy;
        } else if GetWindowRect(hwnd, &mut r) == 0 {
            return false;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let captioned = style & WS_CAPTION == WS_CAPTION;
        covers(&r, &mi.rcMonitor) && !(maximized && captioned)
    }
}

/// One listed window, or `None` when it isn't an app window.
unsafe fn describe(
    hwnd: HWND,
    shell: HWND,
    front: HWND,
    paths: &mut HashMap<u32, String>,
) -> Option<WindowInfo> {
    // SAFETY: plain Win32 queries on a handle EnumWindows gave.
    unsafe {
        if hwnd == shell || IsWindowVisible(hwnd) == 0 {
            return None;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW != 0 {
            return None;
        }
        if !GetWindow(hwnd, GW_OWNER).is_null() && ex & WS_EX_APPWINDOW == 0 {
            return None;
        }
        if cloaked(hwnd) || SHELL_CLASSES.contains(&class(hwnd).as_str()) {
            return None;
        }
        let title = title(hwnd);
        if title.trim().is_empty() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let path = paths.entry(pid).or_insert_with(|| exe_path(pid)).clone();
        let minimized = IsIconic(hwnd) != 0;
        let maximized = !minimized && IsZoomed(hwnd) != 0;
        Some(WindowInfo {
            id: id_of(hwnd),
            title,
            path,
            pid,
            shown: if minimized {
                Shown::Minimized
            } else if maximized {
                Shown::Maximized
            } else {
                Shown::Normal
            },
            fullscreen: fullscreen(hwnd, minimized, maximized),
            foreground: hwnd == front,
        })
    }
}

/// Try hard to put `hwnd` in the foreground; whether it is.
unsafe fn force_foreground(hwnd: HWND) -> bool {
    // SAFETY: plain Win32 calls; the input attach is undone before return.
    unsafe {
        if SetForegroundWindow(hwnd) != 0 && GetForegroundWindow() == hwnd {
            return true;
        }
        // AttachThreadInput needs this thread to have a message queue.
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        let me = GetCurrentThreadId();
        let front = GetForegroundWindow();
        let front_thread = if front.is_null() {
            0
        } else {
            GetWindowThreadProcessId(front, std::ptr::null_mut())
        };
        // Not onto a hung foreground thread (that could wait on it).
        let attached = front_thread != 0
            && front_thread != me
            && IsHungAppWindow(front) == 0
            && AttachThreadInput(me, front_thread, 1) != 0;
        // To the top of the z-order, without waiting on its thread.
        SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
        );
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(me, front_thread, 0);
        }
        if GetForegroundWindow() == hwnd {
            return true;
        }
        // A lone ALT key-up: our "last input", without pressing anything.
        let mut input = INPUT {
            r#type: INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki = KEYBDINPUT {
            wVk: VK_MENU,
            wScan: 0,
            dwFlags: KEYEVENTF_KEYUP,
            time: 0,
            dwExtraInfo: 0,
        };
        SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        SetForegroundWindow(hwnd);
        GetForegroundWindow() == hwnd
    }
}

/// Flash `hwnd`'s taskbar button until it's brought up.
unsafe fn flash(hwnd: HWND) {
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: the struct's size is set.
    unsafe {
        FlashWindowEx(&info);
    }
}

impl WindowBackend for Win32 {
    fn list(&self) -> Result<Vec<WindowInfo>, String> {
        let mut handles: Vec<HWND> = Vec::new();
        // SAFETY: `collect` only pushes to `handles`, alive for the call.
        let ok = unsafe { EnumWindows(Some(collect), &mut handles as *mut Vec<HWND> as LPARAM) };
        if ok == 0 {
            return Err(format!(
                "Windows wouldn't list its windows: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut paths = HashMap::new();
        // SAFETY: plain Win32 queries.
        let (shell, front) = unsafe { (GetShellWindow(), GetForegroundWindow()) };
        Ok(handles
            .into_iter()
            // SAFETY: handles from EnumWindows (a closed one just fails
            // the queries).
            .filter_map(|h| unsafe { describe(h, shell, front, &mut paths) })
            .collect())
    }

    fn act(&self, id: u64, pid: u32, action: Action) -> Result<Outcome, String> {
        let hwnd = hwnd_of(id);
        // SAFETY: plain Win32 calls on a window handle (a stale one fails
        // IsWindow, a reused one the process check: both reported gone,
        // untouched). Only the async calls touch it, so a hung app can't
        // hold this thread.
        unsafe {
            if IsWindow(hwnd) == 0 {
                return Ok(Outcome::Gone);
            }
            let mut owner = 0u32;
            GetWindowThreadProcessId(hwnd, &mut owner);
            if owner != pid {
                return Ok(Outcome::Gone);
            }
            if IsHungAppWindow(hwnd) != 0 {
                return Ok(Outcome::Hung);
            }
            let was_min = IsIconic(hwnd) != 0;
            let was_max = IsZoomed(hwnd) != 0;
            let outcome = match action {
                Action::Minimize => {
                    ShowWindowAsync(hwnd, SW_MINIMIZE);
                    std::thread::sleep(LET_GO);
                    if IsWindow(hwnd) == 0 {
                        Outcome::Gone
                    } else if GetForegroundWindow() == hwnd && IsIconic(hwnd) == 0 {
                        Outcome::WontLetGo
                    } else if IsIconic(hwnd) != 0 {
                        Outcome::Done
                    } else {
                        Outcome::NoEffect
                    }
                }
                Action::Restore => {
                    ShowWindowAsync(hwnd, SW_RESTORE);
                    std::thread::sleep(SETTLE);
                    let changed = (was_min && IsIconic(hwnd) == 0)
                        || (!was_min && was_max && IsZoomed(hwnd) == 0);
                    if changed {
                        Outcome::Done
                    } else {
                        Outcome::NoEffect
                    }
                }
                Action::Maximize => {
                    ShowWindowAsync(hwnd, SW_MAXIMIZE);
                    std::thread::sleep(SETTLE);
                    if IsZoomed(hwnd) != 0 {
                        Outcome::Done
                    } else {
                        Outcome::NoEffect
                    }
                }
                Action::BringUp => {
                    if was_min {
                        ShowWindowAsync(hwnd, SW_RESTORE);
                    }
                    let front = force_foreground(hwnd);
                    std::thread::sleep(SETTLE);
                    if front || GetForegroundWindow() == hwnd {
                        Outcome::Done
                    } else {
                        flash(hwnd);
                        Outcome::Flashed
                    }
                }
            };
            Ok(outcome)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look at the real desktop (no window is touched): `cargo test -p
    /// vibe-jarvis --lib desktop::win -- --ignored --nocapture` on
    /// Windows.
    #[test]
    #[ignore = "needs a real desktop"]
    fn lists_the_desktop() {
        let all = Win32.list().expect("EnumWindows");
        let apps = crate::desktop::apps(&all, std::process::id());
        eprintln!("{}", crate::desktop::list_text(&apps));
        assert!(all.iter().all(|w| !w.title.trim().is_empty()));
    }
}
