//! Whisper model downloads, app-wide: one download per model, shared by
//! Settings → Voice and the composer's "Download model" prompt, with
//! progress both can draw. The transfer itself is
//! [`vibe_voice::models::ensure_with`] on a background thread.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use gpui::{App, Global, SharedString};
use vibe_voice::models::{self, ModelKind};

/// Redraw interval while a download runs.
const TICK: Duration = Duration::from_millis(200);

#[derive(Default)]
struct Downloads {
    running: HashMap<ModelKind, Job>,
    /// The last failure per model (cleared by the next attempt).
    failed: HashMap<ModelKind, SharedString>,
}

impl Global for Downloads {}

struct Job {
    done: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
}

/// Where a model stands.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelStatus {
    /// On disk, ready.
    Installed,
    /// Being downloaded: bytes so far of `total`.
    Downloading { done: u64, total: u64 },
    /// Not on disk; the last attempt's error, if any.
    Missing { error: Option<SharedString> },
}

impl ModelStatus {
    /// `0.0..=1.0` while downloading.
    pub fn fraction(&self) -> Option<f32> {
        match self {
            Self::Downloading { done, total } if *total > 0 => {
                Some((*done as f64 / *total as f64).clamp(0.0, 1.0) as f32)
            }
            _ => None,
        }
    }
}

/// The status of `kind`.
pub fn status(kind: ModelKind, cx: &App) -> ModelStatus {
    let d = cx.try_global::<Downloads>();
    if let Some(job) = d.and_then(|d| d.running.get(&kind)) {
        return ModelStatus::Downloading {
            done: job.done.load(Ordering::Relaxed),
            total: kind.size_bytes(),
        };
    }
    if models::is_installed(kind) {
        return ModelStatus::Installed;
    }
    ModelStatus::Missing {
        error: d.and_then(|d| d.failed.get(&kind).cloned()),
    }
}

/// Start downloading `kind` (no-op if it is running or installed).
pub fn start(kind: ModelKind, cx: &mut App) {
    if models::is_installed(kind) {
        return;
    }
    let d = cx.default_global::<Downloads>();
    if d.running.contains_key(&kind) {
        return;
    }
    d.failed.remove(&kind);
    let done = Arc::new(AtomicU64::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    d.running.insert(
        kind,
        Job {
            done: done.clone(),
            cancel: cancel.clone(),
        },
    );
    log::info!("downloading whisper model {kind} ({})", kind.size_label());
    let finished = Arc::new(AtomicBool::new(false));
    let job = {
        let finished = finished.clone();
        cx.background_executor().spawn(async move {
            let r = models::ensure_with(kind, &cancel, |d, _| done.store(d, Ordering::Relaxed));
            finished.store(true, Ordering::Release);
            r
        })
    };
    // Redraw while it runs (progress bars), then record the outcome.
    cx.spawn(async move |cx| {
        while !finished.load(Ordering::Acquire) {
            cx.background_executor().timer(TICK).await;
            cx.refresh();
        }
        let result = job.await;
        cx.update(|cx| {
            let d = cx.default_global::<Downloads>();
            d.running.remove(&kind);
            match result {
                Ok(path) => log::info!("whisper model ready: {}", path.display()),
                Err(vibe_voice::VoiceError::Cancelled) => {}
                Err(e) => {
                    log::warn!("whisper model {kind}: {e}");
                    d.failed.insert(kind, e.to_string().into());
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Stop a running download (the partial file is kept and resumed later).
pub fn cancel(kind: ModelKind, cx: &mut App) {
    if let Some(job) = cx
        .try_global::<Downloads>()
        .and_then(|d| d.running.get(&kind))
    {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

/// Delete a downloaded model (and any partial download).
pub fn delete(kind: ModelKind) -> std::io::Result<()> {
    let path = models::path(kind).map_err(std::io::Error::other)?;
    vibe_voice::WhisperTranscriber::unload();
    let mut part = path.clone().into_os_string();
    part.push(".part");
    let _ = std::fs::remove_file(part);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// "Downloading… 42% (60 of 141 MB)".
pub fn progress_label(done: u64, total: u64) -> String {
    let pct = (done * 100).checked_div(total).unwrap_or(0);
    format!(
        "{pct}% ({} of {})",
        models::size_label(done).trim_end_matches(" MB"),
        models::size_label(total)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(
            progress_label(60 * 1024 * 1024, ModelKind::BaseEn.size_bytes()),
            "42% (60 of 141 MB)"
        );
        assert_eq!(progress_label(0, 0), "0% (0 of 0 MB)");
        let s = ModelStatus::Downloading {
            done: 50,
            total: 100,
        };
        assert_eq!(s.fraction(), Some(0.5));
        assert_eq!(ModelStatus::Installed.fraction(), None);
    }
}
