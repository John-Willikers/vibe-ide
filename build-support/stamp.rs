// Build stamping, shared by the build scripts of vibe-gui and vibed
// (`include!`d, so it is plain functions and no `use` of its own).
//
// CI sets `VIBE_BUILD` (the CI run number) and `VIBE_COMMIT` (the commit
// sha); local builds have no build number and take the commit from git.
// The values reach the crate as `VIBE_BUILD_NUMBER`, `VIBE_BUILD_COMMIT`
// and `VIBE_BUILD_TIME` (unix seconds), read by `vibe_proto::build_info!`.

fn stamp_build() {
    println!("cargo:rerun-if-env-changed=VIBE_BUILD");
    println!("cargo:rerun-if-env-changed=VIBE_COMMIT");
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../../build-support/stamp.rs").display()
    );

    let build = std::env::var("VIBE_BUILD")
        .ok()
        .and_then(|b| b.trim().parse::<u64>().ok());
    if let Some(b) = build {
        println!("cargo:rustc-env=VIBE_BUILD_NUMBER={b}");
    }

    let from_env = std::env::var("VIBE_COMMIT")
        .ok()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| is_sha(c));
    let commit = from_env.or_else(|| git_commit(&manifest_dir));
    if let Some(c) = commit {
        println!("cargo:rustc-env=VIBE_BUILD_COMMIT={c}");
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=VIBE_BUILD_TIME={now}");
}

fn is_sha(c: &str) -> bool {
    (7..=40).contains(&c.len()) && c.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// `git rev-parse HEAD` in `dir`, re-run when HEAD moves. `None` outside a
/// git checkout or without git.
fn git_commit(dir: &std::path::Path) -> Option<String> {
    let git = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let sha = git(&["rev-parse", "HEAD"]).filter(|s| is_sha(s))?;
    // HEAD, the branch it points at and packed-refs: a commit or checkout
    // changes one of them.
    let mut watch = vec!["HEAD".to_string(), "packed-refs".to_string()];
    if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch.push(r);
    }
    for w in watch {
        if let Some(p) = git(&["rev-parse", "--git-path", &w]) {
            // Relative to `dir` unless git printed an absolute path.
            let p = dir.join(p);
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    }
    Some(sha)
}
