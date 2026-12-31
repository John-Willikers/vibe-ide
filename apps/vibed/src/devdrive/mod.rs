//! The Windows Dev Drive wizard (`DevDrivePreflight`, protocol 60): make
//! a growable VHDX on an existing drive, attached and formatted as a ReFS
//! Dev Drive, so session worktrees on it can be block-cloned.
//!
//! The preflight asks PowerShell once for the Windows build, whether
//! `Format-Volume` has `-DevDrive`, the drives and the letters in use
//! ([`PROBE_SCRIPT`]), then checks the user's choices (or suggests some)
//! against that. Everything but running PowerShell is plain code that
//! builds and is tested on every platform; on a host that isn't native
//! Windows the preflight just says so.

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use vibe_proto::{
    DEV_DRIVE_DEFAULT_LABEL, DEV_DRIVE_MAX_GB, DEV_DRIVE_MIN_GB, DevDriveCheck, DevDriveCreated,
    DevDrivePreflight, DevDriveReport, DevDriveSpec, DevDriveVolume, ErrorCode,
};

use crate::server::State;

mod actions;
mod create;
mod known;
mod script;
mod status;
pub(crate) mod watch;
#[cfg(windows)]
mod windows;

/// First Windows build with Dev Drive (Windows 11 22H2).
pub const MIN_BUILD: u32 = 22621;
/// Longest volume label ReFS takes.
pub const MAX_LABEL: usize = 32;
/// How long the preflight may spend measuring projects.
const SIZE_BUDGET: Duration = Duration::from_secs(3);

const GIB: u64 = 1 << 30;

/// A failed request, for `ServerMsg::Error`.
pub(crate) type Fail = (ErrorCode, String);

/// What [`PROBE_SCRIPT`] prints, as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct Probe {
    /// `CurrentBuildNumber`, 0 when unknown.
    pub build: u32,
    /// `Format-Volume` has a `-DevDrive` parameter.
    pub devdrive: bool,
    pub volumes: Vec<ProbeVolume>,
    /// Letters of every drive Windows knows (network and optical ones too).
    pub used: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ProbeVolume {
    /// One letter, or empty for a volume without one.
    pub letter: Option<String>,
    pub label: Option<String>,
    pub filesystem: Option<String>,
    /// `Fixed`, `Removable`, `CD-ROM`...
    #[serde(rename = "type")]
    pub drive_type: Option<String>,
    pub free: u64,
    pub size: u64,
}

impl ProbeVolume {
    fn letter(&self) -> Option<char> {
        let l = self.letter.as_deref()?.trim();
        let mut c = l.chars();
        let first = c.next()?.to_ascii_uppercase();
        (first.is_ascii_uppercase() && c.next().is_none()).then_some(first)
    }

    /// A VHDX can live on it: fixed, NTFS or ReFS, with a letter.
    fn usable(&self) -> bool {
        let fs = self.filesystem.as_deref().unwrap_or("");
        self.letter().is_some()
            && self
                .drive_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("fixed"))
            && (fs.eq_ignore_ascii_case("ntfs") || fs.eq_ignore_ascii_case("refs"))
    }
}

/// Prints a [`Probe`] as one line of JSON. `DriveLetter` is a `[char]`
/// (NUL when there is none), so the letters are filtered on our side.
pub(crate) const PROBE_SCRIPT: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$cv = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$fv = Get-Command Format-Volume
$vols = @(Get-Volume | ForEach-Object {
  [ordered]@{
    letter = ([string]$_.DriveLetter).Trim([char]0)
    label = [string]$_.FileSystemLabel
    filesystem = [string]$_.FileSystem
    type = [string]$_.DriveType
    free = [uint64]$_.SizeRemaining
    size = [uint64]$_.Size
  }
})
$used = @([System.IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name.Substring(0, 1) })
[ordered]@{
  build = [int]$cv.CurrentBuildNumber
  devdrive = [bool]($fv -and $fv.Parameters.ContainsKey('DevDrive'))
  volumes = $vols
  used = $used
} | ConvertTo-Json -Depth 4 -Compress
"#;

