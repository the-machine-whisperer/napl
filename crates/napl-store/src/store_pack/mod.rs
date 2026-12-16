//! Geometric pack consolidation: which packs a scheduled `gc` merges, the
//! geometric base it merges by, and the shipped `gc` schedule.
//!
//! Commits only ever add packs. A scheduled `gc` restores the geometric
//! invariant, every pack at least `base` times the size of the next smaller
//! one, by merging the smallest packs, so the pack count stays logarithmic in
//! the number of objects while the largest packs are rewritten least often.

#[cfg(feature = "proto-packs")]
mod geometric;
#[cfg(all(test, feature = "proto-packs"))]
mod tests;

#[cfg(feature = "proto-packs")]
pub use geometric::{
    gc, plan_gc, plan_geometric, schedule, schedule_from, BaseSource, PackGc, PackWeight, Schedule,
    BASE_ENV, SHIPPED_BASE, SHIPPED_GC_EVERY,
};
