//! Schema, pragmas, and typed queries (§6). Files hang off `dirs` by
//! (dir_id, name); content is addressed by `id` in `hashes`.

use crate::error::{Error, Result};
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct Attrs { pub mode: u32, pub uid: Option<u32>, pub gid: Option<u32>, pub mtime_ns: i64, pub ctime_ns: i64 }
/// One file row, already resolved to its directory: `parent_dir` is the
/// `dir_id` the scanner assigned to this file's directory, and `name` is the
/// file's final path component. Full paths live only at the scan edges.
#[derive(Clone, Debug)]
pub struct FileRow { pub id: i64, pub parent_dir: i64, pub name: Vec<u8>, pub attrs: Attrs }

/// Open (creating if absent) with §6 pragmas and schema.
pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    conn.pragma_update(None, "page_size", crate::consts::DB_PAGE_BYTES as i64)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(SCHEMA_SQL)?;
    // Pre-shrink databases (the old full-path `paths` schema) are no longer
    // migratable in-tree (the transient upgrader is retired); re-derive from
    // the remote catalogue, which is already post-shrink.
    let old_schema: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'paths')",
        [], |r| r.get(0))?;
    if old_schema {
        return Err(Error::Corrupt { op: "open database", entity: path.display().to_string(),
            hint: "this database uses the retired pre-shrink schema; delete it and re-run to pull the remote catalogue" });
    }
    // A crash between recovery's transient-index creation and its drop can
    // strand the index; dropping here keeps the on-disk size honest.
    conn.execute("DROP INDEX IF EXISTS tmp_tail_files_id", [])?;
    compact_if_bloated(&conn)?;
    Ok(conn)
}

