#[allow(dead_code)]
mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use fascia::arch::{ArchCheckOptions, check_architecture};
use fascia::config::load_config;
use fascia::index::index_repo;
use fascia::ledger::Verdict;

#[test]
fn test_parallel_readers_with_concurrent_index_writer() {
    let dir = common::create_polyglot_zero_config_repo();
    let root = dir.path();

    // Initial index so state.db exists in WAL mode
    let init_out = common::run_fascia(root, &["index", "--json"]);
    assert!(
        init_out.status.success(),
        "initial fascia index failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    // Run 2 rounds of 1 writer (`fascia index --full`) + 6 concurrent OS reader processes
    for round in 0..2 {
        let mut children = Vec::with_capacity(7);

        // Writer process
        let writer = Command::new(common::fascia_bin())
            .arg("--repo")
            .arg(root)
            .args(["index", "--full", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn writer");
        children.push(("writer:index --full", writer));

        // 6 concurrent reader OS processes
        let reader_cmds: [(&str, &[&str]); 6] = [
            ("reader:map#1", &["map", "--depth", "2", "--json"]),
            ("reader:map#2", &["map", "--depth", "3", "--json"]),
            ("reader:query#1", &["query", "compute_answer", "--json"]),
            ("reader:query#2", &["query", "double", "--json"]),
            (
                "reader:impact#1",
                &["impact", "rust_app/src/util.rs", "--json"],
            ),
            (
                "reader:impact#2",
                &["impact", "ts_app/src/math.ts", "--json"],
            ),
        ];

        for (label, args) in reader_cmds {
            let child = Command::new(common::fascia_bin())
                .arg("--repo")
                .arg(root)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn {label}: {e}"));
            children.push((label, child));
        }

        for (label, child) in children {
            let out = child
                .wait_with_output()
                .unwrap_or_else(|e| panic!("wait {label}: {e}"));
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);

            assert!(
                !stderr.contains("SQLITE_BUSY") && !stderr.contains("database is locked"),
                "round {round} {label} encountered SQLite lock contention:\nstderr: {stderr}"
            );
            assert!(
                out.status.success(),
                "round {round} {label} exited with {:?}\nstdout: {stdout}\nstderr: {stderr}",
                out.status.code()
            );
            let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
                panic!("round {round} {label} emitted invalid JSON: {e}\nstdout: {stdout}")
            });
            assert!(parsed.is_object(), "round {round} {label} expected JSON object");
        }
    }
}

