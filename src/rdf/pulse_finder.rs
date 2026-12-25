use crate::config::{NorthPulseEstimator, NorthTickConfig};
use crate::error::Result;
use crate::signal_processing::{FirHighpass, PeakDetector};

use super::north_ref_common::{
    DelayCompensation, QuietChannelWatch, derive_delay_compensation, derive_peak_timing,
    detection_threshold, estimate_fraction, estimator_half_width, highpass_taps,
    preprocess_north_buffer, pulse_sample, retain_tail,
};

/// How far past a threshold crossing to look for the top of the pulse.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum PeakSearch {
    /// As far as the filtered pulse takes to rise.
    PulseRise,
    /// The whole dead time, so that a pulse beats noise that crossed first.
    DeadTime,
}

pub(super) struct Pulse {
    /// Filtered peak relative to the start of the buffer. Negative when its
    /// search window started in an earlier buffer.
    pub index: isize,
    /// Height of the filtered peak.
    pub amplitude: f32,
    /// Stream position of the pulse, with the filter's delay removed.
    pub sample: u64,
    /// Arrival relative to `index`, below one sample.
    pub fraction: f32,
    /// Arrival relative to `sample`.
    pub offset: f32,
}

/// Finds and times the north pulses, for either tracker.
///
/// Owns the sample clock: everything it reports is a position in the stream
/// from the start, with lost samples counted.
pub(super) struct PulseFinder {
    highpass: FirHighpass,
    detector: PeakDetector,
    threshold: f32,
    estimator: NorthPulseEstimator,
    half_width: usize,
    delay: DelayCompensation,
    /// How far back of the current position a detection can still surface,
    /// because the detector defers a crossing until its search window and
    /// trailing context have both been seen.
    deferral_samples: usize,
    sample_counter: u64,
    sample_rate: f32,
    filtered: Vec<f32>,
    /// Filtered samples preceding `filtered`, for estimator windows that
    /// straddle a buffer boundary.
    tail: Vec<f32>,
    tail_len: usize,
    quiet_watch: QuietChannelWatch,
}

impl PulseFinder {
    /// `pulse_amplitude` is the height a pulse should have on reaching the
    /// filter, after all gain.
    pub(super) fn new(
        config: &NorthTickConfig,
        sample_rate: f32,
        pulse_amplitude: f32,
        search: PeakSearch,
    ) -> Result<Self> {
        let highpass = FirHighpass::new(
            config.highpass_cutoff,
            sample_rate,
            highpass_taps(config, sample_rate),
            config.highpass_transition_hz,
        )?;
        let rotation_hz = config.dpll.initial_frequency_hz.max(1.0);
        let half_width =
            estimator_half_width(config.estimator, sample_rate, sample_rate / rotation_hz);
        let threshold = detection_threshold(
            config.resolved_threshold_fraction(),
            pulse_amplitude,
            &highpass,
        );
        let timing = derive_peak_timing(
            &highpass,
            threshold,
            pulse_amplitude,
            config.estimator,
            half_width,
            sample_rate,
        );
        let dead_time = (config.min_interval_ms / 1000.0 * sample_rate) as usize;
        let search_window = match search {
            PeakSearch::PulseRise => timing.peak_search_window_samples,
            PeakSearch::DeadTime => dead_time,
        };
        let mut detector =
            PeakDetector::with_peak_search_window(threshold, dead_time, search_window);
        // The estimator reads samples on both sides of the peak, and the peak
        // can land at the end of the search window, so the detector must hold
        // a crossing until that context exists.
        detector.set_trailing_context(half_width);

        Ok(Self {
            delay: derive_delay_compensation(&highpass, timing.pulse_reference_offset),
            highpass,
            detector,
            threshold,
            estimator: config.estimator,
            half_width,
            deferral_samples: half_width + search_window,
            sample_counter: 0,
            sample_rate,
            filtered: Vec::new(),
            tail: Vec::new(),
            // A peak whose search window straddled a buffer boundary is
            // reported at a negative index in the next buffer. That index
            // reaches back by the search window plus the trailing context the
            // detector now waits for, and the estimator then reads a further
            // half-width before it.
            tail_len: 2 * half_width + search_window,
            quiet_watch: QuietChannelWatch::new(sample_rate, rotation_hz),
        })
    }

    /// The pulses that became certain with this buffer, in order.
    pub(super) fn process_buffer(&mut self, buffer: &[f32], gain: f32) -> Vec<Pulse> {
        preprocess_north_buffer(&mut self.filtered, buffer, gain, &mut self.highpass);

        let peaks = self.detector.find_all_peaks(&self.filtered);
        let strongest = peaks.iter().fold(0.0f32, |acc, (_, amp)| acc.max(*amp));
        self.quiet_watch
            .note_detections(peaks.len(), strongest, self.threshold);
        self.quiet_watch.advance(&self.filtered, self.threshold);

        let pulses = peaks
            .into_iter()
            .map(|(index, amplitude)| self.time_pulse(index, amplitude))
            .collect();

        retain_tail(&mut self.tail, &self.filtered, self.tail_len);
        self.sample_counter += buffer.len() as u64;
        pulses
    }

    /// The pulse still waiting for its search window at the end of the stream.
    pub(super) fn finish(&mut self) -> Option<Pulse> {
        let (index, amplitude) = self.detector.flush()?;
        Some(self.time_pulse(index, amplitude))
    }

    fn time_pulse(&self, index: isize, amplitude: f32) -> Pulse {
        let fraction = estimate_fraction(
            &self.tail,
            &self.filtered,
            index,
            self.estimator,
            self.half_width,
            self.sample_rate,
        );
        Pulse {
            index,
            amplitude,
            sample: pulse_sample(self.sample_counter, index, self.delay.delay_samples),
            fraction,
            offset: self.delay.fractional_sample_offset + fraction,
        }
    }

    /// Count samples that were lost, so that positions after the gap stay on
    /// the real timeline.
    pub(super) fn advance_samples(&mut self, samples: usize) {
        self.sample_counter += samples as u64;
        // The delay line holds pre-gap audio that no longer adjoins what
        // follows it.
        self.highpass.reset();
        self.detector.reset_continuity();
        self.tail.clear();
    }

    /// Stream position of the end of the audio seen so far.
    pub(super) fn position(&self) -> u64 {
        self.sample_counter
    }

    pub(super) fn delay_samples(&self) -> usize {
        self.delay.delay_samples
    }

    pub(super) fn deferral_samples(&self) -> usize {
        self.deferral_samples
    }

    /// Height of the filtered peak of a pulse of height one.
    pub(super) fn peak_response(&self) -> f32 {
        self.highpass.peak_response()
    }

    /// The last buffer, filtered.
    pub(super) fn filtered(&self) -> &[f32] {
        &self.filtered
    }

    /// Whether the channel has been silent long enough to have complained
    /// about it.
    pub(super) fn is_quiet(&self) -> bool {
        self.quiet_watch.is_quiet()
    }

    /// Samples since a pulse was last detected.
    pub(super) fn samples_since_detection(&self) -> usize {
        self.quiet_watch.samples_since_detection()
    }
}
