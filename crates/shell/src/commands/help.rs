//! Side-effect-free human and machine discovery for the registered command surface.

use async_trait::async_trait;
use holtfs_core::{ErrorCode, FsError};

use super::{SUCCESS, args::unknown_option};
use crate::{
    CommandCatalog, CommandCategory, CommandSpec, ExampleSpec, MutationBehavior, MutationSpec,
    OutputKind, StdinBehavior,
    output::BoundedOutput,
    registry::{CommandContext, CommandHandler, CommandOutput},
};

const HELP_SPEC: CommandSpec = CommandSpec {
    name: "help",
    usage: "help [--json] [command]",
    summary: "describe the registered Rust L2 command surface",
    category: CommandCategory::Discovery,
    stdin: StdinBehavior::Ignored,
    stdout: OutputKind::Utf8Text,
    mutation: MutationSpec::NEVER,
    options: &[crate::OptionSpec {
        forms: &["--json"],
        value_name: None,
        description: "emit canonical machine-readable JSON",
    }],
    statuses: &[SUCCESS],
    runtime_requirements: &[],
    examples: &[
        ExampleSpec {
            source: "help",
            description: "list commands for a human reader",
        },
        ExampleSpec {
            source: "help --json grep",
            description: "inspect one command as JSON",
        },
    ],
};

/// Registered discovery command. It receives a read-only catalog view and never dispatches.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Help;

#[async_trait]
impl CommandHandler for Help {
    fn spec(&self) -> &'static CommandSpec {
        &HELP_SPEC
    }

    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
        let args = HelpArgs::parse(context.args)?;
        let rendered = if args.json {
            args.command.map_or_else(
                || context.catalog.canonical_json().map_err(FsError::from),
                |name| {
                    let command = find_command(context.catalog, name)?;
                    context.catalog.command_json(command).map_err(FsError::from)
                },
            )?
        } else {
            args.command.map_or_else(
                || Ok(render_catalog(context.catalog)),
                |name| find_command(context.catalog, name).map(render_command),
            )?
        };
        let mut output = BoundedOutput::new(context.output_limit);
        output.push_str(&rendered)?;
        output.push_str("\n")?;
        Ok(CommandOutput::success(output.finish()))
    }
}

#[derive(Debug)]
struct HelpArgs<'a> {
    json: bool,
    command: Option<&'a str>,
}

impl<'a> HelpArgs<'a> {
    fn parse(args: &'a [String]) -> Result<Self, FsError> {
        let mut json = false;
        let mut command = None;
        let mut options = true;
        for argument in args {
            if options && argument == "--" {
                options = false;
            } else if options && argument == "--json" {
                if json {
                    return Err(help_argument_error("help accepts --json at most once"));
                }
                json = true;
            } else if options && argument.starts_with('-') {
                return Err(unknown_option("help", argument));
            } else if command.is_some() {
                return Err(help_argument_error("help accepts at most one command name"));
            } else {
                command = Some(argument.as_str());
            }
        }
        Ok(Self { json, command })
    }
}

fn find_command<'a>(catalog: &'a CommandCatalog, name: &str) -> Result<&'a CommandSpec, FsError> {
    catalog.command(name).ok_or_else(|| {
        FsError::new(
            ErrorCode::Unsupported,
            format!("unknown shell command: {name}"),
        )
        .with_hint("run `help --json` to inspect the registered Rust L2 commands")
        .with_constraint("help_command")
    })
}

fn help_argument_error(message: &str) -> FsError {
    FsError::new(ErrorCode::InvalidInput, message).with_constraint("help_arguments")
}

fn render_catalog(catalog: &CommandCatalog) -> String {
    let mut rendered = format!(
        "HoltFS restricted shell ({}, surface {})\nUsage: help [--json] [command]\n",
        catalog.surface_id, catalog.surface_version
    );
    for category in [
        CommandCategory::Browse,
        CommandCategory::Read,
        CommandCategory::Search,
        CommandCategory::Write,
        CommandCategory::History,
        CommandCategory::Discovery,
    ] {
        rendered.push('\n');
        rendered.push_str(category.title());
        rendered.push_str(":\n");
        for command in catalog
            .commands
            .iter()
            .filter(|command| command.category == category)
        {
            rendered.push_str("  ");
            rendered.push_str(command.usage);
            rendered.push_str("\n      ");
            rendered.push_str(command.summary);
            rendered.push('\n');
        }
    }
    rendered.push_str(
        "\nUse `help <command>` for details or `help --json` for the stable machine contract.",
    );
    rendered
}

