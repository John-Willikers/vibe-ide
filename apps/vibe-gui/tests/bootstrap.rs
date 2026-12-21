//! The remote bootstrap flow against a fake server: [`LocalShell`] runs the
//! scripts with `sh` and `HOME` pointed at a temp dir, and the "bundled
//! vibed" is a shell script that answers `--version` and logs `stop`.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use vibe_gui::bootstrap::{self, LocalShell, Outcome, RemoteShell, Step, VibedVersion};

/// A fake `vibed` printing `version_line` for `--version`; `stop` appends
/// `stop by <tag>` to `$HOME/stops.log` (and fails if `$HOME/stop-fails`
/// exists).
fn fake_vibed(path: &Path, version_line: &str, tag: &str) {
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo '{version_line}' ;;\n  \
             stop) echo 'stop by {tag}' >> \"$HOME/stops.log\"\n    \
             if [ -e \"$HOME/stop-fails\" ]; then echo 'vibed: did not shut down' >&2; exit 1; fi ;;\n  \
             *) exit 2 ;;\nesac\n# padding: aaaaaaaa\n"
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
    /// Leftover `vibed.new.*` upload temp files.
    fn temp_files(&self) -> Vec<String> {
        std::fs::read_dir(self.installed().parent().unwrap())
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("vibed.new"))
                    .collect()
            })
            .unwrap_or_default()
    }
    fn stops(&self) -> String {
        std::fs::read_to_string(self.home().join("stops.log")).unwrap_or_default()
    }
    fn run(&self, restart_if_current: bool) -> (anyhow::Result<Outcome>, Vec<Step>) {
        self.run_with(&self.shell(), restart_if_current)
    }
    fn run_with(
        &self,
        shell: &dyn RemoteShell,
        restart_if_current: bool,
    ) -> (anyhow::Result<Outcome>, Vec<Step>) {
        let mut steps = Vec::new();
        let r = bootstrap::ensure_vibed(
            shell,
            &VibedVersion::ours(),
            &[self.bundle_dir()],
            restart_if_current,
            &AtomicBool::new(false),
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
    assert_eq!(
        r.unwrap(),
        Outcome::Installed {
            previous: None,
            restart_failed: None
        }
    );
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
    assert_eq!(s.temp_files(), Vec::<String>::new());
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
            restart_failed: None,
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
    assert!(err.contains("reports vibed 9.9.9 (protocol 99)"), "{err}");
    assert_eq!(s.temp_files(), Vec::<String>::new());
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

/// [`LocalShell`], but stdin goes through `filter` (a shell pipeline stage)
/// first: a lossy or corrupting connection.
struct FilteredShell {
    home: PathBuf,
    filter: &'static str,
}

impl RemoteShell for FilteredShell {
    fn command(&self, script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("{} | sh -c \"$1\"", self.filter))
            .arg("sh")
            .arg(script)
            .env("HOME", &self.home);
        cmd
    }
    fn describe(&self) -> String {
        "filtered sh".into()
    }
}

#[test]
fn truncated_or_corrupted_uploads_are_not_installed() {
    for (filter, want) in [
        ("head -c 40", "upload incomplete"),
        ("tr a b", "sha256 mismatch"),
    ] {
        let s = Server::new();
        s.bundle_ours();
        s.install_old("vibed 0.0.1 (protocol 1)");
        let shell = FilteredShell {
            home: s.home(),
            filter,
        };
        let (r, _) = s.run_with(&shell, false);
        let err = format!("{:#}", r.unwrap_err());
        assert!(err.contains(want), "{filter}: {err}");
        assert!(err.contains("exit status 4"), "{err}");
        // The old binary is untouched and no temp file is left.
        let out = Command::new(s.installed())
            .arg("--version")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "vibed 0.0.1 (protocol 1)"
        );
        assert_eq!(s.temp_files(), Vec::<String>::new());
        assert_eq!(s.stops(), "");
    }
}

#[test]
fn a_failed_stop_is_a_warning_not_an_error() {
    let s = Server::new();
    s.bundle_ours();
    std::fs::write(s.home().join("stop-fails"), "").unwrap();
    let (r, steps) = s.run(false);
    let outcome = r.unwrap();
    let Outcome::Installed {
        restart_failed: Some(why),
        ..
    } = &outcome
    else {
        panic!("{outcome:?}")
    };
    assert!(why.contains("did not shut down"), "{why}");
    let warning = outcome.warning().unwrap();
    assert!(
        warning.contains("couldn't restart the server daemon; it's still running the old version"),
        "{warning}"
    );
    assert_eq!(steps.last(), Some(&Step::Restarting));
    // The new binary is in place anyway.
    let out = Command::new(s.installed())
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("vibed {}", VibedVersion::ours())
    );
}

