//! A video curve's move into a raise (docs/superpowers/specs/2026-11-25-video-curves-to-raise-design.md): the list's
//! leaf and its proof. The list is each holder's quotas, the dollars it paid for what it held at the snapshot
//! (`lib/solana/pepper-raise/migration-allocation.ts`); the vault commits its root, and each entry is proved here as
//! `pepper_dividends` proves a month's (`math::verify_merkle_proof`): sorted keccak256 pairs, a domain-tagged leaf.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::keccak::hashv;

use crate::errors::FanexError;
use crate::raise::checked::mul_div_ceil;
use crate::raise::constants::{BPS, MIGRATION_LEAF_DOMAIN};

/// A video curve's share today, in points: what its creator raise received over its target, to the nearest point,
/// a half up, at most 10,000, as the app reads it (`migrationShareBps`, lib/solana/pepper-raise/migration-allocation.ts).
/// The close of the creator raise (D12) moves its cap, never these two, so the share stays the one of that close.
pub fn share_today_bps(received: u64, target: u64) -> Result<u64> {
    require!(target > 0, FanexError::MigrationListInvalid);
    let nearest = (received as u128 * BPS as u128 * 2 + target as u128) / (2 * target as u128);
    let share = nearest.min(BPS as u128) as u64;
    require!(share > 0, FanexError::MigrationListInvalid);
    Ok(share)
}

/// The quotas of a full migrated raise: each of the list's `units_total` keeps the monthly yield it had on the curve,
/// whose share today paid for them, so a full raise paying `share_bps` counts `ceil(units_total x share_bps / share
/// today)` (the spec's D18, the eighth internal round's AN5-F02). At today's share it is the list's own quotas, and
/// nothing is left to sell.
pub fn full_raise_units(units_total: u64, share_bps: u16, share_today: u64) -> Result<u64> {
    mul_div_ceil(units_total, share_bps as u64, share_today)
}

/// `keccak256(MIGRATION_LEAF_DOMAIN ‖ raise ‖ index u16 LE ‖ owner ‖ units u64 LE)`: the raise in it, so an entry of
/// one migrated raise never proves against another's root.
pub fn leaf(raise: &Pubkey, index: u16, owner: &Pubkey, units: u64) -> [u8; 32] {
    hashv(&[
        MIGRATION_LEAF_DOMAIN,
        raise.as_ref(),
        &index.to_le_bytes(),
        owner.as_ref(),
        &units.to_le_bytes(),
    ])
    .0
}

/// Whether `proof` takes `leaf` to `root`, each step hashing the smaller of the pair first.
pub fn verify(proof: &[[u8; 32]], root: [u8; 32], leaf: [u8; 32]) -> bool {
    let mut computed = leaf;
    for sibling in proof {
        computed = if computed <= *sibling {
            hashv(&[&computed, sibling]).0
        } else {
            hashv(&[sibling, &computed]).0
        };
    }
    computed == root
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    fn hex(bytes: [u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn pair(a: [u8; 32], b: [u8; 32]) -> [u8; 32] {
        if a <= b {
            hashv(&[&a, &b]).0
        } else {
            hashv(&[&b, &a]).0
        }
    }

    /// The vector lib/solana/pepper-raise/migration-tree.test.ts pins too: the app's tree and the program's proof
    /// agree to the byte.
    #[test]
    fn the_leaf_matches_its_golden_vector() {
        assert_eq!(
            hex(leaf(&key(7), 3, &key(9), 432_620_000)),
            "927af29239691441a9543e9357927b95087f2989dacbf7953afebbb2f593e94f"
        );
    }

    #[test]
    fn every_entry_of_a_three_leaf_list_proves_and_nothing_else_does() {
        let raise = key(1);
        let leaves = [leaf(&raise, 0, &key(2), 10), leaf(&raise, 1, &key(3), 20), leaf(&raise, 2, &key(4), 30)];
        let ab = pair(leaves[0], leaves[1]);
        let root = pair(ab, leaves[2]);
        assert!(verify(&[leaves[1], leaves[2]], root, leaves[0]));
        assert!(verify(&[leaves[0], leaves[2]], root, leaves[1]));
        assert!(verify(&[ab], root, leaves[2]));
        // Another amount, another index, another owner, another raise: none proves.
        assert!(!verify(&[ab], root, leaf(&raise, 2, &key(4), 31)));
        assert!(!verify(&[ab], root, leaf(&raise, 1, &key(4), 30)));
        assert!(!verify(&[ab], root, leaf(&raise, 2, &key(5), 30)));
        assert!(!verify(&[ab], root, leaf(&key(6), 2, &key(4), 30)));
    }

    #[test]
    fn a_one_entry_list_is_its_own_root() {
        let only = leaf(&key(1), 0, &key(2), 5);
        assert!(verify(&[], only, only));
    }

    /// The share today as `migrationShareBps` reads it (migration-allocation.test.ts holds the same figures): CICCO1's
    /// creator raise, 263.54 of 2,362.91 received, is 1,115 points; a half rounds up; a raise past its target pays
    /// 10,000; a curve with no target or nothing received has no share to keep.
    #[test]
    fn the_share_today_is_the_apps_to_the_point() {
        assert_eq!(share_today_bps(263_540_000, 2_362_910_000).unwrap(), 1_115);
        assert_eq!(share_today_bps(1, 20_000).unwrap(), 1, "0.5 points round up");
        assert_eq!(share_today_bps(1, 20_001).unwrap_err(), error!(FanexError::MigrationListInvalid), "0.49 rounds to nothing");
        assert_eq!(share_today_bps(3_000, 2_000).unwrap(), 10_000);
        assert_eq!(share_today_bps(5, 0).unwrap_err(), error!(FanexError::MigrationListInvalid));
    }

    /// D18 on CICCO1's list: 432.62 quotas at 11.15% make a full raise of 3,647.2 at 94%, each list quota yielding
    /// what it did; at today's share, the list's own quotas.
    #[test]
    fn a_full_raise_keeps_each_list_quota_s_yield() {
        assert_eq!(full_raise_units(432_620_000, 9_400, 1_115).unwrap(), 3_647_200_000);
        assert_eq!(full_raise_units(432_620_798, 9_400, 1_115).unwrap(), 3_647_206_728, "rounded up");
        assert_eq!(full_raise_units(432_620_000, 1_115, 1_115).unwrap(), 432_620_000);
    }
}
