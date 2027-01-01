use clap::Parser;
use fascia::cli::{Cli, Command, run_command};

fn main() {
    let cli = Cli::parse();

    if let Command::Mcp { allowed_root } = &cli.command {
        let _ = allowed_root;
        eprintln!("error: MCP stdio server is not yet wired (planned for Task 10)");
        std::process::exit(2);
    }

    match run_command(cli) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            std::process::exit(2);
        }
    }
}
