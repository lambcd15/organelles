//! DB-sync cycle and trigger loop (§10). Never overlapping: one task, one loop.

use crate::cache::TargetState;
use crate::consts::{DB_PAGE_BYTES, SYNC_MAX_STALENESS_SECS, SYNC_MIN_INTERVAL_SECS, SYNC_PENDING_ROWS};
use crate::error::{Error, Result};
use crate::pagediff::{page_diff, DeltaOp};
use crate::progress::Progress;
use crate::storage::Storage;
use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub const REMOTE_DB: &str = "files.sqlite";
pub const REMOTE_DB_NEW: &str = "files.sqlite.new";
pub const SIDECAR_PATH: &str = "content/.files.blake3";
pub const SIDECAR_NEW: &str = "content/.files.blake3.new";

/// Trigger thresholds for `run_db_sync` (§10); a testability seam over `consts`.
#[derive(Clone, Copy)]
pub struct SyncTriggers { pub pending_rows: u64, pub max_staleness_secs: u64, pub min_interval_secs: u64 }
impl Default for SyncTriggers {
    fn default() -> Self {
        Self { pending_rows: SYNC_PENDING_ROWS, max_staleness_secs: SYNC_MAX_STALENESS_SECS,
               min_interval_secs: SYNC_MIN_INTERVAL_SECS }
    }
}

/// One §10 cycle: checkpoint (the watermark), then diff/push/rotate. The
/// checkpoint bounds what the push confirms: rows committed after it wait
/// for the next cycle.
///
/// Destination blob durability is deliberately not enforced (rsync/rclone/
/// sftp all default to no destination fsync): the pushed DB confirms content
/// that was written and acked, and recovery already tolerates a destination
/// power cut losing its writeback window (sidecar-validated DB,
/// unclean-shutdown tail verification).
pub async fn sync_cycle(conn: &Arc<Mutex<Connection>>, storage: &Arc<dyn Storage>, state: &TargetState,
                        progress: &Arc<Progress>) -> Result<()> {
    // Footer visibility (§ display round 6): the dashboard shows a yellow
    // "syncing db" spinner while a cycle runs and a grey lag figure between
    // them; both flags must clear on EVERY exit, success or failure.
    progress.db_syncing.store(true, Relaxed);
    let outcome = async {
        checkpoint_and_snapshot(conn, state).await?;
        diff_push_and_rotate(storage, state, progress).await
    }.await;
    progress.db_syncing.store(false, Relaxed);
    progress.db_push_chunks_left.store(0, Relaxed);
    outcome?;
    *progress.db_last_push.lock().unwrap() = std::time::Instant::now();
    // Per-op-class wire timings since the last cycle (§9 round 5): the one
    // line that attributes a slow stretch to its op class in the field.
    if let Some(summary) = storage.take_op_stats() {
        crate::progress::info(progress, format!("wire: {summary}"));
    }
    Ok(())
}

/// Step 1 of §10, under the DB lock (milliseconds): checkpoint, then copy
/// live -> .tmp. This is the watermark `sync_cycle`'s doc comment refers to.
async fn checkpoint_and_snapshot(conn: &Arc<Mutex<Connection>>, state: &TargetState) -> Result<()> {
    let (db_path, tmp_path) = (state.db_path.clone(), state.tmp_path.clone());
    let conn = conn.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let c = conn.lock().unwrap();
        crate::db::checkpoint_truncate(&c)?;
        // reflink=auto semantics: plain copy is the universal fallback (§10).
        std::fs::copy(&db_path, &tmp_path).map_err(|source| Error::Storage {
            op: "snapshot copy", entity: tmp_path.display().to_string(), source,
            hint: "check free space in the cache directory" })?;
        Ok(())
    }).await.expect("blocking task")
}

