//! The Windows [`SchedulerBackend`]: Task Scheduler, a `\Vibe\` folder.
//!
//! Each enabled schedule is the task `\Vibe\<id>`, registered from the
//! task XML of [`task_xml`] with `schtasks /Create /XML <file> /TN
//! \Vibe\<id> /F`. The task:
//!
//! - runs `<state dir>\bin\vibed.exe schedule fire <id>` (the running exe
//!   when that doesn't exist, as cron's lines do), through `conhost.exe
//!   --headless` so no console window flashes up (`vibed.exe` is a console
//!   program, and an interactive task gets a visible console);
//! - runs as the current user, only when they are logged on
//!   (`InteractiveToken`: no stored password);
//! - has `StartWhenAvailable`, so a run missed while the PC slept fires on
//!   wake, and runs on battery too.
//!
//! [`Cadence`] maps onto calendar triggers with cron's meaning (see
//! [`triggers`]). A daemon in another state dir than the default `~/.vibe`
//! (a development one) uses its own sub-folder, `\Vibe\dev-<hash>\`, and
//! its tasks pass `--state-dir`, so the two never prune each other's.
//!
//! The XML generation is plain text work, compiled and unit-tested on every
//! platform; only [`os_backend`](super::os_backend) picks this backend, on
//! Windows.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use jiff::civil::DateTime;
use vibe_proto::{Cadence, ForeignSchedule, Schedule, SchedulerStatus, Weekday};

use super::SchedulerBackend;

/// The default daemon's task folder.
pub const FOLDER: &str = "\\Vibe\\";

/// The task folder of the daemon in `state_dir`: [`FOLDER`] for the
/// default one (`None`), else `\Vibe\dev-<8 hex digits of the dir's
/// sha256>\`.
pub fn folder_for_state_dir(state_dir: Option<&Path>) -> String {
    use sha2::Digest as _;
    match state_dir {
        None => FOLDER.into(),
        Some(dir) => {
            let hash = sha2::Sha256::digest(dir.to_string_lossy().as_bytes());
            let hex: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
            format!("{FOLDER}dev-{hex}\\")
        }
    }
}

/// What a task runs: the `Exec` action's `Command` and `Arguments`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub command: String,
    pub arguments: String,
}

/// The program that runs a console program with no window: Task Scheduler
/// expands the variable.
const CONHOST: &str = "%SystemRoot%\\System32\\conhost.exe";

/// The action firing schedule `id`: `conhost.exe --headless <vibed>
/// [--state-dir <dir>] schedule fire <id>`.
pub fn action(vibed: &Path, state_dir: Option<&Path>, id: &str) -> Action {
    let mut args = vec![
        "--headless".to_string(),
        win_quote(&vibed.to_string_lossy()),
    ];
    if let Some(dir) = state_dir {
        args.push("--state-dir".into());
        args.push(win_quote(&dir.to_string_lossy()));
    }
    args.extend(["schedule".into(), "fire".into(), win_quote(id)]);
    Action {
        command: CONHOST.into(),
        arguments: args.join(" "),
    }
}

/// `arg` quoted for a Windows command line (the MSVC rules
/// `CommandLineToArgvW` follows) when it needs it.
pub fn win_quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// `text` escaped for XML character data and attribute values; control
/// characters (not allowed in XML 1.0) become spaces.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// How a calendar trigger repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repeat {
    /// Every day (`ScheduleByDay`).
    Days,
    /// On these days of each week (`ScheduleByWeek`).
    Weeks(Vec<Weekday>),
    /// On this day of each month (`ScheduleByMonth`, all twelve months).
    Month(u8),
}

/// One `CalendarTrigger`: from `start` (local time, no zone: it follows
/// the PC's clock, DST included), on `repeat`, and when `every` is set,
/// again every that long (an XML duration, `PT5M`) for a day after each
/// start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub start: DateTime,
    pub repeat: Repeat,
    pub every: Option<String>,
}

/// The first whole minute after `now` whose hour and minute pass `at`
/// (within two days; always found for a valid cadence).
fn next(now: DateTime, at: impl Fn(i8, i8) -> bool) -> DateTime {
    let minute = jiff::SignedDuration::from_mins(1);
    let floor = jiff::civil::datetime(
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        0,
        0,
    );
    let mut t = floor.checked_add(minute).unwrap_or(floor);
    for _ in 0..2 * 24 * 60 {
        if at(t.hour(), t.minute()) {
            return t;
        }
        match t.checked_add(minute) {
            Ok(n) => t = n,
            Err(_) => break,
        }
    }
    t
}

/// The triggers firing `cadence` at the times cron would (see
/// [`Cadence::to_cron`]), each starting at its first time after `now`:
///
/// - every `n` minutes: a daily trigger repeating every `n` minutes when
///   `n` divides the hour; else one per minute of the hour cron fires on
///   (`0, n, 2n...`), each repeating hourly, so the count restarts every
///   hour as cron's does;
/// - every `n` hours: the same with hours and the day (a daily trigger
///   per hour when `n` doesn't divide 24);
/// - daily, weekly and monthly: one calendar trigger at the time.
pub fn triggers(cadence: &Cadence, now: DateTime) -> Vec<Trigger> {
    let daily = |start: DateTime, every: Option<String>| Trigger {
        start,
        repeat: Repeat::Days,
        every,
    };
    let at = |at: vibe_proto::TimeOfDay| {
        let (h, m) = (at.hour as i8, at.minute as i8);
        next(now, move |hour, minute| hour == h && minute == m)
    };
    match cadence {
        Cadence::EveryMinutes(n) => {
            let n = (*n).clamp(1, 59) as i8;
            if 60 % n == 0 {
                let start = next(now, |_, m| m % n == 0);
                vec![daily(start, Some(format!("PT{n}M")))]
            } else {
                (0..60)
                    .step_by(n as usize)
                    .map(|k| {
                        let start = next(now, |_, m| m == k);
                        daily(start, Some("PT1H".into()))
                    })
                    .collect()
            }
        }
        Cadence::EveryHours(n) => {
            let n = (*n).clamp(1, 23) as i8;
            if 24 % n == 0 {
                let start = next(now, |h, m| m == 0 && h % n == 0);
                vec![daily(start, Some(format!("PT{n}H")))]
            } else {
                (0..24)
                    .step_by(n as usize)
                    .map(|k| daily(next(now, |h, m| m == 0 && h == k), None))
                    .collect()
            }
        }
        Cadence::Daily { at: t } => vec![daily(at(*t), None)],
        Cadence::Weekly { days, at: t } => vec![Trigger {
            start: at(*t),
            repeat: Repeat::Weeks(days.clone()),
            every: None,
        }],
        Cadence::Monthly { day, at: t } => vec![Trigger {
            start: at(*t),
            repeat: Repeat::Month(*day),
            every: None,
        }],
    }
}

