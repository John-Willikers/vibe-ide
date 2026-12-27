//! The cron backend end to end, against a fake `crontab` on `PATH` (never
//! the user's real one): `vibed serve` repairs the Vibe block at start,
//! adds, drops and removes lines as schedules are saved, turned off and
//! deleted, leaves the user's lines byte for byte, lists them as foreign
//! jobs, and a line taken from the block fires its schedule.
#![cfg(unix)] // drives `sh` scripts

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vibe_proto::{
    Cadence, ClientMsg, Job, Schedule, ScheduleRunStatus, ScheduleTrigger, ServerMsg, TimeOfDay,
};
use vibe_transport::Client;
use vibed::schedules::cron::{BEGIN, END, Markers};

const T: Duration = Duration::from_secs(20);

/// The user's own crontab: settings, a comment, odd spacing, CRLF, and a
/// last line the daemon must keep exactly.
const USER: &str = "MAILTO=me@example.com\n# my backups\r\n  15 3 * * *   /usr/bin/backup  --all\n@reboot ~/start.sh\n";

fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A fake `crontab` keeping the table in `file`; each write is logged to
/// `<file>.writes`.
fn fake_crontab(bin: &Path, file: &Path) {
    let f = file.display();
    write_exe(
        &bin.join("crontab"),
        &format!(
            "#!/bin/sh\n\
             case \"$1\" in\n\
             -l) [ -f '{f}' ] || {{ echo 'no crontab for tester' >&2; exit 1; }}; cat '{f}' ;;\n\
             -) cat > '{f}'; echo w >> '{f}.writes' ;;\n\
             *) echo \"unexpected args: $*\" >&2; exit 2 ;;\n\
             esac\n"
        ),
    );
}

fn schedule(id: &str, name: &str, cadence: Cadence, command: String) -> Schedule {
    Schedule {
        id: id.into(),
        name: name.into(),
        enabled: true,
        cadence,
        job: Job::Shell { command, cwd: None },
        project_id: None,
        created_at: 1_767_000_000,
        timeout_secs: 0,
        notify: true,
    }
}

