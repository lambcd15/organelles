//! Inline-viewport dashboard (§ display). Repaints at 1 Hz plus event kicks;
//! stalls decay visibly because timer frames feed zero-rate samples.
//!
//! Degraded (yellow) covers both display roles: a stalling per-drive rate
//! renders yellow (below), and warnings (DB-push retries, dropped-blob
//! repairs, rotation) print above the viewport via `insert_before` in
//! yellow. Counted failures (per-file read/upload errors) print alongside
//! them in red, both routed through `Progress::notes` rather than a bare
//! `eprintln`, so they never interleave mid-frame and corrupt the live bars.

use crate::multibar::{render, Segment};
use crate::progress::{DriveProgress, Progress};
use crate::rate::RateEma;
use crate::scan::ScanProgress;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Sparkline, Widget};
use ratatui::Frame;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const SPINNER_GLYPHS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const SPARKLINE_SLOTS: usize = 30;
const LOG_LINE_INTERVAL: Duration = Duration::from_secs(60);

// Style roles (§ display, colour rules): chrome dim; bar segments follow the
// uniform blue/white/magenta scheme; status hues (green/yellow/red) and bold
// are reserved for completion, degradation, errors, and the two headline
// numbers (overall pct, ↑ rate).
// `Modifier::DIM` (SGR "faint") alone renders as default foreground on
// several common terminals that ignore the faint attribute — pairing it with
// an explicit grey keeps "chrome is dim grey" (§ display colour rules) true
// even where the modifier itself is a no-op.
fn dim() -> Style { Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM) }
fn uploaded() -> Style { Style::default().fg(Color::Blue) }
fn deduped() -> Style { Style::default().fg(Color::White) }
fn queue_fill() -> Style { Style::default().fg(Color::Magenta) }
fn done_status() -> Style { Style::default().fg(Color::Green) }
fn error_style(count: u64) -> Style {
    let base = Style::default().fg(Color::Red);
    if count == 0 { base.add_modifier(Modifier::DIM) } else { base }
}
fn bold() -> Style { Style::default().add_modifier(Modifier::BOLD) }
/// Plain blue for the title row's elapsed + ETA (§ display item 1) — shares
/// `uploaded()`'s hue (the scheme's only blue) but kept as its own named role
/// since the two mark unrelated things: one a bar segment, the other chrome.
fn title_time() -> Style { Style::default().fg(Color::Blue) }
fn degraded_status() -> Style { Style::default().fg(Color::Yellow) }
/// Full-intensity red for a printed error note (unlike `error_style`, which
/// dims at a zero count — a note is only ever emitted for a real failure).
fn error_note_style() -> Style { Style::default().fg(Color::Red) }

/// total/uploaded/deduped work → the three bar segments (remaining derived).
pub fn drive_segments(total_work: u64, uploaded_work: u64, deduped_work: u64) -> Vec<Segment> {
    let done = uploaded_work + deduped_work;
    vec![
        Segment { weight: uploaded_work as f64, style: uploaded() },
        Segment { weight: deduped_work as f64, style: deduped() },
        Segment { weight: total_work.saturating_sub(done) as f64, style: dim() },
    ]
}

/// Width-correct middle truncation (cells, not chars — CJK safe): fits `s`
/// into `max_cells` display columns by dropping the middle in favour of an
/// `…` joining a head and tail of roughly equal cell width.
pub fn middle_truncate(s: &str, max_cells: usize) -> String {
    let width: usize = s.chars().filter_map(|c| c.width()).sum();
    if width <= max_cells {
        return s.to_string();
    }
    let half = max_cells.saturating_sub(1) / 2;
    let head_budget = half;
    let tail_budget = half;
    let head = take_cells_forward(s, head_budget);
    let tail = take_cells_backward(s, tail_budget);
    format!("{head}…{tail}")
}

/// Greedily consume leading chars whose cumulative width fits `budget` cells.
fn take_cells_forward(s: &str, budget: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// Greedily consume trailing chars whose cumulative width fits `budget` cells.
fn take_cells_backward(s: &str, budget: usize) -> String {
    let mut used = 0;
    let mut chars_from_end = 0;
    for c in s.chars().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        used += w;
        chars_from_end += 1;
    }
    s.chars().skip(s.chars().count() - chars_from_end).collect()
}

/// Thousands-grouped integer (e.g. `412,381`).
pub fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// True iff the rich dashboard should render: stdout is a tty and `NO_COLOR`
/// is unset or empty (no-color.org: any *non-empty* value disables colour).
/// Shared with `main` (Finding 9): the scan-outcome line must know the same
/// tty-ness the dashboard itself decided on, so the two paths never disagree
/// about whether the inline viewport is live.
pub fn wants_dashboard(is_tty: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    is_tty && no_color.is_none_or(|v| v.is_empty())
}

/// True iff stdout is currently a tty with `NO_COLOR` not disabling the
/// dashboard — the same check `run_dashboard` makes, exposed so callers that
/// need to know dashboard-liveness before it spawns (or without holding a
/// `Progress`) can share one source of truth instead of re-deriving it.
pub fn dashboard_is_live() -> bool {
    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 };
    wants_dashboard(is_tty, std::env::var_os("NO_COLOR").as_deref())
}

/// Spawns the dashboard task: a ratatui inline viewport when stdout is a tty
/// and `NO_COLOR` doesn't disable it, or 60-second summary log lines
/// otherwise (§ display).
pub fn run_dashboard(
    progress: Arc<Progress>,
    dest_desc: String,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if dashboard_is_live() {
            match init_inline_terminal(progress.drives.len()) {
                Ok(terminal) => { run_tty_dashboard(terminal, progress, dest_desc, shutdown).await; return; }
                // A tty that won't answer the cursor-position query (restrictive
                // or emulated ptys) must degrade to log lines, never abort an
                // otherwise-successful backup over a cosmetic failure.
                Err(e) => eprintln!("warning: dashboard init failed ({e}), falling back to log lines"),
            }
        }
        run_log_lines(progress, shutdown).await;
    })
}

type InlineTerminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>;

fn init_inline_terminal(drive_count: usize) -> std::io::Result<InlineTerminal> {
    let height = (6 + 2 * drive_count) as u16;
    ratatui::Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        ratatui::TerminalOptions { viewport: ratatui::Viewport::Inline(height) },
    )
}

/// Per-drive frame-sampling state owned by the dashboard loop (not shared
/// state): remembers the last observed `bytes_read` snapshot, both to feed
/// each frame's chunk-granular delta into `read_rate`'s EMA and to time how
/// long that counter has sat still — a stalled drive's reader stops
/// advancing `bytes_read` even though the dashboard keeps sampling every
/// frame, so a run of zero-byte deltas both decays the EMA toward zero on
/// its own (no separate display-side decay needed) and drives `quiet_secs`.
struct StallTracker {
    last_bytes_read: u64,
    last_change: Instant,
}

