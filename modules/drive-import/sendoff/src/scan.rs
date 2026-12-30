//! Per-drive metadata scan (§7): walk → resolve the dir tree against the
//! drive's own index (assigning fresh dir_ids to new dirs from the shared
//! counter) → stat in inode order → filter through the recorded mtimes →
//! extent-map survivors → sort by physical offset. Each drive's scanner owns
//! its `DriveIndex` outright (drives are disjoint trees), so every walked dir
//! and file is resolved to a `dir_id` here — the sync task writes pre-resolved
//! rows without resolving anything.

use crate::consts::FILE_FIXED_COST_BYTES;
use crate::db::{self, Attrs};
use crate::error::{Error, Result};
use crate::extents::{self, OrderStrategy};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering};

pub struct ScanEntry {
    pub rel_path: Vec<u8>, pub abs_path: PathBuf, pub parent_dir: i64, pub size: u64,
    pub attrs: Attrs, pub ino: u64, pub sort_key: u64,
}
pub struct ScanResult {
    pub to_ingest: Vec<ScanEntry>, pub dir_rows: Vec<db::DirRecord>, pub vanished: Vec<db::Vanished>,
    pub symlinks_skipped: u64, pub total_work: u64, pub total_bytes: u64, pub strategy: OrderStrategy,
    pub media: MediaKind,
    /// Files whose `symlink_metadata` failed mid-scan (Finding 4): downgraded
    /// from a scan-aborting error to a per-file skip, folded into
    /// `RunSummary.failed` by main so the exit code still reflects the loss.
    pub failed_stats: Vec<(Vec<u8>, String)>,
}
#[derive(Default)]
pub struct ScanProgress { pub walked: AtomicU64, pub statted: AtomicU64, pub mapped: AtomicU64,
    pub phase: AtomicU8, pub skipped_dirs: AtomicU64 }

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaKind { Rotational, Flash, Unknown }

impl MediaKind {
    /// Decode the `AtomicU8` encoding `DriveProgress::media` stores (§
    /// display Finding 9): the inverse of `as u8`, kept alongside the enum so
    /// the encoding is defined once regardless of which caller round-trips it.
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => MediaKind::Rotational,
            1 => MediaKind::Flash,
            _ => MediaKind::Unknown,
        }
    }
}

/// Decide a medium from the three sysfs signals (§7). A USB mass-storage
/// bridge does not pass a rotational hint, so the kernel defaults
/// `queue/rotational` to 1 — a flash stick then reads as rotational. Treat a
/// removable USB device as flash regardless of that untrustworthy flag; every
/// other device (including a genuine USB HDD in an enclosure, which reports
/// `removable=0`) trusts `rotational`. Kept pure so the policy is unit-tested
/// without touching real sysfs.
fn classify_media(is_usb: bool, removable: bool, rotational: bool) -> MediaKind {
    if is_usb && removable {
        return MediaKind::Flash;
    }
    if rotational { MediaKind::Rotational } else { MediaKind::Flash }
}

/// Classify the drive's medium (§7): flash skips every layout optimisation.
pub fn detect_media(root: &Path) -> MediaKind {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(root) else { return MediaKind::Unknown };
        let (major, minor) = (libc::major(meta.dev()), libc::minor(meta.dev()));
        let Ok(mut node) = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")) else {
            return MediaKind::Unknown; // FUSE/network: no block device (§7)
        };
        // A USB device's whole sysfs ancestry passes through a `/usbN/` bus
        // node (SATA goes via `/ataN/`, NVMe via `/nvme/`); the canonical path
        // is the dependency-free bus signal.
        let is_usb = node.to_string_lossy().contains("/usb");
        // Ascend to whichever ancestor owns queue/rotational (partitions don't;
        // their parent disk does) — `removable` sits at that same disk node.
        for _ in 0..3 {
            if let Ok(flag) = std::fs::read_to_string(node.join("queue/rotational")) {
                let rotational = flag.trim() == "1";
                let removable = std::fs::read_to_string(node.join("removable"))
                    .map(|s| s.trim() == "1").unwrap_or(false);
                return classify_media(is_usb, removable, rotational);
            }
            match node.parent() { Some(p) => node = p.to_path_buf(), None => break }
        }
    }
    let _ = root;
    MediaKind::Unknown
}

