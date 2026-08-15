# Spike: SQLite 部分唯一索引能否模拟 PG 的 `NULLS NOT DISTINCT`

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Outcome: **PASS**

## Question

schema 契约 v1（`specs/schema/0001-contract.md` §3.2, D1）要求 `nodes` 表同级唯一：`(workspace_id, parent_id, name)` 当 `parent_id IS NULL`（根级）时也必须去重，且软删除行不占位。PostgreSQL 15+ 用 `UNIQUE ... NULLS NOT DISTINCT WHERE deleted_at IS NULL` 一条索引表达；SQLite 原生 NULL 互不相等（两个 `parent_id IS NULL` 的同名行不冲突），会破坏根目录唯一性。

**若无解**：SQLite 方言无法在不引入 sentinel 值（如空串）的前提下保证根级唯一，契约的双方言一致性需要降级（应用层检查，TOCTOU 风险），或 SQLite 降级为仅 dev/test 用途。

## Method

独立 crate `/tmp/holtfs-spikes/sqlite-unique-nulls/`，rustc 1.95.0 / rusqlite 0.40.2（bundled SQLite 3.5x）。按契约 D1 的写法建表 + 两个部分唯一索引（`parent_id IS NOT NULL` / `parent_id IS NULL` 各一，均排除软删除行），跑 7 组场景共 10 个断言：基线插入、根级重复拒绝、同级重复拒绝、跨父/跨 workspace 同名放行、软删后重建、软删后活行仍拦截、共享内存库上的并发创建竞态。

## Findings

全部 10/10 PASS。实测输出（`cargo run`）：

```text
== 2. duplicate at root (parent_id NULL) must be rejected ==
  [PASS] root dup rejected (UNIQUE constraint failed: nodes.workspace_id, nodes.name)
== 3. duplicate under same parent must be rejected ==
  [PASS] child dup rejected (UNIQUE constraint failed: nodes.workspace_id, nodes.parent_id, nodes.name)
== 4. same name in different parent / different workspace must pass ==
  [PASS] same name at root ok / same name other ws ok
== 5. soft-deleted rows do not occupy the unique slot ==
  [PASS] recreate after soft-delete ok
  [PASS] live row still blocks (UNIQUE constraint failed)
== 6. NULL parent_id uniqueness is workspace-scoped ==
  [PASS] other ws root ok
== 7. racing creates on one shared in-memory db ==
  first=Ok(1) second=Ok(0) live_rows=1
  [PASS] exactly one live row after racing creates
```

1. ✅ **根级 NULL 去重成立**：`nodes_uniq_root ON (workspace_id, name) WHERE parent_id IS NULL AND deleted_at IS NULL` 拒绝第二条同 ws 同名根节点。
2. ✅ **有父级去重成立**：`nodes_uniq_parent ON (workspace_id, parent_id, name) WHERE parent_id IS NOT NULL AND deleted_at IS NULL`。
3. ✅ **软删除不占位**：`deleted_at IS NULL` 谓词使 rm 后可在原位重建同名文件；且活行仍正确拦截重复。
4. ✅ **并发安全**：两个连接在同一共享内存库上 `INSERT ... ON CONFLICT DO NOTHING` 创建同路径，恰一个成功（1/0），无重复行。`create_node` 的幂等占位在 DB 层成立，不需要应用层「先查后写」（TOCTOU 免疫）。
5. ⚠️ **副作用确认**：错误信息形如 `UNIQUE constraint failed: nodes.workspace_id, nodes.name`——**不暴露是哪条索引**，因此区分「根级冲突 vs 有父级冲突」要靠查询而非错误文本。对结构化错误映射无影响（都映射 `already_exists`），但 hint 文案需要自己补路径信息。

## Decision

**PASS。** 契约 D1 的 SQLite 方言写法原样成立，无需降级：

```sql
CREATE UNIQUE INDEX nodes_uniq_parent ON holtfs_nodes (workspace_id, parent_id, name)
    WHERE parent_id IS NOT NULL AND deleted_at IS NULL;
CREATE UNIQUE INDEX nodes_uniq_root ON holtfs_nodes (workspace_id, name)
    WHERE parent_id IS NULL AND deleted_at IS NULL;
```

实现规则：
1. SQLite 方言**必须**用这两个部分唯一索引，不允许用不带谓词的全表 UNIQUE（会让软删除行占位）。
2. `PRAGMA foreign_keys = ON` 必须在每个连接建立时设置（SQLite 默认关）——写进 `holtfs-db` sqlite adapter 的连接初始化。
3. 本 spike 的 10 个断言应固化为 adapter 契约测试套件的 sqlite 用例。

## Risks identified

1. ⚠️ **行为差异残留**：PG 单索引 vs SQLite 双索引在「`parent_id` 从 NULL 变为非 NULL」（即把根级节点移入某目录）时的约束重建语义一致（都是部分索引自动跟随），但**如果未来允许 `UPDATE parent_id`**，两侧都需重新验证。当前 `move` 只走应用层，风险低，记录在案。
2. ⚠️ **共享内存库（`mode=memory&cache=shared`）与文件库行为一致性的假设**：竞态测试在共享内存库上跑；文件库 + WAL 的隔离级别语义相同（SQLite 写锁是库级），推断成立，未单独验证。

## 复现

```bash
cd /tmp/holtfs-spikes/sqlite-unique-nulls && cargo run
# 期望：10 passed, 0 failed
```
