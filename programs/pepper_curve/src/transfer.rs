//! The USDC side's token moves (USDC curve design §10.3.5 step 8, §10.3.7): every one is a
//! `transfer_checked`, so the mint and its decimals travel with the transfer and a wrong mint fails
//! instead of moving the wrong token. Since N+4 the SOL instructions' four transfers are
//! `token::transfer_checked` too, and both launches mint their supply through `mint_to_checked` below
//! (docs/solana/SOLANA-BEST-PRACTICES.md §6, §13: decided 2026-11-17 for the next change to this program).

use anchor_lang::prelude::*;
use anchor_spl::token::{self, TransferChecked};

/// Mints `amount` base units of `mint`, a mint of `decimals`, into `to`, the mint authority
/// `authority` signing as the PDA `signer_seeds` name: SPL Token's `MintToChecked`, which
/// anchor-spl's classic-token module does not wrap. Unlike `transfer_checked` it calls the token
/// program for a zero amount too, as the `mint_to` it replaces did.
pub fn mint_to_checked<'info>(
    token_program: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    decimals: u8,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let ix = token::spl_token::instruction::mint_to_checked(token_program.key, mint.key, to.key, authority.key, &[], amount, decimals)?;
    anchor_lang::solana_program::program::invoke_signed(
        &ix,
        &[mint.clone(), to.clone(), authority.clone(), token_program.clone()],
        signer_seeds,
    )?;
    Ok(())
}

/// Moves `amount` base units of `mint`, a mint of `decimals`, from `from` to `to`; a zero amount
/// moves nothing and calls nothing. `signer_seeds` is empty when `authority` signs the transaction
/// itself, and names the PDA otherwise (the curve, for its vaults). A copy of the raise's
/// `usdc_transfer` with the decimals a parameter, since the USDC side moves the curve's own token
/// too (the vesting, the swaps' token leg).
#[allow(clippy::too_many_arguments)]
pub fn transfer_checked<'info>(
    token_program: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    from: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    decimals: u8,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let accounts = TransferChecked {
        from: from.clone(),
        mint: mint.clone(),
        to: to.clone(),
        authority: authority.clone(),
    };
    token::transfer_checked(
        CpiContext::new_with_signer(token_program.clone(), accounts, signer_seeds),
        amount,
        decimals,
    )
}
