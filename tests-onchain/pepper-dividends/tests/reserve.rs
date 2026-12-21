//! The reserve (docs/superpowers/specs/2026-11-07-dividend-reserve-design.md): a creator's USDC
//! deposited once into the token's reserve, a PDA of this program, then each month funded from it by
//! the approver and the dividend payer, the payer fronting what it lacks, Pepper's 3% from what is
//! left; what nobody claimed back to it at the close; a withdrawal in two steps, 45 days apart, signed
//! by its owner alone. Every refusal is read by its code.

mod common;

use anchor_lang::error::ErrorCode;
use anchor_lang::Space;
use anchor_spl::token::spl_token;
use common::*;
use pepper_dividends::constants::{MONTH_STATUS_OPEN, MONTH_STATUS_VOIDED, RESERVE_WITHDRAWAL_DELAY_SECONDS, REVIEW_WINDOW_SECONDS};
use pepper_dividends::errors::DividendsError;
use pepper_dividends::events::{
    ReserveDeposited, ReserveWithdrawalCancelled, ReserveWithdrawalRequested, ReserveWithdrawn, UsdcDistributorClosed,
    UsdcDistributorFrontedReturned, UsdcDistributorFundedFromReserve, UsdcDistributorVoided,
};
use pepper_dividends::state::{DividendReserve, MonthRecord, UsdcDistributor};
use solana_sdk::{
    pubkey::Pubkey,
    signature::{Keypair, Signer},
};

/// October 2026, whose holders are fixed at 00:01 UTC on 1 November.
const OCTOBER: i64 = 202_610;
/// November 2026, whose holders are fixed at 00:01 UTC on 1 December, a month after every `Env`'s clock starts.
const NOVEMBER: i64 = 202_611;
/// A token account's size: a reserve's vault.
const TOKEN_ACCOUNT_LEN: usize = 165;
/// A reserve's size, the discriminator included.
const RESERVE_LEN: usize = 146;

/// A month of `amounts` (one holder each) of `env.mint`'s `month`: its holders and its tree.
fn month_of(env: &Env, month: i64, amounts: &[u64]) -> Month {
    let holders: Vec<(Keypair, u64)> = amounts.iter().map(|amount| (Keypair::new(), *amount)).collect();
    let distributor = distributor_pda(&env.mint, month);
    let tree = build_tree(&dividend_leaves(&distributor, &env.usdc.mint, &holders));
    let total = amounts.iter().sum();
    Month { mint: env.mint, month, distributor, vault: env.usdc_ata(&distributor), holders, tree, total }
}

/// The config, `pepper_curve`'s USDC config, and the creator's reserve holding `deposit` µUSDC,
/// deposited through the instruction. Answers the fee account.
fn with_reserve(env: &mut Env, deposit: u64) -> Pubkey {
    env.write_config();
    let fee_account = env.put_usdc_config();
    let creator = env.creator.insecure_clone();
    env.usdc_holding(&creator.pubkey(), deposit);
    env.deposit(&creator, deposit).unwrap();
    fee_account
}

fn reserve(env: &Env) -> DividendReserve {
    env.fetch(&reserve_pda(&env.mint))
}

fn reserve_balance(env: &Env) -> u64 {
    env.token_amount(&env.reserve_vault(&env.mint))
}

/// A stranger's plain SPL transfer of `amount` µUSDC into `to`: no instruction of this program, no Pepper key.
fn stray(env: &mut Env, to: &Pubkey, amount: u64) {
    let stranger = env.funded_wallet(SOL);
    let from = env.usdc_holding(&stranger.pubkey(), amount);
    let send = spl_token::instruction::transfer_checked(&spl_token::ID, &from, &env.usdc.mint, to, &stranger.pubkey(), &[], amount, USDC_DECIMALS)
        .unwrap();
    env.send_paid_by(&stranger, &[send], &[]).unwrap();
}

/// Leaf 0 of `month` claimed once its review window has passed, the sponsor paying.
fn claim_first(env: &mut Env, month: &Month) {
    env.past_review_window();
    env.usdc_account(&month.holders[0].0.pubkey());
    let claim = env.claim_ix(month, 0);
    let sponsor = env.sponsor.insecure_clone();
    env.send_paid_by(&sponsor, &[claim], &[]).unwrap();
}

/// `month` closed by the closer at its expiry: the logs of the close.
fn close_at_expiry(env: &mut Env, month: &Month) -> Sent {
    let d: UsdcDistributor = env.fetch(&month.distributor);
    env.set_time(d.expires_at);
    let closer = env.closer.insecure_clone();
    let close = env.close_ix(&closer.pubkey(), month.month);
    env.send_logged_paid_by(&closer, &[close], &[]).unwrap()
}

// ── deposit_reserve ──────────────────────────────────────────────────────────

