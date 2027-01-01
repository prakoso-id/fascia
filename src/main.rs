use clap::Parser;
use fascia::cli::{Cli, Command, run_command};
use fascia::mcp::{McpServerConfig, run_stdio};

fn main() {
    let cli = Cli::parse();

    if let Command::Mcp { allowed_root } = cli.command {
        let cfg = McpServerConfig {
            default_repo: cli.repo,
            allowed_roots: allowed_root,
        };
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("error: failed to start async runtime for MCP server: {err:#}");
                std::process::exit(2);
            }
        };
        if let Err(err) = rt.block_on(run_stdio(cfg)) {
            eprintln!("error: {err:#}");
            std::process::exit(2);
        }
        std::process::exit(0);
    }

    match run_command(cli) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            std::process::exit(2);
        }
    }
}
