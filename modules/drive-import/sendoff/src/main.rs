//! Orchestration (§3): parse → connect+lock → settle → load index → spawn
//! sync/dbsync/ui → per-drive pipelines (scan → transfer, no all-drives
//! barrier) → join → report → release.

use sendoff::cache::TargetState;
use sendoff::cli::{self, Cli, Dest, SourceSpec};
use sendoff::db;
use sendoff::dbsync::{self, SyncTriggers};
use sendoff::dedup::DedupIndex;
use sendoff::error::{Error, Result};
use sendoff::progress::{DriveProgress, Progress};
use sendoff::reader::{self, FileOp, ReaderCtx};
use sendoff::scan::{self, ScanProgress};
use sendoff::storage::{local::LocalStorage, sftp::SftpStorage, Storage};
use sendoff::{lock, recovery, report, sync, ui};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// One registered source: its scan inputs plus identity already resolved.
struct RegisteredSource {
    drive_id: i64,
    label: String,
    root: std::path::PathBuf,
    index: db::DriveIndex,
}

const HELP_FLAGS: &str = "  -n, --name <name>   label for the preceding source (auto-derived if omitted)
  -d, --delete        remove DB rows + symlinks for recorded files no longer on the drive
      --force         non-interactive: proceed through label conflicts and stale locks
      --status        print a read-only report and exit
  -h, --help          print this help and exit
      --version       print the version and exit";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Help/version/no-args are handled before the positional-arg parser, which
    // would otherwise reject -h/--help/--version as unknown flags.
    if args.is_empty() {
        eprintln!("{}", cli::USAGE);
        std::process::exit(2);
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{}\n\n{HELP_FLAGS}", cli::USAGE);
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--version") {
        println!("sendoff {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }
    let cli = match cli::parse_args(&args) {
        Ok(c) => c,
        Err(e) => { eprintln!("{e}"); std::process::exit(2); }
    };
    match run(cli).await {
        Ok(exit_code) => std::process::exit(exit_code),
        Err(e) => { eprintln!("error: {e}"); std::process::exit(1); }
    }
}

fn dest_string(dest: &Dest) -> String {
    match dest {
        Dest::Local(p) => p.display().to_string(),
        Dest::Remote { user: Some(u), host, path } => format!("{u}@{host}:{path}"),
        Dest::Remote { user: None, host, path } => format!("{host}:{path}"),
    }
}

/// Connects and ensures the destination root exists — the normal path for a
/// backup run. The second return value is the SFTP upload wire-request
/// diagnostic (§9 round 2: bytes/request, requests in flight) — `None` for a
/// local destination, where no wire pipeline applies — captured here, while
/// the concrete `SftpStorage` is still at hand, for `run_backup` to emit once
/// `Progress` exists.
async fn connect_storage(dest: &Dest) -> Result<(Arc<dyn Storage>, Option<(usize, usize)>)> {
    match dest {
        Dest::Local(path) => {
            std::fs::create_dir_all(path).map_err(|source| Error::Storage {
                op: "create destination", entity: path.display().to_string(), source,
                hint: "check permissions on the destination's parent directory",
            })?;
            Ok((Arc::new(LocalStorage::new(path)), None))
        }
        Dest::Remote { user, host, path } => {
            let storage = SftpStorage::connect(user.as_deref(), host, path).await?;
            let wire_limits = Some(storage.wire_limits());
            Ok((Arc::new(storage), wire_limits))
        }
    }
}

/// Connects without creating the destination (Finding 12): `--status` is
/// read-only and must never bring a target into existence just by asking
/// about it. `LocalStorage` never mkdirs on construction, so the local arm
/// only needs to skip the `create_dir_all` call; the remote arm uses the
/// SFTP backend's non-creating connect.
async fn connect_storage_readonly(dest: &Dest) -> Result<Arc<dyn Storage>> {
    match dest {
        Dest::Local(path) => Ok(Arc::new(LocalStorage::new(path))),
        Dest::Remote { user, host, path } => {
            Ok(Arc::new(SftpStorage::connect_readonly(user.as_deref(), host, path).await?))
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    let dest_desc = dest_string(&cli.dest);
    let state = TargetState::new(&dest_desc)?;
    if cli.status {
        return run_status(&cli, &state).await;
    }
    let (storage, wire_limits) = connect_storage(&cli.dest).await?;
    let acquired = lock::acquire(storage.clone(), &dest_desc, cli.force).await?;
    let result = run_backup(&cli, &dest_desc, storage, &state, acquired.previous_crash, wire_limits).await;
    // A release failure must never mask an earlier backup error: report it
    // and keep the backup's own result, only surfacing release's error when
    // the backup itself succeeded.
    match (result, acquired.lock.release().await) {
        (Ok(code), Ok(())) => Ok(code),
        (Ok(_), Err(release_err)) => Err(release_err),
        (Err(backup_err), Ok(())) => Err(backup_err),
        (Err(backup_err), Err(release_err)) => {
            eprintln!("warning: failed to release lock after a failed run: {release_err}");
            Err(backup_err)
        }
    }
}

/// `--status`: read-only, no lock; settle first only if there's no local DB yet.
/// `--force` is rejected alongside `--status` at parse time (Finding 12), so
/// this path never needs to force past a stale-cache guard.
async fn run_status(cli: &Cli, state: &TargetState) -> Result<i32> {
    let storage = connect_storage_readonly(&cli.dest).await?;
    if !state.db_path.exists() {
        recovery::settle_state(&storage, state, false).await?;
    }
    let conn = db::open_db(&state.db_path)?;
    report::print_status(&conn)?;
    Ok(0)
}

async fn run_backup(cli: &Cli, dest_desc: &str, storage: Arc<dyn Storage>, state: &TargetState,
    previous_crash: bool, wire_limits: Option<(usize, usize)>) -> Result<i32> {
    let run_started = std::time::Instant::now();
    let settled = recovery::settle_state(&storage, state, cli.force).await?;
    let conn = db::open_db(&state.db_path)?;
    // §11 step 6: a lock file already existed at entry means the previous run
    // never shut down cleanly, so its unsynced writes (§9 lazy durability) may
    // have been lost — verify before the dedup index or any drive index trusts
    // the live DB's tail. Must run before BOTH of those loads below.
    let requeued_after_crash = if previous_crash {
        recovery::verify_unconfirmed_tail(&conn, &state.snapshot_path, &storage).await?.dropped
    } else {
        0
    };
    // Suspect state (§11): the same unclean-shutdown signal as tail
    // verification, or a live DB settle had to create/download rather than
    // keep — either way the target may hold valid blobs the catalogue doesn't
    // know about, so list the store once and let content-sync skip re-uploads
    // that already exist at the expected size. Warm runs pass None: zero cost.
    let inventory = if previous_crash || !settled.live_db_kept {
        Some(sync::load_store_inventory(&storage).await?)
    } else {
        None
    };
    let index = Arc::new(Mutex::new(DedupIndex::load(&conn)?));
    let startup_max_id = index.lock().unwrap().startup_max_id();
    let conn = Arc::new(Mutex::new(conn));
    let sources = register_sources(&conn.lock().unwrap(), cli)?;
    let labels: HashMap<i64, String> = sources.iter().map(|s| (s.drive_id, s.label.clone())).collect();
    // Shared new-dir id counter, seeded once now that roots exist (after
    // register_sources) and before any scan: each scanner draws fresh dir_ids
    // for its new directories from here. A crash before an assigned id is
    // inserted leaves a harmless gap, exactly like content ids.
    let next_dir_id = Arc::new(AtomicI64::new(db::next_dir_id(&conn.lock().unwrap())?));

    // Progress (and the dashboard it feeds) is built and spawned BEFORE
    // scanning (Finding 5): the drive pipelines drive the same ScanProgress
    // arcs the dashboard is already rendering, so the startup checklist/
    // scan-phase display is live instead of always reading "done".
    let progress = build_progress(&sources);
    if let Some((bytes_per_request, requests_in_flight)) = wire_limits {
        sendoff::progress::info(&progress, format!(
            "sftp: {bytes_per_request} B/request, {requests_in_flight} requests in flight"));
    }
    if let Some(inv) = &inventory {
        sendoff::progress::info(&progress, format!("store inventory: {} blobs listed", inv.len()));
    }
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let ui_handle = ui::run_dashboard(progress.clone(), dest_desc.to_string(), shutdown_rx);

    // The whole transfer side — channel, content-sync, dbsync, Ctrl-C — is
    // live BEFORE any scan starts, so each drive's ops can flow the moment
    // its own scan completes instead of waiting on the slowest drive (§3).
    let (tx, rx) = tokio::sync::mpsc::channel::<FileOp>(4096);
    let budget = Arc::new(tokio::sync::Semaphore::new(sendoff::consts::BUFFER_BUDGET_BYTES as usize));
    let stop = Arc::new(AtomicBool::new(false));
    let aborting = Arc::new(AtomicBool::new(false));
    let pending_rows = Arc::new(AtomicU64::new(0));
    let sync_handle = tokio::spawn(sync::run_content_sync(sync::SyncCtx {
        rx, storage: storage.clone(), conn: conn.clone(),
        budget: budget.clone(), startup_max_id,
        progress: progress.clone(), pending_rows: pending_rows.clone(), labels, inventory,
    }));
    // dbsync gets its OWN shutdown watch (Finding 7): signalled only after
    // sync_handle has been awaited below, so its final cycle never races
    // content-sync's last rows — Ctrl-C flips `stop` and the reader/UI watch
    // immediately, but dbsync keeps running its normal trigger loop until
    // content flow has genuinely finished draining.
    let (dbsync_shutdown_tx, dbsync_shutdown_rx) = tokio::sync::watch::channel(false);
    let dbsync_handle = tokio::spawn(dbsync::run_db_sync(
        conn.clone(), storage.clone(), TargetState::in_dir(state.db_path.parent().unwrap()),
        pending_rows, dbsync_shutdown_rx, SyncTriggers::default(), progress.clone(),
    ));
    install_ctrl_c_handler(shutdown_tx.clone(), stop.clone(), aborting.clone());
    // One pipeline task per drive (§3 steps 4–5): scan on a blocking thread,
    // then start THAT drive's transfer immediately.
    let drive_tasks: Vec<_> = sources.iter().zip(progress.drives.iter()).map(|(src, dp)| {
        spawn_drive_pipeline(DrivePipelineCtx {
            drive_id: src.drive_id, label: src.label.clone(), root: src.root.clone(),
            drive_index: src.index.clone(), recorded_files: src.index.file_count(),
            next_dir_id: next_dir_id.clone(), conn: conn.clone(), dedup: index.clone(),
            tx: tx.clone(), budget: budget.clone(), progress: progress.clone(),
            drive_progress: dp.clone(), stop: stop.clone(), delete: cli.delete, force: cli.force,
        })
    }).collect();
    drop(tx); // pipelines/readers hold their own clones; the channel closes once all finish
    // Join the pipelines: gather scan-side tallies and reader handles, and
    // keep the first failure in drive order (matching the old pre-transfer
    // collect) to propagate once the drain below has run.
    let mut failed: Vec<(Vec<u8>, String)> = Vec::new();
    let mut reader_handles: Vec<ReaderHandle> = Vec::new();
    let (mut skipped_symlinks, mut vanished_kept) = (0u64, 0u64);
    let mut first_error: Option<Error> = None;
    for task in drive_tasks {
        match task.await.expect("drive pipeline panicked") {
            Ok(outcome) => {
                skipped_symlinks += outcome.symlinks_skipped;
                vanished_kept += outcome.vanished_kept;
                failed.extend(outcome.failed_stats);
                reader_handles.push(outcome.reader);
            }
            Err(e) => { first_error.get_or_insert(e); }
        }
    }
    // Every scan has finished (or failed) once the pipelines join, so the
    // per-drive skip counters are final.
    let skipped_dirs: u64 = progress.drives.iter().map(|dp| dp.scan.skipped_dirs.load(Relaxed)).sum();
    for handle in reader_handles {
        failed.extend(handle.join().expect("reader thread panicked"));
    }
    sendoff::progress::abort_note(&progress, &aborting,
        "aborting — finishing files in progress and flushing queued uploads…");
    let mut sync_stats = sync_handle.await.expect("sync task panicked")?;
    // Reclaim (§6 refs): content-sync has drained and readers are joined, so
    // nothing consults the DedupIndex any more — the candidates it noticed at
    // decrement time can be removed safely, and BEFORE the dbsync shutdown so
    // the final push carries the deletions.
    let candidates = std::mem::take(&mut sync_stats.reclaim_candidates);
    let blobs_reclaimed = reclaim_candidates(&conn, &storage, candidates).await?;
    let _ = shutdown_tx.send(true); // reader/UI watch: dashboard may stop rendering now
    sendoff::progress::abort_note(&progress, &aborting, "aborting — writing the catalogue…");
    let _ = dbsync_shutdown_tx.send(true); // only now: content drain is complete (Finding 7)
    dbsync_handle.await.expect("dbsync task panicked")?;
    ui_handle.await.expect("ui task panicked");
    // The final DB-sync cycle runs after the display task was told to stop,
    // so anything it noted (per-cycle wire timings, push retries) would
    // otherwise be dropped on the floor — drain it to stderr here (§9
    // round 5).
    ui::eprint_notes(&progress);
    if aborting.load(Relaxed) {
        eprintln!("stopped early (Ctrl-C) — re-run to resume from where this left off");
    }
    // A drive's scan/guard failure is as fatal as before pipelining — it just
    // arrives mid-transfer now: it flipped `stop` at failure time, the drain
    // above completed cleanly, and the error propagates here (non-zero exit).
    if let Some(e) = first_error { return Err(e); }
    let summary = build_run_summary(&conn, &sources, &progress, sync_stats, run_started.elapsed(),
        failed, skipped_symlinks, vanished_kept, skipped_dirs, requeued_after_crash, blobs_reclaimed)?;
    let any_failed = !summary.failed.is_empty();
    report::print_run_summary(&summary);
    Ok(if any_failed { 1 } else { 0 })
}

/// Remove the run's reclaim candidates (§6 refs): content ids whose reference
/// count hit 0 during the run. Each is re-checked first — a Dup later in the
/// run can revive an id, so candidacy is not a verdict — then its blob is
/// removed BEFORE its `hashes` row, so a crash in between leaves only a
/// harmless refs-0 ghost row (the deferred gc feature's backstop). The
/// transient files(id) index makes the FK check on each row deletion a probe
/// instead of a full `files` scan (same trick as recovery's tail drop).
async fn reclaim_candidates(conn: &Arc<Mutex<rusqlite::Connection>>, storage: &Arc<dyn Storage>,
    candidates: Vec<i64>) -> Result<u64> {
    let unique: std::collections::HashSet<i64> = candidates.into_iter().collect();
    if unique.is_empty() { return Ok(0); }
    {
        let c = conn.lock().unwrap();
        c.execute("CREATE INDEX IF NOT EXISTS tmp_tail_files_id ON files(id)", [])
            .map_err(|source| Error::Db { op: "index files for reclaim", source })?;
    }
    let mut reclaimed = 0u64;
    for id in unique {
        let state = { let c = conn.lock().unwrap(); db::candidate_state(&c, id)? };
        let Some((hash, refs)) = state else { continue };
        if refs != 0 { continue; } // revived by a later reference
        let hex = sendoff::storage::hex_of(&hash);
        storage.remove(&sendoff::storage::content_path(&hex)).await?;
        let c = conn.lock().unwrap();
        db::delete_hash_row(&c, id)?;
        reclaimed += 1;
    }
    let c = conn.lock().unwrap();
    c.execute("DROP INDEX IF EXISTS tmp_tail_files_id", []).ok();
    Ok(reclaimed)
}

/// Per-source UUID/label resolution + drive registration (§2, §3 step 3).
fn register_sources(conn: &rusqlite::Connection, cli: &Cli) -> Result<Vec<RegisteredSource>> {
    cli.sources.iter().map(|src| register_one_source(conn, src, cli.force)).collect()
}

/// Validate a source is a readable directory before it is ever registered
/// (Finding 1a): a source that fails a probe `read_dir` must never reach
/// scanning, where an unreadable root previously produced an empty walk that
/// looked identical to "everything vanished".
fn validate_source(path: &std::path::Path) -> Result<()> {
    let is_dir = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
    if !is_dir || std::fs::read_dir(path).is_err() {
        return Err(Error::BadSource(path.to_path_buf()));
    }
    Ok(())
}

fn register_one_source(conn: &rusqlite::Connection, src: &SourceSpec, force: bool) -> Result<RegisteredSource> {
    validate_source(&src.path)?;
    let uuid = cli::filesystem_uuid(&src.path);
    let label = src.name.clone().unwrap_or_else(|| cli::derive_name(&src.path));
    let geom = cli::filesystem_info(&src.path);
    let drive_id = match db::register_drive(conn, uuid.as_deref(), &label, geom.fs_type.as_deref(), geom.total_bytes, force) {
        Ok(id) => id,
        Err(Error::LabelConflict { uuid, recorded, given }) => {
            resolve_label_conflict(conn, &src.path, &uuid, &recorded, &given)?
        }
        Err(e) => return Err(e),
    };
    let index = db::load_drive_index(conn, drive_id)?;
    Ok(RegisteredSource { drive_id, label, root: src.path.clone(), index })
}

/// A UUID-matched drive arrived under a different label (§2 prompts): on a
/// tty, ask; otherwise (or on "no") abort — `--force` already took the
/// rename path in `register_drive` and never reaches here.
fn resolve_label_conflict(conn: &rusqlite::Connection, src: &std::path::Path, uuid: &str, recorded: &str, given: &str) -> Result<i64> {
    if !prompt_yes_no(&format!(
        "drive {uuid} is recorded as '{recorded}' but was given '{given}'; rename to '{given}'? [y/N] "
    )) {
        return Err(Error::LabelConflict { uuid: uuid.to_string(), recorded: recorded.to_string(), given: given.to_string() });
    }
    let geom = cli::filesystem_info(src);
    db::register_drive(conn, Some(uuid), given, geom.fs_type.as_deref(), geom.total_bytes, true)
}

/// Interactive yes/no prompt (§2): non-tty stdin always answers no (abort
/// unless `--force`, which never reaches this function).
fn prompt_yes_no(question: &str) -> bool {
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return false;
    }
    use std::io::Write;
    print!("{question}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Builds the dashboard's drive rows up front (Finding 5), each wrapping a
/// fresh phase-0 `ScanProgress` that its drive pipeline then drives live —
/// this is what makes the startup display's scan-phase rendering (walk/stat/
/// extents) actually show during scanning instead of always reading "done".
fn build_progress(sources: &[RegisteredSource]) -> Arc<Progress> {
    let drives: Vec<Arc<DriveProgress>> =
        sources.iter().map(|src| DriveProgress::new(&src.label, Arc::new(ScanProgress::default()))).collect();
    Arc::new(Progress::new(drives))
}

/// One reader thread's outcome: paths (and reasons) it failed to read.
type ReaderHandle = std::thread::JoinHandle<Vec<(Vec<u8>, String)>>;

/// Everything one drive's pipeline task needs: its scan inputs plus the
/// shared transfer-side handles its reader will inherit.
struct DrivePipelineCtx {
    drive_id: i64,
    label: String,
    root: std::path::PathBuf,
    drive_index: db::DriveIndex,
    recorded_files: usize,
    next_dir_id: Arc<AtomicI64>,
    conn: Arc<Mutex<rusqlite::Connection>>,
    dedup: Arc<Mutex<DedupIndex>>,
    tx: tokio::sync::mpsc::Sender<FileOp>,
    budget: Arc<tokio::sync::Semaphore>,
    progress: Arc<Progress>,
    drive_progress: Arc<DriveProgress>,
    stop: Arc<AtomicBool>,
    delete: bool,
    force: bool,
}

/// A completed drive pipeline: the spawned reader to join, plus the scan-side
/// tallies the run summary folds in.
struct DriveOutcome {
    reader: ReaderHandle,
    symlinks_skipped: u64,
    vanished_kept: u64,
    failed_stats: Vec<(Vec<u8>, String)>,
}

/// Spawn one drive's scan→transfer pipeline (§3 steps 4–5). Any failure in it
/// (scan, catastrophic-delete guard, DB write) is fatal to the whole run —
/// flip the readers' stop flag immediately so in-flight transfer winds down
/// while `run_backup` drains and then propagates the error.
fn spawn_drive_pipeline(ctx: DrivePipelineCtx) -> tokio::task::JoinHandle<Result<DriveOutcome>> {
    let stop = ctx.stop.clone();
    tokio::spawn(async move {
        let outcome = run_drive_pipeline(ctx).await;
        if outcome.is_err() { stop.store(true, Relaxed); }
        outcome
    })
}

/// One drive's continuation from scan to reader: everything here starts the
/// moment THIS drive's scan completes, never waiting on the other drives.
async fn run_drive_pipeline(ctx: DrivePipelineCtx) -> Result<DriveOutcome> {
    // Metadata scan (§3 step 4) on a blocking thread, driving the same
    // ScanProgress arc the dashboard is already rendering. The drive's index
    // is owned by the scan; new-dir ids come from the one shared atomic
    // counter, so ids never collide across drives.
    let (root, drive_index, counter, sp) =
        (ctx.root, ctx.drive_index, ctx.next_dir_id, ctx.drive_progress.scan.clone());
    let scan = tokio::task::spawn_blocking(move || scan::scan_drive(&root, drive_index, &counter, &sp))
        .await.expect("scan task panicked")?;
    // Totals + media fill in this drive's dashboard row now its scan is done.
    ctx.drive_progress.total_work.store(scan.total_work, Relaxed);
    ctx.drive_progress.total_bytes.store(scan.total_bytes, Relaxed);
    ctx.drive_progress.total_files.store(scan.to_ingest.len() as u64, Relaxed);
    ctx.drive_progress.set_media(scan.media);
    // Scan-outcome line (Finding 9), routed through the notes sink so it
    // reaches whichever display path is actually running (dashboard
    // scroll-line or stderr) — a stateless tty probe here can disagree with
    // the display task's real state when terminal init falls back to log lines.
    sendoff::progress::info(&ctx.progress, format!(
        "{}: {:?} media, {} order strategy", ctx.label, scan.media, scan.strategy.as_str()));
    // Finding 1c belt-and-braces: even with the root-walk fail-fast (Finding
    // 1b) and pre-registration source validation (Finding 1a), a drive where
    // *every* recorded path vanished in one scan refuses its deletes unless
    // `--force` is given — that pattern means "the source wasn't actually
    // read", not "the user deleted everything". Checked before anything is
    // sent, so a refused drive contributes no ops and stays 'pending'.
    if ctx.delete && !ctx.force && scan::deletes_look_catastrophic(scan.vanished.len(), ctx.recorded_files) {
        return Err(Error::CatastrophicDelete { label: ctx.label, recorded: ctx.recorded_files });
    }
    let vanished_kept = if ctx.delete { 0 } else { scan.vanished.len() as u64 };
    // In-progress precedes any of this drive's rows reaching the DB.
    mark_drive_in_progress(&ctx.conn, ctx.drive_id).await?;
    // DirBatch + (if `-d`) Delete ops precede the reader's ops in the one
    // FIFO channel (§3, §2), so the FK rows its files reference exist first.
    if !scan.dir_rows.is_empty() {
        let _ = ctx.tx.send(FileOp::DirBatch { rows: scan.dir_rows }).await;
    }
    if ctx.delete {
        for v in scan.vanished {
            let _ = ctx.tx.send(FileOp::Delete { drive_id: ctx.drive_id, parent_dir: v.parent_dir,
                rel_path: v.rel_path }).await;
        }
    }
    // Reader thread last: its first op must follow the dir rows above.
    let reader = reader::spawn_reader(ReaderCtx {
        drive_id: ctx.drive_id, entries: scan.to_ingest, index: ctx.dedup, tx: ctx.tx,
        budget: ctx.budget, rt: tokio::runtime::Handle::current(), progress: ctx.progress,
        drive_progress: ctx.drive_progress, stop: ctx.stop,
    });
    Ok(DriveOutcome { reader, symlinks_skipped: scan.symlinks_skipped, vanished_kept,
        failed_stats: scan.failed_stats })
}

async fn mark_drive_in_progress(conn: &Arc<Mutex<rusqlite::Connection>>, drive_id: i64) -> Result<()> {
    let conn = conn.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let c = conn.lock().unwrap();
        c.execute("UPDATE drives SET status='in_progress' WHERE drive_id=?1", rusqlite::params![drive_id])
            .map_err(|source| Error::Db { op: "mark drive in_progress", source })?;
        Ok(())
    }).await.expect("blocking task")
}

/// Ctrl-C sets the shutdown watch and asks readers to stop between files,
/// and marks `aborting` so the drain below narrates itself; a second Ctrl-C
/// aborts the process immediately (§3).
fn install_ctrl_c_handler(shutdown_tx: tokio::sync::watch::Sender<bool>, stop: Arc<AtomicBool>, aborting: Arc<AtomicBool>) {
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.store(true, Relaxed);
        aborting.store(true, Relaxed);
        let _ = shutdown_tx.send(true);
        let _ = tokio::signal::ctrl_c().await;
        std::process::exit(130);
    });
}