fn generate_1000_file_polyglot_repo(root: &Path) {
    fs::create_dir_all(root.join("rust_pkg/src")).unwrap();
    fs::create_dir_all(root.join("ts_pkg/src")).unwrap();
    fs::create_dir_all(root.join("py_pkg")).unwrap();
    fs::create_dir_all(root.join("go_pkg")).unwrap();
    fs::create_dir_all(root.join(".fascia")).unwrap();

    // Rust package: 250 files (mod_000.rs .. mod_249.rs)
    fs::write(
        root.join("rust_pkg/Cargo.toml"),
        "[package]\nname = \"rust_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for i in 0..250 {
        let code = if i == 0 {
            "pub fn f_0() -> i32 { 0 }\n".to_string()
        } else {
            format!(
                "use crate::mod_{:03}::f_{};\npub fn f_{}() -> i32 {{ f_{}() + 1 }}\n",
                i - 1,
                i - 1,
                i,
                i - 1
            )
        };
        fs::write(root.join(format!("rust_pkg/src/mod_{i:03}.rs")), code).unwrap();
    }

    // TypeScript package: 250 files (mod_000.ts .. mod_249.ts)
    fs::write(
        root.join("ts_pkg/package.json"),
        "{\"name\": \"ts_pkg\", \"version\": \"1.0.0\"}\n",
    )
    .unwrap();
    for i in 0..250 {
        let code = if i == 0 {
            "export function ts0(): number { return 0; }\n".to_string()
        } else {
            format!(
                "import {{ ts{} }} from './mod_{:03}';\nexport function ts{}(): number {{ return ts{}() + 1; }}\n",
                i - 1,
                i - 1,
                i,
                i - 1
            )
        };
        fs::write(root.join(format!("ts_pkg/src/mod_{i:03}.ts")), code).unwrap();
    }

    // Python package: 250 files (mod_000.py .. mod_249.py)
    for i in 0..250 {
        let code = if i == 0 {
            "def py_0() -> int:\n    return 0\n".to_string()
        } else {
            format!(
                "from py_pkg.mod_{:03} import py_{}\n\ndef py_{}() -> int:\n    return py_{}() + 1\n",
                i - 1,
                i - 1,
                i,
                i - 1
            )
        };
        fs::write(root.join(format!("py_pkg/mod_{i:03}.py")), code).unwrap();
    }

    // Go package: 250 files across 250 subpackages (pkg_000 .. pkg_249)
    fs::write(
        root.join("go_pkg/go.mod"),
        "module example.com/go_pkg\n\ngo 1.22\n",
    )
    .unwrap();
    for i in 0..250 {
        let pkg_dir = root.join(format!("go_pkg/pkg_{i:03}"));
        fs::create_dir_all(&pkg_dir).unwrap();
        let code = if i == 0 {
            "package pkg_000\n\nfunc Go0() int { return 0 }\n".to_string()
        } else {
            format!(
                "package pkg_{i:03}\n\nimport \"example.com/go_pkg/pkg_{prev:03}\"\n\nfunc Go{i}() int {{ return pkg_{prev:03}.Go{prev}() + 1 }}\n",
                prev = i - 1
            )
        };
        fs::write(pkg_dir.join("file.go"), code).unwrap();
    }

    fs::write(
        root.join(".fascia/config.toml"),
        r#"schema_version = 1

[project]
name = "perf_1000"

[[architecture.layers]]
name = "rust"
paths = ["rust_pkg/**"]

[[architecture.layers]]
name = "ts"
paths = ["ts_pkg/**"]

[[architecture.layers]]
name = "py"
paths = ["py_pkg/**"]

[[architecture.layers]]
name = "go"
paths = ["go_pkg/**"]

[[architecture.rules]]
id = "PERF-NO-CROSS-LANG"
kind = "forbid_dependency"
from = "rust"
to = ["ts", "py", "go"]
severity = "error"

[[architecture.rules]]
id = "PERF-NO-CYCLES"
kind = "forbid_cycles"
scope = "modules"
severity = "error"
"#,
    )
    .unwrap();

    common::init_git_repo(root);
    common::commit_all(root, "synthetic 1000-file polyglot repo");
}

#[test]
fn test_incremental_index_and_check_arch_under_500ms_on_1000_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    generate_1000_file_polyglot_repo(root);

    let loaded = load_config(root).expect("load_config");

    // Initial full index of all 1,000 files
    let initial = index_repo(root, &loaded.config, false).expect("initial 1000-file index");
    assert_eq!(
        initial.indexed_files, 1000,
        "expected exactly 1000 indexed files, got {:?}",
        initial
    );

    // Mutate 1 single file
    fs::write(
        root.join("rust_pkg/src/mod_042.rs"),
        "use crate::mod_041::f_41;\npub fn f_42() -> i32 { f_41() + 42 }\n",
    )
    .unwrap();

    // Time incremental index + check_architecture on the 1,000-file repo
    let started = Instant::now();
    let report = check_architecture(
        root,
        &loaded.config,
        ArchCheckOptions {
            auto_index: true,
            diff_ref: None,
            ratchet: false,
            update_baseline: false,
            caller_agent: Some("perf-bench".to_string()),
            record_run: true,
        },
    )
    .expect("incremental check_architecture");
    let elapsed = started.elapsed();

    eprintln!(
        "[perf] 1000-file incremental index + check_architecture elapsed: {} ms (release={})",
        elapsed.as_millis(),
        !cfg!(debug_assertions)
    );

    assert_eq!(report.verdict, Verdict::Pass);
    assert!(report.violations.is_empty());

    // Strict < 500 ms SLA in release mode (`cargo test --release --test concurrency_and_perf`)
    #[cfg(not(debug_assertions))]
    assert!(
        elapsed < Duration::from_millis(500),
        "incremental index + check_arch on 1,000 files took {} ms (must be < 500 ms in release mode)",
        elapsed.as_millis()
    );

    // Sanity upper bound in debug builds so `cargo test` catches catastrophic regressions
    #[cfg(debug_assertions)]
    assert!(
        elapsed < Duration::from_millis(5000),
        "incremental index + check_arch on 1,000 files took {} ms in debug mode (expected < 5000 ms)",
        elapsed.as_millis()
    );
}
