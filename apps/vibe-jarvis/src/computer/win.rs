//! [`ScreenBackend`] in plain Win32. Every call runs with its thread
//! per-monitor DPI aware (`SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2)`,
//! put back after), so monitors, window rectangles, captures and the
//! pointer are all in real pixels whatever each monitor's scaling; the
//! rest of the process (the tray, the Ask box) keeps its own awareness.
//!
//! - Monitors: `EnumDisplayMonitors` + `GetMonitorInfoW` +
//!   `GetDpiForMonitor`.
//! - The screen: GDI `BitBlt(SRCCOPY | CAPTUREBLT)` from the screen DC
//!   into a top-down 32-bit DIB section. A window: `PrintWindow(
//!   PW_RENDERFULLCONTENT)` (it draws even when covered, and DirectX /
//!   Chromium content too), falling back to the screen under its
//!   rectangle when that fails or comes back blank.
//! - Input: `SetCursorPos` (exact real pixels) plus a zero relative
//!   move (so apps see a mouse move), buttons, the wheel and keys through
//!   `SendInput` (keys with their scan codes, the extended flag for the
//!   navigation keys), text as `KEYEVENTF_UNICODE` key presses. Windows'
//!   own rules stay: no input reaches a window of an app running as
//!   administrator (UIPI) or the secure desktop.
//! - Focus: `GetGUIThreadInfo` for the focused control (a Win32 Edit
//!   with `ES_PASSWORD` is a password field), then UI Automation's
//!   `IsPassword` on the focused element (on its own thread, at most
//!   [`UIA_WAIT`]: a hung app can't hold the call); the secure desktop is
//!   `OpenInputDesktop` failing or not being "Default".

use std::ffi::c_void;
use std::sync::mpsc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush, GetDC, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW,
    SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GA_ROOT, GUITHREADINFO, GWL_STYLE, GetAncestor, GetForegroundWindow,
    GetGUIThreadInfo, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    MONITORINFOF_PRIMARY, PW_RENDERFULLCONTENT, SetCursorPos, WindowFromPoint,
};

use super::{Bitmap, Button, Focus, Monitor, Rect, ScreenBackend, Step};
use crate::desktop::win::{class, exe_path, title};

/// The longest UI Automation may take to say whether the focused
/// control is a password field.
const UIA_WAIT: Duration = Duration::from_millis(1500);

/// The real screen and input.
pub struct Win32;

fn hwnd_of(id: u64) -> HWND {
    id as usize as HWND
}

fn id_of(hwnd: HWND) -> u64 {
    hwnd as usize as u64
}

fn rect_of(r: &RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn os_error(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

/// Run `f` with this thread per-monitor DPI aware (real pixels); the
/// thread's own awareness is put back however `f` ends.
fn real_pixels<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
    impl Drop for Restore {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: puts back this thread's own DPI awareness.
                unsafe { SetThreadDpiAwarenessContext(self.0) };
            }
        }
    }
    // SAFETY: sets this thread's DPI awareness only (restored on drop).
    let _restore = Restore(unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    });
    f()
}

unsafe extern "system" fn monitor_cb(
    hmon: HMONITOR,
    _dc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> windows_sys::core::BOOL {
    // SAFETY: `lparam` is the Vec `monitors` passed, alive for the call.
    let out = unsafe { &mut *(lparam as *mut Vec<Monitor>) };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: the struct's size is set; MONITORINFOEXW starts with a
    // MONITORINFO.
    let ok =
        unsafe { GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>()) };
    if ok == 0 {
        return 1;
    }
    let (mut dx, mut dy) = (0u32, 0u32);
    // SAFETY: plain query on a monitor handle the enumeration gave.
    let dpi = if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) } == 0 {
        dx
    } else {
        96
    };
    let len = mi.szDevice.iter().position(|c| *c == 0).unwrap_or(32);
    out.push(Monitor {
        rect: rect_of(&mi.monitorInfo.rcMonitor),
        primary: mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        dpi,
        name: String::from_utf16_lossy(&mi.szDevice[..len]),
    });
    1
}

