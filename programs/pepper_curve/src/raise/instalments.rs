//! The creator's instalments of a migrated raise's open sale (N+6; the spec 2026-11-30, D30, Rick: «A rate»). PURE.
//!
//! A purchase in the open sale keeps the creator's 90 of 110 in the escrow (`Raise.creator_held`), and each month's
//! settlement takes `creator_held / L` out of it, `L` the months left to release counting the month settled
//! (`instalment`): to the creator for the part of the month it paid, its payments' refill of the guarantee counted, and
//! nothing while an older month is in arrears; to the fans' aside for the rest (`creator_share`). A position's held part falls by the same factor at every settlement, `(L-1)/L`, and those factors
//! telescope: recorded with `L` months left, it is `held x L_now / L` at `L_now` (`held_now`), so the months left are
//! the index, and a purchase made late is never averaged with those made early. A sale of open-sale units forfeits
//! their part of it to the fans' aside (`forfeit`), the units the seller bought from the pool going first
//! (`open_sale_units_sold`).
//!
//! Every division rounds down: an instalment leaves the raise's total at least the positions' parts once multiplied
//! by `(L-1)/L`, and a position's part never exceeds its exact value, so the positions' parts never add up to more
//! than `creator_held`, and no forfeit can exceed it.

use anchor_lang::prelude::*;

use crate::raise::checked::mul_div;

/// What a month's settlement takes out of the `held` money with `months_left` months to release, the month settled
/// counted: a straight line to the token's last month, which takes all that is left. Nothing once no month is left.
pub fn instalment(held: u64, months_left: u32) -> u64 {
    if months_left == 0 {
        return 0;
    }
    held / months_left as u64
}

/// The creator's part of a month's `instalment` (D30: an instalment for each month the creator pays): nothing while an
/// older month is still open (`arrears`; the ninth internal round's U01, Rick, 2026-12-01, «Niente rata con
/// arretrati»); else in proportion to what it paid toward the month's `due` by the settlement, `paid` counting what its
/// payments into the month refilled the guarantee with (AN6-F01, «Conta tutto ciò che paga»), the whole of it when the
/// month owed nothing. The rest, what the guarantee covered or nobody paid, is the fans'.
pub fn creator_share(instalment: u64, due: u64, paid: u64, arrears: bool) -> Result<u64> {
    if arrears {
        return Ok(0);
    }
    if due == 0 {
        return Ok(instalment);
    }
    mul_div(instalment, paid.min(due), due)
}

/// A position's held part, recorded as `held` with `at_months` months left, now that `now_months` are left. Nothing
/// when it was recorded with none left: no purchase holds anything then.
pub fn held_now(held: u64, at_months: u32, now_months: u32) -> Result<u64> {
    if at_months == 0 {
        return Ok(0);
    }
    mul_div(held, now_months.min(at_months) as u64, at_months as u64)
}

/// The open-sale units among `units` sold from a position: those it bought from the pool go first (at the curve
/// alone, N+3's audit), then those it bought in the open sale, then the list's.
pub fn open_sale_units_sold(units: u64, from_pool: u64, sale_units: u64) -> u64 {
    units.saturating_sub(from_pool).min(sale_units)
}

