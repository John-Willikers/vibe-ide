//! Publishing drafts against a fake GitHub: ordering, `Blocked by`
//! numbers, retries without duplicates (adopting creates whose numbers
//! were lost), the sub-issue fallback and "Push changes".

use std::collections::BTreeMap;

use vibe_plan::body;
use vibe_plan::publish::{Created, IssueApi, publish};
use vibe_plan::{PlanStore, ThreadStore, blank_draft};
use vibe_proto::{DraftSize, IssueDraft};

#[derive(Debug, Clone)]
struct Issue {
    title: String,
    body: String,
    labels: Vec<String>,
    children: Vec<u64>,
    blocked_by: Vec<u64>,
}

/// GitHub in memory. Issue ids are `number * 1000`.
#[derive(Default)]
struct Fake {
    issues: BTreeMap<u64, Issue>,
    labels: Vec<String>,
    /// Every call, in order (`create <title>`, `edit #N`, `link #P #C`...).
    log: Vec<String>,
    /// Fail the create of the issue with this title (once).
    fail_create: Option<String>,
    /// Create the issue with this title, then fail as if gh timed out
    /// (once).
    lose_create: Option<String>,
    no_sub_issues: bool,
}

impl IssueApi for Fake {
    fn ensure_labels(&mut self, names: &[String]) -> Result<(), String> {
        for n in names {
            if !self.labels.contains(n) {
                self.log.push(format!("label {n}"));
                self.labels.push(n.clone());
            }
        }
        Ok(())
    }

    fn create_issue(
        &mut self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<Created, String> {
        if self.fail_create.as_deref() == Some(title) {
            self.fail_create = None;
            return Err("HTTP 502".into());
        }
        let number = self.issues.keys().last().copied().unwrap_or(10) + 1;
        self.log.push(format!("create {title}"));
        if self.lose_create.as_deref() == Some(title) {
            self.lose_create = None;
            self.issues.insert(
                number,
                Issue {
                    title: title.into(),
                    body: body.into(),
                    labels: labels.to_vec(),
                    children: Vec::new(),
                    blocked_by: Vec::new(),
                },
            );
            return Err("gh timed out".into());
        }
        self.issues.insert(
            number,
            Issue {
                title: title.into(),
                body: body.into(),
                labels: labels.to_vec(),
                children: Vec::new(),
                blocked_by: Vec::new(),
            },
        );
        Ok(Created {
            number,
            id: number * 1000,
            url: format!("https://github.com/o/r/issues/{number}"),
        })
    }

    fn edit_issue(
        &mut self,
        number: u64,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<(), String> {
        self.log.push(format!("edit #{number}"));
        let i = self.issues.get_mut(&number).ok_or("404")?;
        i.title = title.into();
        i.body = body.into();
        i.labels = labels.to_vec();
        Ok(())
    }

    fn issue_id(&mut self, number: u64) -> Result<u64, String> {
        self.issues
            .contains_key(&number)
            .then_some(number * 1000)
            .ok_or_else(|| "404".into())
    }

    fn sub_issues(&mut self, parent: u64) -> Result<Vec<u64>, String> {
        if self.no_sub_issues {
            return Err("HTTP 404".into());
        }
        Ok(self.issues.get(&parent).ok_or("404")?.children.clone())
    }

    fn add_sub_issue(&mut self, parent: u64, child_id: u64) -> Result<(), String> {
        if self.no_sub_issues {
            return Err("HTTP 404".into());
        }
        self.log
            .push(format!("link #{parent} #{}", child_id / 1000));
        self.issues
            .get_mut(&parent)
            .ok_or("404")?
            .children
            .push(child_id / 1000);
        Ok(())
    }

    fn add_blocked_by(&mut self, number: u64, blocker_id: u64) -> Result<(), String> {
        self.issues
            .get_mut(&number)
            .ok_or("404")?
            .blocked_by
            .push(blocker_id / 1000);
        Ok(())
    }

    fn marked_issues(&mut self, thread_id: &str) -> Result<Vec<(String, Created)>, String> {
        self.log.push("list".into());
        Ok(self
            .issues
            .iter()
            .filter_map(|(n, i)| {
                let (t, d) = body::parse_marker(&i.body)?;
                (t == thread_id).then(|| {
                    (
                        d,
                        Created {
                            number: *n,
                            id: n * 1000,
                            url: format!("https://github.com/o/r/issues/{n}"),
                        },
                    )
                })
            })
            .collect())
    }
}

fn draft(title: &str, size: DraftSize) -> IssueDraft {
    IssueDraft {
        body: format!("About {title}."),
        labels: vec![
            match size {
                DraftSize::Epic => "epic",
                _ => "enhancement",
            }
            .into(),
        ],
        ..blank_draft(title, size)
    }
}

/// An epic `d1` with children `d2` (mentions `#d4`), `d3` (blocked by
/// `d2`) and `d4` (blocked by `d3` and #4, mentions `#d2`), plus a
/// standalone note `d5`.
fn epic(tmp: &std::path::Path) -> ThreadStore {
    let t = PlanStore::new(tmp).thread("p", "t1").unwrap();
    t.update(|f| {
        f.upsert_draft(draft("Epic", DraftSize::Epic))?;
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            order: 0,
            body: "The GUI (#d4) reads it.".into(),
            ..draft("Store", DraftSize::Feature)
        })?;
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            order: 1,
            blocked_by: vec!["d2".into()],
            ..draft("Server", DraftSize::Feature)
        })?;
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            order: 2,
            blocked_by: vec!["d3".into(), "#4".into()],
            body: "Uses what #d2 stores.".into(),
            ..draft("GUI", DraftSize::Feature)
        })?;
        f.upsert_draft(IssueDraft {
            labels: vec!["bug".into()],
            ..draft("Typo", DraftSize::Note)
        })
    })
    .unwrap();
    t
}

