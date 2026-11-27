//! Where a payout lands (the internal audit of 2026-10-29, claim.rs:32). Every instruction that pays
//! someone is permissionless: anyone sends a claim, a refund, a position's close-out, the creator's
//! split, the guarantee's release or the close. Before, the money could land in any USDC account its
//! beneficiary owned, and anyone can open one for anyone, so a griefer could push a fan's payout into
//! an account no wallet shows. Now it lands only in the beneficiary's associated account; any caller
//! still sends it there.
//!
//! Since N+4 (the internal audit of 2026-11-20, F01) the creator's associated account no longer gates
//! anything: on Tokenkeg its owner can be reassigned and USDC's freeze authority can freeze it, and
//! either failed every `finalize` (and `close_raise`), the fans' escrow locked for good. A refund never
//! reads it now; a success or a close pays it when it can take the money, and otherwise keeps the money
//! in the escrow (`Raise.creator_unpaid`) for `pay_creator_unpaid`. Each case below fails on the build
//! before N+4 (mainnet's `dc8dff3ef`).

mod common;

use common::*;
use pepper_curve::raise::calendar::{declare_open_ts, due_ts};
use pepper_curve::raise::constants::*;
use pepper_curve::errors::FanexError;
use pepper_curve::raise::events::{CreatorPaymentDeferred, CreatorUnpaidPaid, RaiseClosed};
use pepper_curve::raise::state::{Raise, RaiseState};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};

#[test]
fn a_claim_lands_only_in_the_owners_associated_account() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise, buyers) = env.active_raise(1);
    env.pay_november(&creator, &creator_usdc, &raise, 100 * USD);
    let (holder, holder_usdc) = &buyers[0];
    let elsewhere = env.token_account_elsewhere(&holder.pubkey());
    expect_err(env.claim(&raise, &holder.pubkey(), &elsewhere), code(FanexError::RaiseAccountMismatch));
    assert_eq!(env.balance(&elsewhere), 0);
    // Anyone still sends it, into the account the holder's wallet shows.
    env.claim(&raise, &holder.pubkey(), holder_usdc).unwrap();
    assert_eq!(env.balance(holder_usdc), 9_700_000);
}

#[test]
fn a_refund_lands_only_in_the_buyers_associated_account() {
    let mut env = Env::new();
    let (creator, _, raise) = env.launch(1);
    let (buyer, buyer_usdc) = env.user(10 * USD);
    env.buy(&raise, &buyer, &buyer_usdc, 10 * USD).unwrap();
    env.cancel(&creator, &raise).unwrap();
    let elsewhere = env.token_account_elsewhere(&buyer.pubkey());
    expect_err(env.refund(&raise, &buyer.pubkey(), &elsewhere), code(FanexError::RaiseAccountMismatch));
    env.refund(&raise, &buyer.pubkey(), &buyer_usdc).unwrap();
    assert_eq!(env.balance(&buyer_usdc), 10 * USD);
}

#[test]
fn a_close_out_lands_only_in_the_holders_associated_account() {
    let mut env = Env::new();
    let (_, creator_usdc, raise, buyers) = env.active_raise(1);
    env.declare_zero_months_to_term_end(&raise);
    env.close_raise(&raise, &creator_usdc).unwrap();
    let (holder, holder_usdc) = &buyers[0];
    let elsewhere = env.token_account_elsewhere(&holder.pubkey());
    expect_err(env.close_position(&raise, &holder.pubkey(), &elsewhere), code(FanexError::RaiseAccountMismatch));
    let before = env.balance(holder_usdc);
    env.close_position(&raise, &holder.pubkey(), holder_usdc).unwrap();
    // A tenth of the pool's 90,909,091.
    assert_eq!(env.balance(holder_usdc) - before, 9_090_909);
}

#[test]
fn the_creators_split_and_close_land_only_in_its_associated_account() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise) = env.launch(1);
    env.sell_out(&raise);
    let elsewhere = env.token_account_elsewhere(&creator.pubkey());
    expect_err(env.finalize(&raise, &elsewhere), code(FanexError::RaiseAccountMismatch));
    env.finalize(&raise, &creator_usdc).unwrap();
    env.declare_zero_months_to_term_end(&raise);
    expect_err(env.close_raise(&raise, &elsewhere), code(FanexError::RaiseAccountMismatch));
    env.close_raise(&raise, &creator_usdc).unwrap();
    assert_eq!(env.balance(&elsewhere), 0);
}

