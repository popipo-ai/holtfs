//! Private PyO3 transport for the public async Python SDK.
//!
//! The module converts Python-owned values and asyncio futures only. Domain behavior,
//! cancellation tokens, staging handles, and close settlement stay in the shared private bridge.

#![forbid(unsafe_code)]
#![allow(
    clippy::result_large_err,
    reason = "PyErr is the required owned exception transport at the Python boundary"
)]

use std::sync::Arc;

use holtfs_sdk_ffi::{
    FfiConfig, FfiError, FfiJsonOutcome, FfiReadOutcome, FfiShellOutcome, FfiStringOutcome,
    FfiU64Outcome, FfiUndoOptions, FfiVoidOutcome, FfiWriteOptions, HoltFsBridge,
    builtin_command_catalog_json as ffi_builtin_command_catalog_json,
};
use pyo3::{
    Bound, Py, PyAny, PyErr, PyResult, Python, create_exception,
    exceptions::PyException,
    prelude::{PyModule, PyModuleMethods, PyResult as PreludePyResult},
    pyclass, pyfunction, pymethods, pymodule,
    types::PyBytes,
    wrap_pyfunction,
};
use serde::Deserialize;

const ERROR_PREFIX: &str = "HOLTFS_STRUCTURED_ERROR:";

/// Return the canonical Rust L2 command catalog without constructing a client.
#[pyfunction]
fn builtin_command_catalog_json() -> PyResult<String> {
    string_outcome(ffi_builtin_command_catalog_json())
}

create_exception!(
    holtfs_sdk_python,
    NativeError,
    PyException,
    "Private exception carrying a structured HoltFS JSON payload."
);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeWriteOptions {
    #[serde(default)]
    base_revision_id: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

impl From<NativeWriteOptions> for FfiWriteOptions {
    fn from(options: NativeWriteOptions) -> Self {
        Self::new(
            options.base_revision_id,
            options.mime_type,
            options.idempotency_key,
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeUndoOptions {
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    on_conflict: Option<String>,
}

impl From<NativeUndoOptions> for FfiUndoOptions {
    fn from(options: NativeUndoOptions) -> Self {
        Self::new(options.idempotency_key, options.on_conflict)
    }
}

/// Private native client retained by the Python wrapper.
#[pyclass(module = "holtfs._native")]
pub struct NativeClient {
    bridge: Arc<HoltFsBridge>,
}

impl std::fmt::Debug for NativeClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeClient")
            .field("bridge", &self.bridge)
            .finish()
    }
}

#[pymethods]
impl NativeClient {
    #[new]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "PyO3 owns Python strings at the native boundary"
    )]
    fn new(config_json: String, workspace: String, actor: String) -> PyResult<Self> {
        let config = FfiConfig::from_json(&config_json).map_err(native_error)?;
        Ok(Self {
            bridge: HoltFsBridge::new(config, workspace, actor),
        })
    }

    fn begin_operation(&self, operation_id: u64) -> PyResult<()> {
        void_outcome(self.bridge.begin_operation(operation_id))
    }

    fn cancel_operation(&self, operation_id: u64) -> bool {
        self.bridge.cancel_operation(operation_id)
    }

    fn abandon_operation(&self, operation_id: u64) -> bool {
        self.bridge.abandon_operation(operation_id)
    }

    fn open<'py>(&self, py: Python<'py>, operation_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            void_outcome(bridge.open(operation_id).await)
        })
    }

    fn mkdir<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        parents: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.mkdir(operation_id, path, parents).await
        })
    }

    fn write<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        content: Vec<u8>,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge.write(operation_id, path, content, options).await
        })
    }

    fn read<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            read_outcome(bridge.read(operation_id, path).await)
        })
    }

    fn read_url<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        ttl_nanos: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            string_outcome(bridge.read_url(operation_id, path, ttl_nanos).await)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn edit<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        old_text: String,
        replacement: String,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge
                .edit(operation_id, path, old_text, replacement, options)
                .await
        })
    }

    fn move_path<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        source: String,
        destination: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.move_path(operation_id, source, destination).await
        })
    }

    fn remove<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        recursive: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            u64_outcome(bridge.remove(operation_id, path, recursive).await)
        })
    }

    fn restore<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            void_outcome(bridge.restore(operation_id, path).await)
        })
    }

    fn list<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.list(operation_id, path).await
        })
    }

    fn find<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        glob: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.find(operation_id, path, glob).await
        })
    }

    fn grep<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        pattern: String,
        ignore_case: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.grep(operation_id, path, pattern, ignore_case).await
        })
    }

    fn stat<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.stat(operation_id, path).await
        })
    }

    fn log<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: Option<String>,
        last: u32,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.log(operation_id, path, last).await
        })
    }

    fn undo<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        revision_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.undo(operation_id, path, revision_id).await
        })
    }

    fn savepoint<'py>(&self, py: Python<'py>, operation_id: u64) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| bridge.savepoint(operation_id).await)
    }

    fn undo_to<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        savepoint_json: String,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = undo_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge.undo_to(operation_id, savepoint_json, options).await
        })
    }

    fn stage<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        ttl_nanos: u64,
        idempotency_key: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.stage(operation_id, ttl_nanos, idempotency_key).await
        })
    }

    fn staging_info<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.staging_info(operation_id, session_id).await
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn staging_write<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        path: String,
        content: Vec<u8>,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge
                .staging_write(operation_id, session_id, path, content, options)
                .await
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn staging_edit<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        path: String,
        old_text: String,
        replacement: String,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge
                .staging_edit(
                    operation_id,
                    session_id,
                    path,
                    old_text,
                    replacement,
                    options,
                )
                .await
        })
    }

    fn staging_mkdir<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        path: String,
        parents: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge
                .staging_mkdir(operation_id, session_id, path, parents)
                .await
        })
    }

    fn staging_move<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        source: String,
        destination: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge
                .staging_move(operation_id, session_id, source, destination)
                .await
        })
    }

    fn staging_remove<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        path: String,
        recursive: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge
                .staging_remove(operation_id, session_id, path, recursive)
                .await
        })
    }

    fn staging_restore<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
        path: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.staging_restore(operation_id, session_id, path).await
        })
    }

    fn staging_commit<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.staging_commit(operation_id, session_id).await
        })
    }

    fn staging_abort<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        session_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            void_outcome(bridge.staging_abort(operation_id, session_id).await)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn request_upload<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        expected_sha256: String,
        expected_size: u64,
        mime_type: String,
        ttl_nanos: u64,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge
                .request_upload(
                    operation_id,
                    path,
                    expected_sha256,
                    expected_size,
                    mime_type,
                    ttl_nanos,
                    options,
                )
                .await
        })
    }

    fn finalize_upload<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        upload_id: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge.finalize_upload(operation_id, upload_id).await
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn adopt<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        path: String,
        key: String,
        mode: String,
        declared_sha256: Option<String>,
        declared_size: Option<u64>,
        options_json: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = write_options(options_json)?;
        self.json_future(py, async move |bridge| {
            bridge
                .adopt(
                    operation_id,
                    path,
                    key,
                    mode,
                    declared_sha256,
                    declared_size,
                    options,
                )
                .await
        })
    }

    fn gc_orphans<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        grace_nanos: u64,
        batch_size: u64,
        dry_run: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.json_future(py, async move |bridge| {
            bridge
                .gc_orphans(operation_id, grace_nanos, batch_size, dry_run)
                .await
        })
    }

    fn exec<'py>(
        &self,
        py: Python<'py>,
        operation_id: u64,
        source: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            shell_outcome(bridge.exec(operation_id, source).await)
        })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(
            py,
            async move { void_outcome(bridge.close().await) },
        )
    }
}

