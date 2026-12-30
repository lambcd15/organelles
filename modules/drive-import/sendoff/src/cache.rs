//! Per-target local cache directory (§5): `~/.cache/sendoff/targets/<sanitised>_<hash8>/`.

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct TargetState {
    pub db_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub prev_path: PathBuf,
    pub tmp_path: PathBuf,
}

impl TargetState {
    /// Create (mkdir -p) and return the state paths for `dest`.
    pub fn new(dest: &str) -> Result<Self> {
        new_under(&cache_root(), dest)
    }
    /// Path layout within an existing directory (test seam; no I/O).
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            db_path: dir.join("files.sqlite"),
            snapshot_path: dir.join("files.sqlite.snapshot"),
            prev_path: dir.join("files.sqlite.prev"),
            tmp_path: dir.join("files.sqlite.tmp"),
        }
    }
}

fn new_under(root: &Path, dest: &str) -> Result<TargetState> {
    let dir = root.join("targets").join(target_dir_name(dest));
    std::fs::create_dir_all(&dir).map_err(|source| Error::Storage {
        op: "create cache dir", entity: dir.display().to_string(), source,
        hint: "check permissions on ~/.cache",
    })?;
    Ok(TargetState::in_dir(&dir))
}

fn target_dir_name(dest: &str) -> String {
    let sanitised: String = dest.chars().map(|c| match c {
        c if c.is_alphanumeric() || matches!(c, '@' | '.' | '-' | '~') => c,
        _ => '_',
    }).collect();
    let suffix = &blake3::hash(dest.as_bytes()).to_hex()[..8];
    format!("{sanitised}_{suffix}")
}

/// Sanitised destination + 8-hex BLAKE3 suffix, under the platform cache root.
pub fn target_cache_dir(dest: &str) -> PathBuf {
    cache_root().join("targets").join(target_dir_name(dest))
}

fn cache_root() -> PathBuf {
    directories::ProjectDirs::from("net", "tecosaur", "sendoff")
        .expect("no home directory found")
        .cache_dir().to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_dir_is_sanitised_and_stable() {
        let a = target_cache_dir("user@host:/backup");
        let b = target_cache_dir("user@host:/backup");
        assert_eq!(a, b, "same dest → same dir");
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("user@host__backup_"), "got {name}");
        assert_eq!(name.rsplit('_').next().unwrap().len(), 8, "8-hex hash suffix");
        assert_ne!(a, target_cache_dir("user@host:/backup2"), "different dest → different dir");
    }
    #[test]
    fn target_state_paths_share_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let st = TargetState::in_dir(dir.path());
        assert_eq!(st.db_path, dir.path().join("files.sqlite"));
        assert_eq!(st.snapshot_path, dir.path().join("files.sqlite.snapshot"));
        assert_eq!(st.prev_path, dir.path().join("files.sqlite.prev"));
        assert_eq!(st.tmp_path, dir.path().join("files.sqlite.tmp"));
    }
    #[test]
    fn new_under_creates_the_target_directory() {
        let root = tempfile::tempdir().unwrap();
        let result = new_under(root.path(), "user@h:/b");
        assert!(result.is_ok(), "new_under should succeed");
        let st = result.unwrap();
        let expected_subdir = root.path().join("targets").join(target_dir_name("user@h:/b"));
        assert_eq!(st.db_path.parent().unwrap(), expected_subdir, "parent dir should be under root/targets");
        assert!(expected_subdir.exists(), "target directory should exist on disk");
        assert!(!st.db_path.exists(), "db_path itself should not exist");
    }
    #[test]
    fn new_under_reports_structured_error() {
        let root = tempfile::tempdir().unwrap();
        let file_as_root = root.path().join("blockfile");
        std::fs::write(&file_as_root, b"").unwrap();
        let result = new_under(&file_as_root, "user@h:/b");
        assert!(result.is_err(), "new_under should fail when root is a file");
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("create cache dir"), "error message should contain operation: {err_msg}");
        assert!(err_msg.contains("check permissions"), "error message should contain hint: {err_msg}");
    }
}
