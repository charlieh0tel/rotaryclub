use rotaryclub::config::RdfConfig;
use rotaryclub::save_wav;
use rotaryclub::simulation::generate_test_signal;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = RdfConfig::default();
    let sample_rate = config.audio.sample_rate;

    for bearing in (0..360).step_by(45) {
        let filename = format!("test_bearing_{bearing:03}.wav");
        let signal = generate_test_signal(
            5.0,
            sample_rate,
            config.doppler.expected_freq,
            bearing as f32,
        );
        save_wav(&filename, &signal, sample_rate)?;
        println!("Wrote {filename} (bearing {bearing} degrees)");
    }

    println!("Try one with: rotaryclub -i <filename>");
    Ok(())
}