#[test]
fn the_guarantees_release_lands_only_in_the_creators_associated_account() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise, _) = env.active_raise(1);
    env.mint_to(&creator_usdc, 120 * USD);
    for i in 0..12u32 {
        let month = NOVEMBER_2026 + i;
        env.set_time(declare_open_ts(month));
        env.declare(&raise, month, 10 * USD).unwrap();
        env.fund_month(&creator, &creator_usdc, &raise, month, 10 * USD).unwrap();
    }
    env.set_time(due_ts(NOVEMBER_2026 + 11));
    for i in 0..12u32 {
        env.settle(&raise, NOVEMBER_2026 + i).unwrap();
    }
    let elsewhere = env.token_account_elsewhere(&creator.pubkey());
    expect_err(env.release(&raise, &elsewhere), code(FanexError::RaiseAccountMismatch));
    env.release(&raise, &creator_usdc).unwrap();
    assert_eq!(env.fetch::<Raise>(&raise).guarantee_usdc, 0);
    assert_eq!(env.balance(&vault(GUARANTEE_SEED, &raise)), 0);
}

#[test]
fn the_pools_own_position_still_closes_into_its_vault() {
    let mut env = Env::new();
    let (_, creator_usdc, raise, buyers) = env.active_raise(1);
    env.declare_zero_months_to_term_end(&raise);
    env.close_raise(&raise, &creator_usdc).unwrap();
    for (holder, holder_usdc) in &buyers {
        env.close_position(&raise, &holder.pubkey(), holder_usdc).unwrap();
    }
    // The raise PDA owns the pool's position and holds no associated account: the vault it names
    // is the pool vault, as `closePositionIx` builds it.
    env.close_position(&raise, &raise, &vault(POOL_SEED, &raise)).unwrap();
    assert!(!env.exists(&pool_position_pda(&raise)));
}

// ── F01: the creator's account never gates a raise (N+4) ──────────────────────────────────────────

/// What a sold-out `small_params` raise owes the creator at `finalize`, the escrow's 1,000 USD less the
/// fee, the guarantee and the pool (`a_sold_out_raise_splits_90_5_5_10`).
const TO_CREATOR: u64 = 818_181_819;

/// The creator hands its associated account's owner to `taker` (`SetAuthority(AccountOwner)`).
fn reassign_away(env: &mut Env, creator: &Keypair, creator_usdc: &Pubkey) -> Keypair {
    let taker = Keypair::new();
    env.svm.airdrop(&taker.pubkey(), 1_000_000_000).unwrap();
    env.reassign_owner(creator_usdc, creator, &taker.pubkey());
    taker
}

#[test]
fn a_creator_who_reassigns_its_account_below_the_minimum_still_lets_every_refund_pay() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise) = env.launch(1);
    let (buyer, buyer_usdc) = env.user(100 * USD);
    env.buy(&raise, &buyer, &buyer_usdc, 100 * USD).unwrap();
    reassign_away(&mut env, &creator, &creator_usdc);
    let deadline = env.fetch::<Raise>(&raise).deadline;
    env.set_time(deadline);
    // The refunding outcome reads nothing of the creator's account.
    env.finalize(&raise, &creator_usdc).expect("a refund never waits on the creator's account");
    assert_eq!(env.fetch::<Raise>(&raise).state, RaiseState::Refunding);
    env.refund(&raise, &buyer.pubkey(), &buyer_usdc).unwrap();
    assert_eq!(env.balance(&buyer_usdc), 100 * USD);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), 0);
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, 0);
}

#[test]
fn a_creator_who_reassigns_its_account_above_the_minimum_is_paid_once_it_is_its_own_again() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise) = env.launch(1);
    env.sell_out(&raise);
    let taker = reassign_away(&mut env, &creator, &creator_usdc);
    let fee_before = env.balance(&env.fee_usdc);
    let logs = env.finalize_logged(&raise, &creator_usdc).expect("a success never waits on the creator's account");
    // Every other leg paid as always; the creator's 90 kept in the escrow.
    let state: Raise = env.fetch(&raise);
    assert_eq!((state.state, state.creator_unpaid), (RaiseState::Active, TO_CREATOR));
    assert_eq!(env.balance(&env.fee_usdc) - fee_before, 45_454_545);
    assert_eq!(env.balance(&vault(GUARANTEE_SEED, &raise)), 45_454_545);
    assert_eq!(env.balance(&vault(POOL_SEED, &raise)), 90_909_091);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), TO_CREATOR);
    assert_eq!(env.balance(&creator_usdc), 5 * USD);
    let deferred: CreatorPaymentDeferred = event(&logs);
    assert_eq!((deferred.raise, deferred.amount, deferred.creator_unpaid), (raise, TO_CREATOR, TO_CREATOR));
    // Not into the account while another key owns it.
    expect_err(env.pay_creator_unpaid(&raise, &creator_usdc).map(|_| ()), code(FanexError::RaiseAccountMismatch));
    // Its owner again: anyone pays it, once.
    env.reassign_owner(&creator_usdc, &taker, &creator.pubkey());
    let logs = env.pay_creator_unpaid(&raise, &creator_usdc).unwrap();
    let paid: CreatorUnpaidPaid = event(&logs);
    assert_eq!((paid.raise, paid.creator, paid.amount), (raise, creator.pubkey(), TO_CREATOR));
    assert_eq!(env.balance(&creator_usdc), 5 * USD + TO_CREATOR);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), 0);
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, 0);
    expect_err(env.pay_creator_unpaid(&raise, &creator_usdc).map(|_| ()), code(FanexError::NothingOwed));
}