fn number(t: &ThreadStore, id: &str) -> u64 {
    t.load().unwrap().draft(id).unwrap().issue_number.unwrap()
}

#[test]
fn parents_first_then_links_then_numbers() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake::default();
    let mut seen = 0;
    let report = publish(&t, &mut gh, &[], &mut |_| seen += 1).unwrap();
    assert_eq!(report.created, ["d1", "d2", "d3", "d4", "d5"]);
    assert_eq!(seen, 5, "one push per create");
    assert_eq!(
        gh.log,
        [
            "label bug",
            "label enhancement",
            "label epic",
            "list",
            "create Epic",
            "create Store",
            "create Server",
            "create GUI",
            "create Typo",
            "link #11 #12",
            "link #11 #13",
            "link #11 #14",
            // Only bodies with numbers unknown at create time.
            "edit #12",
        ]
    );
    let (epic_n, store_n, server_n, gui_n) = (
        number(&t, "d1"),
        number(&t, "d2"),
        number(&t, "d3"),
        number(&t, "d4"),
    );
    assert_eq!(gh.issues[&epic_n].children, [store_n, server_n, gui_n]);
    let gui = &gh.issues[&gui_n].body;
    assert!(
        gui.starts_with(&format!("Blocked by #{server_n}, #4\n\n")),
        "{gui}"
    );
    assert!(
        gui.contains(&format!("Uses what #{store_n} stores.")),
        "{gui}"
    );
    assert_eq!(body::parse_blocked_by(gui), [server_n, 4]);
    assert_eq!(
        body::parse_marker(gui),
        Some(("t1".to_string(), "d4".to_string()))
    );
    assert_eq!(gh.issues[&server_n].blocked_by, [store_n]);
    assert!(gh.issues[&store_n].body.contains(&format!("(#{gui_n})")));
    let state = t.state().unwrap();
    assert!(
        state
            .drafts
            .iter()
            .all(|d| !d.dirty && d.issue_url.is_some())
    );

    // Nothing left to do: a second publish changes nothing.
    gh.log.clear();
    let again = publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    assert!(again.created.is_empty() && again.edited.is_empty());
    assert!(gh.log.is_empty(), "{:?}", gh.log);
}

