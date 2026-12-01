//! Events, one per state change an indexer has to see.

use anchor_lang::prelude::*;

#[event]
pub struct RaiseCreated {
    pub raise: Pubkey,
    pub creator: Pubkey,
    pub raise_id: u64,
    pub fan_max: u64,
    pub creator_max: u64,
    pub deadline: i64,
}

#[event]
pub struct RaiseCancelled {
    pub raise: Pubkey,
}

#[event]
pub struct QuotasBought {
    pub raise: Pubkey,
    pub buyer: Pubkey,
    pub units: u64,
    pub cost: u64,
}

/// On success `pool_usdc` and `virtual_units` open the exit pool; both are zero
/// when the raise turns to refunding.
#[event]
pub struct RaiseFinalized {
    pub raise: Pubkey,
    pub succeeded: bool,
    pub fan_paid: u64,
    pub creator_part: u64,
    pub pool_usdc: u64,
    pub virtual_units: u64,
}

#[event]
pub struct Refunded {
    pub raise: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
}

#[event]
pub struct MonthDeclared {
    pub raise: Pubkey,
    pub month: u32,
    pub due: u64,
    pub estimated: bool,
}

/// `month == u32::MAX` marks a `fund_direct` payment.
#[event]
pub struct MonthFunded {
    pub raise: Pubkey,
    pub month: u32,
    pub gross: u64,
    pub fee: u64,
    pub credit: u64,
}

#[event]
pub struct MonthSettled {
    pub raise: Pubkey,
    pub month: u32,
    pub covered: u64,
    pub on_time: bool,
}

#[event]
pub struct GuaranteeReplenished {
    pub raise: Pubkey,
    pub amount: u64,
}

#[event]
pub struct GuaranteeReleased {
    pub raise: Pubkey,
    pub amount: u64,
}

#[event]
pub struct Claimed {
    pub raise: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
}

/// The pool's own payouts moved into the pool; `pool_usdc` is the counter after.
#[event]
pub struct PoolEarningsSwept {
    pub raise: Pubkey,
    pub amount: u64,
    pub pool_usdc: u64,
}

/// `pool_usdc` and `pool_units` are the pool after the trade: with
/// `Raise.virtual_units` they give the new price.
#[event]
pub struct SoldToPool {
    pub raise: Pubkey,
    pub seller: Pubkey,
    pub units: u64,
    pub gross: u64,
    pub fee: u64,
    pub net: u64,
    pub pool_usdc: u64,
    pub pool_units: u64,
}

#[event]
pub struct BoughtFromPool {
    pub raise: Pubkey,
    pub buyer: Pubkey,
    pub units: u64,
    pub gross: u64,
    pub fee: u64,
    pub cost: u64,
    pub pool_usdc: u64,
    pub pool_units: u64,
}

/// `distributed` went to the quotas fans still hold (the pool's USDC and the
/// rounding remainder); `to_creator` is the same money when the pool held
/// every quota.
#[event]
pub struct RaiseClosed {
    pub raise: Pubkey,
    pub distributed: u64,
    pub to_creator: u64,
    pub guarantee_returned: u64,
}

/// A finished month's account closed; `lamports` went back to the raise's rent payer.
#[event]
pub struct MonthClosed {
    pub raise: Pubkey,
    pub month: u32,
    pub lamports: u64,
}

/// Extinguished debt, never a payment. The full financial snapshot survives the month's later close.
#[event]
pub struct MonthWrittenOff {
    pub raise: Pubkey,
    pub month: u32,
    pub due: u64,
    pub paid: u64,
    pub paid_on_time: u64,
    pub covered: u64,
    pub written_off: u64,
}

/// The `Raise` and its four vaults closed. `leftover_usdc` was in the vaults (rounding dust, USDC sent
/// to one straight) and went to the fee wallet; `lamports` is every account's rent, back to the
/// raise's rent payer.
#[event]
pub struct RaiseAccountsClosed {
    pub raise: Pubkey,
    pub leftover_usdc: u64,
    pub lamports: u64,
}