/// Parse [`PROBE_SCRIPT`]'s output (a UTF-8 BOM and blank lines around it
/// are fine).
pub(crate) fn parse_probe(out: &str) -> Result<Probe, String> {
    let text = out.trim_start_matches('\u{feff}').trim();
    serde_json::from_str(text).map_err(|e| format!("could not read the PowerShell probe: {e}"))
}

/// The drives a VHDX can go on, most free space first.
pub(crate) fn usable_volumes(probe: &Probe) -> Vec<DevDriveVolume> {
    let mut v: Vec<DevDriveVolume> = probe
        .volumes
        .iter()
        .filter(|v| v.usable())
        .filter_map(|v| {
            Some(DevDriveVolume {
                root: format!("{}:\\", v.letter()?),
                label: v.label.clone().unwrap_or_default(),
                filesystem: v.filesystem.clone().unwrap_or_default(),
                free_bytes: v.free,
                size_bytes: v.size,
            })
        })
        .collect();
    v.sort_by(|a, b| b.free_bytes.cmp(&a.free_bytes).then(a.root.cmp(&b.root)));
    v
}

/// Letters `D`..`Z` no drive (or volume) uses.
pub(crate) fn free_letters(probe: &Probe) -> Vec<char> {
    let mut used: Vec<char> = probe.volumes.iter().filter_map(|v| v.letter()).collect();
    used.extend(probe.used.iter().filter_map(|u| {
        let c = u.trim().chars().next()?.to_ascii_uppercase();
        c.is_ascii_uppercase().then_some(c)
    }));
    ('D'..='Z').filter(|c| !used.contains(c)).collect()
}

/// The drive letter a Windows path starts with (`E:\...` → `E`).
pub(crate) fn drive_of(path: &str) -> Option<char> {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        .then(|| (b[0] as char).to_ascii_uppercase())
}

/// A VHDX path we can hand to diskpart and PowerShell: absolute
/// (`X:\...`), ending in `.vhdx`, no `..`, no characters Windows forbids
/// in names (so no `"` either, which keeps the quoting simple).
pub fn validate_path(path: &str) -> Result<(), String> {
    let p = path.trim();
    if p.is_empty() {
        return Err("Pick where the VHDX file goes.".into());
    }
    let b = p.as_bytes();
    if drive_of(p).is_none() || b.get(2) != Some(&b'\\') {
        return Err(format!(
            "\"{p}\" isn't a full Windows path; use one like E:\\VibeDevDrive.vhdx."
        ));
    }
    if p.len() > 240 {
        return Err("That path is too long; pick a shorter one.".into());
    }
    let rest = &p[3..];
    if let Some(c) = rest
        .chars()
        .find(|c| c.is_control() || matches!(c, '"' | '<' | '>' | '|' | '?' | '*' | ':' | '/'))
    {
        return Err(format!("The path can't contain {c:?}."));
    }
    let parts: Vec<&str> = rest.split('\\').collect();
    if parts
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == ".." || s.ends_with(' ') || s.ends_with('.'))
    {
        return Err(
            "The path has an empty, \".\" or \"..\" part, or one ending in a space or dot.".into(),
        );
    }
    let name = parts.last().copied().unwrap_or("");
    if !name.to_ascii_lowercase().ends_with(".vhdx") || name.len() <= ".vhdx".len() {
        return Err("The file name must end in .vhdx.".into());
    }
    Ok(())
}

/// [`DEV_DRIVE_MIN_GB`]..=[`DEV_DRIVE_MAX_GB`].
pub fn validate_size(size_gb: u64) -> Result<(), String> {
    if size_gb < DEV_DRIVE_MIN_GB {
        Err(format!(
            "A Dev Drive must be at least {DEV_DRIVE_MIN_GB} GB."
        ))
    } else if size_gb > DEV_DRIVE_MAX_GB {
        Err(format!("At most {DEV_DRIVE_MAX_GB} GB (64 TB)."))
    } else {
        Ok(())
    }
}

