use rotaryclub::config::{
    AgcConfig, BearingMethod, ConfidenceConfig, DopplerConfig, NorthTrackingMode, RdfConfig,
};
use rotaryclub::processing::RdfProcessor;
use rotaryclub::rdf::{
    BearingCalculator, CorrelationBearingCalculator, NorthTick, ZeroCrossingBearingCalculator,
};
use rotaryclub::simulation::noise_at as deterministic_noise_at;
use rotaryclub::simulation::{
    SignalImpairment, angle_error, circular_mean_degrees, generate_impaired_signal,
    generate_test_signal,
};
use std::f32::consts::PI;

fn make_north_tick(samples_per_rotation: f32) -> NorthTick {
    NorthTick {
        sample_index: 0,
        period: Some(samples_per_rotation),
        lock_quality: None,
        // A reference whose scatter is known to be zero. None would mean the
        // tracker cannot estimate it, which correctly suppresses the
        // uncertainty figure and any confidence built on it.
        phase_variance: Some(0.0),
        reference_variance: Some(0.0),
        fractional_sample_offset: 0.0,
        phase: 0.0,
        frequency: 2.0 * PI / samples_per_rotation,
    }
}

fn make_signal(sample_rate: f32, rotation_freq: f32, bearing_degrees: f32, len: usize) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    (0..len)
        .map(|i| (omega * i as f32 - bearing_radians).sin())
        .collect()
}

fn make_signal_aligned_to_tick(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    start_sample: usize,
    tick_sample: usize,
) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    (0..len)
        .map(|i| {
            let global = (start_sample + i) as f32;
            let rel = global - tick_sample as f32;
            (omega * rel - bearing_radians).sin()
        })
        .collect()
}

fn make_signal_with_am_and_fade(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    am_rate_hz: f32,
    case: AmFadeCase,
) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    let fade_start = (len as f32 * case.fade_start_frac.clamp(0.0, 1.0)) as usize;
    let fade_width = (len as f32 * case.fade_width_frac.clamp(0.0, 1.0)).max(1.0) as usize;
    let fade_end = (fade_start + fade_width).min(len);
    let two_pi = 2.0 * PI;

    (0..len)
        .map(|i| {
            let carrier = (omega * i as f32 - bearing_radians).sin();
            let t = i as f32 / sample_rate;
            let env = 1.0 + case.am_depth.clamp(0.0, 0.95) * (two_pi * am_rate_hz * t).sin();
            let fade = if i >= fade_start && i < fade_end {
                case.fade_gain.clamp(0.0, 1.0)
            } else {
                1.0
            };
            carrier * env * fade
        })
        .collect()
}

fn make_signal_with_harmonics(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    second_ratio: f32,
    third_ratio: f32,
) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    (0..len)
        .map(|i| {
            let p = omega * i as f32 - bearing_radians;
            let fundamental = p.sin();
            let second = (2.0 * p).sin();
            let third = (3.0 * p).sin();
            fundamental + second_ratio * second + third_ratio * third
        })
        .collect()
}

fn make_signal_with_channel_imbalance(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    gain_imbalance: f32,
    phase_imbalance_deg: f32,
) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    let phase_imbalance = phase_imbalance_deg.to_radians();
    let g = gain_imbalance.clamp(-0.9, 0.9);

    (0..len)
        .map(|i| {
            let p = omega * i as f32 - bearing_radians;
            // Proxy perturbation for channel gain/phase imbalance:
            // scale in-phase component and leak a phase-skewed quadrature component.
            (1.0 + g) * p.sin() + g * (p + phase_imbalance).cos()
        })
        .collect()
}

fn make_signal_with_impulsive_burst(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    burst_start_frac: f32,
    burst_width_frac: f32,
    burst_amplitude: f32,
) -> Vec<f32> {
    let mut signal = make_signal(sample_rate, rotation_freq, bearing_degrees, len);
    let start = (len as f32 * burst_start_frac.clamp(0.0, 1.0)) as usize;
    let width = (len as f32 * burst_width_frac.clamp(0.0, 1.0)).max(1.0) as usize;
    let end = (start + width).min(len);
    for x in signal.iter_mut().take(end).skip(start) {
        *x += burst_amplitude;
    }
    signal
}

fn make_signal_with_low_snr_and_dc(
    sample_rate: f32,
    rotation_freq: f32,
    bearing_degrees: f32,
    len: usize,
    signal_gain: f32,
    noise_peak: f32,
    dc_offset: f32,
) -> Vec<f32> {
    let omega = 2.0 * PI * rotation_freq / sample_rate;
    let bearing_radians = bearing_degrees.to_radians();
    (0..len)
        .map(|i| {
            let carrier = (omega * i as f32 - bearing_radians).sin();
            let noise = deterministic_noise_at(i, 0xA55A_1234_DEAD_BEEF);
            signal_gain * carrier + noise_peak * noise + dc_offset
        })
        .collect()
}

fn angular_error_deg(measured: f32, expected: f32) -> f32 {
    let mut err = (measured - expected).abs();
    if err > 180.0 {
        err = 360.0 - err;
    }
    err
}

#[derive(Clone, Copy, Debug)]
enum Method {
    Correlation,
    ZeroCrossing,
}

#[derive(Clone, Copy)]
struct RotationMismatchCase {
    mismatch_fraction: f32,
}

impl RotationMismatchCase {
    fn label(self) -> String {
        format!(
            "rotation_mismatch_{:+.1}pct",
            self.mismatch_fraction * 100.0
        )
    }
}

#[derive(Clone, Copy)]
struct BoundaryPhaseCase {
    label: &'static str,
    offset_samples: usize,
}

#[derive(Clone, Copy)]
struct AmFadeCase {
    am_depth: f32,
    fade_start_frac: f32,
    fade_width_frac: f32,
    fade_gain: f32,
}

