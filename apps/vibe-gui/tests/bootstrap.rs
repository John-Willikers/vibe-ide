//! The remote bootstrap flow against a fake server: [`LocalShell`] runs the
//! scripts with `sh` and `HOME` pointed at a temp dir, and the "bundled
//! vibed" is a shell script that answers `--version` and logs `stop`.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use vibe_gui::bootstrap::{self, LocalShell, Outcome, Step, VibedVersion};

/// A fake `vibed` printing `version_line` for `--version`; `stop` appends
/// `stop by <tag>` to `$HOME/stops.log`.
fn fake_vibed(path: &Path, version_line: &str, tag: &str) {
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo '{version_line}' ;;\n  \
             stop) echo 'stop by {tag}' >> \"$HOME/stops.log\" ;;\n  *) exit 2 ;;\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Server {
    tmp: tempfile::TempDir,
}

impl Server {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("home")).unwrap();
        std::fs::create_dir_all(tmp.path().join("bundle")).unwrap();
        Self { tmp }
    }
    fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }
    fn bundle_dir(&self) -> PathBuf {
        self.tmp.path().join("bundle")
    }
    fn installed(&self) -> PathBuf {
        self.home().join(".vibe/bin/vibed")
    }
    fn shell(&self) -> LocalShell {
        LocalShell { home: self.home() }
    }
    /// Our build, bundled as `vibed-linux-<arch of this machine>`.
    fn bundle_ours(&self) -> PathBuf {
        let arch = bootstrap::normalize_arch(std::env::consts::ARCH).unwrap();
        let p = self.bundle_dir().join(format!("vibed-linux-{arch}"));
        fake_vibed(&p, &format!("vibed {}", VibedVersion::ours()), "new");
        p
    }
    fn install_old(&self, version_line: &str) {
        std::fs::create_dir_all(self.installed().parent().unwrap()).unwrap();
        fake_vibed(&self.installed(), version_line, "old");
    }
    fn stops(&self) -> String {
        std::fs::read_to_string(self.home().join("stops.log")).unwrap_or_default()
    }
    fn run(&self, restart_if_current: bool) -> (anyhow::Result<Outcome>, Vec<Step>) {
        let mut steps = Vec::new();
        let r = bootstrap::ensure_vibed(
            &self.shell(),
            &VibedVersion::ours(),
            &[self.bundle_dir()],
            restart_if_current,
            &mut |s| steps.push(s),
        );
        (r, steps)
    }
}

fn uploading(steps: &[Step]) -> bool {
    steps.iter().any(|s| matches!(s, Step::Uploading { .. }))
}

#[test]
fn missing_vibed_is_uploaded_and_verified() {
    let s = Server::new();
    let bundled = s.bundle_ours();
    let (r, steps) = s.run(false);
    assert_eq!(r.unwrap(), Outcome::Installed { previous: None });
    assert_eq!(steps.first(), Some(&Step::Checking));
    assert!(uploading(&steps), "{steps:?}");
    assert_eq!(steps.last(), Some(&Step::Restarting));
    assert_eq!(
        std::fs::read(s.installed()).unwrap(),
        std::fs::read(&bundled).unwrap()
    );
    let mode = std::fs::metadata(s.installed())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert!(!s.installed().with_file_name("vibed.new").exists());
    // `stop` ran with the new binary (a no-op when nothing runs).
    assert_eq!(s.stops(), "stop by new\n");
    // Now current: a second run changes nothing.
    let (r, steps) = s.run(false);
    assert_eq!(r.unwrap(), Outcome::UpToDate);
    assert_eq!(steps, [Step::Checking]);
}

#[test]
fn mismatched_vibed_is_replaced_and_the_daemon_stopped() {
    for old in [
        "vibed 0.0.1 (protocol 1)".to_string(),
        // Before `--version` reported the protocol.
        format!("vibed {}", env!("CARGO_PKG_VERSION")),
    ] {
        let s = Server::new();
        s.bundle_ours();
        s.install_old(&old);
        let (r, steps) = s.run(false);
        let Outcome::Installed {
            previous: Some(prev),
        } = r.unwrap()
        else {
            panic!("expected an install over {old}")
        };
        assert_eq!(
            format!("vibed {}", prev.version),
            old.split(" (").next().unwrap()
        );
        assert!(uploading(&steps));
        assert_eq!(
            s.stops(),
            "stop by new\n",
            "the new binary stops the old daemon"
        );
        let out = std::process::Command::new(s.installed())
            .arg("--version")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("vibed {}", VibedVersion::ours())
        );
    }
}

#[test]
fn current_vibed_is_left_alone_unless_a_restart_is_asked() {
    let s = Server::new();
    s.bundle_ours();
    s.install_old(&format!("vibed {}", VibedVersion::ours()));
    let before = std::fs::read(s.installed()).unwrap();
    let (r, steps) = s.run(false);
    assert_eq!(r.unwrap(), Outcome::UpToDate);
    assert_eq!(steps, [Step::Checking]);
    assert_eq!(s.stops(), "");

    let (r, steps) = s.run(true);
    assert_eq!(r.unwrap(), Outcome::Restarted);
    assert_eq!(steps, [Step::Checking, Step::Restarting]);
    assert_eq!(s.stops(), "stop by old\n");
    assert_eq!(std::fs::read(s.installed()).unwrap(), before);
}

#[test]
fn no_bundled_binary_explains_the_manual_install() {
    let s = Server::new();
    let (r, steps) = s.run(false);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("was not found next to vibe-gui"), "{err}");
    assert!(err.contains("~/.vibe/bin/vibed"), "{err}");
    assert_eq!(steps, [Step::Checking]);
    assert!(!s.installed().exists());
}

#[test]
fn a_bundled_binary_with_the_wrong_version_is_not_installed() {
    let s = Server::new();
    let p = s.bundle_ours();
    fake_vibed(&p, "vibed 9.9.9 (protocol 99)", "wrong");
    let (r, _) = s.run(false);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("reports 9.9.9 (protocol 99)"), "{err}");
    assert!(!s.installed().exists(), "nothing swapped in");
}

#[test]
fn failing_scripts_quote_stderr() {
    let s = Server::new();
    s.bundle_ours();
    // ~/.vibe is a file: mkdir -p fails.
    std::fs::write(s.home().join(".vibe"), "").unwrap();
    let (r, _) = s.run(false);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("uploading vibed failed"), "{err}");
    assert!(err.contains("exit status"), "{err}");
    assert!(err.to_lowercase().contains("mkdir"), "{err}");
}
