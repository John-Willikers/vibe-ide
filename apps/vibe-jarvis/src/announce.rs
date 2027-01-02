//! Jarvis speaking up on his own: what happened on the hosts that needs
//! the user (a prompt waiting, a session done, CI red, a background
//! sub-agent back, a job that fell over) goes into a [`Queue`], most
//! urgent first, and is announced one at a time.
//!
//! - [`Queue`]: the items, in the order they're said (prompts waiting
//!   first), with one item per session and kind (a second "done" for the
//!   same session replaces the first);
//! - [`item_of`]: which host events are worth an item.

use vibe_client::jarvis::HeldItem;

use crate::snapshot::{HostEvent, HostEventKind};

/// What an [`Item`] is about, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A session waits for the user's input.
    Prompt,
    /// A session finished its turn.
    Done,
    /// An Actions run failed.
    CiFailed,
    /// An Opus / Fable job fell over.
    JobFailed,
    /// A background sub-agent finished.
    AgentDone,
    /// Tool work he carried on in the background is done (the planner's
    /// answer, work started on issues): what came of it.
    TaskDone,
}

impl Kind {
    /// Its place in the order (0 first).
    pub fn rank(self) -> u8 {
        match self {
            Kind::Prompt => 0,
            Kind::Done => 1,
            Kind::CiFailed => 2,
            Kind::JobFailed => 3,
            Kind::AgentDone => 4,
            // What the user asked for: before the rest of the news.
            Kind::TaskDone => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Prompt => "prompt waiting",
            Kind::Done => "session done",
            Kind::CiFailed => "CI red",
            Kind::JobFailed => "job failed",
            Kind::AgentDone => "sub-agent back",
            Kind::TaskDone => "background work done",
        }
    }
}

/// One thing to tell the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Given by the [`Queue`].
    pub id: u64,
    pub kind: Kind,
    /// The host's key (empty for Jarvis's own, like a job).
    pub host: String,
    /// The session it is about, when it is about one.
    pub session_id: Option<String>,
    /// What it is about, for de-duping: the session id, else the title
    /// without its run number ("CI on master").
    pub subject: String,
    /// What to call it (its gist card's, else the session's name, else
    /// the notification's title).
    pub name: String,
    /// More (the prompt's question, the run's outcome); may be empty.
    pub detail: String,
    /// The whole sentence to say instead of the usual one (a job's
    /// failure and its retry question); empty: [`brief`] makes one.
    pub said: String,
    /// Unix milliseconds (the newest of its repeats).
    pub at_ms: u64,
    /// How many more of the same came after the first.
    pub repeats: u32,
    /// Announced, then held ("not right now"): it goes first again.
    pub again: bool,
    /// The failed job it is about (its retry question is asked again
    /// when it's said).
    pub job: Option<String>,
    /// The whole text for the panel, when it's more than what is said (a
    /// background task's result); empty: what is said.
    pub full: String,
}

impl Item {
    /// An item of `kind` about `subject` (the rest empty).
    pub fn new(kind: Kind, host: &str, subject: &str, name: &str, at_ms: u64) -> Self {
        Self {
            id: 0,
            kind,
            host: host.to_string(),
            session_id: None,
            subject: subject.to_string(),
            name: name.to_string(),
            detail: String::new(),
            said: String::new(),
            at_ms,
            repeats: 0,
            again: false,
            job: None,
            full: String::new(),
        }
    }

    /// The same thing as `other` (host, subject and kind).
    pub fn same_as(&self, other: &Item) -> bool {
        self.kind == other.kind && self.host == other.host && self.subject == other.subject
    }

    /// Its line in the panel's Held tab.
    pub fn held_item(&self) -> HeldItem {
        HeldItem {
            id: self.id.to_string(),
            at_ms: self.at_ms,
            text: brief(self),
        }
    }

    fn order(&self) -> (bool, u8, u64, u64) {
        (!self.again, self.kind.rank(), self.at_ms, self.id)
    }
}

/// The items waiting to be said, in the order they will be.
#[derive(Debug, Default, Clone)]
pub struct Queue {
    items: Vec<Item>,
    next_id: u64,
}

impl Queue {
    /// Add `item`. The same thing already waiting is updated instead
    /// (its newest detail and time, one more repeat; it keeps its
    /// place). A session done drops its prompt still waiting (it moved
    /// on). Returns the item's id.
    pub fn push(&mut self, mut item: Item) -> u64 {
        if item.kind == Kind::Done {
            self.items.retain(|x| {
                !(x.kind == Kind::Prompt && x.host == item.host && x.subject == item.subject)
            });
        }
        if let Some(x) = self.items.iter_mut().find(|x| x.same_as(&item)) {
            x.repeats += 1 + item.repeats;
            x.at_ms = x.at_ms.max(item.at_ms);
            if !item.detail.is_empty() {
                x.detail = item.detail;
            }
            if !item.said.is_empty() {
                x.said = item.said;
            }
            if !item.name.is_empty() {
                x.name = item.name;
            }
            return x.id;
        }
        self.next_id += 1;
        item.id = self.next_id;
        let id = item.id;
        self.items.push(item);
        self.sort();
        id
    }

    fn sort(&mut self) {
        self.items.sort_by_key(Item::order);
    }

    /// Take the next one to say.
    pub fn pop(&mut self) -> Option<Item> {
        (!self.items.is_empty()).then(|| self.items.remove(0))
    }

    /// The next one to say.
    pub fn peek(&self) -> Option<&Item> {
        self.items.first()
    }

