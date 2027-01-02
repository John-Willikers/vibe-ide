//! Pure, GUI-free helpers. Everything here is unit tested.
//!
//! This module: project list filtering and card labels, plus small shared
//! utilities. Submodules: [`sessions`] (session tabs), [`files`] (changed
//! files and the file view), [`explorer`] (the lazy directory tree),
//! [`keymap`] (commands and key bindings), [`fuzzy`] (palette matching),
//! [`crawl`] (the file finder's index), [`editor`] (file edits and snippets),
//! [`plan`] (the issue planner: Plan tab and Issues view), [`actions`]
//! (the Actions view), [`usage`] (the usage meter: pill, limits drop-down
//! and Settings → Usage), [`session_plan`] (a session's Plan tab), [`claude`]
//! (Settings → Claude), [`plugins`] (Settings → Plugins), [`sysstats`]
//! (the system-resources pill), [`follow`] (Follow mode), [`feedback`]
//! (the Send feedback view), [`ssh_keys`] (key setup for ssh hosts),
//! [`key_setup`] (the Set up key login dialog's steps), [`schedules`] (the
//! Schedules panel), [`host_browser`] (the "Add existing folder" browser),
//! [`pull_requests`] (the New session dialog's Pull request mode),
//! [`storage`] (the per-session disk cost notice),
//! [`project_move`] (the Move to… dialog's steps),
//! [`dev_drive`] (the Windows Dev Drive wizard).

pub mod actions;
pub mod agents;
pub mod claude;
pub mod claude_profile;
pub mod crawl;
pub mod dev_drive;
pub mod dev_drive_status;
pub mod editor;
pub mod explorer;
pub mod feedback;
pub mod files;
pub mod follow;
pub mod fuzzy;
pub mod github_import;
pub mod host_browser;
pub mod hosts;
pub mod jarvis;
pub mod jarvis_follow;
pub mod key_setup;
pub mod keymap;
pub mod lost_sessions;
pub mod merge;
pub mod notify;
pub mod plan;
pub mod plugins;
pub mod project_move;
pub mod pull_requests;
pub mod repo_repair;
pub mod run;
pub mod schedules;
pub mod session_plan;
pub mod sessions;
pub mod setup;
pub mod ssh_keys;
pub mod storage;
pub mod sysstats;
pub mod updates;
pub mod usage;

use chrono::{DateTime, Datelike, TimeZone};
use vibe_proto::ProjectInfo;

/// Projects whose name contains `query` (case-insensitive, surrounding
/// whitespace ignored), in the daemon's order. An empty query keeps all.
pub fn filter_projects<'a>(projects: &'a [ProjectInfo], query: &str) -> Vec<&'a ProjectInfo> {
    let needle = query.trim().to_lowercase();
    projects
        .iter()
        .filter(|p| needle.is_empty() || p.name.to_lowercase().contains(&needle))
        .collect()
}

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// "just now", "5m ago", "2h ago", "3d ago" (up to 30 days), else a date
/// in `tz` ("Nov 3", or "Nov 3, 2025" when not in `now`'s year).
/// Timestamps are unix seconds. A time in the future counts as "just now".
pub fn relative_time_in<Tz: TimeZone>(then: i64, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let age = now - then;
    if age < MINUTE {
        "just now".into()
    } else if age < HOUR {
        format!("{}m ago", age / MINUTE)
    } else if age < DAY {
        format!("{}h ago", age / HOUR)
    } else if age <= 30 * DAY {
        format!("{}d ago", age / DAY)
    } else {
        let (Some(then), Some(now)) = (
            DateTime::from_timestamp(then, 0),
            DateTime::from_timestamp(now, 0),
        ) else {
            return "long ago".into();
        };
        let then = then.with_timezone(tz);
        if then.year() == now.with_timezone(tz).year() {
            then.format("%b %-d").to_string()
        } else {
            then.format("%b %-d, %Y").to_string()
        }
    }
}

