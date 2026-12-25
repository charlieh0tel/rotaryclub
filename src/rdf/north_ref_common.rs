use crate::config::{NorthPulseEstimator, NorthTickConfig};

/// Ceiling on the estimator window as a fraction of one rotation, so it can
/// never reach far enough to take in a neighbouring pulse.
const MAX_HALF_WIDTH_FRACTION: f32 = 0.2;

use crate::error::{RdfError, Result};
#[cfg(test)]
use crate::signal_processing::db_to_amplitude;
use crate::signal_processing::{FirHighpass, pulse_phase_offset};

/// Validate the settings both trackers share.
///
/// Each message names the setting, what it was, and what would fix it: a
/// tracker that silently detects nothing is far harder to diagnose from a
/// bearing display than a refusal to start.
pub(super) fn validate_north_tick_config(config: &NorthTickConfig, sample_rate: f32) -> Result<()> {
    let finite = |name: &str, value: f32| -> Result<()> {
        if value.is_finite() {
            Ok(())
        } else {
            Err(RdfError::Config(format!(
                "north_tick.{name} must be a finite number, got {value}"
            )))
        }
    };

    finite("gain_db", config.gain_db)?;
    if !(-60.0..=60.0).contains(&config.gain_db) {
        return Err(RdfError::Config(format!(
            "north_tick.gain_db is {} dB, outside the supported -60 to 60; a gain this far from unity usually means the wrong channel is being read",
            config.gain_db
        )));
    }

    finite("expected_pulse_amplitude", config.expected_pulse_amplitude)?;
    if config.expected_pulse_amplitude <= 0.0 || config.expected_pulse_amplitude > 1.0 {
        return Err(RdfError::Config(format!(
            "north_tick.expected_pulse_amplitude is {}, must be within (0, 1]; it is the pulse height in full-scale units after gain",
            config.expected_pulse_amplitude
        )));
    }

    // The threshold is a fraction of the pulse height the detector expects,
    // so the only way to misconfigure it is to ask for a fraction that is not
    // one. What this used to have to check -- a threshold sitting above the
    // amplitude it would meet, which a gain change alone could bring about
    // and which silently emitted no ticks -- cannot be expressed any more.
    let fraction = config.resolved_threshold_fraction();
    finite("threshold_fraction", fraction)?;
    if !(0.0..1.0).contains(&fraction) || fraction == 0.0 {
        return Err(RdfError::Config(format!(
            "north_tick.threshold_fraction is {}, must be within (0, 1); it is the \
             fraction of the expected filtered pulse height a detection has to clear, \
             and at 1 or above no pulse can ever cross it",
            fraction
        )));
    }

    finite("fir_highpass_length_us", config.fir_highpass_length_us)?;
    if highpass_taps(config, sample_rate) < 3 {
        return Err(RdfError::Config(format!(
            "north_tick.fir_highpass_length_us is {} us, which is fewer than 3 taps at a \
             {} Hz sample rate; lengthen the filter",
            config.fir_highpass_length_us, sample_rate
        )));
    }

    finite("highpass_cutoff", config.highpass_cutoff)?;
    finite("highpass_transition_hz", config.highpass_transition_hz)?;
    if config.highpass_transition_hz <= 0.0 {
        return Err(RdfError::Config(format!(
            "north_tick.highpass_transition_hz is {}, must be greater than 0",
            config.highpass_transition_hz
        )));
    }
    let nyquist = sample_rate / 2.0;
    if config.highpass_cutoff <= config.highpass_transition_hz {
        return Err(RdfError::Config(format!(
            "north_tick.highpass_cutoff ({} Hz) must be above highpass_transition_hz ({} Hz), or the stopband has no width",
            config.highpass_cutoff, config.highpass_transition_hz
        )));
    }
    if config.highpass_cutoff >= nyquist {
        return Err(RdfError::Config(format!(
            "north_tick.highpass_cutoff is {} Hz, at or above the {} Hz Nyquist frequency for a {} Hz sample rate; nothing would pass",
            config.highpass_cutoff, nyquist, sample_rate
        )));
    }

    finite("max_coast_ms", config.max_coast_ms)?;
    if config.max_coast_ms < 0.0 {
        return Err(RdfError::Config(format!(
            "north_tick.max_coast_ms is {}, must be 0 or greater; 0 disables coasting",
            config.max_coast_ms
        )));
    }

    finite("gate_sigma", config.gate_sigma)?;
    if config.gate_sigma < 0.0 {
        return Err(RdfError::Config(format!(
            "north_tick.gate_sigma is {}, must be 0 or greater",
            config.gate_sigma
        )));
    }

    // NaN fails every comparison, so the DPLL's own upper-bound check on
    // this value passes a NaN straight through, and the cast to samples
    // yields a zero dead time -- noise peaks then qualify as adjacent ticks.
    finite("min_interval_ms", config.min_interval_ms)?;
    if config.min_interval_ms <= 0.0 {
        return Err(RdfError::Config(format!(
            "north_tick.min_interval_ms is {}, must be greater than 0; it is the detector dead time and at 0 every noise peak is a candidate tick",
            config.min_interval_ms
        )));
    }

    // The AGC clamps its gain to these bounds, and f32::clamp panics on a
    // reversed or NaN pair -- after enough pulses to start adapting, not at
    // construction, which is the worst possible time to find out.
    if config.agc.enabled {
        finite("agc.time_constant_secs", config.agc.time_constant_secs)?;
        if config.agc.time_constant_secs <= 0.0 {
            return Err(RdfError::Config(format!(
                "north_tick.agc.time_constant_secs is {}, must be greater than 0",
                config.agc.time_constant_secs
            )));
        }
        finite("agc.min_gain", config.agc.min_gain)?;
        finite("agc.max_gain", config.agc.max_gain)?;
        if config.agc.min_gain <= 0.0 || config.agc.min_gain >= config.agc.max_gain {
            return Err(RdfError::Config(format!(
                "north_tick.agc gain bounds are {}..{}; they must be positive and ordered, and the gain clamp panics on a reversed pair",
                config.agc.min_gain, config.agc.max_gain
            )));
        }
    }

    Ok(())
}

