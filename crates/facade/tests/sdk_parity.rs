//! Shared SDK facade parity fixture executed through the native Rust API.

use std::{num::NonZeroUsize, time::Duration};

use bytes::Bytes;
use holtfs::{
    Actor, AdoptMode, DbConfig, ErrorCode, FsConfig, GcOptions, Shell, StorageBackend,
    StorageConfig, UndoOpts, WorkspacePath, WriteOpts, open_with_migration,
};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContractFixture {
    version: u32,
    workspace_id: Uuid,
    actor: String,
    directory: String,
    file: String,
    empty_file: String,
    missing_path: String,
    invalid_paths: Vec<String>,
    content_bytes: Vec<u8>,
    mime_type: String,
    shell_source: String,
    not_found_code: String,
    unsupported_code: String,
    invalid_input_code: String,
    invalid_path_code: String,
    upload_path: String,
    borrowed_path: String,
    borrowed_key: String,
    borrowed_content_bytes: Vec<u8>,
    reserved_adopt_path: String,
    reserved_adopt_key: String,
    orphan_key: String,
    orphan_content_bytes: Vec<u8>,
    undo_path: String,
    undo_content_bytes: Vec<u8>,
    undo_replacement_bytes: Vec<u8>,
    undo_reverted_count: usize,
    /// 0015：OSS storage config parity（各 SDK encode 同一 FFI 形状；sdk-ffi 测试逐字段断言）。
    oss_storage_config: serde_json::Value,
}

fn fixture() -> ContractFixture {
    serde_json::from_str(include_str!("../../../sdk-contract/fixture-v1.json"))
        .expect("valid shared SDK contract fixture")
}

fn path(value: &str) -> WorkspacePath {
    WorkspacePath::new(value).expect("valid fixture path")
}

