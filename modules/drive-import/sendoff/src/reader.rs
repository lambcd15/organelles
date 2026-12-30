//! Per-drive reader thread (§8): two-file fadvise window, read + hash
//! colocated, dedup via the shared index, byte-budget backpressure.

use crate::consts::{
    BUFFER_BUDGET_BYTES, CHUNK_BYTES, READAHEAD_HIT_STREAK_SHRINK, READAHEAD_WINDOW_MAX_BYTES,
    READAHEAD_WINDOW_MIN_BYTES, SMALL_FILE_THRESHOLD_BYTES,
};
use crate::db;
use crate::dedup::DedupIndex;
use crate::fadvise::{fadvise_dontneed, fadvise_sequential, fadvise_willneed};
use crate::progress::{self, Progress};
use crate::scan::{self, ScanEntry};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// AIMD controller for the §8 adaptive readahead window: a miss (the reader
/// outran its hints) doubles the window up to the ceiling; a run of
/// `READAHEAD_HIT_STREAK_SHRINK` consecutive hits decays it multiplicatively
/// toward the floor. Pure state machine — probe result in, target depth out —
/// so it is tested without touching a disk.
pub struct ReadaheadController { window_bytes: u64, hit_streak: u32 }

impl Default for ReadaheadController {
    fn default() -> Self { Self::new() }
}

impl ReadaheadController {
    pub fn new() -> Self { Self { window_bytes: READAHEAD_WINDOW_MIN_BYTES, hit_streak: 0 } }
    /// Feed one cache-probe result: `hit` = the kernel already had the page.
    pub fn on_probe(&mut self, hit: bool) {
        if hit {
            self.hit_streak += 1;
            if self.hit_streak >= READAHEAD_HIT_STREAK_SHRINK {
                self.window_bytes = (self.window_bytes / 2).max(READAHEAD_WINDOW_MIN_BYTES);
                self.hit_streak = 0;
            }
        } else {
            self.window_bytes = (self.window_bytes * 2).min(READAHEAD_WINDOW_MAX_BYTES);
            self.hit_streak = 0;
        }
    }
    pub fn window_bytes(&self) -> u64 { self.window_bytes }
}

/// Windowed readahead-hint bookkeeping (§8): tracks which entries have been
/// hinted-but-not-yet-processed, so `hinted_bytes` only ever counts sizes it
/// actually added. `ra_idx` is the next entry not yet hinted; entry 0 is read
/// immediately and is never hinted, so the cursor starts at 1.
struct WindowBook { ra_idx: usize, hinted_bytes: u64 }

impl WindowBook {
    fn new() -> Self { Self { ra_idx: 1, hinted_bytes: 0 } }
    /// Hint entries starting at `ra_idx` while `hinted_bytes` stays under
    /// `window_bytes` and the cursor stays within `READAHEAD_WINDOW_MAX_FILES`
    /// of the current position `i` (the file-count cap that bounds hint spam
    /// on tiny-file forests). `hint` is called once per newly-hinted entry,
    /// in order, with that entry's size — the caller issues the actual
    /// `fadvise_willneed` there, keeping this struct disk-free and testable.
    fn extend(&mut self, entries: &[ScanEntry], i: usize, window_bytes: u64, mut hint: impl FnMut(&ScanEntry)) {
        // saturating_sub: under a degenerate window (< one entry) the cursor
        // can lag behind `i`, and a plain subtraction would underflow. A real
        // window (≥ READAHEAD_WINDOW_MIN_BYTES) always keeps ra_idx > i.
        while self.ra_idx < entries.len()
            && self.hinted_bytes < window_bytes
            && self.ra_idx.saturating_sub(i) <= crate::consts::READAHEAD_WINDOW_MAX_FILES
        {
            let next = &entries[self.ra_idx];
            hint(next);
            self.hinted_bytes += next.size;
            self.ra_idx += 1;
        }
    }
    /// Entry `i` has now been processed: drop its size from `hinted_bytes`
    /// only if it was actually hinted — never for entry 0 (hinting starts at
    /// index 1), and never for an entry the cursor hasn't reached yet under a
    /// small window.
    fn advance(&mut self, i: usize, size: u64) {
        if i >= 1 && i < self.ra_idx {
            self.hinted_bytes = self.hinted_bytes.saturating_sub(size);
        }
    }
}

