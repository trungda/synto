//! Git worktree management, by running the `git` command.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Error, Result};

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| Error::Git(format!("run git: {err}")))?;
    if !output.status.success() {
        return Err(Error::Git(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

/// Top-level directory of the repository containing `path`.
pub fn repo_root(path: &Path) -> Result<PathBuf> {
    git(path, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// Branch checked out in `dir`, or `None` on a detached HEAD.
pub fn current_branch(dir: &Path) -> Result<Option<String>> {
    let branch = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok((branch != "HEAD").then_some(branch))
}

/// Commit id `rev` resolves to in `repo`.
pub fn resolve(repo: &Path, rev: &str) -> Result<String> {
    git(
        repo,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )
}

/// Creates `path` as a new worktree of `repo` on new branch `branch`, starting
/// at commit `base`.
pub fn add(repo: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    let path = path.to_string_lossy();
    git(repo, &["worktree", "add", "-b", branch, &path, base]).map(drop)
}

/// Adds `pattern` to the repository's local `info/exclude` (shared by all its
/// worktrees, never committed) unless it is already listed.
pub fn exclude(dir: &Path, pattern: &str) -> Result<()> {
    let path = PathBuf::from(git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    )?);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == pattern) {
        return Ok(());
    }
    let io = |err: std::io::Error| Error::Git(format!("update {}: {err}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let mut contents = existing;
    if !contents.is_empty() && !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str(pattern);
    contents.push('\n');
    std::fs::write(&path, contents).map_err(io)
}

pub fn remove(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let path = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    git(repo, &args).map(drop)
}

pub fn delete_branch(repo: &Path, branch: &str, force: bool) -> Result<()> {
    git(repo, &["branch", if force { "-D" } else { "-d" }, branch]).map(drop)
}

/// Everything changed in `dir` since `base`: status, then the full diff of
/// committed and uncommitted work.
pub fn diff(dir: &Path, base: &str) -> Result<String> {
    let status = git(dir, &["status", "--short"])?;
    let stat = git(dir, &["diff", "--stat", base])?;
    let diff = git(dir, &["diff", base])?;
    let mut out = String::new();
    if !status.is_empty() {
        out.push_str("# git status --short\n");
        out.push_str(&status);
        out.push_str("\n\n");
    }
    if diff.is_empty() {
        out.push_str(&format!("No changes since {base}.\n"));
        return Ok(out);
    }
    out.push_str(&stat);
    out.push_str("\n\n");
    out.push_str(&diff);
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A temp repository with one commit.
    pub(crate) fn temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| git(dir.path(), args).unwrap();
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn add_diff_remove() {
        let repo = temp_repo();
        let root = repo_root(repo.path()).unwrap();
        let base = resolve(&root, "HEAD").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let wt = scratch.path().join("wt");

        add(&root, &wt, "synto/t", &base).unwrap();
        assert!(diff(&wt, &base).unwrap().contains("No changes"));

        std::fs::write(wt.join("a.txt"), "two\n").unwrap();
        let out = diff(&wt, &base).unwrap();
        assert!(out.contains("-one") && out.contains("+two"), "{out}");

        assert!(
            remove(&root, &wt, false).is_err(),
            "dirty worktree needs force"
        );
        remove(&root, &wt, true).unwrap();
        delete_branch(&root, "synto/t", true).unwrap();
        assert!(!wt.exists());
    }
}
