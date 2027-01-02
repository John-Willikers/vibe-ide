//! Is the user at this computer? The heartbeat behind away-only phone
//! push: [`crate::notify::NotifyCenter`] samples this every couple of
//! seconds and reports it to the hosts (`ReportPresence`), every
//! [`HEARTBEAT`] and at once when it changes ([`Tracker`]).
//!
//! What counts is input anywhere on the computer, not this window's
//! focus (watching a video in a browser on the same screen still counts as
//! present while the mouse moves):
//!
//! - **idle time** from the OS: `GetLastInputInfo` on Windows,
//!   `CGEventSourceSecondsSinceLastEventType` on macOS, the X screensaver
//!   extension on Linux (best effort: loaded at run time; under Wayland it
//!   only sees X clients). Where the OS can't say, this app's own keyboard
//!   and mouse input ([`touch`]).
//! - **screen locked**: Windows (the input desktop isn't ours while the
//!   lock screen is up); elsewhere idle time covers it.
//! - **sleep**: heartbeats stop, so the hosts see them go stale. On
//!   waking, the computer counts as locked until someone touches it.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// Report at least this often.
pub const HEARTBEAT: Duration = Duration::from_secs(20);
/// Sample this often.
pub const SAMPLE: Duration = Duration::from_secs(2);
/// A wall-clock gap this much longer than [`SAMPLE`] between samples:
/// the computer slept.
const WOKE_GAP: Duration = Duration::from_secs(20);

static LAST_INPUT: Mutex<Option<Instant>> = Mutex::new(None);

/// This app saw keyboard or mouse input (the fallback idle time).
pub fn touch() {
    *LAST_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// How long since the user typed or clicked in this app (`None`: not
/// yet): a Jarvis follow doesn't switch under a busy user.
pub fn since_app_input() -> Option<Duration> {
    LAST_INPUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|t| t.elapsed())
}

/// Idle time by this app's own input (since start when none yet).
fn app_idle(started: Instant) -> Duration {
    let last = *LAST_INPUT.lock().unwrap_or_else(|e| e.into_inner());
    last.unwrap_or(started).elapsed()
}

/// One look at the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub idle: Duration,
    pub locked: bool,
}

/// The OS's idle time and lock state, falling back to this app's input.
pub fn sample(started: Instant) -> Sample {
    let idle = os::idle().unwrap_or_else(|| app_idle(started));
    Sample {
        idle,
        locked: os::locked(),
    }
}

/// What to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub idle_secs: u32,
    pub locked: bool,
}

/// Decides when a sample is worth reporting: the first, then every
/// [`HEARTBEAT`], and at once when the user comes or goes (active by
/// `idle_limit`), locks or unlocks, or the computer woke.
#[derive(Debug, Default)]
pub struct Tracker {
    /// When last reported, active, locked.
    last: Option<(Instant, bool, bool)>,
    last_wall: Option<SystemTime>,
    /// Woke from sleep at; nobody touched it since.
    woke: Option<Instant>,
}

impl Tracker {
    pub fn step(
        &mut self,
        s: Sample,
        now: Instant,
        wall: SystemTime,
        idle_limit: Duration,
    ) -> Option<Report> {
        let woke = self
            .last_wall
            .and_then(|w| wall.duration_since(w).ok())
            .is_some_and(|gap| gap > WOKE_GAP);
        self.last_wall = Some(wall);
        if woke {
            self.woke = Some(now);
        }
        // Since waking, no input: as good as locked.
        if let Some(at) = self.woke
            && s.idle < now.saturating_duration_since(at)
        {
            self.woke = None;
        }
        let locked = s.locked || self.woke.is_some();
        let active = !locked && s.idle < idle_limit;
        let due = match self.last {
            None => true,
            Some((at, was_active, was_locked)) => {
                woke || now.saturating_duration_since(at) >= HEARTBEAT
                    || active != was_active
                    || locked != was_locked
            }
        };
        if !due {
            return None;
        }
        self.last = Some((now, active, locked));
        Some(Report {
            idle_secs: s.idle.as_secs().min(u64::from(u32::MAX)) as u32,
            locked,
        })
    }

