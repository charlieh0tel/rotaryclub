mod csv;
mod json;
mod kn5r;
mod text;

use jiff::Timestamp;

pub use self::csv::CsvFormatter;
pub use self::json::JsonFormatter;
pub use self::kn5r::Kn5rFormatter;
pub use self::text::TextFormatter;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Kn5r,
    Json,
    Csv,
}

pub struct BearingOutput {
    pub time: OutputTime,
    pub bearing: f32,
    pub raw: f32,
    pub confidence: f32,
    pub snr_db: f32,
    /// One-sigma bearing uncertainty in degrees, or None where it could not
    /// be estimated.
    pub bearing_uncertainty_deg: Option<f32>,
    pub signal_strength: f32,
    /// Whether the pipeline judged a signal to be present, by the threshold
    /// for the method in use. Reported rather than enforced: everything else
    /// in this struct is filled in either way.
    pub signal_present: bool,
    /// Largest positive sample of the filtered Doppler signal, in full-scale
    /// units. Unscaled: the KN5R sentence wants thousandths and does that
    /// conversion itself.
    pub tone_peak: f32,
    /// Mean resultant length of the Doppler phase, 0 to 1. Whether the looks
    /// agreed with each other, which is neither how strong they were nor how
    /// uncertain the answer is. Unscaled, as above.
    pub resultant_length: f32,
    pub lock_quality: Option<f32>,
    pub phase_error_variance: Option<f32>,
}

pub trait Formatter: Send {
    fn format(&self, output: &BearingOutput) -> String;

    fn header(&self) -> Option<&'static str> {
        None
    }
}

pub fn create_formatter(format: OutputFormat, verbose: bool) -> Box<dyn Formatter> {
    match format {
        OutputFormat::Text => Box::new(TextFormatter::new(verbose)),
        OutputFormat::Kn5r => Box::new(Kn5rFormatter),
        OutputFormat::Json => Box::new(JsonFormatter),
        OutputFormat::Csv => Box::new(CsvFormatter),
    }
}

/// When the north tick a bearing was measured against was captured.
#[derive(Debug, Clone, Copy)]
pub enum OutputTime {
    /// Seconds from the start of a recording.
    FromStart(f64),
    /// Time of day, for live audio.
    Clock(Timestamp),
}

impl OutputTime {
    fn millis(self) -> u64 {
        match self {
            Self::FromStart(secs) => (secs * 1000.0).round() as u64,
            Self::Clock(at) => at.as_millisecond() as u64,
        }
    }
}

impl std::fmt::Display for OutputTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FromStart(secs) => write!(f, "{secs:.4}"),
            Self::Clock(at) => write!(f, "{}", at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ")),
        }
    }
}

#[cfg(test)]
mod time_tests {
    use super::non_finite_tests::bad_output;
    use super::*;

    fn output_at(time: OutputTime) -> BearingOutput {
        BearingOutput {
            time,
            bearing: 90.0,
            ..bad_output()
        }
    }

    #[test]
    fn recordings_are_timed_from_their_start() {
        let output = output_at(OutputTime::FromStart(61.25));
        assert!(CsvFormatter.format(&output).starts_with("61.2500,90.0,"));
        assert!(
            JsonFormatter
                .format(&output)
                .starts_with(r#"{"ts":61.2500,"bearing":90.0,"#)
        );
        assert!(Kn5rFormatter.format(&output).ends_with("000000000061250"));
    }

    #[test]
    fn live_audio_is_timed_by_the_clock() {
        let output = output_at(OutputTime::Clock(
            Timestamp::from_millisecond(1_663_117_493_011).unwrap(),
        ));
        assert!(
            CsvFormatter
                .format(&output)
                .starts_with("2022-09-14T01:04:53.011Z,90.0,")
        );
        assert!(
            JsonFormatter
                .format(&output)
                .starts_with(r#"{"ts":"2022-09-14T01:04:53.011Z","bearing":90.0,"#)
        );
        assert!(Kn5rFormatter.format(&output).ends_with("001663117493011"));
    }
}

#[cfg(test)]
mod non_finite_tests {
    use super::*;

    pub(super) fn bad_output() -> BearingOutput {
        BearingOutput {
            time: OutputTime::FromStart(0.0),
            bearing: f32::NAN,
            raw: f32::INFINITY,
            confidence: f32::NAN,
            snr_db: f32::NEG_INFINITY,
            bearing_uncertainty_deg: Some(f32::NAN),
            signal_strength: f32::NAN,
            signal_present: false,
            resultant_length: f32::NAN,
            tone_peak: f32::NAN,
            lock_quality: Some(f32::NAN),
            phase_error_variance: Some(f32::NAN),
        }
    }

    /// The wire stays valid whatever upstream delivers. The audio sources
    /// zero non-finite samples, but the formatters must not depend on that:
    /// a bare NaN token is not JSON, and the KN5R saturating cast renders a
    /// nonexistent bearing as a clean-looking 0000 due north.
    #[test]
    fn json_stays_valid_on_non_finite_values() {
        let line = JsonFormatter.format(&bad_output());
        assert!(!line.contains("NaN") && !line.contains("inf"), "{line}");
        // Every non-finite numeric must have become null.
        assert!(line.contains(r#""bearing":null"#), "{line}");
        assert!(line.contains(r#""lock_quality":null"#), "{line}");
    }

    #[test]
    fn csv_leaves_non_finite_cells_empty() {
        let line = CsvFormatter.format(&bad_output());
        assert!(!line.contains("NaN") && !line.contains("inf"), "{line}");
        // ts, then bearing/raw/confidence/snr empty: ",,,,"
        assert!(line.contains(",,,,"), "{line}");
    }

    #[test]
    fn kn5r_refuses_a_nonexistent_bearing() {
        assert_eq!(Kn5rFormatter.format(&bad_output()), "");
    }

    #[test]
    fn kn5r_sentence_is_fixed_width_for_finite_input() {
        let mut ok = bad_output();
        ok.bearing = 123.4;
        ok.resultant_length = 0.5;
        ok.tone_peak = 0.25;
        let line = Kn5rFormatter.format(&ok);
        assert_eq!(line.len(), 26, "{line}");
        assert!(line.starts_with("C1234"));
    }
}