#[test]
fn a_creator_deposits_and_the_payer_pays_the_rents() {
    let mut env = Env::new();
    env.write_config();
    let creator = env.creator.insecure_clone();
    let creator_usdc = env.usdc_holding(&creator.pubkey(), 1_000 * USDC);
    let (creator_lamports, payer_lamports) = (env.lamports(&creator.pubkey()), env.lamports(&env.payer.pubkey()));
    let sent = env.deposit(&creator, 600 * USDC).unwrap();
    // The reserve is born the creator's, its vault holding the deposit.
    let r = reserve(&env);
    assert_eq!((r.version, r.mint, r.owner, r.withdrawal_requested_at), (1, env.mint, creator.pubkey(), 0));
    assert_eq!(r.bump, Pubkey::find_program_address(&[b"reserve", env.mint.as_ref()], &pepper_dividends::ID).1);
    assert_eq!(env.data_len(&reserve_pda(&env.mint)), RESERVE_LEN);
    assert_eq!(reserve_balance(&env), 600 * USDC);
    assert_eq!(env.token_amount(&creator_usdc), 400 * USDC);
    // The creator spends only USDC: the payer pays both rents and the fee.
    assert_eq!(env.lamports(&creator.pubkey()), creator_lamports);
    assert_eq!(
        payer_lamports - env.lamports(&env.payer.pubkey()),
        env.rent(RESERVE_LEN) + env.rent(TOKEN_ACCOUNT_LEN) + 2 * FEE_PER_SIGNATURE
    );
    let ev = event::<ReserveDeposited>(&sent.logs);
    assert_eq!((ev.mint, ev.owner, ev.amount, ev.balance), (env.mint, creator.pubkey(), 600 * USDC, 600 * USDC));
    // A second deposit adds to it, no rent paid again.
    let payer_lamports = env.lamports(&env.payer.pubkey());
    let sent = env.deposit(&creator, 400 * USDC).unwrap();
    assert_eq!(reserve_balance(&env), 1_000 * USDC);
    assert_eq!(payer_lamports - env.lamports(&env.payer.pubkey()), 2 * FEE_PER_SIGNATURE);
    assert_eq!(event::<ReserveDeposited>(&sent.logs).balance, 1_000 * USDC);
}

#[test]
fn only_the_curves_creator_deposits() {
    let mut env = Env::new();
    env.write_config();
    let stranger = env.funded_wallet(SOL);
    env.usdc_holding(&stranger.pubkey(), 10 * USDC);
    expect_err(env.deposit(&stranger, 10 * USDC), code(DividendsError::NotTheCreator));
    assert!(!env.exists(&reserve_pda(&env.mint)));
    // A curve that is no curve of pepper_curve's: unreadable, never «no creator».
    let creator = env.creator.insecure_clone();
    env.usdc_holding(&creator.pubkey(), 10 * USDC);
    env.put(curve_pda(&env.mint), vec![0u8; 196], Pubkey::new_unique());
    expect_err(env.deposit(&creator, 10 * USDC), code(DividendsError::CurveUnreadable));
}

#[test]
fn a_deposit_is_refused_paused_empty_or_with_another_payer_account_or_mint() {
    let mut env = Env::new();
    let mut config = env.write_config();
    let creator = env.creator.insecure_clone();
    env.usdc_holding(&creator.pubkey(), 10 * USDC);
    expect_err(env.deposit(&creator, 0), code(DividendsError::ZeroAmount));
    // Another rent payer than the config's.
    let stranger = env.funded_wallet(SOL);
    let mut deposit = env.deposit_ix(&creator.pubkey(), &env.mint, USDC);
    deposit.accounts[1].pubkey = stranger.pubkey();
    expect_err(env.send_paid_by(&stranger, &[deposit], &[&creator]), code(DividendsError::Unauthorized));
    // Another USDC account than the creator's own.
    let other_usdc = env.usdc_holding(&stranger.pubkey(), 10 * USDC);
    let mut deposit = env.deposit_ix(&creator.pubkey(), &env.mint, USDC);
    deposit.accounts[7].pubkey = other_usdc;
    let payer = env.payer.insecure_clone();
    expect_err(env.send_paid_by(&payer, &[deposit], &[&creator]), code(DividendsError::AccountMismatch));
    // Paused: nothing deposited.
    config.paused = true;
    env.put_config(&config);
    expect_err(env.deposit(&creator, USDC), code(DividendsError::Paused));
    assert!(!env.exists(&reserve_pda(&env.mint)));
}

// The internal audit of 2026-11-20 (R5; audit_l2_1's L2-C03, audit_l3_1's L3-C01, audit_v3_1's V3-C01, audit_v1_1's
// V1-C01): nothing re-bound a reserve to the curve's creator of the day, so its former owner kept the new creator out
// of it for good, with a request never taken or with 1 µUSDC anyone sends. A deposit by the creator of the day takes it
// over: every µUSDC it holds, a stranger's included, back to the former owner's own account, the request reset. Another
// owner's money is never kept; it is handed back.
#[test]
fn the_creator_of_the_day_takes_a_reserve_over_and_its_former_owner_gets_its_balance_back() {
    let mut env = Env::new();
    with_reserve(&mut env, 50 * USDC);
    let (old, new) = (env.creator.insecure_clone(), env.funded_wallet(SOL));
    let mint = env.mint;
    // The former owner asks it back and never takes it; a stranger sends 1 µUSDC.
    let request = env.request_withdrawal_ix(&old.pubkey(), &mint);
    env.send_paid_by(&old, &[request], &[]).unwrap();
    let vault = env.reserve_vault(&mint);
    stray(&mut env, &vault, 1);
    // pepper_curve hands the curve to another creator; the old owner deposits no more.
    env.put_curve(mint, new.pubkey());
    env.usdc_holding(&old.pubkey(), 10 * USDC);
    expect_err(env.deposit(&old, 10 * USDC), code(DividendsError::NotTheCreator));
    // The former owner's balance goes back to the former owner's own account and no other.
    env.usdc_holding(&new.pubkey(), 10 * USDC);
    let payer = env.payer.insecure_clone();
    let mut elsewhere = env.deposit_ix(&new.pubkey(), &mint, 10 * USDC);
    let last = elsewhere.accounts.len() - 1;
    elsewhere.accounts[last].pubkey = env.usdc_ata(&new.pubkey());
    expect_err(env.send_paid_by(&payer, &[elsewhere], &[&new]), code(DividendsError::AccountMismatch));
    let old_before = env.token_amount(&env.usdc_ata(&old.pubkey()));
    let sent = env.deposit(&new, 10 * USDC).unwrap();
    assert_eq!(env.token_amount(&env.usdc_ata(&old.pubkey())) - old_before, 50 * USDC + 1);
    let r = reserve(&env);
    assert_eq!((r.owner, r.withdrawal_requested_at), (new.pubkey(), 0));
    assert_eq!(reserve_balance(&env), 10 * USDC);
    let returned = event::<ReserveWithdrawn>(&sent.logs);
    assert_eq!((returned.mint, returned.owner, returned.amount), (mint, old.pubkey(), 50 * USDC + 1));
    let deposited = event::<ReserveDeposited>(&sent.logs);
    assert_eq!((deposited.owner, deposited.amount, deposited.balance), (new.pubkey(), 10 * USDC, 10 * USDC));
    // The former owner moves it no more; the new one, as any owner.
    let withdraw = env.withdraw_ix(&old.pubkey(), &mint);
    expect_err(env.send_paid_by(&old, &[withdraw], &[]), code(DividendsError::Unauthorized));
    let request = env.request_withdrawal_ix(&new.pubkey(), &mint);
    env.send_paid_by(&new, &[request], &[]).unwrap();

    // An eviction alone: nothing deposited, the former owner's balance back all the same.
    let mut env = Env::new();
    with_reserve(&mut env, 20 * USDC);
    let (old, new) = (env.creator.insecure_clone(), env.funded_wallet(SOL));
    env.put_curve(env.mint, new.pubkey());
    env.usdc_account(&new.pubkey());
    let old_before = env.token_amount(&env.usdc_ata(&old.pubkey()));
    env.deposit(&new, 0).unwrap();
    assert_eq!(env.token_amount(&env.usdc_ata(&old.pubkey())) - old_before, 20 * USDC);
    assert_eq!((reserve(&env).owner, reserve_balance(&env)), (new.pubkey(), 0));
    // Their own reserve takes no empty deposit.
    expect_err(env.deposit(&new, 0), code(DividendsError::ZeroAmount));
}