    /// `item` (just said, then held) back in front of the others. When
    /// the same thing came in meanwhile, the two are one.
    pub fn put_back(&mut self, mut item: Item) {
        item.again = true;
        if let Some(i) = self.items.iter().position(|x| x.same_as(&item)) {
            let newer = self.items.remove(i);
            item.repeats += 1 + newer.repeats;
            item.at_ms = item.at_ms.max(newer.at_ms);
            if !newer.detail.is_empty() {
                item.detail = newer.detail;
            }
        }
        self.items.push(item);
        self.sort();
    }

    /// Keep only the items `keep` says to.
    pub fn retain(&mut self, keep: impl FnMut(&Item) -> bool) {
        self.items.retain(keep);
    }

    /// Take them all, in order.
    pub fn take_all(&mut self) -> Vec<Item> {
        std::mem::take(&mut self.items)
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A run title without its run number ("CI #12 on master" → "CI on
/// master"): the runs of one workflow and branch are one subject.
fn without_run_number(title: &str) -> String {
    title
        .split_whitespace()
        .filter(|w| !(w.starts_with('#') && w[1..].chars().all(|c| c.is_ascii_digit())))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An Actions run's outcome (the notification's body, "failure: Fix
/// the build") is red.
pub fn run_failed(body: &str) -> bool {
    let outcome = body.split(':').next().unwrap_or("").trim().to_lowercase();
    matches!(
        outcome.as_str(),
        "failure" | "timed out" | "startup failure" | "action required"
    )
}

/// The item for host `host`'s event `ev`, if it is worth one: prompts
/// waiting, sessions done, failed Actions runs, background sub-agents
/// finished (not sub-agents starting, nor foreground ones: the session's
/// turn ending says it).
pub fn item_of(host: &str, ev: &HostEvent) -> Option<Item> {
    let kind = match ev.kind {
        HostEventKind::SessionInput => Kind::Prompt,
        HostEventKind::SessionDone => Kind::Done,
        HostEventKind::ActionsRunFinished if run_failed(&ev.body) => Kind::CiFailed,
        HostEventKind::AgentFinished if ev.background => Kind::AgentDone,
        _ => return None,
    };
    let subject = match (&ev.session_id, kind) {
        (_, Kind::CiFailed) => format!(
            "{}/{}",
            ev.project_id.as_deref().unwrap_or(""),
            without_run_number(&ev.title)
        ),
        (Some(s), _) => s.clone(),
        (None, _) => ev.title.clone(),
    };
    let mut item = Item::new(kind, host, &subject, ev.title.trim(), ev.at_ms);
    item.session_id = ev.session_id.clone();
    item.detail = ev.body.trim().to_string();
    Some(item)
}

/// What the notifications say when there's nothing more to say.
fn is_boilerplate(detail: &str) -> bool {
    matches!(
        detail.trim().to_lowercase().as_str(),
        "" | "needs your input" | "finished its turn"
    )
}

/// `item` in a sentence, as he says it.
pub fn brief(item: &Item) -> String {
    if !item.said.trim().is_empty() {
        return item.said.trim().to_string();
    }
    let name = item.name.trim().trim_end_matches('.');
    let detail = crate::hub::clip(item.detail.trim().trim_end_matches('.'), 140);
    match item.kind {
        Kind::Prompt if is_boilerplate(&item.detail) => {
            format!("Boss, {name} is waiting on you.")
        }
        Kind::Prompt => format!("Boss, {name} is waiting on you: {detail}."),
        Kind::Done if item.repeats > 0 => {
            format!("{name} is done, boss ({} turns).", item.repeats + 1)
        }
        Kind::Done => format!("{name} is done, boss."),
        Kind::CiFailed if detail.is_empty() => format!("CI's red, boss: {name}."),
        Kind::CiFailed => format!("CI's red, boss: {name}, {detail}."),
        Kind::JobFailed => format!("A job fell over, boss: {name}."),
        Kind::AgentDone if item.repeats > 0 => format!(
            "{} background agents are back in {name}, boss.",
            item.repeats + 1
        ),
        Kind::AgentDone => format!("A background agent is back: {name}."),
        Kind::TaskDone => format!("That's done, boss: {name}."),
    }
}

/// What the announcer knows of the moment ([`Desk::step`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Env {
    /// He's talking, thinking over a question or hearing one: not now.
    pub busy: bool,
    /// People are talking (the ears heard a voice just now): wait for a
    /// gap.
    pub voices: bool,
    /// The user is away (the notifications hubs say so): the phone gets
    /// it; he keeps quiet.
    pub away: bool,
    /// He was told to go quiet (the wake word is muted).
    pub muted: bool,
    /// He's in a conversation with the user: like the user talking, not
    /// now (unless they asked, "what you got?"); it all waits till it
    /// closes.
    pub conversation: bool,
}

/// Why he kept quiet ([`Action::Summary`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quiet {
    Away,
    Muted,
}

/// What to do now ([`Desk::step`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing (nothing waiting, or not a good time).
    Idle,
    /// Say this item (taken from the queue).
    Say(Item),
    /// Chime softly: something's waiting and the talk drags on.
    Chime,
    /// Back from away or quiet with several things waiting: all of them
    /// in one go (taken from the queue).
    Summary(Quiet, Vec<Item>),
}

/// How long the [`Desk`] waits, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// People talking this long without a gap: one chime.
    pub patience_ms: u64,
    /// Held this long with something waiting: one soft reminder chime.
    pub remind_ms: u64,
    /// "Not right now" this soon after he said something holds that too
    /// (it's said again first on "what you got?").
    pub hold_window_ms: u64,
}

/// How long he's held before the reminder chime.
pub const REMIND_AFTER_MS: u64 = 15 * 60_000;

impl Default for Timing {
    fn default() -> Self {
        Self {
            patience_ms: 20_000,
            remind_ms: REMIND_AFTER_MS,
            hold_window_ms: 2 * 60_000,
        }
    }
}

