//! On-chain account state. ⚠️ A stored layout is a contract with every account
//! already on chain: new fields take bytes from `reserved`, never reorder.

use anchor_lang::prelude::*;

use crate::raise::accrual;
use crate::raise::checked::{add, sub};
use crate::errors::FanexError;
use crate::raise::instalments;
use crate::raise::pool_math::Pool;

/// Singleton config (PDA: [RAISE_CONFIG_SEED]).
#[account]
#[derive(InitSpace)]
pub struct RaiseConfig {
    /// May update the config and pause. A multisig before mainnet (spec §6.1). Named by the program's
    /// upgrade authority at `initialize_config`, then moved only in two steps (`PendingAdmin`).
    pub admin: Pubkey,
    /// Fanex's server key: co-signs launches, purchases, pool trades and declarations.
    pub attester: Pubkey,
    /// Owner of the USDC account that receives Fanex's fees.
    pub fee_wallet: Pubkey,
    /// The USDC mint. Not updatable: every vault is bound to it.
    pub usdc_mint: Pubkey,
    /// Paid by the creator at launch, USDC base units (USD 5 at launch).
    pub launch_fee: u64,
    /// Fee on every pool trade, kept in the pool for the fans (amended spec D16):
    /// one value for every raise, read at trade time, at most POOL_FEE_MAX_BPS.
    pub pool_fee_bps: u16,
    /// Stops create, buy, declare, the attester's re-declaration and the two
    /// pool trades. Never stops a refund, a payment, a settlement, a claim, a
    /// sweep, a close or the admin's own corrections. Written by the admin
    /// (`set_raise_paused`), and set to `true` by `UsdcConfig.pauser` too
    /// (`usdc_pause_raise`, 2026-11-05), which never unpauses.
    pub paused: bool,
    pub bump: u8,
    /// Room to grow without a layout break (N+3, Rick 2026-11-04): the config is born under
    /// pepper_curve at its own seed, so the room costs nothing to add now and an upgrade later.
    pub reserved: [u8; 128],
}

/// Lifecycle (spec §4.5).
#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, PartialEq, Eq, Debug)]
pub enum RaiseState {
    Raising,
    Refunding,
    Active,
    Closed,
}

/// One price tier: `units` offered at `price` per whole quota, `sold` so far.
#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Tier {
    pub units: u64,
    pub price: u64,
    pub sold: u64,
}

/// One raise (PDA: [RAISE_SEED, creator, raise_id u64 LE]).
#[account]
#[derive(InitSpace)]
pub struct Raise {
    pub creator: Pubkey,
    pub raise_id: u64,
    pub state: RaiseState,

    // ── Parameters, fixed at create ──
    pub share_bps: u16,
    pub term_months: u16,
    pub deadline: i64,
    pub tier_count: u8,
    pub tiers: [Tier; 3],
    /// Quota units at a full raise.
    pub max_units: u64,
    pub min_creator_part: u64,
    /// What fans pay at a full raise (the 110).
    pub fan_max: u64,

    // ── Raising ──
    pub sold_units: u64,
    pub fan_paid: u64,
    pub refunded: u64,

    // ── Active, set at finalize ──
    pub creator_part: u64,
    /// Units that receive payouts: every sold unit (the pool's included) while
    /// active; the fans' only, once the close cancels the pool's.
    pub units_outstanding: u64,
    /// Everything monthly payments and the guarantee credited to the fans'
    /// accumulator; the close measures the rounding remainder against it.
    pub credited_total: u64,
    /// USDC owed per quota unit since the start, scaled by `accrual::ACC_SCALE`.
    pub acc_per_unit: u128,
    pub first_month: u32,
    pub term_end_month: u32,
    pub last_declared_month: u32,
    pub last_finalized_month: u32,
    /// Oldest declared month not fully paid or explicitly written off; `last_declared_month + 1` when none.
    pub oldest_open_month: u32,
    /// The guarantee's USDC as every rule sees it: a counter, not the vault
    /// balance, so USDC sent straight to the vault changes no rule (ruling P3).
    pub guarantee_usdc: u64,
    /// Drawn from the guarantee and not yet rebuilt by the creator.
    pub guarantee_owed: u64,
    pub on_time_streak: u8,
    pub guarantee_released: bool,

