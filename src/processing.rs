use crate::config::{AudioConfig, BearingMethod, RdfConfig};
use crate::error::Result;
use crate::rdf::{
    BearingCalculator, BearingMeasurement, CorrelationBearingCalculator, NorthReferenceTracker,
    NorthTick, NorthTracker, ZeroCrossingBearingCalculator,
};
use crate::signal_processing::DcRemover;

pub struct TickResult {
    pub north_tick: NorthTick,
    pub bearing: Option<BearingMeasurement>,
}

/// What a stretch of audio produced: its ticks, and the filtered audio behind
/// them.
#[derive(Default)]
struct BlockOutput {
    ticks: Vec<TickResult>,
    doppler: Vec<f32>,
    north: Vec<f32>,
}

pub struct RdfProcessor {
    north_tracker: NorthReferenceTracker,
    bearing_calc: Option<Box<dyn BearingCalculator>>,
    dc_remover_doppler: DcRemover,
    dc_remover_north: DcRemover,
    /// Interleaved audio waiting to fill a block.
    partial_block: Vec<f32>,
    /// From a partial block cut short by a gap, until the next call returns it.
    before_gap: BlockOutput,
    audio_config: AudioConfig,
    last_north_tick: Option<NorthTick>,
    remove_dc: bool,
    filtered_doppler: Vec<f32>,
    filtered_north: Vec<f32>,
}

/// Below this a rotation spans too few samples: at 11025 Hz even a clean
/// signal gives no usable bearing.
const MIN_SAMPLE_RATE: u32 = 12_000;

impl RdfProcessor {
    pub fn new(config: &RdfConfig, remove_dc: bool, compute_bearings: bool) -> Result<Self> {
        if config.audio.buffer_size == 0 {
            return Err(crate::error::RdfError::Config(
                "audio.buffer_size is 0, must be at least 1".into(),
            ));
        }
        if config.audio.sample_rate < MIN_SAMPLE_RATE {
            return Err(crate::error::RdfError::Config(format!(
                "the audio runs at {} Hz; at least {MIN_SAMPLE_RATE} Hz is needed to time the \
                 north pulses",
                config.audio.sample_rate
            )));
        }
        // The doppler AGC clamps to these bounds and f32::clamp panics on a
        // reversed or NaN pair -- at the first loud buffer, not here, unless
        // this catches it first.
        let agc = &config.agc;
        {
            for (name, value) in [
                ("target_rms", agc.target_rms),
                ("attack_time_ms", agc.attack_time_ms),
                ("release_time_ms", agc.release_time_ms),
                ("measurement_window_ms", agc.measurement_window_ms),
                ("min_gain", agc.min_gain),
                ("max_gain", agc.max_gain),
            ] {
                if !value.is_finite() || value <= 0.0 {
                    return Err(crate::error::RdfError::Config(format!(
                        "agc.{name} is {value}, must be a positive finite number"
                    )));
                }
            }
            if agc.min_gain >= agc.max_gain {
                return Err(crate::error::RdfError::Config(format!(
                    "agc gain bounds are {}..{}; they must be ordered, and the gain                      clamp panics on a reversed pair",
                    agc.min_gain, agc.max_gain
                )));
            }
        }

        // The rotation rate lives in two places: doppler.expected_freq on
        // the bearing side and the DPLL's seed and band on the north side.
        // apply_rotation moves them together, but the fields are public and
        // nothing else ties them -- a doppler side expecting a rotation the
        // tracker is forbidden from locking to is a config that can only
        // produce garbage, silently. This is the one place both halves are
        // visible, so the consistency check lives here.
        let expected = config.doppler.expected_freq;
        let (band_min, band_max) = (
            config.north_tick.dpll.frequency_min_hz,
            config.north_tick.dpll.frequency_max_hz,
        );
        if !expected.is_finite() || expected <= 0.0 {
            return Err(crate::error::RdfError::Config(format!(
                "doppler.expected_freq is {expected}, must be a positive finite number"
            )));
        }
        if expected < band_min || expected > band_max {
            return Err(crate::error::RdfError::Config(format!(
                "doppler.expected_freq is {expected} Hz but the north tracker's \
                 band is {band_min}..{band_max} Hz; the tracker could never lock \
                 at the rate the doppler side expects. Set the rate through \
                 apply_rotation, which moves both together"
            )));
        }

        let sample_rate = config.audio.sample_rate as f32;
        let north_tracker = NorthReferenceTracker::new(&config.north_tick, sample_rate)?;

        let bearing_calc: Option<Box<dyn BearingCalculator>> = if compute_bearings {
            Some(match config.doppler.method {
                BearingMethod::ZeroCrossing => Box::new(ZeroCrossingBearingCalculator::new(
                    &config.doppler,
                    &config.agc,
                    config.bearing.confidence,
                    sample_rate,
                    config.bearing.smoothing_window,
                )?),
                BearingMethod::Correlation => Box::new(CorrelationBearingCalculator::new(
                    &config.doppler,
                    &config.agc,
                    config.bearing.confidence,
                    sample_rate,
                    config.bearing.smoothing_window,
                )?),
            })
        } else {
            None
        };

        Ok(Self {
            north_tracker,
            bearing_calc,
            dc_remover_doppler: DcRemover::with_cutoff(sample_rate, 1.0),
            dc_remover_north: DcRemover::with_cutoff(sample_rate, 1.0),
            partial_block: Vec::with_capacity(config.audio.buffer_size * 2),
            before_gap: BlockOutput::default(),
            audio_config: config.audio.clone(),
            last_north_tick: None,
            remove_dc,
            filtered_doppler: Vec::new(),
            filtered_north: Vec::new(),
        })
    }

