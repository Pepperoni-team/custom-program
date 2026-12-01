//! The end of a raise (amended spec §4). It closes once the term is over (the
//! last month declared and due, or 90 days after that due date whatever was
//! declared) and the guarantee has been spent on any arrears; no cap ends it
//! earlier. The pool's quotas are cancelled; its USDC (the counter plus
//! whatever the vault holds above it, a migrated raise's open-sale aside
//! included, D27) and the payouts vault's rounding
//! remainder are shared among the quotas fans still hold, or go to the creator
//! when the pool holds every quota; the guarantee left goes to the creator.
//! Arrears stay payable after close while quotas remain; with no quotas, explicit
//! write-offs retire the debt. Once no month is left, any fan's position
//! closes with everything it is owed.
//!
//! Since N+4 (the internal audit of 2026-11-20, F01) the close never depends on
//! the creator's USDC account: what goes to the creator is paid into it when it
//! can take a payment, and otherwise moved into the escrow and added to
//! `Raise.creator_unpaid`, for `pay_creator_unpaid`.
//!
//! Since N+6 (the spec 2026-11-30, D30) a migrated raise whose open sale holds
//! the creator's instalments closes only once every declared month is settled
//! (`MonthsUnsettled`), each settlement deciding whose its instalment is; what is
//! still held then, the instalments of months never declared, is shared with the
//! pool's USDC, or paid to the creator when no fan holds a quota.

use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::raise::accrual::{acc_increment, rounding_remainder};
use crate::raise::checked::{add, sub};
use crate::raise::constants::*;
use crate::errors::FanexError;
use crate::raise::events::{Claimed, CreatorPaymentDeferred, InstalmentReleased, RaiseClosed};
use crate::raise::instructions::finalize::creator_destination;
use crate::raise::instructions::months::CLOSE_MONTH;
use crate::raise::instructions::pool::sweep_pool;
use crate::raise::ledger::{closable, has_open_months, pool_destination, PoolDestination};
use crate::raise::state::*;
use crate::raise::transfer::{usdc_transfer, RaiseSeeds};
use crate::raise::validation::is_associated_token_account;

#[derive(Accounts)]
pub struct CloseRaise<'info> {
    pub caller: Signer<'info>,

    #[account(seeds = [RAISE_CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, RaiseConfig>>,

    #[account(address = config.usdc_mint @ FanexError::RaiseAccountMismatch)]
    pub usdc_mint: Box<Account<'info, Mint>>,

    #[account(mut)]
    pub raise: Box<Account<'info, Raise>>,

    #[account(
        mut,
        seeds = [POSITION_SEED, raise.key().as_ref(), raise.key().as_ref()],
        bump = pool_position.bump
    )]
    pub pool_position: Box<Account<'info, Position>>,

    #[account(mut, seeds = [POOL_SEED, raise.key().as_ref()], bump = raise.pool_bump)]
    pub pool_vault: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [GUARANTEE_SEED, raise.key().as_ref()], bump = raise.guarantee_bump)]
    pub guarantee_vault: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [PAYOUTS_SEED, raise.key().as_ref()], bump = raise.payouts_bump)]
    pub payouts_vault: Box<Account<'info, TokenAccount>>,

    /// CHECK: read by hand, its address bound by `finalize::creator_destination`.
    /// The creator's associated USDC account, that address or `RaiseAccountMismatch` (the internal
    /// audit of 2026-10-29); paid only when it can take a payment, what the creator is owed moved into
    /// the escrow otherwise (F01, 2026-11-20).
    #[account(mut)]
    pub creator_usdc: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,

    /// Where the creator's money waits when its account cannot take it (N+4): appended after the
    /// accounts of before, so their places do not move.
    #[account(mut, seeds = [ESCROW_SEED, raise.key().as_ref()], bump = raise.escrow_bump)]
    pub escrow: Box<Account<'info, TokenAccount>>,
}

