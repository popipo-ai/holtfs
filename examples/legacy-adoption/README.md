# examples/legacy-adoption —— 既有 PostgreSQL 文件表的 no-copy 接管（bound layout）

一个**公开、可复现**的验收 case（`specs/feat/0017-db-layout-review.md` §6 gate 8）：
既有产品已有自己的 `files` / `file_versions` 表与业务外键，要求 HoltFS 成为文件真相源，
但**不复制行、不改主键、不动业务 FK**。这就是 bound layout 的全部意义。

本示例演示完整链路：

```text
legacy baseline（flat path + 业务扩展列 + 业务 FK）
  → holtfs doctor（投票：逐项列出不合规点）
  → holtfs migrate up（provision managed 协调表 + claim layout fingerprint）
  → additive conformance（原地补齐树字段/约束/provenance + per-column manifest GRANT）
  → holtfs doctor（全部 PASS：fingerprint/catalog/privileges/constraints/invariants/write-probes）
  → holtfs sh（代表流程：mkdir / write / ls / mv / cat / log）
```

## 文件

| 文件 | 作用 |
|---|---|
| `sql/legacy_baseline.sql` | 既有形态：flat `files`/`file_versions` 表 + 业务表 `assets` 直接 FK + 样例数据 |
| `sql/additive_conformance.sql` | 原地合约化：树字段回填、extra-column insertability 修正（`path` 放宽为 nullable）、契约 CHECK、sibling 唯一索引、provenance 表、最小权限角色 |
| `holtfs.yaml` | runtime 配置（最小权限角色 + `legacy.*` 映射；doctor/sh 用） |
| `holtfs.migrate.yaml` | 迁移角色配置（DDL 与 runtime 分离；`migrate up`/claim 用） |
| `compose.yaml` | 便捷 PostgreSQL 17（`docker compose up -d`；端口 55432） |

一键自动化（等价命令序列）：`make example-legacy-adoption`（起容器、跑全程、逐项断言）。

## 步骤（手动）

```sh
# 1. 起 PG 并倒入 baseline
docker compose -f examples/legacy-adoption/compose.yaml up -d
docker exec -i $(docker compose -f examples/legacy-adoption/compose.yaml ps -q pg) \
  psql -U postgres < examples/legacy-adoption/sql/legacy_baseline.sql

# 2. doctor 投票：列出所有不合规点（此时 layout_catalog / layout_fingerprint 等 FAIL）
cargo run -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml || true

# 3. provision managed 协调表并 claim fingerprint（迁移角色执行；open/doctor 只读）
cargo run -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.migrate.yaml

# 4. 原地合约化 + 最小权限角色
docker exec -i $(docker compose -f examples/legacy-adoption/compose.yaml ps -q pg) \
  psql -U postgres < examples/legacy-adoption/sql/additive_conformance.sql

# 5. doctor 验收：全部 PASS
cargo run -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml

# 6. 代表流程（写、读、移动、审计；runtime 角色只有 manifest 列权限）
cargo run -p holtfs-cli -- sh --config examples/legacy-adoption/holtfs.yaml \
  --workspace aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa \
  -c "ls -l -- / && mkdir -p -- /docs && echo '接管后的第一次写入' > /docs/a.md && mv -- /docs/a.md /docs/b.md && cat -- /docs/b.md && log --last 5"
```

## 证明点（验收判据）

1. **原 ID 与业务 FK 未动**：baseline 的 `files.id` / `file_versions.id` / `assets.file_id`
   在接管前后完全相同；`assets.file_id → files.id` 的 FK 不需要重建。
2. **零行复制、零字节复制**：conformance 只 `ALTER TABLE … ADD` 与 `UPDATE … SET basename`，
   既有行留在原表；external 版本的 `object_key` 原样（borrowed 语义见 schema 契约 v2）。
3. **权限系统钉死边界**：runtime 角色对 `legacy.files` 只有 manifest 列权限——
   `asset_name` / `tenant_slug` / `path` 等业务列在 DB 层不可达（不是约定，是 `GRANT`）。
4. **open 门禁是硬性的**：baseline 上 `holtfs doctor` 的 layout 检查逐项 FAIL 并定位到
   table/column；fingerprint 未 claim 时 open 直接拒绝（split-brain 防护，schema 契约 v4）。
5. **write probes 兜底**：即使 catalog 检查全过，doctor 还会用真实 HoltFS mutation 在
   host 事务里试写并回滚，捕捉契约外约束的拒绝。

## 与生产接入的差异

本示例刻意简化：数据浅、单 schema、无 trigger/RLS、已有类型恰好兼容。legacy 行
（`parent_file_id IS NULL`）在接管后以 basename 出现在 `/` 下——存量路径原样保留，
不随真相源切换做批量 rename。真实接入的差异
与完整 runbook（inventory → shadow read → write fence → flip）属于宿主侧工程，不在
HoltFS 仓库内（`specs/feat/0014-db-layout-design.md` §11）。相关选择标准（什么时候选
managed、什么时候选 bound）见该 spec §2.1。
