"use strict";

// OSS 配置变体的编码 parity（0023 D-impl-9）。本文件只加载纯 JS 的 dist/config.js——
// 原生模块（.node）不在本机时也能运行；完整客户端套件见 client.test.js。

const assert = require("node:assert/strict");
const test = require("node:test");

const { encodeConfig } = require("../dist/config.js");
const fixture = require("../../sdk-contract/fixture-v1.json");

// 0023 D-impl-9：oss 配置变体的 Node 编码（StorageConfig → NativeConfig）必须落在
// fixture 期望的逐键 FFI 投影上。
test("oss config encodes to the shared FFI projection", () => {
  const oss = fixture.oss_config;
  const projection = fixture.oss_ffi_projection;
  const encoded = encodeConfig({
    database: { url: "sqlite::memory:" },
    storage: {
      kind: "oss",
      endpoint: oss.endpoint,
      presignEndpoint: oss.presign_endpoint,
      bucket: oss.bucket,
      accessKeyId: oss.access_key_id,
      accessKeySecret: oss.access_key_secret,
      securityToken: oss.security_token,
      managedPrefix: oss.managed_prefix,
      addressingStyle: /** @type {const} */ ("path"),
      presignAddressingStyle: /** @type {const} */ ("cname"),
    },
  });
  const payload = JSON.parse(encoded.json);
  const observed = Object.fromEntries(
    ["storageKind", ...Object.keys(projection).filter((key) => key !== "storageKind")].map(
      (key) => [key, payload[key]],
    ),
  );
  assert.deepEqual(observed, projection);
});
