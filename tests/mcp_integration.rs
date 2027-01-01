#[allow(dead_code)]
mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

use fascia::mcp::guard::resolve_guarded_repo;

struct McpStdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpStdioClient {
    fn spawn(cwd: &Path, extra_args: &[&str]) -> Self {
        let mut child = Command::new(common::fascia_bin())
            .current_dir(cwd)
            .arg("mcp")
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn fascia mcp");

        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout piped"));

        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_json(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).expect("serialize JSON-RPC");
        writeln!(self.stdin, "{line}").expect("write to MCP stdin");
        self.stdin.flush().expect("flush MCP stdin");
    }

    fn read_response(&mut self) -> Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .expect("read line from MCP stdout");
            assert!(n > 0, "MCP server closed stdout unexpectedly before replying");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("invalid JSON from MCP server: {e}\nraw: {trimmed}"));
            // Skip server-to-client notifications if any
            if val.get("id").is_none() {
                continue;
            }
            return val;
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let resp = self.read_response();
        assert_eq!(resp["id"], json!(id), "mismatched JSON-RPC response id");
        resp
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn initialize(&mut self, client_name: &str) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {
                    "name": client_name,
                    "version": "1.0.0"
                }
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "initialize returned error: {resp}"
        );
        self.notify("notifications/initialized", json!({}));
        resp
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
    }

    fn parse_tool_payload(resp: &Value) -> Value {
        assert!(
            resp.get("error").is_none(),
            "expected successful tool call, got JSON-RPC error: {resp}"
        );
        let result = &resp["result"];
        assert_ne!(
            result.get("isError").and_then(Value::as_bool),
            Some(true),
            "expected non-error tool result, got: {result}"
        );
        if let Some(structured) = result.get("structuredContent") {
            return structured.clone();
        }
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool content[0].text should be a string");
        serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("tool text is not valid JSON: {e}\nraw: {text}"))
    }

    fn is_mcp_error(resp: &Value) -> bool {
        resp.get("error").is_some()
            || resp["result"].get("isError").and_then(Value::as_bool) == Some(true)
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn setup_clean_rust_repo(root: &Path) {
    fs::create_dir_all(root.join("src/domain")).unwrap();
    fs::create_dir_all(root.join("src/app")).unwrap();
    fs::create_dir_all(root.join(".fascia")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"clean_mcp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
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
name = "clean_mcp"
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

[verify]
default_profile = "quick"

[[verify.checks]]
name = "smoke_echo"
command = ["echo", "mcp gate ok"]
profiles = ["quick", "full"]
timeout_secs = 10
required = true
"#,
    )
    .unwrap();

    common::init_git_repo(root);
    common::commit_all(root, "initial clean mcp repo");
}

fn setup_violation_ts_repo(root: &Path) {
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
        "export function renderView(): string { return 'ok'; }\n",
    )
    .unwrap();
    fs::write(
        root.join("packages/core/src/service.ts"),
        "import { renderView } from '../../web/src/view';\nexport const out = renderView();\n",
    )
    .unwrap();
    fs::write(
        root.join(".fascia/config.toml"),
        r#"schema_version = 1

[project]
name = "ts_violation_mcp"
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
"#,
    )
    .unwrap();

    common::init_git_repo(root);
    common::commit_all(root, "initial ts violation repo");
}