/// Steps 2-4 of §10: page diff, remote push, local rotation. Runs after the
/// checkpoint (step 1) has already happened.
async fn diff_push_and_rotate(storage: &Arc<dyn Storage>, state: &TargetState, progress: &Arc<Progress>) -> Result<()> {
    // Step 2 — lock-free page diff.
    let (snap_path, tmp_path) = (state.snapshot_path.clone(), state.tmp_path.clone());
    let (deltas, new_bytes_hash) = tokio::task::spawn_blocking(move || -> Result<_> {
        let old = std::fs::read(&snap_path).unwrap_or_default(); // absent snapshot = empty base (fresh target)
        let new = std::fs::read(&tmp_path).map_err(|source| Error::Storage {
            op: "read checkpoint", entity: tmp_path.display().to_string(), source,
            hint: "the sync cycle race-protects this file; was the cache dir tampered with?" })?;
        Ok((page_diff(&old, &new, DB_PAGE_BYTES), blake3::hash(&new)))
    }).await.expect("blocking task")?;
    // Step 3 — remote atomic push: copy-data, patch, fsync, sidecar, renames.
    let (remote_db, remote_db_new) = (Path::new(REMOTE_DB), Path::new(REMOTE_DB_NEW));
    let (sidecar_path, sidecar_new) = (Path::new(SIDECAR_PATH), Path::new(SIDECAR_NEW));
    if storage.stat(remote_db).await?.is_some() {
        storage.copy_data(remote_db, remote_db_new).await?;
    } else {
        storage.write_file(remote_db_new, &[]).await?; // fresh target: build from empty
    }
    // §10 round 6 (field finding): pushing delta pages one awaited 4 KB
    // write at a time serialised thousands of round trips through a pipe
    // already saturated by blob traffic — a large cycle's push took minutes
    // and read as a throughput dive. Contiguous pages coalesce into runs up
    // to the backend's preferred request size, dispatched concurrently on
    // cloned handles, with the remaining-chunk count published live for the
    // footer's "syncing db [N]".
    let (runs, truncate_len) = coalesce_delta_writes(deltas, storage.preferred_request_bytes());
    let mut handle = storage.open_write(remote_db_new).await?; // trait method: open existing for positioned writes
    push_delta_runs(&mut handle, runs, progress).await?;
    if let Some(len) = truncate_len {
        handle.truncate(len).await?;
    }
    handle.sync().await?;
    handle.close().await?;
    storage.mkdir_all(Path::new("content")).await?;
    storage.write_file(sidecar_new, new_bytes_hash.as_bytes()).await?;
    storage.posix_rename(remote_db_new, remote_db).await?;
    storage.posix_rename(sidecar_new, sidecar_path).await?;
    // Step 4 — local rotation (§10).
    let _ = std::fs::remove_file(&state.prev_path);
    if state.snapshot_path.exists()
        && let Err(e) = std::fs::rename(&state.snapshot_path, &state.prev_path) {
            crate::progress::warn(progress, format!("could not rotate snapshot to .prev: {e}"));
        }
    std::fs::rename(&state.tmp_path, &state.snapshot_path).map_err(|source| Error::Storage {
        op: "rotate snapshot", entity: state.snapshot_path.display().to_string(), source,
        hint: "cache directory permissions changed mid-run?" })?;
    let _ = std::fs::remove_file(&state.prev_path);
    Ok(())
}

/// Bound on concurrently in-flight DB-push write runs: enough to hide
/// per-request latency without letting the push monopolise the wire against
/// live blob traffic (which shares the session).
const DB_PUSH_INFLIGHT_RUNS: usize = 16;

