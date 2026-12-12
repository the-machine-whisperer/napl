use crate::summary::Summary;
use std::process::ExitCode;

pub fn run(_args: &[String]) -> ExitCode {
    Summary::cannot_decide("V-12", "not-built").emit()
}

pub fn run_history(_args: &[String]) -> ExitCode {
    Summary::cannot_decide("V-12", "not-built").emit()
}
