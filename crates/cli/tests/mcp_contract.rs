//! `holtfs mcp` protocol, tool, subprocess, and real-PostgreSQL contract tests.
//!
//! The protocol and tool cases run on SQLite with in-memory storage and therefore need no Docker.
//! The PostgreSQL 17 case is ignored by default and runs under `make test-contract`.

use std::{num::NonZeroUsize, time::Duration};

use anyhow::{Context as _, Result, ensure};
use clap::Parser as _;
use holtfs::{Actor, DbConfig, FsConfig, StorageBackend, StorageConfig, WorkspaceFs, open};
use holtfs_cli::{
    Cli, execute,
    mcp::{McpOptions, McpServer, McpWriteMode},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    process::Command,
};
use uuid::Uuid;

fn config(database_url: &str) -> FsConfig {
    FsConfig::builder()
        .db(DbConfig::builder().url(database_url).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build()
}

async fn provisioned_database() -> (tempfile::NamedTempFile, String) {
    let database = tempfile::NamedTempFile::new().expect("temporary SQLite database");
    let url = format!("sqlite://{}", database.path().display());
    let migrate = Cli::try_parse_from(["holtfs", "migrate", "up", "--database-url", &url])
        .expect("parse fixture migration");
    let result = execute(&migrate).await.expect("migrate fixture database");
    assert_eq!(result.exit_code(), 0);
    (database, url)
}

async fn open_workspace(url: &str, workspace: Uuid) -> WorkspaceFs {
    open(
        config(url),
        workspace,
        Actor::raw("agent:mcp-test/session").expect("valid actor"),
    )
    .await
    .expect("open workspace fixture")
}

async fn server(
    url: &str,
    workspace: Uuid,
    write_mode: McpWriteMode,
    allow_staging_commit: bool,
    max_output_chars: usize,
) -> McpServer {
    let filesystem = open_workspace(url, workspace).await;
    McpServer::new(
        filesystem,
        McpOptions::new(write_mode)
            .with_allow_staging_commit(allow_staging_commit)
            .with_max_output_chars(
                NonZeroUsize::new(max_output_chars).expect("non-zero output budget"),
            ),
    )
}

/// Serve one batch on the same server, preserving session state for the next batch.
async fn exchange_mut(server: &mut McpServer, input: &str) -> Vec<Value> {
    let (mut client, server_io) = tokio::io::duplex(1 << 20);
    let (read_half, write_half) = tokio::io::split(server_io);
    let payload = input.as_bytes().to_vec();
    let client_task = tokio::spawn(async move {
        client.write_all(&payload).await.expect("write MCP input");
        client.shutdown().await.expect("close MCP input");
        let mut output = Vec::new();
        client
            .read_to_end(&mut output)
            .await
            .expect("read MCP output");
        output
    });
    server
        .serve_io(tokio::io::BufReader::new(read_half), write_half)
        .await
        .expect("server completed cleanly");
    let output = client_task.await.expect("client task did not panic");
    String::from_utf8(output)
        .expect("protocol output is UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("every response line is JSON"))
        .collect()
}

async fn exchange_raw(mut server: McpServer, input: &str) -> Vec<Value> {
    exchange_mut(&mut server, input).await
}

fn request_lines(requests: &[Value]) -> String {
    let mut input = requests
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    input.push('\n');
    input
}

async fn exchange(mut server: McpServer, requests: &[Value]) -> Vec<Value> {
    exchange_mut(&mut server, &request_lines(requests)).await
}

// Request builders own their params payload; borrowing every `json!` temporary would add noise
// without changing ownership.
#[allow(clippy::needless_pass_by_value)]
fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn initialize(id: u64) -> Value {
    request(id, "initialize", json!({ "protocolVersion": "2025-03-26" }))
}

#[allow(clippy::needless_pass_by_value)]
fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    request(
        id,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
}

fn tool_text(response: &Value) -> String {
    response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result carries text content")
        .to_string()
}

fn tool_json(response: &Value) -> Value {
    serde_json::from_str(&tool_text(response)).expect("tool text is JSON")
}

fn tool_is_error(response: &Value) -> bool {
    response["result"]["isError"]
        .as_bool()
        .expect("tool result carries isError")
}

fn tool_error_code(response: &Value) -> String {
    tool_json(response)["code"]
        .as_str()
        .expect("tool error carries a code")
        .to_string()
}

#[tokio::test]
async fn initialize_negotiates_versions_and_lists_six_tools() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let requests = vec![
        initialize(1),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        request(2, "ping", json!({})),
        request(3, "tools/list", json!({})),
        request(4, "initialize", json!({ "protocolVersion": "2099-01-01" })),
    ];
    let responses = exchange(server, &requests).await;
    assert_eq!(
        responses.len(),
        4,
        "notifications must not produce responses"
    );

    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert!(responses[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "holtfs");
    assert!(
        responses[0]["result"]["instructions"]
            .as_str()
            .expect("instructions are text")
            .contains("write_mode: direct")
    );

    assert_eq!(responses[1]["result"], json!({}));

    let tools = responses[2]["result"]["tools"]
        .as_array()
        .expect("tools/list returns an array");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        [
            "holtfs_bash",
            "holtfs_edit",
            "holtfs_diff",
            "holtfs_savepoint",
            "holtfs_undo_to",
            "holtfs_staging",
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
    }

    assert_eq!(responses[3]["result"]["protocolVersion"], "2025-11-25");
}

#[tokio::test]
async fn protocol_errors_use_standard_json_rpc_codes() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let input = concat!(
        "{not json}\n",
        "[]\n",
        "{\"jsonrpc\":\"1.0\",\"id\":2,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"nope\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",",
        "\"params\":{\"name\":\"missing_tool\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",",
        "\"params\":{\"name\":\"holtfs_bash\",\"arguments\":[]}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    );
    let responses = exchange_raw(server, input).await;
    let codes: Vec<i64> = responses
        .iter()
        .map(|response| {
            response["error"]["code"]
                .as_i64()
                .expect("protocol error carries a code")
        })
        .collect();
    assert_eq!(
        codes,
        [
            -32_700, -32_600, -32_600, -32_601, -32_602, -32_602, -32_602
        ]
    );
    assert_eq!(responses[0]["id"], Value::Null);
    assert_eq!(responses[3]["id"], 3);
}

#[tokio::test]
async fn direct_mode_exposes_bash_edit_diff_savepoint_and_undo() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let requests = vec![
        tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "mkdir -- /notes; echo hello > /notes/a.txt" }),
        ),
        tool_call(
            2,
            "holtfs_bash",
            json!({ "command": "cat -- /notes/a.txt | grep hello" }),
        ),
        tool_call(
            3,
            "holtfs_edit",
            json!({
                "path": "/notes/a.txt",
                "old_text": "hello",
                "new_text": "world",
            }),
        ),
        tool_call(
            4,
            "holtfs_bash",
            json!({ "command": "echo other > /notes/b.txt" }),
        ),
        tool_call(
            5,
            "holtfs_diff",
            json!({ "path": "/notes/a.txt", "other_path": "/notes/b.txt" }),
        ),
        tool_call(6, "holtfs_savepoint", json!({})),
    ];
    let responses = exchange(server, &requests).await;

    let bash = tool_json(&responses[0]);
    assert!(!tool_is_error(&responses[0]));
    assert_eq!(bash["exit_code"], 0);
    assert!(!tool_is_error(&responses[1]));
    assert_eq!(tool_json(&responses[1])["stdout"], "hello\n");

    assert!(!tool_is_error(&responses[2]));
    let edited = tool_json(&responses[2]);
    assert_eq!(edited["write_mode"], "direct");
    assert!(edited["node"].is_object());

    assert!(!tool_is_error(&responses[4]));
    let diff = tool_json(&responses[4]);
    assert!(
        diff["diff"]
            .as_str()
            .is_some_and(|text| text.starts_with("--- a/notes/a.txt\n+++ b/notes/b.txt\n"))
    );
    assert_eq!(diff["truncated"], false);

    assert!(!tool_is_error(&responses[5]));
    let savepoint = tool_json(&responses[5]);
    assert!(savepoint["workspace"].is_string());
    assert!(savepoint["watermark"].is_string());
}

