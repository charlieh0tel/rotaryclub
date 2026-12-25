use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use hound::{WavReader, WavSpec};

use super::AudioCapture;
use super::capture::AudioMessage;
use crate::config::AudioConfig;
use crate::error::{RdfError, Result};

pub trait AudioSource: Send {
    fn next_buffer(&mut self) -> Result<Option<Vec<f32>>>;
    fn sample_rate(&self) -> u32;

    /// Frames (per-channel samples) lost since the last call, e.g. capture
    /// chunks dropped under overload. Callers advance the DSP clock by this
    /// amount so timestamps stay on the real timeline.
    fn take_dropped_frames(&mut self) -> usize {
        0
    }

    /// When the first frame of the last buffer was captured, or None for a
    /// recording, whose capture time is unknown.
    fn captured_at(&self) -> Option<SystemTime> {
        None
    }
}

// ~700 ms of slack at the default 1024-sample buffers / 48 kHz before the
// capture callback starts dropping chunks.
const CAPTURE_CHANNEL_DEPTH: usize = 32;

pub struct DeviceSource {
    rx: Receiver<AudioMessage>,
    sample_rate: u32,
    _capture: AudioCapture,
    // Gap (frames) that preceded the buffer returned by the last
    // next_buffer call, awaiting collection by take_dropped_frames.
    pending_gap_frames: usize,
    captured_at: Option<SystemTime>,
    total_dropped_frames: u64,
    shutdown: Option<Arc<AtomicBool>>,
}

impl DeviceSource {
    pub fn new(config: &AudioConfig, device_name: Option<&str>) -> Result<Self> {
        let (tx, rx) = crossbeam_channel::bounded(CAPTURE_CHANNEL_DEPTH);
        let capture = AudioCapture::new(config, tx, device_name)?;
        Ok(Self {
            rx,
            // The negotiated rate, not the configured one: the DSP chain is
            // built from what this reports, so it must be what the stream
            // actually delivers.
            sample_rate: capture.sample_rate(),
            _capture: capture,
            pending_gap_frames: 0,
            captured_at: None,
            total_dropped_frames: 0,
            shutdown: None,
        })
    }

    /// Observe a shutdown flag while waiting for audio, so a caller's stop
    /// request ends the blocking wait even if the device goes silent
    /// without raising a stream error.
    pub fn set_shutdown_flag(&mut self, flag: Arc<AtomicBool>) {
        self.shutdown = Some(flag);
    }
}

impl AudioSource for DeviceSource {
    fn next_buffer(&mut self) -> Result<Option<Vec<f32>>> {
        // Wait in bounded slices so the shutdown flag is observed even when
        // a silently-dead device delivers neither data nor a stream error.
        loop {
            if let Some(flag) = &self.shutdown
                && flag.load(Ordering::Relaxed)
            {
                return Ok(None);
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(chunk)) => {
                    self.captured_at = Some(chunk.captured_at);
                    if chunk.gap_before_frames > 0 {
                        self.pending_gap_frames = chunk.gap_before_frames;
                        self.total_dropped_frames += chunk.gap_before_frames as u64;
                        log::warn!(
                            "Audio capture lost {} frame(s), {} total",
                            chunk.gap_before_frames,
                            self.total_dropped_frames
                        );
                    }
                    return Ok(Some(chunk.samples));
                }
                Ok(Err(e)) => return Err(RdfError::AudioStream(e.to_string())),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn take_dropped_frames(&mut self) -> usize {
        std::mem::take(&mut self.pending_gap_frames)
    }

    fn captured_at(&self) -> Option<SystemTime> {
        self.captured_at
    }
}

/// Streams samples from a WAV file one chunk per `next_buffer` call, so
/// arbitrarily long recordings never load into memory at once.
///
/// Reads every whole frame present, whatever the header says: a recording
/// that was cut off holds fewer than its header claims, and audio written to
/// a pipe has no length in its header at all.
pub struct WavFileSource {
    reader: BufReader<File>,
    path: PathBuf,
    chunk_size: usize,
    spec: WavSpec,
    bytes_per_sample: usize,
    /// Bytes of audio the header promises, if it gives a length.
    stated_bytes: Option<u64>,
    read_bytes: u64,
    ended: bool,
}

/// Lengths written by programs that could not go back to fill in the real
/// one: ffmpeg's, and sox's.
const UNKNOWN_LENGTHS: [u32; 2] = [u32::MAX, 0x7fff_f000];

struct WavHeader {
    spec: WavSpec,
    bytes_per_sample: usize,
    stated_bytes: Option<u64>,
    /// Whether the header was never completed, as after a crash.
    unfinished: bool,
}

/// Read up to the first byte of audio.
fn read_wav_header(reader: &mut impl Read) -> Result<WavHeader> {
    let truncated = |e: std::io::Error| RdfError::from(hound::Error::IoError(e));
    let mut riff = [0; 12];
    reader.read_exact(&mut riff).map_err(truncated)?;
    let riff_end = u64::from(u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]])) + 8;
    let mut position = riff.len() as u64;
    let mut format = Vec::new();

    let data_length = loop {
        let mut chunk = [0; 8];
        reader.read_exact(&mut chunk).map_err(truncated)?;
        position += chunk.len() as u64;
        let length = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if chunk.starts_with(b"data") {
            break length;
        }
        // Chunks start on even positions.
        let padded = u64::from(length) + u64::from(length % 2);
        let mut body = reader.by_ref().take(padded);
        if chunk.starts_with(b"fmt ") {
            format = chunk.to_vec();
            body.read_to_end(&mut format).map_err(truncated)?;
        } else {
            std::io::copy(&mut body, &mut std::io::sink()).map_err(truncated)?;
        }
        position += padded;
    };

    // hound checks and interprets the format, given a file with no audio.
    let mut empty = riff.to_vec();
    empty.extend_from_slice(&format);
    empty.extend_from_slice(b"data\0\0\0\0");
    let spec = WavReader::new(empty.as_slice())?.spec();
    // hound has checked that the format chunk reaches past its block size.
    let frame_bytes = usize::from(u16::from_le_bytes([format[20], format[21]]));

    let unfinished = data_length == 0 && riff_end <= position;
    let unknown = unfinished || UNKNOWN_LENGTHS.contains(&data_length);
    Ok(WavHeader {
        spec,
        bytes_per_sample: frame_bytes / usize::from(spec.channels),
        stated_bytes: (!unknown).then_some(u64::from(data_length)),
        unfinished,
    })
}

