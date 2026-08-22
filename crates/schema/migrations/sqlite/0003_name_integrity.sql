-- 契约 v3：SQLite 侧无 DDL 变更（见契约 v3 §2 与 D3-2）。
-- nodes.name 的控制字符拒绝由应用边界 WorkspacePath 保证；
-- 版本行使双方言的契约版本号保持一致。
INSERT OR IGNORE INTO holtfs_schema_migrations (version, applied_at, checksum)
VALUES (3, strftime('%Y-%m-%dT%H:%M:%fZ','now'), '$CHECKSUM$');