/// Merge contiguous `DeltaOp::Write`s into runs capped at `max_run_bytes`,
/// and pull out the trailing truncate if any. Appended pages (the common
/// case for insert-heavy cycles) coalesce into near-`max_run_bytes` writes;
/// scattered B-tree churn stays as small runs.
fn coalesce_delta_writes(deltas: Vec<DeltaOp>, max_run_bytes: usize) -> (Vec<(u64, Vec<u8>)>, Option<u64>) {
    let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut truncate_len = None;
    for op in deltas {
        match op {
            DeltaOp::Write { offset, bytes } => {
                if let Some((run_offset, run)) = runs.last_mut()
                    && *run_offset + run.len() as u64 == offset
                    && run.len() + bytes.len() <= max_run_bytes
                {
                    run.extend_from_slice(&bytes);
                } else {
                    runs.push((offset, bytes));
                }
            }
            DeltaOp::Truncate { len } => truncate_len = Some(len),
        }
    }
    (runs, truncate_len)
}

/// Write every run concurrently on cloned handles, at most
/// `DB_PUSH_INFLIGHT_RUNS` outstanding, decrementing the footer's live
/// remaining-chunk gauge as each lands. Drains everything before
/// propagating the first error (an abandoned push is redone from scratch
/// next cycle, so nothing needs requeuing).
async fn push_delta_runs(handle: &mut Box<dyn crate::storage::WriteHandle>,
    runs: Vec<(u64, Vec<u8>)>, progress: &Arc<Progress>) -> Result<()> {
    progress.db_push_chunks_left.store(runs.len() as u64, Relaxed);
    let mut inflight: tokio::task::JoinSet<Result<Box<dyn crate::storage::WriteHandle>>> = tokio::task::JoinSet::new();
    let mut idle: Vec<Box<dyn crate::storage::WriteHandle>> = Vec::new();
    let mut first_err: Option<crate::error::Error> = None;
    for (offset, bytes) in runs {
        // Reuse an idle clone, mint one under the cap, else reap for one;
        // None once an error is seen, which stops dispatching new runs.
        let run_handle = loop {
            if first_err.is_some() {
                break None;
            }
            if let Some(h) = idle.pop() {
                break Some(h);
            }
            if inflight.len() < DB_PUSH_INFLIGHT_RUNS {
                break Some(handle.try_clone()?);
            }
            reap_push_run(&mut inflight, &mut idle, &mut first_err, progress).await;
        };
        let Some(run_handle) = run_handle else { break };
        inflight.spawn(async move {
            let mut h = run_handle;
            h.write_at(offset, &bytes).await?;
            Ok(h)
        });
    }
    while !inflight.is_empty() {
        reap_push_run(&mut inflight, &mut idle, &mut first_err, progress).await;
    }
    first_err.map_or(Ok(()), Err)
}

async fn reap_push_run(inflight: &mut tokio::task::JoinSet<Result<Box<dyn crate::storage::WriteHandle>>>,
    idle: &mut Vec<Box<dyn crate::storage::WriteHandle>>, first_err: &mut Option<crate::error::Error>,
    progress: &Arc<Progress>) {
    if let Some(res) = inflight.join_next().await {
        match res.expect("db push run task panicked") {
            Ok(h) => {
                progress.db_push_chunks_left.fetch_sub(1, Relaxed);
                idle.push(h);
            }
            Err(e) if first_err.is_none() => *first_err = Some(e),
            Err(_) => {}
        }
    }
}

