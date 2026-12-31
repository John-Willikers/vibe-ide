//! Telling the user when a Dev Drive Vibe made is missing: at startup
//! (the full status check) and whenever one of the known drives' root
//! goes away while vibed runs (a cheap check every [`EVERY`]), through
//! the notification hub ([`NotifyKind::DevDrive`], linking to
//! `vibe://devdrive/<letter>`, which opens the Dev Drive status with its
//! Reattach button).

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use vibe_proto::{DevDriveReport, NotifyKind, NotifyPriority};

use crate::notify::Draft;

/// How often the known drives' roots are checked.
pub(crate) const EVERY: Duration = Duration::from_secs(60);

/// A link to a drive's status (`vibe://devdrive/F`).
pub(crate) const LINK: &str = "vibe://devdrive/";

/// What's on a drive: how many projects and session worktrees live there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OnDrive {
    pub projects: usize,
    pub sessions: usize,
}

/// Count `projects` and `worktrees` paths by drive letter.
pub(crate) fn on_drives<'a>(
    projects: impl IntoIterator<Item = &'a str>,
    worktrees: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<char, OnDrive> {
    let mut m: BTreeMap<char, OnDrive> = BTreeMap::new();
    for p in projects {
        if let Some(l) = super::drive_of(p) {
            m.entry(l).or_default().projects += 1;
        }
    }
    for w in worktrees {
        if let Some(l) = super::drive_of(w) {
            m.entry(l).or_default().sessions += 1;
        }
    }
    m
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// "Dev Drive F: is not attached. Reattach".
pub(crate) fn missing_draft(letter: char, vhdx: &str, on: OnDrive) -> Draft {
    let what = match (on.projects, on.sessions) {
        (0, 0) => String::new(),
        (p, 0) => format!(" {} on it {} unavailable.", plural(p, "project"), are(p)),
        (0, s) => format!(" {} on it {} unavailable.", plural(s, "session"), are(s)),
        (p, s) => format!(
            " {} and {} on it are unavailable.",
            plural(p, "project"),
            plural(s, "session")
        ),
    };
    Draft {
        project_id: None,
        kind: NotifyKind::DevDrive,
        title: format!("Dev Drive {letter}: is not attached"),
        body: format!("{vhdx} isn't attached.{what} Reattach"),
        link: Some(format!("{LINK}{letter}")),
        priority: Some(NotifyPriority::High),
    }
}

fn are(n: usize) -> &'static str {
    if n == 1 { "is" } else { "are" }
}

/// "Dev Drive F:'s startup task is out of date. Update startup task".
pub(crate) fn outdated_draft(letter: char) -> Draft {
    Draft {
        project_id: None,
        kind: NotifyKind::DevDrive,
        title: format!("Dev Drive {letter}: needs a new startup task"),
        body: "Its startup task tries only once, so the drive can stay missing after a crash. \
               Update startup task"
            .into(),
        link: Some(format!("{LINK}{letter}")),
        priority: Some(NotifyPriority::Low),
    }
}

/// Which drives were last seen missing, so each loss notifies once.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    missing: HashSet<char>,
}

impl Watch {
    /// The startup check: a notice for each drive that isn't mounted, and
    /// an "Update startup task" offer for each old task.
    pub fn startup(&mut self, report: &DevDriveReport, on: &BTreeMap<char, OnDrive>) -> Vec<Draft> {
        let mut out = Vec::new();
        for d in &report.drives {
            let l = d.spec.letter.to_ascii_uppercase();
            if !d.mounted {
                self.missing.insert(l);
                out.push(missing_draft(
                    l,
                    &d.spec.vhdx_path,
                    on.get(&l).copied().unwrap_or_default(),
                ));
            } else if d.task_outdated() {
                out.push(outdated_draft(l));
            }
        }
        out
    }

    /// A later check of `drives` (`(letter, vhdx)`): a notice for each one
    /// whose root `present` no longer finds; one that came back can
    /// notify again when it goes next time.
    pub fn tick(
        &mut self,
        drives: &[(char, String)],
        present: &dyn Fn(char) -> bool,
        on: &BTreeMap<char, OnDrive>,
    ) -> Vec<Draft> {
        let mut out = Vec::new();
        for (l, vhdx) in drives {
            let l = l.to_ascii_uppercase();
            if present(l) {
                self.missing.remove(&l);
            } else if self.missing.insert(l) {
                out.push(missing_draft(
                    l,
                    vhdx,
                    on.get(&l).copied().unwrap_or_default(),
                ));
            }
        }
        out
    }
}