#[tokio::test]
async fn direct_edit_errors_and_shell_rejections_are_structured() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let requests = vec![
        tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "mkdir -- /x; echo aa > /x/a.txt" }),
        ),
        tool_call(
            2,
            "holtfs_edit",
            json!({ "path": "/x/a.txt", "old_text": "absent", "new_text": "y" }),
        ),
        tool_call(
            3,
            "holtfs_edit",
            json!({ "path": "/x/a.txt", "old_text": "a", "new_text": "y" }),
        ),
        tool_call(
            4,
            "holtfs_bash",
            json!({ "command": "echo $(date) > /x/c.txt" }),
        ),
    ];
    let responses = exchange(server, &requests).await;
    assert!(!tool_is_error(&responses[0]));
    assert!(tool_is_error(&responses[1]));
    assert_eq!(tool_error_code(&responses[1]), "not_found");
    assert!(tool_is_error(&responses[2]));
    assert_eq!(tool_error_code(&responses[2]), "conflict");
    assert!(tool_is_error(&responses[3]));
    let code = tool_error_code(&responses[3]);
    assert!(
        code == "unsupported_syntax" || code == "invalid_input",
        "unexpected rejection code {code}"
    );
}

#[tokio::test]
async fn savepoint_and_undo_to_restore_earlier_content() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let seed = vec![
        tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "mkdir -- /r; echo v1 > /r/f.txt" }),
        ),
        tool_call(2, "holtfs_savepoint", json!({})),
    ];
    let responses = exchange(server, &seed).await;
    let savepoint = tool_json(&responses[1]);

    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let follow_up = vec![
        tool_call(3, "holtfs_bash", json!({ "command": "echo v2 > /r/f.txt" })),
        tool_call(4, "holtfs_undo_to", json!({ "savepoint": savepoint })),
        tool_call(5, "holtfs_bash", json!({ "command": "cat -- /r/f.txt" })),
    ];
    let responses = exchange(server, &follow_up).await;
    assert!(!tool_is_error(&responses[0]));
    let report = tool_json(&responses[1]);
    assert_eq!(report["completed"], true);
    assert!(!tool_is_error(&responses[2]));
    assert_eq!(tool_json(&responses[2])["stdout"], "v1\n");
}

