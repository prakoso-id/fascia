use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::arch::{ArchCheckOptions, ArchCheckReport, Violation, check_architecture};
use crate::config::{Config, Severity, VerifyCheck, validate_config};
use crate::ledger::{
    StateDb,
    git::{GitState, inspect_git_state},
    models::{
        ArtifactReceipt, RunCheckRecord, RunKind, RunRecord, RunViolationRecord, Verdict,
    },
    prune_artifacts, write_artifact,
};

const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Fail,
    Warn,
    Timeout,
    Error,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Warn => "warn",
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }

    fn is_blocking(self) -> bool {
        matches!(self, Self::Fail | Self::Timeout | Self::Error)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyOptions {
    pub profile: Option<String>,
    pub check_name: Option<String>,
    pub fail_fast: bool,
    pub caller_agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckExecutionResult {
    pub name: String,
    pub command: Vec<String>,
    pub required: bool,
    pub status: CheckStatus,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_artifact: ArtifactReceipt,
    pub stderr_artifact: ArtifactReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub run_id: String,
    pub verdict: Verdict,
    pub git: GitState,
    pub profile: String,
    pub checks: Vec<CheckExecutionResult>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateOptions {
    pub profile: Option<String>,
    pub base_ref: Option<String>,
    pub ratchet: bool,
    pub fail_fast: bool,
    pub caller_agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReport {
    pub run_id: String,
    pub verdict: Verdict,
    pub git: GitState,
    pub arch: ArchCheckReport,
    pub verify: Option<VerifyReport>,
    pub duration_ms: u64,
}

/// Runs configured verification checks directly (without shell interpolation), captures
/// full stdout/stderr artifacts with BLAKE3 receipts, enforces per-check timeouts,
/// prunes old artifact runs, and records a `verify` run in `StateDb`.
pub fn run_verify(
    repo_root: &Path,
    config: &Config,
    opts: VerifyOptions,
) -> Result<VerifyReport> {
    validate_config(config)?;

    let started = Instant::now();
    let started_at = Utc::now().to_rfc3339();
    let run_id = Uuid::new_v4().to_string();
    let profile = opts
        .profile
        .unwrap_or_else(|| config.verify.default_profile.clone());
    let git = inspect_git_state(repo_root)?;

    let report = execute_checks(
        repo_root,
        config,
        &run_id,
        &profile,
        opts.check_name.as_deref(),
        opts.fail_fast,
        git.clone(),
    )?;

    let finished_at = Utc::now().to_rfc3339();
    let total_duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let summary_json = serde_json::json!({
        "profile": report.profile,
        "check_count": report.checks.len(),
        "passed": report.checks.iter().filter(|c| c.status == CheckStatus::Pass).count(),
        "failed": report.checks.iter().filter(|c| c.status == CheckStatus::Fail).count(),
        "warned": report.checks.iter().filter(|c| c.status == CheckStatus::Warn).count(),
        "timed_out": report.checks.iter().filter(|c| c.status == CheckStatus::Timeout).count(),
        "errored": report.checks.iter().filter(|c| c.status == CheckStatus::Error).count(),
        "fail_fast": opts.fail_fast,
    })
    .to_string();

    let run_record = RunRecord {
        run_id: run_id.clone(),
        kind: RunKind::Verify,
        started_at,
        finished_at,
        duration_ms: i64::try_from(total_duration_ms).unwrap_or(i64::MAX),
        git_head: git.head.clone(),
        git_dirty: git.dirty,
        diff_hash: Some(git.diff_hash.clone()),
        caller_agent: opts.caller_agent,
        profile: Some(report.profile.clone()),
        verdict: report.verdict,
        summary_json,
    };

    let run_checks: Vec<RunCheckRecord> = report
        .checks
        .iter()
        .map(|c| to_run_check_record(&run_id, c))
        .collect();

    let mut db = StateDb::open_read_write(repo_root)?;
    db.record_run(&run_record, &run_checks, &[])?;

    Ok(VerifyReport {
        duration_ms: total_duration_ms,
        ..report
    })
}

/// Executes the atomic Fascia gate: auto-indexes + checks architecture, then runs
/// verification checks (unless `fail_fast` is enabled and architecture failed), and
/// records ONE unified `gate` run containing both `run_violations` and `run_checks`.
pub fn run_gate(repo_root: &Path, config: &Config, opts: GateOptions) -> Result<GateReport> {
    validate_config(config)?;

    let started = Instant::now();
    let started_at = Utc::now().to_rfc3339();
    let run_id = Uuid::new_v4().to_string();
    let profile = opts
        .profile
        .unwrap_or_else(|| config.verify.default_profile.clone());

    let mut arch = check_architecture(
        repo_root,
        config,
        ArchCheckOptions {
            auto_index: true,
            diff_ref: opts.base_ref.clone(),
            ratchet: opts.ratchet,
            update_baseline: false,
            record_run: false,
            caller_agent: opts.caller_agent.clone(),
        },
    )?;
    arch.run_id = run_id.clone();

    let git = inspect_git_state(repo_root)?;

    let arch_blocked = matches!(
        arch.verdict,
        Verdict::Fail | Verdict::Error | Verdict::Timeout
    );

    let verify = if opts.fail_fast && arch_blocked {
        None
    } else {
        Some(execute_checks(
            repo_root,
            config,
            &run_id,
            &profile,
            None,
            opts.fail_fast,
            git.clone(),
        )?)
    };

    let verify_verdict = verify.as_ref().map(|v| v.verdict).unwrap_or(Verdict::Pass);
    let verdict = combine_verdicts(arch.verdict, verify_verdict);

    let finished_at = Utc::now().to_rfc3339();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let summary_json = serde_json::json!({
        "profile": profile,
        "arch_verdict": arch.verdict.as_str(),
        "verify_verdict": verify.as_ref().map(|v| v.verdict.as_str()),
        "new_error_count": arch.new_error_count,
        "new_warn_count": arch.new_warn_count,
        "preexisting_count": arch.preexisting_count,
        "check_count": verify.as_ref().map(|v| v.checks.len()).unwrap_or(0),
        "fail_fast": opts.fail_fast,
        "ratchet": opts.ratchet,
        "base_ref": opts.base_ref,
    })
    .to_string();

    let run_record = RunRecord {
        run_id: run_id.clone(),
        kind: RunKind::Gate,
        started_at,
        finished_at,
        duration_ms: i64::try_from(duration_ms).unwrap_or(i64::MAX),
        git_head: git.head.clone(),
        git_dirty: git.dirty,
        diff_hash: Some(git.diff_hash.clone()),
        caller_agent: opts.caller_agent,
        profile: Some(profile),
        verdict,
        summary_json,
    };

    let run_checks: Vec<RunCheckRecord> = verify
        .as_ref()
        .map(|v| {
            v.checks
                .iter()
                .map(|c| to_run_check_record(&run_id, c))
                .collect()
        })
        .unwrap_or_default();

    let run_violations: Vec<RunViolationRecord> = arch
        .violations
        .iter()
        .map(|v| to_run_violation_record(&run_id, v))
        .collect();

    let mut db = StateDb::open_read_write(repo_root)?;
    db.record_run(&run_record, &run_checks, &run_violations)?;

    Ok(GateReport {
        run_id,
        verdict,
        git,
        arch,
        verify,
        duration_ms,
    })
}

fn execute_checks(
    repo_root: &Path,
    config: &Config,
    run_id: &str,
    profile: &str,
    check_name: Option<&str>,
    fail_fast: bool,
    git: GitState,
) -> Result<VerifyReport> {
    let started = Instant::now();
    let selected = select_checks(&config.verify.checks, profile, check_name)?;

    let mut results = Vec::with_capacity(selected.len());
    for check in selected {
        let result = run_single_check(
            repo_root,
            run_id,
            check,
            config.verify.max_excerpt_bytes,
        )?;
        let should_stop = fail_fast && result.status.is_blocking();
        results.push(result);
        if should_stop {
            break;
        }
    }

    if !results.is_empty() {
        prune_artifacts(repo_root, config.verify.artifact_retention_runs)?;
    }

    let verdict = compute_verify_verdict(&results);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(VerifyReport {
        run_id: run_id.to_string(),
        verdict,
        git,
        profile: profile.to_string(),
        checks: results,
        duration_ms,
    })
}

fn select_checks<'a>(
    checks: &'a [VerifyCheck],
    profile: &str,
    check_name: Option<&str>,
) -> Result<Vec<&'a VerifyCheck>> {
    if let Some(name) = check_name {
        let found = checks.iter().find(|c| c.name == name).ok_or_else(|| {
            anyhow::anyhow!("verify check '{}' not found in configuration", name)
        })?;
        return Ok(vec![found]);
    }

    Ok(checks
        .iter()
        .filter(|c| c.profiles.iter().any(|p| p == profile))
        .collect())
}

fn run_single_check(
    repo_root: &Path,
    run_id: &str,
    check: &VerifyCheck,
    max_excerpt_bytes: usize,
) -> Result<CheckExecutionResult> {
    let Some((program, args)) = check.command.split_first() else {
        bail!("verify check '{}' has an empty command", check.name);
    };

    let work_dir = match check.cwd.as_deref() {
        Some(rel) => repo_root.join(rel),
        None => repo_root.to_path_buf(),
    };

    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let spawn_result = cmd.spawn();

    let (stdout_bytes, stderr_bytes, exit_code, timed_out, spawn_failed) = match spawn_result {
        Err(err) => {
            let msg = format!("failed to spawn '{}': {err}\n", program);
            (Vec::new(), msg.into_bytes(), None, false, true)
        }
        Ok(mut child) => {
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();

            let stdout_reader = thread::spawn(move || read_all_pipe(stdout_pipe));
            let stderr_reader = thread::spawn(move || read_all_pipe(stderr_pipe));

            let deadline = Instant::now() + Duration::from_secs(check.timeout_secs);
            let mut exit_code: Option<i32> = None;
            let mut timed_out = false;

            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_code = status.code();
                        break;
                    }
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            timed_out = true;
                            kill_child_process_tree(&mut child);
                            break;
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        thread::sleep(remaining.min(POLL_INTERVAL));
                    }
                    Err(err) => {
                        kill_child_process_tree(&mut child);
                        let _ = stdout_reader.join();
                        let _ = stderr_reader.join();
                        return Err(err).with_context(|| {
                            format!("failed waiting on verify check '{}'", check.name)
                        });
                    }
                }
            }

            let stdout_bytes = stdout_reader.join().unwrap_or_default();
            let stderr_bytes = stderr_reader.join().unwrap_or_default();
            (stdout_bytes, stderr_bytes, exit_code, timed_out, false)
        }
    };

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let status = if spawn_failed {
        if check.required {
            CheckStatus::Error
        } else {
            CheckStatus::Warn
        }
    } else if timed_out {
        if check.required {
            CheckStatus::Timeout
        } else {
            CheckStatus::Warn
        }
    } else if exit_code == Some(0) {
        CheckStatus::Pass
    } else if check.required {
        CheckStatus::Fail
    } else {
        CheckStatus::Warn
    };

    let (stdout_excerpt, stdout_truncated) = slice_tail_excerpt(&stdout_bytes, max_excerpt_bytes);
    let (stderr_excerpt, stderr_truncated) = slice_tail_excerpt(&stderr_bytes, max_excerpt_bytes);

    let stdout_artifact =
        write_artifact(repo_root, run_id, &check.name, "stdout", &stdout_bytes)?;
    let stderr_artifact =
        write_artifact(repo_root, run_id, &check.name, "stderr", &stderr_bytes)?;

    Ok(CheckExecutionResult {
        name: check.name.clone(),
        command: check.command.clone(),
        required: check.required,
        status,
        exit_code,
        timed_out,
        duration_ms,
        stdout_excerpt,
        stderr_excerpt,
        stdout_truncated,
        stderr_truncated,
        stdout_artifact,
        stderr_artifact,
    })
}

