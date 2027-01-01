use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};

pub const BASELINE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFile {
    pub schema_version: u32,
    pub updated_at: String,
    pub entries: Vec<BaselineEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub fingerprint: String,
    pub rule_id: String,
    pub src_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycle_nodes: Vec<String>,
}

pub fn baseline_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".fascia").join("baseline.json")
}

pub fn baseline_exists(repo_root: &Path) -> bool {
    baseline_path(repo_root).exists()
}

pub(crate) fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

/// Canonicalizes a cycle node list by rotating so the lexicographically smallest node is first.
pub fn canonicalize_cycle_nodes(nodes: &[String]) -> Vec<String> {
    if nodes.is_empty() {
        return Vec::new();
    }

    let mut min_idx = 0usize;
    for (idx, node) in nodes.iter().enumerate().skip(1) {
        if node < &nodes[min_idx] {
            min_idx = idx;
        }
    }

    let mut rotated = Vec::with_capacity(nodes.len());
    rotated.extend_from_slice(&nodes[min_idx..]);
    rotated.extend_from_slice(&nodes[..min_idx]);
    rotated
}

/// Computes a stable, line-number-independent BLAKE3 fingerprint for an architectural violation:
/// `blake3(rule_id | src_file | dst_file | canonical_cycle_nodes)`.
pub fn violation_fingerprint(
    rule_id: &str,
    src_file: &str,
    dst_file: Option<&str>,
    cycle_nodes: &[String],
) -> String {
    let canonical_cycle = canonicalize_cycle_nodes(cycle_nodes);
    let mut hasher = blake3::Hasher::new();
    hasher.update(rule_id.as_bytes());
    hasher.update(b"|");
    hasher.update(normalize_rel_path(src_file).as_bytes());
    hasher.update(b"|");
    if let Some(dst) = dst_file {
        hasher.update(normalize_rel_path(dst).as_bytes());
    }
    hasher.update(b"|");
    for (idx, node) in canonical_cycle.iter().enumerate() {
        if idx > 0 {
            hasher.update(b",");
        }
        hasher.update(node.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

pub fn load_baseline(repo_root: &Path) -> Result<Option<BaselineFile>> {
    let path = baseline_path(repo_root);
    if !path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read baseline file {}", path.display()))?;
    let baseline: BaselineFile = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse baseline JSON {}", path.display()))?;

    if baseline.schema_version != BASELINE_SCHEMA_VERSION {
        bail!(
            "unsupported baseline schema_version {} in {} (expected {})",
            baseline.schema_version,
            path.display(),
            BASELINE_SCHEMA_VERSION
        );
    }

    Ok(Some(baseline))
}

pub fn load_baseline_fingerprints(repo_root: &Path) -> Result<Option<HashSet<String>>> {
    let Some(baseline) = load_baseline(repo_root)? else {
        return Ok(None);
    };
    Ok(Some(
        baseline
            .entries
            .into_iter()
            .map(|entry| entry.fingerprint)
            .collect(),
    ))
}

pub fn write_baseline(repo_root: &Path, entries: Vec<BaselineEntry>) -> Result<PathBuf> {
    let path = baseline_path(repo_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    // Deduplicate by fingerprint and sort deterministically so git diffs stay minimal.
    let mut by_fp: BTreeMap<String, BaselineEntry> = BTreeMap::new();
    for entry in entries {
        by_fp.entry(entry.fingerprint.clone()).or_insert(entry);
    }

    let file = BaselineFile {
        schema_version: BASELINE_SCHEMA_VERSION,
        updated_at: Utc::now().to_rfc3339(),
        entries: by_fp.into_values().collect(),
    };

    let mut json = serde_json::to_string_pretty(&file)
        .context("failed to serialize baseline file to JSON")?;
    json.push('\n');

    std::fs::write(&path, json)
        .with_context(|| format!("failed to write baseline file {}", path.display()))?;

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_violation_fingerprint_is_line_independent_and_cycle_canonical() {
        let fp1 = violation_fingerprint("ARCH-001", "src/domain/a.rs", Some("src/cli/b.rs"), &[]);
        let fp2 = violation_fingerprint(
            "ARCH-001",
            "./src/domain/a.rs",
            Some("./src/cli/b.rs"),
            &[],
        );
        assert_eq!(fp1, fp2);

        let cyc1 = violation_fingerprint(
            "ARCH-002",
            "a",
            None,
            &["c".to_string(), "a".to_string(), "b".to_string()],
        );
        let cyc2 = violation_fingerprint(
            "ARCH-002",
            "a",
            None,
            &["a".to_string(), "b".to_string(), "c".to_string()],
        );
        assert_eq!(cyc1, cyc2);
    }

    #[test]
    fn test_baseline_roundtrip_writes_deterministic_json() {
        let dir = tempdir().expect("tempdir");
        assert!(!baseline_exists(dir.path()));
        assert!(load_baseline(dir.path()).expect("load missing").is_none());

        let entries = vec![
            BaselineEntry {
                fingerprint: "bbb".to_string(),
                rule_id: "ARCH-002".to_string(),
                src_file: "src/b.rs".to_string(),
                dst_file: Some("src/c.rs".to_string()),
                cycle_nodes: Vec::new(),
            },
            BaselineEntry {
                fingerprint: "aaa".to_string(),
                rule_id: "ARCH-001".to_string(),
                src_file: "src/a.rs".to_string(),
                dst_file: Some("src/b.rs".to_string()),
                cycle_nodes: Vec::new(),
            },
        ];

        let path = write_baseline(dir.path(), entries).expect("write_baseline");
        assert_eq!(path, baseline_path(dir.path()));
        assert!(baseline_exists(dir.path()));

        let loaded = load_baseline(dir.path())
            .expect("load_baseline")
            .expect("baseline should exist");
        assert_eq!(loaded.schema_version, 1);
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[0].fingerprint, "aaa");
        assert_eq!(loaded.entries[1].fingerprint, "bbb");
    }
}
