---
name: impl
description: Implement one phase of the project's impl-plan spec end-to-end with high quality bars (correctness, elegance, performance), then run an independent code review against the relevant specs and fix every valid finding before declaring done. Use whenever the user says "build phase N", "implement the next phase", "land P0/P1/P2", "follow the impl plan", "ship phase X entirely", or asks for a phase-shaped slice of the spec set. Trigger even when the user does not say "impl" if they reference an impl plan / roadmap milestone and ask Claude to build it.
---

# Impl

Land one phase from the impl-plan spec to a publishable bar — no TODOs, no half-finished modules, no quality-gate bypasses — then run a thorough independent review against the spec and fix every valid finding before claiming done. The phase is the unit of completion; partial phases create drift the spec set is meant to prevent.

## When this fires

- "build phase N entirely" / "implement phase N" / "land P<n>"
- "previous phases are done — continue with the next one"
- "ship the spec; one phase at a time"
- The user names a milestone (P0/P1/P2…) and asks Claude to write the code

## What this skill is *not*

- Not for one-off bug fixes or feature requests outside a planned phase. Use direct edits.
- Not for greenfield design work. If `./specs/` lacks the relevant spec, hand off to the **spec** skill first.
- Not for prototyping. The quality bar here is "publishable"; throwaway code lives somewhere else.

## Diagram expectation