#[tokio::test]
async fn readonly_mode_refuses_every_write_before_touching_the_database() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let writer = open_workspace(&url, workspace).await;
    writer
        .mkdir(
            &holtfs::WorkspacePath::new("/seed").expect("valid path"),
            true,
        )
        .await
        .expect("seed directory");
    writer
        .write(
            &holtfs::WorkspacePath::new("/seed/keep.txt").expect("valid path"),
            bytes::Bytes::from_static(b"keep\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed file");

    let server = self::server(&url, workspace, McpWriteMode::Readonly, false, 16_000).await;
    let requests = vec![
        tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "cat -- /seed/keep.txt" }),
        ),
        tool_call(2, "holtfs_bash", json!({ "command": "mkdir -- /no" })),
        tool_call(3, "holtfs_bash", json!({ "command": "echo x > /no.txt" })),
        tool_call(
            4,
            "holtfs_bash",
            json!({ "command": "rm -- /seed/keep.txt" }),
        ),
        tool_call(
            5,
            "holtfs_edit",
            json!({ "path": "/seed/keep.txt", "old_text": "keep", "new_text": "lost" }),
        ),
        tool_call(6, "holtfs_undo_to", json!({ "savepoint": "{}" })),
        tool_call(
            7,
            "holtfs_bash",
            json!({ "command": "cp -- /seed/keep.txt /seed/copy.txt" }),
        ),
        tool_call(
            8,
            "holtfs_bash",
            json!({ "command": "restore -- /seed/keep.txt" }),
        ),
        tool_call(
            9,
            "holtfs_bash",
            json!({
                "command": "undo -- /seed/keep.txt 00000000-0000-0000-0000-000000000000",
            }),
        ),
    ];
    let responses = exchange(server, &requests).await;
    assert!(!tool_is_error(&responses[0]));
    assert_eq!(tool_json(&responses[0])["stdout"], "keep\n");
    for response in responses.iter().skip(1) {
        assert!(tool_is_error(response), "write must be refused");
        let error = tool_json(response);
        assert_eq!(error["code"], "unsupported");
        assert_eq!(error["constraint"], "write_mode_readonly");
    }
    // Nothing was created and the seeded file is intact.
    let reader = open_workspace(&url, workspace).await;
    reader
        .stat(&holtfs::WorkspacePath::new("/seed/keep.txt").expect("valid path"))
        .await
        .expect("seeded file survives readonly writes");
    assert_eq!(
        reader
            .stat(&holtfs::WorkspacePath::new("/no").expect("valid path"))
            .await
            .expect_err("no directory was created")
            .code,
        holtfs::ErrorCode::NotFound
    );
}

