//! A video curve's move into a raise (Rick, 2026-11-25; docs/superpowers/specs/2026-11-25-video-curves-to-raise-design.md
//! §5). A raise sells every quota at one price; on the curve a late buyer paid more per token. So the curve's
//! holders become the raise's fans with the quotas their money bought: one unit per µUSDC paid for what each held
//! at the snapshot, the list computed off chain and committed here by its root.
//!
//! - `migrate_curve_to_raise`, the vault's (both `UsdcConfig.admin` and `RaiseConfig.admin`): a paused video curve
//!   in Bonding becomes an active raise in one instruction. The curve's cash funds the guarantee (5 of every 110)
//!   and the exit pool, the rest of it into the pool too (Rick: «Nel pool dei fan»); the creator keeps what the
//!   curve already paid it, its part of a raise, and Fanex's 5 of 110 is not taken again. The curve's phase turns
//!   to `PHASE_MIGRATED_TO_RAISE`, which every swap and graduation refuses. The vault signs the raise's last month,
//!   the token's (D4), never a term: executed later than its list was computed for, the raise pays fewer months to
//!   the same end, and under 24 the migration is refused (2026-11-26).
//! - N+5 (the spec 2026-11-29): the raise keeps selling to its token's objective, `max_units` above the list's units
//!   and a sale ending at the token's end (`buy_open_quotas`, open_sale.rs), and the creator is paid first what its
//!   split would have taken on the curve's buys after its creator raise closed (D22). Since the eighth internal round
//!   (2026-11-30) the program holds the terms to D18 and D19 itself: `max_units` keeps each list quota's yield at the
//!   curve's share today, and the sale ends exactly at the token's end.
//! - `claim_migrated_position`, anyone's (the keeper sends them): an entry proved against the root gives its owner
//!   its units, once.
//!
//! The one raise handler that takes the curves' `UsdcConfig` and a `CurveUsdc`: it reads the config's admin, never a
//! pause flag of either side, and writes only the curve it migrates (lib/solana/curve-admin-rules.test.ts).

use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::constants::{CURVE_SEED, FAN_LED_PLACEHOLDER_SEED, PHASE_BONDING, PHASE_MIGRATED_TO_RAISE, USDC_CONFIG_SEED, USDC_VAULT_SEED};
use crate::errors::FanexError;
use crate::raise::calendar::{first_paying_month, month_start_ts};
use crate::raise::checked::{add, mul_div, sub};
use crate::raise::constants::*;
use crate::raise::events::{CreatorPaymentDeferred, CurveMigratedToRaise, MigratedPositionClaimed};
use crate::raise::instructions::finalize::creator_destination;
use crate::raise::migration;
use crate::raise::money::close_split;
use crate::raise::pool_math::virtual_units_for;
use crate::raise::state::*;
use crate::raise::transfer::usdc_transfer;
use crate::state::{CurveUsdc, UsdcConfig};

/// The terms the vault signs: the raise's id from the app's sequence, the share agreed with the creator, the raise's
/// last month, and the list's size, units and root.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct MigrateCurveParams {
    pub raise_id: u64,
    pub share_bps: u16,
    /// The month index of the raise's last paying month: the token's last month, its launch's month plus the duration
    /// it launched with (D4). The term is counted back from it to the month after the one the vault executes in, so a
    /// proposal executed late pays fewer months and never runs past the token's end (a Squads v4 proposal has no expiry);
    /// one that would leave fewer than `TERM_MONTHS_MIN` is refused (2026-11-26, the first round's review).
    pub term_end_month: u32,
    /// Every unit the list hands out: one per µUSDC paid, at the raise's `FIRST_TIER_PRICE` a quota.
    pub units_total: u64,
    pub allocations: u16,
    pub root: [u8; 32],
    /// The quotas of a full raise, `ceil(units_total × share_bps / the curve's share today)`, so each list quota keeps
    /// the yield it had on the curve (the spec 2026-11-29, D18: a share of 9,400, the 94% a curve pays at its
    /// objective); the program refuses any other (the eighth internal round). At least `units_total`; equal, at
    /// today's share, sells nothing after.
    pub max_units: u64,
    /// The end of the open sale (D19): zero when `max_units == units_total`, otherwise the first second of the month
    /// after `term_end_month`, the token's end, and no other (the eighth internal round).
    pub sale_end: i64,
    /// What the creator's split would have paid on the curve's buys after its creator raise closed, its own excluded
    /// (D22), paid out of the cash before the guarantee and the pool.
    pub to_creator: u64,
}

