//! Feature `streaming`: puts sherpa-onnx's prebuilt shared libraries
//! (`sherpa-onnx-c-api` + `onnxruntime`, Apache-2.0 / MIT) next to the
//! binaries Cargo builds (the profile folder, e.g. `target/release`), where
//! `src/streaming.rs` loads them at runtime and the installers pick them up.
//!
//! Nothing is linked: linked (statically or not) they would either clash
//! with whisper.cpp's C++ runtime or make every binary require them. The
//! archive is the official v2.0.4 release, checked against its SHA-256; it
//! is downloaded with `curl` and unpacked with `tar` (both on every
//! supported OS), once, into `target/sherpa-onnx-prebuilt`. Feature `tts`
//! (offline text-to-speech, the same libraries) turns `streaming` on. Offline,
//! `VIBE_SHERPA_ARCHIVE_DIR` may hold the archive. Any failure is a build
//! warning, not an error: the app then runs with Whisper live text only.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const VERSION: &str = "2.0.4";

/// (archive, sha256, files to copy) per target.
fn archive(os: &str, arch: &str) -> Option<(&'static str, &'static str, &'static [&'static str])> {
    Some(match (os, arch) {
        ("linux", "x86_64") => (
            "linux-x64-shared-lib",
            "aa6c181dc00285bb56ad0c9d7dcce77e536d44e265f96cb87da29cc8761ab242",
            &["libsherpa-onnx-c-api.so", "libonnxruntime.so"],
        ),
        ("macos", "aarch64") => (
            "osx-arm64-shared-lib",
            "9a4eed2cc5315d1de1edd5bba8c826605f1c2e319410c50c900f1b5df172751c",
            &["libsherpa-onnx-c-api.dylib", "libonnxruntime.dylib"],
        ),
        ("macos", "x86_64") => (
            "osx-x64-shared-lib",
            "eeec93f462987619adfa83799fecf81c7a919566909948f2bbfc241fba706397",
            &["libsherpa-onnx-c-api.dylib", "libonnxruntime.dylib"],
        ),
        ("windows", "x86_64") => (
            "win-x64-shared-MT-Release-lib",
            "895a0160132486804490370626028fc97eac9c2fa3fcf6284b838ebbe4d15050",
            &["sherpa-onnx-c-api.dll", "onnxruntime.dll"],
        ),
        _ => return None,
    })
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=VIBE_SHERPA_ARCHIVE_DIR");
    if env::var_os("CARGO_FEATURE_STREAMING").is_none() || env::var_os("DOCS_RS").is_some() {
        return;
    }
    if let Err(e) = run() {
        println!(
            "cargo:warning=streaming live dictation will be unavailable: sherpa-onnx libraries not installed ({e})"
        );
    }
}

fn run() -> Result<(), String> {
    let os = env::var("CARGO_CFG_TARGET_OS").map_err(|e| e.to_string())?;
    let arch = env::var("CARGO_CFG_TARGET_ARCH").map_err(|e| e.to_string())?;
    let (stem, sha, files) =
        archive(&os, &arch).ok_or_else(|| format!("no prebuilt archive for {os}/{arch}"))?;
    let out = PathBuf::from(env::var("OUT_DIR").map_err(|e| e.to_string())?);
    // OUT_DIR is <target>/[<triple>/]<profile>/build/<pkg>[-|/]<hash>/out.
    let profile_dir = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
        .ok_or("unexpected OUT_DIR")?
        .to_path_buf();
    let cache = target_dir(&out).join("sherpa-onnx-prebuilt");
    let name = format!("sherpa-onnx-v{VERSION}-{stem}");
    let unpacked = cache.join(&name).join("lib");
    if !files.iter().all(|f| unpacked.join(f).is_file()) {
        fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
        let file = format!("{name}.tar.bz2");
        let tarball = cache.join(&file);
        if !hash_ok(&tarball, sha) {
            match env::var_os("VIBE_SHERPA_ARCHIVE_DIR") {
                Some(dir) => {
                    fs::copy(Path::new(&dir).join(&file), &tarball)
                        .map_err(|e| format!("copying {file}: {e}"))?;
                }
                None => {
                    let url = format!(
                        "https://github.com/k2-fsa/sherpa-onnx/releases/download/v{VERSION}/{file}"
                    );
                    let ok = Command::new("curl")
                        .args(["-fsSL", "--retry", "3", "-o"])
                        .arg(&tarball)
                        .arg(&url)
                        .status()
                        .map_err(|e| format!("running curl: {e}"))?
                        .success();
                    if !ok {
                        return Err(format!("downloading {url} failed"));
                    }
                }
            }
            if !hash_ok(&tarball, sha) {
                let _ = fs::remove_file(&tarball);
                return Err(format!("{file}: checksum mismatch"));
            }
        }
        let mut tar = Command::new("tar");
        tar.arg("-xjf").arg(&file).arg("-C").arg(".");
        for f in files {
            tar.arg(format!("{name}/lib/{f}"));
        }
        let ok = tar
            .current_dir(&cache)
            .status()
            .map_err(|e| format!("running tar: {e}"))?
            .success();
        if !ok {
            return Err(format!("unpacking {file} failed"));
        }
    }
    for f in files {
        let dest = profile_dir.join(f);
        let src = unpacked.join(f);
        // Skip identical copies (keeps timestamps; a running app may hold
        // the old file open on Windows).
        if fs::metadata(&dest).map(|m| m.len()).ok() != fs::metadata(&src).map(|m| m.len()).ok() {
            fs::copy(&src, &dest).map_err(|e| format!("copying {f}: {e}"))?;
        }
    }
    Ok(())
}

/// `<target>`: `CARGO_TARGET_DIR`, else the `target` folder above OUT_DIR.
fn target_dir(out: &Path) -> PathBuf {
    if let Some(t) = env::var_os("CARGO_TARGET_DIR") {
        return PathBuf::from(t);
    }
    out.ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "target"))
        .map(Path::to_path_buf)
        .unwrap_or_else(|| out.to_path_buf())
}

fn hash_ok(path: &Path, sha: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex == sha
}
