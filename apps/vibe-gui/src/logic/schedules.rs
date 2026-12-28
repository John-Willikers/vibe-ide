//! The Schedules panel on the project list ([`crate::schedules_view`]):
//! folding the daemon's run pushes into the list, card labels, the output
//! preview, and the builder's cadence form with its next-fire preview.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use vibe_proto::{
    Cadence, Job, OutputFormat, Schedule, ScheduleInfo, ScheduleRun, ScheduleRunStatus,
    ScheduleTrigger, TimeOfDay, Weekday,
};

use super::actions::Tone;

/// Lines of output a result card shows.
pub const PREVIEW_LINES: usize = 4;

/// Fold a `ScheduleRunStarted` push into `list`: the schedule is running,
/// and the new run is its latest. False when the schedule isn't listed
/// (the panel then reloads the list).
pub fn apply_started(list: &mut [ScheduleInfo], run: &ScheduleRun) -> bool {
    let Some(info) = list.iter_mut().find(|i| i.schedule.id == run.schedule_id) else {
        return false;
    };
    info.running = true;
    info.last_run = Some(run.clone());
    true
}

/// Fold a `ScheduleRunFinished` push into `list`. A skipped run (another
/// was still going) leaves the running one as the latest; any other end
/// replaces it and the schedule is no longer running. False when the
/// schedule isn't listed.
pub fn apply_finished(list: &mut [ScheduleInfo], run: &ScheduleRun) -> bool {
    let Some(info) = list.iter_mut().find(|i| i.schedule.id == run.schedule_id) else {
        return false;
    };
    if run.status == ScheduleRunStatus::Skipped && info.running {
        return true;
    }
    info.running = false;
    info.last_run = Some(run.clone());
    true
}

/// The cards of "Latest results": running ones first, then by newest
/// run; never-run schedules last, by name.
pub fn feed_order(list: &[ScheduleInfo]) -> Vec<&ScheduleInfo> {
    let mut v: Vec<&ScheduleInfo> = list.iter().collect();
    v.sort_by(|a, b| {
        let key = |i: &ScheduleInfo| {
            (
                !i.running,
                std::cmp::Reverse(i.last_run.as_ref().map(|r| r.started)),
            )
        };
        key(a).cmp(&key(b)).then_with(|| {
            a.schedule
                .name
                .to_lowercase()
                .cmp(&b.schedule.name.to_lowercase())
        })
    });
    v
}

/// "Succeeded", "Failed", "Timed out"...
pub fn status_label(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Running => "Running",
        ScheduleRunStatus::Succeeded => "Succeeded",
        ScheduleRunStatus::Failed => "Failed",
        ScheduleRunStatus::TimedOut => "Timed out",
        ScheduleRunStatus::Skipped => "Skipped",
    }
}

/// The colour of a run's status.
pub fn status_tone(status: ScheduleRunStatus) -> Tone {
    match status {
        ScheduleRunStatus::Running => Tone::Running,
        ScheduleRunStatus::Succeeded => Tone::Pass,
        ScheduleRunStatus::Failed | ScheduleRunStatus::TimedOut => Tone::Fail,
        ScheduleRunStatus::Skipped => Tone::Skipped,
    }
}

/// "manual" / "timer": who started a run.
pub fn trigger_label(trigger: ScheduleTrigger) -> &'static str {
    match trigger {
        ScheduleTrigger::Manual => "run now",
        ScheduleTrigger::Timer => "on schedule",
    }
}

/// "Claude prompt" / "Shell command".
pub fn job_label(job: &Job) -> &'static str {
    match job {
        Job::ClaudePrompt { .. } => "Claude prompt",
        Job::Shell { .. } => "Shell command",
        Job::StartSession { .. } => "Start a session",
        Job::FileIssues { .. } => "File issues",
    }
}

/// The job's prompt or command, as the run history shows it.
pub fn job_text(job: &Job) -> &str {
    match job {
        Job::ClaudePrompt { prompt, .. }
        | Job::StartSession { prompt, .. }
        | Job::FileIssues { prompt } => prompt,
        Job::Shell { command, .. } => command,
    }
}

