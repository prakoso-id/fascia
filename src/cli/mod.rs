pub mod format;

use std::io;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::arch::{ArchCheckOptions, check_architecture};
use crate::config::{init_repo, load_config, resolve_repo_root};
use crate::graph::{ImpactOptions, MapOptions, QueryOptions, analyze_impact, build_map, query_graph};
use crate::index::index_repo;
use crate::ledger::{RunDetail, RunRecord, StateDb, Verdict};
use crate::verify::{GateOptions, VerifyOptions, run_gate, run_verify};

#[derive(Debug, Parser)]
#[command(
    name = "fascia",
    version,
    about = "Provider-agnostic, local-first Layer 3 AI Harness: Architecture Graph, Verification Kernel & Evidence Ledger"
)]
pub struct Cli {
    /// Repository root or subdirectory path (defaults to current directory)
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,

    /// Emit machine-readable JSON output on stdout
    #[arg(long, global = true)]
    pub json: bool,

    /// Optional calling agent identifier recorded in the evidence ledger
    #[arg(long, global = true, value_name = "NAME")]
    pub agent: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize .fascia/config.toml and .fascia/.gitignore
    Init {
        /// Overwrite existing .fascia/config.toml
        #[arg(long)]
        force: bool,
    },

    /// Index repository files, symbols, and dependency edges into .fascia/state.db
    Index {
        /// Force full re-index of all files, ignoring cached BLAKE3 hashes
        #[arg(long)]
        full: bool,
    },

    /// Display a contracted cognitive map of the repository architecture
    Map {
        /// Directory contraction depth (default: 2)
        #[arg(long, default_value_t = 2)]
        depth: usize,

        /// Restrict map to a repository-relative path prefix
        #[arg(long)]
        focus: Option<String>,

        /// Maximum number of nodes to return (default: 50)
        #[arg(long = "max-nodes", default_value_t = 50)]
        max_nodes: usize,

        /// Incrementally refresh the index before building the map
        #[arg(long)]
        refresh: bool,
    },

    /// Query the dependency graph around a file path, module, or symbol name
    Query {
        /// Target file path, path substring, or symbol name
        target: String,

        /// Number of hops to traverse (clamped to 1..=3, default: 1)
        #[arg(long, default_value_t = 1)]
        hops: usize,

        /// Maximum number of neighborhood nodes to return (default: 40)
        #[arg(long, default_value_t = 40)]
        limit: usize,

        /// Incrementally refresh the index before querying
        #[arg(long)]
        refresh: bool,
    },

    /// Compute reverse-dependency blast radius for changed or specified paths
    Impact {
        /// Git base ref for diffing changed files when PATHS are omitted
        #[arg(long)]
        base: Option<String>,

        /// Incrementally refresh the index before analyzing impact
        #[arg(long)]
        refresh: bool,

        /// Explicit repository-relative paths to analyze
        paths: Vec<String>,
    },

    /// Evaluate architectural rules against the import/export graph
    CheckArch {
        /// Restrict reported violations to files changed since git ref
        #[arg(long)]
        diff: Option<String>,

        /// Enable baseline ratchet mode (only new violations fail)
        #[arg(long)]
        ratchet: bool,

        /// Write current violations to .fascia/baseline.json
        #[arg(long = "update-baseline")]
        update_baseline: bool,

        /// Skip automatic incremental indexing before checking architecture
        #[arg(long = "no-index")]
        no_index: bool,
    },

    /// Run configured verification checks and record BLAKE3 artifact receipts
    Verify {
        /// Verification profile name (defaults to config verify.default_profile)
        #[arg(long)]
        profile: Option<String>,

        /// Run only a single named verification check
        #[arg(long)]
        check: Option<String>,

        /// Stop running further checks after the first blocking failure
        #[arg(long = "fail-fast")]
        fail_fast: bool,
    },

    /// Run the atomic architecture + verification gate and record a unified ledger run
    Gate {
        /// Git base ref for architecture diff filtering
        #[arg(long)]
        base: Option<String>,

        /// Verification profile name
        #[arg(long)]
        profile: Option<String>,

        /// Enable baseline ratchet mode for architecture checks
        #[arg(long)]
        ratchet: bool,

        /// Skip verification checks if architecture fails, and stop on first failing check
        #[arg(long = "fail-fast")]
        fail_fast: bool,
    },

    /// Inspect or export recorded runs from the SQLite evidence ledger
    Ledger {
        #[command(subcommand)]
        action: LedgerCommand,
    },

