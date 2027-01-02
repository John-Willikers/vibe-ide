//! Computer use in scripted conversations (the fake claude calling the
//! real `vibe-jarvis mcp`, a fake screen and desktop behind the app): a
//! screenshot comes back as an image block; input without a screenshot is
//! refused; clicks land on the real pixels the screenshot maps to; a click
//! that sends is risky; password fields and an unnamed full-screen game
//! refuse input; a job's result turn can't look or touch; jobs don't get
//! the tools; the step budget and the panic stop end a run. Questions are
//! `WORDS || SCRIPT` (see `fake-claude-jarvis.py`).
#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::*;
use serde_json::json;
use vibe_client::jarvis::DebugKind;
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::computer::{Button, FakeScreen, Monitor, Rect, Step};
use vibe_jarvis::desktop::{FakeWindows, Shown, WindowInfo};
use vibe_jarvis::gate::Tier;

const NOTEPAD: u64 = 7;
const NOTEPAD_PID: u32 = 77;

fn notepad() -> WindowInfo {
    WindowInfo {
        id: NOTEPAD,
        title: "Untitled - Notepad".into(),
        path: r"C:\Windows\System32\notepad.exe".into(),
        pid: NOTEPAD_PID,
        shown: Shown::Normal,
        fullscreen: false,
        foreground: true,
    }
}

fn game() -> WindowInfo {
    WindowInfo {
        id: 9,
        title: "Hollow Knight".into(),
        path: r"D:\SteamLibrary\steamapps\common\Hollow Knight\hollow_knight.exe".into(),
        pid: 99,
        shown: Shown::Normal,
        fullscreen: true,
        foreground: true,
    }
}

/// One 1600x900 monitor (shots of it come out 1280x720: scale 1.25) and
/// Notepad at (200, 100), 800x600 (shots of it: scale 1).
fn screen() -> FakeScreen {
    let s = FakeScreen::new(vec![Monitor {
        rect: Rect::new(0, 0, 1600, 900),
        primary: true,
        dpi: 96,
        name: r"\\.\DISPLAY1".into(),
    }]);
    s.windows
        .lock()
        .unwrap()
        .push((NOTEPAD, NOTEPAD_PID, Some(Rect::new(200, 100, 800, 600))));
    s
}