#[test]
fn test_mcp_stdio_handshake_list_tools_and_multi_repo_calls() {
    let sandbox = tempfile::tempdir().expect("tempdir");
    let repo_clean = sandbox.path().join("repo_clean");
    let repo_violation = sandbox.path().join("repo_violation");
    setup_clean_rust_repo(&repo_clean);
    setup_violation_ts_repo(&repo_violation);

    let allowed_arg = sandbox.path().to_str().expect("utf8 path");
    let mut client = McpStdioClient::spawn(sandbox.path(), &["--allowed-root", allowed_arg]);

    // 1. Handshake
    let init_resp = client.initialize("test-mcp-agent");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fascia");

    // 2. tools/list — assert all 8 fascia_* tools with valid JSON schemas and no shell command param
    let list_resp = client.request("tools/list", json!({}));
    assert!(
        list_resp.get("error").is_none(),
        "tools/list failed: {list_resp}"
    );
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools must be an array");

    let expected_tools = [
        "fascia_index",
        "fascia_map",
        "fascia_query",
        "fascia_impact",
        "fascia_check_arch",
        "fascia_verify",
        "fascia_gate",
        "fascia_ledger_recent",
    ];
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in &expected_tools {
        assert!(
            names.contains(expected),
            "missing expected tool '{expected}' in {names:?}"
        );
    }
    assert_eq!(names.len(), 8, "expected exactly 8 MCP tools, got {names:?}");

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        assert_eq!(
            schema["type"], "object",
            "tool {name} inputSchema must be object"
        );
        let props = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("tool {name} missing properties object"));
        assert!(
            props.contains_key("repo"),
            "tool {name} must accept optional `repo` parameter"
        );
        if name == "fascia_verify" || name == "fascia_gate" {
            for forbidden in ["command", "cmd", "shell", "args", "script"] {
                assert!(
                    !props.contains_key(forbidden),
                    "security violation: {name} must NEVER accept '{forbidden}'"
                );
            }
        }
    }

    // 3. Call fascia_index + fascia_map + fascia_query + fascia_impact on repo_clean
    let clean_str = repo_clean.to_str().unwrap();
    let idx_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_index", json!({ "repo": clean_str })),
    );
    assert!(
        idx_payload["indexed_files"].as_u64().unwrap_or(0) >= 3,
        "expected >= 3 indexed files, got {idx_payload}"
    );

    let map_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_map", json!({ "repo": clean_str, "depth": 2 })),
    );
    assert_eq!(map_payload["index_freshness"]["missing_index"], false);
    assert!(!map_payload["nodes"].as_array().unwrap().is_empty());

    let query_payload = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_query",
        json!({ "repo": clean_str, "target": "domain_value", "hops": 1 }),
    ));
    assert!(
        !query_payload["matched_symbols"].as_array().unwrap().is_empty(),
        "expected domain_value match in {query_payload}"
    );

    let impact_payload = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_impact",
        json!({ "repo": clean_str, "paths": ["src/domain/mod.rs"] }),
    ));
    let direct_paths: Vec<&str> = impact_payload["direct_dependents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert!(
        direct_paths.contains(&"src/app/mod.rs"),
        "expected src/app/mod.rs in direct_dependents, got {direct_paths:?}"
    );

    // 4. Call fascia_check_arch on repo_violation (second repo in the SAME MCP session!)
    let viol_str = repo_violation.to_str().unwrap();
    let arch_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_check_arch", json!({ "repo": viol_str })),
    );
    assert_eq!(arch_payload["verdict"], "fail");
    assert_eq!(arch_payload["new_error_count"], 1);
    assert_eq!(arch_payload["violations"][0]["rule_id"], "ARCH-CORE-NO-WEB");

    // 5. Call fascia_verify and fascia_gate on repo_clean
    let verify_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_verify", json!({ "repo": clean_str, "profile": "quick" })),
    );
    assert_eq!(verify_payload["verdict"], "pass");
    assert_eq!(verify_payload["checks"][0]["name"], "smoke_echo");

    let gate_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_gate", json!({ "repo": clean_str, "profile": "quick" })),
    );
    assert_eq!(gate_payload["verdict"], "pass");
    assert_eq!(gate_payload["arch"]["verdict"], "pass");
    assert_eq!(gate_payload["verify"]["verdict"], "pass");

    // 6. Call fascia_ledger_recent on repo_clean and verify caller_agent captured from clientInfo.name
    let ledger_payload = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_ledger_recent",
        json!({ "repo": clean_str, "limit": 10 }),
    ));
    let runs = ledger_payload["runs"]
        .as_array()
        .expect("runs should be an array");
    assert!(runs.len() >= 2, "expected verify + gate runs in ledger, got {runs:?}");
    assert!(
        runs.iter()
            .any(|r| r["kind"] == "gate" && r["caller_agent"] == "test-mcp-agent"),
        "expected gate run with caller_agent='test-mcp-agent', got {runs:?}"
    );
}

