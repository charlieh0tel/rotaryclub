use std::collections::VecDeque;

/// Keeps the weight of an implausibly certain block finite.
const MIN_UNCERTAINTY_DEG: f32 = 1e-3;

/// The bearing one block of audio gave and its one-sigma uncertainty, both in
/// degrees.
#[derive(Debug, Clone, Copy)]
struct Look {
    bearing: f32,
    uncertainty: f32,
}

/// Averages the bearings of recent blocks, each weighted by the inverse of its
/// variance as a measure of the bearing now: its own, plus what the bearing
/// may have drifted since.
///
/// So a strong signal follows its newest block, a weak one uses the whole
/// window, and a faded block leaves the answer to those before it.
pub struct BearingSmoother {
    /// The newest block last. None is a block that gave no bearing or no
    /// uncertainty, or a block's worth of lost audio.
    blocks: VecDeque<Option<Look>>,
    window: usize,
}

impl BearingSmoother {
    pub fn new(window: usize) -> Self {
        Self {
            blocks: VecDeque::new(),
            window,
        }
    }

    /// Age every look by some blocks, dropping those that leave the window.
    pub fn advance(&mut self, blocks: usize) {
        for _ in 0..blocks.min(self.window) {
            if self.blocks.len() == self.window {
                self.blocks.pop_front();
            }
            self.blocks.push_back(None);
        }
    }

