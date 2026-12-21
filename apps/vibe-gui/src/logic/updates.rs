//! App updates, GUI-free: what the update pill, its panel and Settings →
//! Updates show, given what the daemon said ([`UpdateInfo`]) and what this
//! app is doing about it ([`Phase`]).
//!
//! The daemon fetches new master builds from GitHub (`vibed`'s `updates`
//! module); the app checks on connect, every [`CHECK_EVERY`] and when the
//! daemon pushes news, downloads the installer through the connection and
//! (on Windows) runs it silently, then quits; the installer relaunches it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use vibe_proto::{UpdateInfo, UpdateMeta, UpdateProgress, short_sha};

/// How often the app asks the daemon on its own.
pub const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);

/// Overrides [`platform`] (for trying the update flow on Linux/macOS).
pub const PLATFORM_ENV: &str = "VIBE_UPDATE_PLATFORM";

/// This app's platform as the daemon names them: `windows-x86_64`,
/// `macos-aarch64`, `linux-x86_64`...
pub fn platform() -> String {
    if let Ok(p) = std::env::var(PLATFORM_ENV)
        && !p.trim().is_empty()
    {
        return p.trim().to_string();
    }
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Whether the platform installs updates itself (else they are saved to
/// the Downloads folder).
pub fn installs_itself(platform: &str) -> bool {
    cfg!(windows) && platform.starts_with("windows-")
}

/// What the app is doing with an update.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    /// Downloading build `build` from the daemon.
    Downloading {
        build: u64,
        done: u64,
        total: u64,
        /// Bytes per second, once known.
        rate: Option<f64>,
    },
    /// Checking the downloaded file.
    Verifying {
        build: u64,
    },
    /// The installer was started; the app quits.
    Installing {
        build: u64,
    },
    /// Saved for a manual install (no self-install on this platform).
    Saved {
        build: u64,
        path: PathBuf,
    },
    Failed {
        build: u64,
        error: String,
    },
}

impl Phase {
    /// A download or install is under way.
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Phase::Downloading { .. } | Phase::Verifying { .. } | Phase::Installing { .. }
        )
    }
}

/// Show the "Update" pill in the top bar: an update is available that the
/// user didn't put off with "Later", or one is being downloaded.
pub fn show_pill(info: Option<&UpdateInfo>, dismissed: Option<u64>, phase: &Phase) -> bool {
    phase.busy()
        || info.is_some_and(|i| {
            i.available
                && i.latest
                    .as_ref()
                    .is_some_and(|l| Some(l.build) != dismissed)
        })
}

/// The pill's text: `Update`, or the download's percentage.
pub fn pill_label(phase: &Phase) -> String {
    match phase {
        Phase::Downloading { done, total, .. } => match percent(*done, *total) {
            Some(p) => format!("Updating {p}%"),
            None => "Updating…".into(),
        },
        Phase::Verifying { .. } | Phase::Installing { .. } => "Updating…".into(),
        _ => "Update".into(),
    }
}

fn percent(done: u64, total: u64) -> Option<u64> {
    (total > 0).then(|| (done.min(total) * 100) / total)
}

/// `Build 58 (a1b2c3d)`.
pub fn build_label(meta: &UpdateMeta) -> String {
    if meta.commit.is_empty() {
        format!("Build {}", meta.build)
    } else {
        format!("Build {} ({})", meta.build, short_sha(&meta.commit))
    }
}

/// `3 changes`, `1 change`.
pub fn changes_label(n: usize) -> String {
    if n == 1 {
        "1 change".into()
    } else {
        format!("{n} changes")
    }
}

/// How a status line looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Something is running (spinner).
    Busy,
    /// An update is ready (accent).
    Ready,
    /// All good.
    Ok,
    Error,
    Muted,
}

/// The button next to a status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Download and install build N.
    UpdateNow(u64),
}

