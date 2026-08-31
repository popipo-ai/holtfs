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
    let shell = Shell::new(filesystem.clone()).expect("built-in command catalog");
    (filesystem, shell)
}

fn path(value: &str) -> WorkspacePath {
    WorkspacePath::new(value).expect("valid test path")
}

fn stderr_error(execution: &holtfs::ShellExecution) -> FsError {
    FsError::from_json_line(&execution.stderr).expect("structured stderr")
}

async fn assert_recursive_remove_option(shell: &Shell) {
    assert_eq!(shell.exec("mkdir -p -- /discard/sub").await.status, 0);
    assert_eq!(
        shell.exec("echo gone > /discard/sub/file.txt").await.status,
        0
    );
    assert_eq!(shell.exec("rm -r -- /discard").await.status, 0);
    assert_eq!(
        stderr_error(&shell.exec("stat -- /discard").await).code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn registry_control_flow_and_parse_before_execute_are_enforced() {
    let (filesystem, shell) = fixture(Limits::default()).await;
    assert_eq!(shell.commands().len(), 19);

    let before_help = filesystem.log(None, 100).await.expect("op log before help");
    let help = shell.exec("help --json").await;
    assert_eq!(help.status, 0, "{}", help.stderr);
    let catalog: serde_json::Value =
        serde_json::from_slice(&help.stdout).expect("help catalog JSON");
    assert_eq!(catalog["surface_id"], "holtfs.shell.rust-l2");
    assert_eq!(
        catalog["commands"]
            .as_array()
            .expect("catalog command array")
            .len(),
        19
    );
    let grep_help = shell.exec("help --json grep").await;
    let grep: serde_json::Value =
        serde_json::from_slice(&grep_help.stdout).expect("grep help JSON");
    assert_eq!(grep["name"], "grep");
    let catalog_grep = catalog["commands"]
        .as_array()
        .and_then(|commands| commands.iter().find(|command| command["name"] == "grep"))
        .expect("grep descriptor in complete catalog");
    assert_eq!(&grep, catalog_grep);
    let after_help = filesystem.log(None, 100).await.expect("op log after help");
    assert_eq!(before_help, after_help, "help must not append an operation");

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
    assert!(error.hint.is_some_and(|hint| hint.contains("help --json")));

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
    assert_eq!(
        &shell.exec("wc -c -- /notes/a.txt").await.stdout[..],
        b"12 /notes/a.txt\n"
    );
    assert_eq!(
        &shell.exec("wc -w -- /notes/a.txt").await.stdout[..],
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

    assert_recursive_remove_option(&shell).await;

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

/// INV-1d + `grep -r` 方案 A：元数据渲染的行数守恒，且路径前缀由「结果可能来自
/// 多个文件」而非 flag 决定。
#[tokio::test]
async fn metadata_output_is_line_conserving_and_grep_prefixes_by_target_kind() {
    let (filesystem, shell) = fixture(Limits::default()).await;
    assert_eq!(shell.exec("mkdir -p -- /d/sub").await.status, 0);
    for (path_text, body) in [("/d/a.txt", "needle\n"), ("/d/sub/b.txt", "needle\n")] {
        filesystem
            .write(
                &path(path_text),
                Bytes::from(body.as_bytes().to_vec()),
                WriteOpts::new().with_mime_type("text/plain"),
            )
            .await
            .expect("seed file");
    }

    // 目录目标：恒带路径前缀，多文件命中可归属——`-r` 在此为 no-op。
    let directory_grep = shell.exec("grep needle /d").await;
    assert_eq!(directory_grep.status, 0, "{}", directory_grep.stderr);
    assert_eq!(
        &directory_grep.stdout[..],
        b"/d/a.txt:needle\n/d/sub/b.txt:needle\n"
    );
    assert_eq!(
        shell.exec("grep -r needle /d").await.stdout,
        directory_grep.stdout,
        "-r must not change directory-target output"
    );

    // 单文件目标：输出裸行；`-n` 只加行号，不加路径（GNU 行为）。
    assert_eq!(
        &shell.exec("grep needle /d/a.txt").await.stdout[..],
        b"needle\n"
    );
    assert_eq!(
        &shell.exec("grep -n needle /d/a.txt").await.stdout[..],
        b"1:needle\n"
    );

    // 上限计的是检索命中数而非打印行数：`find /d` 把 `/d` 自身算作一个命中
    // （GNU find 同样打印起点目录），`-type f` 是检索之后的客户端过滤。
    // 因此 2 个文件 + 目录自身 = 3 个命中，上限 3 通过、上限 2 失败。
    let (_, bounded) = fixture(Limits::builder().max_find_results(3).build()).await;
    assert_eq!(bounded.exec("mkdir -p -- /d/sub").await.status, 0);
    assert_eq!(bounded.exec("echo x > /d/a.txt").await.status, 0);
    let within = bounded.exec("find /d").await;
    assert_eq!(within.status, 0, "{}", within.stderr);
    assert_eq!(&within.stdout[..], b"/d\n/d/a.txt\n/d/sub\n");

    let (_, tight) = fixture(Limits::builder().max_find_results(2).build()).await;
    assert_eq!(tight.exec("mkdir -p -- /d/sub").await.status, 0);
    assert_eq!(tight.exec("echo x > /d/a.txt").await.status, 0);
    let over = tight.exec("find /d -type f").await;
    assert_ne!(over.status, 0, "the search root counts toward the limit");
    assert_eq!(stderr_error(&over).code, ErrorCode::QuotaExceeded);

    // 行数守恒：渲染行数 == 条目数，任何名字都不能多造出一行。
    for (source, expected_lines) in [
        ("ls -l -- /d", 2), // a.txt + sub
        ("find /d -type f", 2),
        ("tree -- /d", 4), // 根行 + a.txt + sub + sub/b.txt
        ("log --last 3", 3),
    ] {
        let execution = shell.exec(source).await;
        assert_eq!(execution.status, 0, "{source}: {}", execution.stderr);
        let lines = execution
            .stdout
            .split_inclusive(|byte| *byte == b'\n')
            .count();
        assert_eq!(lines, expected_lines, "line count for `{source}`");
    }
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
        ("help missing-command", ErrorCode::Unsupported),
        // INV-3：退化参数在边界拒绝，不静默接受。
        ("head -n 0 -- /notes/a.txt", ErrorCode::InvalidInput),
        ("tail -n 0 -- /notes/a.txt", ErrorCode::InvalidInput),
        ("grep '' /notes", ErrorCode::InvalidInput),
        ("echo text | grep ''", ErrorCode::InvalidInput),
        // INV-1：控制字符在路径边界被拒绝，而非转义后放行。
        ("cat -- '/a\nb'", ErrorCode::InvalidPath),
        ("mkdir -- '/a\tb'", ErrorCode::InvalidPath),
    ];
    for (source, expected) in cases {
        let execution = shell.exec(source).await;
        assert!(execution.stdout.is_empty(), "source: {source}");
        assert_eq!(stderr_error(&execution).code, expected, "source: {source}");
    }

    for command in shell.commands() {
        let source = format!("{command} --catalog-unknown-option");
        let execution = shell.exec(&source).await;
        assert!(execution.stdout.is_empty(), "source: {source}");
        assert_eq!(
            stderr_error(&execution).code,
            ErrorCode::InvalidInput,
            "every handler must reject an undeclared option: {source}"
        );
        let expected_constraint = format!("{command}_arguments");
        assert_eq!(
            stderr_error(&execution).constraint.as_deref(),
            Some(expected_constraint.as_str()),
            "undeclared-option constraint must identify its command: {source}"
        );
    }
}

#[tokio::test]
async fn output_and_append_limits_fail_without_partial_file_writes() {
    let (filesystem, shell) = fixture(Limits::builder().max_output_bytes(5).build()).await;
    let exact = shell.exec("echo 1234").await;
    assert_eq!(&exact.stdout[..], b"1234\n");

    for source in [
        "echo 12345",
        "echo aa; echo bb",
        "echo 12345 > /too-big",
        "help --json grep",
    ] {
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

    // INV-2：超过 max_grep_results 必须结构化失败，而非交出截断结果。
    // 此断言此前固化的是相反行为（status 0 + 只输出第一个命中），
    // 那正是 agent 得出「全部匹配就这些」假结论的成因。
    let (_, shell) = fixture(Limits::builder().max_grep_results(1).build()).await;
    let bounded_grep = shell.exec("echo 'hit\nhit' | grep hit").await;
    assert_ne!(bounded_grep.status, 0, "truncation must not report success");
    assert!(
        bounded_grep.stdout.is_empty(),
        "no partial results may be emitted on overflow"
    );
    let bounded_error = stderr_error(&bounded_grep);
    assert_eq!(bounded_error.code, ErrorCode::QuotaExceeded);
    assert_eq!(
        bounded_error.constraint.as_deref(),
        Some("max_grep_results")
    );

    // 恰好命中上限仍是成功路径——溢出探测不得把边界值误判为超限。
    let at_limit = shell.exec("echo 'hit\nmiss' | grep hit").await;
    assert_eq!(at_limit.status, 0);
    assert_eq!(&at_limit.stdout[..], b"hit\n");
}
