//! Manual argument parsing (§2): interleaved -n flags fit clap poorly.

use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub enum Dest { Local(PathBuf), Remote { user: Option<String>, host: String, path: String } }
#[derive(Debug, PartialEq)]
pub struct SourceSpec { pub path: PathBuf, pub name: Option<String> }
#[derive(Debug)]
pub struct Cli { pub dest: Dest, pub sources: Vec<SourceSpec>, pub delete: bool, pub force: bool, pub status: bool }

pub const USAGE: &str = "usage: sendoff [-d|--delete] [--force] <dest> <src> [-n <name>]...\n       sendoff --status <dest>";

pub fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut delete = false;
    let mut force = false;
    let mut status = false;
    let mut dest: Option<Dest> = None;
    let mut sources: Vec<SourceSpec> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-d" | "--delete" => delete = true,
            "--force" => force = true,
            "--status" => status = true,
            "-n" | "--name" => {
                let name = iter.next().ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))?;
                if name.starts_with('-') { return Err(format!("{arg} needs a name value, got a flag: {name}\n{USAGE}")); }
                let last = sources.last_mut().ok_or_else(|| format!("{arg} must follow a source path\n{USAGE}"))?;
                last.name = Some(name.clone());
            }
            other if other.starts_with('-') => return Err(format!("unknown flag {other}\n{USAGE}")),
            positional => {
                if dest.is_none() { dest = Some(parse_dest(positional)); }
                else { sources.push(SourceSpec { path: positional.into(), name: None }); }
            }
        }
    }
    let dest = dest.ok_or_else(|| format!("missing destination\n{USAGE}"))?;
    if status && !sources.is_empty() { return Err(format!("--status takes only a destination\n{USAGE}")); }
    if !status && sources.is_empty() { return Err(format!("missing source paths\n{USAGE}")); }
    // --status is read-only: -d/--delete and --force imply mutating a run
    // that --status never performs (Finding 12).
    if status && (delete || force) {
        return Err(format!("--status is read-only and cannot be combined with -d/--delete or --force\n{USAGE}"));
    }
    Ok(Cli { dest, sources, delete, force, status })
}

/// rsync convention: a colon before any '/' means remote (§2).
fn parse_dest(s: &str) -> Dest {
    match s.split_once(':') {
        Some((head, path)) if !head.contains('/') => {
            let (user, host) = match head.split_once('@') {
                Some((u, h)) => (Some(u.to_string()), h.to_string()),
                None => (None, head.to_string()),
            };
            Dest::Remote { user, host, path: path.to_string() }
        }
        _ => Dest::Local(PathBuf::from(s)),
    }
}

/// Auto label (§2): device name when the source is its own filesystem, else dir name.
pub fn derive_name(src: &Path) -> String {
    let dir_name = || src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let (Ok(src_meta), Ok(root_meta)) = (std::fs::metadata(src), std::fs::metadata("/")) else { return dir_name() };
    use std::os::unix::fs::MetadataExt;
    if src_meta.dev() == root_meta.dev() { return dir_name(); }
    // Different filesystem: resolve the block device basename via /proc/self/mountinfo.
    device_basename_for(src).unwrap_or_else(dir_name)
}

/// Extract the mount source for the longest mount-point prefix of `target`.
///
/// Parses `/proc/self/mountinfo` lines directly rather than via `MetadataExt::dev()`,
/// since the optional-fields section (before the literal `-` separator) is
/// variable-length: indexing a fixed field position picks up the wrong column
/// whenever a line has zero, one, or more than one optional field.
fn mount_source_from(mountinfo: &str, target: &Path) -> Option<(String, String)> {
    let mut best: Option<(usize, String, String)> = None;
    for line in mountinfo.lines() {
        let mut fields = line.split(' ');
        let Some(mount_point) = fields.by_ref().nth(4) else { continue };
        let mount_point = unescape_mountinfo(mount_point);
        // After the literal "-" separator: [fstype, source, super-options...].
        let mut after = fields.skip_while(|&f| f != "-").skip(1);
        let Some(fs_type) = after.next() else { continue };
        let Some(source) = after.next() else { continue };
        if target.starts_with(&mount_point) {
            let len = mount_point.as_os_str().len();
            if best.as_ref().is_none_or(|(l, _, _)| len > *l) {
                best = Some((len, source.to_string(), fs_type.to_string()));
            }
        }
    }
    best.map(|(_, source, fs_type)| (source, fs_type))
}

