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
            // Two hosts with the same machine name: told apart by key.
            let labels: Vec<String> = many.iter().map(|p| p.slot.label()).collect();
            let host_of = |p: &Place| {
                let l = p.slot.label();
                if labels.iter().filter(|x| **x == l).count() > 1 {
                    format!("{l} [host key {}]", p.slot.spec.key)
                } else {
                    l
                }
            };
            let names: Vec<String> = many
                .iter()
                .map(|p| format!("{} on {}", p.project.name, host_of(p)))
                .collect();
            let same = many
                .iter()
                .all(|p| p.project.name.eq_ignore_ascii_case(&many[0].project.name));
            return Err(if same {
                format!(
                    "Which host? {} is on {}. Ask the user which one, then call again with host.",
                    many[0].project.name,
                    join_or(&many.iter().map(host_of).collect::<Vec<_>>())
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

/// One project name and the hosts it's on (labels, in host order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    pub name: String,
    pub hosts: Vec<String>,
}

/// The project map: every project name (any case counts as the same
/// project) and the hosts it's on, sorted by name.
pub fn map(hosts: &[Arc<Slot>]) -> Vec<MapEntry> {
    let mut by_name: std::collections::BTreeMap<String, MapEntry> = Default::default();
    let labels: Vec<String> = hosts.iter().map(|s| s.label()).collect();
    for (slot, label) in hosts.iter().zip(&labels) {
        // Two hosts with the same machine name: told apart by key.
        let label = if labels.iter().filter(|x| *x == label).count() > 1 {
            format!("{label} [host key {}]", slot.spec.key)
        } else {
            label.clone()
        };
        let names: Vec<String> = slot
            .lock()
            .projects
            .iter()
            .map(|p| p.name.clone())
            .collect();
        for name in names {
            let e = by_name
                .entry(name.to_lowercase())
                .or_insert_with(|| MapEntry {
                    name: name.clone(),
                    hosts: Vec::new(),
                });
            if !e.hosts.contains(&label) {
                e.hosts.push(label.clone());
            }
        }
    }
    by_name.into_values().collect()
}

/// Most projects in the context's map line.
pub const MAX_IN_CONTEXT: usize = 60;

/// The context's line: "Projects (and their hosts): a (server), b (PC,
/// server)"; `None` with no projects.
pub fn context_line(hosts: &[Arc<Slot>]) -> Option<String> {
    let m = map(hosts);
    if m.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = m
        .iter()
        .take(MAX_IN_CONTEXT)
        .map(|e| format!("{} ({})", e.name, e.hosts.join(", ")))
        .collect();
    if m.len() > MAX_IN_CONTEXT {
        parts.push(format!("… and {} more", m.len() - MAX_IN_CONTEXT));
    }
    Some(format!(
        "Projects (and the hosts they're on): {}\n",
        parts.join(", ")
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
    use crate::hosts::HostSpec;
    use vibe_client::Target;

    fn project(name: &str) -> ProjectInfo {
        serde_json::from_value(serde_json::json!({
            "id": name.to_lowercase(),
            "name": name,
            "path": format!("/p/{name}"),
            "branch": "master",
            "active_sessions": 0,
            "external": false,
            "share_transcripts": false,
        }))
        .unwrap()
    }

    fn host(label: &str, projects: &[&str]) -> Arc<Slot> {
        let slot = Slot::new(HostSpec {
            key: label.to_lowercase(),
            label: label.into(),
            target: Target::Remote {
                host: label.to_lowercase(),
            },
        });
        slot.lock().projects = projects.iter().map(|p| project(p)).collect();
        slot
    }

    #[test]
    fn the_map_lists_each_project_with_its_hosts() {
        let hosts = [
            host("server-1", &["vibe-ide", "demo"]),
            host("PC", &["AOS-Godot", "Demo"]),
        ];
        assert_eq!(
            map(&hosts),
            [
                MapEntry {
                    name: "AOS-Godot".into(),
                    hosts: vec!["PC".into()]
                },
                MapEntry {
                    name: "demo".into(),
                    hosts: vec!["server-1".into(), "PC".into()]
                },
                MapEntry {
                    name: "vibe-ide".into(),
                    hosts: vec!["server-1".into()]
                },
            ]
        );
        assert_eq!(
            context_line(&hosts).unwrap(),
            "Projects (and the hosts they're on): AOS-Godot (PC), demo (server-1, PC), vibe-ide (server-1)\n"
        );
        assert_eq!(context_line(&[]), None);
    }

    #[test]
    fn two_hosts_ask_which() {
        let hosts = [host("server-1", &["demo"]), host("PC", &["demo"])];
        let found: Vec<Place> = hosts
            .iter()
            .map(|h| Place {
                slot: Arc::clone(h),
                project: project("demo"),
            })
            .collect();
        // Not connected: nobody to ask, so it says it's down.
        let Err(e) = pick("demo", None, found) else {
            panic!("picked one")
        };
        assert!(e.contains("isn't connected"), "{e}");
    }

    #[test]
    fn lists_read_well() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(join_or(&s(&["server"])), "server");
        assert_eq!(join_or(&s(&["server", "PC"])), "server or PC");
        assert_eq!(join_or(&s(&["a", "b", "c"])), "a, b or c");
    }
}