// ── fund_month_from_reserve ──────────────────────────────────────────────────

#[test]
fn a_month_the_reserve_covers_is_paid_from_it_with_peppers_fee() {
    let mut env = Env::new();
    let fee_account = with_reserve(&mut env, 200 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    // The payer holds no USDC account: a month the reserve covers never reads one.
    assert!(!env.exists(&env.usdc_ata(&env.payer.pubkey())));
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 2);
    let sent = env.fund_from_reserve(&funding).unwrap();
    assert_eq!(env.token_amount(&month.vault), 97 * USDC);
    assert_eq!(env.token_amount(&fee_account), 3 * USDC);
    assert_eq!(reserve_balance(&env), 100 * USDC);
    let d: UsdcDistributor = env.fetch(&month.distributor);
    assert_eq!((d.funder, d.funder_usdc_account, d.rent_payer), (reserve_pda(&env.mint), env.reserve_vault(&env.mint), env.payer.pubkey()));
    assert_eq!((d.total_amount, d.fronted_amount, d.fee_unpaid), (97 * USDC, 0, 0));
    assert_eq!((d.funded_by_fanex, d.rents_by_payer), (false, true));
    assert_eq!((d.claims_held_until, d.leaf_count), (env.now() + REVIEW_WINDOW_SECONDS, 2));
    let record: MonthRecord = env.fetch(&month_record_pda(&env.mint, MONTH));
    assert_eq!((record.status, record.distributor), (MONTH_STATUS_OPEN, month.distributor));
    let ev = event::<UsdcDistributorFundedFromReserve>(&sent.logs);
    assert_eq!(
        (ev.mint, ev.month, ev.total_amount, ev.from_reserve, ev.fronted, ev.fee_from_reserve, ev.fee_unpaid),
        (env.mint, MONTH, 97 * USDC, 97 * USDC, 0, 3 * USDC, 0)
    );
    // The holders claim as from any month once its review window has passed; what one never claims
    // goes back to the reserve at the close, by the closer, since a PDA never signs.
    env.past_review_window();
    env.usdc_account(&month.holders[0].0.pubkey());
    let claim = env.claim_ix(&month, 0);
    let sponsor = env.sponsor.insecure_clone();
    env.send_paid_by(&sponsor, &[claim], &[]).unwrap();
    assert_eq!(env.token_amount(&env.usdc_ata(&month.holders[0].0.pubkey())), 60 * USDC);
    env.set_time(d.expires_at);
    let closer = env.closer.insecure_clone();
    let close = env.close_ix(&closer.pubkey(), MONTH);
    let sent = env.send_logged_paid_by(&closer, &[close], &[]).unwrap();
    assert_eq!(reserve_balance(&env), 137 * USDC);
    let closed = event::<UsdcDistributorClosed>(&sent.logs);
    assert_eq!((closed.returned, closed.to), (37 * USDC, env.reserve_vault(&env.mint)));
}

#[test]
fn a_month_the_reserve_cannot_cover_is_fronted_by_the_payer_and_its_fee_owed() {
    let mut env = Env::new();
    let fee_account = with_reserve(&mut env, 90 * USDC);
    let payer_usdc = env.usdc_holding(&env.payer.pubkey(), 50 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 2);
    let sent = env.fund_from_reserve(&funding).unwrap();
    // The holders get the whole month: 90 from the reserve, 7 fronted.
    assert_eq!(env.token_amount(&month.vault), 97 * USDC);
    assert_eq!((reserve_balance(&env), env.token_amount(&payer_usdc), env.token_amount(&fee_account)), (0, 43 * USDC, 0));
    let d: UsdcDistributor = env.fetch(&month.distributor);
    assert_eq!((d.fronted_amount, d.fee_unpaid), (7 * USDC, 3 * USDC));
    let ev = event::<UsdcDistributorFundedFromReserve>(&sent.logs);
    assert_eq!((ev.from_reserve, ev.fronted, ev.fee_from_reserve, ev.fee_unpaid), (90 * USDC, 7 * USDC, 0, 3 * USDC));
    // A payer that cannot front its part funds nothing.
    let mut env = Env::new();
    with_reserve(&mut env, 90 * USDC);
    env.usdc_holding(&env.payer.pubkey(), 6 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 2);
    assert!(env.fund_from_reserve(&funding).is_err());
    assert_eq!(reserve_balance(&env), 90 * USDC);
    assert!(!env.exists(&month.distributor));
}

