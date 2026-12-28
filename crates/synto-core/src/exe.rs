//! Where the synto binary lives, for commands that call it back later.

use std::io;
use std::path::{Path, PathBuf};

/// The running synto binary, by a path that outlives upgrades: it ends up in
/// hooks and terminal commands that run for as long as their worker.
pub fn current() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    Ok(homebrew_opt(&exe).unwrap_or(exe))
}

/// Homebrew installs each version in `<prefix>/Cellar/<formula>/<version>/`
/// and deletes it on upgrade; `<prefix>/opt/<formula>` always links to the
/// installed one. `None` if `exe` isn't Homebrew's, or has no such link.
fn homebrew_opt(exe: &Path) -> Option<PathBuf> {
    let version = exe.ancestors().find(|dir| {
        dir.ancestors()
            .nth(2)
            .is_some_and(|d| d.ends_with("Cellar"))
    })?;
    let formula = version.parent()?;
    let prefix = formula.parent()?.parent()?;
    let stable = prefix
        .join("opt")
        .join(formula.file_name()?)
        .join(exe.strip_prefix(version).ok()?);
    stable.is_file().then_some(stable)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    fn install(prefix: &Path, version: &str) -> PathBuf {
        let keg = prefix.join("Cellar/synto").join(version);
        fs::create_dir_all(keg.join("bin")).unwrap();
        fs::write(keg.join("bin/synto"), version).unwrap();
        keg
    }

    #[test]
    fn homebrew_path_survives_an_upgrade() {
        let prefix = tempfile::tempdir().unwrap();
        let old = install(prefix.path(), "0.1.0");
        let opt = prefix.path().join("opt/synto");
        fs::create_dir_all(prefix.path().join("opt")).unwrap();
        symlink(&old, &opt).unwrap();

        let exe = homebrew_opt(&old.join("bin/synto")).unwrap();
        assert_eq!(exe, opt.join("bin/synto"));

        let new = install(prefix.path(), "0.2.0");
        fs::remove_file(&opt).unwrap();
        symlink(&new, &opt).unwrap();
        fs::remove_dir_all(&old).unwrap();
        assert_eq!(fs::read_to_string(exe).unwrap(), "0.2.0");
    }

    #[test]
    fn other_paths_are_left_alone() {
        let prefix = tempfile::tempdir().unwrap();
        let unlinked = install(prefix.path(), "0.1.0").join("bin/synto");
        assert_eq!(homebrew_opt(&unlinked), None);
        assert_eq!(homebrew_opt(Path::new("/home/me/.cargo/bin/synto")), None);
    }
}
