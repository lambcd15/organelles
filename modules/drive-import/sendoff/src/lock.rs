//! Cooperative advisory lock with heartbeat (§12). Exclusive-create semantics
//! are approximated with stat-then-write-then-settle-then-read: two racers can
//! only both survive the initial stat if both write within one stat-to-write
//! latency of each other, which is far shorter than the settle delay, so by
//! the time either reads back, the file holds exactly one final claim and
//! only one token matches. The lock is still advisory by design (spec §12):
//! a claimant stalled longer than the settle window between its own write
//! and read could still be fooled into believing it lost (or won).

use crate::consts::{LOCK_CLAIM_SETTLE_MS, LOCK_HEARTBEAT_SECS, LOCK_STALE_SECS};
use crate::error::{Error, Result};
use crate::storage::Storage;
use std::path::Path;
use std::sync::Arc;

const LOCK_PATH_STR: &str = "files.sqlite.lock";
fn lock_path() -> &'static Path { Path::new(LOCK_PATH_STR) }

pub struct StorageLock {
    storage: Arc<dyn Storage>,
    heartbeat: tokio::task::JoinHandle<()>,
}

/// Result of a successful `acquire` (§11 step 6, §12): the held lock, plus
/// whether a lock file already existed at entry — proof the previous run
/// never reached its own clean release, regardless of whether that prior
/// lock turned out fresh (impossible to reach here) or was broken as stale
/// or dead-same-host. Startup uses this to decide whether the unconfirmed
/// tail needs verifying before its rows are trusted.
pub struct Acquired { pub lock: StorageLock, pub previous_crash: bool }

pub async fn acquire(
    storage: Arc<dyn Storage>,
    target_desc: &str,
    force: bool,
) -> Result<Acquired> {
    let existing_lock = storage.stat(lock_path()).await?;
    let previous_crash = existing_lock.is_some();
    // Inspect any existing lock: fresh → abort; stale → break only with force.
    if let Some(attrs) = existing_lock {
        // Compares the target's (possibly remote) mtime against this
        // machine's clock: clock skew between the two can shift the
        // measured age in either direction. Advisory by design (§12) — the
        // failure floor without this lock is bounded (lost DB rows, never
        // corrupt blobs), so a skew-induced misjudgement here is tolerable.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let age_secs = now.saturating_sub(attrs.mtime_secs);
        let holder = match storage.read(lock_path()).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_string(),
            Err(_) => "<unreadable>".to_string(),
        };
        // A same-host holder whose pid is no longer alive cannot possibly be
        // heartbeating: the "live holder" the mtime-freshness check protects
        // against does not exist, so this lock is broken regardless of mtime
        // and without needing --force (Finding 6) — otherwise a crashed
        // same-host run blocks every retry for the full LOCK_STALE_SECS
        // window even though nothing is holding it. Fresh locks from other
        // hosts, or from a still-live pid, are unchanged by this check.
        if is_dead_same_host_holder(&holder) {
            storage.remove(lock_path()).await?;
        } else {
            let is_stale = age_secs > LOCK_STALE_SECS;
            if !is_stale || !force {
                return Err(Error::Locked {
                    target: target_desc.to_string(),
                    holder,
                    age_secs,
                });
            }
            storage.remove(lock_path()).await?;
        }
    }
    // Claim via unique-temp-write + atomic rename onto the lock path (no torn
    // contents), then settle and read back once: two racers can only land
    // here within one stat-to-write latency of each other (see module doc),
    // so after the settle delay exactly one token matches.
    let token = claim_token();
    let hostname = hostname();
    let claim = format!("{hostname} {} {token:016x}", std::process::id());
    let temp_path = Path::new(&format!("{LOCK_PATH_STR}.{token:016x}")).to_path_buf();
    storage.write_file(&temp_path, claim.as_bytes()).await?;
    if let Err(rename_err) = storage.posix_rename(&temp_path, lock_path()).await {
        // Best-effort cleanup: don't orphan the temp claim on the target.
        let _ = storage.remove(&temp_path).await;
        return Err(rename_err);
    }
    tokio::time::sleep(std::time::Duration::from_millis(LOCK_CLAIM_SETTLE_MS)).await;
    let read_back = storage.read(lock_path()).await?;
    if read_back != claim.as_bytes() {
        return Err(Error::Locked {
            target: target_desc.to_string(),
            holder: String::from_utf8_lossy(&read_back).trim().to_string(),
            age_secs: 0,
        });
    }
    // Heartbeat: touch mtime every LOCK_HEARTBEAT_SECS until released (§12).
    let hb_storage = storage.clone();
    let heartbeat = tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(std::time::Duration::from_secs(LOCK_HEARTBEAT_SECS));
        loop {
            tick.tick().await;
            let _ = hb_storage.set_mtime_now(lock_path()).await; // transient failures self-heal next tick
        }
    });
    Ok(Acquired { lock: StorageLock { storage, heartbeat }, previous_crash })
}

