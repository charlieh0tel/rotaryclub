use hound::{WavSpec, WavWriter};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

fn stereo_f32_spec(sample_rate: u32) -> WavSpec {
    WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    }
}

/// Interleaved samples one file can hold. A WAV header counts bytes in 32
/// bits; this leaves room in that count for the header itself, and is even so
/// that a file always ends on a whole stereo frame.
const MAX_SAMPLES_PER_FILE: u32 = (u32::MAX - 4096) / 8 * 2;

/// Incrementally writes a stereo f32 WAV file, so long recordings stream to
/// disk instead of accumulating in memory.
///
/// A recording too long for one WAV file (about 3.1 hours at 48 kHz)
/// continues in `name-2.wav`, `name-3.wav` and so on, with no samples lost
/// between them.
pub struct WavStreamWriter {
    writer: WavWriter<BufWriter<File>>,
    path: PathBuf,
    spec: WavSpec,
    max_samples_per_file: u32,
    files: u32,
    samples_in_finished_files: u64,
}

impl WavStreamWriter {
    pub fn create<P: AsRef<Path>>(path: P, sample_rate: u32) -> Result<Self, hound::Error> {
        let spec = stereo_f32_spec(sample_rate);
        Ok(Self {
            writer: WavWriter::create(&path, spec)?,
            path: path.as_ref().to_path_buf(),
            spec,
            max_samples_per_file: MAX_SAMPLES_PER_FILE,
            files: 1,
            samples_in_finished_files: 0,
        })
    }

    pub fn write_samples(&mut self, samples: &[f32]) -> Result<(), hound::Error> {
        for &sample in samples {
            self.write_sample(sample)?;
        }
        Ok(())
    }

    /// Stand in for lost audio, so that what follows keeps its time.
    pub fn write_silence(&mut self, frames: usize) -> Result<(), hound::Error> {
        for _ in 0..frames * 2 {
            self.write_sample(0.0)?;
        }
        Ok(())
    }

    /// Write one buffer of split stereo channels, interleaving left/right.
    pub fn write_stereo(&mut self, left: &[f32], right: &[f32]) -> Result<(), hound::Error> {
        for (&l, &r) in left.iter().zip(right.iter()) {
            self.write_sample(l)?;
            self.write_sample(r)?;
        }
        Ok(())
    }

    fn write_sample(&mut self, sample: f32) -> Result<(), hound::Error> {
        if self.writer.len() >= self.max_samples_per_file {
            self.start_next_file()?;
        }
        self.writer.write_sample(sample)
    }

    fn start_next_file(&mut self) -> Result<(), hound::Error> {
        let (path, file) = self.create_next_file()?;
        log::warn!(
            "{} is full; continuing in {}",
            self.path.display(),
            path.display()
        );
        let next = WavWriter::new(BufWriter::new(file), self.spec)?;
        let full = std::mem::replace(&mut self.writer, next);
        self.samples_in_finished_files += u64::from(full.len());
        full.finalize()
    }

    /// Create the next numbered file, skipping names already taken: the user
    /// agreed to overwrite the path they gave, not others beside it.
    fn create_next_file(&mut self) -> std::io::Result<(PathBuf, File)> {
        loop {
            self.files += 1;
            let mut name = self.path.file_stem().unwrap_or_default().to_os_string();
            name.push(format!("-{}", self.files));
            if let Some(extension) = self.path.extension() {
                name.push(".");
                name.push(extension);
            }
            let path = self.path.with_file_name(name);
            match File::create_new(&path) {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Interleaved samples written so far, across all files.
    pub fn len(&self) -> u64 {
        self.samples_in_finished_files + u64::from(self.writer.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Write the final WAV header. Dropping without finalizing leaves a
    /// stale length header.
    pub fn finalize(self) -> Result<(), hound::Error> {
        self.writer.finalize()
    }
}

pub fn save_wav(filename: &str, samples: &[f32], sample_rate: u32) -> Result<(), hound::Error> {
    let mut writer = WavStreamWriter::create(filename, sample_rate)?;
    writer.write_samples(samples)?;
    writer.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> Vec<f32> {
        let mut reader = hound::WavReader::open(path).unwrap();
        reader.samples::<f32>().map(Result::unwrap).collect()
    }

    #[test]
    fn test_full_file_fits_the_header_byte_count() {
        let bytes = u64::from(MAX_SAMPLES_PER_FILE) * size_of::<f32>() as u64;
        assert!(bytes + 4096 <= u64::from(u32::MAX));
        assert!(MAX_SAMPLES_PER_FILE.is_multiple_of(2));
    }

    #[test]
    fn test_long_recording_continues_in_numbered_files() {
        let dir = std::env::temp_dir().join(format!("rotaryclub_split_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("dump-2.wav");
        std::fs::write(&existing, "keep me").unwrap();

        let samples: Vec<f32> = (0..20).map(|i| i as f32).collect();
        let mut writer = WavStreamWriter::create(dir.join("dump.wav"), 48_000).unwrap();
        writer.max_samples_per_file = 8;
        for buffer in samples.chunks(6) {
            writer.write_samples(buffer).unwrap();
        }
        assert_eq!(writer.len(), 20);
        writer.finalize().unwrap();

        let parts = ["dump.wav", "dump-3.wav", "dump-4.wav"].map(|name| read(&dir.join(name)));
        let untouched = std::fs::read(&existing).unwrap();
        let file_count = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(parts.each_ref().map(Vec::len), [8, 8, 4]);
        assert_eq!(parts.concat(), samples);
        assert_eq!(untouched, b"keep me");
        assert_eq!(file_count, 4);
    }
}
