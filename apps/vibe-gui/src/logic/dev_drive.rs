//! The Dev Drive wizard's state, free of gpui ([`crate::dev_drive_dialog`]):
//! the form read into a [`DevDriveSpec`], the last preflight, when Create
//! may go ahead, the creation's log, and the next steps once it is made.
//!
//! The wizard is only offered when the host is native Windows vibed
//! ([`host_is_windows`]).

use vibe_proto::{
    DEV_DRIVE_MAX_GB, DEV_DRIVE_MIN_GB, DevDriveCreated, DevDrivePreflight, DevDriveSpec,
};

/// Log lines kept while the drive is being made.
pub const MAX_LOG: usize = 400;

const GIB: u64 = 1 << 30;

/// The daemon runs natively on Windows: its projects folder is a drive
/// path (`C:\Users\me\vibed`). WSL and other hosts have `/...` roots.
pub fn host_is_windows(projects_root: &str) -> bool {
    drive_root(projects_root).is_some()
}

/// `X:\` of a Windows path, upper-cased.
pub fn drive_root(path: &str) -> Option<String> {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        .then(|| format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
}

/// The projects folder offered on a new drive: `X:\vibed`.
pub fn projects_folder(root: &str) -> String {
    format!("{}\\vibed", root.trim_end_matches(['\\', '/']))
}

/// The VHDX path offered for a drive picked in the location list.
pub fn vhdx_on(root: &str) -> String {
    format!("{}\\VibeDevDrive.vhdx", root.trim_end_matches(['\\', '/']))
}

/// Whole GB, for labels ("412 GB").
pub fn gb(bytes: u64) -> String {
    format!("{} GB", bytes / GIB)
}

/// The form's boxes as a spec, or what to fix. Only the shape is checked
/// here; the daemon's preflight checks the rest.
pub fn form_spec(
    path: &str,
    size: &str,
    letter: Option<char>,
    label: &str,
) -> Result<DevDriveSpec, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("Pick where the VHDX file goes.".into());
    }
    let size = size.trim().trim_end_matches(['G', 'g', 'B', 'b', ' ']);
    let size_gb: u64 = size
        .parse()
        .map_err(|_| "Size: enter a whole number of GB.".to_string())?;
    if size_gb < DEV_DRIVE_MIN_GB {
        return Err(format!(
            "A Dev Drive must be at least {DEV_DRIVE_MIN_GB} GB."
        ));
    }
    if size_gb > DEV_DRIVE_MAX_GB {
        return Err(format!("At most {DEV_DRIVE_MAX_GB} GB."));
    }
    let Some(letter) = letter else {
        return Err("Pick a drive letter.".into());
    };
    Ok(DevDriveSpec {
        vhdx_path: path.to_string(),
        size_gb,
        letter: letter.to_ascii_uppercase(),
        label: label.trim().to_string(),
    })
}

/// Where the wizard is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Stage {
    /// The form (a preflight may be running).
    #[default]
    Form,
    /// `CreateDevDrive` is running: the UAC prompt, then the script.
    Creating,
    /// Made.
    Done(Box<DevDriveCreated>),
}

/// What "Use X:\vibed for new projects" did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootChange {
    Sending,
    /// The new folder and the projects kept listed from the old one.
    Set {
        path: String,
        kept: usize,
    },
    Failed(String),
}

#[derive(Debug, Default)]
pub struct DevDriveWizard {
    pub stage: Stage,
    /// The last preflight's answer.
    pub preflight: Option<DevDrivePreflight>,
    /// A preflight is in flight.
    pub checking: bool,
    /// Create was pressed: create once the running preflight says ready.
    pub create_after_check: bool,
    /// The creation's log so far (and after a failure).
    pub log: Vec<String>,
    /// Why the last request failed (shown in red).
    pub error: Option<String>,
    pub root_change: Option<RootChange>,
}

impl DevDriveWizard {
    /// A fresh wizard: the first preflight (for a suggestion) is running.
    pub fn opening() -> Self {
        Self {
            checking: true,
            ..Self::default()
        }
    }

    /// The spec the last preflight checked.
    pub fn checked(&self) -> Option<&DevDriveSpec> {
        self.preflight.as_ref().and_then(|p| p.spec.as_ref())
    }

    /// Every check of the last preflight passed for exactly `form`.
    pub fn ready_for(&self, form: &DevDriveSpec) -> bool {
        self.preflight
            .as_ref()
            .is_some_and(|p| p.ready && p.spec.as_ref() == Some(form))
    }