impl AmFadeCase {
    fn label(self) -> String {
        if self.fade_width_frac <= 0.0 {
            format!("am_depth_{:.1}_no_fade", self.am_depth)
        } else {
            format!(
                "am_depth_{:.1}_short_fade_{:.1}pct_gain_{:.1}_at_{:.0}pct",
                self.am_depth,
                self.fade_width_frac * 100.0,
                self.fade_gain,
                self.fade_start_frac * 100.0
            )
        }
    }
}

#[derive(Clone, Copy)]
struct HarmonicCase {
    second_ratio: f32,
    third_ratio: f32,
}

impl HarmonicCase {
    fn label(self) -> String {
        format!(
            "harmonic_2f_{:.2}_3f_{:.2}",
            self.second_ratio, self.third_ratio
        )
    }
}

#[derive(Clone, Copy)]
struct ChannelImbalanceCase {
    gain_imbalance: f32,
    phase_imbalance_deg: f32,
}

impl ChannelImbalanceCase {
    fn label(self) -> String {
        format!(
            "channel_imbalance_gain_{:+.2}_phase_{:+.0}deg",
            self.gain_imbalance, self.phase_imbalance_deg
        )
    }
}

#[derive(Clone, Copy)]
struct ImpulseCase {
    burst_start_frac: f32,
    burst_width_frac: f32,
    burst_amplitude: f32,
}

impl ImpulseCase {
    fn label(self) -> String {
        if self.burst_amplitude == 0.0 {
            "impulse_none_reference".to_string()
        } else {
            format!(
                "impulse_{:.0}pct_width_{:.1}pct_amp_{:.1}",
                self.burst_start_frac * 100.0,
                self.burst_width_frac * 100.0,
                self.burst_amplitude
            )
        }
    }
}

#[derive(Clone, Copy)]
struct LowSnrDcCase {
    signal_gain: f32,
    noise_peak: f32,
    dc_offset: f32,
}

impl LowSnrDcCase {
    fn label(self) -> String {
        format!(
            "low_snr_dc_signal_{:.2}_noise_{:.2}_dc_{:+.2}",
            self.signal_gain, self.noise_peak, self.dc_offset
        )
    }
}

fn new_calculator(
    method: Method,
    doppler_config: &DopplerConfig,
    agc_config: &AgcConfig,
    sample_rate: f32,
) -> Box<dyn BearingCalculator> {
    match method {
        Method::Correlation => Box::new(
            CorrelationBearingCalculator::new(
                doppler_config,
                agc_config,
                ConfidenceConfig::default(),
                sample_rate,
                1,
            )
            .unwrap(),
        ),
        Method::ZeroCrossing => Box::new(
            ZeroCrossingBearingCalculator::new(
                doppler_config,
                agc_config,
                ConfidenceConfig::default(),
                sample_rate,
                1,
            )
            .unwrap(),
        ),
    }
}

#[test]
fn test_correlation_returns_none_for_empty_buffer() {
    let sample_rate = 48_000.0;
    let doppler_config = DopplerConfig::default();
    let agc_config = AgcConfig::default();
    let mut calc = CorrelationBearingCalculator::new(
        &doppler_config,
        &agc_config,
        ConfidenceConfig::default(),
        sample_rate,
        1,
    )
    .unwrap();

    let tick = make_north_tick(sample_rate / doppler_config.expected_freq);
    let result = calc.process_buffer(&[], &tick);
    assert!(
        result.is_none(),
        "empty buffer should not produce a measurement"
    );
}

#[test]
fn test_correlation_returns_none_for_non_finite_frequency() {
    let sample_rate = 48_000.0;
    let rotation_freq = 1_602.0;
    let doppler_config = DopplerConfig {
        expected_freq: rotation_freq,
        bandpass_low: 1_500.0,
        bandpass_high: 1_700.0,
        ..Default::default()
    };
    let agc_config = AgcConfig::default();
    let mut calc = CorrelationBearingCalculator::new(
        &doppler_config,
        &agc_config,
        ConfidenceConfig::default(),
        sample_rate,
        1,
    )
    .unwrap();

    let signal = make_signal(sample_rate, rotation_freq, 45.0, 2048);
    let mut tick = make_north_tick(sample_rate / rotation_freq);
    tick.frequency = f32::NAN;
    let result = calc.process_buffer(&signal, &tick);
    assert!(
        result.is_none(),
        "non-finite north-tick frequency should not produce a measurement"
    );
}

#[test]
fn test_zero_crossing_returns_none_for_non_finite_period() {
    let sample_rate = 48_000.0;
    let rotation_freq = 1_602.0;
    let doppler_config = DopplerConfig {
        expected_freq: rotation_freq,
        bandpass_low: 1_500.0,
        bandpass_high: 1_700.0,
        ..Default::default()
    };
    let agc_config = AgcConfig::default();
    let mut calc = ZeroCrossingBearingCalculator::new(
        &doppler_config,
        &agc_config,
        ConfidenceConfig::default(),
        sample_rate,
        1,
    )
    .unwrap();

    let signal = make_signal(sample_rate, rotation_freq, 90.0, 2048);
    let mut tick = make_north_tick(sample_rate / rotation_freq);
    tick.period = Some(f32::NAN);
    let result = calc.process_buffer(&signal, &tick);
    assert!(
        result.is_none(),
        "non-finite north-tick period should not produce a measurement"
    );
}