/// `D`..`Z` (either case); the upper-case letter.
pub fn validate_letter(letter: char) -> Result<char, String> {
    let l = letter.to_ascii_uppercase();
    if ('D'..='Z').contains(&l) {
        Ok(l)
    } else {
        Err(format!("Pick a drive letter from D to Z, not {letter:?}."))
    }
}

/// 1 to [`MAX_LABEL`] characters, none of those labels can't hold.
pub fn validate_label(label: &str) -> Result<(), String> {
    let l = label.trim();
    if l.is_empty() {
        return Err("Give the drive a label.".into());
    }
    if l.chars().count() > MAX_LABEL {
        return Err(format!("A label has at most {MAX_LABEL} characters."));
    }
    if let Some(c) = l.chars().find(|c| {
        c.is_control() || matches!(c, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|')
    }) {
        return Err(format!("A label can't contain {c:?}."));
    }
    Ok(())
}

/// The spec with its letter upper-cased and its text trimmed.
pub(crate) fn normalized(spec: &DevDriveSpec) -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: spec.vhdx_path.trim().to_string(),
        size_gb: spec.size_gb,
        letter: spec.letter.to_ascii_uppercase(),
        label: spec.label.trim().to_string(),
    }
}

/// A sensible spec: the VHDX on the projects' drive (or the roomiest one
/// when that can't hold the minimum), sized at the smaller of twice the
/// largest project and half the free space (never under the minimum),
/// the first free letter, "Vibe". `exists` tells taken file names apart.
pub(crate) fn suggest(
    probe: &Probe,
    projects_root: &str,
    largest_project: u64,
    exists: &dyn Fn(&str) -> bool,
) -> Option<DevDriveSpec> {
    let vols = usable_volumes(probe);
    let fits = |v: &&DevDriveVolume| v.free_bytes >= DEV_DRIVE_MIN_GB * GIB;
    let home = drive_of(projects_root);
    let vol = vols
        .iter()
        .filter(fits)
        .find(|v| drive_of(&v.root) == home)
        .or_else(|| vols.iter().find(fits))?;
    let half_free = vol.free_bytes / 2 / GIB;
    let twice = (largest_project.saturating_mul(2)).div_ceil(GIB);
    let size_gb = twice
        .min(half_free)
        .clamp(DEV_DRIVE_MIN_GB, DEV_DRIVE_MAX_GB);
    let vhdx_path = (1..100)
        .map(|n| match n {
            1 => format!("{}VibeDevDrive.vhdx", vol.root),
            n => format!("{}VibeDevDrive-{n}.vhdx", vol.root),
        })
        .find(|p| !exists(p))?;
    Some(DevDriveSpec {
        vhdx_path,
        size_gb,
        letter: free_letters(probe).first().copied().unwrap_or('Z'),
        label: DEV_DRIVE_DEFAULT_LABEL.into(),
    })
}

fn check(id: &str, title: &str, result: Result<String, String>) -> DevDriveCheck {
    let (ok, detail) = match result {
        Ok(d) => (true, d),
        Err(d) => (false, d),
    };
    DevDriveCheck {
        id: id.into(),
        title: title.into(),
        ok,
        detail,
    }
}

