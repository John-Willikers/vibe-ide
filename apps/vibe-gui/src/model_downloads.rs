//! Whisper model downloads, app-wide: one download per model, shared by
//! Settings → Voice and the composer's "Download model" prompt, with
//! progress both can draw. The transfer itself is
//! [`vibe_voice::models::ensure_with`] on a background thread.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    rate: Arc<Mutex<RateMeter>>,
}

/// Download speed over the last few seconds, from `(time, bytes)` samples.
#[derive(Debug, Default)]
pub struct RateMeter {
    samples: VecDeque<(Instant, u64)>,
}

/// The window the speed is averaged over.
const RATE_WINDOW: Duration = Duration::from_secs(5);

impl RateMeter {
    /// Record that `bytes` were done at `at`.
    pub fn push(&mut self, at: Instant, bytes: u64) {
        if self
            .samples
            .back()
            .is_some_and(|(t, _)| at.duration_since(*t) < Duration::from_millis(100))
        {
            return;
        }
        self.samples.push_back((at, bytes));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| at.duration_since(*t) > RATE_WINDOW)
            && self.samples.len() > 2
        {
            self.samples.pop_front();
        }
    }

    /// Bytes per second, once there is half a second of data.
    pub fn rate(&self) -> Option<f64> {
        let (t0, b0) = self.samples.front()?;
        let (t1, b1) = self.samples.back()?;
        let secs = t1.duration_since(*t0).as_secs_f64();
        (secs >= 0.5 && b1 >= b0).then(|| (b1 - b0) as f64 / secs)
    }
}

/// Where a model stands.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelStatus {
    /// On disk, ready.
    Installed,
    /// Being downloaded: bytes so far of `total`, and the recent speed
    /// in bytes per second once known.
    Downloading {
        done: u64,
        total: u64,
        rate: Option<f64>,
    },
    /// Not on disk; the last attempt's error, if any.
    Missing { error: Option<SharedString> },
}

