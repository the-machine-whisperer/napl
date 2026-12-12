use crate::summary::Summary;
use std::process::ExitCode;

pub fn run(_args: &[String]) -> ExitCode {
    Summary::cannot_decide("V-21", "not-built").emit()
}
