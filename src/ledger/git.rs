use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitState {
    pub head: Option<String>,
    pub dirty: bool,
    pub diff_hash: String,
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute git {:?}", args))
}

fn is_git_work_tree(repo_root: &Path) -> bool {
    match run_git(repo_root, &["rev-parse", "--is-inside-work-tree"]) {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim() == "true"
        }
        _ => false,
    }
}

fn normalize_git_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

/// Parses `git status --porcelain=v1 -uall -z` output into `(xy_status, normalized_path)` pairs.
fn parse_porcelain_z(bytes: &[u8]) -> Vec<(String, String)> {
    let mut tokens = bytes.split(|&b| b == 0).peekable();
    let mut entries = Vec::new();

    while let Some(raw) = tokens.next() {
        if raw.len() < 4 {
            continue;
        }
        let xy = String::from_utf8_lossy(&raw[0..2]).to_string();
        let path_raw = String::from_utf8_lossy(&raw[3..]);
        let path = normalize_git_path(&path_raw);

        // Renames/copies emit an extra NUL-terminated original path token in -z mode.
        let is_rename_or_copy = xy
            .as_bytes()
            .iter()
            .any(|&c| c == b'R' || c == b'C');
        if is_rename_or_copy {
            let _orig = tokens.next();
        }

        if !path.is_empty() {
            entries.push((xy, path));
        }
    }

    entries
}

/// Inspects the git repository state without mutating the work tree or acquiring git locks.
/// Gracefully handles non-git directories, unborn/empty repos (0 commits), and detached HEAD.
pub fn inspect_git_state(repo_root: &Path) -> Result<GitState> {
    if !is_git_work_tree(repo_root) {
        return Ok(GitState {
            head: None,
            dirty: false,
            diff_hash: blake3::hash(b"").to_hex().to_string(),
        });
    }

    let head = {
        let out = run_git(repo_root, &["rev-parse", "--verify", "HEAD"])?;
        if out.status.success() {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if sha.is_empty() { None } else { Some(sha) }
        } else {
            // Unborn repository (0 commits) — return head: None gracefully.
            None
        }
    };

    let status_out = run_git(repo_root, &["status", "--porcelain=v1", "-uall", "-z"])?;
    if !status_out.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&status_out.stderr).trim()
        );
    }

    let entries = parse_porcelain_z(&status_out.stdout);
    let dirty = !entries.is_empty();

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"STATUS\0");
    hasher.update(&status_out.stdout);

    // Staged diff (works on unborn repos too: diffs index against empty tree)
    let cached_out = run_git(repo_root, &["diff", "--cached"])?;
    if cached_out.status.success() {
        hasher.update(b"\0CACHED\0");
        hasher.update(&cached_out.stdout);
    }

    // Unstaged working-tree diff
    let worktree_out = run_git(repo_root, &["diff"])?;
    if worktree_out.status.success() {
        hasher.update(b"\0WORKTREE\0");
        hasher.update(&worktree_out.stdout);
    }

    // Include untracked file contents so edits to untracked files change diff_hash deterministically.
    for (xy, rel_path) in &entries {
        if xy == "??" {
            hasher.update(b"\0UNTRACKED\0");
            hasher.update(rel_path.as_bytes());
            hasher.update(b"\0");
            if let Ok(bytes) = std::fs::read(repo_root.join(rel_path)) {
                hasher.update(&bytes);
            }
        }
    }

    let diff_hash = hasher.finalize().to_hex().to_string();

    Ok(GitState {
        head,
        dirty,
        diff_hash,
    })
}

fn validate_git_ref(base: &str) -> Result<()> {
    if base.trim().is_empty()
        || base.starts_with('-')
        || base.trim_start().starts_with('-')
        || base.contains(['\0', '\n', '\r'])
    {
        bail!(
            "invalid git ref '{}': must be non-empty, not start with '-', and not contain NUL or newline characters",
            base
        );
    }
    Ok(())
}

