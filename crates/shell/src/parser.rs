//! Exhaustive lowering from `brush-parser` AST into the restricted shell IR.

use std::io::Cursor;

use brush_parser::{
    Parser, ParserOptions,
    ast::{
        AndOr, Command, CommandPrefixOrSuffixItem, IoFileRedirectKind, IoFileRedirectTarget,
        IoRedirect, SeparatorOperator, SimpleCommand, Word,
    },
    word::{self, BraceExpressionOrText, WordPiece, WordPieceWithSource},
};
use holtfs_core::{ErrorCode, FsError, Limits, WorkspacePath};

use crate::syntax::{
    Chain, ConditionalPipeline, Invocation, OutputMode, OutputRedirect, Pipeline, Program,
};

/// Parse one shell source and lower only HoltFS's documented literal subset.
///
/// The complete source is validated before this function returns, so the executor never observes
/// a partially accepted program.
///
/// # Errors
///
/// Returns structured `invalid_input`, `unsupported_syntax`, path, or quota errors. Parser details
/// and source contents are intentionally omitted from errors.
pub fn parse(source: &str, limits: &Limits) -> Result<Program, FsError> {
    limits.validate()?;
    validate_source(source, limits)?;

    let options = ParserOptions::default();
    let mut parser = Parser::new(Cursor::new(source.as_bytes()), &options);
    let ast = parser.parse_program().map_err(|_| invalid_syntax())?;
    let mut chains = Vec::new();
    let mut command_count = 0_u64;

    for complete_command in ast.complete_commands {
        for item in complete_command.0 {
            match item.1 {
                SeparatorOperator::Sequence => {}
                SeparatorOperator::Async => {
                    return Err(unsupported(
                        "background execution is not supported",
                        "remove `&` and run the command synchronously",
                    ));
                }
            }

            let first = lower_pipeline(item.0.first, limits, &mut command_count, &options)?;
            let mut additional = Vec::with_capacity(item.0.additional.len());
            for conditional in item.0.additional {
                additional.push(match conditional {
                    AndOr::And(pipeline) => ConditionalPipeline::And(lower_pipeline(
                        pipeline,
                        limits,
                        &mut command_count,
                        &options,
                    )?),
                    AndOr::Or(pipeline) => ConditionalPipeline::Or(lower_pipeline(
                        pipeline,
                        limits,
                        &mut command_count,
                        &options,
                    )?),
                });
            }
            chains.push(Chain { first, additional });
        }
    }

    if chains.is_empty() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "shell source must contain at least one command",
        )
        .with_constraint("shell_source"));
    }

    Ok(Program::new(chains))
}

fn validate_source(source: &str, limits: &Limits) -> Result<(), FsError> {
    let source_bytes = u64::try_from(source.len()).map_err(|_| source_quota_error())?;
    if source_bytes > limits.max_source_bytes {
        return Err(source_quota_error());
    }
    if source.contains('\0') {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "shell source must not contain NUL bytes",
        )
        .with_constraint("shell_source"));
    }
    Ok(())
}

fn lower_pipeline(
    pipeline: brush_parser::ast::Pipeline,
    limits: &Limits,
    command_count: &mut u64,
    options: &ParserOptions,
) -> Result<Pipeline, FsError> {
    match pipeline.timed {
        None => {}
        Some(_) => {
            return Err(unsupported(
                "timed pipelines are not supported",
                "remove the `time` prefix",
            ));
        }
    }
    if pipeline.bang {
        return Err(unsupported(
            "pipeline status negation is not supported",
            "use `&&` or `||` to express status-dependent execution",
        ));
    }

    let stage_count = u64::try_from(pipeline.seq.len()).map_err(|_| pipe_quota_error())?;
    if stage_count > limits.max_pipe_stages {
        return Err(pipe_quota_error());
    }
    *command_count = command_count
        .checked_add(stage_count)
        .ok_or_else(command_quota_error)?;
    if *command_count > limits.max_command_count {
        return Err(command_quota_error());
    }

    let mut stages = Vec::with_capacity(pipeline.seq.len());
    for command in pipeline.seq {
        stages.push(match command {
            Command::Simple(simple) => lower_simple(simple, options)?,
            Command::Compound(_, _) => {
                return Err(unsupported(
                    "compound commands are not supported",
                    "use simple registered commands joined by `;`, `&&`, `||`, or `|`",
                ));
            }
            Command::Function(_) => {
                return Err(unsupported(
                    "shell function definitions are not supported",
                    "invoke registered commands directly",
                ));
            }
            Command::ExtendedTest(_, _) => {
                return Err(unsupported(
                    "extended test commands are not supported",
                    "use command exit statuses with `&&` or `||`",
                ));
            }
        });
    }

    if stages.is_empty() {
        return Err(invalid_syntax());
    }
    Ok(Pipeline { stages })
}

