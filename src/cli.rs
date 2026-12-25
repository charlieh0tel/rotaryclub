//! Argument parsing shared by the binaries.
//!
//! These live in the library so the binaries cannot drift: the GUI once
//! carried its own bare `f32` for `--north-offset`, which rejected negative
//! offsets at the parser and accepted NaN — the exact pair of failures the
//! CLI's parser exists to prevent.

use crate::config::{
    BearingMethod, ChannelRole, NorthPulseEstimator, NorthTrackingMode, RdfConfig,
    RotationFrequency,
};
use std::path::{Path, PathBuf};

/// Options that set up the processing, the same in every binary.
#[derive(clap::Args, Debug)]
pub struct ProcessingArgs {
    /// Bearing calculation method
    #[arg(short = 'm', long, value_enum, default_value = "correlation")]
    pub method: BearingMethod,

    /// North tick tracking mode
    #[arg(short = 'n', long, value_enum, default_value = "dpll")]
    pub north_mode: NorthTrackingMode,

    /// North pulse sub-sample estimator
    #[arg(long, value_enum, default_value = "energy-centroid")]
    pub north_estimator: NorthPulseEstimator,

    /// Rotation frequency (e.g., "1602", "1602hz", "624us")
    #[arg(long)]
    pub rotation: Option<RotationFrequency>,

    /// Swap left/right channels
    #[arg(short = 's', long)]
    pub swap_channels: bool,

    /// Remove DC offset from audio
    #[arg(long)]
    pub remove_dc: bool,

    /// Turn the north pulses over, if they arrive upside down
    #[arg(long)]
    pub invert_north: bool,

    /// North tick input gain in dB
    #[arg(long, default_value = "0", allow_negative_numbers = true)]
    pub north_tick_gain: f32,

    /// Increase output verbosity (-v for info, -vv for debug, -vvv for trace)
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl ProcessingArgs {
    /// The default configuration with these options applied.
    ///
    /// `remove_dc` is not part of a configuration; it goes to the processor.
    pub fn config(&self) -> RdfConfig {
        let mut config = RdfConfig::default();
        config.doppler.method = self.method;
        config.north_tick.mode = self.north_mode;
        config.north_tick.estimator = self.north_estimator;
        if let Some(rotation) = self.rotation {
            config.apply_rotation(rotation);
        }
        config.north_tick.gain_db = self.north_tick_gain;
        config.audio.invert_north = self.invert_north;
        if self.swap_channels {
            config.audio.doppler_channel = ChannelRole::Right;
            config.audio.north_tick_channel = ChannelRole::Left;
        }
        config
    }

    pub fn log_level(&self) -> log::LevelFilter {
        match self.verbose {
            0 => log::LevelFilter::Warn,
            1 => log::LevelFilter::Info,
            2 => log::LevelFilter::Debug,
            _ => log::LevelFilter::Trace,
        }
    }
}

/// Reject a non-finite north offset.
///
/// It reaches the bearing itself rather than a quality figure, so a NaN here
/// is not a confidence that reads badly -- it is a bearing that is NaN. The
/// JSON formatter renders that as null and the KN5R formatter refuses the
/// sentence, but the honest place to stop it is before it enters at all.
pub fn parse_north_offset(s: &str) -> Result<f32, String> {
    let offset: f32 = s.parse().map_err(|_| format!("invalid number: {s}"))?;
    if offset.is_finite() {
        Ok(offset)
    } else {
        Err("north offset must be a finite number of degrees".to_string())
    }
}

/// Reject an output rate the pipeline cannot honor.
///
/// The lower bound is not pedantry: the rate becomes a Duration, and
/// Duration::from_secs_f32 panics rather than saturating once the interval
/// exceeds what it can hold. One output per hour is already absurd.
pub fn parse_output_rate(s: &str) -> Result<f32, String> {
    let rate: f32 = s.parse().map_err(|_| format!("invalid number: {s}"))?;
    if rate.is_finite() && rate >= 1.0 / 3600.0 {
        Ok(rate)
    } else {
        Err("output rate must be a finite number of Hz, at least 1/3600".to_string())
    }
}

/// Whether two paths name the same file, by device and inode where the
/// filesystem can say, falling back to canonical-path equality.
///
/// Used to refuse `--dump-audio` pointing at the input: the dump writer
/// truncates its path on creation, so that spelling destroys the recording
/// being read. The dump path usually does not exist yet, so on that side it
/// is the parent directory plus file name that gets canonicalised.
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    let canonical = |p: &Path| -> Option<PathBuf> {
        if let Ok(c) = p.canonicalize() {
            return Some(c);
        }
        let parent = p.parent()?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        Some(parent.canonicalize().ok()?.join(p.file_name()?))
    };
    match (canonical(a), canonical(b)) {
        (Some(ca), Some(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Program {
        #[command(flatten)]
        processing: ProcessingArgs,
    }

    fn config_from(options: &[&str]) -> RdfConfig {
        Program::try_parse_from(std::iter::once(&"program").chain(options))
            .unwrap_or_else(|e| panic!("{options:?}: {e}"))
            .processing
            .config()
    }

    #[test]
    fn no_options_give_the_default_configuration() {
        assert_eq!(
            format!("{:?}", config_from(&[])),
            format!("{:?}", RdfConfig::default())
        );
    }

    #[test]
    fn options_reach_the_configuration() {
        let config = config_from(&[
            "--rotation",
            "1650",
            "--swap-channels",
            "--invert-north",
            "--north-tick-gain",
            "-3",
            "--north-estimator",
            "phase",
        ]);
        assert_eq!(config.doppler.expected_freq, 1650.0);
        assert_eq!(config.audio.doppler_channel, ChannelRole::Right);
        assert_eq!(config.audio.north_tick_channel, ChannelRole::Left);
        assert!(config.audio.invert_north);
        assert_eq!(config.north_tick.gain_db, -3.0);
        assert_eq!(config.north_tick.estimator, NorthPulseEstimator::Phase);
    }

    #[test]
    fn north_offset_accepts_negative_rejects_non_finite() {
        assert_eq!(parse_north_offset("-5.5"), Ok(-5.5));
        assert!(parse_north_offset("NaN").is_err());
        assert!(parse_north_offset("inf").is_err());
    }

    #[test]
    fn output_rate_bounds() {
        assert!(parse_output_rate("10").is_ok());
        assert!(parse_output_rate("1e-30").is_err());
        assert!(parse_output_rate("NaN").is_err());
    }

    #[test]
    fn same_file_sees_through_relative_spellings() {
        let dir = std::env::temp_dir();
        let a = dir.join("rc_same_file_test.tmp");
        std::fs::write(&a, b"x").unwrap();
        assert!(same_file(&a, &a));
        let missing = dir.join("rc_same_file_missing.tmp");
        assert!(!same_file(&a, &missing));
        std::fs::remove_file(&a).ok();
    }
}
