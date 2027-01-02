//! Run a program on the user's machine (a client run's artifact) with its
//! stdout and stderr captured, and kill it **with everything it started**.
//!
//! - Windows: the process is put in a Job Object that kills its members
//!   when the job closes, so [`Process::kill`] (and dropping the
//!   [`Process`], e.g. when the IDE exits) ends the whole tree. Console
//!   programs get no console window (their output comes here); GUI
//!   programs open their windows as usual. A batch file (`.bat`, `.cmd`)
//!   is interactive by nature (`pause`, prompts): it gets a console window
//!   of its own, which closes when it ends ([`console_command_line`]).
//! - Unix: the process leads its own process group, which is killed.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

/// Set (to `1`) in the environment of every program launched here, so a
/// program can tell its output is being captured (Vibe IDE's own GUI then
/// logs to it instead of its log file).
pub const RUN_ENV: &str = "VIBE_RUN";

/// A Job Object that kills its processes when closed (Windows); `vibed`
/// uses it to stop agents with everything they started.
#[cfg(windows)]
pub use windows::Job;

/// Receives output chunks (stdout and stderr interleaved), on reader
/// threads.
pub type OnOutput = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// A launched program.
pub struct Process {
    child: Mutex<Child>,
    #[cfg(windows)]
    job: windows::Job,
}

/// Whether `program` is a batch file (`.bat` / `.cmd`), which Windows
/// runs in a console window of its own (see the module docs).
pub fn is_batch_file(program: &Path) -> bool {
    program
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

/// The `cmd.exe` arguments that run batch file `program` with `args` in a
/// new, visible console window in `cwd` and wait for it:
/// `/d /c start "<title>" /D "<cwd>" /wait cmd.exe /d /s /c ""<program>" <args>"`.
/// `start` gives it a console of its own (the IDE has none, or a pipe);
/// `/wait` keeps this process (and so the run) alive until it ends, and
/// passes its exit code on. Arguments with spaces or cmd metacharacters
/// are quoted (`"` doubled).
pub fn console_command_line(title: &str, program: &Path, args: &[String], cwd: &Path) -> String {
    let quoted = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut inner = quoted(&program.to_string_lossy());
    for a in args {
        inner.push(' ');
        if a.is_empty() || a.contains([' ', '\t', '"', '&', '|', '<', '>', '^']) {
            inner.push_str(&quoted(a));
        } else {
            inner.push_str(a);
        }
    }
    format!(
        "/d /c start {} /D {} /wait cmd.exe /d /s /c \"{inner}\"",
        quoted(title),
        quoted(&cwd.to_string_lossy()),
    )
}

/// Where a client run's artifacts are saved: `<base>/runs/<run id>/`.
pub fn artifact_dir(base: &Path, run_id: &str) -> PathBuf {
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    base.join("runs").join(safe)
}

/// `name` (from the daemon) as a plain file name: no directories, drive
/// letters or odd characters.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    match clean.trim_start_matches('.') {
        "" => "artifact".into(),
        _ => clean,
    }
}

