//! Which host a project is on: the project map, built from each host's
//! `ListProjects` (kept in its [`Slot`], refreshed on connect, every
//! [`crate::hosts::REFRESH_EVERY`] and on every pushed `ProjectOpened`).
//! "Open vibe-ide" finds the server; "work on AOS-Godot" finds the PC; a
//! project on two hosts gets the question "which one?".

use std::sync::Arc;

use vibe_proto::ProjectInfo;

use crate::hosts::{HostPool, Slot};

/// One project on one host.
#[derive(Clone)]
pub struct Place {
    pub slot: Arc<Slot>,
    pub project: ProjectInfo,
}

/// The places `project` (a name or id, any case; else the ones containing
/// it) is on, over the hosts `host` names (every host for `None`).
pub fn places(pool: &HostPool, project: &str, host: Option<&str>) -> Result<Vec<Place>, String> {
    let q = project.trim().to_lowercase();
    let hosts = pool.find(host)?;
    let all: Vec<Place> = hosts
        .iter()
        .flat_map(|slot| {
            let s = slot.lock();
            s.projects
                .iter()
                .map(|p| Place {
                    slot: Arc::clone(slot),
                    project: p.clone(),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let exact: Vec<Place> = all
        .iter()
        .filter(|p| p.project.name.to_lowercase() == q || p.project.id.to_lowercase() == q)
        .cloned()
        .collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    Ok(all
        .into_iter()
        .filter(|p| {
            p.project.name.to_lowercase().contains(&q) || p.project.id.to_lowercase().contains(&q)
        })
        .collect())
}

/// The one place `project` means: on a connected host, else why not
/// (no such project, it's on a host that's down, it's on two hosts:
/// "which one?"). Lists the hosts' projects again once when it isn't
/// found (one made since the last refresh).
pub async fn resolve(pool: &HostPool, project: &str, host: Option<&str>) -> Result<Place, String> {
    let mut found = places(pool, project, host)?;
    if found.is_empty() {
        for slot in pool.find(host)? {
            pool.refresh(&slot).await;
        }
        found = places(pool, project, host)?;
    }
    pick(project, host, found)
}

/// [`resolve`]'s choice among `found`.
pub fn pick(project: &str, host: Option<&str>, found: Vec<Place>) -> Result<Place, String> {
    let (up, down): (Vec<Place>, Vec<Place>) =
        found.into_iter().partition(|p| p.slot.client().is_some());
    match up.as_slice() {
        [one] => return Ok(one.clone()),
        [] => {}
        many => {
            // The same project on several hosts (or several projects
            // matching): ask.
            let names: Vec<String> = many
                .iter()
                .map(|p| format!("{} on {}", p.project.name, p.slot.label()))
                .collect();
            let same = many.iter().all(|p| p.project.name == many[0].project.name);
            return Err(if same {
                format!(
                    "Which host? {} is on {}. Ask the user which one, then call again with host.",
                    many[0].project.name,
                    join_or(&many.iter().map(|p| p.slot.label()).collect::<Vec<_>>())
                )
            } else {
                format!(
                    "Which project? {project:?} matches {}. Ask the user which one.",
                    join_or(&names)
                )
            });
        }
    }
    if let Some(d) = down.first() {
        return Err(format!(
            "{} is on {}, which isn't connected right now ({}).",
            d.project.name,
            d.slot.label(),
            d.slot.lock().detail.trim()
        ));
    }
    Err(format!(
        "No project called {project:?} on {} (list_projects shows them).",
        host.unwrap_or("any host")
    ))
}

/// "a, b or c".
pub fn join_or(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_read_well() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(join_or(&s(&["server"])), "server");
        assert_eq!(join_or(&s(&["server", "PC"])), "server or PC");
        assert_eq!(join_or(&s(&["a", "b", "c"])), "a, b or c");
    }
}