#[derive(Accounts)]
#[instruction(params: MigrateCurveParams)]
pub struct MigrateCurveToRaise<'info> {
    /// Pays every new account's rent and gets it back as they close.
    #[account(mut)]
    pub payer: Signer<'info>,

    /// The admin of both sides, the upgrade Squad's vault on mainnet.
    #[account(
        address = config.admin @ FanexError::RaiseUnauthorized,
        constraint = admin.key() == usdc_config.admin @ FanexError::RaiseUnauthorized
    )]
    pub admin: Signer<'info>,

    #[account(seeds = [RAISE_CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, RaiseConfig>>,

    #[account(
        seeds = [USDC_CONFIG_SEED],
        bump = usdc_config.bump,
        constraint = usdc_config.usdc_mint == config.usdc_mint @ FanexError::RaiseAccountMismatch
    )]
    pub usdc_config: Box<Account<'info, UsdcConfig>>,

    #[account(address = config.usdc_mint @ FanexError::RaiseAccountMismatch)]
    pub usdc_mint: Box<Account<'info, Mint>>,

    /// A `CurveUsdc` by its type and seeds: a SOL `Curve` is refused by its discriminator.
    #[account(mut, seeds = [CURVE_SEED, curve.mint.as_ref()], bump = curve.bump)]
    pub curve: Box<Account<'info, CurveUsdc>>,

    #[account(
        mut,
        seeds = [USDC_VAULT_SEED, curve.mint.as_ref()],
        bump = curve.usdc_vault_bump,
        token::mint = usdc_mint
    )]
    pub curve_usdc_vault: Box<Account<'info, TokenAccount>>,

    #[account(
        init,
        payer = payer,
        space = 8 + Raise::INIT_SPACE,
        seeds = [RAISE_SEED, curve.creator.as_ref(), &params.raise_id.to_le_bytes()],
        bump
    )]
    pub raise: Box<Account<'info, Raise>>,

    #[account(init, payer = payer, seeds = [ESCROW_SEED, raise.key().as_ref()], bump, token::mint = usdc_mint, token::authority = raise)]
    pub escrow: Box<Account<'info, TokenAccount>>,

    #[account(init, payer = payer, seeds = [GUARANTEE_SEED, raise.key().as_ref()], bump, token::mint = usdc_mint, token::authority = raise)]
    pub guarantee_vault: Box<Account<'info, TokenAccount>>,

    #[account(init, payer = payer, seeds = [POOL_SEED, raise.key().as_ref()], bump, token::mint = usdc_mint, token::authority = raise)]
    pub pool_vault: Box<Account<'info, TokenAccount>>,

    #[account(init, payer = payer, seeds = [PAYOUTS_SEED, raise.key().as_ref()], bump, token::mint = usdc_mint, token::authority = raise)]
    pub payouts_vault: Box<Account<'info, TokenAccount>>,

    /// The pool's own position, owned by the raise PDA itself, as `finalize` opens it.
    #[account(
        init,
        payer = payer,
        space = 8 + Position::INIT_SPACE,
        seeds = [POSITION_SEED, raise.key().as_ref(), raise.key().as_ref()],
        bump
    )]
    pub pool_position: Box<Account<'info, Position>>,

    #[account(
        init,
        payer = payer,
        space = 8 + RaiseMigration::INIT_SPACE,
        seeds = [RAISE_MIGRATION_SEED, raise.key().as_ref()],
        bump
    )]
    pub migration: Box<Account<'info, RaiseMigration>>,

    /// CHECK: read by hand, its address bound by `creator_destination` to the creator's associated USDC account.
    /// D22's payment lands there when it can take one, or stays in the escrow as `creator_unpaid`, so nothing the
    /// creator or a freeze does to it can stop the migration.
    #[account(mut)]
    pub creator_usdc: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