    /// A preflight is starting (`create`: Create was pressed).
    pub fn start_check(&mut self, create: bool) {
        self.checking = true;
        self.create_after_check = create;
        self.error = None;
    }

    /// The preflight answered; true when the creation should start now.
    pub fn on_preflight(&mut self, result: Result<DevDrivePreflight, String>) -> bool {
        self.checking = false;
        let go = std::mem::take(&mut self.create_after_check);
        match result {
            Ok(p) => {
                let ready = p.ready;
                self.preflight = Some(p);
                go && ready
            }
            Err(e) => {
                self.error = Some(e);
                false
            }
        }
    }

    /// `CreateDevDrive` was sent.
    pub fn start_create(&mut self) {
        self.stage = Stage::Creating;
        self.log.clear();
        self.error = None;
    }

    /// A pushed `DevDriveProgress` line (kept only while creating).
    pub fn on_progress(&mut self, line: &str) -> bool {
        if self.stage != Stage::Creating {
            return false;
        }
        self.log.push(line.to_string());
        if self.log.len() > MAX_LOG {
            let extra = self.log.len() - MAX_LOG;
            self.log.drain(..extra);
        }
        true
    }

    /// `CreateDevDrive` answered. A failure goes back to the form, its
    /// log kept, with the reason.
    pub fn on_created(&mut self, result: Result<DevDriveCreated, String>) {
        match result {
            Ok(made) => {
                if self.log.is_empty() {
                    self.log = made.log.clone();
                }
                self.stage = Stage::Done(Box::new(made));
            }
            Err(e) => {
                self.stage = Stage::Form;
                self.error = Some(e);
            }
        }
    }

    /// The wizard can be closed (not while the script runs: it can't be
    /// stopped half way).
    pub fn closable(&self) -> bool {
        self.stage != Stage::Creating
    }

    /// The made drive's root (`X:\`).
    pub fn made_root(&self) -> Option<&str> {
        match &self.stage {
            Stage::Done(m) => Some(m.root.as_str()),
            _ => None,
        }
    }

    /// Where "Move a project here…" suggests moving into: `X:\vibed` once
    /// "Use X:\vibed for new projects" made it, else the drive's root
    /// (the move's folder browser starts there, so it must exist).
    pub fn move_target(&self) -> Option<String> {
        let root = self.made_root()?;
        Some(match &self.root_change {
            Some(RootChange::Set { path, .. }) => path.clone(),
            _ => root.to_string(),
        })
    }
}

/// Where the suggested size comes from, for the line under the size box.
pub fn size_hint(p: &DevDrivePreflight) -> String {
    let base = format!(
        "At least {DEV_DRIVE_MIN_GB} GB. The file starts small and grows as it fills, up to this size."
    );
    if p.largest_project_bytes == 0 {
        return base;
    }
    format!(
        "{base} Your largest project is {}.",
        gb(p.largest_project_bytes)
    )
}

#[cfg(test)]
mod tests {
    use vibe_proto::DevDriveCheck;

    use super::*;

    fn spec() -> DevDriveSpec {
        DevDriveSpec {
            vhdx_path: "E:\\Dev Drives\\Vibe.vhdx".into(),
            size_gb: 120,
            letter: 'X',
            label: "Vibe".into(),
        }
    }

    fn preflight(ready: bool, spec: Option<DevDriveSpec>) -> DevDrivePreflight {
        DevDrivePreflight {
            windows: true,
            ready,
            checks: vec![DevDriveCheck {
                id: "letter".into(),
                title: "Drive letter".into(),
                ok: ready,
                detail: String::new(),
            }],
            spec,
            ..Default::default()
        }
    }

    #[test]
    fn windows_hosts_have_drive_roots() {
        assert!(host_is_windows("C:\\Users\\bob\\vibed"));
        assert!(host_is_windows("e:/vibed"));
        assert!(!host_is_windows("/home/bob/vibed"));
        assert!(!host_is_windows("C:"));
        assert!(!host_is_windows(""));
        assert_eq!(drive_root("e:\\x").as_deref(), Some("E:\\"));
        assert_eq!(projects_folder("X:\\"), "X:\\vibed");
        assert_eq!(vhdx_on("E:\\"), "E:\\VibeDevDrive.vhdx");
        assert_eq!(gb(412 << 30), "412 GB");
    }

