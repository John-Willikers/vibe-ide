//! The per-session disk cost notice (#190): a big project on a drive
//! that can't clone files costs a full copy of its checkout per session.
//! Shown on the workspace and in the New session dialog until dismissed
//! for that project; plus the "Can clone: yes/no" line of project details.

use vibe_proto::{ProjectInfo, ProjectStorage};

use super::sysstats::fmt_bytes;

/// Checkouts from this size up get the notice (5 GB).
pub const NOTICE_MIN_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Whether the notice shows: a probed project at least
/// [`NOTICE_MIN_BYTES`] big on a volume that can't clone, not dismissed.
pub fn shows_notice(storage: Option<&ProjectStorage>, dismissed: bool) -> bool {
    !dismissed && storage.is_some_and(|s| !s.can_clone && s.checkout_bytes >= NOTICE_MIN_BYTES)
}

/// A Windows drive (`E:\`, `E:`, or a folder on one).
pub fn is_windows_volume(volume: &str) -> bool {
    let b = volume.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// How the notice names the volume: "drive E:", "the volume at /mnt/data".
pub fn volume_label(volume: &str) -> String {
    if is_windows_volume(volume) && volume.len() <= 3 {
        return format!("drive {}", &volume[..2]);
    }
    let trimmed = volume.trim_end_matches(['/', '\\']);
    match (volume.is_empty(), trimmed.is_empty()) {
        (true, _) => "its drive".to_string(),
        (false, true) => format!("the volume at {volume}"),
        (false, false) => format!("the volume at {trimmed}"),
    }
}

/// "Each session on this project uses about 30 GB (drive E: is NTFS).
/// Put it on a Dev Drive to share files between sessions." Away from
/// Windows the fix is a filesystem that clones.
pub fn notice_text(s: &ProjectStorage) -> String {
    let fs = if s.filesystem.is_empty() {
        "a filesystem that can't clone files".to_string()
    } else {
        s.filesystem.clone()
    };
    let fix = if is_windows_volume(&s.volume) {
        "Put it on a Dev Drive to share files between sessions."
    } else {
        "Put it on a filesystem that can clone files (Btrfs, XFS, or APFS on a Mac) \
         to share files between sessions."
    };
    format!(
        "Each session on this project uses about {} ({} is {fs}). {fix}",
        fmt_bytes(s.checkout_bytes),
        volume_label(&s.volume),
    )
}

/// The project-details line: "Can clone: no · NTFS on E: · 30 GB checkout,
/// 120 GB free"; "Storage: checking…" before the first probe.
pub fn clone_line(storage: Option<&ProjectStorage>) -> String {
    let Some(s) = storage else {
        return "Storage: checking…".to_string();
    };
    let mut line = format!("Can clone: {}", if s.can_clone { "yes" } else { "no" });
    if !s.filesystem.is_empty() {
        line.push_str(" · ");
        line.push_str(&s.filesystem);
        if !s.volume.is_empty() {
            let on = if is_windows_volume(&s.volume) && s.volume.len() <= 3 {
                s.volume[..2].to_string()
            } else {
                s.volume.clone()
            };
            line.push_str(" on ");
            line.push_str(&on);
        }
    }
    line.push_str(&format!(" · {} checkout", fmt_bytes(s.checkout_bytes)));
    if let Some(free) = s.free_bytes {
        line.push_str(&format!(", {} free", fmt_bytes(free)));
    }
    line
}

/// The notice's buttons, for the actions other parts of the epic bring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAction {
    /// Open the Dev Drive wizard (#191).
    CreateDevDrive,
    /// Move the project to another folder or drive (#192).
    MoveProject,
}

impl StorageAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::CreateDevDrive => "Create a Dev Drive…",
            Self::MoveProject => "Move project…",
        }
    }
}

/// Which [`StorageAction`]s this build has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Available {
    pub dev_drive_wizard: bool,
    pub move_project: bool,
}

/// What this build offers: neither the Dev Drive wizard nor Move project
/// is built yet, so the notice is text only.
///
/// HOOK(#191, #192): when the Dev Drive wizard (#191) / Move project (#192)
/// merge, flip their flag here and open them from
/// `Workspace::on_storage_action` (workspace/storage.rs).
pub const AVAILABLE: Available = Available {
    dev_drive_wizard: false,
    move_project: false,
};

/// The notice's buttons: only for a project on a Windows drive, and only
/// the actions `available`.
pub fn notice_actions(s: &ProjectStorage, available: Available) -> Vec<StorageAction> {
    if !is_windows_volume(&s.volume) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if available.dev_drive_wizard {
        out.push(StorageAction::CreateDevDrive);
    }
    if available.move_project {
        out.push(StorageAction::MoveProject);
    }
    out
}

/// A fresh project list (`fresh`) keeps the storage `known` had for a
/// project at the same path when it brings none: a probe pushed while the
/// list was on its way.
pub fn keep_known(fresh: &mut [ProjectInfo], known: &[ProjectInfo]) {
    for p in fresh.iter_mut().filter(|p| p.storage.is_none()) {
        p.storage = known
            .iter()
            .find(|k| k.id == p.id && k.path == p.path)
            .and_then(|k| k.storage.clone());
    }
}