/// Tap count for the highpass, derived from its length in time.
///
/// Forced odd so the filter stays Type I linear phase, which is what makes
/// its group delay an exact half-integer number of samples and therefore
/// exactly compensable.
pub(super) fn highpass_taps(config: &NorthTickConfig, sample_rate: f32) -> usize {
    let taps = (config.fir_highpass_length_us * 1e-6 * sample_rate).round() as usize;
    if taps.is_multiple_of(2) {
        taps + 1
    } else {
        taps
    }
}

/// Watches the north channel for the failure that reports nothing: a level
/// too low to cross the detection threshold.
///
/// Below that point detection does not degrade, it stops -- there are no
/// ticks, so no bearings, and no metric that would show a problem. The
/// threshold has wide margin (detection holds to a pulse amplitude of 0.3
/// against the 0.8 expected, per `sweep_threshold`), so a
/// channel that falls through it is badly wrong rather than marginal, and
/// worth saying so out loud.
pub(super) struct QuietChannelWatch {
    samples_since_detection: usize,
    warn_after_samples: usize,
    warned: bool,
    warned_inverted: bool,
    direction: PulseDirection,
}

/// Tells pulses that point down, which are never detected, from an empty
/// channel.
struct PulseDirection {
    rotation_samples: usize,
    /// Filtered audio not yet judged.
    audio: Vec<f32>,
    inverted: bool,
}

impl PulseDirection {
    const ROTATIONS_JUDGED: usize = 32;
    /// How far the largest downward swing of a typical rotation must exceed
    /// the largest upward one. In the recordings it is 0.15 times as large,
    /// or 6 to 7 times with the pulses turned over; in noise it is as large.
    const INVERTED_RATIO: f32 = 2.5;

    fn new(rotation_samples: usize) -> Self {
        Self {
            rotation_samples: rotation_samples.max(1),
            audio: Vec::new(),
            inverted: false,
        }
    }

