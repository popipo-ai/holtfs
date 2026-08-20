//! local-fs 后端（开发用）。presign 返回结构化 `unsupported`——不返回
//! `file://` 伪装 URL（会暴露宿主文件系统路径并绕过内容访问边界）。

use std::{
    io::SeekFrom,
    num::NonZeroU64,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use holtfs_core::{
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, StorageAdapter, StorageCaps,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use crate::{bounded_read_range, validate_mime_type, validate_object_key, validate_prefix};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

struct LocalListState {
    root: PathBuf,
    prefix: String,
    pending_dirs: Vec<PathBuf>,
    current_dir: Option<tokio::fs::ReadDir>,
    done: bool,
}

async fn reject_symlink_path(root: &Path, path: &Path) -> Result<(), FsError> {
    let relative = path.strip_prefix(root).map_err(|error| {
        FsError::new(
            ErrorCode::InvalidPath,
            format!("object path escaped local root: {error}"),
        )
    })?;
    let mut current = root.to_path_buf();
    for component in std::iter::once(Path::new(""))
        .chain(relative.ancestors().collect::<Vec<_>>().into_iter().rev())
    {
        if !component.as_os_str().is_empty() {
            current = root.join(component);
        }
        match tokio::fs::symlink_metadata(&current).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(FsError::new(
                    ErrorCode::InvalidPath,
                    format!(
                        "symbolic links are not allowed in local object paths: {}",
                        current.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(FsError::new(
                    ErrorCode::Backend,
                    format!("inspect {}: {error}", current.display()),
                ));
            }
        }
    }
    Ok(())
}

fn finish_local_list_with_error(
    mut state: LocalListState,
    error: FsError,
) -> (Result<ObjectInfo, FsError>, LocalListState) {
    state.done = true;
    (Err(error), state)
}

async fn local_info_from_entry(
    state: &mut LocalListState,
    entry: tokio::fs::DirEntry,
) -> Result<Option<ObjectInfo>, FsError> {
    let path = entry.path();
    let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
        FsError::new(
            ErrorCode::Backend,
            format!("inspect local object {}: {error}", path.display()),
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            format!(
                "symbolic links are not allowed in local object paths: {}",
                path.display()
            ),
        ));
    }
    if metadata.is_dir() {
        state.pending_dirs.push(path);
        return Ok(None);
    }
    if !metadata.is_file() {
        return Ok(None);
    }
    let relative = path.strip_prefix(&state.root).map_err(|error| {
        FsError::new(
            ErrorCode::InvalidPath,
            format!("local object escaped configured root: {error}"),
        )
    })?;
    let logical = relative
        .to_str()
        .ok_or_else(|| {
            FsError::new(
                ErrorCode::InvalidPath,
                "local object key is not valid UTF-8",
            )
        })?
        .replace('\\', "/");
    if !logical.starts_with(&state.prefix) {
        return Ok(None);
    }
    let modified = metadata
        .modified()
        .map(DateTime::<Utc>::from)
        .map_err(|error| {
            FsError::new(
                ErrorCode::Backend,
                format!("read last-modified for {}: {error}", path.display()),
            )
        })?;
    Ok(Some(ObjectInfo::new(
        logical,
        metadata.len(),
        modified,
        None,
    )))
}

async fn next_local_object(
    mut state: LocalListState,
) -> Option<(Result<ObjectInfo, FsError>, LocalListState)> {
    if state.done {
        return None;
    }
    loop {
        if let Some(directory) = state.current_dir.as_mut() {
            let entry = match directory.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    state.current_dir = None;
                    continue;
                }
                Err(error) => {
                    return Some(finish_local_list_with_error(
                        state,
                        FsError::new(
                            ErrorCode::Backend,
                            format!("read local object directory entry: {error}"),
                        ),
                    ));
                }
            };
            match local_info_from_entry(&mut state, entry).await {
                Ok(Some(info)) => return Some((Ok(info), state)),
                Ok(None) => continue,
                Err(error) => return Some(finish_local_list_with_error(state, error)),
            }
        }

        let directory = state.pending_dirs.pop()?;
        if let Err(error) = reject_symlink_path(&state.root, &directory).await {
            return Some(finish_local_list_with_error(state, error));
        }
        match tokio::fs::read_dir(&directory).await {
            Ok(read_dir) => state.current_dir = Some(read_dir),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Some(finish_local_list_with_error(
                    state,
                    FsError::new(
                        ErrorCode::Backend,
                        format!("read_dir {}: {error}", directory.display()),
                    ),
                ));
            }
        }
    }
}

/// 宿主本地文件系统后端。
#[derive(Debug)]
pub struct LocalFsAdapter {
    root: std::path::PathBuf,
}

