//! `search_transcripts(query)`: when no gist card matches, search the
//! full conversations on the hosts themselves
//! ([`ClientMsg::SearchTranscripts`]: every session's chat log or Claude
//! transcript, ended sessions' transcripts too), best first.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use vibe_proto::{ClientMsg, ServerMsg, TranscriptHit};

use crate::context::short_id;
use crate::gists::{GistStore, words};
use crate::hosts::{HostPool, Slot};
use crate::tools::ToolSpec;

pub const SEARCH_TRANSCRIPTS: &str = "search_transcripts";

/// Hits asked of each host.
pub const PER_HOST: u32 = 10;
/// Hits listed.
pub const MAX_LISTED: usize = 8;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: SEARCH_TRANSCRIPTS,
        description: "Search the full conversations of every session and plan thread (live and ended) on \
                      the connected hosts for the user's words: slower than find_work, for when no gist \
                      card matched. Lists the sessions that mention them, best first, with matching \
                      passages.",
        schema: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Words to look for, e.g. \"Dale tavern\"."},
                "host": {"type": "string", "description": "A host's name or key (from list_hosts). Leave out for every host."}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        read_only: true,
    }
}

/// What a hit is called: its title, else its card's name, else its branch.
fn name_of(store: &GistStore, host: &str, hit: &TranscriptHit) -> String {
    if let Some(t) = hit
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return t.to_string();
    }
    match store.get(host, &hit.session_id) {
        Some(c) => crate::gist_writer::display_name(&c),
        None => hit.branch.clone(),
    }
}

/// Search the connected hosts `host` names for `query`.
pub async fn search(
    pool: &Arc<HostPool>,
    store: &GistStore,
    query: &str,
    host: Option<&str>,
) -> Result<String, String> {
    let mut up: Vec<Arc<Slot>> = Vec::new();
    let mut down = Vec::new();
    for slot in pool.find(host)? {
        if slot.client().is_some() {
            up.push(slot);
        } else {
            down.push(slot.label());
        }
    }
    if up.is_empty() {
        return Err(if down.is_empty() {
            "No hosts known.".into()
        } else {
            format!("Not connected: {}.", down.join(", "))
        });
    }
    // The words worth looking for ("how we doing on" isn't).
    let w = words(query);
    let terms = if w.is_empty() {
        query.to_string()
    } else {
        w.join(" ")
    };
    let mut hits: Vec<(Arc<Slot>, TranscriptHit)> = Vec::new();
    let mut failed = Vec::new();
    for slot in up {
        match slot
            .request(ClientMsg::SearchTranscripts {
                query: terms.clone(),
                limit: PER_HOST,
            })
            .await
        {
            Ok(ServerMsg::TranscriptHits { hits: h, .. }) => {
                hits.extend(h.into_iter().map(|x| (Arc::clone(&slot), x)));
            }
            Ok(other) => failed.push(format!("{}: unexpected reply {other:?}", slot.label())),
            Err(e) => failed.push(format!("{}: {e}", slot.label())),
        }
    }
    hits.sort_by_key(|h| std::cmp::Reverse(h.1.score));
    let total_words = terms.split_whitespace().count();
    let mut out = String::new();
    if hits.is_empty() {
        let _ = writeln!(
            out,
            "No conversation mentions {terms:?}. Tell the user nothing was found."
        );
    } else {
        let _ = writeln!(
            out,
            "{} conversation(s) mention {terms:?}, best first:",
            hits.len()
        );
    }
    for (i, (slot, h)) in hits.iter().take(MAX_LISTED).enumerate() {
        let state = if h.ended {
            "ended".to_string()
        } else {
            slot.lock().sessions.get(&h.session_id).map_or_else(
                || "live".into(),
                |s| crate::snapshot::status_text(&s.status),
            )
        };
        let _ = writeln!(
            out,
            "{}. \"{}\" on {}, project {} (id {}; {state}): {} of {total_words} word(s)",
            i + 1,
            name_of(store, &slot.spec.key, h),
            slot.label(),
            h.project_id,
            short_id(&h.session_id),
            h.words
        );
        for s in &h.snippets {
            let _ = writeln!(out, "   {s}");
        }
    }
    if hits.len() > MAX_LISTED {
        let _ = writeln!(out, "(and {} more)", hits.len() - MAX_LISTED);
    }
    for f in failed {
        let _ = writeln!(out, "Couldn't search {f}");
    }
    for d in down {
        let _ = writeln!(out, "{d} is not connected (not searched).");
    }
    Ok(out)
}

/// The `search_transcripts` tool.
pub async fn call(pool: &Arc<HostPool>, store: &GistStore, args: &Value) -> Result<String, String> {
    let s = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    match s("query") {
        Some(q) => search(pool, store, q, s("host")).await,
        None => Err("query is required: the words to look for.".into()),
    }
}