/// Every check of `spec` against the probe; `exists` says whether a path
/// is taken.
pub(crate) fn checks(
    probe: &Probe,
    spec: &DevDriveSpec,
    exists: &dyn Fn(&str) -> bool,
) -> Vec<DevDriveCheck> {
    let spec = normalized(spec);
    let mut out = vec![
        check(
            "windows",
            "Windows 11 with Dev Drive support",
            if probe.build >= MIN_BUILD {
                Ok(format!("Windows build {}.", probe.build))
            } else if probe.build == 0 {
                Err("Could not read the Windows build number.".into())
            } else {
                Err(format!(
                    "Dev Drive needs Windows 11 22H2 (build {MIN_BUILD}) or later; this PC runs \
                     build {}. Update Windows first.",
                    probe.build
                ))
            },
        ),
        check(
            "devdrive",
            "Format-Volume can make Dev Drives",
            if probe.devdrive {
                Ok("Format-Volume has -DevDrive.".into())
            } else {
                Err(
                    "Format-Volume on this PC has no -DevDrive option. Install the latest \
                     Windows updates (Dev Drive came in the 2023 updates of Windows 11)."
                        .into(),
                )
            },
        ),
    ];
    let vols = usable_volumes(probe);
    let vol =
        drive_of(&spec.vhdx_path).and_then(|d| vols.iter().find(|v| drive_of(&v.root) == Some(d)));
    out.push(check(
        "path",
        "VHDX location",
        validate_path(&spec.vhdx_path).and_then(|()| {
            let Some(vol) = vol else {
                return Err(format!(
                    "{}: isn't a fixed NTFS or ReFS drive on this PC.",
                    drive_of(&spec.vhdx_path).unwrap_or('?')
                ));
            };
            if exists(&spec.vhdx_path) {
                return Err(format!(
                    "{} already exists; pick another name.",
                    spec.vhdx_path
                ));
            }
            Ok(format!("On {} ({}).", vol.root, vol.filesystem))
        }),
    ));
    out.push(check(
        "size",
        "Size",
        validate_size(spec.size_gb).map(|()| {
            format!(
                "Up to {} GB; the file starts small and grows as it fills.",
                spec.size_gb
            )
        }),
    ));
    out.push(check(
        "space",
        "Free space",
        match vol {
            None => Err("Pick a drive for the VHDX first.".into()),
            Some(v) if v.free_bytes >= spec.size_gb.saturating_mul(GIB) => {
                Ok(format!("{} has {} GB free.", v.root, v.free_bytes / GIB))
            }
            Some(v) => Err(format!(
                "{} has only {} GB free, less than the {} GB the drive can grow to. Pick a \
                 smaller size or another drive.",
                v.root,
                v.free_bytes / GIB,
                spec.size_gb
            )),
        },
    ));
    out.push(check(
        "letter",
        "Drive letter",
        validate_letter(spec.letter).and_then(|l| {
            if free_letters(probe).contains(&l) {
                Ok(format!("{l}: is free."))
            } else {
                Err(format!("{l}: is already in use; pick another letter."))
            }
        }),
    ));
    out.push(check(
        "label",
        "Label",
        validate_label(&spec.label).map(|()| format!("\"{}\".", spec.label)),
    ));
    out
}

/// The preflight for a probed Windows host.
pub(crate) fn preflight_from(
    probe: &Probe,
    spec: Option<DevDriveSpec>,
    projects_root: &str,
    largest_project: u64,
    exists: &dyn Fn(&str) -> bool,
) -> DevDrivePreflight {
    let spec = spec
        .map(|s| normalized(&s))
        .or_else(|| suggest(probe, projects_root, largest_project, exists));
    let checks = match &spec {
        Some(s) => checks(probe, s, exists),
        // No drive can hold one: say so through the checks of an empty spec.
        None => {
            let mut c = checks(probe, &DevDriveSpec::default(), exists);
            for ch in c.iter_mut().filter(|c| c.id == "path") {
                ch.detail = format!(
                    "No fixed NTFS or ReFS drive has the {DEV_DRIVE_MIN_GB} GB free a Dev Drive \
                     needs."
                );
            }
            c
        }
    };
    DevDrivePreflight {
        windows: true,
        ready: spec.is_some() && checks.iter().all(|c| c.ok),
        checks,
        volumes: usable_volumes(probe),
        free_letters: free_letters(probe),
        spec,
        largest_project_bytes: largest_project,
    }
}

