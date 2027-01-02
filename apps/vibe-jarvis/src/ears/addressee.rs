//! "Are you talking to me?": was a line said *to* Jarvis, or was the user
//! talking *about* him (to friends on a call, to someone in the room)?
//! He must never act on a guess, so a line about him is dropped (and
//! logged "ignored").
//!
//! Clear cases are settled by [`rules`] (a vocative "hey Jarvis" at the
//! front with nobody talking before it; "I told Jarvis..."; the hotkey);
//! the rest go to a cheap one-off Haiku call ([`Check`]): one word back,
//! TO_ME, ABOUT or UNCLEAR.
//!
//! In a conversation ([`super::conversation`]) the default flips: a line
//! is for him unless it's clearly said to someone else ("hold on babe",
//! "nah I was talking to Dale") or about him; the model only sees the
//! lines the rules can't settle, with the last exchange.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::listener::Trigger;
use super::phrases::{is_jarvis, words};

/// Who a line was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Said to Jarvis: act on it.
    ToMe,
    /// About Jarvis, to someone else: ignore it.
    AboutMe,
    /// Said to someone else ("hold on babe"): ignore it.
    Others,
    /// Can't tell (or it makes no sense): "Say again?".
    Unclear,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::ToMe => "to me",
            Self::AboutMe => "about me",
            Self::Others => "to someone else",
            Self::Unclear => "unclear",
        }
    }
}

/// Words before "Jarvis" that make him the one spoken to ("hey Jarvis").
const CALLS: [&str; 7] = ["hey", "yo", "hi", "ok", "okay", "oh", "a"];

/// Words before "Jarvis" that make him the one spoken about.
const ABOUT_BEFORE: [&str; 20] = [
    "told", "tell", "ask", "asked", "asking", "about", "with", "that", "the", "my", "our", "this",
    "using", "use", "used", "like", "got", "have", "had", "thinks",
];

/// Words after "Jarvis" that make it a sentence about him.
const ABOUT_AFTER: [&str; 16] = [
    "is", "was", "does", "did", "said", "says", "thinks", "keeps", "can't", "won't", "didn't",
    "doesn't", "isn't", "wasn't", "has", "had",
];

/// What the user calls the people around them ("hold on babe").
const OTHERS: [&str; 18] = [
    "babe",
    "baby",
    "honey",
    "hon",
    "sweetie",
    "sweetheart",
    "darling",
    "bro",
    "bruh",
    "dude",
    "guys",
    "mom",
    "mum",
    "dad",
    "buddy",
    "kiddo",
    "y'all",
    "yall",
];

/// Words in front of a call to someone else ("hold on babe", "nah bro").
const LEAD_IN: [&str; 14] = [
    "hold", "on", "wait", "hang", "nah", "no", "oh", "hey", "yo", "sorry", "one", "sec", "second",
    "ok",
];

/// `w` is clearly said to someone else: someone else called by what the
/// user calls them, at the front or the end ("babe, want pizza?", "hold on
/// babe"), or "I was talking to Dale".
pub fn to_someone_else(w: &[String]) -> bool {
    let front = w
        .iter()
        .find(|x| !LEAD_IN.contains(&x.as_str()))
        .is_some_and(|x| OTHERS.contains(&x.as_str()));
    let end = w.last().is_some_and(|x| OTHERS.contains(&x.as_str()));
    let talking_to = w.windows(3).any(|t| {
        matches!(t[0].as_str(), "talking" | "speaking" | "talkin")
            && matches!(t[1].as_str(), "to" | "with")
            && !matches!(t[2].as_str(), "you" | "ya" | "me")
            && !is_jarvis(&t[2])
    });
    front || end || talking_to
}