/// The announcer's state: the queue and what was said last. Pure: the
/// time comes in as Unix milliseconds ([`Desk::step`]), so it's tested
/// with a made-up clock.
#[derive(Debug, Default)]
pub struct Desk {
    pub queue: Queue,
    pub timing: Timing,
    /// The last item said, and when.
    last: Option<(Item, u64)>,
    /// Waiting for a gap in the talk since (Unix ms).
    waiting_since: Option<u64>,
    /// Chimed during this wait.
    chimed: bool,
    /// Held ("not right now") since (Unix ms).
    held_since: Option<u64>,
    /// The reminder chime of this hold was given.
    reminded: bool,
    /// The user asked for it ("what you got?"): out with all of it, gap
    /// or not.
    asked: bool,
    /// Kept quiet (away, muted) since the last step, and why.
    quiet: Option<Quiet>,
}

impl Desk {
    pub fn new(timing: Timing) -> Self {
        Self {
            timing,
            ..Default::default()
        }
    }

    pub fn push(&mut self, item: Item) -> u64 {
        self.queue.push(item)
    }

    /// The last item said, and when (Unix ms).
    pub fn last(&self) -> Option<&(Item, u64)> {
        self.last.as_ref()
    }

    /// Waiting for a gap in the talk (since, Unix ms).
    pub fn waiting_for_gap(&self) -> Option<u64> {
        self.waiting_since
    }

    /// Held ("not right now") since (Unix ms).
    pub fn held_since(&self) -> Option<u64> {
        self.held_since
    }

    /// Something to hold: he said something a moment ago, or has
    /// something waiting.
    pub fn can_hold(&self, now: u64) -> bool {
        !self.queue.is_empty() || self.recent(now).is_some()
    }

    /// Drop everything waiting, unsaid, and the hold.
    pub fn clear(&mut self) -> usize {
        let n = self.queue.take_all().len();
        self.held_since = None;
        self.reminded = false;
        self.asked = false;
        self.last = None;
        n
    }

    /// The panel's view: what waits, in order, and the hold.
    pub fn view(&self) -> (Vec<HeldItem>, vibe_client::jarvis::HoldView) {
        let items = self.queue.items().iter().map(Item::held_item).collect();
        let hold = vibe_client::jarvis::HoldView {
            held_since_ms: self.held_since.unwrap_or(0),
            reminded: self.reminded,
            quiet: String::new(),
        };
        (items, hold)
    }

    /// The last item said, if within the hold window of `now`.
    fn recent(&self, now: u64) -> Option<&Item> {
        self.last
            .as_ref()
            .filter(|(_, at)| now.saturating_sub(*at) <= self.timing.hold_window_ms)
            .map(|(i, _)| i)
    }

    /// "Not right now": keep everything for later. What he just said goes
    /// back in front (it's said again first); what comes in meanwhile
    /// stacks behind it quietly. Returns whether anything is held.
    pub fn hold(&mut self, now: u64) -> bool {
        if let Some(item) = self.recent(now).cloned() {
            self.queue.put_back(item);
        }
        self.last = None;
        self.held_since = Some(now);
        self.reminded = false;
        self.asked = false;
        self.waiting_since = None;
        self.chimed = false;
        !self.queue.is_empty()
    }

    /// "What you got?": out with it, in order, from where he left off
    /// (people talking or not: the user asked). Returns how many wait.
    pub fn resume(&mut self) -> usize {
        self.held_since = None;
        self.reminded = false;
        self.asked = !self.queue.is_empty();
        self.queue.len()
    }

    /// What to do at `now` in `env`: one item at a time, never over
    /// himself, and not over people talking: he waits for a gap, and
    /// chimes once when it drags on past [`Timing::patience_ms`]. Held,
    /// he says nothing, and chimes once after [`Timing::remind_ms`].
    ///
    /// Away or muted, he says nothing at all (items still queue); back,
    /// with more than one waiting, he sums them up in one go.
    pub fn step(&mut self, now: u64, env: Env) -> Action {
        if env.away || env.muted {
            // Away beats muted (the phone has it).
            let why = if env.away { Quiet::Away } else { Quiet::Muted };
            self.quiet = Some(why);
            self.waiting_since = None;
            self.chimed = false;
            return Action::Idle;
        }
        if env.busy || (env.conversation && !self.asked) {
            return Action::Idle;
        }
        if let Some(since) = self.held_since {
            // Held: what came in while away stays held, no summary.
            self.quiet = None;
            if !self.reminded
                && !self.queue.is_empty()
                && now.saturating_sub(since) >= self.timing.remind_ms
            {
                self.reminded = true;
                return Action::Chime;
            }
            return Action::Idle;
        }
        if self.queue.is_empty() {
            self.waiting_since = None;
            self.chimed = false;
            self.asked = false;
            self.quiet = None;
            return Action::Idle;
        }
        if env.voices && !self.asked {
            let since = *self.waiting_since.get_or_insert(now);
            if !self.chimed && now.saturating_sub(since) >= self.timing.patience_ms {
                self.chimed = true;
                return Action::Chime;
            }
            return Action::Idle;
        }
        if let Some(why) = self.quiet.take()
            && self.queue.len() > 1
        {
            self.asked = false;
            self.last = None;
            self.waiting_since = None;
            self.chimed = false;
            return Action::Summary(why, self.queue.take_all());
        }
        let Some(item) = self.queue.pop() else {
            return Action::Idle;
        };
        self.waiting_since = None;
        self.chimed = false;
        self.last = Some((item.clone(), now));
        Action::Say(item)
    }
}

/// How the announcer paces itself.
#[derive(Debug, Clone)]
pub struct AnnounceConfig {
    /// How often the moment is looked at again (is he still talking?).
    pub poll: std::time::Duration,
    /// A voice heard this recently means people are talking.
    pub gap: std::time::Duration,
    pub timing: Timing,
    /// How often presence is reported to the hosts.
    pub heartbeat: std::time::Duration,
}