/// Task Scheduler's name for `day`.
fn day_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `triggers` as the `<Triggers>` element (indented, in the element order
/// Task Scheduler's own exports use).
pub fn triggers_xml(triggers: &[Trigger]) -> String {
    let mut x = String::from("  <Triggers>\n");
    for t in triggers {
        x.push_str("    <CalendarTrigger>\n");
        if let Some(every) = &t.every {
            let _ = write!(
                x,
                "      <Repetition>\n        <Interval>{every}</Interval>\n        \
                 <Duration>P1D</Duration>\n        <StopAtDurationEnd>false</StopAtDurationEnd>\n      \
                 </Repetition>\n"
            );
        }
        let _ = writeln!(
            x,
            "      <StartBoundary>{}</StartBoundary>",
            t.start.strftime("%Y-%m-%dT%H:%M:%S")
        );
        x.push_str("      <Enabled>true</Enabled>\n");
        match &t.repeat {
            Repeat::Days => x.push_str(
                "      <ScheduleByDay>\n        <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n",
            ),
            Repeat::Weeks(days) => {
                x.push_str("      <ScheduleByWeek>\n        <DaysOfWeek>\n");
                // Sunday first, as Task Scheduler lists them; once each.
                for day in [Weekday::Sun]
                    .into_iter()
                    .chain(Weekday::ALL.into_iter().filter(|d| *d != Weekday::Sun))
                {
                    if days.contains(&day) {
                        let _ = writeln!(x, "          <{} />", day_name(day));
                    }
                }
                x.push_str(
                    "        </DaysOfWeek>\n        <WeeksInterval>1</WeeksInterval>\n      </ScheduleByWeek>\n",
                );
            }
            Repeat::Month(day) => {
                let _ = write!(
                    x,
                    "      <ScheduleByMonth>\n        <DaysOfMonth>\n          <Day>{day}</Day>\n        \
                     </DaysOfMonth>\n        <Months>\n"
                );
                for m in MONTHS {
                    let _ = writeln!(x, "          <{m} />");
                }
                x.push_str("        </Months>\n      </ScheduleByMonth>\n");
            }
        }
        x.push_str("    </CalendarTrigger>\n");
    }
    x.push_str("  </Triggers>\n");
    x
}

/// The whole task XML for `schedule`, run by `action` as `user`
/// (`DOMAIN\name`; `None`: whoever registers it), with its triggers'
/// starts after `now`.
pub fn task_xml(schedule: &Schedule, action: &Action, user: Option<&str>, now: DateTime) -> String {
    let mut x = String::new();
    x.push_str("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n");
    x.push_str(
        "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n",
    );
    let _ = write!(
        x,
        "  <RegistrationInfo>\n    <Author>Vibe IDE</Author>\n    \
         <Description>Vibe schedule: {}</Description>\n  </RegistrationInfo>\n",
        xml_escape(schedule.name.trim())
    );
    x.push_str(&triggers_xml(&triggers(&schedule.cadence, now)));
    x.push_str("  <Principals>\n    <Principal id=\"Author\">\n");
    if let Some(user) = user {
        let _ = writeln!(x, "      <UserId>{}</UserId>", xml_escape(user));
    }
    x.push_str(
        "      <LogonType>InteractiveToken</LogonType>\n      \
         <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n  </Principals>\n",
    );
    // `IgnoreNew`: `vibed schedule fire` returns as soon as the daemon has
    // the run (the daemon records overlapping runs as skipped itself), so
    // this only drops a double start at the same instant.
    x.push_str(
        "  <Settings>\n    \
         <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n    \
         <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n    \
         <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n    \
         <AllowHardTerminate>true</AllowHardTerminate>\n    \
         <StartWhenAvailable>true</StartWhenAvailable>\n    \
         <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n    \
         <IdleSettings>\n      <StopOnIdleEnd>false</StopOnIdleEnd>\n      \
         <RestartOnIdle>false</RestartOnIdle>\n    </IdleSettings>\n    \
         <AllowStartOnDemand>true</AllowStartOnDemand>\n    \
         <Enabled>true</Enabled>\n    \
         <Hidden>false</Hidden>\n    \
         <RunOnlyIfIdle>false</RunOnlyIfIdle>\n    \
         <WakeToRun>false</WakeToRun>\n    \
         <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>\n    \
         <Priority>7</Priority>\n  </Settings>\n",
    );
    let _ = write!(
        x,
        "  <Actions Context=\"Author\">\n    <Exec>\n      <Command>{}</Command>\n      \
         <Arguments>{}</Arguments>\n    </Exec>\n  </Actions>\n</Task>\n",
        xml_escape(&action.command),
        xml_escape(&action.arguments)
    );
    x
}

/// `xml` as `schtasks /XML` reads it best: UTF-16 little-endian with a
/// byte order mark (matching the `encoding="UTF-16"` declaration).
pub fn utf16_file(xml: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + xml.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in xml.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// The `vibed.exe` the tasks run: `<state dir>\bin\vibed.exe` when it
/// exists (where the GUI installs it, so an in-app update doesn't break
/// the tasks), else `running`.
pub fn stable_vibed(state_dir: &Path, running: PathBuf) -> PathBuf {
    let stable = state_dir.join("bin").join("vibed.exe");
    if stable.is_file() { stable } else { running }
}

/// `text` as CSV rows (what `schtasks /FO CSV` prints: every field quoted,
/// `""` for a quote inside one); blank lines are skipped.
pub fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let end_row = |row: &mut Vec<String>, field: &mut String, rows: &mut Vec<Vec<String>>| {
        row.push(std::mem::take(field));
        let done = std::mem::take(row);
        if !(done.len() == 1 && done[0].trim().is_empty()) {
            rows.push(done);
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(std::mem::take(&mut field)),
            '\r' if !quoted => {}
            '\n' if !quoted => end_row(&mut row, &mut field, &mut rows),
            c => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        end_row(&mut row, &mut field, &mut rows);
    }
    rows
}

/// `name` relative to `folder` when it is a task directly in it (not in a
/// sub-folder); Task Scheduler names ignore case.
fn in_folder<'a>(name: &'a str, folder: &str) -> Option<&'a str> {
    let head = name.get(..folder.len())?;
    let rest = &name[folder.len()..];
    (head.eq_ignore_ascii_case(folder) && !rest.is_empty() && !rest.contains('\\')).then_some(rest)
}

