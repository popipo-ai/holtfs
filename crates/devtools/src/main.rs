//! Repository-only deterministic generators.

#![forbid(unsafe_code)]

use std::{
    env,
    fmt::{self, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use holtfs_shell::{
    CommandCatalog, CommandCategory, CommandSpec, MutationBehavior, builtin_command_catalog,
};

const DOC_BEGIN: &str = "<!-- BEGIN GENERATED: holtfs-command-catalog -->";
const DOC_END: &str = "<!-- END GENERATED: holtfs-command-catalog -->";

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let subject = args.next().unwrap_or_default();
    let action = args.next().unwrap_or_default();
    if args.next().is_some() || subject != "command-catalog" {
        bail!("usage: holtfs-devtools command-catalog <generate|check>");
    }
    let root = workspace_root()?;
    let catalog = builtin_command_catalog().context("construct built-in command catalog")?;
    match action.as_str() {
        "generate" => generate(&root, &catalog).await,
        "check" => check(&root, &catalog).await,
        _ => bail!("usage: holtfs-devtools command-catalog <generate|check>"),
    }
}

fn workspace_root() -> Result<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|crates| crates.parent())
        .map(PathBuf::from)
        .context("devtools manifest is not under <workspace>/crates/devtools")
}

async fn generate(root: &Path, catalog: &CommandCatalog) -> Result<()> {
    let docs_path = root.join("skills/holtfs/commands.md");
    let existing = tokio::fs::read_to_string(&docs_path)
        .await
        .with_context(|| format!("read {}", docs_path.display()))?;
    let docs = replace_generated_region(&existing, &render_reference(catalog)?)?;
    let fixture = format!("{}\n", catalog.canonical_json()?);

    tokio::fs::write(&docs_path, docs)
        .await
        .with_context(|| format!("write {}", docs_path.display()))?;
    let fixture_path = root.join("sdk-contract/command-catalog-v1.json");
    tokio::fs::write(&fixture_path, fixture)
        .await
        .with_context(|| format!("write {}", fixture_path.display()))?;
    Ok(())
}

async fn check(root: &Path, catalog: &CommandCatalog) -> Result<()> {
    let docs_path = root.join("skills/holtfs/commands.md");
    let existing = tokio::fs::read_to_string(&docs_path)
        .await
        .with_context(|| format!("read {}", docs_path.display()))?;
    let expected_docs = replace_generated_region(&existing, &render_reference(catalog)?)?;
    if existing != expected_docs {
        bail!(
            "{} is stale; run `make command-catalog-generate`",
            docs_path.display()
        );
    }

    let fixture_path = root.join("sdk-contract/command-catalog-v1.json");
    let fixture = tokio::fs::read_to_string(&fixture_path)
        .await
        .with_context(|| format!("read {}", fixture_path.display()))?;
    let expected_fixture = format!("{}\n", catalog.canonical_json()?);
    if fixture != expected_fixture {
        bail!(
            "{} is stale; run `make command-catalog-generate`",
            fixture_path.display()
        );
    }
    Ok(())
}

fn replace_generated_region(document: &str, generated: &str) -> Result<String> {
    let begin = document
        .find(DOC_BEGIN)
        .context("commands.md is missing the generated-region start marker")?;
    let after_begin = begin + DOC_BEGIN.len();
    let relative_end = document
        .get(after_begin..)
        .and_then(|tail| tail.find(DOC_END))
        .context("commands.md is missing the generated-region end marker")?;
    let end = after_begin + relative_end;
    let prefix = document
        .get(..after_begin)
        .context("commands.md start marker boundary is invalid")?;
    let suffix = document
        .get(end..)
        .context("commands.md end marker boundary is invalid")?;
    Ok(format!("{prefix}\n\n{generated}\n{suffix}"))
}