impl Default for AnnounceConfig {
    fn default() -> Self {
        Self {
            poll: std::time::Duration::from_millis(300),
            gap: std::time::Duration::from_millis(1500),
            timing: Timing::default(),
            heartbeat: crate::presence::HEARTBEAT,
        }
    }
}

/// The running announcer: the [`Desk`] and its wake-up.
pub struct Announcer {
    pub cfg: AnnounceConfig,
    desk: std::sync::Mutex<Desk>,
    wake: tokio::sync::Notify,
}

impl Announcer {
    pub fn new(cfg: AnnounceConfig) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            desk: std::sync::Mutex::new(Desk::new(cfg.timing)),
            cfg,
            wake: tokio::sync::Notify::new(),
        })
    }

    pub fn desk(&self) -> std::sync::MutexGuard<'_, Desk> {
        self.desk.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue `item` and look at the moment at once.
    pub fn push(&self, item: Item) {
        self.desk().push(item);
        self.wake.notify_one();
    }

    /// Look at the moment again now (something changed).
    pub fn poke(&self) {
        self.wake.notify_one();
    }

    /// The brain's context section for what he last brought up
    /// ([`spoke_up_section`]).
    pub fn context_section(&self) -> String {
        spoke_up_section(self.desk().last(), vibe_client::jarvis::now_ms())
    }
}

/// How long what he last brought up stays in the brain's context.
pub const SPOKE_UP_FRESH_MS: u64 = 10 * 60 * 1000;

/// The brain's context lines for `last` (what he last said on his own,
/// and when), while fresh: so "yeah, allow it" or "tell me more" right
/// after an announcement is about it. A prompt waiting names its session,
/// for `answer_prompt`.
pub fn spoke_up_section(last: Option<&(Item, u64)>, now_ms: u64) -> String {
    let Some((item, at)) = last else {
        return String::new();
    };
    if now_ms.saturating_sub(*at) > SPOKE_UP_FRESH_MS {
        return String::new();
    }
    let mut out = format!(
        "You last spoke up on your own at {}: \"{}\"",
        crate::context::clock(*at),
        brief(item)
    );
    match (&item.session_id, item.kind) {
        (Some(sid), Kind::Prompt) => out.push_str(&format!(
            " (session id {} on host key {}). If the user's words answer it (\"yeah, allow it\", \
             \"no\", or what to tell it), call answer_prompt with that session and their words.\n",
            crate::context::short_id(sid),
            item.host
        )),
        (Some(sid), _) => out.push_str(&format!(
            " (session id {} on host key {}).\n",
            crate::context::short_id(sid),
            item.host
        )),
        (None, _) => out.push('\n'),
    }
    out
}

/// `item` in a few words, for a summary ("Fix the parser is done").
pub fn short(item: &Item) -> String {
    let name = item.name.trim().trim_end_matches('.');
    match item.kind {
        Kind::Prompt => format!("{name} is waiting on you"),
        Kind::Done => format!("{name} is done"),
        Kind::CiFailed => format!("CI's red on {name}"),
        Kind::JobFailed => format!("the job on \"{name}\" fell over"),
        Kind::AgentDone => format!("a background agent is back ({name})"),
        Kind::TaskDone => format!("{name} is done"),
    }
}

/// Most items named in a summary; the rest are counted.
pub const SUMMARY_NAMED: usize = 5;

/// What he says coming back from `why` with `items` waiting.
pub fn summary(why: Quiet, items: &[Item]) -> String {
    let when = match why {
        Quiet::Away => "While you were away",
        Quiet::Muted => "While I was quiet",
    };
    let mut parts: Vec<String> = items.iter().take(SUMMARY_NAMED).map(short).collect();
    if items.len() > SUMMARY_NAMED {
        parts.push(format!("and {} more", items.len() - SUMMARY_NAMED));
    }
    let mut line = format!("{when}, boss: {} things. ", items.len());
    line.push_str(&crate::ears::phrases::capitalize(&parts.join("; ")));
    line.push('.');
    line
}

/// The first line of a gist card's intent, as a name ("Dale's tavern
/// dialogue").
pub fn card_name(c: &vibe_client::jarvis::GistCard) -> Option<String> {
    c.intent
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| crate::hub::clip(l.trim_end_matches('.'), 80))
}

