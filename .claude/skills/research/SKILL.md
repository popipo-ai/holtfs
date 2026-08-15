---
name: research
description: Produce deep research memos under ./docs/research covering architecture, design, key data structures, and load-bearing algorithms of prior art (optionally vendored as git submodules under ./vendors). Use whenever the user says "do research on X", "study how Y works", "submodule this repo and look into it", "understand the design of Z before we start", "spike on …", references prior-art crates / repos that should be evaluated, or asks to refer to prior art before designing or implementing. Trigger even when the user does not say the word "research" if they paste GitHub URLs and ask Claude to learn from them, compare alternatives, or extract patterns.
---

# Research

Capture prior art with rigour: read the upstream code deeply, write a memo that future you (and the spec / impl skills) can rely on. Memos are load-bearing; they pin assumptions before code is written so spec drift and rework do not happen later.

## When this fires

- "do deep research on `<repo>`" / "study how `<repo>` works"
- "before we design X, look into how `<crate>` does it"
- "spike on `<assumption>`" — a single-question, time-boxed memo
- The user pastes GitHub URLs and asks Claude to learn from them
- The spec or impl skill needs prior-art before proceeding and there is no memo yet

If `./docs/research/` already contains a relevant memo, **read it first** and decide whether to update it instead of writing a new one. Do not duplicate.

## What to produce

For each topic, exactly one memo at `./docs/research/<kind>-<slug>.md` plus an updated `./docs/index.md`. Three memo kinds, picked by intent:

- **`spike-<slug>.md`** — a single, sharp, time-boxed question ("does `object_store` presign work against R2?", "is `NULLS NOT DISTINCT` available on PG15?"). Validates one assumption with a runnable artefact. ≤ 2 pages.
- **`study-<slug>.md`** — a deep-dive into one or more upstream repos ("how TigerFS compiles dot-paths to SQL", "how just-bash separates byte/text reads at the type level"). 3–10 pages, cites file paths and line numbers.
- **`survey-<slug>.md`** — pure web / docs research where vendoring is not warranted ("current state of agent filesystem products"). Cite the latest stable version of each source, link to upstream docs, and note the date — surveys go stale fast.

Always pick the narrowest kind that fits; specificity beats breadth.

### Diagram expectation

