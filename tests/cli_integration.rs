mod common;

use std::fs;

use serde_json::Value;

use common::{
    create_clean_gate_repo, create_monorepo_with_arch_violation, create_polyglot_zero_config_repo,
    run_fascia,
};

#[test]
fn test_cli_zero_config_map_query_impact_and_exit_codes() {
    let dir = create_polyglot_zero_config_repo();
    let root = dir.path();

    // 1. fascia index (zero-config, no .fascia/config.toml)
    let index_out = run_fascia(root, &["index", "--json"]);
    assert_eq!(
        index_out.status.code(),
        Some(0),
        "fascia index failed: stderr={}",
        String::from_utf8_lossy(&index_out.stderr)
    );
    let index_json: Value =
        serde_json::from_slice(&index_out.stdout).expect("index stdout must be valid JSON");
    assert!(
        index_json["indexed_files"].as_u64().unwrap_or(0) >= 8,
        "expected >= 8 polyglot files indexed, got: {index_json}"
    );

    // 2. fascia map --json
    let map_out = run_fascia(root, &["map", "--json"]);
    assert_eq!(
        map_out.status.code(),
        Some(0),
        "fascia map failed: stderr={}",
        String::from_utf8_lossy(&map_out.stderr)
    );
    let map_json: Value =
        serde_json::from_slice(&map_out.stdout).expect("map stdout must be valid JSON");
    assert_eq!(map_json["index_freshness"]["missing_index"], Value::Bool(false));
    assert!(
        map_json["total_nodes"].as_u64().unwrap_or(0) >= 4,
        "expected >= 4 map nodes across polyglot repo, got: {map_json}"
    );
    assert!(map_json["nodes"].is_array());
    assert!(map_json["edges"].is_array());

    // 3. fascia query (both human and JSON)
    let query_human = run_fascia(root, &["query", "compute_answer"]);
    assert_eq!(
        query_human.status.code(),
        Some(0),
        "fascia query human failed: stderr={}",
        String::from_utf8_lossy(&query_human.stderr)
    );
    let query_human_text = String::from_utf8_lossy(&query_human.stdout);
    assert!(
        query_human_text.contains("rust_app/src/util.rs"),
        "expected human query output to mention rust_app/src/util.rs, got: {query_human_text}"
    );

    let query_json_out = run_fascia(root, &["query", "ts_app/src/math.ts", "--json"]);
    assert_eq!(
        query_json_out.status.code(),
        Some(0),
        "fascia query --json failed: stderr={}",
        String::from_utf8_lossy(&query_json_out.stderr)
    );
    let query_json: Value =
        serde_json::from_slice(&query_json_out.stdout).expect("query stdout must be valid JSON");
    assert!(query_json["matched_files"].is_array());
    assert!(
        query_json["matched_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("ts_app/src/math.ts")),
        "expected matched_files to include ts_app/src/math.ts, got: {query_json}"
    );

    // 4. fascia impact --json
    let impact_out = run_fascia(root, &["impact", "--json", "ts_app/src/math.ts"]);
    assert_eq!(
        impact_out.status.code(),
        Some(0),
        "fascia impact --json failed: stderr={}",
        String::from_utf8_lossy(&impact_out.stderr)
    );
    let impact_json: Value =
        serde_json::from_slice(&impact_out.stdout).expect("impact stdout must be valid JSON");
    assert!(
        impact_json["direct_dependents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"].as_str() == Some("ts_app/src/index.ts")),
        "expected ts_app/src/index.ts as direct dependent of math.ts, got: {impact_json}"
    );
}