/// The settings key a dismissal is saved under: project ids are per host.
pub fn dismiss_key(host: &str, project_id: &str) -> String {
    format!("{host}/{project_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    fn storage(fs: &str, volume: &str, can_clone: bool, bytes: u64) -> ProjectStorage {
        ProjectStorage {
            filesystem: fs.into(),
            volume: volume.into(),
            can_clone,
            checkout_bytes: bytes,
            free_bytes: Some(120 * GB),
        }
    }

    #[test]
    fn notice_shows_for_a_big_project_that_cannot_clone() {
        let ntfs = storage("NTFS", "E:\\", false, 30 * GB);
        assert!(shows_notice(Some(&ntfs), false));
        // Dismissed for this project.
        assert!(!shows_notice(Some(&ntfs), true));
        // The same project on a Dev Drive.
        let refs = storage("ReFS", "D:\\", true, 30 * GB);
        assert!(!shows_notice(Some(&refs), false));
        // Small projects, and the threshold itself.
        assert!(!shows_notice(
            Some(&storage("NTFS", "E:\\", false, 4 * GB)),
            false
        ));
        assert!(shows_notice(
            Some(&storage("ext4", "/", false, NOTICE_MIN_BYTES)),
            false
        ));
        // Not probed yet.
        assert!(!shows_notice(None, false));
    }

    #[test]
    fn notice_text_names_the_cost_and_the_fix() {
        assert_eq!(
            notice_text(&storage("NTFS", "E:\\", false, 30 * GB)),
            "Each session on this project uses about 30 GB (drive E: is NTFS). \
             Put it on a Dev Drive to share files between sessions."
        );
        let linux = notice_text(&storage("ext4", "/mnt/data", false, 7 * GB));
        assert!(
            linux.starts_with(
                "Each session on this project uses about 7.0 GB (the volume at /mnt/data is ext4)."
            ),
            "{linux}"
        );
        assert!(!linux.contains("Dev Drive"), "{linux}");
        assert!(notice_text(&storage("ext4", "/", false, 7 * GB)).contains("(the volume at / is"));
    }

    #[test]
    fn clone_line_confirms_a_move() {
        assert_eq!(
            clone_line(Some(&storage("ReFS", "D:\\", true, 30 * GB))),
            "Can clone: yes · ReFS on D: · 30 GB checkout, 120 GB free"
        );
        assert_eq!(
            clone_line(Some(&ProjectStorage {
                free_bytes: None,
                ..storage("ext4", "/", false, 1024)
            })),
            "Can clone: no · ext4 on / · 1.0 KB checkout"
        );
        assert_eq!(clone_line(None), "Storage: checking…");
    }

    #[test]
    fn buttons_only_on_windows_and_only_once_built() {
        let win = storage("NTFS", "E:\\", false, 30 * GB);
        let linux = storage("ext4", "/", false, 30 * GB);
        assert!(notice_actions(&win, AVAILABLE).is_empty(), "not built yet");
        let all = Available {
            dev_drive_wizard: true,
            move_project: true,
        };
        assert_eq!(
            notice_actions(&win, all),
            [StorageAction::CreateDevDrive, StorageAction::MoveProject]
        );
        assert!(notice_actions(&linux, all).is_empty());
    }

    #[test]
    fn a_fresh_list_keeps_a_pushed_probe() {
        let project = |id: &str, path: &str, s: Option<ProjectStorage>| ProjectInfo {
            id: id.into(),
            name: id.into(),
            path: path.into(),
            branch: None,
            active_sessions: 0,
            last_opened: None,
            external: false,
            default_agent: None,
            share_transcripts: false,
            storage: s,
        };
        let pushed = storage("NTFS", "E:\\", false, 30 * GB);
        let newer = storage("ReFS", "D:\\", true, 30 * GB);
        let known = [
            project("a", "/a", Some(pushed.clone())),
            project("b", "/b", Some(pushed.clone())),
            project("c", "/c", Some(pushed.clone())),
        ];
        let mut fresh = [
            project("a", "/a", None),
            project("b", "/moved", None),
            project("c", "/c", Some(newer.clone())),
        ];
        keep_known(&mut fresh, &known);
        assert_eq!(fresh[0].storage, Some(pushed));
        assert_eq!(fresh[1].storage, None, "moved: probed afresh");
        assert_eq!(fresh[2].storage, Some(newer));
    }

    #[test]
    fn volume_labels() {
        assert_eq!(volume_label("E:\\"), "drive E:");
        assert_eq!(volume_label("E:"), "drive E:");
        assert_eq!(volume_label("C:\\mnt\\dev"), "the volume at C:\\mnt\\dev");
        assert_eq!(volume_label("/"), "the volume at /");
        assert_eq!(volume_label(""), "its drive");
        assert_eq!(dismiss_key("box", "my-app"), "box/my-app");
    }
}
