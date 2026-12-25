//! The north channel AGC: does it rescue a weak receiver without inventing
//! detections on a silent one?
//!
//! Pulse amplitude varies by nearly four across the two radios in `data/`,
//! 0.21 to 0.78, against a configured expectation of 0.8, and the doppler AGC
//! does not reach this channel. Below about 1.6 times the threshold the
//! detector falls off a cliff, so a quiet receiver is not a graceful
//! degradation, it is a loss of every other pulse and then all of them.

use rotaryclub::config::{NorthTrackingMode, RdfConfig};
use rotaryclub::rdf::{NorthReferenceTracker, NorthTracker};
use rotaryclub::simulation::noise_at;

const PULSE_HALF_WIDTH: i64 = 12;

/// Band-limited pulses at the true rotation epochs.
fn build(num_samples: usize, period: f64, amplitude: f32) -> (Vec<f32>, Vec<f64>) {
    let mut signal = vec![0.0f32; num_samples];
    let mut epochs = Vec::new();
    let mut k = 0i64;
    loop {
        let epoch = 100.0 + k as f64 * period;
        if epoch >= num_samples as f64 - PULSE_HALF_WIDTH as f64 {
            break;
        }
        epochs.push(epoch);
        k += 1;
        let center = epoch.round() as i64;
        for n in (center - PULSE_HALF_WIDTH)..=(center + PULSE_HALF_WIDTH) {
            if n < 0 || n as usize >= num_samples {
                continue;
            }
            let x = n as f64 - epoch;
            let value = if x.abs() < f64::EPSILON {
                1.0
            } else {
                let px = std::f64::consts::PI * x;
                let w = px / PULSE_HALF_WIDTH as f64;
                (px.sin() / px) * (w.sin() / w)
            };
            signal[n as usize] += amplitude * value as f32;
        }
    }
    (signal, epochs)
}

fn detection_rate(config: &RdfConfig, amplitude: f32) -> f64 {
    noisy_detection_rate(config, amplitude, 0.0)
}

fn noisy_detection_rate(config: &RdfConfig, amplitude: f32, noise: f32) -> f64 {
    let sample_rate = config.audio.sample_rate as f32;
    let period = sample_rate as f64 / config.doppler.expected_freq as f64;
    let (mut signal, epochs) = build((sample_rate * 3.0) as usize, period, amplitude);
    for (i, sample) in signal.iter_mut().enumerate() {
        *sample += noise * noise_at(i, 0xFEED);
    }

    let mut tracker =
        NorthReferenceTracker::new(&config.north_tick, sample_rate).expect("tracker config");
    let mut ticks = Vec::new();
    for chunk in signal.chunks(512) {
        for tick in tracker.process_buffer(chunk) {
            ticks.push(tick.sample_index as f64 + tick.fractional_sample_offset as f64);
        }
    }

    // Count epochs that got a tick, over the second half of the run so the
    // gain has settled.
    let start = epochs.len() / 2;
    let mut matched = 0usize;
    for epoch in &epochs[start..] {
        if ticks.iter().any(|t| (t - epoch).abs() < 3.0) {
            matched += 1;
        }
    }
    matched as f64 / (epochs.len() - start).max(1) as f64
}

#[test]
fn test_agc_rescues_a_weak_receiver() {
    // Both sides state what they are rather than inheriting it. An earlier
    // version of this took the default for the "off" case, so flipping that
    // default silently turned this into a comparison of the AGC with itself.
    let mut off = RdfConfig::default();
    off.north_tick.mode = NorthTrackingMode::Dpll;
    off.north_tick.agc.enabled = false;
    let mut on = off.clone();
    on.north_tick.agc.enabled = true;

    // Comfortably above the cliff either way.
    for amplitude in [0.8f32, 0.5] {
        assert!(
            detection_rate(&off, amplitude) > 0.98,
            "a healthy pulse of {amplitude} should detect without help"
        );
        assert!(
            detection_rate(&on, amplitude) > 0.98,
            "and must not be broken by turning the AGC on"
        );
    }

    // Below the cliff. The detection threshold is absolute, and the amplitude
    // at which detection collapses tracks it at about 1.6 times, so a receiver
    // delivering a fifth of the expected pulse is past it.
    let weak = 0.15f32;
    let without = detection_rate(&off, weak);
    let with = detection_rate(&on, weak);
    assert!(
        without < 0.5,
        "a pulse of {weak} should defeat the fixed-gain detector, got {without:.3}"
    );
    assert!(
        with > 0.95,
        "the AGC should recover it: {with:.3} against {without:.3} without"
    );
}

