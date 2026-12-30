use sha2::{Digest, Sha256};
use std::hint::black_box;
use std::time::{Duration, Instant};

pub const CONTROL_MILLIS: u64 = 80;
pub const RATIO_MIN: f64 = 0.95;
pub const PASSING_SHARE: f64 = 0.9;

fn thread_cpu() -> Option<Duration> {
    let text = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    let nanos = text.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_nanos(nanos))
}

pub fn control() -> Option<f64> {
    let block = vec![7u8; 1 << 14];
    let before = thread_cpu()?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(CONTROL_MILLIS) {
        black_box(Sha256::digest(black_box(&block)));
    }
    let wall = started.elapsed();
    let cpu = thread_cpu()?.checked_sub(before)?;
    Some(cpu.as_secs_f64() / wall.as_secs_f64())
}

pub fn passed(ratios: &[Option<f64>]) -> usize {
    ratios
        .iter()
        .filter(|ratio| ratio.is_some_and(|ratio| ratio >= RATIO_MIN))
        .count()
}

pub fn is_quiet(ratios: &[Option<f64>]) -> bool {
    !ratios.is_empty() && passed(ratios) as f64 >= PASSING_SHARE * ratios.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_quiet_when_nine_in_ten_controls_kept_their_cpu() {
        let mut ratios = vec![Some(0.99); 9];
        ratios.push(Some(0.5));
        assert!(is_quiet(&ratios));
        ratios.push(None);
        assert!(!is_quiet(&ratios));
        assert!(!is_quiet(&[]));
        assert_eq!(passed(&[Some(0.95), Some(0.949)]), 1);
    }
}
