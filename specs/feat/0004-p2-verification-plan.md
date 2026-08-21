# P2 验证计划 —— 状态机、对象一致性、CLI 与升级

Status: Implemented · Owner: holtfs 团队 · Last updated: 2026-08-20

## 1. 验证原则

P2 的验收对象是失败窗口，不是方法数量。每个场景必须同时断言：公开结果、DB 可见状态、op log、对象引用/孤儿状态、重放结果。adapter 行为函数必须参数化跑遍 db{sqlite,pg} × storage{memory,local,s3}，不得复制成六套易漂移测试。

## 2. Schema v2

| ID | 场景 | 断言 |
|---|---|---|
| S2-01 | empty → migrate v2 两次 | 首次 applied=[1,2]，第二次为空；verify 无 drift |
| S2-02 | v1 fixture → v2 | 既有全部 P1 数据可读；每个 revision 有 verified+managed metadata |
| S2-03 | migration 中断后重跑 | 所有 CREATE/回填/版本行幂等，无重复对象错误 |
| S2-04 | 手改新增列/索引/checksum | verify 逐项报告 drift，不只相信 version=2 |
| S2-05 | runtime 打开 v1 | `schema_version_too_old`，DB 无 DDL 变化 |

## 3. Staging DB 状态机（双方言同函数）

| ID | 场景 | 断言 |
|---|---|---|
| ST-01 | begin + append write/mkdir/move/delete/restore | ordinal 稳定；nodes/revisions/op_log 未变化 |
| ST-02 | commit 多 op | 全部结果一次可见；per-op log + 单 commit marker；session/result committed |
| ST-03 | 中间 CAS 失败 | 所有 op 回滚、无 log、session 仍 open |
| ST-04 | 中间路径/配额失败 | 同上，错误码/路径/constraint 稳定 |
| ST-05 | append 同 op_id 同/异 payload | 同 payload 返回首次 record；异 payload `idempotency_conflict` |
| ST-06 | commit 重放/并发 commit | 所有调用返回同一 result；只存在一组 mutation/log |
| ST-07 | abort 重放 | 状态保持 aborted；commit 返回 conflict |
| ST-08 | 过期 session | commit 被拒绝；expire 幂等转 aborted |
| ST-09 | staged 新目录下写文件 | commit 前完全不可解析；commit 后父子树正确 |
| ST-10 | staged external DB 失败 | content 对象受 lease/grace 保护，revision 不悬空 |

## 4. Storage 与浏览器直传

| ID | 场景 | 后端/断言 |
|---|---|---|
| O2-01 | put→head→stream→range→copy→list-stream→delete | memory/local/s3 同一行为 |
| O2-02 | copy 覆盖与 not-found | 三后端错误码一致 |
| O2-03 | local symlink escape | head/stream/copy/list 全部拒绝，不泄露根外内容 |
| UP-01 | request→真实 HTTP PUT→finalize→read | S3/MinIO；hash/size/正文一致，staging 清理 |
| UP-02 | memory/local request | `unsupported`，不返回伪 URL |
| UP-03 | hash mismatch / size mismatch | 无 node/revision/log；request 仍 pending 至 abort/expiry |
| UP-04 | finalize 并发/重放 | 返回首次 result；revision/log 各一份 |
| UP-05 | DB commit 成功、staging delete 失败注入 | API 返回 committed；GC 后续收敛 staging orphan |
| UP-06 | 过期 ticket | finalize 拒绝；GC 在 grace 后可删 staging object |

## 5. Adopt 与 revision metadata

| ID | 场景 | 断言 |
|---|---|---|
| AD-01 | Verify adopt | 不 copy；流式 hash/size；borrowed+verified；read 正常 |
| AD-02 | Declare adopt | HEAD size 匹配；borrowed+declared；stat/log 如实暴露 |
| AD-03 | Declare size 错 / key 不存在 | 无 DB mutation，结构化错误 |
| AD-04 | adopt `content/`/`staging/` | 边界立即拒绝 |
| AD-05 | CAS 与 idempotency | 与普通 write 同语义；异指纹冲突 |
| AD-06 | GC 运行 | borrowed object 永不列为 delete candidate |

## 6. Orphan GC

| ID | 场景 | 断言 |
|---|---|---|
| GC-01 | 老 content orphan | dry-run 只报告；execute 删除 |
| GC-02 | committed revision 引用 | 不删 |
| GC-03 | open staged op 引用 | 不删 |
| GC-04 | pending upload staging key | 不删 |
| GC-05 | 未过期/已过期 lease | 前者不删；后者且无其他引用时可删 |
| GC-06 | 新对象未过 grace | 不查询删除或不删 |
| GC-07 | 删除部分失败 | 继续剩余对象，report 精确列出失败 |
| GC-08 | 大于 batch 的对象集 | 分批参数绑定；峰值内存不随 bucket 全量线性增长 |
| GC-09 | 保留前缀外对象 | 从不枚举、从不删除 |
| GC-10 | GC 与 finalize/commit 并发 | lease/pending/open 引用保证已提交 revision 不悬空 |

## 7. Limits、facade 与 CLI

