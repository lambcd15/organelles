//! Startup state settlement (§11): sidecar-validated basis, live DB kept.
//!
//! Also covers §11 step 6, unconfirmed-tail verification (`verify_unconfirmed_tail`):
//! lazy durability (§9) means the live DB can be ahead of the last confirmed
//! push, so after an unclean shutdown the tail — ids the live DB knows about
//! that the last-pushed snapshot doesn't — must be checked against storage
//! before it is trusted.

use crate::cache::TargetState;
use crate::dbsync::{REMOTE_DB, SIDECAR_PATH};
use crate::error::{Error, Result};
use crate::storage::{hex_of, Storage};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Arc;

/// `live_db_kept` is true iff a pre-existing live DB survived settlement
/// as-is (passed integrity, not archived aside, not replaced by a download).
/// False means the catalogue was created or rebuilt this run and may lag the
/// store's actual blob population — the suspect-state trigger for the store
/// inventory (§11), alongside an unclean previous shutdown.
#[derive(Debug)]
pub struct Settled { pub downloaded: bool, pub live_db_kept: bool }

/// Outcome of `verify_unconfirmed_tail` (§11 step 6): how many recorded
/// (drive_id, path) rows were dropped because their blob failed verification.
#[derive(Debug, Default)]
pub struct TailReport { pub dropped: u64 }

/// Finding 2: settle startup state, refusing to trust a stale local cache
/// against a target that looks freshly initialised (no sidecar) unless
/// `force` says otherwise.
///
/// `force` mirrors `--force`: on a fresh target with non-empty local state it
/// archives the live DB aside (`files.sqlite.stale-<unix-ts>`) and proceeds
/// with an empty local DB, so the first cycle after this pushes the full
/// (now-fresh) database rather than silently diffing against unrelated rows.
pub async fn settle_state(storage: &Arc<dyn Storage>, state: &TargetState, force: bool) -> Result<Settled> {
    // Fresh target: no sidecar → nothing to reconcile against remote state.
    let Some(sidecar) = read_optional(storage, Path::new(SIDECAR_PATH)).await? else {
        return settle_fresh_target(state, force);
    };
    // Live DB: keep iff it passes integrity_check — never clobbered (§11).
    let live_ok = state.db_path.exists() && integrity_check(&state.db_path);
    // Delta basis: first candidate whose BLAKE3 matches the sidecar.
    let mut basis_found = false;
    for candidate in [&state.snapshot_path, &state.tmp_path, &state.prev_path] {
        if let Ok(bytes) = std::fs::read(candidate)
            && blake3::hash(&bytes).as_bytes() == sidecar.as_slice() {
                if candidate != &state.snapshot_path {
                    std::fs::rename(candidate, &state.snapshot_path).ok();
                }
                basis_found = true;
                break;
            }
    }
    // No basis (or no live DB): full download repairs both (§11 step 4).
    let mut downloaded = false;
    if !basis_found || !live_ok {
        let remote = storage.read(Path::new(REMOTE_DB)).await?;
        if !basis_found { std::fs::write(&state.snapshot_path, &remote).map_err(io_err(&state.snapshot_path))?; downloaded = true; }
        if !live_ok {
            std::fs::write(&state.db_path, &remote).map_err(io_err(&state.db_path))?;
            // WAL sidecar sits next to a `.sqlite` path as `files.sqlite-wal`, not
            // `files.sqlite.sqlite-wal` — `with_extension` would be wrong here.
            let wal_path = format!("{}-wal", state.db_path.display());
            let _ = std::fs::remove_file(wal_path);
            if !integrity_check(&state.db_path) {
                return Err(Error::Corrupt { op: "verify downloaded remote database",
                    entity: state.db_path.display().to_string(),
                    hint: "the remote files.sqlite failed integrity check; the target may be damaged — investigate before re-running" });
            }
            downloaded = true;
        }
    }
    cleanup_transients(state);
    Ok(Settled { downloaded, live_db_kept: live_ok })
}

/// A target with no sidecar has never completed a push — from the remote's
/// point of view it is brand new. This alone is unremarkable: it is also
/// true of a genuinely first-ever run that got interrupted before its first
/// DB-sync cycle fired. The suspicious combination is specifically a local
/// `.snapshot` (proof a sync cycle completed against *some* remote before)
/// coexisting with a now-sidecar-less target — that means the remote changed
/// underneath us (wiped, or pointed at a different target), not that this is
/// day one. Only that combination is force-gated (Finding 2); a bare
/// non-empty live DB with no prior snapshot is left alone. Refusing must be
/// side-effect-free: nothing is deleted or archived unless we are actually
/// proceeding (force set, or the wiped-looking pattern doesn't apply).
fn settle_fresh_target(state: &TargetState, force: bool) -> Result<Settled> {
    let looks_wiped = state.snapshot_path.exists()
        && state.db_path.exists() && integrity_check(&state.db_path) && local_db_has_content(&state.db_path)?;
    if looks_wiped && !force {
        return Err(Error::FreshTargetStaleCache {
            entity: state.db_path.display().to_string(),
            hint: "pass --force to archive the local state aside (files.sqlite.stale-<unix-ts>) and re-initialise fresh, or investigate why the target looks new",
        });
    }
    // Kept iff untouched here AND usable as-is: an archived (wiped-looking)
    // DB is gone, an absent or corrupt one gets created/rebuilt by open_db —
    // either way the catalogue may lag the store (§11 suspect state).
    let live_db_kept = !looks_wiped && state.db_path.exists() && integrity_check(&state.db_path);
    if looks_wiped {
        archive_stale_local_db(state)?;
    }
    let _ = std::fs::remove_file(&state.snapshot_path);
    cleanup_transients(state);
    Ok(Settled { downloaded: false, live_db_kept })
}

