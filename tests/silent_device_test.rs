#![cfg(target_os = "linux")]

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

fn catches_sigint(pid: u32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << 1) != 0)
}

/// The default ALSA device here reads from a pipe that nothing writes to, so
/// it opens like any other device and then never delivers audio.
#[test]
fn test_ctrl_c_stops_capture_from_a_silent_device() {
    let dir = std::env::temp_dir().join(format!("rotaryclub_silent_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pipe = dir.join("audio");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let alsa_config = dir.join("asound.conf");
    std::fs::write(
        &alsa_config,
        format!(
            "pcm.silence {{ type null }}\n\
             pcm.!default {{ type file slave.pcm silence file /dev/null infile \"{}\" format raw }}\n",
            pipe.display()
        ),
    )
    .unwrap();
    // Held open for writing so that reads block instead of reporting the end.
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rotaryclub"))
        .env("ALSA_CONFIG_PATH", &alsa_config)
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

    let start = Instant::now();
    while !catches_sigint(child.id())
        && child.try_wait().unwrap().is_none()
        && start.elapsed() < DEADLINE
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ready = catches_sigint(child.id());
    if ready {
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap();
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

    // Closing the stream waits for ALSA, which is still reading the pipe.
    drop(writer);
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
