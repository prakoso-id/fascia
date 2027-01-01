pub mod languages;
pub mod packages;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::config::{ArchitectureConfig, Config, validate_config};
use crate::ledger::{
    IndexLock, StateDb,
    models::{EdgeInput, FileRecord},
};
use packages::{build_exclude_globset, normalize_rel_path, parent_rel_dir};

pub use languages::{ExtractedFile, LanguageAdapter, LanguageRegistry, ResolveContext};
pub use packages::{PackageInfo, PackageRegistry};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSummary {
    pub total_files: usize,
    pub indexed_files: usize,
    pub skipped_unchanged: usize,
    pub skipped_unreadable_or_large: usize,
    pub removed_files: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFreshness {
    pub missing_index: bool,
    pub stale_files_count: usize,
}

struct CandidateFile {
    record: FileRecord,
    source: String,
}

struct CompiledLayerMatcher<'a> {
    layers: Vec<(&'a str, GlobSet)>,
}

impl<'a> CompiledLayerMatcher<'a> {
    fn from_config(arch: &'a ArchitectureConfig) -> Result<Self> {
        let mut layers = Vec::with_capacity(arch.layers.len());
        for layer in &arch.layers {
            let mut builder = GlobSetBuilder::new();
            for pattern in &layer.paths {
                let norm = normalize_rel_path(pattern);
                let glob = GlobBuilder::new(&norm)
                    .literal_separator(true)
                    .build()
                    .with_context(|| {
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
            layers.push((layer.name.as_str(), set));
        }
        Ok(Self { layers })
    }

    fn resolve(&self, rel_path: &str) -> Result<Option<String>> {
        let normalized = normalize_rel_path(rel_path);
        let mut matched: Vec<&str> = Vec::new();
        for (name, set) in &self.layers {
            if set.is_match(&normalized) {
                matched.push(*name);
            }
        }
        match matched.len() {
            0 => Ok(None),
            1 => Ok(Some(matched[0].to_string())),
            _ => bail!(
                "path '{}' matches overlapping layers: {}",
                normalized,
                matched.join(", ")
            ),
        }
    }
}

pub fn index_repo(repo_root: &Path, config: &Config, full: bool) -> Result<IndexSummary> {
    index_repo_with_registry(
        repo_root,
        config,
        full,
        &LanguageRegistry::default_registry(),
    )
}

pub fn index_repo_with_registry(
    repo_root: &Path,
    config: &Config,
    full: bool,
    registry: &LanguageRegistry,
) -> Result<IndexSummary> {
    let started = Instant::now();
    validate_config(config)?;

    let _lock = IndexLock::acquire(repo_root)?;
    let mut db = StateDb::open_read_write(repo_root)?;
    let packages = PackageRegistry::discover(repo_root, &config.index.exclude)?;
    let exclude_set = build_exclude_globset(&config.index.exclude)?;
    let layer_matcher = CompiledLayerMatcher::from_config(&config.architecture)?;
    let indexed_at = Utc::now().to_rfc3339();

    // Pass 1: Walk repository, filter by excludes & language adapters, hash files,
    // and build the complete known_files set + PackageRegistry.
    let mut candidates: Vec<CandidateFile> = Vec::new();
    let mut known_files: HashSet<String> = HashSet::new();
    let mut skipped_unreadable_or_large = 0usize;

    let walker = build_repo_walker(repo_root);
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

        let Some(adapter) = matching_adapter(&rel_path, config, registry) else {
            continue;
        };

        let Ok(meta) = std::fs::metadata(abs_path) else {
            skipped_unreadable_or_large += 1;
            continue;
        };
        if meta.len() > config.index.max_file_bytes {
            skipped_unreadable_or_large += 1;
            continue;
        }

        let Ok(bytes) = std::fs::read(abs_path) else {
            skipped_unreadable_or_large += 1;
            continue;
        };
        if bytes.len() as u64 > config.index.max_file_bytes {
            skipped_unreadable_or_large += 1;
            continue;
        }

        let Ok(source) = String::from_utf8(bytes) else {
            skipped_unreadable_or_large += 1;
            continue;
        };

        let blake3_hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let size_bytes = i64::try_from(source.len()).unwrap_or(i64::MAX);
        let loc = count_lines(&source);
        let package_root = packages
            .owning_package_for_language(&rel_path, adapter.language_id())
            .map(|p| p.root.clone())
            .unwrap_or_default();
        let module_path = parent_rel_dir(&rel_path);
        let layer_name = layer_matcher.resolve(&rel_path)?;
        let is_test = is_test_path(&rel_path);

        known_files.insert(rel_path.clone());
        candidates.push(CandidateFile {
            record: FileRecord {
                id: 0,
                path: rel_path,
                language: adapter.language_id().to_string(),
                package_root,
                module_path,
                layer_name,
                is_test,
                blake3: blake3_hash,
                mtime_ns,
                size_bytes,
                loc,
                indexed_at: indexed_at.clone(),
            },
            source,
        });
    }

    candidates.sort_by(|a, b| a.record.path.cmp(&b.record.path));

    let existing_by_path: HashMap<String, FileRecord> = db
        .list_files()?
        .into_iter()
        .map(|f| (f.path.clone(), f))
        .collect();

    // Determine which files need re-indexing without mutating StateDb yet.
    let mut changed_indices: Vec<usize> = Vec::new();
    let mut skipped_unchanged = 0usize;

    for (idx, cand) in candidates.iter().enumerate() {
        let unchanged = !full
            && existing_by_path.get(&cand.record.path).is_some_and(|prev| {
                prev.blake3 == cand.record.blake3
                    && prev.language == cand.record.language
                    && prev.package_root == cand.record.package_root
                    && prev.module_path == cand.record.module_path
                    && prev.layer_name == cand.record.layer_name
            });

        if unchanged {
            skipped_unchanged += 1;
        } else {
            changed_indices.push(idx);
        }
    }

    // Pass 2 (in-memory): Extract symbols and edges with full ResolveContext BEFORE
    // committing any new blake3 hashes to StateDb so an extraction error never leaves
    // files marked up-to-date with stale/missing symbols or edges.
    let ctx = ResolveContext {
        repo_root,
        known_files: &known_files,
        packages: &packages,
    };

    let mut extracted_batch = Vec::with_capacity(changed_indices.len());
    for idx in changed_indices {
        let cand = &mut candidates[idx];
        let Some(adapter) = registry.adapter_for_language(&cand.record.language) else {
            continue;
        };

        let extracted = adapter.extract(&cand.record.path, &cand.source, &ctx)?;
        if extracted.is_test_file {
            cand.record.is_test = true;
        }

        let resolved_edges: Vec<EdgeInput> = extracted
            .edges
            .into_iter()
            .map(|mut edge| {
                if let Some(dst_path) = edge.dst_file_path.take() {
                    let norm = normalize_rel_path(&dst_path);
                    if known_files.contains(&norm) {
                        edge.dst_file_path = Some(norm);
                        edge.external = false;
                    } else if edge.dst_file_id.is_none() {
                        edge.external = true;
                    }
                } else if edge.dst_file_id.is_none() {
                    edge.external = true;
                }
                edge
            })
            .collect();

        extracted_batch.push((idx, extracted.symbols, resolved_edges));
    }

    // Commit to StateDb only after all extractions succeed:
    // 1) Remove deleted files.
    // 2) Upsert all changed file metadata so every target exists for cross-file edge FKs.
    // 3) Replace symbols and edges for each changed file.
    let removed_files = db.delete_files_not_in(&known_files)?;

    let mut upserted_ids = Vec::with_capacity(extracted_batch.len());
    for (idx, _, _) in &extracted_batch {
        let file_id = db.upsert_file_metadata(&candidates[*idx].record)?;
        upserted_ids.push(file_id);
    }

    let mut indexed_files = 0usize;
    for ((_, symbols, resolved_edges), file_id) in extracted_batch.into_iter().zip(upserted_ids) {
        db.replace_file_symbols_and_edges(file_id, &symbols, &resolved_edges)?;
        indexed_files += 1;
    }

    let total_files = indexed_files + skipped_unchanged + skipped_unreadable_or_large;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(IndexSummary {
        total_files,
        indexed_files,
        skipped_unchanged,
        skipped_unreadable_or_large,
        removed_files,
        duration_ms,
    })
}

pub fn compute_freshness(
    repo_root: &Path,
    config: &Config,
    db: Option<&StateDb>,
) -> Result<IndexFreshness> {
    compute_freshness_with_registry(
        repo_root,
        config,
        db,
        &LanguageRegistry::default_registry(),
    )
}

/// Strictly lock-free, read-only freshness check. Never creates `.fascia/` or acquires locks.
pub fn compute_freshness_with_registry(
    repo_root: &Path,
    config: &Config,
    db: Option<&StateDb>,
    registry: &LanguageRegistry,
) -> Result<IndexFreshness> {
    let owned_db: Option<StateDb>;
    let db_ref = match db {
        Some(existing) => existing,
        None => {
            owned_db = StateDb::open_read_only(repo_root)?;
            match owned_db.as_ref() {
                Some(opened) => opened,
                None => {
                    return Ok(IndexFreshness {
                        missing_index: true,
                        stale_files_count: 0,
                    });
                }
            }
        }
    };

    let exclude_set = build_exclude_globset(&config.index.exclude)?;
    let existing_by_path: HashMap<String, FileRecord> = db_ref
        .list_files()?
        .into_iter()
        .map(|f| (f.path.clone(), f))
        .collect();

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut stale_files_count = 0usize;

    let walker = build_repo_walker(repo_root);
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

        if matching_adapter(&rel_path, config, registry).is_none() {
            continue;
        }

        let Ok(meta) = std::fs::metadata(abs_path) else {
            continue;
        };
        if meta.len() > config.index.max_file_bytes {
            continue;
        }

        let Ok(bytes) = std::fs::read(abs_path) else {
            continue;
        };
        if bytes.len() as u64 > config.index.max_file_bytes {
            continue;
        }
        let Ok(source) = String::from_utf8(bytes) else {
            continue;
        };

        let current_hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        seen_paths.insert(rel_path.clone());

        match existing_by_path.get(&rel_path) {
            Some(prev) if prev.blake3 == current_hash => {}
            _ => {
                stale_files_count += 1;
            }
        }
    }

    for path in existing_by_path.keys() {
        if !seen_paths.contains(path) {
            stale_files_count += 1;
        }
    }

    Ok(IndexFreshness {
        missing_index: false,
        stale_files_count,
    })
}

fn build_repo_walker(repo_root: &Path) -> ignore::Walk {
    WalkBuilder::new(repo_root)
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
        .build()
}

fn matching_adapter<'a>(
    rel_path: &str,
    config: &Config,
    registry: &'a LanguageRegistry,
) -> Option<&'a dyn LanguageAdapter> {
    let adapter = registry.adapter_for_path(rel_path)?;
    if let Some(allowed) = &config.project.languages
        && !allowed
            .iter()
            .any(|lang| lang.eq_ignore_ascii_case(adapter.language_id()))
    {
        return None;
    }
    Some(adapter)
}

