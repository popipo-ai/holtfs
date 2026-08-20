//! L2 restricted shell acceptance tests over the real SQLite + memory facade.

use bytes::Bytes;
use holtfs::{
    Actor, DbConfig, ErrorCode, FsConfig, FsError, Limits, Shell, StorageBackend, StorageConfig,
    WorkspaceFs, WorkspacePath, WriteOpts, open_with_migration,
};
use uuid::Uuid;

async fn fixture(limits: Limits) -> (WorkspaceFs, Shell) {
    let database_url = format!(
        "sqlite:file:holtfs_shell_{}?mode=memory&cache=shared",
        Uuid::new_v4().simple()
    );
    let config = FsConfig::builder()
        .db(DbConfig::builder().url(database_url).build())
        .storage(
            StorageConfig::builder()
                .backend(StorageBackend::Memory)
                .build(),
        )
        .limits(limits)
        .build();
    let filesystem = open_with_migration(config, Uuid::new_v4(), Actor::system())
        .await
        .expect("open shell fixture");
    let shell = Shell::new(filesystem.clone());
    (filesystem, shell)
}

fn path(value: &str) -> WorkspacePath {
    WorkspacePath::new(value).expect("valid test path")
}

fn stderr_error(execution: &holtfs::ShellExecution) -> FsError {
    FsError::from_json_line(&execution.stderr).expect("structured stderr")
}

#[tokio::test]
async fn registry_control_flow_and_parse_before_execute_are_enforced() {
    let (filesystem, shell) = fixture(Limits::default()).await;
    assert_eq!(shell.commands().len(), 18);

    let execution = shell
        .exec("echo one | grep missing || echo fallback; echo final")
        .await;
    assert_eq!(execution.status, 0);
    assert_eq!(&execution.stdout[..], b"fallback\nfinal\n");
    assert!(execution.stderr.is_empty());

    let execution = shell.exec("echo match | grep -n match && echo yes").await;
    assert_eq!(execution.status, 0);
    assert_eq!(&execution.stdout[..], b"1:match\nyes\n");

    let unknown = shell.exec("does-not-exist").await;
    assert_eq!(unknown.status, 1);
    assert!(unknown.stdout.is_empty());
    let error = stderr_error(&unknown);
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(
        error
            .hint
            .is_some_and(|hint| hint.contains("cat, cp, echo"))
    );

    let rejected = shell.exec("echo side-effect > /side.txt; echo $HOME").await;
    assert_eq!(stderr_error(&rejected).code, ErrorCode::UnsupportedSyntax);
    assert!(
        filesystem
            .read(&path("/side.txt"))
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound),
        "full source validation must precede the first write"
    );
}