#[test]
fn a_newer_server_vibed_is_never_downgraded() {
    let ours = VibedVersion::ours();
    let proto = ours.protocol.unwrap();
    // Same protocol, newer version: connect anyway, with a warning.
    let s = Server::new();
    s.bundle_ours();
    s.install_old(&format!("vibed 999.0.0 (protocol {proto})"));
    let (r, steps) = s.run(false);
    let outcome = r.unwrap();
    assert!(matches!(outcome, Outcome::ServerNewer(_)), "{outcome:?}");
    assert!(
        outcome
            .warning()
            .unwrap()
            .contains("Server has a newer vibed (999.0.0, protocol")
    );
    assert_eq!(steps, [Step::Checking]);
    // Newer protocol: can't talk to it, but still no downgrade.
    let s = Server::new();
    s.bundle_ours();
    s.install_old(&format!("vibed 0.0.1 (protocol {})", proto + 1));
    let (r, _) = s.run(false);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("update this app"), "{err}");
    let out = Command::new(s.installed())
        .arg("--version")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("0.0.1"));
}

#[test]
fn concurrent_installs_do_not_clobber_each_other() {
    let s = Server::new();
    s.bundle_ours();
    let results: Vec<_> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..3).map(|_| sc.spawn(|| s.run(false).0)).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for r in results {
        r.unwrap();
    }
    let out = Command::new(s.installed())
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("vibed {}", VibedVersion::ours())
    );
    assert_eq!(s.temp_files(), Vec::<String>::new());
}

#[test]
fn cancel_kills_the_running_script() {
    let tmp = tempfile::tempdir().unwrap();
    let shell = LocalShell {
        home: tmp.path().to_path_buf(),
    };
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::SeqCst);
        });
        bootstrap::run_script(&shell, "exec sleep 30", None, &cancel)
    });
    let err = r.unwrap_err();
    assert!(
        err.downcast_ref::<bootstrap::Cancelled>().is_some(),
        "{err:#}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn stale_upload_temp_files_are_cleaned_up() {
    let s = Server::new();
    s.bundle_ours();
    let dir = s.installed().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("vibed.new.111");
    let fresh = dir.join("vibed.new.222");
    std::fs::write(&old, "x").unwrap();
    std::fs::write(&fresh, "x").unwrap();
    let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();
    s.run(false).0.unwrap();
    assert!(!old.exists(), "stale temp file removed");
    assert!(fresh.exists(), "a recent one may be another GUI's upload");
}

/// GUIs of CI builds 57 and 58 sharing one server: 58 upgrades the
/// server, and 57 then leaves it alone (no up/down flapping).
#[test]
fn ci_builds_upgrade_older_builds_and_never_downgrade() {
    let ours = VibedVersion::ours();
    let build = |n: u64| VibedVersion {
        build: Some(n),
        commit: Some(format!("abc{n:04}")),
        ..ours.clone()
    };
    let run = |s: &Server, want: &VibedVersion| {
        let arch = bootstrap::normalize_arch(std::env::consts::ARCH).unwrap();
        fake_vibed(
            &s.bundle_dir().join(format!("vibed-linux-{arch}")),
            &format!("vibed {want}"),
            "new",
        );
        bootstrap::ensure_vibed(
            &s.shell(),
            want,
            &[s.bundle_dir()],
            false,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    };
    let installed = |s: &Server| {
        let out = Command::new(s.installed())
            .arg("--version")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let s = Server::new();
    s.install_old(&format!("vibed {}", build(56)));
    let r = run(&s, &build(58)).unwrap();
    assert!(matches!(r, Outcome::Installed { .. }), "{r:?}");
    assert_eq!(installed(&s), format!("vibed {}", build(58)));
    assert!(installed(&s).contains("+build.58."), "{}", installed(&s));

    // The older GUI connects: the server keeps build 58.
    let r = run(&s, &build(57)).unwrap();
    assert!(matches!(r, Outcome::ServerNewer(_)), "{r:?}");
    assert_eq!(installed(&s), format!("vibed {}", build(58)));
    // And the newer one again: nothing to do.
    assert_eq!(run(&s, &build(58)).unwrap(), Outcome::UpToDate);

    // A daemon from before build numbers is replaced by a CI build.
    let s = Server::new();
    s.install_old(&format!(
        "vibed {} (protocol {})",
        ours.version,
        ours.protocol.unwrap()
    ));
    let r = run(&s, &build(57)).unwrap();
    assert!(matches!(r, Outcome::Installed { .. }), "{r:?}");
}