/// One line about updates, with an optional progress bar and button.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub text: String,
    pub tone: Tone,
    /// 0..=100 for a progress bar.
    pub progress: Option<f32>,
    pub action: Option<Action>,
}

impl Status {
    fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            progress: None,
            action: None,
        }
    }
}

/// What a check started by this app looks like until the daemon answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    None,
    /// `CheckUpdate { force: false }` in flight.
    Asking,
    /// `CheckUpdate { force: true }` in flight: the daemon asks GitHub.
    Checking,
}

/// The status line: the app's own phase first, then the request in
/// flight, then the daemon's activity, then the result.
pub fn status(
    info: Option<&UpdateInfo>,
    phase: &Phase,
    request: Request,
    current_build: Option<u64>,
    platform: &str,
) -> Status {
    match phase {
        Phase::Downloading {
            build,
            done,
            total,
            rate,
        } => {
            let mut s = Status::new(
                format!(
                    "Downloading build {build}… {}",
                    crate::model_downloads::download_label(*done, *total, *rate)
                ),
                Tone::Busy,
            );
            s.progress = Some(percent(*done, *total).unwrap_or(0) as f32);
            return s;
        }
        Phase::Verifying { build } => {
            return Status::new(
                format!("Checking the download of build {build}…"),
                Tone::Busy,
            );
        }
        Phase::Installing { build } => {
            return Status::new(
                format!("Installing build {build}… Vibe IDE restarts when it's done."),
                Tone::Busy,
            );
        }
        Phase::Saved { build, path } => {
            return Status::new(
                format!(
                    "Build {build} downloaded to {}. Install it by hand: automatic installs are Windows-only for now.",
                    path.display()
                ),
                Tone::Ok,
            );
        }
        Phase::Failed { build, error } => {
            let mut s = Status::new(
                format!("Updating to build {build} failed: {error}"),
                Tone::Error,
            );
            s.action = Some(Action::UpdateNow(*build));
            return s;
        }
        Phase::Idle => {}
    }
    match request {
        Request::Checking => return Status::new("Checking GitHub…", Tone::Busy),
        Request::Asking if info.is_none() => return Status::new("Checking…", Tone::Busy),
        _ => {}
    }
    let Some(info) = info else {
        return Status::new("Not checked yet.", Tone::Muted);
    };
    match &info.progress {
        UpdateProgress::Checking => return Status::new("Checking GitHub…", Tone::Busy),
        UpdateProgress::Fetching { build, done, total } => {
            let mut s = Status::new(
                match percent(*done, *total) {
                    Some(p) => format!("Downloading build {build} to the server… {p}%"),
                    None => format!("Downloading build {build} to the server…"),
                },
                Tone::Busy,
            );
            s.progress = Some(percent(*done, *total).unwrap_or(0) as f32);
            return s;
        }
        UpdateProgress::Idle => {}
    }
    if let (true, Some(latest)) = (info.available, &info.latest) {
        let mut s = Status::new(
            format!(
                "{} is ready ({}).",
                build_label(latest),
                changes_label(info.notes.len())
            ),
            Tone::Ready,
        );
        s.action = Some(Action::UpdateNow(latest.build));
        return s;
    }
    if let Some(e) = &info.error {
        return Status::new(format!("Couldn't check for updates: {e}"), Tone::Error);
    }
    match (&info.latest, current_build) {
        (Some(l), Some(b)) if !platform.starts_with("windows-") && l.build > b => Status::new(
            format!(
                "Build {} is out. Updates install themselves on Windows only for now; build this one from source.",
                l.build
            ),
            Tone::Muted,
        ),
        (_, Some(b)) => Status::new(format!("You're on the latest build ({b})."), Tone::Ok),
        (Some(l), None) => Status::new(
            format!(
                "This is a development build; the latest master build is {}.",
                l.build
            ),
            Tone::Muted,
        ),
        (None, None) => Status::new(
            "This is a development build; no master build found yet.",
            Tone::Muted,
        ),
    }
}