    /// Process interleaved audio of any length.
    ///
    /// Bearings are measured over blocks of `audio.buffer_size` frames, since
    /// their accuracy depends on how much audio each one sees. Audio short of
    /// a block waits for the next call, so results do not depend on how the
    /// stream was cut up.
    pub fn process_audio(&mut self, interleaved: &[f32]) -> Vec<TickResult> {
        let block_samples = self.audio_config.buffer_size * 2;
        let mut output = std::mem::take(&mut self.before_gap);
        let mut rest = interleaved.as_chunks::<2>().0.as_flattened();
        while self.partial_block.len() + rest.len() >= block_samples {
            let (head, tail) = rest.split_at(block_samples - self.partial_block.len());
            rest = tail;
            if self.partial_block.is_empty() {
                self.process_block(head, &mut output);
            } else {
                self.partial_block.extend_from_slice(head);
                self.process_partial_block(&mut output);
            }
        }
        self.partial_block.extend_from_slice(rest);
        self.release(output)
    }

    /// Hand back an output's ticks, keeping its filtered audio for the
    /// accessors.
    fn release(&mut self, output: BlockOutput) -> Vec<TickResult> {
        self.filtered_doppler = output.doppler;
        self.filtered_north = output.north;
        output.ticks
    }

    fn process_partial_block(&mut self, output: &mut BlockOutput) {
        if self.partial_block.is_empty() {
            return;
        }
        let mut block = std::mem::take(&mut self.partial_block);
        self.process_block(&block, output);
        block.clear();
        self.partial_block = block;
    }

    fn process_block(&mut self, interleaved: &[f32], output: &mut BlockOutput) {
        let frames = interleaved.as_chunks::<2>().0;
        let (mut doppler, mut north) = self.audio_config.split_channels_iter(
            frames.iter().map(|&[left, right]| (left, right)),
            frames.len(),
        );

        if self.remove_dc {
            self.dc_remover_doppler.process(&mut doppler);
            self.dc_remover_north.process(&mut north);
        }

        let north_ticks = self.north_tracker.process_buffer(&north);

        if let Some(ref mut calc) = self.bearing_calc {
            calc.preprocess(&doppler);
        }

        self.bear_on(&north_ticks, output);

        if let Some(ref mut calc) = self.bearing_calc {
            output.doppler.extend_from_slice(calc.filtered_buffer());
            calc.advance_buffer();
        } else {
            output.doppler.extend_from_slice(&doppler);
        }
        output
            .north
            .extend_from_slice(self.north_tracker.filtered_buffer());
    }

