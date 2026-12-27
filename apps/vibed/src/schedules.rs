//! Schedules: recurring jobs on the daemon host (the Schedules tab).
//!
//! The daemon owns every schedule and every run of one:
//!
//! - **Store** ([`Store`]): `<state>/schedules/<id>.toml` per schedule, and
//!   its runs as `<state>/schedules/runs/<id>/<run id>.json`, the last
//!   [`KEEP_RUNS`] kept.
//! - **Firing**: the OS scheduler (cron, Task Scheduler: other modules)
//!   runs `vibed schedule fire <id>`, which connects to the daemon
//!   (starting it if needed) and sends `RunScheduleNow`; the GUI's "Run
//!   now" sends the same request. So every run happens here, and is pushed
//!   live to the connected clients.

use std::io;
use std::path::{Path, PathBuf};

use vibe_proto::{Job, Schedule, ScheduleRun};

/// `<state>/schedules`.
pub const SCHEDULES_DIR: &str = "schedules";
/// `<state>/schedules/runs`.
const RUNS_DIR: &str = "runs";
/// Runs kept per schedule; older ones are deleted.
pub const KEEP_RUNS: usize = 50;
/// Longest prompt or command accepted.
const MAX_JOB_TEXT: usize = 64 * 1024;
/// Longest schedule name.
const MAX_NAME: usize = 200;

/// Whether `id` can name a schedule: 1-64 lowercase ASCII letters, digits
/// and `-` (it goes into file names and onto crontab lines unquoted).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A fresh schedule id: 12 hex digits.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Why `s` can't be saved, if it can't (the id is checked separately).
pub fn validate(s: &Schedule) -> Result<(), String> {
    let name = s.name.trim();
    if name.is_empty() {
        return Err("the schedule needs a name".into());
    }
    if name.len() > MAX_NAME {
        return Err(format!("the name is over {MAX_NAME} characters"));
    }
    s.cadence.validate()?;
    let text = match &s.job {
        Job::Shell { command, cwd } => {
            if let Some(cwd) = cwd
                && !cwd.trim().is_empty()
                && !Path::new(cwd.trim()).is_absolute()
            {
                return Err(format!("the folder {cwd} is not an absolute path"));
            }
            command
        }
        Job::ClaudePrompt { prompt } => prompt,
    };
    if text.trim().is_empty() {
        return Err(match s.job {
            Job::Shell { .. } => "the job has no command".into(),
            Job::ClaudePrompt { .. } => "the job has no prompt".into(),
        });
    }
    if text.len() > MAX_JOB_TEXT {
        return Err(format!("the job is over {} KB", MAX_JOB_TEXT / 1024));
    }
    Ok(())
}

