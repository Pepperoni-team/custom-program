//! A video curve's move into a raise (docs/superpowers/specs/2026-11-25-video-curves-to-raise-design.md): the list's
//! leaf and its proof. The list is each holder's quotas, the dollars it paid for what it held at the snapshot
//! (`lib/solana/pepper-raise/migration-allocation.ts`); the vault commits its root, and each entry is proved here as
//! `pepper_dividends` proves a month's (`math::verify_merkle_proof`): sorted keccak256 pairs, a domain-tagged leaf.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::keccak::hashv;

use crate::raise::constants::MIGRATION_LEAF_DOMAIN;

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
}