    // ── The exit pool (amended spec §3.1), set at finalize ──
    /// The pool's USDC as the price sees it: a counter, not the vault balance.
    pub pool_usdc: u64,
    /// Quota units the pool holds (its own `Position`, owned by this PDA).
    pub pool_units: u64,
    /// The virtual quota reserve that sets the starting price. Fixed at finalize or at a migration, for the raise's
    /// whole life (amended spec §3.1): a migrated raise's open sale never grows it (D27, `pool_aside`).
    pub virtual_units: u64,

    pub finalized_at: i64,
    pub closed_at: i64,

    // ── Bumps ──
    pub bump: u8,
    pub escrow_bump: u8,
    pub guarantee_bump: u8,
    pub pool_bump: u8,
    pub payouts_bump: u8,

    // ── The rent (2026-10-21): three fields taken from `reserved`, which was 128 ──
    /// The wallet that paid `create_raise`'s rent, where every account's rent of
    /// this raise goes back. `Pubkey::default()` on a raise written before
    /// 2026-10-21: its rent stays where it is (`tracks_rent`).
    pub rent_payer: Pubkey,
    /// `Position` accounts of this raise that exist, the pool's own included, plus a migrated
    /// raise's `RaiseMigration` until its last entry is claimed.
    pub open_positions: u32,
    /// `Month` accounts of this raise that exist.
    pub live_months: u16,

    /// Room to grow without a layout break.
    /// Term-month bitmap of explicit write-offs, including zero-due pointer advances (M-01).
    pub written_off_months: u64,
    /// The creator's money the escrow holds because its associated USDC account could not take it when
    /// `finalize` or `close_raise` paid it (owner reassigned, frozen, closed): `pay_creator_unpaid` pays it,
    /// anyone sending it, once that account is the creator's again, and `close_raise_accounts` waits for it
    /// (the internal audit of 2026-11-20, F01). Taken from `reserved` (82 until N+4).
    pub creator_unpaid: u64,
    /// The end of a migrated raise's open sale (the spec 2026-11-29, D17 to D19): until then, and while quotas are
    /// left, `buy_open_quotas` sells them at `FIRST_TIER_PRICE`. Zero on every launched raise and on a migration with
    /// nothing left to sell, so it never sells after its close. Taken from `reserved` (74 until N+5).
    pub sale_end: i64,
    /// The 10 of 110 a migrated raise's open sale paid into the pool's vault, kept beside the curve (the spec
    /// 2026-11-29's D27; Rick, 2026-11-30, «Fuori dalla curva»): never in `pool_usdc` nor `virtual_units`, so no
    /// purchase moves the pool's price, as the amended spec §3.1 has the vault above the counter shared at close and
    /// never priced. Both floors count it with `pool_usdc` (`pool_math::Beside`), a floored sale takes from it in
    /// proportion, and `close_raise` shares it with the vault. Zero on every launched raise. Taken from `reserved`.
    pub pool_aside: u64,
    /// The creator's 90 of 110 of each purchase in a migrated raise's open sale, kept in the escrow and paid by the
    /// month (N+6; the spec 2026-11-30, D30, Rick: «A rate»): each `settle_month` takes `creator_held /
    /// months_to_release()` of it, to the creator for the part of the month it paid and to `pool_aside` for the rest; a
    /// sale of open-sale units moves their part to `pool_aside` (`Position::forfeit_sold`); `close_raise` shares what is
    /// left with the fans. Zero on every launched raise. Taken from `reserved` (58 until N+6).
    pub creator_held: u64,
    pub reserved: [u8; 50],
}

impl Raise {
    /// The exit pool as `pool_math` prices it.
    pub fn pool(&self) -> Pool {
        Pool { usdc: self.pool_usdc, units: self.pool_units, virtual_units: self.virtual_units }
    }

    /// Whether this raise records who paid its rent. One written before
    /// 2026-10-21 carries the default key and counters that never counted: its
    /// counters are left alone, and neither rent instruction accepts it.
    pub fn tracks_rent(&self) -> bool {
        self.rent_payer != Pubkey::default()
    }

    /// A `Position` of this raise was created (not found by `init_if_needed`).
    pub fn count_position_opened(&mut self) -> Result<()> {
        if self.tracks_rent() {
            self.open_positions = self.open_positions.checked_add(1).ok_or_else(|| error!(FanexError::RaiseMathOverflow))?;
        }
        Ok(())
    }

