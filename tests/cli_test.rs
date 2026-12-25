use std::path::Path;
use std::process::{Command, Stdio};

use rotaryclub::config::RdfConfig;
use rotaryclub::simulation::{angle_error, generate_test_signal};

#[test]
fn test_closed_output_pipe_ends_the_run_cleanly() {
    let recording =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("data/doppler-test-2023-04-10-ft-70d.wav");
    let dump =
        std::env::temp_dir().join(format!("rotaryclub_closed_pipe_{}.wav", std::process::id()));

    for format in ["text", "csv"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
            .args(["--format", format, "-i"])
            .arg(&recording)
            .arg("--dump-audio")
            .arg(&dump)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        let dump_is_readable = hound::WavReader::open(&dump).is_ok();
        std::fs::remove_file(&dump).ok();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{format}: {stderr}");
        assert!(!stderr.contains("panicked"), "{format}: {stderr}");
        // CSV fails on its header, before any audio is dumped.
        if format == "text" {
            assert!(dump_is_readable, "dump was not finalized");
        }
    }
}

const BEARING: f32 = 100.0;
const SECONDS: f32 = 2.0;

fn test_signal(sample_rate: u32) -> Vec<f32> {
    let rotation = RdfConfig::default().doppler.expected_freq;
    generate_test_signal(SECONDS, sample_rate, rotation, BEARING)
}

/// Run the program on a recording and check the bearings it prints, and that
/// their times span the recording.
fn assert_bearing(name: &str, samples: &[f32], sample_rate: u32, args: &[&str], expected: f32) {
    let recording =
        std::env::temp_dir().join(format!("rotaryclub_{name}_{}.wav", std::process::id()));
    rotaryclub::save_wav(recording.to_str().unwrap(), samples, sample_rate).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .args(["--format", "csv", "-i"])
        .arg(&recording)
        .args(args)
        .output()
        .unwrap();
    std::fs::remove_file(&recording).ok();
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let csv = String::from_utf8(output.stdout).unwrap();
    let column = |index: usize| -> Vec<f32> {
        csv.lines()
            .skip(1)
            .map(|line| line.split(',').nth(index).unwrap().parse().unwrap())
            .collect()
    };
    let last = *column(0).last().unwrap();
    assert!((last - SECONDS).abs() < 0.05, "{name}: ends at {last} s");
    for (label, index) in [("bearing", 1), ("raw", 2)] {
        // The first two cover the tracker and the filters settling.
        for bearing in column(index).into_iter().skip(2) {
            assert!(
                angle_error(bearing, expected).abs() < 5.0,
                "{name}: {label} {bearing}, expected {expected}"
            );
        }
    }
}

#[test]
fn test_north_offset_is_added_to_bearings() {
    let signal = test_signal(48_000);
    assert_bearing("offset_none", &signal, 48_000, &[], 100.0);
    assert_bearing(
        "offset_plus",
        &signal,
        48_000,
        &["--north-offset", "30"],
        130.0,
    );
    assert_bearing(
        "offset_minus",
        &signal,
        48_000,
        &["--north-offset", "-30"],
        70.0,
    );
}

#[test]
fn test_swap_channels_reads_a_swapped_recording() {
    let mut signal = test_signal(48_000);
    for frame in signal.as_chunks_mut::<2>().0 {
        frame.swap(0, 1);
    }
    assert_bearing("swapped", &signal, 48_000, &["--swap-channels"], BEARING);
}

#[test]
fn test_upside_down_north_pulses() {
    let mut signal = test_signal(48_000);
    for [_, north] in signal.as_chunks_mut::<2>().0 {
        *north = -*north;
    }
    assert_bearing("inverted", &signal, 48_000, &["--invert-north"], BEARING);

    let path = std::env::temp_dir().join(format!("rotaryclub_down_{}.wav", std::process::id()));
    rotaryclub::save_wav(path.to_str().unwrap(), &signal, 48_000).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .arg("-i")
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(log.contains("--invert-north"), "{log}");
    assert!(!log.contains("too quiet"), "{log}");
}

#[test]
fn test_recording_is_processed_at_its_own_sample_rate() {
    assert_bearing("44100", &test_signal(44_100), 44_100, &[], BEARING);
}

#[test]
fn test_output_rate_is_kept_when_rotations_do_not_divide_it() {
    let path = std::env::temp_dir().join(format!("rotaryclub_rate_{}.wav", std::process::id()));
    rotaryclub::save_wav(path.to_str().unwrap(), &test_signal(48_000), 48_000).unwrap();
    // Rotations come at about 1602 Hz, so lines cannot be evenly spaced.
    let output = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .args(["--format", "csv", "--output-rate", "1000", "-i"])
        .arg(&path)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    let lines = output.stdout.iter().filter(|&&b| b == b'\n').count() as f32 - 1.0;
    let rate = lines / SECONDS;
    assert!((950.0..=1001.0).contains(&rate), "{rate} lines a second");
}

#[test]
fn test_closed_error_output_does_not_stop_the_run() {
    let path = std::env::temp_dir().join(format!("rotaryclub_err_{}.wav", std::process::id()));
    rotaryclub::save_wav(path.to_str().unwrap(), &test_signal(48_000), 48_000).unwrap();
    let (reader, closed) = std::io::pipe().unwrap();
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .arg("-i")
        .arg(&path)
        .stderr(closed)
        .output()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(output.status.success(), "{}", output.status);
    assert!(!output.stdout.is_empty());
}
