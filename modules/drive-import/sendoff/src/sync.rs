//! Content-sync task (§9): the single serialisation point for storage writes
//! and DB inserts. Group commit: rename a batch's parts to their final names,
//! then one DB transaction — no blob fsync anywhere: destination blob
//! durability is not enforced (rsync/rclone/sftp all default to no
//! destination fsync). The pushed DB confirms content that was written and
//! acked, and recovery already tolerates a destination power cut losing its
//! writeback window (sidecar-validated DB, unclean-shutdown tail
//! verification).
//!
//! New-file blob writes and committed-dup symlinks dispatch concurrently into
//! a bounded in-flight set (`SYNC_INFLIGHT_FILES`); `NewStream`, parked dups,
//! deletes and directory batches stay serial — see the concurrent-dispatch
//! doc comments on `dispatch`/`commit_group` for the drain invariant that
//! keeps this safe.
//!
//! Whole-task-aborts-on-storage-error is a deliberate v1 trade-off: any
//! storage/DB error propagates out of `run_content_sync` rather than being
//! isolated per file. Orphaned `.part` files left behind by an aborted run
//! or a failed verify are not cleaned up by anyone yet — a future GC pass.

use crate::consts::{
    BUFFER_BUDGET_BYTES, COMMIT_INFLIGHT_OPS, FILE_FIXED_COST_BYTES, GROUP_MAX_BYTES,
    GROUP_MAX_FILES, UPLOAD_CHUNK_BYTES, UPLOAD_INFLIGHT_REQUESTS,
};
use crate::db::{Attrs, FileRow};
use crate::error::{Error, Result};
use crate::progress::Progress;
use crate::reader::FileOp;
use crate::storage::{hex_of, Storage};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::error::TryRecvError;

pub struct SyncCtx {
    pub rx: tokio::sync::mpsc::Receiver<FileOp>,
    pub storage: Arc<dyn Storage>,
    pub conn: Arc<Mutex<rusqlite::Connection>>,
    pub budget: Arc<tokio::sync::Semaphore>,
    pub startup_max_id: i64,
    pub progress: Arc<Progress>,
    pub pending_rows: Arc<std::sync::atomic::AtomicU64>, // DB-sync trigger feed (§10)
    pub labels: HashMap<i64, String>,                    // drive_id → label (symlink roots)
    /// Suspect-state store inventory (§11): hash-hex → blob size for every
    /// final blob already on the target, loaded by `load_store_inventory`
    /// when the run starts in a suspect state. `None` on warm runs — no
    /// lookup, no cost. A hit at the expected size skips that upload.
    pub inventory: Option<HashMap<String, u64>>,
}

#[derive(Default)]
pub struct SyncStats {
    pub files_uploaded: u64,
    pub files_deduped: u64,
    pub deleted: u64,
    /// Blobs the §11 store inventory confirmed already final on the target,
    /// so their upload was skipped outright — a subset of `files_uploaded`
    /// (each adopted file still completes through the normal group commit).
    pub blobs_adopted: u64,
    /// Original paths whose content changed between the reader hashing them
    /// and the sync task's re-hash-on-upload (Finding 4, §9 NewStream
    /// mismatch): never silent — surfaced in `RunSummary.changed_files`.
    pub changed_files: Vec<Vec<u8>>,
    /// Content ids whose `hashes.refs` reached 0 during this run (deletes and
    /// changed-file REPLACEs) — reclaim candidates (§6). Main removes their
    /// blobs after this task drains, re-checking refs first: a later Dup can
    /// revive an id, so hitting 0 mid-run is a candidacy, not a verdict.
    pub reclaim_candidates: Vec<i64>,
}

/// A dup that arrived before its blob's `New`/`NewStream` committed.
/// `abs_path` is another copy of the same content — the §9 retry source if
/// the blob's own upload turns out to have changed underneath the reader.
struct ParkedDup { rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: Attrs, abs_path: std::path::PathBuf, size: u64 }

/// One id's state while its upload hasn't yet committed (§9 blob-state map).
#[derive(Default)]
struct BlobState { parked: Vec<ParkedDup> }

/// A part file written this group, awaiting rename to its final name at
/// commit. The write's own handle is already closed by the time this exists
/// (§9 concurrent dispatch: the spawned future closes it before reporting
/// completion) — the rename is the only commit-time storage op on this path
/// (no fsync: destination blob durability is not enforced).
struct PendingPart { part: std::path::PathBuf, final_path: std::path::PathBuf, mtime_ns: i64 }

/// What a concurrently-dispatched op contributes once it completes — applied
/// to the loop-owned `Group`/`BlobState` map only when reaped in the main
/// loop (§9 concurrent dispatch item 2: group mutation never happens inside
/// the spawned future itself, so no locks are needed around it).
enum CompletedOp {
    PartWritten {
        id: i64,
        hash: [u8; 32],
        size: u64,
        rel_path: Vec<u8>,
        parent_dir: i64,
        drive_id: i64,
        attrs: Attrs,
        part: std::path::PathBuf,
        final_path: std::path::PathBuf,
        budget_release: u64,
    },
    Linked { id: i64, drive_id: i64, rel_path: Vec<u8>, parent_dir: i64, attrs: Attrs },
}

/// One queued file in the open group: the pre-resolved DB `row` the group's
/// transaction writes, plus the `drive_id` and full `rel_path` the commit-time
/// symlink needs (the row itself no longer carries either — files are resolved
/// to (parent_dir, name) at scan time). `db::split_dir_name(&rel_path).1` is
/// the row's `name`.
struct GroupRow { row: FileRow, drive_id: i64, rel_path: Vec<u8> }

/// Bundle a resolved file op into a `GroupRow`: the DB row keyed by its
/// scanner-assigned `parent_dir` and split-out name, plus the link context.
fn group_row(id: i64, parent_dir: i64, drive_id: i64, rel_path: Vec<u8>, attrs: Attrs) -> GroupRow {
    let row = file_row(id, parent_dir, &rel_path, attrs);
    GroupRow { row, drive_id, rel_path }
}

/// One `FileRow` from a full path: `name` is its final component, keyed under
/// the already-resolved `parent_dir`.
fn file_row(id: i64, parent_dir: i64, rel_path: &[u8], attrs: Attrs) -> FileRow {
    FileRow { id, parent_dir, name: crate::db::split_dir_name(rel_path).1.to_vec(), attrs }
}

/// The open durability group: part files pending rename, plus the rows
/// and hash inserts that become one DB transaction at commit.
#[derive(Default)]
struct Group {
    parts: Vec<PendingPart>,
    rows: Vec<GroupRow>,
    hashes: Vec<(i64, [u8; 32], u64)>, // (id, hash, size) → insert_hash
    uploads: Vec<(i64, u64)>,          // (drive_id, work) sampled at commit
    ids: Vec<i64>,                     // ids this group makes durable
    bytes: u64,
    files: usize,
}

/// Queue one New/NewStream file's full group bookkeeping — hash insert, row,
/// upload work, id, and the commit-trigger tallies — once its blob is known
/// present (written as a part this group, or already final on the target via
/// the §11 inventory). Deliberately excludes `group.parts`: only an actual
/// part write has a rename pending at commit.
#[allow(clippy::too_many_arguments)]
fn queue_upload_row(group: &mut Group, id: i64, hash: [u8; 32], size: u64,
    rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: Attrs) {
    group.hashes.push((id, hash, size));
    group.rows.push(group_row(id, parent_dir, drive_id, rel_path, attrs));
    group.uploads.push((drive_id, FILE_FIXED_COST_BYTES + size));
    group.ids.push(id);
    group.bytes += size;
    group.files += 1;
}

/// Bounded set of concurrently in-flight blob writes / dup symlinks (§9): at
/// most `SYNC_INFLIGHT_FILES` entries, reaped opportunistically each loop
/// iteration and fully drained before any group commit.
type InFlightSet = tokio::task::JoinSet<Result<CompletedOp>>;

pub async fn run_content_sync(mut ctx: SyncCtx) -> Result<SyncStats> {
    let mut in_flight: HashMap<i64, BlobState> = HashMap::new();
    let mut committed: HashSet<i64> = HashSet::new();
    let mut failed_ids: HashSet<i64> = HashSet::new();
    let mut group = Group::default();
    let mut stats = SyncStats::default();
    let mut tasks: InFlightSet = tokio::task::JoinSet::new();
    premake_shard_dirs(&ctx).await?;
    loop {
        reap_ready(&mut tasks, &ctx, &mut group, &mut in_flight, &mut stats).await?;
        let op = match ctx.rx.try_recv() {
            Ok(op) => op,
            Err(TryRecvError::Empty) => {
                // Idle: only commit once BOTH the channel and the in-flight
                // set are quiet (§9 item 6). While the set is still non-empty,
                // race the next channel message against the next reaped
                // completion — a Dup for a still-in-flight id must be free to
                // arrive and park rather than this task blocking on `recv`
                // alone and only noticing once every in-flight op finishes.
                match idle_wait(&mut tasks, &mut ctx, &mut group, &mut in_flight, &mut stats).await? {
                    IdleOutcome::Op(Some(op)) => op,
                    IdleOutcome::Op(None) => break,
                    IdleOutcome::Drained => {
                        if group.files > 0 {
                            commit_group(&ctx, &mut group, &mut in_flight, &mut committed, &mut stats).await?;
                        }
                        match ctx.rx.recv().await {
                            Some(op) => op,
                            None => break,
                        }
                    }
                }
            }
            Err(TryRecvError::Disconnected) => break,
        };
        dispatch(&ctx, &mut group, &mut in_flight, &mut committed, &mut failed_ids,
            &mut stats, &mut tasks, op).await?;
        if group.files >= GROUP_MAX_FILES || group.bytes >= GROUP_MAX_BYTES {
            drain_inflight(&mut tasks, &ctx, &mut group, &mut in_flight, &mut stats).await?;
            commit_group(&ctx, &mut group, &mut in_flight, &mut committed, &mut stats).await?;
        }
    }
    drain_inflight(&mut tasks, &ctx, &mut group, &mut in_flight, &mut stats).await?;
    if group.files > 0 {
        commit_group(&ctx, &mut group, &mut in_flight, &mut committed, &mut stats).await?;
    }
    Ok(stats)
}

