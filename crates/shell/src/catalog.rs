//! Versioned, deterministic description of the restricted Rust L2 command surface.

use std::collections::BTreeSet;

use holtfs_core::{ErrorCode, FsError};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// JSON shape version for the command catalog envelope.
pub const CATALOG_SCHEMA_VERSION: u16 = 1;
/// Stable identity of the Rust L2 implementation shared by every SDK `exec` surface.
pub const SURFACE_ID: &str = "holtfs.shell.rust-l2";
/// Semantic version of the command and grammar contract.
pub const SURFACE_VERSION: &str = "1.0";

const KNOWN_RUNTIME_REQUIREMENTS: &[&str] = &["storage.presign_get"];

/// Error raised while constructing or serializing the built-in command contract.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CatalogError {
    /// A command descriptor violates the catalog boundary.
    #[error("invalid command catalog entry `{command}`: {reason}")]
    InvalidSpec {
        /// Command associated with the invalid field.
        command: String,
        /// Stable, secret-free explanation of the contract violation.
        reason: String,
    },
    /// Two handlers attempted to register the same name.
    #[error("duplicate shell command registration: {name}")]
    DuplicateCommand {
        /// Duplicate command name.
        name: String,
    },
    /// The validated catalog could not be encoded as JSON.
    #[error("command catalog JSON encoding failed")]
    Serialization {
        /// JSON encoder failure.
        #[source]
        source: serde_json::Error,
    },
}

impl From<CatalogError> for FsError {
    fn from(_error: CatalogError) -> Self {
        Self::new(
            ErrorCode::Internal,
            "the built-in shell command catalog is invalid",
        )
        .with_hint("use a HoltFS build whose command-catalog checks passed")
        .with_constraint("command_catalog")
    }
}

/// High-level command grouping used only for discovery and rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CommandCategory {
    /// Tree browsing and metadata.
    Browse,
    /// Content reads and filters.
    Read,
    /// Recursive content/name search.
    Search,
    /// Restricted workspace mutation.
    Write,
    /// Audit and immutable revision history.
    History,
    /// Surface discovery.
    Discovery,
}

impl CommandCategory {
    /// Stable wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Read => "read",
            Self::Search => "search",
            Self::Write => "write",
            Self::History => "history",
            Self::Discovery => "discovery",
        }
    }

    /// Human-readable section title in stable display order.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Browse => "Browse",
            Self::Read => "Read",
            Self::Search => "Search",
            Self::Write => "Write",
            Self::History => "History",
            Self::Discovery => "Discovery",
        }
    }
}

/// How a handler treats bytes from the previous pipeline stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum StdinBehavior {
    /// Pipeline input is ignored by this command.
    Ignored,
    /// Pipeline input is consumed only when no path operand was supplied.
    FallbackWhenPathAbsent,
}

impl StdinBehavior {
    /// Stable wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::FallbackWhenPathAbsent => "fallback_when_path_absent",
        }
    }
}

/// Encoding class of stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    /// Arbitrary bytes; consumers must not assume UTF-8.
    Bytes,
    /// UTF-8 text.
    Utf8Text,
}

impl OutputKind {
    /// Stable wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bytes => "bytes",
            Self::Utf8Text => "utf8_text",
        }
    }
}

/// Whether command execution mutates the workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum MutationBehavior {
    /// No workspace mutation.
    Never,
    /// Every successful invocation mutates workspace state.
    Always,
    /// Only the forms listed in [`MutationSpec::forms`] mutate.
    SyntaxDependent,
}

impl MutationBehavior {
    /// Stable wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Always => "always",
            Self::SyntaxDependent => "syntax_dependent",
        }
    }
}

/// Workspace mutation declaration for one command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct MutationSpec {
    /// Mutation classification.
    pub behavior: MutationBehavior,
    /// Canonical mutating forms when behavior is syntax-dependent.
    pub forms: &'static [&'static str],
}

impl MutationSpec {
    /// A command that never mutates workspace state.
    pub const NEVER: Self = Self {
        behavior: MutationBehavior::Never,
        forms: &[],
    };

    /// A command that always mutates workspace state on success.
    pub const ALWAYS: Self = Self {
        behavior: MutationBehavior::Always,
        forms: &[],
    };

    /// A command whose listed syntactic forms mutate workspace state.
    #[must_use]
    pub const fn syntax_dependent(forms: &'static [&'static str]) -> Self {
        Self {
            behavior: MutationBehavior::SyntaxDependent,
            forms,
        }
    }
}

