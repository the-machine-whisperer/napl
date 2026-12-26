use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pin {
    Absent,
    Ok,
    Mismatch { range: String, installed: String },
    Invalid(String),
}

pub fn check(_workspace: &Path) -> Pin {
    Pin::Absent
}
