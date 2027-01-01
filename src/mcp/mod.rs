pub mod guard;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::arch::{ArchCheckOptions, check_architecture};
use crate::config::load_config;
use crate::graph::{
    ImpactOptions, MapOptions, QueryOptions, analyze_impact, build_map, query_graph,
};
use crate::index::index_repo;
use crate::ledger::{RunRecord, StateDb};
use crate::verify::{GateOptions, VerifyOptions, run_gate, run_verify};

pub use guard::resolve_guarded_repo;

const MAX_MAP_DEPTH: usize = 10;
const MAX_MAP_NODES: usize = 200;
const MAX_QUERY_HOPS: usize = 3;
const MAX_QUERY_LIMIT: usize = 200;
const MAX_IMPACT_DEPTH: usize = 10;
const MAX_LEDGER_LIMIT: usize = 200;

/// Configuration for the Fascia MCP stdio server.
#[derive(Debug, Clone, Default)]
pub struct McpServerConfig {
    pub default_repo: Option<PathBuf>,
    pub allowed_roots: Vec<PathBuf>,
}

/// Runs the global-capable Fascia MCP server over stdio until the client disconnects.
pub async fn run_stdio(cfg: McpServerConfig) -> Result<()> {
    let server = FasciaMcpServer::new(cfg);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start fascia MCP stdio server")?;
    service
        .waiting()
        .await
        .context("fascia MCP stdio server terminated with error")?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct FasciaMcpServer {
    config: Arc<McpServerConfig>,
}

impl FasciaMcpServer {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Force full re-index of all files, ignoring cached BLAKE3 hashes (default: false)
    #[serde(default)]
    pub full: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MapParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Directory contraction depth (default: 2)
    #[serde(default)]
    pub depth: Option<usize>,
    /// Restrict map to a repository-relative path prefix
    #[serde(default)]
    pub focus: Option<String>,
    /// Maximum number of nodes to return (default: 50)
    #[serde(default)]
    pub max_nodes: Option<usize>,
    /// Incrementally refresh the index before building the map (default: false)
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Target file path, path substring, or symbol name
    pub target: String,
    /// Number of hops to traverse (clamped to 1..=3, default: 1)
    #[serde(default)]
    pub hops: Option<usize>,
    /// Maximum number of neighborhood nodes to return (default: 40)
    #[serde(default)]
    pub limit: Option<usize>,
    /// Incrementally refresh the index before querying (default: false)
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Explicit repository-relative paths to analyze (omit to use git changed files)
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Git base ref for diffing changed files when paths are omitted
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Maximum reverse-dependency traversal depth (default: 5)
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// Include scoped call edges in reverse impact traversal (default: true)
    #[serde(default)]
    pub include_scoped_calls: Option<bool>,
    /// Incrementally refresh the index before analyzing impact (default: false)
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckArchParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Restrict reported violations to files changed since git ref
    #[serde(default)]
    pub diff_ref: Option<String>,
    /// Enable baseline ratchet mode so only new violations fail (default: false)
    #[serde(default)]
    pub ratchet: Option<bool>,
    /// Write current violations to .fascia/baseline.json (default: false)
    #[serde(default)]
    pub update_baseline: Option<bool>,
    /// Automatically refresh the incremental index before checking (default: true)
    #[serde(default)]
    pub auto_index: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VerifyParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Configured verification profile name (defaults to config verify.default_profile)
    #[serde(default)]
    pub profile: Option<String>,
    /// Run only a single named verification check declared in .fascia/config.toml
    #[serde(default)]
    pub check_name: Option<String>,
    /// Stop running further checks after the first blocking failure (default: false)
    #[serde(default)]
    pub fail_fast: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GateParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Configured verification profile name (defaults to config verify.default_profile)
    #[serde(default)]
    pub profile: Option<String>,
    /// Git base ref for architecture diff filtering
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Enable baseline ratchet mode for architecture checks (default: false)
    #[serde(default)]
    pub ratchet: Option<bool>,
    /// Skip verification checks if architecture fails, and stop on first failing check (default: false)
    #[serde(default)]
    pub fail_fast: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LedgerRecentParams {
    /// Optional target repository path (must fall within configured allowed_roots)
    #[serde(default)]
    pub repo: Option<String>,
    /// Maximum number of recent runs to return (default: 20, max: 200)
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct LedgerRecentResponse {
    runs: Vec<RunRecord>,
}

fn caller_agent_from_peer(peer: &Peer<RoleServer>) -> Option<String> {
    let name = peer
        .peer_info()
        .map(|info| info.client_info.name.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "mcp".to_string());
    Some(name)
}

async fn run_blocking_tool<T, F>(
    config: Arc<McpServerConfig>,
    requested_repo: Option<String>,
    require_git_repo: bool,
    work: F,
) -> Result<CallToolResult, ErrorData>
where
    T: Serialize + Send + 'static,
    F: FnOnce(PathBuf) -> Result<T> + Send + 'static,
{
    let guarded = tokio::task::spawn_blocking(move || {
        resolve_guarded_repo(
            requested_repo.as_deref(),
            config.default_repo.as_deref(),
            &config.allowed_roots,
            require_git_repo,
        )
    })
    .await
    .map_err(|err| ErrorData::internal_error(format!("guard worker failed: {err}"), None))?;

    let repo_root = match guarded {
        Ok(path) => path,
        Err(err) => return Err(ErrorData::invalid_params(format!("{err:#}"), None)),
    };

    let outcome = tokio::task::spawn_blocking(move || work(repo_root))
        .await
        .map_err(|err| ErrorData::internal_error(format!("tool worker failed: {err}"), None))?;

    match outcome {
        Ok(payload) => {
            let value = serde_json::to_value(&payload).map_err(|err| {
                ErrorData::internal_error(
                    format!("failed to serialize tool response: {err}"),
                    None,
                )
            })?;
            Ok(CallToolResult::structured(value))
        }
        Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
            "{err:#}"
        ))])),
    }
}

