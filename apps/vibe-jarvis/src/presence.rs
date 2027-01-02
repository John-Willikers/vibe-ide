//! Is the user there? Jarvis reports presence to every host's
//! notifications hub like the GUI does (`ReportPresence`, every
//! [`HEARTBEAT`] and at once when the user talks to him), so talking to
//! him counts as being at the computer; and he reads the hub's answer
//! back: while every host that answers says the user is away, he keeps
//! quiet and lets the hub's phone push take over ([`crate::announce`]).
//!
//! What he reports: the computer's input idle time (Windows:
//! `GetLastInputInfo`) or the time since the user last talked or typed
//! to him, whichever is less; the screen locked (Windows) only when the
//! user hasn't talked to him lately either.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use vibe_proto::{PresenceReport, PresenceState};

/// Report at least this often (the hub forgets a heartbeat after a
/// minute).
pub const HEARTBEAT: Duration = Duration::from_secs(20);

/// A host's answer older than this says nothing.
pub const FRESH: Duration = Duration::from_secs(90);

/// Talking to him this recently beats a locked screen.
pub const VOICE_BEATS_LOCK: Duration = Duration::from_secs(120);

/// What the hosts said about the user.
pub struct Presence {
    /// This run's id (the hubs keep each client's latest heartbeat).
    pub client: String,
    /// By host key: its last answer, and when.
    answers: Mutex<BTreeMap<String, (PresenceState, Instant)>>,
}

impl Default for Presence {
    fn default() -> Self {
        Self::new()
    }
}

impl Presence {
    pub fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self {
            client: format!("jarvis-{}-{nanos:x}", std::process::id()),
            answers: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (PresenceState, Instant)>> {
        self.answers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The heartbeat to send now; `since_user`: how long since the user
    /// last talked or typed to him (`None`: not yet).
    pub fn report(&self, since_user: Option<Duration>) -> PresenceReport {
        // Never talked to: that says nothing (the OS's idle time may).
        let never = Duration::from_secs(u64::from(u32::MAX));
        report_of(
            &self.client,
            since_user.unwrap_or(never),
            os::idle(),
            os::locked(),
        )
    }

    /// Host `host` answered `state`.
    pub fn record(&self, host: &str, state: PresenceState, now: Instant) {
        self.lock().insert(host.to_string(), (state, now));
    }

    /// Host `host` is gone: its answer doesn't count.
    pub fn forget(&self, host: &str) {
        self.lock().remove(host);
    }

    /// The user is away: some host answered lately, and every one that
    /// did says so. No answers (older daemons, no hosts): not away.
    pub fn away(&self, now: Instant) -> bool {
        away_of(self.lock().values(), now)
    }
}

/// [`Presence::report`], with the times given.
pub fn report_of(
    client: &str,
    since_user: Duration,
    os_idle: Option<Duration>,
    os_locked: bool,
) -> PresenceReport {
    let idle = os_idle.map_or(since_user, |i| i.min(since_user));
    PresenceReport {
        client: client.to_string(),
        idle_secs: idle.as_secs().min(u64::from(u32::MAX)) as u32,
        locked: os_locked && since_user >= VOICE_BEATS_LOCK,
    }
}

/// [`Presence::away`] over `answers`.
pub fn away_of<'a>(
    answers: impl Iterator<Item = &'a (PresenceState, Instant)>,
    now: Instant,
) -> bool {
    let mut any = false;
    for (state, at) in answers {
        if now.saturating_duration_since(*at) > FRESH {
            continue;
        }
        if !state.away {
            return false;
        }
        any = true;
    }
    any
}

#[cfg(windows)]
mod os {
    use std::time::Duration;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_SWITCHDESKTOP, OpenInputDesktop, SwitchDesktop,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    /// Time since the last keyboard or mouse input anywhere.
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

    /// The lock screen runs on another desktop: the input desktop can't
    /// be opened, or not switched to, from here.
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

#[cfg(not(windows))]
mod os {
    /// Not known here: the time since the user talked to him is all.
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

    fn state(away: bool) -> PresenceState {
        PresenceState {
            away,
            ..Default::default()
        }
    }

    #[test]
    fn away_only_when_every_fresh_answer_says_so() {
        let now = Instant::now();
        let old = now - FRESH - Duration::from_secs(1);
        assert!(!away_of([].iter(), now));
        assert!(away_of([(state(true), now)].iter(), now));
        assert!(!away_of(
            [(state(true), now), (state(false), now)].iter(),
            now
        ));
        // A stale "present" doesn't count; a stale "away" neither.
        assert!(away_of(
            [(state(true), now), (state(false), old)].iter(),
            now
        ));
        assert!(!away_of([(state(true), old)].iter(), now));
        let p = Presence::new();
        p.record("box", state(true), now);
        assert!(p.away(now));
        p.forget("box");
        assert!(!p.away(now));
    }

    #[test]
    fn talking_to_him_counts_as_input() {
        let secs = Duration::from_secs;
        // The OS's idle time, or his, whichever is less.
        let r = report_of("j", secs(5), Some(secs(600)), false);
        assert_eq!((r.idle_secs, r.locked), (5, false));
        assert_eq!(report_of("j", secs(900), Some(secs(3)), false).idle_secs, 3);
        assert_eq!(report_of("j", secs(700), None, false).idle_secs, 700);
        // Locked, but he was just talked to: not locked.
        assert!(!report_of("j", secs(10), None, true).locked);
        assert!(report_of("j", secs(600), None, true).locked);
        assert_eq!(report_of("j", secs(1), None, false).client, "j");
    }
}
