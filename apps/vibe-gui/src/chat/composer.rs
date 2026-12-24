//! The composer: a reusable entity with the textarea, attachment chips
//! (paste, drop, the 📎 dialog, the 🎨 sketch pad, see [`super::sketch`]),
//! the mic (dictation, see
//! [`super::voice_ui`]) and Send. It knows nothing about sessions: its
//! owner decides what a submit means ([`ComposerEvent::Submit`]), tells it
//! how things stand ([`ComposerStatus`]) and may draw buttons of its own
//! into the action row ([`Composer::set_trailing`], the chat's Stop).
//!
//! Its key context is `Composer`: Ctrl+Shift+Space (`ToggleVoice`) reaches
//! the focused composer wherever it is, and Escape cancels a dictation.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable, Image,
    ImageFormat, SharedString, Subscription, Window, anchored, deferred, div, img, point, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{InputEditsEvent, InputEvent, Textarea, TextareaState},
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::ToggleVoice;
use super::attach::{self, Plan};
use super::logic::{self, EnterAction};
use super::render::file_chip;
use super::sketch::{Scene, SketchEvent, SketchPad};
use super::voice;
use super::voice_ui::{VoiceState, VoiceUi};
use crate::backend::Backend;

/// A file or image waiting in the composer.
#[derive(Clone)]
pub struct Attachment {
    pub id: u64,
    pub name: String,
    pub bytes: Arc<Vec<u8>>,
    pub plan: Plan,
    /// An image (shown as a thumbnail).
    pub is_image: bool,
    /// The downscaled thumbnail, once made.
    pub thumb: Option<Arc<Image>>,
}

/// What the composer tells its owner.
#[derive(Clone)]
pub enum ComposerEvent {
    /// Enter (when it submits) or the Send button, with something to send.
    /// Nothing is cleared: the owner calls [`Composer::clear_submitted`]
    /// once it is done with it (a failed send keeps the draft).
    Submit {
        /// The message text (see [`logic::message_text`]); `None` when only
        /// attachments.
        text: Option<String>,
        /// The draft as it was, to clear it only if unchanged since.
        raw: String,
        attachments: Vec<Attachment>,
    },
    /// The draft or the attachments changed.
    Changed,
    /// Something failed (an attachment, the file dialog, voice): the owner
    /// shows it (a toast).
    Error(String),
}

/// How a composer is set up (fixed for its life).
#[derive(Clone)]
pub struct ComposerOptions {
    pub placeholder: SharedString,
    /// Enter submits (Shift+Enter: a new line); else Enter is a new line.
    pub submit_on_enter: bool,
    /// The textarea grows from `min_rows` to `max_rows` lines.
    pub min_rows: usize,
    pub max_rows: usize,
    /// The 📎 button.
    pub attach_button: bool,
    /// The 🎨 button (the sketch pad; a drawing attaches as a PNG).
    pub sketch_button: bool,
    /// The mic (and its voice-settings chevron).
    pub mic: bool,
    /// The Send button.
    pub send_button: bool,
    /// Files dropped on the composer attach. Off when the owner takes drops
    /// on a larger area (the chat view, anywhere on it).
    pub accept_drops: bool,
}

impl Default for ComposerOptions {
    fn default() -> Self {
        Self {
            placeholder: SharedString::default(),
            submit_on_enter: true,
            min_rows: 1,
            max_rows: 12,
            attach_button: true,
            sketch_button: true,
            mic: true,
            send_button: true,
            accept_drops: true,
        }
    }
}

/// How things stand for the owner, set before each draw
/// ([`Composer::set_status`]).
#[derive(Clone, PartialEq)]
pub struct ComposerStatus {
    /// Sending is possible (the chat: connected). Off: the textarea and 📎
    /// are disabled and the composer is dimmed.
    pub enabled: bool,
    /// A submit is in flight: Send spins, Enter does nothing.
    pub busy: bool,
    /// Something earlier is still running (a chat turn): Send shows only
    /// with something typed, as "queue this message".
    pub running: bool,
    /// The line under the composer (in the warning colour when not
    /// enabled); voice messages take its place.
    pub hint: Option<SharedString>,
}

impl Default for ComposerStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            busy: false,
            running: false,
            hint: None,
        }
    }
}

