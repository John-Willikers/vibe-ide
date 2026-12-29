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
