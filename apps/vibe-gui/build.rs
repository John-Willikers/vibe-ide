//! Windows: embed the app icon and version info into vibe-gui.exe.
//! macOS: see the dead_strip_dylibs note in `main`.
//!
//! gpui loads the window/taskbar icon from icon resource 1 of the running
//! module, so the icon must have id 1. gpui embeds its own manifest
//! (RT_MANIFEST 1) from its own build script; this adds a separate resource
//! object with only ICON and VERSIONINFO, so the two never collide.

use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // sherpa-onnx (streaming live dictation) is loaded at runtime
    // (vibe-voice/src/streaming.rs) and never called directly, but its
    // -sys crate asks to link it: drop the unused dylib so the app starts
    // without it (GNU ld's --as-needed and MSVC already do this).
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-dead_strip_dylibs");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest_dir.join("../../assets/icon/vibe-ide.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    let ico = ico
        .canonicalize()
        .expect("assets/icon/vibe-ide.ico is missing");
    // RC string literals treat backslash as an escape.
    let ico = ico.display().to_string().replace('\\', "\\\\");
    // canonicalize() on Windows yields a \\?\ path, which rc.exe rejects.
    let ico = ico.strip_prefix("\\\\\\\\?\\\\").unwrap_or(&ico);

    let num = |k: &str| env::var(k).unwrap().parse::<u16>().unwrap_or(0);
    let (major, minor, patch) = (
        num("CARGO_PKG_VERSION_MAJOR"),
        num("CARGO_PKG_VERSION_MINOR"),
        num("CARGO_PKG_VERSION_PATCH"),
    );
    let version = env::var("CARGO_PKG_VERSION").unwrap();

    // Numeric constants instead of winver.h names: no include paths needed.
    // FILEOS 0x40004 = VOS_NT_WINDOWS32, FILETYPE 1 = VFT_APP.
    let rc = format!(
        r#"1 ICON "{ico}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3F
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "John-Willikers"
      VALUE "FileDescription", "Vibe IDE"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "vibe-gui"
      VALUE "LegalCopyright", "MIT License"
      VALUE "OriginalFilename", "vibe-gui.exe"
      VALUE "ProductName", "Vibe IDE"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("vibe-gui.rc");
    fs::write(&out, rc).unwrap();
    embed_resource::compile_for(&out, ["vibe-gui"], embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
