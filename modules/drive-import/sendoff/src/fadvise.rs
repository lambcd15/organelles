//! Page-cache hints (§1, §8, §9): `posix_fadvise` wrappers shared by the
//! reader (readahead window) and content-sync (post-upload eviction). No-ops
//! on non-Linux targets — the spec treats these purely as an optimisation.

use std::path::Path;

#[cfg(target_os = "linux")]
fn fadvise(path: &Path, advice: libc::c_int) {
    if let Ok(f) = std::fs::File::open(path) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, advice);
        }
    }
}
#[cfg(target_os = "linux")]
pub fn fadvise_willneed(p: &Path) {
    fadvise(p, libc::POSIX_FADV_WILLNEED)
}
#[cfg(target_os = "linux")]
pub fn fadvise_dontneed(p: &Path) {
    fadvise(p, libc::POSIX_FADV_DONTNEED)
}
#[cfg(target_os = "linux")]
pub fn fadvise_sequential(p: &Path) {
    fadvise(p, libc::POSIX_FADV_SEQUENTIAL)
}

#[cfg(not(target_os = "linux"))]
pub fn fadvise_willneed(_p: &Path) {}
#[cfg(not(target_os = "linux"))]
pub fn fadvise_dontneed(_p: &Path) {}
#[cfg(not(target_os = "linux"))]
pub fn fadvise_sequential(_p: &Path) {}
