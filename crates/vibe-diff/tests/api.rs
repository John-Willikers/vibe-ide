//! Behavioral tests: highlighting, expansion, options, guards, performance.

use std::time::{Duration, Instant};

use vibe_diff::{
    Block, DiffOptions, HUGE_LINES, Language, TOO_LARGE_BYTES, all_added, all_removed, diff_text,
    file_diff, highlight, highlight_opt, highlight_with_timeout, style,
};
use vibe_proto::{DiffMode, DiffRow, FileStatus, RowKind, Span, SplitRow};

/// `(style, text)` for each syntax span of `line`.
fn styled<'a>(line: &'a str, spans: &[Span]) -> Vec<(u16, &'a str)> {
    spans
        .iter()
        .filter(|s| !s.emphasis)
        .map(|s| (s.style, &line[s.start as usize..s.end as usize]))
        .collect()
}

fn rust_opts() -> DiffOptions {
    DiffOptions {
        language: Some(Language::Rust),
        ..DiffOptions::default()
    }
}

#[test]
fn rust_highlight_styles() {
    let src = "// hi\nfn main() {\n    let s = \"x\";\n}\n";
    let lines: Vec<&str> = src.lines().collect();
    let hl = highlight(Language::Rust, src);
    assert_eq!(hl.len(), 4);
    assert_eq!(styled(lines[0], &hl[0]), [(style::COMMENT, "// hi")]);
    assert_eq!(hl[0][0].start, 0);
    let l1 = styled(lines[1], &hl[1]);
    assert!(l1.contains(&(style::KEYWORD, "fn")), "{l1:?}");
    assert!(l1.contains(&(style::FUNCTION, "main")), "{l1:?}");
    let l2 = styled(lines[2], &hl[2]);
    assert!(l2.contains(&(style::KEYWORD, "let")), "{l2:?}");
    assert!(l2.contains(&(style::STRING, "\"x\"")), "{l2:?}");
    // Byte positions: `let` at 4..7, string at 12..15.
    let let_span = hl[2].iter().find(|s| s.style == style::KEYWORD).unwrap();
    assert_eq!((let_span.start, let_span.end), (4, 7));
    let str_span = hl[2].iter().find(|s| s.style == style::STRING).unwrap();
    assert_eq!((str_span.start, str_span.end), (12, 15));
}

#[test]
fn python_highlight_styles() {
    let src = "# note\ndef f(x):\n    return \"s\"\n";
    let lines: Vec<&str> = src.lines().collect();
    let hl = highlight(Language::Python, src);
    assert_eq!(styled(lines[0], &hl[0]), [(style::COMMENT, "# note")]);
    assert!(styled(lines[1], &hl[1]).contains(&(style::KEYWORD, "def")));
    let l2 = styled(lines[2], &hl[2]);
    assert!(l2.contains(&(style::KEYWORD, "return")), "{l2:?}");
    assert!(l2.contains(&(style::STRING, "\"s\"")), "{l2:?}");
}

#[test]
fn multiline_comment_spans_each_line_without_terminators() {
    let src = "/* a\r\n b */\r\nfn x() {}\r\n";
    let hl = highlight(Language::Rust, src);
    assert_eq!(hl.len(), 3);
    assert_eq!(hl[0], [span(0, 4, style::COMMENT)]);
    assert_eq!(hl[1], [span(0, 5, style::COMMENT)]);
}

fn span(start: u32, end: u32, style: u16) -> Span {
    Span {
        start,
        end,
        style,
        emphasis: false,
    }
}

#[test]
fn unknown_language_has_no_spans() {
    assert_eq!(Language::from_path("notes.unknownext"), None);
    assert_eq!(Language::from_path("Makefile"), None);
    let hl = highlight_opt(None, "fn main() {}\nlet x;\n");
    assert_eq!(hl, vec![Vec::<Span>::new(), Vec::new()]);
    let fd = file_diff(
        "notes.unknownext",
        None,
        FileStatus::Modified,
        b"fn a() {}\n",
        b"fn b() {}\n",
        DiffMode::Unified,
        &DiffOptions::default(),
    );
    assert!(
        fd.rows
            .iter()
            .flat_map(|r| &r.highlights)
            .all(|s| s.emphasis)
    );
}

#[test]
fn language_from_path() {
    for (p, l) in [
        ("src/main.rs", Language::Rust),
        ("a/b.PY", Language::Python),
        ("x.tsx", Language::Tsx),
        ("x.ts", Language::TypeScript),
        ("index.mjs", Language::JavaScript),
        ("Cargo.lock", Language::Toml),
        ("Cargo.toml", Language::Toml),
        ("ci.yml", Language::Yaml),
        ("run.sh", Language::Bash),
        (".bashrc", Language::Bash),
        ("main.go", Language::Go),
        ("a.json", Language::Json),
        ("s.css", Language::Css),
        ("i.html", Language::Html),
    ] {
        assert_eq!(Language::from_path(p), Some(l), "{p}");
    }
}