fn lower_simple(command: SimpleCommand, options: &ParserOptions) -> Result<Invocation, FsError> {
    let mut argv = Vec::new();
    let mut output = None;

    if let Some(prefix) = command.prefix {
        lower_items(prefix.0, &mut argv, &mut output, options)?;
    }
    if let Some(word) = command.word_or_name {
        argv.push(lower_word(&word, options)?);
    }
    if let Some(suffix) = command.suffix {
        lower_items(suffix.0, &mut argv, &mut output, options)?;
    }

    let Some(command_name) = argv.first() else {
        return Err(unsupported(
            "commands without a literal command name are not supported",
            "start the command with one of the registered command names",
        ));
    };
    if command_name.is_empty() {
        return Err(FsError::new(
            ErrorCode::InvalidInput,
            "shell command name must not be empty",
        )
        .with_constraint("shell_source"));
    }
    if output.is_some() && command_name != "echo" {
        return Err(unsupported(
            "output redirection is supported only for `echo`",
            "use `echo ... > /absolute/path` or a dedicated write operation",
        ));
    }

    Ok(Invocation { argv, output })
}

fn lower_items(
    items: Vec<CommandPrefixOrSuffixItem>,
    argv: &mut Vec<String>,
    output: &mut Option<OutputRedirect>,
    options: &ParserOptions,
) -> Result<(), FsError> {
    for item in items {
        match item {
            CommandPrefixOrSuffixItem::Word(word) => argv.push(lower_word(&word, options)?),
            CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                if output.is_some() {
                    return Err(unsupported(
                        "multiple output redirections are not supported",
                        "use exactly one `>` or `>>` target",
                    ));
                }
                *output = Some(lower_redirect(redirect, options)?);
            }
            CommandPrefixOrSuffixItem::AssignmentWord(_, _) => {
                return Err(unsupported(
                    "variable assignments are not supported",
                    "pass literal values as command arguments",
                ));
            }
            CommandPrefixOrSuffixItem::ProcessSubstitution(_, _) => {
                return Err(unsupported(
                    "process substitution is not supported",
                    "use a bounded pipeline between registered commands",
                ));
            }
        }
    }
    Ok(())
}