/// Whether the job only runs in a project (the builder then requires
/// one; the daemon refuses it without).
pub fn needs_project(job: &Job) -> bool {
    matches!(job, Job::StartSession { .. } | Job::FileIssues { .. })
}

/// A filed issue's link label: "#12 Fix the flaky test", the title cut
/// to `max` characters.
pub fn issue_link_label(issue: &vibe_proto::FiledIssue, max: usize) -> String {
    let title = issue.title.trim();
    let title = if title.chars().count() > max {
        let cut: String = title.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    } else {
        title.to_string()
    };
    format!("#{} {title}", issue.number)
}

/// A run's length: "4s", "2m 05s", "1h 03m"; `None` while running.
pub fn duration_label(run: &ScheduleRun) -> Option<String> {
    let secs = (run.finished? - run.started).max(0);
    Some(if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    })
}

/// The first `n` non-blank lines of `output`, each cut to 200 chars, and
/// whether there was more.
pub fn output_preview(output: &str, n: usize) -> (Vec<String>, bool) {
    let mut lines = output.lines().filter(|l| !l.trim().is_empty());
    let first: Vec<String> = lines
        .by_ref()
        .take(n)
        .map(|l| {
            let l = l.trim_end();
            if l.chars().count() > 200 {
                let cut: String = l.chars().take(199).collect();
                format!("{cut}…")
            } else {
                l.to_string()
            }
        })
        .collect();
    (first, lines.next().is_some())
}

/// The card preview of `run`'s output: [`output_preview`] of the output,
/// or of its readable text ([`vibe_page::text_preview`]) for an `Html` run
/// (a page-kit fragment), so the card shows words, not tags.
pub fn run_preview(run: &ScheduleRun, n: usize) -> (Vec<String>, bool) {
    match run.format {
        OutputFormat::Html => output_preview(&vibe_page::text_preview(&run.output, n * 200), n),
        OutputFormat::Text => output_preview(&run.output, n),
    }
}

/// Whether the run history shows `run` as a rendered page (an `Html` run
/// with something in it) rather than as text.
pub fn shows_page(run: &ScheduleRun) -> bool {
    run.format == OutputFormat::Html && !run.output.trim().is_empty()
}

/// The builder's "Answer as a page" box for a Claude prompt: checked for a
/// new schedule (or one that was another kind of job), the saved value
/// when editing a Claude prompt.
pub fn answer_as_page_default(editing: Option<&Job>) -> bool {
    match editing {
        Some(Job::ClaudePrompt { html, .. }) => *html,
        _ => true,
    }
}

/// The run history dialog's size in a `w` × `h` window: the card's width
/// and the height of its runs / output row. It fills the window but a
/// margin (so pages get room to read without scrolling sideways), and
/// never shrinks below the old fixed 980 × 440.
pub fn history_size(w: f32, h: f32) -> (f32, f32) {
    /// Around the card, on each side.
    const MARGIN: f32 = 32.;
    /// The card's padding, title, prompt box, footer and gaps.
    const CHROME: f32 = 260.;
    let card_w = (w - 2. * MARGIN).max(980.);
    let body_h = (h - 2. * MARGIN - CHROME).max(440.);
    (card_w, body_h)
}

/// The toast for a finished run of `schedule`: "Schedule “Nightly”
/// succeeded in 4s" and whether it went well. `None` for a skipped run
/// (nothing ran), and for a timer run that succeeded on an every-N-minutes
/// schedule (that would toast all day; failures and Run now still do).
pub fn finished_toast(schedule: &Schedule, run: &ScheduleRun) -> Option<(String, bool)> {
    if run.status == ScheduleRunStatus::Succeeded
        && run.trigger == ScheduleTrigger::Timer
        && matches!(schedule.cadence, Cadence::EveryMinutes(_))
    {
        return None;
    }
    let name = &schedule.name;
    let (what, ok) = match run.status {
        ScheduleRunStatus::Succeeded => ("succeeded", true),
        ScheduleRunStatus::Failed => ("failed", false),
        ScheduleRunStatus::TimedOut => ("timed out", false),
        ScheduleRunStatus::Running | ScheduleRunStatus::Skipped => return None,
    };
    let took = duration_label(run)
        .map(|d| format!(" in {d}"))
        .unwrap_or_default();
    Some((format!("Schedule \u{201c}{name}\u{201d} {what}{took}"), ok))
}