/// The installer's command line for an in-app update (Inno Setup; see
/// `packaging/windows/vibe-ide.iss`): silent, closing the running app,
/// relaunching it afterwards, with a log at `log`.
pub fn installer_args(log: &Path) -> Vec<String> {
    vec![
        "/VERYSILENT".into(),
        "/SUPPRESSMSGBOXES".into(),
        "/CLOSEAPPLICATIONS".into(),
        "/NORESTART".into(),
        "/RELAUNCH=1".into(),
        format!("/LOG={}", log.display()),
    ]
}

/// Where the installer for `build` is downloaded: the temp dir.
pub fn download_path(temp: &Path, build: u64) -> PathBuf {
    temp.join(format!("VibeIDE-Update-{build}.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(build: u64) -> UpdateMeta {
        UpdateMeta {
            build,
            commit: "a1b2c3d4e5f6".into(),
            version: "0.1.0".into(),
            size: 100,
            sha256: "00".into(),
            file_name: "VibeIDE-Setup-0.1.0-x86_64.exe".into(),
            created_at: String::new(),
            title: String::new(),
        }
    }

    fn info(available: bool, latest: Option<u64>) -> UpdateInfo {
        UpdateInfo {
            available,
            latest: latest.map(meta),
            notes: vec!["A (#1)".into(), "B (#2)".into(), "C (#3)".into()],
            error: None,
            checked_at: Some(1),
            progress: UpdateProgress::Idle,
        }
    }

    const WIN: &str = "windows-x86_64";

    #[test]
    fn the_pill_shows_until_later_for_that_build() {
        let i = info(true, Some(58));
        assert!(show_pill(Some(&i), None, &Phase::Idle));
        // "Later" on build 58 hides it...
        assert!(!show_pill(Some(&i), Some(58), &Phase::Idle));
        // ...until a newer build comes.
        assert!(show_pill(
            Some(&info(true, Some(59))),
            Some(58),
            &Phase::Idle
        ));
        assert!(!show_pill(Some(&info(false, Some(58))), None, &Phase::Idle));
        assert!(!show_pill(None, None, &Phase::Idle));
        // A download in progress always shows.
        let dl = Phase::Downloading {
            build: 58,
            done: 1,
            total: 4,
            rate: None,
        };
        assert!(show_pill(Some(&i), Some(58), &dl));
        assert_eq!(pill_label(&dl), "Updating 25%");
        assert_eq!(pill_label(&Phase::Idle), "Update");
    }

    #[test]
    fn statuses_read_well() {
        let s =
            |i: Option<&UpdateInfo>, p: &Phase, r: Request, b: Option<u64>| status(i, p, r, b, WIN);
        // Nothing yet / a check in flight.
        assert_eq!(
            s(None, &Phase::Idle, Request::None, Some(57)).text,
            "Not checked yet."
        );
        assert_eq!(
            s(None, &Phase::Idle, Request::Asking, Some(57)).text,
            "Checking…"
        );
        let ready = info(true, Some(58));
        assert_eq!(
            s(Some(&ready), &Phase::Idle, Request::Checking, Some(57)).text,
            "Checking GitHub…"
        );
        // The daemon's progress.
        let mut fetching = info(false, Some(57));
        fetching.progress = UpdateProgress::Fetching {
            build: 58,
            done: 40,
            total: 100,
        };
        let st = s(Some(&fetching), &Phase::Idle, Request::None, Some(57));
        assert_eq!(st.text, "Downloading build 58 to the server… 40%");
        assert_eq!((st.tone, st.progress), (Tone::Busy, Some(40.0)));
        let mut checking = info(false, None);
        checking.progress = UpdateProgress::Checking;
        assert_eq!(
            s(Some(&checking), &Phase::Idle, Request::None, Some(57)).text,
            "Checking GitHub…"
        );
        // Results.
        let st = s(Some(&ready), &Phase::Idle, Request::None, Some(57));
        assert_eq!(st.text, "Build 58 (a1b2c3d) is ready (3 changes).");
        assert_eq!(
            (st.tone, st.action),
            (Tone::Ready, Some(Action::UpdateNow(58)))
        );
        let current = info(false, Some(57));
        let st = s(Some(&current), &Phase::Idle, Request::None, Some(57));
        assert_eq!(
            (st.text.as_str(), st.tone),
            ("You're on the latest build (57).", Tone::Ok)
        );
        assert!(
            s(Some(&current), &Phase::Idle, Request::None, None)
                .text
                .starts_with("This is a development build; the latest master build is 57")
        );
        let mut failed = info(false, Some(57));
        failed.error = Some("gh is not logged in".into());
        let st = s(Some(&failed), &Phase::Idle, Request::None, Some(57));
        assert_eq!(st.text, "Couldn't check for updates: gh is not logged in");
        assert_eq!(st.tone, Tone::Error);
        // Not Windows: the daemon doesn't offer it, the line says why.
        let st = status(
            Some(&info(false, Some(58))),
            &Phase::Idle,
            Request::None,
            Some(57),
            "linux-x86_64",
        );
        assert!(st.text.starts_with("Build 58 is out."), "{}", st.text);
    }

    #[test]
    fn the_apps_own_phase_comes_first() {
        let ready = info(true, Some(58));
        let st = status(
            Some(&ready),
            &Phase::Downloading {
                build: 58,
                done: 12 * 1024 * 1024,
                total: 24 * 1024 * 1024,
                rate: Some(4.0 * 1024.0 * 1024.0),
            },
            Request::Checking,
            Some(57),
            WIN,
        );
        assert!(
            st.text
                .starts_with("Downloading build 58… 12 / 24 MB (50%) · 4.0 MB/s"),
            "{}",
            st.text
        );
        assert_eq!(st.progress, Some(50.0));
        let st = status(
            Some(&ready),
            &Phase::Failed {
                build: 58,
                error: "the download is corrupt".into(),
            },
            Request::None,
            Some(57),
            WIN,
        );
        assert_eq!(st.action, Some(Action::UpdateNow(58)));
        assert_eq!(st.tone, Tone::Error);
        let st = status(
            None,
            &Phase::Saved {
                build: 58,
                path: "/home/me/Downloads/VibeIDE-Setup-0.1.0-x86_64.exe".into(),
            },
            Request::None,
            Some(57),
            WIN,
        );
        assert!(st.text.contains("/home/me/Downloads/VibeIDE-Setup"));
    }

    #[test]
    fn labels_and_paths() {
        assert_eq!(build_label(&meta(58)), "Build 58 (a1b2c3d)");
        let mut m = meta(9);
        m.commit.clear();
        assert_eq!(build_label(&m), "Build 9");
        assert_eq!(changes_label(1), "1 change");
        assert_eq!(changes_label(0), "0 changes");
        assert_eq!(
            download_path(Path::new("/t"), 58),
            Path::new("/t/VibeIDE-Update-58.exe")
        );
        let args = installer_args(Path::new("C:/t/u.log"));
        assert_eq!(
            &args[..5],
            [
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/CLOSEAPPLICATIONS",
                "/NORESTART",
                "/RELAUNCH=1"
            ]
        );
        assert_eq!(args[5], "/LOG=C:/t/u.log");
        assert!(!installs_itself("linux-x86_64"));
        assert_eq!(installs_itself(WIN), cfg!(windows));
    }

    #[test]
    fn platform_names_match_the_daemon() {
        if std::env::var_os(PLATFORM_ENV).is_none() {
            let me = platform();
            assert!(me.contains('-'), "{me}");
            if cfg!(all(windows, target_arch = "x86_64")) {
                assert_eq!(me, WIN);
            }
        }
    }
}