/// The reply on a host that isn't native Windows.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn not_windows() -> DevDrivePreflight {
    DevDrivePreflight {
        windows: false,
        ready: false,
        checks: vec![DevDriveCheck {
            id: "windows".into(),
            title: "Windows 11 with Dev Drive support".into(),
            ok: false,
            detail: format!(
                "Dev Drives are a Windows 11 feature; this host runs {}.",
                std::env::consts::OS
            ),
        }],
        ..Default::default()
    }
}

/// Bytes under `root` (symlinks not followed), counted until `deadline`.
fn tree_size(root: &Path, deadline: Instant) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                total = total.saturating_add(e.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    total
}

/// The size of the biggest of `paths`, measured for at most `budget` in
/// all (a project cut short counts what was seen).
pub(crate) fn largest_tree(paths: &[String], budget: Duration) -> u64 {
    let deadline = Instant::now() + budget;
    paths
        .iter()
        .map(|p| tree_size(Path::new(p), deadline))
        .max()
        .unwrap_or(0)
}

/// `DevDrivePreflight`.
pub(crate) fn preflight(
    state: &State,
    spec: Option<DevDriveSpec>,
) -> Result<DevDrivePreflight, Fail> {
    #[cfg(windows)]
    {
        let probe = windows::probe().map_err(|e| (ErrorCode::Io, e))?;
        let root = state.config.projects_root.to_string_lossy().into_owned();
        // Only measured for a suggestion.
        let largest = if spec.is_none() {
            let paths: Vec<String> = state
                .projects
                .list()
                .map(|l| l.into_iter().map(|p| p.path).collect())
                .unwrap_or_default();
            largest_tree(&paths, SIZE_BUDGET)
        } else {
            0
        };
        let exists = |p: &str| Path::new(p).exists();
        Ok(preflight_from(&probe, spec, &root, largest, &exists))
    }
    #[cfg(not(windows))]
    {
        let _ = (state, spec, SIZE_BUDGET);
        Ok(not_windows())
    }
}

/// `CreateDevDrive`: check `spec` again, then run the elevated script,
/// handing its progress lines to `on_line`.
pub(crate) fn create(
    state: &State,
    spec: DevDriveSpec,
    on_line: &mut dyn FnMut(&str),
) -> Result<DevDriveCreated, Fail> {
    let _ = state;
    #[cfg(windows)]
    {
        let _one = create::OneAtATime::take()?;
        let spec = normalized(&spec);
        let probe = windows::probe().map_err(|e| (ErrorCode::Io, e))?;
        let exists = |p: &str| Path::new(p).exists();
        let bad: Vec<String> = checks(&probe, &spec, &exists)
            .into_iter()
            .filter(|c| !c.ok)
            .map(|c| c.detail)
            .collect();
        if !bad.is_empty() {
            return Err((ErrorCode::InvalidRequest, bad.join(" ")));
        }
        let dir = tempfile::Builder::new()
            .prefix("vibe-devdrive-")
            .tempdir()
            .map_err(|e| (ErrorCode::Io, format!("could not make a temp folder: {e}")))?;
        let mut logged = |line: &str| {
            eprintln!("vibed: dev drive: {line}");
            on_line(line);
        };
        let made = create::run_script(&spec, dir.path(), &windows::elevated, &mut logged)?;
        // Remembered for the status check; the drive is made either way.
        if let Err(e) = known::remember(&state.config.state_dir, &made) {
            eprintln!("vibed: dev drive: could not remember {}: {e}", made.root);
        }
        Ok(made)
    }
    #[cfg(not(windows))]
    {
        let _ = (spec, on_line);
        Err((
            ErrorCode::InvalidRequest,
            "Dev Drives can only be made when Vibe's server runs on Windows 11.".into(),
        ))
    }
}

/// `DevDriveStatus`: the remembered drives and the tasks' ones, probed.
pub(crate) fn status(state: &State) -> Result<DevDriveReport, Fail> {
    status_in(&state.config.state_dir)
}