#[test]
fn test_review_focus_mcp_blocks_symlink_and_dotdot_escape() {
    let parent = tempfile::tempdir().expect("tempdir");
    let allowed_root = parent.path().join("allowed_root");
    let outside_repo = parent.path().join("outside_repo");
    fs::create_dir_all(&allowed_root).unwrap();
    setup_clean_rust_repo(&outside_repo);

    // Create symlink inside allowed_root pointing outside allowed_root
    #[cfg(unix)]
    let symlink_path = {
        let p = allowed_root.join("escape_link");
        std::os::unix::fs::symlink(&outside_repo, &p).expect("create symlink");
        p
    };

    // Direct unit check on resolve_guarded_repo
    let allowed_roots = vec![allowed_root.clone()];
    assert!(
        resolve_guarded_repo(Some("../outside_repo"), Some(&allowed_root), &allowed_roots, true)
            .is_err(),
        "resolve_guarded_repo must reject '..' escape"
    );
    #[cfg(unix)]
    assert!(
        resolve_guarded_repo(
            Some(symlink_path.to_str().unwrap()),
            Some(&allowed_root),
            &allowed_roots,
            true,
        )
        .is_err(),
        "resolve_guarded_repo must reject symlink escape"
    );

    // End-to-end MCP stdio check
    let mut client = McpStdioClient::spawn(
        &allowed_root,
        &["--allowed-root", allowed_root.to_str().unwrap()],
    );
    client.initialize("escape-tester");

    // Attempt `../outside_repo` via fascia_index
    let dotdot_resp = client.call_tool("fascia_index", json!({ "repo": "../outside_repo" }));
    assert!(
        McpStdioClient::is_mcp_error(&dotdot_resp),
        "expected MCP error for '../outside_repo', got: {dotdot_resp}"
    );

    // Attempt symlink escape via fascia_index and fascia_map
    #[cfg(unix)]
    {
        let sym_str = symlink_path.to_str().unwrap();
        let sym_index_resp = client.call_tool("fascia_index", json!({ "repo": sym_str }));
        assert!(
            McpStdioClient::is_mcp_error(&sym_index_resp),
            "expected MCP error for symlink escape on fascia_index, got: {sym_index_resp}"
        );

        let sym_map_resp = client.call_tool("fascia_map", json!({ "repo": sym_str }));
        assert!(
            McpStdioClient::is_mcp_error(&sym_map_resp),
            "expected MCP error for symlink escape on fascia_map, got: {sym_map_resp}"
        );
    }

    // Attempt direct absolute outside path via fascia_gate
    let abs_resp = client.call_tool(
        "fascia_gate",
        json!({ "repo": outside_repo.to_str().unwrap() }),
    );
    assert!(
        McpStdioClient::is_mcp_error(&abs_resp),
        "expected MCP error for outside absolute path, got: {abs_resp}"
    );

    // Outside repo must never have had state.db created or touched
    assert!(
        !outside_repo.join(".fascia").join("state.db").exists(),
        "escaped tool calls must never create state.db outside allowed_root"
    );
}

