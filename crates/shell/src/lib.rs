//! HoltFS L2 restricted shell.
//!
//! Parsing is deliberately separate from execution: [`parse`] accepts bash-like syntax, lowers
//! only the documented literal subset into [`Program`], and rejects every expansion or execution
//! construct before a filesystem operation can run.

#![forbid(unsafe_code)]

mod catalog;
mod commands;
mod executor;
mod output;
mod parser;
mod registry;
mod syntax;

pub use catalog::{
    CatalogError, CommandCatalog, CommandCategory, CommandSpec, ExampleSpec, ExitStatusSpec,
    MutationBehavior, MutationSpec, OptionSpec, OutputKind, RedirectionSpec, ShellGrammarSpec,
    StdinBehavior, builtin_command_catalog, builtin_command_catalog_json,
};
pub use executor::{Shell, ShellExecution};
pub use parser::parse;
pub use registry::CommandRegistry;
pub use syntax::{
    Chain, ConditionalPipeline, Invocation, OutputMode, OutputRedirect, Pipeline, Program,
};
