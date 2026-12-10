//! Shared PostgreSQL function-kernel fixture for Phase 4 integration targets.
//!
//! `pg_kernel_mixed`, `pg_kernel_versions`, and the `contract_matrix` kernel arm all
//! provision the same three layouts (`managed`, `bound-full`, `bound-current-only`):
//! managed schema migration + optional host fixture DDL + a column-level runtime role
//! + kernel install + `bundle.grants_sql` + read-only `capabilities()` handshake.
//!
//! This module is included by several integration-test crates, so it intentionally
//! exposes a small surface and `#[allow(dead_code)]` for the per-target subset.

#![allow(dead_code)]

use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use holtfs_core::{DbAdapter, DbLayout, Dialect, ValidatedLayout};
use holtfs_db::PgRpcAdapter;
use holtfs_schema::{
    bound::{check_bound_open_gates, claim_layout_fingerprint},
    fixture::{BoundFixture, emit_current_only_fixture, emit_file_graph_fixture},
    kernel::{KernelEmitConfig, PgKernelEmitter, TableRefs, install::install_pg_kernel},
    migrate,
};
use sqlx::{AnyConnection, Connection as _, Executor as _, PgConnection, postgres::PgPoolOptions};
use uuid::Uuid;

/// Runtime role password used by the ephemeral test roles.
pub const ROLE_PASSWORD: &str = "holtfs-kernel-pass";

/// The three PostgreSQL layouts validated by Phase 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelArmKind {
    /// Canonical managed tables and kernel functions.
    Managed,
    /// Host-owned `file_graph` closure (three renamed tables, full revision chain).
    BoundFull,
    /// Host-owned single table with inline current content (no revision chain).
    BoundCurrentOnly,
}

impl KernelArmKind {
    /// Stable human label used in assertion messages.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::BoundFull => "bound-full",
            Self::BoundCurrentOnly => "bound-current-only",
        }
    }
}

/// A provisioned kernel arm: physical names, runtime credentials, and the RPC adapter.
pub struct KernelArm {
    /// Layout arm.
    pub kind: KernelArmKind,
    /// Managed schema holding the coordination tables and kernel functions.
    pub schema: String,
    /// Host schema for bound arms (`None` for managed).
    pub host_schema: Option<String>,
    /// Column-level runtime role.
    pub role: String,
    /// Layout used for compilation and adapter construction.
    pub layout: DbLayout,
    /// Validated layout (fingerprint + bindings).
    pub validated: ValidatedLayout,
    /// Superuser URL used for seeding and sabotage.
    pub admin_url: String,
    /// Runtime role URL used by both adapters.
    pub runtime_url: String,
    /// Full-qualified, quoted `nodes` table.
    pub nodes_qualified: String,
    /// Quoted physical `nodes.id`.
    pub nodes_id: String,
    /// Quoted physical `nodes.workspace_id`.
    pub nodes_workspace_id: String,
    /// Quoted physical `nodes.parent_id`.
    pub nodes_parent_id: String,
    /// Quoted physical `nodes.name`.
    pub nodes_name: String,
    /// Quoted physical `nodes.deleted_at`.
    pub nodes_deleted_at: String,
    /// Quoted physical `nodes.current_revision_id`.
    pub nodes_current_revision_id: String,
    /// Quoted physical `nodes.kind`.
    pub nodes_kind: String,
    /// Full-qualified, quoted `revisions` table (full profile only).
    pub revisions_qualified: Option<String>,
    /// Quoted physical `revisions.node_id` (full profile only).
    pub revisions_node_id: Option<String>,
    /// Kernel-backed RPC adapter under the runtime role.
    pub adapter: Arc<dyn DbAdapter>,
    /// Runtime-role pool (raw SQL probes such as `EXPLAIN` / `op_grep`).
    pub pool: sqlx::PgPool,
}

impl KernelArm {
    /// Open a fresh superuser connection for seeding or sabotage.
    ///
    /// # Errors
    /// `anyhow` context on connection failure.
    pub async fn admin_connection(&self) -> Result<PgConnection> {
        PgConnection::connect(&self.admin_url)
            .await
            .context("connect kernel arm admin connection")
    }

    /// Open a fresh runtime-role connection for raw kernel calls.
    ///
    /// # Errors
    /// `anyhow` context on connection failure.
    pub async fn runtime_connection(&self) -> Result<PgConnection> {
        PgConnection::connect(&self.runtime_url)
            .await
            .context("connect kernel arm runtime connection")
    }
}