/// The card's "last opened" line: "opened 2h ago" or "never opened".
pub fn opened_label_in<Tz: TimeZone>(last_opened: Option<i64>, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match last_opened {
        None => "never opened".into(),
        Some(t) => {
            let rel = relative_time_in(t, now, tz);
            if rel.ends_with("ago") || rel == "just now" {
                format!("opened {rel}")
            } else {
                format!("opened on {rel}")
            }
        }
    }
}

/// [`opened_label_in`] in the local time zone, now.
pub fn opened_label(last_opened: Option<i64>) -> String {
    opened_label_in(last_opened, chrono::Utc::now().timestamp(), &chrono::Local)
}

/// "⎇ master", or "no git" for a folder that isn't a repository.
pub fn branch_label(branch: Option<&str>) -> String {
    match branch {
        Some(b) => format!("⎇ {b}"),
        None => "no git".into(),
    }
}

/// "1 session" / "3 sessions"; `None` when there are none (no badge).
pub fn sessions_label(active: u32) -> Option<String> {
    match active {
        0 => None,
        1 => Some("1 session".into()),
        n => Some(format!("{n} sessions")),
    }
}

/// Show `path` with the home dir abbreviated to `~` (only on a path
/// component boundary).
pub fn tilde_path(path: &str, home: Option<&str>) -> String {
    let Some(home) = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty())
    else {
        return path.to_string();
    };
    if path == home {
        "~".into()
    } else if let Some(rest) = path.strip_prefix(home).and_then(|r| r.strip_prefix('/')) {
        format!("~/{rest}")
    } else {
        path.to_string()
    }
}

/// The user's home dir (`$HOME`), read once.
pub fn home() -> Option<&'static str> {
    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| std::env::var("HOME").ok().filter(|h| !h.is_empty()))
        .as_deref()
}

/// Guards async results against state that moved on: take a token when
/// starting work, apply the result only if it is still current.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Generation(u64);

impl Generation {
    /// Invalidate every outstanding token; returns the new current one.
    pub fn bump(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }

    pub fn current(&self) -> u64 {
        self.0
    }

    pub fn is_current(&self, token: u64) -> bool {
        self.0 == token
    }
}

/// Coalescing debounce: any number of requests while one is pending
/// collapse into that one firing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Debounce {
    pending: bool,
}

impl Debounce {
    /// Ask for a firing. True when the caller must schedule the timer
    /// (nothing pending yet); false when it is already scheduled.
    pub fn request(&mut self) -> bool {
        !std::mem::replace(&mut self.pending, true)
    }

    /// The timer fired: the next request schedules a new one.
    pub fn fire(&mut self) {
        self.pending = false;
    }

    /// Drop a pending firing (e.g. the timer task was cancelled).
    pub fn cancel(&mut self) {
        self.pending = false;
    }

    pub fn is_pending(&self) -> bool {
        self.pending
    }
}

#[cfg(test)]
mod tests {
    use chrono::{FixedOffset, Utc};

    use super::*;

    fn project(name: &str) -> ProjectInfo {
        ProjectInfo {
            id: name.into(),
            name: name.into(),
            path: format!("/home/u/vibed/{name}"),
            branch: Some("master".into()),
            active_sessions: 0,
            last_opened: None,
            external: false,
            default_agent: None,
            share_transcripts: false,
            storage: None,
        }
    }

