//! Pull requests an agent opened or pushed a branch for: spotting them in tool
//! output, and asking `gh` for their state.
//!
//! Only `gh` talks to the network, and callers run it off the dashboard's UI
//! thread.

use std::path::Path;
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;

use crate::{Error, Result};

/// A pull request, identified by its URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrRef {
    pub url: String,
    /// `host/owner/name`, as `gh --repo` takes it.
    pub repo: String,
    pub number: i64,
}

impl PrRef {
    /// Parses `https://host/owner/name/pull/123` (trailing `/files`, `#…`
    /// and the like are dropped from the stored URL).
    pub fn parse(url: &str) -> Option<PrRef> {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        let mut parts = rest.split('/');
        let (host, owner, name) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next()? != "pull" {
            return None;
        }
        let digits: String = parts
            .next()?
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let number = digits.parse().ok()?;
        if host.is_empty() || owner.is_empty() || name.is_empty() {
            return None;
        }
        let repo = format!("{host}/{owner}/{name}");
        Some(PrRef {
            url: format!("https://{repo}/pull/{number}"),
            repo,
            number,
        })
    }
}

/// PR URLs in free text, such as `gh pr create`'s output. GitHub's
/// `…/pull/new/<branch>` push hint is not a PR and is skipped.
pub fn pr_urls(text: &str) -> Vec<PrRef> {
    let mut found: Vec<PrRef> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "<>()[]\"'`".contains(c)) {
        if let Some(start) = word.find("http")
            && let Some(pr) = PrRef::parse(&word[start..])
            && !found.contains(&pr)
        {
            found.push(pr);
        }
    }
    found
}

/// A branch an agent pushed, from `git push` output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Push {
    /// `host/owner/name` from the `To <remote>` line, when it is a GitHub-style
    /// remote.
    pub repo: Option<String>,
    pub branch: String,
}

