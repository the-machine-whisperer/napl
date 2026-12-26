mod live;
mod report;
mod rig;
mod scenario;
#[path = "../support/mod.rs"]
mod support;
mod team;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Failed(String),
    Undecided(&'static str, String),
}

pub type Check<T = ()> = Result<T, Stop>;

pub fn failed(detail: impl Into<String>) -> Stop {
    Stop::Failed(detail.into())
}

pub fn ensure(holds: bool, detail: impl FnOnce() -> String) -> Check {
    if holds {
        Ok(())
    } else {
        Err(failed(detail()))
    }
}

#[test]
#[ignore = "run through scripts/accept/matrix.sh"]
fn matrix() {
    report::matrix();
}

#[test]
#[ignore = "spends real money; run through scripts/accept/live.sh"]
fn live() {
    live::run();
}