/// The ids of the tasks directly in `folder`, from `schtasks /Query /FO
/// CSV /NH` (the task name first in each row): only names that can be
/// schedule ids, lowercased, each once.
pub fn folder_ids(text: &str, folder: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for row in parse_csv(text) {
        let Some(id) = row.first().and_then(|n| in_folder(n.trim(), folder)) else {
            continue;
        };
        let id = id.to_ascii_lowercase();
        if super::valid_id(&id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Whether a `schtasks` value says nothing (`N/A`, empty).
fn blank(value: &str) -> bool {
    let v = value.trim();
    v.is_empty() || v.eq_ignore_ascii_case("N/A")
}

/// The user's other tasks from `schtasks /Query /FO CSV /V`: every task
/// outside `\Microsoft\` and `\Vibe\`, once (a task with several triggers
/// has a row per trigger, their times joined by `; `). Columns are found
/// by their (English) header names, else at their usual places, as the
/// headers are translated on other Windows languages; the header rows
/// (repeated per folder) are the ones whose task name doesn't start with
/// `\`.
pub fn parse_foreign(text: &str) -> Vec<ForeignSchedule> {
    // Column: (header name, usual index).
    const NAME: (&str, usize) = ("TaskName", 1);
    const RUN: (&str, usize) = ("Task To Run", 8);
    const STATE: (&str, usize) = ("Scheduled Task State", 11);
    const USER: (&str, usize) = ("Run As User", 14);
    const KIND: (&str, usize) = ("Schedule Type", 18);
    const TIME: (&str, usize) = ("Start Time", 19);
    const DAYS: (&str, usize) = ("Days", 22);
    const EVERY: (&str, usize) = ("Repeat: Every", 24);

    let rows = parse_csv(text);
    let is_task = |row: &Vec<String>| row.get(NAME.1).is_some_and(|n| n.starts_with('\\'));
    let header = rows.iter().find(|r| !is_task(r));
    let col = |(name, usual): (&str, usize)| {
        header
            .and_then(|h| h.iter().position(|c| c.trim() == name))
            .unwrap_or(usual)
    };
    let (name_c, run_c, state_c, user_c) = (col(NAME), col(RUN), col(STATE), col(USER));
    let (kind_c, time_c, days_c, every_c) = (col(KIND), col(TIME), col(DAYS), col(EVERY));
    let get = |row: &Vec<String>, c: usize| {
        row.get(c)
            .map(|v| v.trim().to_string())
            .filter(|v| !blank(v))
    };

    let mut out: Vec<ForeignSchedule> = Vec::new();
    for row in &rows {
        let Some(name) = get(row, name_c).filter(|n| n.starts_with('\\')) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("\\microsoft\\") || lower.starts_with("\\vibe\\") {
            continue;
        }
        let mut when = get(row, kind_c).unwrap_or_default();
        if let Some(time) = get(row, time_c) {
            when.push_str(&format!(" at {time}"));
        }
        if let Some(days) = get(row, days_c) {
            when.push_str(&format!(", {days}"));
        }
        if let Some(every) = get(row, every_c).filter(|e| !e.eq_ignore_ascii_case("Disabled")) {
            when.push_str(&format!(", repeating every {every}"));
        }
        if get(row, state_c).is_some_and(|s| s.eq_ignore_ascii_case("Disabled")) {
            when.push_str(" (disabled)");
        }
        let when = when.trim().to_string();
        if let Some(entry) = out.iter_mut().find(|e| e.source == name) {
            if !when.is_empty() && !entry.when.split("; ").any(|w| w == when) {
                if !entry.when.is_empty() {
                    entry.when.push_str("; ");
                }
                entry.when.push_str(&when);
            }
            continue;
        }
        out.push(ForeignSchedule {
            when,
            command: get(row, run_c).unwrap_or_default(),
            source: name,
            user: get(row, user_c),
        });
    }
    out
}

/// The record of what [`TaskScheduler::sync`] registered:
/// `<state>/schedules/taskschd.json`, schedule id to [`fingerprint`]. A
/// task whose XML hasn't changed isn't registered again, so a daemon start
/// doesn't reset Task Scheduler's memory of its runs (which
/// `StartWhenAvailable` needs to catch up on a missed one).
pub const RECORD_FILE: &str = "taskschd.json";

/// `now` for the fingerprint: any fixed time, so only a real change
/// (cadence, name, `vibed` path, user) changes it.
fn fixed_now() -> DateTime {
    jiff::civil::datetime(2000, 1, 1, 0, 0, 0, 0)
}

/// What the task of `schedule` is apart from its start times: the sha256
/// of its XML for a fixed `now`, in hex.
pub fn fingerprint(schedule: &Schedule, action: &Action, user: Option<&str>) -> String {
    use sha2::Digest as _;
    let xml = task_xml(schedule, action, user, fixed_now());
    sha2::Sha256::digest(xml.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The Task Scheduler backend (see the module docs).
pub struct TaskScheduler {
    /// The `schtasks` program (`schtasks`, found on `PATH`).
    schtasks: OsString,
    /// What the tasks run.
    vibed: PathBuf,
    /// `Some` for a daemon outside the default state dir.
    state_dir: Option<PathBuf>,
    /// `\Vibe\` or the dev daemon's sub-folder.
    folder: String,
    /// [`RECORD_FILE`].
    record: PathBuf,
    /// The `UserId` the tasks run as (`DOMAIN\name`).
    user: Option<String>,
    /// One sync at a time.
    lock: Mutex<()>,
    /// The local time now (tests pin it).
    now: Box<dyn Fn() -> DateTime + Send + Sync>,
}

impl TaskScheduler {
    /// The backend for the daemon in `state_dir` (`default`: it is the
    /// default `~/.vibe`). `running_vibed` is this process's `vibed.exe`,
    /// used when `<state_dir>\bin\vibed.exe` doesn't exist.
    pub fn new(state_dir: &Path, default: bool, running_vibed: PathBuf) -> Self {
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(d), Ok(u)) if !d.is_empty() && !u.is_empty() => Some(format!("{d}\\{u}")),
            (_, Ok(u)) if !u.is_empty() => Some(u),
            _ => None,
        };
        let dev_dir = (!default).then(|| state_dir.to_path_buf());
        Self {
            schtasks: "schtasks".into(),
            vibed: stable_vibed(state_dir, running_vibed),
            folder: folder_for_state_dir(dev_dir.as_deref()),
            state_dir: dev_dir,
            record: state_dir.join(super::SCHEDULES_DIR).join(RECORD_FILE),
            user,
            lock: Mutex::new(()),
            now: Box::new(|| jiff::ZonedDateTime::now().datetime()),
        }
    }

    /// Use `program` for `schtasks` (tests).
    pub fn with_schtasks(mut self, program: impl Into<OsString>) -> Self {
        self.schtasks = program.into();
        self
    }

    /// Run the tasks as `user` (tests).
    pub fn with_user(mut self, user: Option<String>) -> Self {
        self.user = user;
        self
    }

    /// Take `now` as the local time (tests).
    pub fn with_now(mut self, now: impl Fn() -> DateTime + Send + Sync + 'static) -> Self {
        self.now = Box::new(now);
        self
    }

    /// The task folder (`\Vibe\`).
    pub fn folder(&self) -> &str {
        &self.folder
    }

    /// The `vibed.exe` the tasks run.
    pub fn vibed(&self) -> &Path {
        &self.vibed
    }

    /// `schtasks <args>` with no console window: its stdout, or why it
    /// failed.
    fn schtasks(&self, args: &[&OsStr]) -> Result<String, String> {
        let mut cmd = Command::new(&self.schtasks);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let what = args
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        let out = cmd
            .output()
            .map_err(|e| format!("running schtasks {what}: {e}"))?;
        // schtasks writes in the console code page: lossy is the best we
        // can do without it.
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() {
            return Ok(stdout);
        }
        let err = String::from_utf8_lossy(&out.stderr);
        let why = if err.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            err.trim().to_string()
        };
        Err(format!("schtasks {what} failed: {why}"))
    }

    /// Register (or replace) the task `name` from `xml`.
    fn create(&self, name: &str, xml: &str) -> Result<(), String> {
        let file = tempfile::Builder::new()
            .prefix("vibe-task-")
            .suffix(".xml")
            .tempfile()
            .map_err(|e| format!("writing the task XML: {e}"))?;
        // Closed before schtasks reads it; deleted when dropped.
        let path = file.into_temp_path();
        std::fs::write(&path, utf16_file(xml)).map_err(|e| format!("writing the task XML: {e}"))?;
        self.schtasks(&[
            OsStr::new("/Create"),
            OsStr::new("/XML"),
            path.as_os_str(),
            OsStr::new("/TN"),
            OsStr::new(name),
            OsStr::new("/F"),
        ])
        .map(drop)
    }

    /// Delete the task `name`.
    fn delete(&self, name: &str) -> Result<(), String> {
        self.schtasks(&[
            OsStr::new("/Delete"),
            OsStr::new("/TN"),
            OsStr::new(name),
            OsStr::new("/F"),
        ])
        .map(drop)
    }

    /// The ids of the tasks directly in our folder (`schtasks /Query /FO
    /// CSV /NH` lists every task the user can see).
    fn list_folder(&self) -> Result<Vec<String>, String> {
        let text = self.schtasks(&[
            OsStr::new("/Query"),
            OsStr::new("/FO"),
            OsStr::new("CSV"),
            OsStr::new("/NH"),
        ])?;
        Ok(folder_ids(&text, &self.folder))
    }

    fn read_record(&self) -> BTreeMap<String, String> {
        std::fs::read(&self.record)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn write_record(&self, record: &BTreeMap<String, String>) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.record.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.record.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(record)?)?;
            std::fs::rename(&tmp, &self.record)
        };
        write().map_err(|e| format!("saving {}: {e}", self.record.display()))
    }
}