/// VACUUM when free pages dominate the file (§6 round 7 field finding: the
/// schema shrink deleted ~90% of rows, but SQLite keeps freed pages in the
/// file, so the physically-bloated remote image could never converge to its
/// compact size — every fresh cache re-imported the bloat verbatim and the
/// next push diffed it against itself). Compacting at open covers both the
/// warm live DB and a freshly-downloaded remote image; the sync cycle's
/// existing truncate push then shrinks the remote in one pass. The
/// thresholds gate the whole-file-rewrite cost to genuinely bloated files:
/// free space must exceed both a fraction of the file and an absolute floor.
fn compact_if_bloated(conn: &Connection) -> Result<()> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(|source| Error::Db { op: "read page count", source })?;
    let freelist_count: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .map_err(|source| Error::Db { op: "read freelist count", source })?;
    let free_bytes = freelist_count as u64 * crate::consts::DB_PAGE_BYTES as u64;
    let free_fraction = if page_count == 0 { 0.0 } else { freelist_count as f64 / page_count as f64 };
    if free_fraction >= crate::consts::DB_COMPACT_MIN_FREE_FRACTION
        && free_bytes >= crate::consts::DB_COMPACT_MIN_FREE_BYTES
    {
        // Startup, pre-dashboard: a plain stderr line is safe here, and a
        // VACUUM of a large catalogue takes visible seconds — say why.
        eprintln!("note: compacting catalogue ({} free of {})",
            crate::report::fmt_bytes(free_bytes),
            crate::report::fmt_bytes(page_count as u64 * crate::consts::DB_PAGE_BYTES as u64));
        conn.execute("VACUUM", []).map_err(|source| Error::Db { op: "vacuum catalogue", source })?;
        // Fold the rebuilt image into the main file now, so the size drop is
        // visible to this run's first snapshot copy.
        checkpoint_truncate(conn)?;
    }
    Ok(())
}

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS drives (
    drive_id     INTEGER PRIMARY KEY,
    uuid         TEXT UNIQUE,
    label        TEXT NOT NULL UNIQUE,
    fs_type      TEXT,
    total_bytes  INTEGER,
    ingested_at  TEXT,
    completed_at TEXT,
    status       TEXT NOT NULL DEFAULT 'pending',
    root_dir     INTEGER REFERENCES dirs(dir_id)
);
CREATE TABLE IF NOT EXISTS hashes (
    id    INTEGER PRIMARY KEY,
    -- No UNIQUE on hash: uniqueness lives in the in-memory DedupIndex, the
    -- sole id allocator; blobs are addressed by hash, so a duplicate row could
    -- only waste an id.
    hash  BLOB NOT NULL,
    size  INTEGER NOT NULL,
    -- Invariant: refs = COUNT(files rows referencing this id), maintained by
    -- upsert_files_no_tx/delete_file (the only row write paths). Both report
    -- ids whose count reaches 0 — reclaim candidates the run removes once
    -- content-sync drains.
    refs  INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS dirs (
    dir_id    INTEGER PRIMARY KEY,
    parent    INTEGER REFERENCES dirs(dir_id),
    name      BLOB NOT NULL,
    mode      INTEGER NOT NULL,
    uid       INTEGER,
    gid       INTEGER,
    mtime_ns  INTEGER NOT NULL,
    ctime_ns  INTEGER NOT NULL,
    UNIQUE (parent, name)
);
CREATE TABLE IF NOT EXISTS files (
    dir_id    INTEGER NOT NULL REFERENCES dirs(dir_id),
    name      BLOB NOT NULL,
    id        INTEGER NOT NULL REFERENCES hashes(id),
    mode      INTEGER NOT NULL,
    uid       INTEGER,
    gid       INTEGER,
    mtime_ns  INTEGER NOT NULL,
    ctime_ns  INTEGER NOT NULL,
    PRIMARY KEY (dir_id, name)
) WITHOUT ROWID;
";

/// Reject labels colliding with the target root namespace (§2).
pub fn validate_label(label: &str) -> Result<()> {
    let reason = if label == "content" { "collides with the content store" }
        else if label.starts_with("files.sqlite") { "collides with the database files" }
        else if label.starts_with('.') { "hidden names are reserved" }
        else if label.contains('/') { "labels cannot contain '/'" }
        else if label.is_empty() { "labels cannot be empty" }
        else { return Ok(()) };
    Err(Error::BadLabel { label: label.to_string(), reason })
}

/// UUID-first drive identity with label fallback (§2). `force_rename` resolves conflicts.
///
/// A label already owned by an unrelated drive (different uuid, or a NULL-uuid
/// row when registering a UUID source) is rejected as `Error::BadLabel` rather
/// than surfacing the raw `label UNIQUE` constraint violation.
pub fn register_drive(conn: &Connection, uuid: Option<&str>, label: &str, fs_type: Option<&str>,
                      total_bytes: Option<i64>, force_rename: bool) -> Result<i64> {
    let drive_id = register_drive_identity(conn, uuid, label, fs_type, total_bytes, force_rename)?;
    ensure_root(conn, drive_id)?;
    Ok(drive_id)
}

/// Resolve/insert the drive's identity row, returning its drive_id. `register_drive`
/// wraps this to guarantee a root dir exists on return.
fn register_drive_identity(conn: &Connection, uuid: Option<&str>, label: &str, fs_type: Option<&str>,
                      total_bytes: Option<i64>, force_rename: bool) -> Result<i64> {
    validate_label(label)?;
    let label_owner: Option<(i64, Option<String>)> = conn.query_row(
        "SELECT drive_id, uuid FROM drives WHERE label = ?1", params![label],
        |r| Ok((r.get(0)?, r.get(1)?))).map(Some).or_else(ok_if_no_rows)?;
    // UUID match takes priority over label.
    if let Some(u) = uuid {
        let found: Option<(i64, String)> = conn.query_row(
            "SELECT drive_id, label FROM drives WHERE uuid = ?1", params![u],
            |r| Ok((r.get(0)?, r.get(1)?))).map(Some).or_else(ok_if_no_rows)?;
        if let Some((drive_id, recorded)) = found {
            if recorded != label {
                if !force_rename {
                    return Err(Error::LabelConflict { uuid: u.into(), recorded, given: label.into() });
                }
                if let Some((owner_id, _)) = &label_owner
                    && *owner_id != drive_id {
                        return Err(Error::BadLabel { label: label.into(),
                            reason: "already registered to a different drive" });
                    }
                conn.execute("UPDATE drives SET label = ?1 WHERE drive_id = ?2", params![label, drive_id])?;
            }
            refresh_geometry(conn, drive_id, fs_type, total_bytes)?;
            return Ok(drive_id);
        }
        // First sight of this UUID: any existing owner of the label belongs to someone else.
        if label_owner.is_some() {
            return Err(Error::BadLabel { label: label.into(),
                reason: "already registered to a different drive" });
        }
    } else if let Some((drive_id, owner_uuid)) = &label_owner {
        // No UUID given: a NULL-uuid row is the same label identity; a non-NULL owner is unrelated.
        if owner_uuid.is_none() {
            refresh_geometry(conn, *drive_id, fs_type, total_bytes)?;
            return Ok(*drive_id);
        }
        return Err(Error::BadLabel { label: label.into(),
            reason: "already registered to a different drive" });
    }
    conn.execute(
        "INSERT INTO drives (uuid, label, fs_type, total_bytes, ingested_at, status)
         VALUES (?1, ?2, ?3, ?4, strftime('%Y-%m-%dT%H:%M:%SZ','now'), 'pending')",
        params![uuid, label, fs_type, total_bytes])?;
    Ok(conn.last_insert_rowid())
}

/// Refresh the mutable geometry columns for an already-registered drive.
/// `None` (a failed probe) keeps the existing column value via COALESCE; a
/// `Some` still overwrites, so a real resize/correction lands.
fn refresh_geometry(conn: &Connection, drive_id: i64, fs_type: Option<&str>, total_bytes: Option<i64>) -> Result<()> {
    conn.execute("UPDATE drives SET fs_type = COALESCE(?1, fs_type), total_bytes = COALESCE(?2, total_bytes) WHERE drive_id = ?3",
        params![fs_type, total_bytes, drive_id])?;
    Ok(())
}

fn ok_if_no_rows<T>(e: rusqlite::Error) -> std::result::Result<Option<T>, rusqlite::Error> {
    if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) }
}

/// All (id, hash) pairs — feeds DedupIndex::load.
pub fn load_hash_ids(conn: &Connection) -> Result<Vec<(i64, [u8; 32])>> {
    let mut stmt = conn.prepare("SELECT id, hash FROM hashes")?;
    let rows = stmt.query_map([], |r| {
        let id: i64 = r.get(0)?;
        let blob: Vec<u8> = r.get(1)?;
        Ok((id, blob))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, blob) = row?;
        let hash: [u8; 32] = blob.as_slice().try_into().map_err(|_| Error::Db {
            op: "load hashes", source: rusqlite::Error::InvalidQuery })?;
        out.push((id, hash));
    }
    Ok(out)
}

pub fn insert_hash(conn: &Connection, id: i64, hash: &[u8; 32], size: u64) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO hashes (id, hash, size) VALUES (?1, ?2, ?3)",
        params![id, hash.as_slice(), size as i64])?;
    Ok(())
}

pub fn checkpoint_truncate(conn: &Connection) -> Result<()> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(())
}