When an implementation phase changes architecture, data flow, or component relationships, update the corresponding spec diagrams in the same phase. Use fenced ASCII-style diagrams (` ```text `) with nested boxes or grouped lanes for non-trivial systems; vertical lifelines with numbered steps for request/protocol flows. Do not leave diagrams stale.

## Workflow

### 1. Bind the scope

Resolve which phase to build, exactly:

- Read the impl-plan spec (registered in `specs/README.md`) and find the requested phase. Read `specs/feat/0001-holtfs-design.md` (the anchor spec) for project-wide constraints.
- Read every spec section the phase tasks cite.
- Read `./docs/research/` memos referenced by those specs. Their decisions bind the implementation.
- Read `AGENTS.md`. Engineering norms (error handling, async, type design, security, testing) apply unconditionally.

If a previous phase is *not* fully landed (per its exit criteria), say so and offer to land it first. Do not paper over a gap by starting later.

### 2. Plan the phase

Before code:

- Write a TaskCreate entry per row in the phase's task table. Status starts pending; mark in_progress one at a time.
- Identify any task that has unresolved dependencies on specs or research. If anything is unclear, ask the user **before writing code**, not after.
- Check the phase's exit criteria. Those are the conditions for "done"; if you cannot articulate them now, you cannot meet them later.

### 3. Implement, task by task

- Work through tasks in the order the impl plan lists them. The order is dependency-correct; deviating without reason invites retrofits.
- For each task: smallest reasonable PR-shaped commit; passing tests local to that change; no `TODO` / `unimplemented!()` / `todo!()` / dead-code suppressions.
- **Match the spec exactly.** If you find yourself diverging — wrong API name, different invariant, different envelope shape — stop. Either the spec is wrong (record it in the deferred-findings backlog — see below — and get the user's call), or your reading is. Drift kills spec sets.
- Make illegal states unrepresentable. If the spec lists invariants, encode them in types — newtypes, sealed traits, type-state, `NonZero*`.
- Performance budgets in the spec are not aspirational. If the phase task table cites a budget, write the bench (`criterion`) and run it before claiming the task complete.
- **Adapter 改动必须跑契约测试全矩阵**（AGENTS.md Project Rules #5）——db{sqlite, pg} × storage{memory, local, s3}。

### 3a. Rust engineering norms (binding — anchor: AGENTS.md)

`AGENTS.md` defines the binding Rust norms for this codebase — error model, async/concurrency, type design, safety/security, testing. **Read it before writing code in this phase** and apply every applicable section unconditionally; they are not aspirational. HoltFS Project Rules (§ Project Rules) take precedence over everything else in this file.

If a spec for this phase silently relaxes an AGENTS.md rule, the spec is wrong: record it in the deferred-findings backlog and raise it before writing code. If you genuinely need to deviate at a specific call site (e.g. a single `#[allow(...)]`), the commit message must name the `file:line` and the reason — reviewers will check.

### 4. Run the standard quality gates

After each meaningful task and again before claiming the phase complete:

```bash
cargo build --workspace --all-targets
cargo test  --workspace --all-targets
cargo +nightly fmt -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

For boundary modules and any code touching external input (shell parser, path resolution, SQL generation), also:

```bash
cargo clippy --workspace --all-targets -- \
  -D warnings -W clippy::pedantic \
  -W clippy::unwrap_used -W clippy::expect_used \
  -W clippy::indexing_slicing -W clippy::panic
```

If the phase introduces dependencies, run `cargo deny check` and `cargo audit`. Prefer the `Makefile` targets (`make check` etc.) where wired — keeps the gates discoverable.

**Never** bypass a gate (`--no-verify`, allow-by-default lints introduced for one site, ignored tests). If a gate fails, fix the underlying cause.

### 5. Verify exit criteria

The phase has explicit exit criteria in the impl plan. Each one is observable: a test passes, a bench fits a budget, a behaviour can be demonstrated. Show evidence for each — paste the green output, the bench number, or a one-line repro. "Looks done" is not done.

If a phase exit criterion is *blocked* by something the user must decide (a credential, a third-party endpoint), say so explicitly and stop. Do not claim done.

### 6. Commit

Stage with named paths (never `git add -A`). One commit, or a small ordered series; either way the message names the phase:

```
phase <N>: <one-line summary>

<paragraph: what landed; which spec sections; which exit criteria are met>

<paragraph: known follow-ups, deferred items, links to research memos>
```

### 7. Independent code review

This is the load-bearing step. The phase is **not done** until reviewed against the spec and the valid findings fixed.

- Spawn a code-review subagent (`Agent` tool) with `subagent_type: "general-purpose"`. Brief the agent like a colleague who hasn't seen this conversation:

  > Review the diff for phase `<N>` against `./specs/<the relevant specs>` and `./docs/research/<relevant memos>`. The phase is supposed to deliver `<exit criteria>`. The senior architect persona expects: spec adherence (concrete, correct, elegant, performant); AGENTS.md compliance (error handling, async, type design, safety/security, Project Rules); no TODOs / dead code / silent fallbacks; matching invariants between spec and code; tests covering the phase's exit criteria. Cite findings as `path:LINE` with severity P0/P1/P2/P3 and a recommended fix shape. Do not propose redesigns; defer those to the deferred-findings backlog.

- The agent runs read-only and produces a finding list. Read it carefully.
- Categorise findings:
  - **Valid + in-phase** — fix in this phase before claiming done.
  - **Valid + out-of-phase** — append to the deferred-findings backlog (see below) with severity, file:line, and fix shape. Do not silently inflate scope.
  - **Invalid** — note why in the response so the user can sanity-check the call.
- Fix the in-phase findings. Re-run quality gates. If a fix is non-trivial, commit separately ("phase N review: fix <P-id>") so history shows the review pass.
- If a finding reveals a **spec defect** (the spec is wrong, not the code), record it in the deferred-findings backlog and surface it to the user before patching either side. Spec drift here is exactly what the spec set exists to prevent.

#### Deferred-findings backlog

Out-of-phase findings, deferred items, and surfaced spec defects live in `specs/feat/9000-deferred-findings-review.md` (create it on first use, register it in `specs/README.md`). Each entry: severity (P0/P1/P2/P3), `file:line` citation, one-line fix shape. This is the *one* canonical location — do not scatter findings across commit messages and chat.

### 8. Hand off

Final report to the user, in this shape:

- **Phase**: N — `<one-line description>`.
- **Specs covered**: `<list of spec sections>`.
- **Exit criteria**: each criterion with `✅` + evidence (test name, bench number, command output).
- **Files changed**: high-level summary, not a file list.
- **Review**: number of findings, P0/P1 fixed in this phase, P2/P3 deferred with citations.
- **Next phase**: which phase is unlocked, what its first task is.

## Quality bar

- Spec adherence is binary, not "mostly". Either the API matches and the invariants hold, or you stop and reconcile spec ↔ code in writing.
- No `TODO`, `unimplemented!`, `todo!`, `panic!("not yet")`. If a piece of work cannot be completed in this phase, it does not belong in this phase — defer via a deferred-findings entry.
- No dead code suppressions. If something is unused, remove it.
- Tests are part of the deliverable, not an afterthought. Each public surface introduced has at least one happy-path test and one error-path test; load-bearing invariants get property tests where the shape allows.
- Bench harnesses ship alongside any task with a perf budget; CI gates the regression.
- Every public item has `///` docs; every crate has `//!` module docs; doc tests compile.

## Common failure modes (avoid)

- **"Phase done" with the review skipped.** The review is the load-bearing checkpoint. Always run it.
- **Refactor smear.** Touching files outside the phase's scope. Resist; defer to the backlog and keep the diff focused.
- **`unwrap` in a "non-critical" path.** All paths reachable from external input are critical. Use `?`, `match`, `try_into`.
- **Implicit `clone()` everywhere.** Borrow first; `Cow` where ambiguous; `Arc` for shared ownership; clone last.
- **Adding features the spec did not request.** If it's not in the spec for this phase, it is out of scope. Either update the spec first or land later.
- **Skipping `cargo +nightly fmt` and `cargo clippy -D warnings`.** Both are required gates per the project policy.
- **`git reset --hard` to recover from confusion.** Never. Investigate; ask the user; preserve work. The git reflog is your friend.
- **Host-project codenames slipping into code, comments, docs, or commit messages.** Zero tolerance (AGENTS.md Project Rules #1); grep before committing.

## Cross-references

- The **spec** skill produces the impl-plan spec; this skill consumes it.
- The **research** skill produces `./docs/research/<spike|study|survey>-*.md`; this skill respects their decisions.
- `specs/feat/9000-deferred-findings-review.md` is the single home for findings deferred out of the current phase.
- Key decisions live in the design specs' decision logs; if your code conflicts with a recorded decision, escalate to the user before writing.
