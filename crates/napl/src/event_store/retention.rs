use std::path::Path;

use super::checkouts;
use crate::review::{load_policy_file, POLICY_FILE};

pub const DEFAULT_DAYS: u64 = 90;
const LONGEST_DAYS: u64 = 3650;
const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;

pub fn read_days(workspace: &Path) -> Option<u64> {
    let (effective, source) = load_policy_file(workspace).ok()?;
    source?;
    effective["localRetentionDays"]
        .as_u64()
        .filter(|days| (1..=LONGEST_DAYS).contains(days))
}

pub fn to_record(workspace: &Path, held: u64) -> u64 {
    read_days(workspace).unwrap_or_else(|| {
        let unset = workspace.join(".napl").is_dir() && !workspace.join(POLICY_FILE).exists();
        if unset {
            waiting_days(held)
        } else {
            held
        }
    })
}

pub fn days(workspace: &Path) -> u64 {
    read_days(workspace).unwrap_or_else(|| waiting_days(checkouts::remembered_days(workspace)))
}

pub fn waiting_days(days: u64) -> u64 {
    days.max(DEFAULT_DAYS)
}

pub fn millis(days: u64) -> u64 {
    days.saturating_mul(DAY_MILLIS)
}