/// Draws extra buttons into the action row, right before Send.
pub type Trailing = Rc<dyn Fn(&mut Window, &mut App) -> Option<AnyElement>>;
/// The text Claude gets as context when it tidies a dictation.
pub type TidyContext = Rc<dyn Fn(&App) -> String>;

pub struct Composer {
    pub(super) options: ComposerOptions,
    pub(super) status: ComposerStatus,
    /// Created on first use (it needs a window).
    pub(super) input: Option<Entity<TextareaState>>,
    pub(super) attachments: Vec<Attachment>,
    pub(super) next_attachment: u64,
    pub(super) pasted: usize,
    pub(super) voice: VoiceUi,
    /// The server that tidies dictations (none: no tidying).
    pub(super) backend: Option<Backend>,
    pub(super) tidy_context: Option<TidyContext>,
    trailing: Option<Trailing>,
    /// The sketch pad, while open.
    sketch: Option<(Entity<SketchPad>, Subscription)>,
    /// The drawing of a pad closed without attaching (reopens with it).
    sketch_draft: Scene,
    sketches: usize,
    pub(super) focus: FocusHandle,
    pub(super) focus_pending: bool,
    /// Last time the composer was drawn (a hidden one stops recording).
    pub(super) drawn_at: Instant,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.input {
            Some(i) => i.read(cx).focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

impl Composer {
    pub fn new(options: ComposerOptions, cx: &mut Context<Self>) -> Self {
        Self {
            options,
            status: ComposerStatus::default(),
            input: None,
            attachments: Vec::new(),
            next_attachment: 0,
            pasted: 0,
            voice: VoiceUi::default(),
            backend: None,
            tidy_context: None,
            trailing: None,
            sketch: None,
            sketch_draft: Scene::default(),
            sketches: 0,
            focus: cx.focus_handle(),
            focus_pending: false,
            drawn_at: Instant::now(),
            _subs: Vec::new(),
        }
    }

    pub fn set_status(&mut self, status: ComposerStatus, cx: &mut Context<Self>) {
        if self.status != status {
            self.status = status;
            cx.notify();
        }
    }

    /// The server that tidies dictations ("Tidy with Claude").
    pub fn set_backend(&mut self, backend: Option<Backend>) {
        self.backend = backend;
    }

    /// What Claude gets as context when tidying (the chat: its last reply).
    pub fn set_tidy_context(&mut self, f: impl Fn(&App) -> String + 'static) {
        self.tidy_context = Some(Rc::new(f));
    }

    /// Extra buttons in the action row, before Send (the chat's Stop).
    pub fn set_trailing(
        &mut self,
        f: impl Fn(&mut Window, &mut App) -> Option<AnyElement> + 'static,
    ) {
        self.trailing = Some(Rc::new(f));
    }

    pub(super) fn tidy_context(&self, cx: &App) -> String {
        self.tidy_context
            .as_ref()
            .map(|f| f(cx))
            .unwrap_or_default()
    }

    /// The textarea, created on first use.
    pub fn ensure_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(i) = &self.input {
            return i.clone();
        }
        let o = &self.options;
        let (placeholder, submit, min, max) = (
            o.placeholder.clone(),
            o.submit_on_enter,
            o.min_rows,
            o.max_rows,
        );
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder)
                .submit_on_enter(submit)
                .auto_grow(min, max)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift, .. } => {
                    if this.options.submit_on_enter
                        && logic::enter_action(
                            *shift,
                            this.has_content(cx),
                            this.status.enabled,
                            this.status.busy,
                        ) == EnterAction::Send
                    {
                        this.submit(window, cx);
                    }
                }
                InputEvent::Change => {
                    cx.emit(ComposerEvent::Changed);
                    cx.notify();
                }
                _ => {}
            },
        );
        self._subs.push(sub);
        // The last cloud dictation follows the edits (its Clean up button).
        let edits = cx.subscribe(&input, |this, _, ev: &InputEditsEvent, cx| {
            let Some(d) = this.voice.dictated.as_mut() else {
                return;
            };
            for (e, after) in ev.edits() {
                if !d.on_edit(e.start_byte, e.old_end_byte, e.new_end_byte, || {
                    after.to_string()
                }) {
                    this.voice.dictated = None;
                    cx.notify();
                    break;
                }
            }
        });
        self._subs.push(edits);
        self.input = Some(input.clone());
        input
    }

    /// The text as typed.
    pub fn draft(&self, cx: &App) -> String {
        self.input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default()
    }

    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// Something to send: text or attachments.
    pub fn has_content(&self, cx: &App) -> bool {
        logic::message_text(&self.draft(cx)).is_some() || !self.attachments.is_empty()
    }

    /// Focus the textarea the next time the composer is drawn.
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Replace the draft (the cursor goes to its end).
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.ensure_input(window, cx);
        input.update(cx, |i, cx| {
            i.set_value(text.to_string(), window, cx);
            i.set_selected_range(text.len()..text.len(), cx);
        });
        self.voice.dictated = None;
        cx.notify();
    }

    /// Enter or Send: emit [`ComposerEvent::Submit`] when there is
    /// something to send. While Claude tidies a dictation it waits for the
    /// clean text, then submits.
    pub fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.status.busy {
            return;
        }
        if matches!(self.voice.state, VoiceState::Tidying { .. }) {
            self.voice.send_after_tidy = true;
            cx.notify();
            return;
        }
        let raw = self.draft(cx);
        let text = logic::message_text(&raw);
        if text.is_none() && self.attachments.is_empty() {
            return;
        }
        cx.emit(ComposerEvent::Submit {
            text,
            raw,
            attachments: self.attachments.clone(),
        });
        // Sent: the Clean up button goes.
        self.voice.dictated = None;
        cx.notify();
    }

    /// After a submit went through: clear the draft if it is still `raw`
    /// (not what was typed since) and drop the attachments `sent`.
    pub fn clear_submitted(
        &mut self,
        raw: &str,
        sent: &[u64],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft(cx) == raw
            && let Some(i) = &self.input
        {
            i.update(cx, |i, cx| i.set_value("", window, cx));
        }
        // Sent: nothing left to clean up.
        self.voice.dictated = None;
        self.attachments.retain(|a| !sent.contains(&a.id));
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    /// Empty the composer (text and attachments).
    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(i) = &self.input {
            i.update(cx, |i, cx| i.set_value("", window, cx));
        }
        self.voice.dictated = None;
        self.attachments.clear();
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    /// Insert a snippet (a file reference, code) at the cursor on lines of
    /// its own, and focus the textarea.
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

    pub(super) fn error(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::Error(msg.into()));
    }

    // ---- attachments -------------------------------------------------------

    /// Add `bytes` named `name` (validated).
    pub fn add_attachment(&mut self, name: String, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if let Err(e) = attach::check_count(self.attachments.len()) {
            self.error(e.to_string(), cx);
            return;
        }
        let plan = match attach::plan(&name, &bytes) {
            Ok(p) => p,
            Err(e) => {
                self.error(e.to_string(), cx);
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
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    pub fn remove_attachment(&mut self, id: u64, cx: &mut Context<Self>) {
        self.attachments.retain(|a| a.id != id);
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    /// Read files from disk (dialog, drop) on a background thread, then
    /// attach them.
    pub fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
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
                        Ok(m) if m.len() > attach::MAX_ATTACHMENT as u64 => Err(format!(
                            "{name} is too large ({}; the limit is {} MB)",
                            crate::logic::files::size_label(m.len()),
                            attach::MAX_ATTACHMENT >> 20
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
                        Err(e) => this.error(e, cx),
                    }
                }
            });
        })
        .detach();
    }

    /// The 📎 button: the native file dialog.
    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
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
                        this.update(cx, |this, cx| this.error(format!("File dialog: {e:#}"), cx));
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
        })
        .detach();
    }

    // ---- sketch -------------------------------------------------------------

    /// The 🎨 button: open the sketch pad over the window.
    pub fn open_sketch(&mut self, cx: &mut Context<Self>) {
        if self.sketch.is_some() {
            return;
        }
        let scene = std::mem::take(&mut self.sketch_draft);
        let pad = cx.new(|cx| SketchPad::new(scene, cx));
        let sub = cx.subscribe(&pad, |this, _, ev: &SketchEvent, cx| match ev {
            SketchEvent::Attach(png) => {
                this.sketch = None;
                this.sketches += 1;
                let name = format!("sketch-{}.png", this.sketches);
                this.add_attachment(name, png.clone(), cx);
            }
            SketchEvent::Cancel(scene) => {
                this.sketch = None;
                this.sketch_draft = scene.clone();
                this.focus_pending = true;
                cx.notify();
            }
            SketchEvent::Error(e) => this.error(e.clone(), cx),
        });
        self.sketch = Some((pad, sub));
        cx.notify();
    }

    /// Open the pad on `scene` (screenshots).
    #[doc(hidden)]
    pub fn preview_sketch(&mut self, scene: Scene, cx: &mut Context<Self>) {
        self.sketch_draft = scene;
        self.open_sketch(cx);
    }

    pub fn sketch_open(&self) -> bool {
        self.sketch.is_some()
    }

    /// Files dropped (on the composer, or on its owner's area).
    pub fn on_drop_paths(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.attach_paths(paths.paths().to_vec(), cx);
    }

    /// The clipboard on paste: images (and copied files) become
    /// attachments. Returns true when it handled the paste.
    pub fn on_paste(&mut self, item: &gpui::ClipboardItem, cx: &mut Context<Self>) -> bool {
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
                            None => this.error("Can't read the pasted image.", cx),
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

    // ---- drawing -----------------------------------------------------------

    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let mut row = h_flex()
            .id("chat-attachments")
            .gap_2()
            .flex_wrap()
            .px_3()
            .pt_3();
        for a in &self.attachments {
            let id = a.id;
            let remove = div()
                .id(("attach-remove", id as usize))
                .absolute()
                .top(px(-6.))
                .right(px(-6.))
                .size(px(18.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.foreground.opacity(0.85))
                .text_color(theme.background)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(id, cx)))
                .child(Icon::new(IconName::Close).size(px(11.)));
            let note = match a.plan {
                Plan::Upload { image: true } => Some("sent as a file (over 5 MB)"),
                _ => None,
            };
            let chip: AnyElement = match a.is_image {
                true => div()
                    .id(("attach-thumb", id as usize))
                    .relative()
                    .size(px(64.))
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(
                        div().size_full().rounded_lg().overflow_hidden().children(
                            a.thumb
                                .clone()
                                .map(|t| img(t).size_full().object_fit(gpui::ObjectFit::Cover)),
                        ),
                    )
                    .when_some(note, |el, n| {
                        el.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(n).build(window, cx)
                        })
                    })
                    .child(remove)
                    .into_any_element(),
                false => div()
                    .relative()
                    .child(file_chip(&a.name, theme.background, theme.border, cx))
                    .child(remove)
                    .into_any_element(),
            };
            row = row.child(chip);
        }
        Some(row.into_any_element())
    }

    fn render_mic(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mic: AnyElement = match &self.voice.state {
            VoiceState::Recording { .. } => {
                let bars = voice::meter_bars(self.voice.level(), 5);
                let secs = self.voice.elapsed().map_or(0, |d| d.as_secs());
                h_flex()
                    .id("mic")
                    .h(px(30.))
                    .px_2p5()
                    .gap_2()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(theme.danger.opacity(0.16))
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .text_color(theme.danger)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_voice(window, cx)))
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new("Stop and transcribe")
                            .build(window, cx)
                    })
                    .child(div().size(px(8.)).rounded_sm().bg(theme.danger))
                    .child(h_flex().h(px(16.)).gap(px(2.)).items_center().children(
                        bars.into_iter().map(|b| {
                            div()
                                .w(px(3.))
                                .h(px(16. * b))
                                .rounded_full()
                                .bg(theme.danger)
                        }),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .child(voice::elapsed_label(secs)),
                    )
                    .into_any_element()
            }
            state if state.busy() => Button::new("mic")
                .ghost()
                .small()
                .loading(true)
                .icon(Lucide::Mic)
                .tooltip(match state {
                    VoiceState::Starting { .. } => "Opening the microphone\u{2026}",
                    VoiceState::Stopping { .. } => "Finishing the recording\u{2026}",
                    VoiceState::Downloading { .. } => "Downloading the speech model\u{2026}",
                    _ => "Transcribing\u{2026} (Esc cancels)",
                })
                .into_any_element(),
            _ => Button::new("mic")
                .ghost()
                .small()
                .icon(Lucide::Mic)
                .tooltip(format!(
                    "Voice input{}",
                    crate::commands::hint(crate::logic::keymap::Command::ToggleVoice, cx)
                ))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_voice(window, cx)))
                .into_any_element(),
        };
        h_flex()
            .gap_0()
            .child(mic)
            .child(
                Button::new("mic-settings")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronUp)
                    .tooltip("Voice settings")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::commands::VoiceSettings), cx)
                    }),
            )
            .into_any_element()
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn_at = Instant::now();
        self.flush_ghost_clear(window, cx);
        let input = self.ensure_input(window, cx);
        if std::mem::take(&mut self.focus_pending) {
            input.update(cx, |i, cx| i.focus(window, cx));
        }
        let weak = cx.entity().downgrade();
        let enabled = self.status.enabled;
        let has_content = self.has_content(cx);
        let buttons =
            logic::composer_buttons(self.status.running, has_content, enabled, self.status.busy);
        let attachments = self.render_attachments(cx);
        let mic = self.options.mic.then(|| self.render_mic(cx));
        let voice_prompt = self.render_voice_prompt(cx);
        let trailing = self.trailing.clone().and_then(|f| f(window, cx));
        let theme = cx.theme();
        let textarea = Textarea::new(&input)
            .appearance(false)
            .disabled(!enabled)
            // Live dictation writes here meanwhile.
            .readonly(self.voice.state.live_active())
            .on_paste(move |item, _, cx| {
                weak.update(cx, |this, cx| this.on_paste(item, cx))
                    .unwrap_or(false)
            });
        let actions = h_flex()
            .w_full()
            .px_2()
            .pb_2()
            .gap_1()
            .when(self.options.attach_button, |el| {
                el.child(
                    Button::new("attach")
                        .ghost()
                        .small()
                        .icon(Lucide::Paperclip)
                        .tooltip("Attach files")
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                )
            })
            .when(self.options.sketch_button, |el| {
                el.child(
                    Button::new("sketch")
                        .ghost()
                        .small()
                        .icon(Lucide::Palette)
                        .tooltip("Sketch something (shapes, arrows, text)")
                        .disabled(!enabled)
                        .on_click(cx.listener(|this, _, _, cx| this.open_sketch(cx))),
                )
            })
            .children(mic)
            .child(div().flex_1())
            .children(trailing)
            .when(self.options.send_button && buttons.send, |el| {
                el.child(
                    Button::new("send")
                        .primary()
                        .small()
                        .rounded(px(999.))
                        .icon(IconName::ArrowUp)
                        .loading(self.status.busy)
                        .disabled(!buttons.send_enabled)
                        .tooltip(if buttons.stop {
                            "Queue this message for after the current turn"
                        } else {
                            "Send (Enter)"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
            });
        let hint = self.status.hint.clone().map(|hint| {
            div()
                .text_center()
                .text_xs()
                .text_color(if enabled {
                    theme.muted_foreground.opacity(0.8)
                } else {
                    theme.warning
                })
                .child(hint)
                .into_any_element()
        });
        v_flex()
            .key_context("Composer")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &ToggleVoice, window, cx| this.toggle_voice(window, cx)),
            )
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.voice_active() {
                    this.cancel_voice(cx);
                    cx.stop_propagation();
                }
            }))
            .when(self.options.accept_drops, |el| {
                el.drag_over::<ExternalPaths>(|style, _, _, cx| {
                    style.bg(cx.theme().info.opacity(0.06))
                })
                .on_drop(
                    cx.listener(|this, paths: &ExternalPaths, _, cx| this.on_drop_paths(paths, cx)),
                )
            })
            .relative()
            .w_full()
            .gap_1p5()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(20.))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .when(!enabled, |el| el.opacity(0.7))
                    .children(attachments)
                    .child(div().px_2().pt_1p5().child(textarea))
                    .child(actions),
            )
            .children(voice_prompt.or(hint))
            .children(self.sketch.as_ref().map(|(pad, _)| {
                // Over the whole window, whatever box the composer sits in.
                deferred(
                    anchored()
                        .position(point(px(0.), px(0.)))
                        .child(pad.clone()),
                )
                .with_priority(10)
            }))
    }
}