#[test]
fn a_frozen_creator_account_is_paid_once_thawed() {
    let mut env = Env::new();
    let (_, creator_usdc, raise) = env.launch(1);
    env.sell_out(&raise);
    env.set_frozen(&creator_usdc, true);
    env.finalize(&raise, &creator_usdc).expect("a success never waits on a frozen creator account");
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, TO_CREATOR);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), TO_CREATOR);
    expect_err(env.pay_creator_unpaid(&raise, &creator_usdc).map(|_| ()), code(FanexError::RaiseAccountMismatch));
    env.set_frozen(&creator_usdc, false);
    env.pay_creator_unpaid(&raise, &creator_usdc).unwrap();
    assert_eq!(env.balance(&creator_usdc), 5 * USD + TO_CREATOR);
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, 0);
}

/// `close_raise` with the creator's account reassigned: the pool holds every quota, so the pool's USDC,
/// the payouts' rounding remainder and the guarantee are all the creator's, and all wait in the escrow.
/// The raise's accounts then keep their rent until the creator is paid: the close would sweep the escrow
/// to the fee wallet.
#[test]
fn a_close_with_the_creators_account_reassigned_completes_and_the_rent_waits_for_the_creator() {
    let mut env = Env::new();
    let (creator, creator_usdc, raise, buyers) = env.active_raise(1);
    for (seller, seller_usdc) in &buyers {
        env.sell_to_pool(&raise, seller, seller_usdc, 100 * Q).unwrap();
    }
    env.declare_zero_months_to_term_end(&raise);
    let state: Raise = env.fetch(&raise);
    for month in state.first_month..=state.term_end_month {
        env.settle(&raise, month).unwrap();
    }
    let taker = reassign_away(&mut env, &creator, &creator_usdc);
    let creator_before = env.balance(&creator_usdc);
    let logs = env.close_raise_logs(&raise, &creator_usdc).expect("a close never waits on the creator's account");
    let closed: RaiseClosed = event(&logs);
    let owed = closed.to_creator + closed.guarantee_returned;
    assert!(closed.to_creator >= 29_259, "the pool's cash and the remainder");
    assert_eq!((closed.distributed, closed.guarantee_returned), (0, 45_454_545));
    let deferred: CreatorPaymentDeferred = event(&logs);
    assert_eq!((deferred.amount, deferred.creator_unpaid), (owed, owed));
    let state: Raise = env.fetch(&raise);
    assert_eq!((state.state, state.creator_unpaid), (RaiseState::Closed, owed));
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), owed);
    assert_eq!(env.balance(&creator_usdc), creator_before);
    for vault_seed in [POOL_SEED, GUARANTEE_SEED] {
        assert_eq!(env.balance(&vault(vault_seed, &raise)), 0);
    }
    // Every month and position closed: only the creator's money is left, and it holds the rent.
    for month in state.first_month..=state.term_end_month {
        env.close_month(&raise, month).unwrap();
    }
    for (holder, holder_usdc) in &buyers {
        env.close_position(&raise, &holder.pubkey(), holder_usdc).unwrap();
    }
    env.close_position(&raise, &raise, &vault(POOL_SEED, &raise)).unwrap();
    expect_err(env.close_raise_accounts(&raise), code(FanexError::RaiseNotFinished));
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), owed);
    // The creator's own again: paid, then the rent comes back.
    env.reassign_owner(&creator_usdc, &taker, &creator.pubkey());
    env.pay_creator_unpaid(&raise, &creator_usdc).unwrap();
    assert_eq!(env.balance(&creator_usdc) - creator_before, owed);
    env.close_raise_accounts(&raise).unwrap();
    assert!(!env.exists(&raise));
}
