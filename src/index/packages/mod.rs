use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInfo {
    pub name: String,
    pub language: String,
    pub root: String,
    pub manifest_path: String,
}

#[derive(Debug, Clone, Default)]
pub struct PackageRegistry {
    packages: Vec<PackageInfo>,
    by_lang_name: HashMap<(String, String), String>,
    by_lang_norm_name: HashMap<(String, String), String>,
}

impl PackageRegistry {
    pub fn discover(repo_root: &Path, exclude: &[String]) -> Result<Self> {
        let exclude_set = build_exclude_globset(exclude)?;
        let mut packages = Vec::new();

        let walker = WalkBuilder::new(repo_root)
            .git_ignore(true)
            .ignore(true)
            .require_git(false)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                if is_dir
                    && let Some(name) = entry.file_name().to_str()
                    && (name == ".git" || name == ".fascia")
                {
                    return false;
                }
                true
            })
            .build();

        for entry in walker {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }

            let abs_path = entry.path();
            let Ok(rel) = abs_path.strip_prefix(repo_root) else {
                continue;
            };
            let rel_path = normalize_rel_path(&rel.to_string_lossy());
            if exclude_set.is_match(&rel_path) {
                continue;
            }

            let Some(file_name) = abs_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            let parsed = match file_name {
                "Cargo.toml" => parse_cargo_toml(abs_path).map(|name| ("rust", name)),
                "package.json" => parse_package_json(abs_path).map(|name| ("typescript", name)),
                "go.mod" => parse_go_mod(abs_path).map(|name| ("go", name)),
                "pyproject.toml" => parse_pyproject_toml(abs_path).map(|name| ("python", name)),
                _ => None,
            };

            if let Some((language, name)) = parsed {
                let root = parent_rel_dir(&rel_path);
                packages.push(PackageInfo {
                    name,
                    language: language.to_string(),
                    root,
                    manifest_path: rel_path,
                });
            }
        }

        // Deepest root first for deterministic owning_package resolution.
        packages.sort_by(|a, b| {
            Reverse(a.root.len())
                .cmp(&Reverse(b.root.len()))
                .then_with(|| a.manifest_path.cmp(&b.manifest_path))
        });

        let mut by_lang_name = HashMap::new();
        let mut by_lang_norm_name = HashMap::new();

        for pkg in &packages {
            let lang = normalize_language(&pkg.language);
            by_lang_name
                .entry((lang.clone(), pkg.name.clone()))
                .or_insert_with(|| pkg.root.clone());
            if lang == "rust" || lang == "python" {
                let norm = pkg.name.replace('-', "_");
                by_lang_norm_name
                    .entry((lang, norm))
                    .or_insert_with(|| pkg.root.clone());
            }
        }

        Ok(Self {
            packages,
            by_lang_name,
            by_lang_norm_name,
        })
    }

    pub fn owning_package(&self, rel_path: &str) -> Option<&PackageInfo> {
        let norm = normalize_rel_path(rel_path);
        self.packages.iter().find(|pkg| {
            pkg.root.is_empty()
                || norm == pkg.root
                || (norm.starts_with(&pkg.root) && norm.as_bytes().get(pkg.root.len()) == Some(&b'/'))
        })
    }

    pub fn owning_package_for_language(
        &self,
        rel_path: &str,
        language: &str,
    ) -> Option<&PackageInfo> {
        let norm = normalize_rel_path(rel_path);
        let target_lang = normalize_language(language);
        self.packages.iter().find(|pkg| {
            normalize_language(&pkg.language) == target_lang
                && (pkg.root.is_empty()
                    || norm == pkg.root
                    || (norm.starts_with(&pkg.root)
                        && norm.as_bytes().get(pkg.root.len()) == Some(&b'/')))
        })
    }

    pub fn resolve_package_root(&self, language: &str, pkg_name: &str) -> Option<&str> {
        let lang = normalize_language(language);
        if let Some(root) = self.by_lang_name.get(&(lang.clone(), pkg_name.to_string())) {
            return Some(root.as_str());
        }
        if lang == "rust" || lang == "python" {
            let norm = pkg_name.replace('-', "_");
            if let Some(root) = self.by_lang_norm_name.get(&(lang, norm)) {
                return Some(root.as_str());
            }
        }
        None
    }

    pub fn packages(&self) -> &[PackageInfo] {
        &self.packages
    }
}

pub(crate) fn build_exclude_globset(exclude: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in exclude {
        let norm = normalize_rel_path(pattern);
        let glob = GlobBuilder::new(&norm)
            .literal_separator(true)
            .build()
            .with_context(|| format!("invalid exclude glob pattern '{pattern}'"))?;
        builder.add(glob);
    }
    builder.build().context("failed to compile exclude globset")
}

pub(crate) fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

pub(crate) fn parent_rel_dir(rel_path: &str) -> String {
    match rel_path.rfind('/') {
        Some(idx) => rel_path[..idx].to_string(),
        None => String::new(),
    }
}

