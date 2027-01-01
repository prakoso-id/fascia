pub mod init;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobBuilder, GlobSetBuilder};
use serde::{Deserialize, Deserializer, Serialize};

pub use init::{InitReport, init_repo};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub project: ProjectConfig,
    pub index: IndexConfig,
    pub architecture: ArchitectureConfig,
    pub verify: VerifyConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: 1,
            project: ProjectConfig::default(),
            index: IndexConfig::default(),
            architecture: ArchitectureConfig::default(),
            verify: VerifyConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectConfig {
    pub name: Option<String>,
    pub languages: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IndexConfig {
    pub exclude: Vec<String>,
    pub max_file_bytes: u64,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            exclude: vec![
                "dist/**".to_string(),
                "build/**".to_string(),
                "target/**".to_string(),
                "node_modules/**".to_string(),
                ".venv/**".to_string(),
            ],
            max_file_bytes: 1_048_576,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArchitectureConfig {
    pub include_tests: bool,
    pub layers: Vec<LayerConfig>,
    pub rules: Vec<ArchRule>,
}

impl ArchitectureConfig {
    /// Resolves a repository-relative file path to its owning architecture layer.
    ///
    /// Returns `Ok(None)` if no layer matches, `Ok(Some(layer_name))` if exactly one
    /// layer matches, or `Err` if the path matches more than one layer (overlap).
    pub fn resolve_file_layer(&self, rel_path: &str) -> Result<Option<String>> {
        let normalized = normalize_rel_path(rel_path);
        let mut matched: Vec<String> = Vec::new();

        for layer in &self.layers {
            let mut builder = GlobSetBuilder::new();
            for pattern in &layer.paths {
                let glob = compile_glob(pattern).with_context(|| {
                    format!(
                        "invalid glob pattern '{}' in layer '{}'",
                        pattern, layer.name
                    )
                })?;
                builder.add(glob);
            }
            let set = builder.build().with_context(|| {
                format!("failed to compile globs for layer '{}'", layer.name)
            })?;
            if set.is_match(&normalized) {
                matched.push(layer.name.clone());
            }
        }

        match matched.len() {
            0 => Ok(None),
            1 => Ok(matched.into_iter().next()),
            _ => bail!(
                "path '{}' matches overlapping layers: {}",
                normalized,
                matched.join(", ")
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerConfig {
    pub name: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    ForbidDependency,
    AllowOnlyDependencies,
    ForbidBoundaryBypass,
    ForbidCycles,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Error,
    Warn,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CycleScope {
    Layers,
    #[default]
    Modules,
    Files,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchRule {
    pub id: String,
    pub kind: RuleKind,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub to: Vec<String>,
    #[serde(default)]
    pub ignore_unlayered: bool,
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub public_entrypoints: Vec<String>,
    #[serde(default)]
    pub scope: Option<CycleScope>,
    #[serde(default)]
    pub adr: Option<String>,
    #[serde(default)]
    pub rationale: Option<String>,
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }

    match Option::<StringOrVec>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(StringOrVec::One(s)) => Ok(vec![s]),
        Some(StringOrVec::Many(v)) => Ok(v),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VerifyConfig {
    pub default_profile: String,
    pub artifact_retention_runs: usize,
    pub max_excerpt_bytes: usize,
    pub checks: Vec<VerifyCheck>,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            default_profile: "quick".to_string(),
            artifact_retention_runs: 100,
            max_excerpt_bytes: 4096,
            checks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyCheck {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default = "default_check_profiles")]
    pub profiles: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_required")]
    pub required: bool,
    #[serde(default)]
    pub cwd: Option<String>,
}

fn default_check_profiles() -> Vec<String> {
    vec!["quick".to_string(), "full".to_string()]
}

fn default_timeout_secs() -> u64 {
    300
}

fn default_required() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRoot {
    pub root: PathBuf,
    pub is_git_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config: Config,
    pub zero_config: bool,
    pub config_path: PathBuf,
}

/// Resolves the repository root by walking up from `explicit` (or cwd) until a `.git`
/// directory/file is found. Falls back to the canonicalized starting directory with
/// `is_git_repo = false` when not inside a git repository.
pub fn resolve_repo_root(explicit: Option<&Path>) -> Result<RepoRoot> {
    let start = match explicit {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir().context("failed to determine current working directory")?,
    };

    let canonical = std::fs::canonicalize(&start)
        .with_context(|| format!("repository path does not exist: {}", start.display()))?;

    let start_dir = if canonical.is_file() {
        canonical
            .parent()
            .ok_or_else(|| anyhow!("cannot determine parent directory of {}", canonical.display()))?
            .to_path_buf()
    } else {
        canonical
    };

    for ancestor in start_dir.ancestors() {
        if ancestor.join(".git").exists() {
            return Ok(RepoRoot {
                root: ancestor.to_path_buf(),
                is_git_repo: true,
            });
        }
    }

    Ok(RepoRoot {
        root: start_dir,
        is_git_repo: false,
    })
}

/// Loads `.fascia/config.toml` from `repo_root`, or returns zero-config defaults if absent.
pub fn load_config(repo_root: &Path) -> Result<LoadedConfig> {
    let config_path = repo_root.join(".fascia").join("config.toml");
    if !config_path.exists() {
        return Ok(LoadedConfig {
            config: Config::default(),
            zero_config: true,
            config_path,
        });
    }

    let raw = std::fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    let config: Config = toml::from_str(&raw)
        .with_context(|| format!("failed to parse {}", config_path.display()))?;
    validate_config(&config)?;

    Ok(LoadedConfig {
        config,
        zero_config: false,
        config_path,
    })
}

/// Validates schema version, index/verify bounds, non-overlapping layers, rule references,
/// and verify checks.
pub fn validate_config(config: &Config) -> Result<()> {
    if config.schema_version != 1 {
        bail!(
            "unsupported schema_version {} (expected 1)",
            config.schema_version
        );
    }

    if config.index.max_file_bytes == 0 {
        bail!("index.max_file_bytes must be greater than 0");
    }

    for pattern in &config.index.exclude {
        compile_glob(pattern)
            .with_context(|| format!("invalid glob in index.exclude: '{pattern}'"))?;
    }

    if config.verify.max_excerpt_bytes == 0 {
        bail!("verify.max_excerpt_bytes must be greater than 0");
    }

    let mut layer_names: HashSet<&str> = HashSet::new();
    let mut pattern_owners: HashMap<String, &str> = HashMap::new();

    for layer in &config.architecture.layers {
        let name = layer.name.trim();
        if name.is_empty() {
            bail!("architecture layer name cannot be empty");
        }
        if layer.name != name {
            bail!(
                "architecture layer name '{}' must not have leading or trailing whitespace",
                layer.name
            );
        }
        if name == "unlayered" {
            bail!("architecture layer name 'unlayered' is reserved");
        }
        if !layer_names.insert(name) {
            bail!("duplicate architecture layer name '{name}'");
        }
        if layer.paths.is_empty() {
            bail!("architecture layer '{name}' must define at least one path glob");
        }
        for pattern in &layer.paths {
            let norm = normalize_rel_path(pattern);
            compile_glob(pattern).with_context(|| {
                format!("invalid glob pattern '{pattern}' in layer '{name}'")
            })?;
            if let Some(other_layer) = pattern_owners.insert(norm.clone(), name)
                && other_layer != name
            {
                bail!(
                    "overlapping layers '{}' and '{}' share identical glob '{}'",
                    other_layer,
                    name,
                    norm
                );
            }
        }
    }

    // Check pairwise glob overlaps using synthesized probe paths from every layer pattern.
    for layer in &config.architecture.layers {
        for pattern in &layer.paths {
            for probe in synthesize_probe_paths(pattern) {
                config.architecture.resolve_file_layer(&probe).with_context(|| {
                    format!(
                        "overlapping layer globs detected while probing pattern '{}' from layer '{}'",
                        pattern, layer.name
                    )
                })?;
            }
        }
    }

    let mut rule_ids: HashSet<&str> = HashSet::new();
    for rule in &config.architecture.rules {
        if rule.id.trim().is_empty() {
            bail!("architecture rule id cannot be empty");
        }
        if !rule_ids.insert(rule.id.as_str()) {
            bail!("duplicate architecture rule id '{}'", rule.id);
        }

        match rule.kind {
            RuleKind::ForbidDependency => {
                let from = rule.from.as_deref().ok_or_else(|| {
                    anyhow!("rule '{}' (forbid_dependency) requires 'from'", rule.id)
                })?;
                if !layer_names.contains(from) {
                    bail!(
                        "rule '{}' references unknown layer '{}' in 'from'",
                        rule.id,
                        from
                    );
                }
                if rule.to.is_empty() {
                    bail!("rule '{}' (forbid_dependency) requires 'to'", rule.id);
                }
                for target in &rule.to {
                    if target != "unlayered" && !layer_names.contains(target.as_str()) {
                        bail!(
                            "rule '{}' references unknown layer '{}' in 'to'",
                            rule.id,
                            target
                        );
                    }
                }
            }
            RuleKind::AllowOnlyDependencies => {
                let from = rule.from.as_deref().ok_or_else(|| {
                    anyhow!(
                        "rule '{}' (allow_only_dependencies) requires 'from'",
                        rule.id
                    )
                })?;
                if !layer_names.contains(from) {
                    bail!(
                        "rule '{}' references unknown layer '{}' in 'from'",
                        rule.id,
                        from
                    );
                }
                for target in &rule.to {
                    if target != "unlayered" && !layer_names.contains(target.as_str()) {
                        bail!(
                            "rule '{}' references unknown layer '{}' in 'to'",
                            rule.id,
                            target
                        );
                    }
                }
            }
            RuleKind::ForbidBoundaryBypass => {
                let module = rule.module.as_deref().ok_or_else(|| {
                    anyhow!(
                        "rule '{}' (forbid_boundary_bypass) requires 'module'",
                        rule.id
                    )
                })?;
                compile_glob(module).with_context(|| {
                    format!(
                        "rule '{}' has invalid 'module' glob '{}'",
                        rule.id, module
                    )
                })?;
                if rule.public_entrypoints.is_empty() {
                    bail!(
                        "rule '{}' (forbid_boundary_bypass) requires at least one entry in 'public_entrypoints'",
                        rule.id
                    );
                }
                for ep in &rule.public_entrypoints {
                    compile_glob(ep).with_context(|| {
                        format!(
                            "rule '{}' has invalid public_entrypoint glob '{}'",
                            rule.id, ep
                        )
                    })?;
                }
            }
            RuleKind::ForbidCycles => {}
        }
    }

    let mut check_names: HashSet<&str> = HashSet::new();
    for check in &config.verify.checks {
        if check.name.trim().is_empty() {
            bail!("verify check name cannot be empty");
        }
        if !check_names.insert(check.name.as_str()) {
            bail!("duplicate verify check name '{}'", check.name);
        }
        if check.command.is_empty() {
            bail!("verify check '{}' must specify a non-empty command", check.name);
        }
        if check.timeout_secs == 0 {
            bail!(
                "verify check '{}' timeout_secs must be greater than 0",
                check.name
            );
        }
    }

    Ok(())
}

fn compile_glob(pattern: &str) -> Result<Glob> {
    let norm = normalize_rel_path(pattern);
    GlobBuilder::new(&norm)
        .literal_separator(true)
        .build()
        .map_err(Into::into)
}

fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

/// Generates concrete representative paths matching a glob pattern so pairwise overlap
/// between layers can be detected via `resolve_file_layer`.
fn synthesize_probe_paths(pattern: &str) -> Vec<String> {
    let norm = normalize_rel_path(pattern);
    let mut probes = Vec::new();

    let single = expand_glob_to_probe(&norm, "probe_file");
    probes.push(single);

    if norm.contains("**") {
        let nested = expand_glob_to_probe(&norm, "probe_dir/probe_file");
        if !probes.contains(&nested) {
            probes.push(nested);
        }
    }

    probes
}

fn expand_glob_to_probe(pattern: &str, doublestar_replacement: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    out.push_str(doublestar_replacement);
                    i += 2;
                } else {
                    out.push_str("probe");
                    i += 1;
                }
            }
            '?' => {
                out.push('a');
                i += 1;
            }
            '[' => {
                if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let inner = &chars[i + 1..i + 1 + close_rel];
                    let sample = inner
                        .iter()
                        .copied()
                        .find(|&c| c != '!' && c != '^')
                        .unwrap_or('a');
                    out.push(sample);
                    i += close_rel + 2;
                } else {
                    out.push('[');
                    i += 1;
                }
            }
            '{' => {
                if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let inner: String = chars[i + 1..i + 1 + close_rel].iter().collect();
                    let first_alt = inner.split(',').next().unwrap_or("probe");
                    out.push_str(first_alt);
                    i += close_rel + 2;
                } else {
                    out.push('{');
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_zero_config_loads_defaults() {
        let dir = tempdir().expect("tempdir");
        let loaded = load_config(dir.path()).expect("zero-config should load defaults");

        assert!(loaded.zero_config);
        assert_eq!(loaded.config.schema_version, 1);
        assert_eq!(loaded.config.index.max_file_bytes, 1_048_576);
        assert!(!loaded.config.architecture.include_tests);
        assert_eq!(loaded.config.verify.max_excerpt_bytes, 4096);
        assert_eq!(
            loaded.config_path,
            dir.path().join(".fascia").join("config.toml")
        );
    }

    #[test]
    fn test_validate_rejects_overlapping_layer_globs() {
        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "shared".to_string(),
                paths: vec!["src/shared/**".to_string()],
            },
            LayerConfig {
                name: "all_src".to_string(),
                paths: vec!["src/**".to_string()],
            },
        ];

        let err = validate_config(&config).expect_err("overlapping layers must fail validation");
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("overlap"),
            "expected error mentioning overlapping layers, got: {msg}"
        );
    }

    #[test]
    fn test_validate_rejects_unknown_layer_reference() {
        let mut config = Config::default();
        config.architecture.layers = vec![LayerConfig {
            name: "domain".to_string(),
            paths: vec!["src/domain/**".to_string()],
        }];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-001".to_string(),
            kind: RuleKind::ForbidDependency,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["ghost".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        let err = validate_config(&config).expect_err("unknown layer 'ghost' must fail validation");
        assert!(
            err.to_string().contains("ghost"),
            "expected error mentioning 'ghost', got: {err}"
        );
    }

    #[test]
    fn test_validate_accepts_unlayered_keyword_in_allow_only() {
        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "infra".to_string(),
                paths: vec!["src/infra/**".to_string()],
            },
        ];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-002".to_string(),
            kind: RuleKind::AllowOnlyDependencies,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["infra".to_string(), "unlayered".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        validate_config(&config)
            .expect("allow_only_dependencies with 'unlayered' in `to` should validate cleanly");
    }

    #[test]
    fn test_resolve_file_layer_maps_and_rejects_overlap() {
        let arch = ArchitectureConfig {
            include_tests: false,
            layers: vec![
                LayerConfig {
                    name: "infra".to_string(),
                    paths: vec!["src/config/**".to_string(), "src/ledger/**".to_string()],
                },
                LayerConfig {
                    name: "domain".to_string(),
                    paths: vec!["src/index/**".to_string()],
                },
            ],
            rules: Vec::new(),
        };

        assert_eq!(
            arch.resolve_file_layer("src/config/mod.rs").unwrap(),
            Some("infra".to_string())
        );
        assert_eq!(arch.resolve_file_layer("src/main.rs").unwrap(), None);

        let overlapping = ArchitectureConfig {
            include_tests: false,
            layers: vec![
                LayerConfig {
                    name: "shared".to_string(),
                    paths: vec!["src/shared/**".to_string()],
                },
                LayerConfig {
                    name: "src_all".to_string(),
                    paths: vec!["src/**".to_string()],
                },
            ],
            rules: Vec::new(),
        };
        assert!(overlapping.resolve_file_layer("src/shared/util.rs").is_err());
    }

    #[test]
    fn test_resolve_repo_root_detects_git_root_and_non_git_dir() {
        let dir = tempdir().expect("tempdir");
        let non_git = resolve_repo_root(Some(dir.path())).expect("non-git root");
        assert!(!non_git.is_git_repo);

        std::fs::create_dir(dir.path().join(".git")).expect("create .git");
        let nested = dir.path().join("a").join("b");
        std::fs::create_dir_all(&nested).expect("create nested");
        let git_root = resolve_repo_root(Some(&nested)).expect("git root from nested");
        assert!(git_root.is_git_repo);
        assert_eq!(
            git_root.root,
            std::fs::canonicalize(dir.path()).expect("canonicalize")
        );
    }

    #[test]
    fn test_load_config_parses_full_schema_toml() {
        let dir = tempdir().expect("tempdir");
        let fascia_dir = dir.path().join(".fascia");
        std::fs::create_dir_all(&fascia_dir).expect("create .fascia");
        std::fs::write(
            fascia_dir.join("config.toml"),
            r#"
schema_version = 1

[project]
name = "fascia"
languages = ["rust"]

[index]
exclude = ["target/**"]
max_file_bytes = 524288

[architecture]
include_tests = false

[[architecture.layers]]
name = "presentation"
paths = ["src/cli/**", "src/mcp/**"]

[[architecture.layers]]
name = "domain"
paths = ["src/index/**", "src/graph/**", "src/arch/**", "src/verify/**"]

[[architecture.layers]]
name = "infra"
paths = ["src/config/**", "src/ledger/**"]

[[architecture.rules]]
id = "ARCH-001"
kind = "forbid_dependency"
from = "domain"
to = "presentation"
severity = "error"
adr = "docs/adr/0001-layered-core.md"
rationale = "Domain logic must remain independent of CLI/MCP presentation adapters."

[[architecture.rules]]
id = "ARCH-002"
kind = "forbid_cycles"
scope = "layers"
severity = "error"

[[architecture.rules]]
id = "ARCH-003"
kind = "forbid_boundary_bypass"
module = "src/ledger/**"
public_entrypoints = ["src/ledger/mod.rs"]
severity = "warn"

[verify]
default_profile = "quick"
artifact_retention_runs = 50
max_excerpt_bytes = 4096

[[verify.checks]]
name = "test"
command = ["cargo", "test", "--quiet"]
profiles = ["quick", "full"]
timeout_secs = 300
required = true
"#,
        )
        .expect("write config.toml");

        let loaded = load_config(dir.path()).expect("full schema config.toml should load");
        assert!(!loaded.zero_config);
        assert_eq!(loaded.config.project.name.as_deref(), Some("fascia"));
        assert_eq!(loaded.config.index.max_file_bytes, 524_288);
        assert_eq!(loaded.config.architecture.layers.len(), 3);
        assert_eq!(loaded.config.architecture.rules.len(), 3);
        assert_eq!(loaded.config.architecture.rules[0].to, vec!["presentation"]);
        assert_eq!(
            loaded.config.architecture.rules[1].scope,
            Some(CycleScope::Layers)
        );
        assert_eq!(
            loaded.config.architecture.rules[2].severity,
            Severity::Warn
        );
        assert_eq!(loaded.config.verify.checks.len(), 1);
    }

    #[test]
    fn test_single_star_glob_does_not_cross_directory_separator() {
        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "root_rs".to_string(),
                paths: vec!["src/*.rs".to_string()],
            },
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
        ];

        validate_config(&config)
            .expect("src/*.rs and src/domain/** must not overlap when literal_separator is true");
        assert_eq!(
            config
                .architecture
                .resolve_file_layer("src/main.rs")
                .unwrap(),
            Some("root_rs".to_string())
        );
        assert_eq!(
            config
                .architecture
                .resolve_file_layer("src/domain/foo.rs")
                .unwrap(),
            Some("domain".to_string())
        );
        assert_eq!(
            config
                .architecture
                .resolve_file_layer("src/other/bar.rs")
                .unwrap(),
            None
        );
    }

    #[test]
    fn test_validate_rejects_untrimmed_layer_name() {
        let mut config = Config::default();
        config.architecture.layers = vec![LayerConfig {
            name: " domain ".to_string(),
            paths: vec!["src/domain/**".to_string()],
        }];

        let err = validate_config(&config).expect_err("untrimmed layer name must fail validation");
        assert!(
            err.to_string().contains("whitespace"),
            "expected error mentioning whitespace, got: {err}"
        );
    }
}
