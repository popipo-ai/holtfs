---
name: spec
description: Turn a feature idea or rough requirement into a complete, dependency-ordered spec set under ./specs — PRD, component designs, schema contracts, key-decisions log, roadmap, and engineer-facing implementation plan — cross-referenced with prior-art memos in ./docs/research and the anchor spec specs/feat/0001-holtfs-design.md. Use whenever the user says "write the spec", "design this", "let's plan X", "produce a PRD / impl plan / roadmap", "restructure the specs", "review and re-organise the design", "think ultra hard and split this into phases", or describes a non-trivial system that needs a written design before code. Trigger even when the user does not say "spec" if they ask for phased delivery, milestone exit criteria, or a build-order graph.
---

# Spec

Turn requirements into a load-bearing spec set: numbered, cross-linked, dependency-ordered, with a stakeholder-facing roadmap and an engineer-facing implementation plan. The spec set is the contract between intent and code; if it is wrong or incoherent, every downstream phase pays for it.

## When this fires

- "write the spec / PRD / design / impl plan / roadmap for X"
- "restructure the specs so it can be built incrementally"
- "review the design and add the missing specs"
- "phase this delivery — what lands when?"
- The user describes a system non-trivial enough that ad-hoc coding will produce drift, missing invariants, or unbounded scope
- The research skill has produced memos and the next move is to commit decisions to a spec

## Output shape

Numbered Markdown files under `./specs/`:

- Feature specs: `specs/feat/{NNNN}-{feature-name}-{type}.md` — `NNNN` is a zero-padded sequence assigned in build order; `type` is one of `prd | design | impl-plan | verification-plan | review`.
- Schema contracts: `specs/schema/{NNNN}-{name}.md` — the single source of truth for DB contracts (`holtfs-schema` DDL must match).
- `specs/README.md` — index table (spec, type, status, description) plus reading order. **Every spec must be registered here.**

The anchor spec `specs/feat/0001-holtfs-design.md` defines the project-wide architecture (three-layer API, adapters, schema contract layering). New specs must align with it or explicitly amend it.

### Diagram expectation

