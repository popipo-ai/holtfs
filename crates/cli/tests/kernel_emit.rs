//! `holtfs kernel emit` 的零依赖离线契约（0025 Phase 3）。
//!
//! 全部用例不连接数据库：只验证确定性产物、三臂布局、grants 两态与输入校验。

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context as _, Result, ensure};
use clap::Parser as _;
use holtfs::ErrorCode;
use holtfs_cli::{Cli, CommandResult, execute};
use serde_json::Value;
use tempfile::TempDir;

const MANAGED_LAYOUT: &str = "mode: managed\n";

fn layouts_dir() -> String {
    format!(
        "{}/../../examples/legacy-adoption/layouts",
        env!("CARGO_MANIFEST_DIR")
    )
}

async fn managed_layout_file(dir: &TempDir) -> Result<std::path::PathBuf> {
    let path = dir.path().join("managed.layout.yaml");
    tokio::fs::write(&path, MANAGED_LAYOUT)
        .await
        .context("write managed layout fixture")?;
    Ok(path)
}

fn emit_cli(
    url: &str,
    schema: &str,
    layout: &Path,
    role: Option<&str>,
    out: &Path,
    json: bool,
) -> Cli {
    let mut args = vec![
        "holtfs".to_string(),
        "--database-url".to_string(),
        url.to_string(),
        "--database-schema".to_string(),
        schema.to_string(),
        "--database-layout".to_string(),
        layout.display().to_string(),
        "kernel".to_string(),
        "emit".to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    if let Some(role) = role {
        args.push("--runtime-role".to_string());
        args.push(role.to_string());
    }
    if json {
        args.push("--json".to_string());
    }
    Cli::try_parse_from(&args).expect("parse kernel emit")
}

fn rendered_json(result: &CommandResult) -> Result<Value> {
    let rendered =
        String::from_utf8(result.render(true).to_vec()).context("kernel emit JSON is UTF-8")?;
    serde_json::from_str(&rendered).context("parse kernel emit JSON")
}

async fn snapshot(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .context("read output directory")?;
    while let Some(entry) = entries.next_entry().await.context("read output entry")? {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 artifact name"))?;
        files.insert(name, tokio::fs::read(entry.path()).await?);
    }
    Ok(files)
}

async fn file_exists(path: &Path) -> Result<bool> {
    tokio::fs::try_exists(path)
        .await
        .with_context(|| format!("probe {}", path.display()))
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // 三臂 + grants 两态 + 校验负例按执行序线性编排
async fn emit_is_deterministic_for_all_three_arms_and_rejects_invalid_input() -> Result<()> {
    let fixture_dir = TempDir::new().context("temporary layout directory")?;
    let managed = managed_layout_file(&fixture_dir).await?;
    let full = format!("{}/full.bound.yaml", layouts_dir());
    let current_only = format!("{}/co-compliant.bound.yaml", layouts_dir());
    let arms = [
        ("managed", managed.as_path(), "managed", "full"),
        ("bound-full", Path::new(&full), "bound", "full"),
        (
            "bound-current-only",
            Path::new(&current_only),
            "bound",
            "current_only",
        ),
    ];

    for (arm, layout, expected_mode, expected_chain) in arms {
        let out = TempDir::new().context("temporary output directory")?;
        let cli = emit_cli(
            "postgres://postgres@localhost/placeholder",
            "holtfs",
            layout,
            None,
            out.path(),
            false,
        );
        let result = execute(&cli).await.with_context(|| format!("emit {arm}"))?;
        ensure!(result.exit_code() == 0, "{arm}: exit code");

        for file in ["kernel.sql", "control.sql", "manifest.json"] {
            ensure!(
                file_exists(&out.path().join(file)).await?,
                "{arm}: {file} was not written"
            );
        }
        ensure!(
            !file_exists(&out.path().join("grants.sql")).await?,
            "{arm}: grants.sql must not exist without --runtime-role"
        );
        let kernel = tokio::fs::read_to_string(out.path().join("kernel.sql")).await?;
        ensure!(
            kernel.contains("CREATE OR REPLACE FUNCTION \"holtfs\".\"capabilities\"()"),
            "{arm}: kernel.sql is missing capabilities()"
        );
        let control = tokio::fs::read_to_string(out.path().join("control.sql")).await?;
        ensure!(
            control.contains("INSERT INTO \"holtfs\".\"control\""),
            "{arm}: control.sql shape"
        );

        let manifest: Value =
            serde_json::from_slice(&tokio::fs::read(out.path().join("manifest.json")).await?)?;
        ensure!(
            manifest["layout_mode"] == expected_mode,
            "{arm}: layout_mode"
        );
        ensure!(
            manifest["revision_chain"] == expected_chain,
            "{arm}: revision_chain"
        );
        ensure!(
            manifest["kernel_contract_version"] == 1,
            "{arm}: kernel contract version"
        );
        ensure!(
            manifest["function_count"].as_u64().unwrap_or(0) > 0,
            "{arm}: function_count"
        );
        ensure!(
            manifest["public_function_count"].as_u64().unwrap_or(0) > 0,
            "{arm}: public_function_count"
        );
        ensure!(
            manifest["files"]
                .as_array()
                .is_some_and(|files| !files.iter().any(|file| file == "grants.sql")),
            "{arm}: grants.sql must not be listed as an artifact"
        );

        // 相同输入重复执行：目录内每个文件逐字节一致。
        let first = snapshot(out.path()).await?;
        let rerun = execute(&cli).await?;
        let second = snapshot(out.path()).await?;
        ensure!(rerun.exit_code() == 0, "{arm}: rerun exit code");
        ensure!(
            first == second,
            "{arm}: artifacts are not byte-deterministic"
        );
    }

    // --runtime-role：写出 grants.sql 且进入 manifest；随后无 role 重跑会移除陈旧文件。
    let out = TempDir::new().context("temporary grants output directory")?;
    let with_role = emit_cli(
        "postgres://postgres@localhost/placeholder",
        "holtfs",
        &managed,
        Some("holtfs_runtime"),
        out.path(),
        true,
    );
    let result = execute(&with_role).await?;
    ensure!(result.exit_code() == 0, "grants run exit code");
    let grants = tokio::fs::read_to_string(out.path().join("grants.sql"))
        .await
        .context("grants.sql must be written with --runtime-role")?;
    ensure!(
        grants.contains("GRANT EXECUTE ON FUNCTION \"holtfs\""),
        "grants.sql must grant EXECUTE"
    );
    let report = rendered_json(&result)?;
    ensure!(report["command"] == "kernel_emit", "JSON command");
    ensure!(
        report["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|file| file == "grants.sql")),
        "JSON files must include grants.sql"
    );

    let without_role = emit_cli(
        "postgres://postgres@localhost/placeholder",
        "holtfs",
        &managed,
        None,
        out.path(),
        false,
    );
    let result = execute(&without_role).await?;
    ensure!(result.exit_code() == 0, "role-less rerun exit code");
    ensure!(
        !file_exists(&out.path().join("grants.sql")).await?,
        "role-less rerun must remove the stale grants.sql artifact"
    );

    // 非法 runtime role 在写盘前被拒绝。
    let bad_out = TempDir::new()?;
    let bad_role = emit_cli(
        "postgres://postgres@localhost/placeholder",
        "holtfs",
        &managed,
        Some("bad role"),
        bad_out.path(),
        false,
    );
    let error = execute(&bad_role)
        .await
        .expect_err("invalid role must fail");
    ensure!(
        error.code == ErrorCode::InvalidInput,
        "invalid role error code"
    );

    // SQLite 明确拒绝。
    let sqlite_out = TempDir::new()?;
    let sqlite = emit_cli(
        "sqlite://local.db",
        "holtfs",
        &managed,
        None,
        sqlite_out.path(),
        false,
    );
    let error = execute(&sqlite).await.expect_err("SQLite must be rejected");
    ensure!(error.code == ErrorCode::Unsupported, "SQLite error code");

    Ok(())
}

fn package_cli(
    url: &str,
    schema: &str,
    layout: &Path,
    role: Option<&str>,
    version: Option<&str>,
    out: &Path,
    json: bool,
) -> Cli {
    let mut args = vec![
        "holtfs".to_string(),
        "--database-url".to_string(),
        url.to_string(),
        "--database-schema".to_string(),
        schema.to_string(),
        "--database-layout".to_string(),
        layout.display().to_string(),
        "kernel".to_string(),
        "package".to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    if let Some(role) = role {
        args.push("--runtime-role".to_string());
        args.push(role.to_string());
    }
    if let Some(version) = version {
        args.push("--version".to_string());
        args.push(version.to_string());
    }
    if json {
        args.push("--json".to_string());
    }
    Cli::try_parse_from(&args).expect("parse kernel package")
}

async fn package_artifacts(out: &Path, version: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    let files = [
        "manifest.json".to_string(),
        "pgtle/pgtle_extension.sql".to_string(),
        "pgtle/post_install_grants.sql".to_string(),
        "pgext/holtfs.control".to_string(),
        format!("pgext/holtfs--{version}.sql"),
        "pgext/post_install_grants.sql".to_string(),
    ];
    let mut artifacts = BTreeMap::new();
    for file in files {
        let bytes = tokio::fs::read(out.join(&file))
            .await
            .with_context(|| format!("read package artifact {file}"))?;
        artifacts.insert(file, bytes);
    }
    Ok(artifacts)
}

#[tokio::test]
async fn package_is_offline_deterministic_and_complete() -> Result<()> {
    let fixture_dir = TempDir::new().context("temporary layout directory")?;
    let managed = managed_layout_file(&fixture_dir).await?;
    let url = "postgres://postgres@localhost/placeholder";

    // 默认版本即 crate 版本；同配置两次发射逐字节一致。
    let out = TempDir::new().context("temporary package directory")?;
    let cli = package_cli(url, "holtfs", &managed, None, None, out.path(), true);
    let result = execute(&cli).await.context("kernel package")?;
    ensure!(result.exit_code() == 0, "kernel package exit code");

    let version = env!("CARGO_PKG_VERSION");
    let first = package_artifacts(out.path(), version).await?;
    let extension_sql = String::from_utf8(first["pgtle/pgtle_extension.sql"].clone())
        .context("pg_tle package is UTF-8")?;
    ensure!(
        extension_sql.contains("pgtle.install_extension('holtfs'"),
        "pg_tle package must register the extension"
    );
    ensure!(
        extension_sql.contains("CREATE SCHEMA IF NOT EXISTS holtfs;"),
        "pg_tle payload must create the target schema"
    );
    let pgext_sql = String::from_utf8(first[&format!("pgext/holtfs--{version}.sql")].clone())
        .context("pgext SQL is UTF-8")?;
    ensure!(
        !pgext_sql.contains("CREATE SCHEMA"),
        "pgext relies on the control file schema, not CREATE SCHEMA"
    );
    let control =
        String::from_utf8(first["pgext/holtfs.control"].clone()).context("control is UTF-8")?;
    for needle in [
        "schema = 'holtfs'",
        "relocatable = false",
        "superuser = false",
        "trusted = true",
        &format!("default_version = '{version}'"),
    ] {
        ensure!(control.contains(needle), "control file is missing {needle}");
    }
    let grants = String::from_utf8(first["pgtle/post_install_grants.sql"].clone())
        .context("grants is UTF-8")?;
    ensure!(
        grants.contains("GRANT EXECUTE ON FUNCTION \"holtfs\""),
        "grants must grant EXECUTE"
    );
    ensure!(
        grants.contains("GRANT SELECT ON TABLE \"holtfs\".\"schema_migrations\""),
        "grants must include the read-only migration table"
    );

    let manifest: Value = serde_json::from_slice(&first["manifest.json"])?;
    ensure!(
        manifest["managed_schema"] == "holtfs",
        "manifest managed_schema"
    );
    ensure!(
        manifest["kernel_version"] == version,
        "manifest kernel_version"
    );
    ensure!(
        manifest["kernel_contract_version"] == 1,
        "manifest contract version"
    );
    ensure!(
        manifest["function_count"].as_u64().unwrap_or(0) > 0,
        "manifest function_count"
    );
    ensure!(
        manifest["public_function_count"].as_u64().unwrap_or(0) > 0,
        "manifest public_function_count"
    );
    ensure!(
        manifest["files"].as_array().is_some_and(|files| files
            .iter()
            .any(|file| file == &format!("pgext/holtfs--{version}.sql"))),
        "manifest must list the versioned pgext SQL"
    );
    let report = rendered_json(&result)?;
    ensure!(report["command"] == "kernel_package", "JSON command");

    let rerun = execute(&cli).await?;
    ensure!(rerun.exit_code() == 0, "rerun exit code");
    let second = package_artifacts(out.path(), version).await?;
    ensure!(
        first == second,
        "package artifacts are not byte-deterministic"
    );

    Ok(())
}

#[tokio::test]
async fn package_honours_overrides_and_rejects_unsupported_inputs() -> Result<()> {
    let fixture_dir = TempDir::new().context("temporary layout directory")?;
    let managed = managed_layout_file(&fixture_dir).await?;
    let url = "postgres://postgres@localhost/placeholder";

    // --runtime-role / --version 贯穿全部产物。
    let custom_out = TempDir::new()?;
    let custom = package_cli(
        url,
        "holtfs",
        &managed,
        Some("holtfs_app"),
        Some("9.9.9-rc.1"),
        custom_out.path(),
        false,
    );
    let result = execute(&custom).await?;
    ensure!(result.exit_code() == 0, "custom package exit code");
    let custom_artifacts = package_artifacts(custom_out.path(), "9.9.9-rc.1").await?;
    let grants = String::from_utf8(custom_artifacts["pgext/post_install_grants.sql"].clone())?;
    ensure!(
        grants.contains("\"holtfs_app\""),
        "grant script must target --runtime-role"
    );
    let custom_manifest: Value = serde_json::from_slice(&custom_artifacts["manifest.json"])?;
    ensure!(
        custom_manifest["kernel_version"] == "9.9.9-rc.1",
        "custom version must reach the manifest"
    );

    // bound 布局不可发布为通用扩展。
    let bound = format!("{}/full.bound.yaml", layouts_dir());
    let bound_out = TempDir::new()?;
    let bound_cli = package_cli(
        url,
        "holtfs",
        Path::new(&bound),
        None,
        None,
        bound_out.path(),
        false,
    );
    let error = execute(&bound_cli)
        .await
        .expect_err("bound layout must be rejected");
    ensure!(
        error.code == ErrorCode::Unsupported,
        "bound layout error code"
    );

    // SQLite 明确拒绝。
    let sqlite_out = TempDir::new()?;
    let sqlite = package_cli(
        "sqlite://local.db",
        "holtfs",
        &managed,
        None,
        None,
        sqlite_out.path(),
        false,
    );
    let error = execute(&sqlite).await.expect_err("SQLite must be rejected");
    ensure!(error.code == ErrorCode::Unsupported, "SQLite error code");

    // 非法版本 / 角色在写盘前被拒绝。
    for (role, version) in [
        (None, Some("1..2")),
        (None, Some("v1/2")),
        (Some("bad role"), None),
    ] {
        let out = TempDir::new()?;
        let cli = package_cli(url, "holtfs", &managed, role, version, out.path(), false);
        let error = execute(&cli)
            .await
            .expect_err("invalid package input must be rejected");
        ensure!(
            error.code == ErrorCode::InvalidInput,
            "invalid input error code for role={role:?} version={version:?}"
        );
    }

    Ok(())
}