#[test]
fn test_bearing_metrics_are_finite_and_bounded() {
    let sample_rate = 48_000.0;
    let rotation_freq = 1_602.0;
    let doppler_config = DopplerConfig {
        expected_freq: rotation_freq,
        bandpass_low: 1_500.0,
        bandpass_high: 1_700.0,
        ..Default::default()
    };
    let agc_config = AgcConfig::default();
    let signal = make_signal(sample_rate, rotation_freq, 135.0, 4096);
    let tick = make_north_tick(sample_rate / rotation_freq);

    let mut corr = CorrelationBearingCalculator::new(
        &doppler_config,
        &agc_config,
        ConfidenceConfig::default(),
        sample_rate,
        1,
    )
    .unwrap();
    let corr_m = corr
        .process_buffer(&signal, &tick)
        .expect("expected correlation measurement");
    assert!(corr_m.bearing_degrees.is_finite());
    assert!(corr_m.raw_bearing.is_finite());
    assert!(corr_m.metrics.snr_db.is_finite());
    assert!(
        corr_m
            .metrics
            .bearing_uncertainty_deg
            .is_some_and(|u| u.is_finite() && u >= 0.0)
    );
    assert!((0.0..=1.0).contains(&corr_m.metrics.signal_strength));
    assert!((0.0..=1.0).contains(&corr_m.confidence));

    let mut zc = ZeroCrossingBearingCalculator::new(
        &doppler_config,
        &agc_config,
        ConfidenceConfig::default(),
        sample_rate,
        1,
    )
    .unwrap();
    let zc_m = zc
        .process_buffer(&signal, &tick)
        .expect("expected zero-crossing measurement");
    assert!(zc_m.bearing_degrees.is_finite());
    assert!(zc_m.raw_bearing.is_finite());
    assert!(zc_m.metrics.snr_db.is_finite());
    assert!(
        zc_m.metrics
            .bearing_uncertainty_deg
            .is_some_and(|u| u.is_finite() && u >= 0.0)
    );
    assert!((0.0..=1.0).contains(&zc_m.metrics.signal_strength));
    assert!((0.0..=1.0).contains(&zc_m.confidence));
}

