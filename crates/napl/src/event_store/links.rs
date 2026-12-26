use std::io;
use std::path::Path;

use super::{clock, record, writer};

pub fn record_gap(workspace: &Path, reason: &str, detail: &str) -> io::Result<()> {
    let segments = crate::hook::segments_for(workspace).map_err(io::Error::other)?;
    let mut segment = writer::create(&segments, &std::process::id().to_string())?;
    let id = segment.next_id();
    let at = clock::rfc3339(clock::now_millis());
    segment.append(&record::gap(&id, reason, detail, &at))
}