impl LocalFsAdapter {
    /// 以 `root` 为内容根目录。
    #[must_use]
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn full_path(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    /// 拒绝 root 或 key 已存在路径段中的符号链接，避免 local 后端沿链接逃出根目录。
    async fn reject_symlink_path(&self, path: &Path) -> Result<(), FsError> {
        reject_symlink_path(&self.root, path).await
    }
}

#[async_trait]
impl StorageAdapter for LocalFsAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, key: &str, data: Bytes, mime: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        validate_mime_type(mime)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| FsError::new(ErrorCode::Backend, format!("mkdir: {e}")))?;
            self.reject_symlink_path(parent).await?;
        }
        tokio::fs::write(&path, &data)
            .await
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("write {}: {e}", path.display())))
    }

    async fn get(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let mut file = tokio::fs::File::open(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(ErrorCode::Backend, format!("open {}: {e}", path.display()))
            }
        })?;
        let metadata = file.metadata().await.map_err(|error| {
            FsError::new(
                ErrorCode::Backend,
                format!("inspect {}: {error}", path.display()),
            )
        })?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {} is not a regular file", path.display()),
            ));
        }
        let selected = bounded_read_range(metadata.len(), range, max_bytes)?;
        let selected_size = usize::try_from(selected.end - selected.start).map_err(|_| {
            FsError::new(
                ErrorCode::QuotaExceeded,
                "selected object range exceeds this platform's allocation limit",
            )
            .with_constraint("storage_get_max_bytes")
        })?;
        file.seek(SeekFrom::Start(selected.start))
            .await
            .map_err(|error| {
                FsError::new(
                    ErrorCode::Backend,
                    format!("seek {}: {error}", path.display()),
                )
            })?;
        let mut data = vec![0; selected_size];
        file.read_exact(&mut data).await.map_err(|error| {
            FsError::new(
                ErrorCode::Backend,
                format!("read {}: {error}", path.display()),
            )
        })?;
        Ok(Bytes::from(data))
    }

    async fn head(&self, key: &str) -> Result<ObjectInfo, FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(
                    ErrorCode::Backend,
                    format!("inspect {}: {error}", path.display()),
                )
            }
        })?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {} is not a regular file", path.display()),
            ));
        }
        let last_modified = metadata
            .modified()
            .map(DateTime::<Utc>::from)
            .map_err(|error| {
                FsError::new(
                    ErrorCode::Backend,
                    format!("read last-modified for {}: {error}", path.display()),
                )
            })?;
        Ok(ObjectInfo::new(
            key.to_string(),
            metadata.len(),
            last_modified,
            None,
        ))
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream, FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let file = tokio::fs::File::open(&path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(
                    ErrorCode::Backend,
                    format!("open {}: {error}", path.display()),
                )
            }
        })?;
        let metadata = file.metadata().await.map_err(|error| {
            FsError::new(
                ErrorCode::Backend,
                format!("inspect {}: {error}", path.display()),
            )
        })?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {} is not a regular file", path.display()),
            ));
        }
        let stream_key = key.to_string();
        Ok(Box::pin(futures::stream::try_unfold(
            (file, stream_key),
            |(mut file, stream_key)| async move {
                let mut chunk = vec![0; STREAM_CHUNK_SIZE];
                let read = file.read(&mut chunk).await.map_err(|error| {
                    FsError::new(
                        ErrorCode::Backend,
                        format!("stream local object {stream_key}: {error}"),
                    )
                })?;
                if read == 0 {
                    return Ok(None);
                }
                chunk.truncate(read);
                Ok(Some((Bytes::from(chunk), (file, stream_key))))
            },
        )))
    }

    fn list_stream(&self, prefix: &str) -> ObjectInfoStream {
        if let Err(error) = validate_prefix(prefix) {
            return Box::pin(futures::stream::once(async move { Err(error) }));
        }
        let scope = prefix
            .strip_suffix('/')
            .unwrap_or_else(|| prefix.rsplit_once('/').map_or("", |(parent, _name)| parent));
        let state = LocalListState {
            root: self.root.clone(),
            prefix: prefix.to_string(),
            pending_dirs: vec![self.root.join(scope)],
            current_dir: None,
            done: false,
        };
        Box::pin(futures::stream::unfold(state, next_local_object))
    }

    async fn copy(&self, from: &str, to: &str) -> Result<(), FsError> {
        validate_object_key(from)?;
        validate_object_key(to)?;
        if from == to {
            self.head(from).await?;
            return Ok(());
        }
        self.head(from).await?;
        let source = self.full_path(from);
        let destination = self.full_path(to);
        self.reject_symlink_path(&source).await?;
        self.reject_symlink_path(&destination).await?;
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| FsError::new(ErrorCode::Backend, format!("mkdir: {error}")))?;
            self.reject_symlink_path(parent).await?;
        }
        tokio::fs::copy(&source, &destination)
            .await
            .map(|_size| ())
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    FsError::not_found(format!("object {from}"))
                } else {
                    FsError::new(
                        ErrorCode::Backend,
                        format!(
                            "copy {} to {}: {error}",
                            source.display(),
                            destination.display()
                        ),
                    )
                }
            })
    }

    async fn presign_get(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        Err(FsError::unsupported(
            format!("presign_get for {key}"),
            "local-fs",
        ))
    }

    async fn presign_put(&self, key: &str, _ttl: Duration) -> Result<String, FsError> {
        validate_object_key(key)?;
        Err(FsError::unsupported(
            format!("presign_put for {key}"),
            "local-fs",
        ))
    }

    async fn delete(&self, key: &str) -> Result<(), FsError> {
        validate_object_key(key)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FsError::new(
                ErrorCode::Backend,
                format!("delete {}: {e}", path.display()),
            )),
        }
    }
}
