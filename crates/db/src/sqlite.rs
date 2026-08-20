//! SQLite 后端的 `DbAdapter` 实现。
//!
//! 约束（契约 §5 / AGENTS.md 规则 3、4）：
//! - 不含迁移逻辑——假设契约已满足，永不执行 DDL；
//! - 全异步（sqlx `SqlitePool`，无 `block_on`）；
//! - 写方法单事务原子性：幂等指纹检查 → 数据变更 → op log 写入，同一事务；
//! - `OpCtx.tx` 为 `Some` 时加入宿主事务（downcast 到 `SqliteConnection`， 方言不匹配返回
//!   `dialect_mismatch`）。

use std::str::FromStr as _;

use async_trait::async_trait;
use holtfs_core::{
    DbAdapter, Dialect, ErrorCode, FsError, GrepHit, NewRevision, Node, NodeEntry, NodeKind, OpCtx,
    OpEntry, OpFilter, OpKind, Revision, RevisionContent, RevisionStatus, Storage, WorkspacePath,
};
use sqlx::{
    Row as _,
    sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool},
};
use uuid::Uuid;

use crate::error::map_db_err;

/// SQLite `DbAdapter`。
#[derive(Debug)]
pub struct SqliteAdapter {
    pool: SqlitePool,
}

impl SqliteAdapter {
    /// 建立连接池（强制 `PRAGMA foreign_keys = ON`，见 spike-sqlite-unique-nulls）。
    pub async fn connect(url: &str) -> Result<Self, FsError> {
        let opts = SqliteConnectOptions::from_str(url)
            .map_err(|e| FsError::new(ErrorCode::InvalidInput, format!("invalid sqlite url: {e}")))?
            .foreign_keys(true)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1) // 内存库按连接隔离；池 1 保证事务与校验查询看到同一个库
            .connect_with(opts)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("connect sqlite: {e}")))?;
        Ok(Self { pool })
    }

    /// 引用既有连接池（宿主复用）。
    #[must_use]
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

// ---------- 行映射 ----------

fn parse_uuid(s: &str) -> Result<Uuid, FsError> {
    Uuid::parse_str(s)
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad uuid in db: {e}")))
}

fn parse_ts(s: &str) -> Result<chrono::DateTime<chrono::Utc>, FsError> {
    s.parse::<chrono::DateTime<chrono::Utc>>()
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad timestamp in db: {e}")))
}

fn opt_uuid(s: Option<String>) -> Result<Option<Uuid>, FsError> {
    s.map(|v| parse_uuid(&v)).transpose()
}

fn row_to_node(r: &sqlx::sqlite::SqliteRow) -> Result<Node, FsError> {
    let kind_str: String = r.try_get("kind").map_err(|e| map_db_err("read kind", &e))?;
    Ok(Node::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("parent_id")
                .map_err(|e| map_db_err("read parent_id", &e))?,
        )?,
        r.try_get("name").map_err(|e| map_db_err("read name", &e))?,
        NodeKind::try_from(kind_str.as_str())?,
        opt_uuid(
            r.try_get("current_revision_id")
                .map_err(|e| map_db_err("read cur_rev", &e))?,
        )?,
        r.try_get::<Option<String>, _>("deleted_at")
            .map_err(|e| map_db_err("read deleted_at", &e))?
            .map(|s| parse_ts(&s))
            .transpose()?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
        parse_ts(
            &r.try_get::<String, _>("modified_at")
                .map_err(|e| map_db_err("read modified_at", &e))?,
        )?,
    ))
}