impl StallTracker {
    fn new() -> Self {
        Self { last_bytes_read: 0, last_change: Instant::now() }
    }
    /// Feed this frame's `bytes_read` snapshot: samples the delta into
    /// `read_rate` (0 on a stalled frame) and returns the resulting rate
    /// alongside the seconds elapsed since the counter last actually advanced.
    fn sample_frame(&mut self, read_rate: &Mutex<RateEma>, frame_dt: f64, bytes_read: u64) -> (f64, f64) {
        let delta = bytes_read.saturating_sub(self.last_bytes_read);
        let mut rate = read_rate.lock().unwrap();
        rate.sample(frame_dt, delta);
        let rate_bytes_per_sec = rate.rate_bytes_per_sec();
        drop(rate);
        if delta > 0 {
            self.last_bytes_read = bytes_read;
            self.last_change = Instant::now();
        }
        (self.last_change.elapsed().as_secs_f64(), rate_bytes_per_sec)
    }
}

/// One frame's per-drive displayed rate + degraded flag: the EMA already
/// reads as zero-rate on a genuine stall (fed a zero delta every quiet
/// frame), so no further display-side decay is applied on top of it.
struct DriveRateDisplay {
    rate_bytes_per_sec: f64,
    degraded: bool,
}

async fn run_tty_dashboard(
    mut terminal: InlineTerminal,
    progress: Arc<Progress>,
    dest_desc: String,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let started = Instant::now();
    let mut last_frame = Instant::now();
    let mut last_upload_total = 0u64;
    let mut stall_trackers: Vec<StallTracker> =
        progress.drives.iter().map(|_| StallTracker::new()).collect();
    loop {
        tokio::select! {
            // 2 Hz frames (§ display round 6): the title and db-status
            // spinners advance every half-second; rate sampling is Δt-aware,
            // so the shorter frame interval doesn't skew the EMAs.
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            _ = progress.repaint.notified() => {}
            _ = shutdown.changed() => {
                emit_notes_above_viewport(&mut terminal, &progress);
                let rates = drive_rate_displays(&progress, &mut stall_trackers, 0.0);
                let _ = terminal.draw(|f| draw(f, &progress, &dest_desc, started, &rates));
                break;
            }
        }
        // Zero-rate decay on quiet frames (§ display): sample real frame dt
        // against the byte delta since the last frame (0 when stalled), for
        // both the global upload rate and each drive's read rate.
        let now = Instant::now();
        let frame_dt = now.duration_since(last_frame).as_secs_f64();
        last_frame = now;
        sample_upload_rate(&progress, frame_dt, &mut last_upload_total);
        emit_notes_above_viewport(&mut terminal, &progress);
        let rates = drive_rate_displays(&progress, &mut stall_trackers, frame_dt);
        let _ = terminal.draw(|f| draw(f, &progress, &dest_desc, started, &rates));
    }
}

/// Drain the shared note sink and print each note above the inline viewport
/// via `insert_before`, rather than `eprintln` mid-frame (§ display field
/// finding: an interleaved `eprintln` corrupts the live bars). Long notes
/// (the per-cycle `wire:` line) wrap onto continuation rows instead of being
/// truncated at the viewport width (§9 round 6 field paste), with the
/// inserted height computed from the wrapped line count. Warnings keep the
/// yellow "warning: " prefix; counted failures print in red as "error: " —
/// colour stays reserved for degradation/errors (§ display colour rules).
fn emit_notes_above_viewport(terminal: &mut InlineTerminal, progress: &Progress) {
    for (severity, msg) in crate::progress::drain_notes(progress) {
        let (prefix, style) = note_prefix_and_style(severity);
        let width = terminal.get_frame().area().width.max(20);
        let text = format!("{prefix}{msg}");
        let rows: Vec<String> = wrap_to_width(&text, width as usize);
        let height = rows.len() as u16;
        let _ = terminal.insert_before(height, |buf| {
            for (i, row) in rows.iter().enumerate() {
                // Only the first row carries the styled prefix; it was
                // already folded into the wrapped text, so style the prefix
                // span by length rather than re-splitting the string.
                let line = if i == 0 {
                    let (head, tail) = row.split_at(prefix.len().min(row.len()));
                    Line::from(vec![Span::styled(head.to_string(), style), Span::raw(tail.to_string())])
                } else {
                    Line::from(Span::raw(row.clone()))
                };
                line.render(Rect { x: buf.area.x, y: buf.area.y + i as u16, width: buf.area.width, height: 1 }, buf);
            }
        });
    }
}

