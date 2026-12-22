//! Local IPC between `vibed` and its clients (the daemon socket and the
//! hook socket).
//!
//! An *endpoint* is a path in both cases, resolved by
//! `vibe_config::socket` (never build one by hand):
//!
//! - unix: a unix socket (`<state_dir>/vibed.sock` or a fallback), created
//!   mode 0600 so only our uid can connect; [`Stream::peer_is_same_user`]
//!   checks the peer's uid as well.
//! - Windows: a named pipe (`\\.\pipe\vibed-<user>-<hash>`) whose DACL
//!   only allows the current user, and which rejects remote clients. Only
//!   one daemon can own a name ([`Listener::bind`] fails otherwise).
//!
//! The async side ([`Listener`], [`Stream`]) needs the `tokio` feature;
//! [`blocking::Stream`] is std only, for short-lived clients such as
//! `vibed hook` that must start fast.

use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(feature = "tokio")]
pub use imp::{Listener, Stream};

#[cfg(windows)]
pub use windows::{current_user_name, current_user_sid};

/// Blocking clients.
pub mod blocking {
    pub use crate::imp::blocking::Stream;
}

/// How long [`blocking::Stream::connect`] and [`Stream::connect`] wait for
/// a busy endpoint (Windows: every pipe instance taken) before giving up.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Remove what a daemon that exited left at `endpoint`: the socket file on
/// unix, nothing on Windows (a pipe goes away with its last handle).
pub fn remove_endpoint(endpoint: &Path) {
    #[cfg(unix)]
    let _ = std::fs::remove_file(endpoint);
    #[cfg(not(unix))]
    let _ = endpoint;
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fresh endpoint for this test.
    fn endpoint(dir: &Path, name: &str) -> std::path::PathBuf {
        #[cfg(unix)]
        {
            dir.join(format!("{name}.sock"))
        }
        #[cfg(windows)]
        {
            let _ = dir;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            std::path::PathBuf::from(format!(
                r"\\.\pipe\vibe-ipc-test-{name}-{}-{nanos}",
                std::process::id()
            ))
        }
    }

    #[tokio::test]
    async fn async_round_trip_and_several_clients() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "rt");
        let mut listener = Listener::bind(&ep).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let mut s = listener.accept().await.unwrap();
                assert!(s.peer_is_same_user());
                tokio::spawn(async move {
                    let mut buf = [0u8; 5];
                    s.read_exact(&mut buf).await.unwrap();
                    s.write_all(&buf).await.unwrap();
                    s.write_all(b"!").await.unwrap();
                });
            }
        });
        let mut clients = Vec::new();
        for i in 0..3u8 {
            let mut c = Stream::connect(&ep).await.unwrap();
            c.write_all(&[b'a' + i; 5]).await.unwrap();
            clients.push((i, c));
        }
        for (i, mut c) in clients {
            let mut buf = [0u8; 6];
            c.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf[..5], &[b'a' + i; 5]);
            assert_eq!(buf[5], b'!');
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn blocking_client_with_timeouts_and_clones() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "blocking");
        let mut listener = Listener::bind(&ep).unwrap();
        let ep2 = ep.clone();
        let client = tokio::task::spawn_blocking(move || {
            let mut s = blocking::Stream::connect(&ep2).unwrap();
            // Nothing arrives yet: the read times out.
            s.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut b = [0u8; 4];
            let e = s.read(&mut b).unwrap_err();
            assert!(
                matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ),
                "{e:?}"
            );
            // Reads on a clone while this handle writes.
            let mut reader = s.try_clone().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let t = std::thread::spawn(move || {
                let mut got = Vec::new();
                reader.read_to_end(&mut got).unwrap();
                got
            });
            s.write_all(b"ping").unwrap();
            s.shutdown_write().unwrap();
            t.join().unwrap()
        });
        let mut s = listener.accept().await.unwrap();
        let mut b = [0u8; 4];
        s.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"ping");
        s.write_all(b"pong").await.unwrap();
        drop(s);
        assert_eq!(client.await.unwrap(), b"pong");
    }

    #[test]
    fn connecting_to_nothing_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "nothing");
        let started = std::time::Instant::now();
        assert!(blocking::Stream::connect(&ep).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn only_one_listener_per_endpoint_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "twice");
        let _first = Listener::bind(&ep).unwrap();
        // Unix replaces a stale socket file (the daemon lock decides who
        // binds); a pipe name can only have one owner.
        #[cfg(windows)]
        assert!(Listener::bind(&ep).is_err());
    }
}