/// The background check (Windows only; elsewhere it returns at once).
pub(crate) async fn run(state: std::sync::Arc<crate::server::State>) {
    #[cfg(windows)]
    {
        let mut watch = Watch::default();
        let on = |st: &crate::server::State| {
            let projects: Vec<String> = st
                .projects
                .list()
                .map(|l| l.into_iter().map(|p| p.path).collect())
                .unwrap_or_default();
            let worktrees: Vec<String> = st
                .sessions
                .list(None)
                .into_iter()
                .map(|s| s.worktree_path)
                .collect();
            on_drives(
                projects.iter().map(String::as_str),
                worktrees.iter().map(String::as_str),
            )
        };
        // The startup check: PowerShell, so off the runtime.
        let st = std::sync::Arc::clone(&state);
        let first = tokio::task::spawn_blocking(move || {
            let report = super::status(&st);
            (report, on(&st))
        })
        .await;
        let mut drives: Vec<(char, String)> = Vec::new();
        match first {
            Ok((Ok(report), counts)) => {
                for d in watch.startup(&report, &counts) {
                    state.notify.post(d);
                }
                drives = report
                    .drives
                    .iter()
                    .map(|d| (d.spec.letter, d.spec.vhdx_path.clone()))
                    .collect();
            }
            Ok((Err((_, e)), _)) => eprintln!("vibed: dev drive status at startup: {e}"),
            Err(_) => {}
        }
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            // Drives made since startup join the check.
            for k in super::known::load(&state.config.state_dir) {
                if !drives.iter().any(|(_, p)| k.same_vhdx(p)) {
                    drives.push((k.spec.letter, k.spec.vhdx_path));
                }
            }
            let st = std::sync::Arc::clone(&state);
            let list = drives.clone();
            let Ok((here, counts)) = tokio::task::spawn_blocking(move || {
                let here: HashSet<char> = list
                    .iter()
                    .map(|(l, _)| l.to_ascii_uppercase())
                    .filter(|l| std::path::Path::new(&format!("{l}:\\")).exists())
                    .collect();
                (here, on(&st))
            })
            .await
            else {
                continue;
            };
            for d in watch.tick(&drives, &|l| here.contains(&l), &counts) {
                state.notify.post(d);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = state;
    }
}

#[cfg(test)]
mod tests {
    use vibe_proto::{DevDriveHealth, DevDriveSpec, DevDriveTask};

    use super::*;

    fn health(letter: char, mounted: bool, task_version: u32) -> DevDriveHealth {
        DevDriveHealth {
            spec: DevDriveSpec {
                vhdx_path: format!("E:\\{letter}.vhdx"),
                letter,
                ..Default::default()
            },
            mounted,
            task: Some(DevDriveTask {
                version: task_version,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn counts_what_lives_on_each_drive() {
        let m = on_drives(
            ["F:\\vibed\\app", "f:\\vibed\\web", "C:\\code\\x", "/home/x"],
            ["F:\\vibed\\.worktrees\\a", "G:\\w"],
        );
        assert_eq!(
            m.get(&'F'),
            Some(&OnDrive {
                projects: 2,
                sessions: 1
            })
        );
        assert_eq!(m.get(&'G').unwrap().sessions, 1);
        assert_eq!(m.get(&'C').unwrap().projects, 1);
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn the_notice_says_what_is_unavailable_and_links_to_the_drive() {
        let d = missing_draft(
            'F',
            "E:\\VibeDevDrive.vhdx",
            OnDrive {
                projects: 2,
                sessions: 1,
            },
        );
        assert_eq!(d.kind, NotifyKind::DevDrive);
        assert_eq!(d.title, "Dev Drive F: is not attached");
        assert_eq!(
            d.body,
            "E:\\VibeDevDrive.vhdx isn't attached. 2 projects and 1 session on it are \
             unavailable. Reattach"
        );
        assert_eq!(d.link.as_deref(), Some("vibe://devdrive/F"));
        assert_eq!(d.priority, Some(NotifyPriority::High));
        assert_eq!(d.project_id, None);
        let one = missing_draft(
            'F',
            "x",
            OnDrive {
                projects: 1,
                sessions: 0,
            },
        );
        assert_eq!(
            one.body,
            "x isn't attached. 1 project on it is unavailable. Reattach"
        );
        assert_eq!(
            missing_draft('F', "x", OnDrive::default()).body,
            "x isn't attached. Reattach"
        );
    }

    #[test]
    fn startup_notices_missing_drives_and_old_tasks() {
        let report = DevDriveReport {
            windows: true,
            drives: vec![
                health('F', false, 2),
                health('G', true, 1),
                health('H', true, 2),
            ],
        };
        let mut w = Watch::default();
        let drafts = w.startup(&report, &BTreeMap::new());
        let titles: Vec<&str> = drafts.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Dev Drive F: is not attached",
                "Dev Drive G: needs a new startup task"
            ]
        );
        assert!(drafts[1].body.ends_with("Update startup task"));
        // F: still missing at the next check: no second notice.
        let drives = vec![('F', "E:\\F.vhdx".to_string())];
        assert!(w.tick(&drives, &|_| false, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn a_drive_going_away_notifies_once_per_loss() {
        let mut w = Watch::default();
        let drives = vec![
            ('F', "E:\\f.vhdx".to_string()),
            ('G', "E:\\g.vhdx".to_string()),
        ];
        let on = BTreeMap::new();
        assert!(w.tick(&drives, &|_| true, &on).is_empty());
        let gone = w.tick(&drives, &|l| l != 'F', &on);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].title, "Dev Drive F: is not attached");
        assert!(w.tick(&drives, &|l| l != 'F', &on).is_empty());
        // Back, then gone again: a new notice.
        assert!(w.tick(&drives, &|_| true, &on).is_empty());
        assert_eq!(w.tick(&drives, &|l| l != 'F', &on).len(), 1);
    }
}