/// A top-down 32-bit DIB of `w`×`h` selected into a memory DC, filled by
/// `draw(mem_dc)`; its pixels.
unsafe fn with_dib(w: i32, h: i32, draw: impl FnOnce(HDC, HDC) -> bool) -> Result<Bitmap, String> {
    if w <= 0 || h <= 0 {
        return Err("nothing to capture (zero size)".into());
    }
    // SAFETY: every GDI object made here is released before return; the
    // DIB's bits are read while it's alive, sized w*h*4.
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return Err(os_error("GetDC"));
        }
        let mem = CreateCompatibleDC(screen);
        if mem.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err(os_error("CreateCompatibleDC"));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(
            mem,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if dib.is_null() || bits.is_null() {
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            return Err(os_error("CreateDIBSection"));
        }
        let old = SelectObject(mem, dib);
        let drawn = draw(mem, screen);
        GdiFlush();
        let len = (w as usize) * (h as usize) * 4;
        let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec();
        SelectObject(mem, old);
        DeleteObject(dib);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        if !drawn {
            return Err(os_error("the capture failed"));
        }
        Ok(Bitmap {
            width: w as u32,
            height: h as u32,
            bgra,
        })
    }
}

/// The screen's pixels under `r`.
fn grab_screen(r: Rect) -> Result<Bitmap, String> {
    // SAFETY: a blit from the screen DC into the DIB `with_dib` made.
    unsafe {
        with_dib(r.width(), r.height(), |mem, screen| {
            BitBlt(
                mem,
                0,
                0,
                r.width(),
                r.height(),
                screen,
                r.left,
                r.top,
                SRCCOPY | CAPTUREBLT,
            ) != 0
        })
    }
}

/// Window `id` is still `pid`'s.
unsafe fn owned(hwnd: HWND, pid: u32) -> bool {
    // SAFETY: plain queries on a handle (a stale one fails IsWindow).
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner);
        owner == pid
    }
}

/// Whether the focused element is a password field, by UI Automation
/// (`None`: it couldn't tell in time).
fn uia_password() -> Option<bool> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("jarvis-uia".into())
        .spawn(move || {
            use windows::Win32::System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            };
            use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
            // SAFETY: COM initialised on this thread for the calls below,
            // uninitialised after every interface is dropped.
            let answer = unsafe {
                let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                let answer = (|| -> windows::core::Result<bool> {
                    let uia: IUIAutomation =
                        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
                    let el = uia.GetFocusedElement()?;
                    Ok(el.CurrentIsPassword()?.as_bool())
                })();
                if init {
                    CoUninitialize();
                }
                answer.ok()
            };
            let _ = tx.send(answer);
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(UIA_WAIT).ok().flatten()
}

/// Whether `process`'s token is elevated (`None`: its token can't be
/// read, as an elevated process's isn't from a normal one).
unsafe fn token_elevated(process: HANDLE) -> Option<bool> {
    // SAFETY: the token handle is checked and closed; the struct's size
    // is passed.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut e as *mut TOKEN_ELEVATION).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        (ok != 0).then_some(e.TokenIsElevated != 0)
    }
}

/// Process `pid` runs as administrator and this one doesn't (UIPI drops
/// our input to it).
fn foreign_admin(pid: u32) -> bool {
    // SAFETY: the process handle is checked and closed.
    unsafe {
        if token_elevated(GetCurrentProcess()) == Some(true) {
            return false;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // Not even that: a protected or elevated process.
            return true;
        }
        let elevated = token_elevated(h);
        CloseHandle(h);
        // An unreadable token: elevated (a normal app's always reads).
        elevated != Some(false)
    }
}