    /// Report on the next step whatever it says (a new connection).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// A random id for this app run: the hosts keep each client's latest
/// heartbeat.
pub fn client_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(windows)]
mod os {
    use std::time::Duration;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_SWITCHDESKTOP, OpenInputDesktop, SwitchDesktop,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    pub fn idle() -> Option<Duration> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: `info` is a valid LASTINPUTINFO with cbSize set.
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return None;
        }
        // SAFETY: no arguments. Both tick counts wrap together.
        let now = unsafe { GetTickCount() };
        Some(Duration::from_millis(u64::from(
            now.wrapping_sub(info.dwTime),
        )))
    }

    /// The lock screen (and UAC prompts) run on another desktop: the
    /// input desktop can't be opened, or not switched to, from here.
    pub fn locked() -> bool {
        // SAFETY: plain Win32 calls; the handle is closed below.
        unsafe {
            let desk = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
            if desk.is_null() {
                return true;
            }
            let ok = SwitchDesktop(desk);
            CloseDesktop(desk);
            ok == 0
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::time::Duration;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    /// `kCGEventSourceStateCombinedSessionState`.
    const COMBINED_SESSION: i32 = 0;
    /// `kCGAnyInputEventType`.
    const ANY_INPUT: u32 = u32::MAX;

    pub fn idle() -> Option<Duration> {
        // SAFETY: a pure query with constant arguments.
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION, ANY_INPUT) };
        (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs))
    }

    pub fn locked() -> bool {
        false
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod os {
    //! The X screensaver extension's idle time (`XScreenSaverQueryInfo`),
    //! with libX11 and libXss loaded at run time: no build or package
    //! dependency, and nothing when they (or `$DISPLAY`) aren't there.
    use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
    use std::sync::OnceLock;
    use std::time::Duration;

    #[repr(C)]
    struct XScreenSaverInfo {
        window: c_ulong,
        state: c_int,
        kind: c_int,
        til_or_since: c_ulong,
        idle: c_ulong,
        event_mask: c_ulong,
    }

    struct Xss {
        display: *mut c_void,
        root: c_ulong,
        info: *mut XScreenSaverInfo,
        query: unsafe extern "C" fn(*mut c_void, c_ulong, *mut XScreenSaverInfo) -> c_int,
    }

    // SAFETY: only used under the mutex below, one call at a time.
    unsafe impl Send for Xss {}

    fn open(name: &CStr) -> *mut c_void {
        // SAFETY: dlopen with a NUL-terminated name.
        unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }
    }

    fn sym(lib: *mut c_void, name: &CStr) -> *mut c_void {
        // SAFETY: dlsym on a handle dlopen returned.
        unsafe { libc::dlsym(lib, name.as_ptr()) }
    }

    fn load() -> Option<Xss> {
        std::env::var_os("DISPLAY")?;
        let x11 = open(c"libX11.so.6");
        let xss = open(c"libXss.so.1");
        if x11.is_null() || xss.is_null() {
            return None;
        }
        let open_display = sym(x11, c"XOpenDisplay");
        let root_window = sym(x11, c"XDefaultRootWindow");
        let alloc = sym(xss, c"XScreenSaverAllocInfo");
        let query = sym(xss, c"XScreenSaverQueryInfo");
        if [open_display, root_window, alloc, query]
            .iter()
            .any(|p| p.is_null())
        {
            return None;
        }
        // SAFETY: the symbols have these C signatures (Xlib.h, scrnsaver.h).
        unsafe {
            let open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void =
                std::mem::transmute(open_display);
            let root_window: unsafe extern "C" fn(*mut c_void) -> c_ulong =
                std::mem::transmute(root_window);
            let alloc: unsafe extern "C" fn() -> *mut XScreenSaverInfo = std::mem::transmute(alloc);
            let query = std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, c_ulong, *mut XScreenSaverInfo) -> c_int,
            >(query);
            let display = open_display(std::ptr::null());
            if display.is_null() {
                return None;
            }
            let info = alloc();
            if info.is_null() {
                return None;
            }
            Some(Xss {
                display,
                root: root_window(display),
                info,
                query,
            })
        }
    }

    static XSS: OnceLock<Option<std::sync::Mutex<Xss>>> = OnceLock::new();

    pub fn idle() -> Option<Duration> {
        let xss = XSS
            .get_or_init(|| {
                let x = load();
                if x.is_none() {
                    log::info!(
                        "presence: no X screensaver idle time here; using this app's own input"
                    );
                }
                x.map(std::sync::Mutex::new)
            })
            .as_ref()?;
        let x = xss.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: display, root and info came from Xlib/Xss and live for
        // the process; calls are serialized by the mutex.
        unsafe {
            if (x.query)(x.display, x.root, x.info) == 0 {
                return None;
            }
            Some(Duration::from_millis(u64::from((*x.info).idle as u32)))
        }
    }

    pub fn locked() -> bool {
        false
    }
}

