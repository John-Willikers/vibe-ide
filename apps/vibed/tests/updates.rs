//! App updates end to end: an in-process `vibed` whose update fetcher runs
//! a fake `gh` (a shell script answering `run list`, the artifact list,
//! the artifact download and `compare` from files in a temp dir), and
//! clients checking for and downloading the update through
//! `vibe-transport`. Nothing here talks to GitHub or touches `~/.vibe`.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ClientMsg, ErrorCode, ServerMsg, UpdateInfo, UpdateProgress};
use vibe_transport::{Client, ClientEvent, DownloadError, Events, download_update};
use vibed::updates::{OFF_TEXT, PLATFORM_WINDOWS, Updater, UpdaterOptions};

const T: Duration = Duration::from_secs(20);
const REPO: &str = "acme/app";

/// The fake `gh`: logs its arguments to `gh.log`; fails with the text of
/// `gh.fail` when that exists; otherwise answers from files.
const FAKE_GH: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
echo "$*" >> "$d/gh.log"
echo "git: 'remote-https' is not a git command. See 'git --help'." >&2
if [ -f "$d/gh.fail" ]; then cat "$d/gh.fail" >&2; exit 1; fi
case "$1 $2" in
  "run list") cat "$d/runs.json"; exit 0 ;;
esac
if [ "$1" = api ]; then
  case "$2" in
    */actions/runs/*/artifacts)
      id=$(echo "$2" | sed 's#.*/runs/\([0-9]*\)/artifacts#\1#')
      if [ -f "$d/artifacts-$id.json" ]; then cat "$d/artifacts-$id.json"; else echo '{"artifacts":[]}'; fi
      exit 0 ;;
    */actions/artifacts/*/zip)
      id=$(echo "$2" | sed 's#.*/artifacts/\([0-9]*\)/zip#\1#')
      [ -f "$d/slow" ] && sleep "$(cat "$d/slow")"
      cat "$d/blob-$id"; exit 0 ;;
    */compare/*)
      cat "$d/compare.json"; exit 0 ;;
  esac
fi
echo "fake gh: unexpected $*" >&2
exit 2
"#;

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let f = Self { tmp };
        std::fs::create_dir_all(f.state()).unwrap();
        std::fs::create_dir_all(f.path().join("projects")).unwrap();
        std::fs::write(
            f.state().join("config.toml"),
            format!(
                "projects_root = \"{}\"\ntrust_projects = false\n",
                f.path().join("projects").display()
            ),
        )
        .unwrap();
        let bin = f.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("gh"), FAKE_GH).unwrap();
        std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        f.set_runs(&[]);
        f.write("compare.json", br#"{"commits":[]}"#);
        f
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }

    fn state(&self) -> PathBuf {
        self.path().join("state")
    }

    fn updates(&self) -> PathBuf {
        self.state().join("updates")
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.path().join(name), bytes).unwrap();
    }

    fn options(&self) -> UpdaterOptions {
        UpdaterOptions {
            enabled: true,
            repo: REPO.into(),
            branch: "master".into(),
            workflow: "ci.yml".into(),
            interval: Duration::from_secs(3600),
            first_check: Duration::ZERO,
            gh: Some(self.path().join("bin/gh")),
            dir: self.updates(),
            keep: 2,
        }
    }

    /// `gh run list` answers these (number, run id) pairs.
    fn set_runs(&self, runs: &[(u64, u64)]) {
        let list: Vec<_> = runs
            .iter()
            .map(|(number, id)| {
                serde_json::json!({
                    "databaseId": id,
                    "number": number,
                    "headSha": sha_of_build(*number),
                    "createdAt": "2026-12-21T12:04:58Z",
                    "displayTitle": format!("Merge pull request #{number} from me/branch"),
                })
            })
            .collect();
        self.write("runs.json", &serde_json::to_vec(&list).unwrap());
    }

    /// Run `run_id` has an installer artifact `artifact_id` holding
    /// `body` (and the usual other artifacts). Returns its sha256.
    fn set_installer(&self, run_id: u64, artifact_id: u64, body: &[u8]) -> String {
        let sha = sha256(body);
        let json = serde_json::json!({ "artifacts": [
            {"id": artifact_id + 1, "name": "vibed-linux", "size_in_bytes": 10, "expired": false},
            {"id": artifact_id + 2, "name": "vibe-ide-windows-installer", "size_in_bytes": 12, "expired": false},
            {"id": artifact_id, "name": "VibeIDE-Setup-0.1.0-x86_64.exe",
             "size_in_bytes": body.len(), "expired": false, "digest": format!("sha256:{sha}")},
        ]});
        self.write(
            &format!("artifacts-{run_id}.json"),
            &serde_json::to_vec(&json).unwrap(),
        );
        self.write(&format!("blob-{artifact_id}"), body);
        sha
    }

    fn gh_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path().join("gh.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn downloads(&self) -> usize {
        self.gh_calls()
            .iter()
            .filter(|c| c.ends_with("/zip"))
            .count()
    }

    fn cached_builds(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.updates())
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
}

fn sha_of_build(number: u64) -> String {
    format!("{number:0>40}")
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An installer-looking body of `len` bytes.
fn installer(len: usize, seed: u8) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect();
    v[0] = b'M';
    v[1] = b'Z';
    v
}

struct Daemon {
    sock: PathBuf,
    updater: Arc<Updater>,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start(f: &Fixture, opts: UpdaterOptions) -> Self {
        let server = vibed::Server::bind(&f.state())
            .await
            .unwrap()
            .with_claude_config(None)
            .with_transcript_root(None)
            .with_hook_exe(None)
            .with_updates(opts);
        let sock = server.socket_path().to_path_buf();
        let updater = server.updater();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            sock,
            updater,
            stop: Some(stop),
            join: Some(join),
        }
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let events = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, events)
    }

    /// Wait until no check is running and one has finished.
    async fn settled(&self) -> vibed::updates::Status {
        let deadline = Instant::now() + T;
        loop {
            let s = self.updater.status();
            if s.progress == UpdateProgress::Idle && s.checked_at.is_some() {
                return s;
            }
            assert!(Instant::now() < deadline, "check never finished: {s:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shutdown(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(j) = self.join.take() {
            tokio::time::timeout(T, j).await.unwrap().unwrap().unwrap();
        }
    }
}

async fn check(c: &Client, build: Option<u64>, commit: &str, force: bool) -> UpdateInfo {
    match c
        .request(ClientMsg::CheckUpdate {
            platform: PLATFORM_WINDOWS.into(),
            current_build: build,
            current_commit: commit.into(),
            force,
        })
        .await
        .unwrap()
    {
        ServerMsg::UpdateInfo(i) => *i,
        other => panic!("expected UpdateInfo, got {other:?}"),
    }
}

/// A force check, waited out; the client's view afterwards.
async fn force_check(d: &Daemon, c: &Client, build: Option<u64>) -> UpdateInfo {
    let before = d.updater.status().checked_at;
    let first = check(c, build, "", true).await;
    // The reply comes while the check runs (or right after it).
    assert!(
        matches!(
            first.progress,
            UpdateProgress::Checking | UpdateProgress::Fetching { .. } | UpdateProgress::Idle
        ),
        "{first:?}"
    );
    let deadline = Instant::now() + T;
    loop {
        let s = d.updater.status();
        if s.progress == UpdateProgress::Idle && s.checked_at.is_some() && s.checked_at >= before {
            break;
        }
        assert!(Instant::now() < deadline, "check never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    check(c, build, "", false).await
}

#[tokio::test]
async fn fetches_the_newest_installer_and_serves_it_in_chunks() {
    let f = Fixture::new();
    // Run 56 has no installer (e.g. still uploading); 55 has one.
    f.set_runs(&[(55, 5500), (56, 5600), (49, 4900)]);
    let body = installer(2 * 1024 * 1024 + 12_345, 7);
    let sha = f.set_installer(5500, 9001, &body);
    f.set_installer(4900, 9002, &installer(100, 1));
    f.write(
        "compare.json",
        &serde_json::to_vec(&serde_json::json!({"commits": [
            {"commit": {"message": "Merge pull request #15 from me/a\n\nFaster installers"}},
            {"commit": {"message": "fix: a typo"}},
            {"commit": {"message": "Merge pull request #16 from me/b\n\nLive voice"}},
        ]}))
        .unwrap(),
    );

    let d = Daemon::start(&f, f.options()).await;
    let st = d.settled().await;
    assert_eq!(st.error, None);
    let latest = st.latest.expect("a build");
    assert_eq!(latest.build, 55);
    assert_eq!(latest.sha256, sha);
    assert_eq!(latest.size, body.len() as u64);
    assert_eq!(latest.version, "0.1.0");
    assert_eq!(latest.commit, sha_of_build(55));
    assert_eq!(f.cached_builds(), ["55"]);
    assert_eq!(
        std::fs::read(f.updates().join("55/VibeIDE-Setup-0.1.0-x86_64.exe")).unwrap(),
        body
    );

    let (c, _events) = d.client().await;
    // An older build sees the update and what changed since its commit.
    let info = check(&c, Some(49), &sha_of_build(49), false).await;
    assert!(info.available, "{info:?}");
    assert_eq!(info.notes, ["Live voice (#16)", "Faster installers (#15)"]);
    assert!(
        f.gh_calls().iter().any(|c| c
            == &format!(
                "api repos/{REPO}/compare/{}...{}",
                sha_of_build(49),
                sha_of_build(55)
            )),
        "{:?}",
        f.gh_calls()
    );
    // The same build, a newer one, a local build or another platform: no.
    assert!(!check(&c, Some(55), "", false).await.available);
    assert!(!check(&c, Some(60), "", false).await.available);
    assert!(!check(&c, None, "", false).await.available);
    let other = match c
        .request(ClientMsg::CheckUpdate {
            platform: "linux-x86_64".into(),
            current_build: Some(1),
            current_commit: String::new(),
            force: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::UpdateInfo(i) => *i,
        other => panic!("{other:?}"),
    };
    assert!(!other.available);
    assert_eq!(other.latest.map(|l| l.build), Some(55));

    // Download: chunk by chunk, with progress.
    let dest = f.path().join("dl/VibeIDE-Update-55.exe");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let mut seen = Vec::new();
    let total = download_update(&c, 55, &sha, &dest, |done, total| seen.push((done, total)))
        .await
        .unwrap();
    assert_eq!(total, body.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen.last(), Some(&(total, total)));
    assert!(!vibe_transport::update::partial_path(&dest).exists());

    // Resume: a partial first MiB is kept and only the rest is fetched.
    std::fs::remove_file(&dest).unwrap();
    let part = vibe_transport::update::partial_path(&dest);
    std::fs::write(&part, &body[..1024 * 1024]).unwrap();
    let mut seen = Vec::new();
    download_update(&c, 55, &sha, &dest, |done, _| seen.push(done))
        .await
        .unwrap();
    assert_eq!(seen.first(), Some(&(2 * 1024 * 1024)));
    assert_eq!(std::fs::read(&dest).unwrap(), body);

    // A corrupt partial (or a wrong checksum) fails and starts over next time.
    std::fs::write(&part, vec![0u8; 1024 * 1024]).unwrap();
    let err = download_update(&c, 55, &sha, &dest, |_, _| {})
        .await
        .unwrap_err();
    assert!(matches!(err, DownloadError::Checksum { .. }), "{err}");
    assert!(!part.exists());
    download_update(&c, 55, &sha, &dest, |_, _| {})
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);

    // A partial longer than the file is thrown away.
    std::fs::write(&part, vec![1u8; body.len() + 10]).unwrap();
    download_update(&c, 55, &sha, &dest, |_, _| {})
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);

    // Unknown builds and bad offsets are errors.
    let err = c
        .request(ClientMsg::DownloadUpdate {
            build: 54,
            offset: 0,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));
    let err = c
        .request(ClientMsg::DownloadUpdate {
            build: 55,
            offset: total + 1,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));
    d.shutdown().await;
}

#[tokio::test]
async fn same_or_older_builds_are_not_downloaded_again_and_two_are_kept() {
    let f = Fixture::new();
    f.set_runs(&[(54, 5400)]);
    f.set_installer(5400, 1, &installer(4096, 1));
    let d = Daemon::start(&f, f.options()).await;
    assert_eq!(d.settled().await.latest.unwrap().build, 54);
    assert_eq!(f.downloads(), 1);
    let (c, _events) = d.client().await;

    // Same build again: nothing to download.
    assert_eq!(
        force_check(&d, &c, Some(50)).await.latest.unwrap().build,
        54
    );
    assert_eq!(f.downloads(), 1);

    // GitHub only shows an older one now: keep ours.
    f.set_runs(&[(53, 5300)]);
    f.set_installer(5300, 2, &installer(4096, 2));
    assert_eq!(
        force_check(&d, &c, Some(50)).await.latest.unwrap().build,
        54
    );
    assert_eq!(f.downloads(), 1);

    // Newer builds land; only the newest two stay on disk.
    for (n, id) in [(56u64, 3u64), (58, 4)] {
        f.set_runs(&[(n, n * 100)]);
        f.set_installer(n * 100, id, &installer(4096, n as u8));
        let info = force_check(&d, &c, Some(54)).await;
        assert_eq!(info.latest.unwrap().build, n);
        assert!(info.available);
    }
    assert_eq!(f.downloads(), 3);
    assert_eq!(f.cached_builds(), ["56", "58"]);
    d.shutdown().await;

    // A restarted daemon picks the newest build up from disk, before (and
    // without) any check.
    let mut opts = f.options();
    opts.enabled = false;
    let d = Daemon::start(&f, opts).await;
    assert_eq!(d.updater.status().latest.unwrap().build, 58);
    let (c, _events) = d.client().await;
    let info = check(&c, Some(57), "", true).await;
    assert!(info.available);
    assert_eq!(info.error.as_deref(), Some(OFF_TEXT));
    d.shutdown().await;
}

#[tokio::test]
async fn failures_are_reported_and_keep_the_last_good_build() {
    let f = Fixture::new();
    f.set_runs(&[(54, 5400)]);
    f.set_installer(5400, 1, &installer(4096, 1));
    let d = Daemon::start(&f, f.options()).await;
    d.settled().await;
    let (c, _events) = d.client().await;

    // gh not logged in.
    f.write(
        "gh.fail",
        b"To get started with GitHub CLI, please run:  gh auth login\n",
    );
    let info = force_check(&d, &c, Some(50)).await;
    assert_eq!(
        info.error.as_deref(),
        Some("gh is not logged in on the server: run `gh auth login` there.")
    );
    assert_eq!(info.latest.as_ref().map(|l| l.build), Some(54));
    assert!(info.available, "the last good build is still offered");

    // Offline.
    f.write(
        "gh.fail",
        b"error connecting to api.github.com: dial tcp: lookup api.github.com: no such host\n",
    );
    let info = force_check(&d, &c, Some(50)).await;
    assert!(
        info.error
            .as_deref()
            .unwrap()
            .starts_with("GitHub is unreachable"),
        "{info:?}"
    );
    std::fs::remove_file(f.path().join("gh.fail")).unwrap();

    // No installer in any of the runs.
    f.set_runs(&[(60, 6000), (59, 5900)]);
    let info = force_check(&d, &c, Some(50)).await;
    assert!(
        info.error
            .as_deref()
            .unwrap()
            .contains("has a Windows installer"),
        "{info:?}"
    );

    // A download that isn't a Windows executable (a zipped artifact).
    f.set_installer(6000, 7, b"PK\x03\x04 a zip, not an exe");
    let info = force_check(&d, &c, Some(50)).await;
    assert!(
        info.error
            .as_deref()
            .unwrap()
            .contains("not a Windows executable"),
        "{info:?}"
    );
    // Back to normal: the error clears.
    f.set_installer(6000, 7, &installer(5000, 9));
    let info = force_check(&d, &c, Some(50)).await;
    assert_eq!(info.error, None);
    assert_eq!(info.latest.unwrap().build, 60);
    assert_eq!(f.cached_builds(), ["54", "60"]);
    d.shutdown().await;

    // No gh at all.
    let mut opts = f.options();
    opts.gh = Some(f.path().join("bin/no-such-gh"));
    let d = Daemon::start(&f, opts).await;
    let st = d.settled().await;
    assert!(st.error.unwrap().contains("Running gh"), "missing gh");
    d.shutdown().await;
}

/// Read pushed `UpdateInfo`s until `done` says stop.
async fn pushed_until(
    events: &mut Events,
    mut done: impl FnMut(&UpdateInfo) -> bool,
) -> Vec<UpdateInfo> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::UpdateInfo(i)))) => {
                let i = *i;
                let stop = done(&i);
                seen.push(i);
                if stop {
                    return seen;
                }
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("no matching UpdateInfo push; saw {seen:?}"),
        }
    }
}

#[tokio::test]
async fn clients_hear_about_checks_progress_and_new_builds() {
    let f = Fixture::new();
    f.set_runs(&[(54, 5400)]);
    f.set_installer(5400, 1, &installer(4096, 1));
    let d = Daemon::start(&f, f.options()).await;
    d.settled().await;

    let (watcher, mut events) = d.client().await;
    let (other, mut other_events) = d.client().await;
    // `watcher` said which build it runs; `other` never did.
    assert!(
        check(&watcher, Some(54), "", false)
            .await
            .available
            .eq(&false)
    );

    // A slow download of build 56, started by `other`.
    f.set_runs(&[(56, 5600)]);
    f.set_installer(5600, 2, &installer(3 * 1024 * 1024, 2));
    f.write("slow", b"0.5");
    let first = check(&other, Some(10), "", true).await;
    assert_eq!(first.progress, UpdateProgress::Checking);
    // A second force check while one runs doesn't start another.
    check(&other, Some(10), "", true).await;

    let seen = pushed_until(&mut events, |i| {
        i.available && i.progress == UpdateProgress::Idle
    })
    .await;
    assert!(
        seen.iter().any(|i| i.progress == UpdateProgress::Checking),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|i| matches!(
            i.progress,
            UpdateProgress::Fetching { build: 56, total, .. } if total == 3 * 1024 * 1024
        )),
        "{seen:?}"
    );
    let last = seen.last().unwrap();
    assert_eq!(last.latest.as_ref().unwrap().build, 56);
    assert_eq!(f.downloads(), 2, "one download for the two force checks");

    // `other` gets pushes too now (it sent CheckUpdate)...
    pushed_until(&mut other_events, |i| {
        i.latest.as_ref().is_some_and(|l| l.build == 56) && i.progress == UpdateProgress::Idle
    })
    .await;
    drop(other);
    // ...and a client that never asked gets none.
    let (_quiet, mut quiet_events) = d.client().await;
    f.set_runs(&[(57, 5700)]);
    f.set_installer(5700, 3, &installer(1000, 3));
    std::fs::remove_file(f.path().join("slow")).unwrap();
    d.updater.check_now();
    pushed_until(&mut events, |i| {
        i.latest.as_ref().is_some_and(|l| l.build == 57)
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                if let Some(ClientEvent::Server(ServerMsg::UpdateInfo(_))) =
                    quiet_events.recv().await
                {
                    return;
                }
            }
        })
        .await
        .is_err(),
        "no UpdateInfo before CheckUpdate"
    );
    d.shutdown().await;
}