pub fn close_raise(ctx: Context<CloseRaise>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let raise_key = ctx.accounts.raise.key();
    {
        let raise = &ctx.accounts.raise;
        require!(raise.state == RaiseState::Active, FanexError::NotActive);
        let open = has_open_months(raise.oldest_open_month, raise.last_declared_month);
        require!(
            closable(raise.last_declared_month, raise.term_end_month, now, open, raise.guarantee_usdc),
            FanexError::NotClosable
        );
        // Each settlement decides whose its instalment is (N+6, D30): every declared month is due by now, so anyone
        // settles the ones left first.
        require!(
            raise.creator_held == 0 || raise.last_finalized_month == raise.last_declared_month,
            FanexError::MonthsUnsettled
        );
    }

    let token_program = ctx.accounts.token_program.to_account_info();
    let mint = ctx.accounts.usdc_mint.to_account_info();
    let payouts_vault = ctx.accounts.payouts_vault.to_account_info();
    let pool_vault = ctx.accounts.pool_vault.to_account_info();
    // Every leg owed to the creator lands in its account when that can take it, else in the escrow.
    let creator_payable = creator_destination(
        &ctx.accounts.creator_usdc.to_account_info(),
        &ctx.accounts.raise.creator,
        &ctx.accounts.usdc_mint.key(),
    )?;
    let creator_usdc = if creator_payable {
        ctx.accounts.creator_usdc.to_account_info()
    } else {
        ctx.accounts.escrow.to_account_info()
    };
    let authority = ctx.accounts.raise.to_account_info();
    // The vault, not the counter: whatever was sent to it straight is shared too.
    let pool_vault_before = ctx.accounts.pool_vault.amount;

    // 1. What the pool's quotas earned joins the pool.
    let swept = sweep_pool(
        &token_program,
        &mint,
        &payouts_vault,
        &pool_vault,
        &authority,
        &mut ctx.accounts.raise,
        &mut ctx.accounts.pool_position,
    )?;
    let pool_cash = add(pool_vault_before, swept)?;

    // 2. The rounding remainder, measured on every unit before the pool's are cancelled.
    let (acc, credited_total, all_units) = {
        let raise = &ctx.accounts.raise;
        (raise.acc_per_unit, raise.credited_total, raise.units_outstanding)
    };
    let remainder = rounding_remainder(credited_total, all_units, acc)?;

    // 3. The pool's quotas are cancelled.
    let pool_units = ctx.accounts.pool_position.units;
    ctx.accounts.pool_position.set_units(acc, 0)?;
    let fan_units = sub(all_units, pool_units)?;

    // 4. The pool's USDC, the remainder and what the open sale still holds for
    //    the creator (N+6: months never declared) go to the fans' quotas, or to
    //    the creator when the pool holds every quota (Review Focus 5).
    let held = ctx.accounts.raise.creator_held;
    let shared = add(add(pool_cash, remainder)?, held)?;
    let raise_seeds = RaiseSeeds::of(&ctx.accounts.raise);
    let seeds = raise_seeds.seeds();
    let signer: &[&[&[u8]]] = &[&seeds];
    let escrow = ctx.accounts.escrow.to_account_info();
    let (distributed, to_creator) = match pool_destination(fan_units) {
        PoolDestination::Holders => {
            usdc_transfer(&token_program, &mint, &pool_vault, &payouts_vault, &authority, pool_cash, signer)?;
            usdc_transfer(&token_program, &mint, &escrow, &payouts_vault, &authority, held, signer)?;
            (shared, 0)
        }
        PoolDestination::Creator => {
            usdc_transfer(&token_program, &mint, &pool_vault, &creator_usdc, &authority, pool_cash, signer)?;
            usdc_transfer(&token_program, &mint, &payouts_vault, &creator_usdc, &authority, remainder, signer)?;
            // Into the creator's account, or left where it is: `creator_usdc` is the escrow when that cannot take it.
            if creator_payable {
                usdc_transfer(&token_program, &mint, &escrow, &creator_usdc, &authority, held, signer)?;
            }
            (0, shared)
        }
    };

    // 5. The guarantee left goes to the creator: the vault's whole balance, the
    //    counter plus anything sent to it straight (ruling P3).
    let guarantee_left = ctx.accounts.guarantee_vault.amount;
    usdc_transfer(
        &token_program,
        &mint,
        &ctx.accounts.guarantee_vault.to_account_info(),
        &creator_usdc,
        &authority,
        guarantee_left,
        signer,
    )?;

    let deferred = if creator_payable { 0 } else { add(to_creator, guarantee_left)? };
    let raise = &mut ctx.accounts.raise;
    if distributed > 0 {
        let increment = acc_increment(distributed, fan_units)?;
        raise.acc_per_unit = raise
            .acc_per_unit
            .checked_add(increment)
            .ok_or_else(|| error!(FanexError::RaiseMathOverflow))?;
    }
    raise.units_outstanding = fan_units;
    raise.guarantee_usdc = 0;
    raise.pool_units = 0;
    raise.pool_usdc = 0;
    raise.pool_aside = 0;
    raise.creator_held = 0;
    raise.state = RaiseState::Closed;
    raise.closed_at = now;
    raise.creator_unpaid = add(raise.creator_unpaid, deferred)?;

    emit!(RaiseClosed { raise: raise_key, distributed, to_creator, guarantee_returned: guarantee_left });
    if held > 0 {
        let (to_creator, to_fans) = if distributed > 0 { (0, held) } else { (held, 0) };
        emit!(InstalmentReleased {
            raise: raise_key,
            month: CLOSE_MONTH,
            instalment: held,
            to_creator,
            to_fans,
            deferred: if creator_payable { 0 } else { to_creator },
            creator_held: 0,
        });
    }
    if deferred > 0 {
        emit!(CreatorPaymentDeferred { raise: raise_key, amount: deferred, creator_unpaid: raise.creator_unpaid });
    }
    Ok(())
}

