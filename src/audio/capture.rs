use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::config::AudioConfig;
use crate::error::{RdfError, Result};
use cpal::Sample;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Sender, TrySendError};

/// The sample formats capture can take, best first.
const SAMPLE_FORMATS: [cpal::SampleFormat; 4] = [
    cpal::SampleFormat::F32,
    cpal::SampleFormat::I32,
    cpal::SampleFormat::I24,
    cpal::SampleFormat::I16,
];

fn input_devices() -> Result<impl Iterator<Item = cpal::Device>> {
    cpal::default_host()
        .input_devices()
        .map_err(|e| RdfError::AudioDevice(format!("Failed to enumerate devices: {}", e)))
}

/// The system's own name for a device, which unlike its description is
/// unique: one card is usually offered in several ways under one description.
fn device_id(description: &cpal::DeviceDescription) -> &str {
    description.driver().unwrap_or(description.name())
}

/// List the input devices, one a line, each led by the name that picks it out
/// from the others.
pub fn list_input_devices() -> Result<Vec<String>> {
    Ok(input_devices()?
        .filter_map(|device| device.description().ok())
        .map(|description| {
            let id = device_id(&description);
            let mut details: Vec<&str> = description.extended().collect();
            if details.is_empty() {
                details.push(description.name());
            }
            details.retain(|detail| *detail != id);
            if details.is_empty() {
                id.to_string()
            } else {
                format!("{id}  ({})", details.join("; "))
            }
        })
        .collect())
}

/// How well a device answers to the name asked for, lower being better, or
/// None if it does not.
fn match_rank(wanted: &str, id: &str, name: &str) -> Option<u8> {
    let (wanted, id, name) = (
        wanted.to_lowercase(),
        id.to_lowercase(),
        name.to_lowercase(),
    );
    if id == wanted {
        Some(0)
    } else if name == wanted {
        Some(1)
    } else if id.contains(&wanted) || name.contains(&wanted) {
        Some(2)
    } else {
        None
    }
}

/// The best sample format and rate a device offers: the rate nearest the
/// configured one, then the most precise format.
fn pick_format(device: &cpal::Device, config: &AudioConfig) -> Option<(cpal::SampleFormat, u32)> {
    device
        .supported_input_configs()
        .ok()?
        .filter(|range| range.channels() == config.channels)
        .filter_map(|range| {
            let preference = SAMPLE_FORMATS
                .iter()
                .position(|format| *format == range.sample_format())?;
            let rate = config
                .sample_rate
                .clamp(range.min_sample_rate(), range.max_sample_rate());
            Some((rate.abs_diff(config.sample_rate), preference, rate))
        })
        .min()
        .map(|(_, preference, rate)| (SAMPLE_FORMATS[preference], rate))
}

fn no_usable_format(device: &cpal::Device, config: &AudioConfig) -> String {
    format!(
        "no {}-channel input in a format this program takes; it supports: {}",
        config.channels,
        describe_configs(device)
    )
}

/// The best match for a name that can also be captured from.
fn find_device(
    name: &str,
    config: &AudioConfig,
) -> Result<(cpal::Device, cpal::SampleFormat, u32)> {
    let mut matches: Vec<(u8, String, cpal::Device)> = input_devices()?
        .filter_map(|device| {
            let description = device.description().ok()?;
            let id = device_id(&description);
            let rank = match_rank(name, id, description.name())?;
            Some((rank, id.to_string(), device))
        })
        .collect();
    matches.sort_by_key(|(rank, _, _)| *rank);
    // Asked for by its own name, a device is not to be swapped for another.
    if matches.first().is_some_and(|(rank, _, _)| *rank == 0) {
        matches.truncate(1);
    }
    if matches.is_empty() {
        return Err(RdfError::AudioDevice(format!(
            "No input device matching '{name}'"
        )));
    }
    let mut refusals = Vec::new();
    for (_, id, device) in matches {
        match pick_format(&device, config) {
            Some((format, rate)) => return Ok((device, format, rate)),
            None => refusals.push(format!("{id}: {}", no_usable_format(&device, config))),
        }
    }
    Err(RdfError::AudioDevice(format!(
        "No usable input device matching '{name}': {}",
        refusals.join("; ")
    )))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut send_chunk: impl FnMut(Vec<f32>, &cpal::InputCallbackInfo) + Send + 'static,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> std::result::Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    device.build_input_stream(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            // Non-finite samples are zeroed for the same reason the WAV
            // source zeroes them: a driver glitch should read as a dropout,
            // not poison the filters and the output.
            let samples = data
                .iter()
                .map(|&sample| f32::from_sample(sample))
                .map(|sample| if sample.is_finite() { sample } else { 0.0 })
                .collect();
            send_chunk(samples, info);
        },
        on_error,
        None,
    )
}

