//! Standard `stdio` MCP server for the restricted HoltFS workspace surface.
//!
//! The transport is newline-delimited JSON-RPC 2.0 on stdin/stdout. stdout carries only protocol
//! responses; diagnostics are written to stderr by the binary. Every tool call is bounded by the
//! configured write mode: `direct`, `staging`, or `readonly` (see [ADR-0001] and the capability
//! sandbox rules in `AGENTS.md`).
//!
//! [ADR-0001]: ../../../docs/adr/0001-library-not-mount.md

use std::{collections::BTreeMap, fmt, fmt::Write as _, num::NonZeroUsize};

use clap::ValueEnum;
use holtfs::{
    Actor, ConflictPolicy, ErrorCode, FsConfig, FsError, Invocation, Limits, OutputMode, Program,
    RevisionContent, Savepoint, Shell, ShellExecution, StagedOp, StagedOpRecord, StagingSession,
    UndoOpts, WorkspaceFs, WorkspacePath, WriteOpts,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _};
use uuid::Uuid;

use crate::{CommandResult, public_error};

/// Latest MCP protocol revision understood by this server.
const PROTOCOL_LATEST: &str = "2025-11-25";

/// Protocol revisions accepted during `initialize` negotiation.
const PROTOCOL_SUPPORTED: [&str; 3] = ["2025-11-25", "2025-03-26", "2024-11-05"];

/// Default `--max-output-chars` budget.
const DEFAULT_MAX_OUTPUT_CHARS: usize = 16_000;

/// Unified-diff context lines around every change.
const DIFF_CONTEXT: usize = 3;

/// Maximum size of one newline-delimited JSON-RPC frame.
///
/// Frames are control messages; file payloads belong in the workspace, not in a single JSON
/// string. The cap keeps a hostile stream from growing the line buffer without bound.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes materialized from each side of a text diff.
const MAX_DIFF_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// JSON-RPC parser error code.
const PARSE_ERROR: i64 = -32_700;

/// JSON-RPC invalid-request error code.
const INVALID_REQUEST: i64 = -32_600;

/// JSON-RPC method-not-found error code.
const METHOD_NOT_FOUND: i64 = -32_601;

/// JSON-RPC invalid-params error code.
const INVALID_PARAMS: i64 = -32_602;

/// Write policy bound to one MCP session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum McpWriteMode {
    /// Writes hit the workspace immediately.
    #[default]
    Direct,
    /// Writes enter a session-local staging session and stay invisible until commit.
    Staging,
    /// Every write is refused before touching the database.
    Readonly,
}

impl McpWriteMode {
    /// Stable wire representation used in tool payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Staging => "staging",
            Self::Readonly => "readonly",
        }
    }
}

impl fmt::Display for McpWriteMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Behaviour knobs for one MCP session.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct McpOptions {
    /// Write policy enforced by every tool.
    pub write_mode: McpWriteMode,
    /// Whether the agent may commit a staging session without host intervention.
    pub allow_staging_commit: bool,
    /// Maximum UTF-8 characters of `holtfs_bash` / `holtfs_diff` text output per call.
    ///
    /// Structured tools (`holtfs_edit`, `holtfs_savepoint`, `holtfs_undo_to`, `holtfs_staging`)
    /// return bounded domain objects rather than free-form text.
    pub max_output_chars: NonZeroUsize,
}

impl McpOptions {
    /// Construct options with the given write mode and safe defaults.
    #[must_use]
    pub fn new(write_mode: McpWriteMode) -> Self {
        Self {
            write_mode,
            allow_staging_commit: false,
            max_output_chars: NonZeroUsize::new(DEFAULT_MAX_OUTPUT_CHARS)
                .unwrap_or(NonZeroUsize::MIN),
        }
    }

    /// Permit or forbid `holtfs_staging(action = "commit")`.
    #[must_use]
    pub const fn with_allow_staging_commit(mut self, allow: bool) -> Self {
        self.allow_staging_commit = allow;
        self
    }

    /// Override the per-call output budget.
    #[must_use]
    pub const fn with_max_output_chars(mut self, limit: NonZeroUsize) -> Self {
        self.max_output_chars = limit;
        self
    }
}

impl Default for McpOptions {
    fn default() -> Self {
        Self::new(McpWriteMode::Direct)
    }
}

/// One MCP stdio session bound to a workspace.
#[derive(Debug)]
pub struct McpServer {
    fs: WorkspaceFs,
    shell: Shell,
    options: McpOptions,
    staging: Option<StagingSession>,
    /// Session-local view of files changed by staged writes.
    ///
    /// The core staging store keeps operations, not a readable shadow, so composing an append or
    /// a second edit on the committed tree would lose earlier staged bytes (or pin a stale CAS
    /// base and fail the whole commit). This map mirrors the TypeScript `HoltFsBash` shadow.
    staged_files: BTreeMap<WorkspacePath, StagedContent>,
}

/// Session-local staged file state.
#[derive(Clone, Debug)]
enum StagedContent {
    /// Exact bytes the staged session will produce for this path.
    Bytes {
        data: bytes::Bytes,
        mime_type: String,
    },
    /// The path is soft-deleted by a staged operation.
    Deleted,
    /// A large external write was staged and its bytes are not held in memory.
    Unknown,
}

impl McpServer {
    /// Bind a server to an already opened workspace.
    #[must_use]
    pub fn new(fs: WorkspaceFs, options: McpOptions) -> Self {
        let shell = Shell::new(fs.clone());
        Self {
            fs,
            shell,
            options,
            staging: None,
            staged_files: BTreeMap::new(),
        }
    }

