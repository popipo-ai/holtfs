//! Phase 5 container end-to-end：纯 SQL 扩展的**非 superuser** 安装与 `doctor` 验收
//! （`specs/feat/0025-pg-kernel-emitter-impl-plan` §6）。
//!
//! 两条真实容器路径：
//!
//! 1. `pg_tle`（Supabase `database.dev`）：`supabase/postgres` 镜像，平台 superuser 只做
//!    一次性基础设施（安装 `pg_tle`、建两个非 superuser 角色），随后由 `pgtle_admin` 成员
//!    `holtfs_installer` 注册并安装扩展，非 superuser `holtfs_runtime` 跑通端到端 操作链与 `holtfs
//!    doctor`；
//! 2. `pgext`（Pigsty 纯 SQL 扩展形态）：vanilla `postgres:17.6-alpine`，非 superuser 数据库 owner
//!    `holtfs_owner` 直接 `CREATE EXTENSION holtfs;`，非 superuser `holtfs_runtime`
//!    跑通同一操作链与 `holtfs doctor`。
//!
//! 两条路径都包含**授权前反证**（runtime 在被授权前调用 `capabilities()` 必须被 PG
//! 拒绝）与**权限收紧反证**（runtime 向 `holtfs.control` 写入必须返回 `42501`）。
//!
//! 全部用例 `#[ignore = "requires Docker"]`；本地运行需指向 Colima/Docker socket。

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use holtfs::{
    Actor, ConflictPolicy, ContentWriteResult, CurrentContent, DbAdapter as _, DbConfig, DbLayout,
    DbReadCtx, Dialect, FsConfig, NewRevision, NodeKind, OpCtx, PgRpcAdapter, StagedOp,
    StorageBackend, StorageConfig, UndoOpts, WorkspacePath, savepoint, undo_to,
};
use holtfs_cli::doctor::{self, CheckStatus, DoctorReport};
use holtfs_schema::kernel::{
    DEFAULT_KERNEL_VERSION,
    packaging::{EmittedKernelPackages, KernelPackageConfig, PgKernelPackager},
};
use sqlx::{
    Connection as _, PgConnection,
    postgres::{PgPool, PgPoolOptions},
};
use tempfile::TempDir;
use testcontainers_modules::testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{AccessMode, IntoContainerPort as _, Mount},
    runners::AsyncRunner as _,
};
use uuid::Uuid;

/// runtime 角色密码（瞬时容器，仅测试内使用）。
const RUNTIME_PASSWORD: &str = "holtfs-packaging-runtime";

/// installer / owner 角色密码。
const OWNER_PASSWORD: &str = "holtfs-packaging-owner";

/// 数据库名（pgext 路径；由非 superuser owner 持有）。
const EXT_DATABASE: &str = "holtfs_ext_db";

fn path(value: &str) -> WorkspacePath {
    WorkspacePath::new(value).expect("valid test path")
}

fn actuator(turn: &str) -> OpCtx<'static> {
    OpCtx::autonomous(Actor::agent("packaging-e2e", turn).expect("valid actor"))
}

fn actor(turn: &str) -> Actor {
    Actor::agent("packaging-e2e", turn).expect("valid actor")
}

fn packages() -> Result<EmittedKernelPackages> {
    let config = KernelPackageConfig::new()
        .with_runtime_role("holtfs_runtime")
        .context("runtime role")?;
    PgKernelPackager::emit(&config).context("compile pure SQL extension packages")
}

fn managed_layout() -> holtfs::ValidatedLayout {
    DbLayout::managed()
        .validate(Dialect::Postgres)
        .expect("managed layout validates for PostgreSQL")
}

