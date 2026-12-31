//! The GUI's side of the host's notification hub (pure rules): the feed
//! as the bell shows it, where a notification's link leads, how a pushed
//! one becomes a toast, the Settings → Notifications edits, and the
//! one-time migration of the GUI's old "notify when…" toggles.
//!
//! The hub (in `vibed`) decides what notifies; nothing here does.

use vibe_proto::{
    NOTIFICATION_FEED_CAP, Notification, NotificationFeed, NotifyChannel, NotifyKind, NotifyRoute,
    NotifySettings, PhoneSettings,
};

/// Prefix of a link to a session (`vibe://session/<id>`).
pub const SESSION_LINK: &str = "vibe://session/";

/// Where clicking a notification leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A session (its tab, in its project's workspace).
    Session(String),
    /// A web page (an Actions run on GitHub).
    Url(String),
    /// A Dev Drive's status (`vibe://devdrive/<letter>`), with Reattach.
    DevDrive(char),
    /// Nothing to open (or a link this GUI doesn't know).
    None,
}

/// `n`'s link as a [`Target`].
pub fn target(n: &Notification) -> Target {
    let Some(link) = n.link.as_deref().map(str::trim) else {
        return Target::None;
    };
    if let Some(id) = link.strip_prefix(SESSION_LINK) {
        let id = id.trim_end_matches('/');
        return if id.is_empty() {
            Target::None
        } else {
            Target::Session(id.to_string())
        };
    }
    if link.starts_with(super::dev_drive_status::DEV_DRIVE_LINK) {
        return super::dev_drive_status::link_letter(link).map_or(Target::None, Target::DevDrive);
    }
    if link.starts_with("https://") || link.starts_with("http://") {
        return Target::Url(link.to_string());
    }
    Target::None
}

/// The session `n` is about, if any.
pub fn session_of(n: &Notification) -> Option<String> {
    match target(n) {
        Target::Session(id) => Some(id),
        _ => None,
    }
}

/// Recount `feed.unread`.
fn recount(feed: &mut NotificationFeed) {
    feed.unread = feed.items.iter().filter(|n| !n.read).count() as u32;
}

/// A pushed notification joins the feed (newest first, capped). `false`
/// when the feed already had it.
pub fn apply_posted(feed: &mut NotificationFeed, n: Notification) -> bool {
    if feed.items.iter().any(|x| x.id == n.id) {
        return false;
    }
    feed.items.insert(0, n);
    feed.items.truncate(NOTIFICATION_FEED_CAP);
    recount(feed);
    true
}

/// Mark `ids` read (every one when empty), as the daemon will.
pub fn mark_read(feed: &mut NotificationFeed, ids: &[String]) {
    for n in &mut feed.items {
        if ids.is_empty() || ids.contains(&n.id) {
            n.read = true;
        }
    }
    recount(feed);
}

/// The bell's badge: `None` at zero, `99+` past 99.
pub fn unread_badge(unread: u32) -> Option<String> {
    match unread {
        0 => None,
        1..=99 => Some(unread.to_string()),
        _ => Some("99+".into()),
    }
}

/// How a toast looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Success,
    Warning,
    Error,
    Info,
}

/// The toast's tone: done is a success, input a warning, an Actions run
/// by its outcome (its body starts with the conclusion).
pub fn tone(n: &Notification) -> Tone {
    match n.kind {
        NotifyKind::SessionDone => Tone::Success,
        NotifyKind::SessionInput => Tone::Warning,
        NotifyKind::ActionsRunFinished => {
            let outcome = n.body.split(':').next().unwrap_or_default().trim();
            match outcome {
                "success" => Tone::Success,
                "failure" | "timed out" | "startup failure" => Tone::Error,
                _ => Tone::Info,
            }
        }
        NotifyKind::ScheduleRun => Tone::Info,
        NotifyKind::DevDrive => Tone::Warning,
    }
}

