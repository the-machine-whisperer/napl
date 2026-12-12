pub const WRITE_SLACK_BYTES: u64 = 16 * 1024;

pub const WRITE_FACTOR: u64 = 2;

pub fn percentile(values: &[f64], percent: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (percent / 100.0 * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted.get(rank - 1).or(sorted.last()).copied()
}

pub fn median(values: &[f64]) -> Option<f64> {
    percentile(values, 50.0)
}

pub fn default_window(total: usize) -> usize {
    (total / 10).clamp(10, 100)
}

#[derive(Debug, PartialEq)]
pub struct WindowRatio {
    pub first: f64,
    pub last: f64,
    pub ratio: f64,
}

pub fn window_ratio(series: &[f64], window: usize) -> Option<WindowRatio> {
    if window == 0 || series.len() < window * 2 {
        return None;
    }
    let first = percentile(&series[..window], 95.0)?;
    let last = percentile(&series[series.len() - window..], 95.0)?;
    if first <= 0.0 {
        return None;
    }
    Some(WindowRatio {
        first,
        last,
        ratio: last / first,
    })
}

pub fn pack_bound(commits: usize) -> usize {
    let ceil_log2 = if commits <= 1 {
        0
    } else {
        usize::try_from(usize::BITS - (commits - 1).leading_zeros()).unwrap_or(0)
    };
    ceil_log2 + 1
}

pub fn write_bound(new_object_bytes: u64) -> u64 {
    WRITE_FACTOR * new_object_bytes + WRITE_SLACK_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_uses_the_nearest_rank_rule() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&values, 95.0), Some(95.0));
        assert_eq!(percentile(&values, 50.0), Some(50.0));
        assert_eq!(percentile(&values, 100.0), Some(100.0));
        assert_eq!(percentile(&[4.0, 1.0, 3.0, 2.0], 95.0), Some(4.0));
        assert_eq!(percentile(&[7.0], 95.0), Some(7.0));
        assert_eq!(percentile(&[], 95.0), None);
    }

    #[test]
    fn median_is_the_fiftieth_percentile() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.0));
    }

    #[test]
    fn the_window_scales_with_the_run_and_stays_between_ten_and_a_hundred() {
        assert_eq!(default_window(100), 10);
        assert_eq!(default_window(500), 50);
        assert_eq!(default_window(10_000), 100);
        assert_eq!(default_window(5), 10);
    }

    #[test]
    fn the_window_ratio_compares_the_last_window_with_the_first() {
        let mut series = vec![1.0; 10];
        series.extend(vec![5.0; 80]);
        series.extend(vec![3.0; 10]);
        let found = window_ratio(&series, 10).unwrap();
        assert_eq!(
            found,
            WindowRatio {
                first: 1.0,
                last: 3.0,
                ratio: 3.0
            }
        );
    }

    #[test]
    fn a_series_shorter_than_two_windows_has_no_ratio() {
        assert_eq!(window_ratio(&[1.0; 19], 10), None);
        assert!(window_ratio(&[1.0; 20], 10).is_some());
        assert_eq!(window_ratio(&[1.0; 20], 0), None);
        assert_eq!(window_ratio(&[0.0; 20], 10), None);
    }

    #[test]
    fn the_pack_bound_is_ceil_log2_plus_one() {
        assert_eq!(pack_bound(1), 1);
        assert_eq!(pack_bound(2), 2);
        assert_eq!(pack_bound(3), 3);
        assert_eq!(pack_bound(4), 3);
        assert_eq!(pack_bound(100), 8);
        assert_eq!(pack_bound(1000), 11);
        assert_eq!(pack_bound(10_000), 15);
    }

    #[test]
    fn the_write_bound_is_twice_the_new_bytes_plus_sixteen_kib() {
        assert_eq!(write_bound(0), 16_384);
        assert_eq!(write_bound(1000), 18_384);
    }
}