/// 等待 PostgreSQL 接受 TCP 连接（`supabase/postgres` 首次初始化需要数秒到二十秒）。
async fn wait_for_postgres(url: &str) -> Result<()> {
    let mut last_error = None;
    for _ in 0..120 {
        match PgConnection::connect(url).await {
            Ok(connection) => {
                connection.close().await.ok();
                return Ok(());
            }
            Err(error) => {
                last_error = Some(error);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    bail!("PostgreSQL did not accept connections: {last_error:?}")
}

async fn connect(url: &str) -> Result<PgConnection> {
    PgConnection::connect(url)
        .await
        .with_context(|| format!("connect to {}", redacted(url)))
}

/// 去掉连接串中的密码，避免诊断输出泄漏凭证。
fn redacted(url: &str) -> String {
    match (url.find("://"), url.find('@')) {
        (Some(scheme_end), Some(at)) if at > scheme_end => {
            let prefix = &url[..scheme_end + 3];
            let rest = &url[at + 1..];
            format!("{prefix}<credentials>@{rest}")
        }
        _ => "<redacted>".to_string(),
    }
}

fn database_error_code(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .map(std::borrow::Cow::into_owned)
}

async fn execute_batch(connection: &mut PgConnection, sql: &str, label: &str) -> Result<()> {
    sqlx::raw_sql(sql)
        .execute(&mut *connection)
        .await
        .with_context(|| format!("execute {label}"))?;
    Ok(())
}

async fn read_text(adapter: &PgRpcAdapter, node: Uuid) -> Result<String> {
    let content = adapter
        .read_current(node, DbReadCtx::autonomous())
        .await
        .context("read current content")?;
    match content {
        CurrentContent::Versioned(revision) => match revision.content {
            holtfs::RevisionContent::Inline { text } => Ok(text),
            holtfs::RevisionContent::External { .. } => bail!("expected inline content"),
        },
        CurrentContent::Unversioned(snapshot) => match snapshot.content {
            holtfs::RevisionContent::Inline { text } => Ok(text),
            holtfs::RevisionContent::External { .. } => bail!("expected inline content"),
        },
    }
}

/// 与布局档位无关的端到端操作链：树/读/CAS 写/grep/staging/savepoint+undo_to。
///
/// 每个 workspace 随机生成，用例之间不共享状态。
#[allow(clippy::too_many_lines)] // 链式契约按依赖顺序线性展开，拆分只会隐藏跨步骤状态
async fn exercise_kernel_chain(adapter: &PgRpcAdapter) -> Result<()> {
    let ws = Uuid::new_v4();
    let docs = adapter
        .create_node(
            ws,
            None,
            "docs",
            NodeKind::Directory,
            None,
            actuator("mkdir"),
        )
        .await
        .context("create directory")?;
    ensure!(
        docs.kind == NodeKind::Directory,
        "directory kind drifted: {:?}",
        docs.kind
    );

    let note = adapter
        .create_node(
            ws,
            Some(docs.id),
            "note.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("hello holtfs", "text/plain")),
            actuator("create"),
        )
        .await
        .context("create file")?;
    ensure!(
        read_text(adapter, note.id).await? == "hello holtfs",
        "initial content drifted"
    );

    // CAS：基于当前 revision 的写必须成功，且结果带真实 revision（managed/full）。
    let current = match adapter
        .read_current(note.id, DbReadCtx::autonomous())
        .await
        .context("read current for CAS")?
    {
        CurrentContent::Versioned(revision) => revision,
        CurrentContent::Unversioned(_) => bail!("managed kernel must return a versioned revision"),
    };
    let written = adapter
        .write_content(
            note.id,
            NewRevision::inline_text("hello updated", "text/plain").with_base_revision(current.id),
            actuator("write"),
        )
        .await
        .context("CAS write")?;
    ensure!(
        matches!(written, ContentWriteResult::Versioned(_)),
        "managed write result must be versioned"
    );
    ensure!(
        read_text(adapter, note.id).await? == "hello updated",
        "CAS write content drifted"
    );

    let hits = adapter
        .grep(
            ws,
            Some(docs.id),
            "updated",
            false,
            NonZeroU64::new(10).expect("non-zero limit"),
            DbReadCtx::autonomous(),
        )
        .await
        .context("grep")?;
    ensure!(
        hits.len() == 1 && hits[0].path.as_str() == "/docs/note.txt",
        "grep returned {hits:?}"
    );

    // Staging：mkdir + write 两条 op 原子提交。
    let session = adapter
        .begin_staging(ws, Duration::from_mins(5), actuator("stage"))
        .await
        .context("begin staging")?;
    adapter
        .append_staged(
            session.id,
            Uuid::new_v4(),
            StagedOp::Mkdir {
                path: path("/staged"),
                parents: false,
            },
            actuator("stage-mkdir"),
        )
        .await
        .context("append mkdir")?;
    adapter
        .append_staged(
            session.id,
            Uuid::new_v4(),
            StagedOp::Write {
                path: path("/staged/one.txt"),
                revision: NewRevision::inline_text("staged body", "text/plain"),
            },
            actuator("stage-write"),
        )
        .await
        .context("append write")?;
    let committed = adapter
        .commit_staged(session.id, actuator("stage-commit"))
        .await
        .context("commit staging")?;
    ensure!(
        committed.operations.len() == 2,
        "staging commit returned {} operations",
        committed.operations.len()
    );
    let staged = adapter
        .resolve_path(ws, &path("/staged/one.txt"), DbReadCtx::autonomous())
        .await
        .context("resolve staged file")?;
    ensure!(
        read_text(adapter, staged.id).await? == "staged body",
        "staged content drifted"
    );

    // savepoint + undo_to（Abort 策略走 begin_batch/commit_batch，单事务原子）。
    let undo_ws = Uuid::new_v4();
    let undo_file = adapter
        .create_node(
            undo_ws,
            None,
            "undo.txt",
            NodeKind::File,
            Some(NewRevision::inline_text("undo v1", "text/plain")),
            actuator("undo-create"),
        )
        .await
        .context("create undo file")?;
    let mark = savepoint(adapter, undo_ws).await.context("savepoint")?;
    adapter
        .write_content(
            undo_file.id,
            NewRevision::inline_text("undo v2", "text/plain"),
            actuator("undo-write"),
        )
        .await
        .context("write after savepoint")?;
    let report = undo_to(
        adapter,
        undo_ws,
        &actor("undo"),
        &mark,
        UndoOpts::new().with_conflict_policy(ConflictPolicy::Abort),
    )
    .await
    .context("undo_to")?;
    ensure!(
        report.completed && report.conflicts.is_empty(),
        "undo_to report drifted: {report:?}"
    );
    ensure!(
        read_text(adapter, undo_file.id).await? == "undo v1",
        "undo_to did not restore the pre-watermark content"
    );

    Ok(())
}

/// 运行时角色向 `holtfs.control` 写入必须被 PostgreSQL 以 `42501` 拒绝。
async fn assert_control_is_read_only(pool: &PgPool) -> Result<()> {
    let error = sqlx::query(
        "INSERT INTO holtfs.control (key, value) VALUES ('packaging-probe', '{}'::jsonb)",
    )
    .execute(pool)
    .await
    .expect_err("runtime role must not be able to write holtfs.control");
    ensure!(
        database_error_code(&error).as_deref() == Some("42501"),
        "control write must fail with SQLSTATE 42501, got {:?}: {error}",
        database_error_code(&error)
    );
    Ok(())
}

fn check_status(report: &DoctorReport, name: &str) -> Option<CheckStatus> {
    report
        .checks
        .iter()
        .find(|check| check.name == name)
        .map(|check| check.status)
}

fn assert_pass(report: &DoctorReport, name: &str) {
    assert_eq!(
        check_status(report, name),
        Some(CheckStatus::Pass),
        "doctor check `{name}` did not PASS: {:?}",
        report.checks
    );
}

fn doctor_config(database_url: &str, storage_root: &Path) -> FsConfig {
    FsConfig::builder()
        .db(DbConfig::builder()
            .url(database_url)
            .schema("holtfs")
            .layout(DbLayout::managed())
            .build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::LocalFs {
                    root: storage_root.display().to_string(),
                })
                .build(),
        )
        .build()
}

/// 把 `repo:tag`（或裸 `repo`）拆成镜像名与 tag。
fn split_image(value: &str) -> (String, String) {
    match value.rsplit_once(':') {
        Some((repo, tag)) if !repo.is_empty() && !tag.is_empty() && !tag.contains('/') => {
            (repo.to_string(), tag.to_string())
        }
        _ => (value.to_string(), "latest".to_string()),
    }
}

/// 选择 supabase/postgres 镜像：环境变量优先，否则按目标架构取本机已缓存/官方 tag。
fn supabase_image() -> (String, String) {
    match std::env::var("HOLTFS_SUPABASE_POSTGRES_IMAGE") {
        Ok(value) if !value.trim().is_empty() => split_image(value.trim()),
        _ if cfg!(target_arch = "aarch64") => (
            "supabase/postgres".to_string(),
            "17.12.0.006_arm64".to_string(),
        ),
        _ => ("supabase/postgres".to_string(), "17.6.1.173".to_string()),
    }
}

async fn start_supabase() -> Result<(ContainerAsync<GenericImage>, u16)> {
    let (repo, tag) = supabase_image();
    let container = GenericImage::new(repo, tag)
        .with_exposed_port(5432.tcp())
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .start()
        .await
        .context("start supabase/postgres")?;
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .context("resolve supabase/postgres port")?;
    Ok((container, port))
}

async fn role_superuser(connection: &mut PgConnection, role: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = $1")
        .bind(role)
        .fetch_one(&mut *connection)
        .await
        .with_context(|| format!("read {role} rolsuper"))
}

/// runtime 授权前的反证：未被授权时 `capabilities()` 必须被 PostgreSQL 拒绝。
async fn assert_capabilities_denied(runtime_url: &str) -> Result<()> {
    let mut runtime = connect(runtime_url).await?;
    let denied = sqlx::query("SELECT holtfs.capabilities()")
        .execute(&mut runtime)
        .await
        .expect_err("runtime must not execute capabilities() before grants");
    ensure!(
        database_error_code(&denied).as_deref() == Some("42501"),
        "pre-grant capabilities() must be denied with 42501, got {:?}: {denied}",
        database_error_code(&denied)
    );
    runtime.close().await.context("close runtime connection")?;
    Ok(())
}

/// 共享验收：最小权限 runtime 的只读握手 + 全链路 + control 只读 + 真实 doctor。
async fn verify_runtime_and_doctor(
    runtime_url: &str,
    label: &str,
    required_checks: &[&str],
) -> Result<()> {
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(runtime_url)
        .await
        .context("runtime pool")?;
    let adapter = PgRpcAdapter::open_with_layout(pool.clone(), "holtfs", &managed_layout())
        .await
        .context("open PgRpcAdapter as runtime")?;
    exercise_kernel_chain(&adapter).await?;
    assert_control_is_read_only(&pool).await?;

    let storage = TempDir::new().context("doctor local storage")?;
    let config = doctor_config(runtime_url, storage.path());
    let report = doctor::diagnose(&config).await;
    ensure!(
        report.healthy(),
        "{label}: doctor reported failures: {:?}",
        report.checks
    );
    for name in required_checks {
        assert_pass(&report, name);
    }
    println!(
        "[{label}] non-superuser install + runtime chain + doctor OK; checks: {:?}",
        report
            .checks
            .iter()
            .map(|check| (check.name, check.status))
            .collect::<Vec<_>>()
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------
// 1. pg_tle（Supabase database.dev）
// ---------------------------------------------------------------------------------------

/// 平台 superuser 的一次性基础设施：`pg_tle` + 两个非 superuser 角色。
async fn provision_pgtle(admin_url: &str, host: &str) -> Result<(String, String, String)> {
    let mut admin = connect(admin_url).await?;
    let admin_is_superuser: bool =
        sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
            .fetch_one(&mut admin)
            .await
            .context("read admin rolsuper")?;
    ensure!(
        admin_is_superuser,
        "infrastructure role must be a superuser"
    );
    execute_batch(
        &mut admin,
        "CREATE EXTENSION IF NOT EXISTS pg_tle",
        "pg_tle",
    )
    .await?;
    let pg_tle_version: String =
        sqlx::query_scalar("SELECT extversion FROM pg_extension WHERE extname = 'pg_tle'")
            .fetch_one(&mut admin)
            .await
            .context("read pg_tle version")?;
    ensure!(
        pg_tle_version.starts_with("1.4.") || pg_tle_version.starts_with("1.5."),
        "unexpected pg_tle version {pg_tle_version}"
    );

    execute_batch(
        &mut admin,
        &format!(
            "CREATE ROLE holtfs_installer LOGIN PASSWORD '{OWNER_PASSWORD}' NOSUPERUSER \
             NOCREATEDB NOCREATEROLE;\nGRANT pgtle_admin TO holtfs_installer;\nGRANT CREATE ON \
             DATABASE postgres TO holtfs_installer;\nCREATE ROLE holtfs_runtime LOGIN PASSWORD \
             '{RUNTIME_PASSWORD}' NOSUPERUSER NOCREATEDB NOCREATEROLE;"
        ),
        "pgtle roles",
    )
    .await?;
    for role in ["holtfs_installer", "holtfs_runtime"] {
        ensure!(
            !role_superuser(&mut admin, role).await?,
            "{role} must be a non-superuser"
        );
    }

    Ok((
        format!("postgres://holtfs_installer:{OWNER_PASSWORD}@{host}/postgres"),
        format!("postgres://holtfs_runtime:{RUNTIME_PASSWORD}@{host}/postgres"),
        pg_tle_version,
    ))
}

/// 非 superuser installer：注册 → `CREATE EXTENSION` → 授权前反证 → 最小权限授权。
async fn install_pgtle(
    installer_url: &str,
    runtime_url: &str,
    packages: &EmittedKernelPackages,
) -> Result<()> {
    let mut installer = connect(installer_url).await?;
    execute_batch(
        &mut installer,
        &packages.pgtle.extension_sql,
        "pg_tle install_extension registration",
    )
    .await?;
    execute_batch(
        &mut installer,
        "CREATE EXTENSION holtfs",
        "CREATE EXTENSION holtfs",
    )
    .await?;
    assert_capabilities_denied(runtime_url).await?;
    execute_batch(
        &mut installer,
        &packages.pgtle.post_install_grants_sql,
        "pg_tle post_install_grants.sql",
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker (supabase/postgres + pg_tle)"]
async fn pg_tle_non_superuser_install_e2e_and_doctor() -> Result<()> {
    let (_container, port) = start_supabase().await?;
    let host = format!("127.0.0.1:{port}");
    // supabase/postgres 的 `postgres` 角色只有 CREATEROLE、没有 superuser；真正的平台
    // superuser 是 `supabase_admin`（密码由 POSTGRES_PASSWORD 初始化）。
    let admin_url = format!("postgres://supabase_admin:postgres@{host}/postgres");
    wait_for_postgres(&admin_url).await?;

    let packages = packages()?;
    ensure!(
        !packages.pgtle.extension_sql.is_empty(),
        "pg_tle package must not be empty"
    );
    let (installer_url, runtime_url, pg_tle_version) = provision_pgtle(&admin_url, &host).await?;
    install_pgtle(&installer_url, &runtime_url, &packages).await?;
    verify_runtime_and_doctor(
        &runtime_url,
        &format!("pgtle {pg_tle_version}"),
        &[
            "database_connectivity",
            "postgres_version",
            "schema_conformance",
            "node_name_integrity",
            "pg_kernel",
            "orphan_scan",
        ],
    )
    .await
}

// ---------------------------------------------------------------------------------------
// 2. pgext（Pigsty 纯 SQL 扩展）
// ---------------------------------------------------------------------------------------

/// Docker daemon 可见的 fixture 根目录。
///
/// Colima / Docker Desktop 只把 `$HOME` 挂进虚拟机；`std::env::temp_dir()` 在 macOS 上
/// 位于 `/var/folders/...`，容器里会看到空目录。仓库 `target/` 恒在 `$HOME` 下，Linux CI
/// 上 daemon 可见所有路径，因此默认落在 `target/`。可用
/// `HOLTFS_TEST_DOCKER_MOUNT_ROOT` 覆盖。
async fn docker_visible_root() -> Result<PathBuf> {
    let root = match std::env::var("HOLTFS_TEST_DOCKER_MOUNT_ROOT") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
    };
    let dir = root.join(format!("kernel-packaging-{}", Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("create docker-visible fixture dir {}", dir.display()))?;
    Ok(dir)
}

async fn write_mount_file(path: &Path, contents: &str) -> Result<()> {
    tokio::fs::write(path, contents)
        .await
        .with_context(|| format!("write mount fixture {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
            .await
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    Ok(())
}

async fn start_pgext_with_mounts(
    control_path: &Path,
    sql_path: &Path,
    packages: &EmittedKernelPackages,
) -> Result<(ContainerAsync<GenericImage>, u16)> {
    let extension_dir = "/usr/local/share/postgresql/extension";
    let container = GenericImage::new("postgres", "17.6-alpine")
        .with_exposed_port(5432.tcp())
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_mount(
            Mount::bind_mount(
                control_path.display().to_string(),
                format!("{extension_dir}/{}", packages.pgext.control_file_name),
            )
            .with_access_mode(AccessMode::ReadOnly),
        )
        .with_mount(
            Mount::bind_mount(
                sql_path.display().to_string(),
                format!("{extension_dir}/{}", packages.pgext.sql_file_name),
            )
            .with_access_mode(AccessMode::ReadOnly),
        )
        .start()
        .await
        .context("start postgres:17.6-alpine with extension mounts")?;
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .context("resolve postgres port")?;
    Ok((container, port))
}

/// 平台 superuser 的一次性基础设施：两个非 superuser 角色 + owner 持有的数据库。
async fn provision_pgext(admin_url: &str, host: &str) -> Result<(String, String)> {
    let mut admin = connect(admin_url).await?;
    execute_batch(
        &mut admin,
        &format!(
            "CREATE ROLE holtfs_owner LOGIN PASSWORD '{OWNER_PASSWORD}' NOSUPERUSER NOCREATEDB \
             NOCREATEROLE;\nCREATE ROLE holtfs_runtime LOGIN PASSWORD '{RUNTIME_PASSWORD}' \
             NOSUPERUSER NOCREATEDB NOCREATEROLE;"
        ),
        "pgext roles",
    )
    .await?;
    // `CREATE DATABASE` 不能位于事务块内（`raw_sql` 会包一层事务），逐条单独执行。
    sqlx::query(&format!(
        "CREATE DATABASE {EXT_DATABASE} OWNER holtfs_owner"
    ))
    .execute(&mut admin)
    .await
    .context("create pgext database")?;
    sqlx::query(&format!(
        "GRANT CONNECT ON DATABASE {EXT_DATABASE} TO holtfs_runtime"
    ))
    .execute(&mut admin)
    .await
    .context("grant runtime connect")?;

    Ok((
        format!("postgres://holtfs_owner:{OWNER_PASSWORD}@{host}/{EXT_DATABASE}"),
        format!("postgres://holtfs_runtime:{RUNTIME_PASSWORD}@{host}/{EXT_DATABASE}"),
    ))
}

/// 非 superuser 数据库 owner：可用性 → `CREATE EXTENSION` → 授权前反证 → 最小权限授权。
async fn install_pgext(
    owner_url: &str,
    runtime_url: &str,
    packages: &EmittedKernelPackages,
) -> Result<()> {
    let mut owner = connect(owner_url).await?;
    let owner_is_superuser: bool =
        sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
            .fetch_one(&mut owner)
            .await
            .context("read owner rolsuper")?;
    ensure!(!owner_is_superuser, "holtfs_owner must be a non-superuser");
    let available: Option<String> = sqlx::query_scalar(
        "SELECT default_version FROM pg_available_extensions WHERE name = 'holtfs'",
    )
    .fetch_optional(&mut owner)
    .await
    .context("read pg_available_extensions")?;
    ensure!(
        available.as_deref() == Some(DEFAULT_KERNEL_VERSION),
        "holtfs extension must be available at {DEFAULT_KERNEL_VERSION}, got {available:?}"
    );
    execute_batch(
        &mut owner,
        "CREATE EXTENSION holtfs",
        "CREATE EXTENSION holtfs",
    )
    .await?;
    assert_capabilities_denied(runtime_url).await?;
    execute_batch(
        &mut owner,
        &packages.pgext.post_install_grants_sql,
        "pgext post_install_grants.sql",
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker (postgres:17.6-alpine + extension bind mounts)"]
async fn pgext_non_superuser_db_owner_install_e2e_and_doctor() -> Result<()> {
    let packages = packages()?;
    ensure!(
        !packages.pgext.sql_content.is_empty(),
        "pgext SQL must not be empty"
    );

    let fixture = docker_visible_root().await?;
    let control_path = fixture.join(&packages.pgext.control_file_name);
    let sql_path = fixture.join(&packages.pgext.sql_file_name);
    write_mount_file(&control_path, &packages.pgext.control_content).await?;
    write_mount_file(&sql_path, &packages.pgext.sql_content).await?;

    let (_container, port) = start_pgext_with_mounts(&control_path, &sql_path, &packages).await?;
    let host = format!("127.0.0.1:{port}");
    let admin_url = format!("postgres://postgres:postgres@{host}/postgres");
    wait_for_postgres(&admin_url).await?;

    let (owner_url, runtime_url) = provision_pgext(&admin_url, &host).await?;
    install_pgext(&owner_url, &runtime_url, &packages).await?;
    verify_runtime_and_doctor(
        &runtime_url,
        "pgext",
        &[
            "database_connectivity",
            "postgres_version",
            "schema_conformance",
            "node_name_integrity",
            "database_permissions",
            "pg_kernel",
            "orphan_scan",
        ],
    )
    .await?;

    tokio::fs::remove_dir_all(&fixture).await.ok();
    Ok(())
}
