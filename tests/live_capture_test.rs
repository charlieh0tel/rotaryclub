#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use rotaryclub::config::RdfConfig;
use rotaryclub::simulation::{angle_error, circular_mean_degrees, generate_test_signal};

const DEADLINE: Duration = Duration::from_secs(60);

/// A default ALSA device that captures whatever is written to a pipe, and
/// waits while the pipe is empty.
struct PipeDevice {
    dir: PathBuf,
    alsa_config: PathBuf,
    /// Also open for reading, so that an empty pipe blocks the device instead
    /// of reporting the end.
    pipe: File,
}

impl PipeDevice {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rotaryclub_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audio");
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let alsa_config = dir.join("asound.conf");
        std::fs::write(
            &alsa_config,
            format!(
                "pcm.silence {{ type null }}\n\
                 pcm.!default {{ type file slave.pcm silence file /dev/null infile \"{0}\" format raw }}\n\
                 pcm.radio_unplugged {{ type hw card 31 hint {{ show on description Radio }} }}\n\
                 pcm.integers {{ type linear slave {{ pcm silence format S32_LE }} }}\n\
                 pcm.radio_integer {{\n\
                     type file slave.pcm integers file /dev/null infile \"{0}\" format raw\n\
                     hint {{ show on description Radio }}\n\
                 }}\n",
                path.display()
            ),
        )
        .unwrap();
        let pipe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        Self {
            dir,
            alsa_config,
            pipe,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rotaryclub"));
        command.env("ALSA_CONFIG_PATH", &self.alsa_config);
        command
    }

    fn play(&mut self, samples: &[f32]) {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
        self.pipe.write_all(&bytes).unwrap();
    }

    /// Closing the stream waits for ALSA, which may still be reading the
    /// pipe, so the pipe has to close before the program can exit.
    fn unplug(self) -> PathBuf {
        self.dir
    }
}

fn catches_sigint(pid: u32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << 1) != 0)
}

fn wait_until(child: &mut Child, mut done: impl FnMut(&Child) -> bool) -> bool {
    let start = Instant::now();
    while !done(child) {
        if child.try_wait().unwrap().is_some() || start.elapsed() > DEADLINE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn interrupt(child: &Child) {
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
}

#[test]
fn test_ctrl_c_stops_capture_from_a_silent_device() {
    let device = PipeDevice::new("silent");
    let mut child = device
        .command()
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (line_tx, lines) = mpsc::channel();
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let reader = std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            let _ = line_tx.send(line);
        }
    });

    let ready = wait_until(&mut child, |child| catches_sigint(child.id()));
    if ready {
        interrupt(&child);
    }

    let mut log = Vec::new();
    let mut interrupted = false;
    while let Ok(line) = lines.recv_timeout(Duration::from_secs(10)) {
        interrupted |= line.starts_with("Interrupted");
        log.push(line);
        if interrupted {
            break;
        }
    }

    let dir = device.unplug();
    if !interrupted {
        child.kill().ok();
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let log = log.join("\n");
    assert!(ready, "capture did not start:\n{log}");
    assert!(interrupted, "Ctrl-C was ignored:\n{log}");
    assert!(status.success(), "{status}:\n{log}");
}

