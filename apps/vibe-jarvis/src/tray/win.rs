//! The Windows tray icon, menu, balloons and the "Ask Jarvis…" box, in
//! plain Win32 (no extra crates). Everything here runs on the thread that
//! called [`run`]; other threads reach it through [`TrayUi`], which
//! queues a message and wakes the window.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;
use vibe_client::jarvis::{EarsState, Health, VoiceState};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{DEFAULT_GUI_FONT, GetStockObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, SetFocus, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{Command, MIC_LOST_RGB, health_rgb, icon_pixels};
use crate::ui::Ui;

const WM_TRAY: u32 = WM_APP + 1;
const WM_WAKE: u32 = WM_APP + 2;
/// The balloon was clicked (`NIN_BALLOONUSERCLICK`, legacy callback).
const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;

const ID_ASK: usize = 10;
const ID_PANEL: usize = 11;
const ID_INSTALL: usize = 12;
const ID_RECHECK: usize = 13;
const ID_AUTOSTART: usize = 14;
const ID_QUIT: usize = 15;
const ID_STOP: usize = 16;
const ID_VOICE_NOTE: usize = 17;
const ID_LISTEN: usize = 18;
const ID_ENROLL: usize = 19;
const ID_MUTE: usize = 20;
/// The push-to-talk hotkey's id (`RegisterHotKey`).
const HOTKEY_ID: i32 = 1;
/// The computer-use panic stop's hotkey id.
const PANIC_ID: i32 = 2;
const ID_EDIT: usize = 100;
const IDOK_: usize = 1;
const IDCANCEL_: usize = 2;

/// Messages for the tray thread.
enum UiMsg {
    Toast {
        title: String,
        text: String,
    },
    Health {
        health: Health,
        tip: String,
    },
    ClaudeMissing(bool),
    Voice {
        state: VoiceState,
        detail: String,
    },
    Hotkey(String),
    PanicHotkey(String),
    Ears {
        state: EarsState,
        muted_until_ms: u64,
    },
    Quit,
}

/// The [`Ui`] the core holds: queues for the tray thread.
pub struct TrayUi {
    hwnd: AtomicPtr<std::ffi::c_void>,
    queue: Mutex<VecDeque<UiMsg>>,
}

impl Default for TrayUi {
    fn default() -> Self {
        Self {
            hwnd: AtomicPtr::new(std::ptr::null_mut()),
            queue: Mutex::new(VecDeque::new()),
        }
    }
}

impl TrayUi {
    fn push(&self, msg: UiMsg) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(msg);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_WAKE, 0, 0) };
        }
    }
}

impl Ui for TrayUi {
    fn toast(&self, title: &str, text: &str) {
        self.push(UiMsg::Toast {
            title: title.into(),
            text: text.into(),
        });
    }

    fn health(&self, health: Health, tip: &str) {
        self.push(UiMsg::Health {
            health,
            tip: tip.into(),
        });
    }

    fn quit(&self) {
        self.push(UiMsg::Quit);
    }

    /// Show or hide the "Install Claude Code…" items.
    fn claude_missing(&self, missing: bool) {
        self.push(UiMsg::ClaudeMissing(missing));
    }

    /// "Stop talking" while he talks; the voice's trouble in the menu and
    /// the tooltip.
    fn voice(&self, state: VoiceState, detail: &str) {
        self.push(UiMsg::Voice {
            state,
            detail: detail.into(),
        });
    }

    /// The microphone's state (grey icon while it's gone), muted or not.
    fn ears(&self, state: EarsState, _detail: &str, muted_until_ms: u64) {
        self.push(UiMsg::Ears {
            state,
            muted_until_ms,
        });
    }

    /// (Re)register the push-to-talk hotkey.
    fn hotkey(&self, spec: &str) {
        self.push(UiMsg::Hotkey(spec.into()));
    }

    /// (Re)register the computer-use panic stop's hotkey.
    fn panic_hotkey(&self, spec: &str) {
        self.push(UiMsg::PanicHotkey(spec.into()));
    }
}

