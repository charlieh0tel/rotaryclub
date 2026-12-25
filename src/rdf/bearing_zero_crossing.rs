use crate::config::{AgcConfig, ConfidenceConfig, DopplerConfig};
use crate::error::Result;
use crate::signal_processing::{ZeroCrossingDetector, power_to_db};
use std::f32::consts::PI;

use super::bearing::{
    MIN_POWER_THRESHOLD, MIN_SIGNAL_STRENGTH_POWER, bearing_uncertainty_deg,
    resultant_length_from_snr,
};

use super::bearing::phase_to_bearing;
use super::bearing_calculator_base::BearingCalculatorBase;
use super::{BearingCalculator, BearingMeasurement, ConfidenceMetrics, NorthTick};

/// Zero-crossing based bearing calculator
///
/// Calculates bearing by detecting zero-crossings in the filtered Doppler tone
/// and measuring phase offset relative to north tick pulses.
///
/// This method achieves sub-degree accuracy (<1°) with sub-sample interpolation,
/// similar to correlation-based detection but with lower CPU usage and less
/// noise robustness.
pub struct ZeroCrossingBearingCalculator {
    base: BearingCalculatorBase,
    zero_detector: ZeroCrossingDetector,
    preprocessed_len: usize,
    crossings: Vec<f32>,
}

impl ZeroCrossingBearingCalculator {
    /// Create a new zero-crossing bearing calculator
    ///
    /// # Arguments
    /// * `doppler_config` - Doppler processing configuration
    /// * `agc_config` - AGC configuration
    /// * `sample_rate` - Audio sample rate in Hz
    /// * `smoothing` - Moving average window size
    pub fn new(
        doppler_config: &DopplerConfig,
        agc_config: &AgcConfig,
        confidence: ConfidenceConfig,
        sample_rate: f32,
        smoothing: usize,
    ) -> Result<Self> {
        Ok(Self {
            base: BearingCalculatorBase::new(
                doppler_config,
                agc_config,
                confidence,
                sample_rate,
                smoothing,
            )?,
            zero_detector: ZeroCrossingDetector::new(doppler_config.zero_cross_hysteresis),
            preprocessed_len: 0,
            crossings: Vec::new(),
        })
    }

    fn process_tick_impl(&mut self, north_tick: &NorthTick) -> Option<BearingMeasurement> {
        if self.crossings.is_empty() {
            return None;
        }

        // Get rotation period
        let samples_per_rotation = north_tick.period?;
        if !samples_per_rotation.is_finite()
            || samples_per_rotation <= 0.0
            || !north_tick.phase.is_finite()
        {
            return None;
        }

        // To robustly calculate the bearing, we average the phase of all detected
        // crossings. This is done by converting each phase angle to a vector,
        // summing the vectors, and finding the angle of the resultant vector.
        // Account for FIR filter group delay in timing calculation.
        // The zero crossing detector provides sub-sample interpolation.
        // Add the north tick timing adjustment for FIR highpass filter effects.
        let (sum_x, sum_y) = self
            .crossings
            .iter()
            .map(|&crossing_idx| {
                let samples_since_tick = self.base.samples_since_tick(north_tick, crossing_idx);
                let phase_fraction = samples_since_tick / samples_per_rotation;
                let angle = phase_fraction * 2.0 * PI;
                (angle.cos(), angle.sin())
            })
            .fold((0.0, 0.0), |(acc_x, acc_y), (x, y)| (acc_x + x, acc_y + y));

        let avg_phase = sum_y.atan2(sum_x);

        // Convert to bearing (0-360 degrees)
        let raw_bearing = phase_to_bearing(avg_phase);

        let (mut metrics, signal_present) =
            self.calculate_metrics(&self.crossings, samples_per_rotation, north_tick, avg_phase);

        // Apply smoothing
        let (smoothed_bearing, uncertainty) = self
            .base
            .smooth_bearing(raw_bearing, metrics.bearing_uncertainty_deg);
        metrics.bearing_uncertainty_deg = uncertainty;

        Some(BearingMeasurement {
            bearing_degrees: smoothed_bearing,
            raw_bearing,
            confidence: metrics.score(self.base.confidence()),
            signal_present,
            metrics,
        })
    }

