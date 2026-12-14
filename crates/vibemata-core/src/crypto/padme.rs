//! Padmé padding (Nikitin et al., "Reducing Metadata Leakage from Encrypted Files
//! and Communication with PURBs", 2019). Overhead is at most 12 %, and a padded length
//! reveals O(log log L) bits about the original length L.

/// The padded length for content of `len` bytes, or `None` if it does not fit in a `u64`.
pub(crate) fn padme(len: u64) -> Option<u64> {
    if len < 2 {
        return Some(len);
    }
    let e = 63 - len.leading_zeros(); // floor(log2(len)), at least 1
    let s = 32 - e.leading_zeros(); // floor(log2(e)) + 1
    let last_bits = e - s;
    let mask = (1u64 << last_bits) - 1;
    Some(len.checked_add(mask)? & !mask)
}

#[cfg(test)]
mod tests {
    use super::padme;

    #[test]
    fn small_lengths_are_unchanged() {
        for len in 0..=8 {
            assert_eq!(padme(len), Some(len));
        }
    }

    #[test]
    fn known_values() {
        // L = 9: E = 3, S = 2, one low bit cleared.
        assert_eq!(padme(9), Some(10));
        assert_eq!(padme(100), Some(104));
        assert_eq!(padme(1000), Some(1024));
        assert_eq!(padme(65_537), Some(67_584));
    }

    #[test]
    fn never_shrinks_and_overhead_is_bounded() {
        let mut len = 2u64;
        while len < 1 << 40 {
            for l in [len - 1, len, len + 1, len + len / 3] {
                let padded = padme(l).unwrap();
                assert!(padded >= l);
                assert!((padded - l) as f64 <= l as f64 * 0.12 + 1.0, "{l} -> {padded}");
            }
            len *= 2;
        }
    }

    #[test]
    fn overflow_is_reported() {
        assert_eq!(padme(u64::MAX), None);
    }
}