/// Undo mountinfo's octal escaping of space, tab, newline, and backslash.
fn unescape_mountinfo(field: &str) -> PathBuf {
    let mut result = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' { result.push(c); continue; }
        let escape: String = chars.by_ref().take(3).collect();
        match escape.as_str() {
            "040" => result.push(' '),
            "011" => result.push('\t'),
            "012" => result.push('\n'),
            "134" => result.push('\\'),
            _ => { result.push('\\'); result.push_str(&escape); }
        }
    }
    PathBuf::from(result)
}

/// Resolve `src`'s mount source device (e.g. "/dev/sda1", "tmpfs") via mountinfo.
fn resolve_mount_source(src: &Path) -> Option<String> {
    let target = src.canonicalize().ok()?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    mount_source_from(&mounts, &target).map(|(source, _fs_type)| source)
}

fn device_basename_for(src: &Path) -> Option<String> {
    resolve_mount_source(src)?.strip_prefix("/dev/").map(String::from)
}

/// Filesystem UUID for drive identity (§2): match the device under /dev/disk/by-uuid.
///
/// Resolves the mount source via mountinfo rather than comparing `st_dev`/`rdev`:
/// btrfs, tmpfs, overlay, and other non-mount_bdev filesystems use anonymous
/// device numbers (major 0), so an `rdev` comparison against `by-uuid` entries
/// never matches on those filesystems.
pub fn filesystem_uuid(src: &Path) -> Option<String> {
    let source = resolve_mount_source(src)?;
    if !source.starts_with("/dev/") { return None; }
    let source_canonical = std::fs::canonicalize(&source).ok()?;
    for entry in std::fs::read_dir("/dev/disk/by-uuid").ok()? {
        let Ok(entry) = entry else { continue };
        let Ok(entry_canonical) = std::fs::canonicalize(entry.path()) else { continue };
        if entry_canonical == source_canonical {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

/// A source filesystem's recorded geometry (§2): its type and total size.
/// Either field is `None` when the probe cannot resolve it — never fatal to
/// registration.
pub struct DriveGeometry { pub fs_type: Option<String>, pub total_bytes: Option<i64> }

/// Probe a source path's filesystem type (via mountinfo) and total size (via
/// statvfs). Both are best-effort: a probe failure yields `None`, not an error.
pub fn filesystem_info(src: &Path) -> DriveGeometry {
    let fs_type = src.canonicalize().ok()
        .and_then(|t| std::fs::read_to_string("/proc/self/mountinfo").ok().map(|m| (t, m)))
        .and_then(|(t, m)| mount_source_from(&m, &t).map(|(_, fs_type)| fs_type));
    DriveGeometry { fs_type, total_bytes: statvfs_total_bytes(src) }
}

/// Total size in bytes of the filesystem backing `path` (`f_blocks * f_frsize`).
fn statvfs_total_bytes(path: &Path) -> Option<i64> {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut buf) } != 0 { return None; }
    (buf.f_blocks as u128).checked_mul(buf.f_frsize as u128).and_then(|b| i64::try_from(b).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn argv(s: &[&str]) -> Vec<String> { s.iter().map(|x| x.to_string()).collect() }
    #[test]
    fn parses_dest_forms() {
        let c = parse_args(&argv(&["/mnt/store", "/mnt/a"])).unwrap();
        assert_eq!(c.dest, Dest::Local("/mnt/store".into()));
        let c = parse_args(&argv(&["user@host:/backup", "/mnt/a"])).unwrap();
        assert_eq!(c.dest, Dest::Remote { user: Some("user".into()), host: "host".into(), path: "/backup".into() });
        let c = parse_args(&argv(&["host:/backup", "/mnt/a"])).unwrap();
        assert_eq!(c.dest, Dest::Remote { user: None, host: "host".into(), path: "/backup".into() });
    }
    #[test]
    fn parses_interleaved_names_and_flags() {
        let c = parse_args(&argv(&["-d", "/store", "/mnt/a", "-n", "photos", "/mnt/b", "--force"])).unwrap();
        assert!(c.delete && c.force && !c.status);
        assert_eq!(c.sources, vec![
            SourceSpec { path: "/mnt/a".into(), name: Some("photos".into()) },
            SourceSpec { path: "/mnt/b".into(), name: None },
        ]);
    }
    #[test]
    fn status_mode_takes_only_dest() {
        let c = parse_args(&argv(&["--status", "host:/backup"])).unwrap();
        assert!(c.status && c.sources.is_empty());
        assert!(parse_args(&argv(&["--status"])).is_err(), "status needs a dest");
        assert!(parse_args(&argv(&["/store"])).is_err(), "backup needs sources");
        assert!(parse_args(&argv(&["/store", "-n", "x"])).is_err(), "-n before any source");
    }
    #[test]
    fn status_rejects_delete_and_force() {
        let err = parse_args(&argv(&["--status", "-d", "host:/backup"])).unwrap_err();
        assert!(err.contains("read-only"), "got: {err}");
        let err = parse_args(&argv(&["--status", "--force", "host:/backup"])).unwrap_err();
        assert!(err.contains("read-only"), "got: {err}");
        assert!(parse_args(&argv(&["--status", "host:/backup"])).is_ok(), "status alone is fine");
    }
    #[test]
    fn name_flag_rejects_flag_like_values() {
        let err = parse_args(&argv(&["/store", "/mnt/a", "-n", "--force"])).unwrap_err();
        assert!(err.contains("--force"), "error should mention the flag: {err}");
    }
    #[test]
    fn mount_source_parses_optional_fields_variants() {
        let zero_fields = "36 35 98:0 / /mnt/drive rw,noatime shared:1 - ext4 /dev/sda1 rw";
        let one_field = "36 35 98:0 / /mnt/drive rw,noatime master:7 - ext4 /dev/sda1 rw";
        let two_fields = "36 35 98:0 / /mnt/drive rw,noatime shared:42 master:7 - ext4 /dev/sda1 rw";
        let escaped_space = "37 35 98:1 / /mnt/my\\040drive rw shared:2 - xfs /dev/sdb1 rw";
        let root = "1 0 8:1 / / rw shared:1 - ext4 /dev/sda2 rw";
        for line in [zero_fields, one_field, two_fields] {
            let got = mount_source_from(line, Path::new("/mnt/drive/sub"));
            assert_eq!(got, Some(("/dev/sda1".to_string(), "ext4".to_string())), "failed for line: {line}");
        }
        let got = mount_source_from(escaped_space, Path::new("/mnt/my drive/sub"));
        assert_eq!(got, Some(("/dev/sdb1".to_string(), "xfs".to_string())));
        let mounts = format!("{root}\n{zero_fields}");
        let got = mount_source_from(&mounts, Path::new("/mnt/drive/sub"));
        assert_eq!(got, Some(("/dev/sda1".to_string(), "ext4".to_string())), "longest prefix should win over /");
    }
    #[test]
    fn filesystem_info_reports_a_plausible_total_for_a_real_path() {
        // A tmpdir lives on a mounted filesystem: statvfs must yield a nonzero total.
        let dir = tempfile::tempdir().unwrap();
        let info = filesystem_info(dir.path());
        assert!(info.total_bytes.map(|b| b > 0).unwrap_or(false),
            "total_bytes should be a positive size, got {:?}", info.total_bytes);
        // fs_type may be None in odd sandboxes, but when present it is non-empty.
        assert!(info.fs_type.as_ref().map(|t| !t.is_empty()).unwrap_or(true));
    }
}
