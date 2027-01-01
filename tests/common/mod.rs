use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

pub fn fascia_bin() -> &'static str {
    env!("CARGO_BIN_EXE_fascia")
}

pub fn run_fascia(repo_root: &Path, args: &[&str]) -> Output {
    Command::new(fascia_bin())
        .arg("--repo")
        .arg(repo_root)
        .args(args)
        .output()
        .expect("failed to execute fascia binary")
}

pub fn run_git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn init_git_repo(root: &Path) {
    run_git(root, &["init"]);
    run_git(root, &["config", "user.email", "test@fascia.local"]);
    run_git(root, &["config", "user.name", "Fascia Test"]);
}

pub fn commit_all(root: &Path, message: &str) {
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-m", message]);
}

/// Builds a polyglot git repository containing Rust, TypeScript, Python, and Go files
/// with NO `.fascia/config.toml` (zero-config mode).
pub fn create_polyglot_zero_config_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Rust package
    fs::create_dir_all(root.join("rust_app/src")).unwrap();
    fs::write(
        root.join("rust_app/Cargo.toml"),
        "[package]\nname = \"rust_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("rust_app/src/util.rs"),
        "pub fn compute_answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("rust_app/src/lib.rs"),
        "pub mod util;\nuse crate::util::compute_answer;\n\npub fn run_app() -> i32 {\n    compute_answer()\n}\n",
    )
    .unwrap();

    // TypeScript package
    fs::create_dir_all(root.join("ts_app/src")).unwrap();
    fs::write(
        root.join("ts_app/package.json"),
        "{\"name\": \"ts_app\", \"version\": \"1.0.0\"}\n",
    )
    .unwrap();
    fs::write(
        root.join("ts_app/src/math.ts"),
        "export function double(x: number): number {\n  return x * 2;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("ts_app/src/index.ts"),
        "import { double } from './math';\n\nexport const value = double(21);\n",
    )
    .unwrap();

    // Python package
    fs::create_dir_all(root.join("py_app/pkg")).unwrap();
    fs::write(root.join("py_app/pkg/__init__.py"), "").unwrap();
    fs::write(
        root.join("py_app/pkg/helper.py"),
        "def greet(name: str) -> str:\n    return f'hello {name}'\n",
    )
    .unwrap();
    fs::write(
        root.join("py_app/pkg/main.py"),
        "from pkg.helper import greet\n\ndef run() -> str:\n    return greet('fascia')\n",
    )
    .unwrap();

    // Go package
    fs::create_dir_all(root.join("go_app/internal/calc")).unwrap();
    fs::write(
        root.join("go_app/go.mod"),
        "module example.com/go_app\n\ngo 1.22\n",
    )
    .unwrap();
    fs::write(
        root.join("go_app/internal/calc/calc.go"),
        "package calc\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("go_app/main.go"),
        "package main\n\nimport \"example.com/go_app/internal/calc\"\n\nfunc main() {\n\t_ = calc.Add(1, 2)\n}\n",
    )
    .unwrap();

    init_git_repo(root);
    commit_all(root, "initial polyglot repo");
    dir
}

/// Builds a TypeScript monorepo git fixture with `packages/core` (layer: `core`)
/// and `packages/web` (layer: `web`), where `core` is forbidden from importing `web`.
pub fn create_monorepo_with_arch_violation() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    fs::create_dir_all(root.join("packages/core/src")).unwrap();
    fs::create_dir_all(root.join("packages/web/src")).unwrap();
    fs::create_dir_all(root.join(".fascia")).unwrap();

    fs::write(
        root.join("packages/core/package.json"),
        "{\"name\": \"@acme/core\", \"version\": \"1.0.0\"}\n",
    )
    .unwrap();
    fs::write(
        root.join("packages/web/package.json"),
        "{\"name\": \"@acme/web\", \"version\": \"1.0.0\"}\n",
    )
    .unwrap();

    fs::write(
        root.join("packages/web/src/view.ts"),
        "export function renderView(): string {\n  return 'ok';\n}\n",
    )
    .unwrap();

    // Forbidden cross-package import: core -> web
    fs::write(
        root.join("packages/core/src/service.ts"),
        "import { renderView } from '../../web/src/view';\n\nexport function runService(): string {\n  return renderView();\n}\n",
    )
    .unwrap();

    fs::write(
        root.join(".fascia/config.toml"),
        r#"schema_version = 1

[project]
name = "acme-monorepo"
languages = ["typescript"]

[[architecture.layers]]
name = "core"
paths = ["packages/core/**"]

[[architecture.layers]]
name = "web"
paths = ["packages/web/**"]

[[architecture.rules]]
id = "ARCH-CORE-NO-WEB"
kind = "forbid_dependency"
from = "core"
to = "web"
severity = "error"
adr = "docs/adr/0002-core-isolation.md"
rationale = "Core domain packages must never depend on web UI packages."
"#,
    )
    .unwrap();

    init_git_repo(root);
    commit_all(root, "monorepo with forbidden core -> web import");
    dir
}

/// Builds a clean git repository with valid architecture rules and a fast verification check.
pub fn create_clean_gate_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    fs::create_dir_all(root.join("src/domain")).unwrap();
    fs::create_dir_all(root.join("src/app")).unwrap();
    fs::create_dir_all(root.join(".fascia")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"clean_gate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/domain/mod.rs"),
        "pub fn domain_value() -> i32 {\n    7\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/app/mod.rs"),
        "use crate::domain::domain_value;\n\npub fn app_value() -> i32 {\n    domain_value()\n}\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod app;\npub mod domain;\n").unwrap();

    fs::write(
        root.join(".fascia/config.toml"),
        r#"schema_version = 1

[project]
name = "clean_gate"
languages = ["rust"]

[[architecture.layers]]
name = "domain"
paths = ["src/domain/**"]

[[architecture.layers]]
name = "app"
paths = ["src/app/**"]

[[architecture.rules]]
id = "ARCH-001"
kind = "forbid_dependency"
from = "domain"
to = "app"
severity = "error"
adr = "docs/adr/0001-domain-pure.md"
rationale = "Domain must not depend on app."

[verify]
default_profile = "quick"

[[verify.checks]]
name = "smoke_echo"
command = ["echo", "fascia gate ok"]
profiles = ["quick", "full"]
timeout_secs = 10
required = true
"#,
    )
    .unwrap();

    init_git_repo(root);
    commit_all(root, "clean gate repo");
    dir
}
