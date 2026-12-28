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

/// Top-level directory of the checkout containing `path`: in a linked worktree,
/// that worktree, not the repository it belongs to (see [`main_root`]).
pub fn repo_root(path: &Path) -> Result<PathBuf> {
    git(path, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The main worktree of the repository containing `path`, which outlives any
/// linked worktree `path` may be in.
pub fn main_root(path: &Path) -> Result<PathBuf> {
    // Git always lists the main worktree first.
    let list = git(path, &["worktree", "list", "--porcelain"])?;
    list.lines()
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .ok_or_else(|| Error::Git(format!("no main worktree for {}", path.display())))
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

/// A worktree's changes at a glance, for the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// Files with uncommitted changes, untracked ones included (what `git
    /// status` lists).
    pub uncommitted: usize,
    /// Commits ahead of and behind the branch's upstream; `None` without one.
    pub upstream: Option<(u64, u64)>,
    /// Everything since the worker started, committed or not; only filled
    /// by [`changes`] with a base.
    pub since_base: Option<SinceBase>,
}

/// Committed and uncommitted work since a worker's base commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SinceBase {
    /// Tracked files changed (`git diff --shortstat <base>`).
    pub files: u64,
    pub added: u64,
    pub removed: u64,
    /// Commits on top of the base.
    pub commits: u64,
}

/// What `git status` says about `dir` (one cheap command), plus, given
/// `base`, the size of everything since it (two more). Never takes git's
/// optional locks, so it can't get in the way of an agent's own git calls.
pub fn changes(dir: &Path, base: Option<&str>) -> Result<Changes> {
    let status = git(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ],
    )?;
    let mut changes = Changes::default();
    for line in status.lines() {
        if let Some(ab) = line.strip_prefix("# branch.ab ") {
            let mut counts = ab
                .split(' ')
                .map(|n| n.trim_start_matches(['+', '-']).parse().unwrap_or(0));
            changes.upstream = Some((counts.next().unwrap_or(0), counts.next().unwrap_or(0)));
        } else if !line.starts_with('#') && !line.starts_with('!') && !line.is_empty() {
            changes.uncommitted += 1;
        }
    }
    if let Some(base) = base {
        let stat = git(dir, &["--no-optional-locks", "diff", "--shortstat", base])?;
        let commits = git(dir, &["rev-list", "--count", &format!("{base}..HEAD")])?;
        let mut since = parse_shortstat(&stat);
        since.commits = commits.trim().parse().unwrap_or(0);
        changes.since_base = Some(since);
    }
    Ok(changes)
}

/// ` 3 files changed, 10 insertions(+), 2 deletions(-)` (empty: no changes).
fn parse_shortstat(text: &str) -> SinceBase {
    let mut since = SinceBase::default();
    for part in text.split(',') {
        let mut words = part.split_whitespace();
        let (Some(n), Some(what)) = (words.next(), words.next()) else {
            continue;
        };
        let n = n.parse().unwrap_or(0);
        match what {
            w if w.starts_with("file") => since.files = n,
            w if w.starts_with("insertion") => since.added = n,
            w if w.starts_with("deletion") => since.removed = n,
            _ => {}
        }
    }
    since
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

    #[test]
    fn changes_count_uncommitted_files_and_work_since_base() {
        let repo = temp_repo();
        let dir = repo.path();
        let base = resolve(dir, "HEAD").unwrap();
        assert_eq!(changes(dir, None).unwrap(), Changes::default());

        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        git(dir, &["commit", "-q", "-am", "more"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        let got = changes(dir, Some(&base)).unwrap();
        assert_eq!(got.uncommitted, 2, "a modified file and an untracked one");
        assert_eq!(got.upstream, None);
        // Committed +2, then uncommitted -2: no net change to tracked files.
        assert_eq!(
            got.since_base,
            Some(SinceBase {
                files: 0,
                added: 0,
                removed: 0,
                commits: 1
            })
        );

        std::fs::write(dir.join("a.txt"), "uno\n").unwrap();
        let since = changes(dir, Some(&base)).unwrap().since_base.unwrap();
        assert_eq!((since.files, since.added, since.removed), (1, 1, 1));
    }

    #[test]
    fn shortstat_parses_singular_and_missing_parts() {
        let s = parse_shortstat(" 1 file changed, 1 insertion(+)");
        assert_eq!((s.files, s.added, s.removed), (1, 1, 0));
        assert_eq!(parse_shortstat(""), SinceBase::default());
    }

    #[test]
    fn changes_report_commits_ahead_of_upstream() {
        let origin = temp_repo();
        let clone = tempfile::tempdir().unwrap();
        let dir = clone.path().join("c");
        git(origin.path(), &["clone", "-q", ".", &dir.to_string_lossy()]).unwrap();
        git(&dir, &["config", "user.email", "t@example.com"]).unwrap();
        git(&dir, &["config", "user.name", "t"]).unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        git(&dir, &["add", "."]).unwrap();
        git(&dir, &["commit", "-q", "-m", "b"]).unwrap();
        assert_eq!(changes(&dir, None).unwrap().upstream, Some((1, 0)));
    }
}