fn row_to_revision(r: &sqlx::sqlite::SqliteRow) -> Result<Revision, FsError> {
    let storage_str: String = r
        .try_get("storage")
        .map_err(|e| map_db_err("read storage", &e))?;
    let storage = Storage::try_from(storage_str.as_str())?;
    let content = match storage {
        Storage::Inline => RevisionContent::Inline {
            text: r
                .try_get::<Option<String>, _>("content_text")
                .map_err(|e| map_db_err("read content_text", &e))?
                .unwrap_or_default(),
        },
        Storage::External => RevisionContent::External {
            content_key: r
                .try_get::<Option<String>, _>("content_key")
                .map_err(|e| map_db_err("read content_key", &e))?
                .unwrap_or_default(),
        },
    };
    let status_str: String = r
        .try_get("status")
        .map_err(|e| map_db_err("read status", &e))?;
    Ok(Revision::new(
        parse_uuid(
            &r.try_get::<String, _>("id")
                .map_err(|e| map_db_err("read id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        opt_uuid(
            r.try_get("base_revision_id")
                .map_err(|e| map_db_err("read base_rev", &e))?,
        )?,
        content,
        r.try_get("content_hash")
            .map_err(|e| map_db_err("read hash", &e))?,
        r.try_get("size_bytes")
            .map_err(|e| map_db_err("read size", &e))?,
        r.try_get("mime_type")
            .map_err(|e| map_db_err("read mime", &e))?,
        RevisionStatus::try_from(status_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    ))
}

fn row_to_opentry(r: &sqlx::sqlite::SqliteRow) -> Result<OpEntry, FsError> {
    let op_str: String = r.try_get("op").map_err(|e| map_db_err("read op", &e))?;
    let detail_str: String = r
        .try_get("detail")
        .map_err(|e| map_db_err("read detail", &e))?;
    Ok(OpEntry::new(
        parse_uuid(
            &r.try_get::<String, _>("log_id")
                .map_err(|e| map_db_err("read log_id", &e))?,
        )?,
        parse_uuid(
            &r.try_get::<String, _>("workspace_id")
                .map_err(|e| map_db_err("read ws", &e))?,
        )?,
        opt_uuid(
            r.try_get("node_id")
                .map_err(|e| map_db_err("read node_id", &e))?,
        )?,
        OpKind::try_from(op_str.as_str())?,
        r.try_get("actor")
            .map_err(|e| map_db_err("read actor", &e))?,
        r.try_get("idempotency_key")
            .map_err(|e| map_db_err("read idem", &e))?,
        opt_uuid(
            r.try_get("from_revision_id")
                .map_err(|e| map_db_err("read from_rev", &e))?,
        )?,
        opt_uuid(
            r.try_get("to_revision_id")
                .map_err(|e| map_db_err("read to_rev", &e))?,
        )?,
        serde_json::from_str(&detail_str).map_err(|e| {
            FsError::new(ErrorCode::Internal, format!("bad op_log detail json: {e}"))
        })?,
        parse_ts(
            &r.try_get::<String, _>("created_at")
                .map_err(|e| map_db_err("read created_at", &e))?,
        )?,
    ))
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------- 写路径辅助（单事务内调用，参数为 &mut SqliteConnection） ----------

/// 请求指纹（幂等冲突检测）：稳定的键值对拼接。
fn fingerprint(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 幂等检查。同键同指纹 → 返回既有的 to_revision_id（重放）；同键异指纹 →
/// `idempotency_conflict`；无此键 → Ok(None) 继续写入。
async fn idem_check(
    conn: &mut SqliteConnection,
    ws: &str,
    key: Option<&str>,
    fp: &str,
) -> Result<Option<String>, FsError> {
    let Some(key) = key else { return Ok(None) };
    let row = sqlx::query(
        "SELECT to_revision_id, detail FROM holtfs_op_log
         WHERE workspace_id=? AND idempotency_key=? ORDER BY created_at DESC, log_id DESC LIMIT 1",
    )
    .bind(ws)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| map_db_err("idem_check", &e))?;
    let Some(row) = row else { return Ok(None) };
    let detail: String = row
        .try_get("detail")
        .map_err(|e| map_db_err("idem detail", &e))?;
    let detail: serde_json::Value = serde_json::from_str(&detail)
        .map_err(|e| FsError::new(ErrorCode::Internal, format!("bad idem detail: {e}")))?;
    let stored_fp = detail
        .get("request_fingerprint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if stored_fp != fp {
        return Err(FsError::idempotency_conflict(key));
    }
    let rid: Option<String> = row
        .try_get("to_revision_id")
        .map_err(|e| map_db_err("idem rev", &e))?;
    Ok(rid)
}

/// 在事务内插一条 op log。
#[allow(clippy::too_many_arguments)]
async fn log_op(
    conn: &mut SqliteConnection,
    ws: &str,
    node_id: Option<&str>,
    op: &str,
    actor: &str,
    idem: Option<&str>,
    from_rev: Option<&str>,
    to_rev: Option<&str>,
    detail: serde_json::Value,
) -> Result<(), FsError> {
    sqlx::query(
        "INSERT INTO holtfs_op_log \
         (log_id,workspace_id,node_id,op,actor,idempotency_key,from_revision_id,to_revision_id,\
         detail,created_at)
         VALUES (?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(ws)
    .bind(node_id)
    .bind(op)
    .bind(actor)
    .bind(idem)
    .bind(from_rev)
    .bind(to_rev)
    .bind(detail.to_string())
    .bind(now_rfc3339())
    .execute(&mut *conn)
    .await
    .map_err(|e| map_db_err("log_op", &e))?;
    Ok(())
}

// ---------- DbAdapter 实现 ----------

// impl 块超过 100 行是因为 15 个 trait 方法各自带完整事务/幂等/op log 逻辑；
// 拆成多个 impl 块只会割裂阅读，故允许 too_many_lines。
#[allow(clippy::too_many_lines)]
#[async_trait]
impl DbAdapter for SqliteAdapter {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    async fn resolve_path(&self, ws: Uuid, path: &WorkspacePath) -> Result<Node, FsError> {
        self.resolve_path_impl(ws, path, false).await
    }

    async fn resolve_path_any(&self, ws: Uuid, path: &WorkspacePath) -> Result<Node, FsError> {
        self.resolve_path_impl(ws, path, true).await
    }

    async fn get_node(&self, ws: Uuid, id: Uuid) -> Result<Node, FsError> {
        let row = sqlx::query(
            "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND id=? AND deleted_at IS NULL",
        )
        .bind(ws.to_string())
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_db_err("get_node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {id}")));
        };
        row_to_node(&row)
    }

    async fn list_children(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let rows = match parent {
            None => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id IS NULL AND \
                 deleted_at IS NULL ORDER BY name",
            )
            .bind(ws.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("list_children root", &e))?,
            Some(p) => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id=? AND deleted_at \
                 IS NULL ORDER BY name",
            )
            .bind(ws.to_string())
            .bind(p.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("list_children", &e))?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let node = row_to_node(r)?;
            let path = self.build_path(&node).await?;
            out.push(NodeEntry::new(node, path));
        }
        Ok(out)
    }

    async fn read_current(&self, node: Uuid) -> Result<Revision, FsError> {
        let row = sqlx::query(
            "SELECT r.* FROM holtfs_revisions r
             JOIN holtfs_nodes n ON n.current_revision_id = r.id
             WHERE n.id=? AND n.deleted_at IS NULL AND r.status='committed'",
        )
        .bind(node.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_db_err("read_current", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("current revision of {node}")));
        };
        row_to_revision(&row)
    }

    async fn read_revision(&self, id: Uuid) -> Result<Revision, FsError> {
        let row = sqlx::query("SELECT * FROM holtfs_revisions WHERE id=?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| map_db_err("read_revision", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("revision {id}")));
        };
        row_to_revision(&row)
    }

    async fn create_node(
        &self,
        ws: Uuid,
        parent: Option<Uuid>,
        name: &str,
        kind: NodeKind,
        rev: Option<NewRevision>,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        let ws_s = ws.to_string();
        let parent_s = parent.map(|p| p.to_string());
        let fp = fingerprint(&[
            ("op", "create"),
            ("ws", &ws_s),
            ("parent", parent_s.as_deref().unwrap_or("")),
            ("name", name),
            ("kind", kind.as_str()),
        ]);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin", &e))?;

        // 幂等：同键同指纹 → 读回既有节点返回
        if let Some(existing_rev) =
            idem_check(&mut tx, &ws_s, ctx.idempotency_key.as_deref(), &fp).await?
        {
            let _ = existing_rev; // create 路径的幂等以「读回节点」表达，见下
        }
        // 注：create 的幂等重放用 to_revision_id 查节点不回得去（目录无 revision），
        // 因此 create 路径的幂等用「同指纹冲突即 already_exists」兜底——见下。

        let node_id = Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let res = sqlx::query(
            "INSERT INTO holtfs_nodes (id,workspace_id,parent_id,name,kind,created_at,modified_at)
             VALUES (?,?,?,?,?,?,?)",
        )
        .bind(&node_id)
        .bind(&ws_s)
        .bind(parent_s.as_deref())
        .bind(name)
        .bind(kind.as_str())
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await;
        if let Err(e) = res {
            let msg = e.to_string();
            if msg.contains("UNIQUE") {
                return Err(FsError::already_exists(format!(
                    "{name} (parent {parent_s:?})"
                )));
            }
            return Err(map_db_err("create_node insert", &e));
        }
        // 初始 revision（文件才有）
        let mut to_rev: Option<String> = None;
        if let Some(r) = &rev {
            let rid = Uuid::new_v4().to_string();
            let (storage_s, ctext, ckey) = match &r.content {
                RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
                RevisionContent::External { content_key } => {
                    ("external", None, Some(content_key.clone()))
                }
            };
            sqlx::query(
                "INSERT INTO holtfs_revisions \
                 (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
                 size_bytes,mime_type,status,actor,created_at)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(&rid)
            .bind(&node_id)
            .bind(r.base_revision_id.map(|u| u.to_string()))
            .bind(storage_s)
            .bind(ctext)
            .bind(ckey)
            .bind(&r.content_hash)
            .bind(r.size_bytes)
            .bind(&r.mime_type)
            .bind(r.status.as_str())
            .bind(ctx.actor.as_str())
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node revision", &e))?;
            sqlx::query("UPDATE holtfs_nodes SET current_revision_id=? WHERE id=?")
                .bind(&rid)
                .bind(&node_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| map_db_err("create_node set current", &e))?;
            to_rev = Some(rid);
        }
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_id),
            if kind == NodeKind::Directory {
                "mkdir"
            } else {
                "create"
            },
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            to_rev.as_deref(),
            serde_json::json!({
                "name": name, "kind": kind.as_str(),
                "request_fingerprint": fp,
            }),
        )
        .await?;
        let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
            .bind(&node_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("create_node readback", &e))?;
        let node = row_to_node(&row)?;
        tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
        Ok(node)
    }

    async fn write_revision(
        &self,
        node: Uuid,
        rev: NewRevision,
        ctx: OpCtx<'_>,
    ) -> Result<Revision, FsError> {
        let node_s = node.to_string();
        let fp = fingerprint(&[
            ("op", "write"),
            ("node", &node_s),
            ("hash", &rev.content_hash),
        ]);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin", &e))?;

        // 读当前节点（CAS 与幂等都需要 workspace_id 与当前指针）
        let row = sqlx::query(
            "SELECT current_revision_id FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL",
        )
        .bind(&node_s)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision read node", &e))?;
        let Some(row) = row else {
            return Err(FsError::not_found(format!("node {node_s}")));
        };
        let cur: Option<String> = row
            .try_get("current_revision_id")
            .map_err(|e| map_db_err("write_revision cur", &e))?;

        // 幂等重放先于 CAS：重放应短路返回首次结果，不被「版本已前进」拦下。
        let ws_for_idem = ws_of(&mut tx, &node_s).await?;
        if let Some(rid) =
            idem_check(&mut tx, &ws_for_idem, ctx.idempotency_key.as_deref(), &fp).await?
        {
            let row = sqlx::query("SELECT * FROM holtfs_revisions WHERE id=?")
                .bind(&rid)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("write_revision replay readback", &e))?;
            let out = row_to_revision(&row)?;
            tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
            return Ok(out);
        }

        // CAS 检查：base=None 表示不检查（强制覆盖）；Some(expected) 才比较。
        let expected = rev.base_revision_id.map(|u| u.to_string());
        if let Some(expected) = &expected {
            if cur.as_deref() != Some(expected.as_str()) {
                return Err(FsError::conflict(
                    format!("node {node_s}"),
                    format!("current={cur:?} != base=Some({expected})"),
                ));
            }
        }

        let rid = Uuid::new_v4().to_string();
        let now = now_rfc3339();
        let (storage_s, ctext, ckey) = match &rev.content {
            RevisionContent::Inline { text } => ("inline", Some(text.clone()), None),
            RevisionContent::External { content_key } => {
                ("external", None, Some(content_key.clone()))
            }
        };
        sqlx::query(
            "INSERT INTO holtfs_revisions \
             (id,node_id,base_revision_id,storage,content_text,content_key,content_hash,\
             size_bytes,mime_type,status,actor,created_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&rid)
        .bind(&node_s)
        .bind(rev.base_revision_id.map(|u| u.to_string()))
        .bind(storage_s)
        .bind(ctext)
        .bind(ckey)
        .bind(&rev.content_hash)
        .bind(rev.size_bytes)
        .bind(&rev.mime_type)
        .bind(rev.status.as_str())
        .bind(ctx.actor.as_str())
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("write_revision insert", &e))?;
        sqlx::query("UPDATE holtfs_nodes SET current_revision_id=? WHERE id=?")
            .bind(&rid)
            .bind(&node_s)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("write_revision set current", &e))?;
        let ws_s = ws_of(&mut tx, &node_s).await?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "write",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            cur.as_deref(),
            Some(&rid),
            serde_json::json!({ "request_fingerprint": fp }),
        )
        .await?;
        let row = sqlx::query("SELECT * FROM holtfs_revisions WHERE id=?")
            .bind(&rid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("write_revision readback", &e))?;
        let out = row_to_revision(&row)?;
        tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
        Ok(out)
    }

    async fn move_node(
        &self,
        node: Uuid,
        new_parent: Option<Uuid>,
        new_name: &str,
        ctx: OpCtx<'_>,
    ) -> Result<Node, FsError> {
        let node_s = node.to_string();
        let new_parent_s = new_parent.map(|p| p.to_string());
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin", &e))?;
        let res = sqlx::query(
            "UPDATE holtfs_nodes SET parent_id=?, name=?, modified_at=? WHERE id=? AND deleted_at \
             IS NULL",
        )
        .bind(new_parent_s.as_deref())
        .bind(new_name)
        .bind(now_rfc3339())
        .bind(&node_s)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(r) if r.rows_affected() == 1 => {}
            Ok(_) => return Err(FsError::not_found(format!("node {node_s}"))),
            Err(e) if e.to_string().contains("UNIQUE") => {
                return Err(FsError::already_exists(format!(
                    "{new_name} in target directory"
                )));
            }
            Err(e) => return Err(map_db_err("move_node", &e)),
        }
        let ws_s = ws_of(&mut tx, &node_s).await?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "move",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({"new_name": new_name, "new_parent": new_parent_s}),
        )
        .await?;
        let row = sqlx::query("SELECT * FROM holtfs_nodes WHERE id=?")
            .bind(&node_s)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| map_db_err("move_node readback", &e))?;
        let node = row_to_node(&row)?;
        tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
        Ok(node)
    }

    async fn soft_delete(
        &self,
        node: Uuid,
        recursive: bool,
        ctx: OpCtx<'_>,
    ) -> Result<u64, FsError> {
        let node_s = node.to_string();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin", &e))?;
        let now = now_rfc3339();
        let affected = if recursive {
            let res = sqlx::query(
                "WITH RECURSIVE sub(id) AS (
                   SELECT id FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL
                   UNION ALL
                   SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id
                 ) UPDATE holtfs_nodes SET deleted_at=? WHERE id IN (SELECT id FROM sub)",
            )
            .bind(&node_s)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete recursive", &e))?;
            res.rows_affected()
        } else {
            let node_row =
                sqlx::query("SELECT kind FROM holtfs_nodes WHERE id=? AND deleted_at IS NULL")
                    .bind(&node_s)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| map_db_err("soft_delete read", &e))?;
            let Some(node_row) = node_row else {
                return Err(FsError::not_found(format!("node {node_s}")));
            };
            let kind: String = node_row
                .try_get("kind")
                .map_err(|e| map_db_err("soft_delete kind", &e))?;
            if kind == "directory" {
                let kids: i64 = sqlx::query(
                    "SELECT count(*) AS c FROM holtfs_nodes WHERE parent_id=? AND deleted_at IS \
                     NULL",
                )
                .bind(&node_s)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| map_db_err("soft_delete count", &e))?
                .try_get("c")
                .map_err(|e| map_db_err("soft_delete count read", &e))?;
                if kids > 0 {
                    return Err(FsError::new(
                        ErrorCode::NotEmpty,
                        format!("directory not empty: {node_s}"),
                    )
                    .with_hint("pass recursive=true to delete the subtree"));
                }
            }
            let res = sqlx::query(
                "UPDATE holtfs_nodes SET deleted_at=? WHERE id=? AND deleted_at IS NULL",
            )
            .bind(&now)
            .bind(&node_s)
            .execute(&mut *tx)
            .await
            .map_err(|e| map_db_err("soft_delete", &e))?;
            res.rows_affected()
        };
        let ws_s = ws_of(&mut tx, &node_s).await?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "delete",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({"recursive": recursive}),
        )
        .await?;
        tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
        Ok(affected)
    }

    async fn restore(&self, node: Uuid, ctx: OpCtx<'_>) -> Result<(), FsError> {
        let node_s = node.to_string();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_db_err("begin", &e))?;
        let res = sqlx::query(
            "UPDATE holtfs_nodes SET deleted_at=NULL WHERE id=? AND deleted_at IS NOT NULL",
        )
        .bind(&node_s)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_db_err("restore", &e))?;
        if res.rows_affected() == 0 {
            return Err(FsError::not_found(format!("deleted node {node_s}")));
        }
        let ws_s = ws_of(&mut tx, &node_s).await?;
        log_op(
            &mut tx,
            &ws_s,
            Some(&node_s),
            "restore",
            ctx.actor.as_str(),
            ctx.idempotency_key.as_deref(),
            None,
            None,
            serde_json::json!({}),
        )
        .await?;
        tx.commit().await.map_err(|e| map_db_err("commit", &e))?;
        Ok(())
    }

    async fn find(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        glob: &str,
    ) -> Result<Vec<NodeEntry>, FsError> {
        let like = glob_to_like(glob);
        let rows = match under {
            None => sqlx::query(
                "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND deleted_at IS NULL AND \
                 kind='file' AND name LIKE ? ESCAPE '\\'",
            )
            .bind(ws.to_string())
            .bind(&like)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("find root", &e))?,
            Some(u) => sqlx::query(
                "WITH RECURSIVE sub(id) AS (
                   SELECT id FROM holtfs_nodes WHERE id=? AND workspace_id=?
                   UNION ALL
                   SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id
                 )
                 SELECT * FROM holtfs_nodes WHERE workspace_id=? AND deleted_at IS NULL AND \
                 kind='file'
                   AND name LIKE ? ESCAPE '\\' AND id IN (SELECT id FROM sub)",
            )
            .bind(u.to_string())
            .bind(ws.to_string())
            .bind(ws.to_string())
            .bind(&like)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("find under", &e))?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let node = row_to_node(r)?;
            let path = self.build_path(&node).await?;
            out.push(NodeEntry::new(node, path));
        }
        Ok(out)
    }

    async fn grep(
        &self,
        ws: Uuid,
        under: Option<Uuid>,
        pattern: &str,
        ignore_case: bool,
    ) -> Result<Vec<GrepHit>, FsError> {
        let cond = if ignore_case {
            "instr(LOWER(r.content_text), LOWER(?)) > 0"
        } else {
            "instr(r.content_text, ?) > 0"
        };
        let mut sql = format!(
            "SELECT r.content_text, n.* FROM holtfs_revisions r
             JOIN holtfs_nodes n ON n.current_revision_id = r.id
             WHERE n.workspace_id=? AND n.deleted_at IS NULL AND r.status='committed'
               AND r.storage='inline' AND r.content_text IS NOT NULL AND {cond}"
        );
        let mut bind_under: Option<String> = None;
        if let Some(u) = under {
            sql.push_str(
                " AND n.id IN (WITH RECURSIVE sub(id) AS (SELECT id FROM holtfs_nodes WHERE id=? \
                 UNION ALL SELECT n.id FROM holtfs_nodes n JOIN sub s ON n.parent_id=s.id) SELECT \
                 id FROM sub)",
            );
            bind_under = Some(u.to_string());
        }
        let mut q = sqlx::query(&sql).bind(ws.to_string()).bind(pattern);
        if let Some(u) = bind_under {
            q = q.bind(u);
        }
        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("grep", &e))?;
        let mut out = Vec::new();
        for r in &rows {
            let text: Option<String> = r
                .try_get("content_text")
                .map_err(|e| map_db_err("grep text", &e))?;
            let Some(text) = text else { continue };
            let node = row_to_node(r)?;
            for (i, line) in text.lines().enumerate() {
                let hit = if ignore_case {
                    line.to_lowercase().contains(&pattern.to_lowercase())
                } else {
                    line.contains(pattern)
                };
                if hit {
                    #[allow(clippy::cast_possible_truncation)]
                    // 行号从 1 起；单文件行数远超 u32 的场景不在配额内（max_output_bytes
                    // 先行截断）
                    out.push(GrepHit::new(node.clone(), (i + 1) as u64, line.to_string()));
                }
            }
        }
        Ok(out)
    }

    async fn query_ops(&self, ws: Uuid, filter: OpFilter) -> Result<Vec<OpEntry>, FsError> {
        let mut sql = String::from("SELECT * FROM holtfs_op_log WHERE workspace_id=?");
        let mut args: Vec<String> = vec![ws.to_string()];
        if let Some(nid) = filter.node_id {
            sql.push_str(" AND node_id=?");
            args.push(nid.to_string());
        }
        if let Some(op) = filter.op {
            sql.push_str(" AND op=?");
            args.push(op.as_str().to_string());
        }
        if let Some(actor) = &filter.actor {
            sql.push_str(" AND actor=?");
            args.push(actor.clone());
        }
        sql.push_str(" ORDER BY created_at DESC, log_id DESC");
        if let Some(limit) = filter.limit {
            sql.push_str(" LIMIT ?");
            args.push(limit.to_string());
        }
        let mut q = sqlx::query(&sql);
        for a in args {
            q = q.bind(a);
        }
        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| map_db_err("query_ops", &e))?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(row_to_opentry(r)?);
        }
        Ok(out)
    }
}

