//! HoltFS L2 restricted shell.
//!
//! Parsing is deliberately separate from execution: [`parse`] accepts bash-like syntax, lowers
//! only the documented literal subset into [`Program`], and rejects every expansion or execution
//! construct before a filesystem operation can run.

#![forbid(unsafe_code)]

mod parser;
mod syntax;

pub use parser::parse;
pub use syntax::{
    Chain, ConditionalPipeline, Invocation, OutputMode, OutputRedirect, Pipeline, Program,
};
