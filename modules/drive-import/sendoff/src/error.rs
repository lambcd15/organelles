//! Structured errors: operation + entity + reason + remediation (§14).

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{op} failed for '{entity}': {source}. {hint}")]
    Storage { op: &'static str, entity: String, #[source] source: std::io::Error, hint: &'static str },
    #[error("database operation '{op}' failed: {source}")]
    Db { op: &'static str, #[source] source: rusqlite::Error },
    #[error("target '{target}' is locked by {holder} (heartbeat {age_secs}s ago); pass --force to break a stale lock")]
    Locked { target: String, holder: String, age_secs: u64 },
    #[error("label '{label}' is reserved or invalid: {reason}. Pick another with -n/--name")]
    BadLabel { label: String, reason: &'static str },
    #[error("drive {uuid} is registered as '{recorded}' but was given label '{given}'; rerun with --force to rename")]
    LabelConflict { uuid: String, recorded: String, given: String },
    #[error("source '{0}' is not a readable directory; check it is mounted and its permissions allow reading")]
    BadSource(PathBuf),
    #[error("content hash mismatch while uploading '{path}': file changed during backup; it will be re-ingested next run")]
    ContentChanged { path: String },
    #[error("{op} failed for '{entity}': integrity check did not pass. {hint}")]
    Corrupt { op: &'static str, entity: String, hint: &'static str },
    #[error("refusing to delete all {recorded} recorded path(s) for drive '{label}': every one of them vanished from disk, which looks like a failed mount or a wrong source path rather than real deletions. Pass --force to proceed anyway")]
    CatastrophicDelete { label: String, recorded: usize },
    #[error("target '{entity}' looks freshly initialised but local cache state is non-empty: {hint}")]
    FreshTargetStaleCache { entity: String, hint: &'static str },
}

impl From<rusqlite::Error> for Error {
    fn from(source: rusqlite::Error) -> Self { Error::Db { op: "query", source } }
}
