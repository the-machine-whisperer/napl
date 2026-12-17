//! Line maps: the per-file 32-bit line fingerprints of ADR-07 and the in-process re-anchorer built on them.
//!
//! Every item is gated on the `proto-linemap` feature inside this file, so the default build holds none of it.

#[cfg(feature = "proto-linemap")]
pub mod align;
#[cfg(feature = "proto-linemap")]
pub mod anchor;
#[cfg(feature = "proto-linemap")]
pub mod fingerprint;
#[cfg(feature = "proto-linemap")]
pub mod object;
#[cfg(feature = "proto-linemap")]
pub mod xdiff;

#[cfg(all(test, feature = "proto-linemap"))]
mod tests;
