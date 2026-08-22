//! Object-safe command registry; every shell invocation dispatches through this module.
//!
//! [`CommandHandler`] uses `async-trait` because handlers are stored behind `dyn` for registry
//! dispatch. Native async trait methods are not object-safe on the supported stable toolchain.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use holtfs_core::{ErrorCode, FsError, WorkspaceFs};

use crate::commands;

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
    pub(crate) args: &'a [String],
    pub(crate) stdin: Option<&'a Bytes>,
    pub(crate) output_limit: u64,
}

#[async_trait]
pub(crate) trait CommandHandler: Send + Sync {
    async fn execute(&self, context: CommandContext<'_>) -> Result<CommandOutput, FsError>;
}

/// Sorted registry of the built-in restricted command surface.
#[derive(Clone)]
pub struct CommandRegistry {
    handlers: BTreeMap<&'static str, Arc<dyn CommandHandler>>,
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
    #[must_use]
    pub fn builtins() -> Self {
        let mut registry = Self {
            handlers: BTreeMap::new(),
        };
        commands::register(&mut registry);
        registry
    }

    /// Return all registered names in stable lexical order.
    #[must_use]
    pub fn commands(&self) -> Vec<&'static str> {
        self.handlers.keys().copied().collect()
    }

    pub(crate) fn add(&mut self, name: &'static str, handler: impl CommandHandler + 'static) {
        let _ = self.handlers.insert(name, Arc::new(handler));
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
            .with_hint(format!(
                "use one of the registered commands: {}",
                self.commands().join(", ")
            ))
        })?;
        handler.execute(context).await
    }
}

impl Default for CommandRegistry {
    fn default() -> Self {
        Self::builtins()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_complete_unique_and_sorted() {
        let registry = CommandRegistry::builtins();
        assert_eq!(
            registry.commands(),
            [
                "cat", "cp", "echo", "find", "grep", "head", "log", "ls", "mkdir", "mv", "restore",
                "rm", "stat", "tail", "tree", "undo", "url", "wc",
            ]
        );
    }

    #[test]
    fn commands_doc_covers_the_registry() {
        // AGENTS.md「Skill 同步」规则：命令集变动必须同 PR 更新 skills/holtfs/commands.md。
        const DOCS: &str = include_str!("../../../skills/holtfs/commands.md");
        let registry = CommandRegistry::builtins();
        for name in registry.commands() {
            let anchor = format!("`{name}`");
            assert!(
                DOCS.contains(&anchor),
                "skills/holtfs/commands.md is missing `{name}`"
            );
        }
        // 反向：文档命令表里的每个命令必须是注册表成员（防文档写了不存在的命令）。
        // 只看每行第一列（命令列），flags 列里的反引号内容不参与。
        for line in DOCS.lines().filter(|line| line.starts_with("| `")) {
            let command_cell = line.split('|').nth(1).unwrap_or_default();
            for token in command_cell.split('`').skip(1).step_by(2) {
                let name = token.split_whitespace().next().unwrap_or(token);
                assert!(
                    registry.commands().contains(&name),
                    "commands.md documents unregistered command `{name}`"
                );
            }
        }
    }
}
