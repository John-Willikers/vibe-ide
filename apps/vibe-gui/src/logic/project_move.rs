//! The "Move to…" dialog's steps ([`crate::move_project`]): pick a folder
//! on the daemon's host, copy the project there (`MoveProject`, with
//! `MoveProgress` pushes), then confirm deleting the old copy
//! (`DeleteOldProjectCopy`). Paths are the daemon's (see
//! [`super::host_browser`]).

use super::host_browser::{join, same_path, separator};
use super::merge::human_bytes;

/// Where the dialog is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The project's details are being fetched (opened by id).
    Loading,
    /// Picking the destination.
    Pick,
    /// `MoveProject` in flight: bytes copied so far (`total` 0 until the
    /// first push).
    Moving { copied: u64, total: u64 },
    /// Moved: the old copy is still there.
    Moved { old_path: String, old_bytes: u64 },
    /// `DeleteOldProjectCopy` in flight.
    Deleting { old_path: String, old_bytes: u64 },
}

/// One "Move to…" run, from picking a folder to deleting the old copy.
#[derive(Debug, Clone)]
pub struct MoveFlow {
    pub project_id: String,
    /// Display name (the id until the project is known).
    pub name: String,
    /// The project's folder before the move (empty while loading).
    pub from: String,
    pub step: Step,
    /// The last request's failure, shown in the dialog.
    pub error: Option<String>,
}

impl MoveFlow {
    /// A flow for project `id`, its details still to come.
    pub fn loading(id: &str) -> Self {
        Self {
            project_id: id.to_string(),
            name: id.to_string(),
            from: String::new(),
            step: Step::Loading,
            error: None,
        }
    }

    /// The project's details arrived: pick a folder.
    pub fn loaded(&mut self, name: &str, path: &str) {
        self.name = name.to_string();
        self.from = path.to_string();
        if self.step == Step::Loading {
            self.step = Step::Pick;
        }
    }

    /// The default folder name at the destination: the project folder's.
    pub fn folder_name(&self) -> String {
        last_component(&self.from)
            .unwrap_or(self.name.as_str())
            .to_string()
    }

    /// `MoveProject` sent.
    pub fn start(&mut self) {
        self.error = None;
        self.step = Step::Moving {
            copied: 0,
            total: 0,
        };
    }

    /// A pushed `MoveProgress`: applied (returns true) only while this
    /// project's move runs.
    pub fn on_progress(&mut self, project_id: &str, copied: u64, total: u64) -> bool {
        if project_id != self.project_id || !matches!(self.step, Step::Moving { .. }) {
            return false;
        }
        self.step = Step::Moving { copied, total };
        true
    }

    /// The move's reply.
    pub fn finished(&mut self, result: Result<(String, String, u64), String>) {
        match result {
            Ok((path, old_path, old_bytes)) => {
                self.error = None;
                self.from = path;
                self.step = Step::Moved {
                    old_path,
                    old_bytes,
                };
            }
            Err(e) => {
                // Nothing moved: pick again (or cancel).
                self.error = Some(e);
                self.step = Step::Pick;
            }
        }
    }

    /// `DeleteOldProjectCopy` sent (from [`Step::Moved`]).
    pub fn start_delete(&mut self) -> bool {
        let Step::Moved {
            old_path,
            old_bytes,
        } = &self.step
        else {
            return false;
        };
        self.step = Step::Deleting {
            old_path: old_path.clone(),
            old_bytes: *old_bytes,
        };
        self.error = None;
        true
    }

    /// The delete failed: back to the question, with why.
    pub fn delete_failed(&mut self, e: String) {
        if let Step::Deleting {
            old_path,
            old_bytes,
        } = &self.step
        {
            self.step = Step::Moved {
                old_path: old_path.clone(),
                old_bytes: *old_bytes,
            };
        }
        self.error = Some(e);
    }