/// One accepted option spelling and its value contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct OptionSpec {
    /// Accepted spellings, for example `-n` and `--line-number`.
    pub forms: &'static [&'static str],
    /// Placeholder for a required following value; absent for boolean flags.
    pub value_name: Option<&'static str>,
    /// Concise behavior description.
    pub description: &'static str,
}

/// One meaningful process status produced without a structured error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ExitStatusSpec {
    /// Numeric status returned by the command.
    pub status: u8,
    /// Stable meaning of the status.
    pub meaning: &'static str,
}

/// One catalog example and its intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ExampleSpec {
    /// Complete shell source accepted by the restricted parser.
    pub source: &'static str,
    /// Concise description of the example.
    pub description: &'static str,
}

/// Discoverable contract attached to exactly one command handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CommandSpec {
    /// Registry key and invocation name.
    pub name: &'static str,
    /// Canonical one-line synopsis.
    pub usage: &'static str,
    /// One-sentence purpose.
    pub summary: &'static str,
    /// Display grouping; not an authorization boundary.
    pub category: CommandCategory,
    /// Pipeline input behavior.
    pub stdin: StdinBehavior,
    /// Stdout encoding class.
    pub stdout: OutputKind,
    /// Workspace mutation behavior.
    pub mutation: MutationSpec,
    /// Accepted options. `--` is declared by the grammar, not repeated here.
    pub options: &'static [OptionSpec],
    /// Meaningful non-error exit statuses, including success.
    pub statuses: &'static [ExitStatusSpec],
    /// Static capability labels that may be required at runtime.
    pub runtime_requirements: &'static [&'static str],
    /// Syntax examples checked against the parser.
    pub examples: &'static [ExampleSpec],
}

/// One supported output redirection form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RedirectionSpec {
    /// Redirection operator.
    pub operator: &'static str,
    /// Commands for which the operator is accepted.
    pub commands: &'static [&'static str],
    /// Resulting write behavior.
    pub effect: &'static str,
}

/// Static whitelist of the restricted shell grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ShellGrammarSpec {
    /// Supported quoting forms.
    pub quoting: &'static [&'static str],
    /// Supported composition operators.
    pub composition: &'static [&'static str],
    /// Supported output redirections.
    pub redirections: &'static [RedirectionSpec],
    /// Token that stops command option parsing.
    pub option_terminator: &'static str,
    /// Error code used for any syntax outside the whitelist.
    pub unsupported_error_code: &'static str,
    /// Configured limit names that bound parsing/execution.
    pub limits: &'static [&'static str],
}

const GRAMMAR: ShellGrammarSpec = ShellGrammarSpec {
    quoting: &["single_quotes", "double_quotes", "backslash_escape"],
    composition: &[";", "&&", "||", "|"],
    redirections: &[
        RedirectionSpec {
            operator: ">",
            commands: &["echo"],
            effect: "whole_file_overwrite",
        },
        RedirectionSpec {
            operator: ">>",
            commands: &["echo"],
            effect: "checked_append",
        },
    ],
    option_terminator: "--",
    unsupported_error_code: "unsupported_syntax",
    limits: &[
        "max_source_bytes",
        "max_command_count",
        "max_pipe_stages",
        "max_output_bytes",
    ],
};

/// Validated, deterministic catalog returned by Rust and every SDK wrapper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CommandCatalog {
    /// JSON envelope shape version.
    pub schema_version: u16,
    /// Shell implementation identity; never shared with just-bash.
    pub surface_id: &'static str,
    /// Semantic version of the command and grammar contract.
    pub surface_version: &'static str,
    /// Crate version that produced this catalog, for diagnostics only.
    pub implementation_version: &'static str,
    /// SHA-256 of the contract payload, excluding diagnostic implementation version.
    pub fingerprint: String,
    /// Supported grammar whitelist.
    pub grammar: ShellGrammarSpec,
    /// Commands in stable lexical order.
    pub commands: Vec<CommandSpec>,
}

#[derive(Serialize)]
struct FingerprintPayload<'a> {
    schema_version: u16,
    surface_id: &'static str,
    surface_version: &'static str,
    grammar: ShellGrammarSpec,
    commands: &'a [CommandSpec],
}