    #[test]
    fn the_form_reads_into_a_spec() {
        let s = form_spec(" E:\\Dev Drives\\Vibe.vhdx ", "120", Some('x'), " Vibe ").unwrap();
        assert_eq!(s, spec());
        assert_eq!(
            form_spec("E:\\a.vhdx", "64 GB", Some('Y'), "L")
                .unwrap()
                .size_gb,
            64
        );
        assert!(
            form_spec("", "120", Some('X'), "Vibe")
                .unwrap_err()
                .contains("VHDX")
        );
        assert!(
            form_spec("E:\\a.vhdx", "lots", Some('X'), "V")
                .unwrap_err()
                .contains("whole number")
        );
        assert!(
            form_spec("E:\\a.vhdx", "49", Some('X'), "V")
                .unwrap_err()
                .contains("at least 50")
        );
        assert!(form_spec("E:\\a.vhdx", "99999999", Some('X'), "V").is_err());
        assert!(
            form_spec("E:\\a.vhdx", "60", None, "V")
                .unwrap_err()
                .contains("letter")
        );
    }

    #[test]
    fn create_waits_for_a_ready_preflight_of_the_same_spec() {
        let mut w = DevDriveWizard::opening();
        assert!(w.checking);
        assert!(!w.on_preflight(Ok(preflight(true, Some(spec())))));
        assert!(w.ready_for(&spec()));
        let mut edited = spec();
        edited.size_gb = 200;
        assert!(!w.ready_for(&edited));

        // Create on an edited form: check first, then go if ready.
        w.start_check(true);
        assert!(w.on_preflight(Ok(preflight(true, Some(edited.clone())))));
        w.start_check(true);
        assert!(!w.on_preflight(Ok(preflight(false, Some(edited.clone())))));
        assert!(!w.ready_for(&edited));
        // A plain check never creates.
        w.start_check(false);
        assert!(!w.on_preflight(Ok(preflight(true, Some(edited)))));
        // A failed preflight says why.
        w.start_check(true);
        assert!(!w.on_preflight(Err("not connected".into())));
        assert_eq!(w.error.as_deref(), Some("not connected"));
        assert!(!w.checking);
    }

    #[test]
    fn creating_keeps_the_log_and_ends_done_or_back_on_the_form() {
        let mut w = DevDriveWizard::default();
        assert!(!w.on_progress("stray line before create"));
        w.start_create();
        assert!(!w.closable());
        assert!(w.on_progress("Creating..."));
        assert!(w.on_progress("Formatting..."));
        w.on_created(Err("Making the Dev Drive failed at \"Format\": boom".into()));
        assert_eq!(w.stage, Stage::Form);
        assert!(w.closable());
        assert_eq!(w.log, ["Creating...", "Formatting..."]);
        assert!(w.error.as_deref().unwrap().contains("boom"));

        w.start_create();
        assert!(w.log.is_empty() && w.error.is_none());
        for i in 0..(MAX_LOG + 5) {
            w.on_progress(&format!("line {i}"));
        }
        assert_eq!(w.log.len(), MAX_LOG);
        assert_eq!(w.log[0], "line 5");
        w.on_created(Ok(DevDriveCreated {
            spec: spec(),
            root: "X:\\".into(),
            reattach_task: "\\Vibe\\Attach Dev Drive X".into(),
            log: vec![],
        }));
        assert_eq!(w.made_root(), Some("X:\\"));
        assert!(!w.on_progress("late"));
        // Moving in: the root until X:\vibed is made, then X:\vibed.
        assert_eq!(w.move_target().as_deref(), Some("X:\\"));
        w.root_change = Some(RootChange::Failed("no".into()));
        assert_eq!(w.move_target().as_deref(), Some("X:\\"));
        w.root_change = Some(RootChange::Set {
            path: "X:\\vibed".into(),
            kept: 2,
        });
        assert_eq!(w.move_target().as_deref(), Some("X:\\vibed"));
        assert_eq!(DevDriveWizard::default().move_target(), None);
    }

    #[test]
    fn a_done_without_progress_shows_the_reply_log() {
        let mut w = DevDriveWizard::default();
        w.start_create();
        w.on_created(Ok(DevDriveCreated {
            root: "X:\\".into(),
            log: vec!["Done".into()],
            ..Default::default()
        }));
        assert_eq!(w.log, ["Done"]);
    }

    #[test]
    fn size_hint_names_the_largest_project() {
        let mut p = preflight(true, None);
        assert!(!size_hint(&p).contains("largest"));
        p.largest_project_bytes = 30 << 30;
        assert!(size_hint(&p).ends_with("Your largest project is 30 GB."));
    }
}