#[test]
fn test_cli_monorepo_check_arch_blocks_violation_exit_1() {
    let dir = create_monorepo_with_arch_violation();
    let root = dir.path();

    // 1. Forbidden cross-package import blocks with exit 1 and includes ADR + rationale
    let check_out = run_fascia(root, &["check-arch", "--json"]);
    assert_eq!(
        check_out.status.code(),
        Some(1),
        "expected exit 1 on architecture violation; stdout={}, stderr={}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_json: Value =
        serde_json::from_slice(&check_out.stdout).expect("check-arch stdout must be valid JSON");
    assert_eq!(check_json["verdict"], Value::String("fail".to_string()));
    assert!(check_json["new_error_count"].as_u64().unwrap_or(0) >= 1);

    let violations = check_json["violations"]
        .as_array()
        .expect("violations array");
    let v = violations
        .iter()
        .find(|v| v["rule_id"].as_str() == Some("ARCH-CORE-NO-WEB"))
        .expect("expected ARCH-CORE-NO-WEB violation");
    assert_eq!(
        v["adr"].as_str(),
        Some("docs/adr/0002-core-isolation.md")
    );
    assert!(
        v["rationale"]
            .as_str()
            .unwrap_or("")
            .contains("Core domain packages")
    );

    // 2. --update-baseline snapshots current violations
    let update_out = run_fascia(root, &["check-arch", "--update-baseline", "--json"]);
    assert_eq!(
        update_out.status.code(),
        Some(0),
        "expected exit 0 on --update-baseline; stderr={}",
        String::from_utf8_lossy(&update_out.stderr)
    );
    let update_json: Value =
        serde_json::from_slice(&update_out.stdout).expect("update-baseline JSON");
    assert_eq!(update_json["baseline_updated"], Value::Bool(true));

    // 3. --ratchet passes with exit 0 when no new violations are introduced
    let ratchet_out = run_fascia(root, &["check-arch", "--ratchet", "--json"]);
    assert_eq!(
        ratchet_out.status.code(),
        Some(0),
        "expected exit 0 on --ratchet; stdout={}, stderr={}",
        String::from_utf8_lossy(&ratchet_out.stdout),
        String::from_utf8_lossy(&ratchet_out.stderr)
    );
    let ratchet_json: Value =
        serde_json::from_slice(&ratchet_out.stdout).expect("ratchet JSON");
    assert_eq!(ratchet_json["verdict"], Value::String("pass".to_string()));
    assert_eq!(ratchet_json["new_error_count"], Value::from(0));
    assert!(ratchet_json["preexisting_count"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn test_cli_gate_and_ledger_roundtrip() {
    let dir = create_clean_gate_repo();
    let root = dir.path();

    // 1. Run gate --json
    let gate_out = run_fascia(root, &["--agent", "cli-test-agent", "gate", "--json"]);
    assert_eq!(
        gate_out.status.code(),
        Some(0),
        "expected gate exit 0; stdout={}, stderr={}",
        String::from_utf8_lossy(&gate_out.stdout),
        String::from_utf8_lossy(&gate_out.stderr)
    );
    let gate_json: Value =
        serde_json::from_slice(&gate_out.stdout).expect("gate stdout must be valid JSON");
    assert_eq!(gate_json["verdict"], Value::String("pass".to_string()));
    let run_id = gate_json["run_id"]
        .as_str()
        .expect("gate report must include run_id")
        .to_string();

    // 2. ledger list --json
    let list_out = run_fascia(root, &["ledger", "list", "--json"]);
    assert_eq!(
        list_out.status.code(),
        Some(0),
        "ledger list failed: stderr={}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_json: Value =
        serde_json::from_slice(&list_out.stdout).expect("ledger list stdout must be valid JSON");
    let runs = list_json.as_array().expect("ledger list must be JSON array");
    assert!(
        runs.iter().any(|r| r["run_id"].as_str() == Some(&run_id)),
        "ledger list did not contain run_id {run_id}: {list_json}"
    );

    // 3. ledger show <run_id> --json
    let show_out = run_fascia(root, &["ledger", "show", &run_id, "--json"]);
    assert_eq!(
        show_out.status.code(),
        Some(0),
        "ledger show failed: stderr={}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_json: Value =
        serde_json::from_slice(&show_out.stdout).expect("ledger show stdout must be valid JSON");
    assert_eq!(show_json["run"]["run_id"].as_str(), Some(run_id.as_str()));
    assert_eq!(
        show_json["run"]["caller_agent"].as_str(),
        Some("cli-test-agent")
    );
    assert_eq!(show_json["checks"].as_array().unwrap().len(), 1);

    // 4. ledger export --jsonl
    let export_out = run_fascia(root, &["ledger", "export", "--jsonl"]);
    assert_eq!(
        export_out.status.code(),
        Some(0),
        "ledger export failed: stderr={}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let export_text = String::from_utf8(export_out.stdout).expect("utf-8 jsonl");
    let lines: Vec<&str> = export_text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "expected at least one JSONL line");
    let mut found = false;
    for line in lines {
        let parsed: Value = serde_json::from_str(line).expect("each JSONL line must be valid JSON");
        if parsed["run"]["run_id"].as_str() == Some(run_id.as_str()) {
            found = true;
        }
    }
    assert!(found, "exported JSONL did not contain run_id {run_id}");
}

#[test]
fn test_cli_invalid_config_exits_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    fs::create_dir_all(root.join(".fascia")).unwrap();
    fs::write(
        root.join(".fascia/config.toml"),
        r#"schema_version = 1

[[architecture.layers]]
name = "shared"
paths = ["src/shared/**"]

[[architecture.layers]]
name = "all_src"
paths = ["src/**"]
"#,
    )
    .unwrap();

    let out = run_fascia(root, &["check-arch", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 on overlapping layer globs; stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("overlap"),
        "expected stderr to mention overlapping layers, got: {stderr}"
    );
}