impl CommandCatalog {
    pub(crate) fn new(commands: Vec<CommandSpec>) -> Result<Self, CatalogError> {
        validate_grammar(&GRAMMAR)?;
        validate_commands(&commands)?;
        let payload = FingerprintPayload {
            schema_version: CATALOG_SCHEMA_VERSION,
            surface_id: SURFACE_ID,
            surface_version: SURFACE_VERSION,
            grammar: GRAMMAR,
            commands: &commands,
        };
        let encoded = serde_json::to_vec(&payload)
            .map_err(|source| CatalogError::Serialization { source })?;
        let fingerprint = format!("sha256:{:x}", Sha256::digest(encoded));
        Ok(Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            surface_id: SURFACE_ID,
            surface_version: SURFACE_VERSION,
            implementation_version: env!("CARGO_PKG_VERSION"),
            fingerprint,
            grammar: GRAMMAR,
            commands,
        })
    }

    /// Find one command descriptor by exact name.
    #[must_use]
    pub fn command(&self, name: &str) -> Option<&CommandSpec> {
        self.commands
            .binary_search_by_key(&name, |command| command.name)
            .ok()
            .and_then(|index| self.commands.get(index))
    }

    /// Encode the complete envelope as compact canonical JSON.
    pub fn canonical_json(&self) -> Result<String, CatalogError> {
        serde_json::to_string(self).map_err(|source| CatalogError::Serialization { source })
    }

    /// Encode one registered command descriptor as compact JSON.
    pub(crate) fn command_json(&self, command: &CommandSpec) -> Result<String, CatalogError> {
        if self.command(command.name) != Some(command) {
            return invalid_catalog(command.name, "command does not belong to this catalog");
        }
        serde_json::to_string(command).map_err(|source| CatalogError::Serialization { source })
    }
}

/// Construct the complete built-in catalog without opening a workspace or adapter.
pub fn builtin_command_catalog() -> Result<CommandCatalog, CatalogError> {
    crate::registry::CommandRegistry::builtins().map(|registry| registry.catalog().clone())
}

/// Encode the complete built-in catalog as compact canonical JSON.
pub fn builtin_command_catalog_json() -> Result<String, CatalogError> {
    builtin_command_catalog()?.canonical_json()
}

fn validate_commands(commands: &[CommandSpec]) -> Result<(), CatalogError> {
    let mut names = BTreeSet::new();
    for command in commands {
        validate_command(command)?;
        if !names.insert(command.name) {
            return Err(CatalogError::DuplicateCommand {
                name: command.name.to_string(),
            });
        }
    }
    for redirect in GRAMMAR.redirections {
        for command in redirect.commands {
            if !names.contains(command) {
                return invalid_catalog(
                    "<grammar>",
                    "redirection references an unregistered command",
                );
            }
        }
    }
    if !commands.iter().map(|command| command.name).is_sorted() {
        return invalid_catalog("<catalog>", "commands are not in lexical order");
    }
    Ok(())
}

pub(crate) fn validate_command(command: &CommandSpec) -> Result<(), CatalogError> {
    if !valid_command_name(command.name) {
        return invalid_catalog(command.name, "name must be lowercase ASCII kebab-case");
    }
    validate_text(command.name, "usage", command.usage)?;
    validate_text(command.name, "summary", command.summary)?;
    if !command.usage.starts_with(command.name) {
        return invalid_catalog(command.name, "usage must begin with the command name");
    }
    let mut option_forms = BTreeSet::new();
    for option in command.options {
        if option.forms.is_empty() {
            return invalid_catalog(command.name, "option must declare at least one spelling");
        }
        validate_text(command.name, "option description", option.description)?;
        if let Some(value_name) = option.value_name {
            validate_text(command.name, "option value name", value_name)?;
        }
        for form in option.forms {
            validate_text(command.name, "option spelling", form)?;
            if !form.starts_with('-') || *form == "--" || !option_forms.insert(*form) {
                return invalid_catalog(command.name, "option spelling is invalid or duplicated");
            }
        }
    }
    let mut statuses = BTreeSet::new();
    for status in command.statuses {
        validate_text(command.name, "exit status meaning", status.meaning)?;
        if !statuses.insert(status.status) {
            return invalid_catalog(command.name, "exit status is duplicated");
        }
    }
    if !statuses.contains(&0) {
        return invalid_catalog(command.name, "exit status 0 must be documented");
    }
    match command.mutation.behavior {
        MutationBehavior::SyntaxDependent if command.mutation.forms.is_empty() => {
            return invalid_catalog(command.name, "syntax-dependent mutation needs a form");
        }
        MutationBehavior::Never | MutationBehavior::Always
            if !command.mutation.forms.is_empty() =>
        {
            return invalid_catalog(command.name, "non-conditional mutation cannot list forms");
        }
        MutationBehavior::Never | MutationBehavior::Always | MutationBehavior::SyntaxDependent => {}
    }
    for form in command.mutation.forms {
        validate_text(command.name, "mutation form", form)?;
    }
    for requirement in command.runtime_requirements {
        if !KNOWN_RUNTIME_REQUIREMENTS.contains(requirement) {
            return invalid_catalog(command.name, "runtime requirement is not registered");
        }
    }
    if command.examples.is_empty() {
        return invalid_catalog(command.name, "at least one example is required");
    }
    for example in command.examples {
        validate_text(command.name, "example source", example.source)?;
        validate_text(command.name, "example description", example.description)?;
    }
    Ok(())
}

