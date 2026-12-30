//! SFTP backend over openssh-sftp-client (§4). Requires only a stock sshd.

use super::{FileAttrs, Storage, WriteHandle};
use crate::error::{Error, Result};
use futures_core::Stream;
use openssh::KnownHosts;
use openssh_sftp_client::error::SftpErrorKind;
use openssh_sftp_client::metadata::MetaDataBuilder;
use openssh_sftp_client::{Error as SftpClientError, Sftp, SftpOptions, UnixTimeStamp};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Wire-op timing classes for the per-cycle diagnostics note (§9 round 5:
/// field stalls could not be attributed without per-op-class numbers).
const OP_CLASS_NAMES: [&str; 8] =
    ["open", "write", "close", "rename", "symlink", "mkdir", "stat", "fsync"];
pub(crate) const OP_OPEN: usize = 0;
pub(crate) const OP_WRITE: usize = 1;
pub(crate) const OP_CLOSE: usize = 2;
pub(crate) const OP_RENAME: usize = 3;
pub(crate) const OP_SYMLINK: usize = 4;
pub(crate) const OP_MKDIR: usize = 5;
pub(crate) const OP_STAT: usize = 6;
pub(crate) const OP_FSYNC: usize = 7;

/// Cumulative count + wall-micros per wire-op class (plus payload bytes for
/// writes), drained once per DB-sync cycle into an Info note. Relaxed
/// atomics: display-only totals.
#[derive(Default)]
struct OpStats {
    counts: [AtomicU64; 8],
    micros: [AtomicU64; 8],
    write_bytes: AtomicU64,
}

impl OpStats {
    fn record(&self, class: usize, started: Instant) {
        self.counts[class].fetch_add(1, Relaxed);
        self.micros[class].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
    }
    /// Swap every counter to zero and render the non-empty classes, oldest
    /// design goal first: one compact line answering "where did wire time
    /// go since the last cycle", e.g. `write 2143x avg 11.2ms (2.8 GB)`.
    /// The write class carries its payload volume: a high write average with
    /// a large volume is queueing behind a saturated pipe (healthy); the
    /// same average on a small volume points at the target itself.
    fn take_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        for (i, name) in OP_CLASS_NAMES.iter().enumerate() {
            let n = self.counts[i].swap(0, Relaxed);
            let us = self.micros[i].swap(0, Relaxed);
            if n > 0 {
                let avg = format!("{name} {n}x avg {:.1}ms", us as f64 / n as f64 / 1000.0);
                if i == OP_WRITE {
                    let gb = self.write_bytes.swap(0, Relaxed) as f64 / 1e9;
                    parts.push(format!("{avg} ({gb:.2} GB)"));
                } else {
                    parts.push(avg);
                }
            }
        }
        if parts.is_empty() { None } else { Some(parts.join(" · ")) }
    }
}

pub struct SftpStorage {
    sftp: Sftp,
    root: PathBuf,
    ops: Arc<OpStats>,
}

impl SftpStorage {
    /// Connects and ensures the remote root directory exists (creating it if
    /// necessary) — the normal path for a backup run.
    pub async fn connect(user: Option<&str>, host: &str, remote_root: &str) -> Result<Self> {
        let storage = Self::connect_session(user, host, remote_root).await?;
        storage.mkdir_all(Path::new("")).await?;
        Ok(storage)
    }

    /// Connects without creating the remote root (Finding 12): `--status`
    /// must never bring a destination into existence just by being asked
    /// about it. Fails naturally on first use if the root is absent.
    pub async fn connect_readonly(user: Option<&str>, host: &str, remote_root: &str) -> Result<Self> {
        Self::connect_session(user, host, remote_root).await
    }

