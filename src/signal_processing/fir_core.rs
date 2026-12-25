/// Core FIR filter implementation shared by bandpass and highpass filters
///
/// Contains the delay line, tap coefficients, and convolution logic.
/// Individual filter types (bandpass, highpass) wrap this and provide
/// their own coefficient design via Parks-McClellan.
pub struct FirFilterCore {
    taps: Vec<f64>,
    /// The taps from last to first, the order the delay line runs in.
    reversed_taps: Vec<f64>,
    /// Two copies of the last `taps.len()` samples, end to end, so that one
    /// unbroken slice always holds them from oldest to newest.
    delay_line: Vec<f64>,
    pos: usize,
}

/// Sums are kept in this many parts, which lets the compiler use vector
/// instructions: it may not reorder a single floating-point sum.
const LANES: usize = 8;

fn dot(a: &[f64], b: &[f64]) -> f64 {
    let (a_chunks, a_rest) = a.as_chunks::<LANES>();
    let (b_chunks, b_rest) = b.as_chunks::<LANES>();
    let mut sums = [0.0f64; LANES];
    for (a, b) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..LANES {
            sums[lane] += a[lane] * b[lane];
        }
    }
    let rest: f64 = a_rest.iter().zip(b_rest).map(|(a, b)| a * b).sum();
    sums.iter().sum::<f64>() + rest
}

impl FirFilterCore {
    /// Create a new FIR filter core with the given tap coefficients
    pub fn new(taps: Vec<f64>) -> Self {
        Self {
            delay_line: vec![0.0; taps.len() * 2],
            reversed_taps: taps.iter().rev().copied().collect(),
            taps,
            pos: 0,
        }
    }

    /// Discard the delay line.
    ///
    /// After a gap in the sample stream the retained history belongs to audio
    /// that no longer adjoins what follows, so convolving the two together
    /// produces an output corresponding to no real signal. Starting from
    /// zeros still costs a settling transient the length of the filter, but a
    /// predictable one.
    pub fn reset(&mut self) {
        self.delay_line.fill(0.0);
        self.pos = 0;
    }

    /// Process a single sample through the filter
    pub fn process(&mut self, sample: f32) -> f32 {
        let n = self.taps.len();
        self.delay_line[self.pos] = sample as f64;
        self.delay_line[self.pos + n] = sample as f64;
        self.pos += 1;
        let output = dot(
            &self.reversed_taps,
            &self.delay_line[self.pos..self.pos + n],
        );
        if self.pos == n {
            self.pos = 0;
        }
        output as f32
    }

    /// Process an entire buffer of samples in-place
    pub fn process_buffer(&mut self, buffer: &mut [f32]) {
        for sample in buffer.iter_mut() {
            *sample = self.process(*sample);
        }
    }

    /// Get the number of taps (filter length)
    pub fn num_taps(&self) -> usize {
        self.taps.len()
    }

    /// Get the group delay in samples (half the filter length for linear phase)
    pub fn group_delay_samples(&self) -> usize {
        (self.taps.len() - 1) / 2
    }

    /// Get access to the tap coefficients
    pub fn taps(&self) -> &[f64] {
        &self.taps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_is_the_convolution_with_the_taps() {
        // Lopsided taps, so that running them backwards would show.
        let taps: Vec<f64> = (0..21).map(|i| 1.0 / (i as f64 + 1.0)).collect();
        let input: Vec<f32> = (0..100).map(|i| ((i * 37) % 11) as f32 - 5.0).collect();
        let mut filter = FirFilterCore::new(taps.clone());

        for pass in 0..2 {
            for (n, &sample) in input.iter().enumerate() {
                let expected: f64 = taps
                    .iter()
                    .zip(input[..=n].iter().rev())
                    .map(|(tap, &x)| tap * x as f64)
                    .sum();
                let output = filter.process(sample);
                assert!(
                    (output as f64 - expected).abs() < 1e-5,
                    "pass {pass}, sample {n}: {output}, expected {expected}"
                );
            }
            filter.reset();
        }
    }
}