| ID | 场景 | 断言 |
|---|---|---|
| L2-01 | file/node/find/grep limits | 边界值成功，越界 structured quota error；并发 create 不越节点上限 |
| L2-02 | grep/operation timeout | future 被取消，后续调用可用，无部分 DB commit |
| F2-01 | facade open v2 | 只读检查后正确装配全部 backend |
| F2-02 | config YAML/env/flag | flag > env > YAML；非法值早失败；Debug/错误无 secret |
| C2-01 | migrate status/up/dry-run | SQLite 零依赖 + PG17；dry-run 无 DDL |
| C2-02 | doctor healthy | PG17+MinIO 全检查 pass；throwaway 对象清理 |
| C2-03 | doctor failures | schema drift/bucket missing/PG<15 为 fail；trgm/超额权限为明确 warning |
| C2-04 | demo | 零依赖完整 L1 流程，输出稳定且重复运行成功 |
| C2-05 | `--json` 与退出码 | JSON schema/单行错误稳定，无凭证与原始 SQL |

`max_output_bytes` 在 P2 完成配置解析与构造验证，但 P2 没有输出命令执行面；实际输出截断归 P3 shell/执行器验证，不能用 CLI 运维命令伪装成已覆盖。

## 8. 自动化证据映射

| IDs | 自动化证据 |
|---|---|
| S2-01..S2-04 | `holtfs-schema` 的 `sqlite_migrate_is_idempotent_and_verifies`、`sqlite_upgrades_v1_and_backfills_revision_metadata`、`sqlite_v2_migration_resumes_after_version_row_is_lost`、shape/checksum drift 测试；`contract_matrix::verify_postgres_v1_upgrade` 在真实 PG17 重复验证升级数据与 metadata |
| S2-05、F2-01 | `crates/facade/tests/open.rs` 断言只读 open 拒绝 v1/缺失 schema 且不执行 DDL，显式 migration 后可打开；六组合矩阵验证全部 DB/storage 装配行为 |
| ST-01..ST-10 | `contract_matrix::{db_v2_staging_commit_contract,db_v2_staging_rollback_contract,db_v2_staging_path_rollback_contract,db_v2_staging_expiry_contract,db_v2_reference_contract}` 与 `l1_staging_contract`；同一函数跑双方言和六种组合，覆盖异载荷、并发重放、CAS/路径/配额原子回滚及 lease 保护 |
| O2-01..O2-03 | `contract_matrix::{storage_read_contract,storage_copy_and_list_contract,storage_boundary_contract}` 跑三后端；`crates/storage/tests/contract.rs::local_fs_streaming_surfaces_reject_symlink_escape` 覆盖 local 全流式边界 |
| UP-01..UP-06 | `contract_matrix::{db_v2_upload_commit_contract,db_v2_upload_terminal_contract,l1_successful_upload_contract,l1_mismatched_upload_contract,l1_expired_upload_gc_contract,l1_cleanup_failure_gc_contract}`；S3 使用真实 MinIO HTTP PUT，memory/local 断言 `unsupported` |
| AD-01..AD-06 | `contract_matrix::{l1_adopt_contract,db_v2_reference_contract}` 覆盖 verify/declare、错误 key/size、保留前缀、CAS/幂等、borrowed GC 保护 |
| GC-01..GC-10 | `contract_matrix::{db_v2_reference_contract,db_v2_reference_batch_contract,l1_gc_contract,l1_expired_upload_gc_contract,l1_cleanup_failure_gc_contract}`；2-item batch + 5 orphan fixture 证明跨批继续与逐项失败报告，在途保护窗口由 pending/open/lease 引用覆盖 |
| L2-01..L2-02 | `contract_matrix::{l1_file_and_direct_node_limits,l1_concurrent_node_limit_contract,l1_staged_node_limit,l1_search_limits}` 在六组合覆盖严格节点并发上限和各数据配额；`holtfs_core::fs` 单测覆盖双 timeout 取严、future 取消、结构化 retryable error 与后续调用 |
| F2-02 | `holtfs_cli::config::tests` 覆盖 flag > env > YAML、非法值与 secret redaction；配置构造在 CLI/doctor 与六组合装配中继续验证 |
| C2-01..C2-05 | `crates/cli/tests/cli.rs` 覆盖 parser/help、纯 dry-run、SQLite migrate/status/doctor、可重复 demo；`doctor_contract.rs` 在真实 PG17+MinIO 覆盖 migrate、presign、权限/index warning、drift 与错误 bucket，并经 `verify_storage_integrity_detection`（`CorruptGetStorage` 在读路径注入字节级损坏）证明 doctor 检出内容 hash mismatch；CLI 单测覆盖 PG<15 分类、稳定退出码和顶层错误脱敏 |

六组合与真实端点测试统一由 `make test-contract` 接线，Docker 不可用时测试直接失败，不会静默跳过。

## 9. 门禁与验收命令

每轮 Rust 实现至少执行对应 crate 测试；adapter/storage/schema 收口必须执行：

```text
make build
make test
make fmt-check
make clippy
make clippy-strict
make doc
make test-contract
make audit
make deny
make typos
```

最终可用性验收额外执行：

1. SQLite 文件库：migrate status → up → status → doctor → demo。
2. PostgreSQL 17 + MinIO：migrate → doctor → presigned upload/finalize/read → multi-op staging commit → adopt/read → GC dry-run/execute。
3. `git diff --check`、文档链接检查、独立发布词扫描、`cargo tree` 分层检查。

## 10. Exit criteria

- 本计划全部 ID 有自动化测试或明确的真实端点验收记录；
- 六组合约矩阵全绿且 Docker 缺失时明确失败；
- anchor/schema/impl plan/CLI help/README 无能力漂移；
- code review 无 P0/P1 回归、无未处理高优先级问题；
- `0003-p2-staging-cli-impl-plan.md` 与本文件 Status 转 Implemented。