/// `finalize` or `close_raise` owed the creator `amount` and its associated USDC account could not take
/// it (its owner reassigned, frozen, closed): the amount stays in, or moved into, the escrow, and
/// `creator_unpaid` is everything the escrow now holds for the creator (N+4; the internal audit of
/// 2026-11-20, F01). `RaiseFinalized` and `RaiseClosed` still say what the creator was owed.
#[event]
pub struct CreatorPaymentDeferred {
    pub raise: Pubkey,
    pub amount: u64,
    pub creator_unpaid: u64,
}

/// `pay_creator_unpaid` moved `amount`, the whole of `Raise.creator_unpaid`, from the escrow into the
/// creator's associated USDC account.
#[event]
pub struct CreatorUnpaidPaid {
    pub raise: Pubkey,
    pub creator: Pubkey,
    pub amount: u64,
}

/// `migrate_curve_to_raise` handed the video curve at `curve` (its `mint`) to `raise`, already active: the curve's cash
/// moved into the guarantee (`guarantee_usdc`) and the exit pool (`pool_usdc`, the curve's surplus included, so
/// `virtual_units` deepens it at the average price), and `allocations` holders' `units_total` committed by the root
/// its `RaiseMigration` record holds (Rick, 2026-11-25). `term_months` is counted from `first_month` to the last month
/// the vault signed, the token's last (2026-11-26).
#[event]
pub struct CurveMigratedToRaise {
    pub raise: Pubkey,
    pub curve: Pubkey,
    pub mint: Pubkey,
    pub creator: Pubkey,
    pub raise_id: u64,
    pub share_bps: u16,
    pub term_months: u16,
    pub first_month: u32,
    pub units_total: u64,
    pub fan_paid: u64,
    pub guarantee_usdc: u64,
    pub pool_usdc: u64,
    pub virtual_units: u64,
    pub allocations: u16,
    /// The quotas at a full raise and the end of its open sale (N+5): `units_total` and zero when nothing is sold after.
    pub max_units: u64,
    pub sale_end: i64,
    /// The creator's part of the curve's buys after its creator raise closed, paid out of the cash (the spec
    /// 2026-11-29, D22); kept in the escrow as `creator_unpaid` when its account could not take it.
    pub to_creator: u64,
}

/// `buy_open_quotas`: a purchase in a migrated raise's open sale, split as a close splits what fans paid, the creator's
/// part held in the escrow for its instalments (N+6, D30).
#[event]
pub struct OpenQuotasBought {
    pub raise: Pubkey,
    pub buyer: Pubkey,
    pub units: u64,
    pub cost: u64,
    /// The creator's 90 of 110, added to `Raise.creator_held` and the buyer's `Position.held` (`to_creator` and a
    /// `deferred` part in N+5, which paid it at once).
    pub held: u64,
    pub to_fanex: u64,
    pub to_guarantee: u64,
    pub to_pool: u64,
}

/// `settle_month` took `instalment` out of `Raise.creator_held` for `month` (N+6; the spec 2026-11-30, D30): `to_creator`
/// for the part of the month the creator paid, of which `deferred` stayed in the escrow as `creator_unpaid` because
/// its account could not take it, and `to_fans` into the pool's vault beside the curve (`pool_aside`). At the close
/// (`month` `CLOSE_MONTH`) what was still held: to the fans' quotas, or to the creator when no fan holds one.
/// `creator_held` is what is left.
#[event]
pub struct InstalmentReleased {
    pub raise: Pubkey,
    pub month: u32,
    pub instalment: u64,
    pub to_creator: u64,
    pub to_fans: u64,
    pub deferred: u64,
    pub creator_held: u64,
}

/// `sell_to_pool` sold `sale_units` units `seller` had bought in the open sale, and their part of the creator's held
/// money, `amount`, moved from the escrow into the pool's vault beside the curve (N+6, D30). `creator_held` and
/// `pool_aside` are the raise's after it.
#[event]
pub struct InstalmentsForfeited {
    pub raise: Pubkey,
    pub seller: Pubkey,
    pub sale_units: u64,
    pub amount: u64,
    pub creator_held: u64,
    pub pool_aside: u64,
}

/// `claim_migrated_position` gave `owner` the `units` of entry `index` of the raise's migration list.
#[event]
pub struct MigratedPositionClaimed {
    pub raise: Pubkey,
    pub owner: Pubkey,
    pub index: u16,
    pub units: u64,
}