/// Schedules and their runs on disk (see the module docs).
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store in `dir` (`<state>/schedules`); created on first save.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.toml"))
    }

    fn runs_dir(&self, id: &str) -> PathBuf {
        self.dir.join(RUNS_DIR).join(id)
    }

    /// Every readable schedule, by name (then id). Unreadable files are
    /// skipped (and logged).
    pub fn list(&self) -> Vec<Schedule> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut list: Vec<Schedule> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let id = name.to_str()?.strip_suffix(".toml")?;
                if !valid_id(id) {
                    return None;
                }
                match self.get(id) {
                    Ok(s) => s,
                    Err(err) => {
                        eprintln!("vibed: schedule {id}: {err}");
                        None
                    }
                }
            })
            .collect();
        list.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
        list
    }

    /// The schedule `id`, `None` if there is none.
    pub fn get(&self, id: &str) -> io::Result<Option<Schedule>> {
        if !valid_id(id) {
            return Ok(None);
        }
        let text = match std::fs::read_to_string(self.file(id)) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut s: Schedule = toml::from_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        // The file name is the id.
        s.id = id.to_string();
        Ok(Some(s))
    }

    /// Write `s` (its id must be valid) as `<id>.toml`, atomically.
    pub fn save(&self, s: &Schedule) -> io::Result<()> {
        if !valid_id(&s.id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{:?} is not a schedule id", s.id),
            ));
        }
        let text = toml::to_string(s)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_atomic(&self.dir, &self.file(&s.id), text.as_bytes())
    }

    /// Delete the schedule and its runs. `false` if there was no such
    /// schedule.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        if !valid_id(id) {
            return Ok(false);
        }
        let existed = match std::fs::remove_file(self.file(id)) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        match std::fs::remove_dir_all(self.runs_dir(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(existed)
    }

    /// The schedule's kept runs, newest first (unreadable ones skipped).
    pub fn runs(&self, id: &str) -> Vec<ScheduleRun> {
        let mut runs: Vec<ScheduleRun> = self
            .run_files(id)
            .into_iter()
            .rev()
            .filter_map(|(_, path)| {
                let bytes = std::fs::read(&path).ok()?;
                serde_json::from_slice(&bytes).ok()
            })
            .collect();
        runs.sort_by(|a, b| b.id.cmp(&a.id));
        runs
    }

    /// The schedule's newest run, if any.
    pub fn last_run(&self, id: &str) -> Option<ScheduleRun> {
        self.run_files(id).into_iter().rev().find_map(|(_, path)| {
            let bytes = std::fs::read(&path).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
    }

    /// `(run id, path)` of the schedule's run files, oldest first.
    fn run_files(&self, id: &str) -> Vec<(String, PathBuf)> {
        if !valid_id(id) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(self.runs_dir(id)) else {
            return Vec::new();
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let run = name.to_str()?.strip_suffix(".json")?.to_string();
                Some((run, e.path()))
            })
            .collect();
        files.sort();
        files
    }

    /// A run id for the schedule that sorts after all its others: the
    /// unix time in milliseconds, zero-padded to 16 digits (bumped past
    /// the newest existing one).
    pub fn new_run_id(&self, id: &str, now_ms: u64) -> String {
        let newest = self
            .run_files(id)
            .last()
            .and_then(|(run, _)| run.parse::<u64>().ok());
        let ms = match newest {
            Some(n) if n >= now_ms => n + 1,
            _ => now_ms,
        };
        format!("{ms:016}")
    }

    /// Write `run` (replacing an earlier write of it), atomically.
    pub fn save_run(&self, run: &ScheduleRun) -> io::Result<()> {
        if !valid_id(&run.schedule_id) || !run.id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bad schedule or run id",
            ));
        }
        let dir = self.runs_dir(&run.schedule_id);
        let bytes = serde_json::to_vec(run)?;
        write_atomic(&dir, &dir.join(format!("{}.json", run.id)), &bytes)
    }

    /// Delete all but the newest `keep` runs of the schedule.
    pub fn prune_runs(&self, id: &str, keep: usize) {
        let files = self.run_files(id);
        let extra = files.len().saturating_sub(keep);
        for (_, path) in &files[..extra] {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Schedule ids that have a runs folder (for the startup sweep).
    pub fn ids_with_runs(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.dir.join(RUNS_DIR)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|id| valid_id(id))
            .collect()
    }
}