    /// A `Position` of this raise was closed (`close_position`, `refund`).
    pub fn count_position_closed(&mut self) -> Result<()> {
        if self.tracks_rent() {
            self.open_positions = self.open_positions.checked_sub(1).ok_or_else(|| error!(FanexError::RaiseMathOverflow))?;
        }
        Ok(())
    }

    /// A `Month` of this raise was declared.
    pub fn count_month_opened(&mut self) -> Result<()> {
        if self.tracks_rent() {
            self.live_months = self.live_months.checked_add(1).ok_or_else(|| error!(FanexError::RaiseMathOverflow))?;
        }
        Ok(())
    }

    /// A `Month` of this raise was closed (`close_month`).
    pub fn count_month_closed(&mut self) -> Result<()> {
        if self.tracks_rent() {
            self.live_months = self.live_months.checked_sub(1).ok_or_else(|| error!(FanexError::RaiseMathOverflow))?;
        }
        Ok(())
    }

    /// Whether a migrated raise's open sale sells at `now`: active, before its end, quotas left. Once it is over it
    /// never opens again, since nothing lowers `sold_units` and the clock only moves on (the spec 2026-11-29, D21).
    pub fn sale_open(&self, now: i64) -> bool {
        self.state == RaiseState::Active && now < self.sale_end && self.sold_units < self.max_units
    }

    /// The months `creator_held` is still to be released over (N+6, D30): one for each month not yet settled, to the
    /// term's last, since `settle_month` settles every month once and in order. A position's held part is recorded
    /// with it (`Position::held_months`): the months left are the index of the instalments (`instalments`).
    pub fn months_to_release(&self) -> u32 {
        self.term_end_month.saturating_sub(self.last_finalized_month)
    }
}

/// A holding in a raise (PDA: [POSITION_SEED, raise, owner]). The pool's
/// position is owned by the raise PDA itself.
#[account]
#[derive(InitSpace, Default)]
pub struct Position {
    pub raise: Pubkey,
    pub owner: Pubkey,
    pub units: u64,
    pub paid: u64,
    /// Where `units` accrue from: `accrual::entitled_ceil` when the holding
    /// changes (`set_units`), then advanced to `accrual::entitled` by every
    /// settlement that finds something owed (`accrual::settle`).
    pub debt: u128,
    pub pending: u64,
    pub claimed: u64,
    /// Gets the rent back when the position closes.
    pub rent_payer: Pubkey,
    pub bump: u8,
    /// Units of `units` bought from the exit pool and not sold back since (N+3's audit, Rick
    /// 2026-11-04): a sale sells them first, at the curve's price alone, and only the rest, bought in
    /// the raise, at the seller's floor (`pool_math::sell_position`). Taken from `reserved`, 32 then.
    pub from_pool: u64,
    /// Units of `units` bought in a migrated raise's open sale (`buy_open_quotas`) and not sold since. They sell to the
    /// pool like any (the spec 2026-11-30, D29: one quota), after those bought from the pool and before the list's,
    /// and a sale of them forfeits their part of `held` to the pool's aside (`forfeit_sold`). `locked` in N+5, whose
    /// lock D29 lifted, its bytes kept. Taken from `reserved` (24 until N+5).
    pub sale_units: u64,
    /// The creator's part of what `sale_units` cost, still held in the escrow, as it was when `held_months` months were
    /// left to release (`instalments::held_now` brings it to the present). Taken from `reserved` (16 until N+6).
    pub held: u64,
    /// `Raise::months_to_release` when `held` was last recorded.
    pub held_months: u32,
    pub reserved: [u8; 4],
}

impl Position {
    /// Fills an account just created by `init_if_needed`; no-op on an existing
    /// one. True when it filled it: the caller then counts a new position.
    pub fn init_if_new(&mut self, raise: Pubkey, owner: Pubkey, rent_payer: Pubkey, bump: u8) -> bool {
        if self.owner != Pubkey::default() {
            return false;
        }
        self.raise = raise;
        self.owner = owner;
        self.rent_payer = rent_payer;
        self.bump = bump;
        true
    }

    pub fn settle(&mut self, acc: u128) -> Result<()> {
        let (debt, pending) = accrual::settle(self.units, self.debt, self.pending, acc)?;
        self.debt = debt;
        self.pending = pending;
        Ok(())
    }

    /// Settles first, so a change of holding never moves what was already
    /// accrued; the new debt rounds up, so the new holding never collects a
    /// rounding unit it was not paid (`accrual::entitled_ceil`).
    pub fn set_units(&mut self, acc: u128, units: u64) -> Result<()> {
        self.settle(acc)?;
        self.units = units;
        self.debt = accrual::entitled_ceil(units, acc)?;
        Ok(())
    }

