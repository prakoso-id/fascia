# `fascia` Phase A Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `fascia`, a single static Rust binary implementing a provider-agnostic, local-first Layer 3 AI Harness (RepoGraph AST indexing, ToCS cognitive map & blast-radius analysis, deterministic import-only architectural conformance with baseline ratchet, deterministic verification kernel & atomic gate, SQLite WAL Evidence Ledger, CLI, and global-capable MCP stdio server).

**Architecture:** Single Cargo binary crate (`fascia`) split into three strictly layered internal zones enforced by self-dogfooding: `presentation` (`src/cli/`, `src/mcp/`), `domain` (`src/index/` -> `src/graph/` -> `src/arch/` -> `src/verify/`), and `infra` (`src/config/`, `src/ledger/`). Local state lives in `<repo>/.fascia/state.db` (SQLite WAL for lock-free concurrent reads from parallel agents, serialized writes via `.fascia/index.lock`) with raw verification logs in `.fascia/artifacts/<run-id>/`.

**Tech Stack:** Rust (stable, edition 2024), `tree-sitter` (`rust`, `typescript`, `javascript`, `python`, `go`), `ignore`, `blake3`, `petgraph`, `rusqlite` (bundled), `fs2`, `globset`, `serde`, `toml`, `serde_json`, `clap`, `rmcp` (stdio), `tokio`, `thiserror`, `anyhow`.