#[tool_router]
impl FasciaMcpServer {
    #[tool(
        name = "fascia_index",
        description = "Incrementally (or fully) index repository files, symbols, and dependency edges into .fascia/state.db."
    )]
    pub async fn fascia_index(
        &self,
        Parameters(params): Parameters<IndexParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let full = params.full.unwrap_or(false);
        run_blocking_tool(self.config.clone(), params.repo, true, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            index_repo(&repo_root, &loaded.config, full)
        })
        .await
    }

    #[tool(
        name = "fascia_map",
        description = "Build a bounded contracted cognitive map of the repository architecture (read-only unless refresh=true)."
    )]
    pub async fn fascia_map(
        &self,
        Parameters(params): Parameters<MapParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let refresh = params.refresh.unwrap_or(false);
        let depth = params.depth.unwrap_or(2).clamp(1, MAX_MAP_DEPTH);
        let focus = params.focus;
        let max_nodes = params.max_nodes.unwrap_or(50).clamp(1, MAX_MAP_NODES);

        run_blocking_tool(self.config.clone(), params.repo, refresh, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            if refresh {
                index_repo(&repo_root, &loaded.config, false)?;
            }
            build_map(
                &repo_root,
                &loaded.config,
                MapOptions {
                    depth,
                    focus,
                    max_nodes,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_query",
        description = "Query the repository dependency graph around a file path, module, or symbol name (read-only unless refresh=true)."
    )]
    pub async fn fascia_query(
        &self,
        Parameters(params): Parameters<QueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let refresh = params.refresh.unwrap_or(false);
        let target = params.target;
        let hops = params.hops.unwrap_or(1).clamp(1, MAX_QUERY_HOPS);
        let limit = params.limit.unwrap_or(40).clamp(1, MAX_QUERY_LIMIT);

        run_blocking_tool(self.config.clone(), params.repo, refresh, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            if refresh {
                index_repo(&repo_root, &loaded.config, false)?;
            }
            query_graph(
                &repo_root,
                &loaded.config,
                QueryOptions {
                    target,
                    hops,
                    limit,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_impact",
        description = "Compute reverse-dependency blast radius for specified or git-changed paths (read-only unless refresh=true)."
    )]
    pub async fn fascia_impact(
        &self,
        Parameters(params): Parameters<ImpactParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let refresh = params.refresh.unwrap_or(false);
        let paths = params.paths.unwrap_or_default();
        let base_ref = params.base_ref;
        let max_depth = params.max_depth.unwrap_or(5).clamp(1, MAX_IMPACT_DEPTH);
        let include_scoped_calls = params.include_scoped_calls.unwrap_or(true);

        run_blocking_tool(self.config.clone(), params.repo, refresh, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            if refresh {
                index_repo(&repo_root, &loaded.config, false)?;
            }
            analyze_impact(
                &repo_root,
                &loaded.config,
                ImpactOptions {
                    paths,
                    base_ref,
                    max_depth,
                    include_scoped_calls,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_check_arch",
        description = "Evaluate deterministic import-only architectural rules and cycles against the repository graph and record the run in the evidence ledger."
    )]
    pub async fn fascia_check_arch(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<CheckArchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller_agent = caller_agent_from_peer(&peer);
        let auto_index = params.auto_index.unwrap_or(true);
        let diff_ref = params.diff_ref;
        let ratchet = params.ratchet.unwrap_or(false);
        let update_baseline = params.update_baseline.unwrap_or(false);

        run_blocking_tool(self.config.clone(), params.repo, true, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            check_architecture(
                &repo_root,
                &loaded.config,
                ArchCheckOptions {
                    auto_index,
                    diff_ref,
                    ratchet,
                    update_baseline,
                    caller_agent,
                    record_run: true,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_verify",
        description = "Run configured verification checks from .fascia/config.toml (no arbitrary shell commands accepted) and record BLAKE3 artifact receipts."
    )]
    pub async fn fascia_verify(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<VerifyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller_agent = caller_agent_from_peer(&peer);
        let profile = params.profile;
        let check_name = params.check_name;
        let fail_fast = params.fail_fast.unwrap_or(false);

        run_blocking_tool(self.config.clone(), params.repo, true, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            run_verify(
                &repo_root,
                &loaded.config,
                VerifyOptions {
                    profile,
                    check_name,
                    fail_fast,
                    caller_agent,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_gate",
        description = "Run the atomic architecture conformance + configured verification gate (no arbitrary shell commands accepted) and record a unified evidence ledger run."
    )]
    pub async fn fascia_gate(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<GateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller_agent = caller_agent_from_peer(&peer);
        let profile = params.profile;
        let base_ref = params.base_ref;
        let ratchet = params.ratchet.unwrap_or(false);
        let fail_fast = params.fail_fast.unwrap_or(false);

        run_blocking_tool(self.config.clone(), params.repo, true, move |repo_root| {
            let loaded = load_config(&repo_root)?;
            run_gate(
                &repo_root,
                &loaded.config,
                GateOptions {
                    profile,
                    base_ref,
                    ratchet,
                    fail_fast,
                    caller_agent,
                },
            )
        })
        .await
    }

    #[tool(
        name = "fascia_ledger_recent",
        description = "List recent runs recorded in the repository's SQLite evidence ledger (strictly read-only; never creates .fascia/)."
    )]
    pub async fn fascia_ledger_recent(
        &self,
        Parameters(params): Parameters<LedgerRecentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let limit = params.limit.unwrap_or(20).clamp(1, MAX_LEDGER_LIMIT);

        run_blocking_tool(self.config.clone(), params.repo, false, move |repo_root| {
            let runs = match StateDb::open_read_only(&repo_root)? {
                Some(db) => db.list_runs(limit)?,
                None => Vec::new(),
            };
            Ok(LedgerRecentResponse { runs })
        })
        .await
    }
}

#[tool_handler(
    name = "fascia",
    instructions = "Fascia Layer 3 AI Harness: Architecture Graph, Verification Kernel, and Evidence Ledger. Pass optional `repo` on any tool call to target a repository within configured allowed_roots."
)]
impl ServerHandler for FasciaMcpServer {}
