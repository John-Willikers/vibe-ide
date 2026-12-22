//! The Claude usage store: every `*.jsonl` under the transcript root
//! (`~/.claude/projects`) read incrementally into hourly buckets, saved
//! as `<state>/usage/claude.json`.
//!
//! - **Incremental.** Each file keeps a mark: the offset after its last
//!   complete line, and the length and mtime it had. A file whose length
//!   and mtime haven't changed isn't opened; otherwise reading resumes at
//!   the offset. A trailing line without its `\n` is still being written,
//!   so it's left for the next scan. A file that shrank, or whose mtime
//!   went backwards, was rewritten and is read again from the start.
//! - **Dedup.** Claude Code writes a message once per content block, and
//!   the copies don't agree: the first ones carry the output tokens
//!   streamed so far, the last one the whole count. So each message
//!   ([`Record::key`]) remembers its bucket and what it added there, and a
//!   later copy only adds what it has beyond that (per kind). A forked or
//!   resumed session's copies of old messages, and a rewritten file read
//!   again, are counted once the same way.
//! - **Buckets** are (UTC hour, model, project, overage); `overage` is
//!   whether the message's time falls in a span of the overage ledger
//!   ([`crate::limits::overage_spans`]) when it's first counted.
//! - **History outlives the transcripts.** Claude Code deletes old
//!   transcripts; their marks go, their buckets stay.
//!
//! The saved file is a cache: if it's missing, unreadable or of another
//! [`VERSION`], everything is read again. It's written after each scan
//! that changed something (to a temp file, then renamed).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use vibe_proto::{TokenCounts, UsageHistory, UsageRow};

use super::claude::{Record, parse_line};
use super::pricing::Pricing;

/// The saved store, under `<state>/usage`.
const STORE_FILE: &str = "claude.json";
/// [`Db::version`]; a saved store of another version is read again.
const VERSION: u32 = 1;
/// The agent these transcripts are from (rows' `agent`, the ledger's).
const AGENT: &str = "claude";
/// A scan slower than this is logged (the first one reads everything).
const SLOW_SCAN_SECS: f64 = 1.0;

/// How far a transcript has been read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FileMark {
    /// Just past the last complete line read.
    offset: u64,
    /// The length read up to (a partial last line included).
    len: u64,
    /// Nanoseconds since the epoch.
    mtime_ns: u64,
    /// Lines of this file counted in [`Db::skipped`].
    skipped: u64,
}

/// One (hour, model, project, overage) bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Bucket {
    hour: u64,
    model: String,
    project: String,
    overage: bool,
    messages: u64,
    tokens: TokenCounts,
}

/// A counted message: its bucket (an index into [`Db::rows`]) and the
/// counts it added there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Counted(u32, TokenCounts);

/// `claude.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Db {
    version: u32,
    /// Transcript path → mark.
    files: BTreeMap<String, FileMark>,
    /// Append-only, so [`Counted`] indexes stay valid.
    rows: Vec<Bucket>,
    /// Message key → where it was counted.
    seen: HashMap<u64, Counted>,
    /// Lines that couldn't be read, in the files as last read and in
    /// files since deleted.
    skipped: u64,
    /// When the last scan finished (unix seconds).
    scanned_at: u64,
    /// `rows` by bucket key; rebuilt on load.
    #[serde(skip)]
    index: HashMap<(u64, String, String, bool), u32>,
}

