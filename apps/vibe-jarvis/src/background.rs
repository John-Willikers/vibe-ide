//! Tool work that carries on in the background: a tool call the brain
//! made that runs longer than [`crate::app::Config::background_after`]
//! (the planner thinking, work starting on issues) stops blocking the
//! turn. The brain gets [`still_working`] at once and tells the user he's
//! on it; the conversation goes on. When the call ends its result goes
//! back to the brain as a `<job-result>` (like a job's, [`crate::jobs`]:
//! not the user's words, so the write tools refuse during it) and he
//! speaks up with what came of it: at once while the user is in the
//! conversation and quiet, else through the announcer
//! ([`crate::announce::Kind::TaskDone`]).

use std::sync::Mutex;
use std::time::Instant;

/// A call running in the background.
#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub tool: String,
    pub started: Instant,
}

/// The calls running in the background.
#[derive(Debug, Default)]
pub struct Background {
    inner: Mutex<(u64, Vec<Task>)>,
}

impl Background {
    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, Vec<Task>)> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `tool` carries on in the background: its id.
    pub fn start(&self, tool: &str) -> String {
        let mut g = self.lock();
        g.0 += 1;
        let id = format!("t{}", g.0);
        g.1.push(Task {
            id: id.clone(),
            tool: tool.to_string(),
            started: Instant::now(),
        });
        id
    }

    /// Call `id` ended.
    pub fn done(&self, id: &str) {
        self.lock().1.retain(|t| t.id != id);
    }

    pub fn running(&self) -> Vec<Task> {
        self.lock().1.clone()
    }

    /// For the brain's context: what runs in the background (empty: none).
    pub fn context_section(&self) -> String {
        let tasks = self.running();
        if tasks.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "Working in the background (the result comes to you as a <job-result>; don't call \
             it again):\n",
        );
        for t in tasks {
            out.push_str(&format!(
                "- {} {} (started {} s ago)\n",
                t.id,
                t.tool,
                t.started.elapsed().as_secs()
            ));
        }
        out
    }
}

/// What the brain is told when a call goes on in the background.
pub fn still_working(id: &str, tool: &str) -> String {
    format!(
        "STILL WORKING: {tool} is taking a while, so it carries on in the background ({id}). Its \
         result comes back to you in a <job-result id=\"{id}\"> when it's done. Don't wait for it \
         and don't call it again: tell the user in a few words that you're on it and will get back \
         to them."
    )
}

/// What the work is, in the user's words (the announcer names it).
pub fn what(tool: &str) -> String {
    match tool {
        crate::plan::START_PLAN | crate::plan::PLAN_SAY => "the planner's answer".into(),
        crate::dispatch::START_ISSUE_WORK => "starting the issue work".into(),
        crate::runs::RUN_TARGET => "the build and launch".into(),
        other => format!("the {} call", other.replace('_', " ")),
    }
}

/// What the brain is told when call `id` ended.
pub fn result_prompt(id: &str, tool: &str, args: &str, text: &str, is_error: bool) -> String {
    format!(
        "<job-result id=\"{id}\" tool=\"{tool}\">\nRequest: {tool} {args}\n\nResult{}:\n{}\n\
         </job-result>\nThe {tool} call you left running in the background finished. Tell the \
         user what came of it.",
        if is_error { " (an error)" } else { "" },
        text.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_come_and_go_and_show_in_the_context() {
        let b = Background::default();
        assert_eq!(b.context_section(), "");
        let id = b.start("plan_say");
        assert_eq!(id, "t1");
        assert!(
            b.context_section()
                .contains("- t1 plan_say (started 0 s ago)")
        );
        b.done(&id);
        assert!(b.running().is_empty());
        assert!(still_working("t1", "plan_say").starts_with("STILL WORKING"));
        assert_eq!(what("plan_say"), "the planner's answer");
        let p = result_prompt("t1", "plan_say", "{}", "The planner says: hi", false);
        assert!(p.starts_with("<job-result id=\"t1\" tool=\"plan_say\">"));
        assert!(p.contains("Result:\nThe planner says: hi\n</job-result>"));
    }
}