/// Returns a sorted, deduplicated list of repo-relative paths changed in the working tree/index
/// (when `base_ref` is `None`) or since `base_ref` (when `base_ref` is `Some`).
/// Gracefully handles unborn/empty repos and non-git directories.
pub fn changed_files_since(repo_root: &Path, base_ref: Option<&str>) -> Result<Vec<String>> {
    if let Some(base) = base_ref {
        validate_git_ref(base)?;
    }

    if !is_git_work_tree(repo_root) {
        return Ok(Vec::new());
    }

    let mut changed = BTreeSet::new();

    if let Some(base) = base_ref {
        let diff_out = run_git(repo_root, &["diff", "--name-only", "-z", base, "--"])?;
        if !diff_out.status.success() {
            bail!(
                "git diff --name-only {} failed: {}",
                base,
                String::from_utf8_lossy(&diff_out.stderr).trim()
            );
        }
        for raw in diff_out.stdout.split(|&b| b == 0) {
            if raw.is_empty() {
                continue;
            }
            let path = normalize_git_path(&String::from_utf8_lossy(raw));
            if !path.is_empty() {
                changed.insert(path);
            }
        }

        // Also include untracked files so newly created files are not missed.
        let untracked_out = run_git(repo_root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
        if untracked_out.status.success() {
            for raw in untracked_out.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let path = normalize_git_path(&String::from_utf8_lossy(raw));
                if !path.is_empty() {
                    changed.insert(path);
                }
            }
        }
    } else {
        let status_out = run_git(repo_root, &["status", "--porcelain=v1", "-uall", "-z"])?;
        if !status_out.status.success() {
            bail!(
                "git status failed: {}",
                String::from_utf8_lossy(&status_out.stderr).trim()
            );
        }
        for (_xy, path) in parse_porcelain_z(&status_out.stdout) {
            changed.insert(path);
        }
    }

    Ok(changed.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    fn run_git_test(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_repo(root: &Path) {
        run_git_test(root, &["init"]);
        run_git_test(root, &["config", "user.email", "test@fascia.local"]);
        run_git_test(root, &["config", "user.name", "Fascia Test"]);
    }

    #[test]
    fn test_review_focus_unborn_git_repo_graceful() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        init_git_repo(root);

        // Unborn repo with 0 commits and no files
        let empty_state = inspect_git_state(root).expect("unborn empty repo should not fail");
        assert_eq!(empty_state.head, None);
        assert!(!empty_state.dirty);
        assert!(!empty_state.diff_hash.is_empty());

        let empty_changed = changed_files_since(root, None).expect("changed_files_since on empty");
        assert!(empty_changed.is_empty());

        // Add one staged file and one untracked file
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/staged.rs"), "pub fn staged() {}\n").unwrap();
        run_git_test(root, &["add", "src/staged.rs"]);
        fs::write(root.join("src/untracked.rs"), "pub fn untracked() {}\n").unwrap();

        let dirty_state = inspect_git_state(root).expect("unborn dirty repo should not fail");
        assert_eq!(dirty_state.head, None);
        assert!(dirty_state.dirty);
        assert_ne!(dirty_state.diff_hash, empty_state.diff_hash);

        let changed =
            changed_files_since(root, None).expect("changed_files_since on unborn dirty repo");
        assert_eq!(
            changed,
            vec!["src/staged.rs".to_string(), "src/untracked.rs".to_string()]
        );
    }

    #[test]
    fn test_detached_head_and_base_ref_diff() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        init_git_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        run_git_test(root, &["add", "src/a.rs"]);
        run_git_test(root, &["commit", "-m", "initial"]);

        let initial_state = inspect_git_state(root).expect("inspect after initial commit");
        let initial_head = initial_state.head.clone().expect("HEAD should exist");
        assert!(!initial_state.dirty);

        // Detach HEAD explicitly
        run_git_test(root, &["checkout", "--detach", "HEAD"]);
        let detached = inspect_git_state(root).expect("inspect detached HEAD");
        assert_eq!(detached.head.as_deref(), Some(initial_head.as_str()));
        assert!(!detached.dirty);

        // Modify tracked file and add second commit, then diff against initial_head
        fs::write(root.join("src/a.rs"), "pub fn a() { let _ = 1; }\n").unwrap();
        fs::write(root.join("src/b.rs"), "pub fn b() {}\n").unwrap();
        run_git_test(root, &["add", "src/a.rs", "src/b.rs"]);
        run_git_test(root, &["commit", "-m", "second"]);

        let since_base = changed_files_since(root, Some(&initial_head))
            .expect("changed_files_since base_ref");
        assert_eq!(
            since_base,
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
    }

    #[test]
    fn test_non_git_directory_graceful() {
        let dir = tempdir().expect("tempdir");
        let state = inspect_git_state(dir.path()).expect("non-git dir should not crash");
        assert_eq!(state.head, None);
        assert!(!state.dirty);
        assert!(!state.diff_hash.is_empty());

        let changed = changed_files_since(dir.path(), None).expect("non-git changed_files_since");
        assert!(changed.is_empty());
    }

    #[test]
    fn test_changed_files_since_rejects_git_argument_injection() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        init_git_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        run_git_test(root, &["add", "src/a.rs"]);
        run_git_test(root, &["commit", "-m", "initial"]);

        let sentinel = Path::new("/tmp/fascia-should-not-exist");
        let _ = fs::remove_file(sentinel);

        let err = changed_files_since(root, Some("--output=/tmp/fascia-should-not-exist"))
            .expect_err("option-like base_ref must be rejected");
        assert!(
            err.to_string().contains("invalid git ref"),
            "unexpected error: {err}"
        );
        assert!(
            !sentinel.exists(),
            "rejected base_ref must NEVER allow git to create files"
        );

        for bad in ["", "   ", "-p", " -p", "HEAD\n--stat", "HEAD\r", "HEAD\0"] {
            assert!(
                changed_files_since(root, Some(bad)).is_err(),
                "expected invalid base_ref {:?} to be rejected",
                bad
            );
        }
    }
}
