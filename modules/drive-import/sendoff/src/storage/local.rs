//! Local backend: plain syscalls under a root directory (§4).

use super::{FileAttrs, Storage, WriteHandle};
use crate::error::{Error, Result};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

pub struct LocalStorage { root: PathBuf }

impl LocalStorage {
    pub fn new(root: &Path) -> Self { Self { root: root.to_path_buf() } }
    fn full(&self, rel: &Path) -> PathBuf { self.root.join(rel) }
}

fn stor_err(op: &'static str, entity: &Path, source: io::Error, hint: &'static str) -> Error {
    Error::Storage { op, entity: entity.display().to_string(), source, hint }
}

/// Split an ns-since-epoch value into a `timespec` with `tv_nsec ∈ [0,1e9)`,
/// correct for negative (pre-1970) times (`div_euclid`/`rem_euclid`).
fn timespec_of(mtime_ns: i64) -> libc::timespec {
    libc::timespec { tv_sec: mtime_ns.div_euclid(1_000_000_000) as libc::time_t,
                     tv_nsec: mtime_ns.rem_euclid(1_000_000_000) as _ }
}

/// Stamp a symlink's own mtime (and atime) to `mtime_ns` without following it.
fn set_symlink_mtime_ns(full: &Path, mtime_ns: i64) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let times = [timespec_of(mtime_ns); 2]; // [atime, mtime]
    let cpath = std::ffi::CString::new(full.as_os_str().as_bytes()).expect("no NUL in path");
    let rc = unsafe {
        libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
    };
    if rc != 0 {
        return Err(stor_err("stamp symlink mtime", full, io::Error::last_os_error(),
            "check ownership of the symlink"));
    }
    Ok(())
}

struct LocalWrite { file: std::fs::File, path: PathBuf }

#[async_trait::async_trait]
impl WriteHandle for LocalWrite {
    async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.file.write_all_at(data, offset)
            .map_err(|e| stor_err("write", &self.path, e, "check free space on the target"))
    }
    async fn sync(&mut self) -> Result<()> {
        self.file.sync_all().map_err(|e| stor_err("fsync", &self.path, e, "target filesystem may be failing"))
    }
    async fn truncate(&mut self, len: u64) -> Result<()> {
        self.file.set_len(len).map_err(|e| stor_err("truncate", &self.path, e, "check filesystem supports resizing"))
    }
    async fn close(self: Box<Self>) -> Result<()> { Ok(()) }
    fn try_clone(&self) -> Result<Box<dyn WriteHandle>> {
        let file = self.file.try_clone()
            .map_err(|e| stor_err("clone handle", &self.path, e, "check the file descriptor limit"))?;
        Ok(Box::new(LocalWrite { file, path: self.path.clone() }))
    }
}

