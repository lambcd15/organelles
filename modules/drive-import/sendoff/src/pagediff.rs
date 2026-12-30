//! Pure page-level diff between two database images (§10). Offsets are byte
//! offsets; the final page of either input may be short (SQLite files are
//! page-aligned, but the algorithm must not assume it — the property test doesn't).

#[derive(Clone, Debug, PartialEq)]
pub enum DeltaOp {
    Write { offset: u64, bytes: Vec<u8> },
    Truncate { len: u64 },
}

pub fn page_diff(old: &[u8], new: &[u8], page: usize) -> Vec<DeltaOp> {
    let mut ops = Vec::new();
    let pages = new.len().div_ceil(page);
    for idx in 0..pages {
        let start = idx * page;
        let new_page = &new[start..new.len().min(start + page)];
        let old_page = if start < old.len() { &old[start..old.len().min(start + page)] } else { &[][..] };
        if new_page != old_page {
            ops.push(DeltaOp::Write { offset: start as u64, bytes: new_page.to_vec() });
        }
    }
    if new.len() < old.len() {
        ops.push(DeltaOp::Truncate { len: new.len() as u64 });
    }
    ops
}

pub fn apply_delta(base: &mut Vec<u8>, ops: &[DeltaOp]) {
    for op in ops {
        match op {
            DeltaOp::Write { offset, bytes } => {
                let end = *offset as usize + bytes.len();
                if base.len() < end { base.resize(end, 0); }
                base[*offset as usize..end].copy_from_slice(bytes);
            }
            DeltaOp::Truncate { len } => base.truncate(*len as usize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    const P: usize = 64; // small page size keeps property cases fast
    #[test]
    fn identical_inputs_produce_no_ops() {
        assert!(page_diff(&[1u8; 256], &[1u8; 256], P).is_empty());
    }
    #[test]
    fn changed_page_growth_and_truncation() {
        let old = vec![0u8; 3 * P];
        // Change page 1, grow by one page.
        let mut new = old.clone();
        new[P] = 9;
        new.extend_from_slice(&[7u8; P]);
        let ops = page_diff(&old, &new, P);
        assert_eq!(ops.len(), 2);
        assert!(matches!(&ops[0], DeltaOp::Write { offset, .. } if *offset == P as u64));
        assert!(matches!(&ops[1], DeltaOp::Write { offset, .. } if *offset == 3 * P as u64));
        // Shrink: truncate op appears.
        let short = old[..P].to_vec();
        let ops = page_diff(&old, &short, P);
        assert!(ops.iter().any(|o| matches!(o, DeltaOp::Truncate { len } if *len == P as u64)));
    }
    proptest! {
        #[test]
        fn roundtrip(old in proptest::collection::vec(any::<u8>(), 0..1024),
                     new in proptest::collection::vec(any::<u8>(), 0..1024)) {
            let ops = page_diff(&old, &new, P);
            let mut base = old.clone();
            apply_delta(&mut base, &ops);
            prop_assert_eq!(base, new, "apply(old, diff(old,new)) == new");
        }
    }
}