    /// Set the newest block's bearing, replacing any earlier one: every tick
    /// in a block is measured over the same audio. `drift_variance` is what
    /// the bearing is taken to wander per block, in degrees squared.
    ///
    /// Returns the smoothed bearing and its uncertainty. The blocks' own share
    /// of that is their weighted average, so averaging never claims to beat
    /// its best block. The rest is the drift over the age of the blocks used.
    pub fn update(
        &mut self,
        bearing: f32,
        uncertainty: Option<f32>,
        drift_variance: f32,
    ) -> (f32, Option<f32>) {
        if self.blocks.is_empty() {
            self.advance(1);
        }
        if let Some(newest) = self.blocks.back_mut() {
            *newest = uncertainty
                .filter(|u| u.is_finite() && *u > 0.0)
                .map(|uncertainty| Look {
                    bearing,
                    uncertainty,
                });
        }

        let (mut cos_sum, mut sin_sum) = (0.0f32, 0.0f32);
        let mut weights = 0.0f32;
        let mut noise = 0.0f32;
        let mut drift = 0.0f32;
        for (age, look) in (0..self.blocks.len()).rev().zip(&self.blocks) {
            // Drift between two blocks displaces every look before it alike.
            drift += drift_variance * weights * weights;
            let Some(look) = look else { continue };
            let own = look.uncertainty.max(MIN_UNCERTAINTY_DEG);
            let weight = 1.0 / (own * own + drift_variance * age as f32);
            let (sin, cos) = look.bearing.to_radians().sin_cos();
            cos_sum += weight * cos;
            sin_sum += weight * sin;
            weights += weight;
            noise += weight * look.uncertainty;
        }
        if weights <= 0.0 {
            return (bearing, None);
        }
        (
            sin_sum.atan2(cos_sum).to_degrees().rem_euclid(360.0),
            Some(noise.hypot(drift.sqrt()) / weights),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(
        smoother: &mut BearingSmoother,
        bearing: f32,
        uncertainty: Option<f32>,
    ) -> (f32, Option<f32>) {
        smoother.advance(1);
        smoother.update(bearing, uncertainty, 0.0)
    }

    #[test]
    fn test_ticks_in_a_block_share_one_look() {
        let mut smoother = BearingSmoother::new(3);
        feed(&mut smoother, 10.0, Some(5.0));
        smoother.update(20.0, Some(5.0), 0.0);
        let (bearing, _) = smoother.update(30.0, Some(5.0), 0.0);
        assert!((bearing - 30.0).abs() < 0.01, "got {bearing}");

        let (bearing, _) = feed(&mut smoother, 90.0, Some(5.0));
        assert!((bearing - 60.0).abs() < 0.01, "got {bearing}");
    }

    #[test]
    fn test_weak_block_moves_the_bearing_less() {
        let mut smoother = BearingSmoother::new(2);
        feed(&mut smoother, 100.0, Some(3.0));
        let (bearing, _) = feed(&mut smoother, 140.0, Some(30.0));
        assert!((100.2..101.0).contains(&bearing), "got {bearing}");
    }

    #[test]
    fn test_averaging_never_claims_to_beat_one_block() {
        let mut smoother = BearingSmoother::new(4);
        for _ in 0..4 {
            let (_, uncertainty) = feed(&mut smoother, 50.0, Some(3.0));
            assert!((uncertainty.unwrap() - 3.0).abs() < 1e-4);
        }
    }

    #[test]
    fn test_weak_blocks_raise_the_uncertainty() {
        let mut smoother = BearingSmoother::new(4);
        let mut previous = feed(&mut smoother, 50.0, Some(3.0)).1.unwrap();
        for _ in 0..3 {
            let uncertainty = feed(&mut smoother, 50.0, Some(30.0)).1.unwrap();
            assert!(
                uncertainty > previous && uncertainty < 30.0,
                "{uncertainty} after {previous}"
            );
            previous = uncertainty;
        }
    }

    #[test]
    fn test_drift_discounts_old_blocks_only_when_they_add_little() {
        // The weight left on the window's older blocks, each reading 1 degree
        // against the newest at 0.
        let lean_on_old = |uncertainty: f32, drift_variance: f32| {
            let mut smoother = BearingSmoother::new(5);
            for _ in 0..4 {
                smoother.advance(1);
                smoother.update(1.0, Some(uncertainty), drift_variance);
            }
            smoother.advance(1);
            smoother.update(0.0, Some(uncertainty), drift_variance).0
        };
        assert!((lean_on_old(1.0, 0.0) - 0.8).abs() < 0.01);
        assert!((lean_on_old(1.0, 3.0) - 0.363).abs() < 0.01);
        assert!((lean_on_old(9.0, 3.0) - 0.786).abs() < 0.01);
    }

    #[test]
    fn test_uncertainty_covers_drift_over_the_blocks_used() {
        // Equal weights would leave a lag variance of 0.25 of one drift step.
        let mut smoother = BearingSmoother::new(2);
        smoother.update(50.0, Some(100.0), 4.0);
        smoother.advance(1);
        let stated = smoother.update(50.0, Some(100.0), 4.0).1.unwrap();
        assert!((stated * stated - (1e4 + 1.0)).abs() < 0.1, "got {stated}");

        // A block lost to a fade leaves only an older one to answer.
        let mut smoother = BearingSmoother::new(3);
        smoother.update(50.0, Some(3.0), 8.0);
        smoother.advance(2);
        let stated = smoother.update(50.0, None, 8.0).1.unwrap();
        assert!((stated - 5.0).abs() < 1e-3, "got {stated}");
    }

    #[test]
    fn test_blocks_without_a_bearing_age_the_window() {
        let mut smoother = BearingSmoother::new(3);
        feed(&mut smoother, 10.0, Some(1.0));
        smoother.advance(2);
        let (bearing, _) = feed(&mut smoother, 200.0, Some(20.0));
        assert!((bearing - 200.0).abs() < 0.01, "got {bearing}");
    }

    #[test]
    fn test_block_without_uncertainty_leaves_the_others_to_answer() {
        let mut smoother = BearingSmoother::new(2);
        let before = feed(&mut smoother, 10.0, Some(5.0));
        assert_eq!(feed(&mut smoother, 90.0, None), before);
        assert_eq!(feed(&mut smoother, 90.0, None), (90.0, None));
    }
}