    /// A request is in flight: the dialog's controls wait.
    pub fn busy(&self) -> bool {
        matches!(
            self.step,
            Step::Loading | Step::Moving { .. } | Step::Deleting { .. }
        )
    }

    /// Closing now abandons nothing: not while copying or deleting (the
    /// dialog is only hidden then).
    pub fn can_close(&self) -> bool {
        !matches!(self.step, Step::Moving { .. } | Step::Deleting { .. })
    }
}

/// The destination folder: `name` inside `parent`, checked as far as the
/// GUI can (the daemon checks the rest).
pub fn destination(parent: &str, name: &str, from: &str) -> Result<String, String> {
    let parent = parent.trim();
    let name = name.trim();
    if parent.is_empty() {
        return Err("Pick the folder to move the project into.".into());
    }
    if !is_absolute(parent) {
        return Err("Use a full path for the folder to move into.".into());
    }
    if name.is_empty() {
        return Err("Enter a name for the project's folder.".into());
    }
    if name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err("The folder name can't contain / or \\.".into());
    }
    let dest = join(parent, name);
    if !from.is_empty() && same_path(&dest, from) {
        return Err("That is where the project is already.".into());
    }
    if !from.is_empty() && inside(&dest, from) {
        return Err("Pick a folder outside the project itself.".into());
    }
    Ok(dest)
}

/// `path` is inside folder `dir` (not equal to it).
fn inside(path: &str, dir: &str) -> bool {
    let sep = separator(dir);
    let dir = dir.trim_end_matches(['/', '\\']);
    let prefix = format!("{dir}{sep}");
    if sep == '\\' {
        path.len() > prefix.len()
            && path.is_char_boundary(prefix.len())
            && path[..prefix.len()].eq_ignore_ascii_case(&prefix)
    } else {
        path.starts_with(&prefix)
    }
}

fn is_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
}

/// The last folder of `path`, if any.
pub fn last_component(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty() && !s.ends_with(':'))
}

/// The folder `path` is in (where the browser starts: next to the
/// project), if any.
pub fn parent_of(path: &str) -> Option<String> {
    let t = path.trim_end_matches(['/', '\\']);
    let cut = t.rfind(['/', '\\'])?;
    let parent = &t[..cut];
    Some(if parent.is_empty() {
        "/".to_string()
    } else if parent.len() == 2 && parent.ends_with(':') {
        format!("{parent}\\")
    } else {
        parent.to_string()
    })
}

/// Copy progress, 0.0–100.0 (0 before the total is known).
pub fn percent(copied: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (copied.min(total) as f64 * 100.0 / total as f64) as f32
    }
}

/// "12.0 GB of 30.0 GB (40%)", or "Counting files…" before the first push.
pub fn progress_label(copied: u64, total: u64) -> String {
    if total == 0 {
        return "Counting files\u{2026}".into();
    }
    format!(
        "{} of {} ({:.0}%)",
        human_bytes(copied.min(total)),
        human_bytes(total),
        percent(copied, total).floor()
    )
}

