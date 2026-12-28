use std::path::Path;

use crate::review::load_policy_file;

pub const DEFAULT_DAYS: u64 = 90;
const LONGEST_DAYS: u64 = 3650;
const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;

pub fn days(workspace: &Path) -> u64 {
    load_policy_file(workspace)
        .ok()
        .and_then(|(effective, _)| effective["localRetentionDays"].as_u64())
        .filter(|days| (1..=LONGEST_DAYS).contains(days))
        .unwrap_or(DEFAULT_DAYS)
}

pub fn waiting_days(days: u64) -> u64 {
    days.max(DEFAULT_DAYS)
}

pub fn millis(days: u64) -> u64 {
    days.saturating_mul(DAY_MILLIS)
}
