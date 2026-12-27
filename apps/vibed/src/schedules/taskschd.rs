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

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use jiff::civil::DateTime;
use vibe_proto::{Cadence, Schedule, Weekday};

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
}