/// What the rules say about `text` (the transcript with any wake phrase
/// taken off; `vocative`: there was one in front), or `None` when the
/// model has to decide.
pub fn rules(text: &str, vocative: bool, trigger: Trigger, speech_before: bool) -> Option<Verdict> {
    let w = words(text);
    // "Jarvis" inside the line: spoken to ("...running, Jarvis?", "hey
    // Jarvis" mid-line) or about him ("I told Jarvis", "Jarvis is slow").
    for (i, word) in w.iter().enumerate() {
        if !is_jarvis(word) {
            continue;
        }
        if word == "jarvis's" {
            return Some(Verdict::AboutMe);
        }
        let before = i.checked_sub(1).map(|j| w[j].as_str());
        let after = w.get(i + 1).map(String::as_str);
        let last = i + 1 == w.len();
        if before.is_some_and(|b| ABOUT_BEFORE.contains(&b))
            || after.is_some_and(|a| ABOUT_AFTER.contains(&a))
        {
            return Some(Verdict::AboutMe);
        }
        if !(last || i == 0 || before.is_some_and(|b| CALLS.contains(&b))) {
            // Mentioned mid-sentence, neither called nor clearly about.
            return None;
        }
    }
    match trigger {
        // The user's own hand on the hotkey.
        Trigger::Hotkey => Some(Verdict::ToMe),
        // In a conversation: for him, unless it's clearly for someone else.
        Trigger::Conversation if to_someone_else(&w) => Some(Verdict::Others),
        // "Jarvis is this AI thing I built" or "Jarvis, is the build done?"
        // (no punctuation from the recognizer): the model decides, with
        // the last exchange.
        Trigger::Conversation
            if vocative && w.first().is_some_and(|a| ABOUT_AFTER.contains(&a.as_str())) =>
        {
            None
        }
        Trigger::Conversation => Some(Verdict::ToMe),
        Trigger::FollowUp if to_someone_else(&w) => Some(Verdict::Others),
        // An answer to what he asked: a plain yes or no is for him; the
        // rest (it may be said to someone else) goes to the model.
        Trigger::FollowUp if crate::escalate::is_yes(text) || crate::escalate::is_no(text) => {
            Some(Verdict::ToMe)
        }
        Trigger::FollowUp => None,
        // Called by name, nobody talking just before: a call.
        Trigger::Wake(_) if vocative && !speech_before => Some(Verdict::ToMe),
        Trigger::Wake(_) => None,
    }
}

/// The model check's system prompt.
pub const PROMPT: &str = "\
You are Jarvis's ears. Jarvis is the user's voice assistant for their coding agents; the user \
also talks to friends on voice calls and to people in the room, and sometimes talks about \
Jarvis to them. You get one line the microphone heard (transcribed by a speech recognizer: \
no punctuation, some words may be wrong), how it was heard, and the last exchange between the \
user and Jarvis. Decide whether the user said it TO Jarvis (a request, a question or an answer \
for him), or was talking ABOUT Jarvis (or to someone else), or whether it is UNCLEAR (garbled, \
or you can't tell). When in doubt between TO_ME and ABOUT, say UNCLEAR: Jarvis must never act \
on a guess. But when the line was heard in a conversation with Jarvis (the user called him a \
moment ago and they are talking), the default flips: say TO_ME unless the line is clearly said \
to someone else (\"hold on babe\", \"I was talking to Dale\") or about Jarvis (\"Jarvis is \
this AI thing I built\"); a line that follows on from the last exchange is TO_ME. Reply with \
exactly one word: TO_ME, ABOUT or UNCLEAR.";

/// How the model check runs.
#[derive(Debug, Clone)]
pub struct CheckConfig {
    /// `--model` (an alias).
    pub model: String,
    pub timeout: Duration,
    /// More arguments for `claude` (tests).
    pub extra_args: Vec<String>,
}

impl Default for CheckConfig {
    fn default() -> Self {
        Self {
            model: "haiku".into(),
            timeout: Duration::from_secs(20),
            extra_args: Vec::new(),
        }
    }
}

/// The model check: one `claude -p` per line.
#[derive(Debug, Clone, Default)]
pub struct Check {
    pub cfg: CheckConfig,
}

