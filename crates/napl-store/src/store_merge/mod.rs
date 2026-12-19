//! The C-10 merge engine behind the `proto-merge` feature: three-way merge of
//! prompt sources at atom and sentence level, the conflict predictor, the
//! attribution union, and the merge base.

#[cfg(feature = "proto-merge")]
mod align;
#[cfg(feature = "proto-merge")]
mod claims;
#[cfg(feature = "proto-merge")]
mod dag;
#[cfg(feature = "proto-merge")]
mod engine;
#[cfg(feature = "proto-merge")]
mod json;
#[cfg(feature = "proto-merge")]
mod predict;
#[cfg(feature = "proto-merge")]
mod segment;

#[cfg(feature = "proto-merge")]
pub use align::content_hash;
#[cfg(feature = "proto-merge")]
pub use claims::{merge_claims, Claim, ClaimMerge};
#[cfg(feature = "proto-merge")]
pub use dag::{ancestors, relate, Relation};
#[cfg(feature = "proto-merge")]
pub use engine::{merge_modules, Conflict, Generated, ModuleInput, Modules, Outcome};
#[cfg(feature = "proto-merge")]
pub use json::{conflict_json, modules_from_json, modules_json, outcome_json};
#[cfg(feature = "proto-merge")]
pub use predict::{predict, site_of, site_token, ConflictSite};
#[cfg(feature = "proto-merge")]
pub use segment::{atoms_of, sentences_of, Atom, AtomKind, Region};
