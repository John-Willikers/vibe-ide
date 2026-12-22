//! `plugins/unity/scripts/unity.sh`, the Unity plugin's helper on Linux and
//! macOS, against a fake `unity` CLI that logs its arguments. (The Windows
//! twin, `unity.ps1`, is checked by hand: see docs/plugins.md.)
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Answers `editors path 6000.3.7f1` (installed) and nothing else; logs
/// every call to `$UNITY_LOG`.
const FAKE_UNITY: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$UNITY_LOG"
if [ "$1 $2" = "editors path" ]; then
  [ "$3" = "6000.3.7f1" ] && { echo "/opt/unity/6000.3.7f1"; exit 0; }
  echo "EDITOR_NOT_INSTALLED" >&2
  exit 11
fi
exit 0
"#;

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let unity = bin.join("unity");
        fs::write(&unity, FAKE_UNITY).unwrap();
        fs::set_permissions(&unity, fs::Permissions::from_mode(0o755)).unwrap();
        let log = root.join("unity.log");
        Fixture {
            _tmp: tmp,
            root,
            bin,
            log,
        }
    }

    /// A Unity project `name` on Editor `version` (changeset `rev`).
    fn project(&self, name: &str, version: &str, rev: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::create_dir_all(p.join("ProjectSettings")).unwrap();
        fs::write(
            p.join("ProjectSettings/ProjectVersion.txt"),
            format!(
                "m_EditorVersion: {version}\r\nm_EditorVersionWithRevision: {version} ({rev})\r\n"
            ),
        )
        .unwrap();
        fs::write(
            p.join("ProjectSettings/ProjectSettings.asset"),
            "PlayerSettings:\n  companyName: Me\n  productName: My Game\n",
        )
        .unwrap();
        p
    }

    fn run(&self, args: &[&str], projects: &[&Path]) -> Output {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/unity/scripts/unity.sh");
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let joined = std::env::join_paths(projects).unwrap();
        Command::new("sh")
            .arg(script)
            .args(args)
            .env("PATH", path)
            .env("UNITY_LOG", &self.log)
            .env("VIBE_PROJECTS", joined)
            .env_remove("OS")
            .current_dir(&self.root)
            .output()
            .unwrap()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn check_passes_when_every_project_editor_is_installed() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    let b = f.project("b", "6000.3.7f1", "9b001d489a54");
    let not_unity = f.root.join("web");
    fs::create_dir_all(&not_unity).unwrap();
    let o = f.run(&["check"], &[&a, &b, &not_unity]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "Unity Editor 6000.3.7f1 installed");
    // One version, asked once.
    assert_eq!(f.calls(), ["editors path 6000.3.7f1"]);

    let o = f.run(&["check"], &[]);
    assert!(o.status.success(), "{o:?}");
    assert!(stdout(&o).contains("No Unity project"), "{o:?}");
}

#[test]
fn check_fails_and_install_installs_the_missing_editor() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    let old = f.project("old", "2022.3.40f1", "cbdda657d2f0");
    let o = f.run(&["check"], &[&a, &old]);
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "Missing Unity Editor: 2022.3.40f1");

    let o = f.run(&["install"], &[&a, &old]);
    assert!(o.status.success(), "{o:?}");
    let calls = f.calls();
    assert!(
        calls.contains(&"install 2022.3.40f1 -c cbdda657d2f0".to_string()),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("install 6000")),
        "{calls:?}"
    );
}

