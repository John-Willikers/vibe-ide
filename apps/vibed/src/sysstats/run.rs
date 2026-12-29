//! A run's processes ([`RunProcesses`]), for the Run view: the run's
//! process tree as its terminal reports it (orphans included), read from
//! the sampler's `sysinfo::System`, plus a container run's container.

use std::collections::{HashMap, HashSet};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use vibe_proto::{RUN_PROC_COMMAND_MAX, RunContainer, RunProc, RunProcesses};

use super::cpu_bp;

/// What a run is made of, as the daemon's runs know it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunTarget {
    /// The live pids of its terminal's process tree.
    pub pids: Vec<u32>,
    /// A container run's container name.
    pub container: Option<String>,
}

/// Command lines, read once per process (a pid and its start time).
#[derive(Default)]
pub(super) struct Commands {
    known: HashMap<u32, (u64, String)>,
}

impl Commands {
    /// Read the command lines of the processes of `pids` not seen yet (a
    /// separate `System`: refreshing the sampler's twice would spoil its
    /// CPU %), and forget every other pid.
    pub fn learn(&mut self, sys: &System, pids: &HashSet<u32>) {
        self.known.retain(|pid, (start, _)| {
            pids.contains(pid)
                && sys
                    .process(Pid::from_u32(*pid))
                    .is_some_and(|p| p.start_time() == *start)
        });
        let new: Vec<Pid> = pids
            .iter()
            .filter(|pid| !self.known.contains_key(pid))
            .map(|&pid| Pid::from_u32(pid))
            .filter(|&pid| sys.process(pid).is_some())
            .collect();
        if new.is_empty() {
            return;
        }
        let mut cmds = System::new();
        cmds.refresh_processes_specifics(
            ProcessesToUpdate::Some(&new),
            ProcessRefreshKind::new().with_cmd(UpdateKind::Always),
        );
        for pid in new {
            let Some(p) = sys.process(pid) else { continue };
            let command = cmds.process(pid).map_or_else(String::new, |c| {
                let args: Vec<String> = c
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                truncate_command(args.join(" "))
            });
            self.known.insert(pid.as_u32(), (p.start_time(), command));
        }
    }

    fn get(&self, pid: u32) -> String {
        self.known
            .get(&pid)
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    }
}

/// `command` cut to at most [`RUN_PROC_COMMAND_MAX`] bytes, ending in `…`
/// when cut.
pub(crate) fn truncate_command(mut command: String) -> String {
    if command.len() <= RUN_PROC_COMMAND_MAX {
        return command;
    }
    let mut end = RUN_PROC_COMMAND_MAX - '…'.len_utf8();
    while !command.is_char_boundary(end) {
        end -= 1;
    }
    command.truncate(end);
    command.push('…');
    command
}

/// The sample of run `run_id` made of `target`'s processes found in `sys`
/// (pids that are gone are skipped) and its container's latest figures.
pub(super) fn sample(
    sys: &System,
    cores: u32,
    cmds: &Commands,
    run_id: &str,
    target: Option<&RunTarget>,
    container: Option<RunContainer>,
    sampled_at: u64,
) -> RunProcesses {
    let procs: Vec<RunProc> = target
        .map(|t| t.pids.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|&pid| sys.process(Pid::from_u32(pid)))
        // Linux lists threads too.
        .filter(|p| p.thread_kind().is_none())
        .map(|p| RunProc {
            pid: p.pid().as_u32(),
            parent: p.parent().map(|p| p.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            command: cmds.get(p.pid().as_u32()),
            cpu_bp: cpu_bp(p.cpu_usage(), cores),
            rss: p.memory(),
            started_at: p.start_time(),
        })
        .collect();
    totals(run_id.to_string(), sampled_at, procs, container)
}

/// A sample with its totals filled in.
pub(crate) fn totals(
    run_id: String,
    sampled_at: u64,
    procs: Vec<RunProc>,
    container: Option<RunContainer>,
) -> RunProcesses {
    let mut cpu_bp = procs.iter().fold(0u32, |n, p| n.saturating_add(p.cpu_bp));
    let mut rss = procs.iter().fold(0u64, |n, p| n.saturating_add(p.rss));
    let mut count = procs.len() as u32;
    if let Some(c) = &container {
        cpu_bp = cpu_bp.saturating_add(c.cpu_bp);
        rss = rss.saturating_add(c.mem);
        count += (c.procs.len() as u32).max(1);
    }
    RunProcesses {
        run_id,
        sampled_at,
        cpu_bp: cpu_bp.min(10_000),
        rss,
        count,
        procs,
        container,
    }
}

/// The `ps` columns asked of `docker top`: pid, parent, resident KiB, CPU
/// % (of one core, over the process's life), seconds since it started,
/// and its command line (last: it has spaces).
pub(crate) const TOP_FORMAT: &str = "pid,ppid,rss,pcpu,etimes,args";

/// A container's processes from `docker top <c> -o` [`TOP_FORMAT`] output
/// (a header line, then one line per process). `now`: unix seconds, to
/// turn ages into start times. Lines that don't parse are skipped.
pub(crate) fn parse_top(out: &str, cores: u32, now: u64) -> Vec<RunProc> {
    out.lines()
        .skip(1)
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut cols = [""; 5];
            for col in &mut cols {
                let end = rest.find(char::is_whitespace)?;
                *col = &rest[..end];
                rest = rest[end..].trim_start();
            }
            let [pid, ppid, rss, pcpu, age] = cols;
            let command = rest.trim_end();
            let first = command.split_whitespace().next().unwrap_or_default();
            let name = first.rsplit('/').next().unwrap_or(first);
            Some(RunProc {
                pid: pid.parse().ok()?,
                parent: ppid.parse().ok().filter(|&p| p != 0),
                name: name.to_string(),
                command: truncate_command(command.to_string()),
                cpu_bp: pcpu.parse::<f32>().map_or(0, |c| cpu_bp(c, cores)),
                rss: rss.parse::<u64>().map_or(0, |kib| kib * 1024),
                started_at: age.parse::<u64>().map_or(0, |age| now.saturating_sub(age)),
            })
        })
        .collect()
}
