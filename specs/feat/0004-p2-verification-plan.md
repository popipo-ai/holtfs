# P2 验证计划 —— 状态机、对象一致性、CLI 与升级

Status: Draft · Owner: holtfs 团队 · Last updated: 2026-08-20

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
| L2-01 | file/node/find/grep/output limits | 边界值成功，越界 structured quota error；并发 create 不越节点上限 |
| L2-02 | grep/operation timeout | future 被取消，后续调用可用，无部分 DB commit |
| F2-01 | facade open v2 | 只读检查后正确装配全部 backend |
| F2-02 | config YAML/env/flag | flag > env > YAML；非法值早失败；Debug/错误无 secret |
| C2-01 | migrate status/up/dry-run | SQLite 零依赖 + PG17；dry-run 无 DDL |
| C2-02 | doctor healthy | PG17+MinIO 全检查 pass；throwaway 对象清理 |
| C2-03 | doctor failures | schema drift/bucket missing/PG<15 为 fail；trgm/超额权限为明确 warning |
| C2-04 | demo | 零依赖完整 L1 流程，输出稳定且重复运行成功 |
| C2-05 | `--json` 与退出码 | JSON schema/单行错误稳定，无凭证与原始 SQL |

## 8. 门禁与验收命令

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

## 9. Exit criteria

- 本计划全部 ID 有自动化测试或明确的真实端点验收记录；
- 六组合约矩阵全绿且 Docker 缺失时明确失败；
- anchor/schema/impl plan/CLI help/README 无能力漂移；
- code review 无 P0/P1 回归、无未处理高优先级问题；
- `0003-p2-staging-cli-impl-plan.md` 与本文件 Status 转 Implemented。
