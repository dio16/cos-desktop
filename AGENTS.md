# COS Desktop development rules

Applies throughout `cos-desktop`. Work on `dev`. Preserve user edits; reconcile `origin/dev` without force-pushing or rewriting history. Do not create task, repair or review branches. The [development branch policy](docs/integration/REFINE_TASKERN_EXECUTION_BOUNDARY.md#development-branch) supersedes older branch instructions.

## Choose the source for the change

Use the relevant section, not the entire documentation set. [README](README.md) indexes the rest.

| When changing… | Consult… |
| --- | --- |
| Product behavior or UX | [Product/UX architecture](docs/architecture/COS_DESKTOP_PRODUCT_UX_ARCHITECTURE.md), the sole product/UX authority |
| Ownership, cross-layer decisions or physical design | [Desktop Design Canon](docs/architecture/DESKTOP_DESIGN_CANON.md); record decisions in architecture docs or ADRs |
| Component behavior, API, failure handling or acceptance | The matching `DC-MP-*` in [Desktop Design Contracts](docs/architecture/DESKTOP_DESIGN_CONTRACTS.md) |
| Readiness, dependencies, decision gates or evidence | The matching task in the [Implementation Master Plan](docs/development/IMPLEMENTATION_MASTER_PLAN.md); this is a derived index, not design authority |
| Runtime integration | [Desktop Protocol](docs/architecture/DESKTOP_PROTOCOL.md) and [protocol ownership](docs/integration/PROTOCOL_OWNERSHIP.md) |
| Crate dependencies | [Dependency rules](docs/architecture/DEPENDENCY_RULES.md), the sole direct-edge allowlist; change it and `scripts/check_dependency_rules.py` together |

For design changes, update the authorized owning document **first**, then affected plan cards, status, DAG and crosswalks in the same change. Each MP task links exactly one DC-MP contract. Never introduce behavior only in the plan. Update relevant docs when contracts or commands change.

## Authority and stop conditions

- Documentation or bootstrap preparation does not authorize implementation. Respect each user-gated stop; wait for explicit permission for the next step.
- The separate Runtime checkout is for read-only discovery. Integration tests require explicit authorization; cross-repository edits require a separate explicit task. No monorepo, nested repository, submodule, shared release history, internal path dependency, hardcoded Python launcher or direct access to Runtime databases, artifacts or internal configuration.
- `main` promotion, release, GitHub repository creation or visibility changes, and privileged environment changes require separate authorization. A push to `dev` is not acceptance.
- Keep credentials, private evidence and sensitive metadata out of projections, logs, diagnostics, crash reports and review submissions.

## Desktop invariants

- Desktop owns presentation, local state, client integration, media cache, OS/window behavior, accessibility, diagnostics, performance and its own release lifecycle. Runtime owns Domain semantics, persistence, canonical projections, graph revisions, immutable plans, workers, artifact identity, evaluation, evidence, refinement, provenance, knowledge and formal outcomes.
- Viewed and Compare Selected are local. Never derive Best-so-far, Formal Selected, Task Status, evaluation truth or stop completion. Keep status, phase, iteration, artifact availability, connection and outcome independent. Disconnect is not failure; Stop sent or accepted is not completion.
- Keep GPUI and textures at the `desktop-gpui`/binary boundary. `ui-model` and `app-core` are GPUI-free. `cos-client` has no GPUI, UI model or Runtime internals. `desktop-protocol` has no higher-layer or Domain dependencies. UI Runtime operations go through `app-core`; allowed DTO imports do not authorize direct calls.
- Check normal, build, dev and target-specific edges against the allowlist, not layer adjacency. No cycles, duplicate Domain definitions, needless type re-exports or empty crates.
- Integrate contract → server → client → compatibility → migration. Rust `desktop-protocol` types own bootstrap wire schemas; generated schemas are derivatives. Runtime validation and identity remain authoritative. Use atomic snapshot/subscription and bounded resync/replay. Never automatically retry an unsafe command after a lost response.
- Fixture mode must be explicit and visible. No fallback after connection failure, component fixture-file reads, scripted Domain transitions or fake success for unsupported features.
- Keep only input, layout, paint, focus and small updates on the main thread. Use bounded, cancellation-aware background work for IPC, serialization, decoding, graph layout, filesystem, network, search and thumbnails.
- Treat media and metadata as untrusted. No binary/base64 images on the control plane, arbitrary path descriptors or metadata execution. The server validates commands; disabled UI is not authorization.
- Use meaningful public types. No panic as normal control flow, casual `unwrap`/`expect`, unresolved warnings or unnecessary lint frameworks. Own-code `unsafe_code = "forbid"` exceptions require architecture review, narrow scope and documented safety proof; this is not a guarantee about dependencies.

## Verify the change

Run from the repository root. The binary package selector is `-p cos-desktop`, not `-p desktop`.

| Scope | Required checks |
| --- | --- |
| Documentation | Run `python -B scripts/check_plan_ledger.py --self-test` (includes the live ledger). Verify contract↔task coverage, decision gates, relative links and DAG. Check changed links and anchors separately. |
| Code during development | Use `cargo check` or `pwsh scripts/quality.ps1 -CheckOnly` with one ordinary local target. This does not establish completion. |
| Code at completion | Test affected observable behavior. Run `pwsh scripts/quality.ps1` for formatting, metadata, dependency checks including self-test, ledger, Clippy, tests and build. Separately verify real Windows native startup per [Testing](docs/development/TESTING.md). |

[Quality script](scripts/quality.ps1) defines gate commands and order. Metadata alone does not enforce dependencies. Follow the [storage-bounded build workflow](docs/development/BUILD_AND_RUN.md#410-storage-bounded-development-workflow-2026-10-23); never blanket-delete targets, paused executables or immutable evidence.

## Candidate verification and review

Follow the [Taskern / Refine boundary](docs/integration/REFINE_TASKERN_EXECUTION_BOUNDARY.md) and current `taskern`, `refine` and `tern-chatgpt-review` skills for the operation. Installed contracts and CLI discovery outrank historical examples. Record discovery, loading, invocation and execution separately. Report missing or stale capabilities as blockers.

1. Taskern validates the plan/context, not implementation or acceptance. `adapt` produces a delegated `TaskRequest`, not a `GateRequest`. Keep contract acceptance and independent regression tests intact.
2. The same coding agent implements, tests, commits and repairs. Do not start a second implementation agent through Refine. Each changed candidate needs a new pinned commit and an explicitly authorized independent Gate within the finite Caller grant.
3. Refine verifies the full commit in an isolated detached checkout and target. Dirty/untracked source is excluded. `FROZEN_WORKTREE` means HOLD. Native UNKNOWN/FAIL or exit 0 alone is not PASS. Resolve lost responses by accepted Gate ID before dispatch; no automatic retry or per-task orchestration framework.
4. Push the exact candidate to `origin/dev` before each Tern review. Use the existing conversation. Require 0 BLOCKING / 0 ACTIONABLE NON-BLOCKING / 0 EXCESSIVE or HOLD. Gate success, evidence integrity, external review and Caller acceptance are separate decisions.
5. Preserve candidate/request/evidence correlation, checks, logs, cleanup, budgets, review and disposition. Complete [terminal retention](docs/integration/REFINE_TASKERN_EXECUTION_BOUNDARY.md#build-storage-and-terminal-retention) within the grant.

For newly authorized successful Gates, plan and complete [workspace disposal](docs/integration/REFINE_TASKERN_EXECUTION_BOUNDARY.md#successful-gate-workspace-disposal). Retain pinned Git source and private evidence. Check native status/inspect/verify, remove only the approved exact `work/repo`, then verify integrity again. Do not assume automatic cleanup.

Never apply disposal to failed, cancelled, interrupted, nonterminal, quarantined or cleanup-incomplete workspaces, delegated executions or Refinement sessions. Missing authority, retained objects, evidence, process cleanup or producer compatibility means HOLD for storage. Do not substitute a new copy, Gate, rewritten receipt, bulk cleanup or publication.

## Evidence and acceptance

- Distinguish Observed, Accepted, Proposed and Deferred. A build is not window startup, fixture recovery is not real Task survival, and bootstrap is not UX approval. Do not infer DD-01, UX, R0, video or Runtime approval from design freeze or plan labels.
- Full Artifact/Compare/Flow work needs a separate operable prototype and UX validation. MP-COR1 remains a [historical Caller acceptance](docs/development/evidence/README.md#historical-records), not a Refine 0.3 Gate.
- Bootstrap includes local commits and `Cargo.lock`. Preserve approved Apache-2.0 LICENSE/NOTICE and Copyright 2026 dio. Create `BOOTSTRAP_REPORT.md` only with actual implementation evidence.
