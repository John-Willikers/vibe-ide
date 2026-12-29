//! Process trees of the agents we start, so stopping an agent also stops
//! what it left running (dev servers, background jobs).
//!
//! - unix: the agent leads its own process group (`setsid` or
//!   `process_group(0)`, so pgid == its pid), signalled as a whole. Linux
//!   never reuses a pid while it is still the id of an existing process
//!   group, so signalling a group with members is safe even after its
//!   leader was reaped.
//! - Windows: the agent is put in a Job Object right after it starts (its
//!   children inherit the job). There are no signals: a hangup is a no-op
//!   (callers close the agent's console or stdin instead) and a kill
//!   terminates the job.

use std::io;

/// A process tree; see the module docs.
pub(crate) struct Tree {
    #[cfg(unix)]
    pgid: u32,
    #[cfg(windows)]
    job: vibe_launch::Job,
}

/// What [`signal`] does to each tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    /// Only check which trees still have processes.
    Probe,
    /// Ask politely (SIGHUP; nothing on Windows).
    Hangup,
    /// SIGKILL / terminate the job.
    Kill,
}

impl Tree {
    /// The process group led by `pid`.
    #[cfg(unix)]
    pub fn group(pid: u32) -> Self {
        Self { pgid: pid }
    }

    /// A new job holding the process behind `handle` (and so whatever it
    /// starts from now on).
    #[cfg(windows)]
    pub fn job(handle: std::os::windows::io::RawHandle) -> io::Result<Self> {
        let job = vibe_launch::Job::new()?;
        job.assign_handle(handle)?;
        Ok(Self { job })
    }

    /// The tree of a child spawned in its own process group (unix) or not
    /// yet in any job (Windows).
    pub fn of_child(child: &impl HasProcess) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self::group(child.pid()))
        }
        #[cfg(windows)]
        {
            Self::job(child.raw_handle())
        }
    }

    /// The ids of the tree's live processes, including ones whose parent
    /// already exited (on unix those are reparented to init but stay in
    /// the group). Zombies are left out on Linux.
    pub fn pids(&self) -> io::Result<Vec<u32>> {
        #[cfg(target_os = "linux")]
        {
            group_pids_linux(self.pgid)
        }
        #[cfg(target_os = "macos")]
        {
            group_pids_macos(self.pgid)
        }
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
        {
            group_pids_ps(self.pgid)
        }
        #[cfg(windows)]
        {
            self.job.pids()
        }
    }

    /// Send `sig`; false once the tree has no processes left.
    fn signal(&self, sig: Signal) -> bool {
        #[cfg(unix)]
        {
            let sig = match sig {
                Signal::Probe => 0,
                Signal::Hangup => libc::SIGHUP,
                Signal::Kill => libc::SIGKILL,
            };
            // SAFETY: plain syscall without memory arguments; see the
            // module docs for why the pgid cannot belong to another group.
            let r = unsafe { libc::kill(-(self.pgid as libc::pid_t), sig) };
            r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        }
        #[cfg(windows)]
        {
            if sig == Signal::Kill {
                self.job.terminate();
            }
            // Unknown counts as alive, so a kill is retried rather than lost.
            !matches!(self.job.active_processes(), Ok(0))
        }
    }
}

/// The members of process group `pgid`, from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn group_pids_linux(pgid: u32) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // Processes may exit while we scan: skip what we can't read.
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if stat_pgrp(&stat).is_some_and(|(state, pgrp)| pgrp == pgid && state != 'Z') {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    Ok(pids)
}

/// The state and process group of a `/proc/<pid>/stat` line:
/// `pid (comm) state ppid pgrp ...`, where `comm` may hold spaces and
/// parentheses, so fields are counted from the last `)`.
#[cfg(any(target_os = "linux", test))]
fn stat_pgrp(stat: &str) -> Option<(char, u32)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse().ok().map(|pgrp| (state, pgrp))
}

/// The members of process group `pgid`, from libproc.
#[cfg(target_os = "macos")]
fn group_pids_macos(pgid: u32) -> io::Result<Vec<u32>> {
    let mut room = 64usize;
    loop {
        let mut buf = vec![0 as libc::pid_t; room];
        let bytes = (room * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: `buf` is writable and `bytes` long.
        let n =
            unsafe { libc::proc_listpgrppids(pgid as libc::pid_t, buf.as_mut_ptr().cast(), bytes) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n >= room {
            // Possibly cut short: try again with more room.
            room *= 2;
            continue;
        }
        let mut pids: Vec<u32> = buf[..n]
            .iter()
            .filter(|&&p| p > 0)
            .map(|&p| p as u32)
            .collect();
        pids.sort_unstable();
        return Ok(pids);
    }
}

/// The members of process group `pgid`, from `ps`.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn group_pids_ps(pgid: u32) -> io::Result<Vec<u32>> {
    let out = std::process::Command::new("ps")
        .args(["-o", "pid=", "-g", &pgid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()?;
    let mut pids: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .split_ascii_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    pids.sort_unstable();
    Ok(pids)
}

/// Send `sig` to each tree; forget trees that have no processes left.
pub(crate) fn signal(trees: &mut Vec<Tree>, sig: Signal) {
    trees.retain(|t| t.signal(sig));
}

/// A spawned child we can make a [`Tree`] of.
pub(crate) trait HasProcess {
    #[cfg(unix)]
    fn pid(&self) -> u32;
    #[cfg(windows)]
    fn raw_handle(&self) -> std::os::windows::io::RawHandle;
}

impl HasProcess for std::process::Child {
    #[cfg(unix)]
    fn pid(&self) -> u32 {
        self.id()
    }
    #[cfg(windows)]
    fn raw_handle(&self) -> std::os::windows::io::RawHandle {
        std::os::windows::io::AsRawHandle::as_raw_handle(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_lines_give_state_and_group() {
        assert_eq!(
            stat_pgrp("42 (sleep) S 1 40 40 0 -1 4194304"),
            Some(('S', 40))
        );
        assert_eq!(stat_pgrp("7 (a) b) (c) Z 1 9 9"), Some(('Z', 9)));
        assert_eq!(stat_pgrp("garbage"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_group_lists_its_members() {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let tree = Tree::of_child(&child).unwrap();
        assert_eq!(tree.pids().unwrap(), vec![child.id()]);
        let mut trees = vec![tree];
        signal(&mut trees, Signal::Kill);
        child.wait().unwrap();
        assert!(Tree::group(child.id()).pids().unwrap().is_empty());
    }
}
