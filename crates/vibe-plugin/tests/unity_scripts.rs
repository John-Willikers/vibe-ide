//! `plugins/unity/scripts/unity.sh`, the Unity plugin's helper on Linux and
//! macOS, against a fake `unity` CLI that logs its arguments. (The Windows
//! twin, `unity.ps1`, is checked by hand: see docs/plugins.md.)
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Answers `editors path 6000.3.7f1` (installed) and nothing else; logs
/// every call to `$UNITY_LOG`, and `$UNITY_NON_INTERACTIVE` with the
/// subcommand to `$UNITY_LOG.env`. With `$UNITY_NO_EDITOR` set, `unity
/// command` fails as when no Editor has the project open.
///
/// `auth status` and `license` answer like Unity CLI 1.4 (the Spike
/// findings of #106): `$UNITY_AUTH=in` is signed in, else signed out (exit
/// 3); `$UNITY_LICENSE` is `active`, `none` (an empty list) or `noclient`
/// (exit 6: the licensing client can't run).
const FAKE_UNITY: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$UNITY_LOG"
printf '%s %s\n' "${UNITY_NON_INTERACTIVE:-unset}" "$1" >> "$UNITY_LOG.env"
if [ "$1 $2" = "editors path" ]; then
  [ "$3" = "6000.3.7f1" ] && { echo "/opt/unity/6000.3.7f1"; exit 0; }
  echo "EDITOR_NOT_INSTALLED" >&2
  exit 11
fi
if [ "$1 $2" = "auth status" ]; then
  if [ "${UNITY_AUTH:-}" = in ]; then
    echo '{"data":{"loggedIn":true,"account":{"email":"me@example.com"}},"errors":[]}'
    exit 0
  fi
  echo '{"data":{"loggedIn":false,"account":null},"errors":[{"code":"NOT_SIGNED_IN"}]}'
  exit 3
fi
if [ "$1" = license ] && [ "${2:-}" != activate ]; then
  [ "${UNITY_AUTH:-}" = in ] || exit 3
  case "${UNITY_LICENSE:-none}" in
    active) echo '{"data":{"licenses":[{"type":"personal"}]},"errors":[]}' ;;
    none) echo '{"data":{"licenses":[]},"errors":[],"warnings":[{"code":"NO_LICENSE"}]}' ;;
    noclient) echo "Error: Can't reach the Unity licensing client" >&2; exit 6 ;;
  esac
  exit 0
fi
if [ "$1 $2" = "license activate" ] && [ "${UNITY_AUTH:-}" != in ]; then
  echo "Error: Sign in with unity auth login, or pass --serial" >&2
  exit 3
