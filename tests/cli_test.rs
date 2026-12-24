use std::path::Path;
use std::process::{Command, Stdio};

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