#[tokio::test]
async fn shared_sdk_facade_contract() {
    let fixture = fixture();
    assert_eq!(fixture.version, 1);
    // 0015：OSS storage config 块在四语言 runner 中均被断言（sdk-ffi 测试逐字段
    // roundtrip 经 FFI 到 FsConfig）；此处钉住 fixture 必填键，防止 fixture 漂移。
    for required in [
        "endpoint",
        "bucket",
        "access_key_id",
        "access_key_secret",
        "managed_prefix",
        "addressing_style",
    ] {
        assert!(
            fixture.oss_storage_config.get(required).is_some(),
            "fixture oss_storage_config is missing {required}"
        );
    }
    let database_url = format!(
        "sqlite:file:holtfs_sdk_parity_{}?mode=memory&cache=shared",
        Uuid::new_v4().simple()
    );
    let config = FsConfig::builder()
        .db(DbConfig::builder().url(database_url).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let filesystem = open_with_migration(
        config,
        fixture.workspace_id,
        Actor::agent(&fixture.actor, "fixture-v1").expect("valid actor"),
    )
    .await
    .expect("open fixture workspace");

    filesystem
        .mkdir(&path(&fixture.directory), true)
        .await
        .expect("create fixture directory");
    filesystem
        .write(
            &path(&fixture.file),
            Bytes::from(fixture.content_bytes.clone()),
            WriteOpts::new().with_mime_type(&fixture.mime_type),
        )
        .await
        .expect("write fixture content");
    let content = filesystem
        .read(&path(&fixture.file))
        .await
        .expect("read fixture content");
    assert_eq!(&content.data[..], fixture.content_bytes);
    assert_eq!(content.mime_type, fixture.mime_type);

    // FFI-01：空 buffer 的无损 round trip
    filesystem
        .write(
            &path(&fixture.empty_file),
            Bytes::new(),
            WriteOpts::new().with_mime_type(&fixture.mime_type),
        )
        .await
        .expect("write empty fixture content");
    let empty = filesystem
        .read(&path(&fixture.empty_file))
        .await
        .expect("read empty fixture content");
    assert!(empty.data.is_empty());
    assert_eq!(empty.mime_type, fixture.mime_type);

    let missing = filesystem
        .read(&path(&fixture.missing_path))
        .await
        .expect_err("fixture missing path must fail");
    assert_eq!(missing.code.as_str(), fixture.not_found_code);
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(missing.path.as_deref(), Some(fixture.missing_path.as_str()));

    for invalid_path in &fixture.invalid_paths {
        let error = WorkspacePath::new(invalid_path)
            .expect_err("fixture invalid path must be rejected before I/O");
        assert_eq!(error.code.as_str(), fixture.invalid_path_code);
    }

    // INV-3：退化的 grep pattern 在四端必须映射到同一 code + constraint。
    for pattern in ["", "need\nle"] {
        let error = filesystem
            .grep(&WorkspacePath::root(), pattern, false)
            .await
            .expect_err("degenerate grep pattern must be rejected");
        assert_eq!(error.code.as_str(), fixture.invalid_input_code);
        assert_eq!(error.constraint.as_deref(), Some("grep_pattern"));
        assert!(!error.retryable);
    }

    // INV-1b：actor 的控制字符拒绝与路径同源，四端共享同一结构化形状。
    let actor_error = Actor::agent("session\nforged", "turn")
        .expect_err("control characters in actor must be rejected");
    assert_eq!(actor_error.code.as_str(), fixture.invalid_input_code);
    assert_eq!(actor_error.constraint.as_deref(), Some("actor"));

    // 0013 parity：savepoint → 写批 → undo_to → 报告形状四端一致。
    assert_savepoint_undo_contract(&filesystem, &fixture).await;

    let execution = Shell::new(filesystem)
        .expect("built-in command catalog")
        .exec(&fixture.shell_source)
        .await;
    assert_eq!(execution.status, 0, "{}", execution.stderr);
    assert_eq!(&execution.stdout[..], fixture.content_bytes);
    assert!(execution.stderr.is_empty());
}

async fn assert_savepoint_undo_contract(
    filesystem: &holtfs::WorkspaceFs,
    fixture: &ContractFixture,
) {
    let savepoint = filesystem
        .savepoint()
        .await
        .expect("read fixture watermark");
    assert_eq!(savepoint.workspace, fixture.workspace_id);
    filesystem
        .write(
            &path(&fixture.undo_path),
            Bytes::from(fixture.undo_content_bytes.clone()),
            WriteOpts::new().with_mime_type(&fixture.mime_type),
        )
        .await
        .expect("write undo fixture content");
    filesystem
        .write(
            &path(&fixture.undo_path),
            Bytes::from(fixture.undo_replacement_bytes.clone()),
            WriteOpts::new().with_mime_type(&fixture.mime_type),
        )
        .await
        .expect("rewrite undo fixture content");
    let undo_options = UndoOpts::new().with_idempotency_key("rust-undo-parity");
    let report = filesystem
        .undo_to(&savepoint, undo_options.clone())
        .await
        .expect("undo fixture batch");
    assert!(report.completed);
    assert!(report.conflicts.is_empty());
    assert_eq!(report.reverted.len(), fixture.undo_reverted_count);
    for reverted in &report.reverted {
        assert!(reverted.node_id.is_some());
        assert!(
            reverted
                .compensation_idempotency_key
                .as_deref()
                .is_some_and(|key| key.starts_with("rust-undo-parity:undo-comp:"))
        );
    }
    let replayed = filesystem
        .undo_to(&savepoint, undo_options)
        .await
        .expect("replay fixture undo batch");
    assert_eq!(replayed, report);
    let undone = filesystem
        .read(&path(&fixture.undo_path))
        .await
        .expect_err("undone fixture path must be gone");
    assert_eq!(undone.code.as_str(), fixture.not_found_code);
    let intact = filesystem
        .read(&path(&fixture.file))
        .await
        .expect("pre-watermark fixture content must survive undo");
    assert_eq!(&intact.data[..], fixture.content_bytes);
}

#[tokio::test]
async fn shared_sdk_storage_lifecycle_contract() {
    let fixture = fixture();
    let temporary = tempfile::tempdir().expect("create lifecycle fixture directory");
    write_object_fixture(
        temporary.path(),
        &fixture.borrowed_key,
        &fixture.borrowed_content_bytes,
    )
    .await;
    write_object_fixture(
        temporary.path(),
        &fixture.orphan_key,
        &fixture.orphan_content_bytes,
    )
    .await;
    let database_path = temporary.path().join("lifecycle.db");
    let config = FsConfig::builder()
        .db(DbConfig::builder()
            .url(format!("sqlite://{}?mode=rwc", database_path.display()))
            .build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::LocalFs {
                    root: temporary.path().display().to_string(),
                })
                .build(),
        )
        .inline_threshold(1)
        .build();
    let filesystem = open_with_migration(
        config,
        fixture.workspace_id,
        Actor::agent(&fixture.actor, "fixture-v1-lifecycle").expect("valid actor"),
    )
    .await
    .expect("open local lifecycle fixture");
    filesystem
        .mkdir(&path(&fixture.directory), true)
        .await
        .expect("create lifecycle fixture directory");
    assert_upload_and_adopt_contract(&filesystem, &fixture).await;

    tokio::time::sleep(Duration::from_millis(2)).await;
    let batch_size = NonZeroUsize::new(16).expect("non-zero fixture batch size");
    let dry_run = filesystem
        .gc_orphans(
            GcOptions::new(Duration::from_nanos(1), batch_size, true)
                .expect("valid dry-run options"),
        )
        .await
        .expect("dry-run fixture GC");
    assert!(dry_run.would_delete_keys.contains(&fixture.orphan_key));
    let report = filesystem
        .gc_orphans(
            GcOptions::new(Duration::from_nanos(1), batch_size, false)
                .expect("valid execute options"),
        )
        .await
        .expect("execute fixture GC");
    assert!(report.deleted_keys.contains(&fixture.orphan_key));
    assert!(
        tokio::fs::try_exists(temporary.path().join(&fixture.orphan_key))
            .await
            .is_ok_and(|exists| !exists)
    );
    filesystem
        .read(&path(&fixture.borrowed_path))
        .await
        .expect("borrowed object must survive managed GC");
}