/// Greedy word-wrap on spaces at `width` columns (ASCII-safe: note text is
/// generated, with no wide glyphs). A single overlong token hard-splits.
fn wrap_to_width(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        let mut word = word;
        // Hard-split any token wider than a whole row.
        while word.len() > width {
            if !current.is_empty() {
                rows.push(std::mem::take(&mut current));
            }
            let (head, tail) = word.split_at(width);
            rows.push(head.to_string());
            word = tail;
        }
        let needed = if current.is_empty() { word.len() } else { current.len() + 1 + word.len() };
        if needed > width && !current.is_empty() {
            rows.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

fn note_prefix_and_style(severity: crate::progress::NoteSeverity) -> (&'static str, Style) {
    match severity {
        crate::progress::NoteSeverity::Info => ("note: ", dim()),
        crate::progress::NoteSeverity::Warning => ("warning: ", degraded_status()),
        crate::progress::NoteSeverity::Error => ("error: ", error_note_style()),
    }
}

/// One frame's worth of per-drive displayed rate + degraded flag: each
/// drive's stall tracker samples this frame's `bytes_read` delta straight
/// into `read_rate` (so the EMA itself decays to zero on a stall — no
/// separate display-side decay is needed), and reports how long that
/// counter has sat still for the yellow-degraded check.
fn drive_rate_displays(
    progress: &Progress,
    stall_trackers: &mut [StallTracker],
    frame_dt: f64,
) -> Vec<DriveRateDisplay> {
    progress
        .drives
        .iter()
        .zip(stall_trackers.iter_mut())
        .map(|(drive, tracker)| {
            let bytes_read = drive.bytes_read.load(Relaxed);
            let (quiet_secs, rate_bytes_per_sec) = tracker.sample_frame(&drive.read_rate, frame_dt, bytes_read);
            let scan_done = drive.scan.phase.load(Relaxed) >= 3;
            DriveRateDisplay {
                rate_bytes_per_sec,
                degraded: stall_is_degraded(
                    quiet_secs,
                    drive.finished.load(Relaxed),
                    scan_done,
                ),
            }
        })
        .collect()
}

/// True iff a drive's quiet time crosses the yellow threshold while it is
/// still in progress (unfinished, past scanning) — the "stalling rate" half
/// of the spec's degraded role.
fn stall_is_degraded(quiet_secs: f64, finished: bool, scan_done: bool) -> bool {
    quiet_secs > crate::consts::DISPLAY_STALL_YELLOW_SECS as f64 && !finished && scan_done
}

/// True when nothing is queued for transfer: no buffered bytes and no queued
/// files. Both the rate-accounting pause and the displayed-rate zeroing key
/// off this one definition so they can't drift apart.
fn queue_is_idle(progress: &Progress) -> bool {
    progress.queue_used_bytes.load(Relaxed) == 0 && progress.queue_used_files.load(Relaxed) == 0
}

/// The upload rate to DISPLAY: the held EMA value while transferring, but 0
/// while the queue is idle — the EMA itself is held (not decayed), so transfer
/// resuming shows the real rate at once instead of ramping from zero.
fn displayed_upload_rate(progress: &Progress) -> f64 {
    if queue_is_idle(progress) {
        0.0
    } else {
        progress.upload_rate.lock().unwrap().rate_bytes_per_sec()
    }
}

/// Feed one EMA sample per timer/event frame and push it onto the sparkline
/// ring (§ display: 1 Hz uniform time axis, capped at 30 slots).
///
/// Samples deltas of `Progress.uploaded_bytes` (Finding 3): the sync task's
/// count of actual blob bytes written to storage, not the readers' read-side
/// byte totals — those include deduped reads that never leave the machine,
/// which would inflate the displayed "↑" rate with work that was never
/// uploaded.
fn sample_upload_rate(progress: &Progress, frame_dt: f64, last_upload_total: &mut u64) {
    let total = progress.uploaded_bytes.load(Relaxed);
    let delta = total.saturating_sub(*last_upload_total);
    *last_upload_total = total; // always advance — a paused frame must not accumulate a resume spike
    let moved = delta > 0;
    let mut rate = progress.upload_rate.lock().unwrap();
    // Feed the EMA whenever bytes actually moved this frame OR the queue still
    // holds work: a brief burst that drains the queue within a frame still gets
    // its bytes counted (`moved`), a stall (queue non-empty, nothing moving)
    // feeds a zero-rate sample and decays, and only a genuine idle (no movement
    // and nothing queued) skips the sample so the rate holds instead of decaying.
    if moved || !queue_is_idle(progress) {
        rate.sample(frame_dt, delta);
    }
    // Plot the live rate whenever this frame moved bytes or the queue is
    // non-empty; 0 only when genuinely idle — so a burst shows on the graph
    // instead of being flattened to 0 on the frame its queue drained.
    let plotted = if moved || !queue_is_idle(progress) { rate.rate_bytes_per_sec() } else { 0.0 };
    drop(rate);
    let mut history = progress.upload_history.lock().unwrap();
    history.push_back(plotted);
    while history.len() > SPARKLINE_SLOTS {
        history.pop_front();
    }
}

/// Sum of each drive's total/done work (§ display item 1): the ETA's
/// numerator (remaining = total − done) and the bottom row's overall percent
/// share this same work-weight total, so both read from one place.
fn overall_work_totals(progress: &Progress) -> (u64, u64) {
    let total_work: u64 = progress.drives.iter().map(|d| d.total_work.load(Relaxed)).sum();
    let done_work: u64 = progress
        .drives
        .iter()
        .map(|d| d.uploaded_work.load(Relaxed) + d.deduped_work.load(Relaxed))
        .sum();
    (total_work, done_work)
}

/// Cumulative overall work rate since the run started (§ display item 1):
/// total done work over elapsed wall time, feeding the title row's ETA.
/// Stable by construction — a brief burst or stall shifts a multi-hour
/// projection only fractionally, where the short-τ EMA (still used for the
/// displayed instantaneous rates) swings it wildly. Returns 0.0 (→ the
/// "eta --:--" placeholder) during the first warmup seconds and until any
/// work has completed, when the quotient is not yet meaningful.
fn cumulative_work_rate(done_work: u64, elapsed_secs: f64) -> f64 {
    const ETA_WARMUP_SECS: f64 = 10.0;
    if elapsed_secs < ETA_WARMUP_SECS || done_work == 0 {
        return 0.0;
    }
    done_work as f64 / elapsed_secs
}

/// Every 60 s, one line per unfinished drive plus the run continues silently
/// otherwise — non-tty output stays log-shaped (§ display). No inline
/// viewport exists to garble here, but notes still share the same sink as
/// the tty path (dbsync and per-file failures have no way to know which
/// loop is active), so this loop drains and `eprintln`s them too — on every
/// wakeup, not just the 60-second tick, so a shutdown drains whatever is
/// left before exiting.
async fn run_log_lines(progress: Arc<Progress>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(LOG_LINE_INTERVAL) => {}
            _ = shutdown.changed() => { eprint_notes(&progress); break; }
        }
        eprint_notes(&progress);
        for drive in &progress.drives {
            if drive.finished.load(Relaxed) {
                continue;
            }
            let total_work = drive.total_work.load(Relaxed).max(1);
            let done_work = drive.uploaded_work.load(Relaxed) + drive.deduped_work.load(Relaxed);
            let pct = (done_work as f64 / total_work as f64 * 100.0).round() as u64;
            let rate_mib_s = drive.read_rate.lock().unwrap().rate_bytes_per_sec() / (1024.0 * 1024.0);
            println!(
                "{}: {pct}% {}/{}, {rate_mib_s:.0} MiB/s",
                drive.label,
                crate::report::fmt_bytes(drive.done_bytes.load(Relaxed)),
                crate::report::fmt_bytes(drive.total_bytes.load(Relaxed)),
            );
        }
    }
}

pub fn eprint_notes(progress: &Progress) {
    for (severity, msg) in crate::progress::drain_notes(progress) {
        let (prefix, _) = note_prefix_and_style(severity);
        eprintln!("{prefix}{msg}");
    }
}

fn draw(f: &mut Frame, progress: &Progress, dest_desc: &str, started: Instant, rates: &[DriveRateDisplay]) {
    let area = f.area();
    let spinner = SPINNER_GLYPHS[(started.elapsed().as_millis() / 500) as usize % SPINNER_GLYPHS.len()];
    let elapsed = crate::report::fmt_hms(started.elapsed());
    let (total_work, done_work) = overall_work_totals(progress);
    let work_rate = cumulative_work_rate(done_work, started.elapsed().as_secs_f64());
    let eta = fmt_eta(total_work.saturating_sub(done_work), work_rate);
    f.render_widget(title_line(dest_desc, spinner, &elapsed, &eta), row(area, 0));
    f.render_widget(rule_line(area.width), row(area, 1));
    let mut y = 2u16;
    let label_width = label_gutter_width(&progress.drives);
    for (drive, rate) in progress.drives.iter().zip(rates) {
        y = draw_drive(f, area, y, drive, rate, label_width);
    }
    f.render_widget(rule_line(area.width), row(area, y));
    y += 1;
    draw_summary(f, area, y, progress, started);
}

fn row(area: Rect, y: u16) -> Rect {
    Rect { x: area.x, y: area.y + y, width: area.width, height: 1 }
}

/// `"eta H:MM:SS"`, or `"eta --:--"` while the cumulative work rate hasn't
/// primed yet (§ display item 1) — a zero/negative rate has no meaningful
/// quotient, and showing a bogus huge or divide-by-zero ETA in the first
/// frames would be worse than admitting it isn't known yet. The same
/// placeholder covers a projection beyond ~30 days (§9 round 5 field paste:
/// a stalled rate once rendered "eta 9964:59:44", which is noise, not an
/// estimate).
fn fmt_eta(remaining_work: u64, work_rate_per_sec: f64) -> String {
    const ETA_CREDIBLE_MAX_SECS: f64 = 30.0 * 24.0 * 3600.0;
    if work_rate_per_sec <= 0.0 {
        return "eta --:--".to_string();
    }
    let remaining_secs = remaining_work as f64 / work_rate_per_sec;
    if remaining_secs > ETA_CREDIBLE_MAX_SECS {
        return "eta --:--".to_string();
    }
    format!("eta {}", crate::report::fmt_hms(Duration::from_secs_f64(remaining_secs)))
}

