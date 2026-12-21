//! The real microphone source, via cpal.
//!
//! A cpal `Stream` is not `Send` on every platform, so the device is opened
//! and the stream is owned by a dedicated thread; the rest of the crate only
//! talks to it through channels and the [`AudioSink`].

use std::sync::mpsc;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};

use crate::capture::{AudioSink, AudioSource, SourceHandle};
use crate::error::{Result, VoiceError};

/// How long to wait for the audio thread to open the device.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// An input device, as listed for a settings dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevice {
    /// Human-readable name; pass it back to [`Recorder::start`](crate::Recorder::start).
    pub name: String,
    /// True for the system's default input.
    pub is_default: bool,
}

/// Lists the input devices of the default audio host.
pub fn list_input_devices() -> Result<Vec<InputDevice>> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().map(|d| device_name(&d));
    let devices = host.input_devices().map_err(map_cpal_error)?;
    Ok(devices
        .map(|d| {
            let name = device_name(&d);
            InputDevice {
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
            }
        })
        .collect())
}

fn device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| d.to_string())
}

fn device_matches(d: &cpal::Device, wanted: &str) -> bool {
    device_name(d) == wanted
        || d.to_string() == wanted
        || d.id().is_ok_and(|id| id.to_string() == wanted)
}

/// Maps a cpal error to a user-facing [`VoiceError`].
pub(crate) fn map_cpal_error(e: cpal::Error) -> VoiceError {
    // WASAPI reports a privacy block as a plain E_ACCESSDENIED.
    let text = e.to_string().to_ascii_lowercase();
    if text.contains("0x80070005") || text.contains("access is denied") {
        return VoiceError::PermissionDenied(permission_hint().into());
    }
    match e.kind() {
        ErrorKind::PermissionDenied => VoiceError::PermissionDenied(permission_hint().into()),
        ErrorKind::DeviceNotAvailable => VoiceError::NoMicrophone,
        ErrorKind::DeviceBusy => VoiceError::DeviceBusy,
        ErrorKind::HostUnavailable => {
            VoiceError::Audio(format!("the system audio service is not available ({e})"))
        }
        _ => VoiceError::Audio(e.to_string()),
    }
}

fn permission_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "allow Vibe in System Settings > Privacy & Security > Microphone, then try again"
    } else if cfg!(target_os = "windows") {
        "Windows blocked microphone access \u{2014} enable it in Settings \u{2192} Privacy & security \u{2192} Microphone (\"Let desktop apps access your microphone\")"
    } else {
        "check that your user may access audio devices (e.g. the `audio` group)"
    }
}

/// Records from a cpal input device (the default one, or one by name).
#[derive(Debug, Clone, Default)]
pub struct CpalSource {
    device: Option<String>,
}

impl CpalSource {
    /// `device`: a name from [`list_input_devices`], or `None` for the default.
    pub fn new(device: Option<String>) -> Self {
        Self { device }
    }
}

impl AudioSource for CpalSource {
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
        // The stream lives on its own fresh thread: cpal initializes COM
        // there itself (WASAPI), whatever the caller's apartment is.
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let device = self.device;
        let thread = std::thread::Builder::new()
            .name("vibe-voice-capture".into())
            .spawn(move || {
                let stream = match open_stream(device.as_deref(), sink) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                // Park until stopped (or the Recorder is dropped).
                let _ = stop_rx.recv();
                drop(stream);
            })
            .map_err(|e| VoiceError::Audio(format!("could not start audio thread: {e}")))?;

        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => Ok(SourceHandle::new(move || {
                let _ = stop_tx.send(());
                let _ = thread.join();
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                // The thread is stuck in the backend; detach it.
                let _ = stop_tx.send(());
                Err(VoiceError::Audio(
                    "timed out opening the microphone".to_string(),
                ))
            }
        }
    }
}

fn open_stream(wanted: Option<&str>, sink: AudioSink) -> Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = match wanted {
        None => host.default_input_device().ok_or_else(|| {
            log::warn!("voice: the system reports no default input device");
            VoiceError::NoMicrophone
        })?,
        Some(name) => host
            .input_devices()
            .map_err(map_cpal_error)?
            .find(|d| device_matches(d, name))
            .ok_or_else(|| VoiceError::DeviceNotFound(name.to_string()))?,
    };
    let supported = device.default_input_config().map_err(map_cpal_error)?;
    let format = supported.sample_format();
    let config = supported.config();
    log::info!(
        "voice: recording from {:?} ({} Hz, {} ch, {format})",
        device_name(&device),
        config.sample_rate,
        config.channels
    );

    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, sink),
        SampleFormat::I16 => build::<i16>(&device, config, sink),
        SampleFormat::U16 => build::<u16>(&device, config, sink),
        SampleFormat::I32 => build::<i32>(&device, config, sink),
        SampleFormat::I8 => build::<i8>(&device, config, sink),
        SampleFormat::U8 => build::<u8>(&device, config, sink),
        SampleFormat::F64 => build::<f64>(&device, config, sink),
        SampleFormat::I24 => build::<cpal::I24>(&device, config, sink),
        other => return Err(VoiceError::UnsupportedFormat(other.to_string())),
    }?;
    stream.play().map_err(map_cpal_error)?;
    Ok(stream)
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    sink: AudioSink,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels;
    let rate = config.sample_rate;
    let err_sink = sink.clone();
    let mut scratch: Vec<f32> = Vec::new();
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _info| {
                scratch.clear();
                scratch.extend(data.iter().map(|&s| s.to_sample::<f32>()));
                sink.push(&scratch, channels, rate);
            },
            move |e| {
                // Route changes and xruns are recoverable; keep recording.
                match e.kind() {
                    ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => {
                        log::debug!("voice: stream notice: {e}");
                    }
                    _ => {
                        log::warn!("voice: stream error: {e}");
                        err_sink.error(map_cpal_error(e).to_string());
                    }
                }
            },
            None,
        )
        .map_err(map_cpal_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpal_errors_map_to_friendly_messages() {
        let e = map_cpal_error(cpal::Error::new(ErrorKind::PermissionDenied));
        assert!(
            e.to_string().starts_with("microphone permission denied"),
            "{e}"
        );
        let e = map_cpal_error(cpal::Error::new(ErrorKind::DeviceNotAvailable));
        assert!(e.to_string().contains("no microphone found"));
        let e = map_cpal_error(cpal::Error::new(ErrorKind::DeviceBusy));
        assert!(matches!(e, VoiceError::DeviceBusy));
        // WASAPI's E_ACCESSDENIED (Windows microphone privacy off).
        let e = map_cpal_error(cpal::Error::with_message(
            ErrorKind::Other,
            "Failed to initialize audio client: Access is denied. (0x80070005)",
        ));
        assert!(matches!(e, VoiceError::PermissionDenied(_)), "{e}");
    }

    #[test]
    fn listing_devices_does_not_panic() {
        // CI machines have no microphone; this only checks the call is safe.
        let _ = list_input_devices();
    }
}
