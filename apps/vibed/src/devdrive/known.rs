//! The Dev Drives vibed knows of: the ones it made (remembered in
//! `<state>/devdrives.json` when `CreateDevDrive` succeeds) and, for
//! drives made before it remembered them, the ones its re-attach tasks
//! in `\Vibe\` attach (read back from the tasks' encoded scripts).

use std::path::Path;

use serde::{Deserialize, Serialize};
use vibe_proto::{DevDriveCreated, DevDriveSpec};

use super::script::{TASK_FOLDER, ps_var};
use super::{decoded_command, validate_letter};

/// The file in the state dir.
pub(crate) const FILE: &str = "devdrives.json";

/// One Dev Drive vibed made (or found a task of).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct KnownDrive {
    /// What it was made with. A drive found from its task has only the
    /// VHDX path and the letter (size 0, no label).
    pub spec: DevDriveSpec,
    /// Its re-attach task, `\Vibe\Attach Dev Drive X`; empty when none.
    pub task: String,
    /// Read back from a task, not remembered when made.
    #[serde(skip)]
    pub discovered: bool,
}

impl KnownDrive {
    pub fn same_vhdx(&self, path: &str) -> bool {
        self.spec.vhdx_path.eq_ignore_ascii_case(path.trim())
    }
}

/// The remembered drives; none when the file is missing or unreadable.
pub(crate) fn load(state_dir: &Path) -> Vec<KnownDrive> {
    std::fs::read_to_string(state_dir.join(FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Remember a drive `CreateDevDrive` made, replacing one with the same
/// VHDX or letter (a drive made again).
pub(crate) fn remember(state_dir: &Path, made: &DevDriveCreated) -> std::io::Result<()> {
    let mut all = load(state_dir);
    all.retain(|d| {
        !d.same_vhdx(&made.spec.vhdx_path) && !d.spec.letter.eq_ignore_ascii_case(&made.spec.letter)
    });
    all.push(KnownDrive {
        spec: made.spec.clone(),
        task: made.reattach_task.clone(),
        discovered: false,
    });
    let json = serde_json::to_vec_pretty(&all).map_err(std::io::Error::other)?;
    vibe_core::fsutil::write_atomic(&state_dir.join(FILE), &json)
}

/// Note that the remembered drive with VHDX `vhdx_path` now has `task`
/// (made again by Update startup task); nothing when it isn't
/// remembered.
pub(crate) fn set_task(state_dir: &Path, vhdx_path: &str, task: &str) -> std::io::Result<()> {
    let mut all = load(state_dir);
    let Some(d) = all.iter_mut().find(|d| d.same_vhdx(vhdx_path)) else {
        return Ok(());
    };
    if d.task == task {
        return Ok(());
    }
    d.task = task.to_string();
    let json = serde_json::to_vec_pretty(&all).map_err(std::io::Error::other)?;
    vibe_core::fsutil::write_atomic(&state_dir.join(FILE), &json)
}

/// The drive a re-attach task at `task_path` + `name` attaches, read from
/// its `powershell.exe` `arguments` ([`super::script::reattach_arguments`]):
/// `None` for a task that isn't one (another folder, other arguments).
pub(crate) fn from_task(task_path: &str, name: &str, arguments: &str) -> Option<KnownDrive> {
    if !task_path.eq_ignore_ascii_case(TASK_FOLDER) {
        return None;
    }
    let script = decoded_command(arguments)?;
    let vhdx_path = ps_var(&script, "p")?;
    let letter = validate_letter(ps_var(&script, "l")?.chars().next()?).ok()?;
    Some(KnownDrive {
        spec: DevDriveSpec {
            vhdx_path,
            size_gb: 0,
            letter,
            label: String::new(),
        },
        task: format!("{task_path}{name}"),
        discovered: true,
    })
}

/// The remembered drives, then the ones only a task knows of. A task
/// attaching a remembered VHDX fills in that drive's task when it had
/// none (or names it differently: the task is what's there now).
pub(crate) fn merge(mut remembered: Vec<KnownDrive>, found: Vec<KnownDrive>) -> Vec<KnownDrive> {
    for f in found {
        match remembered
            .iter_mut()
            .find(|d| d.same_vhdx(&f.spec.vhdx_path))
        {
            Some(d) => {
                if d.task.is_empty() || !d.task.eq_ignore_ascii_case(&f.task) {
                    d.task = f.task;
                }
            }
            None => remembered.push(f),
        }
    }
    remembered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devdrive::script::reattach_arguments;

    fn spec(path: &str, letter: char) -> DevDriveSpec {
        DevDriveSpec {
            vhdx_path: path.into(),
            size_gb: 80,
            letter,
            label: "Vibe".into(),
        }
    }

    fn made(path: &str, letter: char) -> DevDriveCreated {
        DevDriveCreated {
            spec: spec(path, letter),
            root: format!("{letter}:\\"),
            reattach_task: format!("\\Vibe\\Attach Dev Drive {letter}"),
            log: vec![],
        }
    }

    #[test]
    fn remembers_made_drives_and_replaces_a_remade_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
        remember(dir.path(), &made("E:\\a.vhdx", 'F')).unwrap();
        remember(dir.path(), &made("E:\\b.vhdx", 'G')).unwrap();
        // Same letter again: the old entry goes.
        remember(dir.path(), &made("D:\\c.vhdx", 'F')).unwrap();
        // The same letter in the other case is the same drive too.
        let mut lower = made("D:\\d.vhdx", 'g');
        lower.spec.letter = 'g';
        remember(dir.path(), &lower).unwrap();
        remember(dir.path(), &made("E:\\b.vhdx", 'G')).unwrap();
        let all = load(dir.path());
        let paths: Vec<&str> = all.iter().map(|d| d.spec.vhdx_path.as_str()).collect();
        // The lower-case g: replaced b, then b (G:) replaced it again.
        assert_eq!(paths, ["D:\\c.vhdx", "E:\\b.vhdx"]);
        assert_eq!(all[0].task, "\\Vibe\\Attach Dev Drive F");
        assert!(!all[0].discovered);
        // A garbled file reads as none rather than failing.
        std::fs::write(dir.path().join(FILE), "{nope").unwrap();
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn reads_the_drive_back_from_an_old_or_new_task() {
        let s = spec("E:\\Bob's Drives\\x.vhdx", 'F');
        let d = from_task("\\Vibe\\", "Attach Dev Drive F", &reattach_arguments(&s)).unwrap();
        assert_eq!(d.spec.vhdx_path, s.vhdx_path);
        assert_eq!(d.spec.letter, 'F');
        assert_eq!(d.task, "\\Vibe\\Attach Dev Drive F");
        assert!(d.discovered);
        // The first tasks' script (before retries) reads the same way.
        let old = "$ErrorActionPreference = 'Stop'\n$p = 'E:\\old.vhdx'\n$l = 'G'\n\
                   $i = Get-DiskImage -ImagePath $p\n";
        let args = format!(
            "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden \
             -EncodedCommand {}",
            crate::devdrive::encoded_command(old)
        );
        let d = from_task("\\Vibe\\", "Attach Dev Drive G", &args).unwrap();
        assert_eq!(
            (d.spec.vhdx_path.as_str(), d.spec.letter),
            ("E:\\old.vhdx", 'G')
        );
        // Not ours, or not readable.
        assert!(from_task("\\Other\\", "x", &args).is_none());
        assert!(from_task("\\Vibe\\", "x", "-File C:\\x.ps1").is_none());
        assert!(from_task("\\Vibe\\", "x", "-EncodedCommand !!!!").is_none());
        let no_vars = format!(
            "-EncodedCommand {}",
            crate::devdrive::encoded_command("Write-Host hi")
        );
        assert!(from_task("\\Vibe\\", "x", &no_vars).is_none());
    }

    #[test]
    fn merge_adds_task_only_drives_and_fills_in_tasks() {
        let remembered = vec![
            KnownDrive {
                spec: spec("E:\\a.vhdx", 'F'),
                task: String::new(),
                discovered: false,
            },
            KnownDrive {
                spec: spec("E:\\b.vhdx", 'G'),
                task: "\\Vibe\\Attach Dev Drive G".into(),
                discovered: false,
            },
        ];
        let found = |p: &str, l: char, task: &str| KnownDrive {
            spec: DevDriveSpec {
                vhdx_path: p.into(),
                letter: l,
                ..Default::default()
            },
            task: task.into(),
            discovered: true,
        };
        let all = merge(
            remembered,
            vec![
                found("e:\\A.VHDX", 'F', "\\Vibe\\Attach Dev Drive F"),
                found("E:\\b.vhdx", 'G', "\\Vibe\\Attach Dev Drive G"),
                found("D:\\old.vhdx", 'H', "\\Vibe\\Attach Dev Drive H"),
            ],
        );
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].task, "\\Vibe\\Attach Dev Drive F");
        assert_eq!(all[0].spec.size_gb, 80, "the remembered spec stays");
        assert!(!all[1].discovered);
        assert!(all[2].discovered);
        assert_eq!(all[2].spec.letter, 'H');
    }
}
