//! Built-in command handlers grouped by filesystem responsibility.

mod args;
pub(crate) mod help;
mod history;
mod read;
mod tree;
mod write;

use crate::{ExitStatusSpec, catalog::CatalogError, registry::CommandRegistryBuilder};

pub(super) const SUCCESS: ExitStatusSpec = ExitStatusSpec {
    status: 0,
    meaning: "success",
};

pub(crate) fn register(registry: &mut CommandRegistryBuilder) -> Result<(), CatalogError> {
    registry.try_add(read::Cat)?;
    registry.try_add(write::Copy)?;
    registry.try_add(write::Echo)?;
    registry.try_add(tree::Find)?;
    registry.try_add(read::Grep)?;
    registry.try_add(read::Head)?;
    registry.try_add(help::Help)?;
    registry.try_add(history::Log)?;
    registry.try_add(tree::List)?;
    registry.try_add(write::MakeDirectory)?;
    registry.try_add(write::Move)?;
    registry.try_add(write::Restore)?;
    registry.try_add(write::Remove)?;
    registry.try_add(tree::Stat)?;
    registry.try_add(read::Tail)?;
    registry.try_add(tree::Tree)?;
    registry.try_add(history::Undo)?;
    registry.try_add(read::Url)?;
    registry.try_add(read::WordCount)?;
    Ok(())
}
