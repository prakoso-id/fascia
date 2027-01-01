pub mod git;
pub mod models;

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

pub use models::{
    ArtifactReceipt, EdgeConfidence, EdgeInput, EdgeKind, EdgeRecord, FileRecord, RunCheckRecord,
    RunDetail, RunKind, RunRecord, RunViolationRecord, SymbolInput, SymbolRecord, Verdict,
};

const FASCIA_GITIGNORE: &str = "state.db*\nindex.lock\nartifacts/\n";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    language TEXT NOT NULL,
    package_root TEXT NOT NULL,
    module_path TEXT NOT NULL,
    layer_name TEXT,
    is_test INTEGER NOT NULL DEFAULT 0,
    blake3 TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    loc INTEGER NOT NULL,
    indexed_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    visibility TEXT NOT NULL,
    is_test INTEGER NOT NULL DEFAULT 0,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    src_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    src_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    dst_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    dst_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    dst_raw TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('import', 'call', 'export')),
    confidence TEXT NOT NULL CHECK (confidence IN ('exact', 'scoped', 'heuristic')),
    is_test INTEGER NOT NULL DEFAULT 0,
    external INTEGER NOT NULL DEFAULT 0,
    line INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('index', 'arch', 'verify', 'gate')),
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    git_head TEXT,
    git_dirty INTEGER NOT NULL DEFAULT 0,
    diff_hash TEXT,
    caller_agent TEXT,
    profile TEXT,
    verdict TEXT NOT NULL CHECK (verdict IN ('pass', 'fail', 'warn', 'timeout', 'error')),
    summary_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS run_checks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    exit_code INTEGER,
    duration_ms INTEGER NOT NULL,
    stdout_path TEXT,
    stderr_path TEXT,
    stdout_blake3 TEXT,
    stderr_blake3 TEXT,
    details_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS run_violations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
    rule_id TEXT NOT NULL,
    severity TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    src_file TEXT NOT NULL,
    src_line INTEGER NOT NULL,
    dst_file TEXT,
    status TEXT NOT NULL,
    message TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_symbols_file_id ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_edges_src_file_id ON edges(src_file_id);
CREATE INDEX IF NOT EXISTS idx_edges_dst_file_id ON edges(dst_file_id);
CREATE INDEX IF NOT EXISTS idx_run_checks_run_id ON run_checks(run_id);
CREATE INDEX IF NOT EXISTS idx_run_violations_run_id ON run_violations(run_id);
CREATE INDEX IF NOT EXISTS idx_runs_started_at ON runs(started_at DESC);
"#;

fn ensure_fascia_dir(repo_root: &Path) -> Result<PathBuf> {
    let fascia_dir = repo_root.join(".fascia");
    std::fs::create_dir_all(&fascia_dir)
        .with_context(|| format!("failed to create {}", fascia_dir.display()))?;

    let gitignore_path = fascia_dir.join(".gitignore");
    if !gitignore_path.exists() {
        std::fs::write(&gitignore_path, FASCIA_GITIGNORE)
            .with_context(|| format!("failed to write {}", gitignore_path.display()))?;
    }

    Ok(fascia_dir)
}

fn validate_path_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
        || value.contains("..")
    {
        bail!("invalid {label} path segment: '{value}'");
    }
    Ok(())
}

pub struct StateDb {
    conn: Connection,
}

impl StateDb {
    /// Opens `.fascia/state.db` in read-write WAL mode, creating `.fascia/`,
    /// `.fascia/.gitignore`, and all schema tables/indexes if absent.
    pub fn open_read_write(repo_root: &Path) -> Result<Self> {
        let fascia_dir = ensure_fascia_dir(repo_root)?;
        let db_path = fascia_dir.join("state.db");

        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;

        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )
        .context("failed to configure SQLite WAL pragmas")?;

        conn.execute_batch(SCHEMA_SQL)
            .context("failed to initialize fascia SQLite schema")?;

