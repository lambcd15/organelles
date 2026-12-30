//! In-memory hash → content-id map (§6.1). Readers share it via Arc<Mutex<_>>;
//! one lock acquisition per file makes lookup+assign atomic.

use crate::error::Result;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Passthrough hasher: keys are uniform BLAKE3 digests, so SipHash is redundant.
/// The std slice Hash impl prefixes a usize length before digest bytes; we suppress
/// it via `write_usize` so `write` sees exactly one call with the 32-byte digest.
/// Trades away HashDoS resistance — acceptable because the keys come from drives we
/// are backing up, and the worst case is slowdown.
#[derive(Default)]
pub struct DigestHasher(u64);
impl Hasher for DigestHasher {
    fn write(&mut self, bytes: &[u8]) {
        // Take the first 8 bytes of the digest; shorter writes are ignored
        // (there are none for blake3::Hash once the length prefix is suppressed).
        if bytes.len() >= 8 {
            self.0 = u64::from_le_bytes(bytes[..8].try_into().expect("length checked"));
        }
    }
    // The std slice Hash impl prefixes a usize length before the digest bytes;
    // suppress it so `write` sees exactly one call with the 32-byte digest.
    fn write_usize(&mut self, _: usize) {}
    fn finish(&self) -> u64 { self.0 }
}

pub struct DedupIndex {
    hash_to_id: HashMap<blake3::Hash, i64, BuildHasherDefault<DigestHasher>>,
    next_id: i64,
    startup_max_id: i64,
}

impl DedupIndex {
    pub fn load(conn: &rusqlite::Connection) -> Result<Self> {
        let pairs = crate::db::load_hash_ids(conn)?;
        let max_id = pairs.iter().map(|(id, _)| *id).max().unwrap_or(0);
        let mut ix = Self::empty(max_id);
        for (id, bytes) in pairs {
            ix.hash_to_id.insert(blake3::Hash::from_bytes(bytes), id);
        }
        Ok(ix)
    }
    pub fn empty(startup_max_id: i64) -> Self {
        Self { hash_to_id: HashMap::default(), next_id: startup_max_id + 1, startup_max_id }
    }
    /// One probe, one lock-holder: read, conditional insert, id increment (§6.1).
    pub fn lookup_or_assign(&mut self, hash: blake3::Hash) -> (i64, bool) {
        match self.hash_to_id.entry(hash) {
            Entry::Occupied(e) => (*e.get(), false),
            Entry::Vacant(e) => {
                let id = self.next_id;
                self.next_id += 1;
                e.insert(id);
                (id, true)
            }
        }
    }
    pub fn startup_max_id(&self) -> i64 { self.startup_max_id }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::BuildHasher;
    fn h(n: u8) -> blake3::Hash { blake3::hash(&[n]) }
    #[test]
    fn assign_lookup() {
        let mut ix = DedupIndex::empty(41); // startup_max_id = 41
        let (id_a, new_a) = ix.lookup_or_assign(h(1));
        assert!((id_a, new_a) == (42, true), "ids start after startup max");
        assert_eq!(ix.lookup_or_assign(h(1)), (42, false), "same hash → same id");
        assert_eq!(ix.lookup_or_assign(h(2)), (43, true), "distinct hash → distinct id");
        assert_eq!(ix.startup_max_id(), 41);
    }
    #[test]
    fn load_from_db_preserves_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&dir.path().join("t.sqlite")).unwrap();
        crate::db::insert_hash(&conn, 7, h(9).as_bytes(), 3).unwrap();
        let mut ix = DedupIndex::load(&conn).unwrap();
        assert_eq!(ix.lookup_or_assign(h(9)), (7, false));
        assert_eq!(ix.lookup_or_assign(h(10)), (8, true), "next_id = max+1");
    }
    #[test]
    fn digest_hasher_uses_leading_digest_bytes() {
        let digest = h(42);
        let hashed = BuildHasherDefault::<DigestHasher>::default().hash_one(digest);
        let expected = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap());
        assert_eq!(hashed, expected);
    }
    #[test]
    fn load_from_empty_db_starts_ids_at_one() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open_db(&dir.path().join("empty.sqlite")).unwrap();
        let mut ix = DedupIndex::load(&conn).unwrap();
        let (id, is_new) = ix.lookup_or_assign(h(99));
        assert_eq!((id, is_new), (1, true), "first id is 1");
        assert_eq!(ix.startup_max_id(), 0, "startup_max_id is 0");
    }
}
