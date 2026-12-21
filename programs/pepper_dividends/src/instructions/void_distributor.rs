//! `void_distributor` (spec §4.8; Rick, 2026-10-23): a month funded wrong, by its root or its
//! total, voided by the admin while nobody has claimed from it. The money and the rents go back as
//! at a close (`settle::settle_month`), and the record turns voided, so the month may be funded
//! again under the right root. A month its reserve funded short first hands the dividend payer
//! back what it fronted (the reserve's spec §4.6, 2026-11-07), so the month funded again never
//! spends the payer's money from the creator's reserve; since the internal audit of 2026-11-20 the
//! close does the same (R1), and a month a reserve funded settles to whoever funded it (R5).

use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::constants::{CONFIG_SEED, MONTH_SEED, MONTH_STATUS_VOIDED};
use crate::errors::DividendsError;
use crate::events::{UsdcDistributorFrontedReturned, UsdcDistributorVoided};
use crate::settle::{settle_month, Settlement};
use crate::state::{DividendsConfig, MonthRecord, UsdcDistributor};
use crate::validation::{check_void, funding_owner_account, known_version};

#[derive(Accounts)]
pub struct VoidDistributor<'info> {
    /// The admin, the upgrade Squad's vault (`Unauthorized` for any other key).
    #[account(address = config.admin @ DividendsError::Unauthorized)]
    pub admin: Signer<'info>,

    #[account(
        seeds = [CONFIG_SEED],
        bump = config.bump,
        constraint = known_version(config.version) @ DividendsError::UnsupportedVersion,
    )]
    pub config: Box<Account<'info, DividendsConfig>>,

    /// The month, naming the accounts the money and the rents go back to, as at a close
    /// (`AccountMismatch` for any other).
    #[account(
        mut,
        has_one = funder_usdc_account @ DividendsError::AccountMismatch,
        has_one = rent_payer @ DividendsError::AccountMismatch,
        constraint = known_version(distributor.version) @ DividendsError::UnsupportedVersion,
    )]
    pub distributor: Box<Account<'info, UsdcDistributor>>,

    /// The month's record, bound by its seeds (`ConstraintSeeds` for another month's), kept voided.
    #[account(
        mut,
        seeds = [MONTH_SEED, distributor.mint.as_ref(), &distributor.month.to_le_bytes()],
        bump = month_record.bump,
        constraint = known_version(month_record.version) @ DividendsError::UnsupportedVersion,
    )]
    pub month_record: Box<Account<'info, MonthRecord>>,

    /// The month's vault: the distributor's associated USDC account.
    #[account(
        mut,
        associated_token::mint = usdc_mint,
        associated_token::authority = distributor,
        associated_token::token_program = token_program,
    )]
    pub vault: Box<Account<'info, TokenAccount>>,

    /// CHECK: the funder's USDC ATA the funding recorded (`has_one` above), read by the transfer
    /// alone, as at a close.
    #[account(mut)]
    pub funder_usdc_account: UncheckedAccount<'info>,

    /// CHECK: the rent payer the funding recorded (`has_one` above).
    #[account(mut)]
    pub rent_payer: UncheckedAccount<'info>,

    /// The config's USDC (`AccountMismatch` for another mint).
    #[account(address = config.usdc_mint @ DividendsError::AccountMismatch)]
    pub usdc_mint: Box<Account<'info, Mint>>,

    pub token_program: Program<'info, Token>,

    /// CHECK: the recorded rent payer's USDC ATA (`AccountMismatch` for any other account), where what
    /// the dividend payer fronted into a month its reserve funded short goes back first
    /// (`fronted_amount`, 2026-11-07). Read by the transfer alone, and only on such a month. After
    /// every account the void took before, so each keeps its place.
    #[account(
        mut,
        address = get_associated_token_address(&distributor.rent_payer, &usdc_mint.key()) @ DividendsError::AccountMismatch,
    )]
    pub rent_payer_usdc_account: UncheckedAccount<'info>,

    /// CHECK: the month's recorded funder (`AccountMismatch` for any other account): on a month a
    /// reserve funded since the internal audit of 2026-11-20 (R5), that reserve, read by hand for
    /// its owner of the day; on any other month never read.
    #[account(address = distributor.funder @ DividendsError::AccountMismatch)]
    pub funder: UncheckedAccount<'info>,

    /// CHECK: on a month a reserve funded since the internal audit of 2026-11-20 (R5), its funding
    /// owner's own USDC ATA, where what is left goes once the reserve has changed hands; on any
    /// other month `funder_usdc_account` again (`funding_owner_account`, `AccountMismatch` for any
    /// other). Read by the transfer alone, and only when the reserve has changed hands.
    #[account(
        mut,
        address = funding_owner_account(&distributor.reserve_owner, &distributor.funder_usdc_account, &usdc_mint.key())
            @ DividendsError::AccountMismatch,
    )]
    pub funding_owner_usdc_account: UncheckedAccount<'info>,
}

/// After the accounts' checks above: nobody has claimed from the month, `claimed_amount` at 0 and
/// not one bit of the registry set (`MonthHasClaims`), since the void drops the bitmap and a
/// holder already paid could be paid again. Then the month is settled voided (`settle_month`): on a
/// month its reserve funded short, what the payer fronted back to the rent payer's USDC account
/// first, as far as the vault holds it, and `UsdcDistributorFrontedReturned` emitted; the rest to
/// the funder, whose USDC account `init_distributor` opens again, and `UsdcDistributorVoided`
/// emitted.
pub fn void_distributor(ctx: Context<VoidDistributor>) -> Result<()> {
    let accounts = ctx.accounts;
    let distributor = &accounts.distributor;
    check_void(distributor.claimed_amount, &distributor.claimed)?;
    let (mint, month) = (distributor.mint, distributor.month);
    let settled = settle_month(
        Settlement {
            distributor: &accounts.distributor,
            month_record: &mut accounts.month_record,
            vault: &accounts.vault,
            funder_usdc_account: accounts.funder_usdc_account.to_account_info(),
            rent_payer: accounts.rent_payer.to_account_info(),
            rent_payer_usdc_account: accounts.rent_payer_usdc_account.to_account_info(),
            funder: accounts.funder.to_account_info(),
            funding_owner_usdc_account: accounts.funding_owner_usdc_account.to_account_info(),
            usdc_mint: &accounts.usdc_mint,
            token_program: &accounts.token_program,
        },
        MONTH_STATUS_VOIDED,
    )?;
    if settled.to_payer > 0 {
        emit!(UsdcDistributorFrontedReturned { mint, month, amount: settled.to_payer, to: settled.payer_account });
    }
    emit!(UsdcDistributorVoided { mint, month, returned: settled.returned, to: settled.to });
    Ok(())
}