// ---- the builder's cadence form ---------------------------------------------

/// The cadence presets the builder offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    EveryMinutes,
    EveryHours,
    Daily,
    Weekdays,
    Weekly,
    Monthly,
}

impl Preset {
    pub const ALL: [Preset; 6] = [
        Preset::EveryMinutes,
        Preset::EveryHours,
        Preset::Daily,
        Preset::Weekdays,
        Preset::Weekly,
        Preset::Monthly,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Preset::EveryMinutes => "Every N min",
            Preset::EveryHours => "Every N hours",
            Preset::Daily => "Daily",
            Preset::Weekdays => "Weekdays",
            Preset::Weekly => "Weekly",
            Preset::Monthly => "Monthly",
        }
    }

    /// It has a time of day.
    pub fn has_time(self) -> bool {
        !matches!(self, Preset::EveryMinutes | Preset::EveryHours)
    }
}

/// The builder's cadence fields, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CadenceForm {
    pub preset: Preset,
    /// N of "every N minutes/hours".
    pub every: String,
    /// "7:00".
    pub at: String,
    /// Weekly's days.
    pub days: Vec<Weekday>,
    /// Monthly's day of the month.
    pub day: String,
}

impl Default for CadenceForm {
    /// Weekdays at 9:00.
    fn default() -> Self {
        Self {
            preset: Preset::Weekdays,
            every: "15".into(),
            at: "9:00".into(),
            days: vec![Weekday::Mon],
            day: "1".into(),
        }
    }
}

impl CadenceForm {
    /// The form showing `c` (the other fields keep their defaults).
    pub fn from_cadence(c: &Cadence) -> Self {
        let mut f = Self::default();
        match c {
            Cadence::EveryMinutes(n) => {
                f.preset = Preset::EveryMinutes;
                f.every = n.to_string();
            }
            Cadence::EveryHours(n) => {
                f.preset = Preset::EveryHours;
                f.every = n.to_string();
            }
            Cadence::Daily { at } => {
                f.preset = Preset::Daily;
                f.at = at.to_string();
            }
            Cadence::Weekly { days, at } => {
                let sorted: Vec<Weekday> = Weekday::ALL
                    .into_iter()
                    .filter(|d| days.contains(d))
                    .collect();
                f.preset = if sorted == Weekday::ALL[..5] {
                    Preset::Weekdays
                } else {
                    Preset::Weekly
                };
                f.days = sorted;
                f.at = at.to_string();
            }
            Cadence::Monthly { day, at } => {
                f.preset = Preset::Monthly;
                f.day = day.to_string();
                f.at = at.to_string();
            }
        }
        f
    }

    /// Switch preset; "every N hours" resets an N too big for it.
    pub fn set_preset(&mut self, preset: Preset) {
        if preset == Preset::EveryHours && self.every.trim().parse::<u32>().is_ok_and(|n| n > 23) {
            self.every = "1".into();
        }
        self.preset = preset;
    }

    /// Weekly: turn `day` on or off.
    pub fn toggle_day(&mut self, day: Weekday) {
        if let Some(i) = self.days.iter().position(|d| *d == day) {
            self.days.remove(i);
        } else {
            self.days.push(day);
        }
    }