    /// Serve newline-delimited JSON-RPC until EOF, writing one response line per request.
    ///
    /// Malformed lines yield a protocol error response. Notifications (requests without an
    /// `id`) never produce output. A closed peer (broken pipe) is treated as a normal end.
    pub async fn serve_io<R, W>(&mut self, reader: R, writer: W) -> Result<(), FsError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = reader;
        let mut writer = writer;
        let mut frame = Vec::new();
        loop {
            match read_frame(&mut reader, &mut frame)
                .await
                .map_err(|_| FsError::new(ErrorCode::Backend, "failed to read from MCP stdin"))?
            {
                FrameRead::Eof => return Ok(()),
                FrameRead::TooLarge => {
                    let response = rpc_error(
                        Value::Null,
                        PARSE_ERROR,
                        "Parse error",
                        Some(format!("frame exceeds {MAX_FRAME_BYTES} bytes")),
                    );
                    if matches!(
                        write_response(&mut writer, &response).await?,
                        WriteOutcome::Closed
                    ) {
                        return Ok(());
                    }
                    continue;
                }
                FrameRead::Frame => {}
            }
            let Ok(text) = std::str::from_utf8(&frame) else {
                let response = rpc_error(
                    Value::Null,
                    PARSE_ERROR,
                    "Parse error",
                    Some("frame is not valid UTF-8".to_string()),
                );
                if matches!(
                    write_response(&mut writer, &response).await?,
                    WriteOutcome::Closed
                ) {
                    return Ok(());
                }
                continue;
            };
            let source = text.trim();
            if source.is_empty() {
                continue;
            }
            let Some(response) = self.handle_line(source).await else {
                continue;
            };
            if matches!(
                write_response(&mut writer, &response).await?,
                WriteOutcome::Closed
            ) {
                return Ok(());
            }
        }
    }

    async fn handle_line(&mut self, source: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(source) {
            Ok(value) => value,
            Err(_) => {
                return Some(rpc_error(Value::Null, PARSE_ERROR, "Parse error", None));
            }
        };
        let Some(object) = value.as_object() else {
            return Some(rpc_error(
                Value::Null,
                INVALID_REQUEST,
                "Invalid Request",
                None,
            ));
        };
        // A request without an `id` is a notification: it never receives a response.
        let id = object.get("id").cloned()?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(rpc_error(
                id,
                INVALID_REQUEST,
                "Invalid Request",
                Some("jsonrpc must be \"2.0\"".to_string()),
            ));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(
                id,
                INVALID_REQUEST,
                "Invalid Request",
                Some("method must be a non-empty string".to_string()),
            ));
        };
        if method.is_empty() {
            return Some(rpc_error(
                id,
                INVALID_REQUEST,
                "Invalid Request",
                Some("method must be a non-empty string".to_string()),
            ));
        }
        let params = object.get("params");
        match method {
            "initialize" => Some(self.initialize(id, params)),
            "ping" => Some(rpc_success(id, json!({}))),
            "tools/list" => Some(rpc_success(id, json!({ "tools": self.tool_definitions() }))),
            "tools/call" => Some(self.call_tool(id, params).await),
            _ => Some(rpc_error(
                id,
                METHOD_NOT_FOUND,
                "Method not found",
                Some(format!("unknown method: {method}")),
            )),
        }
    }

    fn initialize(&self, id: Value, params: Option<&Value>) -> Value {
        let requested = match params {
            None | Some(Value::Null) => None,
            Some(Value::Object(object)) => match object.get("protocolVersion") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.as_str()),
                Some(_) => {
                    return rpc_error(
                        id,
                        INVALID_PARAMS,
                        "Invalid params",
                        Some("protocolVersion must be a string".to_string()),
                    );
                }
            },
            Some(_) => {
                return rpc_error(
                    id,
                    INVALID_PARAMS,
                    "Invalid params",
                    Some("params must be an object".to_string()),
                );
            }
        };
        let protocol_version = negotiate_protocol(requested);
        rpc_success(
            id,
            json!({
                "protocolVersion": protocol_version,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "holtfs",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": self.instructions(),
            }),
        )
    }

    fn instructions(&self) -> String {
        let commit_gate = if self.options.allow_staging_commit {
            "staging commit is enabled for this session"
        } else {
            "staging commit is refused until the host restarts the server with \
             --allow-staging-commit"
        };
        format!(
            "HoltFS workspace filesystem (write_mode: {mode}; {commit_gate}).\nUse \
             workspace-absolute paths only; `..`, `.`, NUL, and control characters are rejected. \
             The shell is a restricted, registry-dispatched subset: cat, cp, echo, find, grep, \
             head, log, ls, mkdir, mv, restore, rm, stat, tail, tree, undo, url, wc. No \
             expansions, assignments, background jobs, or external commands; only `echo` may \
             redirect with `>` or `>>`. Writes are whole-file overwrite/append, soft delete, or \
             move. A refusal or policy error is a top-level FsError JSON (read `code`, then \
             `hint`); a shell command that ran but failed returns the bash payload with the \
             FsError JSON in `stderr`. holtfs_bash and holtfs_diff text output is \
             character-budgeted (`truncated: true` when cut).\nTools: holtfs_bash (shell), \
             holtfs_edit (single text replacement), holtfs_diff (two files or two revisions), \
             holtfs_savepoint, holtfs_undo_to (direct mode only), holtfs_staging \
             (info/commit/abort).",
            mode = self.options.write_mode,
        )
    }

    fn tool_definitions(&self) -> Vec<Value> {
        vec![
            self.bash_definition(),
            self.edit_definition(),
            diff_definition(),
            savepoint_definition(),
            self.undo_definition(),
            staging_definition(),
        ]
    }

    fn bash_definition(&self) -> Value {
        let mode = self.options.write_mode;
        json!({
            "name": "holtfs_bash",
            "description": format!(
                "Execute one restricted HoltFS shell source. Current write mode: {mode}. \
                 Writes are refused before the database in readonly mode and staged (invisible \
                 until commit) in staging mode. Output is character-budgeted."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Restricted shell source, e.g. `ls -- /notes`.",
                    },
                },
                "required": ["command"],
                "additionalProperties": false,
            },
        })
    }

    fn edit_definition(&self) -> Value {
        let mode = self.options.write_mode;
        json!({
            "name": "holtfs_edit",
            "description": format!(
                "Replace exactly one occurrence of old_text with new_text. Zero matches return \
                 not_found; multiple matches return conflict. Write mode: {mode}."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-absolute file path." },
                    "old_text": { "type": "string", "description": "Exact text to replace." },
                    "new_text": { "type": "string", "description": "Replacement text." },
                    "base_revision_id": {
                        "type": "string",
                        "description": "Optional expected current revision UUID (CAS).",
                    },
                    "idempotency_key": {
                        "type": "string",
                        "description": "Optional replay-safe idempotency key.",
                    },
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false,
            },
        })
    }

    fn undo_definition(&self) -> Value {
        let mode = self.options.write_mode;
        json!({
            "name": "holtfs_undo_to",
            "description": format!(
                "Compensate every write after a savepoint token. Direct mode only (current \
                 write mode: {mode}). Conflict policy defaults to skip; abort rolls the whole \
                 batch back on the first conflict."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "savepoint": {
                        "type": ["object", "string"],
                        "description": "Savepoint JSON object or its JSON string form.",
                    },
                    "on_conflict": {
                        "type": "string",
                        "enum": ["skip", "abort"],
                        "description": "Conflict policy (default skip).",
                    },
                    "idempotency_key": {
                        "type": "string",
                        "description": "Optional replay-safe batch idempotency key.",
                    },
                },
                "required": ["savepoint"],
                "additionalProperties": false,
            },
        })
    }

    async fn call_tool(&mut self, id: Value, params: Option<&Value>) -> Value {
        let Some(params) = params.and_then(Value::as_object) else {
            return rpc_error(
                id,
                INVALID_PARAMS,
                "Invalid params",
                Some("tools/call requires an object with name and arguments".to_string()),
            );
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(
                id,
                INVALID_PARAMS,
                "Invalid params",
                Some("tools/call requires a string `name`".to_string()),
            );
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return rpc_error(
                    id,
                    INVALID_PARAMS,
                    "Invalid params",
                    Some("tool `arguments` must be an object".to_string()),
                );
            }
        };
        let outcome = match name {
            "holtfs_bash" => self.tool_bash(&arguments).await,
            "holtfs_edit" => self.tool_edit(&arguments).await,
            "holtfs_diff" => self.tool_diff(&arguments).await,
            "holtfs_savepoint" => self.tool_savepoint(&arguments).await,
            "holtfs_undo_to" => self.tool_undo_to(&arguments).await,
            "holtfs_staging" => self.tool_staging(&arguments).await,
            other => {
                return rpc_error(
                    id,
                    INVALID_PARAMS,
                    "Invalid params",
                    Some(format!("unknown tool: {other}")),
                );
            }
        };
        match outcome {
            Ok((payload, is_error)) => rpc_success(id, tool_result(&payload, is_error)),
            Err(ToolFailure::InvalidParams(message)) => {
                rpc_error(id, INVALID_PARAMS, "Invalid params", Some(message))
            }
            Err(ToolFailure::Fs(error)) => {
                let public = public_error(&error);
                rpc_success(id, tool_result(&public.to_json_line(), true))
            }
        }
    }

    async fn tool_bash(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(arguments, &["command"])?;
        let command = required_string(arguments, "command")?;
        let program = holtfs::parse(command, self.fs.limits()).map_err(ToolFailure::Fs)?;
        let writes = program_has_write(&program);
        let outcome = match self.options.write_mode {
            McpWriteMode::Direct => BashOutcome::Execution(self.shell.exec(command).await),
            McpWriteMode::Readonly => {
                if writes {
                    return Err(ToolFailure::Fs(readonly_error()));
                }
                BashOutcome::Execution(self.shell.exec(command).await)
            }
            McpWriteMode::Staging => {
                if writes {
                    let write = parse_simple_write(&program, self.fs.limits())?;
                    self.execute_staged_write(write).await?;
                    BashOutcome::Staged
                } else {
                    BashOutcome::Execution(self.shell.exec(command).await)
                }
            }
        };
        Ok(self.bash_payload(outcome))
    }

    async fn tool_edit(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(
            arguments,
            &[
                "path",
                "old_text",
                "new_text",
                "base_revision_id",
                "idempotency_key",
            ],
        )?;
        let path = WorkspacePath::new(required_string(arguments, "path")?)?;
        let old_text = required_string(arguments, "old_text")?;
        let new_text = required_string(arguments, "new_text")?;
        let mut options = WriteOpts::new();
        if let Some(base) = optional_uuid(arguments, "base_revision_id")? {
            options = options.with_base_revision(base);
        }
        if let Some(key) = optional_string(arguments, "idempotency_key")? {
            options = options.with_idempotency_key(key);
        }
        match self.options.write_mode {
            McpWriteMode::Readonly => Err(ToolFailure::Fs(readonly_error())),
            McpWriteMode::Direct => {
                let node = self.fs.edit(&path, old_text, new_text, options).await?;
                let node = serde_json::to_value(&node)
                    .map_err(|_| ToolFailure::Fs(internal_serialization_error()))?;
                Ok((
                    json!({ "write_mode": "direct", "node": node }).to_string(),
                    false,
                ))
            }
            McpWriteMode::Staging => {
                let session = self.staging_session().await?;
                let staged = match self.staged_files.get(&path).cloned() {
                    Some(StagedContent::Deleted) => {
                        return Err(ToolFailure::Fs(FsError::not_found(path.as_str())));
                    }
                    Some(StagedContent::Unknown) => {
                        return Err(ToolFailure::Fs(staged_composition_error(&path)));
                    }
                    Some(StagedContent::Bytes { data, mime_type }) => {
                        if options.base_revision_id.is_some() {
                            return Err(ToolFailure::Fs(base_revision_over_staged_error(&path)));
                        }
                        let updated = apply_text_edit(&path, &data, old_text, new_text)?;
                        let mime_for_shadow = mime_type.clone();
                        let mut write_options = WriteOpts::new().with_mime_type(mime_type);
                        if let Some(key) = options.idempotency_key.clone() {
                            write_options = write_options.with_idempotency_key(key);
                        }
                        let record = session.write(&path, updated.clone(), write_options).await?;
                        self.staged_files.insert(
                            path.clone(),
                            StagedContent::Bytes {
                                data: updated,
                                mime_type: mime_for_shadow,
                            },
                        );
                        record
                    }
                    None => {
                        let record = session.edit(&path, old_text, new_text, options).await?;
                        let entry = staged_content_from_record(&record);
                        self.staged_files.insert(path.clone(), entry);
                        record
                    }
                };
                let staged = serde_json::to_value(&staged)
                    .map_err(|_| ToolFailure::Fs(internal_serialization_error()))?;
                Ok((
                    json!({ "write_mode": "staging", "staged_op": staged }).to_string(),
                    false,
                ))
            }
        }
    }

    async fn tool_diff(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(
            arguments,
            &["path", "other_path", "from_revision_id", "to_revision_id"],
        )?;
        let path = WorkspacePath::new(required_string(arguments, "path")?)?;
        let other_path = optional_string(arguments, "other_path")?
            .map(WorkspacePath::new)
            .transpose()?;
        let from_revision = optional_uuid(arguments, "from_revision_id")?;
        let to_revision = optional_uuid(arguments, "to_revision_id")?;
        let (old_text, new_text, old_label, new_label) =
            match (other_path, from_revision, to_revision) {
                (Some(other), None, None) => {
                    let old = read_text(&self.fs, &path).await?;
                    let new = read_text(&self.fs, &other).await?;
                    (
                        old,
                        new,
                        path.as_str().to_string(),
                        other.as_str().to_string(),
                    )
                }
                (None, Some(from), Some(to)) => {
                    let from_meta = self.fs.revision(from).await?;
                    let to_meta = self.fs.revision(to).await?;
                    if from_meta.node_id != to_meta.node_id {
                        return Err(ToolFailure::Fs(
                            FsError::new(
                                ErrorCode::InvalidInput,
                                "revisions belong to different files",
                            )
                            .with_hint("diff two revisions of the same file")
                            .with_constraint("diff_arguments"),
                        ));
                    }
                    let stat = self.fs.stat(&path).await?;
                    if stat.node.id != from_meta.node_id {
                        return Err(ToolFailure::Fs(
                            FsError::new(
                                ErrorCode::InvalidInput,
                                format!("revisions do not belong to {path}"),
                            )
                            .with_path(path.as_str())
                            .with_hint("resolve the current path of the file or diff two paths")
                            .with_constraint("diff_arguments"),
                        ));
                    }
                    ensure_diff_size(from_meta.size_bytes)?;
                    ensure_diff_size(to_meta.size_bytes)?;
                    let old = self.fs.read_revision(from).await?;
                    let new = self.fs.read_revision(to).await?;
                    (
                        decode_text(old.data.as_ref(), path.as_str())?,
                        decode_text(new.data.as_ref(), path.as_str())?,
                        format!("{path} ({from})"),
                        format!("{path} ({to})"),
                    )
                }
                _ => return Err(ToolFailure::Fs(diff_arguments_error())),
            };
        let diff = unified_diff(&old_text, &new_text, &old_label, &new_label);
        let (diff, truncated) = truncate_chars(&diff, self.options.max_output_chars.get());
        let output_chars = diff.chars().count();
        Ok((
            json!({
                "diff": diff,
                "truncated": truncated,
                "output_chars": output_chars,
            })
            .to_string(),
            false,
        ))
    }

    async fn tool_savepoint(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(arguments, &[])?;
        let savepoint = self.fs.savepoint().await?;
        let savepoint = serde_json::to_value(savepoint)
            .map_err(|_| ToolFailure::Fs(internal_serialization_error()))?;
        Ok((savepoint.to_string(), false))
    }

    async fn tool_undo_to(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(arguments, &["savepoint", "on_conflict", "idempotency_key"])?;
        match self.options.write_mode {
            McpWriteMode::Direct => {}
            McpWriteMode::Readonly => return Err(ToolFailure::Fs(readonly_undo_error())),
            McpWriteMode::Staging => return Err(ToolFailure::Fs(staging_undo_error())),
        }
        let savepoint = arguments.get("savepoint").ok_or_else(|| {
            ToolFailure::InvalidParams("missing argument `savepoint`".to_string())
        })?;
        let savepoint: Savepoint = match savepoint {
            Value::Object(_) => serde_json::from_value(savepoint.clone()),
            Value::String(encoded) => serde_json::from_str(encoded),
            _ => {
                return Err(ToolFailure::InvalidParams(
                    "argument `savepoint` must be a JSON object or string".to_string(),
                ));
            }
        }
        .map_err(|_| ToolFailure::Fs(invalid_savepoint_error()))?;
        let mut options = UndoOpts::new();
        if let Some(policy) = optional_string(arguments, "on_conflict")? {
            options = options.with_conflict_policy(match policy {
                "skip" => ConflictPolicy::Skip,
                "abort" => ConflictPolicy::Abort,
                other => {
                    return Err(ToolFailure::Fs(
                        FsError::new(
                            ErrorCode::InvalidInput,
                            format!("invalid on_conflict policy: {other}"),
                        )
                        .with_hint("use `skip` or `abort`")
                        .with_constraint("on_conflict"),
                    ));
                }
            });
        }
        if let Some(key) = optional_string(arguments, "idempotency_key")? {
            options = options.with_idempotency_key(key);
        }
        let report = self.fs.undo_to(&savepoint, options).await?;
        let report = serde_json::to_value(report)
            .map_err(|_| ToolFailure::Fs(internal_serialization_error()))?;
        Ok((report.to_string(), false))
    }

    async fn tool_staging(
        &mut self,
        arguments: &Map<String, Value>,
    ) -> Result<(String, bool), ToolFailure> {
        reject_unknown(arguments, &["action"])?;
        let action = required_string(arguments, "action")?;
        match action {
            "info" => {
                let Some(session) = self.staging.as_ref() else {
                    return Ok((json!({ "active": false }).to_string(), false));
                };
                let info = session.info().await?;
                Ok((
                    json!({
                        "active": true,
                        "session_id": info.id,
                        "status": info.status,
                        "expires_at": info.expires_at,
                    })
                    .to_string(),
                    false,
                ))
            }
            "commit" => {
                if !self.options.allow_staging_commit {
                    return Err(ToolFailure::Fs(staging_commit_gate_error()));
                }
                let Some(session) = self.staging.clone() else {
                    return Err(ToolFailure::Fs(FsError::not_found("staging session")));
                };
                let commit = session.commit().await?;
                self.staging = None;
                self.staged_files.clear();
                let commit = serde_json::to_value(commit)
                    .map_err(|_| ToolFailure::Fs(internal_serialization_error()))?;
                Ok((commit.to_string(), false))
            }
            "abort" => {
                let Some(session) = self.staging.clone() else {
                    return Err(ToolFailure::Fs(FsError::not_found("staging session")));
                };
                session.abort().await?;
                self.staging = None;
                self.staged_files.clear();
                Ok((json!({ "aborted": true }).to_string(), false))
            }
            other => Err(ToolFailure::Fs(
                FsError::new(
                    ErrorCode::InvalidInput,
                    format!("invalid staging action: {other}"),
                )
                .with_hint("use `info`, `commit`, or `abort`")
                .with_constraint("staging_action"),
            )),
        }
    }

    async fn staging_session(&mut self) -> Result<StagingSession, FsError> {
        if let Some(session) = self.staging.as_ref() {
            return Ok(session.clone());
        }
        let ttl = self.fs.limits().staging_ttl;
        let session = self.fs.stage(ttl, None).await?;
        self.staging = Some(session.clone());
        self.staged_files.clear();
        Ok(session)
    }

    async fn execute_staged_write(&mut self, write: StagedWrite) -> Result<(), FsError> {
        let session = self.staging_session().await?;
        match write {
            StagedWrite::Mkdir { paths, parents } => {
                for path in paths {
                    session.mkdir(&path, parents).await?;
                    self.drop_shadow_subtree(&path);
                }
            }
            StagedWrite::Move {
                source,
                destination,
            } => {
                session.r#move(&source, &destination).await?;
                let moved = match self.staged_files.remove(&source) {
                    Some(entry) => Some(entry),
                    None => match self.fs.read(&source).await {
                        Ok(file) => Some(StagedContent::Bytes {
                            data: file.data,
                            mime_type: file.mime_type,
                        }),
                        Err(error)
                            if error.code == ErrorCode::NotFound
                                || error.code == ErrorCode::IsDirectory =>
                        {
                            None
                        }
                        Err(error) => return Err(error),
                    },
                };
                if let Some(moved) = moved {
                    self.staged_files.insert(destination, moved);
                } else {
                    self.staged_files.remove(&destination);
                }
            }
            StagedWrite::Remove { paths, recursive } => {
                for path in paths {
                    session.remove(&path, recursive).await?;
                    self.drop_shadow_subtree(&path);
                    self.staged_files.insert(path, StagedContent::Deleted);
                }
            }
            StagedWrite::Restore { paths } => {
                for path in paths {
                    session.restore(&path).await?;
                    self.drop_shadow_subtree(&path);
                }
            }
            StagedWrite::Echo {
                target,
                append,
                text,
            } => {
                let (content, options) = self.echo_write_content(&target, append, text).await?;
                let mime_type = options
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "text/plain".to_string());
                session.write(&target, content.clone(), options).await?;
                self.staged_files.insert(
                    target,
                    StagedContent::Bytes {
                        data: content,
                        mime_type,
                    },
                );
            }
        }
        Ok(())
    }

    async fn echo_write_content(
        &self,
        target: &WorkspacePath,
        append: bool,
        text: String,
    ) -> Result<(bytes::Bytes, WriteOpts), FsError> {
        if !append {
            return Ok((
                bytes::Bytes::from(text.into_bytes()),
                WriteOpts::new().with_mime_type("text/plain"),
            ));
        }
        let (prefix, mime_type, base_revision) = self.staged_or_committed_content(target).await?;
        let appended = text.into_bytes();
        let prefix_size = u64::try_from(prefix.len()).map_err(|_| output_quota_error())?;
        let appended_size = u64::try_from(appended.len()).map_err(|_| output_quota_error())?;
        let total = prefix_size
            .checked_add(appended_size)
            .ok_or_else(output_quota_error)?;
        if total > self.fs.limits().max_file_size {
            return Err(FsError::new(
                ErrorCode::QuotaExceeded,
                "appended file exceeds the configured file-size limit",
            )
            .with_constraint("max_file_size"));
        }
        let mut combined = Vec::with_capacity(prefix.len().saturating_add(appended.len()));
        combined.extend_from_slice(&prefix);
        combined.extend_from_slice(&appended);
        let mut options = WriteOpts::new().with_mime_type(mime_type);
        if let Some(revision) = base_revision {
            options = options.with_base_revision(revision);
        }
        Ok((bytes::Bytes::from(combined), options))
    }

    /// Resolve the append/read base: staged bytes first, then the committed tree.
    async fn staged_or_committed_content(
        &self,
        target: &WorkspacePath,
    ) -> Result<(bytes::Bytes, String, Option<Uuid>), FsError> {
        match self.staged_files.get(target) {
            Some(StagedContent::Bytes { data, mime_type }) => {
                Ok((data.clone(), mime_type.clone(), None))
            }
            Some(StagedContent::Deleted) => {
                Ok((bytes::Bytes::new(), "text/plain".to_string(), None))
            }
            Some(StagedContent::Unknown) => Err(staged_composition_error(target)),
            None => match self.fs.stat(target).await {
                Ok(stat) => {
                    let content = self.fs.read(target).await?;
                    Ok((content.data, content.mime_type, stat.current_revision_id))
                }
                Err(error) if error.code == ErrorCode::NotFound => {
                    Ok((bytes::Bytes::new(), "text/plain".to_string(), None))
                }
                Err(error) => Err(error),
            },
        }
    }

    fn drop_shadow_subtree(&mut self, path: &WorkspacePath) {
        let prefix = format!("{}/", path.as_str());
        self.staged_files.retain(|candidate, _| {
            candidate.as_str() != path.as_str() && !candidate.as_str().starts_with(&prefix)
        });
    }

    fn bash_payload(&self, outcome: BashOutcome) -> (String, bool) {
        match outcome {
            BashOutcome::Staged => (
                json!({
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "",
                    "truncated": false,
                    "write_mode": self.options.write_mode.as_str(),
                    "output_chars": 0,
                })
                .to_string(),
                false,
            ),
            BashOutcome::Execution(execution) => {
                let stdout = String::from_utf8_lossy(execution.stdout.as_ref()).into_owned();
                let (stdout, stdout_truncated) =
                    truncate_chars(&stdout, self.options.max_output_chars.get());
                let (stderr, stderr_truncated) =
                    truncate_chars(&execution.stderr, self.options.max_output_chars.get());
                let output_chars = stdout.chars().count();
                let is_error = execution.status != 0;
                let payload = json!({
                    "exit_code": execution.status,
                    "stdout": stdout,
                    "stderr": stderr,
                    "truncated": stdout_truncated || stderr_truncated,
                    "write_mode": self.options.write_mode.as_str(),
                    "output_chars": output_chars,
                });
                (payload.to_string(), is_error)
            }
        }
    }
}

