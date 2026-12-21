//! Downloading an app update from the daemon ([`download_update`]): one
//! `DownloadUpdate` request per chunk into `<dest>.part`, resumed from
//! whatever an interrupted attempt left there, then checked against the
//! sha256 the daemon announced and renamed to `dest`.

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use vibe_proto::{ClientMsg, ErrorCode, ServerMsg};

use crate::{Client, TransportError};

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// The file arrived complete but isn't what the daemon announced; the
    /// partial file was removed, so a retry starts over.
    #[error("the download is corrupt (sha256 {got}, expected {want})")]
    Checksum { want: String, got: String },
    /// The daemon answered with something that doesn't fit.
    #[error("unexpected reply from the daemon: {0}")]
    Protocol(String),
}

/// Where the partial download of `dest` lives: `<dest>.part`.
pub fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

/// Download build `build`'s installer to `dest`, resuming `<dest>.part`
/// if an earlier attempt left one, and check it against `sha256`
/// (lowercase hex). `progress(done, total)` is called after every chunk.
/// Returns the size.
pub async fn download_update(
    client: &Client,
    build: u64,
    sha256: &str,
    dest: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<u64, DownloadError> {
    download_chunks(
        client,
        sha256,
        dest,
        progress,
        |offset| ClientMsg::DownloadUpdate { build, offset },
        |reply, offset| {
            let ServerMsg::UpdateChunk {
                build: b,
                offset: o,
                bytes,
                total,
            } = reply
            else {
                return Err(DownloadError::Protocol(format!("{reply:?}")));
            };
            if b != build || o != offset {
                return Err(DownloadError::Protocol(format!(
                    "chunk of build {b} at {o}, asked for build {build} at {offset}"
                )));
            }
            Ok((bytes, total))
        },
    )
    .await
}

/// Download artifact `index` of run `run_id` (a client run's file, see
/// [`vibe_proto::RunInfo::artifacts`]) to `dest` like [`download_update`]:
/// resumable, checked against `sha256`.
pub async fn download_artifact(
    client: &Client,
    run_id: &str,
    index: u32,
    sha256: &str,
    dest: &Path,
    progress: impl FnMut(u64, u64),
) -> Result<u64, DownloadError> {
    download_chunks(
        client,
        sha256,
        dest,
        progress,
        |offset| ClientMsg::DownloadArtifact {
            run_id: run_id.to_string(),
            index,
            offset,
        },
        |reply, offset| {
            let ServerMsg::ArtifactChunk {
                run_id: r,
                index: i,
                offset: o,
                bytes,
                total,
            } = reply
            else {
                return Err(DownloadError::Protocol(format!("{reply:?}")));
            };
            if r != run_id || i != index || o != offset {
                return Err(DownloadError::Protocol(format!(
                    "chunk of {r}#{i} at {o}, asked for {run_id}#{index} at {offset}"
                )));
            }
            Ok((bytes, total))
        },
    )
    .await
}

/// The resumable, checked chunk loop behind both downloads: `request`
/// asks for the chunk at an offset, `unpack` checks the reply and returns
/// `(bytes, total)`.
async fn download_chunks(
    client: &Client,
    sha256: &str,
    dest: &Path,
    mut progress: impl FnMut(u64, u64),
    request: impl Fn(u64) -> ClientMsg,
    unpack: impl Fn(ServerMsg, u64) -> Result<(Vec<u8>, u64), DownloadError>,
) -> Result<u64, DownloadError> {
    let part = partial_path(dest);
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&part)
        .await?;
    let mut offset = file.metadata().await?.len();
    let mut restarted = false;
    let total = loop {
        let reply = match client.request(request(offset)).await {
            // The partial file is longer than the installer (a leftover
            // of something else): start over, once.
            Err(e) if e.code() == Some(ErrorCode::InvalidRequest) && offset > 0 && !restarted => {
                restarted = true;
                file.set_len(0).await?;
                offset = 0;
                continue;
            }
            r => r?,
        };
        let (bytes, total) = unpack(reply, offset)?;
        if offset > total {
            // A leftover from some other file: start over.
            file.set_len(0).await?;
            offset = 0;
            continue;
        }
        if bytes.is_empty() && offset < total {
            return Err(DownloadError::Protocol(format!(
                "empty chunk at {offset} of {total}"
            )));
        }
        file.write_all(&bytes).await?;
        offset += bytes.len() as u64;
        progress(offset, total);
        if offset >= total {
            break total;
        }
    };
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    let got = sha256_of(&part).await?;
    if !got.eq_ignore_ascii_case(sha256) {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(DownloadError::Checksum {
            want: sha256.to_string(),
            got,
        });
    }
    tokio::fs::rename(&part, dest).await?;
    Ok(total)
}

/// Lowercase-hex sha256 of a file.
pub async fn sha256_of(path: &Path) -> io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_sits_next_to_the_destination() {
        assert_eq!(
            partial_path(Path::new("/tmp/VibeIDE-Update-58.exe")),
            Path::new("/tmp/VibeIDE-Update-58.exe.part")
        );
    }
}