#[tokio::test]
async fn staging_mode_hides_writes_until_an_approved_commit() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let reader = open_workspace(&url, workspace).await;

    // Unapproved session: writes stage, external readers see nothing, commit is gated.
    let server = self::server(&url, workspace, McpWriteMode::Staging, false, 16_000).await;
    let requests = vec![
        tool_call(1, "holtfs_bash", json!({ "command": "mkdir -- /staged" })),
        tool_call(
            2,
            "holtfs_bash",
            json!({ "command": "echo hidden > /staged/f.txt" }),
        ),
        tool_call(3, "holtfs_staging", json!({ "action": "info" })),
        tool_call(4, "holtfs_staging", json!({ "action": "commit" })),
        tool_call(5, "holtfs_staging", json!({ "action": "abort" })),
    ];
    let responses = exchange(server, &requests).await;
    assert!(!tool_is_error(&responses[0]));
    assert!(!tool_is_error(&responses[1]));
    assert_eq!(tool_json(&responses[3])["code"], "unsupported");
    assert_eq!(
        tool_json(&responses[3])["constraint"],
        "staging_commit_requires_host_approval"
    );
    assert!(!tool_is_error(&responses[4]));
    assert_eq!(
        reader
            .stat(&holtfs::WorkspacePath::new("/staged/f.txt").expect("valid path"))
            .await
            .expect_err("aborted write stays invisible")
            .code,
        holtfs::ErrorCode::NotFound
    );

    // Approved session: commit publishes atomically.
    let server = self::server(&url, workspace, McpWriteMode::Staging, true, 16_000).await;
    let requests = vec![
        tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "echo published > /approved.txt" }),
        ),
        tool_call(2, "holtfs_staging", json!({ "action": "info" })),
        tool_call(3, "holtfs_staging", json!({ "action": "commit" })),
    ];
    let responses = exchange(server, &requests).await;
    assert!(!tool_is_error(&responses[0]));
    let info = tool_json(&responses[1]);
    assert_eq!(info["active"], true);
    assert!(info["session_id"].is_string());
    assert_eq!(info["status"], "open");
    assert!(info["expires_at"].is_string());
    assert!(!tool_is_error(&responses[2]));
    assert!(tool_json(&responses[2])["session_id"].is_string());
    let published = reader
        .read(&holtfs::WorkspacePath::new("/approved.txt").expect("valid path"))
        .await
        .expect("committed file is visible");
    assert_eq!(published.data.as_ref(), b"published\n");
}

#[tokio::test]
async fn staging_mode_supports_edit_and_rejects_complex_write_pipelines() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let reader = open_workspace(&url, workspace).await;
    reader
        .write(
            &holtfs::WorkspacePath::new("/edit.txt").expect("valid path"),
            bytes::Bytes::from_static(b"hello\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed editable file");

    let mut server = self::server(&url, workspace, McpWriteMode::Staging, true, 16_000).await;
    let requests = vec![
        tool_call(
            1,
            "holtfs_edit",
            json!({ "path": "/edit.txt", "old_text": "hello", "new_text": "world" }),
        ),
        tool_call(
            2,
            "holtfs_bash",
            json!({ "command": "mkdir -- /a; mkdir -- /b" }),
        ),
        tool_call(3, "holtfs_undo_to", json!({ "savepoint": "{}" })),
    ];
    let responses = exchange_mut(&mut server, &request_lines(&requests)).await;
    assert!(!tool_is_error(&responses[0]));
    assert_eq!(
        reader
            .read(&holtfs::WorkspacePath::new("/edit.txt").expect("valid path"))
            .await
            .expect("staged edit keeps the committed view")
            .data
            .as_ref(),
        b"hello\n"
    );
    assert!(tool_is_error(&responses[1]));
    assert_eq!(tool_json(&responses[1])["constraint"], "write_mode_staging");
    assert!(tool_is_error(&responses[2]));
    assert_eq!(tool_json(&responses[2])["constraint"], "write_mode_staging");
    let responses = exchange_mut(
        &mut server,
        &request_lines(&[tool_call(
            4,
            "holtfs_staging",
            json!({ "action": "commit" }),
        )]),
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    assert_eq!(
        reader
            .read(&holtfs::WorkspacePath::new("/edit.txt").expect("valid path"))
            .await
            .expect("commit publishes the staged edit")
            .data
            .as_ref(),
        b"world\n"
    );
}

#[tokio::test]
async fn staging_composes_appends_and_edits_on_staged_content() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let reader = open_workspace(&url, workspace).await;
    let mut server = self::server(&url, workspace, McpWriteMode::Staging, true, 16_000).await;

    let first = exchange_mut(
        &mut server,
        &request_lines(&[
            tool_call(
                1,
                "holtfs_bash",
                json!({ "command": "echo header > /seq.md" }),
            ),
            tool_call(
                2,
                "holtfs_edit",
                json!({ "path": "/seq.md", "old_text": "header", "new_text": "header v2" }),
            ),
        ]),
    )
    .await;
    assert!(!tool_is_error(&first[0]));
    assert!(!tool_is_error(&first[1]));
    assert_eq!(
        reader
            .stat(&holtfs::WorkspacePath::new("/seq.md").expect("valid path"))
            .await
            .expect_err("staged writes stay invisible")
            .code,
        holtfs::ErrorCode::NotFound
    );

    let second = exchange_mut(
        &mut server,
        &request_lines(&[
            tool_call(
                3,
                "holtfs_bash",
                json!({ "command": "echo body >> /seq.md" }),
            ),
            tool_call(4, "holtfs_staging", json!({ "action": "commit" })),
        ]),
    )
    .await;
    assert!(!tool_is_error(&second[0]));
    assert!(!tool_is_error(&second[1]));
    let content = reader
        .read(&holtfs::WorkspacePath::new("/seq.md").expect("valid path"))
        .await
        .expect("commit publishes the composed staged file");
    assert_eq!(content.data.as_ref(), b"header v2\nbody\n");
}

