//! The chat view entity: one per session, kept alive next to its
//! terminal. It owns the session's [`ChatLog`], keeps it in sync with the
//! daemon (history pages, live `ChatEvent`s, gaps, reconnects), and sends
//! what its [`Composer`] submits (uploads + `ChatSend`). Drawing is split
//! into [`super::render`] (the message list) and [`super::frame`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, Context, Entity, EventEmitter, FocusHandle, Image, ImageFormat, SharedString,
    Subscription, Task, Window,
};
use gpui_component::{
    WindowExt, message_scroller::MessageScrollerState, notification::Notification,
};
use vibe_proto::{ChatEntry, ChatEvent, ClientMsg, ContentBlock, FileScope, ServerMsg};

use super::attach::{self, Plan};
use super::composer::{Attachment, Composer, ComposerEvent, ComposerOptions, ComposerStatus};
use super::logic;
use super::model::{ChatLog, Push, Rebuilt};
use crate::backend::{Backend, error_text};
use crate::logic::Generation;

/// Entries per history page.
pub const PAGE: u32 = 200;
/// Give up re-syncing after this many gaps in a row (a daemon bug would
/// otherwise make us refetch forever).
const MAX_RESYNCS: u32 = 5;
/// The Stop spinner gives up after this long without the turn's result.
const STOP_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(15);

/// Emitted to the session view / workspace.
#[derive(Debug, Clone)]
pub enum ChatViewEvent {
    /// Open the diff of this worktree-relative file.
    OpenDiff(String),
    /// "Switch now (stops Claude)" on the pending-switch banner.
    SwitchNow,
    /// "Stay in Chat" on the pending-switch banner.
    StayInChat,
    /// A send (uploads + `ChatSend`) finished, taken or not.
    SendFinished,
    /// "Open as page" on a finished answer (its Markdown), or a click on
    /// a tool call's media preview (a ready page).
    OpenPage(PageSource),
}

/// A tool result media's preview state ([`ChatView::media_slot`]).
#[derive(Clone)]
pub(super) enum MediaSlot {
    Pending,
    /// Prepared, with its pictures (a picture's, or a PDF's pages) made
    /// into gpui images once.
    Ready(Arc<super::media::Prepared>, Vec<Arc<Image>>),
    Failed(SharedString),
}

/// What a page opened from the chat shows.
#[derive(Debug, Clone)]
pub enum PageSource {
    /// Markdown, through the page kit.
    Markdown(String),
    /// A whole HTML document (sandboxed when shown).
    Html(String),
}

