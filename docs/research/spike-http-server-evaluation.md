# Spike：HTTP server 形态评估

> 日期：2026-09-29（补写。DEFER 结论在 P0 边界冻结（0001 §2 OUT 清单）与 P5 规划期形成，0012 D3 与 THREAT_MODEL 网络面占位节均已引用本 memo；当时只落了结论未落推理，本文件把评估推理固化，使引用可解析）
>
> 状态：DECIDED — DEFER（v1.x 不提供 HTTP server 形态）
>
> 问题：HoltFS 是否应在进程内库与四语言 SDK 之外，提供一个独立部署的 HTTP server 形态？

## 结论

**不提供，暂缓（DEFER）。** 三条理由，按权重排序：

1. **结构性失能**：HTTP 形态在结构上拿不到「与业务表同一事务域」这条核心差异化。同事务域只在 Rust 进程内经 `OpCtx.tx` 可达（[spike-external-transaction-handle](./spike-external-transaction-handle.md)：FFI 边界已拿不到，跨网络进程更不可能）。一旦变成远程服务，HoltFS 对基线对手「自建 files 表 + 直传 S3」的整套论证（同事务提交、行级多租户、零部署）全部失效——退化为又一个远程文件 API，且还是功能刻意收窄的那种。
2. **定位冲突**：HoltFS 是进程内能力沙箱库（[ADR-0001](../adr/0001-library-not-mount.md)）。server 形态引入部署、网络监听、认证、限流、传输加密等一整套网络面威胁，而安全策略体系明确不定义网络面（[0012](../specs/feat/0012-security-policy-design.md) D3）。同一理由已在 [spike-go-sdk-ffi](./spike-go-sdk-ffi.md) 中拒绝过 HTTP/sidecar 作为 Go SDK 的交付形态（「引入部署、网络与鉴权边界，偏离 v1 嵌入式库定位」）。
3. **需求证据不足**：跨语言消费需求已由 Rust/Go/Node/Python 四语言 SDK 覆盖（各自进程内嵌入，共享同一 Rust core）。评估时没有发现任何「只能由 HTTP 形态满足」的真实集成场景——所有假想场景都能由「对应语言 SDK + staging saga 事务故事」承接。

## 分析

### 能力对照

| 能力 | 进程内库（现状） | HTTP server 形态 |
|---|---|---|
| 与业务表同一事务域 | ✅（Rust，`OpCtx.tx`） | ❌ 结构性不可得 |
| 事务故事（FFI/远程） | staging saga | staging saga（不变） |
| 多语言消费 | 四语言 SDK parity | 任意 HTTP client（优势） |
| 部署成本 | 零（嵌入宿主进程） | 独立服务、HA、升级兼容 |
| 攻击面 | 进程内 API 边界 | 新增完整网络面 |
| 多租户隔离 | 行级（workspace_id 在查询条件里） | 需重做认证与租户路由层 |

### 边界声明（即使未来重启也成立）

- HTTP server 若出现，它只是「**另一个宿主**」——消费公开 facade/SDK surface，不得为 server 形态开后门（裸 SQL、绕过 Limits、扩大写操作集均被红线禁止）。
- server 形态同样不能提供「与调用方业务表同事务」——跨进程不存在该语义，产品表述不得暗示它能。

## 重新评估触发器（GO 条件）

满足任一条件时开新评估（先补 THREAT_MODEL 网络面章节——认证/限流/传输加密/多租户隔离，再以新 ADR supersede 本结论，最后才做设计）：

1. 出现真实集成方，其架构无法嵌入四语言 SDK 中的任何一个（语言生态之外，或组织策略禁止服务直连 DB），且明确接受 staging saga 作为事务故事；
2. 产品方向出现托管服务形态（HoltFS 作为多租户服务而非库交付）；
3. 四语言 SDK 的 parity 维护成本被证明超过「一套 HTTP API + 各语言薄 client」的维护成本。

## 参考

- [ADR-0001](../adr/0001-library-not-mount.md)（库而非挂载/服务的定位）
- [0001-holtfs-design](../specs/feat/0001-holtfs-design.md) §2（v1 边界 OUT：HTTP server 留 v2 评估）、§4.1（事务能力不扩张）、§12（P5：HTTP server 评估）
- [spike-external-transaction-handle](./spike-external-transaction-handle.md)（同事务域的边界证据）
- [spike-go-sdk-ffi](./spike-go-sdk-ffi.md)（HTTP/sidecar 作为 SDK 交付形态的同理拒绝）
- [0012-security-policy-design](../specs/feat/0012-security-policy-design.md) D3（网络面威胁留占位节，按本 memo 的 GO 条件重启）
- [THREAT_MODEL.md](../THREAT_MODEL.md)「未来的网络形态」占位节