/// The confirm-delete question.
pub fn delete_question(old_path: &str, old_bytes: u64) -> String {
    format!(
        "Delete the old copy at {old_path}? Frees {}.",
        human_bytes(old_bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow() -> MoveFlow {
        let mut f = MoveFlow::loading("my-game");
        f.loaded("My Game", r"E:\Games\MyGame");
        f
    }

    #[test]
    fn steps_through_a_move_and_the_delete() {
        let mut f = MoveFlow::loading("my-game");
        assert!(f.busy());
        assert_eq!(f.name, "my-game");
        f.loaded("My Game", r"E:\Games\MyGame");
        assert_eq!(f.step, Step::Pick);
        assert_eq!(f.folder_name(), "MyGame");
        assert!(!f.busy() && f.can_close());

        f.start();
        assert!(f.busy() && !f.can_close());
        assert!(!f.on_progress("other", 1, 2), "another project's move");
        assert!(f.on_progress("my-game", 12 << 30, 30 << 30));
        assert_eq!(
            f.step,
            Step::Moving {
                copied: 12 << 30,
                total: 30 << 30
            }
        );

        f.finished(Ok((
            r"X:\MyGame".into(),
            r"E:\Games\MyGame".into(),
            30 << 30,
        )));
        assert_eq!(f.from, r"X:\MyGame");
        assert!(!f.on_progress("my-game", 1, 2), "a late push is dropped");
        assert!(f.can_close());
        assert!(f.start_delete());
        assert!(!f.start_delete(), "once");
        assert!(!f.can_close());
        f.delete_failed("in use".into());
        assert_eq!(
            f.step,
            Step::Moved {
                old_path: r"E:\Games\MyGame".into(),
                old_bytes: 30 << 30
            }
        );
        assert_eq!(f.error.as_deref(), Some("in use"));
        assert!(f.start_delete());
        assert_eq!(f.error, None);
    }

    #[test]
    fn a_failed_move_goes_back_to_picking() {
        let mut f = flow();
        f.start();
        f.finished(Err("The project has 1 live session".into()));
        assert_eq!(f.step, Step::Pick);
        assert_eq!(f.from, r"E:\Games\MyGame", "nothing moved");
        assert!(f.error.is_some());
        f.start();
        assert_eq!(f.error, None);
    }

    #[test]
    fn destination_checks() {
        let from = r"E:\Games\MyGame";
        assert_eq!(destination(r"X:\", "MyGame", from), Ok(r"X:\MyGame".into()));
        assert_eq!(
            destination("/mnt/fast/", " game ", "/home/me/vibed/game"),
            Ok("/mnt/fast/game".into())
        );
        assert!(destination("", "MyGame", from).is_err());
        assert!(destination("relative", "MyGame", from).is_err());
        assert!(destination(r"X:\", "", from).is_err());
        assert!(destination(r"X:\", r"a\b", from).is_err());
        assert!(destination(r"X:\", "..", from).is_err());
        assert!(
            destination(r"e:\games", "mygame", from).is_err(),
            "same place"
        );
        assert!(
            destination(r"E:\Games\MyGame\sub", "x", from).is_err(),
            "inside"
        );
        assert!(destination(r"E:\Games\MyGameOld", "x", from).is_ok());
        assert!(destination("/home/me", "game", "/home/me/game/").is_err());
    }

    #[test]
    fn names_and_parents() {
        assert_eq!(last_component(r"E:\Games\MyGame\"), Some("MyGame"));
        assert_eq!(last_component("/home/me/game"), Some("game"));
        assert_eq!(last_component(r"E:\"), None);
        assert_eq!(last_component("/"), None);
        assert_eq!(parent_of(r"E:\Games\MyGame").as_deref(), Some(r"E:\Games"));
        assert_eq!(parent_of(r"E:\MyGame").as_deref(), Some(r"E:\"));
        assert_eq!(parent_of("/game").as_deref(), Some("/"));
        assert_eq!(parent_of("/home/me/game/").as_deref(), Some("/home/me"));
        assert_eq!(parent_of("game"), None);
        let mut f = MoveFlow::loading("x");
        assert_eq!(f.folder_name(), "x", "falls back on the name");
        f.loaded("x", "/srv/projects/x-repo");
        assert_eq!(f.folder_name(), "x-repo");
    }

    #[test]
    fn labels() {
        assert_eq!(progress_label(0, 0), "Counting files\u{2026}");
        assert_eq!(
            progress_label(12 << 30, 30 << 30),
            "12.0 GB of 30.0 GB (40%)"
        );
        assert_eq!(progress_label(40, 30), "30 B of 30 B (100%)");
        assert_eq!(percent(1, 3).floor(), 33.0);
        assert_eq!(percent(5, 0), 0.0);
        assert_eq!(
            delete_question(r"E:\Games\MyGame", 30 << 30),
            r"Delete the old copy at E:\Games\MyGame? Frees 30.0 GB."
        );
    }
}