/// `preadv2(RWF_NOWAIT)` cache probe of `path`'s first block (§8): `Some(true)`
/// means the page was already resident (including a 0-size file, trivially
/// cached), `Some(false)` a genuine miss (`EAGAIN`), and `None` "no signal" —
/// any other error is unrelated to caching and must not drive window growth.
#[cfg(target_os = "linux")]
fn probe_cached(path: &std::path::Path) -> Option<bool> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let rc = unsafe { libc::preadv2(file.as_raw_fd(), &iov, 1, 0, libc::RWF_NOWAIT) };
    if rc >= 0 {
        Some(true)
    } else {
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno == Some(libc::EAGAIN) { Some(false) } else { None }
    }
}
#[cfg(not(target_os = "linux"))]
fn probe_cached(_path: &std::path::Path) -> Option<bool> { None }

/// The channel protocol between readers and the content-sync task (§9). Every
/// file op carries its already-resolved `parent_dir` (the scanner assigned it)
/// alongside the full `rel_path` the storage layer needs for the symlink farm,
/// so the sync task writes rows without resolving anything.
pub enum FileOp {
    Dup { id: i64, hash_hex: String, rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: db::Attrs, abs_path: std::path::PathBuf, size: u64 },
    New { id: i64, hash_hex: String, rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: db::Attrs, bytes: Vec<u8> },
    NewStream {
        id: i64,
        hash: blake3::Hash,
        hash_hex: String,
        rel_path: Vec<u8>,
        parent_dir: i64,
        drive_id: i64,
        attrs: db::Attrs,
        abs_path: std::path::PathBuf,
        size: u64,
    },
    Delete { drive_id: i64, parent_dir: i64, rel_path: Vec<u8> },
    DirBatch { rows: Vec<db::DirRecord> },
    DriveDone { drive_id: i64 },
}

pub struct ReaderCtx {
    pub drive_id: i64,
    pub entries: Vec<scan::ScanEntry>,
    pub index: Arc<Mutex<DedupIndex>>,
    pub tx: tokio::sync::mpsc::Sender<FileOp>,
    pub budget: Arc<tokio::sync::Semaphore>,
    pub rt: tokio::runtime::Handle,
    pub progress: Arc<Progress>,                  // global counters + repaint
    pub drive_progress: Arc<progress::DriveProgress>, // this drive's row
    pub stop: Arc<AtomicBool>,                     // Ctrl-C: checked between files (§3)
}

/// Spawn one OS thread per drive (§3). Returns files it failed to read.
pub fn spawn_reader(ctx: ReaderCtx) -> std::thread::JoinHandle<Vec<(Vec<u8>, String)>> {
    std::thread::spawn(move || run_reader(ctx))
}

fn run_reader(ctx: ReaderCtx) -> Vec<(Vec<u8>, String)> {
    let dp = &ctx.drive_progress;
    let mut failed: Vec<(Vec<u8>, String)> = Vec::new();
    let mut stopped_early = false;
    let mut controller = ReadaheadController::new();
    let mut window = WindowBook::new();
    for (i, entry) in ctx.entries.iter().enumerate() {
        if ctx.stop.load(Relaxed) { stopped_early = true; break; } // Ctrl-C: stop cleanly between files (§3)
        // Probe before touching this file's own bytes: the first file has had
        // no chance for anything to prefetch it, so it always counts as a hit
        // (§8). Hints extend BEFORE the dedup/budget/send step below, using
        // only pre-acquire state — never after a send — so a blocked
        // `acquire_budget` this iteration cannot trigger deeper readahead
        // into an already-stalled pipeline (§8 stalled-pipeline rule).
        let hit = if i == 0 { true } else { probe_cached(&entry.abs_path).unwrap_or(true) };
        controller.on_probe(hit);
        window.extend(&ctx.entries, i, controller.window_bytes(), |e| fadvise_willneed(&e.abs_path));
        *dp.current_file.lock().unwrap() = (entry.rel_path.clone(), entry.size);
        let outcome = if entry.size <= SMALL_FILE_THRESHOLD_BYTES {
            process_small(&ctx, entry)
        } else {
            process_large(&ctx, entry)
        };
        window.advance(i, entry.size); // this entry has now been passed
        // Per-file bookkeeping: counters, failures. The ↓ rate EMA is fed by
        // the UI's per-frame sampler over `bytes_read`, not from here.
        match outcome {
            Ok(read_bytes) => {
                dp.done_bytes.fetch_add(read_bytes, Relaxed);
                dp.done_files.fetch_add(1, Relaxed);
                ctx.progress.seen_bytes.fetch_add(read_bytes, Relaxed);
            }
            Err(msg) => {
                ctx.progress.errors.fetch_add(1, Relaxed);
                let path = String::from_utf8_lossy(&entry.rel_path);
                progress::error_note(&ctx.progress, format!("{path}: {msg}"));
                failed.push((entry.rel_path.clone(), msg));
            }
        }
        ctx.progress.repaint.notify_one();
    }
    // Signal completion so the sync task can mark the drive done (§9) — but
    // only on a natural finish (Finding 8): a stop-flag break leaves the
    // drive genuinely mid-flight, and sending DriveDone here would mark it
    // 'done' in the DB even though entries remain unread, which `--status`
    // would then report dishonestly.
    if !stopped_early {
        let _ = ctx.rt.block_on(ctx.tx.send(FileOp::DriveDone { drive_id: ctx.drive_id }));
        dp.finished.store(true, Relaxed);
    }
    failed
}