pub fn migrate_curve_to_raise(ctx: Context<MigrateCurveToRaise>, params: MigrateCurveParams) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let placeholder = Pubkey::find_program_address(&[FAN_LED_PLACEHOLDER_SEED], &crate::ID).0;
    {
        let curve = &ctx.accounts.curve;
        // A video curve (its creator's raise split), still trading, held still for the snapshot, with a creator
        // of its own to pay the months.
        require!(
            curve.phase == PHASE_BONDING && curve.paused && curve.creator_split_bps > 0 && curve.creator != placeholder,
            FanexError::CurveNotMigratable
        );
    }
    // The raise pays from the month after the migration's to the token's last month, whenever the vault executes: the
    // term is what is left of it, held to a launch's 24 to 60 months.
    let first_month = first_paying_month(now, now)?;
    let term_months = params
        .term_end_month
        .checked_sub(first_month)
        .and_then(|months| months.checked_add(1))
        .and_then(|months| u16::try_from(months).ok())
        .filter(|months| (TERM_MONTHS_MIN..=TERM_MONTHS_MAX).contains(months))
        .ok_or(FanexError::MigrationListInvalid)?;
    require!(
        (SHARE_BPS_MIN..=SHARE_BPS_MAX).contains(&params.share_bps)
            && (1..=MAX_MIGRATED_ALLOCATIONS).contains(&params.allocations)
            && params.units_total > 0
            && params.max_units >= params.units_total,
        FanexError::MigrationListInvalid
    );
    // Each list quota keeps the monthly yield it had on the curve (the spec's D18; the eighth internal round's AN5-F02): a
    // full raise paying `share_bps` counts `ceil(units_total x share_bps / the curve's share today)` quotas, so a share
    // signed beside other quotas (today's beside D18's, which would pay the list an eighth of its due for good) is
    // refused, whatever tool built the terms.
    let share_today = migration::share_today_bps(ctx.accounts.curve.creator_received_usdc, ctx.accounts.curve.creator_target_usdc)?;
    require!(
        params.max_units == migration::full_raise_units(params.units_total, params.share_bps, share_today)?,
        FanexError::MigrationListInvalid
    );
    // The open sale (D19): none with nothing left to sell; otherwise to the token's end, the first second of the month
    // after its last (Rick, 2026-11-29: «impostiamo le scadenze di tutti i tokens come sono»), and no other end. The
    // term check above puts that end two years ahead at least.
    let token_end = params
        .term_end_month
        .checked_add(1)
        .map(month_start_ts)
        .ok_or(FanexError::MigrationListInvalid)?;
    let sale_end = if params.max_units == params.units_total { 0 } else { token_end };
    require!(params.sale_end == sale_end, FanexError::MigrationListInvalid);

    // What the units would have cost in the raise: the money the split is taken from.
    let fan_paid = mul_div(params.units_total, FIRST_TIER_PRICE, QUOTA_UNITS)?;
    let fan_max = mul_div(params.max_units, FIRST_TIER_PRICE, QUOTA_UNITS)?;
    let split = close_split(fan_paid)?;
    let cash = ctx.accounts.curve.real_usdc_reserves;
    // D22's payment comes first, then the guarantee and the pool's 10 of 110 must still be covered.
    require!(cash >= add(add(params.to_creator, split.to_guarantee)?, split.to_pool)?, FanexError::MigrationCashShort);
    let pool_usdc = sub(sub(cash, params.to_creator)?, split.to_guarantee)?;
    let virtual_units = virtual_units_for(pool_usdc, params.units_total, fan_paid)?;
    let creator_payable = creator_destination(
        &ctx.accounts.creator_usdc.to_account_info(),
        &ctx.accounts.curve.creator,
        &ctx.accounts.usdc_mint.key(),
    )?;

    // The curve's whole vault leaves it: the creator's part of the buys after its raise closed (D22), to its account
    // or kept in the escrow; the guarantee's part; then everything else into the pool. USDC sent to the vault outside
    // its counter lands in the pool's vault outside `pool_usdc`, shared at close as any such USDC is.
    let mint = ctx.accounts.curve.mint;
    let curve_bump = ctx.accounts.curve.bump;
    let curve_seeds: &[&[&[u8]]] = &[&[CURVE_SEED, mint.as_ref(), &[curve_bump]]];
    let token_program = ctx.accounts.token_program.to_account_info();
    let usdc_mint = ctx.accounts.usdc_mint.to_account_info();
    let curve_vault = ctx.accounts.curve_usdc_vault.to_account_info();
    let curve_authority = ctx.accounts.curve.to_account_info();
    let vault_balance = ctx.accounts.curve_usdc_vault.amount;
    let creator_destination_account =
        if creator_payable { ctx.accounts.creator_usdc.to_account_info() } else { ctx.accounts.escrow.to_account_info() };
    let deferred = if creator_payable { 0 } else { params.to_creator };
    usdc_transfer(&token_program, &usdc_mint, &curve_vault, &creator_destination_account, &curve_authority, params.to_creator, curve_seeds)?;
    usdc_transfer(&token_program, &usdc_mint, &curve_vault, &ctx.accounts.guarantee_vault.to_account_info(), &curve_authority, split.to_guarantee, curve_seeds)?;
    usdc_transfer(
        &token_program,
        &usdc_mint,
        &curve_vault,
        &ctx.accounts.pool_vault.to_account_info(),
        &curve_authority,
        sub(sub(vault_balance, params.to_creator)?, split.to_guarantee)?,
        curve_seeds,
    )?;

    let creator = ctx.accounts.curve.creator;
    {
        let curve = &mut ctx.accounts.curve;
        curve.phase = PHASE_MIGRATED_TO_RAISE;
        curve.real_usdc_reserves = 0;
    }

    let raise_key = ctx.accounts.raise.key();
    let payer = ctx.accounts.payer.key();
    ctx.accounts.pool_position.init_if_new(raise_key, raise_key, payer, ctx.bumps.pool_position);

    let raise = &mut ctx.accounts.raise;
    raise.creator = creator;
    raise.raise_id = params.raise_id;
    raise.state = RaiseState::Active;
    raise.share_bps = params.share_bps;
    raise.term_months = term_months;
    raise.deadline = now;
    raise.tier_count = 1;
    // One tier at USD 1 a quota: the list's quotas sold, the rest for the open sale (D17).
    raise.tiers[0] = Tier { units: params.max_units, price: FIRST_TIER_PRICE, sold: params.units_total };
    raise.max_units = params.max_units;
    raise.min_creator_part = 0;
    raise.fan_max = fan_max;
    raise.sale_end = params.sale_end;
    raise.creator_unpaid = deferred;
    raise.sold_units = params.units_total;
    raise.fan_paid = fan_paid;
    raise.creator_part = split.creator_part;
    raise.units_outstanding = params.units_total;
    raise.first_month = first_month;
    raise.term_end_month = params.term_end_month;
    raise.last_declared_month = first_month - 1;
    raise.last_finalized_month = first_month - 1;
    raise.oldest_open_month = first_month;
    raise.guarantee_usdc = split.to_guarantee;
    raise.pool_usdc = pool_usdc;
    raise.pool_units = 0;
    raise.virtual_units = virtual_units;
    raise.finalized_at = now;
    raise.bump = ctx.bumps.raise;
    raise.escrow_bump = ctx.bumps.escrow;
    raise.guarantee_bump = ctx.bumps.guarantee_vault;
    raise.pool_bump = ctx.bumps.pool_vault;
    raise.payouts_bump = ctx.bumps.payouts_vault;
    raise.rent_payer = payer;
    raise.count_position_opened()?;
    // The record counts as an open account until its last entry is claimed, so `raise_finished` waits for the whole
    // list: an entry never claimed would otherwise let `close_raise_accounts` sweep what its units earned to the fee
    // wallet and leave the record's rent behind (the internal audit of 2026-11-26, AM2-F01).
    raise.count_position_opened()?;

    let record = &mut ctx.accounts.migration;
    record.raise = raise_key;
    record.curve = ctx.accounts.curve.key();
    record.mint = mint;
    record.root = params.root;
    record.allocations = params.allocations;
    record.claimed = 0;
    record.units_total = params.units_total;
    record.units_claimed = 0;
    record.rent_payer = payer;
    record.bump = ctx.bumps.migration;

    emit!(CurveMigratedToRaise {
        raise: raise_key,
        curve: record.curve,
        mint,
        creator,
        raise_id: params.raise_id,
        share_bps: params.share_bps,
        term_months,
        first_month,
        units_total: params.units_total,
        fan_paid,
        guarantee_usdc: split.to_guarantee,
        pool_usdc,
        virtual_units,
        allocations: params.allocations,
        max_units: params.max_units,
        sale_end: params.sale_end,
        to_creator: params.to_creator,
    });
    if deferred > 0 {
        emit!(CreatorPaymentDeferred { raise: raise_key, amount: deferred, creator_unpaid: deferred });
    }
    Ok(())
}