#[test]
fn the_fee_comes_from_what_the_reserve_has_left_after_the_holders() {
    let mut env = Env::new();
    let fee_account = with_reserve(&mut env, 98 * USDC);
    let month = month_of(&env, MONTH, &[97 * USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    env.fund_from_reserve(&funding).unwrap();
    assert_eq!((env.token_amount(&month.vault), env.token_amount(&fee_account), reserve_balance(&env)), (97 * USDC, USDC, 0));
    let d: UsdcDistributor = env.fetch(&month.distributor);
    assert_eq!((d.fronted_amount, d.fee_unpaid), (0, 2 * USDC));
}

#[test]
fn no_reserve_or_an_empty_one_funds_nothing() {
    let mut env = Env::new();
    env.write_config();
    env.put_usdc_config();
    let month = month_of(&env, MONTH, &[USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    expect_err(env.fund_from_reserve(&funding), anchor_code(ErrorCode::AccountNotInitialized));
    env.put_reserve(env.mint, env.creator.pubkey(), 0, 0);
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::ReserveEmpty));
    assert!(!env.exists(&month.distributor));
}

#[test]
fn one_key_alone_opens_no_month_from_a_reserve() {
    let mut env = Env::new();
    with_reserve(&mut env, 200 * USDC);
    let month = month_of(&env, MONTH, &[USDC]);
    let base = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    let (payer, approver) = (env.payer.insecure_clone(), env.approver.insecure_clone());
    // The payer signing as the approver too.
    let funding = ReserveFunding { approver: payer.pubkey(), ..base.clone() };
    let fund = env.fund_from_reserve_ix(&funding);
    expect_err(env.send_paid_by(&payer, &[fund], &[]), code(DividendsError::Unauthorized));
    // The approver signing as the rent payer too.
    let funding = ReserveFunding { rent_payer: approver.pubkey(), payer_usdc: env.usdc_ata(&approver.pubkey()), ..base.clone() };
    let fund = env.fund_from_reserve_ix(&funding);
    expect_err(env.send_paid_by(&approver, &[fund], &[]), code(DividendsError::Unauthorized));
    assert_eq!(reserve_balance(&env), 200 * USDC);
    env.fund_from_reserve(&base).unwrap();
}

#[test]
fn the_fee_account_and_the_usdc_config_are_pepper_curves_own() {
    let mut env = Env::new();
    env.write_config();
    let creator = env.creator.insecure_clone();
    env.usdc_holding(&creator.pubkey(), 200 * USDC);
    env.deposit(&creator, 200 * USDC).unwrap();
    let month = month_of(&env, MONTH, &[USDC]);
    let base = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    // No USDC config at its address: unreadable, never «no fee».
    expect_err(env.fund_from_reserve(&base), code(DividendsError::UsdcConfigUnreadable));
    env.put_usdc_config();
    // Another address for the config, another fee account.
    let funding = ReserveFunding { usdc_config: Pubkey::new_unique(), ..base.clone() };
    expect_err(env.fund_from_reserve(&funding), anchor_code(ErrorCode::ConstraintSeeds));
    let stranger_usdc = env.usdc_account(&Pubkey::new_unique());
    let funding = ReserveFunding { fee_usdc_account: stranger_usdc, ..base.clone() };
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::AccountMismatch));
    // A USDC config on another USDC than the program's.
    let mut written: pepper_curve::state::UsdcConfig = env.fetch(&usdc_config_pda());
    written.usdc_mint = Pubkey::new_unique();
    env.put(usdc_config_pda(), account_data(&written, pepper_curve::state::UsdcConfig::INIT_SPACE), pepper_curve::ID);
    expect_err(env.fund_from_reserve(&base), code(DividendsError::AccountMismatch));
    assert_eq!(reserve_balance(&env), 200 * USDC);
}

#[test]
fn a_month_is_never_funded_twice_whatever_the_source() {
    let mut env = Env::new();
    with_reserve(&mut env, 200 * USDC);
    let month = month_of(&env, MONTH, &[USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    env.fund_from_reserve(&funding).unwrap();
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::MonthAlreadyFunded));
    // Nor by the payer's own funding, nor topped up: the reserve never signs.
    let payer = env.payer.insecure_clone();
    env.usdc_holding(&payer.pubkey(), 10 * USDC);
    let init = env.funding(&payer.pubkey(), month.tree.root, month.total, 1);
    expect_err(env.fund(&init, &payer), code(DividendsError::MonthAlreadyFunded));
    let top_up = env.top_up_ix(&payer.pubkey(), MONTH, USDC);
    let approver = env.approver.insecure_clone();
    expect_err(env.send_paid_by(&payer, &[top_up], &[&approver]), code(DividendsError::Unauthorized));
    assert_eq!(reserve_balance(&env), 200 * USDC - USDC - reserve_fee(USDC));
}

/// Pepper's 3% of a month whose holders' total is `total`, as the program floors it.
fn reserve_fee(total: u64) -> u64 {
    pepper_dividends::validation::reserve_month_fee(total)
}

// ── void_distributor on a reserve's month ────────────────────────────────────