impl WavFileSource {
    pub fn new<P: AsRef<Path>>(path: P, chunk_size: usize) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(hound::Error::IoError)?;
        let mut reader = BufReader::new(file);
        let header = read_wav_header(&mut reader)?;
        let spec = header.spec;

        if spec.channels != 2 {
            return Err(RdfError::UnsupportedWav(format!(
                "expected stereo, got {} channels",
                spec.channels
            )));
        }
        if !matches!(
            (
                spec.sample_format,
                spec.bits_per_sample,
                header.bytes_per_sample
            ),
            (hound::SampleFormat::Float, 32, 4)
                | (hound::SampleFormat::Int, 8, 1)
                | (hound::SampleFormat::Int, 16, 2)
                | (hound::SampleFormat::Int, 24, 3 | 4)
                | (hound::SampleFormat::Int, 32, 4)
        ) {
            return Err(RdfError::UnsupportedWav(format!(
                "{} bit {:?} samples in {} bytes",
                spec.bits_per_sample, spec.sample_format, header.bytes_per_sample
            )));
        }

        // Buffers are interleaved stereo, so an odd chunk size splits a frame
        // across reads: the dropped half-frame swaps every later sample's
        // channel and the stream is silently misinterpreted from there on.
        if chunk_size == 0 || !chunk_size.is_multiple_of(2) {
            return Err(RdfError::Config(format!(
                "chunk_size is {chunk_size}, must be a positive even number of \
                 interleaved samples (whole stereo frames)"
            )));
        }

        if header.unfinished {
            log::warn!(
                "{} was never finished, so its header gives no length; reading all it holds",
                path.display()
            );
        }