#[derive(Accounts)]
#[instruction(index: u16, owner: Pubkey)]
pub struct ClaimMigratedPosition<'info> {
    /// Pays a new position's rent, which `close_position` returns to it.
    #[account(mut)]
    pub payer: Signer<'info>,

    #[account(mut)]
    pub raise: Box<Account<'info, Raise>>,

    #[account(
        mut,
        seeds = [RAISE_MIGRATION_SEED, raise.key().as_ref()],
        bump = migration.bump,
        has_one = raise @ FanexError::RaiseAccountMismatch
    )]
    pub migration: Box<Account<'info, RaiseMigration>>,

    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + Position::INIT_SPACE,
        seeds = [POSITION_SEED, raise.key().as_ref(), owner.as_ref()],
        bump
    )]
    pub position: Box<Account<'info, Position>>,

    /// CHECK: where the record's rent goes when the claim that sets its last bit closes it; bound to its payer.
    #[account(mut, address = migration.rent_payer @ FanexError::RaiseAccountMismatch)]
    pub migration_rent_payer: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

/// Entry `index` of the raise's list, `(owner, units)`, proved against its root: the owner's position gets the
/// units, once. Anyone may send it; the units can only reach the owner the list names. Not stopped by the pause,
/// like `claim`: it moves no money, only who holds the units the raise already counts.
pub fn claim_migrated_position(
    ctx: Context<ClaimMigratedPosition>,
    index: u16,
    owner: Pubkey,
    units: u64,
    proof: Vec<[u8; 32]>,
) -> Result<()> {
    let raise_key = ctx.accounts.raise.key();
    require!(
        matches!(ctx.accounts.raise.state, RaiseState::Active | RaiseState::Closed),
        FanexError::NotActive
    );
    // The pool's own position is the raise's; no entry can name it, nor the keyless default.
    require!(owner != raise_key && owner != Pubkey::default(), FanexError::RaiseAccountMismatch);
    let record = &ctx.accounts.migration;
    require!(index < record.allocations && proof.len() <= MAX_MIGRATION_PROOF && units > 0, FanexError::MigrationListInvalid);
    let bit = 1u64 << index;
    require!(record.claimed & bit == 0, FanexError::MigrationAlreadyClaimed);
    require!(
        migration::verify(&proof, record.root, migration::leaf(&raise_key, index, &owner, units)),
        FanexError::MigrationProofInvalid
    );

    let created = ctx.accounts.position.init_if_new(raise_key, owner, ctx.accounts.payer.key(), ctx.bumps.position);
    if created {
        ctx.accounts.raise.count_position_opened()?;
    }
    let acc = ctx.accounts.raise.acc_per_unit;
    let position = &mut ctx.accounts.position;
    position.add_migrated_units(acc, units)?;
    position.paid = add(position.paid, mul_div(units, FIRST_TIER_PRICE, QUOTA_UNITS)?)?;

    let record = &mut ctx.accounts.migration;
    record.claimed |= bit;
    record.units_claimed = add(record.units_claimed, units)?;
    require!(record.units_claimed <= record.units_total, FanexError::MigrationListInvalid);
    let done = record.claimed == RaiseMigration::full_map(record.allocations);

    emit!(MigratedPositionClaimed { raise: raise_key, owner, index, units });
    if done {
        ctx.accounts.raise.count_position_closed()?;
        ctx.accounts.migration.close(ctx.accounts.migration_rent_payer.to_account_info())?;
    }
    Ok(())
}