    /// Run the local MCP stdio server (dispatched from main.rs)
    Mcp {
        /// Allowed repository root directories for multi-repo MCP access
        #[arg(long = "allowed-root", value_name = "DIR")]
        allowed_root: Vec<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum LedgerCommand {
    /// List recent runs recorded in the evidence ledger
    List {
        /// Maximum number of runs to return (default: 20)
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Show detailed information for a specific run ID
    Show {
        /// Run UUID to inspect
        run_id: String,
    },

    /// Export all recorded runs from the evidence ledger
    Export {
        /// Export as newline-delimited JSON (JSONL)
        #[arg(long)]
        jsonl: bool,
    },
}

fn verdict_exit_code(verdict: Verdict) -> i32 {
    match verdict {
        Verdict::Pass | Verdict::Warn => 0,
        Verdict::Fail | Verdict::Timeout => 1,
        Verdict::Error => 2,
    }
}

/// Executes any non-MCP CLI subcommand and returns the process exit code (`0`, `1`, or `2`).
pub fn run_command(cli: Cli) -> Result<i32> {
    let mut stdout = io::stdout().lock();

    match cli.command {
        Command::Init { force } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let report = init_repo(&repo_root.root, force)?;
            if cli.json {
                format::write_json(&mut stdout, &report)?;
            } else {
                format::write_init_human(&mut stdout, &report)?;
            }
            Ok(0)
        }

        Command::Index { full } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            let summary = index_repo(&repo_root.root, &loaded.config, full)?;
            if cli.json {
                format::write_json(&mut stdout, &summary)?;
            } else {
                format::write_index_human(&mut stdout, &summary)?;
            }
            Ok(0)
        }

        Command::Map {
            depth,
            focus,
            max_nodes,
            refresh,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            if refresh {
                index_repo(&repo_root.root, &loaded.config, false)?;
            }
            let map = build_map(
                &repo_root.root,
                &loaded.config,
                MapOptions {
                    depth,
                    focus,
                    max_nodes,
                },
            )?;
            if cli.json {
                format::write_json(&mut stdout, &map)?;
            } else {
                format::write_map_human(&mut stdout, &map)?;
            }
            Ok(0)
        }

        Command::Query {
            target,
            hops,
            limit,
            refresh,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            if refresh {
                index_repo(&repo_root.root, &loaded.config, false)?;
            }
            let result = query_graph(
                &repo_root.root,
                &loaded.config,
                QueryOptions {
                    target,
                    hops,
                    limit,
                },
            )?;
            if cli.json {
                format::write_json(&mut stdout, &result)?;
            } else {
                format::write_query_human(&mut stdout, &result)?;
            }
            Ok(0)
        }

        Command::Impact {
            base,
            refresh,
            paths,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            if refresh {
                index_repo(&repo_root.root, &loaded.config, false)?;
            }
            let report = analyze_impact(
                &repo_root.root,
                &loaded.config,
                ImpactOptions {
                    paths,
                    base_ref: base,
                    ..ImpactOptions::default()
                },
            )?;
            if cli.json {
                format::write_json(&mut stdout, &report)?;
            } else {
                format::write_impact_human(&mut stdout, &report)?;
            }
            Ok(0)
        }

        Command::CheckArch {
            diff,
            ratchet,
            update_baseline,
            no_index,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            let report = check_architecture(
                &repo_root.root,
                &loaded.config,
                ArchCheckOptions {
                    auto_index: !no_index,
                    diff_ref: diff,
                    ratchet,
                    update_baseline,
                    caller_agent: cli.agent,
                    record_run: true,
                },
            )?;
            let code = verdict_exit_code(report.verdict);
            if cli.json {
                format::write_json(&mut stdout, &report)?;
            } else {
                format::write_arch_human(&mut stdout, &report)?;
            }
            Ok(code)
        }

        Command::Verify {
            profile,
            check,
            fail_fast,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            let report = run_verify(
                &repo_root.root,
                &loaded.config,
                VerifyOptions {
                    profile,
                    check_name: check,
                    fail_fast,
                    caller_agent: cli.agent,
                },
            )?;
            let code = verdict_exit_code(report.verdict);
            if cli.json {
                format::write_json(&mut stdout, &report)?;
            } else {
                format::write_verify_human(&mut stdout, &report)?;
            }
            Ok(code)
        }

        Command::Gate {
            base,
            profile,
            ratchet,
            fail_fast,
        } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            let loaded = load_config(&repo_root.root)?;
            let report = run_gate(
                &repo_root.root,
                &loaded.config,
                GateOptions {
                    profile,
                    base_ref: base,
                    ratchet,
                    fail_fast,
                    caller_agent: cli.agent,
                },
            )?;
            let code = verdict_exit_code(report.verdict);
            if cli.json {
                format::write_json(&mut stdout, &report)?;
            } else {
                format::write_gate_human(&mut stdout, &report)?;
            }
            Ok(code)
        }

        Command::Ledger { action } => {
            let repo_root = resolve_repo_root(cli.repo.as_deref())?;
            match action {
                LedgerCommand::List { limit } => {
                    let runs: Vec<RunRecord> = match StateDb::open_read_only(&repo_root.root)? {
                        Some(db) => db.list_runs(limit)?,
                        None => Vec::new(),
                    };
                    if cli.json {
                        format::write_json(&mut stdout, &runs)?;
                    } else {
                        format::write_ledger_list_human(&mut stdout, &runs)?;
                    }
                    Ok(0)
                }

                LedgerCommand::Show { run_id } => {
                    let db = StateDb::open_read_only(&repo_root.root)?.ok_or_else(|| {
                        anyhow::anyhow!("no ledger database found in {}", repo_root.root.display())
                    })?;
                    let detail = db
                        .get_run(&run_id)?
                        .ok_or_else(|| anyhow::anyhow!("run '{run_id}' not found in ledger"))?;
                    if cli.json {
                        format::write_json(&mut stdout, &detail)?;
                    } else {
                        format::write_ledger_show_human(&mut stdout, &detail)?;
                    }
                    Ok(0)
                }

                LedgerCommand::Export { jsonl } => {
                    let db = StateDb::open_read_only(&repo_root.root)?;
                    if jsonl || !cli.json {
                        if let Some(db) = db {
                            db.export_runs_jsonl(&mut stdout)?;
                        }
                    } else {
                        let details: Vec<RunDetail> = match db {
                            Some(db) => {
                                let runs = db.list_runs(usize::MAX)?;
                                let mut out = Vec::with_capacity(runs.len());
                                for r in runs {
                                    if let Some(d) = db.get_run(&r.run_id)? {
                                        out.push(d);
                                    }
                                }
                                out
                            }
                            None => Vec::new(),
                        };
                        format::write_json(&mut stdout, &details)?;
                    }
                    Ok(0)
                }
            }
        }

        Command::Mcp { .. } => {
            bail!("MCP subcommand must be dispatched from the binary entrypoint")
        }
    }
}
