//! What the app's commands (palette, key bindings) do in a workspace, and
//! the file finder's index of the current scope ([`FileCrawl`]).

use std::time::{Duration, Instant};

use gpui::{Context, Window};
use vibe_proto::{ClientMsg, FileScope, ServerMsg, ViewMode};

use crate::app_settings;
use crate::logic::crawl::{self, FileCrawl};
use crate::logic::{self, sessions as session_logic};
use crate::settings::DiffLayout;

use super::center::Center;
use super::{SessionAction, Workspace};

/// A finished index is reused for this long.
const INDEX_FRESH: Duration = Duration::from_secs(20);

/// A session for the "Go to session…" picker.
#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub id: String,
    pub label: String,
    pub branch: String,
    pub status: String,
    pub selected: bool,
}

/// The file finder's view of the index.
#[derive(Debug, Clone, Default)]
pub struct FileIndex {
    pub files: Vec<String>,
    pub done: bool,
    pub truncated: bool,
}

pub(super) struct ScopeCrawl {
    crawl: FileCrawl,
    started: Instant,
    generation: u64,
    /// The file finder closed: no new requests until it opens again.
    paused: bool,
}

impl Workspace {
    pub fn toggle_explorer(&mut self, cx: &mut Context<Self>) {
        self.explorer_visible = !self.explorer_visible;
        cx.notify();
    }

    pub fn has_session(&self) -> bool {
        self.selected.is_some()
    }