#[test]
fn a_void_of_a_short_month_hands_the_payer_its_part_back_and_the_rest_to_the_reserve() {
    let mut env = Env::new();
    with_reserve(&mut env, 90 * USDC);
    let payer_usdc = env.usdc_holding(&env.payer.pubkey(), 7 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 2);
    env.fund_from_reserve(&funding).unwrap();
    assert_eq!((reserve_balance(&env), env.token_amount(&payer_usdc)), (0, 0));
    let admin = env.admin.insecure_clone();
    let void = env.void_ix(&admin.pubkey(), MONTH);
    let sent = env.send_logged_paid_by(&admin, &[void], &[]).unwrap();
    assert_eq!((env.token_amount(&payer_usdc), reserve_balance(&env)), (7 * USDC, 90 * USDC));
    let fronted = event::<UsdcDistributorFrontedReturned>(&sent.logs);
    assert_eq!((fronted.month, fronted.amount, fronted.to), (MONTH, 7 * USDC, payer_usdc));
    let voided = event::<UsdcDistributorVoided>(&sent.logs);
    assert_eq!((voided.returned, voided.to), (90 * USDC, env.reserve_vault(&env.mint)));
    let record: MonthRecord = env.fetch(&month_record_pda(&env.mint, MONTH));
    assert_eq!(record.status, MONTH_STATUS_VOIDED);
    // Funded again under the right root, it fronts the same part again, from the payer's own USDC.
    env.fund_from_reserve(&env.reserve_funding(MONTH, month.tree.root, month.total, 2)).unwrap();
    assert_eq!((reserve_balance(&env), env.token_amount(&payer_usdc)), (0, 0));
    // Another account than the recorded rent payer's own is refused.
    let mut env = Env::new();
    with_reserve(&mut env, 90 * USDC);
    env.usdc_holding(&env.payer.pubkey(), 7 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH, month.tree.root, month.total, 2)).unwrap();
    let stranger_usdc = env.usdc_account(&Pubkey::new_unique());
    let accounts = SettleAccounts { rent_payer_usdc_account: stranger_usdc, ..env.settle_accounts(&env.mint, MONTH) };
    let void = env.void_ix_with(&admin_of(&env).pubkey(), &accounts);
    let admin = admin_of(&env);
    expect_err(env.send_paid_by(&admin, &[void], &[]), code(DividendsError::AccountMismatch));
}

fn admin_of(env: &Env) -> Keypair {
    env.admin.insecure_clone()
}

// ── The internal audit of 2026-11-20: the close, a month's owner, its key ─────

// R1 at its root (audit_l2_1's L2-C01, audit_v2_1's V2-C01, audit_v4_1's V4-C01, audit_v3_1's V3-N01): a reserve of
// 1 µUSDC, a stranger's or its owner's, made the payer front a month almost whole, and at its close the unclaimed part
// of the payer's money went into the reserve, its owner's to withdraw, even a former owner's while the curve was
// another creator's. The close hands the payer back what it fronted first, as the void does.
#[test]
fn a_close_hands_the_payer_back_what_it_fronted_first() {
    let mut env = Env::new();
    with_reserve(&mut env, 1);
    // The curve has passed to another creator meanwhile: the payer's money is the payer's whoever holds the curve.
    let other = env.funded_wallet(SOL);
    env.put_curve(env.mint, other.pubkey());
    let payer_usdc = env.usdc_holding(&env.payer.pubkey(), 97 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH, month.tree.root, month.total, 2)).unwrap();
    assert_eq!(env.fetch::<UsdcDistributor>(&month.distributor).fronted_amount, 97 * USDC - 1);
    assert_eq!(env.token_amount(&payer_usdc), 1);
    // One holder claims 60, the other never does: the 37 are the payer's, none reaches the reserve.
    claim_first(&mut env, &month);
    let sent = close_at_expiry(&mut env, &month);
    assert_eq!((env.token_amount(&payer_usdc), reserve_balance(&env)), (1 + 37 * USDC, 0));
    let fronted = event::<UsdcDistributorFrontedReturned>(&sent.logs);
    assert_eq!((fronted.month, fronted.amount, fronted.to), (MONTH, 37 * USDC, payer_usdc));
    let closed = event::<UsdcDistributorClosed>(&sent.logs);
    assert_eq!((closed.returned, closed.to), (0, env.reserve_vault(&env.mint)));

    // Fronted for in part: the payer's 7 first, the rest of what nobody claimed back to the reserve.
    let mut env = Env::new();
    with_reserve(&mut env, 90 * USDC);
    let payer_usdc = env.usdc_holding(&env.payer.pubkey(), 7 * USDC);
    let month = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH, month.tree.root, month.total, 2)).unwrap();
    claim_first(&mut env, &month);
    let sent = close_at_expiry(&mut env, &month);
    assert_eq!((env.token_amount(&payer_usdc), reserve_balance(&env)), (7 * USDC, 30 * USDC));
    assert_eq!(event::<UsdcDistributorFrontedReturned>(&sent.logs).amount, 7 * USDC);
    assert_eq!(event::<UsdcDistributorClosed>(&sent.logs).returned, 30 * USDC);
}