#[test]
fn garbage_source_never_panics() {
    for lang in Language::ALL {
        let hl = highlight(lang, "\u{0}\u{1}}}}{{{ \"unterminated\n'''\n\t\t🎉 /*");
        assert_eq!(hl.len(), 3);
    }
    assert!(highlight(Language::Rust, "").is_empty());
}

#[test]
fn rows_carry_side_specific_syntax_and_emphasis() {
    let old = "fn a() {\n    let n = 1;\n}\n";
    let new = "fn a() {\n    let n = \"one\";\n}\n";
    let td = diff_text(old, new, &rust_opts());
    let rows = td.to_unified();
    let removed = rows.iter().find(|r| r.kind == RowKind::Removed).unwrap();
    let added = rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
    // Old side: `1` is a number-ish literal; new side: a string.
    assert!(styled(&added.text, &added.highlights).contains(&(style::STRING, "\"one\"")));
    assert!(
        !styled(&removed.text, &removed.highlights)
            .iter()
            .any(|(s, _)| *s == style::STRING)
    );
    // Emphasis spans come after syntax spans and mark the changed literal.
    let emph: Vec<&Span> = added.highlights.iter().filter(|s| s.emphasis).collect();
    assert_eq!(emph.len(), 1);
    assert_eq!(
        &added.text[emph[0].start as usize..emph[0].end as usize],
        "\"one\""
    );
    assert_eq!(emph[0].style, 0);
    let first_emph = added.highlights.iter().position(|s| s.emphasis).unwrap();
    assert!(added.highlights[first_emph..].iter().all(|s| s.emphasis));
    // Context rows are highlighted too.
    let ctx = rows.iter().find(|r| r.kind == RowKind::Context).unwrap();
    assert!(styled(&ctx.text, &ctx.highlights).contains(&(style::KEYWORD, "fn")));
}

fn numbered(n: usize) -> String {
    (1..=n).map(|i| format!("let v{i} = {i};\n")).collect()
}

#[test]
fn expand_collapsed_region() {
    let old = numbered(30);
    let new = old.replace("let v15 = 15;", "let v15 = 150;");
    let td = diff_text(&old, &new, &rust_opts());
    let rows = td.to_unified();
    let (o, n, count) = rows
        .iter()
        .find_map(|r| match r.kind {
            RowKind::Collapsed { count } => Some((r.old_line.unwrap(), r.new_line.unwrap(), count)),
            _ => None,
        })
        .unwrap();
    assert_eq!((o, n, count), (1, 1, 11));
    let expanded = td.expand_unified(o, n, count);
    assert_eq!(expanded.len(), 11);
    assert!(expanded.iter().all(|r| r.kind == RowKind::Context));
    assert_eq!(expanded[0].text, "let v1 = 1;");
    assert_eq!(
        (expanded[10].old_line, expanded[10].new_line),
        (Some(11), Some(11))
    );
    assert!(styled(&expanded[0].text, &expanded[0].highlights).contains(&(style::KEYWORD, "let")));

    // Partial expansion and clamping to the collapsed block.
    assert_eq!(td.expand_unified(o, n, 3).len(), 3);
    assert_eq!(
        td.expand_unified(5, 5, 100).len(),
        7,
        "clamped to the block end"
    );
    assert_eq!(td.expand_unified(29, 29, 100).len(), 2);
    // Stale or invalid ranges yield nothing: past the end, line 0, inside
    // a hunk (the changed line 15), or misaligned old/new starts.
    assert!(td.expand_unified(500, 500, 3).is_empty());
    assert!(td.expand_unified(0, 0, 3).is_empty());
    assert!(td.expand_unified(15, 15, 1).is_empty());
    assert!(td.expand_unified(13, 13, 1).is_empty());
    assert!(td.expand_unified(2, 3, 1).is_empty());
    assert!(td.expand_split(15, 15, 1).is_empty());

    let split = td.expand_split(o, n, 2);
    assert_eq!(split.len(), 2);
    match &split[1] {
        SplitRow::Pair {
            left: Some(l),
            right: Some(r),
        } => {
            assert_eq!(l.text, "let v2 = 2;");
            assert_eq!(l, r);
        }
        other => panic!("{other:?}"),
    }

    // Expanding every collapsed region reproduces the full-file diff.
    let mut stitched: Vec<DiffRow> = Vec::new();
    for r in rows {
        match r.kind {
            RowKind::Collapsed { count } => {
                stitched.extend(td.expand_unified(r.old_line.unwrap(), r.new_line.unwrap(), count))
            }
            RowKind::HunkHeader => {}
            _ => stitched.push(r),
        }
    }
    let full = diff_text(
        &old,
        &new,
        &DiffOptions {
            full: true,
            ..rust_opts()
        },
    )
    .to_unified();
    let full: Vec<DiffRow> = full
        .into_iter()
        .filter(|r| r.kind != RowKind::HunkHeader)
        .collect();
    assert_eq!(stitched, full);
}