#[test]
fn a_retry_after_a_failure_creates_no_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake {
        fail_create: Some("Server".into()),
        ..Fake::default()
    };
    let err = publish(&t, &mut gh, &[], &mut |_| {}).unwrap_err();
    assert!(err.message.contains("Server") && err.message.contains("502"));
    assert_eq!(gh.issues.len(), 2, "epic and first child");
    let saved = t.load().unwrap();
    assert!(saved.draft("d2").unwrap().issue_number.is_some());
    assert!(saved.draft("d3").unwrap().issue_number.is_none());

    publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    assert_eq!(gh.issues.len(), 5, "no duplicates");
    let titles: Vec<&str> = gh.issues.values().map(|i| i.title.as_str()).collect();
    assert_eq!(titles, ["Epic", "Store", "Server", "GUI", "Typo"]);
    let epic_n = number(&t, "d1");
    assert_eq!(gh.issues[&epic_n].children.len(), 3, "linked once each");
}

#[test]
fn sub_issue_failure_falls_back_to_a_task_list() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake {
        no_sub_issues: true,
        ..Fake::default()
    };
    let report = publish(&t, &mut gh, &["d1".into()], &mut |_| {}).unwrap();
    assert_eq!(report.created, ["d1", "d2", "d3", "d4"], "epic + children");
    assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
    let epic = &gh.issues[&number(&t, "d1")].body;
    let list = format!(
        "## Sub-issues\n\n- [ ] #{} Store\n- [ ] #{} Server\n- [ ] #{} GUI",
        number(&t, "d2"),
        number(&t, "d3"),
        number(&t, "d4")
    );
    assert!(epic.contains(&list), "{epic}");
    assert!(
        t.load()
            .unwrap()
            .draft("d5")
            .unwrap()
            .issue_number
            .is_none()
    );
}

#[test]
fn changed_drafts_are_pushed_and_become_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake::default();
    publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    t.update(|f| {
        let mut d = f.draft("d5").unwrap().clone();
        d.title = "Typo in README".into();
        f.upsert_draft(d)
    })
    .unwrap();
    assert!(t.load().unwrap().draft("d5").unwrap().dirty);

    gh.log.clear();
    let report = publish(&t, &mut gh, &["d5".into()], &mut |_| {}).unwrap();
    assert_eq!(report.edited, ["d5"]);
    let n = number(&t, "d5");
    assert_eq!(gh.log, [format!("edit #{n}")]);
    assert_eq!(gh.issues[&n].title, "Typo in README");
    assert!(!t.load().unwrap().draft("d5").unwrap().dirty);
}

#[test]
fn a_new_child_of_a_published_epic_is_linked() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake::default();
    publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    let (id, _) = t
        .update(|f| {
            f.upsert_draft(IssueDraft {
                parent: Some("d1".into()),
                order: 3,
                blocked_by: vec!["d4".into()],
                ..draft("Docs", DraftSize::Note)
            })
        })
        .unwrap();
    gh.log.clear();
    publish(&t, &mut gh, std::slice::from_ref(&id), &mut |_| {}).unwrap();
    let (epic_n, docs_n) = (number(&t, "d1"), number(&t, &id));
    assert_eq!(
        gh.log,
        [
            "list".to_string(),
            "create Docs".to_string(),
            format!("link #{epic_n} #{docs_n}")
        ]
    );
    assert!(
        gh.issues[&docs_n]
            .body
            .starts_with(&format!("Blocked by #{}", number(&t, "d4")))
    );
}

#[test]
fn unknown_drafts_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let err = publish(&t, &mut Fake::default(), &["d9".into()], &mut |_| {}).unwrap_err();
    assert_eq!(err.message, "no draft d9");
}

#[test]
fn a_create_lost_on_the_way_back_is_adopted_on_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake {
        lose_create: Some("Server".into()),
        ..Fake::default()
    };
    let err = publish(&t, &mut gh, &[], &mut |_| {}).unwrap_err();
    assert!(err.message.contains("timed out"), "{}", err.message);
    assert_eq!(gh.issues.len(), 3, "GitHub has Server, the store doesn't");
    assert!(
        t.load()
            .unwrap()
            .draft("d3")
            .unwrap()
            .issue_number
            .is_none()
    );

    gh.log.clear();
    let report = publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    assert_eq!(report.adopted, ["d3"]);
    assert_eq!(report.created, ["d3", "d4", "d5"]);
    assert_eq!(gh.issues.len(), 5, "no duplicate");
    let titles: Vec<&str> = gh.issues.values().map(|i| i.title.as_str()).collect();
    assert_eq!(titles, ["Epic", "Store", "Server", "GUI", "Typo"]);
    assert_eq!(number(&t, "d3"), 13);
    // One listing for the whole run; the adopted issue is rewritten (its
    // body may be stale) and linked.
    assert_eq!(gh.log.iter().filter(|l| *l == "list").count(), 1);
    assert!(gh.log.contains(&"edit #13".to_string()), "{:?}", gh.log);
    assert!(gh.issues[&11].children.contains(&13));
}

