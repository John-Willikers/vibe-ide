//! Named pipes, only for the current user.
//!
//! Every pipe instance is created with a protected DACL granting access to
//! the current user's SID alone, and rejects remote clients, so no other
//! account (nor another machine) can open it. That is the counterpart of
//! the unix socket's mode 0600; [`Stream::peer_is_same_user`] is therefore
//! always true here.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `ERROR_PIPE_BUSY`: every instance of the pipe is connected.
const ERROR_PIPE_BUSY: i32 = 231;

/// NUL-terminated UTF-16 of `s`.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Closes a handle when dropped.
struct Handle(HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// The current user's SID as a string (`S-1-5-21-...`).
pub fn current_user_sid() -> io::Result<String> {
    // SAFETY: plain Win32 calls; every buffer is sized as the API asks and
    // outlives the calls that use it.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        let mut len = 0u32;
        GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64s keep the buffer aligned for TOKEN_USER.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let n = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// The current user's name (`%USERNAME%`), for pipe names and display.
pub fn current_user_name() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "user".into())
}

/// A security descriptor allowing the current user only.
struct OwnerOnly {
    sd: PSECURITY_DESCRIPTOR,
}

// SAFETY: the descriptor is immutable once built and only read by the
// kernel when a pipe instance is created.
unsafe impl Send for OwnerOnly {}
unsafe impl Sync for OwnerOnly {}

impl OwnerOnly {
    fn new() -> io::Result<Self> {
        Self::for_sid(&current_user_sid()?)
    }

    fn for_sid(sid: &str) -> io::Result<Self> {
        // Protected DACL (no inherited ACEs), one ACE: generic all for us.
        let sddl = wide(OsStr::new(&format!("D:P(A;;GA;;;{sid})")));
        let mut sd = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd
        // descriptor we free in Drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { sd })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        }
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptor...W.
        unsafe {
            LocalFree(self.sd);
        }
    }
}

#[cfg(feature = "tokio")]
pub use aio::{Listener, Stream};

#[cfg(feature = "tokio")]
mod aio {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Instant;

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    use super::{ERROR_PIPE_BUSY, OwnerOnly};
    use crate::CONNECT_TIMEOUT;

    /// A pipe name we own, with one instance always waiting for the next
    /// client.
    pub struct Listener {
        name: OsString,
        security: OwnerOnly,
        next: NamedPipeServer,
    }

    impl Listener {
        /// Create the pipe; fails if any process already owns the name.
        pub fn bind(path: &Path) -> io::Result<Self> {
            let security = OwnerOnly::new()?;
            let name = path.as_os_str().to_os_string();
            let next = create(&name, &security, true)?;
            Ok(Self {
                name,
                security,
                next,
            })
        }

        pub async fn accept(&mut self) -> io::Result<Stream> {
            let connected = self.next.connect().await;
            // Whatever happened, the next client gets a fresh instance.
            let fresh = create(&self.name, &self.security, false)?;
            let server = std::mem::replace(&mut self.next, fresh);
            connected?;
            Ok(Stream::Server(server))
        }

        /// The pipe instance waiting for a client (tests read its DACL).
        #[cfg(test)]
        pub(crate) fn waiting(&self) -> &NamedPipeServer {
            &self.next
        }
    }

    fn create(name: &OsString, security: &OwnerOnly, first: bool) -> io::Result<NamedPipeServer> {
        let mut attrs = security.attributes();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first).reject_remote_clients(true);
        // SAFETY: `attrs` points at a valid descriptor that outlives the
        // call.
        unsafe { opts.create_with_security_attributes_raw(name, (&raw mut attrs).cast()) }
    }

    /// A connection, either side.
    pub enum Stream {
        Server(NamedPipeServer),
        Client(NamedPipeClient),
    }

    impl Stream {
        /// Connect, waiting up to [`CONNECT_TIMEOUT`] while every instance
        /// is busy.
        pub async fn connect(path: &Path) -> io::Result<Self> {
            let deadline = Instant::now() + CONNECT_TIMEOUT;
            loop {
                match ClientOptions::new().open(path.as_os_str()) {
                    Ok(c) => return Ok(Self::Client(c)),
                    Err(e)
                        if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                            && Instant::now() < deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        /// Always true: the pipe's DACL only lets the current user in.
        pub fn peer_is_same_user(&self) -> bool {
            true
        }
    }

    macro_rules! both {
        ($self:ident, $s:ident => $e:expr) => {
            match $self.get_mut() {
                Stream::Server($s) => $e,
                Stream::Client($s) => $e,
            }
        };
    }

    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            both!(self, s => Pin::new(s).poll_read(cx, buf))
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            both!(self, s => Pin::new(s).poll_write(cx, buf))
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            both!(self, s => Pin::new(s).poll_flush(cx))
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            both!(self, s => Pin::new(s).poll_shutdown(cx))
        }
    }
}

pub mod blocking {
    //! A blocking client on an overlapped pipe handle: reads and writes can
    //! run at the same time from different threads (a synchronous handle
    //! would serialize them, deadlocking a bridge), and both honour
    //! timeouts.

    use std::io::{self, Read, Write};
    use std::path::Path;
    use std::ptr;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE,
        GetLastError, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT, WriteFile,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    use super::{ERROR_PIPE_BUSY, Handle, wide};
    use crate::CONNECT_TIMEOUT;

    /// A blocking client connection.
    pub struct Stream {
        handle: Arc<Handle>,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    }