fn validate_grammar(grammar: &ShellGrammarSpec) -> Result<(), CatalogError> {
    for (field, values) in [
        ("quoting", grammar.quoting),
        ("composition", grammar.composition),
        ("limits", grammar.limits),
    ] {
        for value in values {
            validate_text("<grammar>", field, value)?;
        }
    }
    validate_text("<grammar>", "option terminator", grammar.option_terminator)?;
    validate_text(
        "<grammar>",
        "unsupported error code",
        grammar.unsupported_error_code,
    )?;
    let mut operators = BTreeSet::new();
    for redirect in grammar.redirections {
        validate_text("<grammar>", "redirection operator", redirect.operator)?;
        validate_text("<grammar>", "redirection effect", redirect.effect)?;
        if redirect.commands.is_empty() || !operators.insert(redirect.operator) {
            return invalid_catalog(
                "<grammar>",
                "redirection operator is duplicated or has no commands",
            );
        }
        for command in redirect.commands {
            validate_text("<grammar>", "redirection command", command)?;
        }
    }
    Ok(())
}

fn validate_text(command: &str, field: &str, value: &str) -> Result<(), CatalogError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return invalid_catalog(
            command,
            &format!("{field} is empty or contains control characters"),
        );
    }
    Ok(())
}

fn valid_command_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn invalid_catalog<T>(command: &str, reason: &str) -> Result<T, CatalogError> {
    Err(CatalogError::InvalidSpec {
        command: command.to_string(),
        reason: reason.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_excludes_the_implementation_version() -> Result<(), CatalogError> {
        let catalog = builtin_command_catalog()?;
        let payload = FingerprintPayload {
            schema_version: catalog.schema_version,
            surface_id: catalog.surface_id,
            surface_version: catalog.surface_version,
            grammar: catalog.grammar,
            commands: &catalog.commands,
        };
        let encoded = serde_json::to_vec(&payload)
            .map_err(|source| CatalogError::Serialization { source })?;
        assert_eq!(
            catalog.fingerprint,
            format!("sha256:{:x}", Sha256::digest(encoded))
        );
        Ok(())
    }

    #[test]
    fn canonical_json_is_stable_and_round_trips() -> Result<(), Box<dyn std::error::Error>> {
        let first = builtin_command_catalog_json()?;
        let second = builtin_command_catalog_json()?;
        assert_eq!(first, second);
        let value: serde_json::Value = serde_json::from_str(&first)?;
        assert_eq!(value["schema_version"], CATALOG_SCHEMA_VERSION);
        assert_eq!(value["surface_id"], SURFACE_ID);
        Ok(())
    }

    #[test]
    fn every_catalog_example_is_accepted_by_the_parser() -> Result<(), Box<dyn std::error::Error>> {
        let catalog = builtin_command_catalog()?;
        let limits = holtfs_core::Limits::default();
        for command in catalog.commands {
            for example in command.examples {
                crate::parse(example.source, &limits).map_err(|error| {
                    format!(
                        "catalog example for `{}` was rejected: {} ({})",
                        command.name, example.source, error
                    )
                })?;
            }
        }
        Ok(())
    }

    #[test]
    fn checked_in_sdk_contract_is_exact() -> Result<(), CatalogError> {
        let generated = format!("{}\n", builtin_command_catalog_json()?);
        assert_eq!(
            generated,
            include_str!("../../../sdk-contract/command-catalog-v1.json")
        );
        Ok(())
    }
}
