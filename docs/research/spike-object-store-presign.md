# Spike: `object_store` presign 对 S3 兼容存储的兼容性

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Outcome: **PASS**

## Question

HoltFS 的写一致性流程（staging → finalize）与浏览器直传三步流程（§14）都建立在 `StorageAdapter::presign_put/presign_get` 之上。候选实现底座 `object_store` crate 的 AWS adapter（v0.12）提供 `Signer::signed_url`。待验证：**对非 AWS 的 S3 兼容端点**（MinIO、Supabase Storage，以及按文档推定的 R2/OSS），presign GET/PUT 是否真的可用——很多 S3 兼容实现对 SigV4 的支持不完整（只支持 header 签名、不支持 query-string presign，或反之）。

若无解：`object_store` 不能作为统一底座，presign 需自研 SigV4 签名（`holtfs-storage` 体积与风险显著增加）。

## Method

独立 crate `/tmp/holtfs-spikes/object-store-presign/`，rustc 1.95.0 / object_store 0.12.5（features: `aws`）/ tokio。两个真实端点：

1. **MinIO**（docker `minio/minio:latest`，本地 :9500，path-style）——代表自建 S3 兼容存储。
2. **Supabase Storage**（本地 supabase 全套，`storage-api` v1.35.3 经 Kong，S3 协议端点 `:54421/storage/v1/s3`，region `local`）——代表目标用户的主力托管平台。

每个端点测：put/get roundtrip、`signed_url(GET)` 生成并用无凭证 HTTP 客户端取回内容、`signed_url(PUT)` 直传后读回校验、range read、list 前缀（孤儿 GC 原语）、URL 携带 `X-Amz-Expires`。

## Findings

1. ✅ **MinIO 全绿（7/7）**：put/get、presign GET（200，内容一致）、presign PUT（200，读回一致）、range read、list 前缀、URL 含 `X-Amz-Expires=600`。

   ```text
   == 1. put + get roundtrip ==            [PASS]
   == 2. presign GET (signed_url) ==       [PASS] fetches content
   == 3. presign PUT (signed_url) ==       [PASS] accepted / content roundtrip
   == 4. range read ==                     [PASS]
   == 5. list prefix ==                    [PASS]
   == 6. X-Amz-Expires present ==          [PASS]
   ```

2. ✅ **Supabase Storage 全绿**：put 成功、`signed_url(GET)` 200、`signed_url(PUT)` 200 且读回内容一致。这直接打通两件事：(a) 设计文档 §14 的「浏览器直传三步流程」在 Supabase 上可行（presign PUT 直传 → 回调转 committed）；(b) quickstart 的主打组合「Supabase + R2」的前半。
3. ⚠️ **MinIO 需 path-style**（`with_virtual_hosted_style_request(false)`），virtual-host 风格会 404——adapter 文档必须标注：S3 兼容端点（MinIO/OSS/部分自建）一律 path-style；Supabase Storage 同样用了 path-style。
4. ⚠️ **桶必须预先存在**：`object_store` 不提供 create_bucket，MinIO/Supabase 都返回 `NoSuchBucket`。`holtfs doctor` 应检测桶存在性并报「桶不存在」而非透传原始 404 XML（接入附录 A 的错误脱敏/可读化清单）。
5. ⚠️ **R2 / 阿里云 OSS 未实测**（无凭证）。R2 的 SigV4 兼容度公开记录良好（S3 API 兼容是官方卖点），OSS 需走其 S3 兼容端点且可能有签名细节差异——列为 P2 首个真实凭证环境下的回归项，不阻塞底座选型。

## Decision

**PASS。`object_store` 可作为 `holtfs-storage` 的统一底座**（含 presign），无需自研 SigV4。落地规则：

1. `StorageAdapter` 的 s3 实现直接包装 `object_store::aws`，**`with_virtual_hosted_style_request(false)` 为默认**（面向 S3 兼容端点）；虚拟主机风格仅在 endpoint 明确为 AWS 时启用。
2. `doctor` 增加两项检测：桶存在性（`HEAD` 或一次 list）、presign 冒烟（对一个 throwaway key 做 signed_url PUT + GET 并立即 delete）。
3. 浏览器直传三步流程（§14）的 presign PUT 环节已被本 spike 证明可行，P2 可直接按「申请 staging key presign PUT → 客户端直传 → 回调校验（size/hash）转 committed」设计。

## Risks identified

1. ⚠️ R2/OSS 未实测，首次拿到凭证后把本 spike 的两个 binary 换 endpoint 重跑即可回归。
2. ⚠️ `object_store` 的 `list` 是流式分页，大前缀下要控制内存（孤儿 GC 场景），P2 实现 sweeper 时注意用流式处理而非 collect 全部。
3. ⚠️ Supabase 本地实例与云实例的 S3 端点路径前缀（`/storage/v1/s3`）一致，但云实例的 region 配置不同，文档写清楚 endpoint/region 的对应关系。

## 复现

```bash
# MinIO
docker run -d -p 9500:9000 -e MINIO_ROOT_USER=minioadmin -e MINIO_ROOT_PASSWORD=minioadmin minio/minio server /data
# 建桶（mc 或任意 S3 客户端）
cd /tmp/holtfs-spikes/object-store-presign && cargo run            # MinIO: 7/7 PASS
cargo run --bin supabase        # Supabase Storage: put/sign GET 200
cargo run --bin supabase_put    # Supabase Storage: presign PUT 200 + roundtrip
```
