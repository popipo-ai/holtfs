# examples/legacy-adoption —— 既有 PostgreSQL 文件表的 no-copy 接管（bound layout）

一个**公开、可复现**的验收 case（`specs/feat/0017-db-layout-review.md` §6 gate 8 +
`specs/feat/0021-adoption-scan-and-skill-design.md` §3 dogfood）：既有产品已有自己的
文件表与业务外键，要求 HoltFS 成为文件真相源，但**不复制行、不改主键、不动业务 FK**。
这就是 bound layout 的全部意义。

两个场景共用同一条 §2.1 流水线（scan → 提议 → provision → conformance + 两侧授权 →
verify → claim → doctor → 读写），全部从**裸 legacy baseline** 起步（无 managed
schema、无任何授权）：

```text
legacy baseline（场景一：flat 三表 + 业务 FK；场景二：单表挂内容，三种合规度）
  → holtfs adopt scan（白名单 catalog JSON：信号、规则判定、类型族；零字面量）
  → holtfs doctor（投票：逐项列出不合规点）
  → holtfs migrate up（managed 模式 provision：创建协调表，**不 claim**）
  → holtfs adopt verify（干跑门禁：fingerprint PENDING 为正常态）
      · 场景二已合规单表：catalog 先行 PASS（零 bound DDL）
      · 场景二平表：catalog FAIL → 宿主接受 additive conformance（含存量回填）
  → additive conformance + 两侧授权（含 control 只读收紧）
  → holtfs adopt verify（全 PASS，仅 fingerprint PENDING）
  → holtfs migrate up（bound 模式：claim layout fingerprint）
  → holtfs doctor（全部 PASS）→ holtfs sh（代表流程）
```

## 文件

| 文件 | 作用 |
|---|---|
| `sql/legacy_baseline.sql` | 场景一既有形态：flat `files`/`file_versions` 表 + 业务表 `assets` 直接 FK + 样例数据 |
| `sql/additive_conformance.sql` | 场景一原地合约化：树字段回填、extra-column insertability 修正、契约 CHECK、sibling 唯一索引、provenance 表、最小权限角色（含 control 只读 REVOKE） |
| `sql/current_only_baseline.sql` | 场景二三种合规度：`documents_compliant`（完整 profile，零 DDL 候选）、`documents_deficient`（平表，缺保留列/约束）、`documents_frozen`（宿主拒绝变更） |
| `sql/current_only_conformance.sql` | 场景二合约化：deficient 的 additive 列 + 宿主审阅的存量回填 + 条件约束 + 两侧授权（compliant 零 ALTER） |
| `holtfs.provision.yaml` / `holtfs.co-provision.yaml` | provision 配置（managed 模式 migrate：只建协调表，不 claim） |
| `holtfs.migrate.yaml` / `holtfs.co-migrate.yaml` | claim 配置（bound 模式 migrate：verify 通过后 claim fingerprint） |
| `holtfs.yaml` / `holtfs.co.yaml` | runtime 配置（最小权限角色 + bound layout；doctor/sh 用） |
| `layouts/*.bound.yaml` | verify 的 `--layout` 输入：场景一 full 档一份；场景二 current_only 三份（compliant/deficient/frozen） |
| `compose.yaml` | 便捷 PostgreSQL 17（`docker compose up -d`；端口 55432） |

一键自动化（等价命令序列，逐项断言）：`make example-legacy-adoption`。

## 步骤（手动，场景一 full 档）

