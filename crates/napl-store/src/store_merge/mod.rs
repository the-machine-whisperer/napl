//! The C-10 merge engine: three-way merge of prompt sources at atom and
//! sentence level, the conflict predictor, the attribution union, and the
//! merge base.

mod align;
mod claims;
mod dag;
mod engine;
mod json;
mod predict;
mod segment;

pub use align::content_hash;
pub use claims::{merge_claims, Claim, ClaimMerge};
pub use dag::{ancestors, relate, Relation};
pub use engine::{merge_modules, Conflict, Generated, ModuleInput, Modules, Outcome};
pub use json::{conflict_json, modules_from_json, modules_json, outcome_json};
pub use predict::{predict, site_of, site_token, ConflictSite};
pub use segment::{atoms_of, sentences_of, Atom, AtomKind, Region};