impl ModelStatus {
    /// `0.0..=1.0` while downloading.
    pub fn fraction(&self) -> Option<f32> {
        match self {
            Self::Downloading { done, total, .. } if *total > 0 => {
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
            rate: job.rate.lock().ok().and_then(|r| r.rate()),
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
    let rate = Arc::new(Mutex::new(RateMeter::default()));
    d.running.insert(
        kind,
        Job {
            done: done.clone(),
            cancel: cancel.clone(),
            rate: rate.clone(),
        },
    );
    log::info!(
        "voice: downloading the whisper model {kind} ({}) to {}",
        kind.size_label(),
        models::path(kind).map_or_else(|e| e.to_string(), |p| p.display().to_string())
    );
    let finished = Arc::new(AtomicBool::new(false));
    // A plain thread with the panic caught: a crashed download must still
    // report back (the UI polls `finished`).
    let (tx, rx) = futures_oneshot();
    {
        let done_flag = finished.clone();
        let spawned = std::thread::Builder::new()
            .name("vibe-voice-download".into())
            .spawn(move || {
                let started = Instant::now();
                let mut logged_tenth = 0;
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    models::ensure_with(kind, &cancel, |d, total| {
                        done.store(d, Ordering::Relaxed);
                        if let Ok(mut r) = rate.lock() {
                            r.push(Instant::now(), d);
                        }
                        let tenth = (d * 10).checked_div(total).unwrap_or(0);
                        if tenth > logged_tenth {
                            logged_tenth = tenth;
                            log::info!(
                                "voice: download {kind}: {} after {:.1?}",
                                progress_label(d, total),
                                started.elapsed()
                            );
                        }
                    })
                }))
                .unwrap_or_else(|_| {
                    Err(vibe_voice::VoiceError::Internal(
                        "the model download crashed".into(),
                    ))
                });
                let _ = tx.send(r);
                done_flag.store(true, Ordering::Release);
            });
        if let Err(e) = spawned {
            log::warn!("voice: could not start the download thread: {e}");
            finished.store(true, Ordering::Release);
        }
    }
    // Redraw while it runs (progress bars), then record the outcome.
    cx.spawn(async move |cx| {
        while !finished.load(Ordering::Acquire) {
            cx.background_executor().timer(TICK).await;
            cx.refresh();
        }
        let result = rx.try_recv().unwrap_or_else(|_| {
            Err(vibe_voice::VoiceError::Internal(
                "the model download stopped without an answer".into(),
            ))
        });
        cx.update(|cx| {
            let d = cx.default_global::<Downloads>();
            d.running.remove(&kind);
            match result {
                Ok(path) => log::info!("voice: whisper model ready: {}", path.display()),
                Err(vibe_voice::VoiceError::Cancelled) => {}
                Err(e) => {
                    log::warn!("voice: downloading the whisper model {kind} failed: {e}");
                    d.failed.insert(kind, e.to_string().into());
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Screenshots: pretend `kind` is downloading, `done` bytes in at `rate`
/// bytes/s (it never finishes; cancel clears it).
#[doc(hidden)]
pub fn preview_downloading(kind: ModelKind, done: u64, rate: f64, cx: &mut App) {
    let now = Instant::now();
    let mut meter = RateMeter::default();
    meter.push(
        now - Duration::from_secs(2),
        done.saturating_sub((rate * 2.0) as u64),
    );
    meter.push(now, done);
    cx.default_global::<Downloads>().running.insert(
        kind,
        Job {
            done: Arc::new(AtomicU64::new(done)),
            cancel: Arc::new(AtomicBool::new(false)),
            rate: Arc::new(Mutex::new(meter)),
        },
    );
}

/// A one-shot result channel (std's mpsc: the sender is moved into the
/// download thread, so the receiver errors if that thread dies).
fn futures_oneshot<T>() -> (std::sync::mpsc::SyncSender<T>, std::sync::mpsc::Receiver<T>) {
    std::sync::mpsc::sync_channel(1)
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

/// "412 / 1,549 MB (26%) · 3.1 MB/s · ~6 min left" (MiB, like the sizes
/// in the model list and Windows Explorer).
pub fn download_label(done: u64, total: u64, rate: Option<f64>) -> String {
    let mb = |b: u64| thousands((b as f64 / (1024.0 * 1024.0)).round() as u64);
    let pct = (done * 100).checked_div(total).unwrap_or(0);
    let mut s = format!("{} / {} MB ({pct}%)", mb(done), mb(total));
    if let Some(r) = rate.filter(|r| *r > 0.0) {
        let per_sec = r / (1024.0 * 1024.0);
        if per_sec >= 10.0 {
            s.push_str(&format!(" \u{b7} {per_sec:.0} MB/s"));
        } else {
            s.push_str(&format!(" \u{b7} {per_sec:.1} MB/s"));
        }
        let left = total.saturating_sub(done) as f64 / r;
        s.push_str(&format!(" \u{b7} {}", eta_label(left)));
    }
    s
}

/// "~6 min left", "~40 s left", "~1 h 5 min left".
pub fn eta_label(secs: f64) -> String {
    let secs = secs.max(0.0).round() as u64;
    if secs < 60 {
        format!("~{} s left", secs.max(1))
    } else if secs < 3600 {
        format!("~{} min left", secs.div_ceil(60))
    } else {
        format!("~{} h {} min left", secs / 3600, (secs % 3600) / 60)
    }
}

/// `1,624` for 1624.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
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
            rate: None,
        };
        assert_eq!(s.fraction(), Some(0.5));
        assert_eq!(ModelStatus::Installed.fraction(), None);
    }

    #[test]
    fn download_label_has_speed_and_eta() {
        let mib = 1024 * 1024;
        let total = ModelKind::LargeV3Turbo.size_bytes();
        assert_eq!(
            download_label(412 * mib, total, Some(3.0 * mib as f64)),
            "412 / 1,549 MB (26%) \u{b7} 3.0 MB/s \u{b7} ~7 min left"
        );
        assert_eq!(
            download_label(60 * mib, ModelKind::BaseEn.size_bytes(), None),
            "60 / 141 MB (42%)"
        );
        assert_eq!(
            download_label(0, 100 * mib, Some(25.0 * mib as f64)),
            "0 / 100 MB (0%) \u{b7} 25 MB/s \u{b7} ~4 s left"
        );
        assert_eq!(eta_label(0.2), "~1 s left");
        assert_eq!(eta_label(61.0), "~2 min left");
        assert_eq!(eta_label(3_900.0), "~1 h 5 min left");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(12), "12");
    }

    #[test]
    fn rate_meter_averages_recent_samples() {
        let t0 = Instant::now();
        let mut m = RateMeter::default();
        assert_eq!(m.rate(), None);
        m.push(t0, 0);
        m.push(t0 + Duration::from_millis(50), 999); // too soon: ignored
        assert_eq!(m.rate(), None);
        for i in 1..=20u64 {
            m.push(t0 + Duration::from_millis(500 * i), i * 1_000_000);
        }
        // 2 MB/s throughout.
        let r = m.rate().unwrap();
        assert!((r - 2_000_000.0).abs() < 1.0, "{r}");
        // Only the last ~5 s count: a stall shows up quickly.
        let t = t0 + Duration::from_secs(10);
        for i in 1..=12u64 {
            m.push(t + Duration::from_millis(500 * i), 20_000_000);
        }
        assert!(m.rate().unwrap() < 200_000.0);
    }
}
