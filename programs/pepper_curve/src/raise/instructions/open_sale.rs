//! A migrated raise's open sale (the spec 2026-11-29, N+5; Rick: «in raise devono raggiungere l'obbiettivo che c'era
//! anche in bonding»). After its migration the raise keeps selling quotas at `FIRST_TIER_PRICE` until it sells out
//! or its `sale_end`, the token's end (D17 to D19). Each purchase is split as a close splits what fans paid
//! (`close_split`): Fanex's 5, 5 to the guarantee and the pool's 10 into the pool's vault beside the curve
//! (`Raise.pool_aside`, D27, so no purchase moves the pool's price) move at once; the creator's 90 of 110 stays in the
//! escrow, held for its instalments (N+6; the spec 2026-11-30, D30, Rick: «A rate»): `Raise.creator_held` and the
//! buyer's `Position.held`, released a month at a time by `settle_month` and forfeited to the aside by a sale of the
//! units. The units earn from the next credit (`set_units` at the accumulator, D23) and sell to the pool like any
//! (D29): a quota bought at USD 1 and sold straight back hands the aside its whole held part, so the round trip that
//! N+5 locked the units against (AN5-F01) loses.
//! The eighth internal round, three findings of one kind, each a predictable move of the pool's price by the purchases'
//! 10 of 110, which whoever traded around them took from those who stay: AN5-F01 (in the curve as USDC, the price rose
//! to USD 2.30 a quota after CICCO1's whole sale, and the lock lifted at the sale's end, so anyone could buy the last
//! quotas and sell them straight back; Rick, 2026-11-30, «Bloccate fino alla fine», «Non lo alzano»), AN5-F05 (as
//! depth at the pool's price, a holder who sold before the purchases bought back for less after; «Verso $1 + quota a
//! piena») and AN5-F06 (as depth at USD 1, a pool a holder's sale had lowered climbed back, so a wallet bought before
//! the purchases and sold after, USD 50.04 on CICCO1). Rick, the same day, «Fuori dalla curva» (D27): the 10 of 110
//! waits beside the curve, as the amended spec §3.1 has the vault above the counter shared at close and never priced;
//! both floors count it, and while the sale sells, a seller's floor is its share at a full sale where lower and a
//! buyer's where higher (`pool_math::Beside`, pool.rs).
//!
//! The attester co-signs, as for `buy_quotas` (the 10% per person off chain, the creator's wallets refused), and
//! the pause stops it. Nothing reaches the creator at a purchase, so it takes no account of the creator's (N+5's
//! `creator_usdc`, dropped with N+6).

use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::errors::FanexError;
use crate::raise::checked::add;
use crate::raise::constants::*;
use crate::raise::events::OpenQuotasBought;
use crate::raise::money::close_split;
use crate::raise::pricing::fill_purchase;
use crate::raise::state::*;
use crate::raise::transfer::{usdc_transfer, RaiseSeeds};
use crate::raise::validation::within_wallet_limit;

#[derive(Accounts)]
pub struct BuyOpenQuotas<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,

    pub buyer: Signer<'info>,

    #[account(address = config.attester @ FanexError::RaiseUnauthorized)]
    pub attester: Signer<'info>,

    #[account(seeds = [RAISE_CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, RaiseConfig>>,

    #[account(address = config.usdc_mint @ FanexError::RaiseAccountMismatch)]
    pub usdc_mint: Box<Account<'info, Mint>>,

    #[account(mut)]
    pub raise: Box<Account<'info, Raise>>,

    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + Position::INIT_SPACE,
        seeds = [POSITION_SEED, raise.key().as_ref(), buyer.key().as_ref()],
        bump
    )]
    pub position: Box<Account<'info, Position>>,

    #[account(
        mut,
        token::mint = usdc_mint,
        constraint = buyer_usdc.owner == buyer.key() @ FanexError::RaiseAccountMismatch
    )]
    pub buyer_usdc: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [ESCROW_SEED, raise.key().as_ref()], bump = raise.escrow_bump)]
    pub escrow: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [GUARANTEE_SEED, raise.key().as_ref()], bump = raise.guarantee_bump)]
    pub guarantee_vault: Box<Account<'info, TokenAccount>>,

    #[account(mut, seeds = [POOL_SEED, raise.key().as_ref()], bump = raise.pool_bump)]
    pub pool_vault: Box<Account<'info, TokenAccount>>,

    #[account(
        mut,
        token::mint = usdc_mint,
        constraint = fee_usdc.owner == config.fee_wallet @ FanexError::RaiseAccountMismatch
    )]
    pub fee_usdc: Box<Account<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