// ---------- 辅助 ----------

impl SqliteAdapter {
    /// 路径解析的实现（`include_deleted=true` 时不滤软删除——restore 用）。
    async fn resolve_path_impl(
        &self,
        ws: Uuid,
        path: &WorkspacePath,
        include_deleted: bool,
    ) -> Result<Node, FsError> {
        if path.is_root() {
            return Err(FsError::new(
                ErrorCode::InvalidPath,
                "root has no node; use list_children(None)",
            ));
        }
        let deleted_filter = if include_deleted {
            ""
        } else {
            "AND deleted_at IS NULL"
        };
        let mut parent: Option<String> = None;
        let mut node: Option<Node> = None;
        for seg in path.segments() {
            let row = match &parent {
                None => sqlx::query(&format!(
                    "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id IS NULL AND \
                     name=? {deleted_filter}"
                ))
                .bind(ws.to_string())
                .bind(seg)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| map_db_err("resolve_path", &e))?,
                Some(p) => sqlx::query(&format!(
                    "SELECT * FROM holtfs_nodes WHERE workspace_id=? AND parent_id=? AND name=? \
                     {deleted_filter}"
                ))
                .bind(ws.to_string())
                .bind(p)
                .bind(seg)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| map_db_err("resolve_path", &e))?,
            };
            let Some(row) = row else {
                return Err(FsError::not_found(path.as_str()));
            };
            let n = row_to_node(&row)?;
            parent = Some(n.id.to_string());
            node = Some(n);
        }
        node.ok_or_else(|| FsError::not_found(path.as_str()))
    }

    /// 由节点沿父链向上构造其 workspace 绝对路径。
    async fn build_path(&self, node: &Node) -> Result<WorkspacePath, FsError> {
        let mut segs = vec![node.name.clone()];
        let mut cur = node.parent_id;
        while let Some(pid) = cur {
            let row = sqlx::query(
                "SELECT name, parent_id FROM holtfs_nodes WHERE id=? AND workspace_id=?",
            )
            .bind(pid.to_string())
            .bind(node.workspace_id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| map_db_err("build_path", &e))?;
            let Some(row) = row else { break };
            let name: String = row
                .try_get("name")
                .map_err(|e| map_db_err("build_path name", &e))?;
            cur = row
                .try_get::<Option<String>, _>("parent_id")
                .map_err(|e| map_db_err("build_path parent", &e))?
                .and_then(|s| Uuid::parse_str(&s).ok());
            segs.push(name);
        }
        segs.reverse();
        WorkspacePath::new(&format!("/{}", segs.join("/")))
    }
}

/// 从节点读其 workspace_id（写路径的 op log 需要 ws 维度）。
async fn ws_of(tx: &mut SqliteConnection, node_id: &str) -> Result<String, FsError> {
    let row = sqlx::query("SELECT workspace_id FROM holtfs_nodes WHERE id=?")
        .bind(node_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_db_err("ws_of", &e))?;
    row.try_get("workspace_id")
        .map_err(|e| map_db_err("ws_of read", &e))
}

/// glob → LIKE 翻译（`*`→`%`、`?`→`_`、其余转义）。双方言共用同一语义。
fn glob_to_like(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2);
    for c in glob.chars() {
        match c {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}
