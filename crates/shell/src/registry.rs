//! Object-safe command registry; every shell invocation dispatches through this module.
//!
//! [`CommandHandler`] uses `async-trait` because handlers are stored behind `dyn` for registry
//! dispatch. Native async trait methods are not object-safe on the supported stable toolchain.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, WorkspaceFs};

use crate::{
    CommandCatalog, CommandSpec,
    catalog::{CatalogError, validate_command},
    commands,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) status: u8,
    pub(crate) stdout: Bytes,
}

impl CommandOutput {
    pub(crate) const fn new(status: u8, stdout: Bytes) -> Self {
        Self { status, stdout }
    }

    pub(crate) const fn success(stdout: Bytes) -> Self {
        Self::new(0, stdout)
    }

    pub(crate) const fn empty() -> Self {
        Self::success(Bytes::new())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommandContext<'a> {
    pub(crate) fs: &'a WorkspaceFs,
    pub(crate) catalog: &'a CommandCatalog,
    pub(crate) args: &'a [String],
    pub(crate) stdin: Option<&'a Bytes>,
    pub(crate) output_limit: u64,
}

#[async_trait]
pub(crate) trait CommandHandler: Send + Sync {
    fn spec(&self) -> &'static CommandSpec;

    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError>;
}

/// Sorted registry of the built-in restricted command surface.
#[derive(Clone)]
pub struct CommandRegistry {
    handlers: BTreeMap<&'static str, Arc<dyn CommandHandler>>,
    catalog: CommandCatalog,
}

impl std::fmt::Debug for CommandRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandRegistry")
            .field("commands", &self.commands())
            .finish()
    }
}

impl CommandRegistry {
    /// Construct the complete v1 built-in command registry.
    pub fn builtins() -> Result<Self, CatalogError> {
        let mut builder = CommandRegistryBuilder {
            handlers: BTreeMap::new(),
        };
        commands::register(&mut builder)?;
        builder.finish()
    }

    /// Return all registered names in stable lexical order.
    #[must_use]
    pub fn commands(&self) -> Vec<&'static str> {
        self.catalog
            .commands
            .iter()
            .map(|command| command.name)
            .collect()
    }

    /// Return the validated catalog for this exact registry instance.
    #[must_use]
    pub const fn catalog(&self) -> &CommandCatalog {
        &self.catalog
    }

    pub(crate) async fn dispatch(
        &self,
        name: &str,
        context: CommandContext<'_>,
    ) -> Result<CommandOutput, FsError> {
        let handler = self.handlers.get(name).ok_or_else(|| {
            FsError::new(
                ErrorCode::Unsupported,
                format!("unknown shell command: {name}"),
            )
            .with_hint("run `help --json` to inspect the registered Rust L2 commands")
        })?;
        handler.execute(context).await
    }
}

pub(crate) struct CommandRegistryBuilder {
    handlers: BTreeMap<&'static str, Arc<dyn CommandHandler>>,
}

impl CommandRegistryBuilder {
    pub(crate) fn try_add(
        &mut self,
        handler: impl CommandHandler + 'static,
    ) -> Result<(), CatalogError> {
        let spec = handler.spec();
        validate_command(spec)?;
        let name = spec.name;
        if self.handlers.contains_key(name) {
            return Err(CatalogError::DuplicateCommand {
                name: name.to_string(),
            });
        }
        self.handlers.insert(name, Arc::new(handler));
        Ok(())
    }

    fn finish(self) -> Result<CommandRegistry, CatalogError> {
        let commands = self
            .handlers
            .values()
            .map(|handler| *handler.spec())
            .collect();
        let catalog = CommandCatalog::new(commands)?;
        Ok(CommandRegistry {
            handlers: self.handlers,
            catalog,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVALID_SPEC: CommandSpec = CommandSpec {
        name: "INVALID",
        usage: "INVALID",
        summary: "invalid test command",
        category: crate::CommandCategory::Discovery,
        stdin: crate::StdinBehavior::Ignored,
        stdout: crate::OutputKind::Utf8Text,
        mutation: crate::MutationSpec::NEVER,
        options: &[],
        statuses: &[crate::ExitStatusSpec {
            status: 0,
            meaning: "success",
        }],
        runtime_requirements: &[],
        examples: &[crate::ExampleSpec {
            source: "INVALID",
            description: "invalid test invocation",
        }],
    };

    #[derive(Clone, Copy, Debug)]
    struct InvalidHandler;

    #[async_trait]
    impl CommandHandler for InvalidHandler {
        fn spec(&self) -> &'static CommandSpec {
            &INVALID_SPEC
        }

        async fn execute(&self, _context: CommandContext<'_>) -> Result<CommandOutput, FsError> {
            Err(FsError::new(
                ErrorCode::Internal,
                "invalid test handler must never execute",
            ))
        }
    }

    #[test]
    fn builtins_are_complete_unique_and_sorted() -> Result<(), CatalogError> {
        let registry = CommandRegistry::builtins()?;
        assert_eq!(
            registry.commands(),
            [
                "cat", "cp", "echo", "find", "grep", "head", "help", "log", "ls", "mkdir", "mv",
                "restore", "rm", "stat", "tail", "tree", "undo", "url", "wc",
            ]
        );
        assert_eq!(
            registry.commands(),
            registry
                .catalog()
                .commands
                .iter()
                .map(|command| command.name)
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn duplicate_registration_fails_without_overwriting() -> Result<(), CatalogError> {
        let mut builder = CommandRegistryBuilder {
            handlers: BTreeMap::new(),
        };
        builder.try_add(commands::help::Help)?;
        let error = builder
            .try_add(commands::help::Help)
            .expect_err("duplicate registration must fail");
        assert!(matches!(error, CatalogError::DuplicateCommand { name } if name == "help"));
        assert_eq!(builder.handlers.len(), 1);
        Ok(())
    }

    #[test]
    fn invalid_spec_fails_before_registration() {
        let mut builder = CommandRegistryBuilder {
            handlers: BTreeMap::new(),
        };
        let error = builder
            .try_add(InvalidHandler)
            .expect_err("invalid descriptor must fail registration");
        assert!(matches!(error, CatalogError::InvalidSpec { .. }));
        assert!(builder.handlers.is_empty());
    }
}