/// Trigger loop (§10): rows-pending OR staleness ceiling, spaced by the
/// minimum interval; backoff on failure; one final cycle on shutdown.
///
/// `shutdown` is dbsync's OWN watch channel (Finding 7), distinct from the
/// reader/UI shutdown watch: main only signals it after the content-sync
/// task has drained (`sync_handle` awaited), so the final cycle here always
/// sees every row content-sync ever will produce, rather than racing it. This
/// is what makes the final cycle's checkpoint a true watermark rather than a
/// mid-run approximation of one: with content-sync gone, nothing can finalise
/// a new blob (or commit a new row) underneath that last checkpoint, so
/// `sync_cycle`'s ordering argument applies unchanged, just with no
/// concurrent writer left to race.
pub async fn run_db_sync(conn: Arc<Mutex<Connection>>, storage: Arc<dyn Storage>,
                         state: TargetState, pending_rows: Arc<AtomicU64>,
                         mut shutdown: tokio::sync::watch::Receiver<bool>,
                         triggers: SyncTriggers, progress: Arc<Progress>) -> Result<()> {
    let mut last_cycle = std::time::Instant::now();
    let mut oldest_pending: Option<std::time::Instant> = None;
    let mut backoff_secs = 1u64;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            _ = shutdown.changed() => {
                run_final_cycle_if_pending(&conn, &storage, &state, &pending_rows, &progress).await;
                return Ok(());
            }
        }
        // Track when the current pending batch started aging.
        let pending = pending_rows.load(Relaxed);
        if pending > 0 && oldest_pending.is_none() { oldest_pending = Some(std::time::Instant::now()); }
        let stale = oldest_pending.is_some_and(|t| t.elapsed().as_secs() >= triggers.max_staleness_secs);
        let spaced = last_cycle.elapsed().as_secs() >= triggers.min_interval_secs;
        if pending == 0 || !(stale || (spaced && pending >= triggers.pending_rows)) { continue; }
        match sync_cycle(&conn, &storage, &state, &progress).await {
            Ok(()) => {
                pending_rows.fetch_sub(pending.min(pending_rows.load(Relaxed)), Relaxed);
                oldest_pending = None;
                last_cycle = std::time::Instant::now();
                backoff_secs = 1;
            }
            Err(e) => {
                tracing_warn(&progress, &e);
                // Backoff must still notice shutdown (Finding 7): up to 60s of
                // unconditional sleep would otherwise ignore a pending final
                // cycle for a full minute after the last failure.
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)) => {}
                    _ = shutdown.changed() => {
                        run_final_cycle_if_pending(&conn, &storage, &state, &pending_rows, &progress).await;
                        return Ok(());
                    }
                }
                backoff_secs = (backoff_secs * 2).min(60);
            }
        }
    }
}

/// Shutdown's last chance to push (Finding 7): run one more cycle iff rows
/// are still pending, warning rather than silently swallowing a failure.
async fn run_final_cycle_if_pending(conn: &Arc<Mutex<Connection>>, storage: &Arc<dyn Storage>,
    state: &TargetState, pending_rows: &AtomicU64, progress: &Arc<Progress>) {
    if pending_rows.load(Relaxed) == 0 { return; }
    if let Err(e) = sync_cycle(conn, storage, state, progress).await {
        crate::progress::warn(progress, format!("final DB sync cycle failed, remote may lag local state: {e}"));
    }
}

fn tracing_warn(progress: &Arc<Progress>, e: &Error) {
    crate::progress::warn(progress, format!("DB push failed, will retry: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesce_merges_contiguous_runs_and_splits_on_gaps_and_caps() {
        let page = |offset: u64, fill: u8| DeltaOp::Write { offset, bytes: vec![fill; 4] };
        // Contiguous pages merge; the gap at 20 starts a new run.
        let (runs, trunc) = coalesce_delta_writes(
            vec![page(0, 1), page(4, 2), page(8, 3), page(20, 4), DeltaOp::Truncate { len: 64 }], 100);
        assert_eq!(trunc, Some(64));
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0], (0, vec![1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3]));
        assert_eq!(runs[1], (20, vec![4, 4, 4, 4]));
        // The cap splits a contiguous stretch: 3 pages at a 8-byte cap = 2 runs.
        let (runs, trunc) = coalesce_delta_writes(vec![page(0, 5), page(4, 6), page(8, 7)], 8);
        assert_eq!(trunc, None);
        assert_eq!(runs, vec![(0, vec![5, 5, 5, 5, 6, 6, 6, 6]), (8, vec![7, 7, 7, 7])]);
        // Empty input: no runs, no truncate.
        assert_eq!(coalesce_delta_writes(vec![], 8), (vec![], None));
    }
}