/// Title row: destination, spinner, then elapsed + overall ETA in blue (§
/// display item 1) — plain blue, not bold, since bold stays reserved for the
/// overall percent and the `↑` upload rate (§ display colour rules).
fn title_line(dest_desc: &str, spinner: char, elapsed: &str, eta: &str) -> Line<'static> {
    Line::from(vec![
        Span::raw(format!("sendoff → {dest_desc}  ")),
        Span::raw(spinner.to_string()),
        Span::styled(format!(" {elapsed} · {eta}"), title_time()),
    ])
}

fn rule_line(width: u16) -> Line<'static> {
    Line::styled("─".repeat(width as usize), dim())
}

/// Renders one drive: a finished drive collapses to a single `✓ …` line
/// (§ display); mid-scan drives (phase < 3) show the scan-phase spinner line
/// instead of the upload bar pair; otherwise the two-line bar/current-file
/// pair. Returns the next free row.
fn draw_drive(f: &mut Frame, area: Rect, y: u16, drive: &Arc<DriveProgress>, rate: &DriveRateDisplay, label_width: usize) -> u16 {
    if drive.finished.load(Relaxed) {
        f.render_widget(finished_line(drive), row(area, y));
        return y + 1;
    }
    if drive.scan.phase.load(Relaxed) < 3 {
        f.render_widget(scan_line(drive), row(area, y));
        return y + 1;
    }
    let (bar_row, file_row) = drive_row_layout(area, y);
    let right_width = drive_right_width(drive.total_bytes.load(Relaxed), drive.total_files.load(Relaxed));
    draw_bar_row(f, bar_row, drive, label_width, right_width);
    draw_file_row(f, file_row, drive, rate, label_width, right_width);
    y + 2
}

fn drive_row_layout(area: Rect, y: u16) -> (Rect, Rect) {
    (row(area, y), row(area, y + 1))
}

/// Minimum label-gutter width, so a run of short drive names still leaves the
/// `↓ N MiB/s` read-rate gutter on the file row room to sit.
const MIN_LABEL_WIDTH: usize = 12;
/// Cells the right column spends before its counter: 2-cell gutter, `100%`
/// (the percent is `{:>3.0}`, so always 4 cells), 2-cell gap.
const RIGHT_PREFIX_WIDTH: usize = 8;

/// Shared label-gutter width for every drive row: the widest `name+glyph`
/// across all drives (glyph sits directly against the name), plus a two-cell
/// gap before the bar, floored at `MIN_LABEL_WIDTH`. Computed once from the
/// full drive set so every row's bar starts at the same column regardless of
/// name length — the long-name overflow that ran a name into the bar
/// ("WDPassportSi━") came from a fixed 12-cell gutter that ignored this.
fn label_gutter_width(drives: &[Arc<DriveProgress>]) -> usize {
    let widest = drives.iter()
        .map(|d| d.label.chars().count() + media_glyph_cells(d.media()))
        .max().unwrap_or(0);
    (widest + 2).max(MIN_LABEL_WIDTH)
}

/// Display cells a drive's media glyph occupies in the label gutter: the glyph
/// itself (1 cell) sits directly against the name with no separating space, so
/// a present glyph costs 1, an absent one (flash) costs 0.
fn media_glyph_cells(media: crate::scan::MediaKind) -> usize {
    if media_glyph(media).is_empty() { 0 } else { 1 }
}

/// Widest string `fmt_bytes` can emit for any value ≤ `total`. Within one
/// unit tier the width grows with the value, so the maximum is at whichever
/// is larger of the total itself and each lower tier's own top value — which
/// can be WIDER than the total (1_048_575 renders "1024.0 KiB", 10 cells,
/// while a 1.3 TB total is only 7). A done-counter capped by `total` can
/// therefore reserve exactly this many cells and never move again.
fn max_fmt_bytes_width(total: u64) -> usize {
    const TIER_TOPS: [u64; 4] = [1023, 1024 * 1024 - 1, 1024 * 1024 * 1024 - 1, 1024_u64.pow(4) - 1];
    TIER_TOPS.iter().filter(|&&top| top <= total)
        .map(|&top| crate::report::fmt_bytes(top).len())
        .chain(std::iter::once(crate::report::fmt_bytes(total).len()))
        .max()
        .expect("the chained total candidate makes the iterator non-empty")
}

/// Fixed right-column width for one drive's bar/file row pair: prefix plus
/// the wider of the two counters at their maximum possible extent (the done
/// side can never exceed the total on either row). Both totals are fixed
/// once the drive's scan completes — and these rows only render after it —
/// so the column, and with it the bar width, is constant for the whole run
/// instead of resizing as the live counter grows through unit tiers.
fn drive_right_width(total_bytes: u64, total_files: u64) -> usize {
    let byte_counter = max_fmt_bytes_width(total_bytes) + 1 + crate::report::fmt_bytes(total_bytes).len();
    let file_counter = 2 * fmt_count(total_files).len() + 1;
    RIGHT_PREFIX_WIDTH + byte_counter.max(file_counter)
}

/// Dim media-kind glyph shown right after a drive's label (§ display Finding
/// 9 follow-up): rotational/unknown media get a subtle "this drive is
/// layout-sensitive" marker; flash gets nothing, since none of the scan's
/// layout optimisations apply to it.
fn media_glyph(media: crate::scan::MediaKind) -> &'static str {
    match media {
        crate::scan::MediaKind::Flash => "",
        crate::scan::MediaKind::Rotational | crate::scan::MediaKind::Unknown => "⦾",
    }
}

/// Bar row: label gutter (+ dim media glyph) | bar | pct + bytes. The byte
/// counter is right-aligned within its reserved maximum extent (§ display
/// item 4 follow-up): the column never widens as the done figure grows, so
/// the file row's counter beneath it (right-aligned in the same column)
/// shares its right edge, and the bar keeps a constant width all run.
fn draw_bar_row(f: &mut Frame, area: Rect, drive: &Arc<DriveProgress>, label_width: usize, right_width: usize) {
    let total_work = drive.total_work.load(Relaxed);
    let uploaded_work = drive.uploaded_work.load(Relaxed);
    let deduped_work = drive.deduped_work.load(Relaxed);
    let done_work = uploaded_work + deduped_work;
    let pct = if total_work == 0 { 0.0 } else { done_work as f64 / total_work as f64 * 100.0 };
    let counter = format!(
        "{}/{}",
        crate::report::fmt_bytes(drive.done_bytes.load(Relaxed)),
        crate::report::fmt_bytes(drive.total_bytes.load(Relaxed)),
    );
    let counter_width = right_width - RIGHT_PREFIX_WIDTH;
    let right = format!("  {pct:>3.0}%  {counter:>counter_width$}");
    let bar_width = area.width as usize;
    let bar_cells = bar_width.saturating_sub(label_width).saturating_sub(right_width).max(1) as u16;
    let [label_area, bar_area, right_area] = Layout::horizontal([
        Constraint::Length(label_width as u16),
        Constraint::Length(bar_cells),
        Constraint::Length(right_width as u16),
    ])
    .areas(area);
    // The media glyph sits immediately against the name (no separating space);
    // the shared `label_width` reserves the gutter, so no manual padding is
    // needed — the fixed-width label_area right-pads to the bar's start.
    let glyph = media_glyph(drive.media());
    f.render_widget(
        Line::from(vec![
            Span::raw(drive.label.clone()),
            Span::styled(glyph.to_string(), dim()),
        ]),
        label_area,
    );
    let segs = drive_segments(total_work, uploaded_work, deduped_work);
    f.render_widget(render(bar_cells, &segs), bar_area);
    f.render_widget(Line::raw(right), right_area);
}

