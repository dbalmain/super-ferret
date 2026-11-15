//! Versioned pair keys shared by census, filter builders and query probes.

use crate::{Scratch, cap, units};

/// Change with the unit stream, lowercase, cap, hash or ordered pair mix.
/// Stored filters of any other version must be treated as absent.
pub const PAIR_VERSION: u32 = 1;

/// Ordered key of two lowercase unit tokens. Both sides use [`crate::cap`].
/// FNV-1a hashes the capped bytes; SplitMix64 avalanches each hash and the
/// ordered combination. All arithmetic is explicitly wrapping and endian free.
pub fn pair_key(a: &[u8], b: &[u8]) -> u64 {
    combine(unit_hash(a), unit_hash(b))
}

fn unit_hash(token: &[u8]) -> u64 {
    hash_bytes(cap(token))
}

fn hash_bytes(token: &[u8]) -> u64 {
    let hash = token.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    mix(hash)
}

fn mix(mut hash: u64) -> u64 {
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

fn combine(a: u64, b: u64) -> u64 {
    mix(a.rotate_left(23) ^ b)
}

fn next_pair(previous: &mut Option<u64>, token: &[u8]) -> Option<u64> {
    let hash = unit_hash(token);
    let key = previous.map(|before| combine(before, hash));
    *previous = Some(hash);
    key
}

/// Keys of a query's lowercase units, in order. Shares the document path's
/// cap, hash and streaming pair state; callers must use the verifier's units.
pub fn phrase_keys<'a>(tokens: impl IntoIterator<Item = &'a [u8]>) -> impl Iterator<Item = u64> {
    let mut previous = None;
    tokens
        .into_iter()
        .filter_map(move |token| next_pair(&mut previous, token))
}

/// Keys of adjacent units, keeping only the previous unit's hash. Does not
/// suppress blob spans, cap the verifier's tokens, or allocate per unit.
pub fn pair_keys(bytes: &[u8], scratch: &mut Scratch, mut emit: impl FnMut(u64)) {
    let mut previous = None;
    units(bytes, scratch, |unit| {
        if let Some(key) = next_pair(&mut previous, unit.bytes) {
            emit(key);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{PAIR_VERSION, pair_key};

    #[test]
    fn version_one_keys_are_stable_and_ordered() {
        // These are format fixtures: changing a value requires PAIR_VERSION.
        // A token-version move requires a review of the unit stream: bump
        // PAIR_VERSION if units changed, then update this acknowledgement.
        assert_eq!(
            (crate::TOKENIZER_VERSION, crate::TERM_VERSION, PAIR_VERSION),
            (1, 2, 1)
        );
        assert_eq!(pair_key(b"alpha", b"beta"), 0x19af_e6cb_8b72_e6dc);
        assert_eq!(pair_key(b"beta", b"alpha"), 0xa89c_9ab0_44ff_090a);
        assert_eq!(
            pair_key("ας".as_bytes(), "βc".as_bytes()),
            0xc20e_d54a_7f88_1f25
        );
    }
}