fn kill_child_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if pid > 0 {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_all_pipe<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut reader) = pipe {
        let _ = reader.read_to_end(&mut buf);
    }
    buf
}

fn slice_tail_excerpt(bytes: &[u8], max_bytes: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max_bytes {
        return (text.into_owned(), false);
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}

fn compute_verify_verdict(results: &[CheckExecutionResult]) -> Verdict {
    if results.iter().any(|r| r.status == CheckStatus::Error) {
        Verdict::Error
    } else if results.iter().any(|r| r.status == CheckStatus::Timeout) {
        Verdict::Timeout
    } else if results.iter().any(|r| r.status == CheckStatus::Fail) {
        Verdict::Fail
    } else {
        Verdict::Pass
    }
}

fn combine_verdicts(a: Verdict, b: Verdict) -> Verdict {
    fn severity_rank(v: Verdict) -> u8 {
        match v {
            Verdict::Pass => 0,
            Verdict::Warn => 1,
            Verdict::Fail => 2,
            Verdict::Timeout => 3,
            Verdict::Error => 4,
        }
    }

    if severity_rank(a) >= severity_rank(b) {
        a
    } else {
        b
    }
}

fn severity_as_str(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warn => "warn",
    }
}

fn to_run_check_record(run_id: &str, result: &CheckExecutionResult) -> RunCheckRecord {
    let details_json = serde_json::json!({
        "command": result.command,
        "required": result.required,
        "timed_out": result.timed_out,
        "stdout_truncated": result.stdout_truncated,
        "stderr_truncated": result.stderr_truncated,
        "stdout_byte_len": result.stdout_artifact.byte_len,
        "stderr_byte_len": result.stderr_artifact.byte_len,
    })
    .to_string();

    RunCheckRecord {
        id: 0,
        run_id: run_id.to_string(),
        name: result.name.clone(),
        kind: "command".to_string(),
        status: result.status.as_str().to_string(),
        exit_code: result.exit_code,
        duration_ms: i64::try_from(result.duration_ms).unwrap_or(i64::MAX),
        stdout_path: Some(result.stdout_artifact.path.clone()),
        stderr_path: Some(result.stderr_artifact.path.clone()),
        stdout_blake3: Some(result.stdout_artifact.blake3.clone()),
        stderr_blake3: Some(result.stderr_artifact.blake3.clone()),
        details_json,
    }
}

