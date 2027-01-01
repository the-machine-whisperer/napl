use std::time::Duration;

use serde_json::{json, Value};

use crate::http::Http;
use crate::outcome::{failed, object, Failure, Result};

const MAX_BACKOFF: Duration = Duration::from_secs(300);
const MAX_DOUBLINGS: u32 = 6;

fn fatal(failure: &Failure) -> bool {
    match failure.outcome {
        "unsupported-version" => !failure.extra.contains_key("pin"),
        "unauthenticated" | "filter-absent" | "usage" => true,
        "prerequisite" => failure
            .extra
            .get("missing")
            .is_some_and(|missing| missing == "link"),
        _ => false,
    }
}

pub fn backoff(interval: Duration, failures: u32) -> Duration {
    if failures == 0 {
        return interval;
    }
    interval
        .saturating_mul(1 << failures.min(MAX_DOUBLINGS))
        .min(MAX_BACKOFF.max(interval))
}

#[cfg(unix)]
struct Stop {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
fn listen(http: &Http) -> Result<Stop> {
    use crate::outcome::unavailable;
    use tokio::signal::unix::{signal, SignalKind};
    let _context = http.runtime.enter();
    let failed = |error: std::io::Error| unavailable(format!("cannot listen for signals: {error}"));
    Ok(Stop {
        terminate: signal(SignalKind::terminate()).map_err(failed)?,
        interrupt: signal(SignalKind::interrupt()).map_err(failed)?,
    })
}

#[cfg(unix)]
fn wait(http: &Http, stop: &mut Stop, delay: Duration) -> bool {
    http.runtime.block_on(async {
        tokio::select! {
            biased;
            _ = stop.terminate.recv() => true,
            _ = stop.interrupt.recv() => true,
            () = tokio::time::sleep(delay) => false,
        }
    })
}

#[cfg(not(unix))]
struct Stop;

#[cfg(not(unix))]
fn listen(_http: &Http) -> Result<Stop> {
    Ok(Stop)
}

#[cfg(not(unix))]
fn wait(http: &Http, _stop: &mut Stop, delay: Duration) -> bool {
    http.runtime.block_on(async {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => true,
            () = tokio::time::sleep(delay) => false,
        }
    })
}

pub fn run_loop(
    http: &Http,
    interval: Duration,
    cycle: &mut dyn FnMut() -> Result<Value>,
    note: &mut dyn FnMut(&Value),
) -> Result<serde_json::Map<String, Value>> {
    let mut stop = listen(http)?;
    let mut cycles: u64 = 0;
    let mut failures: u32 = 0;
    let mut last = Value::Null;
    loop {
        http.new_round();
        let result = cycle();
        cycles += 1;
        let report = match result {
            Ok(report) => {
                failures = 0;
                report
            }
            Err(failure) if fatal(&failure) => return Err(failure),
            Err(failure) => {
                failures += 1;
                failed(failure).body
            }
        };
        if report != last {
            note(&report);
            last = report;
        }
        if wait(http, &mut stop, backoff(interval, failures)) {
            return Ok(object(json!({"cycles": cycles, "last": last})));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_is_capped() {
        let second = Duration::from_secs(1);
        assert_eq!(backoff(second, 0), second);
        assert_eq!(backoff(second, 1), second * 2);
        assert_eq!(backoff(second, 30), second * 64);
        assert_eq!(backoff(Duration::from_secs(60), 30), MAX_BACKOFF);
        assert_eq!(
            backoff(Duration::from_secs(900), 3),
            Duration::from_secs(900)
        );
    }
}