fn diff_definition() -> Value {
    json!({
        "name": "holtfs_diff",
        "description": "Produce a unified line diff for two files (path vs other_path) or two \
                        revisions of one file (from_revision_id vs to_revision_id). Read-only \
                        in every write mode; revision diffs return unsupported on current_only \
                        workspaces. Text output is character-budgeted.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace-absolute file path." },
                "other_path": {
                    "type": "string",
                    "description": "Optional second file path for a two-file diff.",
                },
                "from_revision_id": {
                    "type": "string",
                    "description": "Older revision UUID (requires to_revision_id).",
                },
                "to_revision_id": {
                    "type": "string",
                    "description": "Newer revision UUID (requires from_revision_id).",
                },
            },
            "required": ["path"],
            "additionalProperties": false,
        },
    })
}

fn savepoint_definition() -> Value {
    json!({
        "name": "holtfs_savepoint",
        "description": "Capture an op-log watermark token for a later holtfs_undo_to. Returns \
                        unsupported on current_only workspaces.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        },
    })
}

fn staging_definition() -> Value {
    json!({
        "name": "holtfs_staging",
        "description": "Inspect, commit, or abort the session-local staging session. Commit is \
                        refused unless the host started the server with \
                        --allow-staging-commit.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["info", "commit", "abort"],
                    "description": "Staging action.",
                },
            },
            "required": ["action"],
            "additionalProperties": false,
        },
    })
}