    fn bear_on(&mut self, north_ticks: &[NorthTick], output: &mut BlockOutput) {
        if let Some(tick) = north_ticks.last() {
            self.last_north_tick = Some(*tick);
        }
        for tick in north_ticks {
            let bearing = self
                .bearing_calc
                .as_mut()
                .and_then(|calc| calc.process_tick(tick));
            output.ticks.push(TickResult {
                north_tick: *tick,
                bearing,
            });
        }
    }

    /// Advance the DSP clock over frames that were lost (e.g. capture
    /// chunks dropped under overload): the north tracker coasts at its
    /// tracked frequency and the bearing calculator's sample counter moves,
    /// so timestamps after the gap stay on the real timeline.
    ///
    /// Audio from before the gap is processed short of a full block rather
    /// than joined to audio from after it; the next call returns its ticks.
    pub fn advance_samples(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        let mut output = std::mem::take(&mut self.before_gap);
        self.process_partial_block(&mut output);
        self.before_gap = output;
        self.north_tracker.advance_samples(frames);
        if let Some(ref mut calc) = self.bearing_calc {
            calc.advance_samples(frames);
        }
    }

    /// Process audio still short of a block and emit any tick still pending
    /// at end-of-stream. Call once after the final process_audio; the terminal
    /// tick's bearing is computed against the last block.
    pub fn finish(&mut self) -> Vec<TickResult> {
        let mut output = std::mem::take(&mut self.before_gap);
        self.process_partial_block(&mut output);
        let ticks = self.north_tracker.finish();
        self.bear_on(&ticks, &mut output);
        self.release(output)
    }

    /// Process a whole signal, including what is left over after its last
    /// full block.
    pub fn process_signal(&mut self, interleaved: &[f32]) -> Vec<TickResult> {
        let ticks = self.process_audio(interleaved);
        let mut output = BlockOutput {
            ticks,
            doppler: std::mem::take(&mut self.filtered_doppler),
            north: std::mem::take(&mut self.filtered_north),
        };
        self.process_partial_block(&mut output);
        self.release(output)
    }

    pub fn last_north_tick(&self) -> Option<&NorthTick> {
        self.last_north_tick.as_ref()
    }

    pub fn rotation_frequency(&self) -> Option<f32> {
        self.north_tracker.rotation_frequency()
    }

    pub fn phase_error_variance(&self) -> Option<f32> {
        self.north_tracker.phase_error_variance()
    }

    /// Filtered Doppler audio of the blocks the last call completed, which
    /// may be none.
    pub fn filtered_doppler(&self) -> &[f32] {
        &self.filtered_doppler
    }

    /// Filtered north audio of the blocks the last call completed, which may
    /// be none.
    pub fn filtered_north(&self) -> &[f32] {
        &self.filtered_north
    }
}

#[cfg(all(test, feature = "simulation"))]
mod tests {
    use super::*;
    use crate::config::{BearingMethod, RdfConfig};
    use crate::simulation::{
        angle_error, circular_mean_degrees, generate_test_signal,
        generate_test_signal_with_bearing_fn,
    };

    fn default_config() -> RdfConfig {
        RdfConfig::default()
    }

    fn extract_bearings(results: &[TickResult]) -> Vec<f32> {
        results
            .iter()
            .filter_map(|r| r.bearing.map(|b| b.bearing_degrees))
            .collect()
    }

    fn mean_bearing_skipping_warmup(results: &[TickResult], skip: usize) -> Option<f32> {
        let bearings = extract_bearings(results);
        if bearings.len() > skip {
            circular_mean_degrees(&bearings[skip..])
        } else {
            circular_mean_degrees(&bearings)
        }
    }

    #[test]
    fn test_process_signal_bearing_accuracy() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;