    fn note_audio(&mut self, filtered: &[f32]) {
        self.audio.extend_from_slice(filtered);
        if self.audio.len() < self.rotation_samples * Self::ROTATIONS_JUDGED {
            return;
        }
        let typical_swing = |sign: f32| {
            let mut swings: Vec<f32> = self
                .audio
                .chunks(self.rotation_samples)
                .map(|rotation| rotation.iter().fold(0.0, |max, x| f32::max(max, sign * x)))
                .collect();
            swings.sort_by(f32::total_cmp);
            swings[swings.len() / 2]
        };
        self.inverted = typical_swing(-1.0) > Self::INVERTED_RATIO * typical_swing(1.0);
        self.audio.clear();
    }
}

impl QuietChannelWatch {
    /// Roughly a second of rotations before complaining, so a dropout the
    /// tracker is coasting through does not trip it.
    pub(super) fn new(sample_rate: f32, rotation_hz: f32) -> Self {
        Self {
            samples_since_detection: 0,
            warn_after_samples: (sample_rate.max(1.0)) as usize,
            warned: false,
            warned_inverted: false,
            direction: PulseDirection::new((sample_rate / rotation_hz).ceil() as usize),
        }
    }

    /// Whether the channel has been silent long enough to have complained
    /// about it.
    pub(super) fn is_quiet(&self) -> bool {
        self.warned
    }

    /// Samples since a pulse was last detected.
    pub(super) fn samples_since_detection(&self) -> usize {
        self.samples_since_detection
    }

    pub(super) fn note_detections(&mut self, count: usize, peak_amplitude: f32, threshold: f32) {
        if count == 0 {
            return;
        }
        if self.warned {
            log::info!(
                "north reference pulses detected again after {:.2} s",
                self.samples_since_detection as f32 / self.warn_after_samples.max(1) as f32
            );
        }
        self.samples_since_detection = 0;
        self.warned = false;
        self.warned_inverted = false;

        // Detected, but only just: the margin measured on real captures is a
        // factor of two or more, so anything under that is worth flagging
        // before it disappears entirely.
        if peak_amplitude > 0.0 && peak_amplitude < threshold * 1.5 {
            log::debug!(
                "north pulses are close to the detection threshold: peak {:.3} against \
                 threshold {:.3}",
                peak_amplitude,
                threshold
            );
        }
    }

    pub(super) fn advance(&mut self, filtered: &[f32], threshold: f32) {
        self.samples_since_detection = self.samples_since_detection.saturating_add(filtered.len());
        self.direction.note_audio(filtered);
        if self.samples_since_detection < self.warn_after_samples {
            return;
        }
        // Said even after the warning below, as the pulses may start later.
        if self.direction.inverted && !self.warned_inverted {
            self.warned = true;
            self.warned_inverted = true;
            log::warn!(
                "the north pulses are upside down, so none are detected; use --invert-north"
            );
        }
        if !self.warned {
            self.warned = true;
            log::warn!(
                "no north reference pulses detected for {:.1} s; the north channel may be too \
                 quiet to cross the {:.2} detection threshold, or wired to the wrong input",
                self.samples_since_detection as f32 / self.warn_after_samples.max(1) as f32,
                threshold
            );
        }
    }
}

pub(super) struct PeakTiming {
    /// Offset from group delay to the point the estimator reports for an
    /// impulse arriving exactly on a sample.
    pub pulse_reference_offset: f32,
    pub peak_search_window_samples: usize,
}

/// Half-width of the window the estimator reads, in samples.
///
/// Expressed in time by the estimator and converted here, so it means the
/// same thing at any sample rate, and bounded well inside one rotation so the
/// window can never reach a neighbouring pulse.
pub(super) fn estimator_half_width(
    estimator: NorthPulseEstimator,
    sample_rate: f32,
    nominal_period_samples: f32,
) -> usize {
    if estimator == NorthPulseEstimator::HardLimiter {
        return 0;
    }
    let ceiling = (nominal_period_samples * MAX_HALF_WIDTH_FRACTION).max(2.0) as usize;
    let samples = (estimator.window_half_width_us() * 1e-6 * sample_rate).round() as usize;
    samples.clamp(1, ceiling)
}

