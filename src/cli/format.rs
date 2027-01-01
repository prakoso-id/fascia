use std::io::Write;

use anyhow::Result;
use serde::Serialize;

use crate::arch::ArchCheckReport;
use crate::config::{InitReport, Severity};
use crate::graph::{CognitiveMap, ImpactReport, QueryResult};
use crate::index::{IndexFreshness, IndexSummary};
use crate::ledger::{RunDetail, RunRecord};
use crate::verify::{GateReport, VerifyReport};

pub fn write_json<T: Serialize>(writer: &mut dyn Write, value: &T) -> Result<()> {
    serde_json::to_writer_pretty(&mut *writer, value)?;
    writeln!(writer)?;
    writer.flush()?;
    Ok(())
}

fn format_freshness(f: &IndexFreshness) -> String {
    if f.missing_index {
        "missing (run `fascia index` or pass --refresh)".to_string()
    } else if f.stale_files_count > 0 {
        format!(
            "stale ({} file(s) changed; pass --refresh to update)",
            f.stale_files_count
        )
    } else {
        "fresh".to_string()
    }
}

pub fn write_init_human(writer: &mut dyn Write, report: &InitReport) -> Result<()> {
    writeln!(writer, "Initialized fascia configuration:")?;
    writeln!(writer, "  config:    {}", report.config_path.display())?;
    writeln!(writer, "  gitignore: {}", report.gitignore_path.display())?;
    if !report.detected_languages.is_empty() {
        writeln!(
            writer,
            "  languages: {}",
            report.detected_languages.join(", ")
        )?;
    }
    if !report.detected_checks.is_empty() {
        writeln!(writer, "  checks:    {}", report.detected_checks.join(", "))?;
    }
    Ok(())
}

pub fn write_index_human(writer: &mut dyn Write, summary: &IndexSummary) -> Result<()> {
    writeln!(
        writer,
        "Indexed {} file(s) ({} unchanged, {} removed, {} skipped) in {}ms (total: {})",
        summary.indexed_files,
        summary.skipped_unchanged,
        summary.removed_files,
        summary.skipped_unreadable_or_large,
        summary.duration_ms,
        summary.total_files
    )?;
    Ok(())
}

pub fn write_map_human(writer: &mut dyn Write, map: &CognitiveMap) -> Result<()> {
    writeln!(
        writer,
        "Map (depth={}, nodes={}{}, index={})",
        map.depth,
        map.total_nodes,
        if map.truncated { ", truncated" } else { "" },
        format_freshness(&map.index_freshness)
    )?;
    if let Some(focus) = &map.focus {
        writeln!(writer, "Focus: {focus}")?;
    }
    for node in &map.nodes {
        let layer = node.layer.as_deref().unwrap_or("unlayered");
        writeln!(
            writer,
            "  {:<36} files={:<4} loc={:<6} in={:<3} out={:<3} layer={}",
            node.id, node.file_count, node.loc, node.fan_in, node.fan_out, layer
        )?;
    }
    if !map.edges.is_empty() {
        writeln!(writer, "Edges ({}):", map.edges.len())?;
        for edge in map.edges.iter().take(20) {
            writeln!(writer, "  {} -> {} (x{})", edge.from, edge.to, edge.weight)?;
        }
    }
    if !map.cycles.is_empty() {
        writeln!(writer, "Cycles ({}):", map.cycles.len())?;
        for cycle in &map.cycles {
            writeln!(writer, "  {}", cycle.join(" -> "))?;
        }
    }
    Ok(())
}

pub fn write_query_human(writer: &mut dyn Write, res: &QueryResult) -> Result<()> {
    writeln!(
        writer,
        "Query '{}' (hops={}, nodes={}, edges={}, index={})",
        res.target,
        res.hops,
        res.nodes.len(),
        res.edges.len(),
        format_freshness(&res.index_freshness)
    )?;
    if !res.matched_files.is_empty() {
        writeln!(writer, "Matched files: {}", res.matched_files.join(", "))?;
    }
    if !res.matched_symbols.is_empty() {
        writeln!(writer, "Matched symbols ({}):", res.matched_symbols.len())?;
        for sym in &res.matched_symbols {
            writeln!(
                writer,
                "  {} [{}] {}:{}-{}",
                sym.qualified_name, sym.kind, sym.file_path, sym.start_line, sym.end_line
            )?;
        }
    }
    if !res.nodes.is_empty() {
        writeln!(writer, "Neighborhood:")?;
        for node in &res.nodes {
            writeln!(
                writer,
                "  [hop {}] {} ({}, {} symbols)",
                node.hop,
                node.path,
                node.language,
                node.symbols.len()
            )?;
        }
    }
    Ok(())
}

pub fn write_impact_human(writer: &mut dyn Write, report: &ImpactReport) -> Result<()> {
    writeln!(
        writer,
        "Impact (changed={}, direct={}, transitive={}, index={})",
        report.changed_paths.len(),
        report.direct_dependents.len(),
        report.transitive_dependents.len(),
        format_freshness(&report.index_freshness)
    )?;
    if !report.changed_paths.is_empty() {
        writeln!(writer, "Changed: {}", report.changed_paths.join(", "))?;
    }
    if !report.direct_dependents.is_empty() {
        writeln!(writer, "Direct dependents:")?;
        for entry in &report.direct_dependents {
            writeln!(
                writer,
                "  {} (via {}, {:?}/{:?})",
                entry.path, entry.via, entry.edge_kind, entry.confidence
            )?;
        }
    }
    if !report.transitive_dependents.is_empty() {
        writeln!(writer, "Transitive dependents:")?;
        for entry in &report.transitive_dependents {
            writeln!(writer, "  [depth {}] {} (via {})", entry.depth, entry.path, entry.via)?;
        }
    }
    if !report.impacted_layers.is_empty() {
        writeln!(
            writer,
            "Impacted layers: {}",
            report.impacted_layers.join(", ")
        )?;
    }
    if !report.impacted_tests.is_empty() {
        writeln!(
            writer,
            "Impacted tests: {}",
            report.impacted_tests.join(", ")
        )?;
    }
    Ok(())
}