pub struct WalkOutput { pub files: Vec<(PathBuf, u64, u64)>, pub dirs: Vec<PathBuf>, pub symlinks_skipped: u64 }

/// Layout-aware walk (§7): directories popped in inode order make the
/// getdents phase itself roughly sequential — directories are inodes too.
/// No stat: type and ino come from the dirent.
fn hdd_walk(root: &Path, progress: &ScanProgress) -> Result<WalkOutput> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    // The root must be readable, or the whole walk silently sees nothing and
    // every previously-recorded path looks vanished (Finding 1): unlike a
    // non-root directory, a failed root is fatal, matching `flash_walk`.
    std::fs::read_dir(root).map_err(|source| Error::Storage { op: "walk", entity: root.display().to_string(),
        source, hint: "check the source is mounted and readable" })?;
    let mut frontier: BinaryHeap<Reverse<(u64, PathBuf)>> = BinaryHeap::new();
    frontier.push(Reverse((0, root.to_path_buf())));
    let mut out = WalkOutput { files: Vec::new(), dirs: Vec::new(), symlinks_skipped: 0 };
    while let Some(Reverse((_, dir))) = frontier.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => { progress.skipped_dirs.fetch_add(1, Ordering::Relaxed); continue } // unreadable NON-root directory: skip, not fatal (per-file errors surface at stat)
        };
        for entry in entries.flatten() {
            progress.walked.fetch_add(1, Ordering::Relaxed);
            #[cfg(unix)]
            use std::os::unix::fs::DirEntryExt;
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() { out.symlinks_skipped += 1; }        // never followed, never stored (§1)
            else if ft.is_dir() {
                out.dirs.push(entry.path());
                frontier.push(Reverse((entry.ino(), entry.path())));
            } else if ft.is_file() {
                let idx = out.files.len() as u64;
                out.files.push((entry.path(), entry.ino(), idx));
            }
        }
    }
    Ok(out)
}

/// Flash walk: plain walkdir, walk order — random access is free (§7).
/// Per-entry errors are skipped, not fatal (§7); only an unreadable root is.
fn flash_walk(root: &Path, progress: &ScanProgress) -> Result<WalkOutput> {
    std::fs::read_dir(root).map_err(|source| Error::Storage { op: "walk", entity: root.display().to_string(),
        source, hint: "check the source is mounted and readable" })?;
    let mut out = WalkOutput { files: Vec::new(), dirs: Vec::new(), symlinks_skipped: 0 };
    for entry in walkdir::WalkDir::new(root).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => { progress.skipped_dirs.fetch_add(1, Ordering::Relaxed); continue }
        };
        progress.walked.fetch_add(1, Ordering::Relaxed);
        let ft = entry.file_type();
        if ft.is_symlink() { out.symlinks_skipped += 1; }
        else if ft.is_dir() && entry.depth() > 0 { out.dirs.push(entry.into_path()); }
        else if ft.is_file() {
            let idx = out.files.len() as u64;
            use std::os::unix::fs::MetadataExt;
            let ino = entry.metadata().map(|m| m.ino()).unwrap_or(0);
            out.files.push((entry.into_path(), ino, idx));
        }
    }
    Ok(out)
}

