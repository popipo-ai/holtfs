//! Transparent execution IR produced by the restricted parser boundary.

use holtfs_core::WorkspacePath;

/// A fully validated shell source containing sequential command chains.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Program {
    /// Chains executed sequentially, corresponding to `;` or newline boundaries.
    pub chains: Vec<Chain>,
}

impl Program {
    pub(crate) const fn new(chains: Vec<Chain>) -> Self {
        Self { chains }
    }
}

/// Pipelines connected by `&&` or `||`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Chain {
    /// Pipeline that always runs when the chain is reached.
    pub first: Pipeline,
    /// Conditional pipelines evaluated from left to right.
    pub additional: Vec<ConditionalPipeline>,
}

/// One short-circuit edge and its succeeding pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionalPipeline {
    /// Run only when the preceding pipeline succeeds.
    And(Pipeline),
    /// Run only when the preceding pipeline fails.
    Or(Pipeline),
}

/// Literal invocations connected by in-memory stdout pipelines.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pipeline {
    /// Pipeline stages in execution order.
    pub stages: Vec<Invocation>,
}

/// One registered command invocation with already-decoded literal arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Invocation {
    /// Command name followed by its arguments.
    pub argv: Vec<String>,
    /// Optional whole-file stdout redirect, permitted only for `echo`.
    pub output: Option<OutputRedirect>,
}

/// Whole-file output redirect.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutputRedirect {
    /// Write or append behavior.
    pub mode: OutputMode,
    /// Validated absolute workspace target.
    pub target: WorkspacePath,
}

/// Supported output redirection behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    /// Replace the complete file with command output (`>`).
    Write,
    /// Read, checked-concatenate, and replace the complete file (`>>`).
    Append,
}