/// Branches updated by `git push` in `output`: the `-> <branch>` lines that
/// follow a `To <remote>` line. Deletions and rejected pushes are skipped.
pub fn pushes(output: &str) -> Vec<Push> {
    let mut found = Vec::new();
    let mut repo = None;
    for line in output.lines() {
        if let Some(remote) = line.strip_prefix("To ") {
            repo = remote_repo(remote.trim());
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('-') || trimmed.starts_with('!') || line.contains("[rejected]") {
            continue;
        }
        let Some((_, after)) = line.split_once(" -> ") else {
            continue;
        };
        let Some(branch) = after.split_whitespace().next() else {
            continue;
        };
        let push = Push {
            repo: repo.clone(),
            branch: branch.to_owned(),
        };
        if !found.contains(&push) {
            found.push(push);
        }
    }
    found
}

/// `host/owner/name` of a remote URL: `git@host:owner/name.git`,
/// `ssh://git@host/owner/name` or `https://host/owner/name.git`.
fn remote_repo(remote: &str) -> Option<String> {
    let path = if let Some(rest) = remote.split_once("://").map(|(_, rest)| rest) {
        let rest = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
        rest.to_owned()
    } else {
        let (user_host, path) = remote.split_once(':')?;
        let host = user_host
            .rsplit_once('@')
            .map_or(user_host, |(_, host)| host);
        format!("{host}/{path}")
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let parts: Vec<&str> = path.split('/').collect();
    let [host, owner, name] = parts[..] else {
        return None;
    };
    // `host:port` stays part of the host only for ssh:// URLs; drop the port.
    let host = host.split(':').next().unwrap_or(host);
    Some(format!("{host}/{owner}/{name}"))
}

/// What `gh` says about a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrState {
    pub title: String,
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    /// `passing`, `failing`, `pending`, or `None` without checks.
    pub checks: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status_check_rollup: Vec<Value>,
}

/// The PR's title, state and checks, from `gh pr view`.
pub fn fetch_state(pr: &PrRef) -> Result<PrState> {
    let json = gh(
        None,
        &[
            "pr",
            "view",
            &pr.url,
            "--json",
            "url,title,state,statusCheckRollup",
        ],
    )?;
    let view: GhPr = serde_json::from_str(&json)
        .map_err(|err| Error::Invalid(format!("gh pr view {}: {err}", pr.url)))?;
    Ok(PrState {
        title: view.title,
        state: view.state,
        checks: checks_summary(&view.status_check_rollup),
    })
}

/// PRs whose head is `branch`, in `repo` if known, else in the repository of
/// `dir` (`gh` reads its remote).
pub fn find_for_branch(repo: Option<&str>, dir: Option<&Path>, branch: &str) -> Result<Vec<PrRef>> {
    let mut args = vec![
        "pr", "list", "--head", branch, "--state", "all", "--json", "url",
    ];
    if let Some(repo) = repo {
        args.extend(["--repo", repo]);
    }
    let json = gh(dir, &args)?;
    let prs: Vec<GhPr> = serde_json::from_str(&json)
        .map_err(|err| Error::Invalid(format!("gh pr list --head {branch}: {err}")))?;
    Ok(prs.iter().filter_map(|pr| PrRef::parse(&pr.url)).collect())
}

/// Overall result of a PR's checks.
fn checks_summary(rollup: &[Value]) -> Option<String> {
    if rollup.is_empty() {
        return None;
    }
    let mut pending = false;
    for check in rollup {
        // Check runs have `status` + `conclusion`; commit statuses `state`.
        let outcome = check["conclusion"]
            .as_str()
            .filter(|c| !c.is_empty())
            .or_else(|| check["state"].as_str())
            .unwrap_or_default();
        match outcome {
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
            | "STARTUP_FAILURE" => {
                return Some("failing".to_owned());
            }
            "" | "PENDING" | "EXPECTED" | "QUEUED" | "IN_PROGRESS" => pending = true,
            _ => {}
        }
    }
    Some(if pending { "pending" } else { "passing" }.to_owned())
}

fn gh(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("gh");
    cmd.args(args);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let output = cmd
        .output()
        .map_err(|err| Error::Invalid(format!("run gh: {err}")))?;
    if !output.status.success() {
        return Err(Error::Invalid(format!(
            "gh {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_pr_urls_and_skips_push_hints() {
        let pr = PrRef::parse("https://github.rbx.com/Roblox/rdb-kv/pull/3384/files").unwrap();
        assert_eq!(pr.url, "https://github.rbx.com/Roblox/rdb-kv/pull/3384");
        assert_eq!(
            (pr.repo.as_str(), pr.number),
            ("github.rbx.com/Roblox/rdb-kv", 3384)
        );
        assert_eq!(PrRef::parse("https://github.com/o/r/issues/3"), None);

        let output = "remote:      https://github.rbx.com/T/infra/pull/new/tdinh/deploy\n\
                      Created https://github.rbx.com/T/infra/pull/4772.\n\
                      see (https://github.rbx.com/T/infra/pull/4772)";
        let urls: Vec<_> = pr_urls(output).into_iter().map(|pr| pr.number).collect();
        assert_eq!(urls, [4772]);
    }

    #[test]
    fn reads_pushed_branches_and_their_remote() {
        let output = "remote: \n\
                      To github.rbx.com:Terraform/data-caching-infrastructure.git\n \
                      * [new branch]        tdinh/deploy -> tdinh/deploy\n   \
                      77488934e..5c678b672  main-fix -> main-fix (forced update)\n \
                      - [deleted]           old-branch\n \
                      ! [rejected]          other -> other (fetch first)\n\
                      branch 'tdinh/deploy' set up to track 'origin/tdinh/deploy'.";
        let repo = Some("github.rbx.com/Terraform/data-caching-infrastructure".to_owned());
        assert_eq!(
            pushes(output),
            [
                Push {
                    repo: repo.clone(),
                    branch: "tdinh/deploy".to_owned()
                },
                Push {
                    repo,
                    branch: "main-fix".to_owned()
                },
            ]
        );
    }

    #[test]
    fn remote_urls_of_every_shape() {
        for remote in [
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r",
            "ssh://git@github.com:22/o/r.git",
            "https://github.com/o/r.git",
            "https://user@github.com/o/r/",
        ] {
            assert_eq!(
                remote_repo(remote).as_deref(),
                Some("github.com/o/r"),
                "{remote}"
            );
        }
        assert_eq!(remote_repo("/local/path/repo.git"), None);
    }

    #[test]
    fn summarizes_checks() {
        let run =
            |status: &str, conclusion: &str| json!({"status": status, "conclusion": conclusion});
        assert_eq!(checks_summary(&[]), None);
        assert_eq!(
            checks_summary(&[run("COMPLETED", "SUCCESS"), json!({"state": "SUCCESS"})]).as_deref(),
            Some("passing")
        );
        assert_eq!(
            checks_summary(&[run("COMPLETED", "SUCCESS"), run("IN_PROGRESS", "")]).as_deref(),
            Some("pending")
        );
        assert_eq!(
            checks_summary(&[run("IN_PROGRESS", ""), json!({"state": "FAILURE"})]).as_deref(),
            Some("failing")
        );
        assert_eq!(
            checks_summary(&[run("COMPLETED", "SKIPPED"), run("COMPLETED", "NEUTRAL")]).as_deref(),
            Some("passing")
        );
    }
}