#[derive(Accounts)]
pub struct ClosePosition<'info> {
    pub caller: Signer<'info>,

    #[account(seeds = [RAISE_CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, RaiseConfig>>,

    #[account(address = config.usdc_mint @ FanexError::RaiseAccountMismatch)]
    pub usdc_mint: Box<Account<'info, Mint>>,

    #[account(mut)]
    pub raise: Box<Account<'info, Raise>>,

    #[account(mut, has_one = raise @ FanexError::RaiseAccountMismatch, close = rent_payer)]
    pub position: Box<Account<'info, Position>>,

    /// CHECK: receives the position's rent; bound to the payer recorded when it was opened.
    #[account(mut, address = position.rent_payer @ FanexError::RaiseAccountMismatch)]
    pub rent_payer: UncheckedAccount<'info>,

    /// What the position is still owed can only land in its owner's associated USDC account, the
    /// one its wallet shows (the internal audit of 2026-10-29); for the pool's own position, which
    /// is paid nothing here, a vault of the raise.
    #[account(
        mut,
        token::mint = usdc_mint,
        constraint = owner_usdc.owner == position.owner @ FanexError::RaiseAccountMismatch,
        constraint = position.owner == raise.key()
            || is_associated_token_account(&owner_usdc.key(), &position.owner, &usdc_mint.key()) @ FanexError::RaiseAccountMismatch
    )]
    pub owner_usdc: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [PAYOUTS_SEED, raise.key().as_ref()], bump = raise.payouts_bump)]
    pub payouts_vault: Box<Account<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
}

/// Returns a position's rent to whoever paid it; anyone may call it. Before a
/// raise closes, and while it still has an open month, only an empty position
/// closes, and the pool's own position stays while the raise is active (every
/// trade and the close need it). Once the raise is closed with no month left
/// open, a fan's position that still holds quotas closes too (ruling P2): it is
/// settled, everything pending goes to its owner with no MIN_CLAIM floor, and
/// its quotas leave `units_outstanding`, so a later payment is shared by the
/// holdings that remain. A refunding raise never closes a holding this way:
/// `refund` does.
pub fn close_position(ctx: Context<ClosePosition>) -> Result<()> {
    let raise_key = ctx.accounts.raise.key();
    let (state, open) = {
        let raise = &ctx.accounts.raise;
        (raise.state, has_open_months(raise.oldest_open_month, raise.last_declared_month))
    };
    let is_pool = ctx.accounts.position.owner == raise_key;
    require!(
        !is_pool || matches!(state, RaiseState::Closed | RaiseState::Refunding),
        FanexError::NotClosable
    );
    // The position closes on every `Ok` exit below, the early one included.
    ctx.accounts.raise.count_position_closed()?;
    let acc = ctx.accounts.raise.acc_per_unit;
    if is_pool || state != RaiseState::Closed || open {
        ctx.accounts.position.settle(acc)?;
        let position = &ctx.accounts.position;
        require!(position.units == 0 && position.pending == 0, FanexError::PositionNotEmpty);
        return Ok(());
    }

    let units = ctx.accounts.position.units;
    let amount = ctx.accounts.position.take_pending(acc)?;
    let raise_seeds = RaiseSeeds::of(&ctx.accounts.raise);
    let seeds = raise_seeds.seeds();
    let signer: &[&[&[u8]]] = &[&seeds];
    usdc_transfer(
        &ctx.accounts.token_program.to_account_info(),
        &ctx.accounts.usdc_mint.to_account_info(),
        &ctx.accounts.payouts_vault.to_account_info(),
        &ctx.accounts.owner_usdc.to_account_info(),
        &ctx.accounts.raise.to_account_info(),
        amount,
        signer,
    )?;

    let raise = &mut ctx.accounts.raise;
    raise.units_outstanding = sub(raise.units_outstanding, units)?;
    if amount > 0 {
        emit!(Claimed { raise: raise_key, owner: ctx.accounts.position.owner, amount });
    }
    Ok(())
}