        Ok(Self { conn })
    }

    /// Opens `.fascia/state.db` strictly read-only. Returns `Ok(None)` if the database
    /// does not exist and NEVER creates `.fascia/` or any files on disk.
    pub fn open_read_only(repo_root: &Path) -> Result<Option<Self>> {
        let db_path = repo_root.join(".fascia").join("state.db");
        if !db_path.exists() {
            return Ok(None);
        }

        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| {
            format!(
                "failed to open SQLite database read-only: {}",
                db_path.display()
            )
        })?;

        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )
        .context("failed to configure read-only SQLite pragmas")?;

        Ok(Some(Self { conn }))
    }

    /// Upserts a file's metadata row (preserving its `id` on update) and returns `file_id`.
    /// Useful as Pass 1 of a 2-pass indexer before resolving cross-file edges.
    pub fn upsert_file_metadata(&mut self, file: &FileRecord) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let file_id = upsert_file_metadata_tx(&tx, file)?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Atomically replaces all `symbols` and outgoing `edges` for `file_id`.
    /// If an `EdgeInput` omits `dst_file_id` but sets `dst_file_path`, resolves `dst_file_id`
    /// from the `files` table within the same transaction.
    pub fn replace_file_symbols_and_edges(
        &mut self,
        file_id: i64,
        symbols: &[SymbolInput],
        edges: &[EdgeInput],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        replace_file_symbols_and_edges_tx(&tx, file_id, symbols, edges)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically upserts a file record and replaces all of its `symbols` and outgoing `edges`.
    pub fn upsert_file(
        &mut self,
        file: &FileRecord,
        symbols: &[SymbolInput],
        edges: &[EdgeInput],
    ) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let file_id = upsert_file_metadata_tx(&tx, file)?;
        replace_file_symbols_and_edges_tx(&tx, file_id, symbols, edges)?;
        tx.commit()?;
        Ok(file_id)
    }

    /// Deletes every file whose `path` is not present in `keep_paths`.
    /// Foreign-key `ON DELETE CASCADE` cleans up associated `symbols` and outgoing `edges`.
    pub fn delete_files_not_in(&mut self, keep_paths: &HashSet<String>) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let stale_ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id, path FROM files")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut ids = Vec::new();
            for row in rows {
                let (id, path) = row?;
                if !keep_paths.contains(&path) {
                    ids.push(id);
                }
            }
            ids
        };

        let mut deleted = 0usize;
        {
            let mut del_stmt = tx.prepare("DELETE FROM files WHERE id = ?1")?;
            for id in stale_ids {
                deleted += del_stmt.execute(params![id])?;
            }
        }

        tx.commit()?;
        Ok(deleted)
    }

    pub fn list_files(&self) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, language, package_root, module_path, layer_name,
                    is_test, blake3, mtime_ns, size_bytes, loc, indexed_at
             FROM files
             ORDER BY path ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                language: row.get(2)?,
                package_root: row.get(3)?,
                module_path: row.get(4)?,
                layer_name: row.get(5)?,
                is_test: row.get::<_, i64>(6)? != 0,
                blake3: row.get(7)?,
                mtime_ns: row.get(8)?,
                size_bytes: row.get(9)?,
                loc: row.get(10)?,
                indexed_at: row.get(11)?,
            })
        })?;

        let mut files = Vec::new();
        for row in rows {
            files.push(row?);
        }
        Ok(files)
    }

    pub fn list_symbols(&self) -> Result<Vec<SymbolRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_id, name, qualified_name, kind, visibility,
                    is_test, start_line, end_line
             FROM symbols
             ORDER BY file_id ASC, start_line ASC, id ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(SymbolRecord {
                id: row.get(0)?,
                file_id: row.get(1)?,
                name: row.get(2)?,
                qualified_name: row.get(3)?,
                kind: row.get(4)?,
                visibility: row.get(5)?,
                is_test: row.get::<_, i64>(6)? != 0,
                start_line: row.get(7)?,
                end_line: row.get(8)?,
            })
        })?;

        let mut symbols = Vec::new();
        for row in rows {
            symbols.push(row?);
        }
        Ok(symbols)
    }

    pub fn list_edges(&self) -> Result<Vec<EdgeRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                    dst_raw, kind, confidence, is_test, external, line
             FROM edges
             ORDER BY src_file_id ASC, line ASC, id ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)? != 0,
                row.get::<_, i64>(9)? != 0,
                row.get::<_, i64>(10)?,
            ))
        })?;

        let mut edges = Vec::new();
        for row in rows {
            let (
                id,
                src_file_id,
                src_symbol_id,
                dst_file_id,
                dst_symbol_id,
                dst_raw,
                kind_str,
                conf_str,
                is_test,
                external,
                line,
            ) = row?;

            edges.push(EdgeRecord {
                id,
                src_file_id,
                src_symbol_id,
                dst_file_id,
                dst_symbol_id,
                dst_raw,
                kind: EdgeKind::parse(&kind_str)?,
                confidence: EdgeConfidence::parse(&conf_str)?,
                is_test,
                external,
                line,
            });
        }
        Ok(edges)
    }

    pub fn record_run(
        &mut self,
        run: &RunRecord,
        checks: &[RunCheckRecord],
        violations: &[RunViolationRecord],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;

        tx.execute(
            "INSERT INTO runs (
                run_id, kind, started_at, finished_at, duration_ms,
                git_head, git_dirty, diff_hash, caller_agent, profile,
                verdict, summary_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(run_id) DO UPDATE SET
                kind = excluded.kind,
                started_at = excluded.started_at,
                finished_at = excluded.finished_at,
                duration_ms = excluded.duration_ms,
                git_head = excluded.git_head,
                git_dirty = excluded.git_dirty,
                diff_hash = excluded.diff_hash,
                caller_agent = excluded.caller_agent,
                profile = excluded.profile,
                verdict = excluded.verdict,
                summary_json = excluded.summary_json",
            params![
                run.run_id,
                run.kind.as_str(),
                run.started_at,
                run.finished_at,
                run.duration_ms,
                run.git_head,
                i64::from(run.git_dirty),
                run.diff_hash,
                run.caller_agent,
                run.profile,
                run.verdict.as_str(),
                run.summary_json,
            ],
        )?;

        tx.execute(
            "DELETE FROM run_checks WHERE run_id = ?1",
            params![run.run_id],
        )?;
        tx.execute(
            "DELETE FROM run_violations WHERE run_id = ?1",
            params![run.run_id],
        )?;

        {
            let mut check_stmt = tx.prepare(
                "INSERT INTO run_checks (
                    run_id, name, kind, status, exit_code, duration_ms,
                    stdout_path, stderr_path, stdout_blake3, stderr_blake3, details_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for check in checks {
                check_stmt.execute(params![
                    run.run_id,
                    check.name,
                    check.kind,
                    check.status,
                    check.exit_code,
                    check.duration_ms,
                    check.stdout_path,
                    check.stderr_path,
                    check.stdout_blake3,
                    check.stderr_blake3,
                    check.details_json,
                ])?;
            }
        }

        {
            let mut viol_stmt = tx.prepare(
                "INSERT INTO run_violations (
                    run_id, rule_id, severity, fingerprint, src_file,
                    src_line, dst_file, status, message
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for v in violations {
                viol_stmt.execute(params![
                    run.run_id,
                    v.rule_id,
                    v.severity,
                    v.fingerprint,
                    v.src_file,
                    v.src_line,
                    v.dst_file,
                    v.status,
                    v.message,
                ])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunRecord>> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT run_id, kind, started_at, finished_at, duration_ms,
                    git_head, git_dirty, diff_hash, caller_agent, profile,
                    verdict, summary_json
             FROM runs
             ORDER BY started_at DESC, run_id DESC
             LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit_i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, String>(11)?,
            ))
        })?;

        let mut runs = Vec::new();
        for row in rows {
            let (
                run_id,
                kind_str,
                started_at,
                finished_at,
                duration_ms,
                git_head,
                git_dirty,
                diff_hash,
                caller_agent,
                profile,
                verdict_str,
                summary_json,
            ) = row?;

            runs.push(RunRecord {
                run_id,
                kind: RunKind::parse(&kind_str)?,
                started_at,
                finished_at,
                duration_ms,
                git_head,
                git_dirty,
                diff_hash,
                caller_agent,
                profile,
                verdict: Verdict::parse(&verdict_str)?,
                summary_json,
            });
        }
        Ok(runs)
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<RunDetail>> {
        let run_row = self
            .conn
            .query_row(
                "SELECT run_id, kind, started_at, finished_at, duration_ms,
                        git_head, git_dirty, diff_hash, caller_agent, profile,
                        verdict, summary_json
                 FROM runs
                 WHERE run_id = ?1",
                params![run_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, i64>(6)? != 0,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            run_id,
            kind_str,
            started_at,
            finished_at,
            duration_ms,
            git_head,
            git_dirty,
            diff_hash,
            caller_agent,
            profile,
            verdict_str,
            summary_json,
        )) = run_row
        else {
            return Ok(None);
        };

        let run = RunRecord {
            run_id: run_id.clone(),
            kind: RunKind::parse(&kind_str)?,
            started_at,
            finished_at,
            duration_ms,
            git_head,
            git_dirty,
            diff_hash,
            caller_agent,
            profile,
            verdict: Verdict::parse(&verdict_str)?,
            summary_json,
        };

        let checks = {
            let mut stmt = self.conn.prepare(
                "SELECT id, run_id, name, kind, status, exit_code, duration_ms,
                        stdout_path, stderr_path, stdout_blake3, stderr_blake3, details_json
                 FROM run_checks
                 WHERE run_id = ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![run_id], |row| {
                Ok(RunCheckRecord {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    name: row.get(2)?,
                    kind: row.get(3)?,
                    status: row.get(4)?,
                    exit_code: row.get(5)?,
                    duration_ms: row.get(6)?,
                    stdout_path: row.get(7)?,
                    stderr_path: row.get(8)?,
                    stdout_blake3: row.get(9)?,
                    stderr_blake3: row.get(10)?,
                    details_json: row.get(11)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let violations = {
            let mut stmt = self.conn.prepare(
                "SELECT id, run_id, rule_id, severity, fingerprint, src_file,
                        src_line, dst_file, status, message
                 FROM run_violations
                 WHERE run_id = ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![run_id], |row| {
                Ok(RunViolationRecord {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    rule_id: row.get(2)?,
                    severity: row.get(3)?,
                    fingerprint: row.get(4)?,
                    src_file: row.get(5)?,
                    src_line: row.get(6)?,
                    dst_file: row.get(7)?,
                    status: row.get(8)?,
                    message: row.get(9)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        Ok(Some(RunDetail {
            run,
            checks,
            violations,
        }))
    }

    pub fn export_runs_jsonl(&self, writer: &mut dyn Write) -> Result<usize> {
        let run_ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT run_id FROM runs ORDER BY started_at ASC, run_id ASC")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };

        let mut count = 0usize;
        for run_id in run_ids {
            if let Some(detail) = self.get_run(&run_id)? {
                serde_json::to_writer(&mut *writer, &detail)
                    .with_context(|| format!("failed to serialize run '{run_id}' to JSONL"))?;
                writeln!(writer)?;
                count += 1;
            }
        }
        writer.flush()?;
        Ok(count)
    }

    #[cfg(test)]
    fn connection(&self) -> &Connection {
        &self.conn
    }
}

fn upsert_file_metadata_tx(tx: &Transaction<'_>, file: &FileRecord) -> Result<i64> {
    let file_id: i64 = tx.query_row(
        "INSERT INTO files (
            path, language, package_root, module_path, layer_name,
            is_test, blake3, mtime_ns, size_bytes, loc, indexed_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(path) DO UPDATE SET
            language = excluded.language,
            package_root = excluded.package_root,
            module_path = excluded.module_path,
            layer_name = excluded.layer_name,
            is_test = excluded.is_test,
            blake3 = excluded.blake3,
            mtime_ns = excluded.mtime_ns,
            size_bytes = excluded.size_bytes,
            loc = excluded.loc,
            indexed_at = excluded.indexed_at
         RETURNING id",
        params![
            file.path,
            file.language,
            file.package_root,
            file.module_path,
            file.layer_name,
            i64::from(file.is_test),
            file.blake3,
            file.mtime_ns,
            file.size_bytes,
            file.loc,
            file.indexed_at,
        ],
        |row| row.get(0),
    )?;
    Ok(file_id)
}

fn replace_file_symbols_and_edges_tx(
    tx: &Transaction<'_>,
    file_id: i64,
    symbols: &[SymbolInput],
    edges: &[EdgeInput],
) -> Result<()> {
    tx.execute("DELETE FROM symbols WHERE file_id = ?1", params![file_id])?;
    tx.execute("DELETE FROM edges WHERE src_file_id = ?1", params![file_id])?;

    {
        let mut sym_stmt = tx.prepare(
            "INSERT INTO symbols (
                file_id, name, qualified_name, kind, visibility,
                is_test, start_line, end_line
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for sym in symbols {
            sym_stmt.execute(params![
                file_id,
                sym.name,
                sym.qualified_name,
                sym.kind,
                sym.visibility,
                i64::from(sym.is_test),
                sym.start_line,
                sym.end_line,
            ])?;
        }
    }

    {
        let mut lookup_dst = tx.prepare("SELECT id FROM files WHERE path = ?1")?;
        let mut edge_stmt = tx.prepare(
            "INSERT INTO edges (
                src_file_id, src_symbol_id, dst_file_id, dst_symbol_id,
                dst_raw, kind, confidence, is_test, external, line
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for edge in edges {
            let resolved_dst_file_id = match edge.dst_file_id {
                Some(id) => Some(id),
                None => match edge.dst_file_path.as_deref() {
                    Some(dst_path) => lookup_dst
                        .query_row(params![dst_path], |row| row.get::<_, i64>(0))
                        .optional()?,
                    None => None,
                },
            };

            edge_stmt.execute(params![
                file_id,
                edge.src_symbol_id,
                resolved_dst_file_id,
                edge.dst_symbol_id,
                edge.dst_raw,
                edge.kind.as_str(),
                edge.confidence.as_str(),
                i64::from(edge.is_test),
                i64::from(edge.external),
                edge.line,
            ])?;
        }
    }

    Ok(())
}

/// Advisory exclusive lock on `.fascia/index.lock` using OS-level `flock` via `fs2`.
/// Automatically released when dropped.
pub struct IndexLock {
    file: File,
}

impl IndexLock {
    pub fn acquire(repo_root: &Path) -> Result<Self> {
        let fascia_dir = ensure_fascia_dir(repo_root)?;
        let lock_path = fascia_dir.join("index.lock");

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;

        file.lock_exclusive()
            .with_context(|| format!("failed to acquire exclusive lock on {}", lock_path.display()))?;

        Ok(Self { file })
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Writes an artifact stream under `.fascia/artifacts/<run_id>/<check_name>.<stream>.log`
/// and returns its repo-relative path, BLAKE3 hex digest, and byte length.
pub fn write_artifact(
    repo_root: &Path,
    run_id: &str,
    check_name: &str,
    stream: &str,
    bytes: &[u8],
) -> Result<ArtifactReceipt> {
    validate_path_segment("run_id", run_id)?;
    validate_path_segment("check_name", check_name)?;
    validate_path_segment("stream", stream)?;

    let fascia_dir = ensure_fascia_dir(repo_root)?;
    let run_dir = fascia_dir.join("artifacts").join(run_id);
    std::fs::create_dir_all(&run_dir)
        .with_context(|| format!("failed to create artifact directory {}", run_dir.display()))?;

    let file_name = format!("{check_name}.{stream}.log");
    let full_path = run_dir.join(&file_name);
    std::fs::write(&full_path, bytes)
        .with_context(|| format!("failed to write artifact {}", full_path.display()))?;

    let digest = blake3::hash(bytes).to_hex().to_string();
    let rel_path = format!(".fascia/artifacts/{run_id}/{file_name}");

    Ok(ArtifactReceipt {
        path: rel_path,
        blake3: digest,
        byte_len: bytes.len() as u64,
    })
}

/// Prunes oldest run directories under `.fascia/artifacts/`, keeping the newest `retain_runs`.
/// Orders directories deterministically by `(modified_time, directory_name)` so ties within
/// the same OS timestamp granularity resolve deterministically.
pub fn prune_artifacts(repo_root: &Path, retain_runs: usize) -> Result<usize> {
    let artifacts_root = repo_root.join(".fascia").join("artifacts");
    if !artifacts_root.exists() {
        return Ok(0);
    }

    let mut run_dirs: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&artifacts_root)
        .with_context(|| format!("failed to read {}", artifacts_root.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let mtime = std::fs::symlink_metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            run_dirs.push((mtime, name, path));
        }
    }

    if run_dirs.len() <= retain_runs {
        return Ok(0);
    }

    run_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let to_remove = run_dirs.len() - retain_runs;
    for (_, _, path) in run_dirs.into_iter().take(to_remove) {
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("failed to prune artifact directory {}", path.display()))?;
    }

    Ok(to_remove)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use tempfile::tempdir;

    fn sample_file(path: &str) -> FileRecord {
        FileRecord {
            id: 0,
            path: path.to_string(),
            language: "rust".to_string(),
            package_root: String::new(),
            module_path: path.replace('/', "::"),
            layer_name: Some("domain".to_string()),
            is_test: false,
            blake3: blake3::hash(path.as_bytes()).to_hex().to_string(),
            mtime_ns: 1_700_000_000_000_000_000,
            size_bytes: 128,
            loc: 10,
            indexed_at: "2027-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn test_open_read_only_does_not_create_fascia_dir() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open_read_only(dir.path()).expect("open_read_only should not error");
        assert!(db.is_none(), "expected Ok(None) when state.db is absent");
        assert!(
            !dir.path().join(".fascia").exists(),
            "open_read_only must NEVER create .fascia directory"
        );
    }

    #[test]
    fn test_wal_mode_and_schema_tables_exist() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open_read_write(dir.path()).expect("open_read_write should succeed");

        let mode: String = db
            .connection()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("query journal_mode");
        assert_eq!(mode.to_lowercase(), "wal");

        let gitignore_path = dir.path().join(".fascia").join(".gitignore");
        assert!(gitignore_path.exists(), ".fascia/.gitignore must exist");

        let mut stmt = db
            .connection()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .expect("prepare sqlite_master query");
        let tables: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query tables")
            .collect::<std::result::Result<HashSet<_>, _>>()
            .expect("collect table names");

        for expected in [
            "files",
            "symbols",
            "edges",
            "runs",
            "run_checks",
            "run_violations",
        ] {
            assert!(
                tables.contains(expected),
                "expected table '{expected}' in schema, got: {tables:?}"
            );
        }
    }

    #[test]
    fn test_record_run_and_export_jsonl() {
        let dir = tempdir().expect("tempdir");
        let mut db = StateDb::open_read_write(dir.path()).expect("open_read_write");

        let run = RunRecord {
            run_id: "run-20270101-0001".to_string(),
            kind: RunKind::Gate,
            started_at: "2027-01-01T00:00:00Z".to_string(),
            finished_at: "2027-01-01T00:00:02Z".to_string(),
            duration_ms: 2000,
            git_head: Some("deadbeef".to_string()),
            git_dirty: false,
            diff_hash: Some("abc123".to_string()),
            caller_agent: Some("test-agent".to_string()),
            profile: Some("quick".to_string()),
            verdict: Verdict::Fail,
            summary_json: r#"{"violations":1}"#.to_string(),
        };

        let checks = vec![
            RunCheckRecord {
                id: 0,
                run_id: run.run_id.clone(),
                name: "cargo_test".to_string(),
                kind: "command".to_string(),
                status: "pass".to_string(),
                exit_code: Some(0),
                duration_ms: 1200,
                stdout_path: Some(
                    ".fascia/artifacts/run-20270101-0001/cargo_test.stdout.log".to_string(),
                ),
                stderr_path: None,
                stdout_blake3: Some("0000".to_string()),
                stderr_blake3: None,
                details_json: "{}".to_string(),
            },
            RunCheckRecord {
                id: 0,
                run_id: run.run_id.clone(),
                name: "arch_check".to_string(),
                kind: "arch".to_string(),
                status: "fail".to_string(),
                exit_code: Some(1),
                duration_ms: 50,
                stdout_path: None,
                stderr_path: None,
                stdout_blake3: None,
                stderr_blake3: None,
                details_json: r#"{"new_violations":1}"#.to_string(),
            },
        ];

        let violations = vec![RunViolationRecord {
            id: 0,
            run_id: run.run_id.clone(),
            rule_id: "ARCH-001".to_string(),
            severity: "error".to_string(),
            fingerprint: "fp-001".to_string(),
            src_file: "src/index/mod.rs".to_string(),
            src_line: 12,
            dst_file: Some("src/cli/mod.rs".to_string()),
            status: "new".to_string(),
            message: "domain must not depend on presentation".to_string(),
        }];

        db.record_run(&run, &checks, &violations)
            .expect("record_run should succeed");

        let runs = db.list_runs(10).expect("list_runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run_id, run.run_id);
        assert_eq!(runs[0].verdict, Verdict::Fail);

        let detail = db
            .get_run(&run.run_id)
            .expect("get_run")
            .expect("run should exist");
        assert_eq!(detail.run.run_id, run.run_id);
        assert_eq!(detail.checks.len(), 2);
        assert_eq!(detail.violations.len(), 1);
        assert_eq!(detail.violations[0].rule_id, "ARCH-001");

        let mut buf: Vec<u8> = Vec::new();
        let exported = db
            .export_runs_jsonl(&mut buf)
            .expect("export_runs_jsonl should succeed");
        assert_eq!(exported, 1);

        let output = String::from_utf8(buf).expect("valid utf8 jsonl");
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1);
        let parsed: RunDetail = serde_json::from_str(lines[0]).expect("valid RunDetail JSON");
        assert_eq!(parsed.run.run_id, run.run_id);
        assert_eq!(parsed.checks.len(), 2);
        assert_eq!(parsed.violations.len(), 1);
    }

    #[test]
    fn test_artifact_digest_and_pruning() {
        let dir = tempdir().expect("tempdir");

        for i in 1..=4 {
            let run_id = format!("run-000{i}");
            let payload = format!("stdout payload for {run_id}\n");
            let receipt = write_artifact(
                dir.path(),
                &run_id,
                "cargo_test",
                "stdout",
                payload.as_bytes(),
            )
            .expect("write_artifact");

            let expected_hash = blake3::hash(payload.as_bytes()).to_hex().to_string();
            assert_eq!(receipt.blake3, expected_hash);
            assert_eq!(receipt.byte_len, payload.len() as u64);

            let full_path = dir.path().join(&receipt.path);
            assert!(full_path.exists(), "artifact file must exist on disk");
            assert_eq!(
                std::fs::read(&full_path).expect("read artifact"),
                payload.as_bytes()
            );
        }

        let removed = prune_artifacts(dir.path(), 2).expect("prune_artifacts");
        assert_eq!(removed, 2);

        let artifacts_root = dir.path().join(".fascia").join("artifacts");
        assert!(!artifacts_root.join("run-0001").exists());
        assert!(!artifacts_root.join("run-0002").exists());
        assert!(artifacts_root.join("run-0003").exists());
        assert!(artifacts_root.join("run-0004").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_prune_artifacts_does_not_follow_symlinks() {
        let dir = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside tempdir");
        let sentinel = outside.path().join("do_not_delete.txt");
        std::fs::write(&sentinel, b"precious").expect("write sentinel");

        for i in 1..=3 {
            let run_id = format!("run-000{i}");
            write_artifact(dir.path(), &run_id, "check", "stdout", b"ok").expect("write_artifact");
        }

        let artifacts_root = dir.path().join(".fascia").join("artifacts");
        let link_path = artifacts_root.join("0000-escape-link");
        std::os::unix::fs::symlink(outside.path(), &link_path).expect("create symlink");

        let removed = prune_artifacts(dir.path(), 1).expect("prune_artifacts should ignore symlinks");
        assert_eq!(removed, 2);
        assert!(
            sentinel.exists(),
            "prune_artifacts must NEVER follow symlinks or delete their target"
        );
        assert!(
            std::fs::symlink_metadata(&link_path).is_ok(),
            "symlink entry should remain untouched rather than being followed"
        );
        assert!(!artifacts_root.join("run-0001").exists());
        assert!(!artifacts_root.join("run-0002").exists());
        assert!(artifacts_root.join("run-0003").exists());
    }

    #[test]
    fn test_concurrent_wal_readers_during_locked_write() {
        let dir = tempdir().expect("tempdir");
        // Initialize DB so WAL mode & tables exist before concurrent readers start.
        {
            let _db = StateDb::open_read_write(dir.path()).expect("init db");
        }

        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let root = dir.path().to_path_buf();
            let done_flag = Arc::clone(&done);
            readers.push(thread::spawn(move || {
                let db = StateDb::open_read_only(&root)
                    .expect("open_read_only")
                    .expect("state.db must exist");
                let mut iterations = 0usize;
                while !done_flag.load(Ordering::Relaxed) || iterations < 5 {
                    let _files = db.list_files().expect("reader must not hit SQLITE_BUSY");
                    iterations += 1;
                }
            }));
        }

        let _lock = IndexLock::acquire(dir.path()).expect("acquire IndexLock");
        let mut writer = StateDb::open_read_write(dir.path()).expect("writer open");
        for i in 0..100 {
            let file = sample_file(&format!("src/mod_{i}.rs"));
            let sym = SymbolInput {
                name: format!("fn_{i}"),
                qualified_name: format!("crate::mod_{i}::fn_{i}"),
                kind: "function".to_string(),
                visibility: "pub".to_string(),
                is_test: false,
                start_line: 1,
                end_line: 5,
            };
            let edge = EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: None,
                dst_symbol_id: None,
                dst_raw: "std::fmt".to_string(),
                kind: EdgeKind::Import,
                confidence: EdgeConfidence::Exact,
                is_test: false,
                external: true,
                line: 1,
            };
            writer
                .upsert_file(&file, &[sym], &[edge])
                .expect("writer upsert_file");
        }
        done.store(true, Ordering::Relaxed);

        for handle in readers {
            handle.join().expect("reader thread should succeed");
        }

        assert_eq!(writer.list_files().expect("list_files").len(), 100);
    }

    #[test]
    fn test_two_pass_edge_resolution_and_cascade_delete() {
        let dir = tempdir().expect("tempdir");
        let mut db = StateDb::open_read_write(dir.path()).expect("open_read_write");

        let file_a = sample_file("src/a.rs");
        let file_b = sample_file("src/b.rs");

        // Pass 1: register file metadata
        let id_a = db.upsert_file_metadata(&file_a).expect("upsert a");
        let id_b = db.upsert_file_metadata(&file_b).expect("upsert b");

        // Pass 2: insert symbols & resolve dst_file_path -> dst_file_id
        db.replace_file_symbols_and_edges(
            id_a,
            &[SymbolInput {
                name: "run".to_string(),
                qualified_name: "crate::a::run".to_string(),
                kind: "function".to_string(),
                visibility: "pub".to_string(),
                is_test: false,
                start_line: 1,
                end_line: 8,
            }],
            &[EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: Some("src/b.rs".to_string()),
                dst_symbol_id: None,
                dst_raw: "crate::b".to_string(),
                kind: EdgeKind::Import,
                confidence: EdgeConfidence::Exact,
                is_test: false,
                external: false,
                line: 1,
            }],
        )
        .expect("replace symbols and edges");

        let edges = db.list_edges().expect("list_edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].src_file_id, id_a);
        assert_eq!(edges[0].dst_file_id, Some(id_b));

        // Re-upserting file_b preserves id_b and keeps incoming dst_file_id intact.
        let id_b_again = db.upsert_file_metadata(&file_b).expect("re-upsert b");
        assert_eq!(id_b_again, id_b);
        assert_eq!(db.list_edges().expect("edges")[0].dst_file_id, Some(id_b));

        // Deleting file_a cascades to its symbols and outgoing edges.
        let mut keep = HashSet::new();
        keep.insert("src/b.rs".to_string());
        let deleted = db.delete_files_not_in(&keep).expect("delete_files_not_in");
        assert_eq!(deleted, 1);
        assert_eq!(db.list_files().expect("files").len(), 1);
        assert!(db.list_symbols().expect("symbols").is_empty());
        assert!(db.list_edges().expect("edges").is_empty());
    }
}