impl Db {
    /// The store saved at `path`; empty if there's none, it can't be read
    /// or it's another version.
    fn load(path: &Path) -> Self {
        let mut db = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Db>(&b).ok())
            .filter(|db| db.version == VERSION)
            .unwrap_or_else(|| Db {
                version: VERSION,
                ..Db::default()
            });
        db.index = db
            .rows
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let key = (b.hour, b.model.clone(), b.project.clone(), b.overage);
                (key, i as u32)
            })
            .collect();
        db
    }

    /// Read `path` on from `mark`, moving the mark past the complete
    /// lines; the bytes read.
    fn read_file(
        &mut self,
        path: &Path,
        mark: &mut FileMark,
        spans: &[(u64, Option<u64>)],
    ) -> io::Result<u64> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(mark.offset))?;
        let mut r = BufReader::with_capacity(1 << 16, f);
        let mut line = Vec::new();
        let mut pos = mark.offset;
        let mut end = pos;
        loop {
            line.clear();
            let n = r.read_until(b'\n', &mut line)? as u64;
            end += n;
            if n == 0 || line.last() != Some(&b'\n') {
                break;
            }
            pos = end;
            match parse_line(&line) {
                Ok(Some(rec)) => self.add(rec, spans),
                Ok(None) => {}
                Err(()) => {
                    mark.skipped += 1;
                    self.skipped += 1;
                }
            }
        }
        let read = end - mark.offset;
        mark.offset = pos;
        mark.len = end;
        Ok(read)
    }

    /// Count `rec`, or what a later copy of a counted message adds.
    fn add(&mut self, rec: Record, spans: &[(u64, Option<u64>)]) {
        if let Some(Counted(row, had)) = self.seen.get_mut(&rec.key) {
            let more = beyond(&rec.tokens, had);
            if more != TokenCounts::default() {
                had.add(&more);
                self.rows[*row as usize].tokens.add(&more);
            }
            return;
        }
        let overage = spans
            .iter()
            .any(|(start, end)| rec.at >= *start && end.is_none_or(|end| rec.at < end));
        let key = (rec.at / 3600, rec.model, rec.project, overage);
        let row = match self.index.get(&key) {
            Some(row) => *row,
            None => {
                let row = self.rows.len() as u32;
                self.rows.push(Bucket {
                    hour: key.0,
                    model: key.1.clone(),
                    project: key.2.clone(),
                    overage,
                    messages: 0,
                    tokens: TokenCounts::default(),
                });
                self.index.insert(key, row);
                row
            }
        };
        let b = &mut self.rows[row as usize];
        b.messages += 1;
        b.tokens.add(&rec.tokens);
        self.seen.insert(rec.key, Counted(row, rec.tokens));
    }
}

/// What `t` has beyond `had`, per kind (zero where it has less).
fn beyond(t: &TokenCounts, had: &TokenCounts) -> TokenCounts {
    TokenCounts {
        input: t.input.saturating_sub(had.input),
        output: t.output.saturating_sub(had.output),
        cache_read: t.cache_read.saturating_sub(had.cache_read),
        cache_write_5m: t.cache_write_5m.saturating_sub(had.cache_write_5m),
        cache_write_1h: t.cache_write_1h.saturating_sub(had.cache_write_1h),
    }
}

/// See the module docs. Shared behind an `Arc`; blocking.
pub(crate) struct UsageStore {
    /// `<state>`, for the overage ledger.
    state_dir: PathBuf,
    /// The transcript root; `None`: no history.
    root: Mutex<Option<PathBuf>>,
    /// Loaded on first use. Held for a whole scan, so one runs at a time.
    db: Mutex<Option<Db>>,
}

