//! On-disk layout under synto's home directory (`~/.synto`, or `$SYNTO_HOME`).

use std::path::{Path, PathBuf};

use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    /// `$SYNTO_HOME` if set, else `~/.synto`.
    pub fn discover() -> Result<Self> {
        if let Some(root) = std::env::var_os("SYNTO_HOME") {
            return Ok(Home::at(root));
        }
        let home = dirs::home_dir()
            .ok_or_else(|| Error::Invalid("cannot determine home directory".to_owned()))?;
        Ok(Home::at(home.join(".synto")))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Home { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db(&self) -> PathBuf {
        self.root.join("synto.db")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// Directory `synto` was last launched from.
    pub fn launch_dir(&self) -> PathBuf {
        self.root.join("launch-dir")
    }

    pub fn hook_log(&self) -> PathBuf {
        self.root.join("hook.log")
    }

    pub fn worker_dir(&self, handle: &str) -> PathBuf {
        self.root.join("workers").join(slug(handle))
    }

    pub fn worktree(&self, repo_name: &str, handle: &str) -> PathBuf {
        self.root
            .join("worktrees")
            .join(format!("{repo_name}-{}", slug(handle)))
    }
}

/// Filesystem-safe form of a handle (`feat/x` -> `feat-x`).
pub fn slug(handle: &str) -> String {
    handle.replace('/', "-")
}

/// Directory where a worker's agent writes deliverables.
/// The worker's running notes: what a refresh carries into the fresh
/// conversation.
pub fn notes_file(worker_dir: &Path) -> PathBuf {
    worker_dir.join("notes.md")
}

pub fn outputs_dir(worker_dir: &Path) -> PathBuf {
    worker_dir.join("outputs")
}