Use fenced ASCII-style diagrams (` ```text `) whenever they materially improve understanding of architecture, data flow, component relationships, lifecycle/state transitions, or build/dependency order. Keep labels precise, show directionality, and place the diagram before the prose that explains it. Prefer terminal-safe text diagrams over Mermaid. Unicode box-drawing characters (`┌─┐│└┘`, `▼`, `▲`) are encouraged. For non-trivial studies, use nested boxes or grouped lanes, not a bare arrow chain. For ordered protocols, use sequence-style lifelines with numbered steps.

## Workflow

1. **Confirm scope** — Restate in one sentence what question the memo will answer. If it is broad, force it narrower until it names a specific subsystem, decision, or invariant. A memo with no question becomes a wiki page nobody reads.

2. **Vendor the repo (optional but recommended for code citations)** — for any upstream code that will be cited line-precisely:

   ```bash
   git submodule add <url> vendors/<name>
   git submodule update --init --recursive
   ```

   Pin to a specific commit (`git -C vendors/<name> rev-parse HEAD`) and record it in the memo. When network/submodules are impractical, use `gh api repos/<owner>/<repo>/contents/...` to read files and record the repo + ref you read. For pure API browsing without reading internals, `cargo doc --open` is enough.

3. **Read with intent** — three passes:
   - **Map**: `Cargo.toml`, top-level `lib.rs` / `mod.rs`, README, `ARCHITECTURE.md` if any. Sketch the module graph.
   - **Hot path**: trace the most-trafficked code path end-to-end. Note every allocation, lock, and atomic.
   - **Edge cases**: panic paths, drop order, async cancellation, FFI boundaries, `unsafe` blocks. These are where the design's assumptions live.

   Quote real path + line citations (`vendors/<name>/path/to/file.rs:LINE` or `<repo>@<ref>:path:LINE`) in the memo so a reader can verify without re-finding the code.

4. **Validate spikes with running code** — for `spike-*.md`, write a tiny standalone crate or SQL script under `/tmp/holtfs-spikes/<slug>/`, run it, paste the output. A spike without a runnable artefact is a guess.

5. **Write the memo** using the template below. Keep it terse: a future reader (often the spec skill) wants the **decision** and the **why**, not a tour.

6. **Wire it in** — append the memo to `./docs/index.md` under a "Research" section.

## Memo template

Spikes (single-question, time-boxed):

```markdown
# Spike: <question, one line>

Status: <Done|In progress> · Owner: <team> · Date: <YYYY-MM-DD> · Outcome: **<PASS|FAIL|PASS-with-caveat>**

## Question
The spec / design assumption being tested. State what fails if this assumption is wrong.

## Method
The runnable artefact: crate path / SQL script, deps + versions, hardware, the exact thing measured. Reproducible in one paragraph.

## Findings
Numbered, terse, evidence-backed. Each finding cites a path:line or pasted output. Use ✅ / ⚠️ / ❌ markers.

## Decision
**GO / NO-GO / GO-with-amendments**, plus the *implementation rules* the spec must adopt as a result. This is the load-bearing section.

## Risks identified
What could still bite us, with a follow-up plan or a CI gate that pins the assumption regression-tested.
```

Studies (broad architectural deep-dive):

```markdown
# Study: <subsystem in <repo>>

Status: <Done|In progress> · Owner: <team> · Date: <YYYY-MM-DD> · Source: `<repo>` @ `<sha|ref>`

## Why this study
What downstream design / spec / code needs this knowledge. If nothing needs it, do not write it.

## Architecture map
Boxed ASCII module graph or sequence-flow diagram. Name the load-bearing types, runtime boundaries, queues/channels, external systems, state transitions, trait boundaries.

## Hot path walkthrough
Trace the dominant code path step by step with path:line citations.

## Key data structures
For each: shape, invariants, who mutates, who reads, why chosen over alternatives.

## Key algorithms
For each: input/output, complexity, correctness argument.

## What we will adopt
Concrete patterns, types, trait shapes we will copy or adapt. Cite the exact upstream lines.

## What we will avoid
Patterns that look attractive but do not fit our constraints, and *why*. Future reviewers will ask; answer once here.

## Open questions
Anything that needs a follow-up spike. Each item gets a `spike-<slug>.md` filename so it can be picked up later.
```

## Quality bar

- A memo is **done** when a teammate who has not opened the upstream repo can answer the memo's question and cite the lines that justify the answer.
- Every claim about behaviour cites a file path + line number, not a vague reference.
- Every claim about performance has a number with units and the bench harness used.
- **No vendored copy of code in the memo body** — link to path:line instead. Quoting is fine for ≤ 5 lines when the structure is the point.
- Do not write TODOs in the memo. If something is unknown, write "open question" + a spike filename so it is tracked, not buried.

## Anti-patterns

- A "research doc" that is really a redesign — if you find yourself proposing your own architecture, stop; that belongs in `./specs/`, not `./docs/research/`.
- Vendoring 10 repos and skimming all of them. Pick one, read it deeply, write the memo, then move on.
- Memos that conclude "more investigation needed" without naming what specifically. Always name the next concrete artefact.

## Hand-off

When the memo is committed, point the user (and the next skill) to:

- the memo path,
- the upstream commit pin (for spikes/studies) or sources + date (for surveys),
- the headline takeaway in one sentence — for a spike, the GO/NO-GO decision; for a study, the patterns adopted/avoided; for a survey, the recommended approach.

The spec skill will cite this memo by path; the impl skill will rely on the decision / patterns.
