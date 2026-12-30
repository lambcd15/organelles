//! Backend-agnostic storage surface (§4). Paths are target-relative
//! `Path`s; backends join them under their root. Content is pure
//! ASCII/hex, so blob-path construction never needs OS-string handling —
//! but link paths carry a source's raw filename bytes and must not be
//! forced through `str` (see `sync::bytes_to_path`).

pub mod local;
pub mod sftp;

use crate::error::Result;
use std::path::{Path, PathBuf};

pub struct FileAttrs { pub size: u64, pub mtime_secs: u64 }

/// One directory listing: (raw file-name bytes, size in bytes) per entry.
pub type DirListing = Vec<(Vec<u8>, u64)>;

#[async_trait::async_trait]
pub trait WriteHandle: Send {
    async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()>;
    async fn sync(&mut self) -> Result<()>;
    async fn truncate(&mut self, len: u64) -> Result<()>;
    async fn close(self: Box<Self>) -> Result<()>;
    /// A second handle onto the same open file, positioned independently of
    /// this one (§9 round 2: the wire-request pipeline needs several handles
    /// issuing concurrent `write_at` calls onto disjoint ranges of one file).
    /// Implementations must share the underlying file/connection cheaply
    /// (never a fresh `open` round trip) and must be safe to `write_at` and
    /// `close` concurrently and independently from the original.
    fn try_clone(&self) -> Result<Box<dyn WriteHandle>>;
}

#[async_trait::async_trait]
pub trait Storage: Send + Sync {
    async fn create(&self, path: &Path) -> Result<Box<dyn WriteHandle>>;
    async fn open_write(&self, path: &Path) -> Result<Box<dyn WriteHandle>>;
    async fn read(&self, path: &Path) -> Result<Vec<u8>>;
    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<()>;
    /// Ensure `link_path` is a symlink pointing at `target`, then stamp the
    /// link's OWN mtime to `mtime_ns` (ns since epoch): create it, no-op when
    /// it already points there (crash resume), and atomically repoint a link
    /// aimed elsewhere (a changed file's link must move to its new blob, §9).
    /// A non-link in the way is an error. The mtime stamp is no-follow so it
    /// never touches the shared blob; a backend that cannot set a link's mtime
    /// without following it (SFTP) leaves the link's mtime at its default.
    async fn symlink(&self, target: &Path, link_path: &Path, mtime_ns: i64) -> Result<()>;
    async fn mkdir_all(&self, path: &Path) -> Result<()>;
    async fn stat(&self, path: &Path) -> Result<Option<FileAttrs>>;
    /// List one directory's immediate entries as (raw file-name bytes, size in
    /// bytes). A missing directory is an empty listing, not an error — the
    /// suspect-state store inventory (§11) probes all 256 `content/<hh>`
    /// shards without caring which exist yet. No filtering: dotted transients
    /// (`.part`s) are returned and excluded by the caller.
    async fn list_dir(&self, path: &Path) -> Result<DirListing>;
    async fn copy_data(&self, src: &Path, dst: &Path) -> Result<()>;
    async fn posix_rename(&self, from: &Path, to: &Path) -> Result<()>;
    async fn remove(&self, path: &Path) -> Result<()>;
    async fn set_mtime_now(&self, path: &Path) -> Result<()>;
    /// Set a finished content blob to `0o440` (`r--r-----`): blobs are
    /// immutable by content-address, so they are made read-only once written.
    /// Applied to the `.part` before its rename to the final name (§4).
    async fn set_readonly_blob(&self, path: &Path) -> Result<()>;
    /// Set a content blob's mtime (and atime) to `mtime_ns` (ns since epoch).
    /// A blob is a regular file, so this follows normally — unlike the
    /// symlink mtime stamp, which must not follow. Set on the `.part` before
    /// its rename to the final content name.
    async fn set_blob_mtime(&self, path: &Path, mtime_ns: i64) -> Result<()>;
    /// Size of one upload wire request onto this backend (§9 round 2): the
    /// granularity `stream_upload` sub-slices its read buffer into before
    /// dispatching each write. The default suits backends with no per-request
    /// wire cost worth amortising (local disk: `write_at` is a plain syscall,
    /// so big requests are strictly better — fewer syscalls, same bytes).
    /// `SftpStorage` overrides this to `UPLOAD_WIRE_REQUEST_BYTES`, the unit
    /// that actually gets pipelined multiple-in-flight on the wire.
    fn preferred_request_bytes(&self) -> usize {
        crate::consts::UPLOAD_CHUNK_BYTES
    }
    /// Drain and render accumulated per-op-class wire timings (§9 round 5),
    /// or `None` where the backend keeps none (local disk) or nothing
    /// happened since the last drain. Consumed once per DB-sync cycle for
    /// the diagnostics Info note.
    fn take_op_stats(&self) -> Option<String> {
        None
    }
}