fi
if [ "$1" = command ] && [ -n "${UNITY_NO_EDITOR:-}" ]; then
  echo "No running Unity instance found" >&2
  exit 1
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

    /// Adds the Unity Pipeline package to project `p`'s manifest, and a
    /// scene at `scene` (relative to `p`).
    fn pipeline_and_scene(&self, p: &Path, scene: &str) {
        fs::create_dir_all(p.join("Packages")).unwrap();
        fs::write(
            p.join("Packages/manifest.json"),
            "{\n  \"dependencies\": {\n    \"com.unity.pipeline\": \"1.2.0\"\n  }\n}\n",
        )
        .unwrap();
        let s = p.join(scene);
        fs::create_dir_all(s.parent().unwrap()).unwrap();
        fs::write(s, "%YAML 1.1\n").unwrap();
    }

    fn run(&self, args: &[&str], projects: &[&Path]) -> Output {
        self.run_env(args, projects, &[])
    }

    fn run_env(&self, args: &[&str], projects: &[&Path], env: &[(&str, &str)]) -> Output {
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
            .env_remove("UNITY_NO_EDITOR")
            .env_remove("UNITY_AUTH")
            .env_remove("UNITY_LICENSE")
            .envs(env.iter().copied())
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
        calls.contains(&"install 2022.3.40f1 -c cbdda657d2f0 --yes --accept-eula".to_string()),
        "{calls:?}"
    );
    // The Editor's terms too, so it opens without their dialog.
    assert!(
        calls.contains(&"terms accept 2022.3.40f1 --yes".to_string()),
        "{calls:?}"
    );
    // Nothing may stop at a prompt in the setup terminal.
    let env = fs::read_to_string(f.log.with_extension("log.env")).unwrap();
    assert!(env.lines().any(|l| l == "1 install"), "{env}");
    assert!(!env.contains("unset"), "{env}");
    // The size and time, up front.
    assert!(stdout(&o).contains("5-10 GB"), "{o:?}");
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

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn play_without_a_scene_only_enters_play_mode() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    f.pipeline_and_scene(&a, "Assets/Scenes/Main.unity");
    // The suggested `play` target passes an empty scene.
    let o = f.run(&["play", a.to_str().unwrap(), ""], &[]);
    assert!(o.status.success(), "{o:?}");
    let wt = a.display();
    assert_eq!(
        f.calls(),
        [
            format!("command --project-path {wt} editor status"),
            format!("command --project-path {wt} editor.playmode start"),
        ]
    );
    // No scene argument at all is the same.
    let o = f.run(&["play", a.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(f.calls().len(), 4);
    assert!(!f.calls().iter().any(|c| c.contains("scene open")));
}

#[test]
fn play_with_a_scene_opens_it_then_enters_play_mode() {
    let f = Fixture::new();
    let a = f.project("my game", "6000.3.7f1", "9b001d489a54");
    let scene = "Assets/Scenes/AI Sandbox.unity";
    f.pipeline_and_scene(&a, scene);
    let o = f.run(&["play", a.to_str().unwrap(), scene], &[]);
    assert!(o.status.success(), "{o:?}");
    let wt = a.display();
    assert_eq!(
        f.calls(),
        [
            format!("command --project-path {wt} editor status"),
            // Play mode would block opening a scene: stop it first.
            format!("command --project-path {wt} editor.playmode stop"),
            format!("wait ready --project-path {wt} --timeout 120"),
            format!("command --project-path {wt} scene open --path {scene}"),
            format!("command --project-path {wt} editor.playmode start"),
        ]
    );
    assert!(
        stdout(&o).contains("Opening Assets/Scenes/AI Sandbox.unity"),
        "{o:?}"
    );
}

/// The scene comes from `.vibe/run.toml` (the repository): only a scene
/// file of the project reaches `unity`.
#[test]
fn play_refuses_a_bad_scene_without_calling_unity() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    f.pipeline_and_scene(&a, "Assets/Scenes/Main.unity");
    fs::write(f.root.join("outside.unity"), "").unwrap();
    let absolute = format!("{}/Assets/Scenes/Main.unity", a.display());
    for scene in [
        "../outside.unity",
        "Assets/../../outside.unity",
        "Assets/Scenes/../Scenes/Main.unity",
        "/etc/passwd.unity",
        &absolute,
        "Assets/Scenes/Main",
        "Assets/Scenes/Main.prefab",
        "Scenes/Main.unity",
        "Assets\\Scenes\\Main.unity",
        "Assets//Scenes/Main.unity",
        "Assets/Scenes/Missing.unity",
        "--evil.unity",
    ] {
        let o = f.run(&["play", a.to_str().unwrap(), scene], &[]);
        assert!(!o.status.success(), "{scene}: {o:?}");
        assert!(!stderr(&o).is_empty(), "{scene}: {o:?}");
    }
    let o = f.run(
        &["play", a.to_str().unwrap(), "Assets/Scenes/Missing.unity"],
        &[],
    );
    assert!(
        stderr(&o).contains("No scene Assets/Scenes/Missing.unity"),
        "{o:?}"
    );
    let o = f.run(&["play", a.to_str().unwrap(), "../outside.unity"], &[]);
    assert!(stderr(&o).contains("under Assets/"), "{o:?}");
    assert_eq!(f.calls(), Vec::<String>::new(), "unity was run");
}

#[test]
fn play_without_an_editor_says_to_run_the_editor_target() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    f.pipeline_and_scene(&a, "Assets/Scenes/Main.unity");
    let o = f.run_env(
        &["play", a.to_str().unwrap(), "Assets/Scenes/Main.unity"],
        &[],
        &[("UNITY_NO_EDITOR", "1")],
    );
    assert!(!o.status.success(), "{o:?}");
    assert!(stderr(&o).contains("run the editor target first"), "{o:?}");
    assert_eq!(
        f.calls(),
        [format!(
            "command --project-path {} editor status",
            a.display()
        )]
    );
}