Use fenced ASCII-style diagrams (` ```text `) whenever they materially improve understanding of architecture, data flow, component relationships, lifecycle/state transitions, or build/dependency order. Diagrams are part of the spec contract: keep labels precise, show directionality, and put the diagram near the decision it clarifies. Prefer terminal-safe text diagrams over Mermaid. Unicode box-drawing characters (`┌─┐│└┘`, `▼`, `▲`) are encouraged. Do not add decorative diagrams that merely restate simple prose.

For non-trivial systems, use nested boxes, lanes, or grouped boundaries rather than a bare `A -> B -> C` chain. Show component ownership, trust/runtime boundaries, queues/channels, storage, external services, error paths, and fan-in/fan-out where they matter.

For ordered protocols or request lifecycles, use a sequence-style ASCII diagram with vertical lifelines and numbered steps, preserving time from top to bottom.

## Workflow

1. **Capture intent** — restate the requirement in 1–2 paragraphs: the problem and the vision. Mirror it back before generating files. If the requirement is fuzzy, force it concrete (users, top job-to-be-done, the one metric of success).

2. **Read what exists** — before adding files:
   - `specs/README.md` and `specs/feat/0001-holtfs-design.md` — what is already designed; align or amend, never silently diverge.
   - `./docs/research/` — every memo. Cite their decisions; do not re-litigate.
   - **`AGENTS.md`** — engineering norms the spec **must** encode into design decisions (error types, async surfaces, validation points, doc requirements), referenced by section ("Errors: per AGENTS.md § Error Handling"). A spec may set *tighter* rules; it must not silently relax AGENTS.md. Deviations must say "deviates from AGENTS.md § X because …".

3. **Run the research skill if prior art is missing** — if the design hinges on an unvalidated assumption (a crate composes, a perf budget is achievable, `object_store` presign semantics), invoke the research skill first. Do not bake unvalidated assumptions into a spec.

4. **Think ultra hard about phasing** — before writing, sketch:
   - What is the smallest end-to-end slice a user can run? That is the first milestone.
   - What does each subsequent milestone *unlock*? Name it from the user's POV.
   - What blocks what? Draw the build-order graph.
   - **Land contracts before consumers** (schema contract before adapters; `FsError` taxonomy before command implementations).
   - **Pay design costs once, in the foundation** (error envelopes, identity/context propagation via `OpCtx`, audit hook points).

5. **Write the specs in dependency order.** Each spec: Status header, Purpose, Interface (code-shaped), Invariants (each pinned by a test or lint), Behaviour (error paths, concurrency, cancellation), Cross-references (`← Depends on`, `→ Consumed by`, `↔ Related research`) using `[text](./relative/path.md#anchor)` links.

6. **Write roadmap and impl-plan together** (as `type: prd`→`design`→`impl-plan` documents or sections): roadmap is organised by *user-visible feature* (stakeholder-facing); impl-plan is organised by *dependency order* (engineer-facing). They pair 1:1 against milestones but differ in grouping — do not conflate. Each phase gets a numbered task table with spec citations and explicit *exit criteria*.

7. **Record key decisions** — every load-bearing choice gets a D-id entry (decision, alternatives considered, the *why*, reverse pointer to dependent spec sections), either in a dedicated `*-key-decisions.md` spec or in the design spec's decision log.

8. **Update `specs/README.md`** — the index is the entry point; spend real effort on it.

## Right-size the spec set

**The number of files is a function of system complexity, not a template to fill.** A small addition might be a single `NNNN-x-design.md`; a subsystem might need prd + design + verification-plan. A good test before adding a file: *what specific question does this file answer that nothing else answers?* If you cannot name one, fold it into the nearest related spec.

## Templates

PRD skeleton:

```markdown
# PRD — <name>

Status: draft · Owner: <team> · Last updated: <YYYY-MM-DD>

## 1. Problem
## 2. Vision        (one paragraph + one concrete code/UX example — the example is load-bearing)
## 3. Goals         (table: # / goal / measurable criterion)
## 4. Non-goals     (explicit — non-goals prevent scope creep more than goals do)
## 5. Users         (primary, secondary, anti-personas)
## 6. Success metrics
## 7. Naming conventions (binding)
```

Component design skeleton:

```markdown
# <NNNN>-<name>-design: <subsystem>

Status: draft · Depends on: <spec links>

## 1. Purpose       (what this owns, what it does not own, why separate)
## 2. Interface     (public types / traits / functions — code-shaped)
## 2a. Architecture / flow diagrams (boxed ASCII; see Diagram expectation)
## 3. Invariants    (each with the test/lint that pins it)
## 4. Behaviour     (error paths, edge cases, concurrency, cancellation)
## 5. Cross-references (← Depends on / → Consumed by / ↔ Related research)
```

Schema contract skeleton (`specs/schema/`):

```markdown
# Schema Contract v<N>

Status: active · Contract version: <N> · Supersedes: <link|none>

## 1. Tables        (full DDL per dialect: postgres / sqlite)
## 2. Load-bearing constraints (why each UNIQUE/CHECK/index exists — what semantic it pins)
## 3. Versioning     (what changed vs v<N-1>; why runtime minimum is now <N>)
```

## Quality bar

- A spec is **done** when an engineer who was not in the room can implement it without asking a clarifying question, and a reviewer can mechanically check the implementation against it.
- Every invariant names its enforcement mechanism (test, lint, type, constraint).
- No TODOs. Unknowns become research-spike assignments with a filename, not buried question marks.
- Terminology is consistent with the anchor spec (`workspace`, `node`, `revision`, `op`, `staging`) — overloaded terms get disambiguated on first use.

## Anti-patterns

- Specs that paraphrase code that does not exist yet without stating invariants or decisions.
- "We'll figure it out in implementation" — that is exactly what the spec exists to prevent.
- Amending the anchor spec silently in a side spec; amendments must be called out in the amending spec's header.
