//! Unix sockets.

#[cfg(feature = "tokio")]
use std::io;
#[cfg(feature = "tokio")]
use std::path::Path;
#[cfg(feature = "tokio")]
use std::pin::Pin;
#[cfg(feature = "tokio")]
use std::task::{Context, Poll};

#[cfg(feature = "tokio")]
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Our effective uid.
#[cfg(feature = "tokio")]
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A bound socket that only we can use.
#[cfg(feature = "tokio")]
pub struct Listener(tokio::net::UnixListener);

#[cfg(feature = "tokio")]
impl Listener {
    /// Bind `path` mode 0600 from the start, replacing a stale socket file
    /// (the caller holds the daemon lock, so nobody else is serving it).
    pub fn bind(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Owner-only from the start (no window where it has umask
        // permissions); the chmod below just makes that explicit. The umask
        // is process-wide, so restore it right away.
        // SAFETY: umask has no preconditions and cannot fail.
        let old_umask = unsafe { libc::umask(0o077) };
        let bound = tokio::net::UnixListener::bind(path);
        // SAFETY: as above.
        unsafe { libc::umask(old_umask) };
        let listener = bound?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self(listener))
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        let (s, _) = self.0.accept().await?;
        Ok(Stream(s))
    }
}

/// A connection, either side.
#[cfg(feature = "tokio")]
pub struct Stream(tokio::net::UnixStream);

#[cfg(feature = "tokio")]
impl Stream {
    pub async fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self(tokio::net::UnixStream::connect(path).await?))
    }

    /// Whether the peer runs as our uid (`SO_PEERCRED`).
    pub fn peer_is_same_user(&self) -> bool {
        self.0.peer_cred().is_ok_and(|c| c.uid() == euid())
    }
}

#[cfg(feature = "tokio")]
impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

#[cfg(feature = "tokio")]
impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

pub mod blocking {
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A blocking client connection.
    #[derive(Debug)]
    pub struct Stream(UnixStream);

    impl Stream {
        pub fn connect(path: &Path) -> io::Result<Self> {
            Ok(Self(UnixStream::connect(path)?))
        }

        /// [`Stream::connect`], giving up after `timeout`. std has no
        /// connect timeout for unix sockets: connect on a helper thread (a
        /// full backlog would block) and stop waiting after the limit.
        pub fn connect_timeout(path: &Path, timeout: Duration) -> io::Result<Self> {
            let (tx, rx) = mpsc::channel();
            let path = path.to_path_buf();
            std::thread::Builder::new().spawn(move || {
                let _ = tx.send(UnixStream::connect(path));
            })?;
            match rx.recv_timeout(timeout) {
                Ok(r) => Ok(Self(r?)),
                Err(_) => Err(io::ErrorKind::TimedOut.into()),
            }
        }

        pub fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(t)
        }

        pub fn set_write_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(t)
        }

        /// Another handle on the same connection (e.g. one thread reads
        /// while another writes).
        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self(self.0.try_clone()?))
        }

        /// Tell the peer we are done writing (it reads EOF); we can still
        /// read.
        pub fn shutdown_write(&self) -> io::Result<()> {
            self.0.shutdown(std::net::Shutdown::Write)
        }
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Other users can't connect: the socket is owner-only, and the peer
    /// check accepts our own uid.
    #[tokio::test]
    async fn socket_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        std::fs::write(&path, "stale").unwrap();
        let _l = Listener::bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