/// What selling `sold` of a position's `sale_units` open-sale units forfeits of its held part `held` (brought to the
/// present): in proportion, rounded down, all of it when the last ones go.
pub fn forfeit(held: u64, sold: u64, sale_units: u64) -> Result<u64> {
    if sale_units == 0 {
        return Ok(0);
    }
    mul_div(held, sold.min(sale_units), sale_units)
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: u64 = 1_000_000;

    /// A purchase made with `L` months left is released in `L` equal parts, the last month taking what rounding left.
    #[test]
    fn an_instalment_is_a_straight_line_to_the_last_month() {
        let mut held = 900_000_000u64; // 900 USD held
        let mut released = Vec::new();
        for months_left in (1..=4u32).rev() {
            let part = instalment(held, months_left);
            released.push(part);
            held -= part;
        }
        assert_eq!(released, vec![225_000_000; 4]);
        assert_eq!(held, 0);
        // Indivisible: the last month takes the remainder, nothing stays held.
        let mut held = 1_000_003u64;
        for months_left in (1..=3u32).rev() {
            held -= instalment(held, months_left);
        }
        assert_eq!(held, 0);
        assert_eq!(instalment(5, 0), 0, "no month left, nothing to release");
    }

    /// D30: the creator is paid for the part of the month it paid; a month that owed nothing pays it whole, unless an
    /// older month is in arrears (U01), which pays it nothing whatever it paid.
    #[test]
    fn the_creator_gets_the_part_of_the_month_it_paid() {
        assert_eq!(creator_share(100, 40, 40, false).unwrap(), 100);
        assert_eq!(creator_share(100, 40, 0, false).unwrap(), 0, "a month the guarantee covered");
        assert_eq!(creator_share(100, 40, 20, false).unwrap(), 50);
        assert_eq!(creator_share(100, 0, 0, false).unwrap(), 100, "a month that owed nothing");
        assert_eq!(creator_share(100, 3, 1, false).unwrap(), 33, "rounded down: the rest is the fans'");
        assert_eq!(creator_share(100, 40, 41, false).unwrap(), 100, "never more than the instalment");
        assert_eq!(creator_share(100, 0, 0, true).unwrap(), 0, "a month that owed nothing, an older one in arrears");
        assert_eq!(creator_share(100, 40, 40, true).unwrap(), 0, "arrears first");
    }

    /// The months left are the index: a part recorded with 10 months left keeps 7 tenths of itself after three
    /// settlements, whatever was bought before or after it.
    #[test]
    fn a_held_part_falls_with_the_months_left() {
        assert_eq!(held_now(1_000, 10, 7).unwrap(), 700);
        assert_eq!(held_now(1_000, 10, 0).unwrap(), 0, "after the last month nothing is held");
        assert_eq!(held_now(1_000, 0, 0).unwrap(), 0);
        assert_eq!(held_now(1_000, 10, 12).unwrap(), 1_000, "the months left never grow");
        assert_eq!(held_now(10, 3, 2).unwrap(), 6, "rounded down");
    }

    /// Two purchases, one early and one late, against the raise's total through every settlement: the positions'
    /// parts never add up to more than what the raise holds, and the last month leaves nothing on either side.
    #[test]
    fn the_positions_parts_never_exceed_what_the_raise_holds() {
        for (early, late, term) in [(818_181_818u64, 7u64, 24u32), (1, 3, 60), (999_999_999, 818_181, 37), (5, 5, 2)] {
            let mut total = early; // bought with `term` months left
            let mut months_left = term;
            let mut late_at = None;
            while months_left > 0 {
                if months_left == term / 2 + 1 && late_at.is_none() {
                    total += late; // bought half way
                    late_at = Some(months_left);
                }
                let parts = held_now(early, term, months_left).unwrap()
                    + late_at.map_or(0, |at| held_now(late, at, months_left).unwrap());
                assert!(parts <= total, "{early}/{late}/{term}: parts {parts} > held {total} at {months_left}");
                total -= instalment(total, months_left);
                months_left -= 1;
            }
            assert_eq!(total, 0);
            assert_eq!(held_now(early, term, 0).unwrap() + late_at.map_or(0, |at| held_now(late, at, 0).unwrap()), 0);
        }
    }

    /// The pool's units go first, then the open sale's, then the list's.
    #[test]
    fn a_sale_takes_the_pools_units_then_the_open_sales() {
        assert_eq!(open_sale_units_sold(5 * Q, 2 * Q, 10 * Q), 3 * Q);
        assert_eq!(open_sale_units_sold(2 * Q, 2 * Q, 10 * Q), 0, "all from the pool");
        assert_eq!(open_sale_units_sold(15 * Q, 2 * Q, 10 * Q), 10 * Q, "the rest from the list");
        assert_eq!(open_sale_units_sold(5 * Q, 0, 0), 0, "a launched raise's position");
    }

    /// A fresh open-sale quota sold back forfeits its whole held part; a part of the units, its part rounded down.
    #[test]
    fn a_sale_forfeits_its_units_part_of_the_held_money() {
        assert_eq!(forfeit(818_181, Q, Q).unwrap(), 818_181);
        assert_eq!(forfeit(818_181, Q / 2, Q).unwrap(), 409_090);
        assert_eq!(forfeit(818_181, 2 * Q, Q).unwrap(), 818_181, "never past the units held");
        assert_eq!(forfeit(818_181, Q, 0).unwrap(), 0);
    }
}