/// Scan one drive, resolving every walked dir and file to a `dir_id` against
/// `index` (which the caller loaded for this drive and hands over by value —
/// the scanner owns it for the scan). New directories draw fresh ids from the
/// shared `next_dir_id` counter; existing ones keep their recorded ids.
pub fn scan_drive(root: &Path, mut index: db::DriveIndex, next_dir_id: &AtomicI64,
                  progress: &ScanProgress) -> Result<ScanResult> {
    // Phase 0 — media-appropriate walk (§7).
    progress.phase.store(0, Ordering::Relaxed);
    let media = detect_media(root);
    let walk = match media {
        MediaKind::Flash => flash_walk(root, progress)?,
        MediaKind::Rotational | MediaKind::Unknown => hdd_walk(root, progress)?,
    };
    let WalkOutput { mut files, dirs, symlinks_skipped } = walk;
    // Phase 0.5 — resolve the dir tree: existing dirs keep their ids (attr
    // refresh), new dirs draw fresh ids from the shared counter and are noted
    // into the index so their descendants and files resolve against them. Walk
    // order guarantees a parent resolves before its children need it. The root
    // (b"") is pre-seeded by `load_drive_index`; a `DriveIndex` built without
    // the loader (e.g. a fresh drive with no recorded dirs) has it noted here
    // so top-level entries resolve — never emitted as a `DirRecord` (the root
    // row is `ensure_root`'s job, not the dir batch's).
    if index.dir_id_of(b"").is_none() {
        index.note_dir(Vec::new(), next_dir_id.fetch_add(1, Ordering::Relaxed));
    }
    let dir_rows = resolve_dir_tree(root, dirs, &mut index, next_dir_id);
    // Phase 1 — stat: inode order on rotational media, walk order on flash.
    progress.phase.store(1, Ordering::Relaxed);
    if media != MediaKind::Flash { files.sort_by_key(|(_, ino, _)| *ino); }
    let mut seen: std::collections::HashSet<(i64, Vec<u8>)> = std::collections::HashSet::new();
    let mut survivors: Vec<ScanEntry> = Vec::new();
    let mut failed_stats: Vec<(Vec<u8>, String)> = Vec::new();
    for (abs, _ino, walk_idx) in files {
        // A failed stat mid-scan is downgraded to a per-file skip, not a
        // scan-aborting error (Finding 4): one vanished/unreadable file must
        // not cost the whole drive's remaining files their chance to be
        // backed up. Surfaced in `failed_stats`, which main folds into
        // `RunSummary.failed` — the exit code still reflects the loss.
        let meta = match std::fs::symlink_metadata(&abs) {
            Ok(m) => m,
            Err(e) => {
                let rel = rel_bytes(root, &abs);
                // still present in the walk — a stat failure is not a vanishing
                if let Some(key) = index.recorded_key(&rel) { seen.insert(key); }
                failed_stats.push((rel, e.to_string()));
                continue;
            }
        };
        progress.statted.fetch_add(1, Ordering::Relaxed);
        let rel = rel_bytes(root, &abs);
        if let Some(key) = index.recorded_key(&rel) { seen.insert(key); }
        let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
        // Skip filter before extent mapping (§7: survivors only).
        if index.mtime_of(&rel) == Some(mtime_ns) { continue; }
        // Every enumerated file's parent directory was walked (Phase 0.5) or is
        // the drive root (b"", pre-seeded), so it resolves here.
        let (parent_path, _name) = db::split_dir_name(&rel);
        let parent_dir = index.dir_id_of(parent_path).expect("walk order: file's parent dir resolved first");
        survivors.push(ScanEntry {
            rel_path: rel, abs_path: abs, parent_dir, size: meta.len(),
            attrs: Attrs { mode: meta.mode(), uid: Some(meta.uid()), gid: Some(meta.gid()),
                           mtime_ns, ctime_ns: meta.ctime() * 1_000_000_000 + meta.ctime_nsec() },
            ino: meta.ino(), sort_key: walk_idx, // provisional; replaced below
        });
    }
    // Phase 2 — extent-map survivors and sort. Flash: walk order, no probing (§7).
    progress.phase.store(2, Ordering::Relaxed);
    let strategy = if media == MediaKind::Flash { OrderStrategy::Walk } else {
        let samples: Vec<PathBuf> = survivors.iter().take(8).map(|e| e.abs_path.clone()).collect();
        extents::probe_strategy(&samples)
    };
    for (walk_idx, entry) in survivors.iter_mut().enumerate() {
        entry.sort_key = extents::sort_key(strategy, &entry.abs_path, entry.ino, walk_idx as u64);
        progress.mapped.fetch_add(1, Ordering::Relaxed);
    }
    survivors.sort_by_key(|e| e.sort_key);
    let vanished = index.vanished(&seen);
    progress.phase.store(3, Ordering::Relaxed);
    // Work-weight totals for progress (§ display).
    let total_bytes = survivors.iter().map(|e| e.size).sum();
    let total_work = survivors.iter().map(|e| FILE_FIXED_COST_BYTES + e.size).sum();
    Ok(ScanResult { to_ingest: survivors, dir_rows, vanished, symlinks_skipped, total_work, total_bytes,
        strategy, media, failed_stats })
}