        Ok(Self {
            reader,
            path: path.to_path_buf(),
            chunk_size,
            spec,
            bytes_per_sample: header.bytes_per_sample,
            stated_bytes: header.stated_bytes,
            read_bytes: 0,
            ended: false,
        })
    }

    /// Read the bytes of up to one chunk, in whole frames.
    fn read_chunk(&mut self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if self.ended {
            return Ok(bytes);
        }
        let frame_bytes = self.bytes_per_sample * 2;
        let left = self
            .stated_bytes
            .map_or(u64::MAX, |stated| stated - self.read_bytes);
        let wanted = left.min((self.chunk_size * self.bytes_per_sample) as u64);
        self.reader
            .by_ref()
            .take(wanted)
            .read_to_end(&mut bytes)
            .map_err(hound::Error::IoError)?;
        self.read_bytes += bytes.len() as u64;

        if (bytes.len() as u64) < wanted {
            self.ended = true;
            if let Some(stated) = self.stated_bytes {
                let secs = |bytes: u64| {
                    bytes as f64 / frame_bytes as f64 / f64::from(self.spec.sample_rate)
                };
                log::warn!(
                    "{} was cut off: it holds {:.1} s of the {:.1} s its header promises",
                    self.path.display(),
                    secs(self.read_bytes),
                    secs(stated)
                );
            }
        }
        bytes.truncate(bytes.len() / frame_bytes * frame_bytes);
        Ok(bytes)
    }

    fn decode(&self, sample: &[u8]) -> f32 {
        let mut word = [0; 4];
        match self.spec.sample_format {
            hound::SampleFormat::Float => {
                word.copy_from_slice(sample);
                // Any 32-bit pattern is a "valid" float, so a corrupted
                // capture can carry NaN or infinity here, and nothing
                // downstream rejects them: NaN fails every comparison, so it
                // slides through the correlation gates and reaches the output
                // formats, where JSON emits a bare NaN (not JSON) and the
                // KN5R cast saturates to a clean-looking bearing due north.
                // Zeroed instead, so a glitch burst looks like the dropout it
                // is and the pipeline handles it as one.
                let value = f32::from_le_bytes(word);
                if value.is_finite() { value } else { 0.0 }
            }
            hound::SampleFormat::Int => {
                // Aligned to the top of the word, where the sign belongs.
                let used = usize::from(self.spec.bits_per_sample / 8);
                word[4 - used..].copy_from_slice(&sample[..used]);
                if used == 1 {
                    // 8-bit samples are unsigned.
                    word[3] ^= 0x80;
                }
                i32::from_le_bytes(word) as f32 / 2.0_f32.powi(31)
            }
        }
    }
}

impl WavFileSource {
    /// Read an entire stereo WAV into interleaved f32 samples, returning
    /// them with the file's sample rate. Convenience for small diagnostic
    /// tools; long recordings should stream via `next_buffer` instead.
    pub fn read_all<P: AsRef<Path>>(path: P) -> Result<(Vec<f32>, u32)> {
        let mut source = Self::new(path, 65_536)?;
        let sample_rate = source.sample_rate();
        let mut samples = Vec::new();
        while let Some(chunk) = source.next_buffer()? {
            samples.extend(chunk);
        }
        Ok((samples, sample_rate))
    }
}

impl AudioSource for WavFileSource {
    fn next_buffer(&mut self) -> Result<Option<Vec<f32>>> {
        let bytes = self.read_chunk()?;
        let samples: Vec<f32> = bytes
            .chunks_exact(self.bytes_per_sample)
            .map(|sample| self.decode(sample))
            .collect();
        Ok((!samples.is_empty()).then_some(samples))
    }