    /// A migration entry's units joining the holding (`claim_migrated_position`): settled first, then the units
    /// added with no debt of their own, since they have been outstanding from the migration on, so they collect
    /// every credit the raise made since, however late the claim lands.
    pub fn add_migrated_units(&mut self, acc: u128, units: u64) -> Result<()> {
        self.settle(acc)?;
        self.units = add(self.units, units)?;
        Ok(())
    }

    /// A purchase in the open sale (N+6, D30): `units` join `sale_units`, and the creator's part of their price, `held`,
    /// joins the held part brought to the present, `months_left` the raise's `months_to_release` now.
    pub fn hold(&mut self, months_left: u32, units: u64, held: u64) -> Result<()> {
        let now = instalments::held_now(self.held, self.held_months, months_left)?;
        self.held = add(now, held)?;
        self.held_months = months_left;
        self.sale_units = add(self.sale_units, units)?;
        Ok(())
    }

    /// A sale of `units` to the pool (N+6, D30): the open-sale units among them, after those bought from the pool
    /// (`from_pool` as it was before the sale), leave `sale_units` and forfeit their part of the held money. Returns
    /// those units and that part, which the caller moves from the escrow into the pool's aside.
    pub fn forfeit_sold(&mut self, months_left: u32, units: u64) -> Result<(u64, u64)> {
        let sold = instalments::open_sale_units_sold(units, self.from_pool, self.sale_units);
        let now = instalments::held_now(self.held, self.held_months, months_left)?;
        let lost = instalments::forfeit(now, sold, self.sale_units)?;
        self.held = sub(now, lost)?;
        self.held_months = months_left;
        self.sale_units = sub(self.sale_units, sold)?;
        Ok((sold, lost))
    }

    /// Settles and hands over everything pending: the caller moves that much USDC.
    pub fn take_pending(&mut self, acc: u128) -> Result<u64> {
        self.settle(acc)?;
        let amount = self.pending;
        self.pending = 0;
        self.claimed = add(self.claimed, amount)?;
        Ok(amount)
    }
}

/// One declared month (PDA: [MONTH_SEED, raise, month u32 LE]).
#[account]
#[derive(InitSpace)]
pub struct Month {
    pub raise: Pubkey,
    pub month: u32,
    pub due: u64,
    /// The due is an estimate (YouTube disconnected, video deleted or private).
    pub estimated: bool,
    pub paid: u64,
    /// Paid by the creator before `due_ts`.
    pub paid_on_time: u64,
    pub covered: u64,
    /// Reached the fans' accumulator (after the 3%).
    pub credited: u64,
    pub due_ts: i64,
    pub finalized: bool,
    pub bump: u8,
    /// What the creator's payments into this month refilled the guarantee with (`fund_month` refills it first before
    /// the month's due date): counted with `paid` when its instalment is released (N+6; the ninth internal round's
    /// AN6-F01, Rick, 2026-12-01, «Conta tutto ciò che paga»), so a due paid on time while the guarantee is owed
    /// releases what the same due paid on the due date does. Taken from `reserved` (32 until N+6).
    pub refilled: u64,
    /// Room to grow without a layout break (internal audit of 2026-10-29): added before any `Month`
    /// existed on a cluster (devnet held none on that day, mainnet no program), so no account breaks.
    pub reserved: [u8; 24],
}

/// An admin hand-over in progress (PDA: [PENDING_ADMIN_SEED]; the internal audit of 2026-10-29):
/// `propose_admin` writes it, the proposed key's own `accept_admin` makes it the admin and closes it.
/// Its own account, not fields of `RaiseConfig`: the separate program's devnet config already held its 140 bytes.
#[account]
#[derive(InitSpace)]
pub struct PendingAdmin {
    /// The admin proposed: an account the system program owns, never yet the admin.
    pub admin: Pubkey,
    /// Paid this account's rent; gets it back when the proposal is accepted.
    pub payer: Pubkey,
    pub bump: u8,
}

