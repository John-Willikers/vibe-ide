//! The Docker sandbox: a [`RunPlan`] as the [`Launch`] the daemon runs in
//! a PTY (so the user watches every step live): plain `docker` argv, no
//! host shell, so it works the same on Linux, macOS and Windows.
//!
//! The launch:
//! 1. creates the session's network when missing (sessions don't see each
//!    other, and two of them can both listen on port 3000);
//! 2. builds the plan's derived image when it has setup steps and the image
//!    isn't cached yet ([`derived_image`]: tagged by a hash of its
//!    Dockerfile, so it's built once per distinct setup);
//! 3. removes a leftover container of the same name;
//! 4. hands the terminal to `docker run --rm` with the worktree on [`WORK_DIR`] (and on
//!    its session's own path, where commands run: see
//!    [`crate::session_work_dir`]), the
//!    project's cache on [`CACHE_DIR`], the host user's uid (files written
//!    to the worktree stay the user's), resource limits, labels for
//!    clean-up, and the ports published on the host's loopback only.
//!
//! No host credentials go in: no `~/.ssh`, no `gh` token, no agent env.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::modules::RunPlan;
use crate::{CACHE_DIR, WORK_DIR, session_work_dir};

/// Label on everything a daemon creates; value: its owner id.
pub const OWNER_LABEL: &str = "vibe.run.owner";
/// Label with the session id.
pub const SESSION_LABEL: &str = "vibe.run.session";
/// Repository of derived images.
pub const IMAGE_REPO: &str = "vibe-run";

/// Where and how to run a plan.
#[derive(Debug, Clone)]
pub struct Sandbox<'a> {
    /// The `docker` program.
    pub docker: &'a Path,
    /// Container name (one per session).
    pub container: &'a str,
    /// Docker network (one per session).
    pub network: &'a str,
    /// Identifies the daemon (state dir) for [`OWNER_LABEL`].
    pub owner: &'a str,
    pub session_id: &'a str,
    pub worktree: &'a Path,
    /// The project's cache dir on the host (mounted on [`CACHE_DIR`]).
    pub cache: &'a Path,
    /// Dir for derived images' Dockerfiles (`<dir>/<hash>/Dockerfile`).
    pub images: &'a Path,
    /// Run as this `uid:gid`.
    pub user: Option<(u32, u32)>,
    /// `--cpus`.
    pub cpus: Option<String>,
    /// `--memory`, e.g. `8g`.
    pub memory: Option<String>,
    /// `(host_port, container_port)` pairs, published on 127.0.0.1.
    pub ports: &'a [(u16, u16)],
    /// `(host path, container path)` mounted read-only over the others
    /// (e.g. the worktree's `.git` link).
    pub readonly: &'a [(&'a Path, &'a str)],
}

/// The derived image for a plan with setup steps: `(tag, Dockerfile)`.
pub fn derived_image(plan: &RunPlan) -> Option<(String, String)> {
    if plan.setup.is_empty() {
        return None;
    }
    let mut df = format!("FROM {}\n", plan.image);
    for step in &plan.setup {
        // One RUN per step: each is its own cached layer.
        let _ = writeln!(df, "RUN {}", step.replace('\n', " \\\n    "));
    }
    let hash = Sha256::digest(df.as_bytes());
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    Some((format!("{IMAGE_REPO}:{hex}"), df))
}

/// The tag of a Dockerfile-built image (one per container and target).
pub fn dockerfile_tag(container: &str, target: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect()
    };
    format!("{IMAGE_REPO}-df:{}-{}", clean(container), clean(target))
}

/// The image the container runs (for a Dockerfile plan: [`dockerfile_tag`]).
pub fn image_in(plan: &RunPlan, container: &str) -> String {
    if plan.dockerfile.is_some() {
        return dockerfile_tag(container, &plan.target);
    }
    image_for(plan)
}

