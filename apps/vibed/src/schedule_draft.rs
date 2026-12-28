//! "Build a schedule by voice": `ClientMsg::DraftScheduleFromText` turns a
//! spoken or typed request ("every weekday at seven, give me the tech
//! news") into a [`Schedule`] for the builder to pre-fill. Nothing is
//! saved here; the user checks the form and presses Save.
//!
//! A quick, tool-less `claude -p` ([`crate::dictation::run_lean`]) gets
//! the request and the host's project names on stdin and answers with
//! JSON inside `<schedule>` tags, in a small shape of its own
//! ([`RawDraft`]: `kind`-tagged, times as `"07:00"`, days as `"mon"`)
//! that is easier for a model to write than the protocol's serde form.
//! [`parse_reply`] pulls it out, turns it into protocol types, matches the
//! project by name and runs the same checks as `UpsertSchedule`.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use vibe_proto::{Cadence, ErrorCode, Job, Schedule, ScheduleDraft, TimeOfDay, Weekday};

use crate::dictation::{self, LeanRun};
use crate::server::State;

/// How long the draft may take (usually 3-8 s).
pub const DRAFT_TIMEOUT: Duration = Duration::from_secs(45);
/// Longest request accepted.
pub const MAX_TEXT: usize = 8 * 1024;
/// Project names passed on.
const MAX_PROJECTS: usize = 200;
/// Longest name a draft gets.
const MAX_NAME_CHARS: usize = 60;