/// Sub-sample arrival time of a pulse, relative to `peak_index`.
///
/// `tail` holds the filtered samples immediately preceding `buffer`, so a
/// peak resolved across a buffer boundary -- which the detector reports at a
/// negative index -- still has a symmetric window. Indices are relative to
/// the start of `buffer`.
///
/// The window is expected to be fillable: the detector holds a crossing until
/// the samples after its peak exist, and the retained tail covers the samples
/// before. Returning zero here would not be a coarser measurement but a
/// biased one, since the delay compensation still references the estimator,
/// so it is a fallback against buffers too short to hold the context at all
/// rather than something that happens in normal operation.
pub(super) fn estimate_fraction(
    tail: &[f32],
    buffer: &[f32],
    peak_index: isize,
    estimator: NorthPulseEstimator,
    half_width: usize,
    sample_rate: f32,
) -> f32 {
    if estimator == NorthPulseEstimator::HardLimiter {
        return 0.0;
    }
    let exponent = estimator.weight_exponent();
    let clip = estimator.clips_negative();

    let sample_at = |index: isize| -> Option<f32> {
        if index >= 0 {
            buffer.get(index as usize).copied()
        } else {
            let from_end = (-index) as usize;
            tail.len()
                .checked_sub(from_end)
                .and_then(|i| tail.get(i).copied())
        }
    };

    // When the full window does not fit -- a short tail at stream start, or
    // a peak flushed at the very end of the last buffer -- shrink it
    // symmetrically to what is available rather than abandoning the
    // estimate: a window truncated on one side would bias the centroid
    // toward the other, but a narrower symmetric one is merely noisier.
    let left_extent = peak_index + tail.len() as isize;
    let right_extent = buffer.len() as isize - 1 - peak_index;
    let half = (half_width as isize).min(left_extent).min(right_extent);
    if half < 1 {
        return 0.0;
    }
    if estimator == NorthPulseEstimator::Phase {
        return pulse_phase_offset(half, sample_rate, |offset| {
            sample_at(peak_index + offset).unwrap_or(0.0) as f64
        });
    }
    let mut weighted = 0.0f64;
    let mut total = 0.0f64;
    for index in (peak_index - half)..=(peak_index + half) {
        let Some(sample) = sample_at(index) else {
            return 0.0;
        };
        let value = if clip { sample.max(0.0) } else { sample.abs() } as f64;
        let weight = value.powi(exponent);
        weighted += weight * index as f64;
        total += weight;
    }

    if total > 0.0 {
        (weighted / total - peak_index as f64) as f32
    } else {
        0.0
    }
}

/// Retain the trailing filtered samples a later buffer needs to complete an
/// estimator window that straddles the boundary.
pub(super) fn retain_tail(tail: &mut Vec<f32>, buffer: &[f32], len: usize) {
    if len == 0 {
        tail.clear();
        return;
    }
    if buffer.len() >= len {
        tail.clear();
        tail.extend_from_slice(&buffer[buffer.len() - len..]);
    } else {
        let overflow = (tail.len() + buffer.len()).saturating_sub(len);
        tail.drain(..overflow.min(tail.len()));
        tail.extend_from_slice(buffer);
    }
}

pub(super) struct DelayCompensation {
    pub delay_samples: usize,
    pub fractional_sample_offset: f32,
}

/// Absolute detection threshold, from the fraction the configuration carries.
///
/// The detector runs on the highpassed signal, where the pulse peaks at the
/// expected amplitude times the filter's peak response, so that product is
/// what the fraction is of. `effective_pulse_amplitude` is the expected
/// amplitude the tracker actually presents to the filter: the configured one
/// when the AGC is driving the level to it, and that times the static gain
/// when it is not.
pub(super) fn detection_threshold(
    threshold_fraction: f32,
    effective_pulse_amplitude: f32,
    highpass: &FirHighpass,
) -> f32 {
    threshold_fraction * effective_pulse_amplitude * highpass.peak_response()
}