fn lower_redirect(
    redirect: IoRedirect,
    options: &ParserOptions,
) -> Result<OutputRedirect, FsError> {
    match redirect {
        IoRedirect::File(descriptor, kind, target) => {
            if descriptor.is_some() {
                return Err(unsupported(
                    "file-descriptor redirection is not supported",
                    "omit the descriptor and use one stdout `>` or `>>` redirect",
                ));
            }
            let mode = match kind {
                IoFileRedirectKind::Write => OutputMode::Write,
                IoFileRedirectKind::Append => OutputMode::Append,
                IoFileRedirectKind::Read => {
                    return Err(unsupported(
                        "stdin redirection is not supported",
                        "pass a workspace path argument or use a bounded pipeline",
                    ));
                }
                IoFileRedirectKind::ReadAndWrite => {
                    return Err(unsupported(
                        "read-write redirection is not supported",
                        "HoltFS writes replace or append complete files",
                    ));
                }
                IoFileRedirectKind::Clobber => {
                    return Err(unsupported(
                        "clobber redirection is not supported",
                        "use the ordinary `>` whole-file redirect",
                    ));
                }
                IoFileRedirectKind::DuplicateInput | IoFileRedirectKind::DuplicateOutput => {
                    return Err(unsupported(
                        "file-descriptor duplication is not supported",
                        "use stdout pipelines or one workspace file redirect",
                    ));
                }
            };
            let word = match target {
                IoFileRedirectTarget::Filename(word) => word,
                IoFileRedirectTarget::Fd(_) | IoFileRedirectTarget::Duplicate(_) => {
                    return Err(unsupported(
                        "file-descriptor targets are not supported",
                        "redirect to one absolute workspace path",
                    ));
                }
                IoFileRedirectTarget::ProcessSubstitution(_, _) => {
                    return Err(unsupported(
                        "process substitution targets are not supported",
                        "redirect to one absolute workspace path",
                    ));
                }
            };
            let literal_target = lower_word(&word, options)?;
            let target = WorkspacePath::new(&literal_target)?;
            Ok(OutputRedirect { mode, target })
        }
        IoRedirect::HereDocument(_, _) => Err(unsupported(
            "here-documents are not supported",
            "pass literal text to `echo` or use a semantic write operation",
        )),
        IoRedirect::HereString(_, _) => Err(unsupported(
            "here-strings are not supported",
            "pass literal text as a command argument",
        )),
        IoRedirect::OutputAndError(_, _) => Err(unsupported(
            "combined stdout and stderr redirection is not supported",
            "structured errors remain on stderr; redirect only stdout from `echo`",
        )),
    }
}

fn lower_word(word: &Word, options: &ParserOptions) -> Result<String, FsError> {
    if brace_expands(&word.value, options)? {
        return Err(unsupported(
            "brace expansion is not supported",
            "pass each desired literal argument explicitly",
        ));
    }
    let pieces = word::parse(&word.value, options).map_err(|_| invalid_syntax())?;
    let mut literal = String::new();
    lower_word_pieces(&pieces, &mut literal)?;
    Ok(literal)
}

fn brace_expands(word: &str, options: &ParserOptions) -> Result<bool, FsError> {
    let parsed = word::parse_brace_expansions(word, options).map_err(|_| invalid_syntax())?;
    Ok(parsed.is_some_and(|parts| {
        parts.iter().any(|part| match part {
            BraceExpressionOrText::Expr(_) => true,
            BraceExpressionOrText::Text(_) => false,
        })
    }))
}

fn lower_word_pieces(pieces: &[WordPieceWithSource], literal: &mut String) -> Result<(), FsError> {
    for piece in pieces {
        match &piece.piece {
            WordPiece::Text(text) | WordPiece::SingleQuotedText(text) => literal.push_str(text),
            WordPiece::DoubleQuotedSequence(inner) => lower_word_pieces(inner, literal)?,
            WordPiece::EscapeSequence(sequence) => {
                let Some(escaped) = sequence.strip_prefix('\\') else {
                    return Err(invalid_syntax());
                };
                literal.push_str(escaped);
            }
            WordPiece::AnsiCQuotedText(_) => {
                return Err(unsupported(
                    "ANSI-C quoted strings are not supported",
                    "use ordinary single or double quotes",
                ));
            }
            WordPiece::GettextDoubleQuotedSequence(_) => {
                return Err(unsupported(
                    "gettext quoted strings are not supported",
                    "use an ordinary double-quoted literal",
                ));
            }
            WordPiece::TildeExpansion(_) => {
                return Err(unsupported(
                    "tilde expansion is not supported",
                    "use an absolute workspace path beginning with `/`",
                ));
            }
            WordPiece::ParameterExpansion(_) => {
                return Err(unsupported(
                    "parameter expansion is not supported",
                    "pass the expanded value as a literal argument",
                ));
            }
            WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_) => {
                return Err(unsupported(
                    "command substitution is not supported",
                    "use a bounded pipeline between registered commands",
                ));
            }
            WordPiece::ArithmeticExpression(_) => {
                return Err(unsupported(
                    "arithmetic expansion is not supported",
                    "compute the value in the caller and pass it as a literal argument",
                ));
            }
        }
    }
    Ok(())
}