fn to_run_violation_record(run_id: &str, v: &Violation) -> RunViolationRecord {
    RunViolationRecord {
        id: 0,
        run_id: run_id.to_string(),
        rule_id: v.rule_id.clone(),
        severity: severity_as_str(v.severity).to_string(),
        fingerprint: v.fingerprint.clone(),
        src_file: v.src_file.clone(),
        src_line: i64::from(v.src_line.unwrap_or(0)),
        dst_file: v.dst_file.clone(),
        status: v.status.as_str().to_string(),
        message: v.message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::time::Instant;
    use tempfile::tempdir;

    use crate::config::{ArchRule, LayerConfig, RuleKind, Severity, VerifyCheck};
    use crate::ledger::{StateDb, models::RunKind};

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

    fn init_git_repo(root: &Path) {
        run_git(root, &["init"]);
        run_git(root, &["config", "user.email", "test@fascia.local"]);
        run_git(root, &["config", "user.name", "Fascia Test"]);
    }

    fn make_check(
        name: &str,
        command: Vec<&str>,
        timeout_secs: u64,
        required: bool,
    ) -> VerifyCheck {
        VerifyCheck {
            name: name.to_string(),
            command: command.into_iter().map(ToString::to_string).collect(),
            profiles: vec!["quick".to_string(), "full".to_string()],
            timeout_secs,
            required,
            cwd: None,
        }
    }

    #[test]
    fn test_verify_pass_and_fail_records_blake3_receipts() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut config = Config::default();
        config.verify.checks = vec![
            make_check("echo_ok", vec!["echo", "hello fascia"], 10, true),
            make_check("fail_cmd", vec!["false"], 10, true),
        ];

        let report = run_verify(
            root,
            &config,
            VerifyOptions {
                profile: Some("quick".to_string()),
                check_name: None,
                fail_fast: false,
                caller_agent: Some("test-agent".to_string()),
            },
        )
        .expect("run_verify should succeed");

        assert_eq!(report.verdict, Verdict::Fail);
        assert_eq!(report.profile, "quick");
        assert_eq!(report.checks.len(), 2);

        let ok_check = &report.checks[0];
        assert_eq!(ok_check.name, "echo_ok");
        assert_eq!(ok_check.status, CheckStatus::Pass);
        assert_eq!(ok_check.exit_code, Some(0));
        assert!(!ok_check.timed_out);
        assert!(ok_check.stdout_excerpt.contains("hello fascia"));

        let stdout_full_path = root.join(&ok_check.stdout_artifact.path);
        assert!(stdout_full_path.exists());
        let stdout_bytes = fs::read(&stdout_full_path).expect("read stdout artifact");
        assert_eq!(
            blake3::hash(&stdout_bytes).to_hex().to_string(),
            ok_check.stdout_artifact.blake3
        );
        assert_eq!(stdout_bytes.len() as u64, ok_check.stdout_artifact.byte_len);

        let fail_check = &report.checks[1];
        assert_eq!(fail_check.name, "fail_cmd");
        assert_eq!(fail_check.status, CheckStatus::Fail);
        assert_eq!(fail_check.exit_code, Some(1));
        assert!(!fail_check.timed_out);

        let stderr_full_path = root.join(&fail_check.stderr_artifact.path);
        assert!(stderr_full_path.exists());
        let stderr_bytes = fs::read(&stderr_full_path).expect("read stderr artifact");
        assert_eq!(
            blake3::hash(&stderr_bytes).to_hex().to_string(),
            fail_check.stderr_artifact.blake3
        );

        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db should exist");
        let detail = db
            .get_run(&report.run_id)
            .expect("get_run")
            .expect("verify run should be recorded");
        assert_eq!(detail.run.kind, RunKind::Verify);
        assert_eq!(detail.run.verdict, Verdict::Fail);
        assert_eq!(detail.run.caller_agent.as_deref(), Some("test-agent"));
        assert_eq!(detail.checks.len(), 2);
        assert_eq!(
            detail.checks[0].stdout_blake3.as_deref(),
            Some(ok_check.stdout_artifact.blake3.as_str())
        );
    }

    #[test]
    fn test_verify_enforces_timeout_and_kills_child() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut config = Config::default();
        config.verify.checks = vec![make_check("slow_sleep", vec!["sleep", "10"], 1, true)];

        let started = Instant::now();
        let report = run_verify(root, &config, VerifyOptions::default())
            .expect("run_verify should return timeout report");
        let elapsed = started.elapsed();

        assert!(
            elapsed.as_secs_f64() < 3.0,
            "timeout check should return within < 3s, took {:.2}s",
            elapsed.as_secs_f64()
        );
        assert_eq!(report.verdict, Verdict::Timeout);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].timed_out);
        assert_eq!(report.checks[0].status, CheckStatus::Timeout);
        assert_eq!(report.checks[0].exit_code, None);

        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db");
        let detail = db
            .get_run(&report.run_id)
            .expect("get_run")
            .expect("run recorded");
        assert_eq!(detail.run.verdict, Verdict::Timeout);
    }

    #[test]
    fn test_verify_truncates_100kb_output_to_4kb_excerpt() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        // Create a 100 KB file with multi-byte UTF-8 characters near the boundary to test
        // both truncation and clean UTF-8 char-boundary slicing.
        let payload_path = root.join("large_output.txt");
        let mut payload = "a".repeat(100_000);
        payload.push_str("—tail-marker-é—\n");
        let expected_len = payload.len();
        fs::write(&payload_path, &payload).expect("write large_output.txt");

        let mut config = Config::default();
        config.verify.max_excerpt_bytes = 4096;
        config.verify.checks = vec![make_check(
            "emit_100kb",
            vec!["cat", "large_output.txt"],
            10,
            true,
        )];

        let report = run_verify(root, &config, VerifyOptions::default())
            .expect("run_verify should succeed");

        assert_eq!(report.verdict, Verdict::Pass);
        let check = &report.checks[0];
        assert!(check.stdout_truncated);
        assert!(
            check.stdout_excerpt.len() <= 4096,
            "excerpt len {} exceeded 4096",
            check.stdout_excerpt.len()
        );
        assert!(check.stdout_excerpt.ends_with("—tail-marker-é—\n"));

        let artifact_bytes =
            fs::read(root.join(&check.stdout_artifact.path)).expect("read artifact");
        assert_eq!(artifact_bytes.len(), expected_len);
        assert_eq!(
            blake3::hash(&artifact_bytes).to_hex().to_string(),
            check.stdout_artifact.blake3
        );
        assert_eq!(check.stdout_artifact.byte_len, expected_len as u64);
    }

    #[test]
    fn test_verify_required_false_emits_warn_without_failing_pass() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut config = Config::default();
        config.verify.checks = vec![
            make_check("required_ok", vec!["true"], 10, true),
            make_check("optional_fail", vec!["false"], 10, false),
        ];

        let report = run_verify(root, &config, VerifyOptions::default())
            .expect("run_verify should succeed");

        assert_eq!(report.verdict, Verdict::Pass);
        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.checks[0].status, CheckStatus::Pass);
        assert_eq!(report.checks[1].status, CheckStatus::Warn);
        assert!(!report.checks[1].required);
    }

    #[test]
    fn test_gate_runs_verify_even_when_arch_fails_unless_fail_fast() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        // Create a Rust repo with a domain -> presentation architectural violation.
        fs::create_dir_all(root.join("src/domain")).unwrap();
        fs::create_dir_all(root.join("src/presentation")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub mod domain;\npub mod presentation;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/presentation/mod.rs"),
            "pub fn render() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/domain/mod.rs"),
            "use crate::presentation::render;\npub fn run() { render(); }\n",
        )
        .unwrap();

        let mut config = Config::default();
        config.architecture.layers = vec![
            LayerConfig {
                name: "domain".to_string(),
                paths: vec!["src/domain/**".to_string()],
            },
            LayerConfig {
                name: "presentation".to_string(),
                paths: vec!["src/presentation/**".to_string()],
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
        config.verify.checks = vec![make_check("unit_ok", vec!["true"], 10, true)];

        // fail_fast = false: runs both arch and verify, returns Verdict::Fail, records one unified Gate run.
        let gate_full = run_gate(
            root,
            &config,
            GateOptions {
                profile: Some("quick".to_string()),
                base_ref: None,
                ratchet: false,
                fail_fast: false,
                caller_agent: Some("gate-agent".to_string()),
            },
        )
        .expect("run_gate (fail_fast=false) should succeed");

        assert_eq!(gate_full.verdict, Verdict::Fail);
        assert_eq!(gate_full.arch.run_id, gate_full.run_id);
        assert_eq!(gate_full.arch.verdict, Verdict::Fail);
        assert_eq!(gate_full.arch.new_error_count, 1);
        let verify_report = gate_full
            .verify
            .as_ref()
            .expect("verify must run when fail_fast=false");
        assert_eq!(verify_report.run_id, gate_full.run_id);
        assert_eq!(verify_report.verdict, Verdict::Pass);
        assert_eq!(verify_report.checks.len(), 1);

        let db = StateDb::open_read_only(root)
            .expect("open_read_only")
            .expect("state.db");
        let detail = db
            .get_run(&gate_full.run_id)
            .expect("get_run")
            .expect("gate run recorded");
        assert_eq!(detail.run.kind, RunKind::Gate);
        assert_eq!(detail.run.verdict, Verdict::Fail);
        assert_eq!(detail.violations.len(), 1);
        assert_eq!(detail.checks.len(), 1);

        // Verify no duplicate Arch or Verify run rows were created by run_gate.
        let runs = db.list_runs(10).expect("list_runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, RunKind::Gate);

        // fail_fast = true: skips verify when arch fails.
        let gate_fast = run_gate(
            root,
            &config,
            GateOptions {
                profile: Some("quick".to_string()),
                base_ref: None,
                ratchet: false,
                fail_fast: true,
                caller_agent: None,
            },
        )
        .expect("run_gate (fail_fast=true) should succeed");

        assert_eq!(gate_fast.verdict, Verdict::Fail);
        assert_eq!(gate_fast.arch.run_id, gate_fast.run_id);
        assert_eq!(gate_fast.arch.verdict, Verdict::Fail);
        assert!(
            gate_fast.verify.is_none(),
            "verify must be skipped when fail_fast=true and arch fails"
        );
    }

    #[test]
    fn test_review_focus_verify_in_unborn_git_repo() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        init_git_repo(root);

        let mut config = Config::default();
        config.verify.checks = vec![make_check("smoke", vec!["echo", "unborn-ok"], 10, true)];

        let report = run_verify(root, &config, VerifyOptions::default())
            .expect("run_verify in unborn git repo must succeed");

        assert_eq!(report.verdict, Verdict::Pass);
        assert_eq!(report.git.head, None);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].status, CheckStatus::Pass);
    }

    #[test]
    fn test_verify_zero_config_and_unknown_check_name() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let config = Config::default();

        // Zero-config repo with 0 checks succeeds cleanly with Verdict::Pass.
        let empty_report =
            run_verify(root, &config, VerifyOptions::default()).expect("empty verify should pass");
        assert_eq!(empty_report.verdict, Verdict::Pass);
        assert!(empty_report.checks.is_empty());

        // Unknown check_name returns a clear error.
        let err = run_verify(
            root,
            &config,
            VerifyOptions {
                check_name: Some("nonexistent".to_string()),
                ..VerifyOptions::default()
            },
        )
        .expect_err("unknown check_name must error");
        assert!(
            err.to_string().contains("nonexistent"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn test_slice_tail_excerpt_respects_utf8_boundaries() {
        let sample = "🚀".repeat(20); // 80 bytes (4 bytes per emoji)
        let (excerpt, truncated) = slice_tail_excerpt(sample.as_bytes(), 10);
        assert!(truncated);
        assert!(excerpt.len() <= 10);
        assert_eq!(excerpt, "🚀🚀");
    }

    #[cfg(unix)]
    #[test]
    fn test_verify_timeout_kills_grandchild_process_group() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        let mut config = Config::default();
        config.verify.checks = vec![make_check(
            "grandchild_sleep",
            vec!["sh", "-c", "sleep 30 & wait"],
            1,
            true,
        )];

        let started = Instant::now();
        let report = run_verify(root, &config, VerifyOptions::default())
            .expect("run_verify should return timeout report without hanging on grandchild");
        let elapsed = started.elapsed();

        assert!(
            elapsed.as_secs_f64() < 4.0,
            "timeout check with backgrounded grandchild must finish in < 4s, took {:.2}s",
            elapsed.as_secs_f64()
        );
        assert_eq!(report.verdict, Verdict::Timeout);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].timed_out);
        assert_eq!(report.checks[0].status, CheckStatus::Timeout);
    }
}