/// Start a stdio MCP server bound to one workspace.
///
/// Returns an empty raw command result so the binary writes nothing after the protocol session;
/// all protocol bytes have already been written to stdout by [`McpServer::serve_io`].
pub async fn run(
    config: FsConfig,
    workspace: Uuid,
    actor: &str,
    options: McpOptions,
) -> Result<CommandResult, FsError> {
    let actor = Actor::raw(actor)?;
    let filesystem = holtfs::open(config, workspace, actor).await?;
    let mut server = McpServer::new(filesystem, options);
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();
    server.serve_io(reader, writer).await?;
    Ok(CommandResult::empty_raw())
}

/// Internal write routes available to staging mode.
enum StagedWrite {
    Mkdir {
        paths: Vec<WorkspacePath>,
        parents: bool,
    },
    Move {
        source: WorkspacePath,
        destination: WorkspacePath,
    },
    Remove {
        paths: Vec<WorkspacePath>,
        recursive: bool,
    },
    Restore {
        paths: Vec<WorkspacePath>,
    },
    Echo {
        target: WorkspacePath,
        append: bool,
        text: String,
    },
}

/// One completed bash call before payload formatting.
enum BashOutcome {
    Execution(ShellExecution),
    Staged,
}

/// Tool-call failure classes: envelope errors versus domain errors.
enum ToolFailure {
    InvalidParams(String),
    Fs(FsError),
}