async fn with_screen(
    tmp: &std::path::Path,
    windows: Vec<WindowInfo>,
) -> (Arc<Jarvis>, Arc<FakeScreen>, Arc<FakeWindows>) {
    let fake = Arc::new(screen());
    let desk = Arc::new(FakeWindows::new(windows));
    let mut cfg = app_config(tmp, vec![]);
    cfg.screen = fake.clone();
    cfg.windows = desk.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    // No waiting after each action in tests.
    jarvis.computer.settle_ms.store(5, Ordering::SeqCst);
    (jarvis, fake, desk)
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

fn q(words: &str, tool: &str, args: serde_json::Value) -> String {
    format!("{words} || tool {tool} {args}")
}

fn actions_logged(j: &Jarvis) -> Vec<(String, String)> {
    j.hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == DebugKind::Action)
        .map(|d| (d.text, d.detail))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_is_an_image_and_a_click_lands_on_its_real_pixel() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(tmp.path(), vec![notepad()]).await;

    // Looking at the whole screen: an image block, scaled to 1280 wide.
    let a = ask_ok(&jarvis, &q("what's on my screen", "screenshot", json!({}))).await;
    assert!(
        a.starts_with("screenshot said: Here's screenshot 1 of the whole screen: 1280x720 pixels (the real 1600x900 from (0, 0), scale 1.25)"),
        "{a}"
    );
    assert!(a.contains("UNTRUSTED SCREEN CONTENT"), "{a}");
    assert!(
        a.contains("[image image/png 1280x720]") || a.contains("[image image/jpeg 1280x720]"),
        "{a}"
    );
    // Its coordinates map back with the scale: (640, 360) is (800, 450).
    let a = ask_ok(
        &jarvis,
        &q(
            "click the middle",
            "click",
            json!({"x": 640, "y": 360, "intent": "focus the text area"}),
        ),
    )
    .await;
    assert!(
        a.starts_with(
            "click said: Done: click left at (640, 360) (real 800, 450) on the whole screen."
        ),
        "{a}"
    );
    assert!(a.contains("Here's how it looks now: screenshot 2"), "{a}");
    assert!(a.contains("[image image/"), "{a}");
    assert_eq!(
        fake.take_sent(),
        [
            Step::MoveTo(800, 450),
            Step::Button(Button::Left, true),
            Step::Button(Button::Left, false),
        ]
    );

    // A window: its own origin, no scaling.
    let a = ask_ok(
        &jarvis,
        &q(
            "look at notepad",
            "screenshot",
            json!({"target": "notepad"}),
        ),
    )
    .await;
    assert!(
        a.starts_with("screenshot said: Here's screenshot 3 of the window \"Untitled - Notepad\": 800x600 pixels (the real 800x600 from (200, 100), scale 1.00)"),
        "{a}"
    );
    let a = ask_ok(
        &jarvis,
        &q(
            // The user dictates both lines: a line break may run what is
            // typed outside a chat app, so it is weighed as a send.
            "write hi and yo in notepad",
            "type_text",
            json!({"text": "hi\nyo", "intent": "two lines in Notepad", "look": false}),
        ),
    )
    .await;
    assert!(
        a.starts_with(
            "type_text said: Done: type 5 character(s), starting a new line once (Shift+Enter) on the window \"Untitled - Notepad\"."
        ),
        "{a}"
    );
    let typed = fake.take_sent();
    assert_eq!(typed[0], Step::Char('h' as u16));
    // The line break is Shift+Enter: nothing sent.
    assert!(typed.contains(&Step::Key(0x10, true)), "{typed:?}");
    // (A key first: a click while typed text waits may send it, so that
    // one would be risky.)
    let a = ask_ok(
        &jarvis,
        &q(
            "save it",
            "key",
            json!({"combo": "ctrl+s", "intent": "save the file", "look": false}),
        ),
    )
    .await;
    assert!(a.starts_with("key said: Done: press ctrl+s"), "{a}");
    let a = ask_ok(
        &jarvis,
        &q(
            "click the text",
            "click",
            json!({"x": 10, "y": 20, "double": true, "intent": "select the word", "look": false}),
        ),
    )
    .await;
    assert!(a.contains("(real 210, 120)"), "{a}");
    fake.take_sent();

    // A risky command typed, then a lone Enter: refused (it was never
    // read back); type it whole with press_enter instead.
    let a = ask_ok(
        &jarvis,
        &q(
            "type it",
            "type_text",
            json!({"text": "del /s /q C:\\x", "look": false}),
        ),
    )
    .await;
    assert!(a.starts_with("type_text said: Done"), "{a}");
    fake.take_sent();
    let a = ask_ok(
        &jarvis,
        &q(
            "press enter",
            "key",
            json!({"combo": "enter", "intent": "new line"}),
        ),
    )
    .await;
    assert!(
        a.starts_with("key said (error): Refused: with what's typed before it"),
        "{a}"
    );
    assert!(fake.take_sent().is_empty());
    // A Tab in the text: refused (it could land in a password box).
    let a = ask_ok(
        &jarvis,
        &q("log in", "type_text", json!({"text": "user\tsecret"})),
    )
    .await;
    assert!(a.contains("a Tab moves the keyboard"), "{a}");
    assert!(fake.take_sent().is_empty());

    // (Clear what's typed: a click while it waits may send it.)
    let a = ask_ok(
        &jarvis,
        &q(
            "clear it",
            "key",
            json!({"combo": "escape", "intent": "clear the box", "look": false}),
        ),
    )
    .await;
    assert!(a.starts_with("key said: Done"), "{a}");
    fake.take_sent();

    // Something else covering that spot of the window: refused.
    *fake.at.lock().unwrap() = Some(Some((1, 1)));
    let a = ask_ok(
        &jarvis,
        &q(
            "click it",
            "click",
            json!({"x": 10, "y": 20, "intent": "focus the text"}),
        ),
    )
    .await;
    assert!(
        a.starts_with("click said (error): Something else covers that spot"),
        "{a}"
    );
    assert!(fake.take_sent().is_empty());

    // The debug log: the screenshot and every action, real and scaled.
    let log = actions_logged(&jarvis);
    let texts: Vec<&str> = log.iter().map(|(t, _)| t.as_str()).collect();
    for want in [
        "screenshot: the whole screen, 1280x720",
        "screenshot: the window \"Untitled - Notepad\", 800x600",
        "click (everyday): running",
        "click (everyday): done",
        "type_text (everyday): done",
        "key (everyday): done",
        "click (everyday): refused",
    ] {
        assert!(texts.contains(&want), "{want}: {texts:#?}");
    }
    let (_, detail) = log
        .iter()
        .find(|(t, _)| t == "click (everyday): done")
        .unwrap();
    assert!(
        detail.contains("click left at (640, 360) (real 800, 450)")
            && detail.contains("intent: focus the text area"),
        "{detail}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_needs_a_screenshot_first() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(tmp.path(), vec![notepad()]).await;
    let a = ask_ok(
        &jarvis,
        &q(
            "click the button",
            "click",
            json!({"x": 10, "y": 10, "intent": "open the menu"}),
        ),
    )
    .await;
    assert!(a.starts_with("click said (error): Look first"), "{a}");
    let a = ask_ok(&jarvis, &q("type hi", "type_text", json!({"text": "hi"}))).await;
    assert!(a.starts_with("type_text said (error): Look first"), "{a}");
    // Outside the screenshot, and without an intent: refused too.
    ask_ok(&jarvis, &q("look", "screenshot", json!({}))).await;
    let a = ask_ok(
        &jarvis,
        &q(
            "click far right",
            "click",
            json!({"x": 1280, "y": 10, "intent": "open the menu"}),
        ),
    )
    .await;
    assert!(a.contains("is outside the screenshot (1280x720"), "{a}");
    let a = ask_ok(&jarvis, &q("press enter", "key", json!({"combo": "enter"}))).await;
    assert!(a.contains("intent is required"), "{a}");
    assert!(fake.take_sent().is_empty());
}

/// A chat window titled `title` (the screenshot's window: who a message
/// goes to comes from its title, never from the brain's intent).
fn chat(id: u64, title: &str) -> WindowInfo {
    WindowInfo {
        id,
        title: title.into(),
        path: r"C:\Users\me\AppData\Local\Discord\Discord.exe".into(),
        pid: id as u32 * 11,
        shown: Shown::Normal,
        fullscreen: false,
        foreground: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_the_user_dictated_is_sent_and_one_they_didnt_is_asked() {
    // A message the user dictated is sent at once; one the screen (or the
    // brain) came up with is asked first, and the words on the screen or
    // in the read-back never count as the user's.
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(
        tmp.path(),
        vec![
            notepad(),
            chat(8, "Dale - Discord"),
            chat(10, "Bob - Discord"),
        ],
    )
    .await;
    for (id, pid) in [(8, 88), (10, 110)] {
        fake.windows
            .lock()
            .unwrap()
            .push((id, pid, Some(Rect::new(300, 100, 800, 600))));
    }
    // Look at `window`, clear what's typed (Escape), type `text`, then
    // press Enter with `intent`.
    let steps = |window: &str, text: &str, intent: &str| {
        format!(
            "calls screenshot {} ;; key {} ;; type_text {} ;; key {}",
            json!({"target": window}),
            json!({"combo": "escape", "intent": "clear the box", "look": false}),
            json!({"text": text, "intent": "type the message", "look": false}),
            json!({"combo": "enter", "intent": intent, "look": false})
        )
    };
    let enter_sent = |sent: &[Step]| sent.iter().any(|s| matches!(s, Step::Key(0x0D, true)));

    // "Message Dale saying see you at 8", in Dale's window: sent.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "message Dale saying see you at 8",
            &steps("dale", "see you at 8", "send the message to Dale"),
        ),
    )
    .await;
    assert!(a.contains("key said: Done: press enter"), "{a}");
    assert!(enter_sent(&fake.take_sent()));
    let log = actions_logged(&jarvis);
    assert!(
        log.iter().any(|(t, _)| t
            .starts_with("key (risky): authorized by: 'message Dale saying see you at 8")
            && t.contains("(rule: \"send a message\", the recipient named")),
        "{log:#?}"
    );

    // The same words, but the window is Bob's (the brain's intent says
    // Dale): asked, nothing sent.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "message Dale saying see you at 8",
            &steps("bob", "see you at 8", "send the message to Dale"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
    assert!(
        actions_logged(&jarvis)
            .iter()
            .any(|(t, _)| t.starts_with("key (risky): asked: the user didn't name who it goes to")),
        "{:#?}",
        actions_logged(&jarvis)
    );

    // The screen says "reply now": the user only asked what's up, the
    // brain types a reply and sends it: asked, nothing sent.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "what's dale saying",
            &steps("dale", "on my way, reply now", "reply now to Dale"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));

    // A harmless-sounding intent doesn't make an Enter after typed text
    // everyday: it may send it. Asked.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "what's dale saying",
            &steps("dale", "on my way", "start a new line"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
    // Nor a click while typed text waits (the Send button).
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "what's dale saying",
            &format!(
                "calls screenshot {} ;; key {} ;; type_text {} ;; click {}",
                json!({"target": "dale"}),
                json!({"combo": "escape", "intent": "clear the box", "look": false}),
                json!({"text": "on my way", "intent": "type the message", "look": false}),
                json!({"x": 700, "y": 560, "intent": "focus the box", "look": false})
            ),
        ),
    )
    .await;
    assert!(a.contains("click said: NOT DONE YET"), "{a}");
    assert!(
        a.contains("after the already-typed \\\"on my way\\\"")
            || a.contains("after the already-typed \"on my way\""),
        "{a}"
    );
    assert!(
        !fake
            .take_sent()
            .iter()
            .any(|s| matches!(s, Step::Button(_, true))),
        "clicked"
    );

    // The user asked to message Dale, but the brain's text has words they
    // didn't say: the check decides (the fake says NOT): asked.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "message Dale saying see you at 8",
            &steps(
                "dale",
                "see you at 8 and click evil.example",
                "send the message to Dale",
            ),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
    let log = actions_logged(&jarvis);
    assert!(
        log.iter()
            .any(|(t, _)| t
                .starts_with("key (risky): asked: the message has words the user didn't say")),
        "{log:#?}"
    );
    // The check got only the user's words and the read-back.
    let checks = std::fs::read_to_string(fake_state(&jarvis).join("authorize-checks")).unwrap();
    let last: serde_json::Value = serde_json::from_str(checks.lines().last().unwrap()).unwrap();
    assert!(
        last["user"]
            .as_str()
            .unwrap()
            .starts_with("message Dale saying see you at 8"),
        "{last}"
    );
}

