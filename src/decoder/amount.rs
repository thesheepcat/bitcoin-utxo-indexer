//! Amount decompression (SPEC §10.3).
//!
//! Ported from Bitcoin Core 32.1 `src/compressor.cpp` (`DecompressAmount`).

/// `DecompressAmount` from Core's `src/compressor.cpp`.
pub fn decompress_amount(mut x: u64) -> u64 {
    if x == 0 {
        return 0;
    }
    x -= 1;
    let mut e = x % 10;
    x /= 10;
    let mut n;
    if e < 9 {
        let d = (x % 9) + 1;
        x /= 9;
        n = x * 10 + d;
    } else {
        n = x + 1;
    }
    while e > 0 {
        n *= 10;
        e -= 1;
    }
    n
}

/// `CompressAmount` from Core's `src/compressor.cpp`. Test-only: the dump only
/// ever has to be read, never written.
#[cfg(test)]
pub fn compress_amount(mut n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut e = 0u64;
    while n % 10 == 0 && e < 9 {
        n /= 10;
        e += 1;
    }
    if e < 9 {
        let d = n % 10;
        debug_assert!((1..=9).contains(&d));
        n /= 10;
        1 + (n * 9 + d - 1) * 10 + e
    } else {
        1 + (n - 1) * 10 + 9
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENT: u64 = 1_000_000;
    const COIN: u64 = 100_000_000;

    /// The vectors from Core's `src/test/compress_tests.cpp` (`compress_amounts`).
    #[test]
    fn core_test_vectors() {
        let pairs: &[(u64, u64)] = &[
            (0, 0x0),
            (1, 0x1),
            (CENT, 0x7),
            (COIN, 0x9),
            (50 * COIN, 0x32),
            (21_000_000 * COIN, 0x1406f40),
        ];
        for &(sats, compressed) in pairs {
            assert_eq!(
                decompress_amount(compressed),
                sats,
                "decompress 0x{:x}",
                compressed
            );
            assert_eq!(compress_amount(sats), compressed, "compress {}", sats);
        }
        // The spec quotes the same vectors in satoshis.
        assert_eq!(decompress_amount(0x0), 0);
        assert_eq!(decompress_amount(0x1), 1);
        assert_eq!(decompress_amount(0x7), 1_000_000);
        assert_eq!(decompress_amount(0x9), 100_000_000);
        assert_eq!(decompress_amount(0x32), 5_000_000_000);
        assert_eq!(decompress_amount(0x1406f40), 2_100_000_000_000_000);
    }

    /// Mirrors Core's `TestEncode` loops over the same ranges (scaled down so
    /// the test stays fast).
    #[test]
    fn round_trips_through_compress_amount() {
        for i in 1..=100_000u64 {
            assert_eq!(decompress_amount(compress_amount(i)), i, "unit {}", i);
        }
        for i in 1..=10_000u64 {
            let v = i * CENT;
            assert_eq!(decompress_amount(compress_amount(v)), v, "cent {}", i);
        }
        for i in 1..=10_000u64 {
            let v = i * COIN;
            assert_eq!(decompress_amount(compress_amount(v)), v, "coin {}", i);
        }
        for i in 1..=420_000u64 {
            let v = i * 50 * COIN;
            assert_eq!(decompress_amount(compress_amount(v)), v, "50btc {}", i);
        }
    }

    /// Mirrors Core's `TestDecode` loop.
    #[test]
    fn compress_of_decompress_is_identity() {
        for i in 0..100_000u64 {
            assert_eq!(compress_amount(decompress_amount(i)), i, "x = {}", i);
        }
    }

    #[test]
    fn max_money_is_representable() {
        const MAX_MONEY: u64 = 2_100_000_000_000_000;
        assert_eq!(decompress_amount(compress_amount(MAX_MONEY)), MAX_MONEY);
    }
}