    fn sample_rate(&self) -> u32 {
        self.spec.sample_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_bytes(name: &str, bytes: &[u8]) -> Result<Vec<f32>> {
        let path =
            std::env::temp_dir().join(format!("rotaryclub_{name}_{}.wav", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let samples = WavFileSource::read_all(&path).map(|(samples, _)| samples);
        std::fs::remove_file(&path).unwrap();
        samples
    }

    /// A 16-bit stereo file of 100 frames, whose audio starts at byte 44.
    fn wav_bytes() -> (Vec<u8>, Vec<f32>) {
        let spec = WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut file = std::io::Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(&mut file, spec).unwrap();
        let samples: Vec<i16> = (0..200).map(|i| i * 150 - 15_000).collect();
        for &sample in &samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        let expected = samples.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        (file.into_inner(), expected)
    }

    #[test]
    fn test_cut_off_file_yields_every_whole_frame() {
        let (bytes, expected) = wav_bytes();
        assert_eq!(&bytes[36..40], b"data");
        // Ends one byte into the right channel of the frame after 50 whole ones.
        let cut = &bytes[..44 + 50 * 4 + 3];
        assert_eq!(read_bytes("cut", cut).unwrap(), expected[..100]);
        assert!(read_bytes("no_audio", &bytes[..44]).unwrap().is_empty());
        assert!(read_bytes("no_header", &bytes[..30]).is_err());
    }

    #[test]
    fn test_file_without_a_length_is_read_to_its_end() {
        let (bytes, expected) = wav_bytes();
        for (riff, data) in [(u32::MAX, u32::MAX), (0x7fff_f024, 0x7fff_f000), (36, 0)] {
            let mut bytes = bytes.clone();
            bytes[4..8].copy_from_slice(&riff.to_le_bytes());
            bytes[40..44].copy_from_slice(&data.to_le_bytes());
            assert_eq!(
                read_bytes("unknown", &bytes).unwrap(),
                expected,
                "{data:#x}"
            );
        }
    }

    #[test]
    fn test_other_chunks_are_not_read_as_audio() {
        let (bytes, expected) = wav_bytes();
        let chunk = b"note\x03\0\0\0abc\0";
        let mut noted = bytes[..36].to_vec();
        noted.extend_from_slice(chunk);
        noted.extend_from_slice(&bytes[36..]);
        noted.extend_from_slice(chunk);
        let riff = noted.len() as u32 - 8;
        noted[4..8].copy_from_slice(&riff.to_le_bytes());
        assert_eq!(read_bytes("chunks", &noted).unwrap(), expected);

        // A finished file that holds no audio, only a note after it.
        let mut empty = bytes[..40].to_vec();
        empty.extend_from_slice(&[0; 4]);
        empty.extend_from_slice(chunk);
        let riff = empty.len() as u32 - 8;
        empty[4..8].copy_from_slice(&riff.to_le_bytes());
        assert!(read_bytes("empty", &empty).unwrap().is_empty());
    }

    #[test]
    fn test_every_sample_width_decodes_as_hound_does() {
        for (bits, bytes_per_sample) in [(8, 1), (16, 2), (24, 3), (24, 4), (32, 4)] {
            let spec = hound::WavSpecEx {
                spec: WavSpec {
                    channels: 2,
                    sample_rate: 48_000,
                    bits_per_sample: bits,
                    sample_format: hound::SampleFormat::Int,
                },
                bytes_per_sample,
            };
            let mut file = std::io::Cursor::new(Vec::new());
            let mut writer = hound::WavWriter::new_with_spec_ex(&mut file, spec).unwrap();
            let top = i32::MAX >> (32 - bits);
            for sample in [0, 1, -1, top, -top - 1, top / 3, -top / 5, 2] {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
            let bytes = file.into_inner();

            let expected: Vec<f32> = WavReader::new(bytes.as_slice())
                .unwrap()
                .samples::<i32>()
                .map(|s| s.unwrap() as f32 / 2.0_f32.powi(i32::from(bits) - 1))
                .collect();
            let name = format!("width_{bits}_{bytes_per_sample}");
            assert_eq!(read_bytes(&name, &bytes).unwrap(), expected, "{name}");
        }
    }

    #[test]
    fn test_wav_file_source_streams_chunks_matching_whole_file() {
        let path = std::env::temp_dir().join("rotaryclub_test_stream.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        // 100 stereo frames of a known pattern; 200 samples does not divide
        // evenly by the chunk size of 16, so the final chunk is partial.
        let expected: Vec<f32> = (0..200).map(|i| (i as f32) / 200.0 - 0.5).collect();
        for &v in &expected {
            writer.write_sample(v).unwrap();
        }
        writer.finalize().unwrap();

        let mut source = WavFileSource::new(&path, 16).unwrap();
        let mut streamed = Vec::new();
        let mut chunks = 0;
        while let Some(chunk) = source.next_buffer().unwrap() {
            assert!(chunk.len() <= 16);
            streamed.extend(chunk);
            chunks += 1;
        }
        std::fs::remove_file(&path).ok();

        assert_eq!(chunks, 200_usize.div_ceil(16));
        assert_eq!(streamed, expected);
    }

    #[test]
    fn test_wav_file_source_normalizes_32bit_pcm() {
        // Regression test: 2_i32.pow(31) overflowed i32 (debug panic,
        // release polarity inversion) when normalizing 32-bit PCM.
        let path = std::env::temp_dir().join("rotaryclub_test_pcm32.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        // One stereo frame at +half scale, one at -half scale.
        for v in [i32::MAX / 2, i32::MAX / 2, i32::MIN / 2, i32::MIN / 2] {
            writer.write_sample(v).unwrap();
        }
        writer.finalize().unwrap();

        let mut source = WavFileSource::new(&path, 8).unwrap();
        let samples = source.next_buffer().unwrap().unwrap();
        std::fs::remove_file(&path).ok();

        assert_eq!(samples.len(), 4);
        for (i, &s) in samples.iter().enumerate() {
            let expected = if i < 2 { 0.5 } else { -0.5 };
            assert!(
                (s - expected).abs() < 1e-3,
                "sample {} was {}, expected {}",
                i,
                s,
                expected
            );
        }
    }
}