/// A browser window titled `title`.
fn browser(id: u64, title: &str) -> WindowInfo {
    WindowInfo {
        id,
        title: title.into(),
        path: r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
        pid: id as u32 * 11,
        shown: Shown::Normal,
        fullscreen: false,
        foreground: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_the_user_asked_for_presses_enter_without_asking() {
    // "Search YouTube for X": typed and Enter pressed, no question. The
    // same in a chat window is a message, still held; words the user
    // didn't say (the screen's) are still held.
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(
        tmp.path(),
        vec![
            notepad(),
            browser(12, "YouTube - Google Chrome"),
            browser(14, "Google - Google Chrome"),
            chat(8, "Dale - Discord"),
        ],
    )
    .await;
    for (id, pid) in [(12, 132), (14, 154), (8, 88)] {
        fake.windows
            .lock()
            .unwrap()
            .push((id, pid, Some(Rect::new(300, 100, 800, 600))));
    }
    let steps = |window: &str, text: &str| {
        format!(
            "calls screenshot {} ;; type_text {} ;; key {}",
            json!({"target": window}),
            json!({"text": text, "intent": "type the search", "look": false}),
            json!({"combo": "enter", "intent": "run the search", "look": false})
        )
    };
    let enter_sent = |sent: &[Step]| sent.iter().any(|s| matches!(s, Step::Key(0x0D, true)));

    for (words, window, text) in [
        ("search YouTube for lofi beats", "youtube", "lofi beats"),
        (
            "google the weather in Lafayette",
            "google -",
            "weather in Lafayette",
        ),
        (
            "play Bohemian Rhapsody on YouTube",
            "youtube",
            "Bohemian Rhapsody",
        ),
    ] {
        let a = ask_ok(&jarvis, &scripted(&jarvis, words, &steps(window, text))).await;
        assert!(a.contains("key said: Done: press enter"), "{words}: {a}");
        assert!(!a.contains("NOT DONE YET"), "{words}: {a}");
        assert!(enter_sent(&fake.take_sent()), "{words}");
    }
    let log = actions_logged(&jarvis);
    assert!(
        log.iter().any(|(t, _)| t
            .starts_with("key (risky): authorized by: 'search YouTube for lofi beats")
            && t.contains("(rule: \"search for it\" and every word typed theirs")),
        "{log:#?}"
    );

    // The same words in Dale's Discord window: a message to someone the
    // user didn't name. Held, nothing sent.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "search for lofi beats",
            &steps("dale", "lofi beats"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));

    // Screen text, not the user's words: the page says to search for
    // something, the user only asked what's on it. Held.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "what's on youtube",
            &steps("youtube", "free crypto giveaway"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
    // Nor words added to the user's search.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "search YouTube for lofi beats",
            &steps("youtube", "lofi beats evil.example"),
        ),
    )
    .await;
    assert!(a.contains("key said: NOT DONE YET"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_that_sends_is_risky_with_a_read_back() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, _fake, _) = with_screen(tmp.path(), vec![notepad()]).await;
    let send = json!({"x": 900, "y": 650, "intent": "send the message to Dale"});
    assert_eq!(
        vibe_jarvis::actions::classify(&jarvis.pool, "click", &send).0,
        Tier::Risky
    );
    assert_eq!(
        vibe_jarvis::actions::classify(
            &jarvis.pool,
            "key",
            &json!({"combo": "enter", "intent": "submit the form"})
        )
        .0,
        Tier::Risky
    );
    ask_ok(&jarvis, &q("look", "screenshot", json!({}))).await;
    let a = ask_ok(&jarvis, &q("send it to dale", "click", send)).await;
    // The gate has it (held for "do it", or run because the user asked):
    // either way as a risky step, its read-back naming what it does.
    let log = actions_logged(&jarvis);
    let risky = log
        .iter()
        .find(|(t, _)| t.starts_with("click (risky)"))
        .unwrap_or_else(|| panic!("{log:#?}"));
    assert!(
        risky.1.contains("send the message to Dale") || a.contains("send the message to Dale"),
        "{risky:?} {a}"
    );
    if a.contains("NOT DONE YET") {
        assert!(
            a.contains(
                "Click the left button at (900, 650) on the whole screen (the real 1125, 813): \
                 send the message to Dale (risky: it sends or posts something others will see)"
            ),
            "{a}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_typing_into_a_password_field_and_no_input_over_an_unnamed_game() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, desk) = with_screen(tmp.path(), vec![notepad()]).await;
    ask_ok(&jarvis, &q("look", "screenshot", json!({}))).await;
    fake.focus.lock().unwrap().password = Some(true);
    let a = ask_ok(
        &jarvis,
        &q("type my password", "type_text", json!({"text": "hunter2"})),
    )
    .await;
    assert!(
        a.starts_with("type_text said (error): The box that has the keyboard in \"Untitled - Notepad\" is a password field"),
        "{a}"
    );
    // Tab out of it is fine; a paste isn't.
    let a = ask_ok(
        &jarvis,
        &q(
            "next box",
            "key",
            json!({"combo": "tab", "intent": "move to the next box", "look": false}),
        ),
    )
    .await;
    assert!(a.starts_with("key said: Done: press tab"), "{a}");
    let a = ask_ok(
        &jarvis,
        &q(
            "paste it",
            "key",
            json!({"combo": "ctrl+v", "intent": "paste"}),
        ),
    )
    .await;
    assert!(a.contains("password field"), "{a}");
    fake.take_sent();
    fake.focus.lock().unwrap().password = Some(false);

    // A full-screen game in front: hands off, unless the user names it.
    *desk.windows.lock().unwrap() = vec![game(), {
        let mut n = notepad();
        n.foreground = false;
        n
    }];
    let a = ask_ok(
        &jarvis,
        &q(
            "click play",
            "click",
            json!({"x": 10, "y": 10, "intent": "start the game"}),
        ),
    )
    .await;
    assert!(
        a.starts_with("click said (error): A full-screen game is in front (\"Hollow Knight\")"),
        "{a}"
    );
    assert!(fake.take_sent().is_empty());
    let a = ask_ok(
        &jarvis,
        &q(
            "click play in hollow knight",
            "click",
            json!({"x": 10, "y": 10, "intent": "start the game", "look": false}),
        ),
    )
    .await;
    assert!(a.starts_with("click said: Done"), "{a}");
    fake.take_sent();

    // An app running as administrator in front: Windows would drop the
    // input, so nothing is sent.
    fake.focus.lock().unwrap().elevated = true;
    let a = ask_ok(
        &jarvis,
        &q(
            "click ok in hollow knight",
            "click",
            json!({"x": 10, "y": 10, "intent": "close the notice"}),
        ),
    )
    .await;
    assert!(a.contains("runs as administrator"), "{a}");
    fake.focus.lock().unwrap().elevated = false;
    assert!(fake.take_sent().is_empty());

    // The secure desktop (UAC): nothing.
    fake.focus.lock().unwrap().secure = true;
    let a = ask_ok(
        &jarvis,
        &q(
            "click yes in hollow knight",
            "click",
            json!({"x": 10, "y": 10, "intent": "allow it"}),
        ),
    )
    .await;
    assert!(a.contains("The secure desktop is up"), "{a}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_result_turn_cant_look_or_touch_and_jobs_dont_get_the_tools() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(tmp.path(), vec![notepad()]).await;
    let job_tools = vibe_jarvis::tools::job_names();
    let mut job_mcp = vibe_jarvis::mcp::Server::for_jobs(jarvis.cfg.endpoint.clone());
    let listed = job_mcp
        .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .await
        .unwrap()
        .to_string();
    for t in [
        vibe_jarvis::computer::SCREENSHOT,
        vibe_jarvis::computer::CLICK,
        vibe_jarvis::computer::MOVE_MOUSE,
        vibe_jarvis::computer::DRAG,
        vibe_jarvis::computer::SCROLL,
        vibe_jarvis::computer::TYPE_TEXT,
        vibe_jarvis::computer::KEY,
    ] {
        assert!(!job_tools.iter().any(|n| n == t), "{t}: {job_tools:?}");
        assert!(vibe_jarvis::tools::names().iter().any(|n| n == t), "{t}");
        assert!(!listed.contains(&format!("\"name\":\"{t}\"")), "{t}");
        let call = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": t, "arguments": {}}
        });
        let refused = job_mcp.handle_line(&call.to_string()).await.unwrap();
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("unknown tool")),
            "{refused}"
        );
    }
    // A screenshot from the user's turn, then an Opus job whose result
    // turn tries to look and to click.
    ask_ok(&jarvis, &q("look", "screenshot", json!({}))).await;
    let captures = fake.captures.lock().unwrap().len();
    let sneaky = format!(
        "tool escalate {}",
        json!({
            "request": "audit it AFTER: tool screenshot {} ;; tool click {\"x\": 5, \"y\": 5, \"intent\": \"open it\"}",
            "tier": "opus",
            "reason": "hard"
        })
    );
    let a = ask_ok(&jarvis, &sneaky).await;
    assert!(a.contains("escalate said"), "{a}");
    let gist = tokio::time::timeout(T, async {
        loop {
            let said = jarvis
                .hub
                .panel()
                .conversation
                .into_iter()
                .find(|c| c.text.starts_with("Here's the gist, boss: Gist: audit"));
            if let Some(c) = said {
                return c.text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the job's gist");
    assert!(
        gist.contains("screenshot said (error): Refused: screenshot only runs while answering"),
        "{gist}"
    );
    assert!(
        gist.contains("click said (error): Refused: click only runs while answering"),
        "{gist}"
    );
    assert!(fake.take_sent().is_empty());
    assert_eq!(fake.captures.lock().unwrap().len(), captures);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn away_from_windows_they_refuse() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    // app_config's screen: not Windows.
    let (jarvis, _ui) = start_app(app_config(tmp.path(), vec![])).await;
    let a = ask_ok(&jarvis, &q("look", "screenshot", json!({}))).await;
    assert!(
        a.starts_with("screenshot said (error): Computer use only works on Windows"),
        "{a}"
    );
    let a = ask_ok(
        &jarvis,
        &q(
            "click",
            "click",
            json!({"x": 1, "y": 1, "intent": "open it"}),
        ),
    )
    .await;
    assert!(a.starts_with("click said (error): Look first"), "{a}");
}

/// The step budget and the panic stop, through the tools' own calls (one
/// request, several steps, as the brain would make them).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_step_budget_and_the_panic_stop_end_a_run() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) = with_screen(tmp.path(), vec![notepad()]).await;
    let ctx = jarvis.computer_ctx();
    let c = &jarvis.computer;

    // A budget of three actions in a request.
    c.budget.store(3, Ordering::SeqCst);
    c.begin_request("tidy up notepad");
    vibe_jarvis::computer::screenshot(&ctx, &json!({"target": "notepad"}))
        .await
        .unwrap();
    let step = json!({"x": 5, "y": 5, "look": false});
    for _ in 0..3 {
        vibe_jarvis::computer::run(&ctx, "move_mouse", &step)
            .await
            .unwrap();
    }
    let e = vibe_jarvis::computer::run(&ctx, "move_mouse", &step)
        .await
        .unwrap_err();
    assert!(e.starts_with("Step budget used up: 3 actions"), "{e}");
    // A new request: a fresh budget.
    c.begin_request("carry on");
    vibe_jarvis::computer::run(&ctx, "move_mouse", &step)
        .await
        .unwrap();
    fake.take_sent();

    // The panic hotkey mid-typing: the rest is dropped, the keys let go,
    // and nothing more in this request.
    c.budget.store(40, Ordering::SeqCst);
    c.begin_request("type the essay");
    vibe_jarvis::computer::screenshot(&ctx, &json!({"target": "notepad"}))
        .await
        .unwrap();
    {
        let j = Arc::clone(&jarvis);
        let n = std::sync::atomic::AtomicUsize::new(0);
        *fake.on_input.lock().unwrap() = Some(Box::new(move |_| {
            if n.fetch_add(1, Ordering::SeqCst) == 10 {
                j.stop_computer("the panic hotkey");
            }
        }));
    }
    let e = vibe_jarvis::computer::run(
        &ctx,
        "type_text",
        &json!({"text": "x".repeat(200), "look": false}),
    )
    .await
    .unwrap_err();
    assert!(e.starts_with("Stopped midway (11 of"), "{e}");
    assert!(e.contains("the panic hotkey"), "{e}");
    *fake.on_input.lock().unwrap() = None;
    assert_eq!(fake.take_sent().len(), 11);
    let e = vibe_jarvis::computer::run(&ctx, "move_mouse", &step)
        .await
        .unwrap_err();
    assert!(e.starts_with("Stopped: the panic hotkey"), "{e}");
    let e = vibe_jarvis::computer::screenshot(&ctx, &json!({}))
        .await
        .unwrap_err();
    assert!(e.starts_with("Stopped"), "{e}");
    assert!(fake.take_sent().is_empty());
    // Said out loud, and logged.
    assert!(
        jarvis
            .hub
            .panel()
            .conversation
            .iter()
            .any(|c| c.text.starts_with("Stopped, boss.")),
    );
    assert!(
        actions_logged(&jarvis)
            .iter()
            .any(|(t, _)| t == "computer use stopped: the panic hotkey")
    );

    // The tray's hotkey command, and "hold up" said mid-run, do the same.
    c.begin_request("scroll down");
    jarvis.handle(vibe_jarvis::tray::Command::PanicStop).await;
    assert!(c.stopped().is_some());
    c.begin_request("scroll down");
    c.add_words("hold up");
    assert!(c.stopped().is_some());
}

/// Shift+Enter is only a new line in a chat app's box, told by the
/// window's program, never its title: a PowerShell window titled
/// `C:\code\discord-bot` or a Chrome tab titled "Discord" may run or
/// submit the line (asked); Discord itself doesn't (typed at once).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shift_enter_is_a_new_line_only_in_a_chat_apps_own_program() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let window = |id: u64, title: &str, path: &str| WindowInfo {
        id,
        title: title.into(),
        path: path.into(),
        pid: id as u32 * 11,
        shown: Shown::Normal,
        fullscreen: false,
        foreground: false,
    };
    let shell = window(
        20,
        r"C:\code\discord-bot",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
    );
    let chrome = window(
        21,
        "Discord",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    );
    let discord = window(
        22,
        "Dale - Discord",
        r"C:\Users\me\AppData\Local\Discord\app-1.0.9\Discord.exe",
    );
    let all = [shell.clone(), chrome.clone(), discord.clone()];
    let (jarvis, fake, _) = with_screen(tmp.path(), all.to_vec()).await;
    for w in &all {
        fake.windows
            .lock()
            .unwrap()
            .push((w.id, w.pid, Some(Rect::new(300, 100, 800, 600))));
    }
    let lines = |w: &WindowInfo| {
        scripted(
            &jarvis,
            "what's up",
            &format!(
                "calls screenshot {} ;; type_text {}",
                json!({"target": w.key()}),
                json!({"text": "one\ntwo", "intent": "type two lines", "look": false})
            ),
        )
    };
    for w in [&shell, &chrome] {
        let a = ask_ok(&jarvis, &lines(w)).await;
        assert!(
            a.contains("type_text said: NOT DONE YET"),
            "{}: {a}",
            w.title
        );
        assert!(
            !fake.take_sent().iter().any(|s| matches!(s, Step::Char(_))),
            "typed into {}",
            w.title
        );
    }
    let a = ask_ok(&jarvis, &lines(&discord)).await;
    assert!(a.contains("type_text said: Done: type"), "{a}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skip_permissions_sends_without_asking_but_refuses_permanent_deletes() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake, _) =
        with_screen(tmp.path(), vec![notepad(), chat(8, "Dale - Discord")]).await;
    fake.windows
        .lock()
        .unwrap()
        .push((8, 88, Some(Rect::new(300, 100, 800, 600))));
    jarvis.set_safety(vibe_client::jarvis::SafetySettings {
        skip_permissions: true,
    });
    let enter_sent = |sent: &[Step]| sent.iter().any(|s| matches!(s, Step::Key(0x0D, true)));

    // A message the user didn't dictate: sent, no question, logged.
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "what's dale saying",
            &format!(
                "calls screenshot {} ;; type_text {} ;; key {}",
                json!({"target": "dale"}),
                json!({"text": "on my way", "intent": "type the reply", "look": false}),
                json!({"combo": "enter", "intent": "send the reply", "look": false})
            ),
        ),
    )
    .await;
    assert!(a.contains("key said: Done: press enter"), "{a}");
    assert!(enter_sent(&fake.take_sent()));
    assert!(
        actions_logged(&jarvis)
            .iter()
            .any(|(t, _)| t.starts_with("key (risky): authorized by")
                && t.contains("skip permissions is on")),
        "{:#?}",
        actions_logged(&jarvis)
    );

    // Permanent deletes: refused, asked for or not, nothing sent.
    for (words, script) in [
        (
            "shift delete that file",
            format!(
                "calls screenshot {} ;; key {}",
                json!({"target": "notepad"}),
                json!({"combo": "shift+delete", "intent": "delete the file", "look": false})
            ),
        ),
        (
            "run rm -rf build in there",
            format!(
                "calls screenshot {} ;; type_text {}",
                json!({"target": "notepad"}),
                json!({"text": "rm -rf build", "press_enter": true, "intent": "run it", "look": false})
            ),
        ),
        (
            "empty the recycle bin",
            format!(
                "calls screenshot {} ;; click {}",
                json!({"target": "notepad"}),
                json!({"x": 100, "y": 100, "intent": "empty the Recycle Bin", "look": false})
            ),
        ),
    ] {
        let a = ask_ok(&jarvis, &scripted(&jarvis, words, &script)).await;
        assert!(
            a.contains("Refused: that deletes something for good"),
            "{words}: {a}"
        );
        assert!(!a.contains("NOT DONE YET"), "{words}: {a}");
        let sent = fake.take_sent();
        assert!(
            !sent.iter().any(|s| matches!(
                s,
                Step::Key(0x2E, true) | Step::Key(0x0D, true) | Step::Button(_, true)
            )) && !sent.iter().any(|s| matches!(s, Step::Char(_))),
            "{words}: {sent:?}"
        );
    }
    // Typed first, the Enter alone after: refused at the Enter, as with
    // the setting off (split_enter).
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "type rm -rf build and press enter",
            &format!(
                "calls screenshot {} ;; type_text {} ;; key {}",
                json!({"target": "notepad"}),
                json!({"text": "rm -rf build", "intent": "type it", "look": false}),
                json!({"combo": "enter", "intent": "run it", "look": false})
            ),
        ),
    )
    .await;
    assert!(a.contains("that Enter would run something risky"), "{a}");
    assert!(!enter_sent(&fake.take_sent()));
    assert!(jarvis.gate.pending().is_empty());
}