/// The toast's title and message. `project`: the project's name, shown
/// when the notification isn't about the open one.
pub fn toast_text(n: &Notification, project: Option<&str>) -> (String, String) {
    let title = match project.filter(|p| !p.is_empty()) {
        Some(p) => format!("{p} · {}", n.title),
        None => n.title.clone(),
    };
    (title, n.body.clone())
}

/// What the user is looking at, for [`wants_toast`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Viewing<'a> {
    /// The window has focus.
    pub focused: bool,
    /// The session shown in the open workspace (its tab selected, the
    /// sessions view up, no overlay over it).
    pub session: Option<&'a str>,
}

/// Whether a pushed notification is shown at all: not when it is about
/// the very session the user is looking at, in a focused window.
pub fn wants_toast(n: &Notification, viewing: Viewing<'_>) -> bool {
    !(viewing.focused && viewing.session.is_some() && session_of(n).as_deref() == viewing.session)
}

/// Whether the host's rules let a notification of `kind` about `project`
/// reach the desktop (for the GUI's own toasts that the hub doesn't post,
/// such as a background sub-agent finishing). Unknown rules allow.
pub fn allows_gui(s: Option<&NotifySettings>, project: Option<&str>, kind: NotifyKind) -> bool {
    let Some(s) = s else {
        return true;
    };
    s.enabled
        && project.is_none_or(|p| !s.muted_projects.iter().any(|m| m == p))
        && s.route(kind).gui
}

/// `project` is muted.
pub fn is_muted(s: Option<&NotifySettings>, project: &str) -> bool {
    s.is_some_and(|s| s.muted_projects.iter().any(|m| m == project))
}

/// Mute or unmute `project` in `s` (what `SetProjectMuted` does).
pub fn set_muted(s: &mut NotifySettings, project: &str, muted: bool) {
    s.muted_projects.retain(|p| p != project);
    if muted {
        s.muted_projects.push(project.to_string());
        s.muted_projects.sort();
    }
}

/// Turn `channel` on or off for `kind` (adding the kind's route if the
/// settings had none).
pub fn set_route(s: &mut NotifySettings, kind: NotifyKind, channel: NotifyChannel, on: bool) {
    let mut route = s.route(kind);
    match channel {
        NotifyChannel::Gui => route.gui = on,
        NotifyChannel::Phone => route.phone = on,
    }
    match s.routes.iter_mut().find(|r| r.kind == kind) {
        Some(r) => *r = route,
        None => s.routes.push(route),
    }
    s.routes
        .sort_by_key(|r| NotifyKind::ALL.iter().position(|k| *k == r.kind));
}

/// A kind's name in Settings.
pub fn kind_label(kind: NotifyKind) -> &'static str {
    match kind {
        NotifyKind::SessionDone => "An agent finishes its turn",
        NotifyKind::SessionInput => "An agent needs your input",
        NotifyKind::ActionsRunFinished => "A GitHub Actions run finishes",
        NotifyKind::ScheduleRun => "A schedule runs",
        NotifyKind::DevDrive => "A Dev Drive is missing or needs care",
    }
}

/// `HH:MM` as minutes past midnight.
fn parse_hm(s: &str) -> Option<u16> {
    let (h, m) = s.trim().split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// A quiet hours field as typed: `Ok(None)` when empty (no quiet hours),
/// `Ok(Some("22:00-07:00"))` when it is a valid `HH:MM-HH:MM` range, else
/// why not.
pub fn parse_quiet(text: &str) -> Result<Option<String>, &'static str> {
    let t: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if t.is_empty() {
        return Ok(None);
    }
    let (a, b) = t
        .split_once('-')
        .ok_or("Quiet hours: write them as HH:MM-HH:MM, e.g. 22:00-07:00.")?;
    match (parse_hm(a), parse_hm(b)) {
        (Some(x), Some(y)) if x != y => Ok(Some(format!("{a}-{b}"))),
        (Some(_), Some(_)) => Err("Quiet hours: the start and the end are the same."),
        _ => Err("Quiet hours: write them as HH:MM-HH:MM, e.g. 22:00-07:00."),
    }
}

