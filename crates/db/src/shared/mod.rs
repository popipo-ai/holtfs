//! Cross-dialect helpers that do not touch SQL, locks, or connection types.
//!
//! Dialect adapters keep transaction boundaries and SQL; this module owns pure
//! request fingerprinting, create/upload validation, terminal-state decisions,
//! basename-glob translation, table naming, and recursive CTE templates.

mod fingerprint;
mod glob;
mod sql_fragments;
mod tables;
mod terminal;
mod validation;

pub(crate) use fingerprint::{fingerprint, replay_node_snapshot};
pub(crate) use glob::{glob_to_like, glob_to_sqlite_glob};
pub(crate) use sql_fragments::{
    postgres_move_cycle_exists, postgres_restore_subtree, postgres_soft_delete_recursive,
    sqlite_move_cycle_exists, sqlite_restore_subtree, sqlite_soft_delete_recursive,
};
pub(crate) use tables::SchemaTables;
pub(crate) use terminal::{
    TerminalAction, staging_abort_action, staging_expire_action, upload_abort_action,
    upload_expire_action,
};
pub(crate) use validation::{ensure_upload_expiry_in_future, validate_create_node};