struct State {
    ui: Arc<TrayUi>,
    commands: UnboundedSender<Command>,
    exe: PathBuf,
    hwnd: HWND,
    /// Ok, host down, brain down, no microphone (grey).
    icons: [HICON; 4],
    health: Health,
    tip: String,
    claude_missing: bool,
    voice: VoiceState,
    voice_detail: String,
    /// The push-to-talk hotkey registered ("" none).
    hotkey: String,
    ears: EarsState,
    muted_until_ms: u64,
    ask: HWND,
    ask_edit: HWND,
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Copy `s` into a fixed UTF-16 buffer (cut, NUL-terminated).
fn fill(buf: &mut [u16], s: &str) {
    let mut n = 0;
    for (i, u) in s.encode_utf16().take(buf.len() - 1).enumerate() {
        buf[i] = u;
        n = i + 1;
    }
    buf[n] = 0;
}

fn health_index(h: Health) -> usize {
    match h {
        Health::Ok => 0,
        Health::HostDown => 1,
        Health::BrainDown => 2,
    }
}

/// The icon to show: grey while the microphone is gone, else the health's.
fn icon_index(s: &State) -> usize {
    if s.ears == EarsState::MicLost {
        3
    } else {
        health_index(s.health)
    }
}

fn make_icon(rgb: [u8; 3]) -> HICON {
    const SIZE: u32 = 32;
    let xor = icon_pixels(SIZE, rgb);
    // All-zero AND mask: the alpha channel decides.
    let and = vec![0u8; (SIZE * SIZE / 8) as usize];
    unsafe {
        CreateIcon(
            GetModuleHandleW(std::ptr::null()),
            SIZE as i32,
            SIZE as i32,
            1,
            32,
            and.as_ptr(),
            xor.as_ptr(),
        )
    }
}

fn base_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid
}

/// The tooltip: the health's, and the voice's trouble.
fn full_tip(s: &State) -> String {
    format!(
        "{}{}{}{}",
        if vibe_client::target::is_dev_remote() {
            "(dev) "
        } else {
            ""
        },
        s.tip,
        crate::ui::voice_tip(s.voice),
        crate::ui::ears_tip(s.ears, s.muted_until_ms)
    )
}

fn add_icon(s: &State) {
    let mut nid = base_nid(s.hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = s.icons[icon_index(s)];
    fill(&mut nid.szTip, &full_tip(s));
    if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } == 0 {
        log::warn!("tray: adding the icon failed");
    }
}