/// Projects not made with `unity projects create` lack
/// `com.unity.pipeline`: `editor` warns, `play` fails, both pointing to the
/// pipeline target.
#[test]
fn without_the_pipeline_package_open_warns_and_play_fails() {
    let f = Fixture::new();
    let a = f.project("a", "6000.3.7f1", "9b001d489a54");
    fs::create_dir_all(a.join("Packages")).unwrap();
    fs::write(
        a.join("Packages/manifest.json"),
        "{\"dependencies\": {\"com.unity.ugui\": \"2.0.0\"}}\n",
    )
    .unwrap();
    fs::create_dir_all(a.join("Assets/Scenes")).unwrap();
    fs::write(a.join("Assets/Scenes/Main.unity"), "").unwrap();

    let o = f.run(&["open", a.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{o:?}");
    let out = stdout(&o);
    assert!(
        out.contains("Warning: This project doesn't have the Unity Pipeline package")
            && out.contains("run the pipeline target (needs `unity auth login`)"),
        "{out}"
    );
    assert!(!f.calls().iter().any(|c| c.starts_with("wait ready")));

    let before = f.calls().len();
    for scene in ["", "Assets/Scenes/Main.unity"] {
        let o = f.run(&["play", a.to_str().unwrap(), scene], &[]);
        assert!(!o.status.success(), "{o:?}");
        let err = stderr(&o);
        assert!(
            err.contains("doesn't have the Unity Pipeline package")
                && err.contains("run the pipeline target"),
            "{err}"
        );
    }
    assert_eq!(f.calls().len(), before, "play ran unity");

    // After the pipeline target: open waits for the Editor, play plays.
    f.pipeline_and_scene(&a, "Assets/Scenes/Main.unity");
    let o = f.run(&["open", a.to_str().unwrap()], &[]);
    assert!(o.status.success(), "{o:?}");
    assert!(!stdout(&o).contains("Warning"), "{o:?}");
    assert!(f.calls().iter().any(|c| c.starts_with("wait ready")));
    let o = f.run(&["play", a.to_str().unwrap(), ""], &[]);
    assert!(o.status.success(), "{o:?}");
}

#[test]
fn auth_check_tells_signed_in_from_signed_out() {
    let f = Fixture::new();
    let o = f.run(&["auth-check"], &[]);
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "Not signed in to Unity");

    let o = f.run_env(&["auth-check"], &[], &[("UNITY_AUTH", "in")]);
    assert!(o.status.success(), "{o:?}");
    // The first line is what Server setup shows.
    assert_eq!(stdout(&o).trim(), "Signed in as me@example.com");
    assert_eq!(f.calls(), ["auth status --json", "auth status --json"]);
}

#[test]
fn auth_login_runs_the_cli_login() {
    let f = Fixture::new();
    let o = f.run(&["auth-login"], &[]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(f.calls(), ["auth login"]);
}

#[test]
fn license_check_needs_a_listed_license() {
    let f = Fixture::new();
    let o = f.run(&["license-check"], &[]);
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "Sign in to Unity first");

    let signed_in = |license| [("UNITY_AUTH", "in"), ("UNITY_LICENSE", license)];
    let o = f.run_env(&["license-check"], &[], &signed_in("none"));
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "No Unity license on this computer");

    // Exit 6 is its own error, not "no license".
    let o = f.run_env(&["license-check"], &[], &signed_in("noclient"));
    assert!(!o.status.success(), "{o:?}");
    assert_eq!(
        stdout(&o).trim(),
        "The Unity licensing client can't run on this computer"
    );

    let o = f.run_env(&["license-check"], &[], &signed_in("active"));
    assert!(o.status.success(), "{o:?}");
    assert_eq!(stdout(&o).trim(), "Unity license active");
    let calls = f.calls();
    assert!(calls.iter().all(|c| c == "license --json"), "{calls:?}");
}

#[test]
fn license_activate_accepts_the_personal_terms_and_says_so() {
    let f = Fixture::new();
    let o = f.run(&["license-activate"], &[]);
    assert!(!o.status.success(), "{o:?}");
    assert!(stderr(&o).contains("Sign in to Unity first"), "{o:?}");

    let o = f.run_env(&["license-activate"], &[], &[("UNITY_AUTH", "in")]);
    assert!(o.status.success(), "{o:?}");
    let out = stdout(&o);
    assert!(
        out.contains("you accept Unity's Personal license terms: https://"),
        "{out}"
    );
    let env = fs::read_to_string(f.log.with_extension("log.env")).unwrap();
    assert!(!env.contains("unset"), "{env}");
    assert_eq!(
        f.calls(),
        [
            "license activate --personal --accept-eula",
            "license activate --personal --accept-eula"
        ]
    );
}