    /// The cadence, or what's wrong with the fields.
    pub fn to_cadence(&self) -> Result<Cadence, String> {
        let number = |what: &str, text: &str| {
            text.trim()
                .parse::<u32>()
                .map_err(|_| format!("{what}: enter a number"))
        };
        let at = || parse_time(&self.at);
        let c = match self.preset {
            Preset::EveryMinutes => Cadence::EveryMinutes(number("Minutes", &self.every)?),
            Preset::EveryHours => Cadence::EveryHours(number("Hours", &self.every)?),
            Preset::Daily => Cadence::Daily { at: at()? },
            Preset::Weekdays => Cadence::Weekly {
                days: Weekday::ALL[..5].to_vec(),
                at: at()?,
            },
            Preset::Weekly => Cadence::Weekly {
                days: Weekday::ALL
                    .into_iter()
                    .filter(|d| self.days.contains(d))
                    .collect(),
                at: at()?,
            },
            Preset::Monthly => {
                let day = number("Day of the month", &self.day)?;
                Cadence::Monthly {
                    day: u8::try_from(day).unwrap_or(u8::MAX),
                    at: at()?,
                }
            }
        };
        c.validate()?;
        Ok(c)
    }
}

/// A time of day as typed: "7", "7:00", "07:05", "19:30", "7pm", "7:30 am".
pub fn parse_time(text: &str) -> Result<TimeOfDay, String> {
    let bad = || {
        format!(
            "\u{201c}{}\u{201d} is not a time: use 24-hour H:MM, like 7:00 or 19:30",
            text.trim()
        )
    };
    let t = text.trim().to_ascii_lowercase();
    let (t, meridiem) = if let Some(rest) = t.strip_suffix("am") {
        (rest.trim_end().to_string(), Some(false))
    } else if let Some(rest) = t.strip_suffix("pm") {
        (rest.trim_end().to_string(), Some(true))
    } else {
        (t, None)
    };
    let (h, m) = t.split_once(':').unwrap_or((t.as_str(), "0"));
    if h.is_empty() || h.len() > 2 || m.is_empty() || m.len() > 2 {
        return Err(bad());
    }
    let (Ok(mut hour), Ok(minute)) = (h.parse::<u8>(), m.parse::<u8>()) else {
        return Err(bad());
    };
    if let Some(pm) = meridiem {
        if !(1..=12).contains(&hour) {
            return Err(bad());
        }
        hour = match (hour, pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, true) => h + 12,
            (h, false) => h,
        };
    }
    if hour > 23 || minute > 59 {
        return Err(bad());
    }
    Ok(TimeOfDay::new(hour, minute))
}

fn chrono_weekday(d: Weekday) -> chrono::Weekday {
    match d {
        Weekday::Mon => chrono::Weekday::Mon,
        Weekday::Tue => chrono::Weekday::Tue,
        Weekday::Wed => chrono::Weekday::Wed,
        Weekday::Thu => chrono::Weekday::Thu,
        Weekday::Fri => chrono::Weekday::Fri,
        Weekday::Sat => chrono::Weekday::Sat,
        Weekday::Sun => chrono::Weekday::Sun,
    }
}

/// The next `n` times `cadence` fires strictly after `after`, on the same
/// wall clock as `after` (the host's), as cron reads it: every N minutes
/// on the minutes divisible by N, every N hours on the hour at the hours
/// divisible by N, monthly skipping months without the day. Assumes
/// [`Cadence::validate`] passed.
pub fn next_fires(cadence: &Cadence, after: NaiveDateTime, n: usize) -> Vec<NaiveDateTime> {
    let mut out = Vec::with_capacity(n);
    // The first whole minute after `after`.
    let mut t = after
        .with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(after)
        + Duration::minutes(1);
    match cadence {
        Cadence::EveryMinutes(0) | Cadence::EveryHours(0) => {}
        Cadence::EveryMinutes(m) => {
            // At most an hour of minutes per fire.
            for _ in 0..(n * 60) {
                if out.len() == n {
                    break;
                }
                if t.minute().is_multiple_of(*m) {
                    out.push(t);
                }
                t += Duration::minutes(1);
            }
        }
        Cadence::EveryHours(h) => {
            if t.minute() != 0 {
                t = t.with_minute(0).unwrap_or(t) + Duration::hours(1);
            }
            for _ in 0..(n * 24) {
                if out.len() == n {
                    break;
                }
                if t.hour().is_multiple_of(*h) {
                    out.push(t);
                }
                t += Duration::hours(1);
            }
        }
        Cadence::Daily { at } | Cadence::Weekly { at, .. } | Cadence::Monthly { at, .. } => {
            let Some(time) = NaiveTime::from_hms_opt(at.hour.into(), at.minute.into(), 0) else {
                return out;
            };
            let fires_on = |d: NaiveDate| match cadence {
                Cadence::Weekly { days, .. } => {
                    days.iter().any(|w| chrono_weekday(*w) == d.weekday())
                }
                Cadence::Monthly { day, .. } => d.day() == u32::from(*day),
                _ => true,
            };
            let mut day = after.date();
            // A day-31 schedule waits at most two months per fire.
            for _ in 0..(n * 62 + 1) {
                if out.len() == n {
                    break;
                }
                let at = day.and_time(time);
                if at > after && fires_on(day) {
                    out.push(at);
                }
                let Some(next) = day.succ_opt() else {
                    break;
                };
                day = next;
            }
        }
    }
    out
}

