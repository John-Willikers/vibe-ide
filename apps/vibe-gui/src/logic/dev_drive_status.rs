//! The Dev Drive status section's state, free of gpui (shown by
//! [`crate::dev_drive_dialog`]): the last `DevDriveStatus` report, the
//! action running (Reattach, Scan & fix, Update startup task) with its
//! log, and how each drive and its task log read.

use chrono::{DateTime, TimeZone};
use vibe_proto::{DevDriveAction, DevDriveActionDone, DevDriveHealth, DevDriveReport};

use super::usage::clock_label;

/// Log lines kept while an action runs.
pub const MAX_LOG: usize = 200;

/// A link to a drive's status, as the daemon's notices carry it.
pub const DEV_DRIVE_LINK: &str = "vibe://devdrive/";

/// How a drive is doing, for its dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Good,
    /// Works, but something should be done (an old task, a failed run).
    Warn,
    /// Missing or unhealthy.
    Bad,
}

/// A drive's one-line state and its dot.
pub fn summary(d: &DevDriveHealth) -> (Health, String) {
    let root = &d.root;
    if !d.vhdx_found {
        return (
            Health::Bad,
            format!("{root} is missing: its VHDX can't be found"),
        );
    }
    if !d.attached {
        return (Health::Bad, format!("{root} is not attached"));
    }
    if !d.mounted {
        return (
            Health::Bad,
            format!("{root} is attached without its letter"),
        );
    }
    let fs = if d.filesystem.is_empty() {
        String::new()
    } else {
        format!(" {}", d.filesystem)
    };
    let health = if d.health.is_empty() {
        "attached".to_string()
    } else {
        d.health.to_lowercase()
    };
    let bad_health = !d.health.is_empty() && !d.health.eq_ignore_ascii_case("healthy");
    let state = if bad_health {
        Health::Bad
    } else if d.ok() {
        Health::Good
    } else {
        Health::Warn
    };
    (state, format!("{root}{fs}, {health}"))
}

/// A task log time (UTC, RFC 3339) as local time ("3:40 PM" today,
/// "Thu 9:00 AM", "Jan 4, 9:00 AM"); the text as it is when it isn't one.
pub fn log_time<Tz: TimeZone>(at: &str, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match DateTime::parse_from_rfc3339(at.trim()) {
        Ok(t) => clock_label(t.timestamp().max(0) as u64, now.max(0) as u64, tz),
        Err(_) => at.trim().to_string(),
    }
}

/// The status section's state.
#[derive(Debug, Default)]
pub struct DriveStatus {
    /// The last report (`None` until the first one comes).
    pub report: Option<DevDriveReport>,
    /// A `DevDriveStatus` is in flight.
    pub loading: bool,
    /// The action running: on which VHDX, what.
    pub running: Option<(String, DevDriveAction)>,
    /// The running (or last) action's log.
    pub log: Vec<String>,
    /// Why the last request failed.
    pub error: Option<String>,
    /// What the last action did, when it worked.
    pub done: Option<String>,
    /// The drive a notice linked to, shown first.
    pub focus: Option<char>,
}

impl DriveStatus {
    /// A fresh section; the first report is being fetched.
    pub fn loading(focus: Option<char>) -> Self {
        Self {
            loading: true,
            focus: focus.map(|c| c.to_ascii_uppercase()),
            ..Self::default()
        }
    }

    /// The drives to show: the focused one first.
    pub fn drives(&self) -> Vec<&DevDriveHealth> {
        let mut v: Vec<&DevDriveHealth> = self
            .report
            .as_ref()
            .map(|r| r.drives.iter().collect())
            .unwrap_or_default();
        if let Some(f) = self.focus {
            v.sort_by_key(|d| d.spec.letter.to_ascii_uppercase() != f);
        }
        v
    }

    /// The host has Dev Drives Vibe knows of.
    pub fn has_drives(&self) -> bool {
        self.report.as_ref().is_some_and(|r| !r.drives.is_empty())
    }

    pub fn start_load(&mut self) {
        self.loading = true;
        self.error = None;
    }

