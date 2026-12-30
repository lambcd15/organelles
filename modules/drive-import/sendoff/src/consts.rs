//! Every tunable in one place. Names carry units; change values here only.

/// Files at or below this size are read whole into memory (§8).
pub const SMALL_FILE_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
/// Global cap on bytes buffered/in-flight between readers and sync (§8).
pub const BUFFER_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// Streaming read/hash chunk size for the reader's own pass over large files
/// (§8) — not the upload chunk size, see `UPLOAD_CHUNK_BYTES` for that.
pub const CHUNK_BYTES: usize = 64 * 1024;
/// Read/hash granularity for `upload_and_verify`'s streaming pass (§9): each
/// chunk this size is read and hashed in order, then sub-sliced into
/// `preferred_request_bytes()`-sized wire requests (see below) — this is
/// purely how much of the source file is held in memory and fed to the
/// hasher per iteration, not the size of any one write request.
pub const UPLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// SFTP wire-request size (§9 round 4 diagnosis): one slice this size is one
/// `SSH_FXP_WRITE` request. `openssh-sftp-client`'s `File::write_all`
/// (`src/file/mod.rs:575-582`) fragments any larger buffer into a SERIAL
/// loop of requests capped at the server-negotiated write length, so the
/// unit of concurrency has to be the wire request, sliced by us and
/// pipelined `UPLOAD_INFLIGHT_REQUESTS` at a time. The value matches the
/// negotiated cap exactly: OpenSSH ≥ 8.5 advertises `limits@openssh.com`
/// max-write-length = 261120 (`SFTP_MAX_MSG_LENGTH - 1024`,
/// `sftp-server.c:1531-1535`), which the crate adopts verbatim
/// (`openssh-sftp-client-0.15.7/src/sftp.rs:228-297`; its 20 KiB
/// `OPENSSH_PORTABLE_DEFAULT_UPLOAD_BUFLEN` fallback applies only when the
/// extension is absent — the round-2/3 reading of it as a universal cap was
/// wrong, and 16 KiB requests left a ~16x per-request CPU overhead on the
/// table, the crate's per-request locking being the measured ~100 MB/s
/// zero-latency ceiling). Against a rarer server negotiating below this, the
/// crate re-fragments each slice serially within its slot — degraded but
/// correct, and the 64 slots still overlap.
pub const UPLOAD_WIRE_REQUEST_BYTES: usize = 261_120;
/// Wire requests kept concurrently in flight per file during
/// `upload_and_verify` (§9 round 2): OpenSSH's own sftp client keeps ~64
/// requests outstanding, which is the structure behind its ~100 MB/s
/// throughput on the same link. `openssh_sftp_client::File` is cheaply
/// `Clone` (`src/file/mod.rs:199-209`, shares the one multiplexed
/// `OwnedHandle`/connection) and each clone tracks its own `seek` offset
/// purely as local state (`src/file/mod.rs:755-760`, never a wire request),
/// so independently-cloned handles can `seek`+`write_at` disjoint ranges
/// concurrently with no cross-clone interference; `close()` is a refcounted
/// no-op on every clone but the last (`src/handle.rs:88-100`), so recycling
/// clones through repeated close/open per request is unnecessary — a pool of
/// clones opened once and reused for the whole file is both simpler and
/// cheaper. `UPLOAD_INFLIGHT_REQUESTS * UPLOAD_WIRE_REQUEST_BYTES` ≈ 16 MiB
/// outstanding per streaming file — far above the link's bandwidth-delay
/// product at any LAN-ish latency, so the window never drains between acks.
pub const UPLOAD_INFLIGHT_REQUESTS: usize = 64;
/// Commit group bounds: renames + one DB transaction per group (§9).
pub const GROUP_MAX_FILES: usize = 64;
pub const GROUP_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Bound on concurrently in-flight blob writes / dup symlinks between group
/// commits (§9 concurrent dispatch): round trips overlap on the multiplexed
/// session instead of serialising one file at a time.
pub const SYNC_INFLIGHT_FILES: usize = 16;
/// Bound on concurrently in-flight group-commit storage ops (part renames +
/// symlinks, §9 round 4). These are single-request ops holding no remote
/// handle, so the cap can sit well above `SYNC_INFLIGHT_FILES` without
/// contributing to server handle pressure.
pub const COMMIT_INFLIGHT_OPS: usize = 64;
/// DB-sync triggers (§10).
pub const SYNC_PENDING_ROWS: u64 = 5_000;
pub const SYNC_MAX_STALENESS_SECS: u64 = 300;
pub const SYNC_MIN_INTERVAL_SECS: u64 = 60;
/// Work-weight model: per-file fixed cost in byte-equivalents (§ display).
pub const FILE_FIXED_COST_BYTES: u64 = 256 * 1024;
/// Rate smoothing time constant (§ display).
pub const RATE_TAU_SECS: f64 = 3.0;
/// Quiet time before an unfinished, post-scan drive's ↓ rate renders yellow
/// as "degraded" (§ display: "yellow for degraded (retries, a stalling
/// rate)").
pub const DISPLAY_STALL_YELLOW_SECS: u64 = 5;
/// Cap on the bottom row's queue bar width (§ display): an unbounded bar
/// crowds out the `used/cap` byte figure beside it on wide terminals, so the
/// bar renders at `min(available, this)` cells and lets the surplus width
/// flow to the byte figure instead.
pub const QUEUE_BAR_MAX_CELLS: u16 = 32;
/// Advisory lock heartbeat / staleness (§12).
pub const LOCK_HEARTBEAT_SECS: u64 = 30;
pub const LOCK_STALE_SECS: u64 = 300;
/// Delay between claiming the lock and reading it back to detect a race
/// loser (§12); must exceed the stat-to-write latency of a concurrent racer.
pub const LOCK_CLAIM_SETTLE_MS: u64 = 100;
/// SQLite page size; page_diff granularity (§6, §10).
pub const DB_PAGE_BYTES: usize = 4096;
/// Catalogue auto-compaction thresholds (§6 round 7): VACUUM at open only
/// when free pages exceed BOTH this fraction of the file and the absolute
/// byte floor — a whole-file rewrite must stay rare and worthwhile.
pub const DB_COMPACT_MIN_FREE_FRACTION: f64 = 0.2;
pub const DB_COMPACT_MIN_FREE_BYTES: u64 = 8 * 1024 * 1024;

/// Adaptive readahead window bounds (§8): AIMD between these on a
/// `preadv2(RWF_NOWAIT)` cache-probe signal, capped by file count on
/// tiny-file forests.
pub const READAHEAD_WINDOW_MIN_BYTES: u64 = 8 * 1024 * 1024;
pub const READAHEAD_WINDOW_MAX_BYTES: u64 = 128 * 1024 * 1024;
pub const READAHEAD_WINDOW_MAX_FILES: usize = 64;
/// Consecutive cache hits before the window decays multiplicatively (§8).
pub const READAHEAD_HIT_STREAK_SHRINK: u32 = 32;

/// Required so `BUFFER_BUDGET_BYTES` fits `Semaphore::acquire_many`'s `u32` permit count.
const _: () = assert!(BUFFER_BUDGET_BYTES <= u32::MAX as u64);
/// Whole-file reads must fit inside the byte budget (§8 queue accounting).
const _: () = assert!(SMALL_FILE_THRESHOLD_BYTES <= BUFFER_BUDGET_BYTES);