/// File row: `↓ rate` gutter (dim, or yellow while degraded/stalling) |
/// middle-truncated current file | faint counter, right-aligned to share the
/// bar row's fixed right edge.
fn draw_file_row(f: &mut Frame, area: Rect, drive: &Arc<DriveProgress>, rate: &DriveRateDisplay,
    label_width: usize, right_width: usize) {
    let rate_mib_s = rate.rate_bytes_per_sec / (1024.0 * 1024.0);
    let gutter = format!("↓ {rate_mib_s:.0} MiB/s");
    let gutter_style = if rate.degraded { degraded_status() } else { dim() };
    let (current_file, current_size) = {
        let cur = drive.current_file.lock().unwrap();
        (cur.0.clone(), cur.1)
    };
    let counter = format!(
        "{}/{}",
        fmt_count(drive.done_files.load(Relaxed)),
        fmt_count(drive.total_files.load(Relaxed)),
    );
    let bar_width = area.width as usize;
    let mid_width = bar_width.saturating_sub(label_width).saturating_sub(right_width).max(1);
    let [label_area, mid_area, right_area] = Layout::horizontal([
        Constraint::Length(label_width as u16),
        Constraint::Length(mid_width as u16),
        Constraint::Length(right_width as u16),
    ])
    .areas(area);
    f.render_widget(Line::styled(gutter, gutter_style), label_area);
    // "└ <path> (<size>)" — path plain, size dim; blank when no file is in
    // flight (between files, or drained). Truncate the whole thing to fit.
    if current_file.is_empty() {
        f.render_widget(Line::raw(""), mid_area);
    } else {
        let path = String::from_utf8_lossy(&current_file).into_owned();
        let size = crate::report::fmt_bytes(current_size);
        let line = middle_truncate(&format!("└ {path} ({size})"), mid_width);
        f.render_widget(Line::styled(line, dim()), mid_area);
    }
    f.render_widget(Line::styled(format!("{counter:>right_width$}"), dim()), right_area);
}

fn finished_line(drive: &Arc<DriveProgress>) -> Line<'static> {
    let bytes = drive.total_bytes.load(Relaxed);
    let files = drive.total_files.load(Relaxed);
    let ratio = dedup_ratio(drive.uploaded_work.load(Relaxed), drive.deduped_work.load(Relaxed));
    Line::from(vec![
        Span::styled("✓ ", done_status()),
        Span::raw(format!(
            "{}: {} · {} files · {ratio:.2}×",
            drive.label,
            crate::report::fmt_bytes(bytes),
            fmt_count(files),
        )),
    ])
}

fn dedup_ratio(uploaded_work: u64, deduped_work: u64) -> f64 {
    let total = uploaded_work + deduped_work;
    if uploaded_work == 0 {
        return if total == 0 { 1.0 } else { f64::INFINITY };
    }
    total as f64 / uploaded_work as f64
}

/// Scan-phase line: `label  phase  bar-or-spinner  progress` (§ Startup display).
fn scan_line(drive: &Arc<DriveProgress>) -> Line<'static> {
    let scan: &Arc<ScanProgress> = &drive.scan;
    let phase = scan.phase.load(Relaxed);
    let (phase_name, done, total) = match phase {
        0 => ("walk", scan.walked.load(Relaxed), 0),
        1 => ("stat", scan.statted.load(Relaxed), scan.walked.load(Relaxed)),
        _ => ("extents", scan.mapped.load(Relaxed), scan.statted.load(Relaxed)),
    };
    let skipped = scan.skipped_dirs.load(Relaxed);
    let mut text = format!("{:<12}{phase_name:<9}", drive.label);
    if total > 0 {
        let pct = (done as f64 / total as f64 * 100.0).round() as u64;
        text.push_str(&format!("{pct:>3}%  {}/{}", fmt_count(done), fmt_count(total)));
    } else {
        text.push_str(&format!("⢹ {} entries", fmt_count(done)));
    }
    if skipped > 0 {
        text.push_str(&format!(" · {} unreadable dirs skipped", fmt_count(skipped)));
    }
    Line::raw(text)
}

/// Summary rows: `↑ rate` + sparkline + dedup ratio + file count, then
/// overall pct + queue bar + error count (§ display).
fn draw_summary(f: &mut Frame, area: Rect, y: u16, progress: &Progress, started: Instant) {
    let upload_rate = displayed_upload_rate(progress);
    let history: Vec<u64> = progress
        .upload_history
        .lock()
        .unwrap()
        .iter()
        .map(|&r| r.max(0.0) as u64)
        .collect();
    let top_row = row(area, y);
    let spark_width = 8u16;
    // Size the rate column to the text itself (+1 trailing space) so the
    // sparkline abuts it instead of floating past a fixed-width gutter.
    let rate_text = format!("↑ {:.0} MiB/s", upload_rate / (1024.0 * 1024.0));
    let rate_width = rate_text.chars().count() as u16 + 1;
    let [rate_area, spark_area, rest_area] = Layout::horizontal([
        Constraint::Length(rate_width),
        Constraint::Length(spark_width),
        Constraint::Min(0),
    ])
    .areas(top_row);
    f.render_widget(Line::styled(rate_text, bold()), rate_area);
    f.render_widget(Sparkline::default().style(queue_fill()).data(history), spark_area);
    let (unique, seen) = (progress.unique_bytes.load(Relaxed), progress.seen_bytes.load(Relaxed));
    let dedup_ratio = if unique == 0 { 1.0 } else { seen as f64 / unique as f64 };
    let done_files: u64 = progress.drives.iter().map(|d| d.done_files.load(Relaxed)).sum();
    let total_files: u64 = progress.drives.iter().map(|d| d.total_files.load(Relaxed)).sum();
    f.render_widget(
        Line::raw(format!(
            " ·  dedup {dedup_ratio:.2}×  ·  {} / {} files",
            fmt_count(done_files),
            fmt_count(total_files),
        )),
        rest_area,
    );
    draw_bottom_row(f, row(area, y + 1), progress, started);
}

/// Footer db-status segment (§ display round 6): a yellow quarter-circle
/// spinner + live remaining-chunk count while a DB-sync cycle runs, a grey
/// staleness figure between cycles — the field diagnostic for "is a dive a
/// DB push in progress?".
fn db_status_line(progress: &Progress, started: Instant) -> Line<'static> {
    const DB_SPINNER_GLYPHS: [char; 4] = ['◑', '◒', '◐', '◓'];
    if progress.db_syncing.load(Relaxed) {
        let glyph = DB_SPINNER_GLYPHS[(started.elapsed().as_millis() / 500) as usize % DB_SPINNER_GLYPHS.len()];
        let chunks_left = progress.db_push_chunks_left.load(Relaxed);
        let count = if chunks_left > 0 { format!(" [{chunks_left}]") } else { String::new() };
        Line::from(vec![
            Span::styled("  ·  ", dim()),
            Span::styled(format!("{glyph} syncing db{count}"), degraded_status()),
        ])
    } else {
        let lag_secs = progress.db_last_push.lock().unwrap().elapsed().as_secs();
        Line::from(Span::styled(format!("  ·  db lag {lag_secs}s"), dim()))
    }
}