fn update_icon(s: &State) {
    let mut nid = base_nid(s.hwnd);
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = s.icons[icon_index(s)];
    fill(&mut nid.szTip, &full_tip(s));
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

fn balloon(s: &State, title: &str, text: &str) {
    let mut nid = base_nid(s.hwnd);
    nid.uFlags = NIF_INFO;
    fill(&mut nid.szInfoTitle, title);
    fill(&mut nid.szInfo, text);
    nid.dwInfoFlags = NIIF_INFO;
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

/// A 1×1, fully transparent, click-through window titled "Vibe Jarvis",
/// owned by the hidden tray window (so it's not on the taskbar), that
/// never takes focus. It exists so OBS's "Application Audio Capture"
/// lists vibe-jarvis.exe: OBS only offers processes with a visible,
/// non-tool, top-level window.
unsafe fn audio_window(hinst: windows_sys::Win32::Foundation::HINSTANCE, owner: HWND) {
    let class = wide("VibeJarvisAudio");
    let mut wc: WNDCLASSW = unsafe { std::mem::zeroed() };
    wc.lpfnWndProc = Some(DefWindowProcW);
    wc.hInstance = hinst;
    wc.lpszClassName = class.as_ptr();
    unsafe { RegisterClassW(&wc) };
    let title = wide("Vibe Jarvis");
    let hw = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            owner,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        )
    };
    if hw.is_null() {
        log::warn!(
            "the window for OBS audio capture: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    unsafe {
        SetLayeredWindowAttributes(hw, 0, 0, LWA_ALPHA);
        ShowWindow(hw, SW_SHOWNOACTIVATE);
    }
    log::info!("window for OBS audio capture: \"Vibe Jarvis\" (vibe-jarvis.exe)");
}

/// Run the tray until Quit. `commands` reaches the core.
pub fn run(
    ui: Arc<TrayUi>,
    commands: UnboundedSender<Command>,
    exe: PathBuf,
) -> anyhow::Result<()> {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide("VibeJarvisTray");
        let ask_class = wide("VibeJarvisAsk");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(tray_proc);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        if RegisterClassW(&wc) == 0 {
            anyhow::bail!("RegisterClassW failed: {}", std::io::Error::last_os_error());
        }
        let mut ac: WNDCLASSW = std::mem::zeroed();
        ac.lpfnWndProc = Some(ask_proc);
        ac.hInstance = hinst;
        ac.lpszClassName = ask_class.as_ptr();
        ac.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        // COLOR_BTNFACE + 1
        ac.hbrBackground = (15 + 1) as _;
        RegisterClassW(&ac);
        let title = wide("Vibe Jarvis");
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            anyhow::bail!(
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            );
        }
        audio_window(hinst, hwnd);
        let state = State {
            ui: Arc::clone(&ui),
            commands,
            exe,
            hwnd,
            icons: [
                make_icon(health_rgb(Health::Ok)),
                make_icon(health_rgb(Health::HostDown)),
                make_icon(health_rgb(Health::BrainDown)),
                make_icon(MIC_LOST_RGB),
            ],
            health: Health::Ok,
            tip: crate::ui::health_tip(Health::Ok).into(),
            claude_missing: false,
            voice: VoiceState::Off,
            voice_detail: String::new(),
            hotkey: String::new(),
            ears: EarsState::Off,
            muted_until_ms: 0,
            ask: std::ptr::null_mut(),
            ask_edit: std::ptr::null_mut(),
            taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
        };
        add_icon(&state);
        STATE.with(|s| *s.borrow_mut() = Some(state));
        ui.hwnd.store(hwnd, Ordering::SeqCst);
        // Whatever was queued before the window existed.
        PostMessageW(hwnd, WM_WAKE, 0, 0);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            let ask = with_state(|s| s.ask).unwrap_or(std::ptr::null_mut());
            if !ask.is_null() && IsDialogMessageW(ask, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        ui.hwnd.store(std::ptr::null_mut(), Ordering::SeqCst);
        STATE.with(|s| s.borrow_mut().take());
    }
    Ok(())
}