async fn assert_upload_and_adopt_contract(
    filesystem: &holtfs::WorkspaceFs,
    fixture: &ContractFixture,
) {
    let upload_hash = fixture
        .orphan_key
        .strip_prefix("content/")
        .expect("fixture orphan uses managed prefix");
    let upload = filesystem
        .request_upload(
            &path(&fixture.upload_path),
            upload_hash,
            u64::try_from(fixture.orphan_content_bytes.len()).expect("fixture size fits u64"),
            &fixture.mime_type,
            Duration::from_mins(1),
            WriteOpts::new(),
        )
        .await
        .expect_err("local storage must reject browser upload");
    assert_eq!(upload.code.as_str(), fixture.unsupported_code);

    filesystem
        .adopt(
            &path(&fixture.borrowed_path),
            &fixture.borrowed_key,
            AdoptMode::Verify,
            WriteOpts::new().with_mime_type(&fixture.mime_type),
        )
        .await
        .expect("adopt fixture object");
    let borrowed = filesystem
        .read(&path(&fixture.borrowed_path))
        .await
        .expect("read adopted fixture object");
    assert_eq!(&borrowed.data[..], fixture.borrowed_content_bytes);

    let reserved = filesystem
        .adopt(
            &path(&fixture.reserved_adopt_path),
            &fixture.reserved_adopt_key,
            AdoptMode::Declare {
                sha256: "a".repeat(64),
                size_bytes: 1,
            },
            WriteOpts::new(),
        )
        .await
        .expect_err("reserved managed prefix must be rejected");
    assert_eq!(reserved.code.as_str(), fixture.invalid_input_code);
}

async fn write_object_fixture(root: &std::path::Path, key: &str, content: &[u8]) {
    let object_path = root.join(key);
    let parent = object_path.parent().expect("fixture object has parent");
    tokio::fs::create_dir_all(parent)
        .await
        .expect("create fixture object directory");
    tokio::fs::write(object_path, content)
        .await
        .expect("write fixture object");
}
