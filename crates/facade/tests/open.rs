//! Facade opening and provisioning boundaries.

use holtfs::{
    Actor, DbConfig, ErrorCode, FsConfig, StorageBackend, StorageConfig, WorkspacePath, open,
    open_with_migration,
};
use sqlx::{Connection as _, Executor as _};
use uuid::Uuid;

fn sqlite_config(url: String) -> FsConfig {
    FsConfig::builder()
        .db(DbConfig::builder().url(url).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build()
}

fn file_url(file: &tempfile::NamedTempFile) -> String {
    format!("sqlite://{}", file.path().display())
}

#[tokio::test]
async fn open_rejects_v1_without_mutating_it_then_migration_opens() {
    sqlx::any::install_default_drivers();
    let file = tempfile::NamedTempFile::new().expect("temporary SQLite file");
    let url = file_url(&file);
    let mut connection = sqlx::AnyConnection::connect(&url)
        .await
        .expect("connect fixture");
    holtfs_schema::migrate(&mut connection, holtfs::Dialect::Sqlite, "holtfs")
        .await
        .expect("migrate fixture");
    connection
        .execute("DELETE FROM holtfs_schema_migrations WHERE version=2")
        .await
        .expect("mark fixture as v1");
    drop(connection);

    let error = open(
        sqlite_config(url.clone()),
        Uuid::new_v4(),
        Actor::agent("facade-open", "readonly"),
    )
    .await
    .expect_err("read-only open must reject v1");
    assert_eq!(error.code, ErrorCode::SchemaVersionTooOld);

    let mut connection = sqlx::AnyConnection::connect(&url)
        .await
        .expect("reconnect fixture");
    assert_eq!(
        holtfs_schema::schema_version(&mut connection, holtfs::Dialect::Sqlite, "holtfs")
            .await
            .expect("read version after rejected open"),
        1,
        "read-only open must not execute DDL or alter migration state"
    );
    drop(connection);

    let filesystem = open_with_migration(
        sqlite_config(url),
        Uuid::new_v4(),
        Actor::agent("facade-open", "migrate"),
    )
    .await
    .expect("migration convenience should open v2");
    filesystem
        .mkdir(&WorkspacePath::new("/ready").expect("valid path"), false)
        .await
        .expect("opened facade should be usable");
}

#[tokio::test]
async fn open_reports_missing_schema_without_provisioning() {
    let file = tempfile::NamedTempFile::new().expect("temporary SQLite file");
    let error = open(
        sqlite_config(file_url(&file)),
        Uuid::new_v4(),
        Actor::agent("facade-open", "missing"),
    )
    .await
    .expect_err("empty database must not be provisioned by open");
    assert_eq!(error.code, ErrorCode::SchemaMissing);
}

#[tokio::test]
async fn open_rejects_isolated_memory_url_with_actionable_hint() {
    let error = open_with_migration(
        sqlite_config("sqlite::memory:".to_string()),
        Uuid::new_v4(),
        Actor::agent("facade-open", "memory"),
    )
    .await
    .expect_err("isolated memory database cannot cross facade connections");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert!(
        error
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("cache=shared"))
    );
}