/// Small file (§8): whole read → evict pages → hash → Dup or New with bytes.
fn process_small(ctx: &ReaderCtx, entry: &ScanEntry) -> Result<u64, String> {
    let bytes = std::fs::read(&entry.abs_path).map_err(|e| e.to_string())?;
    fadvise_dontneed(&entry.abs_path); // bytes live on the heap now
    ctx.drive_progress.bytes_read.fetch_add(bytes.len() as u64, Relaxed); // sub-second file: per-file is fine here
    let hash = blake3::hash(&bytes);
    let (id, is_new) = ctx.index.lock().unwrap().lookup_or_assign(hash);
    let size = bytes.len() as u64;
    let op = if is_new {
        ctx.progress.unique_bytes.fetch_add(size, Relaxed);
        acquire_budget(ctx, size);
        ctx.progress.queue_used_bytes.fetch_add(size.min(BUFFER_BUDGET_BYTES), Relaxed);
        ctx.progress.queue_used_files.fetch_add(1, Relaxed);
        FileOp::New {
            id,
            hash_hex: hash.to_hex().to_string(),
            rel_path: entry.rel_path.clone(),
            parent_dir: entry.parent_dir,
            drive_id: ctx.drive_id,
            attrs: entry.attrs.clone(),
            bytes,
        }
    } else {
        ctx.drive_progress
            .deduped_work
            .fetch_add(crate::consts::FILE_FIXED_COST_BYTES + size, Relaxed);
        FileOp::Dup {
            id,
            hash_hex: hash.to_hex().to_string(),
            rel_path: entry.rel_path.clone(),
            parent_dir: entry.parent_dir,
            drive_id: ctx.drive_id,
            attrs: entry.attrs.clone(),
            abs_path: entry.abs_path.clone(),
            size,
        }
    };
    ctx.rt.block_on(ctx.tx.send(op)).map_err(|_| "sync task gone".to_string())?;
    Ok(size)
}

/// Large file (§8): sequential readahead, stream-hash; dup → evict, new →
/// leave cached for the sync task's verified re-read.
fn process_large(ctx: &ReaderCtx, entry: &ScanEntry) -> Result<u64, String> {
    fadvise_sequential(&entry.abs_path);
    let mut file = std::fs::File::open(&entry.abs_path).map_err(|e| e.to_string())?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
        ctx.drive_progress.bytes_read.fetch_add(n as u64, Relaxed);
    }
    let hash = hasher.finalize();
    let (id, is_new) = ctx.index.lock().unwrap().lookup_or_assign(hash);
    let op = if is_new {
        ctx.progress.unique_bytes.fetch_add(total, Relaxed);
        // min(size, budget): over-budget files serialise instead of deadlocking (§8).
        acquire_budget(ctx, total);
        ctx.progress.queue_used_bytes.fetch_add(total.min(BUFFER_BUDGET_BYTES), Relaxed);
        ctx.progress.queue_used_files.fetch_add(1, Relaxed);
        FileOp::NewStream {
            id,
            hash,
            hash_hex: hash.to_hex().to_string(),
            rel_path: entry.rel_path.clone(),
            parent_dir: entry.parent_dir,
            drive_id: ctx.drive_id,
            attrs: entry.attrs.clone(),
            abs_path: entry.abs_path.clone(),
            size: total,
        }
    } else {
        fadvise_dontneed(&entry.abs_path); // duplicate: content not needed again
        ctx.drive_progress
            .deduped_work
            .fetch_add(crate::consts::FILE_FIXED_COST_BYTES + total, Relaxed);
        FileOp::Dup {
            id,
            hash_hex: hash.to_hex().to_string(),
            rel_path: entry.rel_path.clone(),
            parent_dir: entry.parent_dir,
            drive_id: ctx.drive_id,
            attrs: entry.attrs.clone(),
            abs_path: entry.abs_path.clone(),
            size: total,
        }
    };
    ctx.rt.block_on(ctx.tx.send(op)).map_err(|_| "sync task gone".to_string())?;
    Ok(total)
}

