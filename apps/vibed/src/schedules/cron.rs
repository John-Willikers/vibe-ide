//! The Linux (unix) [`SchedulerBackend`]: the user's crontab.
//!
//! [`Cron::sync`] reads `crontab -l`, replaces only the text between the
//! Vibe markers ([`Markers`]) with one line per enabled schedule:
//!
//! ```text
//! # >>> vibe-ide schedules (managed, do not edit) >>>
//! 0 7 * * 1-5 /home/u/.vibe/bin/vibed schedule fire 3f2a9c01d4e7 # News digest
//! # <<< vibe-ide schedules <<<
//! ```
//!
//! and writes the result back with `crontab -`. Lines outside the block are
//! never touched (a last line without a newline gets one). With no enabled
//! schedule the block goes away. A daemon in another state dir than the
//! default `~/.vibe` (a development one) has its own block, named after
//! its state dir, and its lines pass `--state-dir`, so the two never
//! overwrite each other's.
//!
//! The `vibed` on the lines is `<state dir>/bin/vibed` (`~/.vibe/bin/vibed`,
//! where the GUI installs it) when it exists, not the running exe, so an
//! in-app update doesn't break them.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use vibe_proto::{ForeignSchedule, Schedule, SchedulerStatus};

use super::SchedulerBackend;

/// The default block's first line.
pub const BEGIN: &str = "# >>> vibe-ide schedules (managed, do not edit) >>>";
/// The default block's last line.
pub const END: &str = "# <<< vibe-ide schedules <<<";
/// Any Vibe block's first and last lines start so (whatever the state
/// dir); [`parse_entries`] skips them all.
const BEGIN_PREFIX: &str = "# >>> vibe-ide schedules";
const END_PREFIX: &str = "# <<< vibe-ide schedules";

/// `/etc/cron.d`, read for [`Cron::foreign_entries`] when readable.
const CRON_D: &str = "/etc/cron.d";

/// The marker lines of one daemon's block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Markers {
    pub begin: String,
    pub end: String,
}

impl Markers {
    /// The block of the daemon in `state_dir`: [`BEGIN`] / [`END`] for the
    /// default one (`None`), else with the dir in both lines.
    pub fn for_state_dir(state_dir: Option<&Path>) -> Self {
        match state_dir {
            None => Self {
                begin: BEGIN.into(),
                end: END.into(),
            },
            Some(dir) => {
                let dir = one_line(&dir.to_string_lossy());
                Self {
                    begin: format!("{BEGIN_PREFIX} {dir} (managed, do not edit) >>>"),
                    end: format!("{END_PREFIX} {dir} <<<"),
                }
            }
        }
    }
}

/// `text` on one line: control characters (newlines) as spaces.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// `text` for a crontab command: cron turns an unescaped `%` into a
/// newline (the rest becoming the command's stdin), so each gets a `\`.
fn escape_percent(text: &str) -> String {
    text.replace('%', "\\%")
}

/// `word` quoted for `/bin/sh` (cron runs the command through it) when it
/// needs it.
fn sh_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:,@=".contains(&b));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The block's lines (without the markers) for `schedules`: one per
/// enabled schedule, `<cron spec> <vibed> [--state-dir <dir>] schedule
/// fire <id> # <name>`. Empty when none is enabled.
pub fn block_lines(schedules: &[Schedule], vibed: &Path, state_dir: Option<&Path>) -> Vec<String> {
    let mut program = sh_quote(&vibed.to_string_lossy());
    if let Some(dir) = state_dir {
        program.push_str(" --state-dir ");
        program.push_str(&sh_quote(&dir.to_string_lossy()));
    }
    let program = escape_percent(&program);
    schedules
        .iter()
        .filter(|s| s.enabled && super::valid_id(&s.id) && s.cadence.validate().is_ok())
        .map(|s| {
            format!(
                "{} {program} schedule fire {} # {}",
                s.cadence.to_cron(),
                s.id,
                escape_percent(&one_line(&s.name))
            )
        })
        .collect()
}