impl NativeClient {
    fn json_future<'py, F, Fut>(&self, py: Python<'py>, operation: F) -> PyResult<Bound<'py, PyAny>>
    where
        F: FnOnce(Arc<HoltFsBridge>) -> Fut + Send + 'static,
        Fut: Future<Output = FfiJsonOutcome> + Send + 'static,
    {
        let bridge = Arc::clone(&self.bridge);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            json_outcome(operation(bridge).await)
        })
    }
}

use std::future::Future;

fn write_options(json: &str) -> PyResult<FfiWriteOptions> {
    serde_json::from_str::<NativeWriteOptions>(json)
        .map(FfiWriteOptions::from)
        .map_err(|_| PyException::new_err("write options JSON is invalid"))
}

fn undo_options(json: &str) -> PyResult<FfiUndoOptions> {
    serde_json::from_str::<NativeUndoOptions>(json)
        .map(FfiUndoOptions::from)
        .map_err(|_| PyException::new_err("undo options JSON is invalid"))
}

fn void_outcome(outcome: FfiVoidOutcome) -> PyResult<()> {
    match outcome.error {
        None => Ok(()),
        Some(error) => Err(native_error(error)),
    }
}

fn json_outcome(outcome: FfiJsonOutcome) -> PyResult<String> {
    match outcome.error {
        None => Ok(outcome.json),
        Some(error) => Err(native_error(error)),
    }
}

fn string_outcome(outcome: FfiStringOutcome) -> PyResult<String> {
    match outcome.error {
        None => Ok(outcome.value),
        Some(error) => Err(native_error(error)),
    }
}

fn u64_outcome(outcome: FfiU64Outcome) -> PyResult<u64> {
    match outcome.error {
        None => Ok(outcome.value),
        Some(error) => Err(native_error(error)),
    }
}

fn read_outcome(outcome: FfiReadOutcome) -> PyResult<(Py<PyBytes>, String, bool)> {
    match outcome.error {
        None => Python::attach(|py| {
            Ok((
                PyBytes::new(py, &outcome.data).unbind(),
                outcome.mime_type,
                outcome.inline,
            ))
        }),
        Some(error) => Err(native_error(error)),
    }
}

fn shell_outcome(outcome: FfiShellOutcome) -> PyResult<(u8, Py<PyBytes>, String)> {
    match outcome.error {
        None => Python::attach(|py| {
            Ok((
                outcome.status,
                PyBytes::new(py, &outcome.stdout).unbind(),
                outcome.stderr,
            ))
        }),
        Some(error) => Err(native_error(error)),
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "native outcomes transfer their owned error into the Python exception"
)]
fn native_error(error: FfiError) -> PyErr {
    let encoded = serde_json::to_string(&error).unwrap_or_else(|_| {
        "{\"code\":\"internal\",\"message\":\"failed to encode structured \
         error\",\"hint\":null,\"path\":null,\"constraint\":null,\"retryable\":false}"
            .to_string()
    });
    NativeError::new_err(format!("{ERROR_PREFIX}{encoded}"))
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PreludePyResult<()> {
    module.add_class::<NativeClient>()?;
    module.add_function(wrap_pyfunction!(builtin_command_catalog_json, module)?)?;
    module.add("NativeError", module.py().get_type::<NativeError>())?;
    Ok(())
}
