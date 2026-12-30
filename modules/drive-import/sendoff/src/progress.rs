//! Shared dashboard state. Writers touch atomics; the UI task renders at 1 Hz
//! plus event kicks via `repaint`. All counters are `Ordering::Relaxed`
//! display-only state — no cross-field consistency is required.

use crate::consts::RATE_TAU_SECS;
use crate::rate::RateEma;
use crate::scan::MediaKind;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8};
use std::sync::{Arc, Mutex};

/// Severity of one queued dashboard note (§ display): governs both the
/// prefix and the colour a renderer applies — never stored pre-formatted,
/// so every reader of `drain_notes` picks its own prefix/style consistently.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoteSeverity { Info, Warning, Error }

/// One drive's row in the dashboard (§ display).
pub struct DriveProgress {
    pub label: String,
    pub scan: Arc<crate::scan::ScanProgress>,
    pub total_work: AtomicU64,
    pub total_bytes: AtomicU64,
    pub total_files: AtomicU64,
    pub uploaded_work: AtomicU64,
    pub deduped_work: AtomicU64,
    pub done_bytes: AtomicU64,
    pub done_files: AtomicU64,
    /// Cumulative bytes read so far, updated per chunk during a large-file
    /// stream (and once per file for small reads): the UI's per-frame ↓ rate
    /// sampler diffs successive snapshots of this, so a multi-gigabyte file
    /// contributes many small deltas instead of one bulk sample on
    /// completion. Never conflate with `done_bytes` (completion-time, feeds
    /// progress totals) — `NewStream`'s verify re-read does not touch this
    /// counter (reader-side only).
    pub bytes_read: AtomicU64,
    pub read_rate: Mutex<RateEma>,
    /// The file currently being read, as (relative path bytes, size) — the
    /// dashboard shows `└ <path> (<size>)` on the drive's file row. Empty path
    /// means nothing in flight (between files, or the drive drained).
    pub current_file: Mutex<(Vec<u8>, u64)>,
    pub finished: AtomicBool,
    /// Media kind, set once the drive's scan completes (§ display Finding 9):
    /// `Unknown` until then, matching `MediaKind`'s own "couldn't detect"
    /// meaning, so a pre-scan read is indistinguishable from a genuine
    /// detection miss — both correctly render no glyph until the scan sets it.
    media: AtomicU8,
}

/// Global dashboard state: fixed set of drive rows plus aggregate counters.
pub struct Progress {
    pub drives: Vec<Arc<DriveProgress>>,
    pub upload_rate: Mutex<RateEma>,
    pub upload_history: Mutex<VecDeque<f64>>,
    pub queue_used_bytes: AtomicU64,
    /// Files currently holding queue budget (incremented with
    /// `queue_used_bytes` at enqueue, decremented with it at release) — the
    /// footer's "(N)" beside the queue bar.
    pub queue_used_files: AtomicU64,
    /// True while a DB-sync cycle is running (§ display: footer shows a
    /// yellow "syncing db" spinner instead of the grey lag figure).
    pub db_syncing: AtomicBool,
    /// Remaining DB-push write chunks in the running cycle, decremented live
    /// as each lands — the footer's "[N]" diagnostic. Zero outside a push
    /// (and during its pre-push diff phase).
    pub db_push_chunks_left: AtomicU64,
    /// Completion instant of the last successful DB-sync cycle (run start
    /// until one completes) — the footer's "db lag Xs".
    pub db_last_push: Mutex<std::time::Instant>,
    pub unique_bytes: AtomicU64,
    pub seen_bytes: AtomicU64,
    /// Actual blob bytes written to storage (Finding 3): the sole feed for
    /// `upload_rate` — real transfer, not the reader's read-side byte totals
    /// (which include deduped reads that never leave the machine). Chunk-fed,
    /// so a stream later discarded on hash mismatch still counted its bytes:
    /// they were genuinely transferred, but leave a brief sparkline bump with
    /// no surviving blob behind it.
    pub uploaded_bytes: AtomicU64,
    pub errors: AtomicU64,
    pub repaint: tokio::sync::Notify,
    /// Warning/error lines raised while the dashboard may be live (dbsync's
    /// push retries, dropped-blob repairs, snapshot rotation, per-file read
    /// or upload failures) — never `eprintln` directly from those call
    /// sites, which would garble the inline viewport (§ display field
    /// finding). Every site that increments `errors` also pushes an `Error`
    /// note here with the failing path and reason, so a failure is visible
    /// the moment it happens rather than only in the end-of-run summary.
    /// Drained once per dashboard frame (or, off-tty, once per
    /// `run_log_lines` tick) via `drain_notes`.
    pub notes: Mutex<Vec<(NoteSeverity, String)>>,
}

