//! Root of a deb/rpm install. The package ships the bundle (profiles, prompts,
//! schemas, ...) read-only in /usr/lib/dev-agent-team; it is copied to
//! ~/.local/share/dev-agent-team, which also holds .env, data/ and config/local.

use std::path::{Path, PathBuf};

/// The per-user root when this binary runs from a package (/usr/bin next to
/// /usr/lib/dev-agent-team), refreshed from the package files; None otherwise.
pub fn installed_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let shipped = exe.parent()?.parent()?.join("lib/dev-agent-team");
    if !shipped.join("profiles/default/profile.yaml").is_file() {
        return None;
    }
    let data = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
    let root = data.join("dev-agent-team");
    if let Err(e) = sync(&shipped, &root) {
        eprintln!("dev-agent-team: copying {} to {}: {e}", shipped.display(), root.display());
    }
    Some(root)
}

/// Copies every file whose content differs. Files the package no longer ships stay.
// ponytail: package files overwrite local edits to them (edits belong in config/local);
// a manifest of shipped files would let upgrades delete removed ones.
fn sync(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            sync(&src, &dst)?;
            continue;
        }
        let data = std::fs::read(&src)?;
        if std::fs::read(&dst).is_ok_and(|old| old == data) {
            continue;
        }
        // Write and rename: dat-app and `dat serve` may both sync at login.
        let tmp = to.join(format!(".{}.{}", entry.file_name().to_string_lossy(), std::process::id()));
        std::fs::write(&tmp, &data)?;
        std::fs::set_permissions(&tmp, std::fs::metadata(&src)?.permissions())?;
        std::fs::rename(&tmp, &dst)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sync;

    #[test]
    fn sync_copies_changed_files_and_keeps_user_files() {
        let dir = std::env::temp_dir().join(format!("dat-install-test-{}", std::process::id()));
        let (from, to) = (dir.join("from"), dir.join("to"));
        std::fs::create_dir_all(from.join("profiles/default")).unwrap();
        std::fs::write(from.join("profiles/default/profile.yaml"), "new").unwrap();
        std::fs::create_dir_all(to.join("profiles/default")).unwrap();
        std::fs::write(to.join("profiles/default/profile.yaml"), "old").unwrap();
        std::fs::write(to.join(".env"), "SECRET=1").unwrap();
        sync(&from, &to).unwrap();
        sync(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("profiles/default/profile.yaml")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(to.join(".env")).unwrap(), "SECRET=1");
        assert_eq!(std::fs::read_dir(to.join("profiles/default")).unwrap().count(), 1, "no temp files left");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