        for expected_bearing in [0.0_f32, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0] {
            let signal = generate_test_signal(0.5, sample_rate, rotation_hz, expected_bearing);
            let mut processor = RdfProcessor::new(&config, false, true).unwrap();
            let results = processor.process_signal(&signal);

            let measured = mean_bearing_skipping_warmup(&results, 3)
                .unwrap_or_else(|| panic!("No bearings for {}°", expected_bearing));

            let error = angle_error(measured, expected_bearing).abs();
            assert!(
                error < 3.0,
                "Bearing {}°: measured {:.1}°, error {:.1}° exceeds 3° threshold",
                expected_bearing,
                measured,
                error
            );
        }
    }

    #[test]
    fn test_process_signal_both_methods() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;
        let expected_bearing = 135.0;

        let signal = generate_test_signal(0.5, sample_rate, rotation_hz, expected_bearing);

        let mut zc_config = config.clone();
        zc_config.doppler.method = BearingMethod::ZeroCrossing;
        let mut corr_config = config;
        corr_config.doppler.method = BearingMethod::Correlation;

        let mut zc_proc = RdfProcessor::new(&zc_config, false, true).unwrap();
        let mut corr_proc = RdfProcessor::new(&corr_config, false, true).unwrap();

        let zc_results = zc_proc.process_signal(&signal);
        let corr_results = corr_proc.process_signal(&signal);

        let zc_bearing = mean_bearing_skipping_warmup(&zc_results, 3).expect("No ZC bearings");
        let corr_bearing =
            mean_bearing_skipping_warmup(&corr_results, 3).expect("No Correlation bearings");

        let zc_error = angle_error(zc_bearing, expected_bearing).abs();
        let corr_error = angle_error(corr_bearing, expected_bearing).abs();
        let method_diff = angle_error(zc_bearing, corr_bearing).abs();

        assert!(
            zc_error < 3.0,
            "ZC error {:.1}° exceeds 3° threshold",
            zc_error
        );
        assert!(
            corr_error < 3.0,
            "Correlation error {:.1}° exceeds 3° threshold",
            corr_error
        );
        assert!(
            method_diff < 2.0,
            "Methods disagree by {:.1}° (exceeds 2° threshold)",
            method_diff
        );
    }

    #[test]
    fn test_north_tick_detection() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;

        let signal = generate_test_signal(0.5, sample_rate, rotation_hz, 0.0);
        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        let results = processor.process_signal(&signal);

        let expected_ticks = (rotation_hz * 0.5) as usize;
        let margin = (expected_ticks as f32 * 0.15) as usize;
        assert!(
            results.len() >= expected_ticks - margin && results.len() <= expected_ticks + margin,
            "Expected ~{} ticks, got {}",
            expected_ticks,
            results.len()
        );

        assert!(
            processor.last_north_tick().is_some(),
            "last_north_tick() should be Some after processing"
        );

        let freq = processor.rotation_frequency();
        assert!(freq.is_some(), "rotation_frequency() should be Some");
        let freq = freq.unwrap();
        assert!(
            (freq - rotation_hz).abs() < 50.0,
            "Rotation frequency {:.1} Hz too far from expected {:.1} Hz",
            freq,
            rotation_hz
        );
    }

    #[test]
    fn test_compute_bearings_false() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;

        let signal = generate_test_signal(0.5, sample_rate, rotation_hz, 90.0);
        let mut processor = RdfProcessor::new(&config, false, false).unwrap();
        let results = processor.process_signal(&signal);

        assert!(!results.is_empty(), "Should still detect north ticks");
        assert!(
            results.iter().all(|r| r.bearing.is_none()),
            "All bearings should be None when compute_bearings is false"
        );
        assert!(
            processor.last_north_tick().is_some(),
            "North ticks should still be tracked"
        );
    }

    #[test]
    fn test_results_do_not_depend_on_how_audio_arrives() {
        let config = default_config();
        let signal = generate_test_signal(
            0.5,
            config.audio.sample_rate,
            config.doppler.expected_freq,
            200.0,
        );
        let run = |frames_per_call: usize| {
            let mut processor = RdfProcessor::new(&config, false, true).unwrap();
            let mut ticks = Vec::new();
            let (mut doppler, mut north) = (Vec::new(), Vec::new());
            for chunk in signal.chunks(frames_per_call * 2) {
                ticks.extend(processor.process_audio(chunk));
                doppler.extend_from_slice(processor.filtered_doppler());
                north.extend_from_slice(processor.filtered_north());
            }
            ticks.extend(processor.finish());
            doppler.extend_from_slice(processor.filtered_doppler());
            north.extend_from_slice(processor.filtered_north());
            let bearings: Vec<_> = ticks
                .iter()
                .map(|t| {
                    (
                        t.north_tick.sample_index,
                        t.bearing.map(|b| (b.raw_bearing, b.bearing_degrees)),
                    )
                })
                .collect();
            (bearings, doppler, north)
        };

        let whole = run(signal.len() / 2);
        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        let mut from_signal = extract_bearings(&processor.process_signal(&signal));
        from_signal.extend(extract_bearings(&processor.finish()));
        let from_audio: Vec<f32> = whole.0.iter().filter_map(|t| t.1.map(|b| b.1)).collect();
        assert_eq!(from_signal, from_audio);
        assert_eq!(whole.1.len(), signal.len() / 2);
        assert_eq!(whole.2.len(), signal.len() / 2);
        for frames_per_call in [1, 64, 1000, 1024, 1025, 5000] {
            assert!(run(frames_per_call) == whole, "{frames_per_call} frames");
        }
    }

    #[test]
    fn test_gap_cuts_a_block_short() {
        let config = default_config();
        let block = config.audio.buffer_size;
        let signal = generate_test_signal(
            0.5,
            config.audio.sample_rate,
            config.doppler.expected_freq,
            200.0,
        );
        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        let before_gap = block * 5 + block / 2;
        processor.process_audio(&signal[..before_gap * 2]);

        processor.advance_samples(block);
        let after_gap = &signal[(before_gap + block) * 2..][..block * 2];
        let ticks = processor.process_audio(after_gap);

        assert_eq!(processor.filtered_doppler().len(), block / 2 + block);
        let at = |t: &TickResult| t.north_tick.sample_index;
        assert!(ticks.is_sorted_by_key(at));
        assert!(ticks.iter().any(|t| at(t) < before_gap as u64));
        assert!(ticks.iter().any(|t| at(t) >= (before_gap + block) as u64));
    }

    #[test]
    fn test_long_gap_empties_the_smoothing_window() {
        let config = default_config();
        let block = config.audio.buffer_size;
        let gap_start = block * 20;
        let gap = block * config.bearing.smoothing_window;
        let sample_rate = config.audio.sample_rate;
        let signal = generate_test_signal_with_bearing_fn(
            1.0,
            sample_rate,
            config.doppler.expected_freq,
            |t| {
                if t * (sample_rate as f32) < gap_start as f32 {
                    200.0
                } else {
                    320.0
                }
            },
        );
        for method in [BearingMethod::Correlation, BearingMethod::ZeroCrossing] {
            let mut config = config.clone();
            config.doppler.method = method;
            let mut processor = RdfProcessor::new(&config, false, true).unwrap();
            processor.process_audio(&signal[..gap_start * 2]);
            processor.advance_samples(gap);
            let after = &signal[(gap_start + gap) * 2..][..block * 2];
            let ticks = processor.process_audio(after);
            let bearing = ticks.last().unwrap().bearing.unwrap();
            assert!(
                angle_error(bearing.bearing_degrees, bearing.raw_bearing).abs() < 0.01,
                "{method:?}: {bearing:?}"
            );
        }
    }

    #[test]
    fn test_advance_samples_keeps_tick_timeline() {
        // Regression test: dropped capture chunks used to vanish from the
        // sample clock, so ticks after an overload gap were timestamped as
        // if the gap never happened (compressed timeline).
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;
        let chunk_size = config.audio.buffer_size * 2;

        let signal = generate_test_signal(1.0, sample_rate, rotation_hz, 90.0);
        let chunks: Vec<&[f32]> = signal.chunks(chunk_size).collect();

        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        let mut last_tick_before_gap = None;
        for chunk in &chunks[..10] {
            for result in processor.process_audio(chunk) {
                last_tick_before_gap = Some(result.north_tick.sample_index);
            }
        }
        let before = last_tick_before_gap.expect("ticks before the gap");

        // Simulate 5 dropped chunks: skip their audio, advance their frames.
        let dropped_chunks = 5;
        let gap_frames = dropped_chunks * chunk_size / 2;
        processor.advance_samples(gap_frames);

        let mut first_tick_after_gap = None;
        for chunk in &chunks[10 + dropped_chunks..20 + dropped_chunks] {
            if let Some(result) = processor.process_audio(chunk).first() {
                first_tick_after_gap = Some(result.north_tick.sample_index);
                break;
            }
        }
        let after = first_tick_after_gap.expect("ticks after the gap");

        assert!(
            after - before >= gap_frames as u64,
            "tick after gap at {} vs {} before: spacing {} must include the {}-frame gap",
            after,
            before,
            after - before,
            gap_frames
        );
    }

    #[test]
    fn test_dc_removal() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;
        let expected_bearing = 90.0;

        let signal = generate_test_signal(0.5, sample_rate, rotation_hz, expected_bearing);
        let dc_offset = 0.5;
        let signal_with_dc: Vec<f32> = signal.iter().map(|s| s + dc_offset).collect();

        let mut proc_no_dc = RdfProcessor::new(&config, false, true).unwrap();
        let mut proc_dc = RdfProcessor::new(&config, true, true).unwrap();

        let results_no_dc = proc_no_dc.process_signal(&signal_with_dc);
        let results_dc = proc_dc.process_signal(&signal_with_dc);

        let bearing_no_dc = mean_bearing_skipping_warmup(&results_no_dc, 3);
        let bearing_dc = mean_bearing_skipping_warmup(&results_dc, 3);

        if let Some(b) = bearing_dc {
            let error = angle_error(b, expected_bearing).abs();
            assert!(
                error < 10.0,
                "DC removal bearing error {:.1}° exceeds 10° threshold",
                error
            );
        }

        if let (Some(b_dc), Some(b_no_dc)) = (bearing_dc, bearing_no_dc) {
            let error_dc = angle_error(b_dc, expected_bearing).abs();
            let error_no_dc = angle_error(b_no_dc, expected_bearing).abs();
            assert!(
                error_dc <= error_no_dc + 5.0,
                "DC removal made accuracy worse: {:.1}° vs {:.1}° without",
                error_dc,
                error_no_dc
            );
        }
    }

    #[test]
    fn test_filtered_buffers_nonempty() {
        let config = default_config();
        let rotation_hz = config.doppler.expected_freq;
        let sample_rate = config.audio.sample_rate;

        let signal = generate_test_signal(0.1, sample_rate, rotation_hz, 0.0);
        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        processor.process_signal(&signal);

        assert!(
            !processor.filtered_doppler().is_empty(),
            "filtered_doppler() should be non-empty after processing"
        );
        assert!(
            !processor.filtered_north().is_empty(),
            "filtered_north() should be non-empty after processing"
        );
    }

    #[test]
    fn test_empty_signal() {
        let config = default_config();
        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        let results = processor.process_signal(&[]);

        assert!(results.is_empty(), "Empty input should produce no results");
        assert!(
            processor.last_north_tick().is_none(),
            "No north tick expected for empty input"
        );
    }

    #[test]
    fn test_smoothing_window_zero_rejected() {
        let mut config = default_config();
        config.bearing.smoothing_window = 0;

        match RdfProcessor::new(&config, false, true) {
            Err(err) => match err {
                crate::error::RdfError::Config(msg) => {
                    assert!(
                        msg.contains("smoothing_window"),
                        "Unexpected config error message: {}",
                        msg
                    );
                }
                _ => panic!("Expected configuration error for zero smoothing window"),
            },
            Ok(_) => panic!("Expected zero smoothing window to be rejected"),
        }
    }

    #[test]
    fn test_expected_freq_outside_tracker_band_rejected() {
        // The rate lives in two places; a doppler side expecting a rotation
        // the tracker cannot lock to must be refused, and the refusal must
        // name the way to set the rate consistently.
        let mut config = default_config();
        config.doppler.expected_freq = 480.0;

        match RdfProcessor::new(&config, false, true) {
            Err(crate::error::RdfError::Config(msg)) => {
                assert!(
                    msg.contains("expected_freq") && msg.contains("apply_rotation"),
                    "Unexpected config error message: {}",
                    msg
                );
            }
            Err(_) => panic!("Expected a configuration error"),
            Ok(_) => panic!("Expected an out-of-band expected_freq to be rejected"),
        }

        // Set through apply_rotation the same rate is consistent and valid.
        let mut config = default_config();
        config.apply_rotation(crate::config::RotationFrequency::from_hz(480.0));
        assert!(RdfProcessor::new(&config, false, true).is_ok());
    }
}