    async fn connect_session(user: Option<&str>, host: &str, remote_root: &str) -> Result<Self> {
        let dest = match user {
            Some(u) => format!("{u}@{host}"),
            None => host.to_string(),
        };
        // Compression is pinned off (§9 round 4): a `Host *` `Compression
        // yes` in the user's ssh_config would otherwise silently cap bulk
        // transfer at zlib speed (~29 MB/s measured on incompressible data)
        // — the wrong trade for a LAN backup stream. `SessionBuilder` passes
        // `-o Compression=no`, which overrides ssh_config.
        let session = openssh::SessionBuilder::default()
            .known_hosts_check(KnownHosts::Strict)
            .compression(false)
            .connect_mux(&dest)
            .await
            .map_err(|e| sftp_err("connect", &dest, e.to_string(), "check ssh access to the host"))?;
        let sftp = Sftp::from_session(session, SftpOptions::new())
            .await
            .map_err(|e| sftp_err("sftp subsystem", &dest, e.to_string(), "sshd must enable the sftp subsystem"))?;
        Ok(Self {
            sftp,
            root: PathBuf::from(remote_root),
            ops: Arc::new(OpStats::default()),
        })
    }

    fn full(&self, rel: &Path) -> PathBuf {
        if rel.as_os_str().is_empty() { self.root.clone() } else { self.root.join(rel) }
    }

    /// The existing symlink's target at `full` — `None` when `full` is absent
    /// or not a symlink (both mean "nothing safe to repoint").
    async fn existing_link_target(&self, full: &Path) -> Option<PathBuf> {
        let meta = self.sftp.fs().symlink_metadata(full).await.ok()?;
        if !meta.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
            return None;
        }
        self.sftp.fs().read_link(full).await.ok()
    }

    /// True when `full` exists and is a directory (idempotent-mkdir check).
    async fn is_existing_dir(&self, full: &Path) -> bool {
        match self.sftp.fs().metadata(full).await {
            Ok(meta) => meta.file_type().map(|t| t.is_dir()).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// The assumed per-request wire size and in-flight request window, for
    /// the one-line connect-time diagnostic (§9 round 2). The crate DOES
    /// negotiate a real `limits@openssh.com` write length internally
    /// (`src/sftp.rs:228-297`), but exposing it (`Sftp::max_write_len`,
    /// `File::max_write_len`) is gated behind the crate's private
    /// `__ci-tests` cfg feature (`src/sftp.rs:445`, `src/file/mod.rs:225`),
    /// which fastb has no supported way to enable — so this reports the
    /// values fastb assumes (`UPLOAD_WIRE_REQUEST_BYTES`,
    /// `UPLOAD_INFLIGHT_REQUESTS`) rather than a value read back from the
    /// session. Those assumed bytes are safely under the crate's own 20 KiB
    /// fallback (`OPENSSH_PORTABLE_DEFAULT_UPLOAD_BUFLEN`), so a request is
    /// never silently re-fragmented even when the negotiated limit turns out
    /// to be exactly that fallback.
    pub fn wire_limits(&self) -> (usize, usize) {
        (crate::consts::UPLOAD_WIRE_REQUEST_BYTES, crate::consts::UPLOAD_INFLIGHT_REQUESTS)
    }
}

/// True when the server reported `SSH_FX_NO_SUCH_FILE` for this error.
fn is_not_found(e: &SftpClientError) -> bool {
    matches!(e, SftpClientError::SftpError(SftpErrorKind::NoSuchFile, _))
}

fn sftp_err(op: &'static str, entity: &str, msg: String, hint: &'static str) -> Error {
    Error::Storage { op, entity: entity.to_string(), source: io::Error::other(msg), hint }
}

fn map_err(op: &'static str, entity: &Path, e: SftpClientError, hint: &'static str) -> Error {
    sftp_err(op, &entity.display().to_string(), e.to_string(), hint)
}

struct SftpWrite {
    file: openssh_sftp_client::file::File,
    path: PathBuf,
    ops: Arc<OpStats>,
}

#[async_trait::async_trait]
impl WriteHandle for SftpWrite {
    async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        use tokio::io::AsyncSeekExt;
        let started = Instant::now();
        self.file
            .seek(io::SeekFrom::Start(offset))
            .await
            .map_err(|e| sftp_err("seek", &self.path.display().to_string(), e.to_string(), "connection may have dropped"))?;
        // Zero-copy request assembly (§9 round 4): `write_all` runs the
        // payload through the crate's `ssh_format`/serde serializer, which
        // profiled at ~65% of ALL cycles (`BytesMut::put_slice` +
        // `serialize_element` + memmove — the flamegraph of
        // openssh-rust/openssh-sftp-client#57). `write_all_zero_copy` appends
        // the payload as a `Bytes` segment instead, leaving one plain memcpy
        // here as the only copy. Fragmentation semantics are unchanged
        // (still split at the negotiated max write length, serially).
        let mut payload = [bytes::Bytes::copy_from_slice(data)];
        self.file
            .write_all_zero_copy(&mut payload)
            .await
            .map_err(|e| map_err("write", &self.path, e, "connection may have dropped"))?;
        self.ops.record(OP_WRITE, started);
        self.ops.write_bytes.fetch_add(data.len() as u64, Relaxed);
        Ok(())
    }
    async fn sync(&mut self) -> Result<()> {
        let started = Instant::now();
        self.file
            .sync_all()
            .await
            .map_err(|e| map_err("fsync", &self.path, e, "remote sshd must support fsync@openssh.com"))?;
        self.ops.record(OP_FSYNC, started);
        Ok(())
    }
    async fn truncate(&mut self, len: u64) -> Result<()> {
        self.file
            .set_len(len)
            .await
            .map_err(|e| map_err("truncate", &self.path, e, "remote filesystem must support resizing"))
    }
    async fn close(self: Box<Self>) -> Result<()> {
        let started = Instant::now();
        self.file
            .close()
            .await
            .map_err(|e| map_err("close", &self.path, e, "connection may have dropped"))?;
        self.ops.record(OP_CLOSE, started);
        Ok(())
    }
    /// `File::clone` shares the same underlying `OwnedHandle`/connection
    /// (`openssh-sftp-client-0.15.7/src/file/mod.rs:199-209`) and tracks its
    /// own `seek` offset as purely local state
    /// (`.../src/file/mod.rs:755-760`) — never a wire request — so this clone
    /// can `seek`+`write_at` independently of the original with no
    /// interference. `close()` on any but the last surviving clone is a
    /// refcounted no-op (`.../src/handle.rs:88-100`), so closing every clone
    /// as its request completes is safe and never issues a spurious remote
    /// close.
    fn try_clone(&self) -> Result<Box<dyn WriteHandle>> {
        Ok(Box::new(SftpWrite { file: self.file.clone(), path: self.path.clone(), ops: self.ops.clone() }))
    }
}

