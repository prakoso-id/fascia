use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::{Config, VerifyCheck, validate_config};

const FASCIA_GITIGNORE: &str = "state.db*\nindex.lock\nartifacts/\n";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InitReport {
    pub config_path: PathBuf,
    pub gitignore_path: PathBuf,
    pub detected_languages: Vec<String>,
    pub detected_checks: Vec<String>,
    pub wrote_config: bool,
    pub wrote_gitignore: bool,
}

/// Auto-detects project manifests and verification checks, creating `.fascia/config.toml`
/// and `.fascia/.gitignore`. Never overwrites an existing `.fascia/config.toml` unless
/// `force == true`.
pub fn init_repo(repo_root: &Path, force: bool) -> Result<InitReport> {
    let fascia_dir = repo_root.join(".fascia");
    let config_path = fascia_dir.join("config.toml");
    let gitignore_path = fascia_dir.join(".gitignore");

    if config_path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite",
            config_path.display()
        );
    }

    std::fs::create_dir_all(&fascia_dir)
        .with_context(|| format!("failed to create {}", fascia_dir.display()))?;

    let mut detected_languages = Vec::new();
    let mut checks = Vec::new();

    if repo_root.join("Cargo.toml").exists() {
        detected_languages.push("rust".to_string());
        checks.push(VerifyCheck {
            name: "cargo_test".to_string(),
            command: vec![
                "cargo".to_string(),
                "test".to_string(),
                "--quiet".to_string(),
            ],
            profiles: vec!["quick".to_string(), "full".to_string()],
            timeout_secs: 300,
            required: true,
            cwd: None,
        });
        checks.push(VerifyCheck {
            name: "cargo_clippy".to_string(),
            command: vec![
                "cargo".to_string(),
                "clippy".to_string(),
                "--all-targets".to_string(),
                "--".to_string(),
                "-D".to_string(),
                "warnings".to_string(),
            ],
            profiles: vec!["full".to_string()],
            timeout_secs: 180,
            required: true,
            cwd: None,
        });
    }

    if repo_root.join("package.json").exists() {
        detected_languages.push("typescript".to_string());
        checks.push(VerifyCheck {
            name: "npm_test".to_string(),
            command: vec!["npm".to_string(), "test".to_string()],
            profiles: vec!["quick".to_string(), "full".to_string()],
            timeout_secs: 300,
            required: true,
            cwd: None,
        });
    }

    if repo_root.join("pyproject.toml").exists()
        || repo_root.join("pytest.ini").exists()
        || repo_root.join("setup.py").exists()
    {
        detected_languages.push("python".to_string());
        checks.push(VerifyCheck {
            name: "pytest".to_string(),
            command: vec!["pytest".to_string()],
            profiles: vec!["quick".to_string(), "full".to_string()],
            timeout_secs: 300,
            required: true,
            cwd: None,
        });
    }

    if repo_root.join("go.mod").exists() {
        detected_languages.push("go".to_string());
        checks.push(VerifyCheck {
            name: "go_test".to_string(),
            command: vec!["go".to_string(), "test".to_string(), "./...".to_string()],
            profiles: vec!["quick".to_string(), "full".to_string()],
            timeout_secs: 300,
            required: true,
            cwd: None,
        });
    }

    let project_name = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());

    let mut config = Config::default();
    config.project.name = project_name;
    if !detected_languages.is_empty() {
        config.project.languages = Some(detected_languages.clone());
    }
    config.verify.checks = checks;

    validate_config(&config)?;

    let detected_checks: Vec<String> = config
        .verify
        .checks
        .iter()
        .map(|c| c.name.clone())
        .collect();

    let rendered = render_config_toml(&config)?;
    std::fs::write(&config_path, rendered)
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    let wrote_gitignore = if !gitignore_path.exists() || force {
        std::fs::write(&gitignore_path, FASCIA_GITIGNORE)
            .with_context(|| format!("failed to write {}", gitignore_path.display()))?;
        true
    } else {
        false
    };

    Ok(InitReport {
        config_path,
        gitignore_path,
        detected_languages,
        detected_checks,
        wrote_config: true,
        wrote_gitignore,
    })
}

fn render_config_toml(config: &Config) -> Result<String> {
    let body = toml::to_string_pretty(config).context("failed to serialize config to TOML")?;
    let mut out = String::new();
    out.push_str("# fascia configuration (generated by `fascia init`)\n");
    out.push_str("# Uncomment and adapt [[architecture.layers]] and [[architecture.rules]] below as needed.\n\n");
    out.push_str(&body);
    out.push_str(
        "\n# Example starter architecture rules:\n\
         # [[architecture.layers]]\n\
         # name = \"app\"\n\
         # paths = [\"src/**\"]\n\
         #\n\
         # [[architecture.rules]]\n\
         # id = \"ARCH-001\"\n\
         # kind = \"forbid_cycles\"\n\
         # scope = \"modules\"\n\
         # severity = \"error\"\n",
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use tempfile::tempdir;

    #[test]
    fn test_init_autodetects_rust_and_python_manifests() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"demo-py\"\n",
        )
        .expect("write pyproject.toml");

        let report = init_repo(dir.path(), false).expect("init_repo should succeed");
        assert!(report.wrote_config);
        assert!(report.wrote_gitignore);
        assert!(report.detected_languages.contains(&"rust".to_string()));
        assert!(report.detected_languages.contains(&"python".to_string()));

        let loaded = load_config(dir.path()).expect("generated config.toml must be valid");
        assert!(!loaded.zero_config);

        let commands: Vec<String> = loaded
            .config
            .verify
            .checks
            .iter()
            .map(|c| c.command.join(" "))
            .collect();
        assert!(
            commands.iter().any(|c| c.starts_with("cargo test")),
            "expected cargo test check, got: {commands:?}"
        );
        assert!(
            commands.iter().any(|c| c.starts_with("pytest")),
            "expected pytest check, got: {commands:?}"
        );

        let gitignore =
            std::fs::read_to_string(&report.gitignore_path).expect("read .fascia/.gitignore");
        assert!(gitignore.contains("state.db*"));
        assert!(gitignore.contains("index.lock"));
        assert!(gitignore.contains("artifacts/"));

        // Must refuse to overwrite without force = true
        assert!(init_repo(dir.path(), false).is_err());
        // Must succeed with force = true
        let forced = init_repo(dir.path(), true).expect("init_repo with force=true");
        assert!(forced.wrote_config);
    }
}