/// `claude`'s arguments for one check (the line goes on stdin).
pub fn check_args(cfg: &CheckConfig) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--model".into(),
        cfg.model.clone(),
        "--output-format".into(),
        "json".into(),
        "--no-session-persistence".into(),
        "--setting-sources".into(),
        String::new(),
        "--disable-slash-commands".into(),
        "--strict-mcp-config".into(),
        "--tools=".into(),
        "--system-prompt".into(),
        PROMPT.into(),
    ];
    args.extend(cfg.extra_args.iter().cloned());
    args
}

/// The line as the model gets it (`last`: the last exchange, may be
/// empty).
pub fn check_prompt(line: &str, how: &str, last: &str) -> String {
    let mut p = format!("<line>{}</line>\n<how>{how}</how>\n", line.trim());
    if !last.trim().is_empty() {
        p.push_str(&format!("<last>\n{}\n</last>\n", last.trim()));
    }
    p
}

/// The verdict in the model's reply (`--output-format json`, or plain).
pub fn parse_verdict(stdout: &str) -> Option<Verdict> {
    let text = match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(v) if v.get("type").and_then(Value::as_str) == Some("result") => {
            if v["is_error"].as_bool() == Some(true) {
                return None;
            }
            v["result"].as_str()?.to_string()
        }
        _ => stdout.to_string(),
    };
    let t = text.to_uppercase();
    // The last verdict word wins (a model may think out loud first).
    [
        ("TO_ME", Verdict::ToMe),
        ("ABOUT", Verdict::AboutMe),
        ("UNCLEAR", Verdict::Unclear),
    ]
    .into_iter()
    .filter_map(|(w, v)| t.rfind(w).map(|i| (i, v)))
    .max_by_key(|(i, _)| *i)
    .map(|(_, v)| v)
}