#[test]
fn full_and_context_options() {
    let old = numbered(30);
    let new = old.replace("let v15 = 15;", "let v15 = 150;");
    let full = diff_text(
        &old,
        &new,
        &DiffOptions {
            full: true,
            ..DiffOptions::default()
        },
    );
    assert_eq!(full.blocks().len(), 1);
    assert!(matches!(full.blocks()[0], Block::Hunk(_)));
    assert_eq!(full.to_unified().len(), 1 + 31);

    let zero = diff_text(
        &old,
        &new,
        &DiffOptions {
            context: 0,
            ..DiffOptions::default()
        },
    );
    let rows = zero.to_unified();
    assert_eq!(rows[1].text, "@@ -15 +15 @@");
    assert_eq!(rows.len(), 1 + 1 + 2 + 1);
    assert_eq!((zero.additions(), zero.deletions()), (1, 1));

    // Changes closer than 2*context share a hunk.
    let near = old
        .replace("let v10 = 10;", "x")
        .replace("let v16 = 16;", "y");
    let td = diff_text(&old, &near, &DiffOptions::default());
    let hunks = td
        .blocks()
        .iter()
        .filter(|b| matches!(b, Block::Hunk(_)))
        .count();
    assert_eq!(hunks, 1);
    let far = old
        .replace("let v3 = 3;", "x")
        .replace("let v20 = 20;", "y");
    let td = diff_text(&old, &far, &DiffOptions::default());
    let hunks = td
        .blocks()
        .iter()
        .filter(|b| matches!(b, Block::Hunk(_)))
        .count();
    assert_eq!(hunks, 2);

    let same = diff_text(&old, &old, &DiffOptions::default());
    assert!(same.is_unchanged());
}

#[test]
fn highlight_timeout_yields_no_spans() {
    let src = numbered(20_000);
    let hl = highlight_with_timeout(Language::Rust, &src, Duration::ZERO);
    assert_eq!(hl.len(), 20_000);
    assert!(hl.iter().all(Vec::is_empty));
    // The same source within budget is highlighted.
    let hl = highlight_with_timeout(Language::Rust, &src, Duration::from_secs(60));
    assert!(!hl[0].is_empty());
}

/// Deterministic pseudo-random words, so lines are long and dissimilar.
fn noise_line(seed: u64, len: usize) -> String {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut line = String::new();
    while line.len() < len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        line.push_str(&format!("w{:x} ", x >> 40));
    }
    line.truncate(len);
    line
}

#[test]
fn pathological_word_diff_is_bounded() {
    // Uneven block (similarity-pairing path): 40 removed × 60 added lines
    // of ~1.9 KB, all dissimilar: 2400 candidate comparisons, ~9 MB.
    let uneven_old: String = (0..40).map(|i| noise_line(i, 1900) + "\n").collect();
    let uneven_new: String = (0..60).map(|i| noise_line(1000 + i, 1900) + "\n").collect();
    // Equal-count block (positional path): 600 × 600 long lines.
    let even_old: String = (0..600)
        .map(|i| noise_line(5000 + i, 1900) + "\n")
        .collect();
    let even_new: String = (0..600)
        .map(|i| noise_line(9000 + i, 1900) + "\n")
        .collect();
    for (old, new) in [(&uneven_old, &uneven_new), (&even_old, &even_new)] {
        let t = Instant::now();
        let td = diff_text(old, new, &DiffOptions::default());
        let elapsed = t.elapsed();
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert!(td.additions() > 0);
        // Dissimilar lines never get emphasis.
        let rows = td.to_unified();
        assert!(
            rows.iter()
                .all(|r| r.highlights.iter().all(|s| !s.emphasis))
        );
    }
}

#[test]
fn all_added_and_removed_are_highlighted() {
    let src = "fn main() {}\n";
    let added = all_added(src, &rust_opts()).to_unified();
    assert_eq!(added[0].text, "@@ -0,0 +1 @@");
    assert_eq!(added[1].kind, RowKind::Added);
    assert!(styled(&added[1].text, &added[1].highlights).contains(&(style::KEYWORD, "fn")));
    let removed = all_removed(src, &rust_opts()).to_split();
    match &removed[1] {
        SplitRow::Pair {
            left: Some(l),
            right: None,
        } => assert!(styled(&l.text, &l.highlights).contains(&(style::KEYWORD, "fn"))),
        other => panic!("{other:?}"),
    }
    assert!(all_added("", &rust_opts()).to_unified().is_empty());
}