    fn calculate_metrics(
        &self,
        crossings: &[f32],
        samples_per_rotation: f32,
        north_tick: &NorthTick,
        avg_phase: f32,
    ) -> (ConfidenceMetrics, bool) {
        if crossings.is_empty() {
            return (ConfidenceMetrics::default(), false);
        }

        // Signal strength was crossing density against the density the
        // rotation tone implies. That discriminated only while the 127-tap
        // bandpass leaked broadband noise (hiss ran 4.3 to 5.8 times the
        // expected crossings); the realized 1023-tap filter narrows hiss
        // into the passband, where its crossing density matches the tone's
        // -- measured 0.94 to 0.97 against the tone's 0.94 to 1.00 at every
        // buffer size, no floor between them. The fraction of power that
        // projects onto the tick-locked reference separates instead, 0.000
        // on hiss against 0.96 or better on a tone under broadband noise at
        // twice its amplitude, so signal strength is now the same quantity
        // the correlation method reports and shares its floor. It is
        // computed in the SNR block below.

        // --- SNR Estimation via projection onto ideal Doppler sine ---
        // Reconstruct an ideal sine wave at the known bearing phase and north tick
        // frequency, then measure how much of the actual signal correlates with it.
        let omega = north_tick.frequency;
        let mut tone_power_for_looks = 0.0f32;
        let mut signal_strength = 0.0f32;
        let snr_db = if omega > 0.0 {
            let mut projection_sum = 0.0f32;
            let mut power_sum = 0.0f32;

            for (idx, &sample) in self.base.work_buffer.iter().enumerate() {
                let samples_since_tick = self.base.samples_since_tick(north_tick, idx as f32);
                let phase = north_tick.phase + samples_since_tick * omega;
                let ideal = (phase - avg_phase).sin();
                projection_sum += sample * ideal;
                power_sum += sample * sample;
            }

            let n = self.base.work_buffer.len() as f32;
            let projection = projection_sum / n;
            let signal_power = power_sum / n;

            // projection ≈ A/2 for signal A*sin(ωt - φ), since sin² averages to 1/2.
            // Correlated power = 2 * projection² reconstructs the full signal power.
            let correlated_power = (2.0 * projection * projection).max(0.0).min(signal_power);
            tone_power_for_looks = correlated_power;
            // The same amplitude fraction the correlation method reports as
            // its signal strength, behind the same absolute power gate --
            // which is the part that actually separates hiss from tone;
            // see MIN_SIGNAL_STRENGTH_POWER.
            if signal_power > MIN_SIGNAL_STRENGTH_POWER {
                signal_strength = (correlated_power / signal_power).sqrt().clamp(0.0, 1.0);
            }
            let noise_power = (signal_power - correlated_power).max(MIN_POWER_THRESHOLD);
            power_to_db(correlated_power / noise_power)
        } else {
            0.0
        };

        let looks = self
            .base
            .effective_looks(tone_power_for_looks, 2.0 * PI / samples_per_rotation);

        let metrics = ConfidenceMetrics {
            tone_peak: self.base.work_buffer.iter().copied().fold(0.0f32, f32::max),
            resultant_length: resultant_length_from_snr(snr_db),
            snr_db,
            signal_strength,
            bearing_uncertainty_deg: bearing_uncertainty_deg(snr_db, looks, north_tick),
        };
        let signal_present = omega > 0.0 && self.base.signal_present(snr_db, looks);
        (metrics, signal_present)
    }
}

impl BearingCalculator for ZeroCrossingBearingCalculator {
    fn preprocess(&mut self, doppler_buffer: &[f32]) {
        self.base.preprocess(doppler_buffer);
        self.preprocessed_len = doppler_buffer.len();
        // Find zero crossings once per buffer
        self.crossings = self
            .zero_detector
            .find_all_crossings(&self.base.work_buffer);
    }

    fn process_tick(&mut self, north_tick: &NorthTick) -> Option<BearingMeasurement> {
        self.process_tick_impl(north_tick)
    }

    fn advance_samples(&mut self, samples: usize) {
        self.base.advance_over_gap(samples);
        // Crossings straddling the gap would be interpolated across audio
        // that is not contiguous.
        self.zero_detector.reset_continuity();
    }

    fn advance_buffer(&mut self) {
        self.base.advance_counter(self.preprocessed_len);
    }

    fn filtered_buffer(&self) -> &[f32] {
        &self.base.work_buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgcConfig;

    #[test]
    fn test_zero_crossing_bearing_calculator_creation() {
        let doppler_config = DopplerConfig::default();
        let agc_config = AgcConfig::default();

        let sample_rate = 48000.0;

        let calc = ZeroCrossingBearingCalculator::new(
            &doppler_config,
            &agc_config,
            ConfidenceConfig::default(),
            sample_rate,
            1,
        );

        assert!(
            calc.is_ok(),
            "Should be able to create ZeroCrossingBearingCalculator"
        );
    }

    /// An unknown reference must suppress the figure entirely.
    ///
    /// The doppler term can always be computed from the SNR, so this is the
    /// only thing that can withhold it, and it must: an unknown reference is
    /// not a perfect one.
    #[test]
    fn test_unknown_reference_suppresses_the_uncertainty() {
        let sample_rate = 48_000.0f32;
        let doppler_config = DopplerConfig::default();
        let period = sample_rate / doppler_config.expected_freq;
        let omega = 2.0 * PI / period;

        let measure = |reference: Option<f32>| -> Option<f32> {
            let mut calc = ZeroCrossingBearingCalculator::new(
                &doppler_config,
                &AgcConfig::default(),
                ConfidenceConfig::default(),
                sample_rate,
                1,
            )
            .expect("calculator");
            let tick = NorthTick {
                sample_index: 0,
                period: Some(period),
                lock_quality: Some(1.0),
                phase_variance: reference,
                reference_variance: reference,
                fractional_sample_offset: 0.0,
                phase: 0.0,
                frequency: omega,
            };
            let buffer: Vec<f32> = (0..4096)
                .map(|i| (omega * i as f32 - 45.0f32.to_radians()).sin())
                .collect();
            calc.process_buffer(&buffer, &tick)
                .expect("a bearing")
                .metrics
                .bearing_uncertainty_deg
        };

        assert!(
            measure(None).is_none(),
            "an unknown reference must give none"
        );
        assert!(
            measure(Some(0.0)).is_some(),
            "a known reference must give a figure"
        );
    }
}
