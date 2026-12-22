//! The chat view entity: one per session, kept alive next to its
//! terminal. It owns the session's [`ChatLog`], keeps it in sync with the
//! daemon (history pages, live `ChatEvent`s, gaps, reconnects), and the
//! composer's state (draft, attachments, voice). Drawing is split into
//! [`super::render`] (the message list) and [`super::composer`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, Context, Entity, EventEmitter, ExternalPaths, FocusHandle, Image, ImageFormat,
    SharedString, Subscription, Task, Window,
};
use gpui_component::{
    WindowExt,
    input::{InputEvent, TextareaState},
    message_scroller::MessageScrollerState,
    notification::Notification,
};
use vibe_proto::{ChatEntry, ChatEvent, ClientMsg, ContentBlock, FileScope, ServerMsg};

use super::attach::{self, Plan};
use super::logic::{self, EnterAction};
use super::model::{ChatLog, Push, Rebuilt};
use super::voice_ui::VoiceUi;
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
}

/// A file or image waiting in the composer.
pub(super) struct Attachment {
    pub id: u64,
    pub name: String,
    pub bytes: Arc<Vec<u8>>,
    pub plan: Plan,
    /// An image (shown as a thumbnail).
    pub is_image: bool,
    /// The downscaled thumbnail, once made.
    pub thumb: Option<Arc<Image>>,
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
    // ---- composer ----
    /// Created on first render (it needs a window).
    pub(super) input: Option<Entity<TextareaState>>,
    pub(super) attachments: Vec<Attachment>,
    pub(super) next_attachment: u64,
    pub(super) pasted: usize,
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
    pub(super) voice: VoiceUi,
    pub(super) focus: FocusHandle,
    pub(super) focus_pending: bool,
    /// Last time the view was drawn (a hidden chat stops recording).
    pub(super) drawn_at: std::time::Instant,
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
            input: None,
            attachments: Vec::new(),
            next_attachment: 0,
            pasted: 0,
            sending: false,
            stopping: false,
            stop_guard: logic::StopGuard::default(),
            sends: 0,
            switch_after_turn: false,
            permissions: Vec::new(),
            has_console: true,
            voice: VoiceUi::default(),
            focus: cx.focus_handle(),
            focus_pending: true,
            drawn_at: std::time::Instant::now(),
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
            self.cancel_voice(cx);
        }
        cx.notify();
    }

    /// New connection (or none). Requests of the old one are dropped; a
    /// reconnect re-syncs the log.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        let connected = backend.is_some();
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
        self.focus_pending = true;
        cx.notify();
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

    // ---- composer ----------------------------------------------------------

    /// The composer input, created on first use.
    pub(super) fn ensure_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if self.window.is_none() {
            self.window = Some(window.window_handle());
        }
        if let Some(i) = &self.input {
            return i.clone();
        }
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message Claude…  (drop files or paste images to attach)")
                .submit_on_enter(true)
                .auto_grow(1, 12)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift, .. } => {
                    let has = this.has_content(cx);
                    let connected = this.backend.is_some();
                    if logic::enter_action(*shift, has, connected, this.sending)
                        == EnterAction::Send
                    {
                        this.send(window, cx);
                    }
                }
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        self._subs.push(sub);
        self.input = Some(input.clone());
        input
    }

    pub(super) fn draft(&self, cx: &gpui::App) -> String {
        self.input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default()
    }

    pub(super) fn has_content(&self, cx: &gpui::App) -> bool {
        logic::message_text(&self.draft(cx)).is_some() || !self.attachments.is_empty()
    }

    /// Add `bytes` named `name` to the composer (validated).
    pub(super) fn add_attachment(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if let Err(e) = attach::check_count(self.attachments.len()) {
            self.toast(e.to_string(), cx);
            return;
        }
        let plan = match attach::plan(&name, &bytes) {
            Ok(p) => p,
            Err(e) => {
                self.toast(e.to_string(), cx);
                return;
            }
        };
        let is_image = attach::sniff_image(&bytes).is_some();
        self.next_attachment += 1;
        let id = self.next_attachment;
        let bytes = Arc::new(bytes);
        if is_image {
            let data = bytes.clone();
            let job = cx
                .background_executor()
                .spawn(async move { attach::thumbnail_png(&data, attach::THUMB_MAX) });
            cx.spawn(async move |this, cx| {
                let png = job.await;
                let _ = this.update(cx, |this, cx| {
                    if let (Some(png), Some(a)) =
                        (png, this.attachments.iter_mut().find(|a| a.id == id))
                    {
                        a.thumb = Some(Arc::new(Image::from_bytes(ImageFormat::Png, png)));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.attachments.push(Attachment {
            id,
            name,
            bytes,
            plan,
            is_image,
            thumb: None,
        });
        self.focus_pending = true;
        cx.notify();
    }

    pub(super) fn remove_attachment(&mut self, id: u64, cx: &mut Context<Self>) {
        self.attachments.retain(|a| a.id != id);
        cx.notify();
    }

    /// Read files from disk (dialog, drop) on a background thread, then
    /// attach them.
    pub(super) fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn(async move {
            paths
                .into_iter()
                .map(|p| {
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "file".into());
                    let read = match std::fs::metadata(&p) {
                        Ok(m) if m.is_dir() => Err(format!("{name} is a folder")),
                        Ok(m) if m.len() > attach::MAX_UPLOAD as u64 => Err(format!(
                            "{name} is too large ({}; the limit is 8 MB)",
                            crate::logic::files::size_label(m.len())
                        )),
                        Ok(_) => std::fs::read(&p).map_err(|e| format!("{name}: {e}")),
                        Err(e) => Err(format!("{name}: {e}")),
                    };
                    (name, read)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let files = task.await;
            let _ = this.update(cx, |this, cx| {
                for (name, read) in files {
                    match read {
                        Ok(bytes) => this.add_attachment(name, bytes, cx),
                        Err(e) => this.toast(e, cx),
                    }
                }
            });
        })
        .detach();
    }

    /// The 📎 button: the native file dialog.
    pub(super) fn pick_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = match rx.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(e)) => {
                    let _ =
                        this.update(cx, |this, cx| this.toast(format!("File dialog: {e:#}"), cx));
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
        })
        .detach();
    }

    /// Files dropped on the chat.
    pub(super) fn on_drop_paths(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.attach_paths(paths.paths().to_vec(), cx);
    }

    /// The clipboard on paste: images (and copied files) become
    /// attachments. Returns true when it handled the paste.
    pub(super) fn on_paste(&mut self, item: &gpui::ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut handled = false;
        for entry in item.entries() {
            match entry {
                gpui::ClipboardEntry::Image(img) => {
                    self.pasted += 1;
                    handled = true;
                    if attach::sniff_image(&img.bytes).is_some() {
                        let name = attach::pasted_name(self.pasted, img.format.mime_type());
                        self.add_attachment(name, img.bytes.clone(), cx);
                        continue;
                    }
                    // Windows hands screenshots over as a BMP (CF_DIB);
                    // Claude takes PNG: re-encode off the UI thread.
                    let n = self.pasted;
                    let bytes = img.bytes.clone();
                    let png = cx
                        .background_executor()
                        .spawn(async move { attach::to_png(&bytes) });
                    cx.spawn(async move |this, cx| {
                        let png = png.await;
                        let _ = this.update(cx, |this, cx| match png {
                            Some(png) => {
                                this.add_attachment(attach::pasted_name(n, "image/png"), png, cx)
                            }
                            None => this.toast("Can't read the pasted image.", cx),
                        });
                    })
                    .detach();
                }
                gpui::ClipboardEntry::ExternalPaths(p) => {
                    self.attach_paths(p.paths().to_vec(), cx);
                    handled = true;
                }
                gpui::ClipboardEntry::String(_) => {}
            }
        }
        handled
    }

    /// Upload attachments, then `ChatSend` the message. On failure the
    /// draft and attachments come back.
    pub(super) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        if matches!(
            self.voice.state,
            super::voice_ui::VoiceState::Tidying { .. }
        ) {
            // Sent once Claude's clean text is in.
            self.voice.send_after_tidy = true;
            cx.notify();
            return;
        }
        let Some(b) = self.backend.clone() else {
            self.toast("Not connected to vibed.", cx);
            return;
        };
        let raw = self.draft(cx);
        let text = logic::message_text(&raw);
        if text.is_none() && self.attachments.is_empty() {
            return;
        }
        // The draft and attachments stay until the daemon took the message
        // (a failed upload or ChatSend keeps them for another try).
        self.guard_stop(cx);
        let attachments = &self.attachments;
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
                        if this.draft(cx) == raw
                            && let Some(i) = &this.input
                        {
                            i.update(cx, |i, cx| i.set_value("", window, cx));
                        }
                        this.attachments.retain(|a| !sent_ids.contains(&a.id));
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
        let input = self.ensure_input(window, cx);
        let (before, after) = {
            let i = input.read(cx);
            let v = i.value();
            let at = i.cursor().min(v.len());
            (
                v.get(..at).unwrap_or_default().to_string(),
                v.get(at..).unwrap_or_default().to_string(),
            )
        };
        let lead = if before.is_empty() || before.ends_with("\n\n") {
            ""
        } else if before.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        let tail = if after.is_empty() || after.starts_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        let ins = format!("{lead}{text}{tail}");
        input.update(cx, |i, cx| {
            i.insert(ins, window, cx);
            i.focus(window, cx);
        });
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

    pub fn preview_attach(&mut self, name: &str, bytes: Vec<u8>, cx: &mut Context<Self>) {
        self.add_attachment(name.to_string(), bytes, cx);
    }

    /// Expand a card: `tool:<id>`, `sub:<id>`, `more:<id>`, `think:<msg>:<part>`.
    pub fn preview_expand(&mut self, key: &str, cx: &mut Context<Self>) {
        self.expanded.insert(key.to_string().into());
        self.scroller.update(cx, |s, cx| s.remeasure(cx));
        cx.notify();
    }

    pub fn preview_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.ensure_input(window, cx);
        input.update(cx, |i, cx| {
            i.set_value(text.to_string(), window, cx);
            // As if typed: the cursor at the end.
            i.set_selected_range(text.len()..text.len(), cx);
        });
        cx.notify();
    }

    pub fn preview_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_voice(window, cx);
    }

    /// Show a voice step that never ends (the status line's timer runs).
    pub fn preview_voice_busy(
        &mut self,
        step: vibe_voice::job::Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview_voice_step(step, window, cx);
    }

    /// Show the composer downloading `kind` (see
    /// `model_downloads::preview_downloading`).
    pub fn preview_voice_download(
        &mut self,
        kind: vibe_voice::models::ModelKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview_voice_downloading(kind, window, cx);
    }

    /// Show a voice error.
    pub fn preview_voice_error(&mut self, msg: &str, cx: &mut Context<Self>) {
        self.voice.error = Some(msg.to_string().into());
        cx.notify();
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