impl UsageStore {
    /// A store of the transcripts under `root`, saved under `state_dir`.
    /// Reads nothing yet.
    pub fn open(root: Option<PathBuf>, state_dir: &Path) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            root: Mutex::new(root),
            db: Mutex::new(None),
        }
    }

    /// Read transcripts from `root` from now on; `None`: none (tests).
    pub fn set_root(&self, root: Option<PathBuf>) {
        *lock(&self.root) = root;
    }

    fn path(&self) -> PathBuf {
        self.state_dir.join("usage").join(STORE_FILE)
    }

    /// Read what's new in the transcripts (see the module docs) and save
    /// the store if anything changed. Fails only if the root can't be
    /// listed; a root that doesn't exist has nothing new.
    pub fn scan(&self) -> io::Result<()> {
        let Some(root) = lock(&self.root).clone() else {
            return Ok(());
        };
        let started = Instant::now();
        let mut found = Vec::new();
        match transcripts(&root, &mut found) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => r?,
        }
        found.sort();
        let spans = crate::limits::overage_spans(&self.state_dir, AGENT);

        let mut guard = lock(&self.db);
        let db = guard.get_or_insert_with(|| Db::load(&self.path()));
        let mut changed = false;
        let mut read = 0u64;
        let mut live = HashSet::with_capacity(found.len());
        for path in found {
            let key = path.to_string_lossy().into_owned();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let (len, mtime_ns) = (meta.len(), mtime_ns(&meta));
            let mut mark = db.files.get(&key).copied();
            if mark.is_some_and(|m| m.len == len && m.mtime_ns == mtime_ns) {
                live.insert(key);
                continue;
            }
            // Rewritten: read it all again (dedup keeps the counts).
            if let Some(m) = mark.filter(|m| len < m.len || mtime_ns < m.mtime_ns) {
                db.skipped = db.skipped.saturating_sub(m.skipped);
                mark = None;
            }
            let mut mark = mark.unwrap_or_default();
            match db.read_file(&path, &mut mark, &spans) {
                Ok(n) => read += n,
                Err(e) => {
                    eprintln!("vibed: reading {}: {e}", path.display());
                    continue;
                }
            }
            mark.mtime_ns = mtime_ns;
            db.files.insert(key.clone(), mark);
            live.insert(key);
            changed = true;
        }
        // Deleted transcripts: forget the marks, keep the usage.
        let before = db.files.len();
        db.files.retain(|k, _| live.contains(k));
        changed |= db.files.len() != before;
        db.scanned_at = crate::limits::now_secs();

        let took = started.elapsed().as_secs_f64();
        if took >= SLOW_SCAN_SECS {
            eprintln!(
                "vibed: read {:.1} MB of Claude transcripts in {took:.1} s",
                read as f64 / 1e6
            );
        }
        if changed && let Err(e) = self.save(db) {
            eprintln!("vibed: saving {}: {e}", self.path().display());
        }
        Ok(())
    }

    /// The buckets with `from_hour <= hour < to_hour`, priced, as of the
    /// last scan. Empty without a transcript root.
    pub fn query(&self, from_hour: u64, to_hour: u64, pricing: &Pricing) -> UsageHistory {
        if lock(&self.root).is_none() {
            return UsageHistory::default();
        }
        let mut guard = lock(&self.db);
        let db = guard.get_or_insert_with(|| Db::load(&self.path()));
        let mut unpriced = BTreeSet::new();
        let mut rows: Vec<UsageRow> = db
            .rows
            .iter()
            .filter(|b| (from_hour..to_hour).contains(&b.hour))
            .map(|b| {
                let cost = pricing.cost_micros(&b.model, &b.tokens);
                if cost.is_none() {
                    unpriced.insert(b.model.clone());
                }
                UsageRow {
                    hour: b.hour,
                    agent: AGENT.to_string(),
                    model: b.model.clone(),
                    project: b.project.clone(),
                    overage: b.overage,
                    messages: b.messages,
                    tokens: b.tokens,
                    cost_usd_micros: cost,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            (a.hour, &a.model, &a.project, a.overage)
                .cmp(&(b.hour, &b.model, &b.project, b.overage))
        });
        UsageHistory {
            rows,
            skipped_lines: db.skipped,
            unpriced_models: unpriced.into_iter().collect(),
            scanned_at: db.scanned_at,
        }
    }

    /// Write `db` to a temp file in the directory and rename it over
    /// `claude.json` (not synced: it's a cache).
    fn save(&self, db: &Db) -> io::Result<()> {
        let path = self.path();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(io::BufWriter::new(&mut tmp), db)?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Every `*.jsonl` under `dir`, recursively (symlinks aren't followed).
/// Only `dir` itself failing to list is an error; a subfolder that can't
/// be listed is skipped.
fn transcripts(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            let _ = transcripts(&path, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}

fn mtime_ns(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/usage/session.jsonl");
    /// 2026-12-21T20:00:00Z, the fixture's first hour.
    const H20: u64 = 1_797_883_200 / 3600;

    /// A transcript root and a state dir in one tempdir.
    struct Env {
        tmp: tempfile::TempDir,
    }

    impl Env {
        fn new() -> Self {
            let env = Self {
                tmp: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir_all(env.root().join("-home-u-p")).unwrap();
            env
        }

        fn root(&self) -> PathBuf {
            self.tmp.path().join("projects")
        }

        fn state(&self) -> PathBuf {
            self.tmp.path().join("state")
        }

        fn file(&self, name: &str) -> PathBuf {
            self.root().join("-home-u-p").join(name)
        }

        fn store(&self) -> UsageStore {
            UsageStore::open(Some(self.root()), &self.state())
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.file(name), text).unwrap();
        }

        fn append(&self, name: &str, text: &str) {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.file(name))
                .unwrap();
            f.write_all(text.as_bytes()).unwrap();
        }
    }

    /// An assistant line: message `id` at `ts` in `/home/u/<project>`.
    fn msg(id: &str, ts: &str, model: &str, project: &str, input: u64, output: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","requestId":"req_{id}","cwd":"/home/u/{project}","message":{{"id":"{id}","model":"{model}","usage":{{"input_tokens":{input},"output_tokens":{output}}}}}}}"#
        ) + "\n"
    }

    fn history(s: &UsageStore) -> UsageHistory {
        s.scan().unwrap();
        s.query(0, u64::MAX, &Pricing::new(&BTreeMap::new()))
    }

    /// `(hour, model, project, overage, messages, input, output)` per row.
    fn rows(h: &UsageHistory) -> Vec<(u64, &str, &str, bool, u64, u64, u64)> {
        h.rows
            .iter()
            .map(|r| {
                (
                    r.hour,
                    r.model.as_str(),
                    r.project.as_str(),
                    r.overage,
                    r.messages,
                    r.tokens.input,
                    r.tokens.output,
                )
            })
            .collect()
    }

    #[test]
    fn reads_the_fixture() {
        let env = Env::new();
        env.write("s.jsonl", FIXTURE);
        let h = history(&env.store());
        assert_eq!(
            rows(&h),
            [
                // msg_1 (three lines) and msg_2.
                (H20, "claude-opus-5-5", "vibe-ide", false, 2, 12, 350),
                (H20 + 1, "claude-haiku-4-5", "vibe-ide", false, 1, 5, 7),
            ]
        );
        let t = &h.rows[0].tokens;
        assert_eq!(
            (t.cache_read, t.cache_write_5m, t.cache_write_1h),
            (55_358, 100, 994)
        );
        assert_eq!(h.skipped_lines, 1);
        assert!(h.scanned_at > 0);
        assert!(h.rows.iter().all(|r| r.agent == "claude"));
    }

    #[test]
    fn dedups_repeated_message() {
        let env = Env::new();
        let line = msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 3, 4);
        env.write("a.jsonl", &line.repeat(3));
        // The same message in another transcript (a forked session).
        env.write("b.jsonl", &line);
        let h = history(&env.store());
        assert_eq!(rows(&h), [(H20, "claude-opus-5-5", "p", false, 1, 3, 4)]);
    }

    #[test]
    fn later_copies_of_a_message_add_what_they_have_beyond() {
        let env = Env::new();
        // The first content block's line has the output streamed so far.
        env.write(
            "a.jsonl",
            &msg("m1", "2026-12-21T20:59:59Z", "opus", "p", 3, 6),
        );
        let s = env.store();
        assert_eq!(history(&s).rows[0].tokens.output, 6);
        // The last one, even in the next hour, raises the same bucket.
        env.append(
            "a.jsonl",
            &msg("m1", "2026-12-21T21:00:01Z", "opus", "p", 3, 456),
        );
        // A copy with less never lowers it.
        env.append(
            "a.jsonl",
            &msg("m1", "2026-12-21T21:00:02Z", "opus", "p", 1, 2),
        );
        let h = history(&s);
        assert_eq!(rows(&h), [(H20, "claude-opus-5-5", "p", false, 1, 3, 456)]);
    }

    #[test]
    fn resumes_from_offset() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        );
        let s = env.store();
        history(&s);
        // Garble the line already read (same length): a scan that read it
        // again would count a skipped line.
        let text = std::fs::read_to_string(env.file("a.jsonl")).unwrap();
        env.write("a.jsonl", &text.replacen('{', "#", 1));
        env.append(
            "a.jsonl",
            &msg("m2", "2026-12-21T20:10:00Z", "opus", "p", 10, 20),
        );
        let h = history(&s);
        assert_eq!(rows(&h), [(H20, "claude-opus-5-5", "p", false, 2, 11, 21)]);
        assert_eq!(h.skipped_lines, 0);
    }

    #[test]
    fn partial_trailing_line_waits() {
        let env = Env::new();
        let line = msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1);
        let (head, tail) = line.split_at(40);
        env.write("a.jsonl", head);
        let s = env.store();
        let h = history(&s);
        assert!(h.rows.is_empty());
        assert_eq!(h.skipped_lines, 0);
        env.append("a.jsonl", tail);
        assert_eq!(
            rows(&history(&s)),
            [(H20, "claude-opus-5-5", "p", false, 1, 1, 1)]
        );
    }

    #[test]
    fn buckets_by_utc_hour_model_project() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &[
                msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
                msg("m2", "2026-12-21T20:59:59Z", "opus", "p", 2, 2),
                msg("m3", "2026-12-21T21:00:00Z", "opus", "p", 4, 4),
                msg("m4", "2026-12-21T21:30:00Z", "sonnet", "p", 8, 8),
                msg("m5", "2026-12-21T21:31:00Z", "opus", "q", 16, 16),
            ]
            .concat(),
        );
        let h = history(&env.store());
        assert_eq!(
            rows(&h),
            [
                (H20, "claude-opus-5-5", "p", false, 2, 3, 3),
                (H20 + 1, "claude-opus-5-5", "p", false, 1, 4, 4),
                (H20 + 1, "claude-opus-5-5", "q", false, 1, 16, 16),
                (H20 + 1, "claude-sonnet-5", "p", false, 1, 8, 8),
            ]
        );
    }

    #[test]
    fn overage_spans_mark_rows() {
        let env = Env::new();
        std::fs::create_dir_all(env.state().join("usage")).unwrap();
        // 20:30 to 20:45 (unix seconds).
        let (on, off) = (H20 * 3600 + 1800, H20 * 3600 + 2700);
        std::fs::write(
            env.state().join("usage/overage.jsonl"),
            format!(
                "{{\"at\":{on},\"agent\":\"claude\",\"overage\":true}}\n\
                 {{\"at\":{off},\"agent\":\"claude\",\"overage\":false}}\n"
            ),
        )
        .unwrap();
        env.write(
            "a.jsonl",
            &[
                msg("m1", "2026-12-21T20:10:00Z", "opus", "p", 1, 1),
                msg("m2", "2026-12-21T20:30:00Z", "opus", "p", 2, 2),
                msg("m3", "2026-12-21T20:45:00Z", "opus", "p", 4, 4),
            ]
            .concat(),
        );
        let h = history(&env.store());
        assert_eq!(
            rows(&h),
            [
                (H20, "claude-opus-5-5", "p", false, 2, 5, 5),
                (H20, "claude-opus-5-5", "p", true, 1, 2, 2),
            ]
        );
    }

    #[test]
    fn bad_lines_counted() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &format!(
                "garbage\n{}{{\"type\":\"user\"}}\n",
                msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1)
            ),
        );
        let s = env.store();
        let h = history(&s);
        assert_eq!(h.skipped_lines, 1);
        assert_eq!(h.rows.len(), 1);
        // Not counted again by a scan with nothing new.
        assert_eq!(history(&s).skipped_lines, 1);
    }

    #[test]
    fn query_prices_rows_and_lists_unpriced() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &[
                msg(
                    "m1",
                    "2026-12-21T20:00:00Z",
                    "claude-opus-5-5",
                    "p",
                    1_000,
                    100,
                ),
                msg("m2", "2026-12-21T20:00:00Z", "mystery-2", "p", 1, 1),
                msg("m3", "2026-12-21T21:00:00Z", "mystery-1", "p", 1, 1),
                msg("m4", "2026-12-21T22:00:00Z", "mystery-0", "p", 1, 1),
            ]
            .concat(),
        );
        let s = env.store();
        s.scan().unwrap();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "claude-opus-5-5".to_string(),
            vibe_config::config::ModelPrice::new(3.0, 15.0),
        );
        let h = s.query(H20, H20 + 2, &Pricing::new(&overrides));
        let got: Vec<_> = h
            .rows
            .iter()
            .map(|r| (r.hour, r.model.as_str(), r.cost_usd_micros))
            .collect();
        // 1000 × $3 + 100 × $15 = 4500 µ$; 22:00 is out of range.
        assert_eq!(
            got,
            [
                (H20, "claude-opus-5-5", Some(4_500)),
                (H20, "mystery-2", None),
                (H20 + 1, "mystery-1", None),
            ]
        );
        assert_eq!(h.unpriced_models, ["mystery-1", "mystery-2"]);
    }

    #[test]
    fn shrunk_file_rescans_without_double_count() {
        let env = Env::new();
        let (a, b) = (
            msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
            msg("m2", "2026-12-21T20:10:00Z", "opus", "p", 2, 2),
        );
        env.write("a.jsonl", &format!("junk\n{a}{b}"));
        let s = env.store();
        assert_eq!(history(&s).skipped_lines, 1);
        // Rewritten shorter: one old message, one new.
        let c = msg("m3", "2026-12-21T20:20:00Z", "opus", "p", 4, 4);
        env.write("a.jsonl", &format!("junk\n{c}"));
        let h = history(&s);
        assert_eq!(rows(&h), [(H20, "claude-opus-5-5", "p", false, 3, 7, 7)]);
        assert_eq!(h.skipped_lines, 1);
    }

    #[test]
    fn persists_and_reloads() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        );
        let first = history(&env.store());
        assert!(env.state().join("usage/claude.json").is_file());

        // A new store (a restart) has the rows without reading anything:
        // the transcript, garbled in place, isn't opened again.
        let text = std::fs::read_to_string(env.file("a.jsonl")).unwrap();
        let mtime = std::fs::metadata(env.file("a.jsonl"))
            .unwrap()
            .modified()
            .unwrap();
        env.write("a.jsonl", &text.replacen('{', "#", 1));
        File::options()
            .write(true)
            .open(env.file("a.jsonl"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let s = env.store();
        let again = s.query(0, u64::MAX, &Pricing::new(&BTreeMap::new()));
        assert_eq!(again.rows, first.rows);
        let again = history(&s);
        assert_eq!((again.rows.clone(), again.skipped_lines), (first.rows, 0));

        // A later message still dedups against the saved ones.
        env.append(
            "a.jsonl",
            &msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        );
        assert_eq!(history(&s).rows[0].messages, 1);

        // Another version is read again from scratch.
        let path = env.state().join("usage/claude.json");
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["version"] = 999.into();
        std::fs::write(&path, raw.to_string()).unwrap();
        let h = history(&env.store());
        // The garbled first line now counts as skipped.
        assert_eq!((h.rows[0].messages, h.skipped_lines), (1, 1));
        // No temp file is left behind.
        let names: Vec<_> = std::fs::read_dir(env.state().join("usage"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["claude.json"]);
    }

    #[test]
    fn deleted_transcripts_keep_their_usage() {
        let env = Env::new();
        env.write(
            "a.jsonl",
            &msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        );
        let s = env.store();
        history(&s);
        std::fs::remove_file(env.file("a.jsonl")).unwrap();
        let h = history(&s);
        assert_eq!(rows(&h), [(H20, "claude-opus-5-5", "p", false, 1, 1, 1)]);
        let saved = Db::load(&env.state().join("usage/claude.json"));
        assert!(saved.files.is_empty());
    }

    #[test]
    fn reads_nested_transcripts_only() {
        let env = Env::new();
        let sub = env.root().join("-home-u-p/sess/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join("agent-1.jsonl"),
            msg("m1", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        )
        .unwrap();
        std::fs::write(
            sub.join("notes.txt"),
            msg("m2", "2026-12-21T20:00:00Z", "opus", "p", 1, 1),
        )
        .unwrap();
        assert_eq!(history(&env.store()).rows[0].messages, 1);
    }

    #[test]
    fn no_root_or_a_missing_one_is_empty() {
        let env = Env::new();
        let s = UsageStore::open(None, &env.state());
        assert_eq!(history(&s), UsageHistory::default());
        let s = UsageStore::open(Some(env.tmp.path().join("nope")), &env.state());
        let h = history(&s);
        assert!(h.rows.is_empty());
        assert!(!env.state().join("usage/claude.json").exists());
    }
}