impl crate::app::Jarvis {
    /// Speak up about what the hosts push (and what the hub is handed,
    /// [`crate::hub::Hub::speak_up`]), one at a time, until the app
    /// goes.
    pub async fn run_announcer(
        self: std::sync::Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<(String, HostEvent)>,
    ) {
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some((host, ev)) => self.on_host_event(&host, &ev),
                    None => return,
                },
                _ = self.announcer.wake.notified() => {}
                _ = tokio::time::sleep(self.announcer.cfg.poll) => {}
            }
            self.announce_now();
        }
    }

    /// Host `host`'s event `ev`: queued when it is worth bringing up
    /// (said when it's a good time).
    pub fn on_host_event(&self, host: &str, ev: &HostEvent) {
        let Some(item) = item_of(host, ev) else {
            return;
        };
        let item = self.named(item);
        self.hub.debug(
            vibe_client::jarvis::DebugKind::Event,
            &format!("to bring up: {}", item.kind.label()),
            &brief(&item),
        );
        self.announcer.push(item);
    }

    /// The user's `text` is "not right now" or "what you got?" about what
    /// he brings up: done here, and `Some` with what he says back (empty:
    /// nothing, the items themselves follow). `None`: it isn't (nothing
    /// to hold or resume, or other words): the brain hears it.
    pub fn on_hold_phrase(&self, text: &str) -> Option<String> {
        use crate::ears::phrases::{Hold, hold};
        let h = hold(text)?;
        let now = vibe_client::jarvis::now_ms();
        let reply = match h {
            Hold::Hold => {
                let mut d = self.announcer.desk();
                if !d.can_hold(now) && d.held_since().is_none() {
                    return None;
                }
                d.hold(now);
                let n = d.queue.len();
                drop(d);
                self.hub.stop_speaking();
                if let Some(ears) = &self.ears {
                    ears.control.cancel_follow_up();
                }
                self.hub.debug(
                    vibe_client::jarvis::DebugKind::Event,
                    &format!("held ({n} waiting)"),
                    text,
                );
                "Sure thing, boss. I'll hold it.".to_string()
            }
            Hold::Resume => {
                let mut d = self.announcer.desk();
                if d.held_since().is_none() && d.queue.is_empty() {
                    return None;
                }
                let n = d.resume();
                drop(d);
                self.hub.debug(
                    vibe_client::jarvis::DebugKind::Event,
                    &format!("resumed ({n} waiting)"),
                    text,
                );
                self.announcer.poke();
                if n == 0 {
                    "Nothing waiting, boss.".to_string()
                } else {
                    String::new()
                }
            }
        };
        self.publish_held("");
        Some(reply)
    }

    /// Out with what's held (the panel's "Go ahead").
    pub fn resume_held(&self) {
        let n = self.announcer.desk().resume();
        self.hub.debug(
            vibe_client::jarvis::DebugKind::Event,
            &format!("resumed from the panel ({n} waiting)"),
            "",
        );
        self.announcer.poke();
        self.publish_held("");
    }

    /// Drop what's held and waiting, unsaid (the panel's "Drop all").
    pub fn clear_held(&self) {
        let n = self.announcer.desk().clear();
        self.hub.debug(
            vibe_client::jarvis::DebugKind::Event,
            &format!("dropped {n} held item(s) from the panel"),
            "",
        );
        self.publish_held("");
    }

    /// What waits and why, into the status (the panel's Held tab, the
    /// brain's context). `quiet`: why he keeps quiet, if not a hold.
    fn publish_held(&self, quiet: &str) {
        let (items, mut hold) = {
            let d = self.announcer.desk();
            let (items, mut hold) = d.view();
            if hold.held_since_ms == 0 && !items.is_empty() && d.waiting_for_gap().is_some() {
                hold.quiet = "waiting for a gap in the talk".into();
            }
            (items, hold)
        };
        if hold.quiet.is_empty() && !items.is_empty() {
            hold.quiet = quiet.to_string();
        }
        self.hub.update_status(|s| {
            s.held = items;
            s.hold = hold;
        });
    }

    /// What's going on right now, for the [`Desk`].
    fn moment(&self) -> Env {
        let status = self.hub.status();
        let busy = self.hub.is_speaking()
            || status.brain.state == vibe_client::jarvis::BrainState::Thinking
            || status.ears.state == vibe_client::jarvis::EarsState::Hearing;
        let voices = self
            .ears
            .as_ref()
            .is_some_and(|e| e.voice_active(self.announcer.cfg.gap));
        let muted =
            self.ears.is_some() && status.ears.muted_until_ms > vibe_client::jarvis::now_ms();
        let away = self.presence.away(std::time::Instant::now());
        Env {
            busy,
            voices,
            away,
            muted,
            conversation: self.in_conversation(),
        }
    }

    /// Report presence to every connected host every
    /// [`crate::presence::HEARTBEAT`] (and at once when the user talks or
    /// types to him), and keep their answers: away, he keeps quiet.
    pub async fn run_presence(self: std::sync::Arc<Self>) {
        let mut was_away = false;
        loop {
            let report = self.presence.report(self.hub.since_user());
            for slot in self.pool.hosts() {
                if slot.client().is_none() {
                    self.presence.forget(&slot.spec.key);
                    continue;
                }
                let msg = vibe_proto::ClientMsg::ReportPresence(Box::new(report.clone()));
                // Anything else (an older daemon, a blip): the next
                // heartbeat tries again.
                if let Ok(vibe_proto::ServerMsg::Presence(p)) = slot.request(msg).await {
                    self.presence
                        .record(&slot.spec.key, p, std::time::Instant::now());
                }
            }
            let away = self.presence.away(std::time::Instant::now());
            if away != was_away {
                was_away = away;
                self.hub.debug(
                    vibe_client::jarvis::DebugKind::Event,
                    if away {
                        "the user is away: keeping quiet, the phone gets it"
                    } else {
                        "the user is back"
                    },
                    "",
                );
                self.announcer.poke();
            }
            tokio::select! {
                _ = tokio::time::sleep(self.announcer.cfg.heartbeat) => {}
                _ = self.hub.user_active() => {}
            }
        }
    }

    /// Step the desk and do what it says.
    fn announce_now(&self) {
        let env = self.moment();
        self.step_desk(env);
        let quiet = if env.away {
            "you're away (your phone gets the pushes)".to_string()
        } else if env.muted {
            let until = self.hub.status().ears.muted_until_ms;
            format!("I'm muted till {}", crate::context::clock(until))
        } else if env.conversation {
            "we're talking (it waits till the conversation's over)".to_string()
        } else {
            String::new()
        };
        self.publish_held(&quiet);
    }

    fn step_desk(&self, mut env: Env) {
        let mut first = true;
        loop {
            if !std::mem::take(&mut first) {
                env = self.moment();
            }
            let (action, held) = {
                let mut d = self.announcer.desk();
                let a = d.step(vibe_client::jarvis::now_ms(), env);
                (a, d.held_since().is_some())
            };
            match action {
                Action::Idle => return,
                Action::Chime => {
                    self.hub.debug(
                        vibe_client::jarvis::DebugKind::Event,
                        if held {
                            "chimed: a reminder, things are held"
                        } else {
                            "chimed: something's waiting and people keep talking"
                        },
                        "",
                    );
                    self.hub.chime();
                    return;
                }
                Action::Summary(why, items) => {
                    let items: Vec<Item> = items
                        .into_iter()
                        .filter(|i| self.still_worth_it(i))
                        .collect();
                    match items.len() {
                        0 => continue,
                        // Only one still matters: said as usual.
                        1 => self.say_item(&items[0]),
                        _ => {
                            self.hub.debug(
                                vibe_client::jarvis::DebugKind::Event,
                                &format!("summed up {} item(s)", items.len()),
                                "",
                            );
                            self.hub.notice(&summary(why, &items));
                            self.follow_up();
                        }
                    }
                    return;
                }
                Action::Say(item) => {
                    if !self.still_worth_it(&item) {
                        self.hub.debug(
                            vibe_client::jarvis::DebugKind::Event,
                            &format!("dropped: {} (not any more)", item.kind.label()),
                            &brief(&item),
                        );
                        continue;
                    }
                    self.say_item(&item);
                    return;
                }
            }
        }
    }

    /// Say `item`, and listen for "not right now" after it.
    fn say_item(&self, item: &Item) {
        // What he brought up is what "yeah, allow it" is about.
        if let Some(sid) = &item.session_id {
            self.gate
                .spoke_up(&crate::authorize::session_key(&item.host, sid));
        }
        if let Some(job) = &item.job {
            self.jobs.ask_again(job);
        }
        if item.full.trim().is_empty() {
            self.hub.notice(&brief(item));
        } else {
            // His answer, come back later: a Jarvis line ("yeah" to a
            // question in it answers it).
            self.hub.jarvis_answered(&item.full, &brief(item));
        }
        self.follow_up();
    }

    /// `item` still matters: a prompt's session still waits for input.
    fn still_worth_it(&self, item: &Item) -> bool {
        if item.kind != Kind::Prompt {
            return true;
        }
        let Some(session) = &item.session_id else {
            return true;
        };
        let Some(slot) = self
            .pool
            .hosts()
            .into_iter()
            .find(|s| s.spec.key == item.host)
        else {
            return true;
        };
        let s = slot.lock();
        match s.sessions.get(session) {
            Some(info) => info.status == vibe_proto::SessionStatus::NeedsInput,
            // Not listed (yet): trust the notification.
            None => true,
        }
    }

    /// `item` named by its session's gist card, else the session's name
    /// (else the notification's title, as it came).
    fn named(&self, mut item: Item) -> Item {
        if !matches!(item.kind, Kind::Prompt | Kind::Done) {
            return item;
        }
        let Some(session) = item.session_id.clone() else {
            return item;
        };
        if let Some(name) = self
            .gists
            .find(Some(&item.host), &session)
            .as_ref()
            .and_then(card_name)
        {
            item.name = name;
            return item;
        }
        if let Some(slot) = self
            .pool
            .hosts()
            .into_iter()
            .find(|s| s.spec.key == item.host)
            && let Some(info) = slot.lock().sessions.get(&session)
        {
            item.name = crate::snapshot::session_name(info);
        }
        item
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: HostEventKind, session: Option<&str>, title: &str, body: &str) -> HostEvent {
        HostEvent {
            at_ms: 1_000,
            kind,
            session_id: session.map(str::to_string),
            project_id: Some("vibe-ide".into()),
            title: title.into(),
            body: body.into(),
            background: false,
        }
    }

    fn item(kind: Kind, subject: &str, at_ms: u64) -> Item {
        Item::new(kind, "box", subject, subject, at_ms)
    }

    #[test]
    fn the_last_prompt_he_spoke_up_about_is_in_the_context_while_fresh() {
        let mut it = item(Kind::Prompt, "s2", 1_000);
        it.session_id = Some("abcdef1234".into());
        it.name = "The tavern".into();
        it.host = "box".into();
        let last = (it, 1_000);
        let s = spoke_up_section(Some(&last), 61_000);
        assert!(s.contains("\"Boss, The tavern is waiting on you.\""), "{s}");
        assert!(s.contains("(session id abcdef12 on host key box)"), "{s}");
        assert!(s.contains("call answer_prompt"), "{s}");
        // Stale, or nothing said: nothing.
        assert_eq!(
            spoke_up_section(Some(&last), 1_000 + SPOKE_UP_FRESH_MS + 1),
            ""
        );
        assert_eq!(spoke_up_section(None, 0), "");
        // A done isn't answered.
        let mut done = last.clone();
        done.0.kind = Kind::Done;
        assert!(!spoke_up_section(Some(&done), 2_000).contains("answer_prompt"));
    }

    #[test]
    fn prompts_go_before_done_before_ci() {
        let mut q = Queue::default();
        q.push(item(Kind::CiFailed, "ci", 1));
        q.push(item(Kind::Done, "s1", 2));
        q.push(item(Kind::AgentDone, "s3", 0));
        q.push(item(Kind::Prompt, "s2", 3));
        q.push(item(Kind::Done, "s4", 1));
        let order: Vec<_> = std::iter::from_fn(|| q.pop())
            .map(|i| (i.kind, i.subject))
            .collect();
        assert_eq!(
            order,
            [
                (Kind::Prompt, "s2".to_string()),
                // Same kind: oldest first.
                (Kind::Done, "s4".into()),
                (Kind::Done, "s1".into()),
                (Kind::CiFailed, "ci".into()),
                (Kind::AgentDone, "s3".into()),
            ]
        );
    }

    #[test]
    fn the_same_session_and_kind_is_one_item() {
        let mut q = Queue::default();
        let a = q.push(item(Kind::Done, "s1", 1));
        q.push(item(Kind::Prompt, "s2", 2));
        let mut again = item(Kind::Done, "s1", 5);
        again.detail = "All tests pass".into();
        assert_eq!(q.push(again), a);
        assert_eq!(q.len(), 2);
        let done = q.items().iter().find(|i| i.kind == Kind::Done).unwrap();
        assert_eq!((done.repeats, done.at_ms), (1, 5));
        assert_eq!(done.detail, "All tests pass");
        // Another host's session of the same id is another thing.
        let mut other = item(Kind::Done, "s1", 6);
        other.host = "laptop".into();
        q.push(other);
        assert_eq!(q.len(), 3);
        // A done drops its session's prompt: it moved on.
        q.push(item(Kind::Done, "s2", 7));
        assert!(q.items().iter().all(|i| i.kind == Kind::Done));
    }

    #[test]
    fn a_held_item_goes_back_in_front() {
        let mut q = Queue::default();
        q.push(item(Kind::Prompt, "s1", 1));
        let first = q.pop().unwrap();
        q.push(item(Kind::Prompt, "s2", 0));
        q.put_back(first.clone());
        assert_eq!(q.pop().unwrap().subject, "s1");
        assert_eq!(q.pop().unwrap().subject, "s2");
        // The same thing came in meanwhile: one item.
        q.push(item(Kind::Prompt, "s1", 9));
        q.put_back(first);
        assert_eq!(q.len(), 1);
        assert_eq!(q.peek().unwrap().repeats, 1);
    }

    const QUIET: Env = Env {
        busy: false,
        voices: false,
        away: false,
        muted: false,
        conversation: false,
    };
    const TALK: Env = Env {
        voices: true,
        ..QUIET
    };
    const AWAY: Env = Env {
        away: true,
        ..QUIET
    };
    const MUTED: Env = Env {
        muted: true,
        ..QUIET
    };

    fn said(a: Action) -> String {
        match a {
            Action::Say(i) => i.subject,
            other => panic!("expected an item, got {other:?}"),
        }
    }

    #[test]
    fn he_waits_for_a_gap_and_chimes_once_when_it_drags_on() {
        let mut d = Desk::new(Timing {
            patience_ms: 20_000,
            ..Default::default()
        });
        assert_eq!(d.step(0, QUIET), Action::Idle);
        d.push(item(Kind::Done, "s1", 0));
        // Never over himself.
        let busy = Env {
            busy: true,
            ..QUIET
        };
        assert_eq!(d.step(0, busy), Action::Idle);
        // People talking: he waits...
        assert_eq!(d.step(1_000, TALK), Action::Idle);
        assert_eq!(d.step(20_000, TALK), Action::Idle);
        // ...chimes once when it drags on...
        assert_eq!(d.step(21_000, TALK), Action::Chime);
        assert_eq!(d.step(40_000, TALK), Action::Idle);
        assert_eq!(d.step(90_000, TALK), Action::Idle);
        // ...and speaks in the gap.
        assert_eq!(said(d.step(91_000, QUIET)), "s1");
        // A new wait can chime again.
        d.push(item(Kind::Done, "s2", 0));
        assert_eq!(d.step(100_000, TALK), Action::Idle);
        assert_eq!(d.step(120_000, TALK), Action::Chime);
        assert_eq!(said(d.step(120_500, QUIET)), "s2");
        assert_eq!(d.last().unwrap().1, 120_500);
    }

    #[test]
    fn an_open_conversation_is_like_the_user_talking() {
        let mut d = Desk::default();
        let talking = Env {
            conversation: true,
            ..QUIET
        };
        d.push(item(Kind::Done, "s1", 0));
        // Queued while they talk, however long...
        for t in [1_000, 60_000, 10 * 60_000] {
            assert_eq!(d.step(t, talking), Action::Idle, "at {t}");
        }
        // ...said once it closes.
        assert_eq!(said(d.step(10 * 60_000 + 1, QUIET)), "s1");
        // "What you got?" in the conversation: out with it.
        d.push(item(Kind::Done, "s2", 0));
        d.resume();
        assert_eq!(said(d.step(11 * 60_000, talking)), "s2");
    }

    #[test]
    fn not_right_now_holds_new_ones_stack_and_what_you_got_resumes_in_order() {
        let mut d = Desk::default();
        let min = 60_000;
        d.push(item(Kind::Done, "s1", 0));
        assert_eq!(said(d.step(1_000, QUIET)), "s1");
        // "Not right now", a moment after: s1 is held too.
        assert!(d.can_hold(5_000));
        assert!(d.hold(5_000));
        // Three more stack quietly (a prompt among them).
        d.push(item(Kind::CiFailed, "ci", 6_000));
        d.push(item(Kind::Prompt, "s2", 7_000));
        d.push(item(Kind::Done, "s3", 8_000));
        for t in [10_000, min, 10 * min] {
            assert_eq!(d.step(t, QUIET), Action::Idle, "held at {t}");
        }
        assert_eq!(d.queue.len(), 4);
        // One soft chime after 15 minutes held, and only one.
        assert_eq!(d.step(5_000 + REMIND_AFTER_MS - 1, QUIET), Action::Idle);
        assert_eq!(d.step(5_000 + REMIND_AFTER_MS, QUIET), Action::Chime);
        assert_eq!(d.step(5_000 + 2 * REMIND_AFTER_MS, QUIET), Action::Idle);
        // "What you got?": where he left off, then by urgency; people
        // talking don't stop it (the user asked).
        assert_eq!(d.resume(), 4);
        let t = 40 * min;
        let order: Vec<String> = (0..4).map(|i| said(d.step(t + i, TALK))).collect();
        assert_eq!(order, ["s1", "s2", "s3", "ci"]);
        assert_eq!(d.step(t + 10, QUIET), Action::Idle);
        // Once it's all out, a new one waits for a gap again.
        d.push(item(Kind::Done, "s4", t));
        assert_eq!(d.step(t + 20, TALK), Action::Idle);
    }

    #[test]
    fn a_hold_long_after_the_last_item_keeps_only_whats_waiting() {
        let mut d = Desk::default();
        d.push(item(Kind::Done, "s1", 0));
        assert_eq!(said(d.step(0, QUIET)), "s1");
        // Nothing said recently, nothing waiting: nothing to hold.
        assert!(!d.can_hold(10 * 60_000));
        // A hold with nothing waiting still holds what comes next...
        assert!(!d.hold(10 * 60_000));
        d.push(item(Kind::Prompt, "s2", 0));
        assert_eq!(d.step(11 * 60_000, QUIET), Action::Idle);
        // ...and no reminder for an empty hold.
        let mut e = Desk::default();
        e.hold(0);
        assert_eq!(e.step(REMIND_AFTER_MS, QUIET), Action::Idle);
        assert_eq!(e.resume(), 0);
        assert_eq!(d.resume(), 1);
        assert_eq!(said(d.step(12 * 60_000, QUIET)), "s2");
    }

    #[test]
    fn away_he_says_nothing_and_sums_it_up_when_back() {
        let mut d = Desk::default();
        d.push(item(Kind::Done, "s1", 0));
        d.push(item(Kind::Prompt, "s2", 1));
        // Away: nothing, not even a chime, however long.
        for t in [0, 60_000, REMIND_AFTER_MS * 2] {
            assert_eq!(d.step(t, AWAY), Action::Idle);
        }
        d.push(item(Kind::CiFailed, "ci", 2));
        // Back: one summary of all of it, most urgent first.
        let Action::Summary(why, items) = d.step(REMIND_AFTER_MS * 3, QUIET) else {
            panic!("expected a summary");
        };
        assert_eq!(why, Quiet::Away);
        let subjects: Vec<&str> = items.iter().map(|i| i.subject.as_str()).collect();
        assert_eq!(subjects, ["s2", "s1", "ci"]);
        assert_eq!(
            summary(why, &items),
            "While you were away, boss: 3 things. S2 is waiting on you; s1 is done; CI's red \
             on ci."
        );
        assert!(d.queue.is_empty());
        // Away with one waiting: said as usual when back.
        d.push(item(Kind::Done, "s3", 0));
        assert_eq!(d.step(0, AWAY), Action::Idle);
        assert_eq!(said(d.step(1, QUIET)), "s3");
    }

    #[test]
    fn muted_they_queue_silently_and_come_as_a_summary() {
        let mut d = Desk::default();
        for i in 0..7 {
            d.push(item(Kind::Done, &format!("s{i}"), i));
            assert_eq!(d.step(i, MUTED), Action::Idle);
        }
        let Action::Summary(why, items) = d.step(10, QUIET) else {
            panic!("expected a summary");
        };
        assert_eq!(why, Quiet::Muted);
        let text = summary(why, &items);
        assert!(
            text.starts_with("While I was quiet, boss: 7 things. S0 is done;"),
            "{text}"
        );
        assert!(text.ends_with("; and 2 more."), "{text}");
        // Held and muted: still held when unmuted (no summary).
        d.push(item(Kind::Done, "a", 0));
        d.push(item(Kind::Done, "b", 0));
        d.hold(20);
        assert_eq!(d.step(30, MUTED), Action::Idle);
        assert_eq!(d.step(40, QUIET), Action::Idle);
        assert_eq!(d.resume(), 2);
        assert_eq!(said(d.step(50, QUIET)), "a");
    }

    #[test]
    fn which_events_are_announced() {
        let prompt = item_of(
            "box",
            &ev(
                HostEventKind::SessionInput,
                Some("s1"),
                "Fix the parser",
                "Asks to use Bash: cargo test",
            ),
        )
        .unwrap();
        assert_eq!((prompt.kind, prompt.subject.as_str()), (Kind::Prompt, "s1"));
        assert_eq!(
            brief(&prompt),
            "Boss, Fix the parser is waiting on you: Asks to use Bash: cargo test."
        );
        let done = item_of(
            "box",
            &ev(
                HostEventKind::SessionDone,
                Some("s1"),
                "Fix the parser",
                "Finished its turn",
            ),
        )
        .unwrap();
        assert_eq!(brief(&done), "Fix the parser is done, boss.");
        // CI: only red runs, one subject per workflow and branch.
        let red = |n: u32, body: &str| {
            item_of(
                "box",
                &ev(
                    HostEventKind::ActionsRunFinished,
                    None,
                    &format!("CI #{n} on master"),
                    body,
                ),
            )
        };
        let a = red(12, "failure: Fix the build").unwrap();
        assert_eq!(a.kind, Kind::CiFailed);
        assert_eq!(a.subject, red(13, "timed out").unwrap().subject);
        assert_eq!(
            brief(&a),
            "CI's red, boss: CI #12 on master, failure: Fix the build."
        );
        assert!(red(14, "success: Fix the build").is_none());
        assert!(red(15, "cancelled").is_none());
        // Sub-agents: only background ones finishing.
        let mut agent = ev(
            HostEventKind::AgentFinished,
            Some("s1"),
            "Explore in Fix the parser: completed",
            "",
        );
        assert!(item_of("box", &agent).is_none());
        agent.background = true;
        assert_eq!(item_of("box", &agent).unwrap().kind, Kind::AgentDone);
        agent.kind = HostEventKind::AgentStarted;
        assert!(item_of("box", &agent).is_none());
    }
}
