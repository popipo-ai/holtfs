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
    ByteStream, ErrorCode, FsError, ObjectInfo, ObjectInfoStream, ObjectLocator, StorageAdapter,
    StorageCaps, validate_object_prefix,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use crate::{
    bounded_read_range, locator_logical_key, reject_borrowed_write,
    require_staging_presign_put_key, validate_mime_type,
};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// 错误消息中的路径渲染为「相对内容根目录的逻辑路径」，绝不把宿主绝对路径
/// 写进 agent 面向的错误文本。
fn logical_display(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        Ok(_) => ".".to_string(),
        Err(_) => "<outside local root>".to_string(),
    }
}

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
                        logical_display(root, &current)
                    ),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(FsError::new(
                    ErrorCode::Backend,
                    format!("inspect {}: {error}", logical_display(root, &current)),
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
            format!(
                "inspect local object {}: {error}",
                logical_display(&state.root, &path)
            ),
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(FsError::new(
            ErrorCode::InvalidPath,
            format!(
                "symbolic links are not allowed in local object paths: {}",
                logical_display(&state.root, &path)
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
                format!(
                    "read last-modified for {}: {error}",
                    logical_display(&state.root, &path)
                ),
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
                let display = logical_display(&state.root, &directory);
                return Some(finish_local_list_with_error(
                    state,
                    FsError::new(ErrorCode::Backend, format!("read_dir {display}: {error}")),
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

    /// 已校验 key 的元数据直取（trait `head` 的内部路径；`copy` 的存在性检查同样
    /// 走这里，不重建 locator 二次复检）。
    async fn head_key(&self, key: &str) -> Result<ObjectInfo, FsError> {
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(ErrorCode::Backend, format!("inspect {key}: {error}"))
            }
        })?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {key} is not a regular file"),
            ));
        }
        let last_modified = metadata
            .modified()
            .map(DateTime::<Utc>::from)
            .map_err(|error| {
                FsError::new(
                    ErrorCode::Backend,
                    format!("read last-modified for {key}: {error}"),
                )
            })?;
        Ok(ObjectInfo::new(
            key.to_string(),
            metadata.len(),
            last_modified,
            None,
        ))
    }
}

#[async_trait]
impl StorageAdapter for LocalFsAdapter {
    fn capabilities(&self) -> StorageCaps {
        StorageCaps::local()
    }

    async fn put(&self, locator: &ObjectLocator, data: Bytes, mime: &str) -> Result<(), FsError> {
        reject_borrowed_write(locator, "put")?;
        let key = locator_logical_key(locator)?;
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
            .map_err(|e| FsError::new(ErrorCode::Backend, format!("write {key}: {e}")))
    }

    async fn get(
        &self,
        locator: &ObjectLocator,
        range: Option<Range<u64>>,
        max_bytes: NonZeroU64,
    ) -> Result<Bytes, FsError> {
        let key = locator_logical_key(locator)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let mut file = tokio::fs::File::open(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(ErrorCode::Backend, format!("open {key}: {e}"))
            }
        })?;
        let metadata = file
            .metadata()
            .await
            .map_err(|error| FsError::new(ErrorCode::Backend, format!("inspect {key}: {error}")))?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {key} is not a regular file"),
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
            .map_err(|error| FsError::new(ErrorCode::Backend, format!("seek {key}: {error}")))?;
        let mut data = vec![0; selected_size];
        file.read_exact(&mut data)
            .await
            .map_err(|error| FsError::new(ErrorCode::Backend, format!("read {key}: {error}")))?;
        Ok(Bytes::from(data))
    }

    async fn head(&self, locator: &ObjectLocator) -> Result<ObjectInfo, FsError> {
        self.head_key(locator_logical_key(locator)?).await
    }

    async fn get_stream(&self, locator: &ObjectLocator) -> Result<ByteStream, FsError> {
        let key = locator_logical_key(locator)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        let file = tokio::fs::File::open(&path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                FsError::not_found(format!("object {key}"))
            } else {
                FsError::new(ErrorCode::Backend, format!("open {key}: {error}"))
            }
        })?;
        let metadata = file
            .metadata()
            .await
            .map_err(|error| FsError::new(ErrorCode::Backend, format!("inspect {key}: {error}")))?;
        if !metadata.is_file() {
            return Err(FsError::new(
                ErrorCode::WrongKind,
                format!("local object {key} is not a regular file"),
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
        if let Err(error) = validate_object_prefix(prefix) {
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

    async fn copy(&self, from: &ObjectLocator, to: &ObjectLocator) -> Result<(), FsError> {
        reject_borrowed_write(from, "copy")?;
        reject_borrowed_write(to, "copy")?;
        let from = locator_logical_key(from)?;
        let to = locator_logical_key(to)?;
        if from == to {
            self.head_key(from).await?;
            return Ok(());
        }
        self.head_key(from).await?;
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
                    FsError::new(ErrorCode::Backend, format!("copy {from} to {to}: {error}"))
                }
            })
    }

    async fn presign_get(
        &self,
        locator: &ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        let key = locator_logical_key(locator)?;
        Err(FsError::unsupported(
            format!("presign_get for {key}"),
            "local-fs",
        ))
    }

    async fn presign_put(
        &self,
        locator: &ObjectLocator,
        _ttl: Duration,
    ) -> Result<String, FsError> {
        let key = require_staging_presign_put_key(locator)?;
        Err(FsError::unsupported(
            format!("presign_put for {key}"),
            "local-fs",
        ))
    }

    async fn delete(&self, locator: &ObjectLocator) -> Result<(), FsError> {
        reject_borrowed_write(locator, "delete")?;
        let key = locator_logical_key(locator)?;
        let path = self.full_path(key);
        self.reject_symlink_path(&path).await?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FsError::new(
                ErrorCode::Backend,
                format!("delete {key}: {e}"),
            )),
        }
    }
}
