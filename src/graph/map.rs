use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::graph::normalize_rel_path;
use crate::index::{IndexFreshness, compute_freshness};
use crate::ledger::{
    StateDb,
    models::{EdgeConfidence, EdgeKind},
};

const MAX_HUBS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapOptions {
    pub depth: usize,
    pub focus: Option<String>,
    pub max_nodes: usize,
}

impl Default for MapOptions {
    fn default() -> Self {
        Self {
            depth: 2,
            focus: None,
            max_nodes: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapNode {
    pub id: String,
    pub file_count: usize,
    pub loc: i64,
    pub layer: Option<String>,
    pub fan_in: usize,
    pub fan_out: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapEdge {
    pub from: String,
    pub to: String,
    pub weight: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapHub {
    pub id: String,
    pub fan_in: usize,
    pub fan_out: usize,
    pub file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitiveMap {
    pub index_freshness: IndexFreshness,
    pub depth: usize,
    pub focus: Option<String>,
    pub total_nodes: usize,
    pub truncated: bool,
    pub nodes: Vec<MapNode>,
    pub edges: Vec<MapEdge>,
    pub top_fan_in_hubs: Vec<MapHub>,
    pub top_fan_out_hubs: Vec<MapHub>,
    pub cycles: Vec<Vec<String>>,
}

struct NodeAccum {
    file_count: usize,
    loc: i64,
    layer_counts: BTreeMap<String, usize>,
}

fn contract_path(rel_path: &str, depth: usize) -> String {
    let norm = normalize_rel_path(rel_path);
    let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return norm;
    }
    let take = depth.max(1).min(segments.len());
    segments[..take].join("/")
}

pub fn build_map(repo_root: &Path, config: &Config, opts: MapOptions) -> Result<CognitiveMap> {
    let depth = opts.depth.max(1);
    let focus_norm = opts
        .focus
        .as_deref()
        .map(normalize_rel_path)
        .filter(|s| !s.is_empty());

    let db = StateDb::open_read_only(repo_root)?;
    let index_freshness = compute_freshness(repo_root, config, db.as_ref())?;

    let Some(db) = db else {
        return Ok(CognitiveMap {
            index_freshness,
            depth,
            focus: focus_norm,
            total_nodes: 0,
            truncated: false,
            nodes: Vec::new(),
            edges: Vec::new(),
            top_fan_in_hubs: Vec::new(),
            top_fan_out_hubs: Vec::new(),
            cycles: Vec::new(),
        });
    };

    let files = db.list_files()?;
    let edges = db.list_edges()?;

    let mut file_to_node: HashMap<i64, String> = HashMap::with_capacity(files.len());
    let mut node_accums: BTreeMap<String, NodeAccum> = BTreeMap::new();

    for file in &files {
        let node_id = contract_path(&file.path, depth);
        file_to_node.insert(file.id, node_id.clone());

        let accum = node_accums.entry(node_id).or_insert_with(|| NodeAccum {
            file_count: 0,
            loc: 0,
            layer_counts: BTreeMap::new(),
        });
        accum.file_count += 1;
        accum.loc += file.loc;
        if let Some(layer) = &file.layer_name {
            *accum.layer_counts.entry(layer.clone()).or_insert(0) += 1;
        }
    }

    // Aggregate inter-module import/export dependency edges (skipping self-loops and heuristics).
    let mut edge_weights: BTreeMap<(String, String), usize> = BTreeMap::new();
    for edge in &edges {
        if edge.external || edge.confidence == EdgeConfidence::Heuristic {
            continue;
        }
        if !matches!(edge.kind, EdgeKind::Import | EdgeKind::Export) {
            continue;
        }
        let Some(dst_file_id) = edge.dst_file_id else {
            continue;
        };
        let (Some(src_node), Some(dst_node)) = (
            file_to_node.get(&edge.src_file_id),
            file_to_node.get(&dst_file_id),
        ) else {
            continue;
        };
        if src_node == dst_node {
            continue;
        }
        *edge_weights
            .entry((src_node.clone(), dst_node.clone()))
            .or_insert(0) += 1;
    }

    // Apply optional focus scoping (subtree + 1-hop neighbors).
    let mut focus_seeds: HashSet<String> = HashSet::new();
    let active_ids: HashSet<String> = if let Some(focus) = &focus_norm {
        let prefix = format!("{focus}/");
        for node_id in node_accums.keys() {
            if node_id == focus || node_id.starts_with(&prefix) {
                focus_seeds.insert(node_id.clone());
            }
        }
        // If focus is deeper than the contracted depth, match its contracted ancestor.
        if focus_seeds.is_empty() {
            for node_id in node_accums.keys() {
                if focus.starts_with(&format!("{node_id}/")) {
                    focus_seeds.insert(node_id.clone());
                }
            }
        }

        let mut scoped = focus_seeds.clone();
        for (from, to) in edge_weights.keys() {
            if focus_seeds.contains(from) {
                scoped.insert(to.clone());
            }
            if focus_seeds.contains(to) {
                scoped.insert(from.clone());
            }
        }
        scoped
    } else {
        node_accums.keys().cloned().collect()
    };

    let filtered_edges: Vec<MapEdge> = edge_weights
        .into_iter()
        .filter(|((from, to), _)| active_ids.contains(from) && active_ids.contains(to))
        .map(|((from, to), weight)| MapEdge { from, to, weight })
        .collect();

    let mut fan_in_map: HashMap<String, usize> = HashMap::new();
    let mut fan_out_map: HashMap<String, usize> = HashMap::new();
    for e in &filtered_edges {
        *fan_out_map.entry(e.from.clone()).or_insert(0) += 1;
        *fan_in_map.entry(e.to.clone()).or_insert(0) += 1;
    }

    let mut all_nodes: Vec<MapNode> = node_accums
        .into_iter()
        .filter(|(id, _)| active_ids.contains(id))
        .map(|(id, accum)| {
            let dominant_layer = accum
                .layer_counts
                .into_iter()
                .max_by(|(la, ca), (lb, cb)| ca.cmp(cb).then_with(|| lb.cmp(la)))
                .map(|(layer, _)| layer);
            let fan_in = fan_in_map.get(&id).copied().unwrap_or(0);
            let fan_out = fan_out_map.get(&id).copied().unwrap_or(0);
            MapNode {
                id,
                file_count: accum.file_count,
                loc: accum.loc,
                layer: dominant_layer,
                fan_in,
                fan_out,
            }
        })
        .collect();

    // Detect strongly connected components (cycles) using petgraph::DiGraph + tarjan_scc.
    let mut pg: DiGraph<String, usize> = DiGraph::new();
    let mut pg_indices: HashMap<String, NodeIndex> = HashMap::with_capacity(all_nodes.len());
    for node in &all_nodes {
        let idx = pg.add_node(node.id.clone());
        pg_indices.insert(node.id.clone(), idx);
    }
    for edge in &filtered_edges {
        if let (Some(&src_idx), Some(&dst_idx)) =
            (pg_indices.get(&edge.from), pg_indices.get(&edge.to))
        {
            pg.add_edge(src_idx, dst_idx, edge.weight);
        }
    }

    let mut cycles: Vec<Vec<String>> = tarjan_scc(&pg)
        .into_iter()
        .filter(|scc| scc.len() > 1)
        .map(|scc| {
            let mut ids: Vec<String> = scc.into_iter().map(|idx| pg[idx].clone()).collect();
            ids.sort();
            ids
        })
        .collect();
    cycles.sort();

    // Compute top fan-in and fan-out hubs before truncation.
    let mut top_fan_in_hubs: Vec<MapHub> = all_nodes
        .iter()
        .filter(|n| n.fan_in > 0)
        .map(|n| MapHub {
            id: n.id.clone(),
            fan_in: n.fan_in,
            fan_out: n.fan_out,
            file_count: n.file_count,
        })
        .collect();
    top_fan_in_hubs.sort_by(|a, b| {
        b.fan_in
            .cmp(&a.fan_in)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.id.cmp(&b.id))
    });
    top_fan_in_hubs.truncate(MAX_HUBS);

    let mut top_fan_out_hubs: Vec<MapHub> = all_nodes
        .iter()
        .filter(|n| n.fan_out > 0)
        .map(|n| MapHub {
            id: n.id.clone(),
            fan_in: n.fan_in,
            fan_out: n.fan_out,
            file_count: n.file_count,
        })
        .collect();
    top_fan_out_hubs.sort_by(|a, b| {
        b.fan_out
            .cmp(&a.fan_out)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.id.cmp(&b.id))
    });
    top_fan_out_hubs.truncate(MAX_HUBS);

    // Apply max_nodes truncation, prioritizing focus seeds and highest-degree hubs.
    let total_nodes = all_nodes.len();
    let max_nodes = opts.max_nodes.max(1);
    let truncated = total_nodes > max_nodes;

    if truncated {
        all_nodes.sort_by(|a, b| {
            let a_focus = focus_seeds.contains(&a.id);
            let b_focus = focus_seeds.contains(&b.id);
            b_focus
                .cmp(&a_focus)
                .then_with(|| (b.fan_in + b.fan_out).cmp(&(a.fan_in + a.fan_out)))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.id.cmp(&b.id))
        });
        all_nodes.truncate(max_nodes);
    }

    all_nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let kept_ids: HashSet<&str> = all_nodes.iter().map(|n| n.id.as_str()).collect();
    let mut final_edges: Vec<MapEdge> = filtered_edges
        .into_iter()
        .filter(|e| kept_ids.contains(e.from.as_str()) && kept_ids.contains(e.to.as_str()))
        .collect();
    final_edges.sort_by(|a, b| a.from.cmp(&b.from).then_with(|| a.to.cmp(&b.to)));

    Ok(CognitiveMap {
        index_freshness,
        depth,
        focus: focus_norm,
        total_nodes,
        truncated,
        nodes: all_nodes,
        edges: final_edges,
        top_fan_in_hubs,
        top_fan_out_hubs,
        cycles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    use crate::index::index_repo;

    fn create_six_module_rust_fixture(root: &Path) {
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        for dir in [
            "src/m1", "src/m2", "src/m3", "src/m4", "src/m5", "src/m6",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }

        fs::write(
            root.join("src/lib.rs"),
            "pub mod m1;\npub mod m2;\npub mod m3;\npub mod m4;\npub mod m5;\npub mod m6;\n",
        )
        .unwrap();

        // m1 and m2 form a 2-module cycle; m1 also imports m3
        fs::write(
            root.join("src/m1/mod.rs"),
            "use crate::m2::b;\nuse crate::m3::c;\npub fn a() { b(); c(); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/m2/mod.rs"),
            "use crate::m1::a;\nuse crate::m3::c;\npub fn b() { a(); c(); }\n",
        )
        .unwrap();
        // m3 is a high fan-in hub (imported by m1, m2, m4, m5)
        fs::write(root.join("src/m3/mod.rs"), "pub fn c() {}\n").unwrap();
        // m4 is a high fan-out hub (imports m3, m5, m6)
        fs::write(
            root.join("src/m4/mod.rs"),
            "use crate::m3::c;\nuse crate::m5::e;\nuse crate::m6::f;\npub fn d() { c(); e(); f(); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/m5/mod.rs"),
            "use crate::m3::c;\npub fn e() { c(); }\n",
        )
        .unwrap();
        fs::write(root.join("src/m6/mod.rs"), "pub fn f() {}\n").unwrap();
    }

    #[test]
    fn test_map_depth_focus_hubs_cycles_and_truncation() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        create_six_module_rust_fixture(root);

        let config = Config::default();

        // Before indexing: lock-free read-only returns missing_index == true and never creates .fascia/
        let missing = build_map(root, &config, MapOptions::default()).expect("missing index map");
        assert!(missing.index_freshness.missing_index);
        assert!(missing.nodes.is_empty());
        assert!(!root.join(".fascia").exists());

        // Index the fixture
        index_repo(root, &config, false).expect("index fixture");

        // Full map at depth 2
        let full = build_map(
            root,
            &config,
            MapOptions {
                depth: 2,
                focus: None,
                max_nodes: 50,
            },
        )
        .expect("build_map full");

        assert!(!full.index_freshness.missing_index);
        assert!(!full.truncated);

        // Edge weights between m1 -> m2 and m2 -> m1
        assert!(
            full.edges
                .iter()
                .any(|e| e.from == "src/m1" && e.to == "src/m2" && e.weight >= 1),
            "expected edge src/m1 -> src/m2, got {:?}",
            full.edges
        );
        assert!(
            full.edges
                .iter()
                .any(|e| e.from == "src/m2" && e.to == "src/m1" && e.weight >= 1),
            "expected edge src/m2 -> src/m1, got {:?}",
            full.edges
        );

        // Cycle detection: [src/m1, src/m2]
        assert!(
            full.cycles
                .iter()
                .any(|c| c == &vec!["src/m1".to_string(), "src/m2".to_string()]),
            "expected cycle [src/m1, src/m2], got {:?}",
            full.cycles
        );

        // Top fan-in hub is src/m3 (imported by m1, m2, m4, m5, plus lib.rs mod decl)
        assert_eq!(
            full.top_fan_in_hubs.first().map(|h| h.id.as_str()),
            Some("src/m3"),
            "expected src/m3 as top fan-in hub, got {:?}",
            full.top_fan_in_hubs
        );
        assert!(!full.top_fan_out_hubs.is_empty());

        // Focus on src/m6: should include src/m6 and its 1-hop neighbors (src/m4, src/lib.rs)
        // and NOT unrelated modules like src/m1 or src/m2.
        let focused = build_map(
            root,
            &config,
            MapOptions {
                depth: 2,
                focus: Some("src/m6".to_string()),
                max_nodes: 50,
            },
        )
        .expect("build_map focused");
        let focused_ids: Vec<&str> = focused.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(focused_ids.contains(&"src/m6"));
        assert!(focused_ids.contains(&"src/m4"));
        assert!(!focused_ids.contains(&"src/m1"));
        assert!(!focused_ids.contains(&"src/m2"));

        // Truncation when max_nodes = 2
        let trunc = build_map(
            root,
            &config,
            MapOptions {
                depth: 2,
                focus: None,
                max_nodes: 2,
            },
        )
        .expect("build_map truncated");
        assert!(trunc.truncated);
        assert_eq!(trunc.nodes.len(), 2);
        assert!(trunc.total_nodes > 2);

        // Token-safety: max_nodes = 0 must clamp to 1 and truncate multi-module repos.
        let clamped = build_map(
            root,
            &config,
            MapOptions {
                depth: 2,
                focus: None,
                max_nodes: 0,
            },
        )
        .expect("build_map max_nodes=0");
        assert!(clamped.truncated);
        assert_eq!(clamped.nodes.len(), 1);
        assert!(clamped.total_nodes > 1);
    }
}
