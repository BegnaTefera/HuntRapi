//! Business logic ported from `api/app/services/*`.
//!
//! Parity contract: `docs/specs/SPEC_LOGIC.md` + `api/tests/reference_scorer.py`.

pub mod ai;
pub mod cv;
pub mod drafting;
pub mod gmail;
pub mod roles;
pub mod scoring;
pub mod skills;

#[cfg(test)]
mod parity_tests;
