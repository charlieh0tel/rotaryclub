use rotaryclub::audio::WavFileSource;
use rotaryclub::config::RdfConfig;
use std::env;

const SECONDS: usize = 5;

/// How far the largest step of a typical rotation stands above the average
/// step. North pulses come once a rotation, so theirs is large, while a tone
/// or noise gives 2 to 4. Steps rather than levels, so an offset or hum does
/// not count.
fn prominence(channel: &[f32], rotation: usize) -> f32 {
    let steps: Vec<f32> = channel.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
    let mut peaks: Vec<f32> = steps
        .chunks_exact(rotation)
        .map(|steps| steps.iter().copied().fold(0.0, f32::max))
        .collect();
    peaks.sort_by(f32::total_cmp);
    let mean = steps.iter().sum::<f32>() / steps.len().max(1) as f32;
    match peaks.get(peaks.len() / 2) {
        Some(peak) if mean > 0.0 => peak / mean,
        _ => 0.0,
    }
}

fn describe(name: &str, channel: &[f32], prominence: f32) {
    let peak = channel.iter().fold(0.0f32, |a, x| a.max(x.abs()));
    let rms = (channel.iter().map(|x| x * x).sum::<f32>() / channel.len().max(1) as f32).sqrt();
    println!("{name}: RMS {rms:.4}, peak {peak:.4}, pulse prominence {prominence:.1}");
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let [_, filename] = args.as_slice() else {
        eprintln!("Usage: {} <wav_file>", args[0]);
        std::process::exit(1);
    };

    let (samples, sample_rate) = WavFileSource::read_all(filename)?;
    let (left, right): (Vec<f32>, Vec<f32>) = samples
        .as_chunks::<2>()
        .0
        .iter()
        .take(sample_rate as usize * SECONDS)
        .map(|&[left, right]| (left, right))
        .unzip();
    println!(
        "First {:.1} s of {filename} at {sample_rate} Hz",
        left.len() as f32 / sample_rate as f32
    );
    let rotation = (sample_rate as f32 / RdfConfig::default().doppler.expected_freq).ceil();
    let left_pulses = prominence(&left, rotation as usize);
    let right_pulses = prominence(&right, rotation as usize);
    describe("Left", &left, left_pulses);
    describe("Right", &right, right_pulses);

    if right_pulses > 1.5 * left_pulses {
        println!("North pulses are on the right, as rotaryclub expects.");
    } else if left_pulses > 1.5 * right_pulses {
        println!("North pulses are on the left: run rotaryclub with --swap-channels.");
    } else {
        println!("Neither channel stands out as the north pulses.");
    }
    Ok(())
}