impl From<FsError> for ToolFailure {
    fn from(error: FsError) -> Self {
        Self::Fs(error)
    }
}

/// Outcome of attempting to read one transport frame.
enum FrameRead {
    /// Clean EOF with no buffered bytes.
    Eof,
    /// One complete newline-delimited frame is buffered.
    Frame,
    /// The line exceeded [`MAX_FRAME_BYTES`] and was discarded.
    TooLarge,
}

async fn read_frame<R>(reader: &mut R, frame: &mut Vec<u8>) -> std::io::Result<FrameRead>
where
    R: AsyncBufRead + Unpin,
{
    frame.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if frame.is_empty() {
                FrameRead::Eof
            } else {
                FrameRead::Frame
            });
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk_len = newline.map_or(available.len(), |position| position.saturating_add(1));
        let next_len = frame.len().saturating_add(chunk_len);
        if next_len > MAX_FRAME_BYTES {
            reader.consume(chunk_len);
            if newline.is_none() {
                discard_line_tail(reader).await?;
            }
            return Ok(FrameRead::TooLarge);
        }
        let chunk = available.get(..chunk_len).unwrap_or(available);
        frame.extend_from_slice(chunk);
        reader.consume(chunk_len);
        if newline.is_some() {
            return Ok(FrameRead::Frame);
        }
    }
}

async fn discard_line_tail<R>(reader: &mut R) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consume = newline.map_or(available.len(), |position| position.saturating_add(1));
        reader.consume(consume);
        if newline.is_some() {
            return Ok(());
        }
    }
}

/// Whether a response was written or the peer closed its read side.
enum WriteOutcome {
    Written,
    Closed,
}

async fn write_response<W>(writer: &mut W, response: &Value) -> Result<WriteOutcome, FsError>
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(response)
        .map_err(|_| FsError::new(ErrorCode::Internal, "failed to encode an MCP response"))?;
    let outcome = async {
        writer.write_all(encoded.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    }
    .await;
    match outcome {
        Ok(()) => Ok(WriteOutcome::Written),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(WriteOutcome::Closed),
        Err(_) => Err(FsError::new(
            ErrorCode::Backend,
            "failed to write to MCP stdout",
        )),
    }
}

fn negotiate_protocol(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|version| {
            PROTOCOL_SUPPORTED
                .iter()
                .copied()
                .find(|known| *known == version)
        })
        .unwrap_or(PROTOCOL_LATEST)
}

// Response builders own the request id and result payload by design; borrowing them would only
// add lifetime noise because `json!` serializes both by reference.
#[allow(clippy::needless_pass_by_value)]
fn rpc_success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

#[allow(clippy::needless_pass_by_value)]
fn rpc_error(id: Value, code: i64, message: &str, detail: Option<String>) -> Value {
    let mut error = Map::new();
    error.insert("code".to_string(), Value::from(code));
    error.insert("message".to_string(), Value::from(message));
    if let Some(detail) = detail {
        error.insert("data".to_string(), Value::from(detail));
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn required_string<'a>(
    arguments: &'a Map<String, Value>,
    key: &'static str,
) -> Result<&'a str, ToolFailure> {
    match arguments.get(key) {
        Some(Value::String(value)) => Ok(value.as_str()),
        Some(_) => Err(ToolFailure::InvalidParams(format!(
            "argument `{key}` must be a string"
        ))),
        None => Err(ToolFailure::InvalidParams(format!(
            "missing required argument `{key}`"
        ))),
    }
}

fn optional_string<'a>(
    arguments: &'a Map<String, Value>,
    key: &'static str,
) -> Result<Option<&'a str>, ToolFailure> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(ToolFailure::InvalidParams(format!(
            "argument `{key}` must be a string"
        ))),
    }
}

fn optional_uuid(
    arguments: &Map<String, Value>,
    key: &'static str,
) -> Result<Option<Uuid>, ToolFailure> {
    optional_string(arguments, key)?
        .map(|value| {
            Uuid::parse_str(value).map_err(|_| {
                ToolFailure::Fs(
                    FsError::new(
                        ErrorCode::InvalidInput,
                        format!("argument `{key}` must be a UUID"),
                    )
                    .with_constraint(key),
                )
            })
        })
        .transpose()
}

fn reject_unknown(arguments: &Map<String, Value>, allowed: &[&str]) -> Result<(), ToolFailure> {
    for key in arguments.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolFailure::InvalidParams(format!(
                "unknown argument `{key}`"
            )));
        }
    }
    Ok(())
}

