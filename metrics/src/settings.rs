//! Configuration settings that can be changed by name, as `key=value`.

use anyhow::{Context, Result, anyhow};
use clap::ValueEnum;
use rotaryclub::config::{BearingMethod, NorthPulseEstimator, NorthTrackingMode, RdfConfig};

/// The settings `set` accepts.
///
/// Spelled out rather than derived: the configuration has no serde
/// representation, and a hand-written list at least fails loudly on a
/// misspelling instead of silently comparing a config against itself.
pub const KEYS: &[&str] = &[
    "audio.buffer_size",
    "bearing.confidence.drift_deg",
    "bearing.confidence.min_signal_evidence",
    "bearing.smoothing_window",
    "doppler.method",
    "doppler.north_tick_timing_adjustment_us",
    "doppler.bandpass_taps",
    "north_tick.mode",
    "north_tick.estimator",
    "north_tick.agc.enabled",
    "north_tick.gain_db",
    "north_tick.highpass_cutoff",
    "north_tick.highpass_transition_hz",
    "north_tick.fir_highpass_length_us",
    "north_tick.threshold_fraction",
    "north_tick.expected_pulse_amplitude",
    "north_tick.min_interval_ms",
    "north_tick.max_coast_ms",
    "north_tick.gate_sigma",
    "north_tick.dpll.initial_frequency_hz",
    "north_tick.dpll.natural_frequency_hz",
    "north_tick.dpll.damping_ratio",
];

fn parse_enum<T: ValueEnum>(value: &str, key: &str) -> Result<T> {
    T::from_str(value, true).map_err(|_| anyhow!("{key}: {value} is not one of its values"))
}

/// Change one setting, returning false if there is none by that name.
pub fn set(config: &mut RdfConfig, key: &str, value: &str) -> Result<bool> {
    let number = || -> Result<f32> {
        value
            .parse::<f32>()
            .with_context(|| format!("{key} takes a number, got {value}"))
    };
    let count = || -> Result<usize> {
        value
            .parse::<usize>()
            .with_context(|| format!("{key} takes a whole number, got {value}"))
    };

    match key {
        "audio.buffer_size" => config.audio.buffer_size = count()?,
        "bearing.confidence.drift_deg" => config.bearing.confidence.drift_deg = number()?,
        "bearing.confidence.min_signal_evidence" => {
            config.bearing.confidence.min_signal_evidence = number()?
        }
        "bearing.smoothing_window" => config.bearing.smoothing_window = count()?,
        "doppler.method" => config.doppler.method = parse_enum::<BearingMethod>(value, key)?,
        "doppler.north_tick_timing_adjustment_us" => {
            config.doppler.north_tick_timing_adjustment_us = number()?
        }
        "doppler.bandpass_taps" => config.doppler.bandpass_taps = count()?,
        "north_tick.mode" => config.north_tick.mode = parse_enum::<NorthTrackingMode>(value, key)?,
        "north_tick.estimator" => {
            config.north_tick.estimator = parse_enum::<NorthPulseEstimator>(value, key)?
        }
        "north_tick.agc.enabled" => {
            config.north_tick.agc.enabled = value
                .parse::<bool>()
                .with_context(|| format!("{key} takes true or false, got {value}"))?
        }
        "north_tick.gain_db" => config.north_tick.gain_db = number()?,
        "north_tick.highpass_cutoff" => config.north_tick.highpass_cutoff = number()?,
        "north_tick.highpass_transition_hz" => config.north_tick.highpass_transition_hz = number()?,
        "north_tick.fir_highpass_length_us" => config.north_tick.fir_highpass_length_us = number()?,
        "north_tick.threshold_fraction" => config.north_tick.threshold_fraction = Some(number()?),
        "north_tick.expected_pulse_amplitude" => {
            config.north_tick.expected_pulse_amplitude = number()?
        }
        "north_tick.min_interval_ms" => config.north_tick.min_interval_ms = number()?,
        "north_tick.max_coast_ms" => config.north_tick.max_coast_ms = number()?,
        "north_tick.gate_sigma" => config.north_tick.gate_sigma = number()?,
        "north_tick.dpll.initial_frequency_hz" => {
            config.north_tick.dpll.initial_frequency_hz = number()?
        }
        "north_tick.dpll.natural_frequency_hz" => {
            config.north_tick.dpll.natural_frequency_hz = number()?
        }
        "north_tick.dpll.damping_ratio" => config.north_tick.dpll.damping_ratio = number()?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_setting_can_be_set() {
        for key in KEYS {
            let accepted = ["1", "true", "dpll", "correlation", "phase"]
                .iter()
                .any(|value| matches!(set(&mut RdfConfig::default(), key, value), Ok(true)));
            assert!(accepted, "{key}");
        }
    }

    #[test]
    fn unknown_and_malformed_settings_are_reported() {
        let mut config = RdfConfig::default();
        assert!(!set(&mut config, "north_tick.nonsense", "1").unwrap());
        assert!(set(&mut config, "north_tick.gain_db", "loud").is_err());
        assert!(set(&mut config, "north_tick.estimator", "guess").is_err());
    }
}