/// A buffer of interleaved samples, tagged with the number of frames
/// (per-channel samples) lost immediately before it, either because the
/// consumer could not keep up or because the device overran. The gap travels with the chunk so the consumer can
/// advance the DSP clock at the exact point in the stream where audio was
/// lost, rather than at dequeue time (up to a full queue later).
pub struct AudioChunk {
    pub gap_before_frames: usize,
    /// When the first frame was captured, by the system clock.
    pub captured_at: SystemTime,
    pub samples: Vec<f32>,
}

/// Message from the capture callbacks: a gap-tagged chunk, or a fatal stream
/// error that ends capture.
pub type AudioMessage = std::result::Result<AudioChunk, cpal::Error>;

/// Whether capture is over. The rest are notices about a stream that cpal
/// keeps running: an overrun it has restarted from, a reroute it followed, or
/// a refusal of real-time priority.
fn ends_capture(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

/// Counts the frames lost ahead of the next chunk to be delivered.
struct GapCounter {
    sample_rate: u32,
    /// Raised by the stream's error callback when the device overruns.
    overrun: Arc<AtomicBool>,
    /// When the frame after the last captured one was due.
    next_due: Option<cpal::StreamInstant>,
    pending_frames: usize,
}

impl GapCounter {
    fn new(sample_rate: u32, overrun: Arc<AtomicBool>) -> Self {
        Self {
            sample_rate,
            overrun,
            next_due: None,
            pending_frames: 0,
        }
    }

    /// Note a chunk's arrival, charging any overrun before it to the gap.
    ///
    /// The device does not say how many frames an overrun lost, so that is
    /// read off the capture clock, and only then: between overruns the frame
    /// count is exact and the clock merely jitters around it.
    fn chunk_captured(&mut self, at: cpal::StreamInstant, frames: usize) {
        if self.overrun.swap(false, Ordering::Relaxed)
            && let Some(due) = self.next_due
        {
            let late = at.saturating_duration_since(due).as_secs_f64();
            let lost = (late * self.sample_rate as f64).round() as usize;
            // Never zero: the audio is discontinuous even if the clock
            // cannot say by how much, and the filters have to know.
            self.pending_frames += lost.max(1);
        }
        self.next_due = at.checked_add(Duration::from_secs_f64(
            frames as f64 / self.sample_rate as f64,
        ));
    }

    fn chunk_delivered(&mut self) {
        self.pending_frames = 0;
    }

    fn chunk_dropped(&mut self, frames: usize) {
        self.pending_frames += frames;
    }
}

pub struct AudioCapture {
    stream: cpal::Stream,
    sample_rate: u32,
}

/// Render a device's supported input configs for an error message, so a
/// refusal tells the user what the device would have accepted.
fn describe_configs(device: &cpal::Device) -> String {
    let Ok(ranges) = device.supported_input_configs() else {
        return "unavailable".to_string();
    };
    let described: Vec<String> = ranges
        .map(|r| {
            let (lo, hi) = (r.min_sample_rate(), r.max_sample_rate());
            if lo == hi {
                format!("{} ch {} @ {} Hz", r.channels(), r.sample_format(), lo)
            } else {
                format!(
                    "{} ch {} @ {}-{} Hz",
                    r.channels(),
                    r.sample_format(),
                    lo,
                    hi
                )
            }
        })
        .collect();
    if described.is_empty() {
        "none".to_string()
    } else {
        described.join(", ")
    }
}

impl AudioCapture {
    /// The rate the stream actually runs at, which the DSP chain must be
    /// built against; it may differ from the configured rate when the
    /// device cannot do that rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn new(
        config: &AudioConfig,
        tx: Sender<AudioMessage>,
        device_name: Option<&str>,
    ) -> Result<Self> {
        let (device, sample_format, sample_rate) = match device_name {
            Some(name) => find_device(name, config)?,
            None => {
                let device = cpal::default_host()
                    .default_input_device()
                    .ok_or_else(|| RdfError::AudioDevice("No input device found".into()))?;
                let (format, rate) = pick_format(&device, config).ok_or_else(|| {
                    RdfError::AudioDevice(format!(
                        "The default input device cannot be used: {}",
                        no_usable_format(&device, config)
                    ))
                })?;
                (device, format, rate)
            }
        };

        match device.description() {
            Ok(desc) => log::info!("Input device: {:?}", desc),
            Err(_) => log::info!("Input device: Unknown"),
        }

        if sample_rate != config.sample_rate {
            log::warn!(
                "Device cannot capture at {} Hz; using {} Hz",
                config.sample_rate,
                sample_rate
            );
        }

        let stream_config = cpal::StreamConfig {
            channels: config.channels,
            sample_rate,
            buffer_size: cpal::BufferSize::Fixed(config.buffer_size as u32),
        };

        // Build input stream with callback
        let error_tx = tx.clone();
        let overrun = Arc::new(AtomicBool::new(false));
        // Frames lost since the last successful send are carried forward on
        // the next chunk that gets through.
        //
        // This runs on the real-time audio thread: never block. If the
        // consumer lags and the channel fills, drop the chunk and account
        // for it instead of stalling the driver.
        let mut gap = GapCounter::new(sample_rate, Arc::clone(&overrun));
        let send_chunk = move |samples: Vec<f32>, info: &cpal::InputCallbackInfo| {
            // Data is interleaved stereo.
            let frames = samples.len() / 2;
            let timestamp = info.timestamp();
            gap.chunk_captured(timestamp.capture, frames);
            let age = timestamp
                .callback
                .saturating_duration_since(timestamp.capture);
            let now = SystemTime::now();
            let chunk = AudioChunk {
                gap_before_frames: gap.pending_frames,
                captured_at: now.checked_sub(age).unwrap_or(now),
                samples,
            };
            match tx.try_send(Ok(chunk)) {
                Ok(()) => gap.chunk_delivered(),
                Err(TrySendError::Full(_)) => gap.chunk_dropped(frames),
                Err(TrySendError::Disconnected(_)) => {
                    log::warn!("Audio receiver dropped");
                }
            }
        };
        let error_callback = move |err: cpal::Error| {
            if !ends_capture(err.kind()) {
                log::warn!("Audio stream: {}", err);
                if err.kind() == cpal::ErrorKind::Xrun {
                    overrun.store(true, Ordering::Relaxed);
                }
                return;
            }
            // Forward the error so a consumer blocked in recv() wakes
            // up instead of hanging after the stream dies. Not the RT
            // data callback, so a briefly blocking send is fine.
            log::error!("Audio stream error: {}", err);
            let _ = error_tx.send(Err(err));
        };
        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                build_stream::<f32>(&device, stream_config, send_chunk, error_callback)
            }
            cpal::SampleFormat::I32 => {
                build_stream::<i32>(&device, stream_config, send_chunk, error_callback)
            }
            cpal::SampleFormat::I24 => {
                build_stream::<cpal::I24>(&device, stream_config, send_chunk, error_callback)
            }
            cpal::SampleFormat::I16 => {
                build_stream::<i16>(&device, stream_config, send_chunk, error_callback)
            }
            _ => unreachable!("pick_format only returns SAMPLE_FORMATS"),
        }
        .map_err(|e| RdfError::AudioStream(format!("{}", e)))?;

        // Real-time priority for the callback thread comes from cpal's
        // realtime-dbus feature (enabled in Cargo.toml), which
        // promotes the stream thread from inside cpal. Promoting from here
        // would only boost the caller's (setup) thread.
        stream
            .play()
            .map_err(|e| RdfError::AudioStream(format!("{}", e)))?;

        Ok(Self {
            stream,
            sample_rate,
        })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.stream.pause();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48_000;
    const CHUNK_FRAMES: usize = 1024;

    fn at_frame(frame: u64) -> cpal::StreamInstant {
        cpal::StreamInstant::from_nanos(frame * 1_000_000_000 / SAMPLE_RATE as u64)
    }

    fn counter() -> (GapCounter, Arc<AtomicBool>) {
        let overrun = Arc::new(AtomicBool::new(false));
        (GapCounter::new(SAMPLE_RATE, Arc::clone(&overrun)), overrun)
    }

    #[test]
    fn test_device_is_matched_by_its_own_name_first() {
        const NAME: &str = "HDA Intel PCH, ALC269VC Analog";
        let rank = |wanted, id| match_rank(wanted, id, NAME);
        assert_eq!(rank("hw:CARD=PCH,DEV=0", "hw:CARD=PCH,DEV=0"), Some(0));
        assert_eq!(rank("hw:CARD=PCH,DEV=0", "plughw:CARD=PCH,DEV=0"), Some(2));
        assert_eq!(rank("hda intel pch, alc269vc analog", "hw:0"), Some(1));
        assert_eq!(rank("intel", "hw:0"), Some(2));
        assert_eq!(rank("usb", "hw:0"), None);
    }

    #[test]
    fn test_only_unrecoverable_errors_end_capture() {
        use cpal::ErrorKind;
        assert!(!ends_capture(ErrorKind::Xrun));
        assert!(!ends_capture(ErrorKind::DeviceChanged));
        assert!(!ends_capture(ErrorKind::RealtimeDenied));
        assert!(ends_capture(ErrorKind::DeviceNotAvailable));
        assert!(ends_capture(ErrorKind::StreamInvalidated));
        assert!(ends_capture(ErrorKind::BackendError));
    }

    #[test]
    fn test_overrun_gap_is_read_from_capture_clock() {
        let (mut gap, overrun) = counter();
        gap.chunk_captured(at_frame(0), CHUNK_FRAMES);
        gap.chunk_delivered();
        overrun.store(true, Ordering::Relaxed);
        gap.chunk_captured(at_frame(1024 + 5000), CHUNK_FRAMES);
        assert_eq!(gap.pending_frames, 5000);
        gap.chunk_delivered();
        gap.chunk_captured(at_frame(2048 + 5000), CHUNK_FRAMES);
        assert_eq!(gap.pending_frames, 0);
    }

    #[test]
    fn test_clock_jitter_without_overrun_is_not_a_gap() {
        let (mut gap, _overrun) = counter();
        gap.chunk_captured(at_frame(0), CHUNK_FRAMES);
        gap.chunk_captured(at_frame(1024 + 40), CHUNK_FRAMES);
        assert_eq!(gap.pending_frames, 0);
    }

    #[test]
    fn test_overrun_with_unusable_clock_still_marks_a_gap() {
        let (mut gap, overrun) = counter();
        gap.chunk_captured(at_frame(0), CHUNK_FRAMES);
        overrun.store(true, Ordering::Relaxed);
        gap.chunk_captured(at_frame(0), CHUNK_FRAMES);
        assert_eq!(gap.pending_frames, 1);
    }

    #[test]
    fn test_overrun_adds_to_chunks_dropped_before_it() {
        let (mut gap, overrun) = counter();
        gap.chunk_captured(at_frame(0), CHUNK_FRAMES);
        gap.chunk_dropped(CHUNK_FRAMES);
        overrun.store(true, Ordering::Relaxed);
        gap.chunk_captured(at_frame(1024 + 500), CHUNK_FRAMES);
        assert_eq!(gap.pending_frames, CHUNK_FRAMES + 500);
    }
}
