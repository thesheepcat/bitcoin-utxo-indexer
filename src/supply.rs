//! Maximum issued supply at a block height (SPEC §9 P6 check 2).

/// The initial block subsidy, in satoshis.
pub const INITIAL_SUBSIDY: u64 = 5_000_000_000;

/// Blocks between halvings on mainnet (`nSubsidyHalvingInterval`).
pub const HALVING_INTERVAL: u32 = 210_000;

/// The block subsidy at height `h`: `5_000_000_000 >> (h / 210_000)`, or 0
/// once there have been 64 or more halvings.
pub fn subsidy(h: u32) -> u64 {
    let halvings = h / HALVING_INTERVAL;
    if halvings >= 64 {
        0
    } else {
        INITIAL_SUBSIDY >> halvings
    }
}

/// `issued(h)`: the sum of the block subsidy for every height from 0 to `h`.
///
/// This is the largest number of satoshis that can exist after block `h`, so
/// the snapshot's `total_sats` must not exceed it.
pub fn issued(h: u32) -> u64 {
    let mut total: u64 = 0;
    let mut halving: u32 = 0;
    while let Some(era_start) = halving.checked_mul(HALVING_INTERVAL) {
        if era_start > h {
            break;
        }
        let s = subsidy(era_start);
        if s == 0 {
            break;
        }
        let era_end = era_start.saturating_add(HALVING_INTERVAL - 1).min(h);
        let blocks = u64::from(era_end - era_start) + 1;
        total += s * blocks;
        if era_end == h {
            break;
        }
        halving += 1;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsidy_halves() {
        assert_eq!(subsidy(0), 5_000_000_000);
        assert_eq!(subsidy(209_999), 5_000_000_000);
        assert_eq!(subsidy(210_000), 2_500_000_000);
        assert_eq!(subsidy(419_999), 2_500_000_000);
        assert_eq!(subsidy(420_000), 1_250_000_000);
        assert_eq!(subsidy(630_000), 625_000_000);
        assert_eq!(subsidy(840_000), 312_500_000);
        assert_eq!(subsidy(1_050_000), 156_250_000);
        // The last non-zero era is halving 32 (subsidy 1 satoshi).
        assert_eq!(subsidy(32 * HALVING_INTERVAL), 1);
        assert_eq!(subsidy(33 * HALVING_INTERVAL), 0);
        assert_eq!(subsidy(64 * HALVING_INTERVAL), 0);
        assert_eq!(subsidy(u32::MAX), 0);
    }

    #[test]
    fn issued_at_spec_heights() {
        assert_eq!(issued(0), 5_000_000_000);
        assert_eq!(issued(1), 10_000_000_000);
        assert_eq!(issued(209_999), 210_000 * 5_000_000_000);
        assert_eq!(issued(210_000), 210_000 * 5_000_000_000 + 2_500_000_000);
        assert_eq!(
            issued(419_999),
            210_000 * 5_000_000_000 + 210_000 * 2_500_000_000
        );
        // Height 840_000 is the first block of the fourth halving era.
        let four_eras = 210_000u64 * (5_000_000_000 + 2_500_000_000 + 1_250_000_000 + 625_000_000);
        assert_eq!(issued(840_000), four_eras + 312_500_000);
        assert_eq!(issued(839_999), four_eras);
    }

    #[test]
    fn issued_is_monotonic_and_bounded() {
        let mut prev = 0u64;
        for h in [
            0u32, 1, 100, 209_999, 210_000, 840_000, 1_000_000, 2_000_000,
        ] {
            let v = issued(h);
            assert!(v >= prev, "issued({}) = {} < {}", h, v, prev);
            prev = v;
            assert!(v <= 2_100_000_000_000_000, "issued({}) = {}", h, v);
        }
    }

    #[test]
    fn issued_converges_to_just_under_21m() {
        // After the last subsidy era the total stops growing.
        let last = issued(33 * HALVING_INTERVAL);
        assert_eq!(issued(u32::MAX), last);
        assert_eq!(issued(64 * HALVING_INTERVAL), last);
        assert_eq!(last, 2_099_999_997_690_000);
        assert!(last < 2_100_000_000_000_000);
    }

    #[test]
    fn issued_matches_a_naive_sum() {
        for h in [0u32, 7, 209_998, 210_001, 420_000, 500_000] {
            let naive: u64 = (0..=h).map(subsidy).sum();
            assert_eq!(issued(h), naive, "h = {}", h);
        }
    }
}