impl StorageLock {
    pub async fn release(self) -> Result<()> {
        self.heartbeat.abort(); // Drop also aborts; abort() is idempotent.
        self.storage.remove(lock_path()).await
    }
}

impl Drop for StorageLock {
    fn drop(&mut self) {
        self.heartbeat.abort(); // guards against a dropped-without-release handle (Finding 1)
    }
}

/// 8 random bytes from the OS CSPRNG, falling back to pid^nanos only if
/// `getrandom` itself errors (e.g. an unsupported kernel).
fn claim_token() -> u64 {
    let mut buf = [0u8; 8];
    let rc = unsafe { libc::getrandom(buf.as_mut_ptr() as *mut _, buf.len(), 0) };
    if rc as usize == buf.len() {
        return u64::from_ne_bytes(buf);
    }
    std::process::id() as u64
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos() as u64
}

/// True iff `holder` (the lock file's `"{hostname} {pid} {token}"` contents)
/// names this host and a pid that no longer exists (Finding 6): `kill(pid, 0)`
/// sends no signal but still reports whether the process exists, failing
/// with ESRCH exactly when it doesn't.
fn is_dead_same_host_holder(holder: &str) -> bool {
    let mut fields = holder.split_whitespace();
    let Some(holder_host) = fields.next() else { return false };
    let Some(pid) = fields.next().and_then(|p| p.parse::<libc::pid_t>().ok()) else { return false };
    if holder_host != hostname() { return false; }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut _, buf.len()) };
    if rc != 0 {
        return "unknown-host".to_string();
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..nul]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{local::LocalStorage, Storage};
    use std::sync::Arc;

    fn store(dir: &std::path::Path) -> Arc<dyn Storage> {
        Arc::new(LocalStorage::new(dir))
    }

    #[tokio::test]
    async fn acquire_release_reacquire() {
        let dir = tempfile::tempdir().unwrap();
        let acquired = acquire(store(dir.path()), "test", false).await.unwrap();
        assert!(!acquired.previous_crash, "no lock file existed before this acquire");
        // Second acquire fails: fresh heartbeat, and --force must NOT override a live lock (§12).
        assert!(matches!(
            acquire(store(dir.path()), "test", false).await,
            Err(crate::error::Error::Locked { .. })
        ));
        assert!(matches!(
            acquire(store(dir.path()), "test", true).await,
            Err(crate::error::Error::Locked { .. })
        ));
        acquired.lock.release().await.unwrap();
        let reacquired = acquire(store(dir.path()), "test", false).await.unwrap();
        assert!(!reacquired.previous_crash, "a clean release leaves no lock file behind");
        reacquired.lock.release().await.unwrap();
    }

    #[tokio::test]
    async fn stale_lock_breaks_only_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        s.write_file(Path::new("files.sqlite.lock"), b"otherhost 1 deadbeef")
            .await
            .unwrap();
        // Backdate the lock file mtime beyond the staleness window.
        let full = dir.path().join("files.sqlite.lock");
        let old = filetime_from_secs_ago(crate::consts::LOCK_STALE_SECS + 60);
        set_file_mtime_for_test(&full, old);
        assert!(
            matches!(
                acquire(s.clone(), "test", false).await,
                Err(crate::error::Error::Locked { .. })
            ),
            "stale + no force → abort (non-tty default)"
        );
        let acquired = acquire(s, "test", true).await.unwrap();
        assert!(acquired.previous_crash, "a stale lock file existed at entry");
        acquired.lock.release().await.unwrap();
    }

    #[tokio::test]
    async fn dead_same_host_lock_breaks_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        // Our hostname, a pid that (almost certainly) doesn't exist, fresh mtime:
        // the mtime-freshness check alone would call this a live lock, but the
        // holder cannot possibly be heartbeating (Finding 6).
        let claim = format!("{} 999999999 deadbeef", hostname());
        s.write_file(Path::new("files.sqlite.lock"), claim.as_bytes()).await.unwrap();
        let acquired = acquire(s, "test", false).await.unwrap();
        assert!(acquired.previous_crash, "a dead-same-host lock file existed at entry");
        acquired.lock.release().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_acquire_has_exactly_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (store(dir.path()), store(dir.path()));
        let (r1, r2) = tokio::join!(acquire(a, "test", false), acquire(b, "test", false));
        let winners: Vec<_> = [r1, r2].into_iter().filter(|r| r.is_ok()).collect();
        assert_eq!(winners.len(), 1, "exactly one racer must win the claim");
        winners.into_iter().next().unwrap().unwrap().lock.release().await.unwrap();
    }

    // Test helpers: set mtime via utimensat.
    fn filetime_from_secs_ago(secs: u64) -> libc::timespec {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        libc::timespec {
            tv_sec: (now.as_secs() - secs) as i64,
            tv_nsec: 0,
        }
    }

    fn set_file_mtime_for_test(path: &std::path::Path, ts: libc::timespec) {
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let times = [ts, ts];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) },
            0
        );
    }
}