#[async_trait::async_trait]
impl Storage for LocalStorage {
    async fn create(&self, path: &Path) -> Result<Box<dyn WriteHandle>> {
        let full = self.full(path);
        let file = std::fs::File::create(&full)
            .map_err(|e| stor_err("create", &full, e, "check the parent directory exists"))?;
        Ok(Box::new(LocalWrite { file, path: full }))
    }
    async fn open_write(&self, path: &Path) -> Result<Box<dyn WriteHandle>> {
        let full = self.full(path);
        let file = std::fs::OpenOptions::new().write(true).open(&full)
            .map_err(|e| stor_err("open", &full, e, "file must already exist for positioned writes"))?;
        Ok(Box::new(LocalWrite { file, path: full }))
    }
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        let full = self.full(path);
        std::fs::read(&full).map_err(|e| stor_err("read", &full, e, "file may not exist on the target"))
    }
    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<()> {
        let mut h = self.create(path).await?;
        h.write_at(0, data).await?;
        h.sync().await?;
        h.close().await
    }
    async fn symlink(&self, target: &Path, link_path: &Path, mtime_ns: i64) -> Result<()> {
        let full = self.full(link_path);
        // Create or repoint the link (unchanged logic), then stamp its own mtime.
        match std::os::unix::fs::symlink(target, &full) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                match std::fs::read_link(&full) {
                    Ok(t) if t == target => {}
                    Ok(_) => {
                        let tmp = crate::storage::tmp_link_path(&full);
                        let _ = std::fs::remove_file(&tmp);
                        std::os::unix::fs::symlink(target, &tmp)
                            .map_err(|e| stor_err("symlink", &tmp, e, "check target directory permissions"))?;
                        std::fs::rename(&tmp, &full)
                            .map_err(|e| stor_err("replace symlink", &full, e, "check target directory permissions"))?;
                    }
                    Err(_) => return Err(stor_err("symlink", &full, e, "a non-symlink entry is in the way")),
                }
            }
            other => other.map_err(|e| stor_err("symlink", &full, e, "check target directory permissions"))?,
        }
        set_symlink_mtime_ns(&full, mtime_ns)
    }
    async fn mkdir_all(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        std::fs::create_dir_all(&full).map_err(|e| stor_err("mkdir", &full, e, "check permissions"))
    }
    async fn stat(&self, path: &Path) -> Result<Option<FileAttrs>> {
        let full = self.full(path);
        match std::fs::metadata(&full) {
            Ok(m) => {
                let mtime_secs = m.modified().ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs()).unwrap_or(0);
                Ok(Some(FileAttrs { size: m.len(), mtime_secs }))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(stor_err("stat", &full, e, "check permissions")),
        }
    }
    async fn list_dir(&self, path: &Path) -> Result<super::DirListing> {
        let full = self.full(path);
        let entries = match std::fs::read_dir(&full) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(stor_err("list", &full, e, "check permissions")),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| stor_err("list", &full, e, "check permissions"))?;
            let size = entry.metadata()
                .map_err(|e| stor_err("list", &full, e, "check permissions"))?.len();
            out.push((entry.file_name().as_encoded_bytes().to_vec(), size));
        }
        Ok(out)
    }
    async fn copy_data(&self, src: &Path, dst: &Path) -> Result<()> {
        // std::fs::copy uses copy_file_range: reflinks on CoW filesystems (§4).
        std::fs::copy(self.full(src), self.full(dst)).map(|_| ())
            .map_err(|e| stor_err("copy", &self.full(src), e, "check free space"))
    }
    async fn posix_rename(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::rename(self.full(from), self.full(to))
            .map_err(|e| stor_err("rename", &self.full(from), e, "source may be missing"))
    }
    async fn remove(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        match std::fs::remove_file(&full) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()), // idempotent (§2 deletions)
            other => other.map_err(|e| stor_err("remove", &full, e, "check permissions")),
        }
    }
    async fn set_mtime_now(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        // Opening for append and setting len(0)→no-op write is racy; utimensat is the honest call.
        let cpath = std::ffi::CString::new(full.as_os_str().as_encoded_bytes()).expect("no NUL in path");
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), std::ptr::null(), 0) };
        if rc != 0 {
            return Err(stor_err("touch", &full, io::Error::last_os_error(), "lock file may have been removed"));
        }
        Ok(())
    }
    async fn set_readonly_blob(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let full = self.full(path);
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o440))
            .map_err(|e| stor_err("set blob mode", &full, e, "check ownership of the target blob"))
    }
    async fn set_blob_mtime(&self, path: &Path, mtime_ns: i64) -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let full = self.full(path);
        let times = [timespec_of(mtime_ns); 2]; // [atime, mtime]
        let cpath = std::ffi::CString::new(full.as_os_str().as_bytes()).expect("no NUL in path");
        // Follows symlinks (flag 0): a blob is always a regular file here.
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
        if rc != 0 {
            return Err(stor_err("set blob mtime", &full, io::Error::last_os_error(),
                "check ownership of the target blob"));
        }
        Ok(())
    }
}
