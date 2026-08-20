//! Shared CLI infrastructure.
//!
//! Configuration is resolved at the process boundary in three deterministic layers:
//! YAML, `HOLTFS_*` environment values, then explicit CLI flags.

#![forbid(unsafe_code)]

pub mod config;