impl Process {
    /// Start `program` with `args` in `cwd`; output goes to `on_output`
    /// (a batch file on Windows opens its own console window instead; see
    /// the module docs).
    pub fn spawn(
        program: &Path,
        args: &[String],
        cwd: &Path,
        on_output: OnOutput,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let mut cmd = if is_batch_file(program) {
            use std::os::windows::process::CommandExt as _;
            let mut c = Command::new("cmd.exe");
            c.raw_arg(console_command_line("Vibe IDE", program, args, cwd));
            on_output(b"(opened in its own console window)\r\n");
            c
        } else {
            let mut c = Command::new(program);
            c.args(args);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = Command::new(program);
        #[cfg(not(windows))]
        cmd.args(args);
        cmd.current_dir(cwd)
            .env(RUN_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            /// No console window for console programs.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(windows)]
        let job = windows::Job::new()?;
        let mut child = cmd.spawn()?;
        #[cfg(windows)]
        if let Err(e) = job.assign(&child) {
            let _ = child.kill();
            return Err(e);
        }
        for out in [
            child
                .stdout
                .take()
                .map(|o| Box::new(o) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|e| Box::new(e) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let on_output = Arc::clone(&on_output);
            thread::Builder::new()
                .name("vibe-launch-out".into())
                .spawn(move || pump(out, on_output))?;
        }
        Ok(Self {
            child: Mutex::new(child),
            #[cfg(windows)]
            job,
        })
    }

    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn id(&self) -> u32 {
        self.child().id()
    }

    /// Its exit status, once it exited.
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.child().try_wait()
    }

    /// Something it started still runs: a member of its Job (Windows) or
    /// of its process group (unix), itself included. Ask after
    /// [`try_wait`](Self::try_wait) saw it exit, to learn whether the
    /// program it launched (a game started by a launcher) outlived it:
    /// before that, an exited but unreaped process still counts on unix.
    /// A program that left the group on purpose (`setsid`, a daemon)
    /// isn't counted (and [`kill`](Self::kill) doesn't reach it either).
    pub fn tree_alive(&self) -> bool {
        #[cfg(windows)]
        {
            self.job.active_processes().is_ok_and(|n| n > 0)
        }
        #[cfg(unix)]
        {
            let pgid = self.child().id() as libc::pid_t;
            // SAFETY: signal 0 only checks that the group has members.
            if unsafe { libc::killpg(pgid, 0) } == 0 {
                return true;
            }
            // Members we may not signal still exist.
            io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        #[cfg(not(any(windows, unix)))]
        {
            matches!(self.try_wait(), Ok(None))
        }
    }

    /// Kill it and everything it started.
    pub fn kill(&self) {
        #[cfg(windows)]
        self.job.terminate();
        let mut child = self.child();
        // The whole group, even when its leader already exited: the kernel
        // doesn't hand out a pid that is still some group's id, so this
        // can only reach our own group (or nothing).
        #[cfg(unix)]
        // SAFETY: killpg with a pid we spawned as a group leader.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

fn pump(mut from: Box<dyn Read + Send>, on_output: OnOutput) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => on_output(&buf[..n]),
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle as _;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
        JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object that kills its processes when closed.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            // SAFETY: plain Win32 calls with valid (null or owned) arguments.
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Self(h);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }

        pub fn assign(&self, child: &Child) -> io::Result<()> {
            self.assign_handle(child.as_raw_handle())
        }

        /// Put the process with this (valid, open) handle in the job. Its
        /// children started from then on join the job too.
        pub fn assign_handle(&self, process: std::os::windows::io::RawHandle) -> io::Result<()> {
            // SAFETY: both handles are valid for the call.
            let ok = unsafe { AssignProcessToJobObject(self.0, process as HANDLE) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        /// Kill every process in the job.
        pub fn terminate(&self) {
            // SAFETY: valid job handle.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }

        /// How many processes in the job are still running.
        pub fn active_processes(&self) -> io::Result<u32> {
            // SAFETY: `info` is a writable struct of the queried class.
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(info.ActiveProcesses)
            }
        }

        /// The ids of the processes in the job that are still running.
        pub fn pids(&self) -> io::Result<Vec<u32>> {
            // The list is a two-u32 header followed by `usize` ids; keep the
            // buffer `usize`-aligned and grow it until every id fits.
            let header = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
                / std::mem::size_of::<usize>();
            let mut room = 16usize;
            loop {
                let mut buf = vec![0usize; header + room];
                let bytes = std::mem::size_of_val(buf.as_slice());
                // SAFETY: `buf` is writable, `usize`-aligned and `bytes` long,
                // laid out as a JOBOBJECT_BASIC_PROCESS_ID_LIST with room
                // for `room` ids.
                let ok = unsafe {
                    QueryInformationJobObject(
                        self.0,
                        JobObjectBasicProcessIdList,
                        buf.as_mut_ptr().cast(),
                        bytes as u32,
                        std::ptr::null_mut(),
                    )
                };
                let more = if ok == 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error()
                        != Some(windows_sys::Win32::Foundation::ERROR_MORE_DATA as i32)
                    {
                        return Err(err);
                    }
                    true
                } else {
                    false
                };
                // SAFETY: the buffer starts with the list's header.
                let list = unsafe { &*buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
                let (assigned, listed) = (
                    list.NumberOfAssignedProcesses as usize,
                    list.NumberOfProcessIdsInList as usize,
                );
                if more || assigned > listed {
                    room = (assigned.max(room) + 16).max(room * 2);
                    continue;
                }
                let ids = &buf[header..header + listed.min(room)];
                return Ok(ids.iter().map(|&id| id as u32).collect());
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle; closing it kills the members.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod console_tests {
    use super::*;

    #[test]
    fn batch_files_get_a_console_of_their_own() {
        assert!(is_batch_file(Path::new(r"C:\x\taylor.bat")));
        assert!(is_batch_file(Path::new("RUN.CMD")));
        assert!(!is_batch_file(Path::new("app.exe")));
        let line = console_command_line(
            "Vibe IDE",
            Path::new(r"C:\Users\me\AppData\Local\Vibe IDE\runs\run-1\taylor.bat"),
            &["--name".into(), "Taylor Swift".into(), "say \"hi\"".into()],
            Path::new(r"C:\Users\me\AppData\Local\Vibe IDE\runs\run-1"),
        );
        let want = concat!(
            r#"/d /c start "Vibe IDE" /D "C:\Users\me\AppData\Local\Vibe IDE\runs\run-1" "#,
            r#"/wait cmd.exe /d /s /c ""C:\Users\me\AppData\Local\Vibe IDE\runs\run-1\taylor.bat" "#,
            r#"--name "Taylor Swift" "say ""hi"""""#,
        );
        assert_eq!(line, want);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn collect() -> (OnOutput, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let b = Arc::clone(&buf);
        (
            Arc::new(move |d: &[u8]| b.lock().unwrap().extend_from_slice(d)),
            buf,
        )
    }

    fn wait_exit(p: &Process) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(s) = p.try_wait().unwrap() {
                return s;
            }
            assert!(Instant::now() < deadline, "exited in time");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn captures_stdout_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let (out, buf) = collect();
        let p = Process::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "echo out; echo err >&2; exit 3".into()],
            dir.path(),
            out,
        )
        .unwrap();
        assert_eq!(wait_exit(&p).code(), Some(3));
        thread::sleep(Duration::from_millis(100));
        let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(text.contains("out") && text.contains("err"), "{text:?}");
    }

    #[test]
    fn programs_know_they_run_under_run() {
        let dir = tempfile::tempdir().unwrap();
        let (out, buf) = collect();
        let p = Process::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "echo \"run=$VIBE_RUN\"".into()],
            dir.path(),
            out,
        )
        .unwrap();
        wait_exit(&p);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            String::from_utf8(buf.lock().unwrap().clone())
                .unwrap()
                .trim(),
            "run=1"
        );
    }

    #[test]
    fn the_tree_lives_while_a_child_outlives_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let (out, _) = collect();
        // The child doesn't hold the output pipes, like a GUI program.
        let p = Process::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 1 >/dev/null 2>&1 & exit 0".into()],
            dir.path(),
            out,
        )
        .unwrap();
        assert_eq!(wait_exit(&p).code(), Some(0));
        assert!(p.tree_alive(), "the sleep runs on");
        let deadline = Instant::now() + Duration::from_secs(10);
        while p.tree_alive() {
            assert!(Instant::now() < deadline, "the tree emptied in time");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn kill_empties_an_outliving_tree() {
        let dir = tempfile::tempdir().unwrap();
        let (out, _) = collect();
        let p = Process::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 60 >/dev/null 2>&1 & exit 0".into()],
            dir.path(),
            out,
        )
        .unwrap();
        wait_exit(&p);
        assert!(p.tree_alive());
        p.kill();
        // The sleep is init's child now: it reaps it soon after the kill.
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.tree_alive() {
            assert!(Instant::now() < deadline, "killed with the group");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn kill_takes_the_children_too() {
        let dir = tempfile::tempdir().unwrap();
        let (out, buf) = collect();
        let p = Process::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 60 & echo $!; wait".into()],
            dir.path(),
            out,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            let t = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
            if let Ok(pid) = t.trim().parse::<i32>() {
                break pid;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        p.kill();
        thread::sleep(Duration::from_millis(100));
        // SAFETY: signal 0 only checks existence.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the grandchild was killed");
    }
}
