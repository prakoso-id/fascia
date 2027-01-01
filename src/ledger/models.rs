use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Import,
    Call,
    Export,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Call => "call",
            Self::Export => "export",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "import" => Ok(Self::Import),
            "call" => Ok(Self::Call),
            "export" => Ok(Self::Export),
            other => bail!("invalid edge kind '{other}'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeConfidence {
    Exact,
    Scoped,
    Heuristic,
}

impl EdgeConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Scoped => "scoped",
            Self::Heuristic => "heuristic",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "exact" => Ok(Self::Exact),
            "scoped" => Ok(Self::Scoped),
            "heuristic" => Ok(Self::Heuristic),
            other => bail!("invalid edge confidence '{other}'"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub language: String,
    pub package_root: String,
    pub module_path: String,
    pub layer_name: Option<String>,
    pub is_test: bool,
    pub blake3: String,
    pub mtime_ns: i64,
    pub size_bytes: i64,
    pub loc: i64,
    pub indexed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolInput {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub visibility: String,
    pub is_test: bool,
    pub start_line: i64,
    pub end_line: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRecord {
    pub id: i64,
    pub file_id: i64,
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub visibility: String,
    pub is_test: bool,
    pub start_line: i64,
    pub end_line: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeInput {
    pub src_symbol_id: Option<i64>,
    pub dst_file_id: Option<i64>,
    pub dst_file_path: Option<String>,
    pub dst_symbol_id: Option<i64>,
    pub dst_raw: String,
    pub kind: EdgeKind,
    pub confidence: EdgeConfidence,
    pub is_test: bool,
    pub external: bool,
    pub line: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeRecord {
    pub id: i64,
    pub src_file_id: i64,
    pub src_symbol_id: Option<i64>,
    pub dst_file_id: Option<i64>,
    pub dst_symbol_id: Option<i64>,
    pub dst_raw: String,
    pub kind: EdgeKind,
    pub confidence: EdgeConfidence,
    pub is_test: bool,
    pub external: bool,
    pub line: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Index,
    Arch,
    Verify,
    Gate,
}

impl RunKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Arch => "arch",
            Self::Verify => "verify",
            Self::Gate => "gate",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "index" => Ok(Self::Index),
            "arch" => Ok(Self::Arch),
            "verify" => Ok(Self::Verify),
            "gate" => Ok(Self::Gate),
            other => bail!("invalid run kind '{other}'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Warn,
    Timeout,
    Error,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Warn => "warn",
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "pass" => Ok(Self::Pass),
            "fail" => Ok(Self::Fail),
            "warn" => Ok(Self::Warn),
            "timeout" => Ok(Self::Timeout),
            "error" => Ok(Self::Error),
            other => bail!("invalid verdict '{other}'"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub kind: RunKind,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    pub git_head: Option<String>,
    pub git_dirty: bool,
    pub diff_hash: Option<String>,
    pub caller_agent: Option<String>,
    pub profile: Option<String>,
    pub verdict: Verdict,
    pub summary_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCheckRecord {
    pub id: i64,
    pub run_id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub stdout_blake3: Option<String>,
    pub stderr_blake3: Option<String>,
    pub details_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunViolationRecord {
    pub id: i64,
    pub run_id: String,
    pub rule_id: String,
    pub severity: String,
    pub fingerprint: String,
    pub src_file: String,
    pub src_line: i64,
    pub dst_file: Option<String>,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: RunRecord,
    pub checks: Vec<RunCheckRecord>,
    pub violations: Vec<RunViolationRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReceipt {
    pub path: String,
    pub blake3: String,
    pub byte_len: u64,
}
