//! Windows side of the PTY runtime: ConPTY through `portable-pty`.
//!
//! ConPTY keeps the output pipe open after the agent exits (until the
//! pseudo console is closed), so the waiter closes the console once the
//! agent exited: conhost flushes what is left and the reader then sees EOF.
//! Stopping closes the console too (attached programs get
//! `CTRL_CLOSE_EVENT`), then terminates the agent's Job Object.

use std::io::{Read, Write};

use portable_pty::MasterPty;

use crate::error::{CoreError, Result};

/// `ERROR_NO_DATA`: the pipe is being closed (conhost went away).
const ERROR_NO_DATA: i32 = 232;

/// Writer to the console's input pipe. Conhost reads its input eagerly, so
/// writes don't block on an agent that stopped reading; once the console
/// is closed they fail, which is reported as [`CoreError::NotRunning`].
pub(super) struct PtyWriter {
    inner: Box<dyn Write + Send>,
    session_id: String,
}

impl PtyWriter {
    pub fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        match self.inner.write_all(buf).and_then(|()| self.inner.flush()) {
            Ok(()) => Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::BrokenPipe
                    || e.raw_os_error() == Some(ERROR_NO_DATA) =>
            {
                Err(CoreError::NotRunning(self.session_id.clone()))
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Reads the console's output pipe until it closes.
pub(super) struct Reader(Box<dyn Read + Send>);

impl Reader {
    /// The next bytes into `buf`; `None` once the pipe closed.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        loop {
            return match self.0.read(buf) {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => None,
            };
        }
    }
}

/// The I/O of a freshly spawned agent.
pub(super) struct Pipes {
    pub reader: Reader,
    pub writer: PtyWriter,
}

pub(super) fn open(master: &dyn MasterPty, session_id: &str) -> Result<Pipes> {
    let reader = master
        .try_clone_reader()
        .map_err(|e| CoreError::Pty(format!("pty reader: {e}")))?;
    let writer = master
        .take_writer()
        .map_err(|e| CoreError::Pty(format!("pty writer: {e}")))?;
    Ok(Pipes {
        reader: Reader(reader),
        writer: PtyWriter {
            inner: writer,
            session_id: session_id.to_string(),
        },
    })
}
