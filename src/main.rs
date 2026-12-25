use clap::Parser;
use rolling_stats::Stats;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod output;

use output::{BearingOutput, Formatter, OutputFormat, OutputTime, create_formatter};
use rotaryclub::audio::{AudioSource, DeviceSource, WavFileSource, list_input_devices};
use rotaryclub::config::{
    BearingMethod, ChannelRole, NorthPulseEstimator, NorthTrackingMode, RdfConfig,
    RotationFrequency,
};
use rotaryclub::processing::RdfProcessor;
use rotaryclub::stats::CircularStats;

#[derive(Parser, Debug)]
#[command(name = "rotaryclub")]
#[command(about = "Pseudo Doppler Radio Direction Finding", long_about = None)]
struct Args {
    /// Bearing calculation method
    #[arg(short = 'm', long, value_enum, default_value = "correlation")]
    method: BearingMethod,

    /// North tick tracking mode
    #[arg(short = 'n', long, value_enum, default_value = "dpll")]
    north_mode: NorthTrackingMode,

    /// North pulse sub-sample estimator
    #[arg(long, value_enum, default_value = "energy-centroid")]
    north_estimator: NorthPulseEstimator,

    /// Rotation frequency (e.g., "1602", "1602hz", "624us")
    #[arg(long)]
    rotation: Option<RotationFrequency>,

    /// Swap left/right channels
    #[arg(short = 's', long)]
    swap_channels: bool,

    /// Output rate in Hz
    #[arg(short = 'r', long, default_value = "10.0", value_parser = rotaryclub::cli::parse_output_rate)]
    output_rate: f32,

    /// North reference offset in degrees (added to all bearings)
    #[arg(short = 'o', long, default_value = "0.0", value_parser = rotaryclub::cli::parse_north_offset,
          allow_negative_numbers = true)]
    north_offset: f32,

    /// Increase output verbosity (-v for info, -vv for debug, -vvv for trace)
    #[arg(short = 'v', long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Output format
    #[arg(short = 'f', long, value_enum, default_value = "text")]
    format: OutputFormat,

    /// Input WAV file (default: live device capture)
    #[arg(short = 'i', long)]
    input: Option<PathBuf>,

    /// Remove DC offset from audio
    #[arg(long)]
    remove_dc: bool,

    /// Dump audio to WAV file (stereo: left=doppler, right=north_tick)
    #[arg(long)]
    dump_audio: Option<PathBuf>,

    /// Turn the north pulses over, if they arrive upside down
    #[arg(long)]
    invert_north: bool,

    /// North tick input gain in dB (default: 0)
    #[arg(long, default_value = "0")]
    north_tick_gain: f32,

    /// Select input device: a name from --list-devices, or part of a name or
    /// description, taking the first match that works
    #[arg(long)]
    device: Option<String>,

    /// List available input devices and exit
    #[arg(long)]
    list_devices: bool,
}

/// Print a message for the person watching. Unlike `eprintln!`, does not panic
/// when standard error is closed, as in `rotaryclub 2>&1 | head`.
macro_rules! status {
    ($($message:tt)*) => {
        let _ = writeln!(std::io::stderr(), $($message)*);
    };
}