    fn names(ps: Vec<&ProjectInfo>) -> Vec<&str> {
        ps.into_iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn empty_query_keeps_everything_in_daemon_order() {
        let ps = vec![project("zeta"), project("Alpha"), project("mid")];
        assert_eq!(names(filter_projects(&ps, "")), ["zeta", "Alpha", "mid"]);
        assert_eq!(names(filter_projects(&ps, "   ")), ["zeta", "Alpha", "mid"]);
    }

    #[test]
    fn query_is_case_insensitive_substring_and_keeps_order() {
        let ps = vec![
            project("web-App"),
            project("api"),
            project("APPLE"),
            project("other"),
        ];
        assert_eq!(names(filter_projects(&ps, "app")), ["web-App", "APPLE"]);
        assert_eq!(names(filter_projects(&ps, " PP ")), ["web-App", "APPLE"]);
        assert!(filter_projects(&ps, "nope").is_empty());
    }

    const NOW: i64 = 1_766_300_000; // 2025-12-21T06:53:20Z

    #[test]
    fn relative_time_buckets() {
        let r = |age: i64| relative_time_in(NOW - age, NOW, &Utc);
        assert_eq!(r(0), "just now");
        assert_eq!(r(59), "just now");
        assert_eq!(r(-500), "just now"); // clock skew: future
        assert_eq!(r(60), "1m ago");
        assert_eq!(r(5 * 60 + 30), "5m ago");
        assert_eq!(r(3599), "59m ago");
        assert_eq!(r(3600), "1h ago");
        assert_eq!(r(2 * 3600 + 59 * 60), "2h ago");
        assert_eq!(r(DAY - 1), "23h ago");
        assert_eq!(r(DAY), "1d ago");
        assert_eq!(r(3 * DAY + 5), "3d ago");
        assert_eq!(r(30 * DAY), "30d ago");
    }

    #[test]
    fn older_than_30_days_shows_a_date() {
        // 2025-11-03T12:00:00Z, same year as NOW
        assert_eq!(relative_time_in(1_762_171_200, NOW, &Utc), "Nov 3");
        // 2024-07-04T12:00:00Z, previous year
        assert_eq!(relative_time_in(1_720_094_400, NOW, &Utc), "Jul 4, 2024");
    }

    #[test]
    fn dates_use_the_given_time_zone() {
        // 2025-11-03T03:00:00Z is still Nov 2 in Chicago (UTC-6).
        let chicago = FixedOffset::west_opt(6 * 3600).unwrap();
        assert_eq!(relative_time_in(1_762_138_800, NOW, &chicago), "Nov 2");
        assert_eq!(relative_time_in(1_762_138_800, NOW, &Utc), "Nov 3");
    }

    #[test]
    fn opened_labels() {
        assert_eq!(opened_label_in(None, NOW, &Utc), "never opened");
        assert_eq!(
            opened_label_in(Some(NOW - 7200), NOW, &Utc),
            "opened 2h ago"
        );
        assert_eq!(opened_label_in(Some(NOW), NOW, &Utc), "opened just now");
        assert_eq!(
            opened_label_in(Some(1_762_171_200), NOW, &Utc),
            "opened on Nov 3"
        );
    }

    #[test]
    fn branch_and_session_labels() {
        assert_eq!(branch_label(Some("master")), "⎇ master");
        assert_eq!(branch_label(None), "no git");
        assert_eq!(sessions_label(0), None);
        assert_eq!(sessions_label(1).as_deref(), Some("1 session"));
        assert_eq!(sessions_label(4).as_deref(), Some("4 sessions"));
    }

    #[test]
    fn tilde_paths() {
        let home = Some("/home/u");
        assert_eq!(tilde_path("/home/u/vibed", home), "~/vibed");
        assert_eq!(tilde_path("/home/u/vibed", Some("/home/u/")), "~/vibed");
        assert_eq!(tilde_path("/home/u", home), "~");
        assert_eq!(tilde_path("/home/user2/vibed", home), "/home/user2/vibed");
        assert_eq!(tilde_path("/srv/x", home), "/srv/x");
        assert_eq!(tilde_path("/srv/x", None), "/srv/x");
        assert_eq!(tilde_path("/srv/x", Some("")), "/srv/x");
    }

    #[test]
    fn generation_guards_stale_results() {
        let mut g = Generation::default();
        let first = g.bump();
        assert!(g.is_current(first));
        let second = g.bump();
        assert!(!g.is_current(first), "older work is stale");
        assert!(g.is_current(second));
        assert_eq!(g.current(), second);
    }

    #[test]
    fn debounce_coalesces_requests_until_it_fires() {
        let mut d = Debounce::default();
        assert!(d.request(), "first request schedules");
        assert!(!d.request());
        assert!(!d.request(), "more requests coalesce");
        assert!(d.is_pending());
        d.fire();
        assert!(!d.is_pending());
        assert!(d.request(), "after firing, a new request schedules again");
        d.cancel();
        assert!(d.request());
    }
}