/// Two devices share a description, and the first cannot be opened.
#[test]
fn test_device_choice() {
    let config = RdfConfig::default();
    let block = config.audio.buffer_size * 2;
    let mut device = PipeDevice::new("choice");
    // Devices are listed only with the system's definitions loaded.
    let alsa_config = format!("/usr/share/alsa/alsa.conf:{}", device.alsa_config.display());
    let command = |args: &[&str]| {
        let mut command = device.command();
        command.env("ALSA_CONFIG_PATH", &alsa_config).args(args);
        command
    };

    let listed = command(&["--list-devices"]).output().unwrap();
    let refused = command(&["--device", "radio_unplugged"]).output().unwrap();

    let dump = device.dir.join("dump.wav");
    let stderr = device.dir.join("stderr");
    let mut child = command(&["--device", "radio", "--dump-audio"])
        .arg(&dump)
        .stdout(Stdio::null())
        .stderr(File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let audio: Vec<f32> = (0..block * 2)
        .map(|i| i as f32 / (block * 2) as f32 - 0.5)
        .collect();
    let mut captured = wait_until(&mut child, |child| catches_sigint(child.id()));
    if captured {
        let samples = audio.iter().map(|s| (s * 2f32.powi(31)) as i32);
        // The silence pushes the audio through the dump's buffer.
        let silence = std::iter::repeat_n(0, block * 2);
        let bytes: Vec<u8> = samples.chain(silence).flat_map(i32::to_ne_bytes).collect();
        device.pipe.write_all(&bytes).unwrap();
        captured = wait_until(&mut child, |_| {
            std::fs::metadata(&dump).is_ok_and(|m| m.len() as usize > audio.len() * 4 + 1024)
        });
    }
    if captured {
        interrupt(&child);
        wait_until(&mut child, |_| {
            std::fs::read_to_string(&stderr).is_ok_and(|log| log.contains("Interrupted"))
        });
    } else {
        child.kill().ok();
    }
    let dir = device.unplug();
    child.wait().unwrap();
    let log = std::fs::read_to_string(&stderr).unwrap();
    let dumped = captured.then(|| read_wav(&dump));
    std::fs::remove_dir_all(&dir).unwrap();

    let listed = String::from_utf8(listed.stdout).unwrap();
    for name in ["radio_unplugged", "radio_integer"] {
        assert!(listed.contains(&format!("{name}  (Radio)")), "{listed}");
    }
    assert!(!refused.status.success());
    let refusal = String::from_utf8(refused.stderr).unwrap();
    assert!(
        refusal.contains("No usable input device matching 'radio_unplugged'"),
        "{refusal}"
    );
    assert!(dumped.expect(&log).starts_with(&audio), "{log}");
}

fn read_wav(path: &Path) -> Vec<f32> {
    hound::WavReader::open(path)
        .unwrap()
        .into_samples::<f32>()
        .map(Result::unwrap)
        .collect()
}

fn times(csv: &str) -> Vec<&str> {
    csv.lines()
        .skip(1)
        .map(|line| line.split_once(',').unwrap().0)
        .collect()
}

/// The CSV records without their first column, the time.
fn untimed_records(csv: &str) -> Vec<&str> {
    csv.lines()
        .skip(1)
        .map(|line| line.split_once(',').unwrap().1)
        .collect()
}

#[test]
fn test_live_capture_matches_the_same_audio_from_a_file() {
    const BEARING: f32 = 120.0;
    // Enough to keep the device busy, and too few to fill the pipe or the
    // program's capture queue, however slowly it runs.
    const BLOCKS_IN_FLIGHT: usize = 4;

    let config = RdfConfig::default();
    // The device pads a short read, so it must be fed whole blocks.
    let block = config.audio.buffer_size * 2;
    let mut audio = generate_test_signal(
        2.0,
        config.audio.sample_rate,
        config.doppler.expected_freq,
        BEARING,
    );
    audio.truncate(audio.len() / block * block);

    let mut device = PipeDevice::new("live");
    let started = Timestamp::now();
    let dump = device.dir.join("dump.wav");
    let stdout = device.dir.join("stdout");
    let stderr = device.dir.join("stderr");
    let mut child = device
        .command()
        .args(["--output-rate", "10", "--format", "csv", "--dump-audio"])
        .arg(&dump)
        .stdout(File::create(&stdout).unwrap())
        .stderr(File::create(&stderr).unwrap())
        .spawn()
        .unwrap();

    let dumped_blocks =
        || std::fs::metadata(&dump).map_or(0, |m| m.len() as usize / (block * size_of::<f32>()));
    let mut captured = wait_until(&mut child, |child| catches_sigint(child.id()));
    // The silence pushes the last of the audio through the dump's buffer.
    let silence = vec![0.0; block * BLOCKS_IN_FLIGHT];
    for (i, samples) in audio.chunks(block).chain(silence.chunks(block)).enumerate() {
        captured = captured && wait_until(&mut child, |_| dumped_blocks() + BLOCKS_IN_FLIGHT > i);
        if !captured {
            break;
        }
        device.play(samples);
    }
    captured = captured && wait_until(&mut child, |_| dumped_blocks() * block >= audio.len());

    if captured {
        interrupt(&child);
        // Unplugged any sooner, the device would run on with silence.
        wait_until(&mut child, |_| {
            std::fs::read_to_string(&stderr).is_ok_and(|log| log.contains("Interrupted"))
        });
    } else {
        child.kill().ok();
    }
    let ended = Timestamp::now();
    let dir = device.unplug();
    let status = child.wait().unwrap();
    let log = std::fs::read_to_string(&stderr).unwrap();
    assert!(captured, "capture stalled:\n{log}");
    assert!(status.success(), "{status}:\n{log}");

    assert!(
        read_wav(&dump).starts_with(&audio),
        "captured audio differs from what the device played:\n{log}"
    );

    let from_file = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .args(["--output-rate", "10", "--format", "csv", "-i"])
        .arg(&dump)
        .output()
        .unwrap();
    let from_file = String::from_utf8(from_file.stdout).unwrap();
    let live = std::fs::read_to_string(&stdout).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(untimed_records(&live), untimed_records(&from_file));

    let captured_at: Vec<Timestamp> = times(&live).iter().map(|ts| ts.parse().unwrap()).collect();
    // Played faster than it would be captured, so a time can miss the block's
    // arrival by up to the block's length.
    let block_length = SignedDuration::from_millis(22);
    let (earliest, latest) = (started - block_length, ended + block_length);
    assert!(
        captured_at
            .iter()
            .all(|at| (earliest..=latest).contains(at)),
        "{captured_at:?} not all within {earliest} to {latest}"
    );

    let from_start: Vec<f64> = times(&from_file)
        .iter()
        .map(|ts| ts.parse().unwrap())
        .collect();
    let rotation = 1.0 / config.doppler.expected_freq as f64;
    // The last record is the final tick, reported whatever the interval.
    for pair in from_start[..from_start.len() - 1].windows(2) {
        let late = pair[1] - pair[0] - 0.1;
        assert!((-0.001..=2.0 * rotation).contains(&late), "{from_start:?}");
    }

    let bearings: Vec<f32> = untimed_records(&live)
        .iter()
        .map(|record| record.split(',').next().unwrap().parse().unwrap())
        .collect();
    assert!(bearings.len() >= 15, "only {} bearings", bearings.len());
    let mean = circular_mean_degrees(&bearings).unwrap();
    assert!(
        angle_error(mean, BEARING).abs() < 2.0,
        "mean bearing {mean}, expected {BEARING}"
    );
}

/// Audio is lost here on purpose: with nobody reading the output the program
/// stops taking audio, and capture drops what its queue cannot hold.
#[test]
fn test_lost_audio_does_not_shift_what_follows() {
    // About six seconds. Filling the output pipe and the queue takes a third
    // of it.
    const STALLED_BLOCKS: usize = 300;

    let config = RdfConfig::default();
    let block = config.audio.buffer_size * 2;
    let mut audio = generate_test_signal(
        1.0,
        config.audio.sample_rate,
        config.doppler.expected_freq,
        120.0,
    );
    audio.truncate(audio.len() / block * block);
    let mut blocks = audio.chunks(block).cycle();

    let mut device = PipeDevice::new("gap");
    let dump = device.dir.join("dump.wav");
    let stderr = device.dir.join("stderr");
    let mut child = device
        .command()
        .args(["--output-rate", "10000", "--format", "csv", "--dump-audio"])
        .arg(&dump)
        .stdout(Stdio::piped())
        .stderr(File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();

    let log = || std::fs::read_to_string(&stderr).unwrap();
    let dump_len = || std::fs::metadata(&dump).map_or(0, |m| m.len());
    let mut captured = wait_until(&mut child, |child| catches_sigint(child.id()));
    let mut played = 0;
    captured = captured
        && wait_until(&mut child, |_| {
            device.play(blocks.next().unwrap());
            played += 1;
            played == STALLED_BLOCKS
        });

    let reader = std::thread::spawn(move || {
        let mut csv = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut csv).unwrap();
        csv
    });
    captured = captured
        && wait_until(&mut child, |_| {
            device.play(blocks.next().unwrap());
            log().contains("Audio capture lost")
        });
    // The dump is written ahead of processing, so more of it means that audio
    // from after the gap has been processed.
    let enough = dump_len() + (8 * block * size_of::<f32>()) as u64;
    captured = captured
        && wait_until(&mut child, |_| {
            device.play(blocks.next().unwrap());
            dump_len() >= enough
        });

    if captured {
        interrupt(&child);
        wait_until(&mut child, |_| log().contains("Interrupted"));
    } else {
        child.kill().ok();
    }
    let log = log();
    let dir = device.unplug();
    let status = child.wait().unwrap();
    let csv = reader.join().unwrap();
    let dumped = captured.then(|| read_wav(&dump));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(captured, "capture stalled:\n{log}");
    assert!(status.success(), "{status}:\n{log}");

    let lost: usize = log
        .lines()
        .filter_map(|line| line.split_once("Audio capture lost ")?.1.split(' ').next())
        .map(|frames| frames.parse::<usize>().unwrap())
        .sum();
    let silent = dumped
        .unwrap()
        .chunks(2)
        .filter(|frame| *frame == [0.0, 0.0])
        .count();
    assert!(lost > 0, "{log}");
    assert_eq!(silent, lost, "silent frames in the dump:\n{log}");

    // Audio plays faster than it would be captured, so a block's last tick
    // can be timed later than the next block's first.
    let slack = SignedDuration::from_millis(100);
    let mut latest = Timestamp::MIN;
    for time in times(&csv) {
        let at: Timestamp = time.parse().unwrap();
        assert!(
            latest <= at + slack,
            "{at} was reported after {latest}:\n{log}"
        );
        latest = latest.max(at);
    }
}