pub fn write_arch_human(writer: &mut dyn Write, report: &ArchCheckReport) -> Result<()> {
    writeln!(
        writer,
        "Architecture check: {} (new_errors={}, new_warns={}, preexisting={}, run_id={})",
        report.verdict.as_str().to_uppercase(),
        report.new_error_count,
        report.new_warn_count,
        report.preexisting_count,
        report.run_id
    )?;
    if report.baseline_updated {
        writeln!(writer, "Baseline updated: .fascia/baseline.json")?;
    }
    for v in &report.violations {
        let sev = match v.severity {
            Severity::Error => "ERROR",
            Severity::Warn => "WARN",
        };
        let loc = match v.src_line {
            Some(line) => format!("{}:{}", v.src_file, line),
            None => v.src_file.clone(),
        };
        writeln!(
            writer,
            "  [{}][{}][{}] {} — {}",
            sev,
            v.status.as_str(),
            v.rule_id,
            loc,
            v.message
        )?;
        if let Some(adr) = &v.adr {
            writeln!(writer, "    ADR: {adr}")?;
        }
        if let Some(rationale) = &v.rationale {
            writeln!(writer, "    Rationale: {rationale}")?;
        }
    }
    Ok(())
}

pub fn write_verify_human(writer: &mut dyn Write, report: &VerifyReport) -> Result<()> {
    writeln!(
        writer,
        "Verify (profile={}): {} ({} check(s), {}ms, run_id={})",
        report.profile,
        report.verdict.as_str().to_uppercase(),
        report.checks.len(),
        report.duration_ms,
        report.run_id
    )?;
    for check in &report.checks {
        let code_str = check
            .exit_code
            .map(|c| format!("exit={c}"))
            .unwrap_or_else(|| {
                if check.timed_out {
                    "timeout".to_string()
                } else {
                    "no-exit".to_string()
                }
            });
        writeln!(
            writer,
            "  [{}] {} ({}, {}ms)",
            check.status.as_str().to_uppercase(),
            check.name,
            code_str,
            check.duration_ms
        )?;
        if check.status != crate::verify::CheckStatus::Pass && !check.stderr_excerpt.is_empty() {
            writeln!(writer, "    stderr: {}", check.stderr_excerpt.trim())?;
        }
    }
    Ok(())
}

pub fn write_gate_human(writer: &mut dyn Write, report: &GateReport) -> Result<()> {
    writeln!(
        writer,
        "Gate: {} ({}ms, run_id={})",
        report.verdict.as_str().to_uppercase(),
        report.duration_ms,
        report.run_id
    )?;
    write_arch_human(writer, &report.arch)?;
    if let Some(verify) = &report.verify {
        write_verify_human(writer, verify)?;
    } else {
        writeln!(writer, "Verify: skipped (--fail-fast after arch failure)")?;
    }
    Ok(())
}

pub fn write_ledger_list_human(writer: &mut dyn Write, runs: &[RunRecord]) -> Result<()> {
    if runs.is_empty() {
        writeln!(writer, "No runs recorded in ledger.")?;
        return Ok(());
    }
    for run in runs {
        let agent = run.caller_agent.as_deref().unwrap_or("-");
        let profile = run.profile.as_deref().unwrap_or("-");
        writeln!(
            writer,
            "{}  {:<6}  {:<7}  {:>6}ms  profile={:<6}  agent={}  {}",
            run.run_id,
            run.kind.as_str(),
            run.verdict.as_str(),
            run.duration_ms,
            profile,
            agent,
            run.started_at
        )?;
    }
    Ok(())
}

pub fn write_ledger_show_human(writer: &mut dyn Write, detail: &RunDetail) -> Result<()> {
    let run = &detail.run;
    writeln!(
        writer,
        "Run {} ({}, verdict={}, {}ms)",
        run.run_id,
        run.kind.as_str(),
        run.verdict.as_str().to_uppercase(),
        run.duration_ms
    )?;
    writeln!(writer, "  started_at: {}", run.started_at)?;
    writeln!(writer, "  finished_at: {}", run.finished_at)?;
    if let Some(head) = &run.git_head {
        writeln!(writer, "  git_head: {head} (dirty={})", run.git_dirty)?;
    }
    if let Some(agent) = &run.caller_agent {
        writeln!(writer, "  caller_agent: {agent}")?;
    }
    if !detail.checks.is_empty() {
        writeln!(writer, "  checks ({}):", detail.checks.len())?;
        for c in &detail.checks {
            writeln!(
                writer,
                "    - {} [{}] ({}ms)",
                c.name, c.status, c.duration_ms
            )?;
        }
    }
    if !detail.violations.is_empty() {
        writeln!(writer, "  violations ({}):", detail.violations.len())?;
        for v in &detail.violations {
            writeln!(
                writer,
                "    - [{}][{}] {} ({}:{}) {}",
                v.severity, v.status, v.rule_id, v.src_file, v.src_line, v.message
            )?;
        }
    }
    Ok(())
}