impl Check {
    /// Ask the model about `line` (`how`: how it was heard; `last`: the
    /// last exchange).
    pub async fn ask(
        &self,
        claude: &Path,
        work_dir: &Path,
        line: &str,
        how: &str,
        last: &str,
    ) -> Result<Verdict, String> {
        std::fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
        let mut cmd = tokio::process::Command::new(claude);
        cmd.args(check_args(&self.cfg))
            .current_dir(work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for k in vibe_core::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in ["VIBE_HOOK_SOCK", "VIBE_HOOK_TOKEN", "VIBE_SESSION_ID"] {
            cmd.env_remove(k);
        }
        #[cfg(windows)]
        cmd.creation_flags(vibe_transport::CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("couldn't start {}: {e}", claude.display()))?;
        let prompt = check_prompt(line, how, last);
        let mut stdin = child.stdin.take().expect("piped");
        let run = async move {
            stdin.write_all(prompt.as_bytes()).await?;
            drop(stdin);
            child.wait_with_output().await
        };
        let out = match tokio::time::timeout(self.cfg.timeout, run).await {
            Err(_) => return Err(format!("no answer within {}s", self.cfg.timeout.as_secs())),
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(o)) => o,
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_verdict(&stdout).ok_or_else(|| {
            let stderr = String::from_utf8_lossy(&out.stderr);
            crate::hub::clip(
                &format!("unreadable answer: {} {}", stdout.trim(), stderr.trim()),
                300,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ears::engines::Phrase;

    const WAKE: Trigger = Trigger::Wake(Phrase::HeyJarvis);

    #[test]
    fn clear_cases_need_no_model() {
        // A call: the wake word in front, nobody talking before it.
        assert_eq!(
            rules("What's running", true, WAKE, false),
            Some(Verdict::ToMe)
        );
        // Someone was talking: maybe "...and I said hey Jarvis...".
        assert_eq!(rules("What's running", true, WAKE, true), None);
        // About him, however it was heard.
        for line in [
            "I told jarvis to do that",
            "Jarvis is so slow today",
            "ask jarvis about it",
            "That's jarvis's job",
            "my jarvis thing said no",
        ] {
            assert_eq!(
                rules(line, false, Trigger::Hotkey, false),
                Some(Verdict::AboutMe),
                "{line}"
            );
            assert_eq!(
                rules(line, true, WAKE, false),
                Some(Verdict::AboutMe),
                "{line}"
            );
        }
        // Called at the end or mid-line: still a call.
        assert_eq!(
            rules("What's running jarvis", false, Trigger::Hotkey, false),
            Some(Verdict::ToMe)
        );
        assert_eq!(
            rules("Okay hey jarvis what's running", true, WAKE, false),
            Some(Verdict::ToMe)
        );
        // Mentioned mid-sentence, neither way: the model decides.
        assert_eq!(rules("so jarvis and me went", true, WAKE, false), None);
        // In the follow-up window: a plain yes/no is an answer; the rest
        // is the model's call, but for lines clearly to someone else.
        assert_eq!(
            rules("Yeah do that", false, Trigger::FollowUp, false),
            Some(Verdict::ToMe)
        );
        assert_eq!(
            rules("Nah", false, Trigger::FollowUp, false),
            Some(Verdict::ToMe)
        );
        assert_eq!(
            rules("Want pizza tonight", false, Trigger::FollowUp, false),
            None
        );
        assert_eq!(
            rules("Babe want pizza tonight", false, Trigger::FollowUp, false),
            Some(Verdict::Others)
        );
        // In a conversation: for him by default...
        const CONV: Trigger = Trigger::Conversation;
        for line in ["What about the server", "Merge it", "And the other one?"] {
            assert_eq!(
                rules(line, false, CONV, false),
                Some(Verdict::ToMe),
                "{line}"
            );
        }
        // ...unless it's clearly for someone else, or about him.
        for line in [
            "Hold on babe",
            "Babe want pizza tonight",
            "Nah I was talking to Dale",
            "Nah bro",
            "Hang on guys",
            "One sec honey",
        ] {
            assert_eq!(
                rules(line, false, CONV, false),
                Some(Verdict::Others),
                "{line}"
            );
        }
        assert_eq!(
            rules("Jarvis is this AI thing I built", false, CONV, false),
            Some(Verdict::AboutMe)
        );
        // The same line with its "Jarvis" taken for a call: the model.
        assert_eq!(rules("Is this AI thing I built", true, CONV, false), None);
        assert_eq!(
            rules("What's running", true, CONV, false),
            Some(Verdict::ToMe)
        );
        assert_eq!(
            rules("No I'm talking to you", false, CONV, false),
            Some(Verdict::ToMe)
        );
        // Mentioned mid-sentence: the model (with the last exchange).
        assert_eq!(rules("so jarvis and me went", false, CONV, false), None);
        assert_eq!(
            rules("Hold on babe", false, Trigger::FollowUp, false),
            Some(Verdict::Others)
        );
        // The hotkey: the user's own hand.
        assert_eq!(
            rules("What's running", false, Trigger::Hotkey, false),
            Some(Verdict::ToMe)
        );
    }

    #[test]
    fn verdicts_parse() {
        let j = |r: &str| {
            serde_json::json!({"type": "result", "is_error": false, "result": r}).to_string()
        };
        assert_eq!(parse_verdict(&j("TO_ME")), Some(Verdict::ToMe));
        assert_eq!(parse_verdict(&j("about")), Some(Verdict::AboutMe));
        assert_eq!(
            parse_verdict(&j("Hmm, maybe ABOUT... no: UNCLEAR")),
            Some(Verdict::Unclear)
        );
        assert_eq!(parse_verdict(&j("no idea")), None);
        assert_eq!(parse_verdict("TO_ME"), Some(Verdict::ToMe));
        let err = serde_json::json!({"type": "result", "is_error": true, "result": "TO_ME"});
        assert_eq!(parse_verdict(&err.to_string()), None);
        assert!(check_prompt(" hi ", "after the wake word", "").contains("<line>hi</line>"));
        assert!(!check_prompt("hi", "", " ").contains("<last>"));
        assert!(
            check_prompt("yeah", "in a conversation", "Jarvis: Want it?")
                .contains("<last>\nJarvis: Want it?\n</last>")
        );
        let args = check_args(&CheckConfig::default());
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--model" && w[1] == "haiku")
        );
        assert!(args.contains(&"--tools=".to_string()));
    }
}