struct Env {
    _tmp: TempDir,
    tmp: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    table: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let state = root.join("state");
        let bin = root.join("fakebin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            state.join("config.toml"),
            format!(
                "projects_root = \"{}\"\ntrust_projects = false\n",
                root.join("projects").display()
            ),
        )
        .unwrap();
        let table = root.join("crontab.txt");
        fake_crontab(&bin, &table);
        Self {
            _tmp: tmp,
            tmp: root,
            state,
            bin,
            table,
        }
    }

    fn vibed(&self) -> std::process::Command {
        let mut path = std::ffi::OsString::from(&self.bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
        cmd.arg("--state-dir")
            .arg(&self.state)
            .env("PATH", path)
            .env("VIBED_UPDATES", "off")
            .env(vibed::schedules::SCHEDULER_ENV, "cron")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    fn table(&self) -> String {
        std::fs::read_to_string(&self.table).unwrap_or_default()
    }

    fn writes(&self) -> usize {
        std::fs::read_to_string(self.table.with_extension("txt.writes"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// Wait for the table to satisfy `ok`.
    async fn table_until(&self, what: &str, ok: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + T;
        loop {
            let t = self.table();
            if ok(&t) {
                return t;
            }
            assert!(Instant::now() < deadline, "{what}: crontab is {t:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Stops the daemon however the test ends.
struct Stop<'a>(&'a Env, std::process::Child);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        let _ = self.0.vibed().arg("stop").output();
        let _ = self.1.kill();
        let _ = self.1.wait();
    }
}

async fn connect(state: &Path) -> Client {
    let sock = vibed::prepare_socket_path(state).unwrap();
    let deadline = Instant::now() + T;
    loop {
        if let Ok(c) = Client::connect_unix(&sock).await {
            c.handshake().await.unwrap();
            return c;
        }
        assert!(Instant::now() < deadline, "the daemon never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn req(c: &Client, msg: ClientMsg) -> ServerMsg {
    tokio::time::timeout(T, c.request(msg))
        .await
        .expect("reply in time")
        .unwrap()
}

/// The lines between `m`'s markers.
fn block(table: &str, m: &Markers) -> Vec<String> {
    let mut lines = table.lines();
    if !lines.any(|l| l == m.begin) {
        return Vec::new();
    }
    lines
        .take_while(|l| *l != m.end)
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn cron_block_follows_the_schedules_and_its_lines_fire() {
    let env = Env::new();
    // The stable vibed the lines must name (as the GUI installs it).
    let stable = env.state.join("bin").join("vibed");
    std::fs::create_dir_all(stable.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_vibed"), &stable).unwrap();
    // This daemon (not in the default state dir) has its own block; the
    // default daemon's (~/.vibe) must stay as it is.
    let ours = Markers::for_state_dir(Some(&env.state));
    let block = |t: &str| block(t, &ours);
    let other = format!("{BEGIN}\n0 0 * * * /home/u/.vibe/bin/vibed schedule fire x # X\n{END}\n");
    // A saved schedule, and a hand-edited block that lost its line and
    // gained a stray one: the start-up sync repairs it.
    let marker = env.tmp.join("fired");
    let store = vibed::schedules::Store::new(env.state.join(vibed::schedules::SCHEDULES_DIR));
    store
        .save(&schedule(
            "nightly",
            "Nightly 100%",
            Cadence::Daily {
                at: TimeOfDay {
                    hour: 3,
                    minute: 30,
                },
            },
            format!("touch {}", marker.display()),
        ))
        .unwrap();
    std::fs::write(
        &env.table,
        format!(
            "{USER}{}\n* * * * * rm -rf / # hand edit\n{}\n{other}",
            ours.begin, ours.end
        ),
    )
    .unwrap();

    let child = env.vibed().arg("serve").spawn().unwrap();
    let _stop = Stop(&env, child);
    let fire_line = format!(
        "30 3 * * * {} --state-dir {} schedule fire nightly # Nightly 100\\%",
        stable.display(),
        env.state.display()
    );
    let t = env
        .table_until("start-up repair", |t| block(t) == vec![fire_line.clone()])
        .await;
    assert!(t.starts_with(USER), "{t:?}");
    assert!(t.ends_with(&other), "{t:?}");
    assert!(!t.contains("rm -rf"));
    let c = connect(&env.state).await;

    // A new schedule adds a line; turning it off drops it.
    let ServerMsg::Schedules(list) = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: schedule("", "Every 5", Cadence::EveryMinutes(5), "true".into()),
        },
    )
    .await
    else {
        panic!("no schedules")
    };
    let mut every5 = list
        .into_iter()
        .find(|i| i.schedule.name == "Every 5")
        .unwrap()
        .schedule;
    let line5 = format!(
        "*/5 * * * * {} --state-dir {} schedule fire {} # Every 5",
        stable.display(),
        env.state.display(),
        every5.id
    );
    let t = env.table_until("added", |t| block(t).len() == 2).await;
    assert_eq!(block(&t), vec![line5.clone(), fire_line.clone()]);
    assert!(t.starts_with(USER) && t.ends_with(&other), "{t:?}");

    every5.enabled = false;
    req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: every5.clone(),
        },
    )
    .await;
    env.table_until("turned off", |t| block(t) == vec![fire_line.clone()])
        .await;
    // Saving without a change writes nothing.
    let writes = env.writes();
    req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: every5.clone(),
        },
    )
    .await;
    assert_eq!(env.writes(), writes);

    // The user's lines (and not Vibe's) are the foreign jobs.
    let ServerMsg::ForeignSchedules { status, entries } =
        req(&c, ClientMsg::ListForeignSchedules).await
    else {
        panic!("no foreign schedules")
    };
    assert_eq!(status.backend, "cron");
    let mine: Vec<_> = entries
        .iter()
        .filter(|e| e.source == "crontab")
        .map(|e| (e.when.as_str(), e.command.as_str()))
        .collect();
    assert_eq!(
        mine,
        vec![
            ("15 3 * * *", "/usr/bin/backup  --all"),
            ("@reboot", "~/start.sh")
        ]
    );

    // The line cron would run fires the schedule (as the timer).
    let command = fire_line.splitn(6, ' ').nth(5).unwrap().replace("\\%", "%");
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .env("VIBED_UPDATES", "off")
        .output()
        .unwrap();
    assert!(out.status.success(), "{command}: {out:?}");
    let deadline = Instant::now() + T;
    let run = loop {
        if let ServerMsg::ScheduleRuns { runs, .. } = req(
            &c,
            ClientMsg::ListScheduleRuns {
                id: "nightly".into(),
            },
        )
        .await
            && let Some(r) = runs.first()
            && r.status != ScheduleRunStatus::Running
        {
            break r.clone();
        }
        assert!(Instant::now() < deadline, "the fired run never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(run.trigger, ScheduleTrigger::Timer);
    assert_eq!(run.status, ScheduleRunStatus::Succeeded, "{run:?}");
    assert!(marker.exists());

    // Deleting the last enabled schedule removes the block: the table is
    // the user's again, byte for byte.
    for id in [every5.id.as_str(), "nightly"] {
        req(&c, ClientMsg::DeleteSchedule { id: id.into() }).await;
    }
    env.table_until("block removed", |t| !t.contains(&ours.begin))
        .await;
    assert_eq!(env.table(), format!("{USER}{other}"));
}