/// Reap every completion currently ready without blocking (§9 item 4). A
/// reaped `Err` routes through the same drain-then-propagate discipline as
/// every other abort path (see `drain_inflight`) rather than returning early:
/// the tasks not yet ready are still awaited before the error surfaces.
async fn reap_ready(tasks: &mut InFlightSet, ctx: &SyncCtx, group: &mut Group,
    in_flight: &mut HashMap<i64, BlobState>, stats: &mut SyncStats) -> Result<()> {
    while let Some(res) = tasks.try_join_next() {
        match res.expect("in-flight task panicked") {
            Ok(completed) => apply_completed(ctx, group, in_flight, stats, completed),
            Err(e) => {
                drain_inflight(tasks, ctx, group, in_flight, stats).await?;
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Reap exactly one completion, blocking until one is ready (§9 item 4:
/// called by `make_room` at capacity). A reaped `Err` follows the same
/// drain-then-propagate discipline as every other reap site.
async fn reap_one_blocking(tasks: &mut InFlightSet, ctx: &SyncCtx, group: &mut Group,
    in_flight: &mut HashMap<i64, BlobState>, stats: &mut SyncStats) -> Result<()> {
    if let Some(res) = tasks.join_next().await {
        match res.expect("in-flight task panicked") {
            Ok(completed) => apply_completed(ctx, group, in_flight, stats, completed),
            Err(e) => {
                drain_inflight(tasks, ctx, group, in_flight, stats).await?;
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Outcome of racing the channel against the in-flight set while idle (§9
/// item 6): either a message arrived first (`Op`, `None` meaning the channel
/// closed), or the in-flight set fully drained while the channel stayed
/// quiet (`Drained`), at which point the caller may safely commit.
enum IdleOutcome { Op(Option<FileOp>), Drained }

/// While the channel has nothing queued and the in-flight set is non-empty,
/// race the next channel message against the next reaped completion. A
/// message wins the moment one arrives, even mid-drain — a Dup for a
/// still-in-flight id must be free to park immediately rather than waiting
/// for the whole set to empty first. A reaped `Err` routes through the same
/// drain-then-propagate discipline as every other abort path (see
/// `drain_inflight`).
async fn idle_wait(tasks: &mut InFlightSet, ctx: &mut SyncCtx, group: &mut Group,
    in_flight: &mut HashMap<i64, BlobState>, stats: &mut SyncStats) -> Result<IdleOutcome> {
    while !tasks.is_empty() {
        tokio::select! {
            op = ctx.rx.recv() => return Ok(IdleOutcome::Op(op)),
            Some(res) = tasks.join_next() => {
                match res.expect("in-flight task panicked") {
                    Ok(completed) => apply_completed(&*ctx, group, in_flight, stats, completed),
                    Err(e) => {
                        drain_inflight(tasks, ctx, group, in_flight, stats).await?;
                        return Err(e);
                    }
                }
            }
        }
    }
    Ok(IdleOutcome::Drained)
}

/// §9 item 5, the drain rule: `commit_group` must only ever be entered with
/// an empty in-flight set. Every member is awaited and reaped here first — a
/// row is only ever queued by a completed operation, and no group commits
/// with members still in flight. An `Err` REAPED from one member propagates
/// only after every remaining member has been drained, so a failure never
/// strands an in-flight write across the abort (abort semantics unchanged:
/// the whole task still ends the run on the first error, this only bounds
/// *when* the propagation happens relative to the drain).
///
/// This is the single abort discipline for every reap site: `reap_ready`,
/// `reap_one_blocking`, and `idle_wait` each reap completions too
/// (opportunistically, at capacity, and while racing the channel,
/// respectively), and all three route a reaped `Err` through this same
/// function — drain whatever else is in flight, then propagate — rather
/// than returning early. A synchronous error elsewhere in `dispatch` (e.g.
/// the pre-spawn mkdir) still short-circuits immediately without draining
/// first — acceptable because dropping `tasks` there aborts whatever is still
/// in flight, the same outcome as a real crash, which the module's
/// crash-recovery invariant already covers.
async fn drain_inflight(tasks: &mut InFlightSet, ctx: &SyncCtx, group: &mut Group,
    in_flight: &mut HashMap<i64, BlobState>, stats: &mut SyncStats) -> Result<()> {
    let mut first_err = None;
    while let Some(res) = tasks.join_next().await {
        match res.expect("in-flight task panicked") {
            Ok(completed) => apply_completed(ctx, group, in_flight, stats, completed),
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {} // later errors after the first are dropped, same as a normal `?` early-return would
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Apply one completed spawned op to the loop-owned group/state (§9 item 2):
/// budget release and group mutation happen here, never inside the spawned
/// future, so no locks are needed around either.
fn apply_completed(ctx: &SyncCtx, group: &mut Group, in_flight: &mut HashMap<i64, BlobState>,
    stats: &mut SyncStats, completed: CompletedOp) {
    match completed {
        CompletedOp::PartWritten { id, hash, size, rel_path, parent_dir, drive_id, attrs, part, final_path, budget_release } => {
            group.parts.push(PendingPart { part, final_path, mtime_ns: attrs.mtime_ns });
            queue_upload_row(group, id, hash, size, rel_path, parent_dir, drive_id, attrs);
            in_flight.entry(id).or_default();
            release_budget(ctx, budget_release);
        }
        CompletedOp::Linked { id, drive_id, rel_path, parent_dir, attrs } => {
            group.rows.push(group_row(id, parent_dir, drive_id, rel_path, attrs));
            group.files += 1;
            stats.files_deduped += 1;
        }
    }
}

/// Spawn the §9 concurrent-dispatch New path: create + write + close (the
/// shard dir's mkdir already happened in the main loop before this was
/// spawned — see the `dispatch` `New` arm). `commit_group` renames this part
/// to its final name once this is reaped (no fsync — destination blob
/// durability is not enforced). The budget permits acquired for `bytes`
/// before this was spawned are only released on success (`PartWritten`'s
/// `budget_release`, applied in `apply_completed`) — never on an early `?`
/// return here, because any propagated error aborts the entire run anyway
/// (main tears everything down, so there is nothing left to reclaim budget for).
#[allow(clippy::too_many_arguments)]
fn spawn_new_write(tasks: &mut InFlightSet, storage: Arc<dyn Storage>, progress: Arc<Progress>,
    id: i64, hash_hex: String, rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: Attrs, bytes: Vec<u8>) {
    tasks.spawn(async move {
        let part = crate::storage::part_path(&hash_hex);
        let final_path = crate::storage::content_path(&hash_hex);
        let mut handle = create_with_parents(storage.as_ref(), &part).await?;
        handle.write_at(0, &bytes).await?;
        handle.close().await?;
        let size = bytes.len() as u64;
        progress.uploaded_bytes.fetch_add(size, Relaxed); // Finding 3: real blob bytes written, the UI's sole rate source
        Ok(CompletedOp::PartWritten {
            id, hash: hash_from_hex(&hash_hex), size, rel_path, parent_dir, drive_id, attrs, part, final_path,
            budget_release: size,
        })
    });
}

/// Spawn the §9 concurrent-dispatch committed-Dup path: the blob is already
/// durable, so only the symlink (with on-demand parent creation) needs the
/// round trip.
#[allow(clippy::too_many_arguments)]
fn spawn_dup_link(tasks: &mut InFlightSet, storage: Arc<dyn Storage>, target: std::path::PathBuf,
    link_path: std::path::PathBuf, id: i64, parent_dir: i64, drive_id: i64, rel_path: Vec<u8>, attrs: Attrs) {
    let mtime_ns = attrs.mtime_ns;
    tasks.spawn(async move {
        link_with_parents(storage.as_ref(), &target, &link_path, mtime_ns).await?;
        Ok(CompletedOp::Linked { id, drive_id, rel_path, parent_dir, attrs })
    });
}

/// Reap one completion if the in-flight set is at capacity, so dispatch never
/// exceeds `SYNC_INFLIGHT_FILES` (§9).
async fn make_room(tasks: &mut InFlightSet, ctx: &SyncCtx, group: &mut Group,
    in_flight: &mut HashMap<i64, BlobState>, stats: &mut SyncStats) -> Result<()> {
    if tasks.len() >= crate::consts::SYNC_INFLIGHT_FILES {
        reap_one_blocking(tasks, ctx, group, in_flight, stats).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(ctx: &SyncCtx, group: &mut Group, in_flight: &mut HashMap<i64, BlobState>,
    committed: &mut HashSet<i64>, failed_ids: &mut HashSet<i64>,
    stats: &mut SyncStats, tasks: &mut InFlightSet, op: FileOp) -> Result<()> {
    match op {
        FileOp::New { id, hash_hex, rel_path, parent_dir, drive_id, attrs, bytes } => {
            if inventory_confirms(ctx, &hash_hex, bytes.len() as u64) {
                // §11 inventory hit: the blob is already final on the target
                // — no .part, no write, no rename pending, no uploaded_bytes
                // credit; straight to the normal row-commit bookkeeping.
                let size = bytes.len() as u64;
                queue_upload_row(group, id, hash_from_hex(&hash_hex), size, rel_path, parent_dir, drive_id, attrs);
                in_flight.entry(id).or_default();
                release_budget(ctx, size);
                stats.blobs_adopted += 1;
            } else {
                make_room(tasks, ctx, group, in_flight, stats).await?;
                spawn_new_write(tasks, ctx.storage.clone(), ctx.progress.clone(), id, hash_hex, rel_path, parent_dir, drive_id, attrs, bytes);
            }
            stats.files_uploaded += 1;
        }
        FileOp::NewStream { id, hash, hash_hex, rel_path, parent_dir, drive_id, attrs, abs_path, size } => {
            handle_new_stream(ctx, group, in_flight, failed_ids, stats, id, hash, hash_hex,
                rel_path, parent_dir, drive_id, attrs, abs_path, size).await?;
        }
        FileOp::Dup { id, hash_hex, rel_path, parent_dir, drive_id, attrs, abs_path, size } => {
            handle_dup(ctx, group, in_flight, committed, failed_ids, stats, tasks,
                id, hash_hex, rel_path, parent_dir, drive_id, attrs, abs_path, size).await?;
        }
        FileOp::Delete { drive_id, parent_dir, rel_path } => {
            stats.reclaim_candidates.extend(handle_delete(ctx, drive_id, parent_dir, &rel_path).await?);
            stats.deleted += 1;
        }
        FileOp::DirBatch { rows } => db_upsert_dir_records(ctx, rows).await?,
        FileOp::DriveDone { drive_id } => {
            drain_inflight(tasks, ctx, group, in_flight, stats).await?;
            if group.files > 0 {
                commit_group(ctx, group, in_flight, committed, stats).await?;
            }
            mark_drive_done(ctx, drive_id).await?;
        }
    }
    Ok(())
}

/// Release the reader's byte-budget permits, mirroring the reader's clamp
/// (`min(size, BUFFER_BUDGET_BYTES)`) on both the semaphore and the queue gauge.
fn release_budget(ctx: &SyncCtx, size: u64) {
    let clamped = size.min(BUFFER_BUDGET_BYTES);
    ctx.budget.add_permits(clamped as usize);
    ctx.progress.queue_used_bytes.fetch_sub(clamped, Relaxed);
    ctx.progress.queue_used_files.fetch_sub(1, Relaxed);
}

/// Builds a `PathBuf` from raw filename bytes without forcing them through
/// `str` (the soundness bug this module used to have): on Unix, path bytes
/// are arbitrary non-NUL bytes and never need to be valid UTF-8. Non-Unix
/// targets have no such raw-byte path type, so names there fall back to a
/// lossy decode — a deliberate degraded-platform trade-off (spec's fidelity
/// guarantee is Unix-only).
#[cfg(unix)]
pub(crate) fn bytes_to_path(bytes: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}
#[cfg(not(unix))]
pub(crate) fn bytes_to_path(bytes: &[u8]) -> std::path::PathBuf {
    String::from_utf8_lossy(bytes).into_owned().into()
}

fn parent_dir(path: &std::path::Path) -> std::path::PathBuf {
    path.parent().map(std::path::Path::to_path_buf).unwrap_or_default()
}

fn hash_from_hex(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("valid hex from blake3::to_hex");
    }
    out
}

/// Create `link_path` pointing at `target`, making missing parent
/// directories on demand: the symlink is attempted outright (parents almost
/// always exist), and only on failure is the parent chain created and the
/// symlink retried once — the retry surfaces the real error when the
/// failure wasn't a missing parent. Keeping recovery inside the op makes
/// concurrent links into a brand-new directory race-free with no shared
/// created-dirs state: whichever task loses the mkdir race just finds the
/// directory already there (§9 round 4 — the previous loop-owned cache
/// serialised one round trip per new directory through the dispatch loop).
async fn link_with_parents(storage: &dyn Storage, target: &std::path::Path, link_path: &std::path::Path, mtime_ns: i64) -> Result<()> {
    if storage.symlink(target, link_path, mtime_ns).await.is_ok() {
        return Ok(());
    }
    storage.mkdir_all(&parent_dir(link_path)).await?;
    storage.symlink(target, link_path, mtime_ns).await
}

/// `Storage::create` with the same on-demand parent recovery as
/// `link_with_parents`. The content shard dirs are pre-created at sync start
/// (`premake_shard_dirs`), so the fallback fires either because one has since
/// gone missing, or because `path` is a `.part` stranded read-only (0o440) by
/// a crash between `set_readonly_blob` and its rename — `create`'s O_TRUNC
/// can't overwrite that, so it's removed (idempotent) before recreating.
async fn create_with_parents(storage: &dyn Storage, path: &std::path::Path) -> Result<Box<dyn crate::storage::WriteHandle>> {
    match storage.create(path).await {
        Ok(handle) => Ok(handle),
        Err(_) => {
            storage.remove(path).await?;
            storage.mkdir_all(&parent_dir(path)).await?;
            storage.create(path).await
        }
    }
}

/// Create every `content/<hh>` shard directory in one bounded concurrent
/// burst before dispatch begins (§9 round 4): a fixed ~256-op prologue
/// replaces a serial first-use round trip per shard inside the dispatch
/// loop, and lets blob writes assume their parent exists.
async fn premake_shard_dirs(ctx: &SyncCtx) -> Result<()> {
    let mut mkdirs: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
    let mut first_err: Option<Error> = None;
    for shard in 0u16..=255 {
        while mkdirs.len() >= COMMIT_INFLIGHT_OPS {
            reap_shard_mkdir(&mut mkdirs, &mut first_err).await;
        }
        let storage = ctx.storage.clone();
        mkdirs.spawn(async move {
            storage.mkdir_all(std::path::Path::new(&format!("content/{shard:02x}"))).await
        });
    }
    while !mkdirs.is_empty() {
        reap_shard_mkdir(&mut mkdirs, &mut first_err).await;
    }
    first_err.map_or(Ok(()), Err)
}

async fn reap_shard_mkdir(mkdirs: &mut tokio::task::JoinSet<Result<()>>, first_err: &mut Option<Error>) {
    if let Some(res) = mkdirs.join_next().await
        && let Err(e) = res.expect("shard mkdir task panicked")
        && first_err.is_none()
    {
        *first_err = Some(e);
    }
}

/// Build the suspect-state store inventory (§11): every final blob currently
/// under `content/<hh>`, as hash-hex → size. Startup calls this once when the
/// run begins in a suspect state (unclean previous shutdown, or a live DB
/// that had to be created/downloaded rather than kept): the target may hold
/// valid blobs the catalogue doesn't know about, and this map lets the sync
/// task skip re-uploading them (`inventory_confirms`). All 256 shards are
/// listed concurrently, bounded at `COMMIT_INFLIGHT_OPS` — single-request ops
/// holding no remote handle, same class as commit renames. Dotted names
/// (in-flight `.part`s and other transients) are excluded.
pub async fn load_store_inventory(storage: &Arc<dyn Storage>) -> Result<HashMap<String, u64>> {
    let mut listings: tokio::task::JoinSet<Result<crate::storage::DirListing>> = tokio::task::JoinSet::new();
    let mut inventory = HashMap::new();
    let mut first_err: Option<Error> = None;
    for shard in 0u16..=255 {
        while listings.len() >= COMMIT_INFLIGHT_OPS {
            reap_shard_listing(&mut listings, &mut inventory, &mut first_err).await;
        }
        let storage = storage.clone();
        listings.spawn(async move {
            storage.list_dir(std::path::Path::new(&format!("content/{shard:02x}"))).await
        });
    }
    while !listings.is_empty() {
        reap_shard_listing(&mut listings, &mut inventory, &mut first_err).await;
    }
    first_err.map_or(Ok(inventory), Err)
}

/// Reap one shard listing into the inventory, keeping the first error (later
/// ones dropped) per this module's drain-before-propagate discipline.
async fn reap_shard_listing(listings: &mut tokio::task::JoinSet<Result<crate::storage::DirListing>>,
    inventory: &mut HashMap<String, u64>, first_err: &mut Option<Error>) {
    if let Some(res) = listings.join_next().await {
        match res.expect("shard listing task panicked") {
            Ok(entries) => {
                for (name, size) in entries {
                    // Blob names are pure lowercase hex (`content_path`), so
                    // dotted or non-UTF-8 entries can never be final blobs.
                    if name.first() != Some(&b'.')
                        && let Ok(hex) = String::from_utf8(name)
                    {
                        inventory.insert(hex, size);
                    }
                }
            }
            Err(e) if first_err.is_none() => *first_err = Some(e),
            Err(_) => {}
        }
    }
}

/// Joins `label` and `rel_path` into the `Storage` trait's `Path`-typed path
/// argument. `rel_path` carries a source filename's raw bytes, which on Unix
/// need not be valid UTF-8 (§1 fidelity) — `bytes_to_path` builds the tail
/// component from those bytes directly rather than through `str`, so no
/// lossy substitution or UTF-8 invariant violation is involved.
fn link_path_for(labels: &HashMap<i64, String>, drive_id: i64, rel_path: &[u8]) -> std::path::PathBuf {
    let label = labels.get(&drive_id).expect("drive_id present in labels map");
    std::path::Path::new(label).join(bytes_to_path(rel_path))
}

/// §9 item 2: stream the source in `UPLOAD_CHUNK_BYTES`, re-hashing as it uploads.
/// On mismatch (content changed under the reader since it computed `hash`):
/// delete the part file, drop this id from `in_flight`, and retry the upload
/// from each parked dup's own source in turn (same expected hash) — another
/// copy of the same content may still be intact even though this path isn't.
/// First successful retry lands exactly like a fresh `New`: the id joins the
/// group, and every parked dup (including the one that supplied the retry
/// bytes) becomes a normal queued row, flushed with the group as usual. The
/// original mismatched path itself gets no row (it re-ingests next run via
/// mtime) but always counts one error. If every retry source also fails (or
/// none were parked), one error is counted per stranded file — the original
/// plus each parked dup — and the id is remembered in `failed_ids` so a
/// *later* dup for it (§9 continuation) gets its own recovery attempt.
#[allow(clippy::too_many_arguments)]
async fn handle_new_stream(ctx: &SyncCtx, group: &mut Group, in_flight: &mut HashMap<i64, BlobState>,
    failed_ids: &mut HashSet<i64>, stats: &mut SyncStats, id: i64, hash: blake3::Hash, hash_hex: String,
    rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: Attrs, abs_path: std::path::PathBuf, size: u64) -> Result<()> {
    in_flight.entry(id).or_default();
    if upload_and_verify(ctx, &abs_path, &hash, &hash_hex, size, attrs.mtime_ns, &mut stats.blobs_adopted).await? {
        release_budget(ctx, size);
        queue_upload_row(group, id, *hash.as_bytes(), size, rel_path, parent_dir, drive_id, attrs);
        stats.files_uploaded += 1;
        return Ok(());
    }
    release_budget(ctx, size);
    ctx.progress.errors.fetch_add(1, Relaxed);
    crate::progress::error_note(&ctx.progress,
        format!("{}: content changed during backup", String::from_utf8_lossy(&rel_path)));
    // The original path changed underneath the reader (Finding 4): true
    // regardless of whether a parked dup can still recover the blob below —
    // this exact path's content differs from what was hashed and gets no row.
    stats.changed_files.push(rel_path.clone());
    let parked = in_flight.remove(&id).map(|s| s.parked).unwrap_or_default();
    match recover_from_parked(ctx, &hash, &hash_hex, parked, &mut stats.blobs_adopted).await? {
        Some((recovered_size, dups)) => {
            group.hashes.push((id, *hash.as_bytes(), recovered_size));
            group.uploads.push((drive_id, FILE_FIXED_COST_BYTES + recovered_size));
            group.ids.push(id);
            group.bytes += recovered_size;
            stats.files_uploaded += 1;
            for dup in dups {
                // Dedup work only: the reader already attributed every one of
                // these (including the one whose bytes supplied the recovery
                // upload) to `deduped_work` when it first classified them as
                // a Dup. Pushing to `group.uploads` here would double-count
                // the same file's work in both buckets (Finding 3).
                group.rows.push(group_row(id, dup.parent_dir, dup.drive_id, dup.rel_path, dup.attrs));
                group.files += 1;
                stats.files_deduped += 1;
            }
        }
        None => {
            failed_ids.insert(id);
        }
    }
    Ok(())
}

/// Try each parked dup's `abs_path` as an upload source until one verifies
/// against `expected`. Returns the winning size and the full dup list
/// (including the winner) so the caller can queue every one of them as a
/// normal row — on total failure, counts one error per stranded dup.
async fn recover_from_parked(ctx: &SyncCtx, expected: &blake3::Hash, expected_hex: &str,
    parked: Vec<ParkedDup>, adopted_blobs: &mut u64) -> Result<Option<(u64, Vec<ParkedDup>)>> {
    for dup in &parked {
        if upload_and_verify(ctx, &dup.abs_path, expected, expected_hex, dup.size, dup.attrs.mtime_ns, adopted_blobs).await? {
            return Ok(Some((dup.size, parked)));
        }
    }
    for dup in &parked {
        ctx.progress.errors.fetch_add(1, Relaxed);
        crate::progress::error_note(&ctx.progress,
            format!("{}: could not recover blob from any parked copy", String::from_utf8_lossy(&dup.rel_path)));
    }
    Ok(None)
}

/// True iff the suspect-state store inventory (§11) confirms `hash_hex`
/// already exists as a final blob with exactly `size` bytes, so its upload
/// may be skipped outright. Warm runs carry no inventory and never confirm;
/// an absent or size-mismatched entry falls through to the normal upload,
/// which overwrites and heals.
fn inventory_confirms(ctx: &SyncCtx, hash_hex: &str, size: u64) -> bool {
    ctx.inventory.as_ref().is_some_and(|inv| inv.get(hash_hex) == Some(&size))
}

/// Stream `abs_path` into `content/<hh>/.<hash>.part`, re-hashing while
/// uploading. Returns `Ok(true)` iff the streamed content matches `expected`;
/// on mismatch removes the part file before returning `Ok(false)`. When the
/// §11 inventory already confirms the final blob at `size` bytes, returns
/// `Ok(true)` immediately — nothing is read or transferred, no `.part` ever
/// exists for the caller's commit to rename, and `adopted_blobs` counts the
/// skip for the run summary.
async fn upload_and_verify(ctx: &SyncCtx, abs_path: &std::path::Path, expected: &blake3::Hash,
    expected_hex: &str, size: u64, mtime_ns: i64, adopted_blobs: &mut u64) -> Result<bool> {
    if inventory_confirms(ctx, expected_hex, size) {
        *adopted_blobs += 1;
        return Ok(true);
    }
    let part = crate::storage::part_path(expected_hex);
    let handle = create_with_parents(ctx.storage.as_ref(), &part).await?;
    let hash = stream_upload(ctx, abs_path, handle, UPLOAD_CHUNK_BYTES).await?;
    if hash == *expected {
        // Blob content is complete: stamp the source mtime (first-writer
        // create-time; repair reconciles to the earliest on later dedup),
        // then freeze it read-only (§4) before it takes its final
        // content-addressed name.
        ctx.storage.set_blob_mtime(&part, mtime_ns).await?;
        ctx.storage.set_readonly_blob(&part).await?;
        ctx.storage.posix_rename(&part, &crate::storage::content_path(expected_hex)).await?;
        crate::fadvise::fadvise_dontneed(abs_path); // source no longer needed once its bytes are written
        Ok(true)
    } else {
        ctx.storage.remove(&part).await?;
        Ok(false)
    }
}

/// A wire request in flight: its own byte count (for progress crediting) and
/// the handle to return to `WriteHandlePool` once reaped.
type UploadRequestResult = Result<(u64, Box<dyn crate::storage::WriteHandle>)>;

/// Reusable pool of clones of one open file handle, sized up to
/// `UPLOAD_INFLIGHT_REQUESTS` (§9 round 2). Handles are opened once per file
/// and recycled across every wire request rather than opened fresh per
/// request — each clone shares the same underlying file/connection
/// (`WriteHandle::try_clone`'s contract) and tracks its own seek position, so
/// concurrent `write_at` calls on different clones never interfere. `template`
/// is never loaned out — only ever cloned from — so there is always a handle
/// on hand to clone a new slot from without needing one back from a task
/// already in flight. Growing lazily (cloning only when `spare` is empty and
/// still under `limit`) means a small file never pays for clones it will
/// never dispatch.
struct WriteHandlePool {
    template: Box<dyn crate::storage::WriteHandle>,
    spare: Vec<Box<dyn crate::storage::WriteHandle>>,
    opened: usize,
    limit: usize,
}

impl WriteHandlePool {
    /// `template` (already `create`d onto the part path) is retained purely
    /// as a clone source; the pool's first LOANABLE handle is its own clone,
    /// so at most `limit` total handles (including `template`) ever exist.
    fn new(template: Box<dyn crate::storage::WriteHandle>, limit: usize) -> Self {
        Self { template, spare: Vec::new(), opened: 1, limit }
    }
    /// Take a spare handle, cloning a fresh one from `template` if none is
    /// spare and the pool is still under `limit`. Returns `None` if the pool
    /// is at `limit` with nothing spare — the caller must reap an in-flight
    /// request first.
    fn take(&mut self) -> Result<Option<Box<dyn crate::storage::WriteHandle>>> {
        if let Some(handle) = self.spare.pop() {
            return Ok(Some(handle));
        }
        if self.opened >= self.limit {
            return Ok(None);
        }
        self.opened += 1;
        self.template.try_clone().map(Some)
    }
    fn give_back(&mut self, handle: Box<dyn crate::storage::WriteHandle>) {
        self.spare.push(handle);
    }
    /// Close every handle: every spare slot plus `template` itself. Handles
    /// still on loan must be reaped (via `give_back`) before this runs, or
    /// their close is silently skipped — callers uphold this by draining the
    /// in-flight set first. Errors from later handles are dropped after the
    /// first, matching this module's drain-then-propagate discipline.
    async fn close_all(mut self) -> Result<()> {
        let mut first_err = None;
        for handle in self.spare.drain(..) {
            if let Err(e) = handle.close().await
                && first_err.is_none() { first_err = Some(e); }
        }
        if let Err(e) = self.template.close().await
            && first_err.is_none() { first_err = Some(e); }
        first_err.map_or(Ok(()), Err)
    }
}

/// Read `abs_path` in `chunk_bytes` units, hashing each chunk in read order,
/// and write it to `handle`'s file by sub-slicing each chunk into
/// `storage.preferred_request_bytes()`-sized wire requests pipelined up to
/// `UPLOAD_INFLIGHT_REQUESTS` deep (§9 round 2). `handle` (already `create`d)
/// becomes the pool's template — opened once for the whole file, then cloned
/// lazily per concurrent request — rather than reopened per chunk: the
/// earlier design's per-chunk `open_write` amortised badly once requests
/// shrank from 4 MiB chunks to `UPLOAD_WIRE_REQUEST_BYTES`, and every backend
/// clone here is cheap by the `WriteHandle::try_clone` contract. `chunk_bytes`
/// is a parameter (rather than always `UPLOAD_CHUNK_BYTES`) purely so a test
/// can drive several in-flight requests without a multi-megabyte fixture —
/// the production call site always passes `UPLOAD_CHUNK_BYTES`.
async fn stream_upload(ctx: &SyncCtx, abs_path: &std::path::Path,
    handle: Box<dyn crate::storage::WriteHandle>, chunk_bytes: usize) -> Result<blake3::Hash> {
    let mut file = std::fs::File::open(abs_path).map_err(|e| Error::Storage {
        op: "open", entity: abs_path.display().to_string(), source: e, hint: "source file may have been removed",
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut pool = WriteHandlePool::new(handle, UPLOAD_INFLIGHT_REQUESTS);
    let mut inflight: tokio::task::JoinSet<UploadRequestResult> = tokio::task::JoinSet::new();
    let request_bytes = ctx.storage.preferred_request_bytes();
    let mut offset = 0u64;
    loop {
        let mut buf = vec![0u8; chunk_bytes];
        let n = read_full(&mut file, &mut buf, abs_path)?;
        if n == 0 { break; }
        buf.truncate(n);
        hasher.update(&buf);
        if let Err(e) = dispatch_wire_requests(ctx, &mut pool, &mut inflight, offset, buf, request_bytes).await {
            return Err(drain_and_propagate(ctx, &mut inflight, pool, e).await);
        }
        offset += n as u64;
    }
    drain_upload_requests(ctx, &mut inflight, &mut pool).await?;
    pool.close_all().await?;
    Ok(hasher.finalize())
}

/// Fill `buf` from `file`, looping past short reads so a chunk boundary never
/// falls mid-read on a slow/interrupted source (`Read::read` may return fewer
/// bytes than requested even before EOF).
fn read_full(file: &mut std::fs::File, buf: &mut [u8], abs_path: &std::path::Path) -> Result<usize> {
    use std::io::Read;
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).map_err(|e| Error::Storage {
            op: "read", entity: abs_path.display().to_string(), source: e, hint: "source file may have changed during backup",
        })?;
        if n == 0 { break; }
        filled += n;
    }
    Ok(filled)
}

/// Sub-slice one read chunk into `request_bytes`-sized wire requests and
/// dispatch each onto the pool, reaping one in-flight request per dispatch
/// once the pool is out of spare/clonable handles (bounding concurrency at
/// `UPLOAD_INFLIGHT_REQUESTS` without a separate counter — the pool's own
/// `take` returning `None` IS the at-capacity signal).
async fn dispatch_wire_requests(ctx: &SyncCtx, pool: &mut WriteHandlePool,
    inflight: &mut tokio::task::JoinSet<UploadRequestResult>, chunk_offset: u64, chunk: Vec<u8>,
    request_bytes: usize) -> Result<()> {
    let mut offset_in_chunk = 0u64;
    for piece in chunk.chunks(request_bytes) {
        let handle = loop {
            if let Some(handle) = pool.take()? { break handle; }
            reap_one_upload_request(ctx, inflight, pool).await?;
        };
        spawn_upload_request(inflight, handle, chunk_offset + offset_in_chunk, piece.to_vec());
        offset_in_chunk += piece.len() as u64;
    }
    Ok(())
}

/// Spawn one wire request's positioned write on a pooled handle, returning
/// the handle alongside the byte count on success so the caller can recycle
/// it back into the pool once reaped.
fn spawn_upload_request(inflight: &mut tokio::task::JoinSet<UploadRequestResult>,
    mut handle: Box<dyn crate::storage::WriteHandle>, offset: u64, buf: Vec<u8>) {
    let size = buf.len() as u64;
    inflight.spawn(async move {
        handle.write_at(offset, &buf).await?;
        Ok((size, handle))
    });
}

/// Reap exactly one completed wire request, crediting its bytes to the
/// progress counter (§9: per-request, so the UI's rate sampler sees a
/// continuous stream even while requests complete out of dispatch order) and
/// returning its handle to the pool for reuse.
async fn reap_one_upload_request(ctx: &SyncCtx, inflight: &mut tokio::task::JoinSet<UploadRequestResult>,
    pool: &mut WriteHandlePool) -> Result<()> {
    if let Some(res) = inflight.join_next().await {
        let (size, handle) = res.expect("upload request task panicked")?;
        ctx.progress.uploaded_bytes.fetch_add(size, Relaxed);
        pool.give_back(handle);
    }
    Ok(())
}

/// Await every still-in-flight wire request, crediting each on completion and
/// returning its handle to the pool. Every member must be reaped before
/// verification runs, or a later request's write could still be landing
/// after the file is read back. A reaped `Err` is returned only after every
/// remaining member has been drained too, mirroring this module's
/// drain-before-propagate discipline (`drain_inflight`).
async fn drain_upload_requests(ctx: &SyncCtx, inflight: &mut tokio::task::JoinSet<UploadRequestResult>,
    pool: &mut WriteHandlePool) -> Result<()> {
    let mut first_err = None;
    while let Some(res) = inflight.join_next().await {
        match res.expect("upload request task panicked") {
            Ok((size, handle)) => {
                ctx.progress.uploaded_bytes.fetch_add(size, Relaxed);
                pool.give_back(handle);
            }
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// Drain the remaining in-flight requests after `first_err` was already
/// reaped from one of them, close every pooled handle, then return
/// `first_err` regardless of what either finds — never `?`-return directly on
/// a reaped request error, or sibling writes still in flight would be dropped
/// (and, for the SFTP backend, their handles leaked) instead of awaited. Any
/// later error found during the drain or close is dropped, same as a normal
/// `?` early-return would.
async fn drain_and_propagate(ctx: &SyncCtx, inflight: &mut tokio::task::JoinSet<UploadRequestResult>,
    mut pool: WriteHandlePool, first_err: Error) -> Error {
    let _ = drain_upload_requests(ctx, inflight, &mut pool).await;
    let _ = pool.close_all().await;
    first_err
}

/// §9 items 3-4: link now if the blob is already durable (id ≤
/// `startup_max_id`, or committed earlier this run); park until the blob's
/// group commits if it's still in flight; or, if the id was earlier declared
/// unrecoverable (`failed_ids`, see `handle_new_stream`), retry the upload
/// from THIS dup's own `abs_path` — a later copy may succeed where the
/// original file and any then-parked dups did not.
#[allow(clippy::too_many_arguments)]
async fn handle_dup(ctx: &SyncCtx, group: &mut Group, in_flight: &mut HashMap<i64, BlobState>,
    committed: &HashSet<i64>, failed_ids: &mut HashSet<i64>, stats: &mut SyncStats,
    tasks: &mut InFlightSet, id: i64, hash_hex: String, rel_path: Vec<u8>, parent_dir: i64, drive_id: i64, attrs: Attrs,
    abs_path: std::path::PathBuf, size: u64) -> Result<()> {
    if id <= ctx.startup_max_id || committed.contains(&id) {
        // §9 concurrent dispatch: the blob is already durable, so only the
        // symlink round trip (plus on-demand parent creation, inside the
        // spawned op) needs to happen — dispatch it into the in-flight set.
        // `group.uploads` gets no push (Finding 3): the reader already
        // attributed this file's work to `deduped_work` when it classified
        // the op as a Dup.
        make_room(tasks, ctx, group, in_flight, stats).await?;
        let link_path = link_path_for(&ctx.labels, drive_id, &rel_path);
        let target = crate::storage::symlink_rel_target(&link_path, &hash_hex);
        // `stats.files_deduped` increments on reap (`apply_completed`), not
        // here — it belongs with the rest of this op's group-queuing effects.
        spawn_dup_link(tasks, ctx.storage.clone(), target, link_path, id, parent_dir, drive_id, rel_path, attrs);
    } else if failed_ids.contains(&id) {
        let hash = hash_from_hex(&hash_hex);
        if upload_and_verify(ctx, &abs_path, &blake3::Hash::from(hash), &hash_hex, size, attrs.mtime_ns, &mut stats.blobs_adopted).await? {
            failed_ids.remove(&id);
            // Same rule: the reader already counted this file as dedup work,
            // so no `group.uploads` push even though bytes were physically
            // transferred to recover the blob (Finding 3).
            group.hashes.push((id, hash, size));
            group.rows.push(group_row(id, parent_dir, drive_id, rel_path, attrs));
            group.ids.push(id);
            group.bytes += size;
            group.files += 1;
            stats.files_deduped += 1;
        } else {
            ctx.progress.errors.fetch_add(1, Relaxed);
            crate::progress::error_note(&ctx.progress,
                format!("{}: recovery retry from this copy also failed", String::from_utf8_lossy(&rel_path)));
        }
    } else {
        // §9 concurrent dispatch order caution: an id whose `New` is
        // currently in the in-flight set (spawned but not yet reaped/
        // committed) is neither `<= startup_max_id` nor in `committed` — it
        // falls through to this park branch exactly as it would serially.
        // Concurrency changes *when* a `New` completes, never whether its id
        // looks committed before it truly is, so no new ordering hole opens
        // here relative to the fully-serial version.
        in_flight.entry(id).or_default().parked.push(ParkedDup { rel_path, parent_dir, drive_id, attrs, abs_path, size });
    }
    Ok(())
}

/// §9 item 6: symlink removal by full path first, then row deletion by the
/// scanner-resolved (parent_dir, name) (idempotent remove). Passes through
/// `delete_file`'s reclaim candidacy: the id, when this was its last reference.
async fn handle_delete(ctx: &SyncCtx, drive_id: i64, parent_dir: i64, rel_path: &[u8]) -> Result<Option<i64>> {
    let link_path = link_path_for(&ctx.labels, drive_id, rel_path);
    ctx.storage.remove(&link_path).await?;
    let conn = ctx.conn.clone();
    let name = crate::db::split_dir_name(rel_path).1.to_vec();
    tokio::task::spawn_blocking(move || {
        let c = conn.lock().unwrap();
        crate::db::delete_file(&c, parent_dir, &name)
    }).await.expect("blocking task")
}

/// §9 item 7: directories have no storage op — `upsert_dir_records` only. Rows
/// arrive parents-first (walk order), so the immediate FK checks are satisfied.
async fn db_upsert_dir_records(ctx: &SyncCtx, rows: Vec<crate::db::DirRecord>) -> Result<()> {
    if rows.is_empty() { return Ok(()); }
    let n = rows.len() as u64;
    let conn = ctx.conn.clone();
    tokio::task::spawn_blocking(move || {
        let c = conn.lock().unwrap();
        crate::db::upsert_dir_records(&c, &rows)
    }).await.expect("blocking task")?;
    ctx.pending_rows.fetch_add(n, Relaxed);
    Ok(())
}

/// §9 item 8: flush the open group, then mark the drive done.
async fn mark_drive_done(ctx: &SyncCtx, drive_id: i64) -> Result<()> {
    let conn = ctx.conn.clone();
    tokio::task::spawn_blocking(move || {
        let c = conn.lock().unwrap();
        c.execute(
            "UPDATE drives SET status='done', completed_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE drive_id=?1",
            rusqlite::params![drive_id],
        )
    }).await.expect("blocking task").map_err(|source| Error::Db { op: "mark drive done", source })?;
    Ok(())
}

/// §9 item 5, in order: rename every part written this group to its final
/// blob path (no fsync — destination blob durability is not enforced),
/// create the group's symlinks, then one DB transaction for hash inserts +
/// path upserts. Progress/blob-state bookkeeping happens only after the
/// transaction commits, then parked dups for the group's ids flush
/// immediately (linked + inserted straight away).
/// PRECONDITION (§9 concurrent dispatch drain rule): the in-flight set must
/// already be empty — callers drain it first, so every part here was closed
/// by its spawned write before this renames it.
async fn commit_group(ctx: &SyncCtx, group: &mut Group, in_flight: &mut HashMap<i64, BlobState>,
    committed: &mut HashSet<i64>, stats: &mut SyncStats) -> Result<()> {
    // Renames and symlinks overlap up to COMMIT_INFLIGHT_OPS at a time (§9
    // round 4: awaiting them one by one made every group commit a serial
    // 2-round-trips-per-file stall). Every op must still land before the
    // group's DB transaction below — the drain enforces that ordering.
    // Symlinks don't wait on renames: a crash can already leave a symlink
    // whose row never committed (recovery re-uploads and re-links,
    // idempotently), and interleaving adds no new crash state.
    let mut ops: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
    let mut first_err: Option<Error> = None;
    for p in std::mem::take(&mut group.parts) {
        make_commit_room(&mut ops, &mut first_err).await;
        let storage = ctx.storage.clone();
        ops.spawn(async move {
            // Blob content is complete: stamp the source mtime (first-writer
            // create-time; repair reconciles to the earliest on later dedup),
            // then freeze it read-only (§4) before it takes its final
            // content-addressed name.
            storage.set_blob_mtime(&p.part, p.mtime_ns).await?;
            storage.set_readonly_blob(&p.part).await?;
            storage.posix_rename(&p.part, &p.final_path).await?;
            Ok(())
        });
    }
    let hash_by_id: HashMap<i64, [u8; 32]> = group.hashes.iter().map(|(id, h, _)| (*id, *h)).collect();
    for gr in &group.rows {
        if let Some(h) = hash_by_id.get(&gr.row.id) {
            let link_path = link_path_for(&ctx.labels, gr.drive_id, &gr.rel_path);
            let target = crate::storage::symlink_rel_target(&link_path, &hex_of(h));
            let mtime_ns = gr.row.attrs.mtime_ns;
            make_commit_room(&mut ops, &mut first_err).await;
            let storage = ctx.storage.clone();
            ops.spawn(async move { link_with_parents(storage.as_ref(), &target, &link_path, mtime_ns).await });
        }
    }
    while !ops.is_empty() {
        reap_commit_op(&mut ops, &mut first_err).await;
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    let hashes = std::mem::take(&mut group.hashes);
    let rows = std::mem::take(&mut group.rows);
    let uploads = std::mem::take(&mut group.uploads);
    let ids = std::mem::take(&mut group.ids);
    let row_count = rows.len() as u64;
    let conn = ctx.conn.clone();
    let hashes_for_tx = hashes.clone();
    let rows_for_tx: Vec<FileRow> = rows.into_iter().map(|gr| gr.row).collect();
    let zeroed = tokio::task::spawn_blocking(move || -> Result<Vec<i64>> {
        let c = conn.lock().unwrap();
        let tx = c.unchecked_transaction().map_err(|source| Error::Db { op: "begin group transaction", source })?;
        for (id, hash, size) in &hashes_for_tx {
            crate::db::insert_hash(&c, *id, hash, *size)?;
        }
        let zeroed = crate::db::upsert_files_no_tx(&c, &rows_for_tx)?;
        tx.commit().map_err(|source| Error::Db { op: "commit group transaction", source })?;
        Ok(zeroed)
    }).await.expect("blocking task")?;
    stats.reclaim_candidates.extend(zeroed);
    ctx.pending_rows.fetch_add(row_count, Relaxed);
    // `uploads` now holds only genuine New/NewStream work (Finding 3: dup
    // rows no longer push here at all), so this is exactly the per-drive
    // upload-work total; `upload_rate`'s EMA is fed solely by the UI's own
    // sampler over `Progress.uploaded_bytes`, not from here.
    for (drive_id, work) in &uploads {
        if let Some(dp) = ctx.progress.drives.iter().find(|d| d.label == *ctx.labels.get(drive_id).unwrap_or(&String::new())) {
            dp.uploaded_work.fetch_add(*work, Relaxed);
        }
    }
    for id in &ids {
        committed.insert(*id);
    }
    group.bytes = 0;
    group.files = 0;
    for id in ids {
        if let Some(state) = in_flight.remove(&id) {
            for dup in state.parked {
                let zeroed = flush_parked_dup(ctx, id, dup).await?;
                stats.reclaim_candidates.extend(zeroed);
                stats.files_deduped += 1;
            }
        }
    }
    Ok(())
}

/// Reap one finished commit op, keeping the first error (later ones dropped)
/// per this module's drain-before-propagate discipline.
async fn reap_commit_op(ops: &mut tokio::task::JoinSet<Result<()>>, first_err: &mut Option<Error>) {
    if let Some(res) = ops.join_next().await {
        match res.expect("commit op task panicked") {
            Ok(()) => {}
            Err(e) if first_err.is_none() => *first_err = Some(e),
            Err(_) => {}
        }
    }
}

/// Block until the commit-op set has a free slot.
async fn make_commit_room(ops: &mut tokio::task::JoinSet<Result<()>>, first_err: &mut Option<Error>) {
    while ops.len() >= COMMIT_INFLIGHT_OPS {
        reap_commit_op(ops, first_err).await;
    }
}

/// Flush one parked dup once its id is durable: link + insert its row
/// straight away (simpler than re-batching into the next group). Returns the
/// row upsert's reclaim candidates (a dup replacing a changed file's old row
/// can zero the old id's refs).
async fn flush_parked_dup(ctx: &SyncCtx, id: i64, dup: ParkedDup) -> Result<Vec<i64>> {
    let hash_hex = {
        let conn = ctx.conn.clone();
        tokio::task::spawn_blocking(move || {
            let c = conn.lock().unwrap();
            c.query_row("SELECT hash FROM hashes WHERE id = ?1", rusqlite::params![id],
                |r| r.get::<_, Vec<u8>>(0))
        }).await.expect("blocking task").map_err(|source| Error::Db { op: "look up committed hash", source })?
    };
    let hex = hex_of(&hash_from_slice(&hash_hex));
    let link_path = link_path_for(&ctx.labels, dup.drive_id, &dup.rel_path);
    let target = crate::storage::symlink_rel_target(&link_path, &hex);
    link_with_parents(ctx.storage.as_ref(), &target, &link_path, dup.attrs.mtime_ns).await?;
    let row = file_row(id, dup.parent_dir, &dup.rel_path, dup.attrs);
    let conn = ctx.conn.clone();
    let zeroed = tokio::task::spawn_blocking(move || {
        let c = conn.lock().unwrap();
        crate::db::upsert_files(&c, &[row])
    }).await.expect("blocking task")?;
    ctx.pending_rows.fetch_add(1, Relaxed);
    // No `uploaded_work` credit here (Finding 3): the reader already counted
    // this file's work as `deduped_work` the moment it classified the op as
    // a Dup, whether or not the blob it points at was still in flight.
    Ok(zeroed)
}

fn hash_from_slice(bytes: &[u8]) -> [u8; 32] {
    bytes.try_into().expect("hashes.hash is always 32 bytes")
}

/// Test-only `Storage` double: wraps `LocalStorage`, forcing a small
/// per-request wire size (`preferred_request_bytes`) and recording every
/// write's (offset, len) plus the live in-flight count sampled around each
/// write — the observation the TODO.md ticket asked for, distinguishing
/// genuine overlap from a pipeline that silently re-serialises to one
/// request at a time despite reassembling correctly.
#[cfg(test)]
struct ObservingStorage {
    inner: crate::storage::local::LocalStorage,
    request_bytes: usize,
    observed: Arc<Mutex<Vec<(u64, usize)>>>,
    max_concurrent: Arc<std::sync::atomic::AtomicUsize>,
    live: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
struct ObservingWrite {
    inner: Box<dyn crate::storage::WriteHandle>,
    observed: Arc<Mutex<Vec<(u64, usize)>>>,
    max_concurrent: Arc<std::sync::atomic::AtomicUsize>,
    live: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::storage::WriteHandle for ObservingWrite {
    async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        let now = self.live.fetch_add(1, Relaxed) + 1;
        self.max_concurrent.fetch_max(now, Relaxed);
        // A small yield lets sibling tasks' writes actually overlap this
        // one's window instead of every write completing before the next
        // even starts — without it, a fully-serial caller and a genuinely
        // concurrent one would be indistinguishable under a single-threaded
        // executor.
        tokio::task::yield_now().await;
        let result = self.inner.write_at(offset, data).await;
        self.observed.lock().unwrap().push((offset, data.len()));
        self.live.fetch_sub(1, Relaxed);
        result
    }
    async fn sync(&mut self) -> Result<()> { self.inner.sync().await }
    async fn truncate(&mut self, len: u64) -> Result<()> { self.inner.truncate(len).await }
    async fn close(self: Box<Self>) -> Result<()> { self.inner.close().await }
    fn try_clone(&self) -> Result<Box<dyn crate::storage::WriteHandle>> {
        Ok(Box::new(ObservingWrite {
            inner: self.inner.try_clone()?, observed: self.observed.clone(),
            max_concurrent: self.max_concurrent.clone(), live: self.live.clone(),
        }))
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl crate::storage::Storage for ObservingStorage {
    async fn create(&self, path: &std::path::Path) -> Result<Box<dyn crate::storage::WriteHandle>> {
        Ok(Box::new(ObservingWrite {
            inner: self.inner.create(path).await?, observed: self.observed.clone(),
            max_concurrent: self.max_concurrent.clone(), live: self.live.clone(),
        }))
    }
    async fn open_write(&self, path: &std::path::Path) -> Result<Box<dyn crate::storage::WriteHandle>> {
        Ok(Box::new(ObservingWrite {
            inner: self.inner.open_write(path).await?, observed: self.observed.clone(),
            max_concurrent: self.max_concurrent.clone(), live: self.live.clone(),
        }))
    }
    async fn read(&self, path: &std::path::Path) -> Result<Vec<u8>> { self.inner.read(path).await }
    async fn write_file(&self, path: &std::path::Path, data: &[u8]) -> Result<()> { self.inner.write_file(path, data).await }
    async fn symlink(&self, target: &std::path::Path, link_path: &std::path::Path, mtime_ns: i64) -> Result<()> {
        self.inner.symlink(target, link_path, mtime_ns).await
    }
    async fn mkdir_all(&self, path: &std::path::Path) -> Result<()> { self.inner.mkdir_all(path).await }
    async fn stat(&self, path: &std::path::Path) -> Result<Option<crate::storage::FileAttrs>> { self.inner.stat(path).await }
    async fn list_dir(&self, path: &std::path::Path) -> Result<crate::storage::DirListing> { self.inner.list_dir(path).await }
    async fn copy_data(&self, src: &std::path::Path, dst: &std::path::Path) -> Result<()> { self.inner.copy_data(src, dst).await }
    async fn posix_rename(&self, from: &std::path::Path, to: &std::path::Path) -> Result<()> { self.inner.posix_rename(from, to).await }
    async fn remove(&self, path: &std::path::Path) -> Result<()> { self.inner.remove(path).await }
    async fn set_mtime_now(&self, path: &std::path::Path) -> Result<()> { self.inner.set_mtime_now(path).await }
    async fn set_readonly_blob(&self, path: &std::path::Path) -> Result<()> { self.inner.set_readonly_blob(path).await }
    async fn set_blob_mtime(&self, path: &std::path::Path, mtime_ns: i64) -> Result<()> { self.inner.set_blob_mtime(path, mtime_ns).await }
    fn preferred_request_bytes(&self) -> usize { self.request_bytes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::FileOp;
    use crate::db::Attrs;
    use std::sync::{Arc, Mutex};
    fn attrs() -> Attrs { Attrs { mode: 0o100644, uid: None, gid: None, mtime_ns: 1, ctime_ns: 1 } }
    #[tokio::test]
    async fn sync_handles_new_dup_ordering_and_done() {
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "photos", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        // Adversarial order: the Dup for id 1 arrives BEFORE its New (§9 parking).
        tx.send(FileOp::Dup { id: 1, hash_hex: hex.clone(), rel_path: b"b/copy.bin".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: "/nonexistent/never-read".into(), size: 7 }).await.unwrap();
        tx.send(FileOp::New { id: 1, hash_hex: hex.clone(), rel_path: b"a/orig.bin".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), bytes: b"payload".to_vec() }).await.unwrap();
        tx.send(FileOp::DriveDone { drive_id: drive }).await.unwrap();
        drop(tx);
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget, startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "photos".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!((stats.files_uploaded, stats.files_deduped), (1, 1));
        // Blob exists at its final name; no part file remains.
        let blob = storage.read(&crate::storage::content_path(&hex)).await.unwrap();
        assert_eq!(blob, b"payload");
        assert!(storage.stat(&crate::storage::part_path(&hex)).await.unwrap().is_none());
        // Both symlinks exist and resolve.
        assert_eq!(storage.read(std::path::Path::new("photos/a/orig.bin")).await.unwrap(), b"payload");
        assert_eq!(storage.read(std::path::Path::new("photos/b/copy.bin")).await.unwrap(), b"payload");
        // Rows committed; drive marked done.
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        let status: String = c.query_row("SELECT status FROM drives WHERE drive_id = ?1",
            [drive], |r| r.get(0)).unwrap();
        assert_eq!(status, "done");
    }
    #[tokio::test]
    async fn dup_op_contributes_zero_uploaded_work(){
        // Finding 3: a Dup must land entirely in `deduped_work` and never
        // touch `uploaded_work`, whether its blob was already committed
        // (startup_max_id path) or arrives in-flight and gets parked+flushed.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "photos", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        // id 1 is already durable (below startup_max_id): the simple
        // already-committed Dup path, exercised without any New/NewStream.
        crate::db::insert_hash(&conn.lock().unwrap(), 1, hash.as_bytes(), 7).unwrap();
        storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex), b"payload").await.unwrap();
        tx.send(FileOp::Dup { id: 1, hash_hex: hex.clone(), rel_path: b"copy.bin".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: "/nonexistent/never-read".into(), size: 7 }).await.unwrap();
        tx.send(FileOp::DriveDone { drive_id: drive }).await.unwrap();
        drop(tx);
        let drive_progress = crate::progress::DriveProgress::new("photos", Arc::new(Default::default()));
        let progress = Arc::new(crate::progress::Progress::new(vec![drive_progress.clone()]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget, startup_max_id: 1,
            progress: progress.clone(),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "photos".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(stats.files_deduped, 1);
        assert_eq!(drive_progress.uploaded_work.load(std::sync::atomic::Ordering::Relaxed), 0,
            "a Dup op must never add to uploaded_work");
    }
    #[tokio::test]
    async fn create_with_parents_recovers_a_readonly_stale_part() {
        // A run that crashes between set_readonly_blob and posix_rename
        // stands a 0o440 `.part`. A rerun must be able to recreate it.
        use std::os::unix::fs::PermissionsExt;
        let store_dir = tempfile::tempdir().unwrap();
        let storage = crate::storage::local::LocalStorage::new(store_dir.path());
        let hex = blake3::hash(b"payload").to_hex().to_string();
        let part = crate::storage::part_path(&hex);
        storage.mkdir_all(&parent_dir(&part)).await.unwrap();
        storage.write_file(&part, b"stale").await.unwrap();
        std::fs::set_permissions(store_dir.path().join(&part), std::fs::Permissions::from_mode(0o440)).unwrap();
        let mut handle = create_with_parents(&storage, &part).await.unwrap();
        handle.write_at(0, b"fresh").await.unwrap();
        handle.close().await.unwrap();
        assert_eq!(storage.read(&part).await.unwrap(), b"fresh");
    }
    #[tokio::test]
    async fn newstream_verifies_and_rejects_changed_content() {
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        // The file on disk does NOT match the hash the reader claims → mismatch path.
        std::fs::write(src_dir.path().join("big"), b"actual-content").unwrap();
        let claimed = blake3::hash(b"what-the-reader-saw");
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(crate::reader::FileOp::NewStream { id: 1, hash: claimed,
            hash_hex: claimed.to_hex().to_string(), rel_path: b"big".to_vec(), parent_dir: root, drive_id: drive,
            attrs: attrs(), abs_path: src_dir.path().join("big"), size: 14 }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(),
            conn: Arc::new(Mutex::new(conn)),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(stats.files_uploaded, 0, "mismatch is not an upload");
        assert_eq!(progress.errors.load(std::sync::atomic::Ordering::Relaxed), 1);
        // No blob, no part file, no row (§9: changed-during-backup).
        assert!(storage.stat(&crate::storage::content_path(&claimed.to_hex())).await.unwrap().is_none());
        assert!(storage.stat(&crate::storage::part_path(&claimed.to_hex())).await.unwrap().is_none());
        // Finding 4: the changed path must be surfaced, never silently dropped.
        assert_eq!(stats.changed_files, vec![b"big".to_vec()]);
        // Every `errors` increment pairs with an immediate note carrying the
        // path and reason, not just the end-of-run summary.
        let notes = crate::progress::drain_notes(&progress);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, crate::progress::NoteSeverity::Error);
        assert!(notes[0].1.contains("big") && notes[0].1.contains("changed during backup"), "{}", notes[0].1);
    }
    #[tokio::test]
    async fn mismatch_recovers_from_parked_dup_copy() {
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        // A: matches the claimed hash — the parked dup's own source copy.
        std::fs::write(src_dir.path().join("a"), b"payload").unwrap();
        // B: does NOT match — the file behind the original NewStream changed.
        std::fs::write(src_dir.path().join("b"), b"changed-content").unwrap();
        let claimed = blake3::hash(b"payload");
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        // Dup (id 1, source A) parks first — its blob hasn't committed yet.
        tx.send(FileOp::Dup { id: 1, hash_hex: claimed.to_hex().to_string(), rel_path: b"copy".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: src_dir.path().join("a"), size: 7 }).await.unwrap();
        // NewStream (id 1, source B) mismatches against the claimed hash.
        tx.send(FileOp::NewStream { id: 1, hash: claimed, hash_hex: claimed.to_hex().to_string(),
            rel_path: b"orig".to_vec(), parent_dir: root, drive_id: drive, attrs: attrs(),
            abs_path: src_dir.path().join("b"), size: 15 }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(),
            conn: Arc::new(Mutex::new(conn)),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        // Exactly one error: the changed original. The retry itself is not an error.
        assert_eq!(progress.errors.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(stats.files_uploaded, 1);
        assert_eq!(stats.files_deduped, 1);
        // Blob lands with A's content (the recovered source), not B's.
        let blob = storage.read(&crate::storage::content_path(&claimed.to_hex())).await.unwrap();
        assert_eq!(blob, b"payload");
        // Dup's symlink + row exist; the original mismatched path never got a row.
        assert_eq!(storage.read(std::path::Path::new("x/copy")).await.unwrap(), b"payload");
        assert!(storage.stat(std::path::Path::new("x/orig")).await.unwrap().is_none());
    }
    #[tokio::test]
    async fn later_dup_recovers_failed_id() {
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        std::fs::write(src_dir.path().join("changed"), b"not-what-was-hashed").unwrap();
        std::fs::write(src_dir.path().join("good"), b"payload").unwrap();
        let claimed = blake3::hash(b"payload");
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        // NewStream mismatches with no parked dups → id 1 becomes failed, 1 error.
        tx.send(FileOp::NewStream { id: 1, hash: claimed, hash_hex: claimed.to_hex().to_string(),
            rel_path: b"orig".to_vec(), parent_dir: root, drive_id: drive, attrs: attrs(),
            abs_path: src_dir.path().join("changed"), size: 19 }).await.unwrap();
        // A later Dup for the same id, with a good source, recovers it.
        tx.send(FileOp::Dup { id: 1, hash_hex: claimed.to_hex().to_string(), rel_path: b"copy".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: src_dir.path().join("good"), size: 7 }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(),
            conn: Arc::new(Mutex::new(conn)),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(progress.errors.load(std::sync::atomic::Ordering::Relaxed), 1, "error count stays at 1");
        assert_eq!(stats.files_deduped, 1);
        let blob = storage.read(&crate::storage::content_path(&claimed.to_hex())).await.unwrap();
        assert_eq!(blob, b"payload");
        assert_eq!(storage.read(std::path::Path::new("x/copy")).await.unwrap(), b"payload");
    }
    #[tokio::test]
    async fn every_error_note_site_pairs_with_the_errors_counter() {
        // Exercises the two remaining `errors.fetch_add` sites beyond the
        // NewStream-mismatch one already covered above: `recover_from_parked`
        // (every parked dup fails to recover) and `handle_dup`'s failed_ids
        // retry (a later Dup's own copy also doesn't match). Both must push
        // an `Error` note carrying the failing path, not just bump the count.
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        std::fs::write(src_dir.path().join("parked_bad"), b"also-not-it").unwrap();
        std::fs::write(src_dir.path().join("retry_bad"), b"still-not-it").unwrap();
        let claimed = blake3::hash(b"payload");
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        // A dup parks before its NewStream arrives, then the NewStream
        // mismatches, and the parked dup's own copy ALSO fails to verify —
        // `recover_from_parked` returns None, one error note per stranded dup.
        tx.send(FileOp::Dup { id: 1, hash_hex: claimed.to_hex().to_string(), rel_path: b"parked".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: src_dir.path().join("parked_bad"), size: 11 }).await.unwrap();
        tx.send(FileOp::NewStream { id: 1, hash: claimed, hash_hex: claimed.to_hex().to_string(),
            rel_path: b"orig".to_vec(), parent_dir: root, drive_id: drive, attrs: attrs(),
            abs_path: src_dir.path().join("parked_bad"), size: 11 }).await.unwrap();
        // A later Dup for the now-failed id, whose own source also mismatches.
        tx.send(FileOp::Dup { id: 1, hash_hex: claimed.to_hex().to_string(), rel_path: b"retry".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: src_dir.path().join("retry_bad"), size: 12 }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        run_content_sync(SyncCtx { rx, storage: storage.clone(),
            conn: Arc::new(Mutex::new(conn)),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(progress.errors.load(std::sync::atomic::Ordering::Relaxed), 3,
            "original NewStream + stranded parked dup + failed retry");
        let notes = crate::progress::drain_notes(&progress);
        assert_eq!(notes.len(), 3, "one note per counted error");
        assert!(notes.iter().all(|(sev, _)| *sev == crate::progress::NoteSeverity::Error));
        assert!(notes.iter().any(|(_, m)| m.contains("orig") && m.contains("changed during backup")));
        assert!(notes.iter().any(|(_, m)| m.contains("parked") && m.contains("could not recover")));
        assert!(notes.iter().any(|(_, m)| m.contains("retry") && m.contains("recovery retry")));
    }
    #[tokio::test]
    async fn delete_removes_symlink_then_row() {
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex), b"payload").await.unwrap();
        let target = crate::storage::symlink_rel_target(std::path::Path::new("x/f"), &hex);
        storage.mkdir_all(std::path::Path::new("x")).await.unwrap();
        storage.symlink(&target, std::path::Path::new("x/f"), 0).await.unwrap();
        crate::db::insert_hash(&conn, 1, hash.as_bytes(), 7).unwrap();
        crate::db::upsert_files(&conn, &[FileRow { id: 1, parent_dir: root, name: b"f".to_vec(), attrs: attrs() }]).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(FileOp::Delete { drive_id: drive, parent_dir: root, rel_path: b"f".to_vec() }).await.unwrap();
        // Idempotent: a second Delete for the same (already-gone) path stays Ok.
        tx.send(FileOp::Delete { drive_id: drive, parent_dir: root, rel_path: b"f".to_vec() }).await.unwrap();
        drop(tx);
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(stats.deleted, 2);
        assert!(storage.stat(std::path::Path::new("x/f")).await.unwrap().is_none());
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }
    #[tokio::test]
    async fn dir_batch_upserts_rows() {
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        // Pre-resolved dir rows (as the scanner would emit): explicit ids under
        // the drive root, parents-first.
        let rows = vec![
            crate::db::DirRecord { dir_id: root + 1, parent: root, name: b"dir1".to_vec(), attrs: attrs() },
            crate::db::DirRecord { dir_id: root + 2, parent: root, name: b"dir2".to_vec(), attrs: attrs() },
        ];
        tx.send(FileOp::DirBatch { rows }).await.unwrap();
        drop(tx);
        run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        let n: i64 = {
            let c = conn.lock().unwrap();
            c.query_row("SELECT COUNT(*) FROM dirs WHERE parent IS NOT NULL", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(n, 2);
        // Dir rows are DB-only: no per-row storage entry appears in the link
        // tree (the content shard dirs, by contrast, are pre-created by the
        // sync prologue regardless of what ops arrive).
        assert!(storage.stat(std::path::Path::new("x/dir1")).await.unwrap().is_none());
        assert!(storage.stat(std::path::Path::new("x/dir2")).await.unwrap().is_none());
        assert!(storage.stat(std::path::Path::new("content/00")).await.unwrap().is_some());
    }
    #[tokio::test]
    async fn size_trigger_commits_mid_stream() {
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(crate::consts::GROUP_MAX_FILES + 8);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let total_ops = crate::consts::GROUP_MAX_FILES + 1;
        for i in 0..total_ops {
            let bytes = format!("distinct-content-{i}").into_bytes();
            let hash = blake3::hash(&bytes);
            tx.send(FileOp::New { id: i as i64 + 1, hash_hex: hash.to_hex().to_string(),
                rel_path: format!("f{i}").into_bytes(), parent_dir: root, drive_id: drive, attrs: attrs(), bytes }).await.unwrap();
        }
        let conn_for_task = conn.clone();
        let handle = tokio::spawn(run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn_for_task,
            budget, startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }));
        // Channel stays open (tx not dropped yet): only a size-triggered commit,
        // not idle/DriveDone, can make rows visible at this point.
        let mut visible = 0i64;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let c = conn.lock().unwrap();
            visible = c.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
            drop(c);
            if visible >= crate::consts::GROUP_MAX_FILES as i64 { break; }
        }
        assert!(visible >= crate::consts::GROUP_MAX_FILES as i64,
            "expected size-triggered commit to land at least {} rows, got {visible}", crate::consts::GROUP_MAX_FILES);
        drop(tx);
        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.files_uploaded, total_ops as u64);
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(n, total_ops as i64);
    }
    #[tokio::test]
    async fn concurrent_dispatch_preserves_group_invariants() {
        // §9 concurrent dispatch: enough distinct News to exceed the in-flight
        // bound several times over, plus Dups interleaved for the first few
        // ids (some landing before their New commits, exercising the park
        // path under concurrency), then DriveDone. Every blob must land at
        // its final path, every row must be present, and every dup counted
        // exactly once.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let total_news = crate::consts::SYNC_INFLIGHT_FILES * 3;
        let (tx, rx) = tokio::sync::mpsc::channel(total_news + 32);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let mut hexes = Vec::with_capacity(total_news);
        for i in 0..total_news {
            let bytes = format!("concurrent-content-{i}").into_bytes();
            let hash = blake3::hash(&bytes);
            hexes.push(hash.to_hex().to_string());
            tx.send(FileOp::New { id: i as i64 + 1, hash_hex: hash.to_hex().to_string(),
                rel_path: format!("orig{i}").into_bytes(), parent_dir: root, drive_id: drive, attrs: attrs(), bytes }).await.unwrap();
        }
        // Dups for the first few ids, interleaved right after their News: may
        // race ahead of the in-flight write and land while it's still parked.
        for (i, hex) in hexes.iter().take(4).enumerate() {
            tx.send(FileOp::Dup { id: i as i64 + 1, hash_hex: hex.clone(),
                rel_path: format!("copy{i}").into_bytes(), parent_dir: root, drive_id: drive, attrs: attrs(),
                abs_path: "/nonexistent/never-read".into(), size: 20 }).await.unwrap();
        }
        tx.send(FileOp::DriveDone { drive_id: drive }).await.unwrap();
        drop(tx);
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget, startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!(stats.files_uploaded, total_news as u64);
        assert_eq!(stats.files_deduped, 4);
        for (i, hex) in hexes.iter().enumerate() {
            let blob = storage.read(&crate::storage::content_path(hex)).await.unwrap();
            assert_eq!(blob, format!("concurrent-content-{i}").into_bytes());
            assert!(storage.stat(&crate::storage::part_path(hex)).await.unwrap().is_none(),
                "no part file should survive for id {i}");
            let orig = storage.read(std::path::Path::new(&format!("x/orig{i}"))).await.unwrap();
            assert_eq!(orig, format!("concurrent-content-{i}").into_bytes());
        }
        for i in 0..4 {
            let copy = storage.read(std::path::Path::new(&format!("x/copy{i}"))).await.unwrap();
            assert_eq!(copy, format!("concurrent-content-{i}").into_bytes());
        }
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(n, total_news as i64 + 4, "one row per original plus one per dup");
        for i in 0..4 {
            let dup_rows: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = ?1", [i as i64 + 1],
                |r| r.get(0)).unwrap();
            assert_eq!(dup_rows, 2, "orig + exactly one dup row for id {i}");
        }
    }
    #[tokio::test]
    async fn inflight_dup_parks_until_commit() {
        // A Dup for an id whose New was JUST sent in the same batch (no
        // commit trigger has fired yet, so the write may still be in the
        // in-flight set when the Dup is dispatched) must still park and land
        // correctly once the group commits — the park path must survive
        // concurrent dispatch, not just the fully-serial ordering.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        tx.send(FileOp::New { id: 1, hash_hex: hex.clone(), rel_path: b"orig".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), bytes: b"payload".to_vec() }).await.unwrap();
        tx.send(FileOp::Dup { id: 1, hash_hex: hex.clone(), rel_path: b"copy".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), abs_path: "/nonexistent/never-read".into(), size: 7 }).await.unwrap();
        tx.send(FileOp::DriveDone { drive_id: drive }).await.unwrap();
        drop(tx);
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget, startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await.unwrap();
        assert_eq!((stats.files_uploaded, stats.files_deduped), (1, 1));
        assert_eq!(storage.read(std::path::Path::new("x/orig")).await.unwrap(), b"payload");
        assert_eq!(storage.read(std::path::Path::new("x/copy")).await.unwrap(), b"payload");
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }
    #[tokio::test]
    async fn one_inflight_write_failure_aborts_after_draining_the_rest() {
        // §9 concurrent dispatch drain rule: an error from one in-flight New
        // must still propagate out of `run_content_sync` (whole-task-aborts
        // is unchanged), but only after every other in-flight member of the
        // same batch has been drained — never leaving the set half-reaped.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let bad_bytes = b"will-fail".to_vec();
        let bad_hash = blake3::hash(&bad_bytes);
        let bad_hex = bad_hash.to_hex().to_string();
        // The shard dir mkdir (main loop, before spawning) succeeds
        // normally; a DIRECTORY pre-created at the exact `.part` path makes
        // `create` (EISDIR) fail INSIDE the spawned future itself, so this
        // exercises a reaped in-flight error, not a synchronous dispatch one.
        storage.mkdir_all(&crate::storage::part_path(&bad_hex)).await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let budget = Arc::new(tokio::sync::Semaphore::new(crate::consts::BUFFER_BUDGET_BYTES as usize));
        // Several good News alongside the one doomed to fail, all within one
        // batch small enough to still be in-flight together.
        for i in 0..4 {
            let bytes = format!("good-content-{i}").into_bytes();
            let hash = blake3::hash(&bytes);
            tx.send(FileOp::New { id: i as i64 + 1, hash_hex: hash.to_hex().to_string(),
                rel_path: format!("good{i}").into_bytes(), parent_dir: root, drive_id: drive, attrs: attrs(), bytes }).await.unwrap();
        }
        tx.send(FileOp::New { id: 5, hash_hex: bad_hex.clone(), rel_path: b"bad".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), bytes: bad_bytes }).await.unwrap();
        drop(tx);
        let result = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget, startup_max_id: 0,
            progress: Arc::new(crate::progress::Progress::new(vec![])),
            pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(), inventory: None }).await;
        assert!(result.is_err(), "the one failing write must abort the whole task");
        // The good Ns' spawned writes were allowed to finish before the error
        // propagated (the drain rule, not a `JoinSet` drop aborting them
        // mid-flight): their part files exist even though the group never
        // reached commit and got renamed to final names.
        for i in 0..4 {
            let hash = blake3::hash(format!("good-content-{i}").as_bytes());
            let part = crate::storage::part_path(hash.to_hex().as_str());
            assert!(storage.stat(&part).await.unwrap().is_some(), "good New {i}'s write must have completed, not been aborted");
        }
        // The group never committed (the error preempted commit_group), so
        // none of the good News' rows made it into the DB either — the
        // database-lags-storage invariant holds even under concurrent
        // dispatch: a crash/abort loses at most the whole open group.
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "no partial rows from a group that never committed");
    }
    #[tokio::test]
    async fn stream_upload_pipelines_several_chunks_and_reassembles_content() {
        // Drives `stream_upload` directly with a tiny `chunk_bytes` (the
        // read/hash loop's parameter, distinct from the production
        // `UPLOAD_CHUNK_BYTES`) so several wire requests land in flight
        // together without needing a multi-megabyte fixture. Content spans
        // exactly `UPLOAD_INFLIGHT_REQUESTS` requests plus a short final one
        // (chunk_bytes doubles as the request size here, since `LocalStorage`
        // defaults `preferred_request_bytes` to `UPLOAD_CHUNK_BYTES`, larger
        // than this whole fixture — so each read chunk is exactly one wire
        // request), so the in-flight cap is hit at least once and the last
        // request is a partial.
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let chunk_bytes = 16usize;
        let full_chunks = crate::consts::UPLOAD_INFLIGHT_REQUESTS + 1;
        let mut content = Vec::new();
        for i in 0..full_chunks {
            content.extend(std::iter::repeat_n(b'a' + (i as u8 % 26), chunk_bytes));
        }
        content.extend_from_slice(b"tail"); // a final, shorter-than-chunk_bytes chunk
        let src_path = src_dir.path().join("big");
        std::fs::write(&src_path, &content).unwrap();
        let expected_hash = blake3::hash(&content);
        let hex = expected_hash.to_hex().to_string();
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let part = crate::storage::part_path(&hex);
        storage.mkdir_all(&parent_dir(&part)).await.unwrap();
        let handle = storage.create(&part).await.unwrap();
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let ctx = SyncCtx {
            rx: tokio::sync::mpsc::channel(1).1,
            storage: storage.clone(),
            conn: Arc::new(Mutex::new(crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap())),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)),
            startup_max_id: 0,
            progress: progress.clone(),
            pending_rows: Arc::new(Default::default()),
            labels: HashMap::new(),
            inventory: None,
        };
        let hash = stream_upload(&ctx, &src_path, handle, chunk_bytes).await.unwrap();
        assert_eq!(hash, expected_hash, "chunk hashing in read order must match a whole-file hash");
        let written = storage.read(&part).await.unwrap();
        assert_eq!(written, content, "pipelined requests must reassemble at their exact offsets");
        assert_eq!(progress.uploaded_bytes.load(std::sync::atomic::Ordering::Relaxed), content.len() as u64,
            "every request's bytes counted exactly once, regardless of completion order");
    }
    #[tokio::test]
    async fn stream_upload_genuinely_overlaps_wire_requests() {
        // TODO.md: "Upload-pipelining test observes only final state — add a
        // storage double recording write offsets/overlap so a silently-
        // serialised pipeline or offset regression is caught directly." This
        // closes that ticket: `ObservingStorage` wraps `LocalStorage`,
        // recording each write's (offset, len) plus a live in-flight counter
        // sampled at both dispatch and completion, so re-serialisation (every
        // observed concurrency == 1) is distinguishable from real pipelining
        // (concurrency > 1 at least once) — the earlier test only checked
        // reassembled bytes, which a fully-serial pipeline would also pass.
        let store_dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let request_bytes = 16usize;
        let full_requests = crate::consts::UPLOAD_INFLIGHT_REQUESTS * 2;
        let content: Vec<u8> = (0..full_requests * request_bytes).map(|i| (i % 251) as u8).collect();
        let src_path = src_dir.path().join("big");
        std::fs::write(&src_path, &content).unwrap();
        let expected_hash = blake3::hash(&content);
        let hex = expected_hash.to_hex().to_string();
        let inner = crate::storage::local::LocalStorage::new(store_dir.path());
        let observed: Arc<Mutex<Vec<(u64, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let max_concurrent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let storage: Arc<dyn crate::storage::Storage> = Arc::new(ObservingStorage {
            inner, request_bytes, observed: observed.clone(), max_concurrent: max_concurrent.clone(), live: live.clone(),
        });
        let part = crate::storage::part_path(&hex);
        storage.mkdir_all(&parent_dir(&part)).await.unwrap();
        let handle = storage.create(&part).await.unwrap();
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let ctx = SyncCtx {
            rx: tokio::sync::mpsc::channel(1).1,
            storage: storage.clone(),
            conn: Arc::new(Mutex::new(crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap())),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)),
            startup_max_id: 0,
            progress: progress.clone(),
            pending_rows: Arc::new(Default::default()),
            labels: HashMap::new(),
            inventory: None,
        };
        let hash = stream_upload(&ctx, &src_path, handle, crate::consts::UPLOAD_CHUNK_BYTES).await.unwrap();
        assert_eq!(hash, expected_hash);
        let written = storage.read(&part).await.unwrap();
        assert_eq!(written, content, "full reassembly coverage, no gaps");
        let mut writes = observed.lock().unwrap().clone();
        writes.sort_by_key(|(offset, _)| *offset);
        let mut cursor = 0u64;
        for (offset, len) in &writes {
            assert_eq!(*offset, cursor, "no overlap and no gap between consecutive requests");
            cursor += *len as u64;
        }
        assert_eq!(cursor, content.len() as u64, "requests cover the whole file exactly once");
        assert!(max_concurrent.load(std::sync::atomic::Ordering::Relaxed) > 1,
            "requests must genuinely overlap in flight, not silently re-serialise one at a time");
    }
    #[tokio::test]
    async fn store_inventory_lists_final_blobs_and_skips_transients() {
        let store_dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        // Two final blobs in different shards, plus a `.part` that must not
        // be inventoried (skipping it is what lets the normal upload path
        // heal an interrupted transfer instead of trusting its remnant).
        let (hash_a, hash_b) = (blake3::hash(b"aa"), blake3::hash(b"bbb"));
        let (hex_a, hex_b) = (hash_a.to_hex().to_string(), hash_b.to_hex().to_string());
        for hex in [&hex_a, &hex_b] {
            storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        }
        storage.write_file(&crate::storage::content_path(&hex_a), b"aa").await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex_b), b"bbb").await.unwrap();
        storage.write_file(&crate::storage::part_path(&hex_a), b"a").await.unwrap();
        let inventory = load_store_inventory(&storage).await.unwrap();
        assert_eq!(inventory.len(), 2, "two final blobs, no transients");
        assert_eq!(inventory.get(&hex_a), Some(&2));
        assert_eq!(inventory.get(&hex_b), Some(&3));
    }
    #[tokio::test]
    async fn inventory_hit_catalogues_new_without_rewriting_the_blob() {
        // §11 suspect-state inventory: a blob already final on the target at
        // the expected size is adopted — catalogued, symlinked, counted — but
        // never rewritten and never credited to uploaded_bytes. The planted
        // blob deliberately differs in CONTENT (same size) so any rewrite
        // would be visible in the bytes.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex), b"AAAAAAA").await.unwrap(); // same 7 bytes
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(FileOp::New { id: 1, hash_hex: hex.clone(), rel_path: b"orig".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), bytes: b"payload".to_vec() }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(),
            inventory: Some([(hex.clone(), 7u64)].into()) }).await.unwrap();
        assert_eq!(stats.files_uploaded, 1, "the skip still counts as a completed file");
        assert_eq!(stats.blobs_adopted, 1, "the skip is counted as an adoption");
        assert_eq!(progress.uploaded_bytes.load(std::sync::atomic::Ordering::Relaxed), 0,
            "nothing crossed the wire — no uploaded_bytes credit");
        assert_eq!(storage.read(&crate::storage::content_path(&hex)).await.unwrap(), b"AAAAAAA",
            "the pre-existing blob was adopted, not rewritten");
        assert!(storage.stat(&crate::storage::part_path(&hex)).await.unwrap().is_none(),
            "no .part was ever created for the skipped upload");
        assert_eq!(storage.read(std::path::Path::new("x/orig")).await.unwrap(), b"AAAAAAA",
            "the symlink was still created and resolves");
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "the row committed through the normal group path");
    }
    #[tokio::test]
    async fn inventory_size_mismatch_reuploads_and_heals() {
        // A blob at the right name but wrong size (a crash-truncated write)
        // must NOT be trusted: the normal upload path overwrites and heals.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex), b"sho").await.unwrap(); // truncated remnant
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(FileOp::New { id: 1, hash_hex: hex.clone(), rel_path: b"orig".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(), bytes: b"payload".to_vec() }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(),
            inventory: Some([(hex.clone(), 3u64)].into()) }).await.unwrap();
        assert_eq!(stats.files_uploaded, 1);
        assert_eq!(stats.blobs_adopted, 0, "a size mismatch is a re-upload, never an adoption");
        assert_eq!(storage.read(&crate::storage::content_path(&hex)).await.unwrap(), b"payload",
            "the truncated remnant was overwritten with the real content");
        assert_eq!(progress.uploaded_bytes.load(std::sync::atomic::Ordering::Relaxed), 7,
            "the healing upload's bytes are credited normally");
    }
    #[tokio::test]
    async fn inventory_hit_skips_newstream_without_reading_the_source() {
        // The NewStream path consults the inventory before opening the source
        // or creating a .part: a nonexistent abs_path proves nothing was read
        // or transferred, yet the file is catalogued normally.
        let store_dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&db_dir.path().join("f.sqlite")).unwrap();
        let drive = crate::db::register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = crate::db::ensure_root(&conn, drive).unwrap();
        let conn = Arc::new(Mutex::new(conn));
        let storage: Arc<dyn crate::storage::Storage> =
            Arc::new(crate::storage::local::LocalStorage::new(store_dir.path()));
        let hash = blake3::hash(b"payload");
        let hex = hash.to_hex().to_string();
        storage.mkdir_all(std::path::Path::new(&format!("content/{}", &hex[..2]))).await.unwrap();
        storage.write_file(&crate::storage::content_path(&hex), b"payload").await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(FileOp::NewStream { id: 1, hash, hash_hex: hex.clone(), rel_path: b"big".to_vec(),
            parent_dir: root, drive_id: drive, attrs: attrs(),
            abs_path: "/nonexistent/never-read".into(), size: 7 }).await.unwrap();
        drop(tx);
        let progress = Arc::new(crate::progress::Progress::new(vec![]));
        let stats = run_content_sync(SyncCtx { rx, storage: storage.clone(), conn: conn.clone(),
            budget: Arc::new(tokio::sync::Semaphore::new(1 << 20)), startup_max_id: 0,
            progress: progress.clone(), pending_rows: Arc::new(Default::default()),
            labels: [(drive, "x".to_string())].into(),
            inventory: Some([(hex.clone(), 7u64)].into()) }).await.unwrap();
        assert_eq!(stats.files_uploaded, 1);
        assert_eq!(stats.blobs_adopted, 1, "the NewStream skip is counted as an adoption");
        assert_eq!(progress.errors.load(std::sync::atomic::Ordering::Relaxed), 0,
            "the unreadable source was never opened");
        assert_eq!(progress.uploaded_bytes.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(storage.read(std::path::Path::new("x/big")).await.unwrap(), b"payload");
        let c = conn.lock().unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