#[test]
fn pushing_a_published_epic_creates_none_of_its_new_children() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake::default();
    publish(&t, &mut gh, &[], &mut |_| {}).unwrap();
    t.update(|f| {
        let mut e = f.draft("d1").unwrap().clone();
        e.body = "Now with docs.".into();
        f.upsert_draft(e)?;
        f.upsert_draft(IssueDraft {
            parent: Some("d1".into()),
            order: 3,
            ..draft("Docs", DraftSize::Note)
        })
    })
    .unwrap();
    gh.log.clear();
    let report = publish(&t, &mut gh, &["d1".into()], &mut |_| {}).unwrap();
    assert!(report.created.is_empty(), "{report:?}");
    assert_eq!(gh.log, [format!("edit #{}", number(&t, "d1"))]);
    assert_eq!(gh.issues.len(), 5);
}

#[test]
fn unselected_changes_are_not_pushed_with_new_references() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake::default();
    // The epic and Store only: Store's `#d4` stays unresolved.
    publish(&t, &mut gh, &["d2".into()], &mut |_| {}).unwrap();
    let store_n = number(&t, "d2");
    // Store gets a local edit nobody asked to push yet.
    t.update(|f| {
        let mut d = f.draft("d2").unwrap().clone();
        d.title = "Store (local edit)".into();
        f.upsert_draft(d)
    })
    .unwrap();
    gh.log.clear();
    let report = publish(&t, &mut gh, &["d4".into()], &mut |_| {}).unwrap();
    assert_eq!(report.created, ["d4"]);
    assert!(
        !gh.log.contains(&format!("edit #{store_n}")),
        "{:?}",
        gh.log
    );
    assert_eq!(gh.issues[&store_n].title, "Store");
    assert!(t.load().unwrap().draft("d2").unwrap().dirty, "still dirty");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("unpublished changes"))
    );

    // Clean, it would have been rewritten for the new number.
    publish(&t, &mut gh, &["d2".into()], &mut |_| {}).unwrap();
    let gui_n = number(&t, "d4");
    assert!(gh.issues[&store_n].body.contains(&format!("(#{gui_n})")));
    assert!(!t.load().unwrap().draft("d2").unwrap().dirty);
}

#[test]
fn the_task_list_fallback_survives_pushing_the_epic() {
    let tmp = tempfile::tempdir().unwrap();
    let t = epic(tmp.path());
    let mut gh = Fake {
        no_sub_issues: true,
        ..Fake::default()
    };
    publish(&t, &mut gh, &["d1".into()], &mut |_| {}).unwrap();
    assert!(t.load().unwrap().sub_issue_lists.contains("d1"));
    t.update(|f| {
        let mut e = f.draft("d1").unwrap().clone();
        e.body = "Reworded.".into();
        f.upsert_draft(e)
    })
    .unwrap();
    publish(&t, &mut gh, &["d1".into()], &mut |_| {}).unwrap();
    let epic = &gh.issues[&number(&t, "d1")].body;
    assert!(epic.starts_with("Reworded."), "{epic}");
    assert!(
        epic.contains(&format!(
            "## Sub-issues\n\n- [ ] #{} Store",
            number(&t, "d2")
        )),
        "{epic}"
    );
    // A new child is added to the list.
    let (id, _) = t
        .update(|f| {
            f.upsert_draft(IssueDraft {
                parent: Some("d1".into()),
                order: 3,
                ..draft("Docs", DraftSize::Note)
            })
        })
        .unwrap();
    publish(&t, &mut gh, std::slice::from_ref(&id), &mut |_| {}).unwrap();
    let epic = &gh.issues[&number(&t, "d1")].body;
    assert!(
        epic.contains(&format!("- [ ] #{} Docs", number(&t, &id))),
        "{epic}"
    );
}
