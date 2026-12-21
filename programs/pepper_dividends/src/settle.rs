//! The one money move a close and a void share (spec §4.7, §4.8): what the dividend payer fronted
//! into a month its reserve funded short back to the rent payer first, then the vault's whole
//! balance, stray transfers included, to the month's funder; the vault and the distributor closed,
//! their rents to the recorded rent payer; the month's record set to the status the instruction
//! names, and kept. Since the internal audit of 2026-11-20 the close hands the payer its part
//! first as the void did (R1), and a month a reserve funded settles to whoever funded it (R5).

use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, Token, TokenAccount};

use crate::errors::DividendsError;
use crate::state::{DistributorSeeds, DividendReserve, MonthRecord, UsdcDistributor};
use crate::transfer::{usdc_transfer, vault_close};
use crate::validation::{known_version, leftovers_to_funding_owner, settle_split};

/// What a settlement moves, each account already held to the month by the instruction's own
/// constraints: the distributor's recorded `funder_usdc_account`, `rent_payer` and `funder`, the
/// rent payer's USDC ATA, the funding owner's account (`validation::funding_owner_account`), the
/// record by its seeds, the vault by its address.
pub struct Settlement<'a, 'info> {
    pub distributor: &'a Account<'info, UsdcDistributor>,
    pub month_record: &'a mut Account<'info, MonthRecord>,
    pub vault: &'a Account<'info, TokenAccount>,
    pub funder_usdc_account: AccountInfo<'info>,
    pub rent_payer: AccountInfo<'info>,
    pub rent_payer_usdc_account: AccountInfo<'info>,
    pub funder: AccountInfo<'info>,
    pub funding_owner_usdc_account: AccountInfo<'info>,
    pub usdc_mint: &'a Account<'info, Mint>,
    pub token_program: &'a Program<'info, Token>,
}

/// What a settlement sent where.
pub struct Settled {
    /// µUSDC handed back to the rent payer's USDC ATA: what it fronted, as far as the vault held it.
    pub to_payer: u64,
    /// That account.
    pub payer_account: Pubkey,
    /// µUSDC sent to the funder, the rest of the vault.
    pub returned: u64,
    /// The account it reached: the recorded funder account, or the funding owner's own.
    pub to: Pubkey,
}

/// The owner of the reserve at a reserve month's recorded funder, as it stands: owned by this
/// program, a `DividendReserve` by its discriminator, of the layout this program reads
/// (`UnsupportedVersion`). Read by hand, as `deposit_reserve` reads the curve.
fn reserve_owner_today(funder: &AccountInfo) -> Result<Pubkey> {
    require_keys_eq!(*funder.owner, crate::ID, DividendsError::AccountMismatch);
    let data = funder.try_borrow_data()?;
    let mut bytes: &[u8] = &data[..];
    let reserve = DividendReserve::try_deserialize(&mut bytes)?;
    require!(known_version(reserve.version), DividendsError::UnsupportedVersion);
    Ok(reserve.owner)
}

/// Settles the month at `status`. The vault's balance is split by `settle_split`: the fronted part
/// to the rent payer's USDC ATA, the rest to the funder's recorded account, or, on a month a reserve
/// funded whose reserve has changed hands since (`leftovers_to_funding_owner`), to its funding
/// owner's own USDC ATA; each with `transfer_checked` (a zero amount sends nothing, so an account
/// that receives nothing is never read), signed by the distributor's seeds. Then the vault closed
/// with SPL Token's `CloseAccount` and the distributor by this program, both rents to the rent
/// payer. A frozen vault or receiving account fails it, and the month stays as it was.
pub fn settle_month(settlement: Settlement<'_, '_>, status: u8) -> Result<Settled> {
    let Settlement {
        distributor,
        month_record,
        vault,
        funder_usdc_account,
        rent_payer,
        rent_payer_usdc_account,
        funder,
        funding_owner_usdc_account,
        usdc_mint,
        token_program,
    } = settlement;
    let (to_payer, returned) = settle_split(vault.amount, distributor.fronted_amount);
    let to_owner = leftovers_to_funding_owner(&distributor.reserve_owner, || reserve_owner_today(&funder))?;
    let destination = if to_owner { funding_owner_usdc_account } else { funder_usdc_account };
    let seeds = DistributorSeeds::of(distributor);
    let seeds = seeds.seeds();
    let signer = &[&seeds[..]];
    let token_program = token_program.to_account_info();
    let mint = usdc_mint.to_account_info();
    let authority = distributor.to_account_info();
    let vault = vault.to_account_info();
    usdc_transfer(&token_program, &mint, &vault, &rent_payer_usdc_account, &authority, to_payer, signer)?;
    usdc_transfer(&token_program, &mint, &vault, &destination, &authority, returned, signer)?;
    vault_close(&token_program, &vault, &rent_payer, &authority, signer)?;
    distributor.close(rent_payer)?;
    month_record.status = status;
    Ok(Settled { to_payer, payer_account: rent_payer_usdc_account.key(), returned, to: destination.key() })
}
