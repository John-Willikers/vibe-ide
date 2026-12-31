//! The Windows Dev Drive wizard's wire types (protocol 60): see
//! [`ClientMsg::DevDrivePreflight`](crate::ClientMsg::DevDrivePreflight)
//! and [`ClientMsg::CreateDevDrive`](crate::ClientMsg::CreateDevDrive).
//!
//! A Dev Drive here is a growable VHDX file on an existing drive, attached
//! and formatted as a ReFS Dev Drive, so session worktrees on it can be
//! block-cloned instead of copied.

use serde::{Deserialize, Serialize};

/// Smallest Dev Drive Windows makes, in GB.
pub const DEV_DRIVE_MIN_GB: u64 = 50;
/// Largest VHDX we offer, in GB (the format's limit is 64 TB).
pub const DEV_DRIVE_MAX_GB: u64 = 64 * 1024;
/// The label a new Dev Drive gets unless the user picks another.
pub const DEV_DRIVE_DEFAULT_LABEL: &str = "Vibe";

/// What the user picked in the wizard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveSpec {
    /// Where the VHDX file goes, e.g. `E:\VibeDevDrive.vhdx`. The file
    /// must not exist yet; its folder is made if missing.
    pub vhdx_path: String,
    /// The drive's maximum size in GB (at least [`DEV_DRIVE_MIN_GB`]); the
    /// file starts small and grows as it fills.
    pub size_gb: u64,
    /// The new drive's letter, `D`..`Z`.
    pub letter: char,
    /// The volume label (at most 32 characters).
    pub label: String,
}

/// One preflight check, with a plain reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveCheck {
    /// Stable id: `windows`, `devdrive`, `path`, `size`, `space`,
    /// `letter`, `label`.
    pub id: String,
    /// What is checked, e.g. "Windows 11 with Dev Drive support".
    pub title: String,
    pub ok: bool,
    /// What was found, or why it fails and what to do.
    pub detail: String,
}

/// A drive the VHDX could live on (fixed, NTFS or ReFS, with a letter).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveVolume {
    /// `E:\`.
    pub root: String,
    /// Empty when it has none.
    pub label: String,
    /// `NTFS`, `ReFS`...
    pub filesystem: String,
    pub free_bytes: u64,
    pub size_bytes: u64,
}

/// Reply to [`ClientMsg::DevDrivePreflight`](crate::ClientMsg::DevDrivePreflight).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDrivePreflight {
    /// The daemon runs natively on Windows (the wizard is only offered
    /// then; elsewhere `checks` says why not).
    pub windows: bool,
    /// Every check passed: [`ClientMsg::CreateDevDrive`] with the checked
    /// spec should work.
    ///
    /// [`ClientMsg::CreateDevDrive`]: crate::ClientMsg::CreateDevDrive
    pub ready: bool,
    pub checks: Vec<DevDriveCheck>,
    /// Drives the VHDX can go on, most free space first.
    pub volumes: Vec<DevDriveVolume>,
    /// Letters no drive uses, `D`..`Z` in order.
    pub free_letters: Vec<char>,
    /// The spec that was checked: the request's, or the suggested one
    /// (the projects' drive, a size from the projects and the free space,
    /// the first free letter, "Vibe") when the request had none. `None`
    /// when nothing can be suggested (not Windows, no usable drive).
    pub spec: Option<DevDriveSpec>,
    /// The size of the largest project, in bytes (0 when unknown), which
    /// the suggested size is based on.
    pub largest_project_bytes: u64,
}

/// Reply to [`ClientMsg::CreateDevDrive`](crate::ClientMsg::CreateDevDrive)
/// when the drive is made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveCreated {
    pub spec: DevDriveSpec,
    /// The new drive's root, `X:\`.
    pub root: String,
    /// The scheduled task that re-attaches the VHDX at startup, e.g.
    /// `\Vibe\Attach Dev Drive X`; empty when none was made.
    pub reattach_task: String,
    /// The script's log, line by line.
    pub log: Vec<String>,
}

// ---- Dev Drive health (protocol 62) ----

/// The re-attach task version Vibe makes now; an older one can be updated
/// ([`DevDriveAction::UpdateTask`]).
pub const DEV_DRIVE_TASK_VERSION: u32 = 2;

