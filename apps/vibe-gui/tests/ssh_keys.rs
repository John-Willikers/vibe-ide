//! Key setup end to end against a throwaway `sshd` in Docker (Debian's
//! OpenSSH with PAM): one port takes passwords, a second only
//! keyboard-interactive. The local side is the real `ssh`/`ssh-keygen`,
//! pointed at a temp home with `-F <config>` (never the user's `~/.ssh`).
//!
//! Skipped (passes with a note) when Docker isn't available or the image
//! can't be built (no network for apt), like `scripts/run-shot.sh` needs
//! Docker too.
#![cfg(target_os = "linux")]

use std::io::Read as _;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use vibe_gui::logic::key_setup::SetupStep;
use vibe_gui::logic::ssh_keys::AuthMethods;
use vibe_gui::ssh_keys::{KeySetup, KeySetupError, Password, PlannedKey, Probe};

const IMAGE: &str = "vibe-test-sshd:1";
const PASSWORD: &str = "Corr3ct-horse-vibe";
const WRONG: &str = "nope-Wr0ng-pass";

// Port 22: password login. Port 2200: keyboard-interactive (PAM) only.
// `loose` has a world-writable home, which sshd's StrictModes rejects.
const DOCKERFILE: &str = r#"FROM debian:bookworm-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends openssh-server \
 && rm -rf /var/lib/apt/lists/* && mkdir -p /run/sshd && ssh-keygen -A \
 && for u in vibe kbd loose; do useradd -m -s /bin/bash "$u" && echo "$u:Corr3ct-horse-vibe" | chpasswd; done \
 && chmod 777 /home/loose
CMD ["sh", "-c", "/usr/sbin/sshd -e -p 2200 -o PasswordAuthentication=no -o KbdInteractiveAuthentication=yes && exec /usr/sbin/sshd -D -e -p 22 -o PasswordAuthentication=yes -o KbdInteractiveAuthentication=no"]
"#;

/// Every log line of the run, to check that the password never shows up.
static LOGS: Mutex<String> = Mutex::new(String::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        let mut logs = LOGS.lock().unwrap();
        logs.push_str(&format!(
            "{} {}: {}\n",
            record.level(),
            record.target(),
            record.args()
        ));
    }
    fn flush(&self) {}
}

fn ok(cmd: &mut Command) -> Option<String> {
    let out = cmd.stderr(Stdio::piped()).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        eprintln!("{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
        None
    }
}

/// Removes the container when the test ends, pass or fail.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Container {
    fn port(&self, inner: u16) -> u16 {
        let out =
            ok(Command::new("docker").args(["port", &self.0, &format!("{inner}/tcp")])).unwrap();
        let line = out.lines().find(|l| l.starts_with("127.0.0.1:")).unwrap();
        line.rsplit(':').next().unwrap().trim().parse().unwrap()
    }

    fn authorized_keys(&self, user: &str) -> String {
        ok(Command::new("docker").args([
            "exec",
            &self.0,
            "cat",
            &format!("/home/{user}/.ssh/authorized_keys"),
        ]))
        .unwrap_or_default()
    }
}

/// Waits for sshd's `SSH-2.0-…` banner.
fn wait_for_sshd(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4];
            if s.read_exact(&mut buf).is_ok() && &buf == b"SSH-" {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("sshd on port {port} did not come up");
}

fn start() -> Option<Container> {
    if ok(Command::new("docker").args(["info", "--format", "{{.ServerVersion}}"])).is_none() {
        eprintln!("ssh_keys test: SKIPPED (docker not available)");
        return None;
    }
    for tool in ["ssh", "ssh-keygen"] {
        // Any exit status will do: only a missing program fails to spawn.
        let found = Command::new(tool)
            .arg("-?")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        if !found {
            eprintln!("ssh_keys test: SKIPPED ({tool} not installed)");
            return None;
        }
    }
    let mut build = Command::new("docker")
        .args(["build", "-q", "-t", IMAGE, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(build.stdin.as_mut().unwrap(), DOCKERFILE.as_bytes()).unwrap();
    drop(build.stdin.take());
    let out = build.wait_with_output().unwrap();
    if !out.status.success() {
        eprintln!(
            "ssh_keys test: SKIPPED (could not build the sshd image: {})",
            String::from_utf8_lossy(&out.stderr)
        );
        return None;
    }
    let id = ok(Command::new("docker").args([
        "run",
        "-d",
        "--rm",
        "-p",
        "127.0.0.1::22",
        "-p",
        "127.0.0.1::2200",
        IMAGE,
    ]))
    .expect("docker run");
    Some(Container(id.trim().to_string()))
}

fn write_config(home: &Path, pw_port: u16, kbd_port: u16) -> std::path::PathBuf {
    let ssh = home.join(".ssh");
    let common = format!(
        "  HostName 127.0.0.1\n  IdentityFile {key}\n  IdentitiesOnly yes\n  IdentityAgent none\n  \
         UserKnownHostsFile {kh}\n  GlobalKnownHostsFile /dev/null\n  StrictHostKeyChecking yes\n",
        key = ssh.join("id_ed25519").display(),
        kh = ssh.join("known_hosts").display(),
    );
    let config = home.join("ssh_config");
    std::fs::write(
        &config,
        format!(
            "Host pw\n  User vibe\n  Port {pw_port}\n{common}\n\
             Host kbd\n  User kbd\n  Port {kbd_port}\n{common}\n\
             Host loose\n  User loose\n  Port {pw_port}\n{common}\n"
        ),
    )
    .unwrap();
    config
}

/// The fingerprint from a [`KeySetupError::HostKeyUnknown`].
fn unknown_fingerprint(r: Result<vibe_gui::ssh_keys::Installed, KeySetupError>) -> String {
    match r {
        Err(KeySetupError::HostKeyUnknown { fingerprint, .. }) => fingerprint,
        other => panic!("expected HostKeyUnknown, got {other:?}"),
    }
}

#[test]
fn installs_a_key_on_a_password_only_sshd() {
    let Some(container) = start() else { return };
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let (pw_port, kbd_port) = (container.port(22), container.port(2200));
    wait_for_sshd(pw_port);
    wait_for_sshd(kbd_port);

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let config = write_config(home, pw_port, kbd_port);
    let ks = KeySetup {
        ssh: "ssh".into(),
        ssh_args: vec!["-F".into(), config.into()],
        keygen: "ssh-keygen".into(),
        home: home.to_path_buf(),
        comment: "vibe-ide@itest".into(),
    };
    let no = AtomicBool::new(false);
    let password = Password::new(PASSWORD.into());
    let wrong = Password::new(WRONG.into());
    let known_hosts = home.join(".ssh/known_hosts");

    // Probe: no key yet, the server offers passwords / keyboard-interactive.
    assert_eq!(
        ks.probe("pw", &no).unwrap(),
        Probe::NeedsKey {
            methods: AuthMethods {
                publickey: true,
                password: true,
                keyboard_interactive: false
            },
            unsupported: None
        }
    );
    match ks.probe("kbd", &no).unwrap() {
        Probe::NeedsKey {
            methods,
            unsupported: None,
        } => {
            assert!(
                methods.keyboard_interactive && !methods.password,
                "{methods:?}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert!(!known_hosts.exists(), "probing learns no host key");

    // Unknown host key: its fingerprint comes back, nothing is learned.
    let fp = unknown_fingerprint(ks.install_key("pw", &password, None, &no));
    assert!(fp.starts_with("SHA256:"), "{fp}");
    assert!(!known_hosts.exists());

    // Wrong password (after confirming the host key): its own error.
    match ks.install_key("pw", &wrong, Some(&fp), &no) {
        Err(KeySetupError::WrongPassword { user, .. }) => assert_eq!(user, "vibe"),
        other => panic!("expected WrongPassword, got {other:?}"),
    }
    assert!(
        std::fs::read_to_string(&known_hosts)
            .unwrap()
            .contains(&format!("[127.0.0.1]:{pw_port} "))
    );
    assert!(container.authorized_keys("vibe").is_empty());
    assert!(
        !home.join(".ssh/id_ed25519").exists(),
        "no key made before a successful login"
    );

    // The real install, twice: the key is added exactly once. The dialog
    // shows the planned key first, and the steps as they run.
    assert_eq!(
        ks.planned_key("pw", &no).unwrap(),
        PlannedKey::New(home.join(".ssh/id_ed25519"))
    );
    let steps = Mutex::new(Vec::new());
    let record = |s: SetupStep| steps.lock().unwrap().push(s);
    let first = ks
        .install_key_with("pw", &password, None, &no, &record)
        .unwrap();
    assert!(first.added && first.key.created, "{first:?}");
    assert_eq!(first.key.path, home.join(".ssh/id_ed25519"));
    assert_eq!(*steps.lock().unwrap(), SetupStep::all(true));
    assert_eq!(
        ks.planned_key("pw", &no).unwrap(),
        PlannedKey::Existing(vibe_gui::ssh_keys::KeyInfo {
            created: false,
            ..first.key.clone()
        })
    );
    steps.lock().unwrap().clear();
    let second = ks
        .install_key_with("pw", &password, None, &no, &record)
        .unwrap();
    assert!(!second.added && !second.key.created, "{second:?}");
    assert_eq!(*steps.lock().unwrap(), SetupStep::all(false));
    assert_eq!(second.key.public, first.key.public);
    let keys = container.authorized_keys("vibe");
    assert_eq!(
        keys.lines().filter(|l| *l == first.key.public).count(),
        1,
        "{keys}"
    );
    assert_eq!(keys.lines().count(), 1, "{keys}");

    // Key login works now, with the system ssh in BatchMode.
    ks.verify("pw", &no).unwrap();
    assert_eq!(ks.probe("pw", &no).unwrap(), Probe::KeyWorks);

    // Keyboard-interactive only: wrong password, then the install.
    let fp_kbd = unknown_fingerprint(ks.install_key("kbd", &password, None, &no));
    assert_eq!(fp_kbd, fp, "same server, same host key");
    assert!(matches!(
        ks.install_key("kbd", &wrong, Some(&fp_kbd), &no),
        Err(KeySetupError::WrongPassword { .. })
    ));
    let kbd = ks.install_key("kbd", &password, None, &no).unwrap();
    assert!(kbd.added && !kbd.key.created);
    assert_eq!(ks.probe("kbd", &no).unwrap(), Probe::KeyWorks);

    // StrictModes: the key lands, but sshd won't use it; the hint says why.
    match ks.install_key("loose", &password, None, &no) {
        Err(KeySetupError::VerifyFailed { hint }) => {
            assert!(hint.contains("StrictModes"), "{hint}")
        }
        other => panic!("expected VerifyFailed, got {other:?}"),
    }
    assert_eq!(container.authorized_keys("loose").lines().count(), 1);

    // A changed host key is a hard error, even with a fingerprint given.
    let text = std::fs::read_to_string(&known_hosts).unwrap();
    let fake = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    let changed: String = text
        .lines()
        .map(|l| {
            if l.starts_with(&format!("[127.0.0.1]:{pw_port} ")) {
                format!("[127.0.0.1]:{pw_port} ssh-ed25519 {fake}\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    std::fs::write(&known_hosts, changed).unwrap();
    match ks.install_key("pw", &password, Some(&fp), &no) {
        Err(e @ KeySetupError::HostKeyChanged { .. }) => {
            assert!(e.to_string().starts_with("host key changed"), "{e}")
        }
        other => panic!("expected HostKeyChanged, got {other:?}"),
    }

    // Cancelling stops before anything runs.
    assert_eq!(
        ks.install_key("pw", &password, None, &AtomicBool::new(true))
            .unwrap_err(),
        KeySetupError::Cancelled
    );

    let logs = LOGS.lock().unwrap();
    assert!(logs.contains("ssh key setup: installing"), "{logs}");
    assert!(
        !logs.contains(PASSWORD) && !logs.contains(WRONG),
        "a password was logged"
    );
}