/// The list a video curve's move into a raise committed to ([RAISE_MIGRATION_SEED, raise]; Rick, 2026-11-25):
/// `migrate_curve_to_raise` writes it with the raise, each holder's `claim_migrated_position` proves its
/// `(index, owner, units)` against `root` and sets its bit, and the claim that sets the last bit closes it, its
/// rent back to `rent_payer`. The list lives off chain, published before the vault signs; the program keeps its
/// root, its size and what was claimed.
#[account]
#[derive(InitSpace)]
pub struct RaiseMigration {
    pub raise: Pubkey,
    /// The `CurveUsdc` the raise came from, and its mint.
    pub curve: Pubkey,
    pub mint: Pubkey,
    /// The root of the sorted-pair keccak256 tree of the list's leaves (`migration::leaf`).
    pub root: [u8; 32],
    /// Entries in the list, 1 to `MAX_MIGRATED_ALLOCATIONS`; indices run 0..allocations.
    pub allocations: u16,
    /// Bit `i` set once entry `i` is claimed.
    pub claimed: u64,
    /// The units the list hands out, `Raise.units_outstanding` at the migration, and those claimed so far.
    pub units_total: u64,
    pub units_claimed: u64,
    pub rent_payer: Pubkey,
    pub bump: u8,
    pub reserved: [u8; 32],
}