#[async_trait::async_trait]
impl Storage for SftpStorage {
    async fn create(&self, path: &Path) -> Result<Box<dyn WriteHandle>> {
        let full = self.full(path);
        let started = Instant::now();
        let file = self
            .sftp
            .create(&full)
            .await
            .map_err(|e| map_err("create", &full, e, "check the parent directory exists"))?;
        self.ops.record(OP_OPEN, started);
        Ok(Box::new(SftpWrite { file, path: full, ops: self.ops.clone() }))
    }
    async fn open_write(&self, path: &Path) -> Result<Box<dyn WriteHandle>> {
        let full = self.full(path);
        let file = self
            .sftp
            .options()
            .write(true)
            .open(&full)
            .await
            .map_err(|e| map_err("open", &full, e, "file must already exist for positioned writes"))?;
        Ok(Box::new(SftpWrite { file, path: full, ops: self.ops.clone() }))
    }
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        let full = self.full(path);
        self.sftp
            .fs()
            .read(&full)
            .await
            .map(|b| b.to_vec())
            .map_err(|e| map_err("read", &full, e, "file may not exist on the target"))
    }
    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<()> {
        let mut h = self.create(path).await?;
        h.write_at(0, data).await?;
        h.sync().await?;
        h.close().await
    }
    async fn symlink(&self, target: &Path, link_path: &Path, _mtime_ns: i64) -> Result<()> {
        // `_mtime_ns` is intentionally ignored: openssh-sftp-client 0.15.7 has
        // no no-follow metadata setter (only set_metadata, which follows the
        // link and would wrongly stamp the shared blob). The DB keeps the
        // recorded mtime; a `restore` applies it. Local targets do stamp it.
        let full = self.full(link_path);
        let started = Instant::now();
        match self.sftp.fs().symlink(target, &full).await {
            Ok(()) => {
                self.ops.record(OP_SYMLINK, started);
                Ok(())
            }
            // SSH_FX_FAILURE is the generic code servers use for "link already
            // exists". Same target → crash-resume no-op; different target → a
            // changed file's stale link, repointed atomically via temp +
            // posix rename so the tree never serves the old content (§9). A
            // non-link in the way, or a genuine failure, keeps the original
            // error.
            Err(e) => match self.existing_link_target(&full).await {
                Some(existing) if existing == target => Ok(()),
                Some(_) => {
                    let tmp = crate::storage::tmp_link_path(&full);
                    let _ = self.sftp.fs().remove_file(&tmp).await;
                    self.sftp.fs().symlink(target, &tmp).await
                        .map_err(|e| map_err("symlink", &tmp, e, "check target directory permissions"))?;
                    self.sftp.fs().rename(&tmp, &full).await
                        .map_err(|e| map_err("replace symlink", &full, e, "check target directory permissions"))?;
                    self.ops.record(OP_SYMLINK, started);
                    Ok(())
                }
                None => Err(map_err("symlink", &full, e, "check target directory permissions")),
            },
        }
    }
    async fn mkdir_all(&self, path: &Path) -> Result<()> {
        // Leaf-first (§9 round 4): a root-to-leaf walk costs ~2 round trips
        // per already-existing component (failed create_dir + type check),
        // which measurably dominated small-file runs — every new
        // content/<hh> prefix re-walked the whole target path. Trying the
        // leaf directly makes the common cases exactly one round trip
        // (parent exists) or two (leaf already exists), ascending only as
        // far as genuinely missing ancestors.
        let full = self.full(path);
        let started = Instant::now();
        let mut missing: Vec<PathBuf> = Vec::new();
        let mut current = full.clone();
        loop {
            match self.sftp.fs().create_dir(&current).await {
                Ok(()) => break,
                Err(e) if is_not_found(&e) => {
                    let parent = current.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf);
                    match parent {
                        Some(parent) => missing.push(std::mem::replace(&mut current, parent)),
                        None => return Err(map_err("mkdir", &current, e, "the target root itself is missing")),
                    }
                }
                // Any other error might mean "already exists" (idempotent resume, §9),
                // but could also mean a non-directory occupies this component; confirm
                // by type rather than assuming, so the real conflict surfaces here.
                Err(e) => {
                    if self.is_existing_dir(&current).await {
                        break;
                    }
                    return Err(map_err("mkdir", &current, e, "a non-directory already exists at this path component"));
                }
            }
        }
        // Create the collected gap top-down; tolerate a concurrent creator
        // winning any individual race, same as above.
        for dir in missing.into_iter().rev() {
            if let Err(e) = self.sftp.fs().create_dir(&dir).await
                && !self.is_existing_dir(&dir).await
            {
                return Err(map_err("mkdir", &dir, e, "a non-directory already exists at this path component"));
            }
        }
        self.ops.record(OP_MKDIR, started);
        Ok(())
    }
    async fn stat(&self, path: &Path) -> Result<Option<FileAttrs>> {
        let full = self.full(path);
        let started = Instant::now();
        match self.sftp.fs().metadata(&full).await {
            Ok(m) => {
                self.ops.record(OP_STAT, started);
                Ok(Some(FileAttrs {
                    size: m.len().unwrap_or(0),
                    mtime_secs: m.modified().map(|t| t.into_raw() as u64).unwrap_or(0),
                }))
            }
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(map_err("stat", &full, e, "check permissions")),
        }
    }
    async fn list_dir(&self, path: &Path) -> Result<super::DirListing> {
        let full = self.full(path);
        let dir = match self.sftp.fs().open_dir(&full).await {
            Ok(dir) => dir,
            Err(e) if is_not_found(&e) => return Ok(Vec::new()),
            Err(e) => return Err(map_err("list", &full, e, "check permissions")),
        };
        // `ReadDir` only exposes itself as a `Stream`; drain it via `poll_fn`
        // rather than pulling in a whole stream-combinator crate for one loop.
        let mut read_dir = std::pin::pin!(dir.read_dir());
        let mut out = Vec::new();
        while let Some(next) = std::future::poll_fn(|cx| read_dir.as_mut().poll_next(cx)).await {
            let entry = next.map_err(|e| map_err("list", &full, e, "check permissions"))?;
            let name = entry.filename().as_os_str().as_encoded_bytes().to_vec();
            // SFTP readdir includes "." and ".."; the local backend doesn't —
            // drop them here so both backends list the same entry set.
            if name == b"." || name == b".." { continue; }
            out.push((name, entry.metadata().len().unwrap_or(0)));
        }
        Ok(out)
    }
    async fn copy_data(&self, src: &Path, dst: &Path) -> Result<()> {
        let full_src = self.full(src);
        let full_dst = self.full(dst);
        let mut src_file = self
            .sftp
            .open(&full_src)
            .await
            .map_err(|e| map_err("copy", &full_src, e, "source may not exist"))?;
        let mut dst_file = self
            .sftp
            .create(&full_dst)
            .await
            .map_err(|e| map_err("copy", &full_dst, e, "check free space and parent directory"))?;
        src_file
            .copy_all_to(&mut dst_file)
            .await
            .map_err(|e| map_err("copy", &full_src, e, "server may not support the copy-data extension"))
    }
    async fn posix_rename(&self, from: &Path, to: &Path) -> Result<()> {
        let full_from = self.full(from);
        let full_to = self.full(to);
        let started = Instant::now();
        // Fs::rename uses posix-rename@openssh.com automatically when the server
        // advertises the extension (falls back to plain rename otherwise).
        self.sftp
            .fs()
            .rename(&full_from, &full_to)
            .await
            .map_err(|e| map_err("rename", &full_from, e, "source may be missing"))?;
        self.ops.record(OP_RENAME, started);
        Ok(())
    }
    async fn remove(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        match self.sftp.fs().remove_file(&full).await {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()), // idempotent (§2 deletions)
            Err(e) => Err(map_err("remove", &full, e, "check permissions")),
        }
    }
    async fn set_mtime_now(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        let now = UnixTimeStamp::new(std::time::SystemTime::now())
            .map_err(|e| sftp_err("touch", &full.display().to_string(), e.to_string(), "system clock is out of range"))?;
        let metadata = MetaDataBuilder::new().time(now, now).create();
        self.sftp
            .fs()
            .set_metadata(&full, metadata)
            .await
            .map_err(|e| map_err("touch", &full, e, "lock file may have been removed"))
    }
    async fn set_readonly_blob(&self, path: &Path) -> Result<()> {
        let full = self.full(path);
        let metadata = MetaDataBuilder::new().permissions(0o440_u16.into()).create();
        self.sftp
            .fs()
            .set_metadata(&full, metadata)
            .await
            .map_err(|e| map_err("set blob mode", &full, e, "check ownership of the target blob"))
    }
    async fn set_blob_mtime(&self, path: &Path, mtime_ns: i64) -> Result<()> {
        let full = self.full(path);
        // SFTP mtime is whole-second (SSH_FXP_ATTRS time is seconds); sub-second
        // precision is dropped on this backend. Floor to the second.
        let secs = mtime_ns.div_euclid(1_000_000_000);
        let when = std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs as u64))
            .or_else(|| std::time::UNIX_EPOCH.checked_sub(std::time::Duration::from_secs((-secs) as u64)))
            .ok_or_else(|| sftp_err("set blob mtime", &full.display().to_string(),
                "mtime out of range".to_string(), "recorded mtime is implausible"))?;
        let ts = UnixTimeStamp::new(when).map_err(|e| sftp_err("set blob mtime",
            &full.display().to_string(), e.to_string(), "recorded mtime is out of range"))?;
        let metadata = MetaDataBuilder::new().time(ts, ts).create();
        self.sftp.fs().set_metadata(&full, metadata).await
            .map_err(|e| map_err("set blob mtime", &full, e, "check ownership of the target blob"))
    }
    /// One SFTP wire request per `write_at` call (§9 round 2): the crate
    /// internally fragments (and fully serialises) any larger buffer at the
    /// server-negotiated write length, so requests must already be at or
    /// under that size for `UPLOAD_INFLIGHT_REQUESTS` pipelined handles to
    /// actually keep that many independent requests outstanding.
    fn preferred_request_bytes(&self) -> usize {
        crate::consts::UPLOAD_WIRE_REQUEST_BYTES
    }
    fn take_op_stats(&self) -> Option<String> {
        self.ops.take_summary()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;

    /// Runs only when FASTB_SFTP_TEST=user@host:/tmp/fastb-test is set (§16:
    /// network tests are isolated from the main suite).
    #[tokio::test]
    async fn sftp_smoke() {
        let Ok(spec) = std::env::var("FASTB_SFTP_TEST") else { return };
        let (dest, root) = spec.split_once(':').expect("FASTB_SFTP_TEST=host:/path");
        let (user, host) = match dest.split_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, dest),
        };
        let s = SftpStorage::connect(user, host, root).await.unwrap();
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/x"), b"hello").await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/x")).await.unwrap(), b"hello");
        // list_dir: names+sizes, no "."/".." entries; missing dir → empty.
        let entries = s.list_dir(Path::new("content/ab")).await.unwrap();
        assert!(entries.contains(&(b"x".to_vec(), 5)), "{entries:?}");
        assert!(entries.iter().all(|(name, _)| name != b"." && name != b".."), "{entries:?}");
        assert_eq!(s.list_dir(Path::new("content/zz-missing")).await.unwrap(), Vec::new());
        s.symlink(Path::new("../content/ab/x"), Path::new("y"), 0).await.unwrap();
        s.symlink(Path::new("../content/ab/x"), Path::new("y"), 0).await.unwrap(); // exists, same target == success
        s.write_file(Path::new("content/ab/not-a-link"), b"occupied").await.unwrap();
        assert!(s.symlink(Path::new("../content/ab/x"), Path::new("content/ab/not-a-link"), 0).await.is_err()); // wrong entity type
        s.copy_data(Path::new("content/ab/x"), Path::new("content/ab/x2")).await.unwrap();
        s.posix_rename(Path::new("content/ab/x2"), Path::new("content/ab/x3")).await.unwrap();
        // open_write must not truncate; positioned write + truncate.
        let mut h = s.open_write(Path::new("content/ab/x3")).await.unwrap();
        h.write_at(0, b"HELLO").await.unwrap();
        h.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/x3")).await.unwrap(), b"HELLO");
        let mut h2 = s.open_write(Path::new("content/ab/x3")).await.unwrap();
        h2.truncate(2).await.unwrap();
        h2.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/x3")).await.unwrap(), b"HE");
        s.set_mtime_now(Path::new("content/ab/x3")).await.unwrap();
        assert!(s.stat(Path::new("content/ab/x3")).await.unwrap().is_some());
        assert!(s.stat(Path::new("content/ab/does-not-exist")).await.unwrap().is_none());
        s.remove(Path::new("content/ab/x3")).await.unwrap();
        s.remove(Path::new("content/ab/x3")).await.unwrap(); // missing == success
    }
}
