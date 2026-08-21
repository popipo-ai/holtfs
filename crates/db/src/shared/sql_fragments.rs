//! Recursive CTE / UPDATE templates shared by both dialects.
//!
//! Placeholder style (`$n` vs `?`) and timestamp expressions stay dialect-local;
//! only the structural SQL is centralized here.

/// PostgreSQL: detect whether `parent_id` is under `node_id` in the live tree.
pub(crate) fn postgres_move_cycle_exists(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub AS (
             SELECT id FROM {nodes} WHERE id=$1
             UNION ALL
             SELECT child.id FROM {nodes} child JOIN sub ON child.parent_id=sub.id
         ) SELECT EXISTS(SELECT 1 FROM sub WHERE id=$2)"
    )
}

/// SQLite: detect whether `parent_id` is under `node_id` in the live tree.
pub(crate) fn sqlite_move_cycle_exists(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub(id) AS (
             SELECT id FROM {nodes} WHERE id=?
             UNION ALL
             SELECT child.id FROM {nodes} child JOIN sub ON child.parent_id=sub.id
         ) SELECT EXISTS(SELECT 1 FROM sub WHERE id=?)"
    )
}

/// PostgreSQL recursive soft-delete UPDATE using `statement_timestamp()`.
pub(crate) fn postgres_soft_delete_recursive(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub AS (
           SELECT id FROM {nodes} WHERE id=$1 AND deleted_at IS NULL
           UNION ALL
           SELECT n.id FROM {nodes} n JOIN sub s ON n.parent_id=s.id
            WHERE n.deleted_at IS NULL
         ) UPDATE {nodes} SET deleted_at=statement_timestamp()
            WHERE id IN (SELECT id FROM sub)"
    )
}

/// SQLite recursive soft-delete UPDATE; caller binds the deletion timestamp.
pub(crate) fn sqlite_soft_delete_recursive(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub(id) AS (
           SELECT id FROM {nodes} WHERE id=? AND deleted_at IS NULL
           UNION ALL
           SELECT n.id FROM {nodes} n JOIN sub s ON n.parent_id=s.id
            WHERE n.deleted_at IS NULL
         ) UPDATE {nodes} SET deleted_at=? WHERE id IN (SELECT id FROM sub)"
    )
}

/// PostgreSQL restore of a soft-deleted subtree sharing the same deletion marker.
pub(crate) fn postgres_restore_subtree(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub AS (
           SELECT id, deleted_at AS marker FROM {nodes}
            WHERE id=$1 AND deleted_at IS NOT NULL
           UNION ALL
           SELECT n.id, s.marker FROM {nodes} n JOIN sub s ON n.parent_id=s.id
            WHERE n.deleted_at=s.marker
         ) UPDATE {nodes} SET deleted_at=NULL
           WHERE id IN (SELECT id FROM sub)"
    )
}

/// SQLite restore of a soft-deleted subtree sharing the same deletion marker.
pub(crate) fn sqlite_restore_subtree(nodes: &str) -> String {
    format!(
        "WITH RECURSIVE sub(id, marker) AS (
           SELECT id, deleted_at FROM {nodes} WHERE id=? AND deleted_at IS NOT NULL
           UNION ALL
           SELECT n.id, s.marker FROM {nodes} n JOIN sub s ON n.parent_id=s.id
            WHERE n.deleted_at=s.marker
         ) UPDATE {nodes} SET deleted_at=NULL
           WHERE id IN (SELECT id FROM sub)"
    )
}