/// The old GUI toggles (`sessions.notify_done` / `notify_input` in
/// gui.json) carried into a host's rules: a toggle that was off turns the
/// desktop off for its kind. `true` when that changed `s` (the GUI then
/// saves it with `SetNotifySettings`).
pub fn migrate_legacy(s: &mut NotifySettings, notify_done: bool, notify_input: bool) -> bool {
    let before = s.clone();
    for (kind, on) in [
        (NotifyKind::SessionDone, notify_done),
        (NotifyKind::SessionInput, notify_input),
    ] {
        if !on {
            set_route(s, kind, NotifyChannel::Gui, false);
        }
    }
    *s != before
}

/// What the one-time migration carries to host `host`: the old toggles
/// (`done`, `input`; a missing one was on), unless this host already got
/// them or the file never had them. `None`: nothing to do.
pub fn legacy_for_host(
    done: Option<bool>,
    input: Option<bool>,
    migrated: &[String],
    host: &str,
) -> Option<(bool, bool)> {
    if done.is_none() && input.is_none() {
        return None;
    }
    if migrated.iter().any(|h| h == host) {
        return None;
    }
    Some((done.unwrap_or(true), input.unwrap_or(true)))
}

/// Every kind's route, in settings order (the table's rows).
pub fn routes(s: &NotifySettings) -> Vec<NotifyRoute> {
    NotifyKind::ALL.into_iter().map(|k| s.route(k)).collect()
}

/// The phone's topic, when phone push is set up (on or off).
pub fn phone_topic(p: &PhoneSettings) -> Option<&str> {
    p.topic.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

/// The server without its scheme and trailing slash (`ntfy.sh`).
pub fn server_host(server: &str) -> &str {
    let s = server.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    s.trim_end_matches('/')
}

/// The topic's web page (`https://ntfy.sh/<topic>`).
pub fn topic_url(p: &PhoneSettings) -> Option<String> {
    let topic = phone_topic(p)?;
    Some(format!("{}/{topic}", p.server.trim().trim_end_matches('/')))
}

/// The ntfy app's subscribe link (`ntfy://ntfy.sh/<topic>`, with
/// `?secure=false` for an http server): what the QR code holds. Scanned
/// on the phone, it opens the app's "Subscribe to topic".
pub fn subscribe_link(p: &PhoneSettings) -> Option<String> {
    let topic = phone_topic(p)?;
    let insecure = p.server.trim().starts_with("http://");
    Some(format!(
        "ntfy://{}/{topic}{}",
        server_host(&p.server),
        if insecure { "?secure=false" } else { "" }
    ))
}

/// A QR code: `size` × `size` modules, row by row, `true` dark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qr {
    pub size: usize,
    pub dark: Vec<bool>,
}

impl Qr {
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        self.dark.get(y * self.size + x).copied().unwrap_or(false)
    }
}

/// `text` as a QR code (medium error correction); `None` if too long.
pub fn qr(text: &str) -> Option<Qr> {
    let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let size = code.size() as usize;
    let mut dark = Vec::with_capacity(size * size);
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            dark.push(code.get_module(x, y));
        }
    }
    Some(Qr { size, dark })
}

/// `target`'s phone channel set like `source`'s and on: Copy to other
/// hosts, so every host posts to the one topic. `false` if `source` has
/// no topic (nothing to copy) or `target` already matches.
pub fn copy_phone(target: &mut NotifySettings, source: &PhoneSettings) -> bool {
    if phone_topic(source).is_none() {
        return false;
    }
    let want = PhoneSettings {
        enabled: true,
        ..source.clone()
    };
    if target.phone == want {
        return false;
    }
    target.phone = want;
    true
}

