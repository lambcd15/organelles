//! `--status` table and end-of-run summary (§2, §14).

use crate::error::Result;

/// One drive's outcome for the end-of-run summary (§14).
pub struct DriveSummary {
    pub label: String,
    pub files: u64,
    pub bytes: u64,
    pub dedup_ratio: f64,
}

/// End-of-run totals: per-drive outcomes plus the losses that must never be
/// silent (§14) — skipped symlinks, failed files, vanished-but-kept rows,
/// files that changed mid-backup (Finding 4: NewStream mismatch originals),
/// directories skipped during the metadata scan's stat phase, and files
/// re-queued after an unclean shutdown's unconfirmed-tail verification
/// (§9/§11 step 6).
pub struct RunSummary {
    pub per_drive: Vec<DriveSummary>,
    pub skipped_symlinks: u64,
    pub failed: Vec<(Vec<u8>, String)>,
    pub vanished_kept: u64,
    pub changed_files: Vec<Vec<u8>>,
    pub skipped_dirs: u64,
    pub requeued_after_crash: u64,
    /// Blobs whose last `files` reference disappeared this run (§6 refs) —
    /// removed from the content store along with their hash rows.
    pub blobs_reclaimed: u64,
    pub totals: RunTotals,
}

/// Whole-run accounting for the closing block: wall time, byte movement on
/// both sides of dedup, and per-category file/blob counts.
pub struct RunTotals {
    pub elapsed: std::time::Duration,
    /// Bytes read from the sources (per-drive `bytes_read` summed) — includes
    /// deduped reads that never left the machine.
    pub bytes_read: u64,
    /// Blob bytes actually written to storage (`Progress.uploaded_bytes`).
    pub bytes_uploaded: u64,
    /// Logical bytes seen / distinct bytes stored — the dashboard's dedup
    /// ratio numerator and denominator.
    pub seen_bytes: u64,
    pub unique_bytes: u64,
    pub files_uploaded: u64,
    pub files_deduped: u64,
    pub files_deleted: u64,
    /// Blobs already final on the target that were catalogued without a
    /// re-upload (§11 suspect-state store inventory).
    pub blobs_adopted: u64,
    pub errors: u64,
}

struct DriveRow {
    label: String,
    status: String,
    files: i64,
    bytes: i64,
}

/// Prints the `--status` table: per-drive label/status/files/size, then the
/// overall dedup ratio (logical bytes referenced over unique bytes stored).
pub fn print_status(conn: &rusqlite::Connection) -> Result<()> {
    let rows = query_drive_rows(conn)?;
    println!("{:<16} {:<12} {:>12} {:>12}", "drive", "status", "files", "size");
    for row in &rows {
        println!("{:<16} {:<12} {:>12} {:>12}", row.label, row.status, row.files, fmt_bytes(row.bytes as u64));
    }
    let (logical, unique) = query_dedup_totals(conn)?;
    if unique > 0 {
        println!(
            "dedup {:.2}x  ({} referenced, {} stored)",
            logical as f64 / unique as f64,
            fmt_bytes(logical as u64),
            fmt_bytes(unique as u64),
        );
    }
    Ok(())
}

/// Per-drive label/status/file-count/byte-total, ordered by drive id. Each
/// drive's file count and byte total come from a subtree walk over `dirs`
/// rooted at `drives.root_dir` — the same CTE `main::drive_summary` uses.
fn query_drive_rows(conn: &rusqlite::Connection) -> Result<Vec<DriveRow>> {
    let identities: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare("SELECT drive_id, label, status FROM drives ORDER BY drive_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    identities.into_iter().map(|(drive_id, label, status)| {
        let (files, bytes): (i64, i64) = conn.query_row(
            "WITH RECURSIVE sub(d) AS (
                 SELECT root_dir FROM drives WHERE drive_id = ?1
                 UNION ALL SELECT dir_id FROM dirs JOIN sub ON parent = sub.d)
             SELECT COUNT(*), COALESCE(SUM(h.size), 0)
             FROM files f JOIN hashes h ON h.id = f.id
             WHERE f.dir_id IN (SELECT d FROM sub)",
            rusqlite::params![drive_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(DriveRow { label, status, files, bytes })
    }).collect()
}

