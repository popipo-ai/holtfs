//! SQLite read/write connection wrappers.

use std::{
    any::Any,
    borrow::Cow,
    ops::{Deref, DerefMut},
};

use holtfs_core::{Dialect, ErrorCode, FsError};
use sqlx::{
    Connection as _,
    pool::PoolConnection,
    sqlite::{SqliteConnection, SqlitePool},
};

use crate::error::map_db_err;

/// 写操作所用的连接：自治模式持有 adapter 自己的事务；宿主模式重借调用方连接。
/// 两种形态实现同一 `Deref<Target = SqliteConnection>`，使写路径只维护一份 SQL。
pub(crate) enum SqliteWriteConnection<'a> {
    Autonomous(sqlx::Transaction<'a, sqlx::Sqlite>),
    Host(sqlx::Transaction<'a, sqlx::Sqlite>),
}

impl<'a> SqliteWriteConnection<'a> {
    pub(crate) async fn begin(
        pool: &'a SqlitePool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::postgres::PgConnection>() {
                "postgres"
            } else {
                "unknown"
            };
            let connection = host
                .downcast_mut::<SqliteConnection>()
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Sqlite, actual))?;
            return connection
                .begin()
                .await
                .map(Self::Host)
                .map_err(|error| map_db_err("begin host savepoint", &error));
        }
        let connection = pool
            .acquire()
            .await
            .map_err(|e| map_db_err("acquire write connection", &e))?;
        sqlx::Transaction::begin(connection, Some(Cow::Borrowed("BEGIN IMMEDIATE")))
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

impl Deref for SqliteWriteConnection<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for SqliteWriteConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Autonomous(tx) => tx,
            Self::Host(conn) => conn,
        }
    }
}

/// 读操作所用的连接。事务内读取必须复用宿主连接，才能看见未提交的前序写入。
pub(crate) enum SqliteReadConnection<'a> {
    Pooled(PoolConnection<sqlx::Sqlite>),
    Host(&'a mut SqliteConnection),
}

impl<'a> SqliteReadConnection<'a> {
    pub(crate) async fn acquire(
        pool: &SqlitePool,
        host: Option<&'a mut (dyn Any + Send)>,
    ) -> Result<Self, FsError> {
        if let Some(host) = host {
            let actual = if host.is::<sqlx::postgres::PgConnection>() {
                "postgres"
            } else {
                "unknown"
            };
            // 批次事务句柄：借其内部连接读，才能看见批内未提交写入。
            if host.is::<sqlx::Transaction<'static, sqlx::Sqlite>>() {
                let batch = host
                    .downcast_mut::<sqlx::Transaction<'static, sqlx::Sqlite>>()
                    .ok_or_else(|| {
                        FsError::new(ErrorCode::Internal, "batch handle type check drifted")
                    })?;
                return Ok(Self::Host(batch));
            }
            return host
                .downcast_mut::<SqliteConnection>()
                .map(Self::Host)
                .ok_or_else(|| FsError::dialect_mismatch(Dialect::Sqlite, actual));
        }
        pool.acquire()
            .await
            .map(Self::Pooled)
            .map_err(|e| map_db_err("acquire read connection", &e))
    }
}

impl Deref for SqliteReadConnection<'_> {
    type Target = SqliteConnection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}

impl DerefMut for SqliteReadConnection<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pooled(conn) => conn,
            Self::Host(conn) => conn,
        }
    }
}