/// `crontab` with the Vibe block of `markers` replaced by `lines` (removed
/// when `lines` is empty). An existing block is replaced where it is; a new
/// one goes at the end. Every other line is kept byte for byte (a last
/// line without a newline gets one before a new block). A begin marker
/// without its end marker (before the next begin marker) is dropped on its
/// own (and logged), so a broken block never eats the user's lines after
/// it.
pub fn splice(crontab: &str, markers: &Markers, lines: &[String]) -> String {
    let mut block = String::new();
    if !lines.is_empty() {
        block.push_str(&markers.begin);
        block.push('\n');
        for l in lines {
            block.push_str(l);
            block.push('\n');
        }
        block.push_str(&markers.end);
        block.push('\n');
    }
    let is = |line: &str, marker: &str| line.trim_end() == marker;

    // Lines with their line endings, so the rest is copied as it was.
    let all: Vec<&str> = crontab.split_inclusive('\n').collect();
    let mut out = String::with_capacity(crontab.len() + block.len());
    let mut placed = false;
    let mut i = 0;
    while i < all.len() {
        let line = all[i];
        if is(line, &markers.begin) {
            // The end marker, unless another begin marker comes first.
            let next = all[i + 1..]
                .iter()
                .position(|l| is(l, &markers.end) || is(l, &markers.begin))
                .map(|p| i + 1 + p);
            match next {
                Some(end) if is(all[end], &markers.end) => {
                    if !placed {
                        out.push_str(&block);
                        placed = true;
                    }
                    i = end + 1;
                }
                // No end marker before the next begin (or the end of the
                // table): drop this begin line alone.
                _ => {
                    eprintln!(
                        "vibed: schedules: dropping a crontab line {:?} that has no end marker",
                        markers.begin
                    );
                    i += 1;
                }
            }
            continue;
        }
        out.push_str(line);
        i += 1;
    }
    if !placed && !block.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block);
    }
    out
}

/// The crontab's jobs outside every Vibe block: not blank, not comments,
/// not `NAME=value` settings. `system` lines (`/etc/cron.d`) have a user
/// field after the time.
pub fn parse_entries(text: &str, source: &str, system: bool) -> Vec<ForeignSchedule> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with(BEGIN_PREFIX) {
            in_block = true;
            continue;
        }
        if line.starts_with(END_PREFIX) {
            in_block = false;
            continue;
        }
        if in_block || line.is_empty() || line.starts_with('#') || is_setting(line) {
            continue;
        }
        if let Some(entry) = parse_line(line, source, system) {
            out.push(entry);
        }
    }
    out
}

/// `NAME=value` (cron's environment settings), `NAME = value` too.
fn is_setting(line: &str) -> bool {
    let Some(eq) = line.find('=') else {
        return false;
    };
    let name = line[..eq].trim();
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

/// One job line: `@word [user] command` or five time fields, `[user]`,
/// then the command.
fn parse_line(line: &str, source: &str, system: bool) -> Option<ForeignSchedule> {
    let fields = if line.starts_with('@') { 1 } else { 5 };
    let mut rest = line;
    let mut when = Vec::with_capacity(fields);
    for _ in 0..fields {
        let (word, tail) = split_word(rest)?;
        when.push(word);
        rest = tail;
    }
    let user = if system {
        let (user, tail) = split_word(rest)?;
        rest = tail;
        Some(user.to_string())
    } else {
        None
    };
    let command = rest.trim();
    if command.is_empty() {
        return None;
    }
    Some(ForeignSchedule {
        when: when.join(" "),
        command: command.to_string(),
        source: source.to_string(),
        user,
    })
}

/// The first whitespace-separated word of `text` and what follows it.
fn split_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    Some((&text[..end], &text[end..]))
}

