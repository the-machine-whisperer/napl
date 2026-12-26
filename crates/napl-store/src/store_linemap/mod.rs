//! Line maps: the per-file 32-bit line fingerprints of ADR-07 and the in-process re-anchorer built on them.

pub mod align;
pub mod anchor;
pub mod fingerprint;
pub mod object;
pub mod xdiff;

#[cfg(test)]
mod tests;
