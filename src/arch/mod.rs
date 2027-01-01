pub mod baseline;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::arch::baseline::{BaselineEntry, normalize_rel_path};
use crate::config::{
    ArchRule, ArchitectureConfig, Config, CycleScope, RuleKind, Severity, validate_config,
};
use crate::index::index_repo;
use crate::ledger::{
    StateDb,
    git::{changed_files_since, inspect_git_state},
    models::{EdgeKind, EdgeRecord, FileRecord, RunKind, RunRecord, RunViolationRecord, Verdict},
};

pub use baseline::violation_fingerprint;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViolationStatus {
    New,
    Preexisting,
}

impl ViolationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Preexisting => "preexisting",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    pub rule_id: String,
    pub severity: Severity,
    pub fingerprint: String,
    pub src_file: String,
    pub src_line: Option<u32>,
    pub dst_file: Option<String>,
    pub cycle_nodes: Vec<String>,
    pub status: ViolationStatus,
    pub message: String,
    pub adr: Option<String>,
    pub rationale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchCheckOptions {
    pub auto_index: bool,
    pub diff_ref: Option<String>,
    pub ratchet: bool,
    pub update_baseline: bool,
    pub caller_agent: Option<String>,
    pub record_run: bool,
}

impl Default for ArchCheckOptions {
    fn default() -> Self {
        Self {
            auto_index: false,
            diff_ref: None,
            ratchet: false,
            update_baseline: false,
            caller_agent: None,
            record_run: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchCheckReport {
    pub run_id: String,
    pub verdict: Verdict,
    pub violations: Vec<Violation>,
    pub new_error_count: usize,
    pub new_warn_count: usize,
    pub preexisting_count: usize,
    pub baseline_updated: bool,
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
            let set = builder
                .build()
                .with_context(|| format!("failed to compile globs for layer '{}'", layer.name))?;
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

struct ResolvedEdge<'a> {
    edge: &'a EdgeRecord,
    src: &'a FileRecord,
    dst: &'a FileRecord,
    src_layer: Option<&'a str>,
    dst_layer: Option<&'a str>,
}

struct EvaluatedViolation {
    violation: Violation,
    touched_files: HashSet<String>,
}

fn default_cycles_rule() -> ArchRule {
    ArchRule {
        id: "DEFAULT-CYCLES".to_string(),
        kind: RuleKind::ForbidCycles,
        severity: Severity::Error,
        from: None,
        to: Vec::new(),
        ignore_unlayered: false,
        module: None,
        public_entrypoints: Vec::new(),
        scope: Some(CycleScope::Modules),
        adr: None,
        rationale: Some(
            "Default zero-config cycle check: modules must not form circular dependencies."
                .to_string(),
        ),
    }
}

fn severity_as_str(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warn => "warn",
    }
}

fn cycle_scope_as_str(scope: CycleScope) -> &'static str {
    match scope {
        CycleScope::Layers => "layers",
        CycleScope::Modules => "modules",
        CycleScope::Files => "files",
    }
}

pub fn check_architecture(
    repo_root: &Path,
    config: &Config,
    opts: ArchCheckOptions,
) -> Result<ArchCheckReport> {
    let started = Instant::now();
    let started_at = Utc::now().to_rfc3339();
    let run_id = Uuid::new_v4().to_string();

    validate_config(config)?;

    if opts.auto_index {
        index_repo(repo_root, config, false)?;
    }

    let state_db_path = repo_root.join(".fascia").join("state.db");
    if !state_db_path.exists() {
        bail!(
            "index database not found at {}; run `fascia index` or enable auto_index",
            state_db_path.display()
        );
    }

    let mut db = if opts.record_run {
        StateDb::open_read_write(repo_root)?
    } else {
        StateDb::open_read_only(repo_root)?
            .ok_or_else(|| anyhow::anyhow!("index database not found at {}", state_db_path.display()))?
    };

    let files = db.list_files()?;
    let edges = db.list_edges()?;

    let file_by_id: HashMap<i64, &FileRecord> = files.iter().map(|f| (f.id, f)).collect();
    let layer_matcher = CompiledLayerMatcher::from_config(&config.architecture)?;
    let mut layer_by_file_id: HashMap<i64, Option<String>> = HashMap::with_capacity(files.len());
    for file in &files {
        let resolved_layer = if config.architecture.layers.is_empty() {
            file.layer_name.clone()
        } else {
            layer_matcher.resolve(&file.path)?
        };
        layer_by_file_id.insert(file.id, resolved_layer);
    }

    // 100% import-deterministic edge filtering: never consider Call/Heuristic or external edges.
    let include_tests = config.architecture.include_tests;
    let eligible_edges: Vec<ResolvedEdge<'_>> = edges
        .iter()
        .filter(|edge| {
            matches!(edge.kind, EdgeKind::Import | EdgeKind::Export)
                && !edge.external
                && (include_tests || !edge.is_test)
        })
        .filter_map(|edge| {
            let src = file_by_id.get(&edge.src_file_id).copied()?;
            let dst_id = edge.dst_file_id?;
            let dst = file_by_id.get(&dst_id).copied()?;
            if !include_tests && src.is_test {
                return None;
            }
            Some(ResolvedEdge {
                edge,
                src,
                dst,
                src_layer: layer_by_file_id.get(&src.id).and_then(|l| l.as_deref()),
                dst_layer: layer_by_file_id.get(&dst.id).and_then(|l| l.as_deref()),
            })
        })
        .collect();

    let effective_rules: Vec<ArchRule> = if config.architecture.rules.is_empty() {
        vec![default_cycles_rule()]
    } else {
        config.architecture.rules.clone()
    };

    let mut evaluated: Vec<EvaluatedViolation> = Vec::new();
    for rule in &effective_rules {
        match rule.kind {
            RuleKind::ForbidDependency => {
                evaluate_forbid_dependency(rule, &eligible_edges, &mut evaluated);
            }
            RuleKind::AllowOnlyDependencies => {
                evaluate_allow_only_dependencies(rule, &eligible_edges, &mut evaluated);
            }
            RuleKind::ForbidBoundaryBypass => {
                evaluate_forbid_boundary_bypass(rule, &eligible_edges, &mut evaluated)?;
            }
            RuleKind::ForbidCycles => {
                evaluate_forbid_cycles(rule, &eligible_edges, &mut evaluated);
            }
        }
    }

    // Sort deterministically and deduplicate by fingerprint (keeping earliest line).
    evaluated.sort_by(|a, b| {
        a.violation
            .rule_id
            .cmp(&b.violation.rule_id)
            .then_with(|| a.violation.src_file.cmp(&b.violation.src_file))
            .then_with(|| a.violation.dst_file.cmp(&b.violation.dst_file))
            .then_with(|| a.violation.src_line.cmp(&b.violation.src_line))
            .then_with(|| a.violation.fingerprint.cmp(&b.violation.fingerprint))
    });

    let mut deduped: Vec<EvaluatedViolation> = Vec::with_capacity(evaluated.len());
    let mut fp_to_idx: HashMap<String, usize> = HashMap::new();
    for item in evaluated {
        if let Some(&existing_idx) = fp_to_idx.get(&item.violation.fingerprint) {
            deduped[existing_idx]
                .touched_files
                .extend(item.touched_files);
        } else {
            fp_to_idx.insert(item.violation.fingerprint.clone(), deduped.len());
            deduped.push(item);
        }
    }

    // Update baseline before diff_ref filtering so baseline captures the full repo state.
    let baseline_updated = if opts.update_baseline {
        let entries: Vec<BaselineEntry> = deduped
            .iter()
            .map(|ev| BaselineEntry {
                fingerprint: ev.violation.fingerprint.clone(),
                rule_id: ev.violation.rule_id.clone(),
                src_file: ev.violation.src_file.clone(),
                dst_file: ev.violation.dst_file.clone(),
                cycle_nodes: ev.violation.cycle_nodes.clone(),
            })
            .collect();
        baseline::write_baseline(repo_root, entries)?;
        true
    } else {
        false
    };

    // Optional --diff-ref filtering to violations touching changed files.
    if let Some(ref base_ref) = opts.diff_ref {
        let changed: HashSet<String> = changed_files_since(repo_root, Some(base_ref.as_str()))?
            .into_iter()
            .map(|p| normalize_rel_path(&p))
            .collect();
        deduped.retain(|ev| ev.touched_files.iter().any(|f| changed.contains(f)));
    }

    // Enable ratchet automatically whenever `.fascia/baseline.json` exists or `opts.ratchet == true`.
    let ratchet_active = opts.ratchet || baseline::baseline_exists(repo_root);
    let baseline_fps: HashSet<String> = if ratchet_active {
        baseline::load_baseline_fingerprints(repo_root)?.unwrap_or_default()
    } else {
        HashSet::new()
    };

    let mut violations: Vec<Violation> = Vec::with_capacity(deduped.len());
    let mut new_error_count = 0usize;
    let mut new_warn_count = 0usize;
    let mut preexisting_count = 0usize;

    for mut item in deduped {
        if ratchet_active && baseline_fps.contains(&item.violation.fingerprint) {
            item.violation.status = ViolationStatus::Preexisting;
            preexisting_count += 1;
        } else {
            item.violation.status = ViolationStatus::New;
            match item.violation.severity {
                Severity::Error => new_error_count += 1,
                Severity::Warn => new_warn_count += 1,
            }
        }
        violations.push(item.violation);
    }

    let verdict = if new_error_count > 0 {
        Verdict::Fail
    } else if new_warn_count > 0 {
        Verdict::Warn
    } else {
        Verdict::Pass
    };

    if opts.record_run {
        let finished_at = Utc::now().to_rfc3339();
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let git_state = inspect_git_state(repo_root)?;
        let summary_json = serde_json::json!({
            "new_error_count": new_error_count,
            "new_warn_count": new_warn_count,
            "preexisting_count": preexisting_count,
            "total_violations": violations.len(),
            "baseline_updated": baseline_updated,
            "ratchet_active": ratchet_active,
            "diff_ref": opts.diff_ref,
        })
        .to_string();

        let run_record = RunRecord {
            run_id: run_id.clone(),
            kind: RunKind::Arch,
            started_at,
            finished_at,
            duration_ms,
            git_head: git_state.head,
            git_dirty: git_state.dirty,
            diff_hash: Some(git_state.diff_hash),
            caller_agent: opts.caller_agent,
            profile: None,
            verdict,
            summary_json,
        };

        let run_violations: Vec<RunViolationRecord> = violations
            .iter()
            .map(|v| RunViolationRecord {
                id: 0,
                run_id: run_id.clone(),
                rule_id: v.rule_id.clone(),
                severity: severity_as_str(v.severity).to_string(),
                fingerprint: v.fingerprint.clone(),
                src_file: v.src_file.clone(),
                src_line: i64::from(v.src_line.unwrap_or(0)),
                dst_file: v.dst_file.clone(),
                status: v.status.as_str().to_string(),
                message: v.message.clone(),
            })
            .collect();

        db.record_run(&run_record, &[], &run_violations)?;
    }

    Ok(ArchCheckReport {
        run_id,
        verdict,
        violations,
        new_error_count,
        new_warn_count,
        preexisting_count,
        baseline_updated,
    })
}

fn evaluate_forbid_dependency(
    rule: &ArchRule,
    edges: &[ResolvedEdge<'_>],
    out: &mut Vec<EvaluatedViolation>,
) {
    let Some(from_layer) = rule.from.as_deref() else {
        return;
    };

    for re in edges {
        if re.src.path == re.dst.path {
            continue;
        }
        let src_layer = re.src_layer.unwrap_or("unlayered");
        if src_layer != from_layer {
            continue;
        }
        let dst_layer = re.dst_layer.unwrap_or("unlayered");
        if !rule.to.iter().any(|t| t == dst_layer) {
            continue;
        }

        let src_norm = normalize_rel_path(&re.src.path);
        let dst_norm = normalize_rel_path(&re.dst.path);
        let fingerprint = violation_fingerprint(&rule.id, &src_norm, Some(&dst_norm), &[]);
        let mut touched_files = HashSet::new();
        touched_files.insert(src_norm.clone());
        touched_files.insert(dst_norm.clone());

        out.push(EvaluatedViolation {
            violation: Violation {
                rule_id: rule.id.clone(),
                severity: rule.severity,
                fingerprint,
                src_file: src_norm.clone(),
                src_line: u32::try_from(re.edge.line).ok(),
                dst_file: Some(dst_norm.clone()),
                cycle_nodes: Vec::new(),
                status: ViolationStatus::New,
                message: format!(
                    "forbidden dependency: '{}' (layer '{}') imports '{}' (layer '{}')",
                    src_norm, src_layer, dst_norm, dst_layer
                ),
                adr: rule.adr.clone(),
                rationale: rule.rationale.clone(),
            },
            touched_files,
        });
    }
}

fn evaluate_allow_only_dependencies(
    rule: &ArchRule,
    edges: &[ResolvedEdge<'_>],
    out: &mut Vec<EvaluatedViolation>,
) {
    let Some(from_layer) = rule.from.as_deref() else {
        return;
    };
    let allows_unlayered =
        rule.ignore_unlayered || rule.to.iter().any(|target| target == "unlayered");

    for re in edges {
        if re.src.path == re.dst.path {
            continue;
        }
        if re.src_layer != Some(from_layer) {
            continue;
        }

        let allowed = match re.dst_layer {
            Some(dl) if dl == from_layer => true,
            Some(dl) => rule.to.iter().any(|target| target == dl),
            None => allows_unlayered,
        };
        if allowed {
            continue;
        }

        let dst_layer_label = re.dst_layer.unwrap_or("unlayered");
        let src_norm = normalize_rel_path(&re.src.path);
        let dst_norm = normalize_rel_path(&re.dst.path);
        let fingerprint = violation_fingerprint(&rule.id, &src_norm, Some(&dst_norm), &[]);
        let mut touched_files = HashSet::new();
        touched_files.insert(src_norm.clone());
        touched_files.insert(dst_norm.clone());

        out.push(EvaluatedViolation {
            violation: Violation {
                rule_id: rule.id.clone(),
                severity: rule.severity,
                fingerprint,
                src_file: src_norm.clone(),
                src_line: u32::try_from(re.edge.line).ok(),
                dst_file: Some(dst_norm.clone()),
                cycle_nodes: Vec::new(),
                status: ViolationStatus::New,
                message: format!(
                    "disallowed dependency: '{}' (layer '{}') imports '{}' (layer '{}'), allowed layers: [{}]",
                    src_norm,
                    from_layer,
                    dst_norm,
                    dst_layer_label,
                    rule.to.join(", ")
                ),
                adr: rule.adr.clone(),
                rationale: rule.rationale.clone(),
            },
            touched_files,
        });
    }
}

fn evaluate_forbid_boundary_bypass(
    rule: &ArchRule,
    edges: &[ResolvedEdge<'_>],
    out: &mut Vec<EvaluatedViolation>,
) -> Result<()> {
    let Some(module_pattern) = rule.module.as_deref() else {
        return Ok(());
    };

    let module_matcher = GlobBuilder::new(&normalize_rel_path(module_pattern))
        .literal_separator(true)
        .build()
        .with_context(|| {
            format!(
                "invalid module glob '{}' in rule '{}'",
                module_pattern, rule.id
            )
        })?
        .compile_matcher();

    let mut ep_builder = GlobSetBuilder::new();
    for ep in &rule.public_entrypoints {
        let glob = GlobBuilder::new(&normalize_rel_path(ep))
            .literal_separator(true)
            .build()
            .with_context(|| {
                format!(
                    "invalid public_entrypoint glob '{}' in rule '{}'",
                    ep, rule.id
                )
            })?;
        ep_builder.add(glob);
    }
    let entrypoints = ep_builder.build().with_context(|| {
        format!(
            "failed to compile public_entrypoints for rule '{}'",
            rule.id
        )
    })?;

    for re in edges {
        let src_norm = normalize_rel_path(&re.src.path);
        let dst_norm = normalize_rel_path(&re.dst.path);

        // Only enforce when an external file imports into the protected module.
        if !module_matcher.is_match(&dst_norm) || module_matcher.is_match(&src_norm) {
            continue;
        }
        if entrypoints.is_match(&dst_norm) {
            continue;
        }

        let fingerprint = violation_fingerprint(&rule.id, &src_norm, Some(&dst_norm), &[]);
        let mut touched_files = HashSet::new();
        touched_files.insert(src_norm.clone());
        touched_files.insert(dst_norm.clone());

        out.push(EvaluatedViolation {
            violation: Violation {
                rule_id: rule.id.clone(),
                severity: rule.severity,
                fingerprint,
                src_file: src_norm.clone(),
                src_line: u32::try_from(re.edge.line).ok(),
                dst_file: Some(dst_norm.clone()),
                cycle_nodes: Vec::new(),
                status: ViolationStatus::New,
                message: format!(
                    "boundary bypass: '{}' imports internal module file '{}' directly (must use public entrypoints for '{}')",
                    src_norm, dst_norm, module_pattern
                ),
                adr: rule.adr.clone(),
                rationale: rule.rationale.clone(),
            },
            touched_files,
        });
    }

    Ok(())
}

fn evaluate_forbid_cycles(
    rule: &ArchRule,
    edges: &[ResolvedEdge<'_>],
    out: &mut Vec<EvaluatedViolation>,
) {
    let scope = rule.scope.unwrap_or(CycleScope::Modules);

    let mut graph: DiGraph<String, ()> = DiGraph::new();
    let mut node_indices: BTreeMap<String, NodeIndex> = BTreeMap::new();
    let mut seen_graph_edges: HashSet<(NodeIndex, NodeIndex)> = HashSet::new();
    let mut edge_files: HashMap<(String, String), HashSet<String>> = HashMap::new();

    for re in edges {
        let Some((src_node, dst_node)) = cycle_node_pair(scope, re) else {
            continue;
        };
        if src_node == dst_node {
            continue;
        }

        let src_idx = *node_indices
            .entry(src_node.clone())
            .or_insert_with(|| graph.add_node(src_node.clone()));
        let dst_idx = *node_indices
            .entry(dst_node.clone())
            .or_insert_with(|| graph.add_node(dst_node.clone()));

        if seen_graph_edges.insert((src_idx, dst_idx)) {
            graph.add_edge(src_idx, dst_idx, ());
        }

        let files_entry = edge_files.entry((src_node, dst_node)).or_default();
        files_entry.insert(normalize_rel_path(&re.src.path));
        files_entry.insert(normalize_rel_path(&re.dst.path));
    }

    let mut cycles: Vec<Vec<String>> = tarjan_scc(&graph)
        .into_iter()
        .filter(|scc| scc.len() >= 2)
        .map(|scc| {
            let mut nodes: Vec<String> = scc.into_iter().map(|idx| graph[idx].clone()).collect();
            nodes.sort();
            nodes
        })
        .collect();

    cycles.sort();

    for cycle_nodes in cycles {
        let scc_set: HashSet<&str> = cycle_nodes.iter().map(String::as_str).collect();
        let mut touched_files: HashSet<String> = HashSet::new();
        for ((u, v), files) in &edge_files {
            if scc_set.contains(u.as_str()) && scc_set.contains(v.as_str()) {
                touched_files.extend(files.iter().cloned());
            }
        }

        let anchor = cycle_nodes[0].clone();
        let fingerprint = violation_fingerprint(&rule.id, &anchor, None, &cycle_nodes);
        let cycle_display = cycle_nodes.join(" -> ");

        out.push(EvaluatedViolation {
            violation: Violation {
                rule_id: rule.id.clone(),
                severity: rule.severity,
                fingerprint,
                src_file: anchor,
                src_line: None,
                dst_file: None,
                cycle_nodes,
                status: ViolationStatus::New,
                message: format!(
                    "dependency cycle detected ({}): {}",
                    cycle_scope_as_str(scope),
                    cycle_display
                ),
                adr: rule.adr.clone(),
                rationale: rule.rationale.clone(),
            },
            touched_files,
        });
    }
}

fn cycle_node_pair(scope: CycleScope, re: &ResolvedEdge<'_>) -> Option<(String, String)> {
    match scope {
        CycleScope::Files => Some((
            normalize_rel_path(&re.src.path),
            normalize_rel_path(&re.dst.path),
        )),
        CycleScope::Modules => {
            let src_mod = if re.src.module_path.is_empty() {
                ".".to_string()
            } else {
                normalize_rel_path(&re.src.module_path)
            };
            let dst_mod = if re.dst.module_path.is_empty() {
                ".".to_string()
            } else {
                normalize_rel_path(&re.dst.module_path)
            };
            Some((src_mod, dst_mod))
        }
        CycleScope::Layers => Some((re.src_layer?.to_string(), re.dst_layer?.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    use crate::config::{ArchRule, CycleScope, LayerConfig, RuleKind};
    use crate::ledger::{
        StateDb,
        models::{EdgeConfidence, EdgeInput, EdgeKind, FileRecord},
    };

    fn make_file(
        path: &str,
        module_path: &str,
        layer_name: Option<&str>,
        is_test: bool,
    ) -> FileRecord {
        FileRecord {
            id: 0,
            path: path.to_string(),
            language: "rust".to_string(),
            package_root: String::new(),
            module_path: module_path.to_string(),
            layer_name: layer_name.map(ToString::to_string),
            is_test,
            blake3: blake3::hash(path.as_bytes()).to_hex().to_string(),
            mtime_ns: 0,
            size_bytes: 100,
            loc: 10,
            indexed_at: "2027-01-01T00:00:00Z".to_string(),
        }
    }

    fn import_edge(dst_path: &str, line: i64, is_test: bool) -> EdgeInput {
        EdgeInput {
            src_symbol_id: None,
            dst_file_id: None,
            dst_file_path: Some(dst_path.to_string()),
            dst_symbol_id: None,
            dst_raw: dst_path.to_string(),
            kind: EdgeKind::Import,
            confidence: EdgeConfidence::Exact,
            is_test,
            external: false,
            line,
        }
    }

    fn run_git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_forbid_dependency_and_allow_only_with_unlayered() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let domain_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/order.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let _pres_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/cmd.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();
        let _infra_id = db
            .upsert_file_metadata(&make_file("src/infra/db.rs", "src/infra", Some("infra"), false))
            .unwrap();
        let _unlayered_id = db
            .upsert_file_metadata(&make_file("src/util/helpers.rs", "src/util", None, false))
            .unwrap();

        db.replace_file_symbols_and_edges(
            domain_id,
            &[],
            &[
                import_edge("src/cli/cmd.rs", 3, false),
                import_edge("src/infra/db.rs", 4, false),
                import_edge("src/util/helpers.rs", 5, false),
            ],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/cli/**".to_string()],
            },
            LayerConfig {
                name: "infra".to_string(),
                paths: vec!["src/infra/**".to_string()],
            },
        ];
        config.architecture.rules = vec![
            ArchRule {
                id: "ARCH-FORBID".to_string(),
                kind: RuleKind::ForbidDependency,
                severity: Severity::Error,
                from: Some("domain".to_string()),
                to: vec!["presentation".to_string()],
                ignore_unlayered: false,
                module: None,
                public_entrypoints: Vec::new(),
                scope: None,
                adr: Some("docs/adr/0001.md".to_string()),
                rationale: Some("Domain cannot depend on presentation.".to_string()),
            },
            ArchRule {
                id: "ARCH-ALLOW-ONLY".to_string(),
                kind: RuleKind::AllowOnlyDependencies,
                severity: Severity::Error,
                from: Some("domain".to_string()),
                to: vec!["infra".to_string()],
                ignore_unlayered: false,
                module: None,
                public_entrypoints: Vec::new(),
                scope: None,
                adr: None,
                rationale: None,
            },
        ];

        // Case 1: unlayered is NOT allowed and ignore_unlayered == false
        let report = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check_architecture");
        assert_eq!(report.verdict, Verdict::Fail);
        assert!(
            report.violations.iter().any(|v| {
                v.rule_id == "ARCH-FORBID" && v.dst_file.as_deref() == Some("src/cli/cmd.rs")
            }),
            "expected ARCH-FORBID on domain -> presentation"
        );
        assert!(
            report.violations.iter().any(|v| {
                v.rule_id == "ARCH-ALLOW-ONLY"
                    && v.dst_file.as_deref() == Some("src/util/helpers.rs")
            }),
            "expected ARCH-ALLOW-ONLY to flag unlayered internal file"
        );
        assert!(
            !report
                .violations
                .iter()
                .any(|v| v.dst_file.as_deref() == Some("src/infra/db.rs")),
            "infra dependency should be allowed"
        );

        // Verify Evidence Ledger recorded the run and violations
        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db");
        let detail = db
            .get_run(&report.run_id)
            .expect("get_run")
            .expect("run recorded");
        assert_eq!(detail.run.kind, RunKind::Arch);
        assert_eq!(detail.run.verdict, Verdict::Fail);
        assert_eq!(detail.violations.len(), report.violations.len());
        drop(db);

        // Case 2: listing "unlayered" in `to` permits unlayered internal files
        config.architecture.rules[1].to.push("unlayered".to_string());
        let report_unlayered_ok = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check_architecture with unlayered in to");
        assert!(
            !report_unlayered_ok.violations.iter().any(|v| {
                v.rule_id == "ARCH-ALLOW-ONLY"
                    && v.dst_file.as_deref() == Some("src/util/helpers.rs")
            }),
            "unlayered should be allowed when explicitly listed in `to`"
        );

        // Case 3: ignore_unlayered == true also permits unlayered internal files
        config.architecture.rules[1].to = vec!["infra".to_string()];
        config.architecture.rules[1].ignore_unlayered = true;
        let report_ignore = check_architecture(
            root,
            &config,
            ArchCheckOptions {
                record_run: false,
                ..ArchCheckOptions::default()
            },
        )
        .expect("check_architecture with ignore_unlayered");
        assert!(
            !report_ignore.violations.iter().any(|v| {
                v.rule_id == "ARCH-ALLOW-ONLY"
                    && v.dst_file.as_deref() == Some("src/util/helpers.rs")
            }),
            "unlayered should be allowed when ignore_unlayered == true"
        );

        // Verify record_run: false did NOT persist a run row
        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db");
        assert!(
            db.get_run(&report_ignore.run_id)
                .expect("get_run")
                .is_none(),
            "record_run: false must not persist a run row"
        );
    }

    #[test]
    fn test_forbid_boundary_bypass_allows_public_entrypoint_and_blocks_internal() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let arch_id = db
            .upsert_file_metadata(&make_file("src/arch/mod.rs", "src/arch", None, false))
            .unwrap();
        let ledger_mod_id = db
            .upsert_file_metadata(&make_file("src/ledger/mod.rs", "src/ledger", None, false))
            .unwrap();
        let _ledger_models_id = db
            .upsert_file_metadata(&make_file("src/ledger/models.rs", "src/ledger", None, false))
            .unwrap();

        // External file imports both public entrypoint (allowed) and internal file (blocked)
        db.replace_file_symbols_and_edges(
            arch_id,
            &[],
            &[
                import_edge("src/ledger/mod.rs", 2, false),
                import_edge("src/ledger/models.rs", 3, false),
            ],
        )
        .unwrap();
        // Intra-module import from ledger/mod.rs to ledger/models.rs must be allowed
        db.replace_file_symbols_and_edges(
            ledger_mod_id,
            &[],
            &[import_edge("src/ledger/models.rs", 1, false)],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-BOUNDARY".to_string(),
            kind: RuleKind::ForbidBoundaryBypass,
            severity: Severity::Error,
            from: None,
            to: Vec::new(),
            ignore_unlayered: false,
            module: Some("src/ledger/**".to_string()),
            public_entrypoints: vec!["src/ledger/mod.rs".to_string()],
            scope: None,
            adr: None,
            rationale: None,
        }];

        let report = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check_architecture");
        assert_eq!(report.verdict, Verdict::Fail);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].rule_id, "ARCH-BOUNDARY");
        assert_eq!(report.violations[0].src_file, "src/arch/mod.rs");
        assert_eq!(
            report.violations[0].dst_file.as_deref(),
            Some("src/ledger/models.rs")
        );
    }

    #[test]
    fn test_forbid_cycles_at_layers_and_modules_scope() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        // 3-node module cycle: src/alpha -> src/beta -> src/gamma -> src/alpha
        // 2-node layer cycle: layer_a <-> layer_b (alpha in layer_a, beta in layer_b, gamma in layer_a)
        let alpha_id = db
            .upsert_file_metadata(&make_file(
                "src/alpha/a.rs",
                "src/alpha",
                Some("layer_a"),
                false,
            ))
            .unwrap();
        let beta_id = db
            .upsert_file_metadata(&make_file("src/beta/b.rs", "src/beta", Some("layer_b"), false))
            .unwrap();
        let gamma_id = db
            .upsert_file_metadata(&make_file(
                "src/gamma/c.rs",
                "src/gamma",
                Some("layer_a"),
                false,
            ))
            .unwrap();

        db.replace_file_symbols_and_edges(alpha_id, &[], &[import_edge("src/beta/b.rs", 1, false)])
            .unwrap();
        db.replace_file_symbols_and_edges(beta_id, &[], &[import_edge("src/gamma/c.rs", 1, false)])
            .unwrap();
        db.replace_file_symbols_and_edges(
            gamma_id,
            &[],
            &[import_edge("src/alpha/a.rs", 1, false)],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "layer_a".to_string(),
                paths: vec!["src/alpha/**".to_string(), "src/gamma/**".to_string()],
            },
            LayerConfig {
                name: "layer_b".to_string(),
                paths: vec!["src/beta/**".to_string()],
            },
        ];
        config.architecture.rules = vec![
            ArchRule {
                id: "CYC-MOD".to_string(),
                kind: RuleKind::ForbidCycles,
                severity: Severity::Error,
                from: None,
                to: Vec::new(),
                ignore_unlayered: false,
                module: None,
                public_entrypoints: Vec::new(),
                scope: Some(CycleScope::Modules),
                adr: None,
                rationale: None,
            },
            ArchRule {
                id: "CYC-LAYER".to_string(),
                kind: RuleKind::ForbidCycles,
                severity: Severity::Error,
                from: None,
                to: Vec::new(),
                ignore_unlayered: false,
                module: None,
                public_entrypoints: Vec::new(),
                scope: Some(CycleScope::Layers),
                adr: None,
                rationale: None,
            },
        ];

        let report = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check_architecture");
        assert_eq!(report.verdict, Verdict::Fail);

        let mod_cyc = report
            .violations
            .iter()
            .find(|v| v.rule_id == "CYC-MOD")
            .expect("module cycle violation");
        assert_eq!(
            mod_cyc.cycle_nodes,
            vec![
                "src/alpha".to_string(),
                "src/beta".to_string(),
                "src/gamma".to_string()
            ]
        );

        let layer_cyc = report
            .violations
            .iter()
            .find(|v| v.rule_id == "CYC-LAYER")
            .expect("layer cycle violation");
        assert_eq!(
            layer_cyc.cycle_nodes,
            vec!["layer_a".to_string(), "layer_b".to_string()]
        );

        // Zero-config mode (empty rules) should automatically evaluate DEFAULT-CYCLES at Modules scope
        let mut zero_cfg = Config::default();
        zero_cfg.architecture.rules.clear();
        let zero_report = check_architecture(root, &zero_cfg, ArchCheckOptions::default())
            .expect("zero-config check");
        assert_eq!(zero_report.verdict, Verdict::Fail);
        assert_eq!(zero_report.violations.len(), 1);
        assert_eq!(zero_report.violations[0].rule_id, "DEFAULT-CYCLES");
    }

    #[test]
    fn test_excludes_test_files_and_cfg_test_by_default() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let rust_prod_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/svc.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let go_test_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/foo_test.go",
                "src/domain",
                Some("domain"),
                true,
            ))
            .unwrap();
        let _pres_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/view.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();

        // Edge inside #[cfg(test)] in a non-test Rust file (is_test = true)
        db.replace_file_symbols_and_edges(
            rust_prod_id,
            &[],
            &[import_edge("src/cli/view.rs", 42, true)],
        )
        .unwrap();
        // Edge inside foo_test.go (is_test = true)
        db.replace_file_symbols_and_edges(
            go_test_id,
            &[],
            &[import_edge("src/cli/view.rs", 10, true)],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.include_tests = false;
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/cli/**".to_string()],
            },
        ];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-001".to_string(),
            kind: RuleKind::ForbidDependency,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["presentation".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        let excluded = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check with include_tests = false");
        assert_eq!(excluded.verdict, Verdict::Pass);
        assert!(excluded.violations.is_empty());

        config.architecture.include_tests = true;
        let included = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check with include_tests = true");
        assert_eq!(included.verdict, Verdict::Fail);
        assert_eq!(included.violations.len(), 2);
    }

    #[test]
    fn test_review_focus_ratchet_line_independent_on_legacy_file_edit() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let dom_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/legacy.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let _pres1_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/ui.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();
        let _pres2_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/other.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();

        // Legacy violation at line 10
        db.replace_file_symbols_and_edges(dom_id, &[], &[import_edge("src/cli/ui.rs", 10, false)])
            .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/cli/**".to_string()],
            },
        ];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-001".to_string(),
            kind: RuleKind::ForbidDependency,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["presentation".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        // Step 1: Write baseline (.fascia/baseline.json)
        let baseline_report = check_architecture(
            root,
            &config,
            ArchCheckOptions {
                update_baseline: true,
                ..ArchCheckOptions::default()
            },
        )
        .expect("update_baseline");
        assert!(baseline_report.baseline_updated);
        assert!(root.join(".fascia/baseline.json").exists());
        let orig_fp = baseline_report.violations[0].fingerprint.clone();

        // Step 2: Shift legacy violation from line 10 to line 60 (simulating 50 prepended blank lines + edit at line 200)
        let mut db = StateDb::open_read_write(root).expect("reopen db");
        db.replace_file_symbols_and_edges(dom_id, &[], &[import_edge("src/cli/ui.rs", 60, false)])
            .unwrap();
        drop(db);

        let ratchet_pass = check_architecture(
            root,
            &config,
            ArchCheckOptions {
                ratchet: true,
                ..ArchCheckOptions::default()
            },
        )
        .expect("ratchet after line shift");
        assert_eq!(ratchet_pass.verdict, Verdict::Pass);
        assert_eq!(ratchet_pass.new_error_count, 0);
        assert_eq!(ratchet_pass.preexisting_count, 1);
        assert_eq!(
            ratchet_pass.violations[0].status,
            ViolationStatus::Preexisting
        );
        assert_eq!(ratchet_pass.violations[0].src_line, Some(60));
        assert_eq!(ratchet_pass.violations[0].fingerprint, orig_fp);

        // Step 3: Introduce a second distinct violation -> Fail with new_error_count == 1
        let mut db = StateDb::open_read_write(root).expect("reopen db");
        db.replace_file_symbols_and_edges(
            dom_id,
            &[],
            &[
                import_edge("src/cli/ui.rs", 60, false),
                import_edge("src/cli/other.rs", 200, false),
            ],
        )
        .unwrap();
        drop(db);

        let ratchet_fail = check_architecture(
            root,
            &config,
            ArchCheckOptions {
                ratchet: true,
                ..ArchCheckOptions::default()
            },
        )
        .expect("ratchet with new violation");
        assert_eq!(ratchet_fail.verdict, Verdict::Fail);
        assert_eq!(ratchet_fail.new_error_count, 1);
        assert_eq!(ratchet_fail.preexisting_count, 1);
    }

    #[test]
    fn test_review_focus_call_edges_never_trigger_arch_violations() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let dom_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/calc.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let _pres_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/render.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();

        // Insert ONLY a Call / Heuristic edge from domain -> presentation (no Import/Export edge)
        db.replace_file_symbols_and_edges(
            dom_id,
            &[],
            &[EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: Some("src/cli/render.rs".to_string()),
                dst_symbol_id: None,
                dst_raw: "render".to_string(),
                kind: EdgeKind::Call,
                confidence: EdgeConfidence::Heuristic,
                is_test: false,
                external: false,
                line: 15,
            }],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/cli/**".to_string()],
            },
        ];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-001".to_string(),
            kind: RuleKind::ForbidDependency,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["presentation".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        let report = check_architecture(root, &config, ArchCheckOptions::default())
            .expect("check_architecture");
        assert_eq!(report.verdict, Verdict::Pass);
        assert!(report.violations.is_empty());
    }

    #[test]
    fn test_diff_ref_filters_to_touched_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        run_git(root, &["init"]);
        run_git(root, &["config", "user.email", "test@fascia.local"]);
        run_git(root, &["config", "user.name", "Fascia Test"]);

        fs::create_dir_all(root.join("src/domain")).unwrap();
        fs::create_dir_all(root.join("src/cli")).unwrap();
        fs::write(root.join("src/domain/untouched.rs"), "pub fn u() {}\n").unwrap();
        fs::write(root.join("src/domain/touched.rs"), "pub fn t() {}\n").unwrap();
        fs::write(root.join("src/cli/ui.rs"), "pub fn ui() {}\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "base"]);

        // Modify only src/domain/touched.rs after base commit
        fs::write(
            root.join("src/domain/touched.rs"),
            "pub fn t() { let _ = 1; }\n",
        )
        .unwrap();

        let mut db = StateDb::open_read_write(root).expect("open db");
        let untouched_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/untouched.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let touched_id = db
            .upsert_file_metadata(&make_file(
                "src/domain/touched.rs",
                "src/domain",
                Some("domain"),
                false,
            ))
            .unwrap();
        let _ui_id = db
            .upsert_file_metadata(&make_file(
                "src/cli/ui.rs",
                "src/cli",
                Some("presentation"),
                false,
            ))
            .unwrap();

        db.replace_file_symbols_and_edges(
            untouched_id,
            &[],
            &[import_edge("src/cli/ui.rs", 1, false)],
        )
        .unwrap();
        db.replace_file_symbols_and_edges(
            touched_id,
            &[],
            &[import_edge("src/cli/ui.rs", 2, false)],
        )
        .unwrap();
        drop(db);

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/cli/**".to_string()],
            },
        ];
        config.architecture.rules = vec![ArchRule {
            id: "ARCH-001".to_string(),
            kind: RuleKind::ForbidDependency,
            severity: Severity::Error,
            from: Some("domain".to_string()),
            to: vec!["presentation".to_string()],
            ignore_unlayered: false,
            module: None,
            public_entrypoints: Vec::new(),
            scope: None,
            adr: None,
            rationale: None,
        }];

        let report = check_architecture(
            root,
            &config,
            ArchCheckOptions {
                diff_ref: Some("HEAD".to_string()),
                ..ArchCheckOptions::default()
            },
        )
        .expect("check_architecture with diff_ref");
        assert_eq!(report.verdict, Verdict::Fail);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].src_file, "src/domain/touched.rs");
    }
}