// R5's other half (audit_l1_2's L1-C03, audit_l2_1's L2-C02, audit_l3_1's L3-C02, audit_v3_1's V3-C02, audit_v1_1's
// V1-C03): a month a reserve funded settled into whoever owned the reserve at its close or its void, so A's own money
// funded a month, the curve passed to B, B took the reserve, and what A's holders never claimed, or A's whole month
// voided, landed in B's reserve. A month settles to whoever funded it: into the reserve while it is theirs, else into
// their own account.
#[test]
fn a_reserve_month_settles_to_whoever_funded_it_once_the_reserve_changed_hands() {
    let mut env = Env::new();
    with_reserve(&mut env, 200 * USDC);
    let (a, b) = (env.creator.insecure_clone(), env.funded_wallet(SOL));
    let mint = env.mint;
    // Two months paid whole from A's money, one to close and one to void, each recording A as its funding owner.
    let kept = month_of(&env, MONTH, &[60 * USDC, 37 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH, kept.tree.root, kept.total, 2)).unwrap();
    assert_eq!(env.fetch::<UsdcDistributor>(&kept.distributor).reserve_owner, a.pubkey());
    let wrong = month_of(&env, MONTH + 1, &[50 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH + 1, wrong.tree.root, wrong.total, 1)).unwrap();
    let left = 200 * USDC - 97 * USDC - reserve_fee(97 * USDC) - 50 * USDC - reserve_fee(50 * USDC);
    // The curve passes to B, whose deposit takes the reserve over: A's balance back to A.
    env.put_curve(mint, b.pubkey());
    env.usdc_holding(&b.pubkey(), USDC);
    let a_usdc = env.usdc_ata(&a.pubkey());
    let a_before = env.token_amount(&a_usdc);
    env.deposit(&b, USDC).unwrap();
    assert_eq!(env.token_amount(&a_usdc) - a_before, left);
    // A's month voided: its 50 to A's own account, never into B's reserve.
    let admin = admin_of(&env);
    let void = env.void_ix(&admin.pubkey(), MONTH + 1);
    let sent = env.send_logged_paid_by(&admin, &[void], &[]).unwrap();
    let voided = event::<UsdcDistributorVoided>(&sent.logs);
    assert_eq!((voided.returned, voided.to), (50 * USDC, a_usdc));
    // A's other month, one holder claimed, closed at its expiry: the 37 nobody claimed are A's too.
    claim_first(&mut env, &kept);
    let sent = close_at_expiry(&mut env, &kept);
    let closed = event::<UsdcDistributorClosed>(&sent.logs);
    assert_eq!((closed.returned, closed.to), (37 * USDC, a_usdc));
    assert_eq!(env.token_amount(&a_usdc) - a_before, left + 50 * USDC + 37 * USDC);
    assert_eq!((reserve(&env).owner, reserve_balance(&env)), (b.pubkey(), USDC));
    // Another account than the funding owner's own is refused.
    let mut env = Env::new();
    with_reserve(&mut env, 100 * USDC);
    let month = month_of(&env, MONTH, &[50 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(MONTH, month.tree.root, month.total, 1)).unwrap();
    let stranger_usdc = env.usdc_account(&Pubkey::new_unique());
    let accounts = SettleAccounts { funding_owner_usdc_account: stranger_usdc, ..env.settle_accounts(&env.mint, MONTH) };
    let admin = admin_of(&env);
    let void = env.void_ix_with(&admin.pubkey(), &accounts);
    expect_err(env.send_paid_by(&admin, &[void], &[]), code(DividendsError::AccountMismatch));
    let accounts = SettleAccounts { funder: Pubkey::new_unique(), ..env.settle_accounts(&env.mint, MONTH) };
    let void = env.void_ix_with(&admin.pubkey(), &accounts);
    expect_err(env.send_paid_by(&admin, &[void], &[]), code(DividendsError::AccountMismatch));
}

// R2 (audit_l1_1's L1-C04, audit_l3_1's L3-C06, audit_v1_1's V1-C04, audit_v2_1's V2-C06): the month key bound no real
// time. With no request pending any key opened a month from the reserve (0, -1, a month to come); with one pending, any
// key never funded and dated before it (202001), so the approver and the payer together emptied a reserve its owner
// asked back. Every key is now a month whose holders are fixed, and with a request pending one still due at it.
#[test]
fn a_month_key_binds_real_time_and_a_pending_request_bars_a_month_long_past() {
    /// A month of `key` funded from the reserve, refused with `error`, the reserve as it was.
    fn refused(env: &mut Env, key: i64, error: DividendsError) {
        let before = reserve_balance(env);
        let month = month_of(env, key, &[970 * USDC]);
        let funding = env.reserve_funding(key, month.tree.root, month.total, 1);
        expect_err(env.fund_from_reserve(&funding), code(error));
        assert_eq!(reserve_balance(env), before, "{key}");
    }
    let mut env = Env::new();
    with_reserve(&mut env, 1_000 * USDC);
    let creator = env.creator.insecure_clone();
    // No request pending: keys outside the calendar, and months whose holders are not fixed yet.
    for key in [0, -1, 999_999, 202_013] {
        refused(&mut env, key, DividendsError::InvalidMonth);
    }
    for key in [NOVEMBER, 202_812] {
        refused(&mut env, key, DividendsError::MonthNotAccrued);
    }
    // A request at the start of 11 November 2026, ten days after October's holders were fixed.
    env.set_time(NOV_1_2026 + 10 * DAY);
    let request = env.request_withdrawal_ix(&creator.pubkey(), &env.mint);
    env.send_paid_by(&creator, &[request], &[]).unwrap();
    // A key never funded and long past, and September, due to the end of 10 November: the reserve is kept.
    refused(&mut env, 202_001, DividendsError::MonthNoLongerDue);
    refused(&mut env, 202_609, DividendsError::MonthNoLongerDue);
    // October, accrued before the request and due to the end of 10 December: paid from the reserve.
    let october = month_of(&env, OCTOBER, &[50 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(OCTOBER, october.tree.root, october.total, 1)).unwrap();
    assert_eq!(reserve_balance(&env), 1_000 * USDC - 50 * USDC - reserve_fee(50 * USDC));
}

// The months the reserve's first program funded record no funding owner, their bytes reserved zeros (the round's
// CRITIC-N02, kept): they void and close under this one, what the payer fronted first, the rest into the reserve's vault
// as they always did, whoever holds the reserve now.
#[test]
fn a_reserve_month_the_first_program_funded_still_voids_and_closes() {
    let mut env = Env::new();
    env.write_config();
    let reserve = env.put_reserve(env.mint, env.creator.pubkey(), 0, 0);
    let vault = env.reserve_vault(&env.mint);
    let payer_usdc = env.usdc_holding(&env.payer.pubkey(), 0);
    for month in [MONTH, MONTH + 1] {
        let mut written = env.usdc_distributor(env.mint, month, reserve, [7; 32], 97 * USDC, 2);
        (written.fronted_amount, written.fee_unpaid) = (7 * USDC, 3 * USDC);
        assert_eq!((written.funder_usdc_account, written.reserve_owner), (vault, Pubkey::default()));
        env.put_funded_month(&written);
    }
    // The reserve has changed hands since.
    env.put_reserve(env.mint, Pubkey::new_unique(), 0, 0);
    let admin = admin_of(&env);
    let void = env.void_ix(&admin.pubkey(), MONTH);
    env.send_paid_by(&admin, &[void], &[]).unwrap();
    assert_eq!((env.token_amount(&payer_usdc), env.token_amount(&vault)), (7 * USDC, 90 * USDC));
    let d: UsdcDistributor = env.fetch(&distributor_pda(&env.mint, MONTH + 1));
    env.set_time(d.expires_at);
    let closer = env.closer.insecure_clone();
    let close = env.close_ix(&closer.pubkey(), MONTH + 1);
    let sent = env.send_logged_paid_by(&closer, &[close], &[]).unwrap();
    assert_eq!((env.token_amount(&payer_usdc), env.token_amount(&vault)), (14 * USDC, 180 * USDC));
    let closed = event::<UsdcDistributorClosed>(&sent.logs);
    assert_eq!((closed.returned, closed.to), (90 * USDC, vault));
}

// ── The withdrawal ───────────────────────────────────────────────────────────

#[test]
fn a_withdrawal_waits_45_days_and_meanwhile_pays_only_the_months_accrued_before() {
    let mut env = Env::new();
    with_reserve(&mut env, 300 * USDC);
    let creator = env.creator.insecure_clone();
    // Ten days after October's holders were fixed.
    env.set_time(NOV_1_2026 + 10 * DAY);
    let request = env.request_withdrawal_ix(&creator.pubkey(), &env.mint);
    let sent = env.send_logged_paid_by(&creator, &[request], &[]).unwrap();
    let requested_at = env.now();
    assert_eq!(reserve(&env).withdrawal_requested_at, requested_at);
    let ev = event::<ReserveWithdrawalRequested>(&sent.logs);
    assert_eq!(
        (ev.mint, ev.owner, ev.requested_at, ev.withdrawable_at),
        (env.mint, creator.pubkey(), requested_at, requested_at + 45 * DAY)
    );
    // No deposit meanwhile.
    env.usdc_holding(&creator.pubkey(), USDC);
    expect_err(env.deposit(&creator, USDC), code(DividendsError::WithdrawalPending));
    // October, accrued before the request, is paid; November, accrued after, is not: neither before its holders are
    // fixed (`MonthNotAccrued`, since the internal audit of 2026-11-20) nor once they are, the request pending.
    let october = month_of(&env, OCTOBER, &[50 * USDC]);
    env.fund_from_reserve(&env.reserve_funding(OCTOBER, october.tree.root, october.total, 1)).unwrap();
    let november = month_of(&env, NOVEMBER, &[50 * USDC]);
    let funding = env.reserve_funding(NOVEMBER, november.tree.root, november.total, 1);
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::MonthNotAccrued));
    env.set_time(pepper_dividends::validation::month_record_instant(NOVEMBER).unwrap() + DAY);
    let funding = env.reserve_funding(NOVEMBER, november.tree.root, november.total, 1);
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::MonthAfterWithdrawalRequest));
    let left = 300 * USDC - 50 * USDC - reserve_fee(50 * USDC);
    assert_eq!(reserve_balance(&env), left);
    // A second too early, then due: the owner alone signs and pays, and takes everything.
    let withdraw = env.withdraw_ix(&creator.pubkey(), &env.mint);
    env.set_time(requested_at + RESERVE_WITHDRAWAL_DELAY_SECONDS - 1);
    expect_err(env.send_paid_by(&creator, &[withdraw.clone()], &[]), code(DividendsError::WithdrawalNotReady));
    env.set_time(requested_at + RESERVE_WITHDRAWAL_DELAY_SECONDS);
    let before = env.token_amount(&env.usdc_ata(&creator.pubkey()));
    let sent = env.send_logged_paid_by(&creator, &[withdraw], &[]).unwrap();
    assert_eq!(env.token_amount(&env.usdc_ata(&creator.pubkey())) - before, left);
    assert_eq!((reserve_balance(&env), reserve(&env).withdrawal_requested_at), (0, 0));
    let ev = event::<ReserveWithdrawn>(&sent.logs);
    assert_eq!((ev.mint, ev.owner, ev.amount), (env.mint, creator.pubkey(), left));
    // The reserve stays, for a deposit to come, which reopens it to every month.
    env.deposit(&creator, USDC).unwrap();
    assert_eq!(reserve_balance(&env), USDC);
}