fn send(cmd: Command) {
    with_state(|s| {
        let _ = s.commands.send(cmd);
    });
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lparam as u32 {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                WM_LBUTTONUP => open_ask(),
                WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => send(Command::OpenPanel),
                _ => {}
            }
            0
        }
        WM_WAKE => {
            drain();
            0
        }
        WM_HOTKEY if wparam as i32 == HOTKEY_ID => {
            send(Command::Listen);
            0
        }
        WM_HOTKEY if wparam as i32 == PANIC_ID => {
            send(Command::PanicStop);
            0
        }
        WM_DESTROY => {
            with_state(|s| {
                let nid = base_nid(s.hwnd);
                unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
            });
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => {
            if with_state(|s| s.taskbar_created == msg && msg != 0) == Some(true) {
                // Explorer restarted: put the icon back.
                with_state(|s| add_icon(s));
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Handle what the core queued.
fn drain() {
    let Some(ui) = with_state(|s| Arc::clone(&s.ui)) else {
        return;
    };
    loop {
        let next = ui
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(msg) = next else { break };
        match msg {
            UiMsg::Toast { title, text } => {
                with_state(|s| balloon(s, &title, &text));
            }
            UiMsg::Health { health, tip } => {
                with_state(|s| {
                    s.health = health;
                    s.tip = tip;
                    update_icon(s);
                });
            }
            UiMsg::ClaudeMissing(m) => {
                with_state(|s| s.claude_missing = m);
            }
            UiMsg::Voice { state, detail } => {
                with_state(|s| {
                    s.voice = state;
                    s.voice_detail = detail;
                    update_icon(s);
                });
            }
            UiMsg::Ears {
                state,
                muted_until_ms,
            } => {
                with_state(|s| {
                    s.ears = state;
                    s.muted_until_ms = muted_until_ms;
                    update_icon(s);
                });
            }
            UiMsg::Hotkey(spec) => {
                with_state(|s| register_hotkey(s, &spec));
            }
            UiMsg::PanicHotkey(spec) => {
                with_state(|s| register_panic_hotkey(s, &spec));
            }
            UiMsg::Quit => {
                let hwnd = with_state(|s| s.hwnd);
                if let Some(hwnd) = hwnd {
                    let ask = with_state(|s| s.ask).unwrap_or(std::ptr::null_mut());
                    unsafe {
                        if !ask.is_null() {
                            DestroyWindow(ask);
                        }
                        DestroyWindow(hwnd);
                    }
                }
                return;
            }
        }
    }
}

/// Register `spec` as the push-to-talk hotkey, in place of the last one.
/// Works over fullscreen games (it is a system-wide hotkey), unless
/// another app holds the same combination.
fn register_hotkey(s: &mut State, spec: &str) {
    unsafe { UnregisterHotKey(s.hwnd, HOTKEY_ID) };
    s.hotkey.clear();
    if spec.trim().is_empty() {
        return;
    }
    match crate::ears::hotkey::parse(spec) {
        Ok(h) => {
            if unsafe { RegisterHotKey(s.hwnd, HOTKEY_ID, h.modifiers(), h.vk) } == 0 {
                let e = std::io::Error::last_os_error();
                log::warn!("tray: couldn't register the hotkey {spec}: {e}");
                balloon(
                    s,
                    "Jarvis",
                    &format!(
                        "Couldn't take the push-to-talk hotkey {spec} (another app may have it). \
                         Pick another in my panel's Ears tab."
                    ),
                );
            } else {
                log::info!("tray: push-to-talk hotkey {spec}");
                s.hotkey = spec.to_string();
            }
        }
        Err(e) => log::warn!("tray: hotkey {spec}: {e}"),
    }
}

/// Register `spec` as the computer-use panic stop (Ctrl+Alt+Esc by
/// default): a system-wide hotkey, so it works whatever is in front.
fn register_panic_hotkey(s: &mut State, spec: &str) {
    unsafe { UnregisterHotKey(s.hwnd, PANIC_ID) };
    if spec.trim().is_empty() {
        return;
    }
    match crate::ears::hotkey::parse(spec) {
        Ok(h) => {
            if unsafe { RegisterHotKey(s.hwnd, PANIC_ID, h.modifiers(), h.vk) } == 0 {
                let e = std::io::Error::last_os_error();
                log::warn!("tray: couldn't register the panic hotkey {spec}: {e}");
                balloon(
                    s,
                    "Jarvis",
                    &format!(
                        "Couldn't take the panic-stop hotkey {spec} (another app may have it). \
                         \"Stop\" or \"hold up\" still stops me; pick another key in jarvis.json \
                         (computer.panic_hotkey)."
                    ),
                );
            } else {
                log::info!("tray: panic-stop hotkey {spec}");
            }
        }
        Err(e) => log::warn!("tray: panic hotkey {spec}: {e}"),
    }
}

fn show_menu(hwnd: HWND) {
    let Some((missing, exe, voice, voice_detail, hotkey, muted_until)) = with_state(|s| {
        (
            s.claude_missing,
            s.exe.clone(),
            s.voice,
            s.voice_detail.clone(),
            s.hotkey.clone(),
            s.muted_until_ms,
        )
    }) else {
        return;
    };
    let autostart = crate::autostart::is_enabled(&exe);
    unsafe {
        let menu = CreatePopupMenu();
        let item = |flags: u32, id: usize, text: &str| {
            let w = wide(text);
            AppendMenuW(menu, flags, id, w.as_ptr());
        };
        item(MF_STRING, ID_ASK, "Ask Jarvis…");
        item(MF_STRING, ID_PANEL, "Open panel");
        item(
            MF_STRING,
            ID_LISTEN,
            &if hotkey.is_empty() {
                "Listen now".to_string()
            } else {
                format!("Listen now\t{hotkey}")
            },
        );
        item(
            MF_STRING
                | if voice == VoiceState::Speaking {
                    MF_ENABLED
                } else {
                    MF_GRAYED
                },
            ID_STOP,
            "Stop talking",
        );
        let muted = muted_until > vibe_client::jarvis::now_ms();
        item(
            MF_STRING,
            ID_MUTE,
            &if muted {
                format!(
                    "Unmute the wake word (muted till {})",
                    crate::context::clock(muted_until)
                )
            } else {
                "Mute the wake word for an hour".to_string()
            },
        );
        item(MF_STRING, ID_ENROLL, "Teach Jarvis my voice…");
        if voice == VoiceState::Broken {
            let why = if voice_detail.trim().is_empty() {
                "Can't talk: answers are notifications".to_string()
            } else {
                let d: String = voice_detail.chars().take(80).collect();
                format!("Can't talk: {d}")
            };
            item(MF_STRING | MF_GRAYED, ID_VOICE_NOTE, &why);
        }
        if missing {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            item(MF_STRING, ID_INSTALL, "Install Claude Code…");
            item(MF_STRING, ID_RECHECK, "Check for Claude again");
        }
        if crate::autostart::supported() {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            item(
                MF_STRING | if autostart { MF_CHECKED } else { MF_UNCHECKED },
                ID_AUTOSTART,
                "Start with Windows",
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        item(MF_STRING, ID_QUIT, "Quit");
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Without this the menu doesn't close when clicking elsewhere.
        SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as usize;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match id {
            ID_ASK => open_ask(),
            ID_PANEL => send(Command::OpenPanel),
            ID_INSTALL => send(Command::InstallClaude),
            ID_RECHECK => send(Command::RecheckClaude),
            ID_STOP => send(Command::StopSpeaking),
            ID_LISTEN => send(Command::Listen),
            ID_ENROLL => send(Command::Enroll),
            ID_MUTE => send(Command::Mute(if muted { 0 } else { 60 })),
            ID_AUTOSTART => {
                if let Err(e) = crate::autostart::set_enabled(&exe, !autostart) {
                    log::warn!("start with Windows: {e}");
                    with_state(|s| {
                        balloon(
                            s,
                            "Jarvis",
                            &format!("Couldn't change Start with Windows: {e}"),
                        )
                    });
                } else {
                    log::info!("start with Windows: {}", !autostart);
                }
            }
            ID_QUIT => send(Command::Quit),
            _ => {}
        }
    }
}

/// The "Ask Jarvis…" box: a small always-on-top window above the tray
/// with a text field; Enter asks, Escape closes.
fn open_ask() {
    let existing = with_state(|s| s.ask).unwrap_or(std::ptr::null_mut());
    unsafe {
        if !existing.is_null() {
            SetForegroundWindow(existing);
            return;
        }
        let hinst = GetModuleHandleW(std::ptr::null());
        let (w, h) = (460, 118);
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
        let x = work.right - w - 16;
        let y = work.bottom - h - 16;
        let class = wide("VibeJarvisAsk");
        let title = wide("Ask Jarvis");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            w,
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            log::warn!("ask box: {}", std::io::Error::last_os_error());
            return;
        }
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let child = |class: &str, text: &str, style: u32, x, y, cw, ch, id: usize| {
            let c = wide(class);
            let t = wide(text);
            let hw = CreateWindowExW(
                0,
                c.as_ptr(),
                t.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                cw,
                ch,
                hwnd,
                id as _,
                hinst,
                std::ptr::null(),
            );
            SendMessageW(hw, WM_SETFONT, font as usize, 1);
            hw
        };
        child(
            "STATIC",
            "What do you want to know, boss?",
            0,
            12,
            10,
            420,
            18,
            0,
        );
        let edit = child(
            "EDIT",
            "",
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            12,
            32,
            340,
            24,
            ID_EDIT,
        );
        child(
            "BUTTON",
            "Ask",
            WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            360,
            31,
            80,
            26,
            IDOK_,
        );
        with_state(|s| {
            s.ask = hwnd;
            s.ask_edit = edit;
        });
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(edit);
    }
}

unsafe extern "system" fn ask_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            match wparam & 0xffff {
                IDOK_ => {
                    let edit = with_state(|s| s.ask_edit).unwrap_or(std::ptr::null_mut());
                    let mut buf = vec![0u16; 4096];
                    let n = unsafe { GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32) };
                    let text = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                    let text = text.trim();
                    if !text.is_empty() {
                        send(Command::Ask(text.to_string()));
                    }
                    unsafe { DestroyWindow(hwnd) };
                }
                IDCANCEL_ => unsafe {
                    DestroyWindow(hwnd);
                },
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            with_state(|s| {
                s.ask = std::ptr::null_mut();
                s.ask_edit = std::ptr::null_mut();
            });
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