/// Lowercase hex encoding of a 32-byte BLAKE3 hash, matching `blake3::Hash::to_hex`'s
/// format — used wherever a `hashes.hash` blob needs to become a `content_path`/
/// `part_path` argument.
pub fn hex_of(hash: &[u8; 32]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// `content/<hh>/<hash>` — immutable blob path (§13, no extension).
pub fn content_path(hash_hex: &str) -> PathBuf {
    PathBuf::from(format!("content/{}/{}", &hash_hex[..2], hash_hex))
}
/// In-flight blob name; dot-prefix + suffix cannot collide with a final name (§9).
pub fn part_path(hash_hex: &str) -> PathBuf {
    PathBuf::from(format!("content/{}/.{}.part", &hash_hex[..2], hash_hex))
}
/// Transient sibling used to repoint an existing symlink atomically
/// (create at the temp name, rename over the link). Byte-preserving append —
/// no `display()`, so non-UTF-8 link names survive. The suffix colliding with
/// a real source filename is accepted as vanishingly unlikely, and the temp
/// is pre-removed and immediately renamed away in any case.
pub(crate) fn tmp_link_path(full: &Path) -> PathBuf {
    let mut os = full.as_os_str().to_os_string();
    os.push(".tmplink~");
    PathBuf::from(os)
}
/// Relative symlink target with `../` count computed from the link's depth (§13).
pub fn symlink_rel_target(link_path: &Path, hash_hex: &str) -> PathBuf {
    let dirs_deep = link_path.components().count() - 1;
    let ups = "../".repeat(dirs_deep);
    PathBuf::from(format!("{ups}{}", content_path(hash_hex).display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_helpers() {
        let hex = "ab3f".to_string() + &"0".repeat(60);
        assert_eq!(content_path(&hex), PathBuf::from(format!("content/ab/{hex}")));
        assert_eq!(part_path(&hex), PathBuf::from(format!("content/ab/.{hex}.part")));
        // photos/Users/pics/IMG.jpg is 3 dirs deep → three ../ (§13).
        assert_eq!(symlink_rel_target(Path::new("photos/Users/pics/IMG.jpg"), &hex),
                   PathBuf::from(format!("../../../content/ab/{hex}")));
        assert_eq!(symlink_rel_target(Path::new("documents/resume.pdf"), &hex),
                   PathBuf::from(format!("../content/ab/{hex}")));
    }
    #[tokio::test]
    async fn local_storage_roundtrip_and_idempotency() {
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/x"), b"hello").await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/x")).await.unwrap(), b"hello");
        assert_eq!(s.stat(Path::new("content/ab/x")).await.unwrap().unwrap().size, 5);
        assert!(s.stat(Path::new("nope")).await.unwrap().is_none());
        // Symlink: create, then create again (exists == success).
        s.mkdir_all(Path::new("photos")).await.unwrap();
        s.symlink(Path::new("../content/ab/x"), Path::new("photos/y"), 0).await.unwrap();
        s.symlink(Path::new("../content/ab/x"), Path::new("photos/y"), 0).await.unwrap();
        assert_eq!(s.read(Path::new("photos/y")).await.unwrap(), b"hello", "symlink resolves");
        // copy_data + posix_rename + remove (missing == success).
        s.copy_data(Path::new("content/ab/x"), Path::new("content/ab/x2")).await.unwrap();
        s.posix_rename(Path::new("content/ab/x2"), Path::new("content/ab/x3")).await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/x3")).await.unwrap(), b"hello");
        s.remove(Path::new("content/ab/x3")).await.unwrap();
        s.remove(Path::new("content/ab/x3")).await.unwrap();
        // Positioned writes through a handle.
        let mut h = s.create(Path::new("content/ab/w")).await.unwrap();
        h.write_at(0, b"AA").await.unwrap();
        h.write_at(2, b"BB").await.unwrap();
        h.sync().await.unwrap();
        h.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/w")).await.unwrap(), b"AABB");
    }
    #[tokio::test]
    async fn local_symlink_stamps_its_own_mtime() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/x"), b"hello").await.unwrap();
        s.mkdir_all(Path::new("photos")).await.unwrap();
        let mtime_ns = 1_600_000_000_123_456_789i64;
        s.symlink(Path::new("../content/ab/x"), Path::new("photos/y"), mtime_ns).await.unwrap();
        // symlink_metadata: the LINK's own mtime, not the blob it points at.
        let meta = std::fs::symlink_metadata(dir.path().join("photos/y")).unwrap();
        let got = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
        assert_eq!(got, mtime_ns, "the symlink's own mtime must match the recorded source mtime");
        // The blob it points at must be untouched by the link's stamp.
        assert_eq!(s.read(Path::new("photos/y")).await.unwrap(), b"hello");
    }
    #[tokio::test]
    async fn local_list_dir_returns_names_sizes_and_empty_for_missing() {
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/final1"), b"12345").await.unwrap();
        s.write_file(Path::new("content/ab/final2"), b"123").await.unwrap();
        // Dotted transients are LISTED (the trait contract does no filtering
        // — the inventory loader excludes them).
        s.write_file(Path::new("content/ab/.x.part"), b"12").await.unwrap();
        let mut entries = s.list_dir(Path::new("content/ab")).await.unwrap();
        entries.sort();
        assert_eq!(entries, vec![
            (b".x.part".to_vec(), 2),
            (b"final1".to_vec(), 5),
            (b"final2".to_vec(), 3),
        ]);
        // Missing directory → empty listing, not an error.
        assert_eq!(s.list_dir(Path::new("content/zz")).await.unwrap(), Vec::new());
    }
    #[tokio::test]
    async fn local_storage_try_clone_writes_disjoint_ranges_concurrently() {
        // §9 round 2: `WriteHandle::try_clone` must produce an independently
        // usable handle onto the SAME file — two clones writing disjoint
        // ranges concurrently must both land correctly, with no truncation
        // or interference between them (the wire-request pipeline relies on
        // exactly this).
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        let mut h1 = s.create(Path::new("content/ab/cloned")).await.unwrap();
        h1.truncate(8).await.unwrap(); // pre-size so both ranges are valid up front
        let mut h2 = h1.try_clone().unwrap();
        let (r1, r2) = tokio::join!(h1.write_at(0, b"AAAA"), h2.write_at(4, b"BBBB"));
        r1.unwrap();
        r2.unwrap();
        h1.close().await.unwrap();
        h2.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/cloned")).await.unwrap(), b"AAAABBBB");
    }
    #[tokio::test]
    async fn local_storage_open_write_and_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        // open_write on an existing file must NOT truncate the rest of it.
        s.write_file(Path::new("content/ab/w2"), b"AAAAAAAAAA").await.unwrap();
        let mut h = s.open_write(Path::new("content/ab/w2")).await.unwrap();
        h.write_at(2, b"BB").await.unwrap();
        h.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/w2")).await.unwrap(), b"AABBAAAAAA");
        // truncate shrinks the file.
        let mut h2 = s.open_write(Path::new("content/ab/w2")).await.unwrap();
        h2.truncate(4).await.unwrap();
        h2.close().await.unwrap();
        assert_eq!(s.read(Path::new("content/ab/w2")).await.unwrap(), b"AABB");
    }
    #[tokio::test]
    async fn local_set_readonly_blob_sets_0o440() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/blob"), b"data").await.unwrap();
        s.set_readonly_blob(Path::new("content/ab/blob")).await.unwrap();
        let mode = std::fs::metadata(dir.path().join("content/ab/blob")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o440, "blob must be r--r-----");
    }
    #[tokio::test]
    async fn local_set_blob_mtime_sets_the_value() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let s = local::LocalStorage::new(dir.path());
        s.mkdir_all(Path::new("content/ab")).await.unwrap();
        s.write_file(Path::new("content/ab/blob"), b"data").await.unwrap();
        let mtime_ns = 1_600_000_000_123_456_789i64;
        s.set_blob_mtime(Path::new("content/ab/blob"), mtime_ns).await.unwrap();
        let m = std::fs::metadata(dir.path().join("content/ab/blob")).unwrap();
        assert_eq!(m.mtime() * 1_000_000_000 + m.mtime_nsec(), mtime_ns);
    }
}