#[test]
fn test_review_focus_mcp_read_tool_does_not_create_fascia_in_non_git_dir() {
    let sandbox = tempfile::tempdir().expect("tempdir");
    let plain_dir = sandbox.path().join("plain_non_git_dir");
    fs::create_dir_all(plain_dir.join("src")).unwrap();
    fs::write(plain_dir.join("src/lib.rs"), "pub fn hello() {}\n").unwrap();

    let mut client = McpStdioClient::spawn(
        sandbox.path(),
        &["--allowed-root", sandbox.path().to_str().unwrap()],
    );
    client.initialize("readonly-tester");

    let plain_str = plain_dir.to_str().unwrap();

    // Read-only tools must succeed gracefully and NEVER create .fascia/
    let map_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_map", json!({ "repo": plain_str })),
    );
    assert_eq!(map_payload["index_freshness"]["missing_index"], true);
    assert!(
        !plain_dir.join(".fascia").exists(),
        "fascia_map must NEVER create .fascia/ in a non-git directory"
    );

    let query_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_query", json!({ "repo": plain_str, "target": "hello" })),
    );
    assert_eq!(query_payload["index_freshness"]["missing_index"], true);
    assert!(!plain_dir.join(".fascia").exists());

    let impact_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_impact", json!({ "repo": plain_str, "paths": ["src/lib.rs"] })),
    );
    assert_eq!(impact_payload["index_freshness"]["missing_index"], true);
    assert!(!plain_dir.join(".fascia").exists());

    let ledger_payload = McpStdioClient::parse_tool_payload(
        &client.call_tool("fascia_ledger_recent", json!({ "repo": plain_str })),
    );
    assert!(ledger_payload["runs"].as_array().unwrap().is_empty());
    assert!(!plain_dir.join(".fascia").exists());

    // Mutating tool on non-git dir must reject BEFORE creating .fascia/
    let index_resp = client.call_tool("fascia_index", json!({ "repo": plain_str }));
    assert!(
        McpStdioClient::is_mcp_error(&index_resp),
        "fascia_index must reject non-git directories, got: {index_resp}"
    );
    assert!(
        !plain_dir.join(".fascia").exists(),
        "rejected fascia_index must NEVER create .fascia/ in a non-git directory"
    );
}

#[test]
fn test_mcp_rejects_git_arg_injection_and_clamps_token_safety_params() {
    let sandbox = tempfile::tempdir().expect("tempdir");
    let repo = sandbox.path().join("repo_clean");
    setup_clean_rust_repo(&repo);

    let mut client = McpStdioClient::spawn(
        sandbox.path(),
        &["--allowed-root", sandbox.path().to_str().unwrap()],
    );
    client.initialize("hardening-tester");

    let repo_str = repo.to_str().unwrap();
    McpStdioClient::parse_tool_payload(&client.call_tool("fascia_index", json!({ "repo": repo_str })));

    // 1. Critical #1: Reject option-like base_ref in MCP tools and create no file.
    let sentinel = Path::new("/tmp/fascia-should-not-exist");
    let _ = fs::remove_file(sentinel);

    let impact_inj = client.call_tool(
        "fascia_impact",
        json!({ "repo": repo_str, "base_ref": "--output=/tmp/fascia-should-not-exist" }),
    );
    assert!(
        McpStdioClient::is_mcp_error(&impact_inj),
        "fascia_impact must reject option-like base_ref, got: {impact_inj}"
    );
    assert!(
        !sentinel.exists(),
        "git argument injection must NEVER create files"
    );

    let gate_inj = client.call_tool(
        "fascia_gate",
        json!({ "repo": repo_str, "base_ref": "--output=/tmp/fascia-should-not-exist" }),
    );
    assert!(
        McpStdioClient::is_mcp_error(&gate_inj),
        "fascia_gate must reject option-like base_ref, got: {gate_inj}"
    );
    assert!(
        !sentinel.exists(),
        "git argument injection via fascia_gate must NEVER create files"
    );

    // 2. Important #3: Clamp max_nodes, depth, limit, hops, and max_depth safely.
    let map_clamped = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_map",
        json!({ "repo": repo_str, "depth": 999, "max_nodes": 0 }),
    ));
    assert_eq!(map_clamped["depth"], 10);
    assert_eq!(map_clamped["truncated"], true);
    assert_eq!(map_clamped["nodes"].as_array().unwrap().len(), 1);

    let query_clamped = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_query",
        json!({ "repo": repo_str, "target": "domain_value", "hops": 99, "limit": 1_000_000 }),
    ));
    assert_eq!(query_clamped["hops"], 3);
    assert_eq!(query_clamped["limit"], 200);

    let impact_clamped = McpStdioClient::parse_tool_payload(&client.call_tool(
        "fascia_impact",
        json!({ "repo": repo_str, "paths": ["src/domain/mod.rs"], "max_depth": 999 }),
    ));
    assert_eq!(impact_clamped["max_depth"], 10);
}
