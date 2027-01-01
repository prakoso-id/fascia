use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::graph::normalize_rel_path;
use crate::index::{IndexFreshness, compute_freshness};
use crate::ledger::{
    StateDb,
    models::{EdgeConfidence, EdgeKind, FileRecord, SymbolRecord},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryOptions {
    pub target: String,
    pub hops: usize,
    pub limit: usize,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            target: String::new(),
            hops: 1,
            limit: 40,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySymbol {
    pub file_path: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub visibility: String,
    pub is_test: bool,
    pub start_line: i64,
    pub end_line: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryNode {
    pub path: String,
    pub language: String,
    pub layer: Option<String>,
    pub is_test: bool,
    pub hop: usize,
    pub symbols: Vec<QuerySymbol>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryEdge {
    pub src_file: String,
    pub dst_file: Option<String>,
    pub dst_raw: String,
    pub kind: EdgeKind,
    pub confidence: EdgeConfidence,
    pub line: i64,
    pub external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryResult {
    pub index_freshness: IndexFreshness,
    pub target: String,
    pub hops: usize,
    pub limit: usize,
    pub truncated: bool,
    pub matched_files: Vec<String>,
    pub matched_symbols: Vec<QuerySymbol>,
    pub nodes: Vec<QueryNode>,
    pub edges: Vec<QueryEdge>,
}

fn to_query_symbol(sym: &SymbolRecord, file_path: &str) -> QuerySymbol {
    QuerySymbol {
        file_path: file_path.to_string(),
        name: sym.name.clone(),
        qualified_name: sym.qualified_name.clone(),
        kind: sym.kind.clone(),
        visibility: sym.visibility.clone(),
        is_test: sym.is_test,
        start_line: sym.start_line,
        end_line: sym.end_line,
    }
}

pub fn query_graph(repo_root: &Path, config: &Config, opts: QueryOptions) -> Result<QueryResult> {
    let hops = opts.hops.clamp(1, 3);
    let limit = opts.limit.max(1);

    let db = StateDb::open_read_only(repo_root)?;
    let index_freshness = compute_freshness(repo_root, config, db.as_ref())?;

    let Some(db) = db else {
        return Ok(QueryResult {
            index_freshness,
            target: opts.target,
            hops,
            limit,
            truncated: false,
            matched_files: Vec::new(),
            matched_symbols: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
        });
    };

    let files = db.list_files()?;
    let symbols = db.list_symbols()?;
    let edges = db.list_edges()?;

    let files_by_id: HashMap<i64, &FileRecord> = files.iter().map(|f| (f.id, f)).collect();
    let mut symbols_by_file: HashMap<i64, Vec<&SymbolRecord>> = HashMap::new();
    for sym in &symbols {
        symbols_by_file.entry(sym.file_id).or_default().push(sym);
    }

    // Resolve target against files and symbols (exact match first, then substring fallback).
    let target_trimmed = opts.target.trim();
    let target_norm = normalize_rel_path(target_trimmed);
    let mut seed_file_ids: BTreeSet<i64> = BTreeSet::new();
    let mut matched_symbol_records: Vec<&SymbolRecord> = Vec::new();

    if !target_trimmed.is_empty() {
        for file in &files {
            if file.path == target_norm {
                seed_file_ids.insert(file.id);
            }
        }
        for sym in &symbols {
            if sym.qualified_name == target_trimmed || sym.name == target_trimmed {
                seed_file_ids.insert(sym.file_id);
                matched_symbol_records.push(sym);
            }
        }

        if seed_file_ids.is_empty() {
            let lower = target_trimmed.to_lowercase();
            let norm_lower = target_norm.to_lowercase();
            for file in &files {
                if file.path.to_lowercase().contains(&norm_lower) {
                    seed_file_ids.insert(file.id);
                }
            }
            for sym in &symbols {
                if sym.qualified_name.to_lowercase().contains(&lower)
                    || sym.name.to_lowercase().contains(&lower)
                {
                    seed_file_ids.insert(sym.file_id);
                    matched_symbol_records.push(sym);
                }
            }
        }
    }

    let mut truncated = false;

    let mut matched_files: Vec<String> = seed_file_ids
        .iter()
        .filter_map(|id| files_by_id.get(id).map(|f| f.path.clone()))
        .collect();
    matched_files.sort();
    if matched_files.len() > limit {
        truncated = true;
        matched_files.truncate(limit);
    }

    let mut matched_symbols: Vec<QuerySymbol> = if !matched_symbol_records.is_empty() {
        matched_symbol_records
            .into_iter()
            .filter_map(|sym| {
                files_by_id
                    .get(&sym.file_id)
                    .map(|f| to_query_symbol(sym, &f.path))
            })
            .collect()
    } else {
        seed_file_ids
            .iter()
            .flat_map(|fid| {
                let path = files_by_id
                    .get(fid)
                    .map(|f| f.path.as_str())
                    .unwrap_or_default();
                symbols_by_file
                    .get(fid)
                    .into_iter()
                    .flat_map(move |syms| syms.iter().map(move |s| to_query_symbol(s, path)))
            })
            .collect()
    };
    matched_symbols.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.name.cmp(&b.name))
    });
    if matched_symbols.len() > limit {
        truncated = true;
        matched_symbols.truncate(limit);
    }

    // Build undirected adjacency over resolved internal file edges for k-hop BFS.
    let mut adj: HashMap<i64, Vec<i64>> = HashMap::new();
    for edge in &edges {
        if let Some(dst_id) = edge.dst_file_id
            && files_by_id.contains_key(&dst_id)
            && edge.src_file_id != dst_id
        {
            adj.entry(edge.src_file_id).or_default().push(dst_id);
            adj.entry(dst_id).or_default().push(edge.src_file_id);
        }
    }
    for neighbors in adj.values_mut() {
        neighbors.sort_unstable();
        neighbors.dedup();
    }

    let mut distances: HashMap<i64, usize> = HashMap::new();
    let mut queue: VecDeque<(i64, usize)> = VecDeque::new();
    for &seed_id in &seed_file_ids {
        distances.insert(seed_id, 0);
        queue.push_back((seed_id, 0));
    }

    while let Some((curr, dist)) = queue.pop_front() {
        if dist >= hops {
            continue;
        }
        if let Some(neighbors) = adj.get(&curr) {
            for &next in neighbors {
                if let Entry::Vacant(slot) = distances.entry(next) {
                    slot.insert(dist + 1);
                    queue.push_back((next, dist + 1));
                }
            }
        }
    }

    let mut nodes: Vec<QueryNode> = distances
        .iter()
        .filter_map(|(&fid, &hop)| {
            let file = files_by_id.get(&fid)?;
            let mut file_syms: Vec<QuerySymbol> = symbols_by_file
                .get(&fid)
                .map(|syms| {
                    syms.iter()
                        .map(|s| to_query_symbol(s, &file.path))
                        .collect()
                })
                .unwrap_or_default();
            file_syms.sort_by(|a, b| {
                a.start_line
                    .cmp(&b.start_line)
                    .then_with(|| a.name.cmp(&b.name))
            });
            Some(QueryNode {
                path: file.path.clone(),
                language: file.language.clone(),
                layer: file.layer_name.clone(),
                is_test: file.is_test,
                hop,
                symbols: file_syms,
            })
        })
        .collect();

    nodes.sort_by(|a, b| a.hop.cmp(&b.hop).then_with(|| a.path.cmp(&b.path)));

    if nodes.len() > limit {
        truncated = true;
        nodes.truncate(limit);
    }

    let kept_paths: HashSet<&str> = nodes.iter().map(|n| n.path.as_str()).collect();
    let kept_file_ids: HashSet<i64> = files
        .iter()
        .filter(|f| kept_paths.contains(f.path.as_str()))
        .map(|f| f.id)
        .collect();

    let mut query_edges: Vec<QueryEdge> = Vec::new();
    for edge in &edges {
        if !kept_file_ids.contains(&edge.src_file_id) {
            continue;
        }
        let include = match edge.dst_file_id {
            Some(dst_id) => kept_file_ids.contains(&dst_id),
            None => distances.get(&edge.src_file_id) == Some(&0),
        };
        if !include {
            continue;
        }
        let Some(src_file) = files_by_id.get(&edge.src_file_id) else {
            continue;
        };
        let dst_file = edge
            .dst_file_id
            .and_then(|id| files_by_id.get(&id).map(|f| f.path.clone()));

        query_edges.push(QueryEdge {
            src_file: src_file.path.clone(),
            dst_file,
            dst_raw: edge.dst_raw.clone(),
            kind: edge.kind,
            confidence: edge.confidence,
            line: edge.line,
            external: edge.external,
        });
    }

    query_edges.sort_by(|a, b| {
        a.src_file
            .cmp(&b.src_file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.dst_raw.cmp(&b.dst_raw))
    });

    if query_edges.len() > limit {
        truncated = true;
        query_edges.truncate(limit);
    }

    Ok(QueryResult {
        index_freshness,
        target: opts.target,
        hops,
        limit,
        truncated,
        matched_files,
        matched_symbols,
        nodes,
        edges: query_edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    use crate::index::index_repo;

    #[test]
    fn test_query_khop_bounds_and_confidence_labels() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"qfix\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        // Chain: handler -> service -> core
        fs::write(
            root.join("src/lib.rs"),
            "pub mod core;\npub mod service;\npub mod handler;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/core.rs"),
            "pub fn compute() -> i32 {\n    42\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/service.rs"),
            "use crate::core::compute;\n\npub fn run_service() -> i32 {\n    compute()\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/handler.rs"),
            "use crate::service::run_service;\n\npub fn handle() -> i32 {\n    run_service()\n}\n",
        )
        .unwrap();

        let config = Config::default();

        // Before indexing: lock-free read-only returns missing_index == true
        let missing = query_graph(
            root,
            &config,
            QueryOptions {
                target: "compute".to_string(),
                hops: 1,
                limit: 40,
            },
        )
        .expect("query on missing index");
        assert!(missing.index_freshness.missing_index);
        assert!(!root.join(".fascia").exists());

        index_repo(root, &config, false).expect("index fixture");

        // Query symbol `compute` with hops = 1: reaches core.rs (hop 0) and service.rs (hop 1), NOT handler.rs (hop 2)
        let hop1 = query_graph(
            root,
            &config,
            QueryOptions {
                target: "compute".to_string(),
                hops: 1,
                limit: 40,
            },
        )
        .expect("query hop 1");
        assert!(!hop1.index_freshness.missing_index);
        assert_eq!(hop1.hops, 1);
        assert_eq!(hop1.matched_files, vec!["src/core.rs".to_string()]);
        assert_eq!(hop1.matched_symbols.len(), 1);
        assert_eq!(hop1.matched_symbols[0].name, "compute");
        assert_eq!(hop1.matched_symbols[0].start_line, 1);
        assert_eq!(hop1.matched_symbols[0].end_line, 3);

        let hop1_paths: Vec<&str> = hop1.nodes.iter().map(|n| n.path.as_str()).collect();
        assert!(hop1_paths.contains(&"src/core.rs"));
        assert!(hop1_paths.contains(&"src/service.rs"));
        assert!(!hop1_paths.contains(&"src/handler.rs"));

        // Confidence labels preserved on edges
        assert!(
            hop1.edges
                .iter()
                .any(|e| e.src_file == "src/service.rs"
                    && e.dst_file.as_deref() == Some("src/core.rs")
                    && e.kind == EdgeKind::Import
                    && e.confidence == EdgeConfidence::Exact),
            "expected Exact import edge service -> core, got {:?}",
            hop1.edges
        );

        // Query with hops = 2: reaches handler.rs at hop 2
        let hop2 = query_graph(
            root,
            &config,
            QueryOptions {
                target: "compute".to_string(),
                hops: 2,
                limit: 40,
            },
        )
        .expect("query hop 2");
        let hop2_paths: Vec<&str> = hop2.nodes.iter().map(|n| n.path.as_str()).collect();
        assert!(hop2_paths.contains(&"src/handler.rs"));

        // Hops clamping: hops = 99 clamps to 3
        let clamped = query_graph(
            root,
            &config,
            QueryOptions {
                target: "src/core.rs".to_string(),
                hops: 99,
                limit: 40,
            },
        )
        .expect("query clamped hops");
        assert_eq!(clamped.hops, 3);

        // Limit enforcement
        let limited = query_graph(
            root,
            &config,
            QueryOptions {
                target: "compute".to_string(),
                hops: 2,
                limit: 2,
            },
        )
        .expect("query limited");
        assert!(limited.truncated);
        assert_eq!(limited.nodes.len(), 2);
    }

    #[test]
    fn test_query_broad_substring_caps_matched_files_and_symbols() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"broad\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        fs::write(root.join("src/lib.rs"), "pub mod a;\npub mod b;\npub mod c;\n").unwrap();
        fs::write(root.join("src/a.rs"), "pub fn alpha_one() {}\npub fn alpha_two() {}\n").unwrap();
        fs::write(root.join("src/b.rs"), "pub fn beta_one() {}\npub fn beta_two() {}\n").unwrap();
        fs::write(root.join("src/c.rs"), "pub fn gamma_one() {}\npub fn gamma_two() {}\n").unwrap();

        let config = Config::default();
        index_repo(root, &config, false).expect("index fixture");

        // Broad substring "src" matches all 4 files and no symbol names directly,
        // exercising the fallback symbol-collection branch.
        let capped = query_graph(
            root,
            &config,
            QueryOptions {
                target: "src".to_string(),
                hops: 1,
                limit: 2,
            },
        )
        .expect("broad query capped");

        assert!(capped.truncated);
        assert_eq!(capped.limit, 2);
        assert_eq!(capped.matched_files.len(), 2);
        assert_eq!(capped.matched_symbols.len(), 2);
        assert!(capped.nodes.len() <= 2);
        assert!(capped.edges.len() <= 2);

        // limit = 0 must clamp to 1 so 0 cannot bypass capping.
        let zero_clamped = query_graph(
            root,
            &config,
            QueryOptions {
                target: "src".to_string(),
                hops: 1,
                limit: 0,
            },
        )
        .expect("broad query limit 0 clamped");

        assert!(zero_clamped.truncated);
        assert_eq!(zero_clamped.limit, 1);
        assert_eq!(zero_clamped.matched_files.len(), 1);
        assert_eq!(zero_clamped.matched_symbols.len(), 1);
        assert_eq!(zero_clamped.nodes.len(), 1);
    }
}