fn program_has_write(program: &Program) -> bool {
    program.chains.iter().any(|chain| {
        pipeline_has_write(&chain.first)
            || chain
                .additional
                .iter()
                .any(|conditional| match conditional {
                    holtfs::ConditionalPipeline::And(pipeline)
                    | holtfs::ConditionalPipeline::Or(pipeline) => pipeline_has_write(pipeline),
                })
    })
}

fn pipeline_has_write(pipeline: &holtfs::Pipeline) -> bool {
    pipeline.stages.iter().any(invocation_is_write)
}

fn invocation_is_write(invocation: &Invocation) -> bool {
    invocation.output.is_some()
        || invocation
            .argv
            .first()
            .is_some_and(|name| is_write_command(name))
}

fn is_write_command(name: &str) -> bool {
    matches!(name, "mkdir" | "mv" | "cp" | "rm" | "restore" | "undo")
}

/// Accept exactly one simple write invocation; anything else is a staging-mode refusal.
fn parse_simple_write(program: &Program, limits: &Limits) -> Result<StagedWrite, FsError> {
    let [chain] = program.chains.as_slice() else {
        return Err(staging_shape_error());
    };
    if !chain.additional.is_empty() {
        return Err(staging_shape_error());
    }
    let [invocation] = chain.first.stages.as_slice() else {
        return Err(staging_shape_error());
    };
    let Some(name) = invocation.argv.first().map(String::as_str) else {
        return Err(staging_shape_error());
    };
    let arguments = invocation.argv.get(1..).unwrap_or_default();
    match name {
        "mkdir" => {
            let (parents, paths) = flag_and_paths("mkdir", arguments, 'p')?;
            require_paths("mkdir", &paths)?;
            Ok(StagedWrite::Mkdir { paths, parents })
        }
        "mv" => {
            let paths = workspace_paths("mv", arguments)?;
            let [source, destination] = paths.as_slice() else {
                return Err(argument_error(
                    "mv",
                    "mv requires one source and one destination path",
                ));
            };
            Ok(StagedWrite::Move {
                source: source.clone(),
                destination: destination.clone(),
            })
        }
        "rm" => {
            let (recursive, paths) = flag_and_paths("rm", arguments, 'r')?;
            require_paths("rm", &paths)?;
            Ok(StagedWrite::Remove { paths, recursive })
        }
        "restore" => {
            let paths = workspace_paths("restore", arguments)?;
            require_paths("restore", &paths)?;
            Ok(StagedWrite::Restore { paths })
        }
        "echo" => {
            let Some(redirect) = invocation.output.as_ref() else {
                return Err(staging_shape_error());
            };
            let words = literal_positionals("echo", arguments)?;
            let mut text = words.join(" ");
            text.push('\n');
            let size = u64::try_from(text.len()).map_err(|_| output_quota_error())?;
            if size > limits.max_output_bytes {
                return Err(output_quota_error());
            }
            Ok(StagedWrite::Echo {
                target: redirect.target.clone(),
                append: redirect.mode == OutputMode::Append,
                text,
            })
        }
        // `cp` and `undo` mutate the tree but have no staged equivalent; never fall through to a
        // direct write in staging mode.
        _ => Err(staging_shape_error()),
    }
}

fn literal_positionals(command: &'static str, args: &[String]) -> Result<Vec<String>, FsError> {
    let mut positionals = Vec::new();
    let mut options = true;
    for argument in args {
        if options && argument == "--" {
            options = false;
        } else if options && argument.starts_with('-') {
            return Err(unknown_option(command, argument));
        } else {
            positionals.push(argument.clone());
        }
    }
    Ok(positionals)
}

fn workspace_paths(command: &'static str, args: &[String]) -> Result<Vec<WorkspacePath>, FsError> {
    literal_positionals(command, args)?
        .iter()
        .map(|value| WorkspacePath::new(value))
        .collect()
}

fn flag_and_paths(
    command: &'static str,
    args: &[String],
    supported_flag: char,
) -> Result<(bool, Vec<WorkspacePath>), FsError> {
    let mut enabled = false;
    let mut literal_args = Vec::new();
    let mut options = true;
    for argument in args {
        if options && argument == "--" {
            options = false;
        } else if options && argument.starts_with('-') {
            let flags = argument.strip_prefix('-').unwrap_or_default();
            if flags.is_empty() || !flags.chars().all(|flag| flag == supported_flag) {
                return Err(unknown_option(command, argument));
            }
            enabled = true;
        } else {
            literal_args.push(argument.clone());
        }
    }
    Ok((enabled, workspace_paths(command, &literal_args)?))
}

fn require_paths(command: &'static str, paths: &[WorkspacePath]) -> Result<(), FsError> {
    if paths.is_empty() {
        Err(argument_error(
            command,
            format!("{command} requires at least one workspace path"),
        ))
    } else {
        Ok(())
    }
}

fn argument_error(command: &'static str, message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::InvalidInput, message).with_constraint(format!("{command}_arguments"))
}

fn unknown_option(command: &'static str, option: &str) -> FsError {
    argument_error(command, format!("unknown {command} option: {option}"))
        .with_hint("use `--` before a literal value that begins with `-`")
}

async fn read_text(fs: &WorkspaceFs, path: &WorkspacePath) -> Result<String, FsError> {
    let stat = fs.stat(path).await?;
    ensure_diff_size(stat.size_bytes)?;
    let content = fs.read(path).await?;
    decode_text(content.data.as_ref(), path.as_str())
}

fn ensure_diff_size(size_bytes: i64) -> Result<(), FsError> {
    let size = u64::try_from(size_bytes).unwrap_or(u64::MAX);
    let limit = u64::try_from(MAX_DIFF_INPUT_BYTES).unwrap_or(u64::MAX);
    if size > limit {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            "diff input exceeds the configured text-diff limit",
        )
        .with_hint(format!(
            "diff files up to {MAX_DIFF_INPUT_BYTES} bytes; read larger content with `cat` in \
             holtfs_bash"
        ))
        .with_constraint("diff_input_bytes"));
    }
    Ok(())
}

fn decode_text(data: &[u8], label: &str) -> Result<String, FsError> {
    if data.len() > MAX_DIFF_INPUT_BYTES {
        return Err(FsError::new(
            ErrorCode::QuotaExceeded,
            "diff input exceeds the configured text-diff limit",
        )
        .with_constraint("diff_input_bytes"));
    }
    String::from_utf8(data.to_vec()).map_err(|_| {
        FsError::new(
            ErrorCode::InvalidInput,
            format!("{label} is not valid UTF-8 text"),
        )
        .with_path(label)
        .with_hint("diff compares text; read binary content with holtfs_bash `cat` instead")
        .with_constraint("diff_text")
    })
}

fn truncate_chars(text: &str, limit: usize) -> (String, bool) {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(limit).collect();
    (truncated, chars.next().is_some())
}

/// Normalize a workspace path for `a/...` / `b/...` diff headers.
fn label_body(label: &str) -> &str {
    label.strip_prefix('/').unwrap_or(label)
}

/// Merge nearby changes into half-open ranges padded by [`DIFF_CONTEXT`] lines.
fn hunk_ranges(operations: &[LineOp<'_>]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < operations.len() {
        if matches!(operations.get(index), Some(LineOp::Equal(_))) {
            index += 1;
            continue;
        }
        let start = index.saturating_sub(DIFF_CONTEXT);
        let mut last_change = index;
        let mut end = index;
        while end < operations.len() {
            match operations.get(end) {
                Some(LineOp::Equal(_)) => {
                    if end.saturating_sub(last_change) > DIFF_CONTEXT.saturating_mul(2) {
                        break;
                    }
                }
                Some(LineOp::Delete(_) | LineOp::Insert(_)) => last_change = end,
                None => break,
            }
            end += 1;
        }
        let end = last_change
            .saturating_add(DIFF_CONTEXT)
            .saturating_add(1)
            .min(operations.len());
        ranges.push((start, end));
        index = end;
    }
    ranges
}

