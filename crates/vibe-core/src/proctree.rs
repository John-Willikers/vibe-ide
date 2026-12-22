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