```sh
# 1. 起 PG 并倒入 baseline
docker compose -f examples/legacy-adoption/compose.yaml up -d
docker exec -i $(docker compose -f examples/legacy-adoption/compose.yaml ps -q pg) \
  psql -U postgres < examples/legacy-adoption/sql/legacy_baseline.sql

# 2. scan：白名单结构化 catalog（LLM 的输入面；无原始定义/字面量）
cargo run -p holtfs-cli -- --json adopt scan \
  --operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
  --host-schema legacy

# 3. doctor 投票：列出所有不合规点（layout_catalog / layout_fingerprint 等 FAIL）
cargo run -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml || true

# 4. managed provision：只建协调表，不 claim（control 表存在但无 fingerprint 行）
cargo run -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.provision.yaml

# 5. 宿主应用原地合约化 + 最小权限角色（含 control 只读收紧）
docker exec -i $(docker compose -f examples/legacy-adoption/compose.yaml ps -q pg) \
  psql -U postgres < examples/legacy-adoption/sql/additive_conformance.sql

# 6. verify：全 PASS，仅 fingerprint PENDING（未 claim 是流程正常态，退出码 0）
cargo run -p holtfs-cli -- adopt verify \
  --operator-db postgres://postgres:postgres@127.0.0.1:55432/postgres \
  --layout examples/legacy-adoption/layouts/full.bound.yaml \
  --runtime-role holtfs_runtime --managed-schema holtfs

# 7. claim fingerprint（与 verify 验证过的提议相同的 bound layout）
cargo run -p holtfs-cli -- migrate up --config examples/legacy-adoption/holtfs.migrate.yaml

# 8. doctor 验收：全部 PASS
cargo run -p holtfs-cli -- doctor --config examples/legacy-adoption/holtfs.yaml

# 9. 代表流程（写、读、移动、审计；runtime 角色只有 manifest 列权限）
cargo run -p holtfs-cli -- sh --config examples/legacy-adoption/holtfs.yaml \
  --workspace aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa \
  -c "ls -l -- / && mkdir -p -- /docs && echo '接管后的第一次写入' > /docs/a.md && mv -- /docs/a.md /docs/b.md && cat -- /docs/b.md && log --last 5"
```

场景二（current_only）同构：baseline 换 `sql/current_only_baseline.sql`（schema
`legacy_co`），provision/claim/runtime 配置换 `holtfs.co-*.yaml`，verify 的 `--layout`
换 `layouts/co-*.bound.yaml`，`--runtime-role holtfs_runtime_co --managed-schema
holtfs_co`，sh 的 workspace 为 `bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb`。

## 证明点（验收判据）

1. **原 ID 与业务 FK 未动**：baseline 的 `files.id` / `file_versions.id` / `assets.file_id`
   在接管前后完全相同；`assets.file_id → files.id` 的 FK 不需要重建。
2. **零行复制、零字节复制**：conformance 只 `ALTER TABLE … ADD` 与 `UPDATE … SET`，
   既有行留在原表；external 版本的 `object_key` 原样（borrowed 语义见 schema 契约 v2）。
3. **provision / 授权 / verify / claim 顺序是硬的（R7）**：起步时 `holtfs` 与
   `holtfs_co` schema 不存在；managed 模式 migrate 后 `control` 表存在但 fingerprint
   行为零；授权只引用已创建对象；verify 全 PASS 后才 claim。
4. **current_only 的三种结局都是客观的（R8）**：`documents_compliant` 在任何 ALTER
   之前 verify 的 catalog 已 PASS（零 bound DDL 接管）；`documents_deficient` 先
   catalog FAIL，经宿主审阅的 additive conformance（含存量行回填——仅新增 nullable
   列不算满足契约）后通过；`documents_frozen` 永不合约化，verify 持续 FAIL =
   明确不可接管。
5. **权限系统钉死边界**：runtime 角色对 bound 表只有 manifest 列权限——业务列
   （`asset_name` / `tenant_slug` / `path` / `asset_label` / `tenant_note`）在 DB 层
   不可达（不是约定，是 `GRANT`）；`control` 对 runtime 只读（写 control 等于 claim
   权威，`GRANT ALL` 模板必须配 `REVOKE INSERT, UPDATE, DELETE, TRUNCATE`）。
6. **open 门禁是硬性的**：baseline 上 `holtfs doctor` 的 layout 检查逐项 FAIL 并定位到
   table/column；fingerprint 未 claim 时 open 直接拒绝（split-brain 防护，schema 契约 v4）。
7. **write probes 兜底**：即使 catalog 检查全过，doctor 还会用真实 HoltFS mutation 在
   host 事务里试写并回滚，捕捉契约外约束的拒绝。

## 与生产接入的差异

本示例刻意简化：数据浅、单 schema、无 trigger/RLS、已有类型恰好兼容。legacy 行
（`parent_file_id IS NULL`）在接管后以 basename 出现在 `/` 下——存量路径原样保留，
不随真相源切换做批量 rename。真实接入的差异
与完整 runbook（inventory → shadow read → write fence → flip）属于宿主侧工程，不在
HoltFS 仓库内（`specs/feat/0014-db-layout-design.md` §11）。相关选择标准（什么时候选
managed、什么时候选 bound、什么时候 current_only）见该 spec §2.1 与
[`skills/holtfs-adoption/`](../../skills/holtfs-adoption/SKILL.md) 的四结局决策。
