use std::path::{Component, Path, PathBuf};

use crate::types::{Error, Result};

#[must_use]
pub fn is_within(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn resolve_workspace_path(
    workspace: &Path,
    input: &str,
    allow_outside: bool,
) -> Result<PathBuf> {
    if input.is_empty() || input.contains('\0') {
        return Err(Error::failed(
            "A nonempty path without NUL bytes is required.",
        ));
    }
    let root = std::fs::canonicalize(workspace)?;
    let target = normalize(&root.join(input));
    let mut ancestor = target.clone();
    loop {
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = ancestor.parent() else {
                    return Err(error.into());
                };
                ancestor = parent.to_path_buf();
            }
            Err(error) => return Err(error.into()),
        }
    }
    let rest = target
        .strip_prefix(&ancestor)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let canonical = normalize(&std::fs::canonicalize(&ancestor)?.join(rest));
    if !allow_outside && !is_within(&root, &canonical) {
        return Err(Error::failed(format!("Path escapes workspace: {input}")));
    }
    Ok(canonical)
}

const OMIT: [&str; 7] = [
    ".git",
    ".jev",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
    "build",
];

pub struct Listing {
    pub files: Vec<String>,
    pub truncated: bool,
}

pub fn list_workspace(workspace: &Path, max_files: usize) -> Result<Listing> {
    let mut listing = Listing {
        files: Vec::new(),
        truncated: false,
    };
    walk(workspace, workspace, max_files, &mut listing)?;
    Ok(listing)
}

fn walk(root: &Path, directory: &Path, max_files: usize, listing: &mut Listing) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(directory)?
        .filter_map(std::result::Result::ok)
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        if listing.files.len() >= max_files {
            listing.truncated = true;
            return Ok(());
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if OMIT.contains(&name.as_str()) {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &path, max_files, listing)?;
        } else {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            listing.files.push(if kind.is_symlink() {
                format!("{relative} [symlink]")
            } else {
                relative
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_the_workspace_and_follow_symlinked_parents() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = std::fs::canonicalize(dir.path())?;
        assert_eq!(
            resolve_workspace_path(&root, "a/b.txt", false).ok(),
            Some(root.join("a/b.txt"))
        );
        assert!(resolve_workspace_path(&root, "../x", false).is_err());
        assert!(resolve_workspace_path(&root, "", false).is_err());
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), root.join("link"))?;
        assert!(resolve_workspace_path(&root, "link/file", false).is_err());
        Ok(())
    }

    #[test]
    fn listing_skips_vendored_directories_and_truncates() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["b.txt", "a.txt", "node_modules/x.js", "src/c.rs"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap_or(dir.path()))?;
            std::fs::write(path, "x")?;
        }
        let listing = list_workspace(dir.path(), 10).expect("workspace listing should succeed");
        assert_eq!(listing.files, vec!["a.txt", "b.txt", "src/c.rs"]);
        assert!(!listing.truncated);
        assert!(list_workspace(dir.path(), 2).is_ok_and(|listing| listing.truncated));
        Ok(())
    }
}