#[tokio::test]
async fn all_builtin_command_groups_execute_through_the_registry() {
    let (filesystem, shell) = fixture(Limits::default()).await;

    let setup = shell.exec("mkdir -p -- /notes/sub").await;
    assert_eq!(setup.status, 0, "{}", setup.stderr);
    let write = shell.exec("echo alpha > /notes/a.txt").await;
    assert_eq!(write.status, 0, "{}", write.stderr);
    assert!(write.stdout.is_empty());
    let initial_revision = filesystem
        .stat(&path("/notes/a.txt"))
        .await
        .expect("initial stat")
        .current_revision_id
        .expect("initial revision");
    let append = shell.exec("echo gamma >> /notes/a.txt").await;
    assert_eq!(append.status, 0, "{}", append.stderr);

    let cat = shell.exec("cat -- /notes/a.txt").await;
    assert_eq!(&cat.stdout[..], b"alpha\ngamma\n");
    assert_eq!(
        &shell.exec("head -n 1 -- /notes/a.txt").await.stdout[..],
        b"alpha\n"
    );
    assert_eq!(
        &shell.exec("tail -n 1 -- /notes/a.txt").await.stdout[..],
        b"gamma\n"
    );
    assert_eq!(
        &shell.exec("wc -l -- /notes/a.txt").await.stdout[..],
        b"2 /notes/a.txt\n"
    );

    let grep = shell.exec("grep -rni GAMMA /notes").await;
    assert_eq!(grep.status, 0, "{}", grep.stderr);
    assert_eq!(&grep.stdout[..], b"/notes/a.txt:2:gamma\n");
    let find = shell.exec("find /notes -name '*.txt' -type f").await;
    assert_eq!(&find.stdout[..], b"/notes/a.txt\n");

    let list = shell.exec("ls -- /notes").await;
    assert_eq!(&list.stdout[..], b"a.txt\nsub\n");
    let long_list = shell.exec("ls -lR -- /notes").await;
    let long_list_text = String::from_utf8_lossy(&long_list.stdout);
    assert!(long_list_text.contains("f\t12\t"));
    assert!(long_list_text.contains("/notes/a.txt"));
    let tree = shell.exec("tree -- /notes").await;
    let tree_text = String::from_utf8_lossy(&tree.stdout);
    assert!(tree_text.starts_with("/notes\n"));
    assert!(tree_text.contains("a.txt"));
    assert!(tree_text.contains("sub/"));
    let stat = shell.exec("stat -- /notes/a.txt").await;
    let stat_text = String::from_utf8_lossy(&stat.stdout);
    assert!(stat_text.contains("type=file"));
    assert!(stat_text.contains("path=/notes/a.txt"));

    assert_eq!(
        shell
            .exec("cp -- /notes/a.txt /notes/copy.txt")
            .await
            .status,
        0
    );
    assert_eq!(
        shell
            .exec("mv -- /notes/copy.txt /notes/moved.txt")
            .await
            .status,
        0
    );
    assert_eq!(
        &shell.exec("cat -- /notes/moved.txt").await.stdout[..],
        b"alpha\ngamma\n"
    );

    assert_eq!(shell.exec("rm -- /notes/moved.txt").await.status, 0);
    let removed = shell.exec("cat -- /notes/moved.txt").await;
    assert_eq!(stderr_error(&removed).code, ErrorCode::NotFound);
    assert_eq!(shell.exec("restore -- /notes/moved.txt").await.status, 0);
    assert_eq!(
        &shell.exec("cat -- /notes/moved.txt").await.stdout[..],
        b"alpha\ngamma\n"
    );

    let undo = shell
        .exec(&format!("undo -- /notes/a.txt {initial_revision}"))
        .await;
    assert_eq!(undo.status, 0, "{}", undo.stderr);
    assert_eq!(
        &shell.exec("cat -- /notes/a.txt").await.stdout[..],
        b"alpha\n"
    );
    let log = shell.exec("log --last 20 -- /notes/a.txt").await;
    assert!(String::from_utf8_lossy(&log.stdout).contains("\tundo\t"));

    let url = shell.exec("url --ttl 60 -- /notes/a.txt").await;
    assert_eq!(stderr_error(&url).code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn command_errors_binary_data_and_flag_boundaries_are_stable() {
    let (filesystem, shell) = fixture(Limits::default()).await;
    filesystem
        .write(
            &path("/binary.bin"),
            Bytes::from_static(&[0, 1, 2, 255, b'\n']),
            WriteOpts::new().with_mime_type("application/octet-stream"),
        )
        .await
        .expect("write binary fixture");
    let binary = shell.exec("cat -- /binary.bin").await;
    assert_eq!(&binary.stdout[..], &[0, 1, 2, 255, b'\n']);

    let no_match = shell.exec("echo text | grep absent").await;
    assert_eq!(no_match.status, 1);
    assert!(no_match.stdout.is_empty());
    assert!(no_match.stderr.is_empty());

    let flag = shell.exec("echo -literal").await;
    assert_eq!(stderr_error(&flag).code, ErrorCode::InvalidInput);
    let literal = shell.exec("echo -- -literal").await;
    assert_eq!(&literal.stdout[..], b"-literal\n");

    let conflict = shell.exec("echo text | head -- /binary.bin").await;
    assert_eq!(stderr_error(&conflict).code, ErrorCode::InvalidInput);
    assert!(conflict.stdout.is_empty());

    let redirect = shell.exec("cat -- /binary.bin > /copy.bin").await;
    assert_eq!(stderr_error(&redirect).code, ErrorCode::UnsupportedSyntax);
}

#[tokio::test]
async fn every_builtin_has_a_structured_error_path() {
    let (_, shell) = fixture(Limits::default()).await;
    let cases = [
        ("ls -- /missing", ErrorCode::NotFound),
        ("cat -- /missing", ErrorCode::NotFound),
        ("stat -- /missing", ErrorCode::NotFound),
        ("tree -- /missing", ErrorCode::NotFound),
        ("find /missing", ErrorCode::NotFound),
        ("grep pattern /missing", ErrorCode::NotFound),
        ("echo -unknown", ErrorCode::InvalidInput),
        ("mv -- /only-one", ErrorCode::InvalidInput),
        ("rm", ErrorCode::InvalidInput),
        ("mkdir", ErrorCode::InvalidInput),
        ("cp -- /only-one", ErrorCode::InvalidInput),
        ("url -- /missing", ErrorCode::NotFound),
        ("log --last 0", ErrorCode::InvalidInput),
        ("undo -- /missing not-a-uuid", ErrorCode::InvalidInput),
        ("restore -- /missing", ErrorCode::NotFound),
        ("head", ErrorCode::InvalidInput),
        ("tail", ErrorCode::InvalidInput),
        ("wc", ErrorCode::InvalidInput),
    ];
    for (source, expected) in cases {
        let execution = shell.exec(source).await;
        assert!(execution.stdout.is_empty(), "source: {source}");
        assert_eq!(stderr_error(&execution).code, expected, "source: {source}");
    }
}

#[tokio::test]
async fn output_and_append_limits_fail_without_partial_file_writes() {
    let (filesystem, shell) = fixture(Limits::builder().max_output_bytes(5).build()).await;
    let exact = shell.exec("echo 1234").await;
    assert_eq!(&exact.stdout[..], b"1234\n");

    for source in ["echo 12345", "echo aa; echo bb", "echo 12345 > /too-big"] {
        let execution = shell.exec(source).await;
        assert!(execution.stdout.is_empty(), "source: {source}");
        let error = stderr_error(&execution);
        assert_eq!(error.code, ErrorCode::QuotaExceeded);
        assert_eq!(error.constraint.as_deref(), Some("max_output_bytes"));
    }
    assert!(
        filesystem
            .read(&path("/too-big"))
            .await
            .is_err_and(|error| error.code == ErrorCode::NotFound)
    );

    let (filesystem, shell) = fixture(
        Limits::builder()
            .max_file_size(5)
            .max_output_bytes(100)
            .build(),
    )
    .await;
    assert_eq!(shell.exec("echo 1234 > /small.txt").await.status, 0);
    let append = shell.exec("echo x >> /small.txt").await;
    let error = stderr_error(&append);
    assert_eq!(error.code, ErrorCode::QuotaExceeded);
    assert_eq!(error.constraint.as_deref(), Some("max_file_size"));
    let content = filesystem
        .read(&path("/small.txt"))
        .await
        .expect("read unchanged file");
    assert_eq!(&content.data[..], b"1234\n");

    let (_, shell) = fixture(Limits::builder().max_grep_results(1).build()).await;
    let bounded_grep = shell.exec("echo 'hit\nhit' | grep hit").await;
    assert_eq!(bounded_grep.status, 0);
    assert_eq!(&bounded_grep.stdout[..], b"hit\n");
}