/// The image the container runs, for plans without a Dockerfile.
pub fn image_for(plan: &RunPlan) -> String {
    derived_image(plan)
        .map(|(tag, _)| tag)
        .unwrap_or_else(|| plan.image.clone())
}

/// One step of a [`Launch`], run on the host without a shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// Print `▶ text` (bold).
    Say(String),
    /// Run `argv`. `quiet`: its output is discarded. A failure ends the
    /// launch with its exit code unless `may_fail`.
    Run {
        argv: Vec<String>,
        quiet: bool,
        may_fail: bool,
    },
    /// Run `then` only when `probe` (run quietly) fails.
    Unless { probe: Vec<String>, then: Vec<Step> },
}

/// What the daemon runs in the run terminal: the [`Step`]s, then `run`
/// (the `docker run`), which takes over the terminal. Plain argv
/// throughout, so no host shell (none on Windows) and no host-side quoting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub steps: Vec<Step>,
    pub run: Vec<String>,
}

impl Step {
    fn run(argv: Vec<String>) -> Self {
        Step::Run {
            argv,
            quiet: false,
            may_fail: false,
        }
    }
}

/// The host-side launch for `plan`. Writes nothing itself: the caller
/// writes [`derived_image`]'s Dockerfile to
/// `sandbox.images/<hash>/Dockerfile` first.
///
/// 1. the session's network, created when `network inspect` fails;
/// 2. the derived image, built when `image inspect` fails;
/// 3. a Dockerfile plan's image, built every run;
/// 4. `rm -f` of a leftover container (failure ignored);
/// 5. the banner, then `docker run`.
pub fn launch(plan: &RunPlan, sb: &Sandbox<'_>) -> Option<Launch> {
    let command = plan.command()?;
    let d = sb.docker.to_string_lossy().into_owned();
    let docker = |args: &[&str]| -> Vec<String> {
        std::iter::once(d.clone())
            .chain(args.iter().map(|a| a.to_string()))
            .collect()
    };
    let owner = format!("{OWNER_LABEL}={}", sb.owner);
    let session = format!("{SESSION_LABEL}={}", sb.session_id);
    let mut steps = vec![Step::Unless {
        probe: docker(&["network", "inspect", sb.network]),
        then: vec![Step::Run {
            argv: docker(&[
                "network", "create", "--label", &owner, "--label", &session, sb.network,
            ]),
            quiet: true,
            may_fail: false,
        }],
    }];
    if let Some((tag, _)) = derived_image(plan) {
        let hash = tag.rsplit(':').next().unwrap_or_default();
        let dir = sb.images.join(hash).to_string_lossy().into_owned();
        steps.push(Step::Unless {
            probe: docker(&["image", "inspect", &tag]),
            then: vec![
                Step::Say(format!("Preparing image {tag} (once)")),
                Step::run(docker(&["build", "--label", &owner, "-t", &tag, &dir])),
            ],
        });
    }
    if let Some(df) = &plan.dockerfile {
        let file = sb.worktree.join(df);
        let context = file.parent().unwrap_or(sb.worktree).to_path_buf();
        let tag = dockerfile_tag(sb.container, &plan.target);
        steps.push(Step::Say(format!("Building the image from {df}")));
        steps.push(Step::run(docker(&[
            "build",
            "--label",
            &owner,
            "-t",
            &tag,
            "-f",
            &file.to_string_lossy(),
            &context.to_string_lossy(),
        ])));
    }
    steps.push(Step::Run {
        argv: docker(&["rm", "-f", sb.container]),
        quiet: true,
        may_fail: true,
    });
    steps.push(Step::Say(format!(
        "Running {} in {}",
        plan.target,
        image_in(plan, sb.container)
    )));

    let work = session_work_dir(sb.session_id);
    let mut run: Vec<String> = docker(&[
        "run",
        "--rm",
        "-it",
        "--init",
        "--name",
        sb.container,
        "--network",
        sb.network,
        "--label",
        &owner,
        "--label",
        &session,
    ]);
    run.extend([
        "-v".into(),
        format!("{}:{WORK_DIR}", sb.worktree.display()),
        "-v".into(),
        format!("{}:{work}", sb.worktree.display()),
        "-v".into(),
        format!("{}:{CACHE_DIR}", sb.cache.display()),
        "-w".into(),
        work.clone(),
        "-e".into(),
        format!("HOME={CACHE_DIR}/home"),
        "-e".into(),
        format!("CARGO_HOME={CACHE_DIR}/cargo"),
    ]);
    for (host, container) in sb.readonly {
        run.extend(["-v".into(), format!("{}:{container}:ro", host.display())]);
        // The same over the session's own path of the worktree.
        if let Some(rest) = container.strip_prefix(WORK_DIR)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            run.extend(["-v".into(), format!("{}:{work}{rest}:ro", host.display())]);
        }
    }
    if let Some((uid, gid)) = sb.user {
        run.extend(["--user".into(), format!("{uid}:{gid}")]);
    }
    if let Some(c) = &sb.cpus {
        run.extend(["--cpus".into(), c.clone()]);
    }
    if let Some(m) = &sb.memory {
        run.extend(["--memory".into(), m.clone()]);
    }
    for (k, v) in &plan.env {
        run.extend(["-e".into(), format!("{k}={v}")]);
    }
    for (host, container) in sb.ports {
        run.extend(["-p".into(), format!("127.0.0.1:{host}:{container}")]);
    }
    run.push(image_in(plan, sb.container));
    // The container's own shell runs the commands.
    run.extend(["sh".into(), "-c".into(), command]);
    Some(Launch { steps, run })
}