#[test]
fn huge_files_skip_highlight_and_word_diff() {
    let old = numbered(HUGE_LINES + 10);
    let new = old.replace("let v7 = 7;", "let v7 = 8;");
    let td = diff_text(&old, &new, &rust_opts());
    assert!(td.degraded());
    let rows = td.to_unified();
    assert!(rows.iter().any(|r| r.kind == RowKind::Added));
    assert!(rows.iter().all(|r| r.highlights.is_empty()));
}

#[test]
fn too_large_and_binary_guards() {
    let big = vec![b'a'; TOO_LARGE_BYTES + 1];
    let fd = file_diff(
        "a.txt",
        None,
        FileStatus::Modified,
        b"a\n",
        &big,
        DiffMode::Unified,
        &DiffOptions::default(),
    );
    assert!(fd.too_large && !fd.binary && fd.rows.is_empty() && fd.split.is_empty());
    assert!(
        diff_text(
            "",
            std::str::from_utf8(&big).unwrap(),
            &DiffOptions::default()
        )
        .too_large()
    );

    let mut late_nul = vec![b'a'; 9000];
    late_nul.push(0);
    let fd = file_diff(
        "a.txt",
        None,
        FileStatus::Modified,
        b"a\n",
        &late_nul,
        DiffMode::Unified,
        &DiffOptions::default(),
    );
    assert!(!fd.binary, "NUL after the sniff window is not binary");
    let fd = file_diff(
        "a.png",
        None,
        FileStatus::Added,
        b"",
        b"\x89PNG\0",
        DiffMode::SideBySide,
        &DiffOptions::default(),
    );
    assert!(fd.binary && fd.split.is_empty());
}

#[test]
fn invalid_utf8_is_lossy_not_fatal() {
    let fd = file_diff(
        "a.txt",
        None,
        FileStatus::Modified,
        b"ok\n",
        b"ok\n\xff\xfe\n",
        DiffMode::Unified,
        &DiffOptions::default(),
    );
    assert!(!fd.binary);
    assert!(
        fd.rows
            .iter()
            .any(|r| r.kind == RowKind::Added && r.text.contains('\u{FFFD}'))
    );
}

/// ~10k lines of ordinary Rust (~30 bytes/line) with 100 scattered
/// modified lines plus 50 inserted ones. Release target is < 100 ms (see
/// `perf_release_budget`); debug builds get a generous bound.
fn perf_case() -> (String, String) {
    let mut old = String::new();
    let mut new = String::new();
    for i in 0..1250 {
        let item = [
            format!("/// Doc comment for item {i}.\n"),
            format!("pub fn item_{i}(x: u32) -> u32 {{\n"),
            format!("    let y = x + {i};\n"),
            "    if y > 10 {\n".to_owned(),
            "        return y * 2; // fast path\n".to_owned(),
            "    }\n".to_owned(),
            "    y\n".to_owned(),
            "}\n".to_owned(),
        ];
        for (k, line) in item.iter().enumerate() {
            old.push_str(line);
            // Every 12.5th item (100 total): modify `let y`, and every
            // 25th also insert a line after it.
            if k == 2 && i % 25 == 12 {
                new.push_str(&format!("    let y = x - {i} * 3;\n"));
                new.push_str("    log::debug!(\"y = {y}\");\n");
            } else if k == 2 && i % 25 == 0 {
                new.push_str(&format!("    let y = x.saturating_add({i});\n"));
            } else {
                new.push_str(line);
            }
        }
    }
    (old, new)
}

fn time_case() -> std::time::Duration {
    let (old, new) = perf_case();
    let t = Instant::now();
    let td = diff_text(&old, &new, &rust_opts());
    let rows = td.to_unified();
    let split = td.to_split();
    let elapsed = t.elapsed();
    assert_eq!(td.deletions(), 100);
    assert_eq!(td.additions(), 150);
    assert!(!rows.is_empty() && !split.is_empty());
    assert!(rows.iter().any(|r| r.highlights.iter().any(|s| s.emphasis)));
    elapsed
}

#[test]
fn perf_10k_lines_debug_bound() {
    let elapsed = time_case();
    assert!(elapsed.as_secs_f64() < 2.0, "took {elapsed:?}");
}

/// `cargo test -p vibe-diff --release -- --ignored perf_release_budget`
/// Target is < 100 ms; the assertion uses the median of 3 runs and a
/// 200 ms bound so a busy machine does not make it flaky.
#[test]
#[ignore = "timing; run in release"]
fn perf_release_budget() {
    let _ = time_case(); // warm the grammar/query caches
    let mut runs: Vec<Duration> = (0..3).map(|_| time_case()).collect();
    runs.sort();
    let median = runs[1];
    eprintln!("10k-line diff + highlight: median {median:?} of {runs:?}");
    assert!(median.as_millis() < 200, "median {median:?}");
}