**Spec:** [2026-12-31-fascia-phase-a-design.md](file:///home/prakoso-dev/ai-harness/docs/superpowers/specs/2026-12-31-fascia-phase-a-design.md)

## Global Constraints

- Single static Rust binary named `fascia`; target repo directory is `.fascia/`; MCP tool prefix is `fascia_*`.
- Zero LLM calls or API keys inside `fascia` in Phase A (100% deterministic local engine).
- Internal architectural dogfooding rules: `cli` and `mcp` never import each other; `domain` (`index -> graph -> arch -> verify`) is acyclic and never imports `presentation`; `infra` (`config`, `ledger`) never imports `domain` or `presentation`.
- Token safety: `map` caps at `--max-nodes` (default 50), `query` caps at `--hops` (default 1, max 3) and `--limit` (default 40), `verify`/`gate` cap returned stdout/stderr excerpts at `max_excerpt_bytes` (default 4096 bytes) while writing full logs to `.fascia/artifacts/<run-id>/`.
- `check-arch` evaluates strictly deterministic internal `import`/`export` edges (`external = false`), excluding `is_test = true` edges by default (`include_tests = false`), and never uses `call` edges to block builds.
- Concurrency: SQLite runs in `WAL` mode with `busy_timeout = 5000ms`; writers take advisory `.fascia/index.lock`; `map`/`query`/`impact` remain lock-free read-only by default.
- MCP security: `fascia_verify` and `fascia_gate` ONLY execute checks declared in the target repo's `.fascia/config.toml` (never arbitrary shell commands from MCP args); `--allowed-root` rejects canonicalized path escapes.
- Performance acceptance target: incremental re-index + `check-arch` completes in `< 500 ms` on a synthetic 1,000-file repository.
- CLI exit codes: `0` pass, `1` conformance/verification failure, `2` config/usage/runtime error.

## Review Focus

1. **Binary, invalid-UTF8, or oversized (`> max_file_bytes`) files in target repos** -> `index` must skip them cleanly with a recorded skip count, never panic or abort indexing (tested in Task 3).
2. **Editing a legacy file shifts line numbers of a preexisting architectural violation** -> `check-arch --ratchet` must still classify the shifted violation as `preexisting` (non-blocking) via line-independent `blake3` fingerprints (tested in Task 7).
3. **Common method names (`new()`, `run()`, `parse()`) across unrelated modules** -> `impact` and `check-arch` must never explode blast radius or emit violations from unscoped heuristic call edges (tested in Tasks 6 & 7).
4. **Symlink or `..` path traversal in MCP `repo` argument escaping `--allowed-root`, or invoking read tools on a non-git directory** -> MCP must canonicalize paths before enforcing `--allowed-root` and reject escapes; read-only tools must never create `.fascia/` outside a valid git repo (tested in Task 10).
5. **Unborn/empty git repository (zero commits yet) or detached HEAD** -> `impact`, `verify`, and `gate` must handle missing `HEAD` gracefully (`git_head = None`) instead of crashing (tested in Tasks 6 & 8).

---

## File Map

```text
Cargo.toml
.fascia/config.toml
src/
├── main.rs                       # Entrypoint: parses CLI and dispatches commands or MCP server
├── lib.rs                        # Public module declarations for binary + integration tests
├── config/
│   ├── mod.rs                    # Config schema, zero-config loader, validator, repo root resolver
│   └── init.rs                   # Smart manifest detector & `.fascia/config.toml` + `.gitignore` scaffolder
├── ledger/
│   ├── mod.rs                    # StateDb (SQLite WAL), migrations, advisory IndexLock, artifacts
│   ├── models.rs                 # Shared DTOs for RepoGraph & Evidence Ledger rows + JSONL export
│   └── git.rs                    # Git metadata helper (HEAD, dirty flag, diff_hash, changed files)
├── index/
│   ├── mod.rs                    # Incremental indexer, blake3 delta, lock-free freshness check
│   ├── packages.rs               # Lightweight Package-Root Discovery (Cargo/npm/Go/Python manifests)
│   └── languages/
│       ├── mod.rs                # LanguageAdapter trait & language registry
│       ├── rust.rs               # tree-sitter-rust adapter + #[cfg(test)] AST scope tagging
│       ├── go.rs                 # tree-sitter-go adapter + go.mod resolution + *_test.go tagging
│       ├── typescript.rs         # tree-sitter-typescript/js adapter + barrel/tsconfig/package resolution
│       └── python.rs             # tree-sitter-python adapter + src/__init__.py resolution
├── graph/
│   ├── mod.rs                    # Re-exports + shared graph loader from StateDb
│   ├── map.rs                    # ToCS cognitive map (depth contraction, focus, hubs, cycles, caps)
│   ├── query.rs                  # RepoGraph k-hop ego-graph localization (confidence-labeled, capped)
│   └── impact.rs                 # Git diff + reverse-BFS blast-radius & impacted-test discovery
├── arch/
│   ├── mod.rs                    # Conformance evaluator (4 rule kinds) + check_arch orchestration
│   └── baseline.rs               # Line-independent violation fingerprinting, baseline.json & ratchet/diff
└── verify/
    └── mod.rs                    # Subprocess runner (timeout, blake3 digest, 4KB tail) + atomic gate
├── cli/
│   ├── mod.rs                    # Clap definitions & command dispatcher
│   └── format.rs                 # Concise human text & strict JSON output formatters
└── mcp/
    ├── mod.rs                    # rmcp stdio server, tool definitions, repo handle cache
    └── guard.rs                  # Canonicalized --allowed-root & git-repo boundary guardrails
tests/
├── common/mod.rs                 # Temp git repo & polyglot fixture builders
├── cli_integration.rs            # End-to-end CLI tests across polyglot & monorepo fixtures
├── mcp_integration.rs            # Live stdio JSON-RPC MCP handshake, tools & guardrail tests
├── concurrency_and_perf.rs       # Parallel WAL reader/writer test + 1,000-file <500ms benchmark
```

---

### Task 1: Toolchain Setup, Cargo Crate, Config Schema & Smart `init`

**Files:**
- Create: `Cargo.toml`, `src/lib.rs`, `src/main.rs`, `src/config/mod.rs`, `src/config/init.rs`
- Test: `src/config/mod.rs` (unit tests), `src/config/init.rs` (unit tests)

**Interfaces:**
- Consumes: none (foundation task)
- Produces:
  - `pub struct Config { pub schema_version: u32, pub project: ProjectConfig, pub index: IndexConfig, pub architecture: ArchitectureConfig, pub verify: VerifyConfig }`
  - `pub enum RuleKind { ForbidDependency, AllowOnlyDependencies, ForbidBoundaryBypass, ForbidCycles }`
  - `pub enum Severity { Error, Warn }`
  - `pub enum CycleScope { Layers, Modules, Files }`
  - `pub fn resolve_repo_root(explicit: Option<&Path>) -> Result<RepoRoot>` (returns `{ root: PathBuf, is_git_repo: bool }`)
  - `pub fn load_config(repo_root: &Path) -> Result<LoadedConfig>` (returns `{ config: Config, zero_config: bool, config_path: PathBuf }`)
  - `pub fn validate_config(config: &Config) -> Result<()>`
  - `pub fn init_repo(repo_root: &Path, force: bool) -> Result<InitReport>`

- [ ] **Step 1: Install Rust stable toolchain (if missing) and initialize git + Cargo project**

Run:
```bash
if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  export PATH="$HOME/.cargo/bin:$PATH"
fi
rustc --version && cargo --version
git init -b main
```
Expected: `rustc` and `cargo` print stable versions; git repository initialized on `main`.

- [ ] **Step 2: Create `Cargo.toml`, minimal `src/lib.rs`, and `src/main.rs` stub**

Configure `Cargo.toml` for package `fascia` (edition `2024`, binary `src/main.rs`, library `src/lib.rs`) with dependencies added cleanly via `cargo add` so Cargo resolves ABI-compatible `tree-sitter` grammar versions:
`clap` (`derive`), `serde` (`derive`), `serde_json`, `toml`, `thiserror`, `anyhow`, `globset`, `blake3`, `ignore`, `petgraph`, `rusqlite` (`bundled`), `fs2`, `chrono` (`serde`), `uuid` (`v4`), `tokio` (`full`), `rmcp` (`server`, `transport-io`, `macros`), `schemars`, `tree-sitter`, `tree-sitter-rust`, `tree-sitter-typescript`, `tree-sitter-javascript`, `tree-sitter-python`, `tree-sitter-go`, and dev-dependency `tempfile`.

Run: `cargo check`
Expected: PASS (compiles empty crate and locks compatible versions in `Cargo.lock`).

- [ ] **Step 3: Write failing config & `init` tests in `src/config/mod.rs` and `src/config/init.rs`**

Tests to write:
- `test_zero_config_loads_defaults`: calling `load_config` on a temp dir without `.fascia/config.toml` succeeds with `zero_config == true`, `max_file_bytes == 1_048_576`, `include_tests == false`, `max_excerpt_bytes == 4096`.
- `test_validate_rejects_overlapping_layer_globs`: two layers whose globs both match a probe path (`src/shared/**` and `src/**`) return `Err` mentioning overlapping layers.
- `test_validate_rejects_unknown_layer_reference`: a `forbid_dependency` rule referencing nonexistent layer `"ghost"` returns `Err`.
- `test_validate_accepts_unlayered_keyword_in_allow_only`: `allow_only_dependencies` with `"unlayered"` in `to` validates cleanly.
- `test_init_autodetects_rust_and_python_manifests`: temp repo containing `Cargo.toml` and `pyproject.toml` produces `.fascia/config.toml` with detected checks (`cargo test`, `pytest`) and `.fascia/.gitignore` ignoring `state.db*`, `index.lock`, `artifacts/`.

- [ ] **Step 4: Run config tests to verify they fail**

Run: `cargo test config::`
Expected: FAIL (unimplemented functions / missing types).

- [ ] **Step 5: Implement `src/config/mod.rs` and `src/config/init.rs`**

Implement the exact public types and functions in `Interfaces`. For overlapping-layer detection in `validate_config`, check pairwise glob overlap both statically (identical/prefix patterns) and via a helper `resolve_file_layer(&self, rel_path: &str) -> Result<Option<String>>` that errors if any actual indexed path matches `> 1` layer. Ensure `init_repo` never overwrites an existing `.fascia/config.toml` unless `force == true`.

- [ ] **Step 6: Run config tests and clippy**

Run: `cargo test config:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS (all config tests green, zero clippy warnings).

- [ ] **Step 7: Commit**

```bash
git add Cargo.toml Cargo.lock src/lib.rs src/main.rs src/config/
git commit -m "feat(config): initialize fascia crate, config schema, validation, and smart init"
```

---

### Task 2: SQLite WAL Storage, Advisory Locking & Evidence Ledger (`src/ledger/`)

**Files:**
- Create: `src/ledger/mod.rs`, `src/ledger/models.rs`
- Modify: `src/lib.rs`
- Test: `src/ledger/mod.rs` (unit tests)

**Interfaces:**
- Consumes: `crate::config` (none required directly; takes `&Path` for `repo_root` so `ledger` stays pure `infra`)
- Produces:
  - `pub struct StateDb` with:
    - `pub fn open_read_write(repo_root: &Path) -> Result<Self>` (ensures `.fascia/` + `.fascia/.gitignore`, enables `PRAGMA journal_mode = WAL`, `PRAGMA busy_timeout = 5000`, `PRAGMA foreign_keys = ON`, runs migrations)
    - `pub fn open_read_only(repo_root: &Path) -> Result<Option<Self>>` (returns `Ok(None)` if `.fascia/state.db` does not exist; NEVER creates `.fascia/` directory!)
    - `pub fn upsert_file(&mut self, file: &FileRecord, symbols: &[SymbolInput], edges: &[EdgeInput]) -> Result<i64>`
    - `pub fn delete_files_not_in(&mut self, keep_paths: &HashSet<String>) -> Result<usize>`
    - `pub fn list_files(&self) -> Result<Vec<FileRecord>>`
    - `pub fn list_symbols(&self) -> Result<Vec<SymbolRecord>>`
    - `pub fn list_edges(&self) -> Result<Vec<EdgeRecord>>`
    - `pub fn record_run(&mut self, run: &RunRecord, checks: &[RunCheckRecord], violations: &[RunViolationRecord]) -> Result<()>`
    - `pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>>`
    - `pub fn get_run(&self, run_id: &str) -> Result<Option<RunDetail>>`
    - `pub fn export_runs_jsonl(&self, writer: &mut dyn Write) -> Result<usize>`
  - `pub struct IndexLock` with `pub fn acquire(repo_root: &Path) -> Result<Self>` (advisory exclusive lock on `.fascia/index.lock` via `fs2`, auto-released on Drop)
  - `pub fn write_artifact(repo_root: &Path, run_id: &str, check_name: &str, stream: &str, bytes: &[u8]) -> Result<ArtifactReceipt>` (returns `{ path, blake3, byte_len }`)
  - `pub fn prune_artifacts(repo_root: &Path, retain_runs: usize) -> Result<usize>`
  - Models in `src/ledger/models.rs`: `EdgeKind`, `EdgeConfidence`, `FileRecord`, `SymbolRecord`, `EdgeRecord`, `RunKind`, `Verdict`, `RunRecord`, `RunCheckRecord`, `RunViolationRecord`, `RunDetail`, `ArtifactReceipt`.

- [ ] **Step 1: Write failing ledger tests in `src/ledger/mod.rs`**

Tests to write:
- `test_open_read_only_does_not_create_fascia_dir`: calling `StateDb::open_read_only` on a fresh temp dir returns `Ok(None)` and `.fascia` does not exist.
- `test_wal_mode_and_schema_tables_exist`: `open_read_write` sets `journal_mode == "wal"`, creates `.fascia/.gitignore`, and creates all 6 tables (`files`, `symbols`, `edges`, `runs`, `run_checks`, `run_violations`).
- `test_record_run_and_export_jsonl`: persists a `gate` run with 2 checks and 1 violation, verifies `list_runs`, `get_run`, and valid JSONL lines from `export_runs_jsonl`.
- `test_artifact_digest_and_pruning`: writes artifacts for 4 runs, verifies `blake3` matches actual bytes, prunes to `retain_runs = 2`, confirms oldest 2 artifact dirs are removed.
- `test_concurrent_wal_readers_during_locked_write`: spawns 4 reader threads querying `list_files` while a writer holds `IndexLock` and upserts 100 files; zero `SQLITE_BUSY` errors.

- [ ] **Step 2: Run ledger tests to verify they fail**

Run: `cargo test ledger::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/ledger/models.rs` and `src/ledger/mod.rs`**

Use parameterized SQL statements, foreign-key cascade deletes on `files` so deleting/replacing a file atomically replaces its `symbols` and `edges`, and SQLite transaction wrapping per batch. Ensure `open_read_only` opens with `OpenFlags::SQLITE_OPEN_READ_ONLY` + `busy_timeout = 5000` and never touches the filesystem if `state.db` is absent.

- [ ] **Step 4: Run ledger tests and clippy**

Run: `cargo test ledger:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/ledger/
git commit -m "feat(ledger): add SQLite WAL state store, advisory lock, artifacts, and Evidence Ledger"
```

---

### Task 3: Incremental Indexer, Lightweight Package-Root Discovery & Language Adapter Trait (`src/index/`)

**Files:**
- Create: `src/index/mod.rs`, `src/index/packages.rs`, `src/index/languages/mod.rs`
- Modify: `src/lib.rs`
- Test: `src/index/mod.rs`, `src/index/packages.rs`

**Interfaces:**
- Consumes: `crate::config::{Config, validate_config}`, `crate::ledger::{StateDb, IndexLock, models::*}`
- Produces:
  - `pub trait LanguageAdapter: Send + Sync`:
    - `fn language_id(&self) -> &'static str`
    - `fn extensions(&self) -> &'static [&'static str]`
    - `fn extract(&self, rel_path: &str, source: &str, ctx: &ResolveContext) -> Result<ExtractedFile>`
  - `pub struct PackageRegistry` with:
    - `pub fn discover(repo_root: &Path, exclude: &[String]) -> Result<Self>`
    - `pub fn owning_package(&self, rel_path: &str) -> Option<&PackageInfo>`
    - `pub fn resolve_package_root(&self, language: &str, pkg_name: &str) -> Option<&str>`
  - `pub struct IndexSummary { pub total_files: usize, pub indexed_files: usize, pub skipped_unchanged: usize, pub skipped_unreadable_or_large: usize, pub removed_files: usize, pub duration_ms: u64 }`
  - `pub struct IndexFreshness { pub missing_index: bool, pub stale_files_count: usize }`
  - `pub fn index_repo(repo_root: &Path, config: &Config, full: bool) -> Result<IndexSummary>`
  - `pub fn compute_freshness(repo_root: &Path, config: &Config, db: Option<&StateDb>) -> Result<IndexFreshness>`

- [ ] **Step 1: Write failing tests for PackageRegistry, incremental indexing, and Review Focus #1**

Tests to write:
- `test_package_discovery_monorepo_manifests`: temp repo with `crates/core/Cargo.toml` (`name = "my-core"`), `packages/ui/package.json` (`name = "@acme/ui"`), `services/auth/go.mod` (`module github.com/acme/auth`), `ml/eval/pyproject.toml` (`name = "eval-kit"`) resolves every package name to its relative directory and maps nested files to their owning package.
- `test_incremental_index_skips_unchanged_and_removes_deleted`: runs `index_repo` twice with a stub/mock adapter; second run reports `indexed_files == 0, skipped_unchanged > 0`; modifying 1 file re-indexes only that 1 file; deleting 1 file reports `removed_files == 1`.
- `test_review_focus_skips_binary_invalid_utf8_and_oversized_files` *(Review Focus #1)*: repo containing a file larger than `max_file_bytes` and a file with invalid UTF-8 binary bytes (`[0xff, 0xfe, 0x00]`) completes indexing with `Ok`, increments `skipped_unreadable_or_large == 2`, and still indexes valid files cleanly.
- `test_compute_freshness_detects_missing_and_stale_files`: returns `missing_index == true` before indexing, `stale_files_count == 0` right after indexing, and `stale_files_count == 1` after modifying one source file without touching `.fascia/`.

- [ ] **Step 2: Run index tests to verify they fail**

Run: `cargo test index::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/index/packages.rs`, `src/index/languages/mod.rs`, and `src/index/mod.rs`**

Use `ignore::WalkBuilder` respecting `.gitignore` + `.ignore` + `config.index.exclude`. Compute `blake3` hash for candidate files; skip files exceeding `config.index.max_file_bytes` or failing `String::from_utf8` (incrementing `skipped_unreadable_or_large`). Hold `IndexLock::acquire(repo_root)` during `index_repo` writes; keep `compute_freshness` strictly lock-free read-only. Perform a 2-pass resolution inside `index_repo`: pass 1 discovers all tracked files + `PackageRegistry`, pass 2 parses changed files with `ResolveContext` (known repo file set + `PackageRegistry`) and resolves internal `dst_file` paths vs `external = true`, assigns `module_path` (normalized parent dir) and `layer_name` (validating no overlapping layer globs).

- [ ] **Step 4: Run index tests and clippy**

Run: `cargo test index:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/index/
git commit -m "feat(index): add incremental indexer, package-root discovery, and LanguageAdapter trait"
```

---

### Task 4: Rust & Go Language Adapters (`src/index/languages/rust.rs`, `go.rs`)

**Files:**
- Create: `src/index/languages/rust.rs`, `src/index/languages/go.rs`
- Modify: `src/index/languages/mod.rs` (register Rust and Go adapters)
- Test: `src/index/languages/rust.rs`, `src/index/languages/go.rs`

**Interfaces:**
- Consumes: `crate::index::languages::{LanguageAdapter, ResolveContext, ExtractedFile}`
- Produces:
  - `pub struct RustAdapter;` implementing `LanguageAdapter` (`language_id = "rust"`, extensions `["rs"]`)
  - `pub struct GoAdapter;` implementing `LanguageAdapter` (`language_id = "go"`, extensions `["go"]`)

- [ ] **Step 1: Write failing unit tests for Rust and Go adapters**

Tests to write:
- `test_rust_resolves_mod_crate_super_workspace_and_external`: parses Rust files with `mod sub;`, `use crate::ledger::StateDb;`, `use super::helper;`, `use my_workspace_crate::Foo;`, and `use serde::Serialize;`; asserts internal paths resolve with `external == false, confidence == Exact` and `serde` resolves with `external == true`.
- `test_rust_cfg_test_ast_tagging`: parses a single `.rs` file having production `use crate::ledger::StateDb;` at top and `#[cfg(test)] mod tests { use crate::cli::Args; fn test_it() {} }` at bottom; asserts top edge has `is_test == false` while edges & symbols inside `#[cfg(test)]` have `is_test == true`.
- `test_rust_scoped_vs_heuristic_calls`: asserts a call to an imported symbol gets `EdgeConfidence::Scoped`, whereas an unimported method call `obj.new()` gets `EdgeConfidence::Heuristic`.
- `test_go_resolves_module_imports_external_and_test_files`: parses Go files under a `go.mod` (`module github.com/acme/svc`) importing `"github.com/acme/svc/internal/auth"`, `"fmt"`, and `"github.com/stretchr/testify/assert"`; asserts internal package resolves to matching repo files (`external == false, confidence == Exact`), stdlib/third-party are `external == true`, and `auth_test.go` tags `file.is_test == true` and all its edges `is_test == true`.

- [ ] **Step 2: Run Rust & Go adapter tests to verify they fail**

Run: `cargo test index::languages::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/index/languages/rust.rs` and `src/index/languages/go.rs` and register in `mod.rs`**

Use `tree-sitter::Parser` + `TreeCursor` walks (avoid fragile string regexes):
- **Rust:** track `in_cfg_test` bool while descending AST whenever an item is preceded by an attribute containing `cfg(test)`. Extract `mod_item` (resolving `<dir>/<name>.rs` or `<dir>/<name>/mod.rs`), `use_declaration` (expanding scoped/list/renamed trees for `crate::`, `super::`, `self::`, and workspace crate roots from `ResolveContext::packages`), symbol definitions (`function_item`, `struct_item`, `enum_item`, `trait_item`), and call expressions (checking imported symbol names for `Scoped` vs `Heuristic`).
- **Go:** tag `is_test = rel_path.ends_with("_test.go")`, extract `import_spec` paths, resolve paths matching any discovered `go.mod` module prefix to the target directory's non-test `.go` files (picking deterministic representative / all package files), extract `function_declaration`, `method_declaration`, `type_spec`, and scoped calls.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test index:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/index/languages/
git commit -m "feat(index): add tree-sitter Rust and Go language adapters with AST test tagging"
```

---

### Task 5: TypeScript/JS & Python Language Adapters (`src/index/languages/typescript.rs`, `python.rs`)

**Files:**
- Create: `src/index/languages/typescript.rs`, `src/index/languages/python.rs`
- Modify: `src/index/languages/mod.rs` (register TS/TSX/JS and Python adapters)
- Test: `src/index/languages/typescript.rs`, `src/index/languages/python.rs`

**Interfaces:**
- Consumes: `crate::index::languages::{LanguageAdapter, ResolveContext, ExtractedFile}`
- Produces:
  - `pub struct TypeScriptAdapter;` (`language_id = "typescript"`, extensions `["ts", "tsx", "js", "jsx", "mjs", "cjs"]`)
  - `pub struct PythonAdapter;` (`language_id = "python"`, extensions `["py"]`)

- [ ] **Step 1: Write failing unit tests for TypeScript/JS and Python adapters**

Tests to write:
- `test_ts_resolves_relative_barrel_tsconfig_alias_workspace_and_external`: tests `./utils` -> `src/utils.ts`, `./components` -> `src/components/index.ts` (barrel), `@/core/auth` via `tsconfig.json` `paths`, `@acme/ui` via monorepo `package.json`, `export { foo } from "./bar"` (`EdgeKind::Export`), and `"react"` (`external == true`).
- `test_tsx_and_test_file_tagging`: parses `.tsx` JSX component without syntax error; marks `auth.test.ts` and `auth.spec.tsx` as `is_test == true`.
- `test_python_resolves_relative_package_init_src_layout_and_external`: tests `from .helpers import calc`, `from ..core import Engine`, `import mypkg.service` under `src/mypkg/service.py` and `mypkg/__init__.py`, plus `import os` / `import numpy` (`external == true`).
- `test_python_test_file_tagging`: marks `test_auth.py`, `auth_test.py`, and `tests/unit/foo.py` as `is_test == true`.

- [ ] **Step 2: Run TS/JS & Python adapter tests to verify they fail**

Run: `cargo test index::languages::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/index/languages/typescript.rs` and `src/index/languages/python.rs` and register in `mod.rs`**

- **TypeScript/JS:** select grammar by extension (`LANGUAGE_TSX` for `.tsx`, `LANGUAGE_TYPESCRIPT` for `.ts`, `LANGUAGE_JAVASCRIPT` for `.js`/`.jsx`/`.mjs`/`.cjs`). Extract static `import`, `export ... from`, and literal `require("...")`. Resolve relative paths trying `.ts`, `.tsx`, `.js`, `.jsx`, `/index.ts`, `/index.tsx`, `/index.js`; best-effort parse nearest `tsconfig.json` `compilerOptions.{baseUrl, paths}` (stripping comments/trailing commas safely); resolve monorepo workspace package names via `PackageRegistry`.
- **Python:** extract `import_statement`, `import_from_statement` (handling leading dots for relative imports), `function_definition`, `class_definition`, and scoped calls. Resolve absolute module paths against repo root, owning package root, and `src/` subdirectory (checking `<mod>.py` and `<mod>/__init__.py`).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test index:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/index/languages/
git commit -m "feat(index): add tree-sitter TypeScript/JS and Python language adapters"
```

---

### Task 6: RepoGraph Queries, ToCS Cognitive Map & Blast-Radius Analysis (`src/graph/`)

**Files:**
- Create: `src/ledger/git.rs`, `src/graph/mod.rs`, `src/graph/map.rs`, `src/graph/query.rs`, `src/graph/impact.rs`
- Modify: `src/lib.rs`, `src/ledger/mod.rs`
- Test: `src/ledger/git.rs`, `src/graph/map.rs`, `src/graph/query.rs`, `src/graph/impact.rs`

*(Architecture check: putting `git.rs` in `src/ledger/git.rs` (`infra`) means `graph`, `arch`, and `verify` all depend downward on `infra` — 100% faithful to our dogfooded layer rules!)*

**Interfaces:**
- Consumes: `crate::config::Config`, `crate::ledger::{StateDb, models::*, git::*}`, `crate::index::compute_freshness`
- Produces:
  - `crate::ledger::git::GitState { pub head: Option<String>, pub dirty: bool, pub diff_hash: String }`
  - `crate::ledger::git::inspect_git_state(repo_root: &Path) -> Result<GitState>`
  - `crate::ledger::git::changed_files_since(repo_root: &Path, base_ref: Option<&str>) -> Result<Vec<String>>`
  - `pub fn build_map(repo_root: &Path, config: &Config, opts: MapOptions) -> Result<CognitiveMap>` (`depth: usize` default 2, `focus: Option<String>`, `max_nodes: usize` default 50)
  - `pub fn query_graph(repo_root: &Path, config: &Config, opts: QueryOptions) -> Result<QueryResult>` (`target: String`, `hops: usize` clamped `1..=3`, `limit: usize` default 40)
  - `pub fn analyze_impact(repo_root: &Path, config: &Config, opts: ImpactOptions) -> Result<ImpactReport>` (`paths: Vec<String>`, `base_ref: Option<String>`, `max_depth: usize` default 5, `include_scoped_calls: bool` default true)

- [ ] **Step 1: Write failing tests for `git.rs`, `map`, `query`, and `impact` (including Review Focus #3 & #5)**

Tests to write:
- `test_review_focus_unborn_git_repo_graceful` *(Review Focus #5)*: empty `git init` repo with zero commits returns `GitState { head: None, .. }` and `changed_files_since(root, None)` returns untracked/staged files without crashing.
- `test_map_depth_focus_hubs_cycles_and_truncation`: indexed fixture with 6 modules and a 2-module cycle returns accurate edge weights, top fan-in/fan-out hubs, detected cycle, `--focus` scoping to subtree + 1-hop neighbors, and `truncated == true` when `max_nodes = 2`.
- `test_query_khop_bounds_and_confidence_labels`: queries a symbol/file with `hops = 1` vs `hops = 2`, verifies exact line ranges, respects `limit`, and preserves `EdgeConfidence` labels.
- `test_impact_reverse_bfs_and_impacted_tests`: changing `core.rs` finds direct dependent `service.rs`, transitive dependent `handler.rs`, impacted layers, and impacted test `tests/handler_test.rs`.
- `test_review_focus_heuristic_calls_do_not_explode_impact` *(Review Focus #3)*: two unrelated modules both define and call `new()` with no import edge between them; changing module A does NOT include module B in `analyze_impact`.

- [ ] **Step 2: Run graph tests to verify they fail**

Run: `cargo test graph:: && cargo test ledger::git::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/ledger/git.rs`, `src/graph/mod.rs`, `map.rs`, `query.rs`, `impact.rs`**

All three graph commands open `StateDb::open_read_only(repo_root)` (lock-free!) and attach `index_freshness` from `compute_freshness`. Never create `.fascia/` on read. For `map`, contract relative file paths to `depth` path segments (`src/index/languages/rust.rs` at depth 2 -> `src/index`) using `petgraph::DiGraph` + `tarjan_scc`. For `impact`, traverse reverse `Exact` import/export edges (plus `Scoped` call edges when enabled; strictly exclude `Heuristic` edges).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test graph:: && cargo test ledger:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/ledger/ src/graph/
git commit -m "feat(graph): add ToCS cognitive map, RepoGraph k-hop query, and blast-radius impact analysis"
```

---

### Task 7: Architectural Conformance Engine & Baseline Ratchet (`src/arch/`)

**Files:**
- Create: `src/arch/mod.rs`, `src/arch/baseline.rs`
- Modify: `src/lib.rs`
- Test: `src/arch/mod.rs`, `src/arch/baseline.rs`

**Interfaces:**
- Consumes: `crate::config::*`, `crate::ledger::{StateDb, models::*, git::changed_files_since}`, `crate::index::index_repo`
- Produces:
  - `pub struct Violation { pub rule_id: String, pub severity: Severity, pub fingerprint: String, pub src_file: String, pub src_line: Option<u32>, pub dst_file: Option<String>, pub cycle_nodes: Vec<String>, pub status: ViolationStatus, pub message: String, pub adr: Option<String>, pub rationale: Option<String> }`
  - `pub enum ViolationStatus { New, Preexisting }`
  - `pub struct ArchCheckOptions { pub auto_index: bool, pub diff_ref: Option<String>, pub ratchet: bool, pub update_baseline: bool, pub caller_agent: Option<String> }`
  - `pub struct ArchCheckReport { pub run_id: String, pub verdict: Verdict, pub violations: Vec<Violation>, pub new_error_count: usize, pub new_warn_count: usize, pub preexisting_count: usize, pub baseline_updated: bool }`
  - `pub fn check_architecture(repo_root: &Path, config: &Config, opts: ArchCheckOptions) -> Result<ArchCheckReport>`
  - `pub fn violation_fingerprint(rule_id: &str, src_file: &str, dst_file: Option<&str>, cycle_nodes: &[String]) -> String`

- [ ] **Step 1: Write failing conformance & ratchet tests (including Review Focus #2 & #3)**

Tests to write:
- `test_forbid_dependency_and_allow_only_with_unlayered`: verifies `forbid_dependency` blocks `domain -> presentation`; verifies `allow_only_dependencies` flags edges to unlayered internal files unless `"unlayered"` is listed or `ignore_unlayered == true`.
- `test_forbid_boundary_bypass_allows_public_entrypoint_and_blocks_internal`: allows external import of `src/ledger/mod.rs`, blocks external import of `src/ledger/models.rs`.
- `test_forbid_cycles_at_layers_and_modules_scope`: detects 2-node and 3-node SCC cycles deterministically and emits canonical sorted `cycle_nodes` for stable fingerprinting.
- `test_excludes_test_files_and_cfg_test_by_default`: violation inside `#[cfg(test)]` or `foo_test.go` is ignored when `include_tests == false` and flagged when `include_tests == true`.
- `test_review_focus_ratchet_line_independent_on_legacy_file_edit` *(Review Focus #2)*: creates legacy violation at line 10, runs `update_baseline = true` writing `.fascia/baseline.json`, prepends 50 blank lines shifting violation to line 60 and edits line 200; `check_architecture` with `ratchet = true` classifies shifted violation as `ViolationStatus::Preexisting` and returns `Verdict::Pass` (`new_error_count == 0`); introducing a second distinct violation returns `Verdict::Fail` (`new_error_count == 1`).
- `test_review_focus_call_edges_never_trigger_arch_violations` *(Review Focus #3)*: inserts a `Heuristic` / `Call` edge from `domain` to `presentation` with no `Import` edge; `check_architecture` returns `Verdict::Pass` (0 violations).
- `test_diff_ref_filters_to_touched_files`: filters reported violations to edges/cycles touching files changed vs `<git-ref>`.

- [ ] **Step 2: Run arch tests to verify they fail**

Run: `cargo test arch::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/arch/baseline.rs` and `src/arch/mod.rs`**

Filter edges strictly to `matches!(edge.kind, EdgeKind::Import | EdgeKind::Export) && !edge.external && (config.architecture.include_tests || !edge.is_test)`. Canonicalize cycle node lists (rotate cycle so lexicographically smallest node is first) before hashing into `violation_fingerprint`. Enable ratchet automatically whenever `.fascia/baseline.json` exists or `opts.ratchet == true`. Persist the check run and violations into `StateDb` Evidence Ledger.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test arch:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/arch/
git commit -m "feat(arch): add import-only conformance engine, Tarjan cycles, and baseline ratchet"
```

---

### Task 8: Deterministic Verification Kernel & Atomic Gate (`src/verify/`)

**Files:**
- Create: `src/verify/mod.rs`
- Modify: `src/lib.rs`
- Test: `src/verify/mod.rs`

**Interfaces:**
- Consumes: `crate::config::*`, `crate::ledger::{StateDb, write_artifact, prune_artifacts, models::*, git::inspect_git_state}`, `crate::arch::{check_architecture, ArchCheckOptions, ArchCheckReport}`
- Produces:
  - `pub struct VerifyOptions { pub profile: Option<String>, pub check_name: Option<String>, pub fail_fast: bool, pub caller_agent: Option<String> }`
  - `pub struct CheckExecutionResult { pub name: String, pub command: Vec<String>, pub required: bool, pub status: CheckStatus, pub exit_code: Option<i32>, pub timed_out: bool, pub duration_ms: u64, pub stdout_excerpt: String, pub stderr_excerpt: String, pub stdout_truncated: bool, pub stderr_truncated: bool, pub stdout_artifact: ArtifactReceipt, pub stderr_artifact: ArtifactReceipt }`
  - `pub struct VerifyReport { pub run_id: String, pub verdict: Verdict, pub git: GitState, pub profile: String, pub checks: Vec<CheckExecutionResult>, pub duration_ms: u64 }`
  - `pub struct GateOptions { pub profile: Option<String>, pub base_ref: Option<String>, pub ratchet: bool, pub fail_fast: bool, pub caller_agent: Option<String> }`
  - `pub struct GateReport { pub run_id: String, pub verdict: Verdict, pub git: GitState, pub arch: ArchCheckReport, pub verify: Option<VerifyReport>, pub duration_ms: u64 }`
  - `pub fn run_verify(repo_root: &Path, config: &Config, opts: VerifyOptions) -> Result<VerifyReport>`
  - `pub fn run_gate(repo_root: &Path, config: &Config, opts: GateOptions) -> Result<GateReport>`

- [ ] **Step 1: Write failing verification & gate tests (including Review Focus #5)**

Tests to write:
- `test_verify_pass_and_fail_records_blake3_receipts`: runs 2 shell/echo/true/false checks via config, verifies exit codes, `blake3` digests match `.fascia/artifacts/<run-id>/*.log`, and run is stored in `StateDb`.
- `test_verify_enforces_timeout_and_kills_child`: configures a check sleeping 10s with `timeout_secs = 1`; asserts `timed_out == true`, `status == CheckStatus::Timeout`, overall `Verdict::Timeout`, and returns within `< 3s`.
- `test_verify_truncates_100kb_output_to_4kb_excerpt`: check emits 100 KB to stdout; asserts `stdout_excerpt.len() <= 4096`, `stdout_truncated == true`, while the saved artifact on disk has the full 100 KB and matching `blake3`.
- `test_verify_required_false_emits_warn_without_failing_pass`: a failing `required = false` check alongside a passing `required = true` check produces `CheckStatus::Warn` and overall `Verdict::Pass`.
- `test_gate_runs_verify_even_when_arch_fails_unless_fail_fast`: on a repo with an architectural violation and a passing test check, `fail_fast = false` runs both and returns `Verdict::Fail` with `verify.is_some()`; `fail_fast = true` skips verify (`verify.is_none()`).
- `test_review_focus_verify_in_unborn_git_repo` *(Review Focus #5)*: succeeds cleanly with `git.head == None`.

- [ ] **Step 2: Run verify tests to verify they fail**

Run: `cargo test verify::`
Expected: FAIL.

- [ ] **Step 3: Implement `src/verify/mod.rs`**

Spawn child processes directly via `std::process::Command::new(&cmd[0]).args(&cmd[1..])` (no shell interpolation!), capture stdout/stderr on dedicated reader threads, poll with deadline for `timeout_secs` and call `child.kill()` + `child.wait()` on timeout. Slice tail excerpt cleanly on UTF-8 char boundaries up to `config.verify.max_excerpt_bytes`. Prune old artifacts using `config.verify.artifact_retention_runs`. Record unified `gate` run (containing both arch violations and verify check rows under the single `gate` `run_id`) in `StateDb`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test verify:: && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/verify/
git commit -m "feat(verify): add deterministic verification kernel, timeout handling, and atomic gate"
```

---

### Task 9: CLI Entrypoint & Polyglot Integration Tests (`src/cli/`, `src/main.rs`)

**Files:**
- Create: `src/cli/mod.rs`, `src/cli/format.rs`, `tests/common/mod.rs`, `tests/cli_integration.rs`
- Modify: `src/main.rs`, `src/lib.rs`
- Test: `tests/cli_integration.rs`

**Interfaces:**
- Consumes: `crate::config::*`, `crate::index::*`, `crate::graph::*`, `crate::arch::*`, `crate::verify::*`, `crate::ledger::*` (and dispatches `mcp` subcommand to `crate::mcp::run_mcp_server` stubbed until Task 10)
- Produces:
  - Complete `fascia` CLI binary supporting global flags `--repo <PATH>`, `--json`, `--agent <NAME>` and subcommands: `init`, `index [--full]`, `map [--depth N] [--focus P] [--max-nodes M] [--refresh]`, `query <TARGET> [--hops N] [--limit L] [--refresh]`, `impact [--base REF] [--refresh] [PATHS...]`, `check-arch [--diff REF] [--ratchet] [--update-baseline] [--no-index]`, `verify [--profile P] [--check C] [--fail-fast]`, `gate [--base REF] [--profile P] [--ratchet] [--fail-fast]`, `ledger [list --limit N | show <RUN_ID> | export --jsonl]`, `mcp [--allowed-root DIR...]`.

- [ ] **Step 1: Write failing end-to-end CLI integration tests in `tests/cli_integration.rs`**

Tests to write (using `tests/common/mod.rs` polyglot & monorepo git fixture builder):
- `test_cli_zero_config_map_query_impact_and_exit_codes`: runs `fascia index`, `fascia map --json`, `fascia query`, `fascia impact --json` on a polyglot repo (Rust + TS + Python + Go) with no `.fascia/config.toml`; asserts exit `0` and valid JSON schemas.
- `test_cli_monorepo_check_arch_blocks_violation_exit_1`: introduces forbidden cross-package import in a monorepo fixture, runs `fascia check-arch --json`, asserts exit `1`, ADR/rationale present; runs `--update-baseline` then `--ratchet`, asserts exit `0`.
- `test_cli_gate_and_ledger_roundtrip`: runs `fascia gate --json`, asserts exit `0`, then `fascia ledger list --json`, `fascia ledger show <run-id> --json`, and `fascia ledger export --jsonl`.
- `test_cli_invalid_config_exits_2`: overlapping layer globs in `.fascia/config.toml` exits with code `2`.

- [ ] **Step 2: Run CLI integration tests to verify they fail**

Run: `cargo test --test cli_integration`
Expected: FAIL.

- [ ] **Step 3: Implement `src/cli/mod.rs`, `src/cli/format.rs`, and `src/main.rs`**

Wire `clap` derive parser, dispatch to domain modules, map `Verdict::Pass` -> exit `0`, `Verdict::Fail | Verdict::Timeout` -> exit `1`, config/IO/usage errors -> exit `2`. Keep human output concise and scannable; emit single valid JSON document on stdout when `--json` is passed. (Leave `src/cli/` strictly decoupled from `src/mcp/` — `src/main.rs` owns the top-level dispatch to either `cli::run` or `mcp::run_stdio` so `cli` and `mcp` never import each other!)

- [ ] **Step 4: Run all tests and clippy**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/main.rs src/lib.rs src/cli/ tests/common/ tests/cli_integration.rs
git commit -m "feat(cli): implement full fascia CLI, JSON/human formatters, and polyglot integration tests"
```

---

### Task 10: Global-Capable MCP Server (`src/mcp/`), Guardrails, Perf/Concurrency Verification & Self-Dogfooding

**Files:**
- Create: `src/mcp/mod.rs`, `src/mcp/guard.rs`, `.fascia/config.toml`, `tests/mcp_integration.rs`, `tests/concurrency_and_perf.rs`
- Modify: `src/lib.rs`, `src/main.rs` (connect `mcp` command to `mcp::run_stdio`)
- Test: `tests/mcp_integration.rs`, `tests/concurrency_and_perf.rs`

**Interfaces:**
- Consumes: `crate::config::*`, `crate::index::*`, `crate::graph::*`, `crate::arch::*`, `crate::verify::*`, `crate::ledger::*`
- Produces:
  - `pub struct McpServerConfig { pub default_repo: Option<PathBuf>, pub allowed_roots: Vec<PathBuf> }`
  - `pub async fn run_stdio(cfg: McpServerConfig) -> Result<()>`
  - `pub fn resolve_guarded_repo(requested: Option<&str>, default_repo: Option<&Path>, allowed_roots: &[PathBuf], require_git_repo: bool) -> Result<PathBuf>`
  - 8 MCP tools via `rmcp`: `fascia_index`, `fascia_map`, `fascia_query`, `fascia_impact`, `fascia_check_arch`, `fascia_verify`, `fascia_gate`, `fascia_ledger_recent` (each accepts optional `repo: Option<String>` and returns bounded structured JSON; NONE accepts shell commands).

- [ ] **Step 1: Write failing MCP protocol, guardrail (Review Focus #4), concurrency & 1k-file perf tests**

Tests to write:
- `tests/mcp_integration.rs`:
  - `test_mcp_stdio_handshake_list_tools_and_multi_repo_calls`: spawns compiled `fascia mcp --allowed-root <tmp>` over stdio, sends MCP `initialize` + `notifications/initialized` + `tools/list`, asserts all 8 `fascia_*` tools are present with valid JSON schemas, calls `fascia_index`, `fascia_map`, `fascia_check_arch`, and `fascia_gate` across two separate temp repos in one MCP session.
  - `test_review_focus_mcp_blocks_symlink_and_dotdot_escape` *(Review Focus #4)*: attempts `repo: "../outside"` and a symlink inside `allowed_root` pointing outside `allowed_root`; asserts MCP returns an error and never accesses or creates `.fascia/` outside `allowed_root`.
  - `test_review_focus_mcp_read_tool_does_not_create_fascia_in_non_git_dir` *(Review Focus #4)*: calls `fascia_map` on a plain non-git directory; asserts `.fascia/` is NOT created.
- `tests/concurrency_and_perf.rs`:
  - `test_parallel_readers_with_concurrent_index_writer`: spawns 6 concurrent OS processes (`fascia map`, `fascia query`, `fascia impact`) while running `fascia index --full`; asserts zero failures / zero `SQLITE_BUSY`.
  - `test_incremental_index_and_check_arch_under_500ms_on_1000_files`: generates a synthetic 1,000-file polyglot repo, performs initial index, mutates 1 file, then times incremental `index` + `check-arch` and asserts elapsed time `< 500 ms` (in release build or `--release` test run).

- [ ] **Step 2: Run MCP & perf tests to verify they fail**

Run: `cargo test --test mcp_integration --test concurrency_and_perf`
Expected: FAIL.

- [ ] **Step 3: Implement `src/mcp/guard.rs`, `src/mcp/mod.rs`, wire `src/main.rs`, and create `.fascia/config.toml` for self-dogfooding**

Implement `resolve_guarded_repo` using `std::fs::canonicalize` on both `allowed_roots` and target `repo` BEFORE checking `starts_with` so symlinks and `..` cannot bypass root isolation. Implement the `rmcp` `ServerHandler` with all 8 tools delegating to `tokio::task::spawn_blocking` (so synchronous SQLite/tree-sitter work never blocks the async stdio transport). Create `.fascia/config.toml` enforcing `fascia`'s own 3-layer rules (`presentation`, `domain`, `infra`, `forbid_cycles`, `cli` vs `mcp` mutual exclusion, `domain` acyclic flow) plus `quick` (`cargo test --quiet`) and `full` (`cargo test --quiet` + `cargo clippy --all-targets -- -D warnings`).

- [ ] **Step 4: Run full verification suite, release 1k-file perf benchmark, and self-dogfooding gate**

Run:
```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo test --release --test concurrency_and_perf
cargo run --release -- gate --profile full --json
```
Expected: ALL tests PASS, zero clippy warnings, 1,000-file incremental benchmark `< 500 ms`, and `fascia gate --profile full` exits `0` with `verdict: "pass"` on its own repository!

- [ ] **Step 5: Commit**

```bash
git add src/mcp/ src/lib.rs src/main.rs .fascia/config.toml .fascia/.gitignore tests/mcp_integration.rs tests/concurrency_and_perf.rs
git commit -m "feat(mcp): add global-capable rmcp stdio server, guardrails, perf tests, and self-dogfooding gate"
```

---

## Self-Review Notes (Completed)
- **Spec coverage:** Every Phase A section (5.1–5.9) and Acceptance Criterion (#1–#6) maps directly to Tasks 1–10. Cross-provider local smoke test (`opencode` / `claude-adaption` / `antigravity`) is run as final post-Task-10 verification before closing Phase A.
- **Layer hygiene check:** Moving `git.rs` into `src/ledger/git.rs` (`infra`) prevents `graph` and `arch` from depending on `verify`, guaranteeing self-dogfooding passes cleanly in Task 10.
- **MCP/CLI isolation check:** `src/main.rs` dispatches to `cli` or `mcp` independently so `cli` and `mcp` never import each other.