/// Print a line of output, returning false once nothing is reading it, as
/// when piped into `head`.
fn print_line(line: &str) -> std::io::Result<bool> {
    match writeln!(std::io::stdout(), "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if args.list_devices {
        let devices = list_input_devices()?;
        if devices.is_empty() {
            status!("No input devices found.");
        } else {
            for name in &devices {
                if !print_line(name)? {
                    break;
                }
            }
        }
        return Ok(());
    }

    // Configure logging based on verbosity
    let log_level = match args.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(log_level)).init();

    // Apply CLI arguments to config
    let mut config = RdfConfig::default();
    config.doppler.method = args.method;
    config.north_tick.mode = args.north_mode;
    config.north_tick.estimator = args.north_estimator;
    config.bearing.output_rate_hz = args.output_rate;
    config.bearing.north_offset_degrees = args.north_offset;

    if let Some(rotation) = args.rotation {
        config.apply_rotation(rotation);
    }

    config.north_tick.gain_db = args.north_tick_gain;
    config.audio.invert_north = args.invert_north;

    if args.swap_channels {
        config.audio.doppler_channel = ChannelRole::Right;
        config.audio.north_tick_channel = ChannelRole::Left;
    }

    // The dump writer truncates its path on creation, so pointing it at the
    // input would destroy the recording being read -- the reader is already
    // open, and the data is gone before the first buffer arrives. Compared by
    // identity rather than by string, so a symlink or a relative spelling of
    // the same file is caught too.
    if let (Some(input), Some(dump)) = (&args.input, &args.dump_audio)
        && rotaryclub::cli::same_file(input, dump)
    {
        anyhow::bail!(
            "--dump-audio points at the input file {}; writing would destroy it",
            input.display()
        );
    }

    // Validate the whole configuration before any input is opened. The
    // real processor is built later against the source's actual sample
    // rate; this early pass costs one throwaway construction and stops a
    // config error from lighting the microphone first -- the stream used to
    // start capturing and then die on the same error moments later.
    rotaryclub::RdfProcessor::new(&config, args.remove_dc, true).map(drop)?;

    let interrupted = Arc::new(AtomicBool::new(false));

    let (source, is_file_input): (Box<dyn AudioSource>, bool) = match &args.input {
        Some(path) => {
            status!("Loading WAV file: {}", path.display());
            let chunk_size = config.audio.buffer_size * 2;
            (Box::new(WavFileSource::new(path, chunk_size)?), true)
        }
        None => {
            status!("Starting audio capture...");
            let mut device = DeviceSource::new(&config.audio, args.device.as_deref())?;
            // Without this, Ctrl-C would wait for audio that a silent device
            // may never deliver.
            device.set_shutdown_flag(Arc::clone(&interrupted));
            (Box::new(device), false)
        }
    };

    // The DSP chain (filters, DPLL bounds, period scaling) is built from the
    // configured rate, so it must match the source's actual rate.
    config.audio.set_sample_rate(source.sample_rate());

    status!("=== Rotary Club - Pseudo Doppler RDF ===");
    status!("Sample rate: {} Hz", config.audio.sample_rate);
    status!(
        "Nominal rotation: {} Hz (actual tracked by DPLL)",
        config.doppler.expected_freq
    );
    status!(
        "Doppler bandpass: {}-{} Hz",
        config.doppler.bandpass_low,
        config.doppler.bandpass_high
    );
    status!(
        "North tick threshold: {} of the expected pulse",
        config.north_tick.resolved_threshold_fraction()
    );
    status!("North tick tracking: {:?}", config.north_tick.mode);
    status!("Bearing method: {:?}", config.doppler.method);
    status!("Output rate: {} Hz", config.bearing.output_rate_hz);
    status!(
        "Channel assignment: Doppler={:?}, North tick={:?}",
        config.audio.doppler_channel,
        config.audio.north_tick_channel
    );
    status!();

    status!("Processing...");

    let formatter = create_formatter(args.format, args.verbose >= 1);
    if let Some(header) = formatter.header()
        && !print_line(header)?
    {
        return Ok(());
    }

    let stats = run_processing_loop(
        source,
        config,
        formatter,
        is_file_input,
        args.remove_dc,
        args.dump_audio.as_deref(),
        interrupted,
    )?;

    if args.input.is_some()
        && let Some(bearing) = stats.bearing_stats.summary()
    {
        status!();
        status!("Bearing statistics:");
        status!("  Measurements: {}", bearing.count);
        status!("  Mean: {:.1}°", bearing.mean);
        status!("  Std dev: {:.1}°", bearing.std_dev);
        status!("  Min: {:.1}°", bearing.min);
        status!("  Max: {:.1}°", bearing.max);
        status!("  Range: {:.1}°", bearing.range);
    }

    if args.input.is_some() && stats.rotation_stats.count > 0 {
        status!();
        status!("Rotation statistics:");
        status!("  Measurements: {}", stats.rotation_stats.count);
        status!("  Mean: {:.1} Hz", stats.rotation_stats.mean);
        status!("  Std dev: {:.3} Hz", stats.rotation_stats.std_dev);
        status!("  Min: {:.1} Hz", stats.rotation_stats.min);
        status!("  Max: {:.1} Hz", stats.rotation_stats.max);
        status!(
            "  Range: {:.3} Hz",
            stats.rotation_stats.max - stats.rotation_stats.min
        );
    }

    Ok(())
}

