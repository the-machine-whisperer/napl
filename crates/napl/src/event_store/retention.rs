use std::fs;
use std::io;
use std::path::Path;

use serde_json::Value;

use super::checkouts;
use super::layout::{make_dirs, write_private_atomic};
use crate::review::{parse_policy, POLICY_FILE};

pub const DEFAULT_DAYS: u64 = 90;
const LONGEST_DAYS: u64 = 3650;
const DAY_MILLIS: u64 = 24 * 60 * 60 * 1000;
pub const TAKEN_DAYS: &str = "taken-days";

enum Said {
    Days(u64),
    Nothing,
    Unread,
}

fn said(workspace: &Path) -> Said {
    let bytes = match fs::read(workspace.join(POLICY_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Said::Nothing,
        Err(_) => return Said::Unread,
    };
    if parse_policy(&bytes).is_err() {
        return Said::Unread;
    }
    serde_json::from_slice::<Value>(&bytes).map_or(Said::Unread, |policy| {
        policy["localRetentionDays"]
            .as_u64()
            .map_or(Said::Nothing, Said::Days)
    })
}

pub fn read_days(workspace: &Path) -> Option<u64> {
    match said(workspace) {
        Said::Days(days) => Some(days),
        Said::Nothing | Said::Unread => None,
    }
}

pub fn to_record(workspace: &Path, held: u64) -> u64 {
    match said(workspace) {
        Said::Days(days) => days,
        Said::Nothing if workspace.join(".napl").is_dir() => waiting_days(held),
        Said::Nothing | Said::Unread => held,
    }
}

pub fn days(workspace: &Path) -> u64 {
    read_days(workspace).unwrap_or_else(|| waiting_days(checkouts::remembered_days(workspace)))
}

pub fn days_at(workspace: &Path, data: &Path) -> u64 {
    read_days(workspace).unwrap_or_else(|| waiting_days(checkouts::recorded_days(data)))
}

pub fn waiting_days(days: u64) -> u64 {
    days.max(DEFAULT_DAYS)
}

fn taken_days(data: &Path, name: &str) -> u64 {
    match fs::read_to_string(data.join(TAKEN_DAYS).join(name)) {
        Ok(days) => days.parse().unwrap_or(LONGEST_DAYS),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(_) => LONGEST_DAYS,
    }
}

pub fn kept_days(data: &Path, name: &str, days: u64) -> u64 {
    days.max(taken_days(data, name))
}

pub fn keep_taken(data: &Path, name: &str, days: u64) -> io::Result<()> {
    if taken_days(data, name) >= days {
        return Ok(());
    }
    let area = data.join(TAKEN_DAYS);
    make_dirs(&area)?;
    write_private_atomic(&area.join(name), days.to_string().as_bytes())
}

pub fn drop_taken(data: &Path, name: &str) {
    let _ = fs::remove_file(data.join(TAKEN_DAYS).join(name));
}

pub fn millis(days: u64) -> u64 {
    days.saturating_mul(DAY_MILLIS)
}