/// The gain must find a pulse that stands clear of the noise at any level,
/// including one that a few times in a hundred clears the threshold unaided.
#[test]
fn test_agc_starts_on_a_noisy_quiet_pulse() {
    let config = RdfConfig::default();
    for amplitude in [0.05f32, 0.1, 0.2, 0.25, 0.3] {
        let rate = noisy_detection_rate(&config, amplitude, amplitude / 5.0);
        assert!(rate > 0.95, "a pulse of {amplitude} detected {rate:.3}");
    }
}

/// Clicks in a quiet channel are not a pulse train.
#[test]
fn test_agc_holds_gain_on_clicks() {
    let config = RdfConfig::default();
    let sample_rate = config.audio.sample_rate as f32;
    let mut signal = vec![0.0f32; (sample_rate * 3.0) as usize];
    for (i, sample) in signal.iter_mut().enumerate() {
        *sample = noise_at(i, 0xFEED) * 0.01;
        if i % 700 == 0 {
            *sample += 0.1;
        }
    }
    let mut tracker =
        NorthReferenceTracker::new(&config.north_tick, sample_rate).expect("tracker config");
    let ticks: usize = signal
        .chunks(512)
        .map(|chunk| tracker.process_buffer(chunk).len())
        .sum();
    assert_eq!(ticks, 0);
}

#[test]
fn test_agc_holds_gain_on_a_silent_channel() {
    let mut config = RdfConfig::default();
    config.north_tick.agc.enabled = true;
    let sample_rate = config.audio.sample_rate as f32;

    // Noise only, well below the threshold, and no pulses at all. A peak
    // tracker that adapts on anything will raise gain until this crosses the
    // threshold and then detect it.
    let mut signal = vec![0.0f32; (sample_rate * 3.0) as usize];
    for (i, sample) in signal.iter_mut().enumerate() {
        *sample = noise_at(i, 0xFEED) * 0.02;
    }

    let mut tracker =
        NorthReferenceTracker::new(&config.north_tick, sample_rate).expect("tracker config");
    let mut ticks = 0usize;
    for chunk in signal.chunks(512) {
        ticks += tracker.process_buffer(chunk).len();
    }

    assert_eq!(
        ticks, 0,
        "the AGC must not raise gain until the noise floor becomes detections"
    );
}

/// A frozen gain must be able to recover when the level genuinely changes.
///
/// Freezing after the first few hundred pulses is what keeps the gain from
/// being dragged around by a noisy channel, but taken absolutely it means a
/// receiver swapped, or a volume nudged, leaves the gain wrong for good and
/// detection falls away with nothing to say why. A long silence is the
/// evidence that what it converged to has stopped working, and the only thing
/// that lets it move again -- detections arriving cannot.
#[test]
fn test_a_frozen_gain_recovers_after_the_channel_goes_quiet() {
    let mut config = RdfConfig::default();
    config.north_tick.mode = NorthTrackingMode::Dpll;
    config.north_tick.agc.enabled = true;

    let sample_rate = config.audio.sample_rate as f32;
    let period = sample_rate as f64 / config.doppler.expected_freq as f64;

    // Strong pulses long enough to converge and freeze, then two seconds of
    // silence, then pulses at a level the frozen gain cannot detect.
    let strong_len = (sample_rate * 1.0) as usize;
    let silence_len = (sample_rate * 2.0) as usize;
    let weak_len = (sample_rate * 2.0) as usize;

    let (strong, _) = build(strong_len, period, 0.8);
    let silence = vec![0.0f32; silence_len];
    let (weak, weak_epochs) = build(weak_len, period, 0.05);

    let mut tracker =
        NorthReferenceTracker::new(&config.north_tick, sample_rate).expect("tracker config");
    for chunk in strong.chunks(512) {
        let _ = tracker.process_buffer(chunk);
    }
    for chunk in silence.chunks(512) {
        let _ = tracker.process_buffer(chunk);
    }

    let mut ticks = Vec::new();
    for chunk in weak.chunks(512) {
        for tick in tracker.process_buffer(chunk) {
            ticks.push(tick.sample_index as f64 + tick.fractional_sample_offset as f64);
        }
    }

    // Score the last half, by which point it has had time to re-converge.
    let base = (strong_len + silence_len) as f64;
    let start = weak_epochs.len() / 2;
    let mut matched = 0usize;
    for epoch in &weak_epochs[start..] {
        let want = epoch + base;
        if ticks.iter().any(|t| (t - want).abs() < 3.0) {
            matched += 1;
        }
    }
    let recovered = matched as f64 / (weak_epochs.len() - start).max(1) as f64;

    assert!(
        recovered > 0.9,
        "after the channel went quiet the gain should be free to follow the \
         new level, recovering the weak pulses: got {recovered:.3}"
    );
}