fn normalize_language(language: &str) -> String {
    match language.to_ascii_lowercase().as_str() {
        "javascript" | "js" | "jsx" | "ts" | "tsx" | "typescript" => "typescript".to_string(),
        "rs" | "rust" => "rust".to_string(),
        "py" | "python" => "python".to_string(),
        "golang" | "go" => "go".to_string(),
        other => other.to_string(),
    }
}

fn parse_cargo_toml(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: toml::Value = toml::from_str(&raw).ok()?;
    value
        .get("package")?
        .get("name")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_package_json(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("name")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_go_mod(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let without_comment = line.split("//").next().unwrap_or("").trim();
        let mut parts = without_comment.split_whitespace();
        if parts.next() == Some("module")
            && let Some(mod_path) = parts.next()
        {
            let cleaned = mod_path.trim_matches('"').trim_matches('`');
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn parse_pyproject_toml(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: toml::Value = toml::from_str(&raw).ok()?;

    if let Some(name) = value
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_string());
    }

    value
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_package_discovery_monorepo_manifests() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        // Rust crate
        fs::create_dir_all(root.join("crates/core/src")).unwrap();
        fs::write(
            root.join("crates/core/Cargo.toml"),
            "[package]\nname = \"my-core\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("crates/core/src/lib.rs"), "pub fn hi() {}\n").unwrap();

        // TypeScript / npm package
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();
        fs::write(
            root.join("packages/ui/package.json"),
            r#"{"name": "@acme/ui", "version": "1.0.0"}"#,
        )
        .unwrap();
        fs::write(root.join("packages/ui/src/index.ts"), "export const x = 1;\n").unwrap();

        // Go module
        fs::create_dir_all(root.join("services/auth/internal")).unwrap();
        fs::write(
            root.join("services/auth/go.mod"),
            "module github.com/acme/auth\n\ngo 1.22\n",
        )
        .unwrap();
        fs::write(
            root.join("services/auth/internal/token.go"),
            "package internal\n",
        )
        .unwrap();

        // Python package
        fs::create_dir_all(root.join("ml/eval/eval_kit")).unwrap();
        fs::write(
            root.join("ml/eval/pyproject.toml"),
            "[project]\nname = \"eval-kit\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("ml/eval/eval_kit/run.py"), "def run(): pass\n").unwrap();

        let registry = PackageRegistry::discover(root, &[]).expect("discover packages");

        assert_eq!(
            registry.resolve_package_root("rust", "my-core"),
            Some("crates/core")
        );
        assert_eq!(
            registry.resolve_package_root("rust", "my_core"),
            Some("crates/core")
        );
        assert_eq!(
            registry.resolve_package_root("typescript", "@acme/ui"),
            Some("packages/ui")
        );
        assert_eq!(
            registry.resolve_package_root("javascript", "@acme/ui"),
            Some("packages/ui")
        );
        assert_eq!(
            registry.resolve_package_root("go", "github.com/acme/auth"),
            Some("services/auth")
        );
        assert_eq!(
            registry.resolve_package_root("python", "eval-kit"),
            Some("ml/eval")
        );
        assert_eq!(
            registry.resolve_package_root("python", "eval_kit"),
            Some("ml/eval")
        );

        assert_eq!(
            registry
                .owning_package("crates/core/src/lib.rs")
                .map(|p| p.root.as_str()),
            Some("crates/core")
        );
        assert_eq!(
            registry
                .owning_package("packages/ui/src/index.ts")
                .map(|p| p.name.as_str()),
            Some("@acme/ui")
        );
        assert_eq!(
            registry
                .owning_package("services/auth/internal/token.go")
                .map(|p| p.root.as_str()),
            Some("services/auth")
        );
        assert_eq!(
            registry
                .owning_package("ml/eval/eval_kit/run.py")
                .map(|p| p.root.as_str()),
            Some("ml/eval")
        );
    }

    #[test]
    fn test_owning_package_for_language_in_polyglot_monorepo() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        // Root Rust Cargo.toml + nested package.json inside src/web/
        fs::create_dir_all(root.join("src/web")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"polyglot-root\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/web/package.json"),
            r#"{"name": "@polyglot/web", "version": "1.0.0"}"#,
        )
        .unwrap();

        let registry = PackageRegistry::discover(root, &[]).expect("discover packages");

        // Rust file inside src/web/ must resolve to the root Cargo.toml, not src/web/package.json
        let rust_pkg = registry
            .owning_package_for_language("src/web/handler.rs", "rust")
            .expect("expected root rust package");
        assert_eq!(rust_pkg.name, "polyglot-root");
        assert_eq!(rust_pkg.root, "");
        assert_eq!(rust_pkg.language, "rust");

        // JS/TS files inside src/web/ must resolve to src/web/package.json
        for lang in ["typescript", "javascript", "ts", "js"] {
            let web_pkg = registry
                .owning_package_for_language("src/web/app.js", lang)
                .expect("expected nested web package");
            assert_eq!(web_pkg.name, "@polyglot/web");
            assert_eq!(web_pkg.root, "src/web");
        }
    }
}
