-- 契约 v3：nodes.name 禁止 C0 控制字符与 DEL。
-- NUL 不在字符类中：PostgreSQL 的 TEXT 类型在输入层即拒绝 NUL
-- （见 v1 决策 D1a），把 \x00 写进正则字面量会在 DDL 执行期报错。
ALTER TABLE holtfs.nodes
    ADD CONSTRAINT nodes_name_no_control_chars
    CHECK (name !~ '[\x01-\x1F\x7F]');

INSERT INTO holtfs.schema_migrations (version, applied_at, checksum)
VALUES (3, now(), '$CHECKSUM$')
ON CONFLICT (version) DO NOTHING;