#[test]
fn only_the_owner_requests_cancels_or_withdraws() {
    let mut env = Env::new();
    with_reserve(&mut env, 10 * USDC);
    let creator = env.creator.insecure_clone();
    let stranger = env.funded_wallet(SOL);
    env.usdc_account(&stranger.pubkey());
    let mint = env.mint;
    for ix in [
        env.request_withdrawal_ix(&stranger.pubkey(), &mint),
        env.cancel_withdrawal_ix(&stranger.pubkey(), &mint),
        env.withdraw_ix(&stranger.pubkey(), &mint),
    ] {
        expect_err(env.send_paid_by(&stranger, &[ix], &[]), code(DividendsError::Unauthorized));
    }
    // Nothing pending: no cancel, no withdrawal.
    let cancel = env.cancel_withdrawal_ix(&creator.pubkey(), &mint);
    expect_err(env.send_paid_by(&creator, &[cancel.clone()], &[]), code(DividendsError::NoWithdrawalPending));
    let withdraw = env.withdraw_ix(&creator.pubkey(), &mint);
    expect_err(env.send_paid_by(&creator, &[withdraw], &[]), code(DividendsError::NoWithdrawalPending));
    // One request at a time; a cancel resets it.
    let request = env.request_withdrawal_ix(&creator.pubkey(), &mint);
    env.send_paid_by(&creator, &[request.clone()], &[]).unwrap();
    expect_err(env.send_paid_by(&creator, &[request], &[]), code(DividendsError::WithdrawalPending));
    let sent = env.send_logged_paid_by(&creator, &[cancel], &[]).unwrap();
    assert_eq!(reserve(&env).withdrawal_requested_at, 0);
    let ev = event::<ReserveWithdrawalCancelled>(&sent.logs);
    assert_eq!((ev.mint, ev.owner), (mint, creator.pubkey()));
    assert_eq!(reserve_balance(&env), 10 * USDC);
}