#[cfg(not(any(unix, windows)))]
mod os {
    pub fn idle() -> Option<std::time::Duration> {
        None
    }
    pub fn locked() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(120);

    fn s(idle: u64, locked: bool) -> Sample {
        Sample {
            idle: Duration::from_secs(idle),
            locked,
        }
    }

    #[test]
    fn reports_on_change_and_every_heartbeat() {
        let t0 = Instant::now();
        let w0 = SystemTime::now();
        let at = |secs: u64| {
            (
                t0 + Duration::from_secs(secs),
                w0 + Duration::from_secs(secs),
            )
        };
        let mut t = Tracker::default();
        let (n, w) = at(0);
        assert!(t.step(s(1, false), n, w, LIMIT).is_some(), "the first");
        let (n, w) = at(2);
        assert_eq!(t.step(s(3, false), n, w, LIMIT), None);
        // Heartbeat.
        let (n, w) = at(20);
        assert_eq!(
            t.step(s(0, false), n, w, LIMIT),
            Some(Report {
                idle_secs: 0,
                locked: false
            })
        );
        // Crossing the idle limit: at once.
        let (n, w) = at(22);
        assert_eq!(t.step(s(119, false), n, w, LIMIT), None);
        let (n, w) = at(24);
        assert!(t.step(s(121, false), n, w, LIMIT).is_some());
        // Locking: at once.
        let (n, w) = at(26);
        let r = t.step(s(0, true), n, w, LIMIT).unwrap();
        assert!(r.locked);
        let (n, w) = at(28);
        assert!(t.step(s(0, false), n, w, LIMIT).is_some(), "unlocked");
        // A new connection: at once.
        t.reset();
        let (n, w) = at(30);
        assert!(t.step(s(0, false), n, w, LIMIT).is_some());
    }

    #[test]
    fn waking_counts_as_locked_until_touched() {
        let t0 = Instant::now();
        let w0 = SystemTime::now();
        let mut t = Tracker::default();
        t.step(s(0, false), t0, w0, LIMIT);
        // Slept an hour: the monotonic clock may not have moved, the wall
        // clock did.
        let n = t0 + Duration::from_secs(2);
        let w = w0 + Duration::from_secs(3600);
        let r = t.step(s(3600, false), n, w, LIMIT).unwrap();
        assert!(r.locked, "{r:?}");
        // Still untouched.
        let r = t.step(
            s(3604, false),
            n + Duration::from_secs(4),
            w + Duration::from_secs(4),
            LIMIT,
        );
        assert_eq!(r, None);
        // Someone moved the mouse.
        let r = t
            .step(
                s(1, false),
                n + Duration::from_secs(6),
                w + Duration::from_secs(6),
                LIMIT,
            )
            .unwrap();
        assert!(!r.locked);
    }
}
