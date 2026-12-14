//! The STREAM construction (Hoang, Reyhanitabar, Rogaway, Vizár, 2015), as used by `age`:
//! content is cut into 64 KiB segments, each sealed with XChaCha20-Poly1305 under the
//! nonce `prefix (19 bytes) ‖ counter (u32 LE) ‖ last-segment flag (1 byte)`.
//! Segments cannot be reordered, dropped, duplicated or cut off without detection.

use super::{CryptoError, KEY_LEN, NONCE_LEN, TAG_LEN, malformed, open, seal};

pub(crate) const SEGMENT_LEN: usize = 64 * 1024;
pub(crate) const NONCE_PREFIX_LEN: usize = 19;
const SEALED_SEGMENT_LEN: usize = SEGMENT_LEN + TAG_LEN;

fn segment_nonce(prefix: &[u8; NONCE_PREFIX_LEN], counter: u32, last: bool) -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..NONCE_PREFIX_LEN].copy_from_slice(prefix);
    nonce[NONCE_PREFIX_LEN..NONCE_LEN - 1].copy_from_slice(&counter.to_le_bytes());
    nonce[NONCE_LEN - 1] = u8::from(last);
    nonce
}

/// The number of segments for `len` bytes of plaintext. Empty plaintext is one empty segment.
fn segment_count(len: u64) -> u64 {
    len.div_ceil(SEGMENT_LEN as u64).max(1)
}

/// The sealed length of `len` bytes of plaintext, or `None` on overflow.
pub(crate) fn sealed_len(len: u64) -> Option<u64> {
    len.checked_add(segment_count(len).checked_mul(TAG_LEN as u64)?)
}

pub(crate) fn seal_stream(
    key: &[u8; KEY_LEN],
    prefix: &[u8; NONCE_PREFIX_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let count = usize::try_from(segment_count(plaintext.len() as u64)).map_err(|_| malformed("content is too large"))?;
    let mut out = Vec::with_capacity(plaintext.len() + count * TAG_LEN);
    for index in 0..count {
        let start = index * SEGMENT_LEN;
        let end = (start + SEGMENT_LEN).min(plaintext.len());
        let counter = u32::try_from(index).map_err(|_| malformed("content is too large"))?;
        let nonce = segment_nonce(prefix, counter, index + 1 == count);
        out.extend_from_slice(&seal(key, &nonce, aad, &plaintext[start..end])?);
    }
    Ok(out)
}

/// Reverses [`seal_stream`]. Only the encoding [`seal_stream`] produces is accepted:
/// every segment but the last is full, and the last is empty only if it is the only one.
pub(crate) fn open_stream(
    key: &[u8; KEY_LEN],
    prefix: &[u8; NONCE_PREFIX_LEN],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if sealed.len() < TAG_LEN {
        return Err(malformed("the content is cut off"));
    }
    let count = sealed.len().div_ceil(SEALED_SEGMENT_LEN);
    let last_len = sealed.len() - (count - 1) * SEALED_SEGMENT_LEN;
    if last_len < TAG_LEN || (last_len == TAG_LEN && count > 1) {
        return Err(malformed("the content is cut off"));
    }
    let mut out = Vec::with_capacity(sealed.len() - count * TAG_LEN);
    for (index, segment) in sealed.chunks(SEALED_SEGMENT_LEN).enumerate() {
        let counter = u32::try_from(index).map_err(|_| malformed("the content has too many segments"))?;
        let nonce = segment_nonce(prefix, counter, index + 1 == count);
        out.extend_from_slice(&open(key, &nonce, aad, segment)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; KEY_LEN] = [1; KEY_LEN];
    const PREFIX: [u8; NONCE_PREFIX_LEN] = [2; NONCE_PREFIX_LEN];

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn round_trips_at_segment_boundaries() {
        for len in [0, 1, SEGMENT_LEN - 1, SEGMENT_LEN, SEGMENT_LEN + 1, 3 * SEGMENT_LEN] {
            let plain = sample(len);
            let sealed = seal_stream(&KEY, &PREFIX, b"aad", &plain).unwrap();
            assert_eq!(sealed.len() as u64, sealed_len(len as u64).unwrap());
            assert_eq!(open_stream(&KEY, &PREFIX, b"aad", &sealed).unwrap(), plain, "len {len}");
        }
    }

    #[test]
    fn detects_truncation_reordering_and_wrong_aad() {
        let plain = sample(2 * SEGMENT_LEN + 10);
        let sealed = seal_stream(&KEY, &PREFIX, b"aad", &plain).unwrap();

        // Dropping the last segment leaves a full segment that is not marked last.
        let cut = &sealed[..2 * SEALED_SEGMENT_LEN];
        assert!(matches!(open_stream(&KEY, &PREFIX, b"aad", cut), Err(CryptoError::Decrypt)));

        let mut swapped = sealed.clone();
        swapped[..SEALED_SEGMENT_LEN].copy_from_slice(&sealed[SEALED_SEGMENT_LEN..2 * SEALED_SEGMENT_LEN]);
        swapped[SEALED_SEGMENT_LEN..2 * SEALED_SEGMENT_LEN].copy_from_slice(&sealed[..SEALED_SEGMENT_LEN]);
        assert!(matches!(open_stream(&KEY, &PREFIX, b"aad", &swapped), Err(CryptoError::Decrypt)));

        assert!(matches!(open_stream(&KEY, &PREFIX, b"other", &sealed), Err(CryptoError::Decrypt)));
        assert!(open_stream(&KEY, &PREFIX, b"aad", &sealed[..5]).is_err());
    }

    #[test]
    fn refuses_an_empty_final_segment_after_full_ones() {
        // A full segment sealed as not-last, followed by an empty last segment,
        // is a second encoding of 64 KiB of content and must be refused.
        let plain = sample(SEGMENT_LEN);
        let mut sealed = seal(&KEY, &segment_nonce(&PREFIX, 0, false), b"", &plain).unwrap();
        sealed.extend(seal(&KEY, &segment_nonce(&PREFIX, 1, true), b"", b"").unwrap());
        assert!(matches!(open_stream(&KEY, &PREFIX, b"", &sealed), Err(CryptoError::Malformed(_))));
    }
}