fn render_command(command: &CommandSpec) -> String {
    let mut rendered = format!(
        "{}\n\n{}\ncategory: {}\nstdin: {}\nstdout: {}\nmutation: {}",
        command.usage,
        command.summary,
        command.category.title().to_ascii_lowercase(),
        stdin_label(command.stdin),
        output_label(command.stdout),
        mutation_label(command.mutation.behavior),
    );
    if !command.mutation.forms.is_empty() {
        rendered.push_str(" (");
        rendered.push_str(&command.mutation.forms.join(", "));
        rendered.push(')');
    }
    if !command.options.is_empty() {
        rendered.push_str("\n\nOptions:\n");
        for option in command.options {
            rendered.push_str("  ");
            rendered.push_str(&option.forms.join(", "));
            if let Some(value_name) = option.value_name {
                rendered.push(' ');
                rendered.push_str(value_name);
            }
            rendered.push_str("\n      ");
            rendered.push_str(option.description);
            rendered.push('\n');
        }
        rendered.pop();
    }
    rendered.push_str("\n\nExit statuses:\n");
    for status in command.statuses {
        rendered.push_str("  ");
        rendered.push_str(&status.status.to_string());
        rendered.push_str("  ");
        rendered.push_str(status.meaning);
        rendered.push('\n');
    }
    if !command.runtime_requirements.is_empty() {
        rendered.push_str("\nRuntime requirements: ");
        rendered.push_str(&command.runtime_requirements.join(", "));
        rendered.push('\n');
    }
    rendered.push_str("\nExamples:\n");
    for example in command.examples {
        rendered.push_str("  ");
        rendered.push_str(example.source);
        rendered.push_str("\n      ");
        rendered.push_str(example.description);
        rendered.push('\n');
    }
    rendered.pop();
    rendered
}

const fn stdin_label(behavior: StdinBehavior) -> &'static str {
    match behavior {
        StdinBehavior::Ignored => "ignored",
        StdinBehavior::FallbackWhenPathAbsent => "used when no path is supplied",
    }
}

const fn output_label(kind: OutputKind) -> &'static str {
    match kind {
        OutputKind::Bytes => "bytes",
        OutputKind::Utf8Text => "UTF-8 text",
    }
}

const fn mutation_label(behavior: MutationBehavior) -> &'static str {
    match behavior {
        MutationBehavior::Never => "never",
        MutationBehavior::Always => "always",
        MutationBehavior::SyntaxDependent => "syntax-dependent",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_args_are_strict() {
        let args = ["--json".to_string(), "grep".to_string()];
        let parsed = HelpArgs::parse(&args).expect("valid help arguments");
        assert!(parsed.json);
        assert_eq!(parsed.command, Some("grep"));

        let duplicate = ["--json".to_string(), "--json".to_string()];
        assert!(HelpArgs::parse(&duplicate).is_err());
        let unknown = ["--yaml".to_string()];
        assert!(HelpArgs::parse(&unknown).is_err());
    }

    #[test]
    fn human_rendering_contains_every_registered_command() -> Result<(), crate::CatalogError> {
        let catalog = crate::builtin_command_catalog()?;
        let rendered = render_catalog(&catalog);
        for command in &catalog.commands {
            assert!(rendered.contains(command.usage));
        }
        assert_eq!(
            rendered,
            include_str!("fixtures/help.txt").trim_end_matches('\n')
        );
        Ok(())
    }

    #[test]
    fn single_command_human_rendering_is_stable() -> Result<(), Box<dyn std::error::Error>> {
        let catalog = crate::builtin_command_catalog()?;
        let command = catalog.command("grep").ok_or("grep is not registered")?;
        assert_eq!(
            render_command(command),
            include_str!("fixtures/help-grep.txt").trim_end_matches('\n')
        );
        Ok(())
    }
}