/// One line of a re-attach task's log (`%ProgramData%\Vibe\devdrive-X.log`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveLogLine {
    /// When, UTC, RFC 3339 (`2026-12-31T08:00:05Z`); the GUI shows it in
    /// local time.
    pub at: String,
    /// `ok`, `retry` or `failed`.
    pub kind: String,
    pub text: String,
}

/// A Dev Drive's re-attach task, as Task Scheduler has it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveTask {
    /// `\Vibe\Attach Dev Drive X`.
    pub path: String,
    /// Which version of Vibe's task it is: 1 for the first (one try at
    /// startup, no log), [`DEV_DRIVE_TASK_VERSION`] for the current one.
    pub version: u32,
    /// `Ready`, `Running`, `Disabled`...
    pub state: String,
    /// When it last ran, UTC, RFC 3339; `None` when it never did.
    pub last_run: Option<String>,
    /// Its last result (0 is success; Task Scheduler's codes otherwise).
    pub last_result: Option<i64>,
}

/// An action that fixes something wrong with a Dev Drive; each one runs
/// through one UAC prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DevDriveAction {
    /// Attach the VHDX and give it its letter back.
    Reattach,
    /// `Repair-Volume -Scan`, then `-SpotFix` when it found errors.
    ScanFix,
    /// Make the re-attach task again (missing, old or broken).
    UpdateTask,
}

impl DevDriveAction {
    /// The button's text.
    pub fn label(self) -> &'static str {
        match self {
            DevDriveAction::Reattach => "Reattach",
            DevDriveAction::ScanFix => "Scan & fix",
            DevDriveAction::UpdateTask => "Update startup task",
        }
    }
}

/// One thing wrong with a drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveProblem {
    pub text: String,
    /// What fixes it, when Vibe can.
    pub fix: Option<DevDriveAction>,
}

/// A Dev Drive Vibe made (remembered when made, or found from its task)
/// and how it is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveHealth {
    /// What it was made with; a drive found from its task has only the
    /// path and the letter (size 0, empty label).
    pub spec: DevDriveSpec,
    /// `X:\`.
    pub root: String,
    /// Found from a re-attach task, not remembered when made (made
    /// before Vibe remembered its drives).
    pub discovered: bool,
    /// The VHDX file is there (its drive is reachable).
    pub vhdx_found: bool,
    /// The VHDX is attached as a disk.
    pub attached: bool,
    /// Its letter is mounted.
    pub mounted: bool,
    /// The volume's file system (`ReFS`); empty when not mounted.
    pub filesystem: String,
    /// `Get-Volume`'s `HealthStatus`: `Healthy`, `Warning`, `Unhealthy`;
    /// empty when not mounted.
    pub health: String,
    /// Its `OperationalStatus` (`OK`, `Full Repair Needed`...).
    pub operational: String,
    /// Its re-attach task; `None` when there is none.
    pub task: Option<DevDriveTask>,
    /// The task log's last lines, oldest first.
    pub log: Vec<DevDriveLogLine>,
    /// What's wrong, worst first; empty when all is well.
    pub problems: Vec<DevDriveProblem>,
}

impl DevDriveHealth {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }

    /// The actions its problems call for, each once, in order.
    pub fn fixes(&self) -> Vec<DevDriveAction> {
        let mut v = Vec::new();
        for f in self.problems.iter().filter_map(|p| p.fix) {
            if !v.contains(&f) {
                v.push(f);
            }
        }
        v
    }

    /// Its task is one an older Vibe made.
    pub fn task_outdated(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|t| t.version < DEV_DRIVE_TASK_VERSION)
    }
}

/// Reply to [`ClientMsg::DevDriveStatus`](crate::ClientMsg::DevDriveStatus).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveReport {
    /// The daemon runs natively on Windows; elsewhere there are no drives.
    pub windows: bool,
    pub drives: Vec<DevDriveHealth>,
}

/// Reply to [`ClientMsg::DevDriveAction`](crate::ClientMsg::DevDriveAction).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevDriveActionDone {
    /// The action's log, line by line.
    pub log: Vec<String>,
    /// The drives' status after it.
    pub report: DevDriveReport,
}