    /// `DevDriveStatus` answered.
    pub fn on_report(&mut self, result: Result<DevDriveReport, String>) {
        self.loading = false;
        match result {
            Ok(r) => {
                self.report = Some(r);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// An action button was pressed: `false` (nothing to send) while
    /// another one runs.
    pub fn start_action(&mut self, vhdx: &str, action: DevDriveAction) -> bool {
        if self.running.is_some() {
            return false;
        }
        self.running = Some((vhdx.to_string(), action));
        self.log.clear();
        self.error = None;
        self.done = None;
        true
    }

    /// A pushed `DevDriveProgress` line: kept while an action runs.
    pub fn on_progress(&mut self, line: &str) -> bool {
        if self.running.is_none() {
            return false;
        }
        self.log.push(line.to_string());
        if self.log.len() > MAX_LOG {
            let cut = self.log.len() - MAX_LOG;
            self.log.drain(..cut);
        }
        true
    }

    /// `DevDriveAction` answered: the report after it, or why it failed.
    pub fn on_action_done(&mut self, result: Result<DevDriveActionDone, String>) {
        let what = self.running.take();
        match result {
            Ok(d) => {
                if self.log.is_empty() {
                    self.log = d.log;
                }
                self.report = Some(d.report);
                self.error = None;
                self.done = what.map(|(_, a)| format!("{} done.", a.label()));
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// `action` is running on the drive with VHDX `vhdx`.
    pub fn is_running(&self, vhdx: &str, action: DevDriveAction) -> bool {
        self.running
            .as_ref()
            .is_some_and(|(p, a)| p.eq_ignore_ascii_case(vhdx) && *a == action)
    }

    /// Nothing runs that would be cut off by closing.
    pub fn closable(&self) -> bool {
        self.running.is_none()
    }
}

/// The letter of a `vibe://devdrive/<letter>` link.
pub fn link_letter(link: &str) -> Option<char> {
    let rest = link
        .trim()
        .strip_prefix(DEV_DRIVE_LINK)?
        .trim_end_matches('/');
    let mut c = rest.chars();
    let l = c.next()?.to_ascii_uppercase();
    (l.is_ascii_uppercase() && c.next().is_none()).then_some(l)
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use vibe_proto::{DevDriveProblem, DevDriveSpec, DevDriveTask};

    use super::*;

    fn drive(letter: char) -> DevDriveHealth {
        DevDriveHealth {
            spec: DevDriveSpec {
                vhdx_path: format!("E:\\{letter}.vhdx"),
                letter,
                ..Default::default()
            },
            root: format!("{letter}:\\"),
            vhdx_found: true,
            attached: true,
            mounted: true,
            filesystem: "ReFS".into(),
            health: "Healthy".into(),
            operational: "OK".into(),
            task: Some(DevDriveTask {
                version: 2,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn summaries_say_the_worst_first() {
        let ok = drive('F');
        assert_eq!(summary(&ok), (Health::Good, "F:\\ ReFS, healthy".into()));
        let mut old = drive('F');
        old.problems.push(DevDriveProblem {
            text: "old task".into(),
            fix: Some(DevDriveAction::UpdateTask),
        });
        assert_eq!(summary(&old).0, Health::Warn);
        let mut sick = drive('F');
        sick.health = "Warning".into();
        assert_eq!(summary(&sick), (Health::Bad, "F:\\ ReFS, warning".into()));
        let mut detached = drive('F');
        detached.attached = false;
        detached.mounted = false;
        assert_eq!(
            summary(&detached),
            (Health::Bad, "F:\\ is not attached".into())
        );
        let mut gone = detached.clone();
        gone.vhdx_found = false;
        assert!(summary(&gone).1.contains("missing"));
        let mut no_letter = drive('F');
        no_letter.mounted = false;
        assert!(summary(&no_letter).1.contains("without its letter"));
    }

    #[test]
    fn log_times_show_in_local_time() {
        // 2026-12-31T14:02:11Z is 8:02 AM in Chicago (UTC-6).
        let chicago = FixedOffset::west_opt(6 * 3600).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-31T20:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(log_time("2026-12-31T14:02:11Z", now, &chicago), "8:02 AM");
        assert_eq!(log_time("not a time", now, &chicago), "not a time");
        assert_eq!(log_time("", now, &chicago), "");
    }

    #[test]
    fn actions_keep_their_log_and_the_new_report() {
        let mut s = DriveStatus::loading(Some('g'));
        assert!(s.loading);
        s.on_report(Ok(DevDriveReport {
            windows: true,
            drives: vec![drive('F'), drive('G')],
        }));
        assert!(!s.loading && s.has_drives());
        // The drive a notice linked to comes first.
        let letters: Vec<char> = s.drives().iter().map(|d| d.spec.letter).collect();
        assert_eq!(letters, ['G', 'F']);
        // Progress only counts while an action runs.
        assert!(!s.on_progress("stray"));
        assert!(s.start_action("E:\\G.vhdx", DevDriveAction::Reattach));
        assert!(!s.start_action("E:\\F.vhdx", DevDriveAction::ScanFix));
        assert!(s.is_running("e:\\g.VHDX", DevDriveAction::Reattach));
        assert!(!s.closable());
        assert!(s.on_progress("Attaching..."));
        let mut after = drive('G');
        after.health = "Healthy".into();
        s.on_action_done(Ok(DevDriveActionDone {
            log: vec!["ignored: the pushed lines came".into()],
            report: DevDriveReport {
                windows: true,
                drives: vec![after],
            },
        }));
        assert!(s.closable());
        assert_eq!(s.log, ["Attaching..."]);
        assert_eq!(s.done.as_deref(), Some("Reattach done."));
        assert_eq!(s.report.as_ref().unwrap().drives.len(), 1);
        // A failure keeps the report and says why.
        assert!(s.start_action("E:\\G.vhdx", DevDriveAction::ScanFix));
        s.on_action_done(Err("declined".into()));
        assert_eq!(s.error.as_deref(), Some("declined"));
        assert_eq!(s.done, None);
        assert!(s.report.is_some());
        // A failed status check keeps the last report too.
        s.start_load();
        s.on_report(Err("no PowerShell".into()));
        assert!(s.report.is_some() && s.error.is_some());
    }

    #[test]
    fn links_name_a_letter() {
        assert_eq!(link_letter("vibe://devdrive/F"), Some('F'));
        assert_eq!(link_letter("vibe://devdrive/f/"), Some('F'));
        assert_eq!(link_letter("vibe://devdrive/"), None);
        assert_eq!(link_letter("vibe://devdrive/FG"), None);
        assert_eq!(link_letter("vibe://session/x"), None);
    }
}
