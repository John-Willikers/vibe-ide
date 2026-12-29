//! Claude Code transcripts: one `~/.claude/projects/**/*.jsonl` line to a
//! billable [`Record`].
//!
//! Claude Code appends a line per content block of each API response, so
//! one message shows up on several lines with the same `message.id` and
//! `requestId` and the same `usage`; [`Record::key`] lets the store count
//! it once. Subagent transcripts (`<session>/subagents/agent-*.jsonl`)
//! hold their own messages, with the subagent's `cwd`.
//!
//! Lines can be large (tool results are inlined), so they are parsed into
//! small borrowed structs that skip everything else, and the `message`
//! object is only looked into on assistant lines.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;
use vibe_proto::TokenCounts;

use super::pricing::Pricing;

/// One assistant message's usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// Dedup key: [`fnv1a`] of `message.id` and `requestId` (of the whole
    /// line if there's no id).
    pub key: u64,
    /// Unix seconds, from `timestamp`.
    pub at: u64,
    /// [`Pricing::normalize`]d.
    pub model: String,
    /// The project folder name, from `cwd` ([`project_name`]).
    pub project: String,
    pub tokens: TokenCounts,
}

/// The fields of a line we read; serde skips the rest without building it.
#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(rename = "requestId", borrow)]
    request_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<Cow<'a, str>>,
    /// Parsed only on assistant lines (elsewhere it may not even be an
    /// object).
    #[serde(borrow)]
    message: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    /// The cache writes by lifetime; older logs only have the total.
    cache_creation: Option<CacheCreation>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

/// `Ok(None)`: a line that isn't billable usage (user and system lines,
/// `<synthetic>` messages, no `usage`, blank lines). `Err(())`: a line that
/// isn't JSON, or an assistant line whose usage can't be read (counted as
/// skipped).
pub(crate) fn parse_line(line: &[u8]) -> Result<Option<Record>, ()> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let l: Line = serde_json::from_slice(line).map_err(|_| ())?;
    if l.kind.as_deref() != Some("assistant") {
        return Ok(None);
    }
    let Some(raw) = l.message else {
        return Ok(None);
    };
    let m: Message = serde_json::from_str(raw.get()).map_err(|_| ())?;
    let Some(u) = m.usage else {
        return Ok(None);
    };
    let model = m.model.ok_or(())?;
    if model == "<synthetic>" {
        return Ok(None);
    }
    let at = l.timestamp.as_deref().and_then(parse_rfc3339).ok_or(())?;
    let written = u.cache_creation_input_tokens.unwrap_or(0);
    let (cache_write_5m, cache_write_1h) = match u.cache_creation {
        Some(c) => (
            c.ephemeral_5m_input_tokens.unwrap_or(0),
            c.ephemeral_1h_input_tokens.unwrap_or(0),
        ),
        None => (written, 0),
    };
    let key = match &m.id {
        Some(id) => fnv1a(&[
            id.as_bytes(),
            b"\0",
            l.request_id.as_deref().unwrap_or("").as_bytes(),
        ]),
        None => fnv1a(&[line]),
    };
    Ok(Some(Record {
        key,
        at,
        model: Pricing::normalize(&model),
        project: project_name(l.cwd.as_deref().unwrap_or("")),
        tokens: TokenCounts {
            input: u.input_tokens.unwrap_or(0),
            output: u.output_tokens.unwrap_or(0),
            cache_read: u.cache_read_input_tokens.unwrap_or(0),
            cache_write_5m,
            cache_write_1h,
        },
    }))
}

/// The project a `cwd` belongs to: its last component, except inside a
/// worktree, where it's the project the worktree belongs to: vibed's
/// `<root>/.worktrees/<project>/<session>` (`.vibe-worktrees` next to an
/// external project) and Claude Code's own
/// `<project>/.claude/worktrees/<name>`. `unknown` if there's no name.
pub(crate) fn project_name(cwd: &str) -> String {
    let parts: Vec<&str> = cwd.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let name = if let Some(i) = parts
        .iter()
        .rposition(|p| *p == ".worktrees" || *p == ".vibe-worktrees")
    {
        parts.get(i + 1)
    } else if let Some(i) = parts
        .windows(2)
        .rposition(|w| w[0] == ".claude" && w[1] == "worktrees")
    {
        i.checked_sub(1).and_then(|j| parts.get(j))
    } else {
        parts.last()
    };
    name.map_or("unknown", |n| n).to_string()
}