/// Provision one isolated kernel arm on an already-running PostgreSQL instance.
///
/// # Errors
/// Propagates migration, fixture, role/grant, kernel install, layout-gate, and
/// `capabilities()` handshake failures.
// 单趟线性 provisioning（migrate → fixture → grants → kernel → gates → adapter），
// 每一步的失败上下文都必须与步骤同处可视；拆函数会割裂这条顺序不变量。
#[allow(clippy::too_many_lines)]
pub async fn provision_arm(
    postgres_url: &str,
    kind: KernelArmKind,
    label: &str,
) -> Result<KernelArm> {
    sqlx::any::install_default_drivers();
    let suffix = Uuid::new_v4().simple().to_string();
    let suffix = suffix.get(..12).unwrap_or(suffix.as_str());
    let schema = format!("holtfs_kernel_m_{suffix}");
    let role = format!("holtfs_kernel_rt_{suffix}");
    let role_q = holtfs_core::quote_pg_ident(&role);
    let schema_q = holtfs_core::quote_pg_ident(&schema);

    let (layout, fixture): (DbLayout, Option<BoundFixture>) = match kind {
        KernelArmKind::Managed => (DbLayout::managed(), None),
        KernelArmKind::BoundFull => {
            let host_schema = format!("host_kernel_full_{suffix}");
            let fixture =
                emit_file_graph_fixture(&host_schema).context("emit bound-full kernel fixture")?;
            (fixture.layout.clone(), Some(fixture))
        }
        KernelArmKind::BoundCurrentOnly => {
            let host_schema = format!("host_kernel_co_{suffix}");
            let fixture = emit_current_only_fixture(&host_schema)
                .context("emit bound-current-only kernel fixture")?;
            (fixture.layout.clone(), Some(fixture))
        }
    };
    let validated = layout
        .validate(Dialect::Postgres)
        .context("validate kernel arm layout")?;

    let mut admin = PgConnection::connect(postgres_url)
        .await
        .context("connect kernel arm admin")?;
    let mut any = AnyConnection::connect(postgres_url)
        .await
        .context("connect kernel arm migration handle")?;
    migrate(&mut any, Dialect::Postgres, &schema)
        .await
        .context("migrate kernel arm managed schema")?;

    if let Some(fixture) = &fixture {
        for statement in &fixture.ddl {
            admin
                .execute(statement.as_str())
                .await
                .with_context(|| format!("{label}: bound fixture DDL: {statement}"))?;
        }
    }

    for statement in [
        format!(
            "CREATE ROLE {role_q} LOGIN PASSWORD '{ROLE_PASSWORD}' NOSUPERUSER NOCREATEDB \
             NOCREATEROLE"
        ),
        format!("GRANT USAGE ON SCHEMA {schema_q} TO {role_q}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA {schema_q} TO {role_q}"),
        format!("REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON {schema_q}.\"control\" FROM {role_q}"),
    ] {
        admin
            .execute(statement.as_str())
            .await
            .with_context(|| format!("{label}: managed role grant"))?;
    }
    if let Some(fixture) = &fixture {
        let host_q = holtfs_core::quote_pg_ident(&fixture.host_schema);
        admin
            .execute(format!("GRANT USAGE ON SCHEMA {host_q} TO {role_q}").as_str())
            .await
            .with_context(|| format!("{label}: host schema usage grant"))?;
        for statement in fixture.grant_sql(&role) {
            admin
                .execute(statement.as_str())
                .await
                .with_context(|| format!("{label}: bound column grant"))?;
        }
    }
    if fixture.is_some() {
        claim_layout_fingerprint(&mut any, Dialect::Postgres, &schema, &validated)
            .await
            .context("claim kernel arm layout fingerprint")?;
    }
    drop(any);

    let config = KernelEmitConfig::from_layout(&schema, &layout)
        .context("build kernel emit config")?
        .with_runtime_role(&role)
        .context("bind kernel runtime role")?;
    install_pg_kernel(&mut admin, &config)
        .await
        .context("install PostgreSQL function kernel")?;
    let bundle = PgKernelEmitter::emit(&config).context("re-emit kernel for grants")?;
    for statement in &bundle.grants_sql {
        admin
            .execute(statement.as_str())
            .await
            .with_context(|| format!("{label}: kernel EXECUTE grant"))?;
    }

    let runtime_url = postgres_url.replacen(
        "postgres://postgres:postgres@",
        &format!("postgres://{role}:{ROLE_PASSWORD}@"),
        1,
    );
    ensure!(
        runtime_url != postgres_url,
        "{label}: unexpected PostgreSQL URL shape for runtime role"
    );

    if fixture.is_some() {
        let mut runtime_any = AnyConnection::connect(&runtime_url)
            .await
            .context("connect runtime role for bound open gates")?;
        check_bound_open_gates(&mut runtime_any, &validated, &schema)
            .await
            .with_context(|| format!("{label}: bound open gates must pass"))?;
    }

    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&runtime_url)
        .await
        .context("connect kernel runtime pool")?;
    let adapter = PgRpcAdapter::open_with_layout(pool.clone(), &schema, &validated)
        .await
        .with_context(|| format!("{label}: open PgRpcAdapter"))?;
    ensure!(
        adapter.revision_chain() == validated.revision_chain(),
        "{label}: adapter revision chain drifted"
    );

    let refs = TableRefs::compile(&schema, &validated).context("compile kernel table refs")?;
    let nodes = refs.nodes();
    let nodes_qualified = nodes.qualified().to_string();
    let nodes_id = nodes.col("id")?;
    let nodes_workspace_id = nodes.col("workspace_id")?;
    let nodes_parent_id = nodes.col("parent_id")?;
    let nodes_name = nodes.col("name")?;
    let nodes_deleted_at = nodes.col("deleted_at")?;
    let nodes_current_revision_id = nodes.col("current_revision_id")?;
    let nodes_kind = nodes.col("kind")?;
    let revisions_qualified = refs.revisions().map(|table| table.qualified().to_string());
    let revisions_node_id = refs
        .revisions()
        .map(|table| table.col("node_id"))
        .transpose()?;

    Ok(KernelArm {
        kind,
        schema,
        host_schema: fixture.as_ref().map(|fixture| fixture.host_schema.clone()),
        role,
        layout,
        validated,
        admin_url: postgres_url.to_string(),
        runtime_url,
        nodes_qualified,
        nodes_id,
        nodes_workspace_id,
        nodes_parent_id,
        nodes_name,
        nodes_deleted_at,
        nodes_current_revision_id,
        nodes_kind,
        revisions_qualified,
        revisions_node_id,
        adapter: Arc::new(adapter),
        pool,
    })
}