#[test]
fn a_pause_stops_deposits_and_fundings_never_a_withdrawal() {
    let mut env = Env::new();
    with_reserve(&mut env, 100 * USDC);
    let creator = env.creator.insecure_clone();
    let mut config = env.dividends_config();
    config.paused = true;
    env.put_config(&config);
    env.usdc_holding(&creator.pubkey(), USDC);
    expect_err(env.deposit(&creator, USDC), code(DividendsError::Paused));
    let month = month_of(&env, MONTH, &[USDC]);
    let funding = env.reserve_funding(MONTH, month.tree.root, month.total, 1);
    expect_err(env.fund_from_reserve(&funding), code(DividendsError::Paused));
    let mint = env.mint;
    let request = env.request_withdrawal_ix(&creator.pubkey(), &mint);
    env.send_paid_by(&creator, &[request], &[]).unwrap();
    let now = env.now();
    env.set_time(now + RESERVE_WITHDRAWAL_DELAY_SECONDS);
    let withdraw = env.withdraw_ix(&creator.pubkey(), &mint);
    env.send_paid_by(&creator, &[withdraw], &[]).unwrap();
    assert_eq!(reserve_balance(&env), 0);
}

#[test]
fn a_withdrawal_needs_the_owners_own_usdc_account() {
    let mut env = Env::new();
    with_reserve(&mut env, 10 * USDC);
    let creator = env.creator.insecure_clone();
    let mint = env.mint;
    let request = env.request_withdrawal_ix(&creator.pubkey(), &mint);
    env.send_paid_by(&creator, &[request], &[]).unwrap();
    let now = env.now();
    env.set_time(now + RESERVE_WITHDRAWAL_DELAY_SECONDS);
    let other = env.usdc_account(&Pubkey::new_unique());
    let mut withdraw = env.withdraw_ix(&creator.pubkey(), &mint);
    withdraw.accounts[4].pubkey = other;
    expect_err(env.send_paid_by(&creator, &[withdraw], &[]), code(DividendsError::AccountMismatch));
    assert_eq!(reserve_balance(&env), 10 * USDC);
}

/// The app's compute limits of the four moves (`RESERVE_MOVE_CU_LIMIT` in
/// lib/solana/pepper-dividends/reserve-moves-rules.ts, measured on devnet on 2026-11-19), less
/// the 300 units of the two compute-budget instructions each message opens with: a move past its
/// limit is refused at the co-sign's simulation, so a creator could neither deposit nor take
/// their money back.
const DEPOSIT_UNITS: u64 = 150_000 - 300;
const REQUEST_OR_CANCEL_UNITS: u64 = 30_000 - 300;
const WITHDRAWAL_UNITS: u64 = 100_000 - 300;

#[test]
fn each_move_fits_the_compute_limit_the_app_gives_it() {
    let mut env = Env::new();
    env.write_config();
    let creator = env.creator.insecure_clone();
    let sponsor = env.sponsor.insecure_clone();
    let mint = env.mint;
    env.usdc_holding(&creator.pubkey(), 20 * USDC);
    // The heaviest deposit opens the reserve and its vault.
    let first = env.deposit(&creator, 10 * USDC).unwrap().compute_units;
    let later = env.deposit(&creator, 10 * USDC).unwrap().compute_units;
    let request = env.request_withdrawal_ix(&creator.pubkey(), &mint);
    let requested = env.send_logged_paid_by(&sponsor, &[request.clone()], &[&creator]).unwrap().compute_units;
    let cancel = env.cancel_withdrawal_ix(&creator.pubkey(), &mint);
    let cancelled = env.send_logged_paid_by(&sponsor, &[cancel], &[&creator]).unwrap().compute_units;
    env.send_paid_by(&sponsor, &[request], &[&creator]).unwrap();
    // The heaviest withdrawal: the owner's USDC account closed, so the message opens it first.
    let owner_usdc = env.usdc_ata(&creator.pubkey());
    let close = spl_token::instruction::close_account(&spl_token::ID, &owner_usdc, &creator.pubkey(), &creator.pubkey(), &[]).unwrap();
    env.send_paid_by(&creator, &[close], &[]).unwrap();
    let now = env.now();
    env.set_time(now + RESERVE_WITHDRAWAL_DELAY_SECONDS);
    let reopen = env.reopen_usdc_ix(&sponsor.pubkey(), &creator.pubkey());
    let withdraw = env.withdraw_ix(&creator.pubkey(), &mint);
    let withdrawn = env.send_logged_paid_by(&sponsor, &[reopen, withdraw], &[&creator]).unwrap().compute_units;
    assert_eq!(env.token_amount(&owner_usdc), 20 * USDC);
    println!(
        "reserve moves: deposit {first} (first) {later} (later), request {requested}, cancel {cancelled}, withdrawal {withdrawn} (account reopened) compute units"
    );
    assert!(first <= DEPOSIT_UNITS && later <= DEPOSIT_UNITS, "deposits {first}, {later}");
    assert!(requested <= REQUEST_OR_CANCEL_UNITS && cancelled <= REQUEST_OR_CANCEL_UNITS, "request {requested}, cancel {cancelled}");
    assert!(withdrawn <= WITHDRAWAL_UNITS, "withdrawal {withdrawn}");
}
