//! Shared strict argument-boundary helpers.

use holtfs_core::{ErrorCode, FsError, WorkspacePath};

pub(super) fn literal_positionals<'a>(
    command: &'static str,
    args: &'a [String],
) -> Result<Vec<&'a str>, FsError> {
    let mut positionals = Vec::new();
    let mut options = true;
    for argument in args {
        if options && argument == "--" {
            options = false;
        } else if options && argument.starts_with('-') {
            return Err(unknown_option(command, argument));
        } else {
            positionals.push(argument.as_str());
        }
    }
    Ok(positionals)
}

pub(super) fn paths(command: &'static str, args: &[String]) -> Result<Vec<WorkspacePath>, FsError> {
    literal_positionals(command, args)?
        .into_iter()
        .map(WorkspacePath::new)
        .collect()
}

pub(super) fn one_path(command: &'static str, args: &[String]) -> Result<WorkspacePath, FsError> {
    let parsed = paths(command, args)?;
    let [path] = parsed.as_slice() else {
        return Err(argument_error(
            command,
            format!("{command} requires exactly one workspace path"),
        ));
    };
    Ok(path.clone())
}

pub(super) fn parse_u64(
    command: &'static str,
    option: &'static str,
    value: &str,
) -> Result<u64, FsError> {
    value.parse().map_err(|_| {
        argument_error(
            command,
            format!("{command} {option} requires a non-negative integer"),
        )
    })
}

pub(super) fn argument_error(command: &'static str, message: impl Into<String>) -> FsError {
    FsError::new(ErrorCode::InvalidInput, message).with_constraint(format!("{command}_arguments"))
}

pub(super) fn unknown_option(command: &'static str, option: &str) -> FsError {
    argument_error(command, format!("unknown {command} option: {option}"))
        .with_hint("use `--` before a literal value that begins with `-`")
}