fn count_lines(source: &str) -> i64 {
    if source.is_empty() {
        0
    } else {
        i64::try_from(source.lines().count()).unwrap_or(i64::MAX)
    }
}

fn is_test_path(rel_path: &str) -> bool {
    let norm = normalize_rel_path(rel_path);
    if norm.starts_with("tests/")
        || norm.contains("/tests/")
        || norm.starts_with("__tests__/")
        || norm.contains("/__tests__/")
    {
        return true;
    }

    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name);

    stem.ends_with("_test")
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
        || stem.starts_with("test_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    use crate::config::LayerConfig;
    use crate::ledger::models::{EdgeConfidence, EdgeInput, EdgeKind, SymbolInput};

    struct StubAdapter;

    impl LanguageAdapter for StubAdapter {
        fn language_id(&self) -> &'static str {
            "stub"
        }

        fn extensions(&self) -> &'static [&'static str] {
            &["stub"]
        }

        fn extract(
            &self,
            rel_path: &str,
            source: &str,
            ctx: &ResolveContext,
        ) -> Result<ExtractedFile> {
            let mut symbols = Vec::new();
            let mut edges = Vec::new();

            for (idx, line) in source.lines().enumerate() {
                let line_no = (idx + 1) as i64;
                if let Some(name) = line.strip_prefix("fn ") {
                    let sym_name = name.trim().to_string();
                    symbols.push(SymbolInput {
                        name: sym_name.clone(),
                        qualified_name: format!("{rel_path}::{sym_name}"),
                        kind: "function".to_string(),
                        visibility: "public".to_string(),
                        is_test: false,
                        start_line: line_no,
                        end_line: line_no,
                    });
                } else if let Some(target) = line.strip_prefix("import ") {
                    let raw = target.trim().to_string();
                    let is_internal = ctx.known_files.contains(&raw);
                    edges.push(EdgeInput {
                        src_symbol_id: None,
                        dst_file_id: None,
                        dst_file_path: if is_internal { Some(raw.clone()) } else { None },
                        dst_symbol_id: None,
                        dst_raw: raw,
                        kind: EdgeKind::Import,
                        confidence: EdgeConfidence::Exact,
                        is_test: false,
                        external: !is_internal,
                        line: line_no,
                    });
                }
            }

            Ok(ExtractedFile {
                symbols,
                edges,
                is_test_file: false,
            })
        }
    }

    fn stub_registry() -> LanguageRegistry {
        LanguageRegistry::from_adapters(vec![Box::new(StubAdapter)])
    }

    #[test]
    fn test_incremental_index_skips_unchanged_and_removes_deleted() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src/domain")).unwrap();
        fs::create_dir_all(root.join("src/infra")).unwrap();
        fs::write(
            root.join("src/domain/a.stub"),
            "import src/infra/b.stub\nfn alpha\n",
        )
        .unwrap();
        fs::write(root.join("src/infra/b.stub"), "fn beta\n").unwrap();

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

        let registry = stub_registry();

        // First run: indexes both files
        let first = index_repo_with_registry(root, &config, false, &registry)
            .expect("first index run");
        assert_eq!(first.total_files, 2);
        assert_eq!(first.indexed_files, 2);
        assert_eq!(first.skipped_unchanged, 0);
        assert_eq!(first.removed_files, 0);

        // Verify symbols, edges, and layers stored in StateDb
        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db should exist");
        let files = db.list_files().expect("list_files");
        assert_eq!(files.len(), 2);
        let a_file = files.iter().find(|f| f.path == "src/domain/a.stub").unwrap();
        let b_file = files.iter().find(|f| f.path == "src/infra/b.stub").unwrap();
        assert_eq!(a_file.layer_name.as_deref(), Some("domain"));
        assert_eq!(a_file.module_path, "src/domain");
        assert_eq!(b_file.layer_name.as_deref(), Some("infra"));
        let edges = db.list_edges().expect("list_edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].src_file_id, a_file.id);
        assert_eq!(edges[0].dst_file_id, Some(b_file.id));
        assert!(!edges[0].external);
        drop(db);

        // Second run without changes: skips both
        let second = index_repo_with_registry(root, &config, false, &registry)
            .expect("second index run");
        assert_eq!(second.indexed_files, 0);
        assert_eq!(second.skipped_unchanged, 2);
        assert_eq!(second.removed_files, 0);

        // Modify 1 file: re-indexes only that 1 file
        fs::write(
            root.join("src/domain/a.stub"),
            "import src/infra/b.stub\nfn alpha_v2\n",
        )
        .unwrap();
        let third = index_repo_with_registry(root, &config, false, &registry)
            .expect("third index run");
        assert_eq!(third.indexed_files, 1);
        assert_eq!(third.skipped_unchanged, 1);
        assert_eq!(third.removed_files, 0);

        // Delete 1 file: reports removed_files == 1
        fs::remove_file(root.join("src/infra/b.stub")).unwrap();
        let fourth = index_repo_with_registry(root, &config, false, &registry)
            .expect("fourth index run");
        assert_eq!(fourth.removed_files, 1);
        assert_eq!(fourth.total_files, 1);
    }

    #[test]
    fn test_review_focus_skips_binary_invalid_utf8_and_oversized_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/valid.stub"), "fn good\n").unwrap();
        // Oversized file (> 64 bytes)
        fs::write(root.join("src/huge.stub"), "a".repeat(256)).unwrap();
        // Invalid UTF-8 binary file
        fs::write(root.join("src/binary.stub"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();

        let mut config = Config::default();
        config.index.max_file_bytes = 64;

        let registry = stub_registry();
        let summary = index_repo_with_registry(root, &config, false, &registry)
            .expect("indexing must succeed despite binary and oversized files");

        assert_eq!(summary.skipped_unreadable_or_large, 2);
        assert_eq!(summary.indexed_files, 1);

        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db should exist");
        let files = db.list_files().expect("list_files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/valid.stub");
    }

    #[test]
    fn test_compute_freshness_detects_missing_and_stale_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.stub"), "fn main\n").unwrap();

        let config = Config::default();
        let registry = stub_registry();

        // Before indexing: missing_index == true and .fascia/ must NOT be created
        let before = compute_freshness_with_registry(root, &config, None, &registry)
            .expect("compute_freshness before indexing");
        assert!(before.missing_index);
        assert_eq!(before.stale_files_count, 0);
        assert!(
            !root.join(".fascia").exists(),
            "compute_freshness must be strictly read-only and never create .fascia/"
        );

        // Index the repo
        index_repo_with_registry(root, &config, false, &registry).expect("index_repo");

        // Right after indexing: stale_files_count == 0
        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db should exist");
        let fresh = compute_freshness_with_registry(root, &config, Some(&db), &registry)
            .expect("compute_freshness right after indexing");
        assert!(!fresh.missing_index);
        assert_eq!(fresh.stale_files_count, 0);

        // Modify one source file without touching .fascia/
        fs::write(root.join("src/app.stub"), "fn main_updated\n").unwrap();
        let stale = compute_freshness_with_registry(root, &config, Some(&db), &registry)
            .expect("compute_freshness after modifying file");
        assert!(!stale.missing_index);
        assert_eq!(stale.stale_files_count, 1);
    }

    struct FailingOnKeywordAdapter;

    impl LanguageAdapter for FailingOnKeywordAdapter {
        fn language_id(&self) -> &'static str {
            "stub"
        }

        fn extensions(&self) -> &'static [&'static str] {
            &["stub"]
        }

        fn extract(
            &self,
            rel_path: &str,
            source: &str,
            ctx: &ResolveContext,
        ) -> Result<ExtractedFile> {
            if source.contains("FAIL_EXTRACT") {
                bail!("simulated extraction failure in {rel_path}");
            }
            StubAdapter.extract(rel_path, source, ctx)
        }
    }

    #[test]
    fn test_failed_extract_does_not_commit_new_hash_and_remains_stale() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        let a_v1 = "fn a_v1\n";
        let b_v1 = "fn b_v1\n";
        fs::write(root.join("src/a.stub"), a_v1).unwrap();
        fs::write(root.join("src/b.stub"), b_v1).unwrap();

        let config = Config::default();
        let registry = LanguageRegistry::from_adapters(vec![Box::new(FailingOnKeywordAdapter)]);

        // Initial index succeeds
        let initial = index_repo_with_registry(root, &config, false, &registry)
            .expect("initial index");
        assert_eq!(initial.indexed_files, 2);

        let a_v1_hash = blake3::hash(a_v1.as_bytes()).to_hex().to_string();
        let b_v1_hash = blake3::hash(b_v1.as_bytes()).to_hex().to_string();

        // Modify both files; b.stub triggers an extraction error
        fs::write(root.join("src/a.stub"), "fn a_v2\n").unwrap();
        fs::write(root.join("src/b.stub"), "FAIL_EXTRACT\n").unwrap();

        let err = index_repo_with_registry(root, &config, false, &registry)
            .expect_err("index must fail when adapter.extract errors");
        assert!(err.to_string().contains("simulated extraction failure"));

        // Neither file's new blake3 hash should have been committed to StateDb
        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db should exist");
        let files = db.list_files().expect("list_files");
        let a_rec = files.iter().find(|f| f.path == "src/a.stub").unwrap();
        let b_rec = files.iter().find(|f| f.path == "src/b.stub").unwrap();
        assert_eq!(a_rec.blake3, a_v1_hash);
        assert_eq!(b_rec.blake3, b_v1_hash);

        // Both modified files must still be reported as stale for retry
        let freshness = compute_freshness_with_registry(root, &config, Some(&db), &registry)
            .expect("compute_freshness");
        assert_eq!(freshness.stale_files_count, 2);
        drop(db);

        // Once fixed, retry re-indexes both files cleanly
        fs::write(root.join("src/b.stub"), "fn b_v2\n").unwrap();
        let retry = index_repo_with_registry(root, &config, false, &registry)
            .expect("retry index after fixing extract failure");
        assert_eq!(retry.indexed_files, 2);
        assert_eq!(retry.skipped_unchanged, 0);

        let after_retry = compute_freshness_with_registry(root, &config, None, &registry)
            .expect("compute_freshness after retry");
        assert_eq!(after_retry.stale_files_count, 0);
    }
}
