use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::resolve_repo_root;

/// Resolves and guards a target repository path for MCP tool execution.
///
/// Security invariants (Review Focus #4):
/// 1. Every configured `allowed_root` is canonicalized via `std::fs::canonicalize`.
/// 2. The candidate path is canonicalized BEFORE checking containment (blocking `..`
///    traversals and symlinks pointing outside `allowed_roots`).
/// 3. Git repository root discovery runs on the canonicalized target, and the resulting
///    repository root is canonicalized and re-checked against `allowed_roots` (blocking
///    escape via an ancestor `.git` directory above `allowed_roots`).
/// 4. When `require_git_repo == true`, non-git directories are rejected before any
///    `.fascia/` directory or file is created.
pub fn resolve_guarded_repo(
    requested: Option<&str>,
    default_repo: Option<&Path>,
    allowed_roots: &[PathBuf],
    require_git_repo: bool,
) -> Result<PathBuf> {
    let canonical_roots: Vec<PathBuf> = allowed_roots
        .iter()
        .map(|root| {
            std::fs::canonicalize(root).with_context(|| {
                format!(
                    "configured allowed_root does not exist or cannot be resolved: {}",
                    root.display()
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let candidate = match requested {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("repository path parameter 'repo' must not be empty");
            }
            let req_path = Path::new(trimmed);
            if req_path.is_absolute() {
                req_path.to_path_buf()
            } else if let Some(base) = default_repo {
                base.join(req_path)
            } else if canonical_roots.len() == 1 {
                canonical_roots[0].join(req_path)
            } else {
                std::env::current_dir()
                    .context("failed to determine current working directory")?
                    .join(req_path)
            }
        }
        None => match default_repo {
            Some(base) => base.to_path_buf(),
            None => {
                std::env::current_dir().context("failed to determine current working directory")?
            }
        },
    };

    let canonical_target = std::fs::canonicalize(&candidate).with_context(|| {
        format!(
            "repository path '{}' does not exist or cannot be resolved",
            candidate.display()
        )
    })?;

    enforce_within_allowed_roots(&canonical_target, &canonical_roots)?;

    let repo_root = resolve_repo_root(Some(&canonical_target))?;
    let canonical_repo_root = std::fs::canonicalize(&repo_root.root).with_context(|| {
        format!(
            "resolved repository root '{}' cannot be canonicalized",
            repo_root.root.display()
        )
    })?;

    enforce_within_allowed_roots(&canonical_repo_root, &canonical_roots)?;

    if require_git_repo && !repo_root.is_git_repo {
        bail!(
            "access denied: '{}' is not a git repository (mutating MCP tools require a git repository)",
            canonical_repo_root.display()
        );
    }

    Ok(canonical_repo_root)
}

fn enforce_within_allowed_roots(path: &Path, canonical_roots: &[PathBuf]) -> Result<()> {
    if canonical_roots.is_empty() {
        return Ok(());
    }
    if canonical_roots.iter().any(|root| path.starts_with(root)) {
        return Ok(());
    }
    bail!(
        "access denied: repository path '{}' is outside configured allowed_roots",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_allows_git_repo_and_subdir_within_allowed_root() {
        let sandbox = tempdir().expect("tempdir");
        let repo = sandbox.path().join("my_repo");
        let sub = repo.join("src/nested");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();

        let allowed = vec![sandbox.path().to_path_buf()];
        let resolved =
            resolve_guarded_repo(Some(sub.to_str().unwrap()), None, &allowed, true).unwrap();
        assert_eq!(resolved, fs::canonicalize(&repo).unwrap());
    }

    #[test]
    fn test_blocks_dotdot_and_prefix_sibling_escapes() {
        let parent = tempdir().expect("tempdir");
        let allowed_root = parent.path().join("workspace");
        let sibling_prefix = parent.path().join("workspace_evil");
        fs::create_dir_all(&allowed_root).unwrap();
        fs::create_dir_all(sibling_prefix.join(".git")).unwrap();

        let allowed = vec![allowed_root.clone()];

        // Relative `..` traversal
        let err1 = resolve_guarded_repo(
            Some("../workspace_evil"),
            Some(&allowed_root),
            &allowed,
            false,
        )
        .expect_err("must reject '..' escape");
        assert!(err1.to_string().contains("outside configured allowed_roots"));

        // Sibling directory sharing string prefix ("workspace_evil" starts with string "workspace")
        let err2 = resolve_guarded_repo(
            Some(sibling_prefix.to_str().unwrap()),
            None,
            &allowed,
            false,
        )
        .expect_err("must reject prefix-colliding sibling");
        assert!(err2.to_string().contains("outside configured allowed_roots"));
    }

    #[cfg(unix)]
    #[test]
    fn test_blocks_symlink_escape_pointing_outside_allowed_root() {
        let parent = tempdir().expect("tempdir");
        let allowed_root = parent.path().join("allowed");
        let outside = parent.path().join("outside");
        fs::create_dir_all(&allowed_root).unwrap();
        fs::create_dir_all(outside.join(".git")).unwrap();

        let link = allowed_root.join("escape_link");
        std::os::unix::fs::symlink(&outside, &link).expect("create symlink");

        let allowed = vec![allowed_root];
        let err = resolve_guarded_repo(Some(link.to_str().unwrap()), None, &allowed, true)
            .expect_err("must reject symlink escape");
        assert!(err.to_string().contains("outside configured allowed_roots"));
    }

    #[test]
    fn test_blocks_ancestor_git_root_above_allowed_root() {
        let outer = tempdir().expect("tempdir");
        fs::create_dir_all(outer.path().join(".git")).unwrap();
        let allowed_sub = outer.path().join("allowed_sub");
        let nested = allowed_sub.join("pkg");
        fs::create_dir_all(&nested).unwrap();

        let allowed = vec![allowed_sub];
        let err = resolve_guarded_repo(Some(nested.to_str().unwrap()), None, &allowed, false)
            .expect_err("must reject ancestor .git outside allowed_root");
        assert!(err.to_string().contains("outside configured allowed_roots"));
    }

    #[test]
    fn test_require_git_repo_rejects_plain_dir_but_readonly_allows() {
        let sandbox = tempdir().expect("tempdir");
        let plain = sandbox.path().join("plain_dir");
        fs::create_dir_all(&plain).unwrap();

        let allowed = vec![sandbox.path().to_path_buf()];

        // Mutating tool (`require_git_repo = true`) must reject
        let err = resolve_guarded_repo(Some(plain.to_str().unwrap()), None, &allowed, true)
            .expect_err("must reject non-git dir when require_git_repo is true");
        assert!(err.to_string().contains("not a git repository"));

        // Read-only tool (`require_git_repo = false`) succeeds without creating .fascia/
        let ok = resolve_guarded_repo(Some(plain.to_str().unwrap()), None, &allowed, false)
            .expect("read-only tool should allow non-git dir inside allowed_root");
        assert_eq!(ok, fs::canonicalize(&plain).unwrap());
        assert!(!plain.join(".fascia").exists());
    }
}