pub(super) fn derive_peak_timing(
    highpass: &FirHighpass,
    threshold: f32,
    effective_pulse_amplitude: f32,
    estimator: NorthPulseEstimator,
    estimator_half_width: usize,
    sample_rate: f32,
) -> PeakTiming {
    let threshold_crossing_offset =
        highpass.threshold_crossing_offset(threshold, effective_pulse_amplitude);
    let peak_offset = highpass.peak_offset();
    let search_from_response =
        ((peak_offset - threshold_crossing_offset).max(0.0)).ceil() as usize + 3;

    let peak_search_window_samples = search_from_response;

    // Each estimator reports a different point on the same filtered pulse.
    // Referencing the delay compensation to that point keeps the emitted tick
    // time -- and any north-offset calibration against it -- unchanged when
    // the estimator changes.
    let pulse_reference_offset = match estimator {
        NorthPulseEstimator::HardLimiter => peak_offset,
        NorthPulseEstimator::Phase => highpass.phase_offset(estimator_half_width, sample_rate),
        NorthPulseEstimator::AmplitudeCentroid | NorthPulseEstimator::EnergyCentroid => highpass
            .centroid_offset(
                estimator_half_width,
                estimator.weight_exponent(),
                estimator.clips_negative(),
            ),
    };

    PeakTiming {
        pulse_reference_offset,
        peak_search_window_samples,
    }
}

pub(super) fn derive_delay_compensation(
    highpass: &FirHighpass,
    pulse_peak_offset: f32,
) -> DelayCompensation {
    let group_delay = highpass.group_delay_samples() as f32;
    let total_delay = group_delay + pulse_peak_offset;
    let delay_samples = total_delay.round().max(0.0) as usize;
    let fractional_sample_offset = delay_samples as f32 - total_delay;

    DelayCompensation {
        delay_samples,
        fractional_sample_offset,
    }
}

/// Stream position of the pulse behind a filtered peak at `peak_idx`, which
/// is relative to the current buffer and negative in an earlier one.
pub(super) fn pulse_sample(buffer_start: u64, peak_idx: isize, delay_samples: usize) -> u64 {
    buffer_start
        .saturating_add_signed(peak_idx as i64)
        .saturating_sub(delay_samples as u64)
}

/// Re-anchor an effective tick time onto the nearest sample index.
///
/// Callers accumulate corrections against a whole-sample base; once the total
/// exceeds half a sample the nearest index is a different one. Splitting here
/// keeps the reported fraction inside half a sample, so consumers never have
/// to reason about an offset that points past a neighbouring sample.
pub(super) fn split_effective_time(base_sample: u64, offset: f32) -> (u64, f32) {
    if !offset.is_finite() {
        return (base_sample, 0.0);
    }
    let whole = offset.round();
    let index = base_sample as i64 + whole as i64;
    if index < 0 {
        // The effective time is before the stream started. Clamping only
        // the index while keeping the fraction would report an offset from
        // a sample the time does not neighbour, breaking the half-sample
        // contract above.
        return (0, 0.0);
    }
    let fraction = offset - whole;
    (index as u64, fraction)
}

