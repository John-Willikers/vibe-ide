//! "Start with Windows": the `Vibe Jarvis` value of
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, pointing at this
//! executable. Elsewhere there is nothing to toggle.
//!
//! The first run turns it on once ([`crate::settings::JarvisSettings`]
//! records that it did); after that only the tray menu changes it.

use std::path::Path;

/// The Run key's value name.
pub const VALUE_NAME: &str = "Vibe Jarvis";
/// The Run key, under HKCU.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// The command line stored in the Run key for `exe`.
pub fn command_for(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Whether the toggle exists on this platform.
pub const SUPPORTED: bool = cfg!(windows);

/// Whether this copy offers the toggle: on Windows, and not for a
/// development build (`--remote-dir .vibe-dev`), which must never take
/// over the installed Jarvis's Run value.
pub fn supported() -> bool {
    SUPPORTED && !vibe_client::target::is_dev_remote()
}

/// Whether Jarvis starts with Windows (the value is there and names `exe`).
pub fn is_enabled(exe: &Path) -> bool {
    imp::get().is_some_and(|v| v.eq_ignore_ascii_case(&command_for(exe)))
}

/// Turn starting with Windows on or off.
pub fn set_enabled(exe: &Path, on: bool) -> std::io::Result<()> {
    if on {
        imp::set(&command_for(exe))
    } else {
        imp::delete()
    }
}

#[cfg(windows)]
mod imp {
    use super::{RUN_KEY, VALUE_NAME};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn get() -> Option<String> {
        let key = wide(RUN_KEY);
        let name = wide(VALUE_NAME);
        let mut buf = vec![0u16; 2048];
        let mut size = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let len = (size as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..len.min(buf.len())]))
    }

    pub fn set(command: &str) -> std::io::Result<()> {
        let key = wide(RUN_KEY);
        let name = wide(VALUE_NAME);
        let data = wide(command);
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        };
        if rc == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(rc as i32))
        }
    }

    pub fn delete() -> std::io::Result<()> {
        let key = wide(RUN_KEY);
        let name = wide(VALUE_NAME);
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(rc as i32))
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn get() -> Option<String> {
        None
    }
    pub fn set(_command: &str) -> std::io::Result<()> {
        Err(std::io::Error::other("start with Windows is Windows only"))
    }
    pub fn delete() -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_command_is_quoted() {
        assert_eq!(
            command_for(Path::new(r"C:\Program Files\Vibe IDE\vibe-jarvis.exe")),
            r#""C:\Program Files\Vibe IDE\vibe-jarvis.exe""#
        );
    }
}