/// What keeps cron from firing the schedules: no `crontab` command
/// (`found`), or the service not running (`running`; `None`: unknown,
/// taken as fine).
pub fn problem(found: bool, running: Option<bool>) -> Option<String> {
    if !found {
        return Some(
            "the crontab command isn't installed, so schedules don't fire on their own \
             (install cron, e.g. `sudo apt install cron`)"
                .into(),
        );
    }
    (running == Some(false)).then(|| {
        "the cron service isn't running, so schedules don't fire on their own \
         (start it, e.g. `sudo systemctl enable --now cron`)"
            .into()
    })
}

/// Whether a cron daemon runs: `pgrep -x cron|crond`, else `systemctl
/// is-active cron|crond`; `None` when neither can tell.
pub fn cron_running() -> Option<bool> {
    let quiet = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .and_then(|s| s.code())
    };
    // pgrep: 0 found, 1 none found, else an error.
    let mut pgrep_says_none = false;
    for name in ["cron", "crond"] {
        match quiet("pgrep", &["-x", name]) {
            Some(0) => return Some(true),
            Some(1) => pgrep_says_none = true,
            _ => {}
        }
    }
    let mut systemd_answered = false;
    for unit in ["cron", "crond"] {
        match quiet("systemctl", &["is-active", "--quiet", unit]) {
            Some(0) => return Some(true),
            Some(_) => systemd_answered = true,
            None => {}
        }
    }
    (pgrep_says_none || systemd_answered).then_some(false)
}

/// The cron backend (see the module docs).
pub struct Cron {
    /// The `crontab` program (`crontab`, found on `PATH`).
    crontab: OsString,
    /// What the lines run.
    vibed: PathBuf,
    /// `Some` for a daemon outside the default state dir.
    state_dir: Option<PathBuf>,
    markers: Markers,
    /// `/etc/cron.d`, read for the foreign entries.
    cron_d: PathBuf,
    /// One sync at a time (read, splice, write).
    lock: Mutex<()>,
    /// Whether the cron service runs (`None`: can't tell).
    probe: Box<dyn Fn() -> Option<bool> + Send + Sync>,
}

impl Cron {
    /// The backend for the daemon in `state_dir` (`default`: it is the
    /// default `~/.vibe`). `running_vibed` is this process's `vibed`, used
    /// when `<state_dir>/bin/vibed` doesn't exist.
    pub fn new(state_dir: &Path, default: bool, running_vibed: PathBuf) -> Self {
        let stable = state_dir.join("bin").join("vibed");
        let vibed = if stable.is_file() {
            stable
        } else {
            running_vibed
        };
        let state_dir = (!default).then(|| state_dir.to_path_buf());
        Self {
            crontab: "crontab".into(),
            markers: Markers::for_state_dir(state_dir.as_deref()),
            vibed,
            state_dir,
            cron_d: PathBuf::from(CRON_D),
            lock: Mutex::new(()),
            probe: Box::new(cron_running),
        }
    }

    /// Use `program` for `crontab` (tests).
    pub fn with_crontab(mut self, program: impl Into<OsString>) -> Self {
        self.crontab = program.into();
        self
    }

    /// Read the foreign system entries from `dir` instead of `/etc/cron.d`
    /// (tests).
    pub fn with_cron_d(mut self, dir: PathBuf) -> Self {
        self.cron_d = dir;
        self
    }

    /// Use `probe` to tell whether the cron service runs (tests).
    pub fn with_probe(mut self, probe: impl Fn() -> Option<bool> + Send + Sync + 'static) -> Self {
        self.probe = Box::new(probe);
        self
    }

    /// Whether the `crontab` program is there: on `PATH`, or the file
    /// when it is a path.
    fn crontab_found(&self) -> bool {
        let program = self.crontab.to_string_lossy();
        let path = std::env::var_os("PATH").unwrap_or_default();
        vibe_core::agent_env::find_in_path(&program, &path).is_some_and(|p| p.is_file())
    }