/// Line-level unified diff with [`DIFF_CONTEXT`] lines of context.
fn unified_diff(old: &str, new: &str, old_label: &str, new_label: &str) -> String {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let operations = diff_operations(&old_lines, &new_lines);
    if operations
        .iter()
        .all(|operation| matches!(operation, LineOp::Equal(_)))
    {
        return String::new();
    }
    let mut output = String::new();
    let _ = writeln!(output, "--- a/{}", label_body(old_label));
    let _ = writeln!(output, "+++ b/{}", label_body(new_label));
    let mut old_consumed = Vec::with_capacity(operations.len().saturating_add(1));
    let mut new_consumed = Vec::with_capacity(operations.len().saturating_add(1));
    old_consumed.push(0_usize);
    new_consumed.push(0_usize);
    for operation in &operations {
        let (old_next, new_next) = match operation {
            LineOp::Equal(_) => (
                old_consumed.last().copied().unwrap_or(0).saturating_add(1),
                new_consumed.last().copied().unwrap_or(0).saturating_add(1),
            ),
            LineOp::Delete(_) => (
                old_consumed.last().copied().unwrap_or(0).saturating_add(1),
                new_consumed.last().copied().unwrap_or(0),
            ),
            LineOp::Insert(_) => (
                old_consumed.last().copied().unwrap_or(0),
                new_consumed.last().copied().unwrap_or(0).saturating_add(1),
            ),
        };
        old_consumed.push(old_next);
        new_consumed.push(new_next);
    }
    for (start, end) in hunk_ranges(&operations) {
        let old_before = old_consumed.get(start).copied().unwrap_or(0);
        let new_before = new_consumed.get(start).copied().unwrap_or(0);
        let old_count = old_consumed
            .get(end)
            .copied()
            .unwrap_or(old_before)
            .saturating_sub(old_before);
        let new_count = new_consumed
            .get(end)
            .copied()
            .unwrap_or(new_before)
            .saturating_sub(new_before);
        let old_start = if old_count == 0 {
            old_before
        } else {
            old_before.saturating_add(1)
        };
        let new_start = if new_count == 0 {
            new_before
        } else {
            new_before.saturating_add(1)
        };
        let _ = writeln!(
            output,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for operation in operations.get(start..end).unwrap_or_default() {
            match operation {
                LineOp::Equal(line) => {
                    output.push(' ');
                    output.push_str(line.text);
                    output.push('\n');
                }
                LineOp::Delete(line) => {
                    output.push('-');
                    output.push_str(line.text);
                    output.push('\n');
                    if !line.newline {
                        output.push_str("\\ No newline at end of file\n");
                    }
                }
                LineOp::Insert(line) => {
                    output.push('+');
                    output.push_str(line.text);
                    output.push('\n');
                    if !line.newline {
                        output.push_str("\\ No newline at end of file\n");
                    }
                }
            }
        }
    }
    output
}

/// One diff line, preserving whether the source ended it with `\n`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiffLine<'a> {
    text: &'a str,
    newline: bool,
}

enum LineOp<'a> {
    Equal(DiffLine<'a>),
    Delete(DiffLine<'a>),
    Insert(DiffLine<'a>),
}

fn split_lines(text: &str) -> Vec<DiffLine<'_>> {
    text.split_inclusive('\n')
        .map(|segment| match segment.strip_suffix('\n') {
            Some(line) => DiffLine {
                text: line,
                newline: true,
            },
            None => DiffLine {
                text: segment,
                newline: false,
            },
        })
        .collect()
}

/// Longest-common-subsequence diff with a hard cell budget; oversized inputs fall back to a
/// whole-file replacement hunk so the tool remains bounded.
fn diff_operations<'a>(old: &[DiffLine<'a>], new: &[DiffLine<'a>]) -> Vec<LineOp<'a>> {
    const MAX_CELLS: usize = 2_000_000;
    let rows = old.len().saturating_add(1);
    let columns = new.len().saturating_add(1);
    let Some(cells) = rows.checked_mul(columns) else {
        return coarse_operations(old, new);
    };
    if cells > MAX_CELLS {
        return coarse_operations(old, new);
    }
    let mut table = vec![0_u32; cells];
    for row in 1..rows {
        for column in 1..columns {
            let value = match (
                old.get(row.saturating_sub(1)),
                new.get(column.saturating_sub(1)),
            ) {
                (Some(left), Some(right)) if left == right => table
                    .get(row.saturating_sub(1) * columns + column.saturating_sub(1))
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1),
                _ => table
                    .get(row.saturating_sub(1) * columns + column)
                    .copied()
                    .unwrap_or(0)
                    .max(
                        table
                            .get(row * columns + column.saturating_sub(1))
                            .copied()
                            .unwrap_or(0),
                    ),
            };
            if let Some(slot) = table.get_mut(row * columns + column) {
                *slot = value;
            }
        }
    }
    let mut operations = Vec::new();
    let mut row = old.len();
    let mut column = new.len();
    while row > 0 || column > 0 {
        let current = table.get(row * columns + column).copied().unwrap_or(0);
        if row > 0
            && column > 0
            && old.get(row.saturating_sub(1)) == new.get(column.saturating_sub(1))
            && current
                == table
                    .get(row.saturating_sub(1) * columns + column.saturating_sub(1))
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1)
        {
            if let Some(line) = old.get(row.saturating_sub(1)) {
                operations.push(LineOp::Equal(*line));
            }
            row = row.saturating_sub(1);
            column = column.saturating_sub(1);
        } else if column > 0
            && (row == 0
                || table
                    .get(row * columns + column.saturating_sub(1))
                    .copied()
                    .unwrap_or(0)
                    >= table
                        .get(row.saturating_sub(1) * columns + column)
                        .copied()
                        .unwrap_or(0))
        {
            if let Some(line) = new.get(column.saturating_sub(1)) {
                operations.push(LineOp::Insert(*line));
            }
            column = column.saturating_sub(1);
        } else {
            if let Some(line) = old.get(row.saturating_sub(1)) {
                operations.push(LineOp::Delete(*line));
            }
            row = row.saturating_sub(1);
        }
    }
    operations.reverse();
    operations
}

fn coarse_operations<'a>(old: &[DiffLine<'a>], new: &[DiffLine<'a>]) -> Vec<LineOp<'a>> {
    let mut operations = Vec::with_capacity(old.len().saturating_add(new.len()));
    operations.extend(old.iter().copied().map(LineOp::Delete));
    operations.extend(new.iter().copied().map(LineOp::Insert));
    operations
}

/// Apply one unambiguous text edit to bytes already held in the session shadow.
fn apply_text_edit(
    path: &WorkspacePath,
    current: &[u8],
    old: &str,
    new: &str,
) -> Result<bytes::Bytes, FsError> {
    if old.is_empty() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "edit pattern must not be empty",
        ));
    }
    let text = String::from_utf8(current.to_vec()).map_err(|_| {
        FsError::new(
            ErrorCode::InvalidInput,
            format!("{path} is not valid UTF-8 text"),
        )
        .with_path(path.as_str())
    })?;
    let matches = text.matches(old).count();
    if matches == 0 {
        return Err(
            FsError::new(ErrorCode::NotFound, format!("pattern not found in {path}"))
                .with_hint("re-read the file to see current content"),
        );
    }
    if matches > 1 {
        return Err(FsError::new(
            ErrorCode::Conflict,
            format!("pattern is not unique in {path} ({matches} matches)"),
        )
        .with_hint("include more surrounding context to disambiguate"));
    }
    Ok(bytes::Bytes::from(text.replacen(old, new, 1).into_bytes()))
}