/// 64-bit FNV-1a over the parts' bytes in order: a hash that stays the
/// same across runs and builds, so saved dedup keys keep matching
/// (`std`'s hashers make no such promise).
pub(crate) fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in parts.iter().flat_map(|p| p.iter()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `2026-12-21T20:47:11.051Z` (or with a `±HH:MM` offset) to unix seconds;
/// `None` if malformed or before 1970.
pub(crate) fn parse_rfc3339(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let d = b.get(r)?;
        d.iter()
            .all(u8::is_ascii_digit)
            .then(|| d.iter().fold(0i64, |n, c| n * 10 + i64::from(c - b'0')))
    };
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // Skip a fraction.
    let mut i = 19;
    if b[i] == b'.' {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let offset = match b.get(i..)? {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), ..] if b.len() == i + 6 && b[i + 3] == b':' => {
            let off = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if *sign == b'+' { off } else { -off }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset;
    u64::try_from(secs).ok()
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/usage/session.jsonl");

    fn line(n: usize) -> &'static [u8] {
        FIXTURE.lines().nth(n).unwrap().as_bytes()
    }

    #[test]
    fn reads_an_assistant_line() {
        let r = parse_line(line(1)).unwrap().unwrap();
        assert_eq!(r.at, 1_797_886_031);
        assert_eq!(r.model, "claude-opus-5-5");
        assert_eq!(r.project, "vibe-ide");
        assert_eq!(
            r.tokens,
            TokenCounts {
                input: 2,
                output: 330,
                cache_read: 54_358,
                cache_write_5m: 0,
                cache_write_1h: 994,
            }
        );
        // The same message on its next content block has the same key.
        assert_eq!(parse_line(line(2)).unwrap().unwrap().key, r.key);
    }

    #[test]
    fn cache_writes_without_a_split_are_5m() {
        let r = parse_line(line(5)).unwrap().unwrap();
        assert_eq!(r.model, "claude-opus-5-5");
        assert_eq!((r.tokens.cache_write_5m, r.tokens.cache_write_1h), (100, 0));
    }

    #[test]
    fn non_billable_lines_are_none() {
        // User lines, even one mentioning "usage".
        assert_eq!(parse_line(line(0)), Ok(None));
        assert_eq!(parse_line(line(4)), Ok(None));
        assert_eq!(parse_line(line(6)), Ok(None), "<synthetic>");
        assert_eq!(parse_line(b""), Ok(None));
        assert_eq!(parse_line(b"  \r"), Ok(None));
        assert_eq!(
            parse_line(br#"{"type":"assistant","message":{"model":"x","id":"m"}}"#),
            Ok(None),
            "no usage"
        );
        // A `message` that isn't an object, off assistant lines, is fine.
        assert_eq!(parse_line(br#"{"type":"system","message":"hi"}"#), Ok(None));
    }

    #[test]
    fn unreadable_lines_are_errors() {
        assert_eq!(parse_line(line(7)), Err(()));
        assert_eq!(parse_line(b"[1,2]"), Err(()));
        assert_eq!(parse_line(b"\xff\xfe"), Err(()));
        // Billable but missing its time.
        assert_eq!(
            parse_line(br#"{"type":"assistant","message":{"model":"x","usage":{}}}"#),
            Err(())
        );
    }

    #[test]
    fn messages_without_an_id_dedup_by_line() {
        let a = br#"{"type":"assistant","timestamp":"2026-12-21T20:00:00Z","message":{"model":"x","usage":{"input_tokens":1}}}"#;
        let b = br#"{"type":"assistant","timestamp":"2026-12-21T20:00:01Z","message":{"model":"x","usage":{"input_tokens":1}}}"#;
        let (a, b) = (
            parse_line(a).unwrap().unwrap(),
            parse_line(b).unwrap().unwrap(),
        );
        assert_ne!(a.key, b.key);
        assert_eq!(a.project, "unknown");
    }

    #[test]
    fn projects_of_worktrees() {
        assert_eq!(project_name("/home/u/restreamer"), "restreamer");
        assert_eq!(project_name("/home/u/restreamer/"), "restreamer");
        assert_eq!(
            project_name("/home/u/vibed/.worktrees/vibe-ide/8f6f18c2-790b"),
            "vibe-ide"
        );
        assert_eq!(
            project_name(r"E:\Games\.vibe-worktrees\MyGame\8f6f18c2-790b"),
            "MyGame"
        );
        assert_eq!(
            project_name("/home/u/restreamer/.claude/worktrees/agent-afb1"),
            "restreamer"
        );
        assert_eq!(project_name(r"C:\Users\me\proj"), "proj");
        assert_eq!(project_name(""), "unknown");
        assert_eq!(project_name("/"), "unknown");
    }

    #[test]
    fn rfc3339_timestamps() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339("2026-12-21T20:47:11.051Z"),
            Some(1_797_886_031)
        );
        assert_eq!(
            parse_rfc3339("2026-12-21T14:47:11-06:00"),
            Some(1_797_886_031)
        );
        assert_eq!(
            parse_rfc3339("2000-02-29T23:59:59+00:00"),
            Some(951_868_799)
        );
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), None);
        assert_eq!(parse_rfc3339("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-12-21T20:47:11"), None);
        assert_eq!(parse_rfc3339("2026-12-21T20:47:11.5Zjunk"), None);
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn fnv1a_is_stable() {
        // The published FNV-1a 64 test vectors.
        assert_eq!(fnv1a(&[b""]), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(&[b"a"]), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(&[b"fo", b"obar"]), 0x8594_4171_f739_67e8);
    }
}