    /// Sessions whose agent is working on a turn right now.
    pub fn working_sessions(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.status == vibe_proto::SessionStatus::Working)
            .count()
    }

    /// An editor tab is in front (Save, Send selection).
    pub fn has_open_file(&self) -> bool {
        self.active_file().is_some()
    }

    /// "New file…" / "New folder…": in the open file's folder, else the
    /// root of the explorer's scope.
    pub fn new_entry(&mut self, dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        let parent = self
            .active_file()
            .filter(|f| f.key.scope == scope)
            .map(|f| crate::logic::editor::parent_dir(&f.key.path).to_string())
            .unwrap_or_default();
        self.explorer_visible = true;
        self.start_new(parent, dir, window, cx);
    }

    /// The explorer on the main checkout (`master`), or back to following
    /// the selected session.
    pub fn explorer_show_master(&mut self, master: bool, cx: &mut Context<Self>) {
        self.explorer_visible = true;
        let pin = master.then(|| FileScope::Project {
            project_id: self.project.id.clone(),
        });
        self.set_explorer_scope(pin, cx);
    }

    /// New session with defaults, or the options dialog.
    pub fn new_session(&mut self, with_options: bool, window: &mut Window, cx: &mut Context<Self>) {
        if with_options {
            self.open_new_session_dialog(window, cx);
        } else {
            self.create_session(None, None, None, None, None, cx);
        }
    }

    /// A new session with defaults and `prompt` as its first message (in
    /// the chat view then): `--new-session`, Jarvis.
    pub fn start_session(&mut self, prompt: Option<String>, cx: &mut Context<Self>) {
        let chat = prompt.as_ref().map(|_| true);
        self.create_session(None, None, prompt, chat, None, cx);
    }

    /// Console or Chat for the selected session (`None`: the other one).
    pub fn switch_view(&mut self, to: Option<ViewMode>, cx: &mut Context<Self>) {
        self.toggle_selected_view(to, cx);
    }

    /// Back to the selected session's terminal (or chat) and focus it.
    pub fn focus_session(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.center, Center::Session) {
            self.center = Center::Session;
        }
        self.refocus_terminal(cx);
        cx.notify();
    }

    pub fn go_to_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.sessions.iter().any(|s| s.id == id) {
            self.select_session(id, cx);
        }
    }

    pub fn session_entries(&self) -> Vec<SessionEntry> {
        self.sessions
            .iter()
            .map(|s| SessionEntry {
                id: s.id.clone(),
                label: self.numbers.label(s),
                branch: s.branch.clone(),
                status: session_logic::status_label(&s.status).to_string(),
                selected: self.selected.as_deref() == Some(s.id.as_str()),
            })
            .collect()
    }

    /// Split ⇄ unified: the open diff switches; the setting follows.
    pub fn toggle_diff_layout(&mut self, cx: &mut Context<Self>) {
        let next = match app_settings::get(cx).diff_layout {
            DiffLayout::Split => DiffLayout::Unified,
            DiffLayout::Unified => DiffLayout::Split,
        };
        if let Center::Diff(v) = &self.center {
            v.update(cx, |v, cx| v.set_layout(next, cx));
        } else {
            app_settings::change(cx, |s| s.diff_layout = next);
        }
        cx.notify();
    }

    /// "Merge…" for the selected session, when it has changes.
    pub fn open_merge(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(s) = self.selected_session() else {
            return Err("No session selected.".into());
        };
        if self.backend.is_none() {
            return Err("Not connected to vibed.".into());
        }
        if !logic::merge::merge_button_enabled(s.files.len(), self.has_known_pr(&s.id)) {
            return Err("No changes to merge yet.".into());
        }
        let id = s.id.clone();
        self.open_merge_panel(id, window, cx);
        Ok(())
    }

    /// Restart / Stop / End for the selected session.
    pub fn selected_action(&mut self, what: SelectedAction, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            self.toast_later("No session selected.", cx);
            return;
        };
        match what {
            SelectedAction::Restart => self.session_action(SessionAction::Restart, id, cx),
            SelectedAction::Stop => self.session_action(SessionAction::Stop, id, cx),
            SelectedAction::End => self.open_end_dialog(id, cx),
        }
    }

    pub fn toast(&mut self, msg: impl Into<gpui::SharedString>, cx: &mut Context<Self>) {
        self.toast_later(msg, cx);
    }

    /// Open `path` of the current scope (file finder).
    pub fn open_scope_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        self.open_file(scope, path, window, cx);
    }

    /// Start indexing the current scope for the file finder (unless a
    /// fresh index exists).
    pub fn start_file_index(&mut self, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        let stale = self.crawls.get(&scope).is_none_or(|c| {
            c.generation != self.generation.current()
                || (c.crawl.done() && c.started.elapsed() > INDEX_FRESH)
        });
        if self.backend.is_none() {
            return;
        }
        if stale {
            self.crawls.insert(
                scope.clone(),
                ScopeCrawl {
                    crawl: FileCrawl::default(),
                    started: Instant::now(),
                    generation: self.generation.current(),
                    paused: false,
                },
            );
        } else if let Some(c) = self.crawls.get_mut(&scope) {
            c.paused = false;
        }
        self.pump_crawl(scope, cx);
    }

    /// The file finder closed: stop walking (listings in flight still
    /// land); [`Self::start_file_index`] resumes.
    pub fn pause_file_index(&mut self) {
        for c in self.crawls.values_mut() {
            c.paused = true;
        }
    }

    /// The current scope's file index as far as it goes.
    pub fn file_index_snapshot(&self) -> FileIndex {
        self.crawls
            .get(&self.current_scope())
            .map(|c| FileIndex {
                files: c.crawl.files().to_vec(),
                done: c.crawl.done(),
                truncated: c.crawl.truncated,
            })
            .unwrap_or(FileIndex {
                done: true,
                ..Default::default()
            })
    }

    /// Request the next folders of `scope`'s crawl.
    fn pump_crawl(&mut self, scope: FileScope, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            return;
        };
        let Some(c) = self.crawls.get_mut(&scope) else {
            return;
        };
        if c.paused {
            return;
        }
        let started = c.started;
        for dir in c.crawl.next_dirs(crawl::IN_FLIGHT) {
            let fut = b.request(ClientMsg::ListDir {
                scope: scope.clone(),
                path: dir.clone(),
            });
            let scope = scope.clone();
            cx.spawn(async move |this, cx| {
                let reply = fut.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(c) = this.crawls.get_mut(&scope) else {
                        return;
                    };
                    if c.started != started {
                        return;
                    }
                    match reply {
                        Ok(ServerMsg::DirListing { entries, .. }) => {
                            c.crawl.on_listing(&dir, &entries)
                        }
                        _ => c.crawl.on_error(&dir),
                    }
                    this.pump_crawl(scope, cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

/// A lifecycle command on the selected session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedAction {
    Restart,
    Stop,
    End,
}