/// [`status`] for the drives remembered in `state_dir`.
pub(crate) fn status_in(state_dir: &Path) -> Result<DevDriveReport, Fail> {
    #[cfg(windows)]
    {
        let remembered = known::load(state_dir);
        let probe = windows::status_probe(&remembered).map_err(|e| (ErrorCode::Io, e))?;
        let dir = windows::task_log_dir();
        let log = |letter: char| {
            std::fs::read(dir.join(script::task_log_name(letter)))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        };
        Ok(status::report(remembered, &probe, &log))
    }
    #[cfg(not(windows))]
    {
        let _ = state_dir;
        Ok(status::not_windows())
    }
}

/// `DevDriveAction`: run `action` on the drive whose VHDX is `vhdx_path`
/// (elevated, one UAC prompt), handing its progress lines to `on_line`,
/// then check the drives again.
pub(crate) fn action(
    state: &State,
    vhdx_path: &str,
    action: vibe_proto::DevDriveAction,
    on_line: &mut dyn FnMut(&str),
) -> Result<vibe_proto::DevDriveActionDone, Fail> {
    #[cfg(windows)]
    {
        let state_dir = &state.config.state_dir;
        let _one = create::OneAtATime::take()?;
        let remembered = known::load(state_dir);
        let probe = windows::status_probe(&remembered).map_err(|e| (ErrorCode::Io, e))?;
        let drive = status::drives(remembered, &probe)
            .into_iter()
            .find(|d| d.same_vhdx(vhdx_path))
            .ok_or_else(|| {
                (
                    ErrorCode::NotFound,
                    format!("{vhdx_path} isn't a Dev Drive Vibe made."),
                )
            })?;
        let dir = tempfile::Builder::new()
            .prefix("vibe-devdrive-")
            .tempdir()
            .map_err(|e| (ErrorCode::Io, format!("could not make a temp folder: {e}")))?;
        let mut logged = |line: &str| {
            eprintln!("vibed: dev drive {}: {line}", drive.spec.letter);
            on_line(line);
        };
        let log = actions::run_action(&drive, action, dir.path(), &windows::elevated, &mut logged)?;
        if action == vibe_proto::DevDriveAction::UpdateTask && !drive.discovered {
            let task = format!("{}{}", script::TASK_FOLDER, actions::task_name(&drive));
            if let Err(e) = known::set_task(state_dir, vhdx_path, &task) {
                eprintln!("vibed: dev drive: could not remember its task: {e}");
            }
        }
        drop(_one);
        let report = status_in(state_dir)?;
        Ok(vibe_proto::DevDriveActionDone { log, report })
    }
    #[cfg(not(windows))]
    {
        let _ = (state, vhdx_path, action, on_line);
        Err((
            ErrorCode::InvalidRequest,
            "Dev Drives are only looked after when Vibe's server runs on Windows.".into(),
        ))
    }
}

/// Base64 (standard alphabet, padded).
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = match chunk.len() {
            3 => u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8 | u32::from(chunk[2]),
            2 => u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8,
            _ => u32::from(chunk[0]) << 16,
        };
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard padded base64 back to bytes; `None` when it isn't.
pub(crate) fn unbase64(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    }
    let s = s.trim().as_bytes();
    if s.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (i, chunk) in s.chunks(4).enumerate() {
        let last = i == s.len() / 4 - 1;
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = n << 6 | val(c)?;
        }
        n <<= 6 * pad as u32;
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    Some(out)
}

/// What `powershell ... -EncodedCommand <b64>` arguments run; `None`
/// when they have no (readable) encoded command.
pub(crate) fn decoded_command(args: &str) -> Option<String> {
    let b64 = args
        .split("-EncodedCommand")
        .nth(1)?
        .split_whitespace()
        .next()?;
    let bytes = unbase64(b64)?;
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

/// `script` for `powershell -EncodedCommand`: base64 of its UTF-16LE.
pub(crate) fn encoded_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

#[cfg(test)]
mod script_tests;
#[cfg(test)]
mod tests;