#[allow(clippy::too_many_arguments)]
fn build_run_summary(conn: &Arc<Mutex<rusqlite::Connection>>, sources: &[RegisteredSource],
    progress: &Progress, sync_stats: sync::SyncStats, elapsed: std::time::Duration,
    failed: Vec<(Vec<u8>, String)>, skipped_symlinks: u64, vanished_kept: u64,
    skipped_dirs: u64, requeued_after_crash: u64, blobs_reclaimed: u64) -> Result<report::RunSummary> {
    let c = conn.lock().unwrap();
    let per_drive = sources.iter().map(|s| drive_summary(&c, s)).collect::<Result<Vec<_>>>()?;
    drop(c);
    let totals = report::RunTotals {
        elapsed,
        bytes_read: progress.drives.iter().map(|d| d.bytes_read.load(Relaxed)).sum(),
        bytes_uploaded: progress.uploaded_bytes.load(Relaxed),
        seen_bytes: progress.seen_bytes.load(Relaxed),
        unique_bytes: progress.unique_bytes.load(Relaxed),
        files_uploaded: sync_stats.files_uploaded,
        files_deduped: sync_stats.files_deduped,
        files_deleted: sync_stats.deleted,
        blobs_adopted: sync_stats.blobs_adopted,
        errors: progress.errors.load(Relaxed),
    };
    Ok(report::RunSummary { per_drive, skipped_symlinks, failed, vanished_kept,
        changed_files: sync_stats.changed_files, skipped_dirs, requeued_after_crash, blobs_reclaimed, totals })
}

