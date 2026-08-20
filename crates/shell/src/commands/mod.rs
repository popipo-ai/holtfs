//! Built-in command handlers grouped by filesystem responsibility.

mod args;
mod history;
mod read;
mod tree;
mod write;

use crate::registry::CommandRegistry;

pub(crate) fn register(registry: &mut CommandRegistry) {
    registry.add("cat", read::Cat);
    registry.add("cp", write::Copy);
    registry.add("echo", write::Echo);
    registry.add("find", tree::Find);
    registry.add("grep", read::Grep);
    registry.add("head", read::Head);
    registry.add("log", history::Log);
    registry.add("ls", tree::List);
    registry.add("mkdir", write::MakeDirectory);
    registry.add("mv", write::Move);
    registry.add("restore", write::Restore);
    registry.add("rm", write::Remove);
    registry.add("stat", tree::Stat);
    registry.add("tail", read::Tail);
    registry.add("tree", tree::Tree);
    registry.add("undo", history::Undo);
    registry.add("url", read::Url);
    registry.add("wc", read::WordCount);
}