impl RaiseMigration {
    /// Every entry's bit, for a list of `allocations` entries.
    pub fn full_map(allocations: u16) -> u64 {
        if allocations as u32 >= u64::BITS {
            u64::MAX
        } else {
            (1u64 << allocations) - 1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change here is a layout break for every account already on chain:
    /// take the bytes from `reserved` instead. Counted by hand, field by field
    /// (Pubkey 32, u128 16, u64/i64 8, u32 4, u16 2, u8/bool/enum 1, [T; n] n x T):
    /// RaiseConfig 4x32 + 8 + 2 + 1 + 1 = 140, then `reserved` 128 (N+3); Raise 425 (297 before the rent fields, then 32 + 4 + 2 + 8 + 8 + 8 + 8 + 8 + 50); Position 177 (… 8 `from_pool`, 8 `sale_units`, 8 `held`, 4 `held_months`, 4 `reserved`);
    /// Month 119 (87, then `reserved` 32, 2026-10-29, of which `refilled` 8 since N+6); PendingAdmin 32 + 32 + 1 = 65.
    #[test]
    fn layouts_are_pinned() {
        assert_eq!(RaiseConfig::INIT_SPACE, 268);
        assert_eq!(Raise::INIT_SPACE, 425);
        assert_eq!(Position::INIT_SPACE, 177);
        assert_eq!(Month::INIT_SPACE, 119);
        assert_eq!(PendingAdmin::INIT_SPACE, 65);
        assert_eq!(RaiseMigration::INIT_SPACE, 219);
    }

    /// A claim landing after a month was credited still collects that month: the migrated units were outstanding
    /// since the migration, unlike units bought later, whose debt starts at the accumulator.
    #[test]
    fn migrated_units_collect_what_accrued_before_their_claim() {
        let acc = accrual::acc_increment(500_000, 1_000_000).unwrap(); // USD 0.50 credited over 1 quota
        let mut late = Position::default();
        late.add_migrated_units(acc, 1_000_000).unwrap();
        late.settle(acc).unwrap();
        assert_eq!(late.pending, 500_000);

        let mut bought = Position::default();
        bought.set_units(acc, 1_000_000).unwrap();
        bought.settle(acc).unwrap();
        assert_eq!(bought.pending, 0);
    }

    #[test]
    fn a_full_claimed_map_has_one_bit_per_entry() {
        assert_eq!(RaiseMigration::full_map(1), 0b1);
        assert_eq!(RaiseMigration::full_map(15), 0x7fff);
        assert_eq!(RaiseMigration::full_map(64), u64::MAX);
    }

    /// `reserved` was appended after `bump`: every field before it keeps its offset (87 bytes, then 32); `refilled`
    /// (N+6) takes its first 8, so a `Month` written before reads it as zero.
    #[test]
    fn the_months_reserved_bytes_follow_its_87() {
        let month = Month {
            raise: Pubkey::new_unique(),
            month: 24_322,
            due: 7,
            estimated: true,
            paid: 1,
            paid_on_time: 1,
            covered: 0,
            credited: 1,
            due_ts: 1_798_502_400,
            finalized: false,
            bump: 254,
            refilled: 0x0102_0304_0506_0708,
            reserved: [0; 24],
        };
        let mut bytes = Vec::new();
        month.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 119);
        assert_eq!(bytes[86], 254, "the bump is still the 87th byte");
        assert_eq!(u64::from_le_bytes(bytes[87..95].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&bytes[95..], &[0u8; 24]);
        let old: Month = AnchorDeserialize::try_from_slice(&[0u8; 119]).unwrap();
        assert_eq!(old.refilled, 0);
    }

    #[test]
    fn set_units_keeps_the_accrued_amount() {
        let mut p = Position { units: 4_000_000, ..Position::default() };
        let acc = crate::raise::accrual::acc_increment(10_000_000, 10_000_000).unwrap();
        p.set_units(acc, 1_000_000).unwrap();
        assert_eq!(p.pending, 4_000_000);
        p.settle(acc).unwrap();
        assert_eq!(p.pending, 4_000_000);
    }

    #[test]
    fn take_pending_hands_over_everything_once() {
        let mut p = Position { units: 4_000_000, ..Position::default() };
        let acc = crate::raise::accrual::acc_increment(10_000_000, 10_000_000).unwrap();
        assert_eq!(p.take_pending(acc).unwrap(), 4_000_000);
        assert_eq!((p.pending, p.claimed), (0, 4_000_000));
        assert_eq!(p.take_pending(acc).unwrap(), 0);
    }

    /// An all-zero `Raise`, as the program read one written before 2026-10-21.
    fn zero_raise() -> Raise {
        AnchorDeserialize::try_from_slice(&[0u8; Raise::INIT_SPACE]).unwrap()
    }

    /// The three rent fields, the write-off bitmap, `creator_unpaid` (N+4), `sale_end` and `pool_aside` (N+5) and
    /// `creator_held` (N+6) took their bytes from `reserved` (128 until 2026-10-21), so the size above and every account
    /// already on chain stayed as they were.
    #[test]
    fn the_rent_fields_took_their_bytes_from_reserved() {
        assert_eq!(32 + 4 + 2 + 8 + 8 + 8 + 8 + 8 + zero_raise().reserved.len(), 128);
    }

    /// `creator_held` sits where the first 8 of N+5's 58 reserved bytes were, at 367 of the data: a `Raise` written
    /// before N+6 reads zero there, so a launched raise holds nothing for its creator.
    #[test]
    fn creator_held_reads_the_first_eight_of_n5_s_reserved_bytes() {
        let mut raise = zero_raise();
        raise.pool_aside = u64::MAX;
        raise.creator_held = 0x0102_0304_0506_0708;
        let mut bytes = Vec::new();
        raise.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 425);
        assert_eq!(&bytes[359..367], &[0xff; 8], "pool_aside ends at 367");
        assert_eq!(u64::from_le_bytes(bytes[367..375].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&bytes[375..], &[0u8; 50]);
        assert_eq!(zero_raise().creator_held, 0);
    }

    /// One month left to release for each month not yet settled, to the term's last; none after it.
    #[test]
    fn the_months_to_release_are_the_months_not_yet_settled() {
        let mut raise = zero_raise();
        raise.term_end_month = 24_335;
        raise.last_finalized_month = 24_311; // the month before a 24-month term's first
        assert_eq!(raise.months_to_release(), 24);
        raise.last_finalized_month = 24_334;
        assert_eq!(raise.months_to_release(), 1);
        raise.last_finalized_month = 24_335;
        assert_eq!(raise.months_to_release(), 0);
        assert_eq!(zero_raise().months_to_release(), 0, "a raise still raising");
    }

    /// `pool_aside` sits where the first 8 of `sale_end`'s 66 reserved bytes were, at 359 of the data: a `Raise`
    /// written before it reads zero there, so a launched raise's floors count nothing beside its curve.
    #[test]
    fn pool_aside_reads_the_first_eight_of_the_reserved_bytes_after_sale_end() {
        let mut raise = zero_raise();
        raise.sale_end = -1;
        raise.pool_aside = 0x0102_0304_0506_0708;
        let mut bytes = Vec::new();
        raise.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 425);
        assert_eq!(&bytes[351..359], &[0xff; 8], "sale_end ends at 359");
        assert_eq!(u64::from_le_bytes(bytes[359..367].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&bytes[367..], &[0u8; 58]);
        assert_eq!(zero_raise().pool_aside, 0);
    }

    /// `sale_end` sits where the first 8 of N+4's 74 reserved bytes were, at 351 of the data: a `Raise` written
    /// before N+5 reads zero there, so no launched or earlier raise ever sells after its close.
    #[test]
    fn sale_end_reads_the_first_eight_of_n4_s_reserved_bytes() {
        let mut raise = zero_raise();
        raise.creator_unpaid = u64::MAX;
        raise.sale_end = 0x0102_0304_0506_0708;
        let mut bytes = Vec::new();
        raise.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 425);
        assert_eq!(&bytes[343..351], &[0xff; 8], "creator_unpaid ends at 351");
        assert_eq!(i64::from_le_bytes(bytes[351..359].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&bytes[359..], &[0u8; 66]);
        assert_eq!(zero_raise().sale_end, 0);
    }

    /// `sale_units` keeps N+5's `locked` bytes, after `from_pool`; `held` and `held_months` follow it in the 16 bytes
    /// reserved until N+6: a position written before reads zeros there, nothing bought in an open sale, nothing held.
    #[test]
    fn sale_units_and_the_held_part_read_the_positions_old_reserved_bytes() {
        let position = Position {
            from_pool: u64::MAX,
            sale_units: 0x0102_0304_0506_0708,
            held: 0x1112_1314_1516_1718,
            held_months: 0x2122_2324,
            ..Position::default()
        };
        let mut bytes = Vec::new();
        position.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 177);
        assert_eq!(&bytes[145..153], &[0xff; 8], "from_pool, after the bump at 144, ends at 153");
        assert_eq!(u64::from_le_bytes(bytes[153..161].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(u64::from_le_bytes(bytes[161..169].try_into().unwrap()), 0x1112_1314_1516_1718);
        assert_eq!(u32::from_le_bytes(bytes[169..173].try_into().unwrap()), 0x2122_2324);
        assert_eq!(&bytes[173..], &[0u8; 4]);
        let old: Position = AnchorDeserialize::try_from_slice(&[0u8; 177]).unwrap();
        assert_eq!((old.sale_units, old.held, old.held_months), (0, 0, 0));
    }

    /// The sale sells while active, before its end, with quotas left; a launched raise (`sale_end` zero) never.
    #[test]
    fn the_sale_is_open_only_while_active_before_its_end_with_quotas_left() {
        let mut raise = zero_raise();
        raise.state = RaiseState::Active;
        raise.max_units = 10;
        raise.sold_units = 4;
        assert!(!raise.sale_open(0), "a launched raise's sale_end is zero");
        raise.sale_end = 100;
        assert!(raise.sale_open(99));
        assert!(!raise.sale_open(100), "over at its end");
        raise.sold_units = 10;
        assert!(!raise.sale_open(50), "over once sold out");
        raise.sold_units = 4;
        raise.state = RaiseState::Closed;
        assert!(!raise.sale_open(50));
    }

    /// D30: two purchases ten months apart are each released over their own months, and a sale forfeits the part of
    /// the units it sells as they stand, the units bought from the pool sold first.
    #[test]
    fn a_position_holds_each_purchase_over_its_own_months_and_a_sale_forfeits_its_part() {
        const Q: u64 = 1_000_000;
        let mut p = Position { units: 4 * Q, from_pool: Q, ..Position::default() };
        p.hold(20, 2 * Q, 1_800_000).unwrap(); // 2 quotas with 20 months left: 0.9 each held
        assert_eq!((p.sale_units, p.held, p.held_months), (2 * Q, 1_800_000, 20));
        // Ten months later half of it is left, and 1 more quota joins with its whole part.
        p.hold(10, Q, 900_000).unwrap();
        assert_eq!((p.sale_units, p.held, p.held_months), (3 * Q, 1_800_000, 10));
        // Five months later 1.2 is left; selling 2 units takes the pool's 1 first, then 1 of the 3 open-sale units.
        assert_eq!(p.forfeit_sold(5, 2 * Q).unwrap(), (Q, 300_000));
        assert_eq!((p.sale_units, p.held, p.held_months), (2 * Q, 600_000, 5));
        // Everything that is left of the open sale's units goes with them.
        p.from_pool = 0;
        assert_eq!(p.forfeit_sold(5, 2 * Q).unwrap(), (2 * Q, 600_000));
        assert_eq!((p.sale_units, p.held), (0, 0));
        // A launched raise's position forfeits nothing.
        let mut launched = Position { units: 3 * Q, ..Position::default() };
        assert_eq!(launched.forfeit_sold(7, 3 * Q).unwrap(), (0, 0));
    }

    /// `creator_unpaid` sits where the first 8 of the old 82 reserved bytes were: at 343 of the data,
    /// after the write-off bitmap, so a `Raise` written before N+4 reads it as zero and every other
    /// field keeps its offset.
    #[test]
    fn creator_unpaid_reads_the_first_eight_of_the_old_reserved_bytes() {
        let mut raise = zero_raise();
        raise.written_off_months = u64::MAX;
        raise.creator_unpaid = 0x0102_0304_0506_0708;
        let mut bytes = Vec::new();
        raise.serialize(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 425);
        assert_eq!(&bytes[335..343], &[0xff; 8], "the bitmap ends at 343");
        assert_eq!(u64::from_le_bytes(bytes[343..351].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&bytes[351..], &[0u8; 74]);
        // An account from before N+4, its reserved bytes all zero, owes the creator nothing.
        assert_eq!(zero_raise().creator_unpaid, 0);
    }

    #[test]
    fn init_if_new_says_whether_it_initialised() {
        let mut p = Position::default();
        let (raise, owner, payer) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());
        assert!(p.init_if_new(raise, owner, payer, 7));
        assert_eq!((p.raise, p.owner, p.rent_payer, p.bump), (raise, owner, payer, 7));
        // Found, not created: nothing changes, and the caller counts nothing.
        assert!(!p.init_if_new(raise, Pubkey::new_unique(), Pubkey::new_unique(), 1));
        assert_eq!((p.owner, p.rent_payer, p.bump), (owner, payer, 7));
    }

    #[test]
    fn the_counters_move_only_on_a_raise_that_records_its_rent_payer() {
        let mut old = zero_raise();
        assert!(!old.tracks_rent());
        old.count_position_opened().unwrap();
        old.count_month_opened().unwrap();
        // A close on a raise from before the upgrade never underflows: the counters are left alone.
        old.count_position_closed().unwrap();
        old.count_month_closed().unwrap();
        assert_eq!((old.open_positions, old.live_months), (0, 0));

        let mut raise = zero_raise();
        raise.rent_payer = Pubkey::new_unique();
        assert!(raise.tracks_rent());
        raise.count_position_opened().unwrap();
        raise.count_position_opened().unwrap();
        raise.count_month_opened().unwrap();
        assert_eq!((raise.open_positions, raise.live_months), (2, 1));
        raise.count_position_closed().unwrap();
        raise.count_month_closed().unwrap();
        assert_eq!((raise.open_positions, raise.live_months), (1, 0));
        // One close too many is a fault, never a wrap.
        assert!(raise.count_month_closed().is_err());
    }

    /// Review Focus 2: twelve holders and the pool pass units around between
    /// credits, as pool trades do. Whatever the order, everything they are owed
    /// plus the remainder the close shares out never exceeds what was credited.
    /// (With the new debt rounded down instead of up, 13 of these 64 seeds
    /// overpay, by up to 17 base units.)
    #[test]
    fn transfers_never_overpay() {
        use crate::raise::accrual::{acc_increment, rounding_remainder};
        const Q: u64 = 1_000_000;
        for start in 1..=64u64 {
            let mut seed = start;
            let mut next = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                seed >> 33
            };
            let mut holders: Vec<Position> =
                (0..12).map(|_| Position { units: 1 + next() % (50 * Q), ..Position::default() }).collect();
            let total: u64 = holders.iter().map(|p| p.units).sum();
            holders.push(Position::default()); // the pool
            let (mut acc, mut credited) = (0u128, 0u64);
            for _ in 0..80 {
                let credit = 1 + next() % 5_000_000_000;
                acc += acc_increment(credit, total).unwrap();
                credited += credit;
                for _ in 0..6 {
                    let from = (next() % 13) as usize;
                    let to = (next() % 13) as usize;
                    if from == to || holders[from].units == 0 {
                        continue;
                    }
                    let moved = 1 + next() % holders[from].units;
                    let left = holders[from].units - moved;
                    holders[from].set_units(acc, left).unwrap();
                    let held = holders[to].units + moved;
                    holders[to].set_units(acc, held).unwrap();
                }
            }
            let mut owed = rounding_remainder(credited, total, acc).unwrap() as u128;
            for p in holders.iter_mut() {
                p.settle(acc).unwrap();
                owed += p.pending as u128;
            }
            assert!(owed <= credited as u128, "seed {start}: owed {owed} > credited {credited}");
        }
    }
}
