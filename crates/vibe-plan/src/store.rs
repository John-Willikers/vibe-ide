//! Files and locking (see the crate docs).

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use vibe_proto::{DraftSize, InboxIdea, IssueDraft, IssueList, PlanState, Spike, SpikeStatus};

use crate::{PlanError, Result};

const INBOX_FILE: &str = "inbox.json";
const ISSUES_FILE: &str = "issues.json";
const PLAN_FILE: &str = "plan.json";
const LOCK_FILE: &str = ".lock";
const THREADS_DIR: &str = "threads";
const SPIKES_DIR: &str = "spikes";
/// Longest inbox idea kept (bytes).
pub const MAX_IDEA: usize = 2000;

/// Unix seconds now.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `<state>/plans`.
#[derive(Debug, Clone)]
pub struct PlanStore {
    root: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct InboxFile {
    #[serde(default)]
    ideas: Vec<InboxIdea>,
}

impl PlanStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/<project_id>`.
    pub fn project_dir(&self, project_id: &str) -> Result<PathBuf> {
        check_name(project_id)?;
        Ok(self.root.join(project_id))
    }

    /// A thread's folder (not created).
    pub fn thread_dir(&self, project_id: &str, thread_id: &str) -> Result<PathBuf> {
        check_name(thread_id)?;
        Ok(self
            .project_dir(project_id)?
            .join(THREADS_DIR)
            .join(thread_id))
    }

    /// A thread's store.
    pub fn thread(&self, project_id: &str, thread_id: &str) -> Result<ThreadStore> {
        Ok(ThreadStore {
            dir: self.thread_dir(project_id, thread_id)?,
            project_id: project_id.to_string(),
            thread_id: thread_id.to_string(),
        })
    }

    /// Ideas not yet picked up by a thread, oldest first.
    pub fn inbox(&self, project_id: &str) -> Result<Vec<InboxIdea>> {
        let dir = self.project_dir(project_id)?;
        let file: InboxFile = read_json(&dir.join(INBOX_FILE))?.unwrap_or_default();
        Ok(open_ideas(file.ideas))
    }

    /// Add an idea; returns the open ideas.
    pub fn add_idea(&self, project_id: &str, text: &str) -> Result<Vec<InboxIdea>> {
        let text = text.trim();
        if text.is_empty() {
            return Err(PlanError::Invalid("the idea is empty".into()));
        }
        let text = truncate(text, MAX_IDEA);
        self.edit_inbox(project_id, |ideas| {
            ideas.push(InboxIdea {
                id: new_id(),
                text,
                created_at: now(),
                thread_id: None,
            });
            Ok(())
        })
    }

    /// Remove an idea; returns the open ideas.
    pub fn delete_idea(&self, project_id: &str, idea_id: &str) -> Result<Vec<InboxIdea>> {
        self.edit_inbox(project_id, |ideas| {
            let before = ideas.len();
            ideas.retain(|i| i.id != idea_id);
            if ideas.len() == before {
                return Err(PlanError::NoIdea(idea_id.to_string()));
            }
            Ok(())
        })
    }

    /// Mark an idea as picked up by `thread_id`; returns it.
    pub fn link_idea(&self, project_id: &str, idea_id: &str, thread_id: &str) -> Result<InboxIdea> {
        let mut found = None;
        self.edit_inbox(project_id, |ideas| {
            let idea = ideas
                .iter_mut()
                .find(|i| i.id == idea_id)
                .ok_or_else(|| PlanError::NoIdea(idea_id.to_string()))?;
            idea.thread_id = Some(thread_id.to_string());
            found = Some(idea.clone());
            Ok(())
        })?;
        found.ok_or_else(|| PlanError::NoIdea(idea_id.to_string()))
    }

    fn edit_inbox(
        &self,
        project_id: &str,
        f: impl FnOnce(&mut Vec<InboxIdea>) -> Result<()>,
    ) -> Result<Vec<InboxIdea>> {
        let dir = self.project_dir(project_id)?;
        fs::create_dir_all(&dir)?;
        let _lock = Lock::take(&dir)?;
        let path = dir.join(INBOX_FILE);
        let mut file: InboxFile = read_json(&path)?.unwrap_or_default();
        f(&mut file.ideas)?;
        write_json(&path, &file)?;
        Ok(open_ideas(file.ideas))
    }

    /// The cached Issues list, if any.
    pub fn issues(&self, project_id: &str) -> Result<Option<IssueList>> {
        let dir = self.project_dir(project_id)?;
        read_json(&dir.join(ISSUES_FILE))
    }

    pub fn save_issues(&self, list: &IssueList) -> Result<()> {
        let dir = self.project_dir(&list.project_id)?;
        fs::create_dir_all(&dir)?;
        let _lock = Lock::take(&dir)?;
        write_json(&dir.join(ISSUES_FILE), list)
    }

    /// Thread ids with a folder under the project.
    pub fn thread_ids(&self, project_id: &str) -> Result<Vec<String>> {
        let dir = self.project_dir(project_id)?.join(THREADS_DIR);
        let mut out = Vec::new();
        match fs::read_dir(&dir) {
            Ok(entries) => {
                for e in entries.flatten() {
                    if e.path().is_dir()
                        && let Some(name) = e.file_name().to_str()
                    {
                        out.push(name.to_string());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        out.sort();
        Ok(out)
    }
}

/// One Plan thread's folder.
#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
    project_id: String,
    thread_id: String,
}

/// `plan.json`: what [`PlanState`] is made of, plus id counters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanFile {
    #[serde(default)]
    pub drafts: Vec<IssueDraft>,
    #[serde(default)]
    pub spikes: Vec<Spike>,
    #[serde(default)]
    pub publishing: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub next_draft: u32,
    #[serde(default)]
    pub next_spike: u32,
    /// Drafts whose issue lists its children as a task list, because
    /// GitHub refused to link them as sub-issues: every later rewrite of
    /// that issue keeps (and updates) the list.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sub_issue_lists: BTreeSet<String>,
}

impl ThreadStore {
    /// A thread folder given directly (the tool server gets it as an
    /// argument): `.../<project_id>/threads/<thread_id>`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir: PathBuf = dir.into();
        let name = |p: Option<&Path>| {
            p.and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    PlanError::Invalid(format!("not a thread folder: {}", dir.display()))
                })
        };
        let thread_id = name(Some(&dir))?;
        let project_id = name(dir.parent().and_then(Path::parent))?;
        Ok(Self {
            dir,
            project_id,
            thread_id,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Where a spike's kept files go (created).
    pub fn spike_dir(&self, spike_id: &str) -> Result<PathBuf> {
        check_name(spike_id)?;
        let dir = self.dir.join(SPIKES_DIR).join(spike_id);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn exists(&self) -> bool {
        self.dir.join(PLAN_FILE).exists()
    }

    /// The thread's file (empty if it doesn't exist yet).
    pub fn load(&self) -> Result<PlanFile> {
        Ok(read_json(&self.dir.join(PLAN_FILE))?.unwrap_or_default())
    }

    pub fn state(&self) -> Result<PlanState> {
        Ok(self.to_state(&self.load()?))
    }

    pub fn to_state(&self, file: &PlanFile) -> PlanState {
        PlanState {
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            drafts: file.drafts.clone(),
            spikes: file.spikes.clone(),
            publishing: file.publishing,
            error: file.error.clone(),
            rev: file.rev,
        }
    }

    /// Lock, load, apply `f`, bump `rev` and save (only if `f` succeeds).
    /// Returns `f`'s result and the new state.
    pub fn update<R>(&self, f: impl FnOnce(&mut PlanFile) -> Result<R>) -> Result<(R, PlanState)> {
        fs::create_dir_all(&self.dir)?;
        let _lock = Lock::take(&self.dir)?;
        let path = self.dir.join(PLAN_FILE);
        let mut file: PlanFile = read_json(&path)?.unwrap_or_default();
        let r = f(&mut file)?;
        file.rev += 1;
        write_json(&path, &file)?;
        Ok((r, self.to_state(&file)))
    }

    /// Remove the thread's folder (drafts, spikes and kept files).
    pub fn delete(&self) -> Result<()> {
        match fs::remove_dir_all(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

impl PlanFile {
    pub fn draft(&self, id: &str) -> Option<&IssueDraft> {
        self.drafts.iter().find(|d| d.id == id)
    }

    pub fn draft_mut(&mut self, id: &str) -> Option<&mut IssueDraft> {
        self.drafts.iter_mut().find(|d| d.id == id)
    }

    pub fn spike_mut(&mut self, id: &str) -> Result<&mut Spike> {
        self.spikes
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| PlanError::NoSpike(id.to_string()))
    }

    /// Create (empty or unknown `id`) or replace a draft's content. The
    /// stored `issue_number`/`issue_url` are kept; a published draft whose
    /// content changes becomes `dirty`. Returns the draft's id.
    pub fn upsert_draft(&mut self, mut draft: IssueDraft) -> Result<String> {
        draft.title = draft.title.trim().to_string();
        if draft.title.is_empty() {
            return Err(PlanError::Invalid("a draft needs a title".into()));
        }
        draft.labels.retain(|l| !l.trim().is_empty());
        draft.labels.dedup();
        draft.updated_at = now();
        let id = if draft.id.trim().is_empty() || self.draft(&draft.id).is_none() {
            self.next_draft += 1;
            let mut n = self.next_draft;
            while self.draft(&format!("d{n}")).is_some() {
                n += 1;
            }
            self.next_draft = n;
            format!("d{n}")
        } else {
            draft.id.clone()
        };
        draft.id = id.clone();
        if let Some(parent) = &draft.parent {
            if parent == &id {
                return Err(PlanError::Invalid("a draft can't be its own parent".into()));
            }
            if self.draft(parent).is_none() {
                return Err(PlanError::NoDraft(parent.clone()));
            }
            // No cycles: walk up from the parent.
            let mut at = Some(parent.clone());
            let mut steps = 0;
            while let Some(p) = at {
                if p == id || steps > self.drafts.len() {
                    return Err(PlanError::Invalid("that parent makes a loop".into()));
                }
                at = self.draft(&p).and_then(|d| d.parent.clone());
                steps += 1;
            }
        }
        draft.blocked_by.retain(|b| b != &id);
        match self.draft_mut(&id) {
            Some(old) => {
                draft.issue_number = old.issue_number;
                draft.issue_url = old.issue_url.clone();
                draft.dirty =
                    old.issue_number.is_some() && (old.dirty || content_differs(old, &draft));
                *old = draft;
            }
            None => {
                draft.issue_number = None;
                draft.issue_url = None;
                draft.dirty = false;
                self.drafts.push(draft);
            }
        }
        Ok(id)
    }

    /// Delete a draft: its children become top-level, and it is dropped
    /// from every `blocked_by`.
    pub fn remove_draft(&mut self, id: &str) -> Result<IssueDraft> {
        let pos = self
            .drafts
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| PlanError::NoDraft(id.to_string()))?;
        let removed = self.drafts.remove(pos);
        for d in &mut self.drafts {
            if d.parent.as_deref() == Some(id) {
                d.parent = None;
            }
            d.blocked_by.retain(|b| b != id);
        }
        Ok(removed)
    }

    /// The planner proposes a spike; returns its id.
    pub fn propose_spike(
        &mut self,
        goal: &str,
        plan: &str,
        draft_id: Option<String>,
        time_limit_minutes: u32,
    ) -> Result<String> {
        if goal.trim().is_empty() {
            return Err(PlanError::Invalid("a spike needs a goal".into()));
        }
        if let Some(d) = &draft_id
            && self.draft(d).is_none()
        {
            return Err(PlanError::NoDraft(d.clone()));
        }
        self.next_spike += 1;
        let id = format!("s{}", self.next_spike);
        self.spikes.push(Spike {
            id: id.clone(),
            goal: goal.trim().to_string(),
            plan: plan.trim().to_string(),
            draft_id,
            time_limit_minutes: time_limit_minutes.clamp(5, 240),
            status: SpikeStatus::Proposed,
            session_id: None,
            branch: None,
            findings: None,
            files: Vec::new(),
            created_at: now(),
        });
        Ok(id)
    }

    /// Children of `id` (or the top level for `None`), in order.
    pub fn children(&self, id: Option<&str>) -> Vec<&IssueDraft> {
        let mut v: Vec<&IssueDraft> = self
            .drafts
            .iter()
            .filter(|d| d.parent.as_deref() == id)
            .collect();
        v.sort_by_key(|d| (d.order, d.id.clone()));
        v
    }
}

/// A fresh draft with only a title (for callers building one up).
pub fn blank_draft(title: &str, size: DraftSize) -> IssueDraft {
    IssueDraft {
        id: String::new(),
        parent: None,
        size,
        title: title.to_string(),
        body: String::new(),
        labels: Vec::new(),
        blocked_by: Vec::new(),
        order: 0,
        issue_number: None,
        issue_url: None,
        dirty: false,
        updated_at: 0,
    }
}

fn content_differs(a: &IssueDraft, b: &IssueDraft) -> bool {
    a.title != b.title
        || a.body != b.body
        || a.labels != b.labels
        || a.parent != b.parent
        || a.blocked_by != b.blocked_by
        || a.size != b.size
}

fn open_ideas(ideas: Vec<InboxIdea>) -> Vec<InboxIdea> {
    ideas
        .into_iter()
        .filter(|i| i.thread_id.is_none())
        .collect()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()[..8].to_string()
}

/// Ids become folder names: no separators, no dots-only names.
fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if ok {
        Ok(())
    } else {
        Err(PlanError::Invalid(format!("bad id {name:?}")))
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| PlanError::Corrupt {
                path: path.display().to_string(),
                message: e.to_string(),
            }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| PlanError::Corrupt {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// An exclusive `flock` on `<dir>/.lock`, released on drop.
struct Lock {
    _file: File,
}

impl Lock {
    fn take(dir: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                // SAFETY: flock on a file descriptor we own.
                let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if r == 0 {
                    break;
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
            }
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(id: &str, title: &str) -> IssueDraft {
        IssueDraft {
            id: id.into(),
            ..blank_draft(title, DraftSize::Feature)
        }
    }

    #[test]
    fn inbox_add_link_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let store = PlanStore::new(tmp.path());
        assert!(store.inbox("p").unwrap().is_empty());
        let ideas = store.add_idea("p", "  dark mode  ").unwrap();
        assert_eq!(ideas.len(), 1);
        assert_eq!(ideas[0].text, "dark mode");
        let id = ideas[0].id.clone();
        store.add_idea("p", "voice notes").unwrap();
        let linked = store.link_idea("p", &id, "thread-1").unwrap();
        assert_eq!(linked.thread_id.as_deref(), Some("thread-1"));
        let open = store.inbox("p").unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].text, "voice notes");
        store.delete_idea("p", &open[0].id).unwrap();
        assert!(store.inbox("p").unwrap().is_empty());
        assert!(store.add_idea("p", "   ").is_err());
        assert!(matches!(
            store.delete_idea("p", "nope"),
            Err(PlanError::NoIdea(_))
        ));
    }

    #[test]
    fn bad_ids_are_refused() {
        let store = PlanStore::new("/tmp/x");
        assert!(store.thread_dir("p", "../etc").is_err());
        assert!(store.thread_dir("..", "t").is_err());
        assert!(store.thread_dir("p", "a/b").is_err());
    }

    #[test]
    fn drafts_get_ids_and_dirty_after_publish() {
        let tmp = tempfile::tempdir().unwrap();
        let t = PlanStore::new(tmp.path()).thread("p", "t1").unwrap();
        let (id, state) = t.update(|f| f.upsert_draft(draft("", "Epic"))).unwrap();
        assert_eq!(id, "d1");
        assert_eq!(state.rev, 1);
        assert_eq!(state.thread_id, "t1");
        assert_eq!(state.project_id, "p");
        let (child, _) = t
            .update(|f| {
                f.upsert_draft(IssueDraft {
                    parent: Some("d1".into()),
                    ..draft("", "Child")
                })
            })
            .unwrap();
        assert_eq!(child, "d2");
        // Published, then edited: dirty. The issue number survives edits.
        t.update(|f| {
            let d = f.draft_mut("d1").unwrap();
            d.issue_number = Some(7);
            Ok(())
        })
        .unwrap();
        let (_, state) = t
            .update(|f| {
                f.upsert_draft(IssueDraft {
                    body: "new".into(),
                    ..draft("d1", "Epic")
                })
            })
            .unwrap();
        let d1 = &state.drafts[0];
        assert_eq!(d1.issue_number, Some(7));
        assert!(d1.dirty);
        // Unpublished edits are never dirty.
        let (_, state) = t
            .update(|f| {
                f.upsert_draft(IssueDraft {
                    parent: Some("d1".into()),
                    body: "x".into(),
                    ..draft("d2", "Child")
                })
            })
            .unwrap();
        assert!(!state.drafts[1].dirty);
        // ThreadStore::open finds the ids from the path.
        let again = ThreadStore::open(t.dir()).unwrap();
        assert_eq!(again.thread_id(), "t1");
        assert_eq!(again.project_id(), "p");
        assert_eq!(again.state().unwrap().drafts.len(), 2);
    }

    #[test]
    fn parents_must_exist_and_not_loop() {
        let mut f = PlanFile::default();
        f.upsert_draft(draft("", "A")).unwrap();
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            ..draft("", "B")
        })
        .unwrap();
        let looped = f.upsert_draft(IssueDraft {
            parent: Some("d2".into()),
            ..draft("d1", "A")
        });
        assert!(looped.is_err());
        assert!(
            f.upsert_draft(IssueDraft {
                parent: Some("d9".into()),
                ..draft("", "C")
            })
            .is_err()
        );
        assert!(f.upsert_draft(draft("", "  ")).is_err());
    }

    #[test]
    fn removing_a_draft_reparents_and_unblocks() {
        let mut f = PlanFile::default();
        f.upsert_draft(draft("", "Epic")).unwrap();
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            ..draft("", "A")
        })
        .unwrap();
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            blocked_by: vec!["d2".into(), "#4".into()],
            ..draft("", "B")
        })
        .unwrap();
        f.remove_draft("d2").unwrap();
        let b = f.draft("d3").unwrap();
        assert_eq!(b.blocked_by, vec!["#4".to_string()]);
        f.remove_draft("d1").unwrap();
        assert_eq!(f.draft("d3").unwrap().parent, None);
        // Ids aren't reused.
        let id = f.upsert_draft(draft("", "C")).unwrap();
        assert_eq!(id, "d4");
    }

    #[test]
    fn spikes() {
        let mut f = PlanFile::default();
        let id = f
            .propose_spike("dump the API", "stub plugin", None, 1)
            .unwrap();
        assert_eq!(id, "s1");
        assert_eq!(f.spikes[0].time_limit_minutes, 5);
        assert_eq!(f.spikes[0].status, SpikeStatus::Proposed);
        assert!(f.propose_spike("x", "y", Some("d1".into()), 30).is_err());
        f.spike_mut("s1").unwrap().status = SpikeStatus::Running;
        assert!(f.spike_mut("s2").is_err());
    }
}
