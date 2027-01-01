use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::graph::normalize_rel_path;
use crate::index::{IndexFreshness, compute_freshness};
use crate::ledger::{
    StateDb,
    git::changed_files_since,
    models::{EdgeConfidence, EdgeKind, EdgeRecord, FileRecord},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactOptions {
    pub paths: Vec<String>,
    pub base_ref: Option<String>,
    pub max_depth: usize,
    pub include_scoped_calls: bool,
}

impl Default for ImpactOptions {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            base_ref: None,
            max_depth: 5,
            include_scoped_calls: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactEntry {
    pub path: String,
    pub depth: usize,
    pub layer: Option<String>,
    pub is_test: bool,
    pub via: String,
    pub edge_kind: EdgeKind,
    pub confidence: EdgeConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactReport {
    pub index_freshness: IndexFreshness,
    pub changed_paths: Vec<String>,
    pub max_depth: usize,
    pub include_scoped_calls: bool,
    pub direct_dependents: Vec<ImpactEntry>,
    pub transitive_dependents: Vec<ImpactEntry>,
    pub impacted_layers: Vec<String>,
    pub impacted_tests: Vec<String>,
}

/// Review Focus #3: Impact analysis traverses reverse `Exact` import/export edges
/// (and `Scoped`/`Exact` call edges when `include_scoped_calls == true`),
/// strictly EXCLUDING `EdgeConfidence::Heuristic` edges so unrelated `new()`/`run()`
/// methods never explode blast radius.
fn is_impact_edge(edge: &EdgeRecord, include_scoped_calls: bool) -> bool {
    if edge.external || edge.dst_file_id.is_none() {
        return false;
    }
    match edge.confidence {
        EdgeConfidence::Exact => {
            matches!(edge.kind, EdgeKind::Import | EdgeKind::Export)
                || (include_scoped_calls && edge.kind == EdgeKind::Call)
        }
        EdgeConfidence::Scoped => include_scoped_calls && edge.kind == EdgeKind::Call,
        EdgeConfidence::Heuristic => false,
    }
}

pub fn analyze_impact(
    repo_root: &Path,
    config: &Config,
    opts: ImpactOptions,
) -> Result<ImpactReport> {
    let changed_paths: Vec<String> = if !opts.paths.is_empty() {
        let set: BTreeSet<String> = opts
            .paths
            .iter()
            .map(|p| normalize_rel_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        set.into_iter().collect()
    } else {
        changed_files_since(repo_root, opts.base_ref.as_deref())?
    };

    let db = StateDb::open_read_only(repo_root)?;
    let index_freshness = compute_freshness(repo_root, config, db.as_ref())?;

    let Some(db) = db else {
        return Ok(ImpactReport {
            index_freshness,
            changed_paths,
            max_depth: opts.max_depth,
            include_scoped_calls: opts.include_scoped_calls,
            direct_dependents: Vec::new(),
            transitive_dependents: Vec::new(),
            impacted_layers: Vec::new(),
            impacted_tests: Vec::new(),
        });
    };

    let files = db.list_files()?;
    let edges = db.list_edges()?;

    let files_by_id: HashMap<i64, &FileRecord> = files.iter().map(|f| (f.id, f)).collect();
    let id_by_path: HashMap<&str, i64> = files.iter().map(|f| (f.path.as_str(), f.id)).collect();

    // Build reverse dependency adjacency: dst_file_id -> Vec<(src_file_id, kind, confidence)>
    let mut reverse_adj: HashMap<i64, Vec<(i64, EdgeKind, EdgeConfidence)>> = HashMap::new();
    for edge in &edges {
        if !is_impact_edge(edge, opts.include_scoped_calls) {
            continue;
        }
        let Some(dst_id) = edge.dst_file_id else {
            continue;
        };
        if edge.src_file_id == dst_id {
            continue;
        }
        reverse_adj
            .entry(dst_id)
            .or_default()
            .push((edge.src_file_id, edge.kind, edge.confidence));
    }

    // Sort adjacency lists deterministically (prefer Exact Import/Export over Scoped Call).
    for list in reverse_adj.values_mut() {
        list.sort_by(|a, b| {
            let rank = |k: EdgeKind, c: EdgeConfidence| -> u8 {
                match (c, k) {
                    (EdgeConfidence::Exact, EdgeKind::Import) => 0,
                    (EdgeConfidence::Exact, EdgeKind::Export) => 1,
                    (EdgeConfidence::Exact, EdgeKind::Call) => 2,
                    (EdgeConfidence::Scoped, EdgeKind::Call) => 3,
                    _ => 4,
                }
            };
            let path_a = files_by_id.get(&a.0).map(|f| f.path.as_str()).unwrap_or("");
            let path_b = files_by_id.get(&b.0).map(|f| f.path.as_str()).unwrap_or("");
            rank(a.1, a.2)
                .cmp(&rank(b.1, b.2))
                .then_with(|| path_a.cmp(path_b))
        });
    }

    let mut visited: HashSet<i64> = HashSet::new();
    let mut queue: VecDeque<(i64, usize)> = VecDeque::new();
    let mut impacted_layers: BTreeSet<String> = BTreeSet::new();
    let mut impacted_tests: BTreeSet<String> = BTreeSet::new();

    for path in &changed_paths {
        if let Some(&fid) = id_by_path.get(path.as_str())
            && visited.insert(fid)
        {
            queue.push_back((fid, 0));
            if let Some(file) = files_by_id.get(&fid) {
                if let Some(layer) = &file.layer_name {
                    impacted_layers.insert(layer.clone());
                }
                if file.is_test {
                    impacted_tests.insert(file.path.clone());
                }
            }
        }
    }

    let mut direct_dependents: Vec<ImpactEntry> = Vec::new();
    let mut transitive_dependents: Vec<ImpactEntry> = Vec::new();

    while let Some((curr_id, depth)) = queue.pop_front() {
        if depth >= opts.max_depth {
            continue;
        }
        let via_path = files_by_id
            .get(&curr_id)
            .map(|f| f.path.clone())
            .unwrap_or_default();

        if let Some(dependents) = reverse_adj.get(&curr_id) {
            for &(dep_id, kind, confidence) in dependents {
                if !visited.insert(dep_id) {
                    continue;
                }
                let next_depth = depth + 1;
                queue.push_back((dep_id, next_depth));

                let Some(dep_file) = files_by_id.get(&dep_id) else {
                    continue;
                };
                if let Some(layer) = &dep_file.layer_name {
                    impacted_layers.insert(layer.clone());
                }
                if dep_file.is_test {
                    impacted_tests.insert(dep_file.path.clone());
                } else {
                    let entry = ImpactEntry {
                        path: dep_file.path.clone(),
                        depth: next_depth,
                        layer: dep_file.layer_name.clone(),
                        is_test: dep_file.is_test,
                        via: via_path.clone(),
                        edge_kind: kind,
                        confidence,
                    };
                    if next_depth == 1 {
                        direct_dependents.push(entry);
                    } else {
                        transitive_dependents.push(entry);
                    }
                }
            }
        }
    }

    direct_dependents.sort_by(|a, b| a.path.cmp(&b.path));
    transitive_dependents.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| a.path.cmp(&b.path)));

    Ok(ImpactReport {
        index_freshness,
        changed_paths,
        max_depth: opts.max_depth,
        include_scoped_calls: opts.include_scoped_calls,
        direct_dependents,
        transitive_dependents,
        impacted_layers: impacted_layers.into_iter().collect(),
        impacted_tests: impacted_tests.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    use crate::config::LayerConfig;
    use crate::index::index_repo;
    use crate::ledger::{EdgeInput, FileRecord, StateDb};

    #[test]
    fn test_impact_reverse_bfs_and_impacted_tests() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"ifix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src/core")).unwrap();
        fs::create_dir_all(root.join("src/service")).unwrap();
        fs::create_dir_all(root.join("src/handler")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();

        fs::write(
            root.join("src/lib.rs"),
            "pub mod core;\npub mod service;\npub mod handler;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/core/mod.rs"),
            "pub fn compute() -> i32 { 1 }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/service/mod.rs"),
            "use crate::core::compute;\npub fn serve() -> i32 { compute() }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/handler/mod.rs"),
            "use crate::service::serve;\npub fn handle() -> i32 { serve() }\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/handler_test.rs"),
            "use ifix::handler::handle;\n#[test]\nfn it_works() { assert_eq!(handle(), 1); }\n",
        )
        .unwrap();

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "core".to_string(),
                paths: vec!["src/core/**".to_string()],
            },
            LayerConfig {
                name: "service".to_string(),
                paths: vec!["src/service/**".to_string()],
            },
            LayerConfig {
                name: "handler".to_string(),
                paths: vec!["src/handler/**".to_string()],
            },
        ];

        // Missing index check: strictly lock-free read-only
        let missing = analyze_impact(
            root,
            &config,
            ImpactOptions {
                paths: vec!["src/core/mod.rs".to_string()],
                ..ImpactOptions::default()
            },
        )
        .expect("impact on missing index");
        assert!(missing.index_freshness.missing_index);
        assert!(!root.join(".fascia").exists());

        index_repo(root, &config, false).expect("index fixture");

        let report = analyze_impact(
            root,
            &config,
            ImpactOptions {
                paths: vec!["src/core/mod.rs".to_string()],
                ..ImpactOptions::default()
            },
        )
        .expect("analyze_impact");

        assert!(!report.index_freshness.missing_index);
        assert_eq!(report.changed_paths, vec!["src/core/mod.rs".to_string()]);

        let direct_paths: Vec<&str> = report
            .direct_dependents
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        assert!(
            direct_paths.contains(&"src/service/mod.rs"),
            "expected src/service/mod.rs in direct_dependents, got {:?}",
            report.direct_dependents
        );

        let transitive_paths: Vec<&str> = report
            .transitive_dependents
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        assert!(
            transitive_paths.contains(&"src/handler/mod.rs"),
            "expected src/handler/mod.rs in transitive_dependents, got {:?}",
            report.transitive_dependents
        );

        assert!(report.impacted_layers.contains(&"core".to_string()));
        assert!(report.impacted_layers.contains(&"service".to_string()));
        assert!(report.impacted_layers.contains(&"handler".to_string()));
        assert!(
            report
                .impacted_tests
                .contains(&"tests/handler_test.rs".to_string()),
            "expected tests/handler_test.rs in impacted_tests, got {:?}",
            report.impacted_tests
        );
    }

    #[test]
    fn test_review_focus_heuristic_calls_do_not_explode_impact() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/mod_a.rs"),
            "pub struct A;\nimpl A { pub fn new() -> Self { Self } }\npub fn use_a() { let _ = A::new(); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/mod_b.rs"),
            "pub struct B;\nimpl B { pub fn new() -> Self { Self } }\npub fn use_b() { let _ = B::new(); }\n",
        )
        .unwrap();

        let config = Config::default();

        // Populate StateDb directly with a Heuristic call edge from mod_b -> mod_a
        // (simulating an unresolved/heuristic `new()` match across unrelated modules)
        // to prove analyze_impact strictly excludes EdgeConfidence::Heuristic edges.
        let mut db = StateDb::open_read_write(root).expect("open db");
        let file_a_id = db
            .upsert_file_metadata(&FileRecord {
                id: 0,
                path: "src/mod_a.rs".to_string(),
                language: "rust".to_string(),
                package_root: String::new(),
                module_path: "src".to_string(),
                layer_name: None,
                is_test: false,
                blake3: "hash_a".to_string(),
                mtime_ns: 1,
                size_bytes: 10,
                loc: 3,
                indexed_at: "2027-01-01T00:00:00Z".to_string(),
            })
            .unwrap();
        let file_b_id = db
            .upsert_file_metadata(&FileRecord {
                id: 0,
                path: "src/mod_b.rs".to_string(),
                language: "rust".to_string(),
                package_root: String::new(),
                module_path: "src".to_string(),
                layer_name: None,
                is_test: false,
                blake3: "hash_b".to_string(),
                mtime_ns: 1,
                size_bytes: 10,
                loc: 3,
                indexed_at: "2027-01-01T00:00:00Z".to_string(),
            })
            .unwrap();

        db.replace_file_symbols_and_edges(
            file_b_id,
            &[],
            &[EdgeInput {
                src_symbol_id: None,
                dst_file_id: Some(file_a_id),
                dst_file_path: Some("src/mod_a.rs".to_string()),
                dst_symbol_id: None,
                dst_raw: "new".to_string(),
                kind: EdgeKind::Call,
                confidence: EdgeConfidence::Heuristic,
                is_test: false,
                external: false,
                line: 3,
            }],
        )
        .unwrap();
        drop(db);

        let report = analyze_impact(
            root,
            &config,
            ImpactOptions {
                paths: vec!["src/mod_a.rs".to_string()],
                include_scoped_calls: true,
                ..ImpactOptions::default()
            },
        )
        .expect("analyze_impact");

        assert!(
            report.direct_dependents.is_empty(),
            "Heuristic call edge must NOT include mod_b in direct_dependents: {:?}",
            report.direct_dependents
        );
        assert!(
            report.transitive_dependents.is_empty(),
            "Heuristic call edge must NOT include mod_b in transitive_dependents: {:?}",
            report.transitive_dependents
        );

        // Also verify a Scoped call edge is included when include_scoped_calls == true
        // and excluded when include_scoped_calls == false.
        let mut db = StateDb::open_read_write(root).expect("reopen db");
        let file_c_id = db
            .upsert_file_metadata(&FileRecord {
                id: 0,
                path: "src/mod_c.rs".to_string(),
                language: "rust".to_string(),
                package_root: String::new(),
                module_path: "src".to_string(),
                layer_name: None,
                is_test: false,
                blake3: "hash_c".to_string(),
                mtime_ns: 1,
                size_bytes: 10,
                loc: 1,
                indexed_at: "2027-01-01T00:00:00Z".to_string(),
            })
            .unwrap();
        db.replace_file_symbols_and_edges(
            file_c_id,
            &[],
            &[EdgeInput {
                src_symbol_id: None,
                dst_file_id: Some(file_a_id),
                dst_file_path: Some("src/mod_a.rs".to_string()),
                dst_symbol_id: None,
                dst_raw: "A::new".to_string(),
                kind: EdgeKind::Call,
                confidence: EdgeConfidence::Scoped,
                is_test: false,
                external: false,
                line: 1,
            }],
        )
        .unwrap();
        drop(db);

        let with_scoped = analyze_impact(
            root,
            &config,
            ImpactOptions {
                paths: vec!["src/mod_a.rs".to_string()],
                include_scoped_calls: true,
                ..ImpactOptions::default()
            },
        )
        .expect("impact with scoped calls");
        assert_eq!(with_scoped.direct_dependents.len(), 1);
        assert_eq!(with_scoped.direct_dependents[0].path, "src/mod_c.rs");

        let without_scoped = analyze_impact(
            root,
            &config,
            ImpactOptions {
                paths: vec!["src/mod_a.rs".to_string()],
                include_scoped_calls: false,
                ..ImpactOptions::default()
            },
        )
        .expect("impact without scoped calls");
        assert!(without_scoped.direct_dependents.is_empty());
    }
}