/// Resolve every walked directory to a `db::DirRecord` in walk order: an
/// existing dir keeps its recorded id (attr refresh), a new dir draws a fresh
/// id from `next_dir_id` and is noted into `index` so its own children and
/// files resolve against it. Walk order guarantees each dir's parent is
/// already resolved (walked earlier, or the pre-seeded root b"").
fn resolve_dir_tree(root: &Path, dirs: Vec<PathBuf>, index: &mut db::DriveIndex,
                    next_dir_id: &AtomicI64) -> Vec<db::DirRecord> {
    let mut dir_rows: Vec<db::DirRecord> = Vec::with_capacity(dirs.len());
    for d in &dirs {
        let rel = rel_bytes(root, d);
        let (parent_path, name) = db::split_dir_name(&rel);
        let parent = index.dir_id_of(parent_path).expect("walk order: parent dir resolved first");
        let dir_id = index.dir_id_of(&rel).unwrap_or_else(|| {
            let id = next_dir_id.fetch_add(1, Ordering::Relaxed);
            index.note_dir(rel.clone(), id);
            id
        });
        dir_rows.push(db::DirRecord { dir_id, parent, name: name.to_vec(), attrs: dir_attrs_of(d) });
    }
    dir_rows
}

/// A directory's attrs from a fresh `symlink_metadata`, falling back to a
/// plausible 0o40755 when the stat fails (the dir vanished between walk and
/// resolve, or is unreadable) so its row and any children still record.
fn dir_attrs_of(dir: &Path) -> Attrs {
    std::fs::symlink_metadata(dir).map(|m| Attrs {
        mode: m.mode(), uid: Some(m.uid()), gid: Some(m.gid()),
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        ctime_ns: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
    }).unwrap_or(Attrs { mode: 0o40755, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 })
}

fn rel_bytes(root: &Path, abs: &Path) -> Vec<u8> {
    abs.strip_prefix(root).expect("walk stays under root").as_os_str().as_bytes().to_vec()
}