fn draw_bottom_row(f: &mut Frame, area: Rect, progress: &Progress, started: Instant) {
    let (total_work, done_work) = overall_work_totals(progress);
    let overall_pct = if total_work == 0 { 0.0 } else { done_work as f64 / total_work as f64 * 100.0 };
    let queue_used = progress.queue_used_bytes.load(Relaxed);
    let queue_cap = crate::consts::BUFFER_BUDGET_BYTES;
    let errors = progress.errors.load(Relaxed);
    let db_line = db_status_line(progress, started);
    let [pct_area, queue_area, db_area, err_area] = Layout::horizontal([
        Constraint::Length(6),
        Constraint::Min(20),
        Constraint::Length(db_line.width() as u16),
        Constraint::Length(16),
    ])
    .areas(area);
    f.render_widget(db_line, db_area);
    f.render_widget(Line::styled(format!("{overall_pct:>3.0}%"), bold()), pct_area);
    // The label is 10 cells (" ·  queue " keeps a space before the bar) —
    // its column width must match or the trailing space gets clipped.
    const QUEUE_LABEL_WIDTH: u16 = 10;
    // Capped (item 5): an unbounded bar on a wide terminal crowds the
    // `used/cap` byte figure beside it down to a fixed 15 cells, truncating
    // it (e.g. "512.0 MiB/512.0 MiB" needs 19) — capping the bar lets any
    // surplus width flow to that `Min(0)` byte-figure area instead.
    let queue_bar_width = queue_area.width.saturating_sub(QUEUE_LABEL_WIDTH + 15)
        .clamp(1, crate::consts::QUEUE_BAR_MAX_CELLS);
    let queue_segs = vec![
        Segment { weight: queue_used as f64, style: queue_fill() },
        Segment { weight: queue_cap.saturating_sub(queue_used).max(1) as f64, style: dim() },
    ];
    let [_, bar_area, bytes_area] = Layout::horizontal([
        Constraint::Length(QUEUE_LABEL_WIDTH),
        Constraint::Length(queue_bar_width),
        Constraint::Min(0),
    ])
    .areas(queue_area);
    f.render_widget(Line::styled(" ·  queue ", dim()), Rect { x: queue_area.x, y: queue_area.y, width: QUEUE_LABEL_WIDTH, height: 1 });
    f.render_widget(render(queue_bar_width, &queue_segs), bar_area);
    // Queued-file count "(N)" beside the bar (§ display round 6): parens
    // grey, the count in the queue's own magenta.
    let queued_files = progress.queue_used_files.load(Relaxed);
    f.render_widget(
        Line::from(vec![
            Span::styled(" (", dim()),
            Span::styled(format!("{queued_files}"), queue_fill()),
            Span::styled(")", dim()),
            Span::styled(format!("  {}/{}", crate::report::fmt_bytes(queue_used), crate::report::fmt_bytes(queue_cap)), dim()),
        ]),
        bytes_area,
    );
    f.render_widget(
        Line::styled(format!("  ·  {errors} errors"), error_style(errors)),
        err_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn middle_truncation_is_width_correct() {
        assert_eq!(middle_truncate("abcdefghij", 10), "abcdefghij");
        assert_eq!(middle_truncate("abcdefghijk", 10), "abcd…hijk".to_string());
        // Wide chars count as 2 cells; result must fit the budget in CELLS.
        let t = middle_truncate("日本語のとても長いファイル名.jpg", 12);
        assert!(ratatui::text::Line::from(t.clone()).width() <= 12, "{t}");
    }
    #[test]
    fn drive_segments_reflect_work_split() {
        let segs = drive_segments(1000, 300, 200); // total, uploaded, deduped
        let weights: Vec<f64> = segs.iter().map(|s| s.weight).collect();
        assert_eq!(weights, vec![300.0, 200.0, 500.0], "uploaded, deduped, remaining");
    }
    #[test]
    fn brief_burst_registers_even_when_queue_drains_same_frame() {
        let progress = Progress::new(vec![]);
        let mut last = 0u64;
        // The regression scenario: bytes moved this frame, but the queue has
        // ALREADY drained to empty by the time the frame samples. The burst
        // must still feed the EMA and show on the graph, not read as 0.
        progress.queue_used_bytes.store(0, Relaxed);
        progress.queue_used_files.store(0, Relaxed);
        progress.uploaded_bytes.store(100_000_000, Relaxed);
        sample_upload_rate(&progress, 1.0, &mut last);
        assert!(progress.upload_rate.lock().unwrap().rate_bytes_per_sec() > 0.0,
            "a burst that moved bytes feeds the EMA even when the queue is idle at frame time");
        let last_plotted = *progress.upload_history.lock().unwrap().back().unwrap();
        assert!(last_plotted > 0.0, "the burst frame plots a non-zero rate, not 0");
    }
    #[test]
    fn upload_rate_holds_while_queue_is_idle() {
        let progress = Progress::new(vec![]);
        let mut last = 0u64;
        // Prime a real transfer rate with a non-empty queue.
        progress.queue_used_bytes.store(50_000_000, Relaxed);
        progress.queue_used_files.store(1, Relaxed);
        for _ in 0..5 {
            progress.uploaded_bytes.fetch_add(100_000_000, Relaxed);
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let primed_rate = progress.upload_rate.lock().unwrap().rate_bytes_per_sec();
        assert!(primed_rate > 0.0, "priming must establish a positive rate");
        // Go idle: queue drains, no further bytes uploaded.
        progress.queue_used_bytes.store(0, Relaxed);
        progress.queue_used_files.store(0, Relaxed);
        for _ in 0..20 {
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let rate_now = progress.upload_rate.lock().unwrap().rate_bytes_per_sec();
        assert!(
            (rate_now - primed_rate).abs() < 1.0,
            "idle queue must hold the rate, not decay it: {primed_rate} -> {rate_now}"
        );
    }

    #[test]
    fn displayed_rate_is_zero_when_idle_but_held_ema_resumes() {
        let progress = Progress::new(vec![]);
        let mut last = 0u64;
        // Transferring: displayed rate tracks the live EMA (positive).
        progress.queue_used_bytes.store(50_000_000, Relaxed);
        progress.queue_used_files.store(1, Relaxed);
        for _ in 0..5 {
            progress.uploaded_bytes.fetch_add(100_000_000, Relaxed);
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let live = displayed_upload_rate(&progress);
        assert!(live > 0.0, "displayed rate is the live EMA while transferring");
        // Idle: displayed rate reads 0, yet the EMA underneath is still held.
        progress.queue_used_bytes.store(0, Relaxed);
        progress.queue_used_files.store(0, Relaxed);
        assert_eq!(displayed_upload_rate(&progress), 0.0, "idle displays 0 MiB/s");
        assert!(progress.upload_rate.lock().unwrap().rate_bytes_per_sec() > 0.0,
            "EMA is held (not zeroed) so resume is instant");
        // Resume: the held EMA is shown again immediately, no ramp from zero.
        progress.queue_used_bytes.store(50_000_000, Relaxed);
        progress.queue_used_files.store(1, Relaxed);
        assert!((displayed_upload_rate(&progress) - live).abs() < 1.0,
            "resume shows the held rate at once, not a ramp from zero");
    }

    #[test]
    fn sparkline_records_zero_while_idle_and_keeps_scrolling() {
        let progress = Progress::new(vec![]);
        let mut last = 0u64;
        // Prime a real transfer rate, filling several sparkline slots.
        progress.queue_used_bytes.store(50_000_000, Relaxed);
        progress.queue_used_files.store(1, Relaxed);
        for _ in 0..3 {
            progress.uploaded_bytes.fetch_add(100_000_000, Relaxed);
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let filled = progress.upload_history.lock().unwrap().len();
        assert!(filled >= 3, "transfer frames fill sparkline slots");
        // Go idle: further frames must still push slots (keeps scrolling), but
        // the plotted value is 0 — matching the "0 MiB/s" number — even though
        // the EMA underneath is held positive.
        progress.queue_used_bytes.store(0, Relaxed);
        progress.queue_used_files.store(0, Relaxed);
        for _ in 0..3 {
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let history = progress.upload_history.lock().unwrap();
        assert!(history.len() >= filled, "idle frames keep scrolling the graph");
        // The three most recent slots are idle frames → all zero.
        for &v in history.iter().rev().take(3) {
            assert_eq!(v, 0.0, "idle sparkline slots plot 0, matching the display");
        }
        drop(history);
        assert!(progress.upload_rate.lock().unwrap().rate_bytes_per_sec() > 0.0,
            "EMA stays held so the graph climbs back on resume");
    }

    #[test]
    fn upload_rate_decays_on_stall_with_nonempty_queue() {
        let progress = Progress::new(vec![]);
        let mut last = 0u64;
        // Prime a real transfer rate with a non-empty queue.
        progress.queue_used_bytes.store(50_000_000, Relaxed);
        progress.queue_used_files.store(1, Relaxed);
        for _ in 0..5 {
            progress.uploaded_bytes.fetch_add(100_000_000, Relaxed);
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let primed_rate = progress.upload_rate.lock().unwrap().rate_bytes_per_sec();
        assert!(primed_rate > 0.0, "priming must establish a positive rate");
        // Stall: queue stays non-empty, but no bytes move.
        for _ in 0..10 {
            sample_upload_rate(&progress, 1.0, &mut last);
        }
        let rate_now = progress.upload_rate.lock().unwrap().rate_bytes_per_sec();
        assert!(
            rate_now < primed_rate / 2.0,
            "a genuine stall (queue non-empty) must still decay: {primed_rate} -> {rate_now}"
        );
    }

    #[test]
    fn fmt_count_groups_thousands() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(412_381), "412,381");
        assert_eq!(fmt_count(1_004_112), "1,004,112");
        assert_eq!(fmt_count(999), "999");
    }

    #[test]
    fn wrap_to_width_covers_fit_wrap_and_overlong_tokens() {
        assert_eq!(wrap_to_width("short note", 40), vec!["short note"]);
        assert_eq!(wrap_to_width("alpha beta gamma", 10), vec!["alpha beta", "gamma"]);
        // A token wider than the row hard-splits rather than overflowing.
        assert_eq!(wrap_to_width("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        // Exact fits don't spill an empty continuation row.
        assert_eq!(wrap_to_width("ab cd", 5), vec!["ab cd"]);
        assert_eq!(wrap_to_width("", 5), vec![""]);
    }

    mod elapsed_and_eta {
        use super::*;
        #[test]
        fn fmt_eta_shows_placeholder_until_the_rate_has_primed() {
            assert_eq!(fmt_eta(1_000_000, 0.0), "eta --:--");
            assert_eq!(fmt_eta(1_000_000, -5.0), "eta --:--", "a negative rate is never meaningful");
        }
        #[test]
        fn fmt_eta_divides_remaining_work_by_rate() {
            // 3600 units remaining at 1 unit/s == exactly one hour.
            assert_eq!(fmt_eta(3600, 1.0), "eta 1:00:00");
            assert_eq!(fmt_eta(0, 1.0), "eta 0:00:00", "nothing left: zero ETA, not the placeholder");
        }
        #[test]
        fn cumulative_rate_stays_zero_through_warmup_and_zero_work() {
            assert_eq!(cumulative_work_rate(1_000_000, 5.0), 0.0, "first ~10 s: not yet meaningful");
            assert_eq!(cumulative_work_rate(0, 100.0), 0.0, "no work done: no quotient");
            assert_eq!(cumulative_work_rate(1_000, 100.0), 10.0);
        }
        #[test]
        fn brief_rate_spike_barely_moves_a_cumulative_eta() {
            // 10 kW/s steady for 100 s, then a 1-second burst worth 50 s of
            // work: an EMA-based rate would swing ~50x; the cumulative rate
            // (and so the ETA) moves by well under a factor of two.
            let before = cumulative_work_rate(1_000_000, 100.0);
            let after = cumulative_work_rate(1_000_000 + 500_000, 101.0);
            assert!(after / before < 1.6, "cumulative rate jumped {before} → {after}");
            let eta_before = fmt_eta(100_000_000, before);
            let eta_after = fmt_eta(100_000_000, after);
            assert_eq!(eta_before, "eta 2:46:40");
            assert_eq!(eta_after, "eta 1:52:13", "shrinks proportionally, never by the burst's 50x");
        }
    }

    mod right_column_reservation {
        use super::*;
        #[test]
        fn max_fmt_bytes_width_covers_unit_boundary_blowups() {
            assert_eq!(max_fmt_bytes_width(0), "0 B".len());
            assert_eq!(max_fmt_bytes_width(999), "999 B".len());
            assert_eq!(max_fmt_bytes_width(1_024), "1.0 KiB".len());
            // A 1.3 TB total renders narrower itself ("1.2 TiB"), but a done
            // value just under a lower tier's boundary reaches "1024.0 GiB"
            // — 10 cells.
            assert_eq!(max_fmt_bytes_width(1_300_000_000_000), "1024.0 GiB".len());
            assert_eq!(max_fmt_bytes_width(5_000_000), "1024.0 KiB".len());
        }
        #[test]
        fn no_value_below_total_formats_wider_than_the_reserved_width() {
            let totals = [999u64, 1_000, 5_000_000, 999_999_999, 1_300_000_000_000];
            let probes = [0u64, 1, 999, 1_000, 999_999, 1_000_000, 999_999_999,
                1_000_000_000, 999_999_999_999, 1_000_000_000_000, 1_300_000_000_000];
            for total in totals {
                let reserved = max_fmt_bytes_width(total);
                for v in probes.into_iter().filter(|&v| v <= total) {
                    let s = crate::report::fmt_bytes(v);
                    assert!(s.len() <= reserved, "fmt_bytes({v}) = {s:?} overflows {reserved} (total {total})");
                }
            }
        }
        #[test]
        fn drive_right_width_reserves_the_wider_of_byte_and_file_counters() {
            // 1.3 TB / 10k files: bytes dominate — 8 prefix + 10 done + "/" + 7.
            assert_eq!(drive_right_width(1_300_000_000_000, 10_000), 8 + 10 + 1 + 7);
            // Tiny bytes but a million files: the file counter dominates.
            assert_eq!(drive_right_width(999, 1_000_000), 8 + 2 * "1,000,000".len() + 1);
        }
    }

    mod media_glyph_selection {
        use super::*;
        use crate::scan::MediaKind;
        #[test]
        fn rotational_and_unknown_get_the_glyph_flash_gets_nothing() {
            assert_eq!(media_glyph(MediaKind::Rotational), "⦾");
            assert_eq!(media_glyph(MediaKind::Unknown), "⦾");
            assert_eq!(media_glyph(MediaKind::Flash), "");
        }
        #[test]
        fn glyph_cells_are_one_when_present_zero_for_flash() {
            assert_eq!(media_glyph_cells(MediaKind::Rotational), 1);
            assert_eq!(media_glyph_cells(MediaKind::Unknown), 1);
            assert_eq!(media_glyph_cells(MediaKind::Flash), 0);
        }
    }

    mod label_gutter {
        use super::*;
        use crate::scan::{MediaKind, ScanProgress};
        use std::sync::Arc;
        fn drive(label: &str, media: MediaKind) -> Arc<crate::progress::DriveProgress> {
            let d = crate::progress::DriveProgress::new(label, Arc::new(ScanProgress::default()));
            d.set_media(media);
            d
        }
        #[test]
        fn short_names_floor_at_the_minimum() {
            // "docs" (4) + rotational glyph (1) = 5, +2 gap = 7 → floored to MIN.
            let drives = vec![drive("docs", MediaKind::Rotational)];
            assert_eq!(label_gutter_width(&drives), MIN_LABEL_WIDTH);
        }
        #[test]
        fn width_grows_to_the_longest_name_plus_glyph() {
            // "WD Passport" (11) + rotational glyph (1) = 12, +2 gap = 14 — the
            // long-name case that used to overflow the fixed 12-cell gutter.
            let drives = vec![
                drive("photos", MediaKind::Flash),
                drive("WD Passport", MediaKind::Rotational),
            ];
            assert_eq!(label_gutter_width(&drives), 11 + 1 + 2);
        }
        #[test]
        fn flash_name_reserves_no_glyph_cell() {
            // A flash drive with the same-length name needs one less cell than a
            // rotational one (no glyph): "KINGSTON" (8) + 0 + 2 gap = 10 → MIN.
            let drives = vec![drive("KINGSTON", MediaKind::Flash)];
            assert_eq!(label_gutter_width(&drives), MIN_LABEL_WIDTH);
            // Same name on rotational media adds the glyph cell: 8 + 1 + 2 = 11 → still MIN.
            let rot = vec![drive("KINGSTON", MediaKind::Rotational)];
            assert_eq!(label_gutter_width(&rot), MIN_LABEL_WIDTH);
            // A longer rotational name clears the floor and the glyph counts:
            let long = vec![drive("My External Disk", MediaKind::Rotational)];
            assert_eq!(label_gutter_width(&long), "My External Disk".len() + 1 + 2);
        }
    }

    mod no_color_gating {
        use super::*;
        use std::ffi::OsStr;
        #[test]
        fn tty_and_unset_wants_dashboard() {
            assert!(wants_dashboard(true, None));
        }
        #[test]
        fn tty_and_nonempty_no_color_disables_dashboard() {
            assert!(!wants_dashboard(true, Some(OsStr::new("1"))));
        }
        #[test]
        fn tty_and_empty_no_color_still_wants_dashboard() {
            assert!(wants_dashboard(true, Some(OsStr::new(""))));
        }
        #[test]
        fn no_tty_never_wants_dashboard() {
            assert!(!wants_dashboard(false, None));
        }
    }

    mod dashboard_fallback {
        use super::*;
        /// Under the test harness, stdout is captured (not a real terminal), so
        /// crossterm's cursor-position query never gets a reply — the same
        /// failure mode a restrictive/emulated pty hits. `init_inline_terminal`
        /// must report this as an `Err`, not panic, so `run_dashboard` can fall
        /// back to log lines instead of aborting an otherwise-successful backup.
        #[test]
        fn terminal_init_failure_is_a_recoverable_error() {
            assert!(init_inline_terminal(1).is_err());
        }
        #[tokio::test]
        async fn run_dashboard_falls_back_without_panicking_when_init_fails() {
            let progress = Arc::new(Progress::new(vec![]));
            let (tx, rx) = tokio::sync::watch::channel(false);
            let handle = run_dashboard(progress, "dest".to_string(), rx);
            let _ = tx.send(true); // immediate shutdown: the log-line loop exits on its first select
            handle.await.expect("run_dashboard task must not panic when terminal init fails");
        }
    }

    mod stall_degradation {
        use super::*;
        #[test]
        fn stall_is_degraded_requires_all_three_conditions() {
            assert!(stall_is_degraded(6.0, false, true), "past threshold, unfinished, post-scan");
            assert!(!stall_is_degraded(4.0, false, true), "under threshold");
            assert!(!stall_is_degraded(6.0, true, true), "finished drive");
            assert!(!stall_is_degraded(6.0, false, false), "still scanning");
        }
        #[test]
        fn sample_frame_feeds_the_delta_into_the_ema() {
            // A continuous run of equal chunk deltas converges the EMA to the
            // steady per-second rate, exactly like the reader's old per-file
            // sampling did — just fed in smaller, frame-granular pieces now.
            let mut tracker = StallTracker::new();
            let read_rate = Mutex::new(RateEma::new(3.0));
            let mut bytes_read = 0u64;
            let mut rate = 0.0;
            for _ in 0..200 {
                bytes_read += 5_000_000; // 5 MB every 0.1 s == 50 MB/s
                (_, rate) = tracker.sample_frame(&read_rate, 0.1, bytes_read);
            }
            assert!((rate - 50e6).abs() / 50e6 < 0.01, "{rate}");
        }
        #[test]
        fn sample_frame_reports_zero_quiet_secs_while_bytes_advance() {
            let mut tracker = StallTracker::new();
            let read_rate = Mutex::new(RateEma::new(3.0));
            tracker.sample_frame(&read_rate, 0.1, 1_000_000);
            let (quiet_secs, _) = tracker.sample_frame(&read_rate, 0.1, 2_000_000);
            assert!(quiet_secs < 0.05, "bytes just advanced, so quiet time must be ~0: {quiet_secs}");
        }
        #[test]
        fn sample_frame_feeds_zero_delta_and_grows_quiet_secs_on_a_stall() {
            let mut tracker = StallTracker::new();
            let read_rate = Mutex::new(RateEma::new(3.0));
            let (_, before) = tracker.sample_frame(&read_rate, 0.1, 1_000_000); // establishes a non-zero rate
            std::thread::sleep(Duration::from_millis(20));
            let (quiet_secs, after) = tracker.sample_frame(&read_rate, 0.1, 1_000_000); // no new bytes
            assert!(quiet_secs >= 0.02, "quiet time must grow once bytes stop advancing: {quiet_secs}");
            assert!(after < before, "a zero-byte frame must pull the EMA down, not hold it steady");
        }
    }
}
