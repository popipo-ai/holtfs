//! Qualified table names for HoltFS schema objects.
//!
//! PostgreSQL uses a configurable schema prefix (`holtfs.nodes`); SQLite uses the
//! fixed `holtfs_*` naming from the schema contract.

/// HoltFS table identifiers for one dialect connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SchemaTables {
    pub(crate) nodes: String,
    pub(crate) revisions: String,
    pub(crate) revision_metadata: String,
    pub(crate) op_log: String,
    pub(crate) workspaces: String,
    pub(crate) staging_sessions: String,
    pub(crate) staged_ops: String,
    pub(crate) upload_requests: String,
    pub(crate) object_leases: String,
}

impl SchemaTables {
    /// Schema-qualified PostgreSQL tables (`{schema}.nodes`, …).
    pub(crate) fn postgres(schema: &str) -> Self {
        Self {
            nodes: format!("{schema}.nodes"),
            revisions: format!("{schema}.revisions"),
            revision_metadata: format!("{schema}.revision_metadata"),
            op_log: format!("{schema}.op_log"),
            workspaces: format!("{schema}.workspaces"),
            staging_sessions: format!("{schema}.staging_sessions"),
            staged_ops: format!("{schema}.staged_ops"),
            upload_requests: format!("{schema}.upload_requests"),
            object_leases: format!("{schema}.object_leases"),
        }
    }

    /// Fixed SQLite table names from the schema contract.
    pub(crate) fn sqlite() -> Self {
        Self {
            nodes: "holtfs_nodes".to_string(),
            revisions: "holtfs_revisions".to_string(),
            revision_metadata: "holtfs_revision_metadata".to_string(),
            op_log: "holtfs_op_log".to_string(),
            workspaces: "holtfs_workspaces".to_string(),
            staging_sessions: "holtfs_staging_sessions".to_string(),
            staged_ops: "holtfs_staged_ops".to_string(),
            upload_requests: "holtfs_upload_requests".to_string(),
            object_leases: "holtfs_object_leases".to_string(),
        }
    }
}
