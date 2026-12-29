use axum::http::header::LINK;
use axum::http::{HeaderMap, HeaderValue};
use std::time::{SystemTime, UNIX_EPOCH};

const CLIENT_HEADER: &str = "napl-client";
const SUPPORTED_DAYS: i64 = 180;
const SECONDS_PER_DAY: u64 = 86_400;
const PAGE: &str = "<https://napl-lang.conciv.dev/docs/sync#client-versions>; rel=\"deprecation\"";

/// Tells a client released more than 180 days before `now` that its support has ended.
pub fn announce(request: &HeaderMap, now: SystemTime, answer: &mut HeaderMap) {
    let Some(released) = request
        .get(CLIENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(released_day)
    else {
        return;
    };
    let today = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| (elapsed.as_secs() / SECONDS_PER_DAY) as i64);
    if today - released <= SUPPORTED_DAYS {
        return;
    }
    let ended = (released + SUPPORTED_DAYS) * SECONDS_PER_DAY as i64;
    if let Ok(value) = HeaderValue::from_str(&format!("@{ended}")) {
        answer.insert("deprecation", value);
        answer.append(LINK, HeaderValue::from_static(PAGE));
    }
}

fn released_day(client: &str) -> Option<i64> {
    let (_, date) = client
        .strip_prefix("napl-sync/")?
        .split_once("; released=")?;
    let shaped = date.len() == 10
        && date.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    if !shaped {
        return None;
    }
    let year: i64 = date[..4].parse().ok()?;
    let month: i64 = date[5..7].parse().ok()?;
    let day: i64 = date[8..].parse().ok()?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let length = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => return None,
    };
    if !(1..=length).contains(&day) {
        return None;
    }
    let shifted = year - i64::from(month <= 2);
    let era = shifted.div_euclid(400);
    let year_of_era = shifted.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}