/// Where a buffer falls in the stream, and when it was captured if that is
/// known.
#[derive(Clone, Copy, Default)]
struct BufferTime {
    first_frame: u64,
    captured_at: Option<jiff::Timestamp>,
}

impl BufferTime {
    fn at_tick(&self, tick: &rotaryclub::rdf::NorthTick, sample_rate: u32) -> OutputTime {
        let frame = tick.sample_index as f64 + tick.fractional_sample_offset as f64;
        let rate = sample_rate as f64;
        self.captured_at
            .and_then(|at| {
                // Negative for a tick held over from the buffer before.
                let offset = (frame - self.first_frame as f64) / rate;
                at.checked_add(jiff::SignedDuration::try_from_secs_f64(offset).ok()?)
                    .ok()
            })
            .map_or(
                OutputTime::FromStart((frame / rate).max(0.0)),
                OutputTime::Clock,
            )
    }
}

struct ProcessingStats {
    bearing_stats: CircularStats,
    rotation_stats: Stats<f32>,
}

fn run_processing_loop(
    mut source: Box<dyn AudioSource>,
    config: RdfConfig,
    formatter: Box<dyn Formatter>,
    is_file_input: bool,
    remove_dc: bool,
    dump_audio: Option<&std::path::Path>,
    interrupted: Arc<AtomicBool>,
) -> anyhow::Result<ProcessingStats> {
    let mut processor = RdfProcessor::new(&config, remove_dc, true)?;

    // Output throttling runs in signal time (sample frames), not wall
    // clock: on live capture the two agree, and on file input a wall clock
    // would let a faster-than-real-time decode emit every rotation's tick
    // regardless of the configured rate.
    let output_interval_frames =
        config.audio.sample_rate as f64 / config.bearing.output_rate_hz as f64;
    let mut next_output_frame: f64 = 0.0;

    let mut bearing_stats = CircularStats::new();
    let mut rotation_stats: Stats<f32> = Stats::new();

    // North-tick staleness tracking in signal time (sample frames), so it
    // also works for faster-than-real-time file input.
    let warning_interval_frames =
        (config.bearing.north_tick_warning_timeout_secs * config.audio.sample_rate as f32) as u64;
    let mut frames_processed: u64 = 0;
    let mut last_tick_frame: u64 = 0;
    let mut next_warning_frame = warning_interval_frames;

    // Streams raw audio to disk for --dump-audio (use analyze_wav for
    // filtered output); long recordings must not accumulate in memory.
    let mut dump_writer = dump_audio
        .map(|path| rotaryclub::WavStreamWriter::create(path, config.audio.sample_rate))
        .transpose()?;

    // Emit a bearing line for one tick, honoring the output-rate throttle
    // unless forced (used for the terminal end-of-stream tick). Returns false
    // once nothing is reading the output.
    let emit_tick = |result: &rotaryclub::processing::TickResult,
                     buffer_time: BufferTime,
                     phase_error_variance: Option<f32>,
                     bearing_stats: &mut CircularStats,
                     next_output_frame: &mut f64,
                     force: bool|
     -> std::io::Result<bool> {
        if let Some(ref bearing) = result.bearing {
            let adjusted_bearing =
                (bearing.bearing_degrees + config.bearing.north_offset_degrees).rem_euclid(360.0);
            // Only for file input, where the summary is printed at the
            // end. Live mode ran this Vec unbounded -- about 864,000
            // entries a day at the default rate -- for a summary nothing
            // ever read. Fed before the throttle so the summary covers
            // every tick, not just the emitted lines.
            if is_file_input {
                bearing_stats.update(adjusted_bearing);
            }
            if !force && (result.north_tick.sample_index as f64) < *next_output_frame {
                return Ok(true);
            }
            let adjusted_raw =
                (bearing.raw_bearing + config.bearing.north_offset_degrees).rem_euclid(360.0);
            let output = BearingOutput {
                time: buffer_time.at_tick(&result.north_tick, config.audio.sample_rate),
                bearing: adjusted_bearing,
                raw: adjusted_raw,
                confidence: bearing.confidence,
                snr_db: bearing.metrics.snr_db,
                bearing_uncertainty_deg: bearing.metrics.bearing_uncertainty_deg,
                signal_strength: bearing.metrics.signal_strength,
                signal_present: bearing.signal_present,
                tone_peak: bearing.metrics.tone_peak,
                resultant_length: bearing.metrics.resultant_length,
                lock_quality: result.north_tick.lock_quality,
                phase_error_variance,
            };
            // Empty means the formatter has no honest encoding for this
            // record (KN5R with a non-finite bearing); print nothing rather
            // than a blank line in a fixed-width stream.
            let line = formatter.format(&output);
            if !line.is_empty() && !print_line(&line)? {
                return Ok(false);
            }
            // Counted from when this line was due, not from the tick that
            // happened to follow, or every interval would round up to a whole
            // number of rotations. After a gap, start afresh.
            let frame = result.north_tick.sample_index as f64;
            if frame - *next_output_frame < output_interval_frames {
                *next_output_frame += output_interval_frames;
            } else {
                *next_output_frame = frame + output_interval_frames;
            }
        }
        Ok(true)
    };

    // Ctrl-C requests a clean exit from the loop rather than killing the
    // process: the default SIGINT termination skipped the dump writer's
    // finalize, leaving buffered samples unwritten and the WAV header's
    // size fields stale.
    {
        let interrupted = Arc::clone(&interrupted);
        let _ = ctrlc::set_handler(move || interrupted.store(true, Ordering::SeqCst));
    }

    let mut buffer_time = BufferTime::default();
    let mut next_frame: u64 = 0;

    'stream: while let Some(audio_data) = source.next_buffer()? {
        if interrupted.load(Ordering::SeqCst) {
            break;
        }
        let dropped_frames = source.take_dropped_frames();
        processor.advance_samples(dropped_frames);
        buffer_time = BufferTime {
            first_frame: next_frame + dropped_frames as u64,
            captured_at: source.captured_at().and_then(|at| at.try_into().ok()),
        };
        next_frame = buffer_time.first_frame + (audio_data.len() / 2) as u64;

        if let Some(writer) = dump_writer.as_mut() {
            writer.write_silence(dropped_frames)?;
            writer.write_samples(&audio_data)?;
        }

        let tick_results = processor.process_audio(&audio_data);

        if let Some(freq) = processor.rotation_frequency()
            && !tick_results.is_empty()
        {
            log::debug!("Rotation detected: {:.1} Hz", freq);
            rotation_stats.update(freq);
        }

        let phase_error_variance = processor.phase_error_variance();
        for result in &tick_results {
            if !emit_tick(
                result,
                buffer_time,
                phase_error_variance,
                &mut bearing_stats,
                &mut next_output_frame,
                false,
            )? {
                break 'stream;
            }
        }

        // Warn on a missing north reference — both before first acquisition
        // and when the reference disappears mid-run.
        frames_processed += (audio_data.len() / 2) as u64;
        if !tick_results.is_empty() {
            last_tick_frame = frames_processed;
            next_warning_frame = frames_processed + warning_interval_frames;
        } else if frames_processed >= next_warning_frame {
            let silent_secs =
                (frames_processed - last_tick_frame) as f32 / config.audio.sample_rate as f32;
            if processor.last_north_tick().is_none() {
                log::warn!(
                    "Waiting for north tick... ({:.1} s without one)",
                    silent_secs
                );
            } else {
                log::warn!(
                    "No north tick for {:.1} s - check the north reference signal",
                    silent_secs
                );
            }
            next_warning_frame = frames_processed + warning_interval_frames;
        }
    }

    if interrupted.load(Ordering::SeqCst) {
        status!("Interrupted; finalizing...");
    }

    // Whatever was still short of a block, and the last tick, whose search
    // window was still pending.
    let final_ticks = processor.finish();
    if let Some(freq) = processor.rotation_frequency()
        && !final_ticks.is_empty()
    {
        rotation_stats.update(freq);
    }
    let phase_error_variance = processor.phase_error_variance();
    for (i, result) in final_ticks.iter().enumerate() {
        emit_tick(
            result,
            buffer_time,
            phase_error_variance,
            &mut bearing_stats,
            &mut next_output_frame,
            i + 1 == final_ticks.len(),
        )?;
    }

    if let Some(writer) = dump_writer {
        status!("Wrote {} sample frames of audio dump", writer.len() / 2);
        writer.finalize()?;
    }

    Ok(ProcessingStats {
        bearing_stats,
        rotation_stats,
    })
}