/// True iff `hashes` holds any row.
fn local_db_has_content(db_path: &Path) -> Result<bool> {
    let conn = rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM hashes", [], |r| r.get(0))?;
    Ok(n > 0)
}

/// Rename the live DB (and its WAL, if present) aside under a timestamped
/// name, so `--force` never silently discards state a human might want later.
fn archive_stale_local_db(state: &TargetState) -> Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let stale_path = state.db_path.with_file_name(format!("files.sqlite.stale-{now}"));
    std::fs::rename(&state.db_path, &stale_path).map_err(io_err(&stale_path))?;
    let wal_path = format!("{}-wal", state.db_path.display());
    let stale_wal = format!("{}-wal", stale_path.display());
    let _ = std::fs::rename(&wal_path, &stale_wal);
    Ok(())
}

pub fn integrity_check(path: &Path) -> bool {
    let Ok(conn) = rusqlite::Connection::open_with_flags(path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return false };
    conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
        .map(|s| s == "ok").unwrap_or(false)
}

async fn read_optional(storage: &Arc<dyn Storage>, path: &Path) -> Result<Option<Vec<u8>>> {
    match storage.stat(path).await? { Some(_) => Ok(Some(storage.read(path).await?)), None => Ok(None) }
}
fn cleanup_transients(state: &TargetState) {
    let _ = std::fs::remove_file(&state.tmp_path);
    let _ = std::fs::remove_file(&state.prev_path);
}
fn io_err(p: &Path) -> impl FnOnce(std::io::Error) -> crate::error::Error + '_ {
    move |source| crate::error::Error::Storage { op: "write recovered DB",
        entity: p.display().to_string(), source, hint: "check cache directory space" }
}

/// §11 step 6, §9 lazy durability: verify the unconfirmed tail after an
/// unclean shutdown (a lock file already existed at this run's start), before
/// the tail's rows are trusted by dedup-index loading or the drive index.
///
/// The tail is every content id the live DB knows about that the last-pushed
/// snapshot doesn't: those blobs were written but never confirmed durable by
/// a DB-sync cycle (§9/§10 step 0), so a crash before that confirmation may
/// have lost them to a writeback that never landed. Each tail blob is stat'd
/// and size-checked against `hashes.size`; a missing or short blob fails
/// verification, and every file row (and the hash row) referencing it is
/// removed, along with its live symlinks — the files re-ingest next run
/// through the normal drive-index miss. Dup rows against pre-snapshot ids need
/// no check (durable before the snapshot confirmed them), which the
/// tail-selection query already excludes by construction.
///
/// No snapshot at all (a first run crashed before its first push) means every
/// id is tail — handled without an ATTACH.
pub async fn verify_unconfirmed_tail(conn: &Connection, snapshot_path: &Path,
    storage: &Arc<dyn Storage>) -> Result<TailReport> {
    let tail = if snapshot_path.exists() {
        load_tail_against_snapshot(conn, snapshot_path)?
    } else {
        load_all_ids(conn)?
    };
    // FK checks on `DELETE FROM hashes` otherwise full-scan `files` once per
    // dropped id; the transient index is dropped again below (and on next open).
    if !tail.is_empty() {
        conn.execute("CREATE INDEX IF NOT EXISTS tmp_tail_files_id ON files(id)", [])
            .map_err(|source| Error::Db { op: "index tail files", source })?;
    }
    let mut dropped = 0u64;
    for (id, hash, size) in tail {
        if blob_is_intact(storage, &hash, size).await? { continue; }
        dropped += drop_failed_id(conn, storage, id).await?;
    }
    conn.execute("DROP INDEX IF EXISTS tmp_tail_files_id", []).ok();
    Ok(TailReport { dropped })
}

/// One tail candidate: content id, its 32-byte BLAKE3 hash, and recorded size.
type TailRow = (i64, [u8; 32], u64);