/// An attachment on its way: inline image (`inline` media type) or upload.
struct Outgoing {
    name: String,
    path: String,
    bytes: Arc<Vec<u8>>,
    inline: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct History {
    /// The latest page is being fetched (first load, resync, reconnect).
    pub loading: bool,
    pub loading_older: bool,
    pub error: Option<SharedString>,
    /// Gaps in a row; reset when a page syncs cleanly.
    pub resyncs: u32,
    /// The last older page failed (or brought nothing): no more automatic
    /// fetches until "Load earlier messages" is clicked.
    pub older_failed: bool,
}

pub struct ChatView {
    pub(super) session_id: String,
    /// The session's absolute worktree path (shortens tool paths).
    pub(super) worktree: String,
    pub(super) backend: Option<Backend>,
    pub(super) generation: Generation,
    pub(super) window: Option<AnyWindowHandle>,
    pub(super) log: ChatLog,
    pub(super) scroller: Entity<MessageScrollerState>,
    /// Rows the scroller knows (transcript rows + the header row).
    pub(super) list_rows: usize,
    /// The chat is the session's current view (history is kept in sync).
    pub(super) active: bool,
    pub(super) history: History,
    /// Expanded cards / thoughts / results, by key (see `render`).
    pub(super) expanded: HashSet<SharedString>,
    /// New rows arrived while scrolled up.
    pub(super) unseen: bool,
    /// Decoded thumbnails of sent images, by (message id, index).
    pub(super) thumbs: HashMap<(String, usize), Option<Arc<Image>>>,
    /// List rows to re-measure at the next draw.
    pub(super) pending_remeasure: std::collections::BTreeSet<usize>,
    /// Tool card summaries by tool id (with the input's length, to notice
    /// a changed input).
    pub(super) summaries:
        std::cell::RefCell<HashMap<String, (usize, std::rc::Rc<super::tools::ToolSummary>)>>,
    /// Tool result media by (tool id, index), prepared in the background.
    pub(super) media: std::cell::RefCell<HashMap<(String, usize), MediaSlot>>,
    // ---- composer ----
    /// The textarea, attachments and voice.
    pub(super) composer: Entity<Composer>,
    /// The composer's events (needs a window: made on first render).
    pub(super) composer_sub: Option<Subscription>,
    /// Uploads + ChatSend in flight.
    pub(super) sending: bool,
    pub(super) stopping: bool,
    /// Keeps the click (or key) that sent a message from stopping it.
    pub(super) stop_guard: logic::StopGuard,
    /// Bumps per send (the Stop button's fade-in starts over).
    pub(super) sends: u64,
    /// The session moves to the console when this turn ends (banner).
    pub(super) switch_after_turn: bool,
    /// Tool calls waiting for Allow / Deny (see [`super::permissions`]).
    pub(super) permissions: Vec<super::permissions::PendingAsk>,
    /// The session has a console to switch to (not Plan threads, spikes).
    pub(super) has_console: bool,
    /// The Agents tab's list / open thread.
    pub(super) agents: super::agents::AgentsState,
    pub(super) focus: FocusHandle,
    pub(super) _subs: Vec<Subscription>,
    pub(super) _tasks: Vec<Task<()>>,
}

impl EventEmitter<ChatViewEvent> for ChatView {}

impl ChatView {
    /// No console to switch to (Plan threads and spikes): the composer
    /// doesn't offer the Console shortcut.
    pub fn without_console(mut self) -> Self {
        self.has_console = false;
        self
    }

    pub fn new(
        session_id: String,
        worktree: String,
        backend: Option<Backend>,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(1, cx));
        let sub = cx.observe(&scroller, |this, scroller, cx| {
            if this.unseen && !scroller.read(cx).is_scrolled_up() {
                this.unseen = false;
            }
            cx.notify();
        });
        let composer = cx.new(|cx| {
            let mut c = Composer::new(
                ComposerOptions {
                    placeholder: "Message Claude…  (drop files or paste images to attach)".into(),
                    // Files dropped anywhere on the chat attach.
                    accept_drops: false,
                    ..ComposerOptions::default()
                },
                cx,
            );
            c.set_backend(backend.clone());
            c.request_focus(cx);
            c
        });
        let me = cx.weak_entity();
        composer.update(cx, |c, _| {
            let chat = me.clone();
            c.set_tidy_context(move |cx| {
                chat.upgrade()
                    .map(|c| c.read(cx).log.transcript().last_assistant_text())
                    .unwrap_or_default()
            });
            let chat = me.clone();
            c.set_trailing(move |_, cx| chat.upgrade()?.read(cx).render_stop(chat.clone()));
        });
        let mut view = Self {
            session_id,
            worktree,
            backend,
            generation: Generation::default(),
            window: None,
            log: ChatLog::default(),
            scroller,
            list_rows: 1,
            active: false,
            history: History::default(),
            expanded: HashSet::new(),
            unseen: false,
            thumbs: HashMap::new(),
            pending_remeasure: Default::default(),
            summaries: Default::default(),
            media: Default::default(),
            composer,
            composer_sub: None,
            sending: false,
            stopping: false,
            stop_guard: logic::StopGuard::default(),
            sends: 0,
            switch_after_turn: false,
            permissions: Vec::new(),
            has_console: true,
            agents: Default::default(),
            focus: cx.focus_handle(),
            _subs: vec![sub],
            _tasks: Vec::new(),
        };
        view.set_active(active, cx);
        view
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// A turn is running (from the log).
    pub fn is_running(&self) -> bool {
        self.log.transcript().is_running()
    }

    /// Uploads or a `ChatSend` are in flight.
    pub fn is_sending(&self) -> bool {
        self.sending
    }

