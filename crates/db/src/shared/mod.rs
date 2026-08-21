//! Cross-dialect helpers that do not touch SQL, locks, or connection types.
//!
//! Dialect adapters keep transaction boundaries and SQL; this module owns pure
//! request fingerprinting, create/upload validation, terminal-state decisions,
//! and basename-glob translation.

mod fingerprint;
mod glob;
mod terminal;
mod validation;

pub(crate) use fingerprint::{fingerprint, replay_node_snapshot};
pub(crate) use glob::{glob_to_like, glob_to_sqlite_glob};
pub(crate) use terminal::{
    TerminalAction, staging_abort_action, staging_expire_action, upload_abort_action,
    upload_expire_action,
};
pub(crate) use validation::{ensure_upload_expiry_in_future, validate_create_node};
