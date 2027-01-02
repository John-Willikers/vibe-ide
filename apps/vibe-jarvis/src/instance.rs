//! One Jarvis per user (per pipe endpoint): a named mutex on Windows, a
//! locked file next to the socket elsewhere. A second copy hands over to
//! the first (asks it to show the panel) and exits.

use std::path::Path;

/// Held for the life of the app.
pub struct Instance {
    #[cfg(windows)]
    _mutex: windows_handle::Handle,
    #[cfg(not(windows))]
    _file: std::fs::File,
}

/// FNV-1a of `s`, for short per-endpoint names.
pub fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

impl Instance {
    /// Claim the app for `endpoint`: `Ok(None)` when another copy has it.
    pub fn claim(endpoint: &Path) -> std::io::Result<Option<Instance>> {
        imp(endpoint)
    }
}

#[cfg(not(windows))]
fn imp(endpoint: &Path) -> std::io::Result<Option<Instance>> {
    let mut name = endpoint.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Instance { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(windows)]
mod windows_handle {
    /// A kernel handle closed on drop.
    pub struct Handle(pub windows_sys::Win32::Foundation::HANDLE);
    unsafe impl Send for Handle {}
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
fn imp(endpoint: &Path) -> std::io::Result<Option<Instance>> {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name = format!(
        "Local\\vibe-jarvis-{}",
        short_hash(&endpoint.to_string_lossy())
    );
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let handle = windows_handle::Handle(h);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(None);
    }
    Ok(Some(Instance { _mutex: handle }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_claim_per_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let ep = dir.path().join("j.sock");
        let first = Instance::claim(&ep).unwrap();
        assert!(first.is_some());
        assert!(Instance::claim(&ep).unwrap().is_none());
        assert!(
            Instance::claim(&dir.path().join("other.sock"))
                .unwrap()
                .is_some()
        );
        drop(first);
        assert!(Instance::claim(&ep).unwrap().is_some());
    }

    #[test]
    fn hashes_are_stable() {
        assert_eq!(short_hash("A"), short_hash("a"));
        assert_eq!(short_hash("x").len(), 16);
    }
}