/// Acquire min(n, budget) permits, forgetting them; the sync task releases by
/// add_permits after the storage write (forget/add is the owned-permit pattern
/// for cross-task release).
fn acquire_budget(ctx: &ReaderCtx, n: u64) {
    let permits = n.min(BUFFER_BUDGET_BYTES) as u32;
    let permit = ctx
        .rt
        .block_on(ctx.budget.clone().acquire_many_owned(permits))
        .expect("budget semaphore never closed");
    permit.forget();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use proptest::prelude::*;
    use crate::consts::{READAHEAD_HIT_STREAK_SHRINK, READAHEAD_WINDOW_MAX_BYTES, READAHEAD_WINDOW_MIN_BYTES};
    fn synthetic_entries(sizes: &[u64]) -> Vec<ScanEntry> {
        sizes.iter().map(|&size| ScanEntry {
            rel_path: Vec::new(), abs_path: PathBuf::new(), parent_dir: 0, size,
            attrs: crate::db::Attrs { mode: 0, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 },
            ino: 0, sort_key: 0,
        }).collect()
    }
    /// Reference sum of sizes of entries hinted but not yet processed: entry
    /// 0 is never hinted, so the range starts at `max(i, 1)`; it ends at
    /// `ra_idx`, the cursor's next-to-hint position. The ground truth
    /// `hinted_bytes` must equal this at every step (Part 1a: the bug
    /// undercounted by entry 0's size, permanently over-hinting for the rest
    /// of the run).
    fn expected_hinted_bytes(entries: &[ScanEntry], i: usize, ra_idx: usize) -> u64 {
        // Clamp: a degenerate window (too small to ever hint) leaves the
        // cursor behind `i`, where the hinted-but-unprocessed set is empty.
        entries[i.max(1).min(ra_idx)..ra_idx].iter().map(|e| e.size).sum()
    }
    #[test]
    fn window_book_hinted_bytes_matches_reference_on_fixed_sequence() {
        // A regression case shaped exactly like the bug: window wide enough to
        // hint several entries ahead of entry 0, which is itself never hinted.
        let entries = synthetic_entries(&[100, 200, 300, 400, 500, 600]);
        let mut window = WindowBook::new();
        for i in 0..entries.len() {
            window.extend(&entries, i, 1_000_000, |_| {});
            assert_eq!(window.hinted_bytes, expected_hinted_bytes(&entries, i, window.ra_idx),
                "hinted_bytes must match the reference sum before processing entry {i}");
            window.advance(i, entries[i].size);
        }
        assert_eq!(window.hinted_bytes, 0, "nothing left hinted once every entry is processed");
    }
    proptest! {
        #[test]
        fn window_book_invariant_holds_for_arbitrary_sizes_and_windows(
            sizes in proptest::collection::vec(0u64..10_000, 0..40),
            window_bytes in 0u64..20_000,
        ) {
            let entries = synthetic_entries(&sizes);
            let mut window = WindowBook::new();
            for i in 0..entries.len() {
                window.extend(&entries, i, window_bytes, |_| {});
                prop_assert_eq!(window.hinted_bytes, expected_hinted_bytes(&entries, i, window.ra_idx),
                    "hinted_bytes must equal the sum of sizes in (i, ra_idx) at every step");
                window.advance(i, entries[i].size);
            }
            prop_assert_eq!(window.hinted_bytes, 0, "fully drained once every entry has been processed");
        }
    }
    #[test]
    fn readahead_controller_starts_at_floor() {
        let ctl = ReadaheadController::new();
        assert_eq!(ctl.window_bytes(), READAHEAD_WINDOW_MIN_BYTES);
    }
    #[test]
    fn readahead_controller_miss_doubles_and_caps_at_ceiling() {
        let mut ctl = ReadaheadController::new();
        ctl.on_probe(false);
        assert_eq!(ctl.window_bytes(), READAHEAD_WINDOW_MIN_BYTES * 2);
        // Repeated misses double until the ceiling, then stay capped.
        for _ in 0..10 {
            ctl.on_probe(false);
        }
        assert_eq!(ctl.window_bytes(), READAHEAD_WINDOW_MAX_BYTES);
    }
    #[test]
    fn readahead_controller_hit_streak_halves_and_floors() {
        let mut ctl = ReadaheadController::new();
        ctl.on_probe(false); // grow off the floor so the halving is observable
        ctl.on_probe(false);
        let grown = ctl.window_bytes();
        assert!(grown > READAHEAD_WINDOW_MIN_BYTES);
        for _ in 0..(READAHEAD_HIT_STREAK_SHRINK - 1) {
            ctl.on_probe(true);
            assert_eq!(ctl.window_bytes(), grown, "no shrink before the full streak");
        }
        ctl.on_probe(true); // the STREAK_SHRINK-th consecutive hit
        assert_eq!(ctl.window_bytes(), (grown / 2).max(READAHEAD_WINDOW_MIN_BYTES));
    }
    #[test]
    fn readahead_controller_hit_streak_resets_on_miss() {
        let mut ctl = ReadaheadController::new();
        ctl.on_probe(false);
        ctl.on_probe(false);
        let grown = ctl.window_bytes();
        for _ in 0..(READAHEAD_HIT_STREAK_SHRINK - 1) {
            ctl.on_probe(true);
        }
        ctl.on_probe(false); // interleaved miss resets the streak and doubles again
        assert_eq!(ctl.window_bytes(), (grown * 2).min(READAHEAD_WINDOW_MAX_BYTES));
        for _ in 0..READAHEAD_HIT_STREAK_SHRINK {
            ctl.on_probe(true);
        }
        assert_eq!(ctl.window_bytes(), ((grown * 2).min(READAHEAD_WINDOW_MAX_BYTES) / 2).max(READAHEAD_WINDOW_MIN_BYTES),
            "streak must restart from zero after a miss, not continue counting");
    }
    #[test]
    fn readahead_controller_floors_at_min_without_growth() {
        let mut ctl = ReadaheadController::new();
        for _ in 0..READAHEAD_HIT_STREAK_SHRINK {
            ctl.on_probe(true);
        }
        assert_eq!(ctl.window_bytes(), READAHEAD_WINDOW_MIN_BYTES, "already at floor, hits keep it there");
    }
    #[test]
    fn reader_classifies_new_dup_and_stream() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"same").unwrap();
        std::fs::write(dir.path().join("b"), b"same").unwrap(); // dup of a
        std::fs::write(dir.path().join("c"), b"other").unwrap();
        let next = std::sync::atomic::AtomicI64::new(1);
        let scanned = crate::scan::scan_drive(dir.path(), crate::db::DriveIndex::default(), &next,
            &crate::scan::ScanProgress::default()).unwrap();
        let index = Arc::new(Mutex::new(crate::dedup::DedupIndex::empty(0)));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let progress = Arc::new(crate::progress::Progress::new(vec![crate::progress::DriveProgress::new(
            "t",
            Arc::new(Default::default()),
        )]));
        let drive_progress = progress.drives[0].clone();
        let handle = spawn_reader(ReaderCtx {
            drive_id: 1,
            entries: scanned.to_ingest,
            index,
            tx,
            budget,
            rt: rt.handle().clone(),
            progress,
            drive_progress,
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        let failed = handle.join().unwrap();
        assert!(failed.is_empty());
        // Collect ops: 2 New/Dup for "same", 1 New for "other", then DriveDone.
        let mut news = 0;
        let mut dups = 0;
        let mut done = false;
        while let Ok(op) = rx.try_recv() {
            match op {
                FileOp::New { .. } => news += 1,
                FileOp::Dup { .. } => dups += 1,
                FileOp::DriveDone { drive_id } => {
                    assert_eq!(drive_id, 1);
                    done = true;
                }
                _ => {}
            }
        }
        assert_eq!((news, dups), (2, 1), "one content dup across a/b");
        assert!(done, "DriveDone sent last");
    }
    #[test]
    fn stop_flag_break_never_sends_drive_done() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"one").unwrap();
        std::fs::write(dir.path().join("b"), b"two").unwrap();
        let next = std::sync::atomic::AtomicI64::new(1);
        let scanned = crate::scan::scan_drive(dir.path(), crate::db::DriveIndex::default(), &next,
            &crate::scan::ScanProgress::default()).unwrap();
        let index = Arc::new(Mutex::new(crate::dedup::DedupIndex::empty(0)));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let progress = Arc::new(crate::progress::Progress::new(vec![crate::progress::DriveProgress::new(
            "t",
            Arc::new(Default::default()),
        )]));
        let drive_progress = progress.drives[0].clone();
        // Stop is already set before the reader even starts: it must break
        // immediately on the first entry and never send DriveDone (Finding 8),
        // leaving the drive genuinely mid-flight (in_progress in the DB).
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let handle = spawn_reader(ReaderCtx {
            drive_id: 1,
            entries: scanned.to_ingest,
            index,
            tx,
            budget,
            rt: rt.handle().clone(),
            progress,
            drive_progress: drive_progress.clone(),
            stop,
        });
        let failed = handle.join().unwrap();
        assert!(failed.is_empty());
        assert!(rx.try_recv().is_err(), "no ops at all, and specifically no DriveDone");
        assert!(!drive_progress.finished.load(Relaxed), "drive must not read as finished");
    }
    /// Builds a minimal `ReaderCtx` for calling `process_large`/`process_small`
    /// directly (bypassing `spawn_reader`'s per-file loop), so a test can
    /// observe `drive_progress.bytes_read` in isolation.
    fn test_ctx(rt: &tokio::runtime::Runtime) -> (ReaderCtx, tokio::sync::mpsc::Receiver<FileOp>) {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let progress = Arc::new(crate::progress::Progress::new(vec![crate::progress::DriveProgress::new(
            "t",
            Arc::new(Default::default()),
        )]));
        let drive_progress = progress.drives[0].clone();
        let ctx = ReaderCtx {
            drive_id: 1,
            entries: Vec::new(),
            index: Arc::new(Mutex::new(crate::dedup::DedupIndex::empty(0))),
            tx,
            budget: Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize)),
            rt: rt.handle().clone(),
            progress,
            drive_progress,
            stop: Arc::new(AtomicBool::new(false)),
        };
        (ctx, rx)
    }
    #[test]
    fn process_large_advances_bytes_read_incrementally_during_the_stream() {
        // A file spanning many chunks, run on a background thread while this
        // test polls `bytes_read`: a bulk completion-time increment would
        // show 0 right up until the very last poll, never an intermediate
        // value strictly between 0 and the total. Large enough (~320 chunks)
        // that the read takes long enough for the poll loop to reliably
        // observe a mid-stream snapshot even on a fast tmpfs.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (ctx, _rx) = test_ctx(&rt);
        let dir = tempfile::tempdir().unwrap();
        let total_size = CHUNK_BYTES as u64 * 320 + 1234;
        let path = dir.path().join("big");
        std::fs::write(&path, vec![7u8; total_size as usize]).unwrap();
        let entry = ScanEntry {
            rel_path: b"big".to_vec(), abs_path: path, parent_dir: 0, size: total_size,
            attrs: crate::db::Attrs { mode: 0, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 },
            ino: 0, sort_key: 0,
        };
        let dp = ctx.drive_progress.clone();
        let handle = std::thread::spawn(move || process_large(&ctx, &entry));
        let mut saw_intermediate = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !handle.is_finished() && std::time::Instant::now() < deadline {
            let seen = dp.bytes_read.load(Relaxed);
            if seen > 0 && seen < total_size {
                saw_intermediate = true;
                break;
            }
        }
        let result = handle.join().unwrap();
        assert_eq!(result.unwrap(), total_size);
        assert_eq!(dp.bytes_read.load(Relaxed), total_size, "final count must equal the whole file");
        assert!(saw_intermediate, "bytes_read must advance chunk-by-chunk, not jump straight from 0 to total");
    }
    #[test]
    fn process_small_adds_bytes_read_once_by_the_full_file_size() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (ctx, _rx) = test_ctx(&rt);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small");
        std::fs::write(&path, b"small file contents").unwrap();
        let entry = ScanEntry {
            rel_path: b"small".to_vec(), abs_path: path, parent_dir: 0, size: 19,
            attrs: crate::db::Attrs { mode: 0, uid: None, gid: None, mtime_ns: 0, ctime_ns: 0 },
            ino: 0, sort_key: 0,
        };
        let result = process_small(&ctx, &entry).unwrap();
        assert_eq!(result, 19);
        assert_eq!(ctx.drive_progress.bytes_read.load(Relaxed), 19);
    }
}