/// ATTACHes the snapshot read-only and selects ids present in the live DB's
/// `hashes` but absent from the snapshot's — the EXCEPT form is exact because
/// `hashes.id` is a primary key and (hash, size) never change for a given id
/// (blobs are immutable), so row-set difference on the full triple is
/// equivalent to, and reads more directly than, an `id NOT IN (...)` filter.
fn load_tail_against_snapshot(conn: &Connection, snapshot_path: &Path) -> Result<Vec<TailRow>> {
    attach_snapshot_readonly(conn, snapshot_path)?;
    let result = query_tail_rows(conn,
        "SELECT id, hash, size FROM main.hashes
         EXCEPT SELECT id, hash, size FROM snap_tail.hashes");
    conn.execute("DETACH DATABASE snap_tail", []).ok();
    result
}

/// `ATTACH ... AS snap_tail` in read-only mode via URI syntax (`?mode=ro`) so
/// a crash-time snapshot — possibly still mid-write from another process's
/// perspective — is never accidentally modified by this read path.
fn attach_snapshot_readonly(conn: &Connection, snapshot_path: &Path) -> Result<()> {
    // `snapshot_path` is always one of this tool's own cache-dir filenames
    // (§5: `files.sqlite.snapshot` etc.), never user-supplied, so it is never
    // expected to contain characters that need URI escaping here.
    let uri = format!("file:{}?mode=ro", snapshot_path.display());
    conn.execute("ATTACH DATABASE ?1 AS snap_tail", rusqlite::params![uri])
        .map_err(|source| Error::Db { op: "attach snapshot for tail verification", source })?;
    Ok(())
}

fn load_all_ids(conn: &Connection) -> Result<Vec<TailRow>> {
    query_tail_rows(conn, "SELECT id, hash, size FROM main.hashes")
}

fn query_tail_rows(conn: &Connection, sql: &str) -> Result<Vec<TailRow>> {
    let mut stmt = conn.prepare(sql).map_err(|source| Error::Db { op: "query tail rows", source })?;
    let rows = stmt.query_map([], |r| {
        let id: i64 = r.get(0)?;
        let hash_blob: Vec<u8> = r.get(1)?;
        let size: i64 = r.get(2)?;
        Ok((id, hash_blob, size))
    }).map_err(|source| Error::Db { op: "query tail rows", source })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, hash_blob, size) = row.map_err(|source| Error::Db { op: "read tail row", source })?;
        let hash: [u8; 32] = hash_blob.as_slice().try_into()
            .map_err(|_| Error::Db { op: "read tail row", source: rusqlite::Error::InvalidQuery })?;
        out.push((id, hash, size as u64));
    }
    Ok(out)
}

/// True iff the blob for `hash` exists on storage with exactly `expected_size`
/// bytes — a mismatch here (missing, or shorter than recorded) is the
/// signature of ordered-data-filesystem writeback truncation on a crash;
/// content-level verification of surviving blobs is the future `verify`
/// subcommand's job (§11).
async fn blob_is_intact(storage: &Arc<dyn Storage>, hash: &[u8; 32], expected_size: u64) -> Result<bool> {
    let hex = hex_of(hash);
    let attrs = storage.stat(&crate::storage::content_path(&hex)).await?;
    Ok(attrs.is_some_and(|a| a.size == expected_size))
}

/// Remove every symlink referencing `id`, then its `files` rows and `hashes`
/// row, returning the number of `files` rows removed (the report's `dropped`
/// count). Mirrors `sync::handle_delete`'s ordering (symlink first, so a
/// crash between the two never strands a live link with no file row to
/// rebuild it), but batches all of one id's files together since every one
/// of them failed the same blob check.
///
/// Shared with `dbsync::sync_cycle`'s self-heal path (§10 field finding):
/// both callers are dropping catalogue state for an id whose blob storage has
/// confirmed absent, and the removal itself (symlinks, then `files`, then
/// `hashes`) is identical regardless of which caller discovered the absence.
pub(crate) async fn drop_failed_id(conn: &Connection, storage: &Arc<dyn Storage>, id: i64) -> Result<u64> {
    let victims = load_files_for_id(conn, id)?;
    for (label, rel_path) in &victims {
        let link_path = Path::new(label).join(crate::sync::bytes_to_path(rel_path));
        storage.remove(&link_path).await?;
    }
    conn.execute("DELETE FROM files WHERE id = ?1", rusqlite::params![id])
        .map_err(|source| Error::Db { op: "drop unconfirmed-tail files", source })?;
    conn.execute("DELETE FROM hashes WHERE id = ?1", rusqlite::params![id])
        .map_err(|source| Error::Db { op: "drop unconfirmed-tail hash", source })?;
    Ok(victims.len() as u64)
}

/// (drive label, raw path bytes) for every `files` row referencing `id`, the
/// full path rebuilt from its dir subtree via `db::dir_location`.
pub(crate) fn load_files_for_id(conn: &Connection, id: i64) -> Result<Vec<(String, Vec<u8>)>> {
    let mut stmt = conn.prepare("SELECT dir_id, name FROM files WHERE id = ?1")
        .map_err(|source| Error::Db { op: "load tail files", source })?;
    let pairs: Vec<(i64, Vec<u8>)> = stmt.query_map(rusqlite::params![id],
        |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|source| Error::Db { op: "load tail files", source })?
        .collect::<std::result::Result<_, _>>()
        .map_err(|source| Error::Db { op: "load tail files", source })?;
    pairs.into_iter().map(|(dir_id, name)| {
        let (label, dir_path) = crate::db::dir_location(conn, dir_id)?;
        let path = if dir_path.is_empty() { name } else { [dir_path, name].join(&b"/"[..]) };
        Ok((label, path))
    }).collect()
}