impl SchedulerBackend for TaskScheduler {
    fn name(&self) -> &'static str {
        "Task Scheduler"
    }

    fn sync(&self, schedules: &[Schedule]) -> Result<(), String> {
        let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut record = self.read_record();
        let mut errors = Vec::new();
        let now = (self.now)();
        let user = self.user.as_deref();
        let wanted: Vec<&Schedule> = schedules
            .iter()
            .filter(|s| s.enabled && super::valid_id(&s.id) && s.cadence.validate().is_ok())
            .collect();
        // The tasks in our folder now (`None`: the query failed, so trust
        // the record).
        let existing = match self.list_folder() {
            Ok(ids) => Some(ids),
            Err(e) => {
                errors.push(e);
                None
            }
        };
        for s in &wanted {
            let action = action(&self.vibed, self.state_dir.as_deref(), &s.id);
            let print = fingerprint(s, &action, user);
            let there = existing.as_ref().is_none_or(|ids| ids.contains(&s.id));
            if there && record.get(&s.id) == Some(&print) {
                continue;
            }
            let name = format!("{}{}", self.folder, s.id);
            match self.create(&name, &task_xml(s, &action, user, now)) {
                Ok(()) => {
                    record.insert(s.id.clone(), print);
                }
                Err(e) => errors.push(e),
            }
        }
        // Tasks with no enabled schedule: registered then deleted or
        // disabled, or orphaned (a lost record, a copied folder).
        let is_wanted = |id: &str| wanted.iter().any(|s| s.id == id);
        let gone: Vec<String> = match &existing {
            Some(ids) => {
                // Recorded but no longer there: nothing to delete.
                record.retain(|id, _| is_wanted(id) || ids.contains(id));
                ids.iter().filter(|id| !is_wanted(id)).cloned().collect()
            }
            None => record.keys().filter(|id| !is_wanted(id)).cloned().collect(),
        };
        for id in gone {
            match self.delete(&format!("{}{id}", self.folder)) {
                Ok(()) => {
                    record.remove(&id);
                }
                Err(e) => errors.push(e),
            }
        }
        if let Err(e) = self.write_record(&record) {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn foreign_entries(&self) -> Vec<ForeignSchedule> {
        match self.schtasks(&[
            OsStr::new("/Query"),
            OsStr::new("/FO"),
            OsStr::new("CSV"),
            OsStr::new("/V"),
        ]) {
            Ok(text) => parse_foreign(&text),
            Err(e) => {
                eprintln!("vibed: schedules: {e}");
                Vec::new()
            }
        }
    }

    fn status(&self) -> SchedulerStatus {
        let program = self.schtasks.to_string_lossy();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found =
            vibe_core::agent_env::find_in_path(&program, &path).is_some_and(|p| p.is_file());
        SchedulerStatus {
            backend: self.name().into(),
            problem: (!found).then(|| {
                "the schtasks command wasn't found, so schedules don't fire on their own".into()
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{Job, TimeOfDay};

    fn schedule(id: &str, name: &str, cadence: Cadence) -> Schedule {
        Schedule {
            id: id.into(),
            name: name.into(),
            enabled: true,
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

    /// Sunday 27 December 2026, 10:07:30.
    fn now() -> DateTime {
        jiff::civil::datetime(2026, 12, 27, 10, 7, 30, 0)
    }

    fn at(h: u8, m: u8) -> TimeOfDay {
        TimeOfDay::new(h, m)
    }

    fn starts(ts: &[Trigger]) -> Vec<String> {
        ts.iter()
            .map(|t| t.start.strftime("%Y-%m-%dT%H:%M").to_string())
            .collect()
    }

    #[test]
    fn every_minutes_dividing_the_hour_is_one_repeating_trigger() {
        let t = triggers(&Cadence::EveryMinutes(15), now());
        assert_eq!(starts(&t), ["2026-12-27T10:15"]);
        assert_eq!(t[0].every.as_deref(), Some("PT15M"));
        assert_eq!(t[0].repeat, Repeat::Days);
        let t = triggers(&Cadence::EveryMinutes(1), now());
        assert_eq!(starts(&t), ["2026-12-27T10:08"]);
        assert_eq!(t[0].every.as_deref(), Some("PT1M"));
    }

    #[test]
    fn every_minutes_not_dividing_the_hour_restarts_each_hour() {
        // Cron's */25: minutes 0, 25 and 50 of every hour.
        let t = triggers(&Cadence::EveryMinutes(25), now());
        assert_eq!(
            starts(&t),
            ["2026-12-27T11:00", "2026-12-27T10:25", "2026-12-27T10:50"]
        );
        assert!(t.iter().all(|t| t.every.as_deref() == Some("PT1H")));
        // Never over Task Scheduler's 48 triggers a task.
        let most = (1..=59)
            .map(|n| triggers(&Cadence::EveryMinutes(n), now()).len())
            .max()
            .unwrap();
        assert!(most <= 48, "{most}");
    }

    #[test]
    fn every_hours_starts_on_the_next_matching_hour() {
        let t = triggers(&Cadence::EveryHours(6), now());
        assert_eq!(starts(&t), ["2026-12-27T12:00"]);
        assert_eq!(t[0].every.as_deref(), Some("PT6H"));
        let t = triggers(&Cadence::EveryHours(1), now());
        assert_eq!(starts(&t), ["2026-12-27T11:00"]);
        assert_eq!(t[0].every.as_deref(), Some("PT1H"));
        // 0 */5: hours 0, 5, 10, 15 and 20, each a plain daily trigger.
        let t = triggers(&Cadence::EveryHours(5), now());
        assert_eq!(
            starts(&t),
            [
                "2026-12-28T00:00",
                "2026-12-28T05:00",
                "2026-12-28T10:00",
                "2026-12-27T15:00",
                "2026-12-27T20:00"
            ]
        );
        assert!(t.iter().all(|t| t.every.is_none()));
    }

    #[test]
    fn calendar_cadences_start_at_their_next_time() {
        let t = triggers(&Cadence::Daily { at: at(7, 0) }, now());
        assert_eq!(starts(&t), ["2026-12-28T07:00"]);
        let t = triggers(&Cadence::Daily { at: at(18, 30) }, now());
        assert_eq!(starts(&t), ["2026-12-27T18:30"]);
        assert_eq!(t[0].repeat, Repeat::Days);
        assert_eq!(t[0].every, None);
    }

    #[test]
    fn daily_xml() {
        let x = triggers_xml(&triggers(&Cadence::Daily { at: at(7, 5) }, now()));
        assert_eq!(
            x,
            "  <Triggers>\n    <CalendarTrigger>\n      \
             <StartBoundary>2026-12-28T07:05:00</StartBoundary>\n      \
             <Enabled>true</Enabled>\n      <ScheduleByDay>\n        \
             <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n    \
             </CalendarTrigger>\n  </Triggers>\n"
        );
    }

    #[test]
    fn every_minutes_xml_has_a_day_long_repetition() {
        let x = triggers_xml(&triggers(&Cadence::EveryMinutes(5), now()));
        assert_eq!(
            x,
            "  <Triggers>\n    <CalendarTrigger>\n      <Repetition>\n        \
             <Interval>PT5M</Interval>\n        <Duration>P1D</Duration>\n        \
             <StopAtDurationEnd>false</StopAtDurationEnd>\n      </Repetition>\n      \
             <StartBoundary>2026-12-27T10:10:00</StartBoundary>\n      \
             <Enabled>true</Enabled>\n      <ScheduleByDay>\n        \
             <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n    \
             </CalendarTrigger>\n  </Triggers>\n"
        );
    }

    #[test]
    fn every_hours_xml() {
        let x = triggers_xml(&triggers(&Cadence::EveryHours(2), now()));
        assert!(x.contains("<Interval>PT2H</Interval>"), "{x}");
        assert!(x.contains("<StartBoundary>2026-12-27T12:00:00</StartBoundary>"));
        assert_eq!(x.matches("<CalendarTrigger>").count(), 1);
        let x = triggers_xml(&triggers(&Cadence::EveryHours(7), now()));
        assert_eq!(x.matches("<CalendarTrigger>").count(), 4);
        assert!(!x.contains("<Repetition>"));
    }

    #[test]
    fn weekly_xml_lists_each_day_once_sunday_first() {
        use Weekday::*;
        let c = Cadence::Weekly {
            days: vec![Fri, Mon, Sun, Mon],
            at: at(9, 30),
        };
        let x = triggers_xml(&triggers(&c, now()));
        assert_eq!(
            x,
            "  <Triggers>\n    <CalendarTrigger>\n      \
             <StartBoundary>2026-12-28T09:30:00</StartBoundary>\n      \
             <Enabled>true</Enabled>\n      <ScheduleByWeek>\n        <DaysOfWeek>\n          \
             <Sunday />\n          <Monday />\n          <Friday />\n        </DaysOfWeek>\n        \
             <WeeksInterval>1</WeeksInterval>\n      </ScheduleByWeek>\n    \
             </CalendarTrigger>\n  </Triggers>\n"
        );
    }

    #[test]
    fn monthly_xml_names_the_day_and_every_month() {
        let c = Cadence::Monthly {
            day: 31,
            at: at(23, 59),
        };
        let x = triggers_xml(&triggers(&c, now()));
        assert!(
            x.contains("<StartBoundary>2026-12-27T23:59:00</StartBoundary>"),
            "{x}"
        );
        assert!(x.contains(
            "<ScheduleByMonth>\n        <DaysOfMonth>\n          <Day>31</Day>\n        </DaysOfMonth>"
        ));
        for m in MONTHS {
            assert!(x.contains(&format!("<{m} />")), "{m}");
        }
    }

    #[test]
    fn task_xml_runs_vibed_hidden_as_the_logged_on_user() {
        let s = schedule("abc", "News & <weather>", Cadence::Daily { at: at(7, 0) });
        let a = action(Path::new(r"C:\Users\u\.vibe\bin\vibed.exe"), None, "abc");
        let x = task_xml(&s, &a, Some(r"PC\u"), now());
        assert!(
            x.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task version=\"1.2\"")
        );
        assert!(x.contains("<Description>Vibe schedule: News &amp; &lt;weather&gt;</Description>"));
        assert!(x.contains("<UserId>PC\\u</UserId>"));
        assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(x.contains("<StartWhenAvailable>true</StartWhenAvailable>"));
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains(
            "<Command>%SystemRoot%\\System32\\conhost.exe</Command>\n      \
             <Arguments>--headless C:\\Users\\u\\.vibe\\bin\\vibed.exe schedule fire abc</Arguments>"
        ));
        assert!(x.contains("<ScheduleByDay>"));
        assert!(x.ends_with("</Actions>\n</Task>\n"));
        // No user: whoever registers it.
        assert!(!task_xml(&s, &a, None, now()).contains("<UserId>"));
    }

    #[test]
    fn actions_quote_paths_and_pass_the_state_dir() {
        let a = action(
            Path::new(r"C:\Program Files\Vibe\vibed.exe"),
            Some(Path::new(r"C:\Users\u\.vibe-dev")),
            "a1",
        );
        assert_eq!(
            a.arguments,
            r#"--headless "C:\Program Files\Vibe\vibed.exe" --state-dir C:\Users\u\.vibe-dev schedule fire a1"#
        );
    }

    #[test]
    fn win_quote_follows_the_msvc_rules() {
        assert_eq!(win_quote("plain"), "plain");
        assert_eq!(win_quote(""), "\"\"");
        assert_eq!(win_quote("a b"), "\"a b\"");
        assert_eq!(win_quote(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(win_quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(win_quote(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn folders_per_state_dir() {
        assert_eq!(folder_for_state_dir(None), "\\Vibe\\");
        let dev = folder_for_state_dir(Some(Path::new(r"C:\Users\u\.vibe-dev")));
        assert!(
            dev.starts_with("\\Vibe\\dev-") && dev.ends_with('\\'),
            "{dev}"
        );
        assert_eq!(dev.len(), "\\Vibe\\dev-".len() + 8 + 1);
        assert_ne!(dev, folder_for_state_dir(Some(Path::new(r"C:\other"))));
    }

    #[test]
    fn the_file_is_utf16le_with_a_bom() {
        let bytes = utf16_file("<a>é</a>");
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "<a>é</a>");
    }

    /// A fake `schtasks` (a shell script) keeping its tasks as files in a
    /// temp dir, `\` in their names as `_`, and logging each call.
    #[cfg(unix)]
    struct Fake {
        dir: tempfile::TempDir,
        backend: TaskScheduler,
    }

    #[cfg(unix)]
    impl Fake {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::TempDir::new().unwrap();
            let d = dir.path().display();
            let script = format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{d}/log'
mkdir -p '{d}/tasks'
[ -f '{d}/fail' ] && {{ echo "ERROR: Access is denied." >&2; exit 1; }}
case "$1" in
/Create) n=$(printf %s "$5" | tr '\\' '_'); cp "$3" '{d}/tasks/'"$n" ;;
/Delete) n=$(printf %s "$3" | tr '\\' '_')
  [ -f '{d}/tasks/'"$n" ] || {{ echo "ERROR: The system cannot find the file specified." >&2; exit 1; }}
  rm '{d}/tasks/'"$n" ;;
/Query) cat '{d}/query' 2>/dev/null
  for f in '{d}/tasks/'*; do [ -f "$f" ] && printf '"%s","N/A","Ready"\n' "$(basename "$f" | tr '_' '\\')"; done ;;
esac
exit 0
"#
            );
            let fake = dir.path().join("schtasks");
            std::fs::write(&fake, script).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let state = dir.path().join("state");
            let backend = TaskScheduler::new(&state, true, PathBuf::from(r"C:\v\vibed.exe"))
                .with_schtasks(&fake)
                .with_user(Some(r"PC\u".into()))
                .with_now(now);
            Self { dir, backend }
        }

        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(|l| l.split(' ').next().unwrap_or("").to_string())
                .filter(|l| l != "/Query")
                .collect()
        }

        fn clear_log(&self) {
            let _ = std::fs::remove_file(self.dir.path().join("log"));
        }

        /// The registered tasks: name to XML.
        fn tasks(&self) -> BTreeMap<String, String> {
            let Ok(dir) = std::fs::read_dir(self.dir.path().join("tasks")) else {
                return BTreeMap::new();
            };
            dir.flatten()
                .map(|e| {
                    let bytes = std::fs::read(e.path()).unwrap();
                    assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
                    let units: Vec<u16> = bytes[2..]
                        .chunks(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    (
                        e.file_name().to_string_lossy().replace('_', "\\"),
                        String::from_utf16(&units).unwrap(),
                    )
                })
                .collect()
        }

        fn fail(&self, on: bool) {
            let f = self.dir.path().join("fail");
            if on {
                std::fs::write(f, "").unwrap();
            } else {
                let _ = std::fs::remove_file(f);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_creates_updates_and_deletes_tasks() {
        let fake = Fake::new();
        let b = &fake.backend;
        let mut news = schedule("news", "News", Cadence::Daily { at: at(7, 0) });
        let mut off = schedule("off", "Off", Cadence::EveryHours(1));
        off.enabled = false;
        b.sync(&[news.clone(), off.clone()]).unwrap();
        assert_eq!(fake.log(), ["/Create"]);
        let tasks = fake.tasks();
        assert_eq!(tasks.keys().collect::<Vec<_>>(), ["\\Vibe\\news"]);
        let xml = &tasks["\\Vibe\\news"];
        assert!(xml.contains("<Description>Vibe schedule: News</Description>"));
        assert!(
            xml.contains(r"<Arguments>--headless C:\v\vibed.exe schedule fire news</Arguments>")
        );
        assert!(xml.contains("<StartBoundary>2026-12-28T07:00:00</StartBoundary>"));

        // Unchanged: nothing registered again.
        fake.clear_log();
        b.sync(&[news.clone(), off.clone()]).unwrap();
        assert_eq!(fake.log(), Vec::<String>::new());

        // A new cadence replaces the task.
        news.cadence = Cadence::EveryMinutes(10);
        b.sync(&[news.clone(), off.clone()]).unwrap();
        assert_eq!(fake.log(), ["/Create"]);
        assert!(fake.tasks()["\\Vibe\\news"].contains("<Interval>PT10M</Interval>"));

        // Enabling one adds it; disabling the other deletes its task.
        fake.clear_log();
        off.enabled = true;
        news.enabled = false;
        b.sync(&[news.clone(), off.clone()]).unwrap();
        assert_eq!(fake.log(), ["/Create", "/Delete"]);
        assert_eq!(fake.tasks().keys().collect::<Vec<_>>(), ["\\Vibe\\off"]);

        // Deleted from the store: its task goes too.
        b.sync(&[]).unwrap();
        assert!(fake.tasks().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_sync_is_retried_next_time() {
        let fake = Fake::new();
        let b = &fake.backend;
        let news = schedule("news", "News", Cadence::Daily { at: at(7, 0) });
        fake.fail(true);
        let err = b.sync(std::slice::from_ref(&news)).unwrap_err();
        assert!(
            err.contains("schtasks /Create failed: ERROR: Access is denied."),
            "{err}"
        );
        fake.fail(false);
        fake.clear_log();
        b.sync(std::slice::from_ref(&news)).unwrap();
        assert_eq!(fake.log(), ["/Create"]);
        assert_eq!(fake.tasks().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn status_says_when_schtasks_is_missing() {
        let fake = Fake::new();
        assert_eq!(fake.backend.status().backend, "Task Scheduler");
        assert_eq!(fake.backend.status().problem, None);
        let missing = fake.dir.path().join("state");
        let b = TaskScheduler::new(&missing, true, PathBuf::from("vibed.exe"))
            .with_schtasks(missing.join("schtasks"));
        assert!(
            b.status()
                .problem
                .unwrap()
                .contains("schtasks command wasn't found")
        );
    }

    #[test]
    fn csv_rows_with_quotes_commas_and_crlf() {
        let rows = parse_csv("\"a\",\"b, c\",\"say \"\"hi\"\"\"\r\n\r\n\"\\x\",\"\"\r\nlast,row");
        assert_eq!(
            rows,
            vec![
                vec!["a".to_string(), "b, c".into(), "say \"hi\"".into()],
                vec!["\\x".into(), "".into()],
                vec!["last".into(), "row".into()],
            ]
        );
    }

    #[test]
    fn folder_ids_are_the_direct_children_only() {
        let text = "\"\\Vibe\\news\",\"28/12/2026 07:00:00\",\"Ready\"\r\n\
                    \"\\VIBE\\Ping\",\"N/A\",\"Ready\"\r\n\
                    \"\\Vibe\\dev-1a2b3c4d\\other\",\"N/A\",\"Ready\"\r\n\
                    \"\\Vibe\\Not An Id\",\"N/A\",\"Ready\"\r\n\
                    \"\\Vibes\\x\",\"N/A\",\"Ready\"\r\n\
                    \"\\OneDrive Update\",\"N/A\",\"Ready\"\r\n\
                    \"\\Vibe\\news\",\"N/A\",\"Ready\"\r\n";
        assert_eq!(folder_ids(text, FOLDER), ["news", "ping"]);
        assert_eq!(folder_ids(text, "\\Vibe\\dev-1a2b3c4d\\"), ["other"]);
    }

    /// `schtasks /Query /FO CSV /V` as English Windows prints it: the
    /// header again for each folder, a row per trigger.
    const VERBOSE: &str = "\"HostName\",\"TaskName\",\"Next Run Time\",\"Status\",\"Logon Mode\",\"Last Run Time\",\"Last Result\",\"Author\",\"Task To Run\",\"Start In\",\"Comment\",\"Scheduled Task State\",\"Idle Time\",\"Power Management\",\"Run As User\",\"Delete Task If Not Rescheduled\",\"Stop Task If Runs X Hours and X Mins\",\"Schedule\",\"Schedule Type\",\"Start Time\",\"Start Date\",\"End Date\",\"Days\",\"Months\",\"Repeat: Every\",\"Repeat: Until: Time\",\"Repeat: Until: Duration\",\"Repeat: Stop If Still Running\"\r\n\
\"PC\",\"\\Backup\",\"28/12/2026 03:15:00\",\"Ready\",\"Interactive only\",\"27/12/2026 03:15:00\",\"0\",\"PC\\u\",\"C:\\Tools\\backup.exe --all\",\"N/A\",\"N/A\",\"Enabled\",\"Disabled\",\"\",\"u\",\"Disabled\",\"72:00:00\",\"Scheduling data is not available in this format.\",\"Daily \",\"03:15:00\",\"01/01/2026\",\"N/A\",\"Every 1 day(s)\",\"N/A\",\"Disabled\",\"Disabled\",\"Disabled\",\"Disabled\"\r\n\
\"PC\",\"\\Backup\",\"N/A\",\"Ready\",\"Interactive only\",\"N/A\",\"0\",\"PC\\u\",\"C:\\Tools\\backup.exe --all\",\"N/A\",\"N/A\",\"Enabled\",\"Disabled\",\"\",\"u\",\"Disabled\",\"72:00:00\",\"Scheduling data is not available in this format.\",\"At logon time\",\"N/A\",\"N/A\",\"N/A\",\"N/A\",\"N/A\",\"N/A\",\"N/A\",\"N/A\",\"N/A\"\r\n\
\"HostName\",\"TaskName\",\"Next Run Time\",\"Status\",\"Logon Mode\",\"Last Run Time\",\"Last Result\",\"Author\",\"Task To Run\",\"Start In\",\"Comment\",\"Scheduled Task State\",\"Idle Time\",\"Power Management\",\"Run As User\",\"Delete Task If Not Rescheduled\",\"Stop Task If Runs X Hours and X Mins\",\"Schedule\",\"Schedule Type\",\"Start Time\",\"Start Date\",\"End Date\",\"Days\",\"Months\",\"Repeat: Every\",\"Repeat: Until: Time\",\"Repeat: Until: Duration\",\"Repeat: Stop If Still Running\"\r\n\
\"PC\",\"\\Microsoft\\Windows\\Defrag\\ScheduledDefrag\",\"N/A\",\"Ready\",\"Interactive/Background\",\"N/A\",\"0\",\"Microsoft\",\"%windir%\\system32\\defrag.exe -c\",\"N/A\",\"N/A\",\"Enabled\",\"\",\"\",\"SYSTEM\",\"\",\"\",\"\",\"Weekly\",\"01:00:00\",\"\",\"\",\"SUN\",\"\",\"\",\"\",\"\",\"\"\r\n\
\"PC\",\"\\Vibe\\news\",\"N/A\",\"Ready\",\"Interactive only\",\"N/A\",\"0\",\"Vibe IDE\",\"conhost.exe --headless vibed.exe schedule fire news\",\"N/A\",\"N/A\",\"Enabled\",\"\",\"\",\"u\",\"\",\"\",\"\",\"Daily \",\"07:00:00\",\"\",\"\",\"Every 1 day(s)\",\"\",\"\",\"\",\"\",\"\"\r\n\
\"PC\",\"\\Tools\\Ping\",\"N/A\",\"Ready\",\"Interactive only\",\"N/A\",\"0\",\"PC\\u\",\"ping.exe host\",\"N/A\",\"N/A\",\"Disabled\",\"\",\"\",\"u\",\"\",\"\",\"\",\"Daily \",\"00:00:00\",\"\",\"\",\"Every 1 day(s)\",\"\",\"0 Hour(s), 5 Minute(s)\",\"\",\"\",\"\"\r\n";

    #[test]
    fn foreign_tasks_skip_microsoft_and_vibe_and_merge_triggers() {
        let e = parse_foreign(VERBOSE);
        assert_eq!(
            e,
            vec![
                ForeignSchedule {
                    when: "Daily at 03:15:00, Every 1 day(s); At logon time".into(),
                    command: "C:\\Tools\\backup.exe --all".into(),
                    source: "\\Backup".into(),
                    user: Some("u".into()),
                },
                ForeignSchedule {
                    when: "Daily at 00:00:00, Every 1 day(s), repeating every 0 Hour(s), 5 Minute(s) (disabled)"
                        .into(),
                    command: "ping.exe host".into(),
                    source: "\\Tools\\Ping".into(),
                    user: Some("u".into()),
                },
            ]
        );
    }

    #[test]
    fn foreign_tasks_without_english_headers_use_the_usual_columns() {
        let translated = VERBOSE
            .replace("\"TaskName\"", "\"Aufgabenname\"")
            .replace("\"Task To Run\"", "\"Auszuführende Aufgabe\"");
        assert_eq!(parse_foreign(&translated), parse_foreign(VERBOSE));
    }

    #[cfg(unix)]
    #[test]
    fn sync_prunes_orphans_and_restores_missing_tasks() {
        let fake = Fake::new();
        let b = &fake.backend;
        let news = schedule("news", "News", Cadence::Daily { at: at(7, 0) });
        // Someone else's and an orphan of ours (no record of it).
        std::fs::write(
            fake.dir.path().join("query"),
            "\"\\Vibe\\stale\",\"N/A\",\"Ready\"\r\n\
             \"\\Vibe\\dev-1a2b3c4d\\theirs\",\"N/A\",\"Ready\"\r\n\
             \"\\Other\\stale\",\"N/A\",\"Ready\"\r\n",
        )
        .unwrap();
        std::fs::create_dir_all(fake.dir.path().join("tasks")).unwrap();
        std::fs::write(fake.dir.path().join("tasks/_Vibe_stale"), [0xFF, 0xFE]).unwrap();
        b.sync(std::slice::from_ref(&news)).unwrap();
        let log = std::fs::read_to_string(fake.dir.path().join("log")).unwrap();
        assert!(log.contains("/Delete /TN \\Vibe\\stale /F"), "{log}");
        assert!(!log.contains("theirs") && !log.contains("\\Other"), "{log}");
        assert_eq!(fake.tasks().keys().collect::<Vec<_>>(), ["\\Vibe\\news"]);

        // Deleted by hand in Task Scheduler: the next sync puts it back.
        std::fs::remove_file(fake.dir.path().join("query")).unwrap();
        std::fs::remove_file(fake.dir.path().join("tasks/_Vibe_news")).unwrap();
        fake.clear_log();
        b.sync(std::slice::from_ref(&news)).unwrap();
        assert_eq!(fake.log(), ["/Create"]);
        assert_eq!(fake.tasks().len(), 1);
    }
}