/// (logical bytes referenced, unique bytes stored) across all drives.
fn query_dedup_totals(conn: &rusqlite::Connection) -> Result<(i64, i64)> {
    conn.query_row(
        "SELECT COALESCE((SELECT SUM(h.size) FROM files f JOIN hashes h ON h.id = f.id), 0),
                COALESCE((SELECT SUM(size) FROM hashes), 0)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .map_err(Into::into)
}

/// Prints the end-of-run report: per-drive outcome, then loss notes — never
/// silent about symlinks skipped, vanished-but-kept rows, failed files,
/// files changed during backup, or directories skipped mid-scan (§14).
/// Non-zero changed/skipped counts do not alter the exit code — only failed
/// files do (that decision lives with the caller, which owns process::exit).
pub fn print_run_summary(s: &RunSummary) {
    for d in &s.per_drive {
        println!("✓ {}: {} files, {}, {:.2}x dedup", d.label, d.files, fmt_bytes(d.bytes), d.dedup_ratio);
    }
    if s.skipped_symlinks > 0 {
        println!("note: {} symlinks skipped (not backed up)", s.skipped_symlinks);
    }
    if s.vanished_kept > 0 {
        println!("note: {} recorded files no longer on disk (pass -d/--delete to remove)", s.vanished_kept);
    }
    if !s.changed_files.is_empty() {
        println!("note: {} files changed during backup — re-ingested next run", s.changed_files.len());
    }
    if s.skipped_dirs > 0 {
        println!("note: {} unreadable directories skipped", s.skipped_dirs);
    }
    if s.requeued_after_crash > 0 {
        println!("note: {} unconfirmed files re-queued after crash (will re-ingest)", s.requeued_after_crash);
    }
    if s.blobs_reclaimed > 0 {
        println!("note: {} unreferenced blobs reclaimed", s.blobs_reclaimed);
    }
    for (path, why) in &s.failed {
        eprintln!("failed: {}: {why}", String::from_utf8_lossy(path));
    }
    if !s.failed.is_empty() {
        eprintln!("{} files failed — they will be retried next run", s.failed.len());
    }
    for line in fmt_run_totals(&s.totals, s.blobs_reclaimed) {
        println!("{line}");
    }
}

/// The whole-run accounting block: one `run:` line (wall time, bytes moved,
/// average upload rate, dedup ratio) and one `files:` line (per-category
/// counts). Zero-valued tail counts are noise on a clean run and are omitted;
/// only the headline figures print unconditionally.
fn fmt_run_totals(t: &RunTotals, blobs_reclaimed: u64) -> [String; 2] {
    let secs = t.elapsed.as_secs_f64();
    let avg_mib_s = if secs > 0.0 { t.bytes_uploaded as f64 / secs / (1024.0 * 1024.0) } else { 0.0 };
    let mut run_parts = vec![
        fmt_hms(t.elapsed),
        format!("{} read", fmt_bytes(t.bytes_read)),
        format!("{} uploaded", fmt_bytes(t.bytes_uploaded)),
        format!("avg {avg_mib_s:.1} MiB/s"),
    ];
    if t.unique_bytes > 0 {
        run_parts.push(format!("{:.2}x dedup", t.seen_bytes as f64 / t.unique_bytes as f64));
    }
    let mut file_parts = vec![
        format!("{} uploaded", t.files_uploaded),
        format!("{} deduped", t.files_deduped),
    ];
    for (count, what) in [(t.files_deleted, "deleted"), (t.blobs_adopted, "adopted"),
        (blobs_reclaimed, "reclaimed"), (t.errors, "errors")] {
        if count > 0 {
            file_parts.push(format!("{count} {what}"));
        }
    }
    [format!("run: {}", run_parts.join(" · ")), format!("files: {}", file_parts.join(" · "))]
}

/// Bare `H:MM:SS`, unbounded hours (§ display): shared by the dashboard's
/// elapsed clock and ETA and by the run summary's wall time, so all three
/// read in the same units.
pub fn fmt_hms(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// Human-scaled binary byte count (e.g. `312/764 GiB` formats each side with
/// this).
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = n as f64;
    let mut unit = 0;
    while val >= 1024.0 && unit < UNITS.len() - 1 {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{val:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ensure_root, insert_hash, next_dir_id, open_db, register_drive, upsert_dir_records,
        upsert_files, Attrs, DirRecord, FileRow};

    fn seeded_db() -> rusqlite::Connection {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_db(&dir.path().join("t.sqlite")).unwrap();
        std::mem::forget(dir); // keep the tempdir alive for the test body
        conn
    }

    fn attrs() -> Attrs {
        Attrs { mode: 0o100644, uid: Some(1000), gid: Some(1000), mtime_ns: 1, ctime_ns: 1 }
    }

    #[test]
    fn status_queries_report_files_bytes_and_dedup_ratio() {
        let conn = seeded_db();
        let d1 = register_drive(&conn, None, "photos", None, None, false).unwrap();
        let d2 = register_drive(&conn, None, "docs", None, None, false).unwrap();
        // Two files on d1 share hash 1 (dedup); d2 has a unique hash 2.
        insert_hash(&conn, 1, &[1u8; 32], 100).unwrap();
        insert_hash(&conn, 2, &[2u8; 32], 50).unwrap();
        let (root1, root2) = (ensure_root(&conn, d1).unwrap(), ensure_root(&conn, d2).unwrap());
        // A directory row lives in `dirs`, never `files`: it must not count as
        // a file even though it carries a name under the drive root.
        upsert_dir_records(&conn, &[DirRecord { dir_id: next_dir_id(&conn).unwrap(), parent: root1,
            name: b"dir".to_vec(), attrs: Attrs { mode: 0o40755, ..attrs() } }]).unwrap();
        upsert_files(&conn, &[
            FileRow { id: 1, parent_dir: root1, name: b"a.jpg".to_vec(), attrs: attrs() },
            FileRow { id: 1, parent_dir: root1, name: b"b.jpg".to_vec(), attrs: attrs() },
        ]).unwrap();
        upsert_files(&conn, &[
            FileRow { id: 2, parent_dir: root2, name: b"c.txt".to_vec(), attrs: attrs() },
        ]).unwrap();
        let rows = query_drive_rows(&conn).unwrap();
        assert_eq!(rows.len(), 2);
        let photos = rows.iter().find(|r| r.label == "photos").unwrap();
        assert_eq!(photos.files, 2, "directory rows live in dirs and never count as files");
        assert_eq!(photos.bytes, 200, "two references to the 100-byte hash");
        let docs = rows.iter().find(|r| r.label == "docs").unwrap();
        assert_eq!(docs.files, 1);
        assert_eq!(docs.bytes, 50);
        let (logical, unique) = query_dedup_totals(&conn).unwrap();
        assert_eq!(logical, 250, "100*2 + 50 referenced");
        assert_eq!(unique, 150, "100 + 50 stored once each");
        assert!((logical as f64 / unique as f64 - 250.0 / 150.0).abs() < 1e-9);
    }

    #[test]
    fn status_prints_without_error_on_empty_db() {
        let conn = seeded_db();
        assert!(print_status(&conn).is_ok());
    }

    #[test]
    fn fmt_bytes_scales_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_bytes(1_000), "1000 B");
        assert_eq!(fmt_bytes(1_024), "1.0 KiB");
        assert_eq!(fmt_bytes(764_000_000_000), "711.5 GiB");
    }

    #[test]
    fn fmt_hms_pads_minutes_and_seconds_but_not_hours() {
        use std::time::Duration;
        assert_eq!(fmt_hms(Duration::from_secs(37)), "0:00:37");
        assert_eq!(fmt_hms(Duration::from_secs(12 * 60 + 37)), "0:12:37");
        assert_eq!(fmt_hms(Duration::from_secs(4 * 3600 + 32 * 60 + 10)), "4:32:10");
        assert_eq!(fmt_hms(Duration::from_secs(30 * 3600)), "30:00:00", "hours are unbounded, not clamped to 24");
    }

    mod run_totals_block {
        use super::*;
        fn totals() -> RunTotals {
            RunTotals {
                elapsed: std::time::Duration::from_secs(3 * 60 + 12),
                bytes_read: 4_200_000_000,
                bytes_uploaded: 1_800_000_000,
                seen_bytes: 4_200_000_000,
                unique_bytes: 3_200_000_000,
                files_uploaded: 1240,
                files_deduped: 310,
                files_deleted: 12,
                blobs_adopted: 5,
                errors: 2,
            }
        }
        #[test]
        fn all_counts_present_join_into_two_dotted_lines() {
            let [run, files] = fmt_run_totals(&totals(), 3);
            // 1.8e9 bytes over 192 s == 8.9 MiB/s (binary-unit speed).
            assert_eq!(run, "run: 0:03:12 · 3.9 GiB read · 1.7 GiB uploaded · avg 8.9 MiB/s · 1.31x dedup");
            assert_eq!(files, "files: 1240 uploaded · 310 deduped · 12 deleted · 5 adopted · 3 reclaimed · 2 errors");
        }
        #[test]
        fn zero_tail_counts_are_omitted_but_headlines_stay() {
            let t = RunTotals { files_deleted: 0, blobs_adopted: 0, errors: 0, ..totals() };
            let [_, files] = fmt_run_totals(&t, 0);
            assert_eq!(files, "files: 1240 uploaded · 310 deduped");
        }
        #[test]
        fn empty_run_keeps_headline_figures_and_drops_the_dedup_ratio() {
            let t = RunTotals { elapsed: std::time::Duration::ZERO, bytes_read: 0, bytes_uploaded: 0,
                seen_bytes: 0, unique_bytes: 0, files_uploaded: 0, files_deduped: 0,
                files_deleted: 0, blobs_adopted: 0, errors: 0 };
            let [run, files] = fmt_run_totals(&t, 0);
            assert_eq!(run, "run: 0:00:00 · 0 B read · 0 B uploaded · avg 0.0 MiB/s",
                "no unique bytes: a dedup ratio would be a divide-by-zero fiction");
            assert_eq!(files, "files: 0 uploaded · 0 deduped");
        }
    }
}