/// One drive's report row: referenced bytes/files, plus a dedup ratio of
/// referenced-bytes over the distinct blob bytes those references point at
/// (1.0 when this drive shares nothing with itself or others).
fn drive_summary(conn: &rusqlite::Connection, src: &RegisteredSource) -> Result<report::DriveSummary> {
    let (files, referenced_bytes): (i64, i64) = conn.query_row(
        "WITH RECURSIVE sub(d) AS (
             SELECT root_dir FROM drives WHERE drive_id = ?1
             UNION ALL SELECT dir_id FROM dirs JOIN sub ON parent = sub.d)
         SELECT COUNT(*), COALESCE(SUM(h.size), 0)
         FROM files f JOIN hashes h ON h.id = f.id
         WHERE f.dir_id IN (SELECT d FROM sub)",
        rusqlite::params![src.drive_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let unique_bytes: i64 = conn.query_row(
        "WITH RECURSIVE sub(d) AS (
             SELECT root_dir FROM drives WHERE drive_id = ?1
             UNION ALL SELECT dir_id FROM dirs JOIN sub ON parent = sub.d)
         SELECT COALESCE(SUM(size), 0) FROM hashes WHERE id IN
             (SELECT DISTINCT f.id FROM files f WHERE f.dir_id IN (SELECT d FROM sub))",
        rusqlite::params![src.drive_id], |r| r.get(0))?;
    let dedup_ratio = if unique_bytes == 0 { 1.0 } else { referenced_bytes as f64 / unique_bytes as f64 };
    Ok(report::DriveSummary { label: src.label.clone(), files: files as u64, bytes: referenced_bytes as u64, dedup_ratio })
}