/// Write `bytes` to a temp file in `dir` (created if needed) and rename it
/// over `target`.
fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist(target).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{Cadence, ScheduleRunStatus, ScheduleTrigger, TimeOfDay, Weekday};

    fn schedule(id: &str, name: &str) -> Schedule {
        Schedule {
            id: id.into(),
            name: name.into(),
            enabled: true,
            cadence: Cadence::Weekly {
                days: vec![Weekday::Mon, Weekday::Fri],
                at: TimeOfDay::new(7, 30),
            },
            job: Job::Shell {
                command: "echo hi".into(),
                cwd: None,
            },
            project_id: None,
            created_at: 1_767_000_000,
            timeout_secs: 0,
        }
    }

    fn run(schedule_id: &str, id: &str) -> ScheduleRun {
        ScheduleRun {
            id: id.into(),
            schedule_id: schedule_id.into(),
            trigger: ScheduleTrigger::Manual,
            started: 1,
            finished: Some(2),
            status: ScheduleRunStatus::Succeeded,
            output: format!("run {id}\n"),
            exit_code: Some(0),
        }
    }

    #[test]
    fn ids_are_safe_on_a_crontab_line() {
        assert!(valid_id("a1b2-c3"));
        assert!(valid_id(&new_id()));
        assert_eq!(new_id().len(), 12);
        for bad in ["", "A1", "a b", "a;rm", "../x", "a/b", &"a".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn every_cadence_and_job_round_trips_through_toml() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        let cadences = [
            Cadence::EveryMinutes(5),
            Cadence::EveryHours(2),
            Cadence::Daily {
                at: TimeOfDay::new(0, 0),
            },
            Cadence::Weekly {
                days: vec![Weekday::Sat],
                at: TimeOfDay::new(23, 59),
            },
            Cadence::Monthly {
                day: 31,
                at: TimeOfDay::new(12, 0),
            },
        ];
        let jobs = [
            Job::Shell {
                command: "make \"backup\"\nexit 0".into(),
                cwd: Some("/srv".into()),
            },
            Job::Shell {
                command: "ls".into(),
                cwd: None,
            },
            Job::ClaudePrompt {
                prompt: "Summarize today's news.\nKeep it short.".into(),
            },
        ];
        for (i, cadence) in cadences.iter().enumerate() {
            for (j, job) in jobs.iter().enumerate() {
                let s = Schedule {
                    id: format!("s{i}-{j}"),
                    cadence: cadence.clone(),
                    job: job.clone(),
                    project_id: (j == 0).then(|| "proj".into()),
                    timeout_secs: 60,
                    ..schedule("x", "Name")
                };
                store.save(&s).unwrap();
                assert_eq!(store.get(&s.id).unwrap(), Some(s));
            }
        }
        assert_eq!(store.list().len(), cadences.len() * jobs.len());
    }

    #[test]
    fn list_sorts_by_name_and_skips_broken_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("schedules");
        let store = Store::new(dir.clone());
        assert!(store.list().is_empty());
        store.save(&schedule("bbb", "zebra")).unwrap();
        store.save(&schedule("aaa", "Apple")).unwrap();
        std::fs::write(dir.join("broken.toml"), "not = [toml").unwrap();
        std::fs::write(dir.join("BAD.toml"), "").unwrap();
        let names: Vec<String> = store.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["Apple", "zebra"]);
        assert!(store.get("broken").is_err());
        assert_eq!(store.get("nope").unwrap(), None);
        assert_eq!(store.get("../x").unwrap(), None);
    }

    #[test]
    fn delete_removes_the_schedule_and_its_runs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        store.save(&schedule("aaa", "A")).unwrap();
        store.save_run(&run("aaa", "0000000000000001")).unwrap();
        assert_eq!(store.ids_with_runs(), ["aaa"]);
        assert!(store.delete("aaa").unwrap());
        assert!(!store.delete("aaa").unwrap());
        assert!(store.runs("aaa").is_empty());
        assert!(store.ids_with_runs().is_empty());
    }

    #[test]
    fn runs_come_newest_first_and_prune_keeps_the_newest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("schedules"));
        let mut ids = Vec::new();
        for i in 0..7u64 {
            // Same millisecond every time: the ids still go up.
            let id = store.new_run_id("aaa", 1_000);
            assert_eq!(id, format!("{:016}", 1_000 + i));
            store.save_run(&run("aaa", &id)).unwrap();
            ids.push(id);
        }
        let got: Vec<String> = store.runs("aaa").into_iter().map(|r| r.id).collect();
        let mut want = ids.clone();
        want.reverse();
        assert_eq!(got, want);
        assert_eq!(store.last_run("aaa").unwrap().id, ids[6]);

        store.prune_runs("aaa", 3);
        let got: Vec<String> = store.runs("aaa").into_iter().map(|r| r.id).collect();
        assert_eq!(got, [ids[6].clone(), ids[5].clone(), ids[4].clone()]);
        // A later clock wins over the bump.
        assert_eq!(store.new_run_id("aaa", 5_000), format!("{:016}", 5_000));
        assert!(store.save_run(&run("aaa", "../../x")).is_err());
    }

    #[test]
    fn validate_checks_name_cadence_and_job() {
        assert_eq!(validate(&schedule("a", "Backup")), Ok(()));
        assert!(validate(&schedule("a", "  ")).is_err());
        let mut s = schedule("a", "x");
        s.cadence = Cadence::EveryMinutes(0);
        assert!(validate(&s).is_err());
        s = schedule("a", "x");
        s.job = Job::Shell {
            command: " ".into(),
            cwd: None,
        };
        assert!(validate(&s).unwrap_err().contains("command"));
        s.job = Job::Shell {
            command: "ls".into(),
            cwd: Some("relative/dir".into()),
        };
        assert!(validate(&s).unwrap_err().contains("absolute"));
        s.job = Job::ClaudePrompt { prompt: "".into() };
        assert!(validate(&s).unwrap_err().contains("prompt"));
    }
}