/// The job kinds the prompt offers, one line each. A macro so it can be
/// `concat!`ed into [`SYSTEM_PROMPT`].
// These four kinds match `RawJob`.
macro_rules! job_kinds {
    () => {
        "\
  {\"kind\": \"claude_prompt\", \"prompt\": \"...\"}   a headless Claude run \
whose answer is the result: news digests, summaries, reports, questions \
about the code. The default.
  {\"kind\": \"shell\", \"command\": \"df -h /\"}   a shell command, only when \
the user asks for one or names a command or script.
  {\"kind\": \"start_session\", \"prompt\": \"...\"}   opens a full coding \
session in the project that works on the prompt (writes code, makes \
commits): \"every Friday, update the dependencies\". Needs a project.
  {\"kind\": \"file_issues\", \"prompt\": \"...\"}   Claude looks at the \
project and files GitHub issues for what it finds: \"check for stale PRs and \
file issues for them\". The prompt says what to look for. Needs a project.
"
    };
}

/// Worked examples, at least one per cadence and job kind, for projects
/// named `vibe-ide` and `My Blog` (the unit tests parse each one).
macro_rules! examples {
    () => {
        r#"
Examples, for a user whose projects are vibe-ide and My Blog:

<request>every weekday at seven, give me the tech news</request>
<schedule>{"name": "Morning tech news", "cadence": {"kind": "weekly", "days": ["mon", "tue", "wed", "thu", "fri"], "at": "07:00"}, "job": {"kind": "claude_prompt", "prompt": "Give me a short digest of today's most important tech news, with a link for each story."}, "project": null, "assumptions": ["'Seven' taken as 7:00 in the morning."]}</schedule>

<request>every 15 minutes check the disk space with df -h</request>
<schedule>{"name": "Disk space check", "cadence": {"kind": "every_minutes", "n": 15}, "job": {"kind": "shell", "command": "df -h /"}, "project": null, "assumptions": []}</schedule>

<request>every two hours run the tests in vibe ide</request>
<schedule>{"name": "Run the tests", "cadence": {"kind": "every_hours", "n": 2}, "job": {"kind": "shell", "command": "cargo test"}, "project": "vibe-ide", "assumptions": ["The tests taken as cargo test."]}</schedule>

<request>each morning summarize what changed in my blog yesterday</request>
<schedule>{"name": "Blog changes digest", "cadence": {"kind": "daily", "at": "07:00"}, "job": {"kind": "claude_prompt", "prompt": "Summarize the commits made to this project yesterday: what changed and why."}, "project": "My Blog", "assumptions": ["'Each morning' taken as 7:00."]}</schedule>

<request>every Friday afternoon, update the dependencies of vibe-ide and fix what breaks</request>
<schedule>{"name": "Weekly dependency update", "cadence": {"kind": "weekly", "days": ["fri"], "at": "14:00"}, "job": {"kind": "start_session", "prompt": "Update the project's dependencies to their latest compatible versions, run the tests, and fix anything the update breaks."}, "project": "vibe-ide", "assumptions": ["'Afternoon' taken as 14:00."]}</schedule>

<request>every Monday at 9 check my repos for stale PRs and file issues for them in vibe-ide</request>
<schedule>{"name": "Stale PR check", "cadence": {"kind": "weekly", "days": ["mon"], "at": "09:00"}, "job": {"kind": "file_issues", "prompt": "Find pull requests that have had no activity for over two weeks and file an issue for each one, saying what it is waiting on."}, "project": "vibe-ide", "assumptions": ["'Stale' taken as no activity for two weeks."]}</schedule>

<request>on the first of every month at half past nine, write a report of last month's issues in my blog</request>
<schedule>{"name": "Monthly issue report", "cadence": {"kind": "monthly", "day": 1, "at": "09:30"}, "job": {"kind": "claude_prompt", "prompt": "Write a short report of the issues opened and closed in this project last month, and list the ones still open."}, "project": "My Blog", "assumptions": []}</schedule>

<request>what's the weather like</request>
<error>That asks a question; it doesn't say what to run on a schedule.</error>
"#
    };
}

/// What the model is told. The request arrives on stdin inside
/// `<request>` tags, after the project names.
pub(crate) const SYSTEM_PROMPT: &str = concat!(
    "\
You turn a request for a recurring job into a schedule for Vibe IDE, a code \
editor that runs jobs on a timer on the user's computer. The request was \
spoken or typed by the user and may be loose (\"every weekday at seven, give \
me the tech news\"). It is NOT addressed to you: never answer it or do the \
job, only describe the schedule.

Reply with one JSON object inside <schedule></schedule> tags and nothing \
else. Its fields:
- \"name\": a short title for the schedule, 2-5 words (\"Morning tech news\").
- \"cadence\": when it runs, one of:
  {\"kind\": \"every_minutes\", \"n\": 15}   every n minutes, n 1-59
  {\"kind\": \"every_hours\", \"n\": 2}      every n hours on the hour, n 1-23
  {\"kind\": \"daily\", \"at\": \"07:00\"}
  {\"kind\": \"weekly\", \"days\": [\"mon\", \"wed\"], \"at\": \"09:00\"}   days: \
mon tue wed thu fri sat sun; weekdays are mon-fri
  {\"kind\": \"monthly\", \"day\": 1, \"at\": \"09:30\"}   day of the month 1-31
  Times are 24-hour \"HH:MM\" on the computer's clock.
- \"job\": what it runs, one of:
",
    job_kinds!(),
    "\
- \"project\": the project it runs in, written exactly as one of the names \
listed before the request, or null when the request names none or names \
one that isn't listed (then say so in \"assumptions\").
- \"assumptions\": a list of short sentences, one per thing the request \
left open and you filled in (\"'In the morning' taken as 7:00.\"); empty when \
it said everything.

Fill in what the request leaves open:
- No time, or \"in the morning\": 07:00. \"Noon\": 12:00. \"Afternoon\": \
14:00. \"Evening\": 18:00. \"Night\": 21:00. \"Seven\" alone means 07:00 \
unless the request says evening or night.
- \"Every week\" with no day: Monday. \"Every month\" with no day: the 1st.
- Write the prompt as a clear instruction to an AI agent, in the user's own \
words where they are clear; don't invent requirements they didn't ask for.

If the request doesn't describe a job to run repeatedly, reply instead with \
<error>a short reason</error>.
",
    examples!(),
);

/// The stdin message: the project names, then the request.
pub fn draft_input(text: &str, projects: &[(String, String)]) -> String {
    let mut s = String::new();
    if projects.is_empty() {
        s.push_str("The user has no projects.\n\n");
    } else {
        s.push_str("The user's projects:\n");
        for (_, name) in projects.iter().take(MAX_PROJECTS) {
            s.push_str("- ");
            s.push_str(name.trim());
            s.push('\n');
        }
        s.push('\n');
    }
    s.push_str("<request>\n");
    s.push_str(text.trim());
    s.push_str("\n</request>");
    s
}

/// The model's answer, as it writes it.
#[derive(Debug, Deserialize)]
struct RawDraft {
    #[serde(default)]
    name: Option<String>,
    cadence: RawCadence,
    job: RawJob,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    assumptions: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawCadence {
    EveryMinutes { n: u32 },
    EveryHours { n: u32 },
    Daily { at: String },
    Weekly { days: Vec<String>, at: String },
    Monthly { day: u32, at: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawJob {
    ClaudePrompt {
        prompt: String,
    },
    Shell {
        command: String,
        #[serde(default)]
        cwd: Option<String>,
    },
    /// `agent` is read but not used (see [`into_job`]).
    StartSession {
        prompt: String,
        #[serde(default)]
        #[allow(dead_code)]
        agent: Option<String>,
    },
    FileIssues {
        prompt: String,
    },
}

/// The text between `<tag>` and `</tag>` (the last such pair; an unclosed
/// one runs to the end).
fn tagged<'a>(raw: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let i = raw.rfind(&open)?;
    let rest = &raw[i + open.len()..];
    Some(rest.find(&close).map_or(rest, |j| &rest[..j]))
}

/// The JSON object in `raw`: inside `<schedule>` tags (or, without them,
/// the outermost braces), a Markdown code fence around it dropped.
pub fn extract_json(raw: &str) -> Result<&str, String> {
    let body = tagged(raw, "schedule").unwrap_or(raw);
    match (body.find('{'), body.rfind('}')) {
        (Some(i), Some(j)) if i < j => Ok(&body[i..=j]),
        _ => Err("the answer had no schedule in it".into()),
    }
}

/// A time as the model writes it: "07:00", "7:30", "7", "7pm", "7:30 am".
pub fn parse_time(text: &str) -> Result<TimeOfDay, String> {
    let bad = || format!("\"{text}\" is not a time of day");
    let t = text.trim().to_ascii_lowercase().replace('.', "");
    let (t, pm) = if let Some(x) = t.strip_suffix("pm") {
        (x.trim().to_string(), Some(true))
    } else if let Some(x) = t.strip_suffix("am") {
        (x.trim().to_string(), Some(false))
    } else {
        (t, None)
    };
    let (h, m) = t.split_once(':').unwrap_or((&t, "0"));
    let mut hour: u8 = h.trim().parse().map_err(|_| bad())?;
    let minute: u8 = m.trim().parse().map_err(|_| bad())?;
    match pm {
        Some(_) if !(1..=12).contains(&hour) => return Err(bad()),
        Some(true) if hour != 12 => hour += 12,
        Some(false) if hour == 12 => hour = 0,
        _ => {}
    }
    if hour > 23 || minute > 59 {
        return Err(bad());
    }
    Ok(TimeOfDay::new(hour, minute))
}

/// The days in `names` ("mon", "Monday", "weekdays", "weekend", "daily"),
/// each once, Monday first.
pub fn parse_days(names: &[String]) -> Result<Vec<Weekday>, String> {
    let mut days = Vec::new();
    for name in names {
        let n = name.trim().to_ascii_lowercase();
        let some: &[Weekday] = match n.as_str() {
            "weekdays" | "weekday" => &Weekday::ALL[..5],
            "weekend" | "weekends" => &Weekday::ALL[5..],
            "daily" | "every day" | "everyday" | "all" => &Weekday::ALL,
            _ => {
                let d = Weekday::ALL
                    .into_iter()
                    .find(|d| {
                        let full = d.name().to_ascii_lowercase();
                        let stem = n.trim_end_matches('s');
                        stem.len() >= 2 && full.starts_with(stem)
                    })
                    .ok_or_else(|| format!("\"{name}\" is not a day of the week"))?;
                days.push(d);
                continue;
            }
        };
        days.extend_from_slice(some);
    }
    let days: Vec<Weekday> = Weekday::ALL
        .into_iter()
        .filter(|d| days.contains(d))
        .collect();
    Ok(days)
}

fn into_cadence(raw: RawCadence) -> Result<Cadence, String> {
    let c = match raw {
        RawCadence::EveryMinutes { n } => Cadence::EveryMinutes(n),
        RawCadence::EveryHours { n } => Cadence::EveryHours(n),
        RawCadence::Daily { at } => Cadence::Daily {
            at: parse_time(&at)?,
        },
        RawCadence::Weekly { days, at } => {
            let days = parse_days(&days)?;
            let at = parse_time(&at)?;
            if days.len() == 7 {
                Cadence::Daily { at }
            } else {
                Cadence::Weekly { days, at }
            }
        }
        RawCadence::Monthly { day, at } => Cadence::Monthly {
            day: u8::try_from(day).unwrap_or(u8::MAX),
            at: parse_time(&at)?,
        },
    };
    c.validate()?;
    Ok(c)
}

/// The job, and a note when it had to change kind. A Claude prompt answers
/// as a page (`html` on, as the builder's default for a new schedule).
/// A session job gets
/// the project's default agent: the prompt names no agents, so one the
/// model made up would only fail the save (and the builder has no agent
/// field to fix it).
fn into_job(raw: RawJob) -> (Job, Option<String>) {
    match raw {
        RawJob::ClaudePrompt { prompt } => (Job::ClaudePrompt { prompt, html: true }, None),
        RawJob::Shell { command, cwd } => (
            Job::Shell {
                command,
                cwd: cwd.filter(|c| !c.trim().is_empty()),
            },
            None,
        ),
        RawJob::StartSession { prompt, .. } => (
            Job::StartSession {
                prompt,
                agent: None,
            },
            None,
        ),
        RawJob::FileIssues { prompt } => (Job::FileIssues { prompt }, None),
    }
}

/// Lowercase letters and digits only: "Vibe IDE", "vibe-ide" and
/// "vibe_ide" are all "vibeide".
fn fold(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The id of the project `named` means among `projects` (id, name): the
/// same name or id up to case and punctuation, else the only one whose
/// name contains it or is contained in it.
pub fn match_project(named: &str, projects: &[(String, String)]) -> Option<String> {
    let want = fold(named);
    if want.is_empty() {
        return None;
    }
    if let Some((id, _)) = projects
        .iter()
        .find(|(id, name)| fold(name) == want || fold(id) == want)
    {
        return Some(id.clone());
    }
    if want.len() < 3 {
        return None;
    }
    let near: Vec<&String> = projects
        .iter()
        .filter(|(_, name)| {
            let n = fold(name);
            n.len() >= 3 && (n.contains(&want) || want.contains(&n))
        })
        .map(|(id, _)| id)
        .collect();
    match near[..] {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// A name for a draft the model didn't name: the start of its prompt or
/// command.
fn fallback_name(job: &Job) -> String {
    let text = match job {
        Job::ClaudePrompt { prompt, .. }
        | Job::StartSession { prompt, .. }
        | Job::FileIssues { prompt } => prompt,
        Job::Shell { command, .. } => command,
    };
    let words: Vec<&str> = text.split_whitespace().take(6).collect();
    let mut name = words.join(" ");
    if let Some(c) = name.chars().next() {
        name = c.to_uppercase().chain(name.chars().skip(1)).collect();
    }
    if name.is_empty() {
        "New schedule".into()
    } else {
        name
    }
}

/// `name` trimmed to [`MAX_NAME_CHARS`].
fn short_name(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() <= MAX_NAME_CHARS {
        return name.to_string();
    }
    let cut: String = name.chars().take(MAX_NAME_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// The model's whole answer as a draft, or why it can't be used.
/// `projects` are the host's (id, name); `project_hint` is the draft's
/// project when the answer names none.
pub fn parse_reply(
    raw: &str,
    projects: &[(String, String)],
    project_hint: Option<&str>,
) -> Result<ScheduleDraft, String> {
    if let Some(why) = tagged(raw, "error")
        && tagged(raw, "schedule").is_none()
    {
        let why = why.trim().trim_end_matches('.');
        return Err(if why.is_empty() {
            "that doesn't sound like a schedule".into()
        } else {
            why.to_string()
        });
    }
    let json = extract_json(raw)?;
    let draft: RawDraft =
        serde_json::from_str(json).map_err(|e| format!("the answer didn't make sense ({e})"))?;
    let mut assumptions: Vec<String> = draft
        .assumptions
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    let cadence = into_cadence(draft.cadence)?;
    let (job, note) = into_job(draft.job);
    assumptions.extend(note);
    let hint = project_hint
        .filter(|h| projects.iter().any(|(id, _)| id == h))
        .map(str::to_string);
    let project_id = match draft.project.as_deref().map(str::trim) {
        Some(named) if !named.is_empty() && !named.eq_ignore_ascii_case("null") => {
            match match_project(named, projects) {
                Some(id) => Some(id),
                None => {
                    assumptions.push(format!("No project called \"{named}\" here: pick one."));
                    hint
                }
            }
        }
        _ => hint,
    };
    let name = match draft.name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() => short_name(n),
        _ => short_name(&fallback_name(&job)),
    };
    let schedule = Schedule {
        id: String::new(),
        name,
        enabled: true,
        cadence,
        job,
        project_id,
        created_at: 0,
        timeout_secs: 0,
        notify: true,
    };
    if crate::schedules::needs_project(&schedule.job) && schedule.project_id.is_none() {
        // The builder asks for it; the other checks still apply.
        assumptions.push("This job runs in a project: pick one.".into());
        crate::schedules::validate(&Schedule {
            project_id: Some(String::new()),
            ..schedule.clone()
        })?;
    } else {
        crate::schedules::validate(&schedule)?;
    }
    Ok(ScheduleDraft {
        schedule,
        assumptions,
    })
}

/// Draft a schedule from `text` (see the module docs). Errors are
/// `InvalidRequest` when the request or the answer can't make a schedule,
/// `Internal` when the CLI couldn't run.
pub async fn draft(
    state: Arc<State>,
    text: String,
    project_hint: Option<String>,
) -> Result<ScheduleDraft, (ErrorCode, String)> {
    let invalid = |e: String| (ErrorCode::InvalidRequest, e);
    let internal = |e: String| (ErrorCode::Internal, e);
    if text.trim().is_empty() {
        return Err(invalid("say or type what to run and when".into()));
    }
    if text.len() > MAX_TEXT {
        return Err(invalid(format!(
            "the request is over {} KB",
            MAX_TEXT / 1024
        )));
    }
    let st = Arc::clone(&state);
    let projects: Vec<(String, String)> = tokio::task::spawn_blocking(move || {
        st.projects
            .list()
            .map(|l| l.into_iter().map(|p| (p.id, p.name)).collect())
            .unwrap_or_default()
    })
    .await
    .map_err(|e| internal(format!("listing the projects: {e}")))?;
    let input = draft_input(&text, &projects);
    let started = std::time::Instant::now();
    let out = dictation::run_lean(
        &state,
        LeanRun {
            what: "drafting the schedule",
            log: "schedule draft",
            dir: "schedule-draft",
            model: dictation::DEFAULT_MODEL,
            system_prompt: SYSTEM_PROMPT,
            input: &input,
            timeout: DRAFT_TIMEOUT,
        },
    )
    .await
    .map_err(internal)?;
    let r = parse_reply(&out, &projects, project_hint.as_deref());
    match &r {
        Ok(d) => eprintln!(
            "vibed: schedule draft: \"{}\" in {:.1?}",
            d.schedule.name,
            started.elapsed()
        ),
        Err(e) => {
            let head: String = out.chars().take(300).collect();
            eprintln!("vibed: schedule draft: {e}; the answer began: {head:?}");
        }
    }
    r.map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_lists_projects_then_the_request() {
        let p = vec![("vibe-ide".to_string(), "Vibe IDE".to_string())];
        assert_eq!(
            draft_input("  every day  ", &p),
            "The user's projects:\n- Vibe IDE\n\n<request>\nevery day\n</request>"
        );
        assert!(draft_input("x", &[]).starts_with("The user has no projects."));
    }

    #[test]
    fn times_and_days() {
        assert_eq!(parse_time("07:00").unwrap(), TimeOfDay::new(7, 0));
        assert_eq!(parse_time("7").unwrap(), TimeOfDay::new(7, 0));
        assert_eq!(parse_time("7:30 pm").unwrap(), TimeOfDay::new(19, 30));
        assert_eq!(parse_time("12am").unwrap(), TimeOfDay::new(0, 0));
        assert_eq!(parse_time("12 p.m.").unwrap(), TimeOfDay::new(12, 0));
        assert!(parse_time("25:00").is_err());
        assert!(parse_time("13pm").is_err());
        assert!(parse_time("morning").is_err());
        let days = |v: &[&str]| parse_days(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            days(&["fri", "Monday", "mon"]).unwrap(),
            [Weekday::Mon, Weekday::Fri]
        );
        assert_eq!(days(&["weekdays"]).unwrap(), Weekday::ALL[..5]);
        assert_eq!(
            days(&["Tues", "thurs"]).unwrap(),
            [Weekday::Tue, Weekday::Thu]
        );
        assert!(days(&["someday"]).is_err());
    }

    /// The projects the prompt's examples are for.
    fn example_projects() -> Vec<(String, String)> {
        vec![
            ("vibe-ide".to_string(), "vibe-ide".to_string()),
            ("my-blog".to_string(), "My Blog".to_string()),
        ]
    }

    /// The prompt's examples: (request, answer).
    fn examples() -> Vec<(&'static str, &'static str)> {
        let mut v = Vec::new();
        let mut rest = examples!();
        while let Some(i) = rest.find("<request>") {
            let after = &rest[i + "<request>".len()..];
            let j = after.find("</request>").unwrap();
            let request = &after[..j];
            let answer_start = &after[j + "</request>".len()..];
            let k = answer_start.find("<request>").unwrap_or(answer_start.len());
            v.push((request, answer_start[..k].trim()));
            rest = &answer_start[k..];
        }
        v
    }

    #[test]
    fn prompt_examples_cover_every_kind_and_parse() {
        assert!(SYSTEM_PROMPT.ends_with("</error>\n"));
        let ex = examples();
        assert_eq!(ex.len(), 8);
        for kind in [
            "every_minutes",
            "every_hours",
            "daily",
            "weekly",
            "monthly",
            "claude_prompt",
            "shell",
            "start_session",
            "file_issues",
        ] {
            let tag = format!("\"kind\": \"{kind}\"");
            assert!(
                ex.iter().any(|(_, a)| a.contains(&tag)),
                "no example of {kind}"
            );
            assert!(SYSTEM_PROMPT.contains(&tag), "{kind} not described");
        }
        let p = example_projects();
        let mut errors = 0;
        for (request, answer) in ex {
            if answer.starts_with("<error>") {
                errors += 1;
                assert!(parse_reply(answer, &p, None).is_err());
                continue;
            }
            let d = parse_reply(answer, &p, None)
                .unwrap_or_else(|e| panic!("example {request:?}: {e}"));
            assert!(!d.schedule.name.is_empty());
        }
        assert_eq!(errors, 1);
    }

    #[test]
    fn projects_match_by_name() {
        let p = vec![
            ("vibe-ide".to_string(), "vibe-ide".to_string()),
            ("vibe-godot".to_string(), "vibe-godot".to_string()),
            ("blog".to_string(), "My Blog".to_string()),
        ];
        assert_eq!(match_project("Vibe IDE", &p).as_deref(), Some("vibe-ide"));
        assert_eq!(match_project("godot", &p).as_deref(), Some("vibe-godot"));
        assert_eq!(match_project("blog", &p).as_deref(), Some("blog"));
        // Two near matches: neither.
        assert_eq!(match_project("vibe", &p), None);
        assert_eq!(match_project("", &p), None);
    }

    // ---- canned model replies ---------------------------------------------

    fn parse(raw: &str) -> Result<ScheduleDraft, String> {
        parse_reply(raw, &example_projects(), None)
    }

    #[test]
    fn reply_stale_prs_fills_a_weekly_monday_schedule_in_the_project() {
        // The issue's "done when" request, as Claude answers it.
        let raw = "<schedule>\n{\"name\": \"Stale PR check\", \"cadence\": {\"kind\": \
                   \"weekly\", \"days\": [\"mon\"], \"at\": \"09:00\"}, \"job\": {\"kind\": \
                   \"file_issues\", \"prompt\": \"Find stale pull requests and file an issue \
                   for each.\"}, \"project\": \"vibe-ide\", \"assumptions\": []}\n</schedule>";
        let d = parse(raw).unwrap();
        let s = &d.schedule;
        assert_eq!(s.name, "Stale PR check");
        assert_eq!(
            s.cadence,
            Cadence::Weekly {
                days: vec![Weekday::Mon],
                at: TimeOfDay::new(9, 0)
            }
        );
        assert_eq!(s.project_id.as_deref(), Some("vibe-ide"));
        assert!(s.enabled && s.id.is_empty() && s.created_at == 0 && s.timeout_secs == 0);
        assert_eq!(
            s.job,
            Job::FileIssues {
                prompt: "Find stale pull requests and file an issue for each.".into()
            }
        );
        assert!(d.assumptions.is_empty(), "{:?}", d.assumptions);
    }

    #[test]
    fn reply_every_cadence_kind() {
        let cadence = |c: &str| {
            let raw = format!(
                "<schedule>{{\"name\": \"x\", \"cadence\": {c}, \"job\": {{\"kind\": \
                 \"claude_prompt\", \"prompt\": \"go\"}}}}</schedule>"
            );
            parse(&raw).map(|d| d.schedule.cadence)
        };
        assert_eq!(
            cadence(r#"{"kind": "every_minutes", "n": 15}"#).unwrap(),
            Cadence::EveryMinutes(15)
        );
        assert_eq!(
            cadence(r#"{"kind": "every_hours", "n": 2}"#).unwrap(),
            Cadence::EveryHours(2)
        );
        assert_eq!(
            cadence(r#"{"kind": "daily", "at": "7pm"}"#).unwrap(),
            Cadence::Daily {
                at: TimeOfDay::new(19, 0)
            }
        );
        assert_eq!(
            cadence(r#"{"kind": "weekly", "days": ["weekdays"], "at": "07:00"}"#).unwrap(),
            Cadence::Weekly {
                days: Weekday::ALL[..5].to_vec(),
                at: TimeOfDay::new(7, 0)
            }
        );
        // Every day of the week is daily.
        assert_eq!(
            cadence(r#"{"kind": "weekly", "days": ["weekdays", "sat", "sun"], "at": "8:15"}"#)
                .unwrap(),
            Cadence::Daily {
                at: TimeOfDay::new(8, 15)
            }
        );
        assert_eq!(
            cadence(r#"{"kind": "monthly", "day": 31, "at": "23:59"}"#).unwrap(),
            Cadence::Monthly {
                day: 31,
                at: TimeOfDay::new(23, 59)
            }
        );
        // Out of range, or not a cadence.
        for bad in [
            r#"{"kind": "every_minutes", "n": 90}"#,
            r#"{"kind": "every_hours", "n": 0}"#,
            r#"{"kind": "daily", "at": "25:00"}"#,
            r#"{"kind": "daily", "at": "morning"}"#,
            r#"{"kind": "weekly", "days": [], "at": "07:00"}"#,
            r#"{"kind": "weekly", "days": ["funday"], "at": "07:00"}"#,
            r#"{"kind": "monthly", "day": 32, "at": "07:00"}"#,
            r#"{"kind": "monthly", "day": 300, "at": "07:00"}"#,
            r#"{"kind": "yearly", "at": "07:00"}"#,
            r#"{"kind": "every_minutes", "n": "15"}"#,
        ] {
            assert!(cadence(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reply_every_job_kind() {
        let job = |j: &str| {
            let raw = format!(
                "<schedule>{{\"name\": \"x\", \"cadence\": {{\"kind\": \"daily\", \"at\": \
                 \"07:00\"}}, \"job\": {j}, \"project\": \"vibe-ide\"}}</schedule>"
            );
            parse(&raw)
        };
        let d = job(r#"{"kind": "claude_prompt", "prompt": "Summarize the news"}"#).unwrap();
        assert_eq!(
            d.schedule.job,
            Job::ClaudePrompt {
                prompt: "Summarize the news".into(),
                html: true,
            }
        );
        assert!(d.assumptions.is_empty());
        let d = job(r#"{"kind": "shell", "command": "df -h /", "cwd": " "}"#).unwrap();
        assert_eq!(
            d.schedule.job,
            Job::Shell {
                command: "df -h /".into(),
                cwd: None
            }
        );
        // An absolute folder on this machine (JSON-escaped on Windows).
        let srv = if cfg!(windows) { r"C:\srv" } else { "/srv" };
        let d = job(&format!(
            r#"{{"kind": "shell", "command": "make", "cwd": "{}"}}"#,
            srv.replace('\\', r"\\")
        ))
        .unwrap();
        assert_eq!(
            d.schedule.job,
            Job::Shell {
                command: "make".into(),
                cwd: Some(srv.into())
            }
        );
        let d = job(r#"{"kind": "start_session", "prompt": "Update the deps", "agent": "gpt"}"#)
            .unwrap();
        assert_eq!(
            d.schedule.job,
            Job::StartSession {
                prompt: "Update the deps".into(),
                agent: None,
            }
        );
        assert!(d.assumptions.is_empty(), "{:?}", d.assumptions);
        // A job that needs a project and got none: drafted, with a note.
        let raw = "<schedule>{\"name\": \"x\", \"cadence\": {\"kind\": \"daily\", \"at\": \
                   \"07:00\"}, \"job\": {\"kind\": \"file_issues\", \"prompt\": \"TODOs\"}, \
                   \"project\": null}</schedule>";
        let d = parse(raw).unwrap();
        assert_eq!(
            d.schedule.job,
            Job::FileIssues {
                prompt: "TODOs".into()
            }
        );
        assert_eq!(d.schedule.project_id, None);
        assert!(d.assumptions[0].contains("pick one"), "{:?}", d.assumptions);
        assert!(job(r#"{"kind": "file_issues", "prompt": " "}"#).is_err());
        // Unusable jobs.
        assert!(job(r#"{"kind": "shell", "command": "make", "cwd": "rel/dir"}"#).is_err());
        assert!(job(r#"{"kind": "claude_prompt", "prompt": "  "}"#).is_err());
        assert!(job(r#"{"kind": "email", "to": "me"}"#).is_err());
        assert!(job(r#"{"kind": "shell"}"#).is_err());
    }

    #[test]
    fn reply_wrapping_is_tolerated() {
        let json = r#"{"name": "News", "cadence": {"kind": "daily", "at": "07:00"}, "job": {"kind": "claude_prompt", "prompt": "News"}}"#;
        let want = parse(&format!("<schedule>{json}</schedule>")).unwrap();
        // Chatter around the tags, a code fence inside them.
        let raw =
            format!("Sure! Here it is:\n<schedule>\n```json\n{json}\n```\n</schedule>\nEnjoy.");
        assert_eq!(parse(&raw).unwrap(), want);
        // No tags at all, or an unclosed one.
        assert_eq!(parse(&format!("```json\n{json}\n```")).unwrap(), want);
        assert_eq!(parse(&format!("<schedule>{json}")).unwrap(), want);
        // The prompt's tags echoed before the answer.
        let raw = format!("Reply in <schedule></schedule> tags:\n<schedule>{json}</schedule>");
        assert_eq!(parse(&raw).unwrap(), want);
    }

    #[test]
    fn reply_errors_say_why() {
        assert_eq!(
            parse("<error>That asks a question.</error>").unwrap_err(),
            "That asks a question"
        );
        assert_eq!(
            parse("<error> </error>").unwrap_err(),
            "that doesn't sound like a schedule"
        );
        assert!(parse("").unwrap_err().contains("no schedule"));
        assert!(
            parse("I can't help with that.")
                .unwrap_err()
                .contains("no schedule")
        );
        assert!(
            parse("<schedule>{\"name\": \"x\"}</schedule>")
                .unwrap_err()
                .contains("didn't make sense")
        );
        assert!(parse("<schedule>{not json}</schedule>").is_err());
    }

    #[test]
    fn reply_names_and_projects() {
        let p = example_projects();
        let raw = |name: &str, project: &str| {
            format!(
                "<schedule>{{\"name\": {name}, \"cadence\": {{\"kind\": \"daily\", \"at\": \
                 \"07:00\"}}, \"job\": {{\"kind\": \"claude_prompt\", \"prompt\": \"give me \
                 the tech news of the day\"}}, \"project\": {project}, \"assumptions\": \
                 [\" \", \"'Morning' taken as 7:00.\"]}}</schedule>"
            )
        };
        // No name: the prompt's first words; blank assumptions dropped.
        let d = parse_reply(&raw("null", "null"), &p, None).unwrap();
        assert_eq!(d.schedule.name, "Give me the tech news of");
        assert_eq!(d.assumptions, ["'Morning' taken as 7:00."]);
        assert_eq!(d.schedule.project_id, None);
        // A long name is cut.
        let long = format!("\"{}\"", "word ".repeat(30));
        let d = parse_reply(&raw(&long, "null"), &p, None).unwrap();
        assert!(d.schedule.name.chars().count() <= MAX_NAME_CHARS);
        assert!(d.schedule.name.ends_with('…'));
        // A project by a looser name.
        let d = parse_reply(&raw("\"n\"", "\"my blog\""), &p, None).unwrap();
        assert_eq!(d.schedule.project_id.as_deref(), Some("my-blog"));
        // None named: the hint, when it is a project.
        let d = parse_reply(&raw("\"n\"", "null"), &p, Some("vibe-ide")).unwrap();
        assert_eq!(d.schedule.project_id.as_deref(), Some("vibe-ide"));
        let d = parse_reply(&raw("\"n\"", "null"), &p, Some("gone")).unwrap();
        assert_eq!(d.schedule.project_id, None);
        // One that isn't there: the hint, and a note to pick one.
        let d = parse_reply(&raw("\"n\"", "\"website\""), &p, Some("vibe-ide")).unwrap();
        assert_eq!(d.schedule.project_id.as_deref(), Some("vibe-ide"));
        assert!(d.assumptions.last().unwrap().contains("\"website\""));
    }
}