/// The input desktop isn't the user's ("Default"): UAC, the lock screen.
fn secure_desktop() -> bool {
    // SAFETY: the desktop handle is checked and closed; the name buffer's
    // size is passed.
    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk.is_null() {
            return true;
        }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desk,
            UOI_NAME,
            buf.as_mut_ptr().cast::<c_void>(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        );
        CloseDesktop(desk);
        if ok == 0 {
            return false;
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        !String::from_utf16_lossy(&buf[..len]).eq_ignore_ascii_case("default")
    }
}

/// Keys that need `KEYEVENTF_EXTENDEDKEY` (the navigation block, the
/// Windows and menu keys, right Ctrl/Alt).
fn extended(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

fn send(inputs: &[INPUT]) -> Result<(), String> {
    // SAFETY: the slice's length and the struct's size are passed.
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if n as usize == inputs.len() {
        Ok(())
    } else {
        Err(format!(
            "Windows blocked the input ({}): the window in front may run as administrator, or \
             the secure desktop is up",
            std::io::Error::last_os_error()
        ))
    }
}

fn mouse(flags: u32, data: u32) -> INPUT {
    let mut i = INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    };
    i.Anonymous.mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: data,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    i
}

fn keyboard(vk: u16, scan: u16, flags: u32) -> INPUT {
    let mut i = INPUT {
        r#type: INPUT_KEYBOARD,
        ..Default::default()
    };
    i.Anonymous.ki = KEYBDINPUT {
        wVk: vk,
        wScan: scan,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    i
}

impl ScreenBackend for Win32 {
    fn monitors(&self) -> Result<Vec<Monitor>, String> {
        real_pixels(|| {
            let mut out: Vec<Monitor> = Vec::new();
            // SAFETY: the callback only pushes to `out`, alive for the call.
            let ok = unsafe {
                EnumDisplayMonitors(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    Some(monitor_cb),
                    &mut out as *mut Vec<Monitor> as LPARAM,
                )
            };
            if ok == 0 && out.is_empty() {
                return Err(os_error("EnumDisplayMonitors"));
            }
            Ok(out)
        })
    }

    fn capture_rect(&self, rect: Rect) -> Result<Bitmap, String> {
        real_pixels(|| grab_screen(rect))
    }

    fn capture_window(&self, id: u64, pid: u32) -> Result<Option<(Rect, Bitmap)>, String> {
        real_pixels(|| {
            let hwnd = hwnd_of(id);
            // SAFETY: plain Win32 on a handle checked to be `pid`'s; the
            // DIB is `with_dib`'s.
            unsafe {
                if !owned(hwnd, pid) {
                    return Ok(None);
                }
                if IsIconic(hwnd) != 0 {
                    return Err(
                        "That window is minimized, so there's nothing to see: bring it up first \
                         (the window tool)."
                            .into(),
                    );
                }
                let mut r = RECT::default();
                if GetWindowRect(hwnd, &mut r) == 0 {
                    return Ok(None);
                }
                let rect = rect_of(&r);
                let printed = with_dib(rect.width(), rect.height(), |mem, _| {
                    PrintWindow(hwnd, mem, PW_RENDERFULLCONTENT) != 0
                });
                let bmp = match printed {
                    Ok(b) if b.bgra.chunks(4).any(|p| p[0] | p[1] | p[2] != 0) => b,
                    // Failed, or blank: what's on the screen there.
                    _ => grab_screen(rect)?,
                };
                Ok(Some((rect, bmp)))
            }
        })
    }

    fn window_rect(&self, id: u64, pid: u32) -> Result<Option<Rect>, String> {
        real_pixels(|| {
            let hwnd = hwnd_of(id);
            // SAFETY: plain queries on a handle checked to be `pid`'s.
            unsafe {
                if !owned(hwnd, pid) || IsIconic(hwnd) != 0 {
                    return Ok(None);
                }
                let mut r = RECT::default();
                if GetWindowRect(hwnd, &mut r) == 0 {
                    return Ok(None);
                }
                Ok(Some(rect_of(&r)))
            }
        })
    }

    fn window_at(&self, x: i32, y: i32) -> Result<Option<(u64, u32)>, String> {
        real_pixels(|| {
            // SAFETY: plain queries.
            unsafe {
                let hit = WindowFromPoint(POINT { x, y });
                if hit.is_null() {
                    return Ok(None);
                }
                let root = GetAncestor(hit, GA_ROOT);
                let root = if root.is_null() { hit } else { root };
                let mut pid = 0u32;
                GetWindowThreadProcessId(root, &mut pid);
                Ok(Some((id_of(root), pid)))
            }
        })
    }

    fn focus(&self) -> Result<Focus, String> {
        let secure = secure_desktop();
        // SAFETY: plain queries on the foreground window and its thread.
        let mut f = unsafe {
            let front = GetForegroundWindow();
            let mut f = Focus {
                secure,
                ..Default::default()
            };
            if front.is_null() {
                return Ok(f);
            }
            let mut pid = 0u32;
            let thread = GetWindowThreadProcessId(front, &mut pid);
            f.pid = pid;
            f.title = title(front);
            f.class = class(front);
            f.path = exe_path(pid);
            f.elevated = foreign_admin(pid);
            let mut gti = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(thread, &mut gti) != 0 && !gti.hwndFocus.is_null() {
                f.control_class = class(gti.hwndFocus);
                let style = GetWindowLongW(gti.hwndFocus, GWL_STYLE);
                if f.control_class.eq_ignore_ascii_case("edit") && style & ES_PASSWORD != 0 {
                    f.password = Some(true);
                }
            }
            f
        };
        if f.password.is_none() && !secure {
            f.password = uia_password();
        }
        Ok(f)
    }

    fn input(&self, step: &Step) -> Result<(), String> {
        real_pixels(|| match *step {
            Step::MoveTo(x, y) => {
                // SAFETY: plain call; real pixels on this thread.
                if unsafe { SetCursorPos(x, y) } == 0 {
                    return Err(os_error("SetCursorPos"));
                }
                // A move event where the pointer now is (apps that wait
                // for one: hover menus, drags).
                send(&[mouse(MOUSEEVENTF_MOVE, 0)])
            }
            Step::Button(b, down) => {
                let flags = match (b, down) {
                    (Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
                    (Button::Left, false) => MOUSEEVENTF_LEFTUP,
                    (Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
                    (Button::Right, false) => MOUSEEVENTF_RIGHTUP,
                    (Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
                };
                send(&[mouse(flags, 0)])
            }
            Step::Wheel {
                vertical,
                horizontal,
            } => {
                let mut inputs = Vec::new();
                if vertical != 0 {
                    inputs.push(mouse(MOUSEEVENTF_WHEEL, vertical as u32));
                }
                if horizontal != 0 {
                    inputs.push(mouse(MOUSEEVENTF_HWHEEL, horizontal as u32));
                }
                send(&inputs)
            }
            Step::Key(vk, down) => {
                // SAFETY: a pure lookup.
                let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
                let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
                if extended(vk) {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                send(&[keyboard(vk, scan, flags)])
            }
            Step::Char(unit) => send(&[
                keyboard(0, unit, KEYEVENTF_UNICODE),
                keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ]),
            Step::Pause(_) => Ok(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look at the real screen (nothing is clicked or typed): `cargo
    /// test -p vibe-jarvis --lib computer::win -- --ignored --nocapture`
    /// on Windows.
    #[test]
    #[ignore = "needs a real desktop"]
    fn captures_the_screen_and_reads_the_focus() {
        let ms = Win32.monitors().expect("monitors");
        eprintln!("{ms:#?}");
        let all = super::super::virtual_screen(&ms).expect("a monitor");
        let bmp = Win32.capture_rect(all).expect("capture");
        let enc = super::super::encode(&bmp).expect("encode");
        eprintln!(
            "{}x{} -> {}x{} {} ({} bytes)",
            bmp.width, bmp.height, enc.width, enc.height, enc.image.mime_type, enc.bytes
        );
        eprintln!("{:#?}", Win32.focus().expect("focus"));
    }
}