/// Settings' "Away after" field (minutes, 1 to 120) as seconds.
pub fn parse_idle_minutes(text: &str) -> Result<u32, String> {
    let t = text.trim().trim_end_matches("min").trim();
    let m: f64 = t
        .parse()
        .map_err(|_| "Away after: a number of minutes, like 2".to_string())?;
    if !(0.5..=120.0).contains(&m) {
        return Err("Away after: between 0.5 and 120 minutes".into());
    }
    Ok((m * 60.0).round() as u32)
}

/// Seconds as the "Away after" field shows them.
pub fn idle_minutes_text(secs: u32) -> String {
    if secs.is_multiple_of(60) {
        (secs / 60).to_string()
    } else {
        format!("{:.1}", f64::from(secs) / 60.0)
    }
}

/// Settings' "Unseen prompt to the phone after" field (seconds, 10 to
/// 3600).
pub fn parse_unanswered_secs(text: &str) -> Result<u32, String> {
    let t = text.trim().trim_end_matches('s').trim();
    let s: u32 = t
        .parse()
        .map_err(|_| "A number of seconds, like 60".to_string())?;
    if !(10..=3600).contains(&s) {
        return Err("Between 10 and 3600 seconds".into());
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use vibe_proto::NotifyPriority;

    use super::*;

    fn note(id: &str, kind: NotifyKind, link: Option<&str>) -> Notification {
        Notification {
            id: id.into(),
            at: 100,
            host: "box".into(),
            project_id: Some("p1".into()),
            kind,
            title: "Fix parser".into(),
            body: "Finished its turn".into(),
            link: link.map(Into::into),
            priority: NotifyPriority::Normal,
            read: false,
        }
    }

    #[test]
    fn links_lead_to_sessions_and_pages() {
        let n = |l| note("a", NotifyKind::SessionDone, l);
        assert_eq!(
            target(&n(Some("vibe://session/s1"))),
            Target::Session("s1".into())
        );
        assert_eq!(
            target(&n(Some("https://github.com/o/r/actions/runs/7"))),
            Target::Url("https://github.com/o/r/actions/runs/7".into())
        );
        assert_eq!(target(&n(Some("vibe://session/"))), Target::None);
        assert_eq!(target(&n(Some("vibe://schedule/x"))), Target::None);
        assert_eq!(target(&n(Some("file:///etc/passwd"))), Target::None);
        assert_eq!(target(&n(None)), Target::None);
        assert_eq!(session_of(&n(Some("vibe://session/s2"))), Some("s2".into()));
        // A Dev Drive notice opens that drive's status.
        assert_eq!(target(&n(Some("vibe://devdrive/F"))), Target::DevDrive('F'));
        assert_eq!(target(&n(Some("vibe://devdrive/"))), Target::None);
        assert_eq!(session_of(&n(Some("vibe://devdrive/F"))), None);
    }

    #[test]
    fn posted_ones_join_the_feed_once() {
        let mut feed = NotificationFeed::default();
        assert!(apply_posted(
            &mut feed,
            note("a", NotifyKind::SessionDone, None)
        ));
        assert!(apply_posted(
            &mut feed,
            note("b", NotifyKind::SessionInput, None)
        ));
        assert!(!apply_posted(
            &mut feed,
            note("a", NotifyKind::SessionDone, None)
        ));
        assert_eq!(feed.items[0].id, "b", "newest first");
        assert_eq!(feed.unread, 2);
        mark_read(&mut feed, &["a".into()]);
        assert_eq!(feed.unread, 1);
        mark_read(&mut feed, &[]);
        assert_eq!(feed.unread, 0);
        assert!(feed.items.iter().all(|n| n.read));
        for i in 0..NOTIFICATION_FEED_CAP + 5 {
            apply_posted(
                &mut feed,
                note(&format!("n{i}"), NotifyKind::SessionDone, None),
            );
        }
        assert_eq!(feed.items.len(), NOTIFICATION_FEED_CAP);
        assert_eq!(feed.unread as usize, NOTIFICATION_FEED_CAP);
    }

    #[test]
    fn badge() {
        assert_eq!(unread_badge(0), None);
        assert_eq!(unread_badge(7).as_deref(), Some("7"));
        assert_eq!(unread_badge(100).as_deref(), Some("99+"));
    }

    #[test]
    fn tones_and_text() {
        assert_eq!(
            tone(&note("a", NotifyKind::SessionDone, None)),
            Tone::Success
        );
        assert_eq!(
            tone(&note("a", NotifyKind::SessionInput, None)),
            Tone::Warning
        );
        let mut run = note("a", NotifyKind::ActionsRunFinished, None);
        run.body = "failure: Fix the parser".into();
        assert_eq!(tone(&run), Tone::Error);
        run.body = "success".into();
        assert_eq!(tone(&run), Tone::Success);
        run.body = "cancelled: x".into();
        assert_eq!(tone(&run), Tone::Info);
        let n = note("a", NotifyKind::SessionDone, None);
        assert_eq!(
            toast_text(&n, Some("demo")),
            ("demo · Fix parser".into(), "Finished its turn".into())
        );
        assert_eq!(toast_text(&n, None).0, "Fix parser");
    }

    #[test]
    fn no_toast_for_the_session_in_front_of_you() {
        let n = note("a", NotifyKind::SessionDone, Some("vibe://session/s1"));
        let looking = Viewing {
            focused: true,
            session: Some("s1"),
        };
        assert!(!wants_toast(&n, looking));
        assert!(wants_toast(
            &n,
            Viewing {
                focused: false,
                ..looking
            }
        ));
        assert!(wants_toast(
            &n,
            Viewing {
                session: Some("s2"),
                ..looking
            }
        ));
        let run = note("b", NotifyKind::ActionsRunFinished, Some("https://x"));
        assert!(wants_toast(&run, looking));
    }

    #[test]
    fn gui_rules_for_local_toasts() {
        let mut s = NotifySettings::default();
        assert!(allows_gui(None, Some("p1"), NotifyKind::SessionDone));
        assert!(allows_gui(Some(&s), Some("p1"), NotifyKind::SessionDone));
        set_muted(&mut s, "p1", true);
        assert!(is_muted(Some(&s), "p1"));
        assert!(!allows_gui(Some(&s), Some("p1"), NotifyKind::SessionDone));
        assert!(allows_gui(Some(&s), Some("p2"), NotifyKind::SessionDone));
        set_muted(&mut s, "p1", false);
        assert!(!is_muted(Some(&s), "p1"));
        set_route(&mut s, NotifyKind::SessionDone, NotifyChannel::Gui, false);
        assert!(!allows_gui(Some(&s), Some("p1"), NotifyKind::SessionDone));
        assert!(allows_gui(Some(&s), Some("p1"), NotifyKind::SessionInput));
        s.enabled = false;
        assert!(!allows_gui(Some(&s), None, NotifyKind::SessionInput));
    }

    #[test]
    fn routes_edit_in_place_and_fill_in() {
        let mut s = NotifySettings {
            routes: Vec::new(),
            ..Default::default()
        };
        set_route(&mut s, NotifyKind::ScheduleRun, NotifyChannel::Phone, false);
        set_route(&mut s, NotifyKind::SessionDone, NotifyChannel::Gui, false);
        assert_eq!(s.routes.len(), 2);
        assert_eq!(s.routes[0].kind, NotifyKind::SessionDone, "settings order");
        assert!(!s.route(NotifyKind::ScheduleRun).phone);
        assert!(s.route(NotifyKind::ScheduleRun).gui);
        assert_eq!(routes(&s).len(), NotifyKind::ALL.len());
    }

    #[test]
    fn phone_links_and_copy() {
        let mut p = PhoneSettings::default();
        assert_eq!(subscribe_link(&p), None);
        p.topic = Some(" vibe-abc ".into());
        assert_eq!(
            subscribe_link(&p).as_deref(),
            Some("ntfy://ntfy.sh/vibe-abc")
        );
        assert_eq!(topic_url(&p).as_deref(), Some("https://ntfy.sh/vibe-abc"));
        p.server = "http://box.lan:8080/".into();
        assert_eq!(
            subscribe_link(&p).as_deref(),
            Some("ntfy://box.lan:8080/vibe-abc?secure=false")
        );
        let mut there = NotifySettings::default();
        assert!(
            !copy_phone(&mut there, &PhoneSettings::default()),
            "no topic"
        );
        p.enabled = false;
        assert!(copy_phone(&mut there, &p));
        assert!(there.phone.enabled, "copied on");
        assert_eq!(there.phone.topic, p.topic);
        assert_eq!(there.phone.server, p.server);
        assert!(!copy_phone(&mut there, &p), "already the same");
    }

    #[test]
    fn away_fields() {
        assert_eq!(parse_idle_minutes("2"), Ok(120));
        assert_eq!(parse_idle_minutes(" 1.5 min"), Ok(90));
        assert!(parse_idle_minutes("0").is_err());
        assert!(parse_idle_minutes("soon").is_err());
        assert!(parse_idle_minutes("500").is_err());
        assert_eq!(idle_minutes_text(120), "2");
        assert_eq!(idle_minutes_text(90), "1.5");
        assert_eq!(parse_unanswered_secs("60"), Ok(60));
        assert_eq!(parse_unanswered_secs("90s"), Ok(90));
        assert!(parse_unanswered_secs("5").is_err());
        assert!(parse_unanswered_secs("x").is_err());
    }

    #[test]
    fn qr_codes() {
        let q = qr("ntfy://ntfy.sh/vibe-abcdefghijklmnopqrstuvwx").unwrap();
        assert!(q.size >= 21 && q.size % 4 == 1, "{}", q.size);
        assert_eq!(q.dark.len(), q.size * q.size);
        // The finder patterns' corners are dark, the timing gap light.
        assert!(q.is_dark(0, 0) && q.is_dark(q.size - 1, 0) && q.is_dark(0, q.size - 1));
        assert!(!q.is_dark(7, 0));
        assert!(qr(&"x".repeat(5000)).is_none());
    }

    #[test]
    fn quiet_hours_field() {
        assert_eq!(parse_quiet("  "), Ok(None));
        assert_eq!(parse_quiet("22:00-07:00"), Ok(Some("22:00-07:00".into())));
        assert_eq!(parse_quiet("22:00 - 07:30"), Ok(Some("22:00-07:30".into())));
        assert!(parse_quiet("22-7").is_err());
        assert!(parse_quiet("25:00-07:00").is_err());
        assert!(parse_quiet("07:00-07:00").is_err());
        assert!(parse_quiet("7:00-08:00").is_err());
    }

    #[test]
    fn legacy_toggles_migrate_once_as_desktop_routes() {
        let mut s = NotifySettings::default();
        assert!(
            !migrate_legacy(&mut s, true, true),
            "defaults: nothing to carry"
        );
        assert!(migrate_legacy(&mut s, false, true));
        assert!(!s.route(NotifyKind::SessionDone).gui);
        assert!(
            s.route(NotifyKind::SessionDone).phone,
            "the phone is left alone"
        );
        assert!(s.route(NotifyKind::SessionInput).gui);
        assert!(!migrate_legacy(&mut s, false, true), "already carried");
    }

    #[test]
    fn legacy_toggles_go_to_each_host_once() {
        let done = vec!["devbox".to_string()];
        assert_eq!(legacy_for_host(None, None, &[], "devbox"), None);
        assert_eq!(
            legacy_for_host(Some(false), None, &[], "devbox"),
            Some((false, true))
        );
        assert_eq!(legacy_for_host(Some(false), None, &done, "devbox"), None);
        assert_eq!(
            legacy_for_host(Some(true), Some(false), &done, "local"),
            Some((true, false))
        );
    }
}