pub(super) fn preprocess_north_buffer(
    filter_buffer: &mut Vec<f32>,
    input: &[f32],
    gain: f32,
    highpass: &mut FirHighpass,
) {
    filter_buffer.resize(input.len(), 0.0);
    filter_buffer.copy_from_slice(input);
    if gain != 1.0 {
        for sample in filter_buffer.iter_mut() {
            *sample *= gain;
        }
    }
    highpass.process_buffer(filter_buffer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_upside_down_pulses_are_noticed_after_silence() {
        const ROTATION: usize = 30;
        let mut watch = QuietChannelWatch::new(48_000.0, 1_600.0);
        watch.advance(&vec![0.0; 96_000], 0.25);
        assert!(watch.warned && !watch.warned_inverted);

        let pulses = |height: f32| -> Vec<f32> {
            (0..ROTATION * PulseDirection::ROTATIONS_JUDGED)
                .map(|i| match i % ROTATION {
                    10 => height,
                    11 => -0.2 * height,
                    _ => 0.0,
                })
                .collect()
        };
        watch.advance(&pulses(0.5), 0.25);
        assert!(!watch.warned_inverted);
        watch.advance(&pulses(-0.5), 0.25);
        assert!(watch.warned_inverted);
    }
    use crate::config::{
        NorthTrackingMode, RdfConfig, THRESHOLD_FRACTION_GAIN_CONTROLLED,
        THRESHOLD_FRACTION_UNAIDED,
    };

    fn default_highpass(config: &NorthTickConfig, sample_rate: f32) -> FirHighpass {
        FirHighpass::new(
            config.highpass_cutoff,
            sample_rate,
            highpass_taps(config, sample_rate),
            config.highpass_transition_hz,
        )
        .expect("filter")
    }

    /// Both fractions reproduce the absolute thresholds they stand for.
    ///
    /// 0.15 of full scale was measured and settled, and 0.25 is what a
    /// DPLL-only deployment was separately found to want. Pinned because
    /// nothing else would notice them drifting: a threshold slightly off
    /// shows up as a slightly different detection cliff, which no test
    /// asserts directly.
    #[test]
    fn test_the_fractions_reproduce_the_measured_thresholds() {
        let config = RdfConfig::default();
        let sample_rate = config.audio.sample_rate as f32;
        let highpass = default_highpass(&config.north_tick, sample_rate);
        let expected = config.north_tick.expected_pulse_amplitude;

        for (fraction, absolute) in [
            (THRESHOLD_FRACTION_UNAIDED, 0.15f32),
            (THRESHOLD_FRACTION_GAIN_CONTROLLED, 0.25),
        ] {
            let threshold = detection_threshold(fraction, expected, &highpass);
            assert!(
                (threshold - absolute).abs() < 1e-3,
                "fraction {fraction} gives a threshold of {threshold}, not the \
                 {absolute} it stands for"
            );
        }
    }

    /// The default follows the gain control, not the tracking mode as such.
    #[test]
    fn test_the_default_threshold_follows_the_gain_control() {
        let mut config = RdfConfig::default().north_tick;

        config.mode = NorthTrackingMode::Dpll;
        config.agc.enabled = true;
        assert_eq!(
            config.resolved_threshold_fraction(),
            THRESHOLD_FRACTION_GAIN_CONTROLLED
        );

        // A loop without gain control is in the simple tracker's position and
        // gets the simple tracker's threshold.
        config.agc.enabled = false;
        assert_eq!(
            config.resolved_threshold_fraction(),
            THRESHOLD_FRACTION_UNAIDED
        );

        config.mode = NorthTrackingMode::Simple;
        config.agc.enabled = true;
        assert_eq!(
            config.resolved_threshold_fraction(),
            THRESHOLD_FRACTION_UNAIDED
        );

        config.threshold_fraction = Some(0.4);
        assert_eq!(config.resolved_threshold_fraction(), 0.4);
    }

    /// The gain no longer moves the pulse out from under the threshold.
    ///
    /// This is the whole point of expressing it as a fraction. An absolute
    /// threshold stayed put while the signal it met scaled with the gain, so
    /// attenuation silently defeated detection and validation had to reject
    /// it. Derived, the margin is the same at any gain.
    #[test]
    fn test_the_margin_is_invariant_under_gain() {
        let config = RdfConfig::default();
        let sample_rate = config.audio.sample_rate as f32;
        let highpass = default_highpass(&config.north_tick, sample_rate);
        let expected = config.north_tick.expected_pulse_amplitude;
        let fraction = config.north_tick.resolved_threshold_fraction();

        for gain_db in [-20.0f32, -6.0, 0.0, 6.0, 20.0] {
            let gain = db_to_amplitude(gain_db);
            let threshold = detection_threshold(fraction, expected * gain, &highpass);
            let pulse_peak = expected * gain * highpass.peak_response();
            let margin = threshold / pulse_peak;
            assert!(
                (margin - fraction).abs() < 1e-5,
                "at {gain_db} dB the threshold is {margin} of the pulse, not the \
                 configured {fraction}"
            );
        }
    }
}