fn render_reference(catalog: &CommandCatalog) -> Result<String, fmt::Error> {
    let mut output = format!(
        "Catalog: `{}` · surface `{}` · schema {} · fingerprint `{}`\n\n",
        catalog.surface_id, catalog.surface_version, catalog.schema_version, catalog.fingerprint
    );
    output.push_str("## Supported grammar\n\n");
    write!(
        output,
        "- Quoting: {}.\n- Composition: {}.\n- Option terminator: `{}`.\n- Unsupported syntax \
         fails with `{}`.\n- Bounded by: {}.\n",
        inline_codes(catalog.grammar.quoting),
        inline_codes(catalog.grammar.composition),
        catalog.grammar.option_terminator,
        catalog.grammar.unsupported_error_code,
        inline_codes(catalog.grammar.limits),
    )?;
    for redirect in catalog.grammar.redirections {
        writeln!(
            output,
            "- `{}` is accepted only for {} and performs `{}`.",
            redirect.operator,
            inline_codes(redirect.commands),
            redirect.effect
        )?;
    }

    output.push_str("\n## Commands\n");
    for category in [
        CommandCategory::Browse,
        CommandCategory::Read,
        CommandCategory::Search,
        CommandCategory::Write,
        CommandCategory::History,
        CommandCategory::Discovery,
    ] {
        write!(output, "\n### {}\n", category.title())?;
        for command in catalog
            .commands
            .iter()
            .filter(|command| command.category == category)
        {
            render_command(&mut output, command)?;
        }
    }
    Ok(output.trim_end().to_string())
}

fn render_command(output: &mut String, command: &CommandSpec) -> Result<(), fmt::Error> {
    write!(
        output,
        "\n#### `{}`\n\n```sh\n{}\n```\n\n{}\n\n",
        command.name, command.usage, command.summary
    )?;
    write!(
        output,
        "- stdin: `{}`\n- stdout: `{}`\n- mutation: `{}`",
        command.stdin.as_str(),
        command.stdout.as_str(),
        command.mutation.behavior.as_str()
    )?;
    if command.mutation.behavior == MutationBehavior::SyntaxDependent {
        write!(output, " ({})", inline_codes(command.mutation.forms))?;
    }
    output.push('\n');
    if !command.runtime_requirements.is_empty() {
        writeln!(
            output,
            "- runtime requirements: {}",
            inline_codes(command.runtime_requirements)
        )?;
    }
    if !command.options.is_empty() {
        output.push_str("\n| Option | Value | Meaning |\n|---|---|---|\n");
        for option in command.options {
            writeln!(
                output,
                "| {} | {} | {} |",
                inline_codes(option.forms),
                option.value_name.map_or("—".to_string(), inline_code),
                escape_table(option.description)
            )?;
        }
    }
    output.push_str("\nExit statuses: ");
    output.push_str(
        &command
            .statuses
            .iter()
            .map(|status| format!("`{}` {}", status.status, status.meaning))
            .collect::<Vec<_>>()
            .join("; "),
    );
    output.push_str(".\n\nExamples:\n");
    for example in command.examples {
        output.push_str("\n```sh\n");
        output.push_str(example.source);
        output.push_str("\n```\n\n");
        output.push_str(example.description);
        output.push_str(".\n");
    }
    Ok(())
}

fn inline_codes(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| inline_code(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn inline_code(value: &str) -> String {
    format!("`{}`", value.replace('`', "\\`"))
}

fn escape_table(value: &str) -> String {
    value.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_is_idempotent() -> Result<()> {
        let document = format!("before\n{DOC_BEGIN}\nold\n{DOC_END}\nafter\n");
        let first = replace_generated_region(&document, "new")?;
        let second = replace_generated_region(&first, "new")?;
        assert_eq!(first, second);
        Ok(())
    }

    #[test]
    fn rendered_reference_contains_every_command() -> Result<()> {
        let catalog = builtin_command_catalog()?;
        let rendered = render_reference(&catalog)?;
        for command in catalog.commands {
            assert!(rendered.contains(&format!("#### `{}`", command.name)));
        }
        Ok(())
    }
}