/// True iff every recorded path for a drive vanished in one scan (Finding 1c):
/// the belt-and-braces guard against `-d/--delete` racing an empty walk caused
/// by some failure this scan didn't already turn into a hard error. Requires
/// at least one previously-recorded path, so a drive with nothing recorded yet
/// never trips it.
pub fn deletes_look_catastrophic(vanished: usize, recorded: usize) -> bool {
    recorded > 0 && vanished == recorded
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn touch(dir: &std::path::Path, rel: &str, contents: &[u8]) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }
    /// Build a `DriveIndex` the way `main` does: seed a throwaway DB with one
    /// drive and these (path, mtime_ns) file rows (resolving each path's dir
    /// tree first), then load it back.
    fn index_of(entries: &[(&[u8], i64)]) -> db::DriveIndex {
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open_db(&tmp.path().join("t.sqlite")).unwrap();
        let d = db::register_drive(&conn, None, "x", None, None, false).unwrap();
        db::insert_hash(&conn, 1, &[7u8; 32], 1).unwrap();
        // Resolve each file's dir chain against a scratch index so its
        // ancestors get real rows and ids, mirroring a real scan.
        let mut idx = db::load_drive_index(&conn, d).unwrap();
        let next = AtomicI64::new(db::next_dir_id(&conn).unwrap());
        let mut dir_rows: Vec<db::DirRecord> = Vec::new();
        let attrs = Attrs { mode: 0o100644, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 };
        let mut file_rows: Vec<db::FileRow> = Vec::new();
        for (path, mtime_ns) in entries {
            let (dir_path, name) = db::split_dir_name(path);
            resolve_dir_chain(dir_path, &mut idx, &next, &mut dir_rows);
            file_rows.push(db::FileRow { id: 1, parent_dir: idx.dir_id_of(dir_path).unwrap(),
                name: name.to_vec(), attrs: Attrs { mtime_ns: *mtime_ns, ..attrs.clone() } });
        }
        db::upsert_dir_records(&conn, &dir_rows).unwrap();
        db::upsert_files(&conn, &file_rows).unwrap();
        db::load_drive_index(&conn, d).unwrap()
    }
    /// Assign fresh ids to any not-yet-resolved ancestor of `dir_path`,
    /// parents-first, pushing a `DirRecord` for each newly-created one.
    fn resolve_dir_chain(dir_path: &[u8], idx: &mut db::DriveIndex, next: &AtomicI64,
                         dir_rows: &mut Vec<db::DirRecord>) {
        if dir_path.is_empty() || idx.dir_id_of(dir_path).is_some() { return; }
        let (parent_path, name) = db::split_dir_name(dir_path);
        resolve_dir_chain(parent_path, idx, next, dir_rows);
        let parent = idx.dir_id_of(parent_path).unwrap();
        let dir_id = next.fetch_add(1, Ordering::Relaxed);
        idx.note_dir(dir_path.to_vec(), dir_id);
        dir_rows.push(db::DirRecord { dir_id, parent, name: name.to_vec(),
            attrs: Attrs { mode: 0o40755, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 } });
    }
    /// A fresh new-dir counter seeded past any dir_id the index already holds
    /// (mirroring `main`'s `AtomicI64::new(db::next_dir_id(&conn)?)`), so new
    /// dirs get non-colliding ids and re-scans still reuse recorded ones.
    fn counter_for(index: &db::DriveIndex) -> AtomicI64 {
        AtomicI64::new(index.max_dir_id().map_or(1, |m| m + 1))
    }
    #[test]
    fn media_kind_u8_round_trips() {
        for kind in [MediaKind::Rotational, MediaKind::Flash, MediaKind::Unknown] {
            assert_eq!(MediaKind::from_u8(kind as u8), kind);
        }
    }
    #[test]
    fn classify_media_distrusts_rotational_only_on_removable_usb() {
        // The bug: a removable USB flash stick (KINGSTON DT HyperX) reports
        // rotational=1 because the USB bridge passes no hint — classify Flash.
        assert_eq!(classify_media(true, true, true), MediaKind::Flash,
            "removable USB with a bogus rotational=1 is flash");
        // A genuine USB HDD in an enclosure (WD Passport) is NOT removable and
        // its rotational=1 is real — must stay Rotational, not regress to flash.
        assert_eq!(classify_media(true, false, true), MediaKind::Rotational,
            "fixed (non-removable) USB HDD trusts rotational=1");
        // Internal devices (not USB): trust rotational either way.
        assert_eq!(classify_media(false, false, true), MediaKind::Rotational);
        assert_eq!(classify_media(false, false, false), MediaKind::Flash);
        // A removable USB SSD reporting rotational=0 is flash too (both paths agree).
        assert_eq!(classify_media(true, true, false), MediaKind::Flash);
        // Edge: removable but NOT usb (e.g. a hot-swap SATA bay) trusts rotational —
        // that bus doesn't fake the hint, so removable alone must not force flash.
        assert_eq!(classify_media(false, true, true), MediaKind::Rotational,
            "removable non-USB (hot-swap bay) still trusts a real rotational=1");
    }
    #[test]
    fn scan_classifies_files_dirs_symlinks_and_vanished() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "a/one.txt", b"1");
        touch(dir.path(), "a/two.txt", b"22");
        std::fs::create_dir_all(dir.path().join("empty")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.path().join("link")).unwrap();
        // Index: two.txt already ingested (matching mtime), gone.txt vanished.
        let two_mtime = file_mtime_ns(&dir.path().join("a/two.txt"));
        let index = index_of(&[(b"a/two.txt", two_mtime), (b"gone.txt", 1)]);
        let next = counter_for(&index);
        let progress = ScanProgress::default();
        let r = scan_drive(dir.path(), index, &next, &progress).unwrap();
        let ingest_paths: Vec<&[u8]> = r.to_ingest.iter().map(|e| e.rel_path.as_slice()).collect();
        assert_eq!(ingest_paths, vec![b"a/one.txt".as_slice()], "skip honoured, symlink dropped");
        assert_eq!(r.symlinks_skipped, 1);
        let vanished_paths: Vec<&[u8]> = r.vanished.iter().map(|v| v.rel_path.as_slice()).collect();
        assert_eq!(vanished_paths, vec![b"gone.txt".as_slice()]);
        let dir_names: Vec<&[u8]> = r.dir_rows.iter().map(|d| d.name.as_slice()).collect();
        assert!(dir_names.contains(&b"a".as_slice()) && dir_names.contains(&b"empty".as_slice()));
        // one.txt lives directly under "a": its parent_dir matches a's record.
        let a_id = r.dir_rows.iter().find(|d| d.name == b"a").unwrap().dir_id;
        assert_eq!(r.to_ingest[0].parent_dir, a_id, "nested file's parent_dir matches its dir record");
        assert_eq!(r.total_work, crate::consts::FILE_FIXED_COST_BYTES + 1);
        assert_eq!(r.total_bytes, 1);
    }
    #[test]
    fn new_dirs_get_ids_from_the_counter_and_rescans_reuse_recorded_ids() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "sub/f.txt", b"1");
        // First scan: "sub" is new, so it draws an id at/above the seed.
        let seed = 500;
        let next = AtomicI64::new(seed);
        let first = scan_drive(dir.path(), db::DriveIndex::default(), &next, &ScanProgress::default()).unwrap();
        let sub = first.dir_rows.iter().find(|d| d.name == b"sub").unwrap();
        assert!(sub.dir_id >= seed, "a new dir's id comes from the shared counter");
        // Re-scan with an index that already knows the root and "sub" (as the
        // loader would): sub's id is reused, and the counter is not advanced.
        let mut index = db::DriveIndex::default();
        index.note_dir(Vec::new(), 1);
        index.note_dir(b"sub".to_vec(), sub.dir_id);
        let next2 = AtomicI64::new(9_000);
        let second = scan_drive(dir.path(), index, &next2, &ScanProgress::default()).unwrap();
        let sub2 = second.dir_rows.iter().find(|d| d.name == b"sub").unwrap();
        assert_eq!(sub2.dir_id, sub.dir_id, "a recorded dir keeps its id on re-scan");
        assert_eq!(next2.load(Ordering::Relaxed), 9_000, "counter untouched when no new dirs appear");
    }
    #[test]
    fn changed_mtime_reingests() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "f.txt", b"x");
        let index = index_of(&[(b"f.txt", file_mtime_ns(&dir.path().join("f.txt")) - 1)]);
        let next = counter_for(&index);
        let r = scan_drive(dir.path(), index, &next, &ScanProgress::default()).unwrap();
        assert_eq!(r.to_ingest.len(), 1, "stale mtime → reprocess");
        assert!(r.vanished.is_empty(), "present-but-changed is not vanished");
    }
    fn file_mtime_ns(p: &std::path::Path) -> i64 {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).unwrap();
        m.mtime() * 1_000_000_000 + m.mtime_nsec()
    }
    #[test]
    fn media_detection_never_panics_and_walker_matches_walkdir() {
        let dir = tempfile::tempdir().unwrap();
        // tmpfs has no block device: Unknown (or Rotational/Flash on odd CI) — just must not panic.
        let _ = detect_media(dir.path());
        // The layout-aware walker finds exactly the same entries as walkdir.
        touch(dir.path(), "x/deep/one", b"1");
        touch(dir.path(), "y/two", b"2");
        std::fs::create_dir_all(dir.path().join("z-empty")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.path().join("x/link")).unwrap();
        let out = hdd_walk(dir.path(), &ScanProgress::default()).unwrap();
        let mut got: Vec<_> = out.files.iter().map(|(p, _, _)| p.clone()).collect();
        got.sort();
        assert_eq!(got, vec![dir.path().join("x/deep/one"), dir.path().join("y/two")]);
        assert_eq!(out.symlinks_skipped, 1);
        assert_eq!(out.dirs.len(), 4, "x, x/deep, y, z-empty");
    }
    #[test]
    fn vanishing_mid_scan_is_a_per_file_skip_not_fatal() {
        // A file that disappears between the walk (dirent listing) and the
        // stat phase must not abort the whole drive's scan (Finding 4):
        // downgrade to a per-file failed_stats entry, keep going. A many-file
        // directory plus a background deleter gives the race a wide window
        // without needing to hook scan_drive's internals.
        let dir = tempfile::tempdir().unwrap();
        for i in 0..200 { touch(dir.path(), &format!("f{i:03}.txt"), b"1"); }
        let gone = dir.path().join("f199.txt");
        let deleter = std::thread::spawn(move || { let _ = std::fs::remove_file(&gone); });
        let next = AtomicI64::new(1);
        let r = scan_drive(dir.path(), db::DriveIndex::default(), &next, &ScanProgress::default()).unwrap();
        deleter.join().unwrap();
        // Whichever way the race falls, the scan must complete without error,
        // and any vanished-mid-scan file must show up as a failed stat, never
        // as a fatal error or a silently dropped file.
        let total = r.to_ingest.len() + r.failed_stats.len();
        assert!(total == 200 || total == 199, "either it stated fine or was caught as a failed stat: {total}");
        assert!(r.failed_stats.iter().all(|(p, _)| p == b"f199.txt"));
    }
    #[test]
    fn unreadable_root_is_fatal() {
        if unsafe { libc::geteuid() } == 0 { return; } // root ignores permission bits
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "ok.txt", b"1");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let next = AtomicI64::new(1);
        let result = scan_drive(dir.path(), db::DriveIndex::default(), &next, &ScanProgress::default());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "an unreadable root must fail the whole scan, not return an empty walk");
    }
    #[test]
    fn deletes_look_catastrophic_requires_full_loss_of_a_nonempty_set() {
        assert!(deletes_look_catastrophic(5, 5), "all recorded paths vanished");
        assert!(!deletes_look_catastrophic(4, 5), "partial vanishing is normal churn");
        assert!(!deletes_look_catastrophic(0, 5), "nothing vanished");
        assert!(!deletes_look_catastrophic(0, 0), "nothing recorded yet: never catastrophic");
    }
    #[test]
    fn unreadable_subdir_skips_not_fatal() {
        if unsafe { libc::geteuid() } == 0 { return; } // root ignores permission bits
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "ok.txt", b"1");
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        touch(&locked, "hidden.txt", b"2");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let progress = ScanProgress::default();
        let next = AtomicI64::new(1);
        let result = scan_drive(dir.path(), db::DriveIndex::default(), &next, &progress);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = result.unwrap();
        let ingest_paths: Vec<&[u8]> = r.to_ingest.iter().map(|e| e.rel_path.as_slice()).collect();
        assert_eq!(ingest_paths, vec![b"ok.txt".as_slice()]);
        assert!(progress.skipped_dirs.load(Ordering::Relaxed) >= 1);
    }
}
