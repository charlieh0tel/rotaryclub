//! Summaries of measured values.

/// The value a fraction `p` of the way up the sorted values, if there are any.
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let last = sorted.len().checked_sub(1)?;
    Some(sorted[(last as f64 * p.clamp(0.0, 1.0)).round() as usize])
}

/// The last `fraction` of a run, so a loop still acquiring is not reported as
/// error.
pub fn tail<T>(values: &[T], fraction: f64) -> &[T] {
    if values.is_empty() {
        return values;
    }
    let start = ((values.len() as f64) * (1.0 - fraction)) as usize;
    &values[start.min(values.len() - 1)..]
}

/// NaN if there are no values, so that a tool never prints a measurement it
/// did not make.
pub fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        f64::NAN
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_of_known_values() {
        let values = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&values, 0.0), Some(1.0));
        assert_eq!(percentile(&values, 0.5), Some(3.0));
        assert_eq!(percentile(&values, 1.0), Some(5.0));
        assert_eq!(mean(&values), 3.0);
        assert_eq!(tail(&values, 0.4), [2.0, 3.0]);
    }

    #[test]
    fn nothing_measured_is_not_zero() {
        assert_eq!(percentile(&[], 0.5), None);
        assert!(mean(&[]).is_nan());
        assert!(tail::<f64>(&[], 0.2).is_empty());
    }
}