pub fn buy_open_quotas(ctx: Context<BuyOpenQuotas>, max_cost: u64, min_units: u64) -> Result<()> {
    require!(!ctx.accounts.config.paused, FanexError::RaiseGloballyPaused);
    require!(max_cost > 0, FanexError::RaiseZeroAmount);
    let now = Clock::get()?.unix_timestamp;

    let (fill, held, months_left) = {
        let raise = &ctx.accounts.raise;
        require!(raise.sale_open(now), FanexError::SaleClosed);
        // The instalments need a month left to release over: the sale ends with the token's last month, before its
        // settlement, so this holds whenever the sale is open, and is checked all the same.
        let months_left = raise.months_to_release();
        require!(months_left > 0, FanexError::SaleClosed);
        let fill = fill_purchase(&raise.tiers, raise.tier_count, max_cost)?;
        require!(fill.units > 0, FanexError::NothingToBuy);
        require!(fill.units >= min_units, FanexError::RaiseSlippageExceeded);
        let sells_out = add(raise.sold_units, fill.units)? == raise.max_units;
        require!(fill.cost >= MIN_PURCHASE || sells_out, FanexError::BelowMinimumPurchase);
        let held = add(ctx.accounts.position.units, fill.units)?;
        require!(within_wallet_limit(held, raise.max_units), FanexError::WalletLimitExceeded);
        (fill, held, months_left)
    };

    // The buyer pays into the escrow, which splits at once as a close does, but for the creator's 90 of 110: it stays,
    // held for the creator's instalments (D30).
    let token_program = ctx.accounts.token_program.to_account_info();
    let mint = ctx.accounts.usdc_mint.to_account_info();
    let escrow = ctx.accounts.escrow.to_account_info();
    usdc_transfer(
        &token_program,
        &mint,
        &ctx.accounts.buyer_usdc.to_account_info(),
        &escrow,
        &ctx.accounts.buyer.to_account_info(),
        fill.cost,
        &[],
    )?;
    let split = close_split(fill.cost)?;
    let raise_seeds = RaiseSeeds::of(&ctx.accounts.raise);
    let seeds = raise_seeds.seeds();
    let signer: &[&[&[u8]]] = &[&seeds];
    let authority = ctx.accounts.raise.to_account_info();
    usdc_transfer(&token_program, &mint, &escrow, &ctx.accounts.fee_usdc.to_account_info(), &authority, split.to_fanex, signer)?;
    usdc_transfer(&token_program, &mint, &escrow, &ctx.accounts.guarantee_vault.to_account_info(), &authority, split.to_guarantee, signer)?;
    usdc_transfer(&token_program, &mint, &escrow, &ctx.accounts.pool_vault.to_account_info(), &authority, split.to_pool, signer)?;

    // The units earn from the next credit on (D23); the creator's part of their price is held with the months left.
    let raise_key = ctx.accounts.raise.key();
    let acc = ctx.accounts.raise.acc_per_unit;
    let position = &mut ctx.accounts.position;
    let created = position.init_if_new(raise_key, ctx.accounts.buyer.key(), ctx.accounts.payer.key(), ctx.bumps.position);
    position.set_units(acc, held)?;
    position.paid = add(position.paid, fill.cost)?;
    position.hold(months_left, fill.units, split.to_creator)?;

    let raise = &mut ctx.accounts.raise;
    for (tier, units) in raise.tiers.iter_mut().zip(fill.per_tier.iter()) {
        tier.sold = add(tier.sold, *units)?;
    }
    raise.sold_units = add(raise.sold_units, fill.units)?;
    raise.fan_paid = add(raise.fan_paid, fill.cost)?;
    raise.creator_part = add(raise.creator_part, split.creator_part)?;
    raise.units_outstanding = add(raise.units_outstanding, fill.units)?;
    raise.guarantee_usdc = add(raise.guarantee_usdc, split.to_guarantee)?;
    // The pool's 10 of 110 beside the curve, for the floors and the close: the pool's price never moves with a
    // purchase (D27; the eighth internal round's AN5-F01, AN5-F05, AN5-F06).
    raise.pool_aside = add(raise.pool_aside, split.to_pool)?;
    raise.creator_held = add(raise.creator_held, split.to_creator)?;
    if created {
        raise.count_position_opened()?;
    }

    emit!(OpenQuotasBought {
        raise: raise_key,
        buyer: ctx.accounts.buyer.key(),
        units: fill.units,
        cost: fill.cost,
        held: split.to_creator,
        to_fanex: split.to_fanex,
        to_guarantee: split.to_guarantee,
        to_pool: split.to_pool,
    });
    Ok(())
}
