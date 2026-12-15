//! Deterministic offset-seeded block pattern generator and verifier.

/// Magic header written to bytes `0..8` of every verification sector (`"SDTVERIF"`).
pub const PATTERN_MAGIC: u64 = 0x5344_5456_4552_4946;

/// Minimum sector size (bytes) supported by the header layout (`magic` + `lba` + `run_seed`).
pub const HEADER_BYTES: usize = 24;

/// Result of verifying a single read-back sector against the expected `(run_seed, expected_lba)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorCheck {
    /// Sector matches the expected magic, `run_seed`, `expected_lba`, and full payload.
    Healthy,
    /// Sector carries a valid `PATTERN_MAGIC` and `run_seed` for a different `found_lba`.
    Wraparound { found_lba: u64 },
    /// Sector has an invalid magic, mismatched `run_seed`, or corrupted payload bytes.
    Corrupted,
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn seed_for_sector(run_seed: u64, sector_lba: u64) -> u64 {
    let mut seed = run_seed
        ^ sector_lba
            .rotate_left(17)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    splitmix64(&mut seed)
}

/// Fills a single sector buffer with a deterministic pattern for `(run_seed, sector_lba)`.
///
/// Layout:
/// - `0..8`: `PATTERN_MAGIC` (little-endian)
/// - `8..16`: `sector_lba` (little-endian)
/// - `16..24`: `run_seed` (little-endian)
/// - `24..`: SplitMix64 stream seeded from `(run_seed, sector_lba)`
pub fn fill_sector(buf: &mut [u8], run_seed: u64, sector_lba: u64) {
    assert!(
        buf.len() >= HEADER_BYTES,
        "sector buffer must be at least {HEADER_BYTES} bytes, got {}",
        buf.len()
    );

    buf[0..8].copy_from_slice(&PATTERN_MAGIC.to_le_bytes());
    buf[8..16].copy_from_slice(&sector_lba.to_le_bytes());
    buf[16..24].copy_from_slice(&run_seed.to_le_bytes());

    let mut prng = seed_for_sector(run_seed, sector_lba);
    let mut offset = HEADER_BYTES;
    while offset + 8 <= buf.len() {
        let word = splitmix64(&mut prng);
        buf[offset..offset + 8].copy_from_slice(&word.to_le_bytes());
        offset += 8;
    }

    if offset < buf.len() {
        let word = splitmix64(&mut prng).to_le_bytes();
        let rem = buf.len() - offset;
        buf[offset..].copy_from_slice(&word[..rem]);
    }
}

/// Fills an aligned multi-sector chunk starting at `start_lba`.
pub fn fill_chunk(buf: &mut [u8], run_seed: u64, start_lba: u64, sector_size: usize) {
    assert!(
        sector_size >= HEADER_BYTES && buf.len().is_multiple_of(sector_size),
        "chunk buffer length {} must be a multiple of sector_size {sector_size}",
        buf.len()
    );

    for (idx, sector_buf) in buf.chunks_exact_mut(sector_size).enumerate() {
        fill_sector(sector_buf, run_seed, start_lba + idx as u64);
    }
}

/// Verifies a read-back sector buffer against `(run_seed, expected_lba)`.
///
/// Distinguishes healthy sectors, wrap-around aliasing (valid magic and `run_seed`
/// with a different `found_lba` whose full payload matches `found_lba`), and corruption.
pub fn verify_sector(buf: &[u8], run_seed: u64, expected_lba: u64) -> SectorCheck {
    if buf.len() < HEADER_BYTES {
        return SectorCheck::Corrupted;
    }

    let magic = u64::from_le_bytes(buf[0..8].try_into().unwrap_or([0; 8]));
    if magic != PATTERN_MAGIC {
        return SectorCheck::Corrupted;
    }

    let found_lba = u64::from_le_bytes(buf[8..16].try_into().unwrap_or([0; 8]));
    let found_seed = u64::from_le_bytes(buf[16..24].try_into().unwrap_or([0; 8]));
    if found_seed != run_seed {
        return SectorCheck::Corrupted;
    }

    let mut prng = seed_for_sector(run_seed, found_lba);
    let mut offset = HEADER_BYTES;
    while offset + 8 <= buf.len() {
        let expected_word = splitmix64(&mut prng);
        let actual_word = u64::from_le_bytes(buf[offset..offset + 8].try_into().unwrap_or([0; 8]));
        if actual_word != expected_word {
            return SectorCheck::Corrupted;
        }
        offset += 8;
    }

    if offset < buf.len() {
        let expected_word = splitmix64(&mut prng).to_le_bytes();
        let rem = buf.len() - offset;
        if buf[offset..] != expected_word[..rem] {
            return SectorCheck::Corrupted;
        }
    }

    if found_lba == expected_lba {
        SectorCheck::Healthy
    } else {
        SectorCheck::Wraparound { found_lba }
    }
}

/// Generates a non-zero `u64` seed for a verification run using wall-clock nanos and an atomic counter.
pub fn generate_run_seed() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0xA5A5_5A5A_1234_5678);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let seed = splitmix64(&mut state);
    if seed == 0 { 1 } else { seed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_healthy_sector_and_detects_wraparound_and_corruption() {
        let run_seed = 0x1234_5678_9ABC_DEF0;
        let mut buf = vec![0u8; 512];

        fill_sector(&mut buf, run_seed, 42);
        assert_eq!(verify_sector(&buf, run_seed, 42), SectorCheck::Healthy);
        assert_eq!(
            verify_sector(&buf, run_seed, 99),
            SectorCheck::Wraparound { found_lba: 42 }
        );
        assert_eq!(
            verify_sector(&buf, run_seed ^ 1, 42),
            SectorCheck::Corrupted
        );

        // Corrupting a payload byte must report Corrupted even if header matches.
        let mut corrupted_payload = buf.clone();
        corrupted_payload[200] ^= 0x01;
        assert_eq!(
            verify_sector(&corrupted_payload, run_seed, 42),
            SectorCheck::Corrupted
        );

        // Corrupting magic must report Corrupted.
        let mut bad_magic = buf.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(
            verify_sector(&bad_magic, run_seed, 42),
            SectorCheck::Corrupted
        );

        // Zero-filled buffer must report Corrupted.
        let zeros = vec![0u8; 512];
        assert_eq!(verify_sector(&zeros, run_seed, 0), SectorCheck::Corrupted);
    }

    #[test]
    fn distinct_sectors_produce_distinct_payloads() {
        let run_seed = 0xCAFE_BABE_DEAD_BEEF;
        let mut a = vec![0u8; 512];
        let mut b = vec![0u8; 512];
        fill_sector(&mut a, run_seed, 0);
        fill_sector(&mut b, run_seed, 1);
        assert_ne!(a[24..], b[24..]);
    }
}
