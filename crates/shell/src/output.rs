//! Shared byte-budget enforcement for handlers, pipelines, and complete sources.

use std::fmt;

use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError};

#[derive(Debug)]
pub(crate) struct BoundedOutput {
    bytes: Vec<u8>,
    limit: u64,
}

impl BoundedOutput {
    pub(crate) const fn new(limit: u64) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), FsError> {
        let current = u64::try_from(self.bytes.len()).map_err(|_| output_quota_error())?;
        let added = u64::try_from(bytes.len()).map_err(|_| output_quota_error())?;
        let total = current.checked_add(added).ok_or_else(output_quota_error)?;
        if total > self.limit {
            return Err(output_quota_error());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn push_str(&mut self, value: &str) -> Result<(), FsError> {
        self.push(value.as_bytes())
    }

    pub(crate) fn push_fmt(&mut self, arguments: fmt::Arguments<'_>) -> Result<(), FsError> {
        let mut rendered = String::new();
        fmt::write(&mut rendered, arguments).map_err(|_| {
            FsError::new(ErrorCode::Internal, "failed to format shell command output")
        })?;
        self.push_str(&rendered)
    }

    pub(crate) fn finish(self) -> Bytes {
        Bytes::from(self.bytes)
    }
}

pub(crate) fn ensure_within_limit(bytes: &Bytes, limit: u64) -> Result<(), FsError> {
    if u64::try_from(bytes.len()).map_or(true, |size| size > limit) {
        Err(output_quota_error())
    } else {
        Ok(())
    }
}

pub(crate) fn output_quota_error() -> FsError {
    FsError::new(
        ErrorCode::QuotaExceeded,
        "shell output exceeds the configured byte limit",
    )
    .with_constraint("max_output_bytes")
    .with_hint("request less output, narrow the path, or split the command")
}