fn source_quota_error() -> FsError {
    FsError::new(
        ErrorCode::QuotaExceeded,
        "shell source exceeds the configured byte limit",
    )
    .with_constraint("max_source_bytes")
    .with_hint("submit a smaller source or split it into separate executions")
}

fn pipe_quota_error() -> FsError {
    FsError::new(
        ErrorCode::QuotaExceeded,
        "shell pipeline exceeds the configured stage limit",
    )
    .with_constraint("max_pipe_stages")
    .with_hint("split the pipeline into separate bounded executions")
}

fn command_quota_error() -> FsError {
    FsError::new(
        ErrorCode::QuotaExceeded,
        "shell source exceeds the configured command limit",
    )
    .with_constraint("max_command_count")
    .with_hint("split the source into separate executions")
}

fn unsupported(message: &'static str, hint: &'static str) -> FsError {
    FsError::new(ErrorCode::UnsupportedSyntax, message).with_hint(hint)
}

fn invalid_syntax() -> FsError {
    FsError::new(ErrorCode::InvalidInput, "shell source is not valid syntax")
        .with_constraint("shell_source")
        .with_hint("check quoting and separators, then use only the documented shell subset")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn defaults() -> Limits {
        Limits::default()
    }

    #[test]
    fn literals_quotes_escapes_and_unicode_lower_exactly() {
        let program = parse(
            "echo \"hello 世界\" 'single $raw' escaped\\ space \"\" plain{brace} 'x{a,b}' \
             \"y{c,d}\" escaped\\{e,f\\} hello\\\nworld",
            &defaults(),
        )
        .expect("supported literals");
        assert_eq!(program.chains.len(), 1);
        assert_eq!(program.chains[0].first.stages.len(), 1);
        assert_eq!(
            program.chains[0].first.stages[0].argv,
            [
                "echo",
                "hello 世界",
                "single $raw",
                "escaped space",
                "",
                "plain{brace}",
                "x{a,b}",
                "y{c,d}",
                "escaped{e,f}",
                "helloworld",
            ]
        );
    }

    #[test]
    fn sequences_conditionals_and_pipelines_lower_transparently() {
        let program = parse(
            "echo one; echo two && cat -- /a | grep x || echo no",
            &defaults(),
        )
        .expect("supported control operators");
        assert_eq!(program.chains.len(), 2);
        assert_eq!(program.chains[0].first.stages[0].argv, ["echo", "one"]);
        assert_eq!(program.chains[1].first.stages[0].argv, ["echo", "two"]);
        let [
            ConditionalPipeline::And(and_pipeline),
            ConditionalPipeline::Or(or_pipeline),
        ] = program.chains[1].additional.as_slice()
        else {
            panic!("expected one AND and one OR pipeline");
        };
        assert_eq!(and_pipeline.stages.len(), 2);
        assert_eq!(and_pipeline.stages[0].argv, ["cat", "--", "/a"]);
        assert_eq!(and_pipeline.stages[1].argv, ["grep", "x"]);
        assert_eq!(or_pipeline.stages[0].argv, ["echo", "no"]);
    }

    #[test]
    fn echo_redirects_lower_to_validated_workspace_paths() {
        for (source, mode) in [
            ("echo hello > /notes/out.txt", OutputMode::Write),
            ("echo hello >> '/notes/out file.txt'", OutputMode::Append),
        ] {
            let program = parse(source, &defaults()).expect("supported redirect");
            let invocation = &program.chains[0].first.stages[0];
            let redirect = invocation.output.as_ref().expect("redirect");
            assert_eq!(redirect.mode, mode);
            assert!(redirect.target.as_str().starts_with("/notes/out"));
        }

        let error = parse("echo hello > relative", &defaults())
            .expect_err("redirect target must be absolute");
        assert_eq!(error.code, ErrorCode::InvalidPath);
    }

    #[test]
    fn unsupported_ast_surface_is_rejected_with_actionable_errors() {
        let corpus = [
            "echo hi &",
            "! echo hi",
            "time echo hi",
            "time -p echo hi",
            "(echo hi)",
            "{ echo hi; }",
            "if echo x; then echo y; fi",
            "for x in a; do echo x; done",
            "while echo x; do echo y; done",
            "until echo x; do echo y; done",
            "case x in x) echo y;; esac",
            "((1 + 1))",
            "for ((i=0; i<1; i++)); do echo x; done",
            "f() { echo hi; }",
            "[[ -n x ]]",
            "A=1 echo hi",
            "A=1",
            "echo <(cat /x)",
            "echo >(cat /x)",
            "echo $HOME",
            "echo ${HOME}",
            "echo $(cat /x)",
            "echo `cat /x`",
            "echo $((1 + 1))",
            "echo ~",
            "echo {a,b}",
            "echo {1..3}",
            "echo $'ansi'",
            "echo $\"gettext\"",
            "cat < /x",
            "echo hi 1> /x",
            "echo hi 2> /x",
            "echo hi <> /x",
            "echo hi >| /x",
            "echo hi 2>&1",
            "cat 0<&1",
            "echo hi <<< x",
            "cat <<EOF\nx\nEOF\n",
            "echo hi &> /x",
            "cat hi > /x",
            "echo hi > /x > /y",
            "echo hi > >(cat)",
        ];

        assert!(corpus.len() >= 37);
        for source in corpus {
            let Err(error) = parse(source, &defaults()) else {
                panic!("{source:?} unexpectedly succeeded");
            };
            assert_eq!(
                error.code,
                ErrorCode::UnsupportedSyntax,
                "source: {source:?}, error: {error:?}"
            );
            assert!(error.hint.is_some(), "source: {source:?}");
        }
    }

    #[test]
    fn malformed_empty_nul_and_source_quota_are_structured() {
        for source in [
            "",
            "  \n",
            "''",
            "echo 'unterminated",
            "echo \"unterminated",
        ] {
            let error = parse(source, &defaults()).expect_err("invalid source must fail");
            assert_eq!(error.code, ErrorCode::InvalidInput, "source: {source:?}");
            assert_eq!(error.constraint.as_deref(), Some("shell_source"));
        }

        let nul = parse("echo before\0after", &defaults()).expect_err("NUL must fail");
        assert_eq!(nul.code, ErrorCode::InvalidInput);
        assert_eq!(nul.constraint.as_deref(), Some("shell_source"));

        let source = "echo 世界";
        let exact = Limits::builder()
            .max_source_bytes(u64::try_from(source.len()).unwrap_or(u64::MAX))
            .build();
        parse(source, &exact).expect("source exactly at byte limit");
        let over = Limits::builder()
            .max_source_bytes(u64::try_from(source.len()).unwrap_or(u64::MAX) - 1)
            .build();
        let error = parse(source, &over).expect_err("source over byte limit");
        assert_eq!(error.code, ErrorCode::QuotaExceeded);
        assert_eq!(error.constraint.as_deref(), Some("max_source_bytes"));
    }

    #[test]
    fn command_and_pipeline_boundaries_accept_exactly_the_limit() {
        let exact = Limits::builder()
            .max_command_count(3)
            .max_pipe_stages(2)
            .build();
        parse("echo a | cat; echo b", &exact).expect("exact shape limits");

        let commands = Limits::builder().max_command_count(2).build();
        let error =
            parse("echo a; echo b; echo c", &commands).expect_err("command count over limit");
        assert_eq!(error.code, ErrorCode::QuotaExceeded);
        assert_eq!(error.constraint.as_deref(), Some("max_command_count"));

        let stages = Limits::builder().max_pipe_stages(1).build();
        let error = parse("echo a | cat", &stages).expect_err("pipeline over limit");
        assert_eq!(error.code, ErrorCode::QuotaExceeded);
        assert_eq!(error.constraint.as_deref(), Some("max_pipe_stages"));
    }

    proptest! {
        #[test]
        fn arbitrary_short_sources_never_panic(source in ".{0,128}") {
            let _ = parse(&source, &defaults());
        }
    }
}