/// The cache dirs [`launch`]'s container expects inside `cache` (create
/// them, as the user, before running).
pub const CACHE_SUBDIRS: &[&str] = &["home", "cargo", "target"];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, plan};
    use std::path::PathBuf;

    fn sandbox<'a>(
        paths: &'a (PathBuf, PathBuf, PathBuf, PathBuf),
        ports: &'a [(u16, u16)],
    ) -> Sandbox<'a> {
        Sandbox {
            docker: &paths.0,
            container: "vibe-run-abc",
            network: "vibe-run-abc",
            owner: "own1",
            session_id: "abc",
            worktree: &paths.1,
            cache: &paths.2,
            images: &paths.3,
            user: Some((1000, 1000)),
            cpus: Some("4".into()),
            memory: Some("8g".into()),
            ports,
            readonly: &[],
        }
    }

    fn paths() -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        (
            "/usr/bin/docker".into(),
            "/home/u/wt one".into(),
            "/home/u/.vibe/run-cache/p1".into(),
            "/home/u/.vibe/run-cache/images".into(),
        )
    }

    /// Flattened for assertions: steps' argvs and texts joined by spaces.
    fn text(l: &Launch) -> String {
        fn step(s: &Step, out: &mut Vec<String>) {
            match s {
                Step::Say(t) => out.push(format!("say {t}")),
                Step::Run { argv, .. } => out.push(argv.join(" ")),
                Step::Unless { probe, then } => {
                    out.push(format!("unless {}", probe.join(" ")));
                    then.iter().for_each(|s| step(s, out));
                }
            }
        }
        let mut out = Vec::new();
        l.steps.iter().for_each(|s| step(s, &mut out));
        out.push(format!("exec {}", l.run.join(" ")));
        out.join("\n")
    }

    #[test]
    fn server_launch_runs_the_container() {
        let p = plan(&parse("[[target]]\nname = \"web\"\nimage = \"node:22\"\nrun = \"npm start\"\nports = [{port = 3000}]\n").unwrap().targets[0]).unwrap();
        let paths = paths();
        let l = launch(&p, &sandbox(&paths, &[(41000, 3000)])).unwrap();
        assert_eq!(
            l.steps[0],
            Step::Unless {
                probe: ["/usr/bin/docker", "network", "inspect", "vibe-run-abc"]
                    .map(String::from)
                    .to_vec(),
                then: vec![Step::Run {
                    argv: [
                        "/usr/bin/docker",
                        "network",
                        "create",
                        "--label",
                        "vibe.run.owner=own1",
                        "--label",
                        "vibe.run.session=abc",
                        "vibe-run-abc"
                    ]
                    .map(String::from)
                    .to_vec(),
                    quiet: true,
                    may_fail: false,
                }],
            }
        );
        let s = text(&l);
        assert!(
            !s.contains("image inspect"),
            "no setup, no derived image: {s}"
        );
        assert!(s.contains("/usr/bin/docker rm -f vibe-run-abc"), "{s}");
        assert!(s.contains("say Running web in node:22"), "{s}");
        let run = l.run.join(" ");
        assert!(
            run.starts_with("/usr/bin/docker run --rm -it --init --name vibe-run-abc"),
            "{run}"
        );
        // Paths with spaces are single argv entries: nothing is quoted.
        assert!(l.run.contains(&"/home/u/wt one:/work".to_string()), "{run}");
        // Commands run from the session's own path (cargo keeps each
        // session's local crates apart in the shared target dir).
        let own = format!("/s/{}", sandbox(&paths, &[]).session_id);
        assert!(l.run.contains(&format!("/home/u/wt one:{own}")), "{run}");
        assert!(run.contains(&format!(" -w {own} ")), "{run}");
        assert!(
            run.contains("--user 1000:1000 --cpus 4 --memory 8g"),
            "{run}"
        );
        assert!(
            run.contains("-p 127.0.0.1:41000:3000 node:22 sh -c"),
            "{run}"
        );
        assert_eq!(l.run.last().unwrap(), "set -e\nnpm start");
        assert!(run.contains("--label vibe.run.owner=own1"), "{run}");
    }

    /// No host shell: the launch is argv only, on Windows paths too.
    #[test]
    fn launch_needs_no_host_shell() {
        let p = plan(&parse("[[target]]\nname = \"x\"\nimage = \"python:3.12-slim\"\nrun = \"python t.py\"\nsetup = [\"pip install x\"]\n").unwrap().targets[0]).unwrap();
        let paths: (PathBuf, PathBuf, PathBuf, PathBuf) = (
            r"C:\Program Files\Docker\Docker\resources\bin\docker.exe".into(),
            r"C:\Users\me\vibed\.worktrees\p\abc".into(),
            r"C:\Users\me\.vibe\run-cache\projects\p".into(),
            r"C:\Users\me\.vibe\run-cache\images".into(),
        );
        let l = launch(&p, &sandbox(&paths, &[])).unwrap();
        let docker = r"C:\Program Files\Docker\Docker\resources\bin\docker.exe";
        assert_eq!(l.run[0], docker);
        let mut argvs = vec![l.run.clone()];
        fn collect(s: &Step, out: &mut Vec<Vec<String>>) {
            match s {
                Step::Say(_) => {}
                Step::Run { argv, .. } => out.push(argv.clone()),
                Step::Unless { probe, then } => {
                    out.push(probe.clone());
                    then.iter().for_each(|s| collect(s, out));
                }
            }
        }
        l.steps.iter().for_each(|s| collect(s, &mut argvs));
        for argv in &argvs {
            assert_eq!(argv[0], docker, "every host program is docker: {argv:?}");
            assert!(!argv.iter().any(|a| a == "/bin/sh"), "{argv:?}");
        }
        assert!(
            l.run
                .contains(&r"C:\Users\me\vibed\.worktrees\p\abc:/work".to_string()),
            "{:?}",
            l.run
        );
    }

    #[test]
    fn readonly_mounts_cover_both_worktree_paths() {
        let p = plan(
            &parse("[[target]]\nname = \"x\"\nimage = \"alpine\"\nrun = \"t\"\n")
                .unwrap()
                .targets[0],
        )
        .unwrap();
        let paths = paths();
        let git = PathBuf::from("/home/u/wt one/.git");
        let ro = [(git.as_path(), "/work/.git")];
        let sb = Sandbox {
            readonly: &ro,
            ..sandbox(&paths, &[])
        };
        let l = launch(&p, &sb).unwrap();
        assert!(
            l.run
                .contains(&"/home/u/wt one/.git:/work/.git:ro".to_string())
        );
        assert!(
            l.run
                .contains(&"/home/u/wt one/.git:/s/abc/.git:ro".to_string())
        );
    }

    #[test]
    fn setup_steps_build_a_cached_image_once() {
        let p = plan(
            &parse(
                "[[target]]\nname = \"x\"\nrun = \"t\"\nsetup = [\"apt-get install -y curl\"]\n",
            )
            .unwrap()
            .targets[0],
        )
        .unwrap();
        let (tag, df) = derived_image(&p).unwrap();
        assert_eq!(df, "FROM debian:bookworm\nRUN apt-get install -y curl\n");
        assert!(
            tag.starts_with("vibe-run:") && tag.len() == "vibe-run:".len() + 16,
            "{tag}"
        );
        let paths = paths();
        let s = text(&launch(&p, &sandbox(&paths, &[])).unwrap());
        let hash = tag.rsplit(':').next().unwrap();
        assert!(
            s.contains(&format!("unless /usr/bin/docker image inspect {tag}")),
            "{s}"
        );
        // Host paths are joined natively (`\` on Windows).
        let dir = paths.3.join(hash);
        assert!(
            s.contains(&format!(
                "build --label vibe.run.owner=own1 -t {tag} {}",
                dir.display()
            )),
            "{s}"
        );
        assert!(s[s.find("\nexec ").unwrap()..].contains(&format!(" {tag} sh -c ")));
        // Same setup, same tag; different setup, different tag.
        assert_eq!(derived_image(&p.clone()).unwrap().0, tag);
        let mut q = p.clone();
        q.setup.push("true".into());
        assert_ne!(derived_image(&q).unwrap().0, tag);
    }

    #[test]
    fn dockerfile_plans_build_their_image_each_run() {
        let p = plan(
            &parse(
                "[[target]]\nname = \"win\"\nrun = \"t\"\ndockerfile = \".vibe/w/Dockerfile\"\n",
            )
            .unwrap()
            .targets[0],
        )
        .unwrap();
        let paths = paths();
        let l = launch(&p, &sandbox(&paths, &[])).unwrap();
        let build = l
            .steps
            .iter()
            .find_map(|s| match s {
                Step::Run { argv, .. } if argv[1] == "build" => Some(argv.clone()),
                _ => None,
            })
            .unwrap();
        // Host paths are joined natively (`\` on Windows).
        let wt = Path::new("/home/u/wt one");
        assert_eq!(
            build[2..],
            [
                "--label".to_string(),
                "vibe.run.owner=own1".into(),
                "-t".into(),
                "vibe-run-df:vibe-run-abc-win".into(),
                "-f".into(),
                wt.join(".vibe/w/Dockerfile").display().to_string(),
                wt.join(".vibe/w").display().to_string(),
            ]
        );
        assert!(text(&l).contains(" vibe-run-df:vibe-run-abc-win sh -c "));
    }

    #[test]
    fn hostile_values_stay_single_arguments() {
        let p = plan(&parse("[[target]]\nname = \"x\"\nrun = \"echo '$HOME'; true\"\nenv = { A = \"$(id) b\" }\n").unwrap().targets[0]).unwrap();
        let paths = paths();
        let l = launch(&p, &sandbox(&paths, &[])).unwrap();
        assert!(l.run.contains(&"A=$(id) b".to_string()));
        assert_eq!(l.run.last().unwrap(), "set -e\necho '$HOME'; true");
    }
}
