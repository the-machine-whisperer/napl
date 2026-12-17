#[cfg(feature = "proto-mcp")]
mod claims;
#[cfg(feature = "proto-mcp")]
mod engine;
#[cfg(feature = "proto-mcp")]
mod ops;
#[cfg(feature = "proto-mcp")]
mod outline;
#[cfg(feature = "proto-mcp")]
mod pins;
#[cfg(feature = "proto-mcp")]
mod refusal;

#[cfg(feature = "proto-mcp")]
pub use engine::{amend, AmendInput, Amendment};
#[cfg(feature = "proto-mcp")]
pub use outline::{outline, Outline, Section, Sentence};
#[cfg(feature = "proto-mcp")]
pub use refusal::{Refusal, REFUSAL_CODES};