/// "Mon Dec 28, 7:00", with "Today" / "Tomorrow" for those days.
pub fn fire_label(at: NaiveDateTime, now: NaiveDateTime) -> String {
    let time = format!("{}:{:02}", at.hour(), at.minute());
    let today = now.date();
    if at.date() == today {
        format!("Today {time}")
    } else if Some(at.date()) == today.succ_opt() {
        format!("Tomorrow {time}")
    } else {
        format!("{} {time}", at.format("%a %b %-d,"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    fn at(h: u8, m: u8) -> TimeOfDay {
        TimeOfDay::new(h, m)
    }

    #[test]
    fn times_parse_in_24h_and_am_pm() {
        assert_eq!(parse_time("7"), Ok(at(7, 0)));
        assert_eq!(parse_time(" 7:05 "), Ok(at(7, 5)));
        assert_eq!(parse_time("19:30"), Ok(at(19, 30)));
        assert_eq!(parse_time("7pm"), Ok(at(19, 0)));
        assert_eq!(parse_time("12:15 AM"), Ok(at(0, 15)));
        assert_eq!(parse_time("12pm"), Ok(at(12, 0)));
        for bad in ["", "24:00", "7:60", "x", "13pm", "7:5:0", "123", ":30"] {
            assert!(parse_time(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn form_round_trips_each_preset() {
        use Weekday::*;
        let cases = [
            (Cadence::EveryMinutes(15), Preset::EveryMinutes),
            (Cadence::EveryHours(6), Preset::EveryHours),
            (Cadence::Daily { at: at(19, 5) }, Preset::Daily),
            (
                Cadence::Weekly {
                    days: vec![Mon, Tue, Wed, Thu, Fri],
                    at: at(7, 0),
                },
                Preset::Weekdays,
            ),
            (
                Cadence::Weekly {
                    days: vec![Mon, Fri],
                    at: at(8, 30),
                },
                Preset::Weekly,
            ),
            (
                Cadence::Monthly {
                    day: 1,
                    at: at(9, 0),
                },
                Preset::Monthly,
            ),
        ];
        for (c, p) in cases {
            let f = CadenceForm::from_cadence(&c);
            assert_eq!(f.preset, p, "{c:?}");
            assert_eq!(f.to_cadence(), Ok(c));
        }
    }

    #[test]
    fn form_errors_say_what_to_fix() {
        let mut f = CadenceForm {
            preset: Preset::EveryMinutes,
            every: "abc".into(),
            ..CadenceForm::default()
        };
        assert!(f.to_cadence().unwrap_err().contains("number"));
        f.every = "90".into();
        assert!(f.to_cadence().unwrap_err().contains("1 to 59"));
        f.set_preset(Preset::EveryHours);
        assert_eq!(f.to_cadence(), Ok(Cadence::EveryHours(1)));
        f.preset = Preset::Weekly;
        f.days.clear();
        assert!(f.to_cadence().unwrap_err().contains("at least one day"));
        f.toggle_day(Weekday::Sun);
        f.toggle_day(Weekday::Wed);
        assert_eq!(
            f.to_cadence(),
            Ok(Cadence::Weekly {
                days: vec![Weekday::Wed, Weekday::Sun],
                at: at(9, 0)
            })
        );
        f.toggle_day(Weekday::Sun);
        assert_eq!(f.days, [Weekday::Wed]);
        f.preset = Preset::Monthly;
        f.day = "40".into();
        assert!(f.to_cadence().unwrap_err().contains("1 to 31"));
        f.day = "300".into();
        assert!(f.to_cadence().is_err());
        f.day = "15".into();
        f.at = "25:00".into();
        assert!(f.to_cadence().unwrap_err().contains("not a time"));
    }

    #[test]
    fn next_fires_follow_cron() {
        // Sunday Dec 27 2026, 10:07:30.
        let now = dt(2026, 12, 27, 10, 7) + Duration::seconds(30);
        assert_eq!(
            next_fires(&Cadence::EveryMinutes(15), now, 3),
            [
                dt(2026, 12, 27, 10, 15),
                dt(2026, 12, 27, 10, 30),
                dt(2026, 12, 27, 10, 45)
            ]
        );
        assert_eq!(
            next_fires(&Cadence::EveryMinutes(1), now, 2),
            [dt(2026, 12, 27, 10, 8), dt(2026, 12, 27, 10, 9)]
        );
        // */59 fires at :00 and :59 of each hour.
        assert_eq!(
            next_fires(&Cadence::EveryMinutes(59), now, 2),
            [dt(2026, 12, 27, 10, 59), dt(2026, 12, 27, 11, 0)]
        );
        assert_eq!(
            next_fires(&Cadence::EveryHours(6), now, 3),
            [
                dt(2026, 12, 27, 12, 0),
                dt(2026, 12, 27, 18, 0),
                dt(2026, 12, 28, 0, 0)
            ]
        );
        assert_eq!(
            next_fires(&Cadence::EveryHours(23), now, 2),
            [dt(2026, 12, 27, 23, 0), dt(2026, 12, 28, 0, 0)]
        );
        // Exactly on a fire time: that one has passed.
        assert_eq!(
            next_fires(
                &Cadence::Daily { at: at(10, 7) },
                dt(2026, 12, 27, 10, 7),
                2
            ),
            [dt(2026, 12, 28, 10, 7), dt(2026, 12, 29, 10, 7)]
        );
        assert_eq!(
            next_fires(&Cadence::Daily { at: at(19, 0) }, now, 1),
            [dt(2026, 12, 27, 19, 0)]
        );
        let weekdays = Cadence::Weekly {
            days: Weekday::ALL[..5].to_vec(),
            at: at(7, 0),
        };
        // Sunday → Mon, Tue, Wed.
        assert_eq!(
            next_fires(&weekdays, now, 3),
            [
                dt(2026, 12, 28, 7, 0),
                dt(2026, 12, 29, 7, 0),
                dt(2026, 12, 30, 7, 0)
            ]
        );
        // The 31st skips February (and the 30-day months).
        let monthly = Cadence::Monthly {
            day: 31,
            at: at(9, 0),
        };
        assert_eq!(
            next_fires(&monthly, dt(2027, 1, 31, 12, 0), 3),
            [
                dt(2027, 3, 31, 9, 0),
                dt(2027, 5, 31, 9, 0),
                dt(2027, 7, 31, 9, 0)
            ]
        );
    }

    #[test]
    fn fire_labels_name_today_and_tomorrow() {
        let now = dt(2026, 12, 27, 10, 0);
        assert_eq!(fire_label(dt(2026, 12, 27, 19, 5), now), "Today 19:05");
        assert_eq!(fire_label(dt(2026, 12, 28, 7, 0), now), "Tomorrow 7:00");
        assert_eq!(fire_label(dt(2026, 12, 30, 7, 0), now), "Wed Dec 30, 7:00");
    }

    fn info(id: &str, name: &str) -> ScheduleInfo {
        ScheduleInfo {
            schedule: Schedule {
                id: id.into(),
                name: name.into(),
                enabled: true,
                cadence: Cadence::EveryHours(1),
                job: Job::Shell {
                    command: "true".into(),
                    cwd: None,
                },
                project_id: None,
                created_at: 0,
                timeout_secs: 0,
                notify: true,
            },
            describe: "Every hour".into(),
            last_run: None,
            running: false,
        }
    }

    fn run(schedule: &str, id: &str, status: ScheduleRunStatus, started: i64) -> ScheduleRun {
        ScheduleRun {
            id: id.into(),
            schedule_id: schedule.into(),
            trigger: ScheduleTrigger::Timer,
            started,
            finished: (status != ScheduleRunStatus::Running).then_some(started + 65),
            status,
            output: String::new(),
            exit_code: None,
            session_id: None,
            issues: Vec::new(),
            format: vibe_proto::OutputFormat::Text,
        }
    }

    #[test]
    fn started_and_finished_runs_update_the_card() {
        let mut list = vec![info("a", "A"), info("b", "B")];
        let r1 = run("a", "1", ScheduleRunStatus::Running, 100);
        assert!(apply_started(&mut list, &r1));
        assert!(list[0].running);
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "1");

        // A second fire while it runs is skipped: the running one stays.
        let skipped = run("a", "2", ScheduleRunStatus::Skipped, 110);
        assert!(apply_finished(&mut list, &skipped));
        assert!(list[0].running);
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "1");

        let done = run("a", "1", ScheduleRunStatus::Succeeded, 100);
        assert!(apply_finished(&mut list, &done));
        assert!(!list[0].running);
        assert_eq!(
            list[0].last_run.as_ref().unwrap().status,
            ScheduleRunStatus::Succeeded
        );

        // Not running any more: a skipped run is the latest news.
        assert!(apply_finished(&mut list, &skipped));
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "2");

        assert!(!apply_started(
            &mut list,
            &run("zz", "9", ScheduleRunStatus::Running, 1)
        ));
        assert!(!list[1].running);
    }

    #[test]
    fn feed_puts_running_then_newest_then_never_run() {
        let mut list = vec![info("a", "alpha"), info("b", "Beta"), info("c", "gamma")];
        list[0].last_run = Some(run("a", "1", ScheduleRunStatus::Failed, 100));
        list[2].last_run = Some(run("c", "1", ScheduleRunStatus::Succeeded, 200));
        let names = |v: Vec<&ScheduleInfo>| {
            v.iter()
                .map(|i| i.schedule.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(feed_order(&list)), ["gamma", "alpha", "Beta"]);
        list[1].running = true;
        assert_eq!(names(feed_order(&list)), ["Beta", "gamma", "alpha"]);
    }

    #[test]
    fn preview_skips_blank_lines_and_says_when_there_is_more() {
        let (lines, more) = output_preview("\n  \nfirst\n\nsecond  \nthird\n", 2);
        assert_eq!(lines, ["first", "second"]);
        assert!(more);
        let (lines, more) = output_preview("only\n", 4);
        assert_eq!(lines, ["only"]);
        assert!(!more);
        let long = "x".repeat(300);
        let (lines, _) = output_preview(&long, 1);
        assert_eq!(lines[0].chars().count(), 200);
        assert!(lines[0].ends_with('…'));
    }

    #[test]
    fn durations_and_toasts_read_well() {
        let mut r = run("a", "1", ScheduleRunStatus::Succeeded, 0);
        r.finished = Some(4);
        assert_eq!(duration_label(&r).as_deref(), Some("4s"));
        r.finished = Some(125);
        assert_eq!(duration_label(&r).as_deref(), Some("2m 05s"));
        r.finished = Some(3780);
        assert_eq!(duration_label(&r).as_deref(), Some("1h 03m"));
        r.finished = None;
        assert_eq!(duration_label(&r), None);

        let mut nightly = info("a", "Nightly").schedule;
        let done = run("a", "1", ScheduleRunStatus::Failed, 0);
        assert_eq!(
            finished_toast(&nightly, &done),
            Some((
                "Schedule \u{201c}Nightly\u{201d} failed in 1m 05s".into(),
                false
            ))
        );
        let ok = run("a", "1", ScheduleRunStatus::Succeeded, 0);
        assert!(finished_toast(&nightly, &ok).unwrap().1);
        let skipped = run("a", "1", ScheduleRunStatus::Skipped, 0);
        assert_eq!(finished_toast(&nightly, &skipped), None);

        // Every few minutes: only failures and Run now toast.
        nightly.cadence = Cadence::EveryMinutes(5);
        assert_eq!(finished_toast(&nightly, &ok), None);
        assert!(finished_toast(&nightly, &done).is_some());
        let manual = ScheduleRun {
            trigger: ScheduleTrigger::Manual,
            ..ok.clone()
        };
        assert!(finished_toast(&nightly, &manual).is_some());
    }

    #[test]
    fn issue_links_and_project_rules() {
        let issue = vibe_proto::FiledIssue {
            number: 12,
            title: "  Fix the flaky login test on CI  ".into(),
            url: "https://github.com/o/r/issues/12".into(),
        };
        assert_eq!(
            issue_link_label(&issue, 60),
            "#12 Fix the flaky login test on CI"
        );
        assert_eq!(issue_link_label(&issue, 10), "#12 Fix the f…");
        let prompt = || "p".to_string();
        assert!(needs_project(&Job::FileIssues { prompt: prompt() }));
        assert!(needs_project(&Job::StartSession {
            prompt: prompt(),
            agent: None
        }));
        assert!(!needs_project(&Job::ClaudePrompt {
            prompt: prompt(),
            html: true
        }));
        assert_eq!(job_text(&Job::FileIssues { prompt: prompt() }), "p");
        assert_eq!(
            job_label(&Job::FileIssues { prompt: prompt() }),
            "File issues"
        );
    }

    #[test]
    fn html_runs_preview_as_text_and_show_as_a_page() {
        let fragment = "<h1>CI this week</h1>\n<p><strong>41</strong> runs, 2 failed.</p>\n\
                        <table><tr><th>Workflow</th><th>Runs</th></tr>\
                        <tr><td>build</td><td>18</td></tr></table>";
        let mut r = run("a", "1", ScheduleRunStatus::Succeeded, 100);
        r.output = fragment.into();
        r.format = OutputFormat::Html;
        // The card reads the page's words, never its tags.
        let (lines, more) = run_preview(&r, 3);
        assert_eq!(lines[0], "CI this week");
        assert!(lines[1].contains("41 runs, 2 failed."), "{lines:?}");
        assert!(
            lines[2].contains("Workflow") && lines[2].contains("Runs"),
            "{lines:?}"
        );
        assert!(more);
        assert!(lines.iter().all(|l| !l.contains('<')), "{lines:?}");
        assert!(shows_page(&r));

        // The same output marked Text (an old run, or a long Html run the
        // daemon already cut to its preview) stays as it is.
        r.format = OutputFormat::Text;
        let (lines, _) = run_preview(&r, 2);
        assert_eq!(lines[0], "<h1>CI this week</h1>");
        assert!(!shows_page(&r));
        assert_eq!(run_preview(&r, 4), output_preview(fragment, 4));

        // An empty Html run (still running) has no page to show.
        r.format = OutputFormat::Html;
        r.output = "  \n".into();
        assert!(!shows_page(&r));
        assert_eq!(run_preview(&r, 4), (Vec::<String>::new(), false));
    }

    #[test]
    fn the_history_fills_the_window_but_never_shrinks() {
        assert_eq!(history_size(1920., 1080.), (1856., 756.));
        // Small windows keep the old size.
        assert_eq!(history_size(800., 600.), (980., 440.));
    }

    #[test]
    fn answer_as_a_page_is_on_for_new_schedules_and_kept_on_edits() {
        let prompt = || "p".to_string();
        assert!(answer_as_page_default(None));
        assert!(answer_as_page_default(Some(&Job::ClaudePrompt {
            prompt: prompt(),
            html: true
        })));
        assert!(!answer_as_page_default(Some(&Job::ClaudePrompt {
            prompt: prompt(),
            html: false
        })));
        // A shell job turned into a Claude prompt starts checked.
        assert!(answer_as_page_default(Some(&Job::Shell {
            command: prompt(),
            cwd: None
        })));
    }
}
