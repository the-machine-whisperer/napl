use std::io;
use std::path::Path;

use crate::event_store::layout::segments_dir;
use crate::event_store::{links, reader, record, ulid};

pub const NO_HOOK_EVENTS: &str = "no-hook-events";
const GRACE_MILLIS: u64 = 600_000;
const SCANNED_SEGMENTS: usize = 512;

pub fn note_silence(workspace: &Path, started_millis: u64, calls: u64) -> io::Result<()> {
    let dir = segments_dir(&links::data_dir(workspace)?);
    let names = reader::list_segments(&dir)?;
    let skip = names.len().saturating_sub(SCANNED_SEGMENTS);
    let floor = ulid::encode(started_millis.saturating_sub(GRACE_MILLIS), 0);
    let heard = reader::scan_named(&dir, &names[skip..])
        .records
        .iter()
        .any(|found| record::kind_of(&found.value) == Some("event") && found.id >= floor);
    if heard {
        return Ok(());
    }
    links::record_gap(
        workspace,
        NO_HOOK_EVENTS,
        &format!(
            "napl mcp served {calls} tool call(s) and no hook event arrived while it ran; hooks are likely not installed or not firing (napl init --agent <harness>)"
        ),
    )
}
