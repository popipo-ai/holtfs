//! PostgreSQL read/write connection wrappers.

use std::{
    any::Any,
    ops::{Deref, DerefMut},
};

use holtfs_core::{Dialect, ErrorCode, FsError};
use sqlx::{Connection as _, pool::PoolConnection, postgres::PgPool};

use crate::error::map_db_err;

/// 写操作所用的连接：自治模式持有 adapter 自己的事务；宿主模式重借调用方连接。
/// 两种形态实现同一 `Deref<Target = PgConnection>`，使写路径只维护一份 SQL。
pub(crate) enum PostgresWriteConnection<'a> {
    Autonomous(sqlx::Transaction<'a, sqlx::Postgres>),
    Host(sqlx::Transaction<'a, sqlx::Postgres>),
}

impl<'a> PostgresWriteConnection<'a> {
    pub(crate) async fn begin(
        pool: &'a PgPool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::sqlite::SqliteConnection>() {
                "sqlite"
            } else {
                "unknown"
            };
            // 批次句柄：core 的 `begin_batch` 传递 `Transaction<'static, Postgres>`；
            // 在其上再 `begin()` 由 sqlx 发出 `SAVEPOINT`（事务深度 > 1）。
            if host.is::<sqlx::Transaction<'static, sqlx::Postgres>>() {
                let batch = host
                    .downcast_mut::<sqlx::Transaction<'static, sqlx::Postgres>>()
                    .ok_or_else(|| {
                        FsError::new(ErrorCode::Internal, "batch handle type check drifted")
                    })?;
                return batch
                    .begin()
                    .await
                    .map(Self::Host)
                    .map_err(|error| map_db_err("begin host savepoint", &error));
            }
            let connection = host
                .downcast_mut::<sqlx::postgres::PgConnection>()
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Postgres, actual))?;
            return connection
                .begin()
                .await
                .map(Self::Host)
                .map_err(|error| map_db_err("begin host savepoint", &error));
        }
        pool.begin()
            .await
            .map(Self::Autonomous)
            .map_err(|e| map_db_err("begin", &e))
    }

    pub(crate) async fn commit(self) -> Result<(), FsError> {
        match self {
            Self::Autonomous(tx) | Self::Host(tx) => {
                tx.commit().await.map_err(|e| map_db_err("commit", &e))
            }
        }
    }
}

impl Deref for PostgresWriteConnection<'_> {
    type Target = sqlx::postgres::PgConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for PostgresWriteConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

/// 读操作所用的连接。事务内读取必须复用宿主连接，才能看见未提交的前序写入。
pub(crate) enum PostgresReadConnection<'a> {
    Pooled(PoolConnection<sqlx::Postgres>),
    Host(&'a mut sqlx::postgres::PgConnection),
}

impl<'a> PostgresReadConnection<'a> {
    pub(crate) async fn acquire(
        pool: &PgPool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::sqlite::SqliteConnection>() {
                "sqlite"
            } else {
                "unknown"
            };
            // 批次事务句柄：借其内部连接读，才能看见批内未提交写入。
            // 先 is() 再 downcast（先借后判会撑爆 NLL）。
            if host.is::<sqlx::Transaction<'static, sqlx::Postgres>>() {
                let batch = host
                    .downcast_mut::<sqlx::Transaction<'static, sqlx::Postgres>>()
                    .ok_or_else(|| {
                        FsError::new(ErrorCode::Internal, "batch handle type check drifted")
                    })?;
                return Ok(Self::Host(batch));
            }
            return host
                .downcast_mut::<sqlx::postgres::PgConnection>()
                .map(Self::Host)
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Postgres, actual));
        }
        pool.acquire()
            .await
            .map(Self::Pooled)
            .map_err(|e| map_db_err("acquire read connection", &e))
    }
}

impl Deref for PostgresReadConnection<'_> {
    type Target = sqlx::postgres::PgConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for PostgresReadConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}