    /// The `vibed` the lines run.
    pub fn vibed(&self) -> &Path {
        &self.vibed
    }

    /// `crontab -l`; empty when the user has no crontab yet. A crontab
    /// that isn't UTF-8 is an error, so a sync never rewrites its bytes.
    fn read(&self) -> Result<String, String> {
        let out = Command::new(&self.crontab)
            .arg("-l")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("running crontab -l: {e}"))?;
        if out.status.success() {
            return String::from_utf8(out.stdout)
                .map_err(|_| "crontab isn't UTF-8; not touching it".to_string());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.to_ascii_lowercase().contains("no crontab") {
            return Ok(String::new());
        }
        Err(format!("crontab -l failed: {}", err.trim()))
    }

    /// `crontab -` with `text`.
    fn write(&self, text: &str) -> Result<(), String> {
        let run = || -> io::Result<std::process::Output> {
            let mut child = Command::new(&self.crontab)
                .arg("-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes())?;
            }
            child.wait_with_output()
        };
        let out = run().map_err(|e| format!("running crontab -: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "crontab - failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

impl SchedulerBackend for Cron {
    fn name(&self) -> &'static str {
        "cron"
    }

    fn sync(&self, schedules: &[Schedule]) -> Result<(), String> {
        let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.read()?;
        let lines = block_lines(schedules, &self.vibed, self.state_dir.as_deref());
        let new = splice(&old, &self.markers, &lines);
        if new == old {
            return Ok(());
        }
        self.write(&new)
    }

    fn foreign_entries(&self) -> Vec<ForeignSchedule> {
        let mut out = match self.read() {
            Ok(text) => parse_entries(&text, "crontab", false),
            Err(e) => {
                eprintln!("vibed: schedules: {e}");
                Vec::new()
            }
        };
        let Ok(dir) = std::fs::read_dir(&self.cron_d) else {
            return out;
        };
        let mut files: Vec<PathBuf> = dir
            .flatten()
            .filter(|e| {
                // cron skips names with dots (`*.dpkg-old`) and backups.
                let name = e.file_name();
                let name = name.to_string_lossy();
                !name.contains('.') && !name.ends_with('~')
            })
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        for path in files {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.extend(parse_entries(&text, &path.to_string_lossy(), true));
            }
        }
        out
    }

    fn status(&self) -> SchedulerStatus {
        let found = self.crontab_found();
        let running = if found { (self.probe)() } else { None };
        SchedulerStatus {
            backend: self.name().into(),
            problem: problem(found, running),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{Cadence, Job, TimeOfDay, Weekday};

    fn schedule(id: &str, name: &str, enabled: bool, cadence: Cadence) -> Schedule {
        Schedule {
            id: id.into(),
            name: name.into(),
            enabled,
            cadence,
            job: Job::Shell {
                command: "true".into(),
                cwd: None,
            },
            project_id: None,
            created_at: 0,
            timeout_secs: 0,
            notify: true,
        }
    }

    fn weekdays() -> Cadence {
        Cadence::Weekly {
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            at: TimeOfDay::new(7, 0),
        }
    }

    fn default_markers() -> Markers {
        Markers::for_state_dir(None)
    }

    const VIBED: &str = "/home/u/.vibe/bin/vibed";

    fn lines(schedules: &[Schedule]) -> Vec<String> {
        block_lines(schedules, Path::new(VIBED), None)
    }

    #[test]
    fn status_problems_say_why_nothing_fires() {
        assert!(
            problem(false, None)
                .unwrap()
                .contains("crontab command isn't installed")
        );
        assert!(
            problem(true, Some(false))
                .unwrap()
                .contains("cron service isn't running")
        );
        assert_eq!(problem(true, Some(true)), None);
        assert_eq!(problem(true, None), None);
    }

    #[test]
    fn status_checks_the_crontab_program_and_the_service() {
        let dir = tempfile::TempDir::new().unwrap();
        let cron = |crontab: &Path, running: Option<bool>| {
            Cron::new(dir.path(), false, PathBuf::from("/x/vibed"))
                .with_crontab(crontab)
                .with_probe(move || running)
        };
        let missing = dir.path().join("no-crontab");
        let s = cron(&missing, Some(true)).status();
        assert_eq!(s.backend, "cron");
        assert!(s.problem.unwrap().contains("isn't installed"));
        let fake = dir.path().join("crontab");
        std::fs::write(&fake, "").unwrap();
        assert!(
            cron(&fake, Some(false))
                .status()
                .problem
                .unwrap()
                .contains("isn't running")
        );
        assert_eq!(cron(&fake, Some(true)).status().problem, None);
    }

    #[test]
    fn a_crontab_that_isnt_utf8_is_never_rewritten() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::TempDir::new().unwrap();
        let table = dir.path().join("table");
        let original = b"0 1 * * * echo caf\xe9\n".to_vec();
        std::fs::write(&table, &original).unwrap();
        let fake = dir.path().join("crontab");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$1\" in -l) cat '{t}' ;; -) cat > '{t}' ;; esac\n",
                t = table.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cron = Cron::new(dir.path(), true, PathBuf::from("/x/vibed")).with_crontab(&fake);
        let err = cron
            .sync(&[schedule("abc", "News", true, weekdays())])
            .unwrap_err();
        assert!(err.contains("isn't UTF-8"), "{err}");
        assert_eq!(std::fs::read(&table).unwrap(), original);
    }

    #[test]
    fn a_second_begin_marker_orphans_the_first() {
        let crontab = format!("{BEGIN}\n0 1 * * * mine\n{BEGIN}\n0 0 * * * old\n{END}\n");
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        assert_eq!(
            splice(&crontab, &default_markers(), &l),
            format!("0 1 * * * mine\n{}", splice("", &default_markers(), &l))
        );
        assert_eq!(
            splice(&crontab, &default_markers(), &[]),
            "0 1 * * * mine\n"
        );
    }

    #[test]
    fn lines_are_cron_spec_vibed_fire_id_and_name() {
        let l = lines(&[
            schedule("abc", "News digest", true, weekdays()),
            schedule("off", "Off", false, Cadence::EveryHours(1)),
            schedule("m5", "Ping", true, Cadence::EveryMinutes(5)),
        ]);
        assert_eq!(
            l,
            vec![
                "0 7 * * 1-5 /home/u/.vibe/bin/vibed schedule fire abc # News digest".to_string(),
                "*/5 * * * * /home/u/.vibe/bin/vibed schedule fire m5 # Ping".to_string(),
            ]
        );
    }

    #[test]
    fn lines_quote_paths_pass_the_state_dir_and_escape_percent() {
        let l = block_lines(
            &[schedule("a", "50% done\nnow", true, Cadence::EveryHours(2))],
            Path::new("/home/u/my apps/vibed"),
            Some(Path::new("/home/u/.vibe-dev")),
        );
        assert_eq!(
            l,
            vec![
                "0 */2 * * * '/home/u/my apps/vibed' --state-dir /home/u/.vibe-dev \
                 schedule fire a # 50\\% done now"
                    .to_string()
            ]
        );
    }

    #[test]
    fn empty_crontab_gets_just_the_block() {
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        let out = splice("", &default_markers(), &l);
        assert_eq!(
            out,
            format!(
                "{BEGIN}\n0 7 * * 1-5 /home/u/.vibe/bin/vibed schedule fire abc # News\n{END}\n"
            )
        );
        // Nothing enabled and nothing there: still nothing.
        assert_eq!(splice("", &default_markers(), &[]), "");
    }

    #[test]
    fn user_lines_are_kept_byte_for_byte() {
        let user = "# my jobs\r\nMAILTO=me@example.com\n\n  15 3 * * *   /usr/bin/backup  --all \t\n@reboot ~/start.sh\n";
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        let out = splice(user, &default_markers(), &l);
        assert!(out.starts_with(user), "{out:?}");
        assert_eq!(&out[user.len()..], splice("", &default_markers(), &l));
        // Removing the block again gives the user's text back exactly.
        assert_eq!(splice(&out, &default_markers(), &[]), user);
    }

    #[test]
    fn a_last_line_without_newline_gets_one_before_the_block() {
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        let out = splice("0 1 * * * a", &default_markers(), &l);
        assert!(out.starts_with("0 1 * * * a\n# >>> vibe-ide"), "{out:?}");
    }

    #[test]
    fn an_existing_block_is_replaced_in_place() {
        let before = "0 1 * * * first\n";
        let after = "0 2 * * * last\n";
        let old_block = format!("{BEGIN}\n0 0 * * * old schedule fire x # Old\n{END}\n");
        let crontab = format!("{before}{old_block}{after}");
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        let out = splice(&crontab, &default_markers(), &l);
        assert_eq!(
            out,
            format!("{before}{}{after}", splice("", &default_markers(), &l))
        );
        assert!(!out.contains("fire x"));
        // Unchanged schedules: the same text, so sync writes nothing.
        assert_eq!(splice(&out, &default_markers(), &l), out);
    }

    #[test]
    fn all_disabled_removes_the_block() {
        let crontab = format!("0 1 * * * first\n{BEGIN}\n0 0 * * * x\n{END}\n0 2 * * * last\n");
        let l = lines(&[schedule("abc", "News", false, weekdays())]);
        assert!(l.is_empty());
        assert_eq!(
            splice(&crontab, &default_markers(), &l),
            "0 1 * * * first\n0 2 * * * last\n"
        );
    }

    #[test]
    fn a_begin_marker_without_end_never_eats_user_lines() {
        let crontab = format!("{BEGIN}\n0 1 * * * mine\n");
        assert_eq!(
            splice(&crontab, &default_markers(), &[]),
            "0 1 * * * mine\n"
        );
    }

    #[test]
    fn another_state_dirs_block_is_left_alone() {
        let dev = Markers::for_state_dir(Some(Path::new("/home/u/.vibe-dev")));
        assert_ne!(dev, default_markers());
        let crontab = format!("{}\n0 0 * * * dev\n{}\n", dev.begin, dev.end);
        let l = lines(&[schedule("abc", "News", true, weekdays())]);
        let out = splice(&crontab, &default_markers(), &l);
        assert!(out.starts_with(&crontab));
        assert_eq!(splice(&out, &default_markers(), &[]), crontab);
    }

    #[test]
    fn foreign_entries_skip_vibe_blocks_comments_and_settings() {
        let dev = Markers::for_state_dir(Some(Path::new("/d")));
        let text = format!(
            "SHELL=/bin/bash\n# comment\n\n15 3 * * * /usr/bin/backup --all\n\
             {BEGIN}\n0 7 * * * vibed schedule fire a # A\n{END}\n\
             {}\n0 8 * * * vibed schedule fire b # B\n{}\n\
             @reboot   ~/start.sh\nbroken\n",
            dev.begin, dev.end
        );
        let e = parse_entries(&text, "crontab", false);
        assert_eq!(
            e,
            vec![
                ForeignSchedule {
                    when: "15 3 * * *".into(),
                    command: "/usr/bin/backup --all".into(),
                    source: "crontab".into(),
                    user: None,
                },
                ForeignSchedule {
                    when: "@reboot".into(),
                    command: "~/start.sh".into(),
                    source: "crontab".into(),
                    user: None,
                },
            ]
        );
        let sys = parse_entries(
            "PATH=/usr/bin\n*/10 * * * * root /usr/lib/sysstat/sa1 1 1\n",
            "/etc/cron.d/sysstat",
            true,
        );
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0].user.as_deref(), Some("root"));
        assert_eq!(sys[0].command, "/usr/lib/sysstat/sa1 1 1");
    }
}