impl DriveProgress {
    pub fn new(label: &str, scan: Arc<crate::scan::ScanProgress>) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            scan,
            total_work: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            uploaded_work: AtomicU64::new(0),
            deduped_work: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            done_files: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            read_rate: Mutex::new(RateEma::new(RATE_TAU_SECS)),
            current_file: Mutex::new((Vec::new(), 0)),
            finished: AtomicBool::new(false),
            media: AtomicU8::new(MediaKind::Unknown as u8),
        })
    }

    /// Record the scan's media detection (§ display Finding 9): called once,
    /// when the drive's pipeline fills in its totals after its scan
    /// completes.
    pub fn set_media(&self, media: MediaKind) {
        self.media.store(media as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// Current media kind — `Unknown` both before the scan completes and when
    /// detection genuinely couldn't tell (§ display: both render no glyph).
    pub fn media(&self) -> MediaKind {
        MediaKind::from_u8(self.media.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl Progress {
    pub fn new(drives: Vec<Arc<DriveProgress>>) -> Self {
        Self {
            drives,
            upload_rate: Mutex::new(RateEma::new(RATE_TAU_SECS)),
            upload_history: Mutex::new(VecDeque::with_capacity(30)),
            queue_used_bytes: AtomicU64::new(0),
            queue_used_files: AtomicU64::new(0),
            db_syncing: AtomicBool::new(false),
            db_push_chunks_left: AtomicU64::new(0),
            db_last_push: Mutex::new(std::time::Instant::now()),
            unique_bytes: AtomicU64::new(0),
            seen_bytes: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            repaint: tokio::sync::Notify::new(),
            notes: Mutex::new(Vec::new()),
        }
    }
}

/// Push one note onto the shared sink at the given severity and kick the
/// dashboard to repaint promptly, rather than waiting for its next 1 Hz
/// timer frame. `msg` carries the note's own text only, with no "warning: "
/// or "error: " prefix — every reader of `drain_notes` (the tty dashboard,
/// `run_log_lines`, and the clean-shutdown drain) applies that prefix
/// itself at render/print time, based on `severity`.
fn push_note(progress: &Progress, severity: NoteSeverity, msg: String) {
    progress.notes.lock().unwrap().push((severity, msg));
    progress.repaint.notify_one();
}

/// Record an informational warning (dbsync retries, dropped-blob repairs,
/// snapshot rotation) — never a counted failure; see `error_note` for those.
pub fn warn(progress: &Progress, msg: String) {
    push_note(progress, NoteSeverity::Warning, msg);
}

/// Record a purely informational line (per-drive scan outcomes, wire
/// timings, media classification): routed through the sink so it reaches
/// whichever display path is running — dashboard scroll-line or log stderr —
/// with no tty probing at the emit site. Gated behind `SENDOFF_INFO`: these
/// "note:" lines are diagnostic chatter, dropped unless the operator opts in
/// with a non-empty `SENDOFF_INFO`. Warnings and errors are never gated;
/// abort narration bypasses this via its own always-shown path.
pub fn info(progress: &Progress, msg: String) {
    if std::env::var_os("SENDOFF_INFO").is_none_or(|v| v.is_empty()) {
        return;
    }
    push_note(progress, NoteSeverity::Info, msg);
}

/// Record a counted failure's path and reason at the moment it happens
/// (§ display: every `progress.errors` increment pairs with one of these),
/// so the failure is visible mid-run rather than only in the end-of-run
/// summary. `msg` should read as "<what failed>: <reason>", already
/// including any file path (lossy-decoded by the caller).
pub fn error_note(progress: &Progress, msg: String) {
    push_note(progress, NoteSeverity::Error, msg);
}

/// Drain every note currently queued, oldest first — the dashboard frame
/// loop and the non-tty log-line loop share this as their sole read path, so
/// a note is emitted exactly once regardless of which is active.
pub fn drain_notes(progress: &Progress) -> Vec<(NoteSeverity, String)> {
    std::mem::take(&mut *progress.notes.lock().unwrap())
}

/// Narrate one abort-drain milestone, but only when `aborting` is set (Ctrl-C
/// in progress) — a normal run end or a drive failure leaves it false, so
/// nothing new prints. Routed through `info` so the line appears above the
/// still-live dashboard rather than corrupting its frame.
pub fn abort_note(progress: &Progress, aborting: &AtomicBool, msg: &str) {
    if aborting.load(std::sync::atomic::Ordering::Relaxed) {
        // Direct push, NOT via `info`: abort narration answers a user action
        // (Ctrl-C) and must always show, regardless of the SENDOFF_INFO gate.
        push_note(progress, NoteSeverity::Info, msg.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notes_drain_in_push_order_and_empty_the_sink() {
        let progress = Progress::new(vec![]);
        warn(&progress, "first".to_string());
        warn(&progress, "second".to_string());
        assert_eq!(drain_notes(&progress), vec![
            (NoteSeverity::Warning, "first".to_string()),
            (NoteSeverity::Warning, "second".to_string()),
        ]);
        assert!(drain_notes(&progress).is_empty(), "a second drain must find nothing left");
    }
    #[test]
    fn warning_and_error_severities_are_preserved_in_order() {
        let progress = Progress::new(vec![]);
        warn(&progress, "retrying push".to_string());
        error_note(&progress, "orig/big.bin: content changed during backup".to_string());
        warn(&progress, "rotated snapshot".to_string());
        assert_eq!(drain_notes(&progress), vec![
            (NoteSeverity::Warning, "retrying push".to_string()),
            (NoteSeverity::Error, "orig/big.bin: content changed during backup".to_string()),
            (NoteSeverity::Warning, "rotated snapshot".to_string()),
        ]);
    }
    #[tokio::test]
    async fn warn_kicks_the_repaint_notifier() {
        let progress = Progress::new(vec![]);
        warn(&progress, "kick".to_string());
        // A stored permit means `notified()` resolves without ever needing to
        // be woken — proving `warn` doesn't rely solely on the dashboard's
        // 1 Hz timer to notice a new note.
        tokio::time::timeout(std::time::Duration::from_millis(50), progress.repaint.notified())
            .await.expect("warn must leave a repaint permit");
    }
    #[test]
    fn abort_note_is_silent_when_not_aborting() {
        let progress = Progress::new(vec![]);
        let aborting = AtomicBool::new(false);
        abort_note(&progress, &aborting, "aborting — writing the catalogue…");
        assert!(drain_notes(&progress).is_empty(), "no note without an in-progress abort");
    }
    #[test]
    fn abort_note_emits_one_info_note_when_aborting() {
        let progress = Progress::new(vec![]);
        let aborting = AtomicBool::new(true);
        abort_note(&progress, &aborting, "aborting — writing the catalogue…");
        assert_eq!(drain_notes(&progress),
            vec![(NoteSeverity::Info, "aborting — writing the catalogue…".to_string())]);
    }
    #[test]
    fn info_notes_are_gated_behind_sendoff_info() {
        // Env var is process-global; this test owns SENDOFF_INFO for its body
        // and restores it. Kept as one test so the two states can't interleave
        // with a sibling reading the same var.
        let progress = Progress::new(vec![]);
        let saved = std::env::var_os("SENDOFF_INFO");
        // Unset (or empty) → info is dropped, never queued.
        unsafe { std::env::remove_var("SENDOFF_INFO"); }
        info(&progress, "media: KingstonUSB is flash".to_string());
        assert!(drain_notes(&progress).is_empty(), "info is silent without SENDOFF_INFO");
        // Set to a non-empty value → info flows through.
        unsafe { std::env::set_var("SENDOFF_INFO", "1"); }
        info(&progress, "media: KingstonUSB is flash".to_string());
        assert_eq!(drain_notes(&progress),
            vec![(NoteSeverity::Info, "media: KingstonUSB is flash".to_string())]);
        // Abort narration ignores the gate entirely (always shown).
        unsafe { std::env::remove_var("SENDOFF_INFO"); }
        let aborting = AtomicBool::new(true);
        abort_note(&progress, &aborting, "aborting — writing the catalogue…");
        assert_eq!(drain_notes(&progress).len(), 1, "abort narration shows even with the gate off");
        match saved {
            Some(v) => unsafe { std::env::set_var("SENDOFF_INFO", v) },
            None => unsafe { std::env::remove_var("SENDOFF_INFO") },
        }
    }
}