/// Derive the shadow entry from the record a committed-tree staged edit produced.
fn staged_content_from_record(record: &StagedOpRecord) -> StagedContent {
    match &record.operation {
        StagedOp::Write { revision, .. } => match &revision.content {
            RevisionContent::Inline { text } => StagedContent::Bytes {
                data: bytes::Bytes::copy_from_slice(text.as_bytes()),
                mime_type: revision.mime_type.clone(),
            },
            RevisionContent::External { .. } => StagedContent::Unknown,
        },
        _ => StagedContent::Unknown,
    }
}

fn staged_composition_error(path: &WorkspacePath) -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "staged content for this path cannot be composed locally",
    )
    .with_path(path.as_str())
    .with_hint(
        "write the complete file once (holtfs_edit or `echo ... > /path`) instead of composing on \
         top of a large external staged write",
    )
    .with_constraint("staging_composition")
}

fn base_revision_over_staged_error(path: &WorkspacePath) -> FsError {
    FsError::new(
        ErrorCode::Conflict,
        "base_revision_id cannot be honored for content already staged in this session",
    )
    .with_path(path.as_str())
    .with_hint("omit base_revision_id; staged operations are applied in order")
    .with_constraint("base_revision_id")
}

fn readonly_error() -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "write operations are disabled in readonly write mode",
    )
    .with_hint(
        "start `holtfs mcp` with --write-mode staging or --write-mode direct to allow writes",
    )
    .with_constraint("write_mode_readonly")
}

fn readonly_undo_error() -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "session-level undo is disabled in readonly write mode",
    )
    .with_hint("session undo is only available with --write-mode direct")
    .with_constraint("write_mode_readonly")
}

fn staging_undo_error() -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "session-level undo is not available in staging write mode",
    )
    .with_hint("session undo is only available with --write-mode direct")
    .with_constraint("write_mode_staging")
}

fn staging_shape_error() -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "staging mode accepts one simple write command per call",
    )
    .with_hint(
        "use one of mkdir/mv/rm/restore or `echo ... > /path`; use holtfs_edit for text edits",
    )
    .with_constraint("write_mode_staging")
}

fn staging_commit_gate_error() -> FsError {
    FsError::new(
        ErrorCode::Unsupported,
        "staging commit requires explicit host approval",
    )
    .with_hint(
        "restart `holtfs mcp` with --allow-staging-commit after the host reviews the staged \
         operations",
    )
    .with_constraint("staging_commit_requires_host_approval")
}

fn diff_arguments_error() -> FsError {
    FsError::new(
        ErrorCode::InvalidInput,
        "diff requires either other_path or both from_revision_id and to_revision_id",
    )
    .with_hint("pass two file paths, or two revision ids of the same file, but not both")
    .with_constraint("diff_arguments")
}

fn invalid_savepoint_error() -> FsError {
    FsError::new(ErrorCode::InvalidInput, "invalid savepoint token")
        .with_hint("pass the JSON object returned by holtfs_savepoint, or its JSON string")
        .with_constraint("savepoint")
}

fn internal_serialization_error() -> FsError {
    FsError::new(
        ErrorCode::Internal,
        "failed to serialize a tool result without exposing backend details",
    )
}

fn output_quota_error() -> FsError {
    FsError::new(
        ErrorCode::QuotaExceeded,
        "shell output exceeds the configured output limit",
    )
    .with_constraint("max_output_bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_negotiation_echoes_supported_and_falls_back() {
        assert_eq!(negotiate_protocol(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol(Some("2099-01-01")), PROTOCOL_LATEST);
        assert_eq!(negotiate_protocol(None), PROTOCOL_LATEST);
    }

    #[test]
    fn truncation_respects_utf8_character_boundaries() {
        let (text, truncated) = truncate_chars("你好世界", 2);
        assert_eq!(text, "你好");
        assert!(truncated);
        let (text, truncated) = truncate_chars("你好", 8);
        assert_eq!(text, "你好");
        assert!(!truncated);
    }

    #[test]
    fn unified_diff_marks_changed_lines() {
        let diff = unified_diff("a\nb\nc\n", "a\nB\nc\n", "/x", "/y");
        assert!(diff.starts_with("--- a/x\n+++ b/y\n"));
        assert!(diff.contains("@@ -1,3 +1,3 @@"));
        assert!(diff.contains("-b\n"));
        assert!(diff.contains("+B\n"));
        assert!(unified_diff("same\n", "same\n", "/x", "/y").is_empty());
    }

    #[test]
    fn split_lines_tracks_trailing_newline_state() {
        let terminated = split_lines("a\nb\n");
        assert_eq!(terminated.len(), 2);
        assert!(terminated.iter().all(|line| line.newline));
        assert_eq!(
            terminated.iter().map(|line| line.text).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let unterminated = split_lines("a\nb");
        assert_eq!(unterminated.len(), 2);
        assert!(!unterminated.last().is_some_and(|line| line.newline));
        assert!(split_lines("").is_empty());
    }

    #[test]
    fn trailing_newline_only_change_is_reported() {
        let diff = unified_diff("a\n", "a", "/x", "/y");
        assert!(diff.contains("-a\n"));
        assert!(diff.contains("+a\n"));
        assert!(diff.contains("\\ No newline at end of file"));
    }

    #[test]
    fn write_classification_and_simple_staging_shapes() {
        let limits = Limits::default();
        let parse = |source: &str| holtfs::parse(source, &limits).expect("valid source");

        let read_only = parse("cat -- /a | grep x");
        assert!(!program_has_write(&read_only));
        assert!(parse_simple_write(&read_only, &limits).is_err());

        let mkdir = parse("mkdir -p -- /a /b");
        assert!(program_has_write(&mkdir));
        assert!(matches!(
            parse_simple_write(&mkdir, &limits),
            Ok(StagedWrite::Mkdir { parents: true, .. })
        ));

        let echo = parse("echo hi > /a");
        assert!(program_has_write(&echo));
        assert!(matches!(
            parse_simple_write(&echo, &limits),
            Ok(StagedWrite::Echo { append: false, .. })
        ));
        let append = parse("echo hi >> /a");
        assert!(matches!(
            parse_simple_write(&append, &limits),
            Ok(StagedWrite::Echo { append: true, .. })
        ));

        for unsupported in ["cp -- /a /b", "mkdir -- /a; rm -- /a"] {
            let program = parse(unsupported);
            assert!(program_has_write(&program));
            assert!(parse_simple_write(&program, &limits).is_err());
        }
        for write in ["rm -r -- /a", "mv -- /a /b", "restore -- /a"] {
            let program = parse(write);
            assert!(program_has_write(&program));
            assert!(parse_simple_write(&program, &limits).is_ok());
        }
        let undo = parse("undo -- /a 00000000-0000-0000-0000-000000000000");
        assert!(program_has_write(&undo));
        assert!(parse_simple_write(&undo, &limits).is_err());
    }

    #[test]
    fn staged_text_edit_enforces_uniqueness() {
        let path = WorkspacePath::new("/x.txt").expect("valid path");
        assert!(
            apply_text_edit(&path, b"a a", "a", "b")
                .expect_err("ambiguous")
                .code
                == ErrorCode::Conflict
        );
        assert!(
            apply_text_edit(&path, b"a", "z", "b")
                .expect_err("missing")
                .code
                == ErrorCode::NotFound
        );
        assert_eq!(
            apply_text_edit(&path, b"a b", "a", "z")
                .expect("unique")
                .as_ref(),
            b"z b"
        );
    }
}