    /// Show (or hide) the "switching to Console when this turn ends"
    /// banner.
    pub fn set_switch_after_turn(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.switch_after_turn != on {
            self.switch_after_turn = on;
            cx.notify();
        }
    }

    /// Note a send for the Stop guard, and redraw once Stop may show and
    /// once it arms.
    fn guard_stop(&mut self, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        self.stop_guard.sent(now);
        self.sends += 1;
        cx.spawn(async move |this, cx| {
            for wait in [
                logic::STOP_REVEAL_DELAY,
                logic::STOP_ARM_DELAY - logic::STOP_REVEAL_DELAY,
            ] {
                cx.background_executor().timer(wait).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    pub fn set_worktree(&mut self, worktree: &str) {
        if self.worktree != worktree {
            self.worktree = worktree.to_string();
        }
    }

    /// The chat became (or stopped being) the session's view. Becoming
    /// active loads the latest history (the daemon imports earlier console
    /// turns on a switch).
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        let was = self.active;
        self.active = active;
        if active && !was {
            self.fetch_latest(cx);
        }
        if !active {
            self.log.begin_sync();
            self.composer.update(cx, |c, cx| c.cancel_voice(cx));
        }
        cx.notify();
    }

    /// New connection (or none). Requests of the old one are dropped; a
    /// reconnect re-syncs the log.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        let connected = backend.is_some();
        self.composer
            .update(cx, |c, _| c.set_backend(backend.clone()));
        self.backend = backend;
        self.history.loading = false;
        self.history.loading_older = false;
        self.history.older_failed = false;
        self.sending = false;
        self.stopping = false;
        self.log.begin_sync();
        if connected && self.active {
            self.fetch_latest(cx);
        }
        cx.notify();
    }

    /// Give the composer keyboard focus the next time it is drawn.
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| c.request_focus(cx));
        cx.notify();
    }

    /// The chat's composer.
    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    // ---- history / live events ---------------------------------------------