/// One directory row, already resolved: `dir_id` was assigned by the scanner
/// (a fresh id from the shared counter, or the id an earlier scan recorded),
/// `parent` is its parent directory's `dir_id`, and `name` is its final path
/// component. `upsert_dir_records` writes these directly — no resolution.
#[derive(Clone, Debug)]
pub struct DirRecord { pub dir_id: i64, pub parent: i64, pub name: Vec<u8>, pub attrs: Attrs }

/// The next unused `dir_id`: `MAX(dir_id) + 1`, or 1 on an empty table.
/// Seeded once into the shared new-dir counter after roots are registered
/// and before scans, so every scanner draws non-colliding ids. A crash before
/// an assigned id is inserted leaves a harmless gap, exactly like content ids.
pub fn next_dir_id(conn: &Connection) -> Result<i64> {
    let max: Option<i64> = conn.query_row("SELECT MAX(dir_id) FROM dirs", [], |r| r.get(0))?;
    Ok(max.unwrap_or(0) + 1)
}

/// Insert/refresh directory rows in one transaction, conflicting on `dir_id`
/// (attr refresh). Rows MUST arrive parents-first (walk order): the `parent`
/// FK is checked immediately, so a child whose parent has not yet been
/// inserted this run would fail. `parent`/`name` never change for a known id;
/// `UNIQUE(parent, name)` stays as a loud backstop against a double-assignment
/// bug. Re-runnable — dir_ids stay stable, attrs update in place.
pub fn upsert_dir_records(conn: &Connection, rows: &[DirRecord]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO dirs (dir_id, parent, name, mode, uid, gid, mtime_ns, ctime_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(dir_id) DO UPDATE SET mode = excluded.mode, uid = excluded.uid,
             gid = excluded.gid, mtime_ns = excluded.mtime_ns, ctime_ns = excluded.ctime_ns")?;
    for row in rows {
        stmt.execute(params![row.dir_id, row.parent, row.name, row.attrs.mode, row.attrs.uid,
            row.attrs.gid, row.attrs.mtime_ns, row.attrs.ctime_ns])?;
    }
    drop(stmt);
    tx.commit()?;
    Ok(())
}

/// The drive's root dir_id, creating the root row (parent NULL, empty name,
/// fallback attrs) and recording it on `drives.root_dir` on first use. The
/// single-creation here is what guards root uniqueness — SQLite's UNIQUE
/// treats the NULL parents as distinct, so the constraint can't.
pub fn ensure_root(conn: &Connection, drive_id: i64) -> Result<i64> {
    let existing: Option<i64> = conn.query_row(
        "SELECT root_dir FROM drives WHERE drive_id = ?1", params![drive_id], |r| r.get(0))?;
    if let Some(dir_id) = existing { return Ok(dir_id); }
    let dir_id: i64 = conn.query_row(
        "INSERT INTO dirs (parent, name, mode, uid, gid, mtime_ns, ctime_ns)
         VALUES (NULL, x'', 16877, NULL, NULL, 0, 0) RETURNING dir_id", [], |r| r.get(0))?;
    conn.execute("UPDATE drives SET root_dir = ?1 WHERE drive_id = ?2", params![dir_id, drive_id])?;
    Ok(dir_id)
}

/// (parent directory path, final component) — b"" parent for top-level names.
pub(crate) fn split_dir_name(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

/// Insert/refresh file rows, each already resolved to its `parent_dir`. One
/// transaction; REPLACE covers the changed-file upsert (§6). Returns
/// `upsert_files_no_tx`'s reclaim candidates.
pub fn upsert_files(conn: &Connection, rows: &[FileRow]) -> Result<Vec<i64>> {
    let tx = conn.unchecked_transaction()?;
    let zeroed = upsert_files_no_tx(conn, rows)?;
    tx.commit()?;
    Ok(zeroed)
}

/// Same as `upsert_files` without opening its own transaction, for callers
/// (e.g. the content-sync group commit, §9) composing it into a larger one.
/// Maintains `hashes.refs`: a fresh row adds one reference; a REPLACE that
/// changes the row's content id moves one (−1 old, +1 new); a same-id
/// re-upsert (attr/mtime refresh) is net zero. Returns the ids whose count
/// reached 0 here — reclaim candidates (§6): the caller re-checks refs at the
/// safe point before removing anything, since a later Dup can revive an id.
pub fn upsert_files_no_tx(conn: &Connection, rows: &[FileRow]) -> Result<Vec<i64>> {
    let mut probe = conn.prepare_cached("SELECT id FROM files WHERE dir_id = ?1 AND name = ?2")?;
    let mut bump = conn.prepare_cached(
        "UPDATE hashes SET refs = refs + ?1 WHERE id = ?2 RETURNING refs")?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO files (dir_id, name, id, mode, uid, gid, mtime_ns, ctime_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
    let mut zeroed = Vec::new();
    for row in rows {
        let old_id: Option<i64> = probe.query_row(params![row.parent_dir, row.name], |r| r.get(0))
            .map(Some).or_else(ok_if_no_rows)?;
        if old_id != Some(row.id) {
            if let Some(old) = old_id {
                let left: i64 = bump.query_row(params![-1, old], |r| r.get(0))?;
                if left == 0 { zeroed.push(old); }
            }
            bump.query_row(params![1, row.id], |r| r.get::<_, i64>(0))?;
        }
        stmt.execute(params![row.parent_dir, row.name, row.id, row.attrs.mode, row.attrs.uid,
            row.attrs.gid, row.attrs.mtime_ns, row.attrs.ctime_ns])?;
    }
    Ok(zeroed)
}

/// Delete one file row by its resolved directory and name, releasing its
/// reference on `hashes.refs`. One transaction, so the row and its count
/// never diverge; a missing row is a no-op. Returns the id if its count
/// reached 0 — a reclaim candidate (§6), same contract as `upsert_files_no_tx`.
pub fn delete_file(conn: &Connection, parent_dir: i64, name: &[u8]) -> Result<Option<i64>> {
    let old_id: Option<i64> = conn.query_row("SELECT id FROM files WHERE dir_id = ?1 AND name = ?2",
        params![parent_dir, name], |r| r.get(0)).map(Some).or_else(ok_if_no_rows)?;
    let Some(id) = old_id else { return Ok(None) };
    let tx = conn.unchecked_transaction()?;
    conn.execute("DELETE FROM files WHERE dir_id = ?1 AND name = ?2", params![parent_dir, name])?;
    let left: i64 = conn.query_row("UPDATE hashes SET refs = refs - 1 WHERE id = ?1 RETURNING refs",
        params![id], |r| r.get(0))?;
    tx.commit()?;
    Ok((left == 0).then_some(id))
}

/// The blob path and current reference count for a reclaim candidate, or
/// `None` if the row is already gone. The refs re-read is the revival check:
/// an id that hit 0 mid-run may have been re-referenced by a later Dup.
pub fn candidate_state(conn: &Connection, id: i64) -> Result<Option<([u8; 32], i64)>> {
    let row: Option<(Vec<u8>, i64)> = conn.query_row(
        "SELECT hash, refs FROM hashes WHERE id = ?1", params![id],
        |r| Ok((r.get(0)?, r.get(1)?))).map(Some).or_else(ok_if_no_rows)?;
    let Some((blob, refs)) = row else { return Ok(None) };
    let hash: [u8; 32] = blob.as_slice().try_into().map_err(|_| Error::Db {
        op: "load candidate state", source: rusqlite::Error::InvalidQuery })?;
    Ok(Some((hash, refs)))
}

/// Remove one content id's `hashes` row (reclaim's second half — call only
/// after its blob is gone from storage).
pub fn delete_hash_row(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM hashes WHERE id = ?1", params![id])?;
    Ok(())
}

/// A recorded file the walk never saw, with its directory already resolved:
/// `parent_dir` is the dir_id, `rel_path` the full path (for symlink removal).
#[derive(Clone, Debug)]
pub struct Vanished { pub parent_dir: i64, pub rel_path: Vec<u8> }

/// One drive's dir tree plus recorded files, owned exclusively by that drive's
/// scanner for the duration of its scan (drives are disjoint trees). Files are
/// keyed (dir_id, name) so the repeated directory prefix is stored once (in
/// `dirs_by_path`) instead of once per file — RAM shrinks with the DB (§6).
/// During the scan the index also resolves (dir path → dir_id) for both
/// existing dirs (loaded here) and new dirs the scanner assigns ids to
/// (`note_dir`). Full paths exist only at the edges: `vanished` reconstructs
/// them for delete ops and reporting.
#[derive(Clone, Default)]
pub struct DriveIndex {
    dirs_by_path: HashMap<Vec<u8>, i64>,
    files: HashMap<(i64, Vec<u8>), i64>, // (dir_id, name) → mtime_ns
}

impl DriveIndex {
    /// The dir_id for a directory path (b"" = drive root), if resolved —
    /// either loaded from the DB or noted this scan. `None` for a directory
    /// the scanner has not yet assigned an id to.
    pub fn dir_id_of(&self, dir_path: &[u8]) -> Option<i64> {
        self.dirs_by_path.get(dir_path).copied()
    }
    /// Record a freshly-assigned dir_id for a new directory path, so its
    /// children and files resolve against it later in the same scan.
    pub fn note_dir(&mut self, path: Vec<u8>, dir_id: i64) {
        self.dirs_by_path.insert(path, dir_id);
    }
    /// The largest dir_id this index holds, if any — the in-memory analogue of
    /// `next_dir_id`'s `MAX(dir_id)`, so a test can seed a new-dir counter past
    /// a loaded index without a DB round trip.
    pub fn max_dir_id(&self) -> Option<i64> {
        self.dirs_by_path.values().copied().max()
    }
    /// Recorded mtime for a full relative path, if the path is recorded.
    pub fn mtime_of(&self, rel_path: &[u8]) -> Option<i64> {
        self.files.get(&self.key_of(rel_path)?).copied()
    }
    /// The (dir_id, name) identity of a recorded path — the walker inserts
    /// these into its `seen` set so `vanished` can subtract them exactly.
    pub fn recorded_key(&self, rel_path: &[u8]) -> Option<(i64, Vec<u8>)> {
        let key = self.key_of(rel_path)?;
        self.files.contains_key(&key).then_some(key)
    }
    pub fn file_count(&self) -> usize { self.files.len() }
    /// Recorded files the walk never saw, each with its resolved `parent_dir`
    /// and a full `rel_path` reconstructed via a transient dir_id → path
    /// inversion (only paid when deletes can happen).
    pub fn vanished(&self, seen: &HashSet<(i64, Vec<u8>)>) -> Vec<Vanished> {
        let path_by_dir: HashMap<i64, &[u8]> =
            self.dirs_by_path.iter().map(|(p, &id)| (id, p.as_slice())).collect();
        let mut out: Vec<Vanished> = self.files.keys().filter(|k| !seen.contains(*k)).map(|(dir_id, name)| {
            let rel_path = match path_by_dir.get(dir_id) {
                Some(dir_path) if !dir_path.is_empty() => [*dir_path, name.as_slice()].join(&b"/"[..]),
                _ => name.clone(),
            };
            Vanished { parent_dir: *dir_id, rel_path }
        }).collect();
        out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path)); // deterministic delete order for tests and logs
        out
    }
    fn key_of(&self, rel_path: &[u8]) -> Option<(i64, Vec<u8>)> {
        let (dir_path, name) = split_dir_name(rel_path);
        Some((*self.dirs_by_path.get(dir_path)?, name.to_vec()))
    }
}

/// Load one drive's index: the dir subtree first (paths built in SQL, root
/// included as b""), then the file rows keyed by their dir_id. Path-building
/// expressions are `CAST(... AS BLOB)`: without it, SQLite infers TEXT for a
/// concatenation seeded from an x''-literal, and rusqlite's `Vec<u8>` decode
/// fails with `InvalidColumnType` on non-UTF-8 names.
pub fn load_drive_index(conn: &Connection, drive_id: i64) -> Result<DriveIndex> {
    let mut dirs_stmt = conn.prepare(
        "WITH RECURSIVE sub(dir_id, path) AS (
             SELECT root_dir, CAST(x'' AS BLOB) FROM drives WHERE drive_id = ?1
             UNION ALL
             SELECT d.dir_id, CAST(CASE WHEN sub.path = x'' THEN d.name
                                   ELSE sub.path || x'2f' || d.name END AS BLOB)
             FROM dirs d JOIN sub ON d.parent = sub.dir_id)
         SELECT path, dir_id FROM sub WHERE dir_id IS NOT NULL")?;
    let dirs_by_path: HashMap<Vec<u8>, i64> = dirs_stmt
        .query_map(params![drive_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut files = HashMap::new();
    if !dirs_by_path.is_empty() {
        let mut files_stmt = conn.prepare(
            "WITH RECURSIVE sub(d) AS (
                 SELECT root_dir FROM drives WHERE drive_id = ?1
                 UNION ALL SELECT dir_id FROM dirs JOIN sub ON parent = sub.d)
             SELECT f.dir_id, f.name, f.mtime_ns FROM files f
             WHERE f.dir_id IN (SELECT d FROM sub)")?;
        for row in files_stmt.query_map(params![drive_id],
            |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))? {
            let (key, mtime): ((i64, Vec<u8>), i64) = row?;
            files.insert(key, mtime);
        }
    }
    Ok(DriveIndex { dirs_by_path, files })
}

/// (drive label, dir path) for one dir_id, reconstructed by walking parents
/// to the root and matching `drives.root_dir` — recovery's path for turning
/// a failed content id's `files` rows back into symlink paths.
pub fn dir_location(conn: &Connection, dir_id: i64) -> Result<(String, Vec<u8>)> {
    let mut segments: Vec<Vec<u8>> = Vec::new();
    let mut cursor = dir_id;
    loop {
        let (parent, name): (Option<i64>, Vec<u8>) = conn.query_row(
            "SELECT parent, name FROM dirs WHERE dir_id = ?1", params![cursor],
            |r| Ok((r.get(0)?, r.get(1)?)))?;
        match parent {
            Some(p) => { segments.push(name); cursor = p; }
            None => break,
        }
    }
    let label: String = conn.query_row("SELECT label FROM drives WHERE root_dir = ?1",
        params![cursor], |r| r.get(0))?;
    segments.reverse();
    Ok((label, segments.join(&b"/"[..])))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mem_db() -> rusqlite::Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(&dir.path().join("t.sqlite")).unwrap();
        std::mem::forget(dir); // keep file alive for the test body
        conn
    }
    #[test]
    fn reopening_a_bloated_db_compacts_it_and_keeps_the_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bloat.sqlite");
        {
            let conn = open_db(&path).unwrap();
            // Bulk-insert then delete ~everything: freed pages stay in the
            // file, modelling the field's post-shrink 162 MB image.
            let tx = conn.unchecked_transaction().unwrap();
            // Enough rows that the freed space clears DB_COMPACT_MIN_FREE_BYTES.
            for i in 0..300_000i64 {
                conn.execute("INSERT INTO hashes (id, hash, size, refs) VALUES (?1, ?2, 1, 1)",
                    rusqlite::params![i + 1, vec![(i % 251) as u8; 32]]).unwrap();
            }
            tx.commit().unwrap();
            conn.execute("DELETE FROM hashes WHERE id > 100", []).unwrap();
            checkpoint_truncate(&conn).unwrap();
        }
        let bloated = std::fs::metadata(&path).unwrap().len();
        let conn = open_db(&path).unwrap(); // compaction happens here
        checkpoint_truncate(&conn).unwrap();
        let compact = std::fs::metadata(&path).unwrap().len();
        assert!(compact * 4 < bloated,
            "expected a >=4x shrink, got {bloated} -> {compact}");
        let survivors: i64 = conn.query_row("SELECT COUNT(*) FROM hashes", [], |r| r.get(0)).unwrap();
        assert_eq!(survivors, 100, "compaction must not lose rows");
    }
    #[test]
    fn schema_has_pragmas() {
        let conn = mem_db();
        let wal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(wal, "wal");
        let auto: i64 = conn.query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0)).unwrap();
        assert_eq!(auto, 0);
    }
    #[test]
    fn drive_identity_is_uuid_first() {
        let conn = mem_db();
        let id1 = register_drive(&conn, Some("uuid-1"), "photos", None, None, false).unwrap();
        // Same UUID, same label → same drive.
        assert_eq!(register_drive(&conn, Some("uuid-1"), "photos", None, None, false).unwrap(), id1);
        // Same UUID, new label → conflict unless forced.
        assert!(matches!(register_drive(&conn, Some("uuid-1"), "pics", None, None, false),
                         Err(crate::error::Error::LabelConflict { .. })));
        assert_eq!(register_drive(&conn, Some("uuid-1"), "pics", None, None, true).unwrap(), id1);
        // No UUID → label identity.
        let id2 = register_drive(&conn, None, "docs", None, None, false).unwrap();
        assert_eq!(register_drive(&conn, None, "docs", None, None, false).unwrap(), id2);
        assert_ne!(id1, id2);
    }
    #[test]
    fn re_registering_refreshes_fs_type_and_total_bytes() {
        let conn = mem_db();
        // First sight: registered with NULL geometry (an existing field DB).
        let id = register_drive(&conn, Some("uuid-1"), "photos", None, None, false).unwrap();
        // Re-run now supplies real geometry: the columns must update in place.
        assert_eq!(register_drive(&conn, Some("uuid-1"), "photos", Some("ext4"), Some(2048), false).unwrap(), id);
        let (fs, total): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT fs_type, total_bytes FROM drives WHERE drive_id = ?1", params![id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(fs.as_deref(), Some("ext4"));
        assert_eq!(total, Some(2048));
        // Label-identity path (no uuid) refreshes too.
        let id2 = register_drive(&conn, None, "docs", None, None, false).unwrap();
        register_drive(&conn, None, "docs", Some("btrfs"), Some(4096), false).unwrap();
        let (fs2, total2): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT fs_type, total_bytes FROM drives WHERE drive_id = ?1", params![id2],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((fs2.as_deref(), total2), (Some("btrfs"), Some(4096)));
    }
    #[test]
    fn re_registering_with_failed_probe_keeps_prior_geometry() {
        let conn = mem_db();
        let id = register_drive(&conn, Some("uuid-1"), "photos", Some("ext4"), Some(2048), false).unwrap();
        // Failed probe (None, None): must NOT null out the previously-good geometry.
        register_drive(&conn, Some("uuid-1"), "photos", None, None, false).unwrap();
        let (fs, total): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT fs_type, total_bytes FROM drives WHERE drive_id = ?1", params![id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(fs.as_deref(), Some("ext4"), "a failed probe must keep the last good fs_type");
        assert_eq!(total, Some(2048), "a failed probe must keep the last good total_bytes");
        // A real new value still overwrites: COALESCE only protects against NULL.
        register_drive(&conn, Some("uuid-1"), "photos", Some("btrfs"), Some(4096), false).unwrap();
        let (fs2, total2): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT fs_type, total_bytes FROM drives WHERE drive_id = ?1", params![id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(fs2.as_deref(), Some("btrfs"), "a successful probe must still correct the value");
        assert_eq!(total2, Some(4096), "a successful probe must still correct the value");
    }
    #[test]
    fn labels_are_validated() {
        assert!(validate_label("photos").is_ok());
        for bad in ["content", "files.sqlite", "files.sqlite.lock", ".hidden", "a/b"] {
            assert!(validate_label(bad).is_err(), "{bad} should be rejected");
        }
    }
    #[test]
    fn cross_identity_label_collisions_are_structured() {
        let conn = mem_db();
        // Scenario 1: new UUID, but the label is already owned by a different UUID row.
        register_drive(&conn, Some("uuid-a"), "alpha", None, None, false).unwrap();
        let err = register_drive(&conn, Some("uuid-b"), "alpha", None, None, false).unwrap_err();
        assert!(matches!(err, Error::BadLabel { .. }), "expected BadLabel, got {err:?}");
        assert!(err.to_string().contains("alpha"), "message should mention the label: {err}");
        // Scenario 1b: same collision but against a NULL-uuid row.
        register_drive(&conn, None, "beta", None, None, false).unwrap();
        assert!(matches!(register_drive(&conn, Some("uuid-c"), "beta", None, None, false),
                         Err(Error::BadLabel { .. })));
        // Scenario 2: no UUID given, label matches a row with a non-NULL uuid.
        assert!(matches!(register_drive(&conn, None, "alpha", None, None, false),
                         Err(Error::BadLabel { .. })));
        // Scenario 3: force_rename onto a label owned by an unrelated drive.
        assert!(matches!(register_drive(&conn, Some("uuid-a"), "beta", None, None, true),
                         Err(Error::BadLabel { .. })));
    }
    #[test]
    fn checkpoint_truncate_succeeds_on_open_db() {
        let conn = mem_db();
        register_drive(&conn, None, "x", None, None, false).unwrap();
        assert!(checkpoint_truncate(&conn).is_ok());
    }
    fn dir_attrs(mode: u32) -> Attrs {
        Attrs { mode, uid: Some(1000), gid: Some(1000), mtime_ns: 11, ctime_ns: 12 }
    }
    /// Seed a drive's dir tree parents-first, drawing fresh ids from
    /// `next_dir_id`, and return the id assigned to each requested full path so
    /// tests can build the matching `FileRow.parent_dir` without a resolver.
    /// b"" maps to the drive root.
    fn seed_dirs(conn: &Connection, drive_id: i64, paths: &[(&[u8], u32)]) -> HashMap<Vec<u8>, i64> {
        let root = ensure_root(conn, drive_id).unwrap();
        let mut ids: HashMap<Vec<u8>, i64> = HashMap::new();
        ids.insert(Vec::new(), root);
        let mut next = next_dir_id(conn).unwrap();
        let rows: Vec<DirRecord> = paths.iter().map(|(path, mode)| {
            let (parent_path, name) = split_dir_name(path);
            let parent = *ids.get(parent_path).expect("parents seeded first");
            let dir_id = next;
            next += 1;
            ids.insert(path.to_vec(), dir_id);
            DirRecord { dir_id, parent, name: name.to_vec(), attrs: dir_attrs(*mode) }
        }).collect();
        upsert_dir_records(conn, &rows).unwrap();
        ids
    }
    fn file_row(parent_dir: i64, name: &[u8], id: i64, mtime_ns: i64) -> FileRow {
        FileRow { id, parent_dir, name: name.to_vec(),
            attrs: Attrs { mode: 0o100644, uid: Some(1000), gid: Some(1000), mtime_ns, ctime_ns: 6 } }
    }
    #[test]
    fn next_dir_id_is_one_on_empty_then_max_plus_one() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        // register_drive seeds the root row (dir_id 1), so the next free id is 2.
        assert_eq!(next_dir_id(&conn).unwrap(), 2);
        upsert_dir_records(&conn, &[DirRecord { dir_id: 7, parent: ensure_root(&conn, d).unwrap(),
            name: b"a".to_vec(), attrs: dir_attrs(0o40755) }]).unwrap();
        assert_eq!(next_dir_id(&conn).unwrap(), 8, "MAX(dir_id) + 1 after an explicit-id insert");
    }
    #[test]
    fn empty_db_has_no_dirs_so_next_dir_id_is_one() {
        let conn = mem_db();
        assert_eq!(next_dir_id(&conn).unwrap(), 1, "no dirs at all → 1");
    }
    #[test]
    fn dirs_and_files_round_trip_via_full_paths() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755), (b"a/b\xFF", 0o40700)]);
        insert_hash(&conn, 1, &[7u8; 32], 12).unwrap();
        insert_hash(&conn, 2, &[8u8; 32], 3).unwrap();
        upsert_files(&conn, &[
            file_row(ids[b"a/b\xFF".as_slice()], b"f.jpg", 1, 5_000_000_001),
            file_row(ids[b"".as_slice()], b"root.txt", 2, 5_000_000_001),
        ]).unwrap();
        let index = load_drive_index(&conn, d).unwrap();
        assert_eq!(index.file_count(), 2);
        assert_eq!(index.mtime_of(b"a/b\xFF/f.jpg"), Some(5_000_000_001));
        assert_eq!(index.mtime_of(b"root.txt"), Some(5_000_000_001));
    }
    #[test]
    fn drive_index_answers_by_full_path_and_reports_vanished() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        insert_hash(&conn, 1, &[7u8; 32], 1).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let (a, root) = (ids[b"a".as_slice()], ids[b"".as_slice()]);
        upsert_files(&conn, &[
            file_row(a, b"kept.txt", 1, 11),
            file_row(a, b"gone.txt", 1, 11),
            file_row(root, b"top.txt", 1, 11),
        ]).unwrap();
        let index = load_drive_index(&conn, d).unwrap();
        assert_eq!(index.file_count(), 3);
        assert_eq!(index.mtime_of(b"a/kept.txt"), Some(11));
        assert_eq!(index.mtime_of(b"top.txt"), Some(11));
        assert_eq!(index.mtime_of(b"a/unknown.txt"), None);
        assert_eq!(index.mtime_of(b"newdir/f.txt"), None, "unrecorded dir → no hit, no error");
        // Walk saw kept.txt and top.txt; gone.txt must come back as vanished, full-path.
        let mut seen = std::collections::HashSet::new();
        seen.insert(index.recorded_key(b"a/kept.txt").unwrap());
        seen.insert(index.recorded_key(b"top.txt").unwrap());
        let vanished = index.vanished(&seen);
        assert_eq!(vanished.len(), 1);
        assert_eq!(vanished[0].rel_path, b"a/gone.txt".to_vec());
        assert_eq!(vanished[0].parent_dir, a, "vanished carries the resolved parent dir_id");
    }
    #[test]
    fn dir_id_of_resolves_loaded_and_noted_dirs() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let mut index = load_drive_index(&conn, d).unwrap();
        assert_eq!(index.dir_id_of(b""), Some(ids[b"".as_slice()]), "root pre-seeded as b\"\"");
        assert_eq!(index.dir_id_of(b"a"), Some(ids[b"a".as_slice()]), "loaded dir resolves");
        assert_eq!(index.dir_id_of(b"new"), None, "unknown dir does not resolve yet");
        // A newly-noted dir resolves immediately; its files miss the skip data.
        index.note_dir(b"new".to_vec(), 99);
        assert_eq!(index.dir_id_of(b"new"), Some(99));
        assert_eq!(index.mtime_of(b"new/f.txt"), None, "a noted dir has no recorded files");
    }
    #[test]
    fn dir_ids_survive_attr_refresh_and_children_stay_attached() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let first_id = ids[b"a".as_slice()];
        insert_hash(&conn, 1, &[7u8; 32], 1).unwrap();
        upsert_files(&conn, &[file_row(first_id, b"f", 1, 11)]).unwrap();
        // Re-upsert the same dir_id with new attrs: id stable, attrs refreshed.
        upsert_dir_records(&conn, &[DirRecord { dir_id: first_id, parent: ids[b"".as_slice()],
            name: b"a".to_vec(), attrs: dir_attrs(0o40700) }]).unwrap();
        let mode: u32 = conn.query_row("SELECT mode FROM dirs WHERE dir_id = ?1", params![first_id],
            |r| r.get(0)).unwrap();
        assert_eq!(mode, 0o40700, "attrs refreshed in place on dir_id conflict");
        assert_eq!(load_drive_index(&conn, d).unwrap().file_count(), 1, "child row still reachable");
    }
    #[test]
    fn delete_file_removes_exactly_one_row() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        insert_hash(&conn, 1, &[7u8; 32], 1).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let a = ids[b"a".as_slice()];
        upsert_files(&conn, &[file_row(a, b"f", 1, 11), file_row(a, b"g", 1, 11)]).unwrap();
        delete_file(&conn, a, b"f").unwrap();
        let index = load_drive_index(&conn, d).unwrap();
        assert_eq!(index.mtime_of(b"a/f"), None);
        assert!(index.mtime_of(b"a/g").is_some());
    }
    #[test]
    fn ensure_root_is_idempotent_and_recorded_on_the_drive() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let root = ensure_root(&conn, d).unwrap();
        assert_eq!(ensure_root(&conn, d).unwrap(), root);
        let recorded: i64 = conn.query_row("SELECT root_dir FROM drives WHERE drive_id = ?1",
            params![d], |r| r.get(0)).unwrap();
        assert_eq!(recorded, root);
        let d2 = register_drive(&conn, None, "y", None, None, false).unwrap();
        assert_ne!(ensure_root(&conn, d2).unwrap(), root);
    }
    #[test]
    fn dir_location_reconstructs_label_and_path() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "photos", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755), (b"a/b", 0o40755)]);
        assert_eq!(dir_location(&conn, ids[b"a/b".as_slice()]).unwrap(), ("photos".to_string(), b"a/b".to_vec()));
        let root = ensure_root(&conn, d).unwrap();
        assert_eq!(dir_location(&conn, root).unwrap(), ("photos".to_string(), Vec::new()));
    }
    fn refs_of(conn: &Connection, id: i64) -> i64 {
        conn.query_row("SELECT refs FROM hashes WHERE id = ?1", params![id], |r| r.get(0)).unwrap()
    }
    /// The §6 invariant, checked exhaustively: every hashes row's refs equals
    /// the actual number of files rows referencing it.
    fn assert_refs_invariant(conn: &Connection) {
        let bad: i64 = conn.query_row(
            "SELECT COUNT(*) FROM hashes WHERE refs != (SELECT COUNT(*) FROM files WHERE files.id = hashes.id)",
            [], |r| r.get(0)).unwrap();
        assert_eq!(bad, 0, "refs must equal the referencing files-row count for every id");
    }
    #[test]
    fn refs_track_references_through_mixed_workloads_and_report_zeroes() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let (a, root) = (ids[b"a".as_slice()], ids[b"".as_slice()]);
        for id in 1..=3 { insert_hash(&conn, id, &[id as u8; 32], 1).unwrap(); }
        // Fresh inserts: two references to id 1 (a dup pair), one to id 2.
        let zeroed = upsert_files(&conn, &[
            file_row(a, b"f1", 1, 1), file_row(root, b"f1-copy", 1, 1), file_row(a, b"g", 2, 1),
        ]).unwrap();
        assert!(zeroed.is_empty(), "fresh inserts zero nothing");
        assert_eq!(refs_of(&conn, 1), 2);
        assert_eq!(refs_of(&conn, 2), 1);
        assert_refs_invariant(&conn);
        // Same-id re-upsert (mtime refresh): net zero.
        assert!(upsert_files(&conn, &[file_row(a, b"f1", 1, 9)]).unwrap().is_empty());
        assert_eq!(refs_of(&conn, 1), 2);
        // Changed-id REPLACE: moves one reference; id 2's was the last.
        assert_eq!(upsert_files(&conn, &[file_row(a, b"g", 3, 10)]).unwrap(), vec![2]);
        assert_eq!(refs_of(&conn, 2), 0, "id 2 lost its only reference");
        assert_eq!(refs_of(&conn, 3), 1);
        assert_refs_invariant(&conn);
        // Delete: reports the id when it was the last reference, None otherwise.
        assert_eq!(delete_file(&conn, a, b"f1").unwrap(), None, "id 1 still has f1-copy");
        assert_eq!(delete_file(&conn, root, b"f1-copy").unwrap(), Some(1), "last reference zeroes id 1");
        assert_eq!(delete_file(&conn, a, b"nope").unwrap(), None, "missing row is a no-op");
        assert_refs_invariant(&conn);
        // Candidate state: revival check data for the reclaim pass.
        assert_eq!(candidate_state(&conn, 1).unwrap(), Some(([1u8; 32], 0)));
        assert_eq!(candidate_state(&conn, 3).unwrap(), Some(([3u8; 32], 1)), "revived/held ids report nonzero refs");
        delete_hash_row(&conn, 1).unwrap();
        assert_eq!(candidate_state(&conn, 1).unwrap(), None, "removed row reports None");
    }
    #[test]
    fn changed_id_replace_reports_the_zeroed_old_id() {
        let conn = mem_db();
        let d = register_drive(&conn, None, "x", None, None, false).unwrap();
        let ids = seed_dirs(&conn, d, &[(b"a", 0o40755)]);
        let a = ids[b"a".as_slice()];
        insert_hash(&conn, 1, &[1u8; 32], 1).unwrap();
        insert_hash(&conn, 2, &[2u8; 32], 1).unwrap();
        upsert_files(&conn, &[file_row(a, b"f", 1, 1)]).unwrap();
        // The changed-file path: same (dir, name), new content id — the old
        // id's last reference disappears inside the REPLACE.
        let zeroed = upsert_files(&conn, &[file_row(a, b"f", 2, 2)]).unwrap();
        assert_eq!(zeroed, vec![1], "the REPLACE must surface the orphaned old id");
        assert_eq!(refs_of(&conn, 1), 0);
        assert_eq!(refs_of(&conn, 2), 1);
        assert_refs_invariant(&conn);
    }
}