/// ProjectVersion.txt comes from the repository (maybe an untrusted clone),
/// and Setup checks it unasked: anything but a well-formed version and
/// changeset is reported and never reaches `unity`.
#[test]
fn unrecognised_versions_never_reach_the_cli() {
    let f = Fixture::new();
    let bad_rev = f.project("bad-rev", "6000.3.7f1", "--evil");
    let wild_rev = f.project("wild-rev", "6000.3.7f1", "*");
    for (name, version) in [
        ("flag", "--evil"),
        ("glob", "*"),
        ("words", "6000.3.7f1 --project-path /etc"),
        ("upper", "6000.3.7F1"),
        ("subst", "$(touch pwned)"),
    ] {
        let p = f.project(name, version, "9b001d489a54");
        let o = f.run(&["check"], &[&p]);
        assert!(!o.status.success(), "{version}: {o:?}");
        assert_eq!(
            stdout(&o).trim(),
            format!("Unrecognised Editor version in {}", p.display()),
            "{version}"
        );
        let o = f.run(&["install"], &[&p]);
        assert!(stdout(&o).contains("Unrecognised Editor version"), "{o:?}");
        let o = f.run(&["open", p.to_str().unwrap()], &[]);
        assert!(!o.status.success(), "{version}: {o:?}");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("Unrecognised Editor version"),
            "{o:?}"
        );
    }
    for p in [&bad_rev, &wild_rev] {
        let o = f.run(&["check"], &[p]);
        assert!(!o.status.success(), "{o:?}");
        f.run(&["install"], &[p]);
    }
    assert_eq!(f.calls(), Vec::<String>::new(), "unity was run");
    assert!(!f.root.join("pwned").exists());

    // Next to a good project: the good one is still checked, the bad one
    // still reported.
    let good = f.project("good", "6000.3.7f1", "9b001d489a54");
    let o = f.run(&["check"], &[&good, &bad_rev]);
    assert!(!o.status.success(), "{o:?}");
    assert!(
        stdout(&o).contains("Unrecognised Editor version in"),
        "{o:?}"
    );
    assert_eq!(f.calls(), ["editors path 6000.3.7f1"]);
}

#[test]
fn open_refuses_an_editor_that_isnt_installed() {
    let f = Fixture::new();
    let old = f.project("old", "2022.3.40f1", "cbdda657d2f0");
    let o = f.run(&["open", old.to_str().unwrap()], &[]);
    assert!(!o.status.success(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("Unity 2022.3.40f1 isn't installed"), "{err}");
    let o = f.run(&["open", f.root.to_str().unwrap()], &[]);
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("not a Unity project"),
        "{o:?}"
    );
}

#[test]
fn build_defaults_to_this_os_player_under_builds() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    let o = f.run(&["build", a.to_str().unwrap(), "auto", "auto"], &[]);
    assert!(o.status.success(), "{o:?}");
    let (target, out) = if cfg!(target_os = "macos") {
        ("StandaloneOSX", "Builds/StandaloneOSX/My Game.app")
    } else {
        ("StandaloneLinux64", "Builds/StandaloneLinux64/My Game")
    };
    assert_eq!(
        f.calls(),
        [format!(
            "build {} --target {target} --output {out}",
            a.display()
        )]
    );
    // Given ones pass through.
    let o = f.run(
        &[
            "build",
            a.to_str().unwrap(),
            "StandaloneWindows64",
            "out/x.exe",
        ],
        &[],
    );
    assert!(o.status.success(), "{o:?}");
    assert!(
        f.calls()[1].ends_with("--target StandaloneWindows64 --output out/x.exe"),
        "{:?}",
        f.calls()
    );
}

#[test]
fn git_setup_adds_what_is_missing_once() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    fs::write(a.join(".gitignore"), "/[Ll]ibrary/\nmy-notes.txt").unwrap();
    let o = f.run(&["git-setup", a.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{o:?}");
    let gi = fs::read_to_string(a.join(".gitignore")).unwrap();
    assert!(gi.starts_with("/[Ll]ibrary/\nmy-notes.txt\n"), "{gi}");
    assert_eq!(gi.matches("/[Ll]ibrary/").count(), 1, "{gi}");
    assert!(
        gi.contains("# Added by the Vibe IDE Unity plugin\n/[Tt]emp/\n"),
        "{gi}"
    );
    let ga = fs::read_to_string(a.join(".gitattributes")).unwrap();
    assert!(
        ga.contains("*.png filter=lfs diff=lfs merge=lfs -text"),
        "{ga}"
    );
    assert!(stdout(&o).contains("Created .gitattributes"), "{o:?}");

    // Again: nothing more to add.
    let o = f.run(&["git-setup", a.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(fs::read_to_string(a.join(".gitignore")).unwrap(), gi);
    assert!(stdout(&o).contains(".gitignore: 0 line(s) added"), "{o:?}");
    assert!(
        stdout(&o).contains(".gitattributes: 0 line(s) added"),
        "{o:?}"
    );
}