#[tokio::test]
async fn diff_reports_two_revisions_and_rejects_cross_file_pairs() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let writer = open_workspace(&url, workspace).await;
    let path = holtfs::WorkspacePath::new("/d.txt").expect("valid path");
    let other_path = holtfs::WorkspacePath::new("/other.txt").expect("valid path");
    writer
        .write(
            &path,
            bytes::Bytes::from_static(b"one\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed revision one");
    let first = writer.stat(&path).await.expect("stat first revision");
    writer
        .write(
            &path,
            bytes::Bytes::from_static(b"two\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed revision two");
    let second = writer.stat(&path).await.expect("stat second revision");
    writer
        .write(
            &other_path,
            bytes::Bytes::from_static(b"other\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed other file");
    let other = writer.stat(&other_path).await.expect("stat other revision");
    let from = first.current_revision_id.expect("first revision id");
    let to = second.current_revision_id.expect("second revision id");
    let foreign = other.current_revision_id.expect("other revision id");

    let server = self::server(&url, workspace, McpWriteMode::Readonly, false, 16_000).await;
    let responses = exchange(
        server,
        &[
            tool_call(
                1,
                "holtfs_diff",
                json!({ "path": "/d.txt", "from_revision_id": from, "to_revision_id": to }),
            ),
            tool_call(
                2,
                "holtfs_diff",
                json!({ "path": "/d.txt", "from_revision_id": from, "to_revision_id": foreign }),
            ),
        ],
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    let diff = tool_json(&responses[0])["diff"]
        .as_str()
        .expect("diff text")
        .to_string();
    assert!(diff.contains("-one\n"));
    assert!(diff.contains("+two\n"));
    assert!(tool_is_error(&responses[1]));
    assert_eq!(tool_error_code(&responses[1]), "invalid_input");
}

#[tokio::test]
async fn revision_reads_are_workspace_gated_and_survive_soft_delete() {
    let (_database, url) = provisioned_database().await;
    let foreign_workspace = Uuid::new_v4();
    let workspace = Uuid::new_v4();
    let foreign = open_workspace(&url, foreign_workspace).await;
    let foreign_path = holtfs::WorkspacePath::new("/secret.txt").expect("valid path");
    foreign
        .write(
            &foreign_path,
            bytes::Bytes::from_static(b"foreign\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed foreign workspace");
    let foreign_stat = foreign
        .stat(&foreign_path)
        .await
        .expect("stat foreign file");
    let foreign_revision = foreign_stat
        .current_revision_id
        .expect("foreign revision id");

    let local = open_workspace(&url, workspace).await;
    let error = local
        .revision(foreign_revision)
        .await
        .expect_err("cross-workspace revision must be rejected");
    assert_eq!(error.code, holtfs::ErrorCode::NotFound);
    let expected_path = format!("revision {foreign_revision}");
    assert_eq!(
        error.path.as_deref(),
        Some(expected_path.as_str()),
        "only the caller-supplied revision id may appear"
    );
    assert!(
        !error.message.contains(&foreign_stat.node.id.to_string()),
        "foreign node id must not leak: {}",
        error.message
    );

    let path = holtfs::WorkspacePath::new("/gone.txt").expect("valid path");
    local
        .write(
            &path,
            bytes::Bytes::from_static(b"v1\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed first revision");
    let first_stat = local.stat(&path).await.expect("stat first revision");
    let local_node_id = first_stat.node.id;
    let first = first_stat.current_revision_id.expect("first revision id");
    local
        .write(
            &path,
            bytes::Bytes::from_static(b"v2\n"),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed second revision");
    local.remove(&path, false).await.expect("soft delete file");
    let restored = local
        .read_revision(first)
        .await
        .expect("soft-deleted history stays readable");
    assert_eq!(restored.data.as_ref(), b"v1\n");
    assert_eq!(
        local
            .revision(first)
            .await
            .expect("revision metadata survives soft delete")
            .node_id,
        local_node_id
    );
}

#[tokio::test]
async fn staging_routes_move_remove_and_restore() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let reader = open_workspace(&url, workspace).await;
    reader
        .mkdir(&holtfs::WorkspacePath::new("/m").expect("valid path"), true)
        .await
        .expect("seed directory");
    for (path, text) in [("/m/a.txt", "a\n"), ("/m/b.txt", "b\n")] {
        reader
            .write(
                &holtfs::WorkspacePath::new(path).expect("valid path"),
                bytes::Bytes::from(text.as_bytes().to_vec()),
                holtfs::WriteOpts::new(),
            )
            .await
            .expect("seed file");
    }

    let server = self::server(&url, workspace, McpWriteMode::Staging, true, 16_000).await;
    let responses = exchange(
        server,
        &[
            tool_call(
                1,
                "holtfs_bash",
                json!({ "command": "mv -- /m/a.txt /m/c.txt" }),
            ),
            tool_call(2, "holtfs_bash", json!({ "command": "rm -- /m/b.txt" })),
            tool_call(3, "holtfs_bash", json!({ "command": "cat -- /m/c.txt" })),
            tool_call(4, "holtfs_staging", json!({ "action": "commit" })),
        ],
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    assert!(!tool_is_error(&responses[1]));
    assert!(
        tool_is_error(&responses[2]),
        "staged move is not visible yet"
    );
    let invisible = tool_json(&responses[2]);
    assert_eq!(invisible["exit_code"], 1);
    assert!(
        invisible["stderr"]
            .as_str()
            .is_some_and(|text| text.contains("not_found"))
    );
    assert!(!tool_is_error(&responses[3]));
    assert!(
        reader
            .stat(&holtfs::WorkspacePath::new("/m/a.txt").expect("valid path"))
            .await
            .is_err(),
        "moved source is gone after commit"
    );
    assert_eq!(
        reader
            .read(&holtfs::WorkspacePath::new("/m/c.txt").expect("valid path"))
            .await
            .expect("move destination exists")
            .data
            .as_ref(),
        b"a\n"
    );
    assert!(
        reader
            .stat(&holtfs::WorkspacePath::new("/m/b.txt").expect("valid path"))
            .await
            .is_err(),
        "removed file is soft-deleted after commit"
    );

    let server = self::server(&url, workspace, McpWriteMode::Staging, true, 16_000).await;
    let responses = exchange(
        server,
        &[
            tool_call(
                5,
                "holtfs_bash",
                json!({ "command": "restore -- /m/b.txt" }),
            ),
            tool_call(6, "holtfs_staging", json!({ "action": "commit" })),
        ],
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    assert!(!tool_is_error(&responses[1]));
    assert_eq!(
        reader
            .read(&holtfs::WorkspacePath::new("/m/b.txt").expect("valid path"))
            .await
            .expect("restored file is visible")
            .data
            .as_ref(),
        b"b\n"
    );
}

#[tokio::test]
async fn diff_output_is_character_budgeted() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let writer = open_workspace(&url, workspace).await;
    let left = "left line\n".repeat(50);
    let right = "right line\n".repeat(50);
    for (path, text) in [("/left.txt", left), ("/right.txt", right)] {
        writer
            .write(
                &holtfs::WorkspacePath::new(path).expect("valid path"),
                bytes::Bytes::from(text.into_bytes()),
                holtfs::WriteOpts::new(),
            )
            .await
            .expect("seed diff input");
    }
    let server = self::server(&url, workspace, McpWriteMode::Readonly, false, 20).await;
    let responses = exchange(
        server,
        &[tool_call(
            1,
            "holtfs_diff",
            json!({ "path": "/left.txt", "other_path": "/right.txt" }),
        )],
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    let payload = tool_json(&responses[0]);
    assert_eq!(payload["truncated"], true);
    assert_eq!(
        payload["diff"].as_str().expect("diff text").chars().count(),
        20
    );
}

#[tokio::test]
async fn output_budget_truncates_on_utf8_character_boundaries() {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let writer = open_workspace(&url, workspace).await;
    let text = "你好世界".repeat(100);
    writer
        .write(
            &holtfs::WorkspacePath::new("/big.txt").expect("valid path"),
            bytes::Bytes::from(text.clone().into_bytes()),
            holtfs::WriteOpts::new(),
        )
        .await
        .expect("seed large text");

    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 10).await;
    let responses = exchange(
        server,
        &[tool_call(
            1,
            "holtfs_bash",
            json!({ "command": "cat -- /big.txt" }),
        )],
    )
    .await;
    assert!(!tool_is_error(&responses[0]));
    let payload = tool_json(&responses[0]);
    assert_eq!(payload["truncated"], true);
    let stdout = payload["stdout"].as_str().expect("stdout is text");
    assert_eq!(stdout.chars().count(), 10);
    assert_eq!(stdout, text.chars().take(10).collect::<String>());
    assert!(!stdout.contains('\u{FFFD}'));
}

#[tokio::test]
async fn tool_errors_never_leak_backend_or_path_details() {
    let (database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4();
    let server = self::server(&url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let responses = exchange(
        server,
        &[tool_call(
            1,
            "holtfs_edit",
            json!({ "path": "/missing.txt", "old_text": "a", "new_text": "b" }),
        )],
    )
    .await;
    assert!(tool_is_error(&responses[0]));
    let text = tool_text(&responses[0]);
    for secret in [
        database.path().display().to_string(),
        "sqlite".to_string(),
        "SELECT".to_string(),
        "postgres".to_string(),
    ] {
        assert!(!text.contains(&secret), "tool error leaked {secret:?}");
    }
    assert_eq!(tool_error_code(&responses[0]), "not_found");
}

#[tokio::test]
async fn real_subprocess_stdio_pipeline_is_pure_json_rpc() -> Result<()> {
    let (_database, url) = provisioned_database().await;
    let workspace = Uuid::new_v4().to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_holtfs"))
        .args([
            "mcp",
            "--workspace",
            &workspace,
            "--database-url",
            &url,
            "--write-mode",
            "direct",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn holtfs mcp")?;
    let requests = [
        initialize(1),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        request(2, "tools/list", json!({})),
        tool_call(
            3,
            "holtfs_bash",
            json!({ "command": "mkdir -- /p; echo hi > /p/a.txt" }),
        ),
        tool_call(
            4,
            "holtfs_edit",
            json!({ "path": "/p/a.txt", "old_text": "hi", "new_text": "bye" }),
        ),
    ];
    let input = requests
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let mut stdin = child.stdin.take().context("piped child stdin")?;
    stdin
        .write_all(format!("{input}\n").as_bytes())
        .await
        .context("write MCP requests")?;
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .context("holtfs mcp did not exit")?
        .context("wait for holtfs mcp")?;
    ensure!(
        output.status.success(),
        "holtfs mcp exited with {:?}",
        output.status
    );
    let stdout = String::from_utf8(output.stdout).context("stdout is UTF-8")?;
    let lines: Vec<&str> = stdout.lines().collect();
    ensure!(
        lines.len() == 4,
        "expected 4 responses, got {}: {stdout}",
        lines.len()
    );
    for line in lines {
        let response: Value = serde_json::from_str(line).context("stdout line is JSON")?;
        ensure!(
            response["jsonrpc"] == "2.0",
            "stdout line is JSON-RPC: {line}"
        );
    }
    ensure!(
        output.stderr.is_empty(),
        "stderr must stay clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

// ---------- Real PostgreSQL 17 ----------

#[tokio::test]
#[ignore = "requires Docker (postgres:17.6-alpine)"]
async fn real_postgres_17_serves_every_mcp_tool() -> Result<()> {
    use testcontainers_modules::{
        postgres::Postgres,
        testcontainers::{ImageExt as _, runners::AsyncRunner as _},
    };

    let container = Postgres::default()
        .with_tag("17.6-alpine")
        .start()
        .await
        .context("start postgres:17.6-alpine")?;
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .context("host port for postgres")?;
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");

    let migrate = Cli::try_parse_from(["holtfs", "migrate", "up", "--database-url", &url])
        .context("parse migrate up")?;
    let result = execute(&migrate).await.context("migrate PostgreSQL")?;
    ensure!(result.exit_code() == 0, "migrate up failed");

    let workspace = Uuid::new_v4();
    pg_direct_suite(&url, workspace).await?;
    pg_staging_suite(&url, workspace).await?;
    Ok(())
}

async fn pg_direct_suite(url: &str, workspace: Uuid) -> Result<()> {
    let server = self::server(url, workspace, McpWriteMode::Direct, false, 16_000).await;
    let requests = vec![
        initialize(1),
        request(2, "tools/list", json!({})),
        tool_call(
            3,
            "holtfs_bash",
            json!({ "command": "mkdir -- /pg; echo alpha > /pg/f.txt" }),
        ),
        tool_call(
            4,
            "holtfs_edit",
            json!({ "path": "/pg/f.txt", "old_text": "alpha", "new_text": "beta" }),
        ),
        tool_call(
            5,
            "holtfs_bash",
            json!({ "command": "echo gamma > /pg/g.txt" }),
        ),
        tool_call(
            6,
            "holtfs_diff",
            json!({ "path": "/pg/f.txt", "other_path": "/pg/g.txt" }),
        ),
        tool_call(7, "holtfs_savepoint", json!({})),
        tool_call(8, "holtfs_staging", json!({ "action": "info" })),
    ];
    let responses = exchange(server, &requests).await;
    ensure!(responses.len() == 8, "unexpected response count");
    ensure!(
        responses[1]["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.len() == 6),
        "tools/list must expose six tools on PG"
    );
    ensure!(!tool_is_error(&responses[2]), "bash write failed on PG");
    ensure!(!tool_is_error(&responses[3]), "edit failed on PG");
    ensure!(
        tool_json(&responses[3])["write_mode"] == "direct",
        "edit payload did not report direct mode"
    );
    ensure!(
        !tool_is_error(&responses[4]),
        "second bash write failed on PG"
    );
    ensure!(!tool_is_error(&responses[5]), "diff failed on PG");
    ensure!(
        tool_json(&responses[5])["diff"]
            .as_str()
            .is_some_and(|text| text.starts_with("--- a/pg/f.txt")),
        "diff payload is not a unified diff"
    );
    ensure!(
        tool_json(&responses[6])["workspace"].is_string(),
        "savepoint failed on PG"
    );
    ensure!(
        tool_json(&responses[7])["active"] == false,
        "staging info should report no active session"
    );
    Ok(())
}

async fn pg_staging_suite(url: &str, workspace: Uuid) -> Result<()> {
    let reader = open_workspace(url, workspace).await;
    let staged = self::server(url, workspace, McpWriteMode::Staging, true, 16_000).await;
    let requests = vec![
        tool_call(
            9,
            "holtfs_bash",
            json!({ "command": "echo staged > /pg/staged.txt" }),
        ),
        tool_call(10, "holtfs_staging", json!({ "action": "info" })),
        tool_call(11, "holtfs_staging", json!({ "action": "commit" })),
    ];
    let responses = exchange(staged, &requests).await;
    ensure!(
        !tool_is_error(&responses[0]),
        "staged bash write failed on PG"
    );
    ensure!(
        tool_json(&responses[1])["active"] == true,
        "staging info should report the active session"
    );
    ensure!(!tool_is_error(&responses[2]), "staging commit failed on PG");
    let content = reader
        .read(&holtfs::WorkspacePath::new("/pg/staged.txt").context("path")?)
        .await
        .context("read committed staging file")?;
    ensure!(
        content.data.as_ref() == b"staged\n",
        "committed staging content mismatch"
    );
    Ok(())
}
