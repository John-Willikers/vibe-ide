//! Golden tests: `fixtures/<case>/{old,new}.<ext>` diffed and rendered as
//! text, compared with `expected_unified.txt` / `expected_split.txt`.
//! Run with `UPDATE_GOLDEN=1` to rewrite the expectations (then review
//! every changed golden by eye).

use std::fs;
use std::path::{Path, PathBuf};

use vibe_diff::{DiffOptions, file_diff, render_split_for_test, render_unified_for_test};
use vibe_proto::{DiffMode, FileDiff, FileStatus};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn side(dir: &Path, stem: &str) -> (String, Vec<u8>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_stem().and_then(|s| s.to_str()) == Some(stem) {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            return (name, fs::read(&path).unwrap());
        }
    }
    panic!("{}: no {stem}.* fixture", dir.display());
}

fn header(fd: &FileDiff) -> String {
    let mut h = String::new();
    for (flag, name) in [
        (fd.binary, "binary"),
        (fd.too_large, "too large"),
        (fd.old_no_newline_at_eof, "old: no newline at end of file"),
        (fd.new_no_newline_at_eof, "new: no newline at end of file"),
    ] {
        if flag {
            h.push_str(&format!("# {name}\n"));
        }
    }
    h
}

fn check(dir: &Path, file: &str, actual: &str, failures: &mut Vec<String>) {
    let path = dir.join(file);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_default();
    if expected != actual {
        failures.push(format!(
            "{}:\n--- expected\n{expected}--- actual\n{actual}",
            path.display()
        ));
    }
}

#[test]
fn golden_fixtures() {
    let mut cases: Vec<_> = fs::read_dir(fixtures())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    cases.sort();
    assert!(cases.len() >= 14, "fixtures missing");

    let mut failures = Vec::new();
    for dir in &cases {
        let case = dir.file_name().unwrap().to_str().unwrap();
        let (_, old) = side(dir, "old");
        let (new_name, new) = side(dir, "new");
        let status = match case {
            "new_file" => FileStatus::Added,
            "deleted_file" => FileStatus::Deleted,
            _ => FileStatus::Modified,
        };
        let opts = DiffOptions::default();
        let uni = file_diff(
            &new_name,
            None,
            status.clone(),
            &old,
            &new,
            DiffMode::Unified,
            &opts,
        );
        let split = file_diff(
            &new_name,
            None,
            status,
            &old,
            &new,
            DiffMode::SideBySide,
            &opts,
        );
        assert!(
            uni.split.is_empty() && split.rows.is_empty(),
            "{case}: wrong layout filled"
        );
        check(
            dir,
            "expected_unified.txt",
            &(header(&uni) + &render_unified_for_test(&uni.rows)),
            &mut failures,
        );
        check(
            dir,
            "expected_split.txt",
            &(header(&split) + &render_split_for_test(&split.split)),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