    /// Ask for the newest page; pushes are held until it lands.
    pub(super) fn fetch_latest(&mut self, cx: &mut Context<Self>) {
        self.log.begin_sync();
        let Some(b) = &self.backend else { return };
        self.history.loading = true;
        self.history.error = None;
        let fut = b.request(ClientMsg::ChatHistory {
            session_id: self.session_id.clone(),
            before: None,
            limit: PAGE,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.history.loading = false;
                match reply {
                    Ok(ServerMsg::ChatHistory {
                        events, has_more, ..
                    }) => this.on_page(events, has_more, false, cx),
                    Ok(other) => {
                        this.history.error = Some(format!("unexpected reply: {other:?}").into())
                    }
                    Err(e) => this.history.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The page before the oldest known entry (scrolled to the top).
    pub(super) fn fetch_older(&mut self, cx: &mut Context<Self>) {
        if self.history.loading_older || self.history.loading || !self.log.has_more() {
            return;
        }
        let (Some(b), Some(first)) = (&self.backend, self.log.first_seq()) else {
            return;
        };
        self.history.loading_older = true;
        let fut = b.request(ClientMsg::ChatHistory {
            session_id: self.session_id.clone(),
            before: Some(first),
            limit: PAGE,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.history.loading_older = false;
                match reply {
                    Ok(ServerMsg::ChatHistory {
                        events, has_more, ..
                    }) => {
                        let before = this.log.first_seq();
                        this.on_page(events, has_more, true, cx);
                        // A page that brought nothing older would be asked
                        // for again and again: wait for a click.
                        if this.log.has_more() && this.log.first_seq() == before {
                            this.history.older_failed = true;
                        }
                    }
                    Ok(other) => {
                        this.history.older_failed = true;
                        log::warn!("chat history: unexpected reply {other:?}");
                    }
                    Err(e) => {
                        this.history.older_failed = true;
                        this.toast(format!("Loading earlier messages: {}", error_text(&e)), cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn on_page(
        &mut self,
        events: Vec<ChatEntry>,
        has_more: bool,
        older: bool,
        cx: &mut Context<Self>,
    ) {
        let (rebuilt, gap) = self.log.load_page(events, has_more, older);
        if !self.is_running() {
            self.stopping = false;
        }
        let rows = self.log.transcript().rows().len() + 1;
        self.scroller.update(cx, |s, cx| match rebuilt {
            Rebuilt::Prepended(n) => {
                s.splice(1..1, n, cx);
                s.remeasure(cx);
            }
            Rebuilt::Reset => s.reset(rows, cx),
        });
        self.list_rows = rows;
        self.log.transcript_mut().take_dirty();
        if gap {
            self.resync(cx);
        } else if !older {
            self.history.resyncs = 0;
        }
    }

    fn resync(&mut self, cx: &mut Context<Self>) {
        self.history.resyncs += 1;
        if self.history.resyncs > MAX_RESYNCS {
            log::warn!(
                "chat {}: still out of sync after {MAX_RESYNCS} refetches",
                self.session_id
            );
            self.history.error =
                Some("The conversation is out of sync; reopen the session to reload it.".into());
            return;
        }
        self.fetch_latest(cx);
    }

    /// A pushed `ChatEvent` for this session.
    pub fn on_event(&mut self, seq: u64, event: ChatEvent, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        match self.log.push(seq, event) {
            Push::Applied => self.sync_rows(cx),
            Push::Gap => {
                log::info!("chat {}: gap before seq {seq}; refetching", self.session_id);
                self.resync(cx);
            }
            Push::Duplicate | Push::Buffered => {}
        }
        cx.notify();
    }

    /// Tell the scroller about rows added or changed by live events.
    pub(super) fn sync_rows(&mut self, cx: &mut Context<Self>) {
        if !self.is_running() {
            self.stopping = false;
        }
        let dirty = self.log.transcript_mut().take_dirty();
        let rows = self.log.transcript().rows().len() + 1;
        let old = self.list_rows;
        let scrolled_up = self.scroller.read(cx).is_scrolled_up();
        if rows > old {
            self.scroller.update(cx, |s, cx| {
                s.append(rows - old, cx);
            });
        }
        // Streaming touches the same row dozens of times a second: mark it,
        // re-measure once when drawing (see `flush_remeasure`).
        self.pending_remeasure
            .extend(dirty.into_iter().map(|ix| ix + 1).filter(|&ix| ix < old));
        if rows > old && scrolled_up {
            self.unseen = true;
        }
        self.list_rows = rows;
    }

    /// Re-measure the rows live events changed, once per frame.
    pub(super) fn flush_remeasure(&mut self, cx: &mut Context<Self>) {
        if self.pending_remeasure.is_empty() {
            return;
        }
        let rows = std::mem::take(&mut self.pending_remeasure);
        let count = self.list_rows;
        self.scroller.update(cx, |s, cx| {
            for ix in rows.into_iter().filter(|&ix| ix < count) {
                s.remeasure_items(ix..ix + 1, cx);
            }
        });
    }

    /// Re-measure one transcript row (a card was expanded / collapsed).
    pub(super) fn remeasure_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let ix = row + 1;
        if ix < self.list_rows {
            self.scroller.update(cx, |s, cx| {
                s.remeasure_items(ix..ix + 1, cx);
            });
        }
    }

    pub(super) fn toggle_expanded(
        &mut self,
        key: SharedString,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        // Stop following the tail: pin the view where it is, so the card
        // grows downwards from where it was clicked instead of pushing the
        // conversation up.
        self.scroller.update(cx, |s, cx| {
            let top = s.logical_scroll_top();
            s.scroll_to_offset(top, cx);
        });
        self.remeasure_row(row, cx);
        cx.notify();
    }

    pub(super) fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        self.unseen = false;
        self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
    }

    /// A sent image's thumbnail (downscaled on a background thread;
    /// `None` until it is ready, drawn as a placeholder meanwhile).
    pub(super) fn thumb(
        &mut self,
        msg: &str,
        ix: usize,
        data: &Arc<[u8]>,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Image>> {
        let key = (msg.to_string(), ix);
        if let Some(t) = self.thumbs.get(&key) {
            return t.clone();
        }
        self.thumbs.insert(key.clone(), None);
        let data = data.clone();
        let job = cx
            .background_executor()
            .spawn(async move { attach::thumbnail_png(&data, attach::THUMB_MAX) });
        cx.spawn(async move |this, cx| {
            let png = job.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(png) = png {
                    this.thumbs.insert(
                        key,
                        Some(Arc::new(Image::from_bytes(ImageFormat::Png, png))),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
        None
    }

    /// Tool call `tool`'s media `ix` (`m`), drawn in list row `row`:
    /// prepared on first ask (the row is re-measured once it's ready).
    pub(super) fn media_slot(
        &self,
        tool: &str,
        ix: usize,
        m: &vibe_proto::ToolMedia,
        row: usize,
        cx: &mut Context<Self>,
    ) -> MediaSlot {
        let key = (tool.to_string(), ix);
        if let Some(s) = self.media.borrow().get(&key) {
            return s.clone();
        }
        self.media
            .borrow_mut()
            .insert(key.clone(), MediaSlot::Pending);
        let m = m.clone();
        let job = cx
            .background_executor()
            .spawn(async move { super::media::prepare(&m) });
        cx.spawn(async move |this, cx| {
            let prepared = job.await;
            let _ = this.update(cx, |this, cx| {
                let slot = match prepared {
                    Ok(p) => {
                        let pictures = match &p {
                            super::media::Prepared::Picture(p) => std::slice::from_ref(p),
                            super::media::Prepared::Pdf { pages, .. } => pages.as_slice(),
                            super::media::Prepared::Html { .. } => &[],
                        };
                        let images = pictures
                            .iter()
                            .map(|p| Arc::new(Image::from_bytes(p.format, p.bytes.to_vec())))
                            .collect();
                        MediaSlot::Ready(Arc::new(p), images)
                    }
                    Err(e) => {
                        log::info!("chat: can't show tool media: {e:#}");
                        MediaSlot::Failed(format!("{e:#}").into())
                    }
                };
                this.media.borrow_mut().insert(key, slot);
                this.remeasure_row(row, cx);
                cx.notify();
            });
        })
        .detach();
        MediaSlot::Pending
    }

    // ---- composer ----------------------------------------------------------

    /// Listen to the composer (once; its submit needs the window).
    pub(super) fn ensure_composer_sub(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.window.is_none() {
            self.window = Some(window.window_handle());
        }
        if self.composer_sub.is_some() {
            return;
        }
        self.composer_sub = Some(cx.subscribe_in(
            &self.composer,
            window,
            |this, _, ev: &ComposerEvent, window, cx| match ev {
                ComposerEvent::Submit {
                    text,
                    raw,
                    attachments,
                } => this.send(text.clone(), raw.clone(), attachments.clone(), window, cx),
                ComposerEvent::Changed => cx.notify(),
                ComposerEvent::Error(e) => this.toast(e.clone(), cx),
            },
        ));
    }

    /// What the composer shows for this chat: connected or not, a send in
    /// flight, a turn running, the hint line.
    pub(super) fn composer_status(&self, cx: &gpui::App) -> ComposerStatus {
        let connected = self.backend.is_some();
        let hint: SharedString = if !connected {
            "Not connected to vibed: messages can't be sent until it's back.".into()
        } else {
            match crate::commands::chord_label(crate::logic::keymap::Command::ToggleChatView, cx)
                .filter(|_| self.has_console)
            {
                Some(k) => {
                    format!("Enter to send · Shift+Enter for a new line · {k} for the console")
                        .into()
                }
                None => "Enter to send · Shift+Enter for a new line".into(),
            }
        };
        ComposerStatus {
            enabled: connected,
            busy: self.sending,
            running: self.is_running(),
            hint: Some(hint),
        }
    }

    /// Something typed or attached in the composer.
    pub(super) fn has_content(&self, cx: &gpui::App) -> bool {
        self.composer.read(cx).has_content(cx)
    }

    /// Upload attachments, then `ChatSend` the message. On failure the
    /// draft and attachments come back.
    /// (The composer's [`ComposerEvent::Submit`]; a submit while Claude
    /// tidies a dictation waits in the composer for the clean text.)
    pub(super) fn send(
        &mut self,
        text: Option<String>,
        raw: String,
        attachments: Vec<Attachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sending {
            return;
        }
        let Some(b) = self.backend.clone() else {
            self.toast("Not connected to vibed.", cx);
            return;
        };
        if text.is_none() && attachments.is_empty() {
            return;
        }
        // The draft and attachments stay until the daemon took the message
        // (a failed upload or ChatSend keeps them for another try).
        self.guard_stop(cx);
        let sent_ids: Vec<u64> = attachments.iter().map(|a| a.id).collect();
        self.sending = true;
        cx.notify();
        let session_id = self.session_id.clone();
        let stamp = upload_stamp();
        let uploads: Vec<Outgoing> = attachments
            .iter()
            .map(|a| {
                let inline = match a.plan {
                    Plan::Inline { media_type } => Some(media_type),
                    Plan::Upload { .. } => None,
                };
                Outgoing {
                    name: a.name.clone(),
                    path: attach::upload_path(&stamp, &a.name),
                    bytes: a.bytes.clone(),
                    inline,
                }
            })
            .collect();
        let token = self.generation.current();
        let send = async move {
            let mut blocks = Vec::new();
            for Outgoing {
                name,
                path,
                bytes,
                inline,
            } in uploads
            {
                match inline {
                    Some(media_type) => blocks.push(ContentBlock::Image {
                        media_type: media_type.to_string(),
                        data: bytes.to_vec(),
                    }),
                    None => {
                        let reply = b
                            .request(ClientMsg::UploadFile {
                                scope: FileScope::Session {
                                    session_id: session_id.clone(),
                                },
                                path: path.clone(),
                                bytes: bytes.to_vec(),
                            })
                            .await;
                        if let Err(e) = reply {
                            return Err(format!("Uploading {name}: {}", error_text(&e)));
                        }
                        blocks.push(ContentBlock::File { name, path });
                    }
                }
            }
            if let Some(t) = text {
                blocks.push(ContentBlock::Text(t));
            }
            b.request(ClientMsg::ChatSend { session_id, blocks })
                .await
                .map(|_| ())
                .map_err(|e| error_text(&e))
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = send.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.sending = false;
                cx.emit(ChatViewEvent::SendFinished);
                match result {
                    Ok(()) => {
                        // The turn starts now (uploads may have taken a
                        // while): Stop waits from here.
                        this.guard_stop(cx);
                        // Clear what was sent (not what was typed since).
                        this.composer
                            .update(cx, |c, cx| c.clear_submitted(&raw, &sent_ids, window, cx));
                        this.jump_to_latest(cx);
                    }
                    Err(e) => {
                        window.push_notification(Notification::error(format!("Not sent: {e}")), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `ChatSend` `text` as a message of its own (the composer's draft is
    /// left alone). Resolves once the daemon took it; a running turn
    /// queues it like a normal send.
    pub fn send_text(
        &mut self,
        text: String,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<(), String>> {
        let Some(b) = self.backend.clone() else {
            return gpui::Task::ready(Err("Not connected to vibed.".into()));
        };
        self.guard_stop(cx);
        let fut = b.request(ClientMsg::ChatSend {
            session_id: self.session_id.clone(),
            blocks: vec![ContentBlock::Text(text)],
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let result = fut.await.map(|_| ()).map_err(|e| error_text(&e));
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) && result.is_ok() {
                    this.guard_stop(cx);
                    this.jump_to_latest(cx);
                    cx.notify();
                }
            });
            result
        })
    }

    /// Stop the running turn (the Stop button or Escape: always the
    /// user's doing). Ignored right after a send, see [`logic::StopGuard`].
    pub(super) fn stop(&mut self, source: &str, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        if self.stopping {
            return;
        }
        if !self.stop_guard.armed(std::time::Instant::now()) {
            log::info!(
                "chat {}: {source} ignored, a message was just sent",
                self.session_id
            );
            return;
        }
        log::info!("chat {}: Interrupt ({source})", self.session_id);
        self.stopping = true;
        let fut = b.request(ClientMsg::Interrupt {
            session_id: self.session_id.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    // The spinner stays until the turn's (interrupted)
                    // result arrives: the daemon ends it within seconds.
                    Ok(_) => this.stopping = this.is_running(),
                    Err(e) => {
                        this.stopping = false;
                        this.toast(format!("Stop: {}", error_text(&e)), cx);
                    }
                }
                cx.notify();
            });
            // Never spin forever (a lost result: a resync shows the truth).
            cx.background_executor().timer(STOP_GIVE_UP).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) && this.stopping {
                    this.stopping = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Insert a snippet (a file reference, code) at the composer's cursor
    /// on lines of its own, and focus the composer.
    pub fn insert_snippet(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |c, cx| c.insert_snippet(text, window, cx));
        cx.notify();
    }

    /// An error toast (works from async results: deferred to the window).
    pub(super) fn toast(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        let msg = msg.into();
        log::info!("chat {}: {msg}", self.session_id);
        let Some(handle) = self.window else { return };
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(msg), cx)
            });
        });
    }
}

/// Hooks for `examples/chat_preview.rs` (screenshots without a daemon).
#[doc(hidden)]
impl ChatView {
    /// Show `entries` as the latest history page.
    pub fn preview_load(&mut self, entries: Vec<ChatEntry>, cx: &mut Context<Self>) {
        self.active = true;
        self.on_page(entries, false, false, cx);
        cx.notify();
    }

    /// Open sub-agent `id`'s thread in the Agents tab.
    pub fn preview_open_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        self.agents.open = Some(id.to_string());
        self.agents.jump = true;
        cx.notify();
    }

    /// The Agents tab's thread with today's tool cards ("Full").
    pub fn preview_agent_full(&mut self, cx: &mut Context<Self>) {
        self.agents.style = super::logic::RenderStyle::Full;
        cx.notify();
    }

    pub fn preview_attach(&mut self, name: &str, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |c, cx| c.add_attachment(name.to_string(), bytes, cx));
    }

    /// Expand a card: `tool:<id>`, `sub:<id>`, `more:<id>`, `think:<msg>:<part>`.
    pub fn preview_expand(&mut self, key: &str, cx: &mut Context<Self>) {
        self.expanded.insert(key.to_string().into());
        self.scroller.update(cx, |s, cx| s.remeasure(cx));
        cx.notify();
    }

    pub fn preview_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        // As if typed: the cursor at the end.
        self.composer
            .update(cx, |c, cx| c.set_text(text, window, cx));
        cx.notify();
    }

    pub fn preview_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| c.toggle_voice(window, cx));
    }

    /// Show a voice step that never ends (the status line's timer runs).
    pub fn preview_voice_busy(
        &mut self,
        step: vibe_voice::job::Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |c, cx| c.preview_voice_step(step, window, cx));
    }

    /// Show the composer downloading `kind` (see
    /// `model_downloads::preview_downloading`).
    pub fn preview_voice_download(
        &mut self,
        kind: vibe_voice::models::ModelKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |c, cx| c.preview_voice_downloading(kind, window, cx));
    }

    /// Show a voice error.
    pub fn preview_voice_error(&mut self, msg: &str, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| {
            c.voice.error = Some(msg.to_string().into());
            cx.notify();
        });
    }

    /// Screenshots: a cloud dictation just landed after `before` (the
    /// composer offers Clean up).
    pub fn preview_dictated(
        &mut self,
        before: &str,
        dictated: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = format!("{before}{dictated}");
        self.composer.update(cx, |c, cx| {
            c.set_text(&text, window, cx);
            c.voice.dictated = super::dictated::Dictated::new(&text, before.len()..text.len());
            cx.notify();
        });
    }

    pub fn preview_scroll_top(&mut self, cx: &mut Context<Self>) {
        self.scroller.update(cx, |s, cx| {
            s.scroll_to_item(0, cx);
        });
    }
}

/// A short, time-based prefix for upload names (`k9x2mz`-like base 36 of
/// the milliseconds since the epoch).
fn upload_stamp() -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    let mut s = Vec::new();
    while n > 0 {
        let d = (n % 36) as u8;
        s.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}
