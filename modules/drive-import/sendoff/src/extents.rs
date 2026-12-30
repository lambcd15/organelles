//! Physical-order sort keys with graceful degradation (§7):
//! FIEMAP → FIBMAP (CAP_SYS_RAWIO) → inode → walk order.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderStrategy { Fiemap, Fibmap, Inode, Walk }

impl OrderStrategy {
    pub fn as_str(self) -> &'static str {
        match self { Self::Fiemap => "fiemap", Self::Fibmap => "fibmap", Self::Inode => "inode", Self::Walk => "walk" }
    }
}

/// Probe once per drive with a few sample files; commit to one strategy (§7 —
/// mixed sort keys don't compare meaningfully).
pub fn probe_strategy(sample_files: &[PathBuf]) -> OrderStrategy {
    #[cfg(target_os = "linux")]
    {
        if sample_files.iter().any(|p| fiemap_first_offset(p).is_some()) { return OrderStrategy::Fiemap; }
        if sample_files.iter().any(|p| fibmap_block0(p).is_some()) { return OrderStrategy::Fibmap; }
        if !sample_files.is_empty() { return OrderStrategy::Inode; }
    }
    let _ = sample_files;
    OrderStrategy::Walk
}

/// Sort key for one file. A failed/zero probe falls back down the chain for
/// that file alone (sparse and inline files return "no key").
pub fn sort_key(strategy: OrderStrategy, path: &Path, ino: u64, walk_idx: u64) -> u64 {
    #[cfg(target_os = "linux")]
    {
        match strategy {
            OrderStrategy::Fiemap => return fiemap_first_offset(path).unwrap_or(ino),
            OrderStrategy::Fibmap => return fibmap_block0(path).unwrap_or(ino),
            OrderStrategy::Inode => return ino,
            OrderStrategy::Walk => return walk_idx,
        }
    }
    #[allow(unreachable_code)]
    { let _ = (path, ino); walk_idx }
}

#[cfg(target_os = "linux")]
fn fiemap_first_offset(path: &Path) -> Option<u64> {
    use std::os::fd::AsRawFd;
    // struct fiemap with room for one extent (fm_extent_count = 1).
    #[repr(C)]
    struct FiemapExtent { fe_logical: u64, fe_physical: u64, fe_length: u64,
        fe_reserved64: [u64; 2], fe_flags: u32, fe_reserved: [u32; 3] }
    #[repr(C)]
    struct Fiemap { fm_start: u64, fm_length: u64, fm_flags: u32, fm_mapped_extents: u32,
        fm_extent_count: u32, fm_reserved: u32, fm_extents: [FiemapExtent; 1] }
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020660B;
    let file = std::fs::File::open(path).ok()?;
    // Sort keys are a heuristic: unsynced (possibly stale) extent data at worst
    // mildly perturbs read order, whereas forcing a per-file sync taxes the
    // entire scan phase.
    let mut arg = Fiemap {
        fm_start: 0, fm_length: u64::MAX, fm_flags: 0,
        fm_mapped_extents: 0, fm_extent_count: 1, fm_reserved: 0,
        fm_extents: [unsafe { std::mem::zeroed() }],
    };
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &mut arg) };
    if rc != 0 || arg.fm_mapped_extents == 0 { return None; }
    let phys = arg.fm_extents[0].fe_physical;
    if phys == 0 { None } else { Some(phys) }
}

#[cfg(target_os = "linux")]
fn fibmap_block0(path: &Path) -> Option<u64> {
    use std::os::fd::AsRawFd;
    const FIBMAP: libc::c_ulong = 1; // <linux/fs.h>
    let file = std::fs::File::open(path).ok()?;
    let mut block: libc::c_int = 0; // query block 0 only (§7)
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FIBMAP, &mut block) };
    if rc != 0 || block <= 0 { None } else { Some(block as u64) }
}