    impl std::fmt::Debug for Stream {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Stream").finish_non_exhaustive()
        }
    }

    impl Stream {
        pub fn connect(path: &Path) -> io::Result<Self> {
            Self::connect_timeout(path, CONNECT_TIMEOUT)
        }

        /// Connect, waiting up to `timeout` while every instance is busy.
        pub fn connect_timeout(path: &Path, timeout: Duration) -> io::Result<Self> {
            let name = wide(path.as_os_str());
            let deadline = Instant::now() + timeout;
            loop {
                // SAFETY: `name` is NUL-terminated. Identification-level
                // impersonation only: the daemon never acts as us.
                let h = unsafe {
                    CreateFileW(
                        name.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                        ptr::null_mut(),
                    )
                };
                if h != INVALID_HANDLE_VALUE {
                    return Ok(Self {
                        handle: Arc::new(Handle(h)),
                        read_timeout: None,
                        write_timeout: None,
                    });
                }
                let e = io::Error::last_os_error();
                let left = deadline.saturating_duration_since(Instant::now());
                if e.raw_os_error() != Some(ERROR_PIPE_BUSY) || left.is_zero() {
                    return Err(e);
                }
                // SAFETY: as above. Returns early when an instance frees up.
                unsafe { WaitNamedPipeW(name.as_ptr(), left.as_millis().max(1) as u32) };
            }
        }

        pub fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
            self.read_timeout = t;
            Ok(())
        }

        pub fn set_write_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
            self.write_timeout = t;
            Ok(())
        }

        /// Another handle on the same connection (e.g. one thread reads
        /// while another writes), with its own timeouts.
        pub fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                handle: Arc::clone(&self.handle),
                read_timeout: self.read_timeout,
                write_timeout: self.write_timeout,
            })
        }

        /// Pipes have no half-close: a no-op. The peer sees EOF once every
        /// handle is dropped.
        pub fn shutdown_write(&self) -> io::Result<()> {
            Ok(())
        }

        /// One overlapped read or write, waiting at most `timeout`.
        fn io(
            &self,
            read: bool,
            ptr: *mut u8,
            len: usize,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let len = len.min(u32::MAX as usize) as u32;
            // SAFETY: the event and OVERLAPPED live until the operation is
            // complete (or cancelled and waited for); `ptr` is valid for
            // `len` bytes for as long as the caller's buffer borrow lasts,
            // which covers this whole call.
            unsafe {
                let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
                if event.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let event = Handle(event);
                let mut ov: OVERLAPPED = std::mem::zeroed();
                ov.hEvent = event.0;
                let h = self.handle.0;
                let ok = if read {
                    ReadFile(h, ptr, len, ptr::null_mut(), &mut ov)
                } else {
                    WriteFile(h, ptr, len, ptr::null_mut(), &mut ov)
                };
                if ok == 0 {
                    let err = GetLastError();
                    if err != ERROR_IO_PENDING {
                        return finish_err(read, err);
                    }
                }
                let ms = timeout.map_or(INFINITE, |t| {
                    t.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32
                });
                let timed_out = WaitForSingleObject(event.0, ms) != WAIT_OBJECT_0;
                if timed_out {
                    CancelIoEx(h, &ov);
                }
                let mut n = 0u32;
                // Waits for the (possibly cancelled) operation to settle.
                if GetOverlappedResult(h, &ov, &mut n, 1) == 0 {
                    let err = GetLastError();
                    if timed_out {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    return finish_err(read, err);
                }
                Ok(n as usize)
            }
        }
    }

    /// A failed read at the end of the pipe is EOF.
    fn finish_err(read: bool, err: u32) -> io::Result<usize> {
        if read && (err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED) {
            return Ok(0);
        }
        Err(io::Error::from_raw_os_error(err as i32))
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            self.io(true, buf.as_mut_ptr(), buf.len(), self.read_timeout)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            self.io(
                false,
                buf.as_ptr().cast_mut(),
                buf.len(),
                self.write_timeout,
            )
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

/// The pipe's DACL as `(ACE type, SID string)` pairs.
#[cfg(all(test, feature = "tokio"))]
fn dacl_of(handle: HANDLE) -> io::Result<Vec<(u8, String)>> {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    };
    // SAFETY: GetSecurityInfo allocates `sd` (freed below); `dacl` points
    // into it.
    unsafe {
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sd = ptr::null_mut();
        let rc = GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let mut out = Vec::new();
        for i in 0..(*dacl).AceCount {
            let mut ace = ptr::null_mut();
            if GetAce(dacl, u32::from(i), &mut ace) == 0 {
                return Err(io::Error::last_os_error());
            }
            let header = &*(ace as *const ACE_HEADER);
            let allowed = ace as *const ACCESS_ALLOWED_ACE;
            let sid = (&raw const (*allowed).SidStart).cast_mut().cast();
            let mut text = ptr::null_mut();
            ConvertSidToStringSidW(sid, &mut text);
            let n = (0..).take_while(|&i| *text.add(i) != 0).count();
            out.push((
                header.AceType,
                String::from_utf16_lossy(std::slice::from_raw_parts(text, n)),
            ));
            LocalFree(text.cast());
        }
        LocalFree(sd);
        Ok(out)
    }
}

#[cfg(all(test, feature = "tokio"))]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    /// A second user can't connect: the only ACE allows our own SID.
    #[tokio::test]
    async fn pipe_dacl_allows_only_the_current_user() {
        let name = format!(r"\\.\pipe\vibe-ipc-test-dacl-{}", std::process::id());
        let listener = Listener::bind(Path::new(&name)).unwrap();
        let dacl = dacl_of(listener.waiting().as_raw_handle() as HANDLE).unwrap();
        let me = current_user_sid().unwrap();
        assert_eq!(dacl, vec![(0, me)], "one ACCESS_ALLOWED ACE for us");
    }

    #[test]
    fn sid_looks_like_a_sid() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
        assert!(OwnerOnly::for_sid("not a sid").is_err());
    }
}
