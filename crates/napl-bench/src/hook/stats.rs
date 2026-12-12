pub fn percentile(sorted: &[f64], percent: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (percent / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

pub fn sorted(values: &[f64]) -> Vec<f64> {
    let mut copy = values.to_vec();
    copy.sort_by(|a, b| a.total_cmp(b));
    copy
}

pub fn median(values: &[f64]) -> f64 {
    let ordered = sorted(values);
    match ordered.len() {
        0 => 0.0,
        len if len % 2 == 1 => ordered[len / 2],
        len => (ordered[len / 2 - 1] + ordered[len / 2]) / 2.0,
    }
}

pub fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles_of_one_to_one_hundred() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&values, 50.0), 50.0);
        assert_eq!(percentile(&values, 95.0), 95.0);
        assert_eq!(percentile(&values, 99.0), 99.0);
        assert_eq!(percentile(&values, 100.0), 100.0);
    }

    #[test]
    fn a_single_sample_is_every_percentile() {
        assert_eq!(percentile(&[7.5], 50.0), 7.5);
        assert_eq!(percentile(&[7.5], 99.0), 7.5);
    }

    #[test]
    fn a_thousand_samples_put_p99_at_the_990th() {
        let values: Vec<f64> = (1..=1000).map(f64::from).collect();
        assert_eq!(percentile(&values, 99.0), 990.0);
        assert_eq!(percentile(&values, 95.0), 950.0);
    }

    #[test]
    fn an_empty_set_has_no_latency() {
        assert_eq!(percentile(&[], 95.0), 0.0);
        assert_eq!(median(&[]), 0.0);
    }

    #[test]
    fn the_median_of_three_runs_is_the_middle_one() {
        assert_eq!(median(&[9.0, 1.0, 5.0]), 5.0);
        assert_eq!(median(&[4.0, 2.0]), 3.0);
    }

    #[test]
    fn rounding_keeps_three_decimals() {
        assert_eq!(round3(1.234_567), 1.235);
        assert_eq!(round3(0.0004), 0.0);
    }
}