#[test]
fn test_bearing_rotation_rate_mismatch_sweep() {
    let sample_rate = 48_000.0;
    let true_rotation_hz = 1_602.0;
    let expected_bearing = 62.0;
    let len = 4096;

    // Perturbation: rotation-rate mismatch between signal and north-tick model.
    let mismatches = [
        RotationMismatchCase {
            mismatch_fraction: -0.02,
        },
        RotationMismatchCase {
            mismatch_fraction: -0.01,
        },
        RotationMismatchCase {
            mismatch_fraction: 0.01,
        },
        RotationMismatchCase {
            mismatch_fraction: 0.02,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let nominal_config = DopplerConfig {
            expected_freq: true_rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let mut nominal_calc = new_calculator(method, &nominal_config, &agc_config, sample_rate);
        let nominal_signal = make_signal(sample_rate, true_rotation_hz, expected_bearing, len);
        let nominal_tick = make_north_tick(sample_rate / true_rotation_hz);
        let nominal = nominal_calc
            .process_buffer(&nominal_signal, &nominal_tick)
            .expect("nominal case should yield a measurement");
        let nominal_err = angular_error_deg(nominal.raw_bearing, expected_bearing);

        for case in mismatches {
            let model_rotation_hz = true_rotation_hz * (1.0 + case.mismatch_fraction);
            let doppler_config = DopplerConfig {
                expected_freq: model_rotation_hz,
                bandpass_low: 1500.0,
                bandpass_high: 1700.0,
                ..Default::default()
            };
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal(sample_rate, true_rotation_hz, expected_bearing, len);
            let tick = make_north_tick(sample_rate / model_rotation_hz);

            let m = calc
                .process_buffer(&signal, &tick)
                .expect("rotation mismatch should still yield a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);

            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();
            assert!(
                // Measured max 72.4 deg post-Tier-3; bound carries headroom.
                (err - nominal_err).abs() <= 100.0,
                "perturbation={} method={} nominal_err={:.2} deg mismatch_err={:.2} deg",
                label,
                method_name,
                nominal_err,
                err
            );
            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
        }
    }
}

#[test]
fn test_bearing_buffer_boundary_phase_jump_cases() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 137.0;
    let samples_per_rotation = sample_rate / rotation_hz;
    let chunk_size = 256usize;
    let start_sample = 8 * chunk_size;

    // Perturbation: window-boundary phase jumps by placing north tick near buffer edges.
    let boundary_cases = [
        BoundaryPhaseCase {
            label: "tick_at_center",
            offset_samples: chunk_size / 2,
        },
        BoundaryPhaseCase {
            label: "tick_at_start_edge",
            offset_samples: 0,
        },
        BoundaryPhaseCase {
            label: "tick_at_end_edge",
            offset_samples: chunk_size - 1,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();

        let mut errs: Vec<(&str, f32)> = Vec::new();
        for case in boundary_cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let tick_sample = start_sample + case.offset_samples;
            let signal = make_signal_aligned_to_tick(
                sample_rate,
                rotation_hz,
                expected_bearing,
                chunk_size,
                start_sample,
                tick_sample,
            );
            let tick = NorthTick {
                sample_index: tick_sample as u64,
                period: Some(samples_per_rotation),
                lock_quality: None,
                phase_variance: None,
                reference_variance: None,
                fractional_sample_offset: 0.0,
                phase: 0.0,
                frequency: 2.0 * PI / samples_per_rotation,
            };
            let m = calc
                .process_buffer(&signal, &tick)
                .expect("boundary-phase-jump case should produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            errs.push((case.label, err));

            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                case.label,
                method_name,
            );
        }

        let center = errs
            .iter()
            .find(|(name, _)| *name == "tick_at_center")
            .expect("center case exists")
            .1;
        for (name, err) in errs {
            let delta = (err - center).abs();
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            assert!(
                delta <= 25.0,
                "perturbation={} method={} center_err={:.2} edge_err={:.2} delta={:.2}",
                name,
                method_name,
                center,
                err,
                delta
            );
        }
    }
}

#[test]
fn test_bearing_am_depth_and_brief_fade_sweep() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 218.0;
    let len = 4096usize;
    let samples_per_rotation = sample_rate / rotation_hz;

    // Perturbation: AM depth sweep and brief fades.
    let cases = [
        AmFadeCase {
            am_depth: 0.2,
            fade_start_frac: 0.0,
            fade_width_frac: 0.0,
            fade_gain: 1.0,
        },
        AmFadeCase {
            am_depth: 0.5,
            fade_start_frac: 0.0,
            fade_width_frac: 0.0,
            fade_gain: 1.0,
        },
        AmFadeCase {
            am_depth: 0.8,
            fade_start_frac: 0.0,
            fade_width_frac: 0.0,
            fade_gain: 1.0,
        },
        AmFadeCase {
            am_depth: 0.5,
            fade_start_frac: 0.20,
            fade_width_frac: 0.05,
            fade_gain: 0.2,
        },
        AmFadeCase {
            am_depth: 0.8,
            fade_start_frac: 0.70,
            fade_width_frac: 0.05,
            fade_gain: 0.0,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let mut baseline_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let baseline_signal = make_signal(sample_rate, rotation_hz, expected_bearing, len);
        let tick = make_north_tick(samples_per_rotation);
        let baseline = baseline_calc
            .process_buffer(&baseline_signal, &tick)
            .expect("baseline AM/fade reference should produce measurement");
        let baseline_err = angular_error_deg(baseline.raw_bearing, expected_bearing);

        for case in cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal_with_am_and_fade(
                sample_rate,
                rotation_hz,
                expected_bearing,
                len,
                8.0,
                case,
            );

            let m = calc
                .process_buffer(&signal, &tick)
                .expect("AM/fade perturbation should still produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();

            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
            assert!(
                // Measured max 0.12 deg post-Tier-3; bound carries headroom.
                (err - baseline_err).abs() <= 2.0,
                "perturbation={} method={} baseline_err={:.2} deg perturb_err={:.2} deg",
                label,
                method_name,
                baseline_err,
                err
            );
        }
    }
}

#[test]
fn test_bearing_harmonic_contamination_sweep() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 301.0;
    let len = 4096usize;
    let samples_per_rotation = sample_rate / rotation_hz;

    // Perturbation: harmonic contamination (2f/3f leakage).
    let cases = [
        HarmonicCase {
            second_ratio: 0.0,
            third_ratio: 0.0,
        },
        HarmonicCase {
            second_ratio: 0.10,
            third_ratio: 0.00,
        },
        HarmonicCase {
            second_ratio: 0.20,
            third_ratio: 0.00,
        },
        HarmonicCase {
            second_ratio: 0.00,
            third_ratio: 0.10,
        },
        HarmonicCase {
            second_ratio: 0.00,
            third_ratio: 0.20,
        },
        HarmonicCase {
            second_ratio: 0.15,
            third_ratio: 0.10,
        },
        HarmonicCase {
            second_ratio: 0.25,
            third_ratio: 0.15,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let tick = make_north_tick(samples_per_rotation);

        let mut ref_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let ref_signal =
            make_signal_with_harmonics(sample_rate, rotation_hz, expected_bearing, len, 0.0, 0.0);
        let reference = ref_calc
            .process_buffer(&ref_signal, &tick)
            .expect("harmonic reference should produce measurement");
        let reference_err = angular_error_deg(reference.raw_bearing, expected_bearing);

        for case in cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal_with_harmonics(
                sample_rate,
                rotation_hz,
                expected_bearing,
                len,
                case.second_ratio,
                case.third_ratio,
            );
            let m = calc
                .process_buffer(&signal, &tick)
                .expect("harmonic perturbation should still produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();

            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
            assert!(
                // Measured max 0.04 deg post-Tier-3; bound carries headroom.
                (err - reference_err).abs() <= 2.0,
                "perturbation={} method={} ref_err={:.2} deg perturb_err={:.2} deg",
                label,
                method_name,
                reference_err,
                err
            );
        }
    }
}

#[test]
fn test_bearing_channel_gain_phase_imbalance_sweep() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 25.0;
    let len = 4096usize;
    let samples_per_rotation = sample_rate / rotation_hz;

    // Perturbation: channel gain/phase imbalance proxy.
    let cases = [
        ChannelImbalanceCase {
            gain_imbalance: 0.0,
            phase_imbalance_deg: 0.0,
        },
        ChannelImbalanceCase {
            gain_imbalance: 0.05,
            phase_imbalance_deg: 5.0,
        },
        ChannelImbalanceCase {
            gain_imbalance: -0.05,
            phase_imbalance_deg: -5.0,
        },
        ChannelImbalanceCase {
            gain_imbalance: 0.10,
            phase_imbalance_deg: 10.0,
        },
        ChannelImbalanceCase {
            gain_imbalance: -0.10,
            phase_imbalance_deg: -10.0,
        },
        ChannelImbalanceCase {
            gain_imbalance: 0.15,
            phase_imbalance_deg: 15.0,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let tick = make_north_tick(samples_per_rotation);

        let mut ref_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let ref_signal = make_signal_with_channel_imbalance(
            sample_rate,
            rotation_hz,
            expected_bearing,
            len,
            0.0,
            0.0,
        );
        let reference = ref_calc
            .process_buffer(&ref_signal, &tick)
            .expect("channel-imbalance reference should produce measurement");
        let reference_err = angular_error_deg(reference.raw_bearing, expected_bearing);

        for case in cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal_with_channel_imbalance(
                sample_rate,
                rotation_hz,
                expected_bearing,
                len,
                case.gain_imbalance,
                case.phase_imbalance_deg,
            );
            let m = calc
                .process_buffer(&signal, &tick)
                .expect("channel imbalance perturbation should still produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();

            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
            assert!(
                // Measured max 7.5 deg post-Tier-3; bound carries headroom.
                (err - reference_err).abs() <= 15.0,
                "perturbation={} method={} ref_err={:.2} deg perturb_err={:.2} deg",
                label,
                method_name,
                reference_err,
                err
            );
        }
    }
}

#[test]
fn test_bearing_impulsive_burst_offset_sweep() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 173.0;
    let len = 4096usize;
    let samples_per_rotation = sample_rate / rotation_hz;

    // Perturbation: short impulsive burst at varying offsets.
    let cases = [
        ImpulseCase {
            burst_start_frac: 0.0,
            burst_width_frac: 0.0,
            burst_amplitude: 0.0,
        },
        ImpulseCase {
            burst_start_frac: 0.05,
            burst_width_frac: 0.005,
            burst_amplitude: 2.0,
        },
        ImpulseCase {
            burst_start_frac: 0.50,
            burst_width_frac: 0.005,
            burst_amplitude: 2.0,
        },
        ImpulseCase {
            burst_start_frac: 0.90,
            burst_width_frac: 0.005,
            burst_amplitude: 2.0,
        },
        ImpulseCase {
            burst_start_frac: 0.10,
            burst_width_frac: 0.010,
            burst_amplitude: 3.0,
        },
        ImpulseCase {
            burst_start_frac: 0.60,
            burst_width_frac: 0.010,
            burst_amplitude: 3.0,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let tick = make_north_tick(samples_per_rotation);

        let mut ref_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let ref_signal = make_signal(sample_rate, rotation_hz, expected_bearing, len);
        let reference = ref_calc
            .process_buffer(&ref_signal, &tick)
            .expect("impulse reference should produce measurement");
        let reference_err = angular_error_deg(reference.raw_bearing, expected_bearing);

        for case in cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal_with_impulsive_burst(
                sample_rate,
                rotation_hz,
                expected_bearing,
                len,
                case.burst_start_frac,
                case.burst_width_frac,
                case.burst_amplitude,
            );
            let m = calc
                .process_buffer(&signal, &tick)
                .expect("impulsive perturbation should still produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();

            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
            assert!(
                // Measured max 0.55 deg post-Tier-3; bound carries headroom.
                (err - reference_err).abs() <= 3.0,
                "perturbation={} method={} ref_err={:.2} deg perturb_err={:.2} deg",
                label,
                method_name,
                reference_err,
                err
            );
        }
    }
}

#[test]
fn test_bearing_low_snr_plus_dc_offset_interaction() {
    let sample_rate = 48_000.0;
    let rotation_hz = 1_602.0;
    let expected_bearing = 110.0;
    let len = 4096usize;
    let samples_per_rotation = sample_rate / rotation_hz;

    // Perturbation: combined low-SNR + DC-offset interaction.
    let cases = [
        LowSnrDcCase {
            signal_gain: 1.0,
            noise_peak: 0.0,
            dc_offset: 0.0,
        },
        LowSnrDcCase {
            signal_gain: 0.60,
            noise_peak: 0.30,
            dc_offset: 0.10,
        },
        LowSnrDcCase {
            signal_gain: 0.50,
            noise_peak: 0.35,
            dc_offset: -0.10,
        },
        LowSnrDcCase {
            signal_gain: 0.45,
            noise_peak: 0.40,
            dc_offset: 0.20,
        },
        LowSnrDcCase {
            signal_gain: 0.40,
            noise_peak: 0.45,
            dc_offset: -0.20,
        },
    ];

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let doppler_config = DopplerConfig {
            expected_freq: rotation_hz,
            bandpass_low: 1500.0,
            bandpass_high: 1700.0,
            ..Default::default()
        };
        let agc_config = AgcConfig::default();
        let tick = make_north_tick(samples_per_rotation);

        let mut ref_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let ref_signal = make_signal_with_low_snr_and_dc(
            sample_rate,
            rotation_hz,
            expected_bearing,
            len,
            1.0,
            0.0,
            0.0,
        );
        let reference = ref_calc
            .process_buffer(&ref_signal, &tick)
            .expect("low-snr/dc reference should produce measurement");
        let reference_err = angular_error_deg(reference.raw_bearing, expected_bearing);

        for case in cases {
            let mut calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
            let signal = make_signal_with_low_snr_and_dc(
                sample_rate,
                rotation_hz,
                expected_bearing,
                len,
                case.signal_gain,
                case.noise_peak,
                case.dc_offset,
            );
            let m = calc
                .process_buffer(&signal, &tick)
                .expect("low-snr/dc perturbation should still produce a measurement");
            let err = angular_error_deg(m.raw_bearing, expected_bearing);
            let method_name = match method {
                Method::Correlation => "correlation",
                Method::ZeroCrossing => "zero_crossing",
            };
            let label = case.label();

            assert!(
                m.raw_bearing.is_finite()
                    && m.bearing_degrees.is_finite()
                    && m.confidence.is_finite(),
                "perturbation={} method={} should keep finite outputs",
                label,
                method_name
            );
            assert!(
                // Measured max 0.22 deg post-Tier-3; bound carries headroom.
                (err - reference_err).abs() <= 2.0,
                "perturbation={} method={} ref_err={:.2} deg perturb_err={:.2} deg",
                label,
                method_name,
                reference_err,
                err
            );
        }
    }
}

/// The timing trim means the same amount of time at any sample rate.
///
/// Expressed in samples it would not: half a sample is 6 degrees of bearing
/// at 48 kHz and 3 at 96, so a calibration made against live audio would be
/// wrong for a recording at another rate.
#[test]
fn test_timing_trim_is_sample_rate_independent() {
    use rotaryclub::config::{BearingMethod, RdfConfig, RotationFrequency};
    use rotaryclub::processing::RdfProcessor;
    use rotaryclub::simulation::generate_test_signal;

    let truth = 120.0f32;
    let rotation_hz = 1602.564f32;
    // Two thirds of a sample at 48 kHz, and a third of one at 96.
    let trim_us = 13.9f32;

    let mut shifts = Vec::new();
    for sample_rate in [48_000u32, 96_000] {
        let mut measured = Vec::new();
        for trim in [0.0f32, trim_us] {
            let mut config = RdfConfig::default();
            config.audio.sample_rate = sample_rate;
            config.apply_rotation(RotationFrequency::from_hz(rotation_hz));
            config.doppler.method = BearingMethod::Correlation;
            config.doppler.north_tick_timing_adjustment_us = trim;

            let signal = generate_test_signal(0.5, sample_rate, rotation_hz, truth);
            let mut processor = RdfProcessor::new(&config, false, true).unwrap();
            let bearings: Vec<f32> = processor
                .process_signal(&signal)
                .iter()
                .filter_map(|r| r.bearing.map(|b| b.bearing_degrees))
                .collect();
            assert!(bearings.len() > 5);

            let (mut x, mut y) = (0.0f32, 0.0f32);
            for bearing in &bearings[3..] {
                let radians = bearing.to_radians();
                x += radians.cos();
                y += radians.sin();
            }
            measured.push(y.atan2(x).to_degrees().rem_euclid(360.0));
        }
        shifts.push(((measured[1] - measured[0] + 540.0).rem_euclid(360.0)) - 180.0);
    }

    // 13.9 us is 2.2% of a 624 us rotation, so about 8 degrees at either rate.
    let expected = trim_us * 1e-6 * rotation_hz * 360.0;
    for (rate, shift) in [48_000, 96_000].iter().zip(&shifts) {
        assert!(
            (shift.abs() - expected).abs() <= 1.0,
            "at {rate} Hz the trim moved the bearing by {shift:.2} degrees, expected {expected:.2}"
        );
    }
    assert!(
        (shifts[0].abs() - shifts[1].abs()).abs() <= 0.5,
        "the same trim moved the bearing by {:.2} degrees at 48 kHz and {:.2} at 96 kHz",
        shifts[0],
        shifts[1]
    );
}

/// Bearing accuracy across rotation rates and sample rates.
///
/// Every other bearing test runs at one rotation rate and one sample rate, so
/// nothing covered `apply_rotation`, which retunes the tracking band, the
/// bandpass and the detector dead time together. Setting `expected_freq`
/// alone leaves the tracker hunting for a rate it cannot reach, which costs
/// tens of degrees and looks exactly like a bearing-path defect.
#[test]
fn test_bearing_accuracy_across_rotation_and_sample_rates() {
    use rotaryclub::config::{BearingMethod, RdfConfig, RotationFrequency};
    use rotaryclub::processing::RdfProcessor;
    use rotaryclub::simulation::generate_test_signal;

    let truth = 200.0f32;

    for sample_rate in [44_100u32, 48_000, 96_000] {
        for rotation_hz in [1450.0f32, 1550.0, 1602.564, 1650.0] {
            for method in [BearingMethod::Correlation, BearingMethod::ZeroCrossing] {
                let mut config = RdfConfig::default();
                config.audio.sample_rate = sample_rate;
                config.apply_rotation(RotationFrequency::from_hz(rotation_hz));
                config.doppler.method = method;

                let signal = generate_test_signal(0.5, sample_rate, rotation_hz, truth);
                let mut processor = RdfProcessor::new(&config, false, true).unwrap();
                let bearings: Vec<f32> = processor
                    .process_signal(&signal)
                    .iter()
                    .filter_map(|r| r.bearing.map(|b| b.bearing_degrees))
                    .collect();

                assert!(
                    bearings.len() > 5,
                    "{sample_rate} Hz, rotation {rotation_hz} Hz, {method:?}: only {} bearings",
                    bearings.len()
                );

                let (mut x, mut y) = (0.0f32, 0.0f32);
                for bearing in &bearings[3..] {
                    let radians = bearing.to_radians();
                    x += radians.cos();
                    y += radians.sin();
                }
                let mean = y.atan2(x).to_degrees().rem_euclid(360.0);
                let error = ((mean - truth + 540.0).rem_euclid(360.0)) - 180.0;

                assert!(
                    error.abs() <= 2.5,
                    "{sample_rate} Hz, rotation {rotation_hz} Hz, {method:?}: \
                     bearing {mean:.2} is {error:+.2} degrees from {truth}"
                );
            }
        }
    }
}

fn bearing_configs() -> Vec<RdfConfig> {
    let mut configs = Vec::new();
    for mode in [NorthTrackingMode::Dpll, NorthTrackingMode::Simple] {
        for method in [BearingMethod::Correlation, BearingMethod::ZeroCrossing] {
            let mut config = RdfConfig::default();
            config.north_tick.mode = mode;
            config.doppler.method = method;
            configs.push(config);
        }
    }
    configs
}

/// Mean of a run of bearings less the true one, keeping its sign.
fn mean_error(bearings: &[f32], truth: f32) -> f32 {
    angle_error(circular_mean_degrees(bearings).unwrap(), truth)
}

/// The performance gates bound the size of the error, which hides a constant
/// offset smaller than the usual scatter.
#[test]
fn test_bearings_have_no_constant_offset() {
    for config in bearing_configs() {
        let label = format!("{:?} {:?}", config.north_tick.mode, config.doppler.method);
        let errors: Vec<f32> = (0..8)
            .map(|i| {
                let truth = 10.0 + 45.0 * i as f32;
                let signal = generate_test_signal(
                    1.0,
                    config.audio.sample_rate,
                    config.doppler.expected_freq,
                    truth,
                );
                let bearings: Vec<f32> = RdfProcessor::new(&config, false, true)
                    .unwrap()
                    .process_signal(&signal)
                    .iter()
                    .filter_map(|r| r.bearing.map(|b| b.raw_bearing))
                    .collect();
                // The loop and the filters have settled by half way.
                mean_error(&bearings[bearings.len() / 2..], truth)
            })
            .collect();
        let offset = errors.iter().sum::<f32>() / errors.len() as f32;
        assert!(
            offset.abs() < 0.5,
            "{label}: {offset:+.2} from {errors:.2?}"
        );
    }
}

#[test]
fn test_bearings_are_right_after_a_gap_of_part_of_a_rotation() {
    const BEARING: f32 = 200.0;
    // 33.39 rotations, so a clock that misses the gap is 140 degrees out.
    const GAP_FRAMES: usize = 1000;

    for config in bearing_configs() {
        let label = format!("{:?} {:?}", config.north_tick.mode, config.doppler.method);
        let signal = generate_test_signal(
            2.0,
            config.audio.sample_rate,
            config.doppler.expected_freq,
            BEARING,
        );
        let gap_start = config.audio.sample_rate as usize;
        let (before, rest) = signal.split_at(gap_start * 2);
        let after = &rest[GAP_FRAMES * 2..];

        let mut processor = RdfProcessor::new(&config, false, true).unwrap();
        processor.process_audio(before);
        processor.advance_samples(GAP_FRAMES);
        // The filters start again after a gap.
        let settled = gap_start + GAP_FRAMES + 4 * config.audio.buffer_size;
        let bearings: Vec<f32> = processor
            .process_audio(after)
            .iter()
            .filter(|r| r.north_tick.sample_index >= settled as u64)
            .filter_map(|r| r.bearing.map(|b| b.raw_bearing))
            .collect();

        assert!(bearings.len() > 1000, "{label}: {}", bearings.len());
        let error = mean_error(&bearings, BEARING);
        assert!(error.abs() < 2.0, "{label}: {error:+.2}");
    }
}

/// A confidence configuration that cannot produce a meaningful score must be
/// rejected at construction, not discovered in the output.
///
/// Every one of these failed silently before. NaN slips past a `<= EPSILON`
/// guard because no comparison with NaN is true, so a NaN half point produced
/// a NaN confidence that the JSON formatter emitted as a bare `NaN` -- not
/// valid JSON, so it broke the consumer rather than the producer. A NaN
/// minimum signal strength disabled the validity gate for the same reason,
/// and one above full scale closed it permanently, so the zero-crossing
/// method emitted nothing at all with no diagnostic.
#[test]
fn test_confidence_config_guardrails() {
    let sample_rate = 48_000.0f32;

    type BadConfig = (&'static str, fn(&mut ConfidenceConfig), &'static str);
    let cases: [BadConfig; 5] = [
        (
            "half point at NaN",
            |c| c.half_confidence_deg = f32::NAN,
            "half_confidence_deg",
        ),
        (
            "half point at zero",
            |c| c.half_confidence_deg = 0.0,
            "half_confidence_deg",
        ),
        (
            "negative half point",
            |c| c.half_confidence_deg = -6.0,
            "half_confidence_deg",
        ),
        (
            "minimum evidence at NaN",
            |c| c.min_signal_evidence = f32::NAN,
            "min_signal_evidence",
        ),
        (
            "negative minimum evidence",
            |c| c.min_signal_evidence = -0.1,
            "min_signal_evidence",
        ),
    ];

    for (name, break_it, expected_fragment) in cases {
        let mut config = RdfConfig::default();
        break_it(&mut config.bearing.confidence);

        for method in [Method::Correlation, Method::ZeroCrossing] {
            let built = match method {
                Method::Correlation => CorrelationBearingCalculator::new(
                    &config.doppler,
                    &config.agc,
                    config.bearing.confidence,
                    sample_rate,
                    1,
                )
                .map(|_| ()),
                Method::ZeroCrossing => ZeroCrossingBearingCalculator::new(
                    &config.doppler,
                    &config.agc,
                    config.bearing.confidence,
                    sample_rate,
                    1,
                )
                .map(|_| ()),
            };

            match built {
                Ok(()) => panic!("{method:?} accepted a config with {name}"),
                Err(error) => {
                    let text = error.to_string();
                    assert!(
                        text.contains(expected_fragment),
                        "{method:?} rejected {name} but the message does not mention \
                         '{expected_fragment}': {text}"
                    );
                }
            }
        }
    }

    // And the defaults must survive their own guardrails.
    let config = RdfConfig::default();
    assert!(
        CorrelationBearingCalculator::new(
            &config.doppler,
            &config.agc,
            config.bearing.confidence,
            sample_rate,
            1,
        )
        .is_ok(),
        "default confidence config rejected"
    );
}

#[test]
fn test_signal_strength_and_signal_present_separate_hiss_from_tone() {
    // Both methods report the projection fraction now; the tone side is
    // asserted for both here, and the hiss side for correlation. The
    // zero-crossing hiss side has its own test below with the history of
    // why it changed.
    let sample_rate = 48_000.0;
    let rotation = 1602.564;
    let len = 8192;
    let doppler_config = DopplerConfig::default();
    let agc_config = AgcConfig::default();
    let tick = make_north_tick(sample_rate / rotation);

    let tone = make_signal(sample_rate, rotation, 45.0, len);
    let hiss: Vec<f32> = (0..len)
        .map(|i| 0.3 * deterministic_noise_at(i, 7))
        .collect();

    for method in [Method::Correlation, Method::ZeroCrossing] {
        let mut tone_calc = new_calculator(method, &doppler_config, &agc_config, sample_rate);
        let on_tone = tone_calc
            .process_buffer(&tone, &tick)
            .expect("tone should yield a measurement");
        assert!(
            on_tone.signal_present,
            "{method:?}: tone read signal_strength {:.3}, below its floor",
            on_tone.metrics.signal_strength
        );
    }

    let mut hiss_calc = new_calculator(
        Method::Correlation,
        &doppler_config,
        &agc_config,
        sample_rate,
    );
    if let Some(on_hiss) = hiss_calc.process_buffer(&hiss, &tick) {
        assert!(
            !on_hiss.signal_present,
            "correlation: hiss read signal_strength {:.3}, above its floor",
            on_hiss.metrics.signal_strength
        );
    }
}

// The review measured the old crossing-density separation at 0.203 (hiss)
// against 0.991 (tone) -- through the 127-tap bandpass, whose -10.6 dB
// stopband leaked enough broadband noise to keep hiss's crossing density
// high. The realized 1023-tap filter turned hiss into narrowband noise
// whose crossing density matched the tone's (0.910 measured), so density
// was replaced by the tick-locked projection fraction both methods now
// report, behind a shared absolute in-band power gate. Hiss measures 0.000
// against 0.95 or better for a tone under broadband noise at twice its
// amplitude, across buffer sizes 128 to 8192 and twelve seeds.
#[test]
fn test_zero_crossing_signal_strength_separates_hiss() {
    let sample_rate = 48_000.0;
    let rotation = 1602.564;
    let len = 8192;
    let doppler_config = DopplerConfig::default();
    let agc_config = AgcConfig::default();
    let tick = make_north_tick(sample_rate / rotation);
    let hiss: Vec<f32> = (0..len)
        .map(|i| 0.3 * deterministic_noise_at(i, 7))
        .collect();

    let mut calc = new_calculator(
        Method::ZeroCrossing,
        &doppler_config,
        &agc_config,
        sample_rate,
    );
    if let Some(on_hiss) = calc.process_buffer(&hiss, &tick) {
        assert!(
            !on_hiss.signal_present,
            "zero_crossing: hiss read signal_strength {:.3}, above the floor",
            on_hiss.metrics.signal_strength
        );
    }
}

/// The verdict must not depend on how loud the receiver is, nor on how the
/// hiss is spread over the band.
#[test]
fn test_signal_present_ignores_volume() {
    let config = RdfConfig::default();
    let rate = config.audio.sample_rate;
    let block = config.audio.buffer_size;
    let clean = generate_test_signal(6.0, rate, config.doppler.expected_freq, 77.0);
    let peak = clean
        .iter()
        .step_by(2)
        .fold(0.0f32, |max, sample| max.max(sample.abs()));

    let present = |method, tone: f32, hiss: f32, lowpass: f32| {
        let mut config = config.clone();
        config.doppler.method = method;
        let mut filtered = 0.0f32;
        let signal: Vec<f32> = clean
            .chunks(2)
            .enumerate()
            .flat_map(|(i, frame)| {
                filtered = lowpass * filtered
                    + (1.0 - lowpass * lowpass).sqrt() * deterministic_noise_at(i, 11);
                [frame[0] / peak * tone + hiss * filtered, frame[1]]
            })
            .collect();
        let mut blocks = std::collections::BTreeMap::new();
        for result in RdfProcessor::new(&config, false, true)
            .expect("processor")
            .process_signal(&signal)
        {
            let sample = result.north_tick.sample_index as usize;
            if let Some(bearing) = result.bearing.filter(|_| sample > rate as usize) {
                blocks.insert(sample / block, bearing.signal_present);
            }
        }
        assert!(blocks.len() > 200, "got {} blocks", blocks.len());
        blocks.values().filter(|present| **present).count() as f32 / blocks.len() as f32
    };

    for method in [BearingMethod::Correlation, BearingMethod::ZeroCrossing] {
        for (tone, hiss) in [(0.02, 0.0), (0.02, 0.02), (0.1, 0.3)] {
            let fraction = present(method, tone, hiss, 0.0);
            assert!(
                fraction > 0.97,
                "{method:?}: tone {tone} in hiss {hiss} present in {fraction} of blocks"
            );
        }
        for (hiss, lowpass) in [(0.02, 0.0), (0.5, 0.0), (0.3, 0.8)] {
            let fraction = present(method, 0.0, hiss, lowpass);
            assert!(
                fraction < 0.08,
                "{method:?}: hiss {hiss}, lowpass {lowpass}, present in {fraction} of blocks"
            );
        }
    }
}

/// Each rate must start, as some used to hang the filter design, and measure
/// as well as the rest.
#[test]
fn test_bearings_hold_across_sample_rates() {
    const BEARING: f32 = 200.0;
    let check = |sample_rate: u32, method: BearingMethod| {
        let mut config = RdfConfig::default();
        config.audio.set_sample_rate(sample_rate);
        config.doppler.method = method;
        let signal = generate_impaired_signal(
            1.5,
            sample_rate,
            config.doppler.expected_freq,
            |_| BEARING,
            SignalImpairment::at_passband_ratio(0.8),
        );
        let errors: Vec<f32> = RdfProcessor::new(&config, false, true)
            .expect("processor")
            .process_signal(&signal)
            .iter()
            .filter(|result| result.north_tick.sample_index > u64::from(sample_rate) / 2)
            .filter_map(|result| result.bearing)
            .map(|bearing| angle_error(bearing.raw_bearing, BEARING))
            .collect();
        assert!(errors.len() > 1000, "{sample_rate} Hz: {}", errors.len());
        let rms = (errors.iter().map(|e| e * e).sum::<f32>() / errors.len() as f32).sqrt();
        assert!(
            rms < 20.0,
            "{method:?} at {sample_rate} Hz: rms error {rms}"
        );
    };
    std::thread::scope(|scope| {
        for sample_rate in [12_000, 16_000, 22_050, 32_000, 44_100, 96_000, 192_000] {
            for method in [BearingMethod::Correlation, BearingMethod::ZeroCrossing] {
                scope.spawn(move || check(sample_rate, method));
            }
        }
    });
}

#[test]
fn test_sample_rate_too_low_is_refused() {
    let mut config = RdfConfig::default();
    config.audio.set_sample_rate(11_025);
    let error = RdfProcessor::new(&config, false, true)
        .err()
        .expect("11025 Hz accepted")
        .to_string();
    assert!(error.contains("11025 Hz"), "{error}");
}
