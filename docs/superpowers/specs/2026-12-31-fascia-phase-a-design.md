# `fascia` — Phase A Design Document (Architecture Graph, Verification Kernel & Evidence Ledger)

**Date:** 2027-01-01  
**Project Name:** `fascia` *(binary: `fascia`, repo dir: `.fascia/`, MCP prefix: `fascia_*`)*  
**Status:** Approved (2027-01-01) — ready for implementation planning  
**Scope:** Phase A of a 3-phase provider-agnostic Layer 3 AI Harness  
**Visual Architecture:** [fascia-phase-a-architecture.png](file:///home/prakoso-dev/ai-harness/docs/superpowers/specs/fascia-phase-a-architecture.png)

---

## 1. Intent & The Why

Modern AI coding workflows split into three layers:
1. **Layer 1 — Process / Terminal Runtime** (e.g., Herdr, tmux, git worktrees): manages parallel agent processes, terminal panes, persistence, and attention queues.
2. **Layer 2 — Execution Agent Harness** (e.g., OpenCode, claude-adaption, Antigravity, Claude Code, Codex, Aider): runs the LLM ↔ tool loop, file edits, bash execution, and context compaction.
3. **Layer 3 — Engineering Intelligence, Verification & Evolution** *(currently fragmented or missing)*: maintains structural codebase truth, enforces software architecture, runs deterministic verification/experiment gates, and records objective execution evidence across providers.

**`fascia`** is a **provider-agnostic, local-first Layer 3 harness** built as a single Rust binary, serving three engineering roles—**Software Architect**, **Software Engineer**, and **AI Engineer**—so architectural rules, deterministic verification, experiment integrity, and empirical traces survive switching LLM providers or running multiple parallel agents. Named after anatomical connective tissue, `fascia` is designed as the structural & verification counterpart to the user's existing **`evo-engram`** memory/SIM system.

### Multi-Phase Roadmap (Strict Quality Gate Between Phases)
Each phase must pass full verification, automated tests, and code review before starting the next:
- **Phase A (this document):** Architecture Graph & Verification Kernel (**Architect + SWE**) + Evidence/Trace Ledger foundation.
- **Phase B (future):** Anti-Fabrication Experiment Harness (**AI Engineer** — *Reasoning as Gradient / Gome* optimization loop + isolated sandboxed eval runner).
- **Phase C (future):** Integration with **`evo-engram`** persistent memory/SIM + *Meta-Harness* offline optimization & *SWE-Skills-Bench* skill-utility auditing.

### Research Grounding (Phase A)
- **RepoGraph:** Repository-level AST graph (files, modules, symbols, imports, calls) for structural localization instead of raw text dumping.
- **Theory of Code Space (ToCS):** Compact, queryable architectural "cognitive map" (module topology, typed dependency edges, centrality, blast radius) under tight context budgets.
- **Architecture Without Architects:** Executable Architectural Conformance Layer checking deterministic code dependency graphs against declared architectural invariants & ADRs.
- **Code as Agent Harness / Automatic Software Verification (2026):** Separating the creative LLM loop from a hard, deterministic verification kernel.
- **Meta-Harness (2026) *(foundation only in Phase A)*:** Trace-native Evidence Ledger capturing structured inputs, verdicts, and `blake3` artifact receipts from Day 1 so Phase B/C can optimize on objective ground truth.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
1. **Single static Rust binary (`fascia`)** with zero runtime dependencies across polyglot repositories.
2. **Dual provider-agnostic interface:**
   - **CLI** (`fascia ...`) for humans, bash-capable agents, git hooks, CI, and Layer 1 multiplexers like Herdr.
   - **Global-capable MCP stdio server** (`fascia mcp`) using the official Rust SDK (`rmcp`) for one-time registration across OpenCode, claude-adaption, Antigravity, Claude Code, Codex, and Cursor—secured with strict path and execution guardrails.
3. **Zero-Config immediate utility + Smart `init`:** `map`, `query`, `impact`, and `forbid_cycles` work immediately in any git repo without writing config; `fascia init` auto-detects manifests and verification commands.
4. **Incremental, fast AST RepoGraph** via native `tree-sitter` + `ignore` (ripgrep walker) + Lightweight Package-Root Discovery (for monorepos), persisted in local SQLite (`WAL` mode for lock-free parallel agent reads).
5. **Executable Architectural Conformance** grounded 100% in deterministic import/module edges, enforcing layer boundaries, public entrypoints, and cycle detection, with ADR references and a fingerprint **baseline ratchet** (`.fascia/baseline.json`) for incremental adoption in legacy repos.
6. **Deterministic Verification Kernel & Atomic Gate (`verify`, `gate`)** executing repo-configured checks with timeouts, `blake3` log receipts, bounded ≤4 KB error tails (anti-context-bombing), and CLI/CI/hook parity.
7. **Evidence & Trace Ledger (`ledger`)** recording every conformance check and verification run with git state, diff hash, duration, verdicts, and artifact digests (clean seam for Phase B & Phase C / `evo-engram`).
8. **Self-dogfooding:** `fascia` configures and passes its own `fascia gate --profile full` on its own codebase, and is verified across local Layer 2 agents (`opencode`, `claude-adaption`, `antigravity`).

### Non-Goals (Phase A)
- **No LLM calls or API keys** inside `fascia` in Phase A (100% deterministic local engine).
- **No Layer 1 multiplexing** (use Herdr/tmux) and **no Layer 2 agent loop** (use OpenCode / claude-adaption / Antigravity).
- **No duplicate memory vault or semantic RAG store** (the user already built `evo-engram`; Phase C bridges to it).
- **No full compiler/LSP type-inference engine** in Phase A (uses `tree-sitter` AST + deterministic module/package resolution; `LanguageAdapter` trait remains extensible for future LSP enrichment).
- **No Phase B (AI/ML experiment runner) or Phase C (Meta-Harness / `evo-engram` bridge)** implementation yet.

### Anti-Goals (Failure Modes Even If It Compiles)
- **Context bombing:** Returning unbounded AST/graph payloads or hundreds of lines of green test logs to agents. Every read/verify tool MUST enforce explicit depth/node/byte caps with truncation metadata.
- **False-positive / blast-radius explosion:** Using ambiguous AST `call` edges to fail architectural rules or connect unrelated `new()`/`run()` methods across files.
- **Legacy-repo adoption friction:** Blocking unrelated edits on pre-existing violations, or requiring manual TOML authoring before the tool gives value.
- **Slow incremental loops:** Exceeding 500 ms for incremental re-index + `check-arch` on a ~1,000-file repository.
- **Unsafe global MCP execution:** Allowing an LLM caller to run arbitrary shell commands or create `.fascia/` state outside valid repositories / allowed roots.

---

## 3. Constraints

- **Implementation language:** Rust single binary (user-decided).
- **Local-first & git-friendly:** Optional `.fascia/config.toml` and `.fascia/baseline.json` are git-tracked; ephemeral `state.db*`, `index.lock`, and `artifacts/` are gitignored via auto-generated `.fascia/.gitignore`.
- **Provider-agnostic:** Zero assumptions about any specific LLM vendor or Layer 2 agent. Optional caller metadata (`--agent` or MCP `clientInfo.name`) is purely informational for the Evidence Ledger.
- **Environment note:** Target dev machine has `opencode`, `claude-adaption`, `antigravity`, `uv`, and `node` installed, but does not yet have `rustc`/`cargo`; Phase A setup will install the Rust toolchain via `rustup` as Step 0 of implementation.

---

## 4. Approaches Considered

| Approach | Core Stack | Trade-offs |
|---|---|---|
| **1. Python Core** | `uv`, `tree-sitter`, SQLite, FastMCP | Fast early prototyping and native alignment with Python AI/ML libraries for Phase B, but requires Python/`uv` in target repos and slower CLI startup (~100–250 ms) for frequent hooks. |
| **2. TypeScript/Bun Core** | Node/Bun, `web-tree-sitter` (WASM), SQLite, `@modelcontextprotocol/sdk` | Maturest MCP SDK and zero native C build friction, but requires JS runtime and adds cross-language friction for Phase B ML sandboxes. |
| **3. Rust Single Binary *(Selected)*** | Rust, native `tree-sitter`, `ignore`, `rusqlite` (bundled), `petgraph`, `clap`, `rmcp` | Millisecond-scale parallel AST parsing & hooks, zero runtime dependencies across polyglot repos, and cleaner subprocess supervision for Phase B anti-fabrication sandboxes (target Python/ML scripts stay isolated in repo venvs/containers). Trade-off: stricter upfront typing and slightly slower initial iteration. |

**Decision:** User selected **Approach 3 (Rust Single Binary)** and named the project **`fascia`**.

---

## 5. System Architecture (Phase A)

### 5.1 High-Level Component Layout

A single Cargo binary crate (`fascia`) with strict internal module boundaries (dogfooded via `.fascia/config.toml`):

```text
src/
├── main.rs              # Entrypoint: dispatches CLI commands or MCP stdio server
├── cli/                 # Clap command definitions & concise human/JSON formatters
├── mcp/                 # Global-capable rmcp stdio server with repo/root guardrails
├── config/              # Schema, zero-config defaults, validator & smart `init` detector
├── index/               # `ignore` walker, `blake3` delta, Package-Root Discovery, incremental indexer
│   └── languages/       # LanguageAdapter trait + Rust, TypeScript/JS, Python, Go adapters
├── graph/               # RepoGraph k-hop query, ToCS cognitive map, confidence-aware blast-radius
├── arch/                # Deterministic import-only conformance engine + baseline.json ratchet
├── verify/              # Deterministic Verification Kernel (process runner, timeout, 4KB tail, gate)
└── ledger/              # SQLite WAL schema (`state.db`), advisory `index.lock`, JSONL export
```

**Dogfooded Internal Architectural Rules:**
- `presentation` (`src/cli/**`, `src/mcp/**`): thin adapters; may depend on `domain` and `infra`, and **`cli` and `mcp` must never import each other**.
- `domain` (`src/index/**`, `src/graph/**`, `src/arch/**`, `src/verify/**`): unidirectional flow `index -> graph -> arch -> verify`; **never imports `presentation`**.
- `infra` (`src/config/**`, `src/ledger/**`): pure config and persistence; **never imports `domain` or `presentation`**.

### 5.2 On-Disk Layout in a Target Repository

```text
<repo-root>/
└── .fascia/
    ├── config.toml          # Optional, git-tracked (zero-config mode works without it)
    ├── baseline.json        # Optional, git-tracked (fingerprint ratchet for legacy repos)
    ├── .gitignore           # Auto-generated: ignores state.db*, index.lock, artifacts/
    ├── state.db             # Local SQLite (WAL mode): RepoGraph + Evidence Ledger
    ├── index.lock           # Local advisory lock serializing index writes across parallel agents
    └── artifacts/
        └── <run-id>/
            ├── <check>.stdout.log
            └── <check>.stderr.log
```

### 5.3 Configuration Schema (`.fascia/config.toml`) & Zero-Config Mode *(Our Call)*

- **Zero-Config Mode:** If `.fascia/config.toml` does not exist, `fascia` still runs `index`, `map`, `query`, `impact`, and `check-arch` (defaulting to `forbid_cycles` on `modules` when `--default-cycles` or no custom rules exist) without failing.
- **Smart `fascia init`:** Scans manifests (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`) to auto-populate `[project].languages`, `[verify.checks]` (e.g., `cargo test`/`clippy`, `pytest`, `go test`, `npm test`), and a commented starter `[architecture]` layout based on top-level source directories.

```toml
schema_version = 1

[project]
name = "fascia"
# Optional override (supported: "rust", "typescript", "python", "go"); auto-detected if omitted
# languages = ["rust"]

[index]
exclude = ["dist/**", "build/**", "target/**", "node_modules/**", ".venv/**"]
max_file_bytes = 1048576

[architecture]
include_tests = false # default: exclude test files & Rust #[cfg(test)] blocks from prod rules

[[architecture.layers]]
name = "presentation"
paths = ["src/cli/**", "src/mcp/**"]

[[architecture.layers]]
name = "domain"
paths = ["src/index/**", "src/graph/**", "src/arch/**", "src/verify/**"]

[[architecture.layers]]
name = "infra"
paths = ["src/config/**", "src/ledger/**"]

[[architecture.rules]]
id = "ARCH-001"
kind = "forbid_dependency" # forbid_dependency | allow_only_dependencies | forbid_boundary_bypass | forbid_cycles
from = "domain"
to = "presentation"
severity = "error"         # error | warn
adr = "docs/adr/0001-layered-core.md"
rationale = "Domain logic must remain independent of CLI/MCP presentation adapters."

[[architecture.rules]]
id = "ARCH-002"
kind = "forbid_cycles"
scope = "layers"           # layers | modules | files
severity = "error"
rationale = "Acyclic layer topology prevents architectural drift."

[[architecture.rules]]
id = "ARCH-003"
kind = "forbid_boundary_bypass"
module = "src/ledger/**"
public_entrypoints = ["src/ledger/mod.rs"]
severity = "error"
rationale = "Callers must go through ledger's public module surface."

[verify]
default_profile = "quick"
artifact_retention_runs = 100
max_excerpt_bytes = 4096

[[verify.checks]]
name = "test"
command = ["cargo", "test", "--quiet"]
profiles = ["quick", "full"]
timeout_secs = 300
required = true

[[verify.checks]]
name = "clippy"
command = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
profiles = ["full"]
timeout_secs = 180
required = true
```

**Config Validation Rules *(Our Call)*:**
- Overlapping `[[architecture.layers]]` globs are a **hard config validation error** (each file belongs to at most 1 layer, keeping `allow_only_dependencies` and `forbid_cycles(scope = "layers")` unambiguous).
- Under `allow_only_dependencies`, edges from a layered file to an unlayered internal file are violations unless `"unlayered"` is explicitly included in `to` (or `ignore_unlayered = true` is set on the rule).

### 5.4 RepoGraph, Incremental Indexing & Lightweight Package-Root Discovery

1. **Discovery & Concurrency:**
   - Walks the repo with `ignore` (respecting `.gitignore`, `.ignore`, `[index].exclude`).
   - Computes `blake3` hash + `mtime`/`size` per file; skips unchanged files, deletes removed files.
   - Writers acquire advisory lock `.fascia/index.lock`; SQLite runs in `WAL` mode with `busy_timeout = 5000ms` so parallel agents can execute read queries lock-free.
2. **Read vs. Write Freshness Policy *(Our Call)*:**
   - `map`, `query`, `impact`: **lock-free read-only** against `state.db` by default (guarantees zero writer contention across parallel agents). Each response includes `index_freshness: { stale_files_count, missing_index }`. Passing `--refresh` opts into incremental indexing first.
   - `check-arch` and `gate`: **auto-run incremental index** by default (opt-out `--no-index`) so conformance checks never silently validate stale edits.
3. **Lightweight Package-Root Discovery *(Our Call — Monorepo Pragmatism)*:**
   - Before resolving imports, `index` scans manifest files under `<repo-root>` (`Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml`) to build an in-memory map of `{ package_name -> package_root_dir }` and determine each file's owning package root.
   - Resolves intra-repo cross-package imports (Cargo workspace crates, JS/TS workspace packages + `tsconfig.json` baseUrl/paths best-effort, multi-`go.mod` modules, multi-root Python packages) as internal edges without replicating full bundler/compiler resolvers.
   - Unresolved third-party imports are explicitly marked `external = true`.
4. **Language Adapters & Edge Confidence *(Our Call)*:**
   - Initial adapters: **Rust** (`tree-sitter-rust`), **TypeScript/TSX/JavaScript** (`tree-sitter-typescript`, `tree-sitter-javascript`), **Python** (`tree-sitter-python`), **Go** (`tree-sitter-go`).
   - **Test-scope AST tagging:** Adapters tag `is_test = true` on test files (`*_test.go`, `*.test.*`, `*.spec.*`, `test_*.py`, `tests/**`) AND on in-file Rust `#[cfg(test)]` blocks/modules from Day 1. Tests stay in RepoGraph (for `impact`), while `check-arch` ignores `is_test = true` edges by default (`include_tests = false`).
   - **Edge confidence separation:**
     - `import` / `export` edges resolved to internal files carry `confidence = "exact"`.
     - `call` edges are only linked to symbols brought into scope via that file's imports (`confidence = "scoped"`) or explicitly tagged `confidence = "heuristic"`—preventing global name-collision explosions on methods like `new()`/`run()`.
5. **SQLite Schema (`state.db`):**
   - `files(id, path, language, package_root, module_path, layer_name, is_test, blake3, mtime_ns, size_bytes, loc, indexed_at)`
   - `symbols(id, file_id, name, qualified_name, kind, visibility, is_test, start_line, end_line)`
   - `edges(id, src_file_id, src_symbol_id, dst_file_id, dst_symbol_id, dst_raw, kind, confidence, is_test, external, line)` where `kind ∈ {import, call, export}` and `confidence ∈ {exact, scoped, heuristic}`.

### 5.5 ToCS Cognitive Map & Blast-Radius Analysis

- **Definition of "Module" *(Our Call)*:** Normalized relative directory path (e.g., `src/graph`, `packages/auth/src`), uniform across all four languages.
- **`map [--depth N] [--focus <path>] [--max-nodes M]`:**
  - `--depth N` (default `2`) controls directory-nesting aggregation depth; `--focus <path>` scopes the map to that subtree plus its direct 1-hop neighbors.
  - Reports modules/layers, file & symbol counts, inter-module import edge weights, top fan-in/fan-out hubs, detected cycles, and `truncated: bool` if capped by `--max-nodes` (default `50`).
- **`query <symbol|file> [--hops N] [--limit L]`:**
  - Bounded k-hop ego-graph (`--hops` default `1`, max `3`; `--limit` default `40` entries) returning exact file paths, line ranges, symbol kinds, incoming dependents, and outgoing dependencies with edge confidence labels.
- **`impact [--base <git-ref>] [paths...]`:**
  - Accepts explicit file/symbol paths or computes changed files from `git diff --name-only <base>` (default: working tree changes vs `HEAD`).
  - Runs reverse BFS over `exact` import edges (and optionally `scoped` call edges) to report: direct dependents (hop 1), bounded transitive dependents, impacted modules/layers, and impacted `is_test = true` test files.

### 5.6 Architectural Conformance Engine (`check-arch`)

- **100% Import-Deterministic:** Evaluates rules strictly on internal `kind = "import"` (and `export` re-export) edges with `external = false`, filtering out `is_test = true` unless `include_tests = true`. Never uses heuristic `call` edges to block builds.
- **Supported Rule Kinds:**
  1. `forbid_dependency`: flags edges where `src ∈ from` and `dst ∈ to`.
  2. `allow_only_dependencies`: flags edges where `src ∈ from` and `dst ∉ allowed_targets` (excluding intra-layer edges).
  3. `forbid_boundary_bypass`: flags edges from outside `module` targeting a file inside `module` not in `public_entrypoints`.
  4. `forbid_cycles`: Tarjan's SCC (`petgraph::algo::tarjan_scc`) at `scope ∈ {layers, modules, files}`, reporting minimal cycle paths.
- **Baseline Ratchet & Diff Semantics *(Our Call)*:**
  - Each violation computes a stable structural fingerprint: `blake3(rule_id | src_file | dst_file | cycle_nodes)` (intentionally **line-number independent** so editing line 200 of a legacy file never turns a preexisting violation on line 10 into a false `"new"` failure).
  - `fascia check-arch --update-baseline` writes active violation fingerprints to `.fascia/baseline.json`.
  - `--ratchet` (enabled automatically if `.fascia/baseline.json` exists, or explicitly forced) marks fingerprinted violations as `status = "preexisting"` (non-blocking) and fails only on `"new"` violations.
  - `--diff <git-ref>` additionally scopes reporting to violations touching files modified relative to `<git-ref>` (or cycles intersecting touched files).
  - Exit code: `0` if zero active `error`-severity `"new"` violations; `1` otherwise.

### 5.7 Deterministic Verification Kernel (`verify` & `gate`)

- Runs checks matching `--profile` (or `--check <name>`) in deterministic config order with per-check `timeout_secs`.
- **Short-circuit & `required = false` Policy *(Our Call)*:**
  - Runs **all** selected checks by default so agents get complete diagnostics in 1 round-trip (opt-in `--fail-fast` stops on first failure).
  - A failing `required = false` check records `status = "warn"` and does not fail overall `verdict = "pass"` (exit code `0`).
  - `gate` runs `index → check-arch → verify` and still runs `verify` even if `check-arch` fails (unless `--fail-fast` is passed), logging all diagnostics into a single `gate` run record; overall `gate` exits `1` if either `check-arch` or any required `verify` check fails.
- **Anti-Hallucination Evidence Receipt:** Captures full raw stdout/stderr to `.fascia/artifacts/<run-id>/`, computes `blake3` digests, records `git_head`, `git_dirty`, and `diff_hash`, and returns bounded excerpts (default ≤4 KB per stream) so green logs never flood agent context windows.

### 5.8 Evidence & Trace Ledger (`ledger`)

SQLite tables in `.fascia/state.db` (forward-compatible for Phase B `experiment` runs and Phase C `meta_eval` / `evo-engram` ingestion):
- `runs(run_id, kind, started_at, finished_at, duration_ms, git_head, git_dirty, diff_hash, caller_agent, profile, verdict, summary_json)` where `kind ∈ {index, check_arch, verify, gate}`.
- `run_checks(id, run_id, name, kind, status, exit_code, duration_ms, stdout_path, stderr_path, stdout_blake3, stderr_blake3, details_json)`.
- `run_violations(id, run_id, rule_id, severity, fingerprint, src_file, src_line, dst_file, status, message)`.

Supports `fascia ledger list [--limit N]`, `fascia ledger show <run-id>`, and `fascia ledger export --jsonl`.

### 5.9 CLI & Global-Capable MCP Surface

Every CLI command supports `--json`, `--repo <path>` (default: nearest git root or cwd), and `--agent <name>`.

| CLI Command | MCP Tool (`fascia mcp`) | Purpose |
|---|---|---|
| `fascia init` | *(CLI only)* | Auto-detect languages/checks, scaffold `.fascia/config.toml` & `.gitignore` |
| `fascia index [--full]` | `fascia_index` | Build or incrementally refresh RepoGraph |
| `fascia map [--depth N] [--focus P]` | `fascia_map` | Lock-free ToCS cognitive map + freshness status |
| `fascia query <target> [--hops N]` | `fascia_query` | Lock-free RepoGraph k-hop ego-graph localization |
| `fascia impact [--base REF] [paths...]` | `fascia_impact` | Lock-free blast-radius & impacted-test analysis |
| `fascia check-arch [--diff REF] [--ratchet]` | `fascia_check_arch` | Auto-index + deterministic Architectural Conformance Gate |
| `fascia verify [--profile P] [--check C]` | `fascia_verify` | Deterministic Verification Kernel with `blake3` receipt |
| `fascia gate [--base REF] [--profile P]` | `fascia_gate` | Combined atomic index + arch conformance + verification gate |
| `fascia ledger [list\|show\|export]` | `fascia_ledger_recent` | Read/export Evidence & Trace Ledger |

**Global MCP Guardrails *(Our Call)*:**
- `fascia mcp [--repo <default-dir>] [--allowed-root <dir>...]` can be registered once globally in OpenCode, claude-adaption, and Antigravity; every tool accepts an optional `repo` path (defaulting to startup `--repo`/cwd) backed by a small canonicalized per-repo SQLite handle cache.
- If `--allowed-root` is set, any `repo` outside canonicalized allowed roots is rejected.
- Read-only tools (`fascia_map`, `fascia_query`, `fascia_impact`, `fascia_ledger_recent`) never create `.fascia/` directories outside a valid git repository.
- `fascia_verify` and `fascia_gate` **only** execute check commands already declared in the target repo's `.fascia/config.toml`—never arbitrary shell commands from MCP tool arguments.

---

## 6. Decisions Made vs. Left to the Builder

### Decided by the User
- Project name: **`fascia`** (companion to existing `evo-engram`).
- Provider-agnostic, local-first Layer 3 harness (`CLI + MCP`), Rust single binary.
- Strict phased execution: Phase A (Architect + SWE) → complete tests/verification/review → Phase B (AI Engineer / Gome) → Phase C (`evo-engram` integration + Meta-Harness).
- Do NOT rebuild persistent memory (use `evo-engram` in Phase C).
- Local Layer 2 harness ecosystem available for cross-provider testing & development: `opencode`, `claude-adaption`, `antigravity`.

### Proposed Calls Made by Us (Please Check While Reviewing)
1. **Language adapters (Phase A):** Rust, TypeScript/TSX/JavaScript, Python, Go.
2. **Monorepo handling:** Lightweight Package-Root Discovery via manifest scanning (`Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml`).
3. **Global MCP with strict guardrails:** Optional `repo` parameter + `--allowed-root` + config-only command execution.
4. **Edge fidelity:** `check-arch` strictly import-based; `call` edges confidence-tagged (`scoped` / `heuristic`) to prevent false blast-radius explosions.
5. **Zero-config mode + smart `init`:** Read/cycle tools work immediately without TOML; `init` auto-detects manifests & checks.
6. **Ratchet baseline:** Line-number-independent violation fingerprints in `.fascia/baseline.json` (`--update-baseline`, `--ratchet`, `--diff <ref>`).
7. **Index freshness policy:** Lock-free read-only `map`/`query`/`impact` reporting `stale_files_count`; auto-incremental indexing on `check-arch`/`gate`.
8. **Test handling:** AST-tagged `is_test` (including Rust `#[cfg(test)]`) excluded from prod `check-arch` by default, retained in RepoGraph for `impact`.
9. **Module/layer semantics & gate flow:** Directory-level modules, non-overlapping layer globs, non-short-circuiting `verify`/`gate` by default (opt-in `--fail-fast`), `required = false` emits `warn` without failing exit code `0`.

### Explicitly Left to the Builder
- Exact Rust crate versions and feature flags (`rmcp`, `tree-sitter-*`, `rusqlite`, `petgraph`, `clap`, `ignore`, `blake3`, `globset`, `serde`, `toml`, `tokio`, `fs2`).
- Exact SQLite migration numbering and index definitions in `state.db`.
- Exact `tree-sitter` S-expression queries per language adapter and `tsconfig.json`/Python import-resolution edge details.
- Exact terminal formatting/colors and JSON field ordering (while preserving required contract fields above).
- Exact test-file naming heuristics for `impact`.

---

## 7. Phase A Verification & Acceptance Criteria

Phase A is complete and ready for code review (before moving to Phase B) only when ALL of the following pass:
1. **Unit & adapter tests:** Passing tests for all 4 language adapters (Rust, TS/JS, Python, Go), Lightweight Package-Root Discovery, AST `is_test` / `#[cfg(test)]` tagging, incremental re-indexing (add/modify/delete), confidence-aware k-hop & blast-radius bounds, ToCS map & Tarjan cycle detection, all 4 architectural rule kinds + `.fascia/baseline.json` ratchet & `--diff`, verification timeouts/exit codes/`blake3` digests/4 KB caps, and SQLite ledger + JSONL export.
2. **Polyglot & monorepo integration tests:** End-to-end CLI tests against multi-language & multi-package fixture repos verifying blast-radius accuracy, cross-package conformance blocking, and verification failure handling.
3. **MCP protocol & guardrail integration test:** Automated test spawning `fascia mcp` over stdio verifying MCP handshake (`initialize`), `tools/list`, live tool calls across multiple repos, `--allowed-root` rejection, and bounded structured outputs.
4. **Concurrent access test:** Parallel invocations of lock-free readers (`map`, `query`, `impact`) alongside an `index` write without `SQLITE_BUSY` failures.
5. **Performance check:** Incremental re-index + `check-arch` completes in `< 500 ms` on a synthetic 1,000-file repository.
6. **Self-dogfooding & cross-provider smoke test:** `fascia gate --profile full` passes cleanly on the `fascia` repository itself (`cargo test`, `cargo clippy --all-targets -- -D warnings`, and its own layered architecture rules), plus verified MCP connection smoke test on local harnesses (`opencode` / `claude-adaption` / `antigravity`).
