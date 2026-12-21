//! The compute units every sponsored USDC trade consumes, case by case, and the limit the app asks for
//! each (docs/solana/SPONSORED-TRANSACTIONS.md §3.5 and §3.2 *The USDC pool*; PEPPER-CURVE-PROGRAM.md §13).
//!
//! A case is the message the app builds (`sponsored-usdc-trade-message.ts`, `sponsored-usdc-pool-message.ts`):
//! the two compute-budget instructions; the strict `Create` of the wallet's account when the case opens one
//! (no data, as `@solana/spl-token` sends it; with `walletPaysOpenings: false` its `SetAuthority` to the
//! sponsor after it, measured too); the venue's trade, `buy_exact_in` or `sell_exact_in` on the
//! curve, CPMM's `swap_base_input` on a graduated token's pool; a buyback's `BurnChecked`; a full sale's
//! `CloseAccount`; and the top-up as two `TransferChecked`, the sponsor's share then the fee account's, the
//! heavier of its two shapes. Compiled as a v0 message with no lookup table, the sponsor its fee payer and
//! the wallet the other signer, and landed under the limit the app asks for the case (`limit_for`).
//!
//! The bank is mainnet's wherever the units depend on it: the program under the upgradeable loader (the
//! tree's build, or mainnet's bytes through `PEPPER_CURVE_SO`), p-token at `Tokenkeg…`, Raydium's CPMM as
//! `fixtures.rs` pins it, Circle's USDC address as the config's mint, mainnet's rent. The associated-token
//! program is LiteSVM 0.6.1's own (SPL ATA 1.1.1): mainnet's may differ, an assumption the margin carries.
//! Every key a derivation reads is fixed (the wallet, the sponsor, the mints), so the units are exact; a
//! wallet or a mint whose PDA bump takes more tries pays 1,500 units for each, which the margin holds.
//!
//! Each case lands on every path the program branches on (the curve's kind and its account 8, a graduating
//! buy and its partial fill, the launch window with its waiver; a lent account's close beside the owner's,
//! a lent opening beside the wallet's; on the pool, the token's side of the pair), and its measure is the
//! heaviest: `UNITS` pins every one, and
//! `lib/solana/trade-compute-budget.test.ts` reads it to hold the app's limits to `limit_for`.

mod common;
mod migration_common;

use anchor_lang::solana_program::program_option::COption;
use anchor_lang::solana_program::program_pack::Pack;
use anchor_spl::associated_token::get_associated_token_address as ata;
use anchor_spl::associated_token::spl_associated_token_account;
use anchor_spl::token::spl_token;
use common::*;
use migration_common::{MAINNET_RENT, P_TOKEN_SO};
use pepper_curve::constants::*;
use pepper_curve::events::GraduationReadyUsdc;
use pepper_curve::raydium::{CPMM_AUTH_SEED, CPMM_OBSERVATION_SEED, CPMM_POOL_LP_MINT_SEED, CPMM_POOL_VAULT_SEED};
use pepper_curve::state::{CurveUsdc, UsdcConfig};
use pepper_curve::validation::creator_usdc_account_required;
use pepper_curve_math::{quote_buy, quote_sell, BuyQuote, CurveState};
use solana_sdk::{
    compute_budget::ComputeBudgetInstruction,
    hash::hash,
    instruction::{AccountMeta, Instruction},
    message::{v0, VersionedMessage},
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    signer::keypair::keypair_from_seed,
    system_program, sysvar,
    transaction::VersionedTransaction,
};

// ── The limit a case asks for ────────────────────────────────────────────────

/// The Lighthouse assertions Phantom adds to a sponsored message without raising its limit
/// (SPONSORED-TRANSACTIONS.md §3.1, read from the co-sign's log of a USDC curve sale).
const WALLET_ASSERTIONS: u64 = 11;
/// The heaviest Lighthouse instruction among 55 in 30 public mainnet transactions sampled on 2026-11-22
/// (4,698 units), rounded up: an assertion costs 496 to 4,698, median 810.
const ASSERTION_UNITS: u64 = 4_700;
/// The margin taken on the measured units plus the assertions' allowance.
const MARGIN_PERCENT: u64 = 30;

/// The limit the app asks for a case whose heaviest path consumed `measured`: `ceil(1.3 × (measured +
/// 11 × 4,700))`, rounded up to a whole thousand (`usdcTradeLimitFor` in `trade-compute-budget.ts`).
fn limit_for(measured: u64) -> u32 {
    let with_margin = (measured + WALLET_ASSERTIONS * ASSERTION_UNITS) * (100 + MARGIN_PERCENT);
    u32::try_from(with_margin.div_ceil(100 * 1_000) * 1_000).unwrap()
}

/// The units each case consumed on each path, on the tree's build, SBPF v3 since 2026-12-21, under LiteSVM 0.14
/// (Agave 4.1): mainnet's v0 N+6 takes 1,400 to 1,916 more on the curve's paths under the same runtime, until its
/// SBPF v3 upgrade, and the pool's paths, Raydium's alone, the same. A case's measure is its heaviest path.
/// `lib/solana/trade-compute-budget.test.ts` reads this table: keep one row per line, `("case", "path", units)`.
const UNITS: &[(&str, &str, u64)] = &[
    ("curve_buy", "equity", 37_295),
    ("curve_buy", "revenue", 41_745),
    ("curve_buy", "equity-graduates", 38_154),
    ("curve_buy", "revenue-partial-graduates", 42_956),
    ("curve_buy", "equity-window-waiver", 41_264),
    ("curve_buy", "equity-window-waiver-graduates", 42_123),
    ("curve_buy", "revenue-window-waiver-partial-graduates", 46_732),
    ("curve_buy_open", "equity", 50_773),
    ("curve_buy_open", "revenue", 55_223),
    ("curve_buy_open", "equity-graduates", 51_632),
    ("curve_buy_open", "revenue-partial-graduates", 56_434),
    ("curve_buy_open", "equity-window-waiver", 54_742),
    ("curve_buy_open", "equity-window-waiver-graduates", 55_601),
    ("curve_buy_open", "revenue-window-waiver-partial-graduates", 60_210),
    ("curve_buy_open", "revenue-window-waiver-partial-graduates/lent-opening", 60_354),
    ("curve_buyback", "equity", 37_432),
    ("curve_buyback", "equity-graduates", 38_291),
    ("curve_buyback", "equity-window-waiver", 41_401),
    ("curve_buyback", "equity-window-waiver-graduates", 42_260),
    ("curve_buyback_open", "equity", 50_907),
    ("curve_buyback_open", "equity-graduates", 51_766),
    ("curve_buyback_open", "equity-window-waiver", 54_876),
    ("curve_buyback_open", "equity-window-waiver-graduates", 55_735),
    ("curve_buyback_open", "equity-window-waiver-graduates/lent-opening", 55_879),
    ("curve_sell", "partial", 36_275),
    ("curve_sell_open", "partial", 49_753),
    ("curve_sell_open", "partial/lent-opening", 49_897),
    ("curve_sell_close", "owner-close", 36_394),
    ("curve_sell_close", "sponsor-close", 36_405),
    ("curve_sell_open_close", "owner-close", 49_870),
    ("curve_sell_open_close", "sponsor-close", 49_883),
    ("curve_sell_open_close", "sponsor-close/lent-opening", 50_027),
    ("pool_buy", "below", 25_359),
    ("pool_buy", "above", 25_357),
    ("pool_buy_open", "below", 38_837),
    ("pool_buy_open", "above", 38_835),
    ("pool_buy_open", "below/lent-opening", 38_978),
    ("pool_buy_open", "above/lent-opening", 38_976),
    ("pool_buyback", "below", 25_496),
    ("pool_buyback", "above", 25_494),
    ("pool_buyback_open", "below", 38_971),
    ("pool_buyback_open", "above", 38_969),
    ("pool_buyback_open", "below/lent-opening", 39_112),
    ("pool_buyback_open", "above/lent-opening", 39_110),
    ("pool_sell", "below", 25_278),
    ("pool_sell", "above", 25_280),
    ("pool_sell_open", "below", 38_756),
    ("pool_sell_open", "above", 38_758),
    ("pool_sell_open", "below/lent-opening", 38_897),
    ("pool_sell_open", "above/lent-opening", 38_899),
    ("pool_sell_close", "below/owner-close", 25_397),
    ("pool_sell_close", "below/sponsor-close", 25_405),
    ("pool_sell_close", "above/owner-close", 25_399),
    ("pool_sell_close", "above/sponsor-close", 25_407),
    ("pool_sell_open_close", "below/owner-close", 38_873),
    ("pool_sell_open_close", "below/sponsor-close", 38_883),
    ("pool_sell_open_close", "above/owner-close", 38_875),
    ("pool_sell_open_close", "above/sponsor-close", 38_885),
    ("pool_sell_open_close", "below/sponsor-close/lent-opening", 39_024),
    ("pool_sell_open_close", "above/sponsor-close/lent-opening", 39_026),
];

/// A case's measure: its heaviest path.
fn measure_of(case: &str) -> u64 {
    UNITS.iter().filter(|(c, _, _)| *c == case).map(|(_, _, u)| *u).max().unwrap_or_else(|| panic!("no units pinned for {case}"))
}

/// The limit a case's message carries: the one the app asks for it.
fn requested(case: &str) -> u32 {
    limit_for(measure_of(case))
}

/// The app's price, `USDC_CURVE_TRADE_CU_PRICE` and `USDC_POOL_TRADE_CU_PRICE`: it changes no unit.
const CU_PRICE: u64 = 50_000;

// ── The bank ─────────────────────────────────────────────────────────────────

/// Circle's USDC on mainnet: the wallets' USDC accounts are its associated accounts there.
const USDC_MINT: Pubkey = Pubkey::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
const AMM_CONFIG_FIXTURE: &str = "raydium_cpmm_amm_config.json";
const CREATE_POOL_FEE_FIXTURE: &str = "raydium_cpmm_create_pool_fee.json";
/// The golden vectors' clock for every buy outside the launch window.
const NOW: i64 = 1_800_000_600;
/// How long before the buy a curve inside its launch window was launched.
const WINDOW_AGE: i64 = 10;
/// The top-up's two transfers: the sponsor's share (the network's line and an opening), then the fee
/// account's rest.
const SPONSOR_SHARE: u64 = 250_000;
const FEE_SHARE: u64 = 50_000;

fn key(label: &str) -> Keypair {
    keypair_from_seed(&hash(format!("pepper:usdc-trade-compute-units:{label}").as_bytes()).to_bytes()).unwrap()
}

fn sponsor() -> Keypair {
    key("sponsor")
}

fn wallet() -> Keypair {
    key("wallet")
}

/// The curve's token mint, fixed so its derivations cost the same at every run.
fn curve_mint() -> Pubkey {
    key("mint").pubkey()
}

/// A fixed mint that sorts below Circle's USDC (CPMM's token 0) or above it (token 1).
fn pool_mint(below_usdc: bool) -> Pubkey {
    (0..)
        .map(|i| key(&format!("pool-mint-{i}")).pubkey())
        .find(|m| (*m < USDC_MINT) == below_usdc)
        .unwrap()
}

/// How many tries `find_program_address` takes for `owner`'s associated account of `mint`: each try past
/// the first costs 1,500 units.
fn ata_tries(owner: &Pubkey, mint: &Pubkey) -> u16 {
    let (_, bump) =
        Pubkey::find_program_address(&[owner.as_ref(), spl_token::ID.as_ref(), mint.as_ref()], &spl_associated_token_account::ID);
    256 - u16::from(bump)
}

/// Mainnet's bank where the units depend on it: the program under the upgradeable loader, p-token at
/// `Tokenkeg…`, mainnet's rent, the suite's USDC at Circle's address, the config's fee account opened, the
/// sponsor funded with its own USDC account (where the top-up's share lands).
fn bench() -> Env {
    let mut env = Env::upgradeable(None);
    env.svm.set_sysvar(&MAINNET_RENT);
    let p_token = std::fs::read(fixture_path(P_TOKEN_SO)).expect("scripts/solana/dump-litesvm-fixtures.sh");
    load_upgradeable_program(&mut env.svm, spl_token::ID, &p_token, None);
    let mut mint = vec![0u8; spl_token::state::Mint::LEN];
    spl_token::state::Mint {
        mint_authority: COption::Some(env.usdc.mint_authority.pubkey()),
        supply: 0,
        decimals: USDC_DECIMALS,
        is_initialized: true,
        freeze_authority: COption::Some(env.usdc.freeze_authority.pubkey()),
    }
    .pack_into_slice(&mut mint);
    env.put(USDC_MINT, mint, spl_token::ID);
    env.usdc.mint = USDC_MINT;
    env.write_usdc_config();
    let sponsor = sponsor().pubkey();
    env.svm.airdrop(&sponsor, 10 * SOL).unwrap();
    env.usdc_account(&sponsor);
    env
}

/// `owner`'s associated account of `mint`, opened by the admin before the trade.
fn open_ata(env: &mut Env, owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    let open =
        spl_associated_token_account::instruction::create_associated_token_account_idempotent(&env.admin.pubkey(), owner, mint, &spl_token::ID);
    env.send(&[open], &[]).unwrap();
    ata(owner, mint)
}

// ── The app's instructions ───────────────────────────────────────────────────

/// The strict `Create` of `wallet`'s associated account of `mint`, the sponsor its payer, with no data:
/// `createAssociatedTokenAccountInstruction` (`walletOwnedTokenAccountInstructions`).
fn strict_create(wallet: &Pubkey, mint: &Pubkey) -> Instruction {
    let mut create =
        spl_associated_token_account::instruction::create_associated_token_account(&sponsor().pubkey(), wallet, mint, &spl_token::ID);
    create.data = vec![];
    create
}

/// Whether the message opens the wallet's account, and whose it then is (`walletPaysOpenings`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Opening {
    None,
    /// The wallet's to keep, its opening in the top-up: the strict `Create` alone, what every build sends.
    Owned,
    /// Lent by the sponsor: the `Create` then `SetAuthority(CloseAccount → sponsor)`, the shape the builders
    /// still make with `walletPaysOpenings: false` (the devnet pool smoke), which the policy admits.
    Lent,
}

fn opening_ixs(opening: Opening, wallet: &Pubkey, mint: &Pubkey) -> Vec<Instruction> {
    let lend = spl_token::instruction::set_authority(
        &spl_token::ID,
        &ata(wallet, mint),
        Some(&sponsor().pubkey()),
        spl_token::instruction::AuthorityType::CloseAccount,
        wallet,
        &[],
    );
    match opening {
        Opening::None => vec![],
        Opening::Owned => vec![strict_create(wallet, mint)],
        Opening::Lent => vec![strict_create(wallet, mint), lend.unwrap()],
    }
}

/// The close authority an account the message opened holds after it.
fn close_authority_after(opening: Opening) -> COption<Pubkey> {
    if opening == Opening::Lent { COption::Some(sponsor().pubkey()) } else { COption::None }
}

/// `buy_exact_in` as `buyExactInIx` builds it: account 8 by the curve's counters, the waiver when the curve
/// has one and the buy is inside its launch window.
fn buy_exact_in(env: &Env, curve: &CurveUsdc, wallet: &Pubkey, usdc_in: u64, min_tokens_out: u64, waiver: bool) -> Instruction {
    let config: UsdcConfig = env.fetch(&usdc_config_pda());
    let address = curve_pda(&curve.mint);
    let creator_usdc_account =
        creator_usdc_account_required(curve.creator_split_bps, curve.creator_received_usdc, curve.creator_cap_usdc)
            .then_some(curve.creator_usdc_account);
    ix(
        pepper_curve::accounts::BuyExactIn {
            user_transfer_authority: *wallet,
            user_source_usdc: ata(wallet, &config.usdc_mint),
            user_destination_token: ata(wallet, &curve.mint),
            usdc_config: usdc_config_pda(),
            curve: address,
            usdc_vault: usdc_vault_pda(&curve.mint),
            token_vault: ata(&address, &curve.mint),
            fee_usdc_account: config.fee_usdc_account,
            creator_usdc_account,
            usdc_mint: config.usdc_mint,
            token_mint: curve.mint,
            launch_guard_waiver: waiver.then(|| waiver_pda(&curve.mint)),
            token_program: spl_token::ID,
        },
        pepper_curve::instruction::BuyExactIn { usdc_in, min_tokens_out },
    )
}

/// `sell_exact_in` as `sellExactInIx` builds it.
fn sell_exact_in(env: &Env, mint: &Pubkey, wallet: &Pubkey, tokens_in: u64, min_usdc_out: u64) -> Instruction {
    let config: UsdcConfig = env.fetch(&usdc_config_pda());
    let address = curve_pda(mint);
    ix(
        pepper_curve::accounts::SellExactIn {
            user_transfer_authority: *wallet,
            user_source_token: ata(wallet, mint),
            user_destination_usdc: ata(wallet, &config.usdc_mint),
            usdc_config: usdc_config_pda(),
            curve: address,
            usdc_vault: usdc_vault_pda(mint),
            token_vault: ata(&address, mint),
            fee_usdc_account: config.fee_usdc_account,
            usdc_mint: config.usdc_mint,
            token_mint: *mint,
            token_program: spl_token::ID,
        },
        pepper_curve::instruction::SellExactIn { tokens_in, min_usdc_out },
    )
}

/// The buyback's `BurnChecked` of `amount` from the wallet's own account (`sponsoredUsdcBuybackInstructions`).
fn burn(wallet: &Pubkey, mint: &Pubkey, amount: u64) -> Instruction {
    spl_token::instruction::burn_checked(&spl_token::ID, &ata(wallet, mint), mint, wallet, &[], amount, TOKEN_DECIMALS).unwrap()
}

/// How a full sale closes the token account it empties (`sellCloseInstructions`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Close {
    None,
    /// The account the wallet paid for: the owner's own close, its rent back to the wallet.
    Owner,
    /// An account the sponsor lent before the wallet paid its openings: the sponsor, its close authority, closes it to itself.
    Sponsor,
}

fn close_ix(wallet: &Pubkey, mint: &Pubkey, close: Close) -> Option<Instruction> {
    let account = ata(wallet, mint);
    let sponsor = sponsor().pubkey();
    match close {
        Close::None => None,
        Close::Owner => Some(spl_token::instruction::close_account(&spl_token::ID, &account, wallet, wallet, &[]).unwrap()),
        Close::Sponsor => Some(spl_token::instruction::close_account(&spl_token::ID, &account, &sponsor, &sponsor, &[]).unwrap()),
    }
}

/// The top-up as two `TransferChecked` from the wallet's USDC account (`usdcTopUpInstructions` with the
/// sponsor's share routed): the sponsor's own USDC account first, then the fee account.
fn top_up(env: &Env, wallet: &Pubkey) -> Vec<Instruction> {
    let config: UsdcConfig = env.fetch(&usdc_config_pda());
    let source = ata(wallet, &USDC_MINT);
    [(ata(&sponsor().pubkey(), &USDC_MINT), SPONSOR_SHARE), (config.fee_usdc_account, FEE_SHARE)]
        .into_iter()
        .map(|(to, amount)| {
            spl_token::instruction::transfer_checked(&spl_token::ID, &source, &USDC_MINT, &to, wallet, &[], amount, USDC_DECIMALS).unwrap()
        })
        .collect()
}

/// What a landed case measured.
#[derive(Debug)]
struct Landed {
    units: u64,
    logs: Vec<String>,
    /// The message's writable accounts and instruction data bytes, which the block's cost model counts.
    writable: usize,
    data_bytes: usize,
}

/// `ixs` behind the case's compute budget, compiled as a v0 message with no lookup table, the sponsor
/// paying, signed by the sponsor and the wallet. A transaction that does not land fails the suite.
fn land(env: &mut Env, case: &str, ixs: Vec<Instruction>) -> Landed {
    send_v0(env, case, requested(case), ixs, &[&sponsor(), &wallet()])
}

/// `ixs` behind `limit` at the app's price, a v0 message with no lookup table, the first signer paying.
fn send_v0(env: &mut Env, what: &str, limit: u32, ixs: Vec<Instruction>, signers: &[&Keypair]) -> Landed {
    let mut all =
        vec![ComputeBudgetInstruction::set_compute_unit_limit(limit), ComputeBudgetInstruction::set_compute_unit_price(CU_PRICE)];
    all.extend(ixs);
    let message = v0::Message::try_compile(&signers[0].pubkey(), &all, &[], env.svm.latest_blockhash()).unwrap();
    let writable = (0..message.account_keys.len()).filter(|&i| message.is_maybe_writable(i, None)).count();
    let data_bytes = message.instructions.iter().map(|ix| ix.data.len()).sum();
    let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), signers).unwrap();
    let result = env.svm.send_transaction(tx);
    env.svm.expire_blockhash();
    let meta = result.unwrap_or_else(|failed| panic!("{what}: {:?}\n{}", failed.err, failed.meta.pretty_logs()));
    Landed { units: meta.compute_units_consumed, logs: meta.logs, writable, data_bytes }
}

/// Every measured row printed, then held to `UNITS`, then each case held under its limit.
fn check(measured: &[(&'static str, String, Landed)]) {
    for (case, path, landed) in measured {
        println!(
            "{case} / {path}: {} units (limit asked {}), {} writable accounts, {} data bytes",
            landed.units,
            requested(case),
            landed.writable,
            landed.data_bytes
        );
    }
    let mut got: Vec<(&str, &str, u64)> = measured.iter().map(|(c, p, l)| (*c, p.as_str(), l.units)).collect();
    let cases: Vec<&str> = got.iter().map(|(c, _, _)| *c).collect();
    let mut want: Vec<(&str, &str, u64)> = UNITS.iter().copied().filter(|(c, _, _)| cases.contains(c)).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "the units each case consumed, path by path");
    for (case, _, landed) in measured {
        assert!(landed.units <= u64::from(requested(case)), "{case}: under the limit the app asks for it");
    }
}

/// The first of the suite's spare wallets whose associated account of the curve's mint takes `tries`.
fn wallet_with_tries(tries: u16) -> Keypair {
    (0..).map(|i| key(&format!("wallet-{i}"))).find(|w| ata_tries(&w.pubkey(), &curve_mint()) == tries).unwrap()
}

#[test]
fn each_further_try_of_a_bump_costs_1_500_units() {
    // The units above are the suite's keys', each derivation found at its first try. Another wallet's
    // account may take more: the strict `Create` alone, for the suite's wallet and for one whose account of
    // the same mint takes four tries, differs by three tries' worth, a try being the `create_program_address`
    // syscall's 1,500. The curve's heaviest case derives the wallet's token account twice (its opening and the
    // launch window's own-ATA check), every curve trade the curve's token vault once.
    let mut units = Vec::new();
    for (owner, tries) in [(wallet(), 1), (wallet_with_tries(4), 4)] {
        assert_eq!(ata_tries(&owner.pubkey(), &curve_mint()), tries);
        let mut env = bench();
        env.put_launched_mint(curve_mint());
        let landed = send_v0(&mut env, "a strict Create", MAX_COMPUTE_UNITS, vec![strict_create(&owner.pubkey(), &curve_mint())], &[&sponsor()]);
        println!("the strict Create, the owner's account found at try {tries}: {} units", landed.units);
        units.push(landed.units);
    }
    assert_eq!(units[1] - units[0], 3 * 1_500);
}

const MAX_COMPUTE_UNITS: u32 = 1_400_000;

// ── The curve ────────────────────────────────────────────────────────────────

/// A path `buy_exact_in` branches on: a golden vector's buy, moved inside the launch window when
/// `in_window` (the curve launched `WINDOW_AGE` seconds before, with its waiver, the buy over the cap).
struct BuyPath {
    name: &'static str,
    vector: &'static str,
    in_window: bool,
    /// What the path must exercise, held against the crate's quote: the creator's share (account 8, a
    /// fourth transfer) and the graduation's event.
    creator_share: bool,
    graduates: bool,
}

const EQUITY_100: &str = "equity, fresh: a 100 USDC buy";
const REVENUE_FRESH: &str = "revenue, fresh: a buy inside both caps";
const EQUITY_REACHES_THE_THRESHOLD: &str = "equity, near the end: a buy reaches the threshold with tokens left";
const REVENUE_PARTIAL_AT_GRADUATION: &str = "revenue, near the end: a partial fill keeps the shares of the whole input";

const BUY_PATHS: [BuyPath; 7] = [
    BuyPath { name: "equity", vector: EQUITY_100, in_window: false, creator_share: false, graduates: false },
    BuyPath { name: "revenue", vector: REVENUE_FRESH, in_window: false, creator_share: true, graduates: false },
    BuyPath { name: "equity-graduates", vector: EQUITY_REACHES_THE_THRESHOLD, in_window: false, creator_share: false, graduates: true },
    BuyPath { name: "revenue-partial-graduates", vector: REVENUE_PARTIAL_AT_GRADUATION, in_window: false, creator_share: true, graduates: true },
    BuyPath { name: "equity-window-waiver", vector: EQUITY_100, in_window: true, creator_share: false, graduates: false },
    BuyPath { name: "equity-window-waiver-graduates", vector: EQUITY_REACHES_THE_THRESHOLD, in_window: true, creator_share: false, graduates: true },
    BuyPath { name: "revenue-window-waiver-partial-graduates", vector: REVENUE_PARTIAL_AT_GRADUATION, in_window: true, creator_share: true, graduates: true },
];

/// A path's curve, its buy and the crate's quote of it, held to what the path names.
fn buy_of(path: &BuyPath) -> (CurveState, u64, i64, BuyQuote) {
    let v = vector(path.vector);
    let VectorOp::Buy { amount, now } = v.op else { panic!("{}: a buy", path.vector) };
    let mut state = v.state;
    if path.in_window {
        state.created_at = now - WINDOW_AGE;
    }
    let quote = quote_buy(&state, amount, now).unwrap();
    assert_eq!(quote.launch_window, path.in_window, "{}", path.name);
    if path.in_window {
        assert!(quote.tokens_out > LAUNCH_WALLET_CAP, "{}: the cap would refuse, so the program reads the waiver", path.name);
    }
    assert_eq!(quote.creator_amount > 0, path.creator_share, "{}", path.name);
    assert_eq!(quote.graduates, path.graduates, "{}", path.name);
    (state, amount, now, quote)
}

/// `state`'s curve at the suite's mint, its waiver first when `waived` (`waive_launch_guard` before the
/// curve exists), the clock at `now`.
fn curve_at(env: &mut Env, state: &CurveState, now: i64, waived: bool) -> CurveUsdc {
    let mint = curve_mint();
    if waived {
        let guard = Keypair::new();
        let admin = env.admin.insecure_clone();
        env.set_launch_guard_authority_by(&admin, &guard.pubkey()).unwrap();
        let creator = env.creator.insecure_clone();
        env.waive(&creator, &guard, &mint).unwrap();
    }
    let curve = env.curve_usdc(mint, state);
    env.put_curve_usdc(&curve);
    env.set_time(now);
    curve
}

/// A curve buy on `path`: the token account opened in the message as `opening` says, the bought tokens
/// burned when `burns` (the equity creator's buyback).
fn curve_buy(case: &'static str, path: &BuyPath, opening: Opening, burns: bool) -> Landed {
    let (state, amount, now, quote) = buy_of(path);
    let mut env = bench();
    let curve = curve_at(&mut env, &state, now, path.in_window);
    let wallet = wallet().pubkey();
    let usdc = env.usdc_account(&wallet);
    env.mint_usdc(&usdc, amount + USDC);
    let token = ata(&wallet, &curve.mint);
    if opening == Opening::None {
        open_ata(&mut env, &wallet, &curve.mint);
    }
    let mut ixs = opening_ixs(opening, &wallet, &curve.mint);
    ixs.push(buy_exact_in(&env, &curve, &wallet, amount, quote.tokens_out, path.in_window));
    if burns {
        ixs.push(burn(&wallet, &curve.mint, quote.tokens_out));
    }
    ixs.extend(top_up(&env, &wallet));
    let landed = land(&mut env, case, ixs);
    assert_eq!(env.token_amount(&token), if burns { 0 } else { quote.tokens_out }, "{case} / {}", path.name);
    assert_eq!(env.token_account(&token).close_authority, close_authority_after(opening), "{case} / {}", path.name);
    assert_eq!(events_of::<GraduationReadyUsdc>(&landed.logs).len(), usize::from(quote.graduates), "{case} / {}", path.name);
    assert_eq!(env.token_amount(&ata(&sponsor().pubkey(), &USDC_MINT)), SPONSOR_SHARE);
    landed
}

#[test]
fn every_curve_buy_lands_under_its_limit_on_every_path() {
    let wallet = wallet().pubkey();
    println!(
        "tries: the wallet's token account {}, its USDC account {}, the curve's token vault {}",
        ata_tries(&wallet, &curve_mint()),
        ata_tries(&wallet, &USDC_MINT),
        ata_tries(&curve_pda(&curve_mint()), &curve_mint())
    );
    let mut measured = Vec::new();
    // The buyback is an equity creator's: a revenue curve has none.
    let buyback_paths: Vec<&BuyPath> = BUY_PATHS.iter().filter(|p| !p.creator_share).collect();
    for (case, opening, burns) in [
        ("curve_buy", Opening::None, false),
        ("curve_buy_open", Opening::Owned, false),
        ("curve_buyback", Opening::None, true),
        ("curve_buyback_open", Opening::Owned, true),
    ] {
        let paths: Vec<&BuyPath> = if burns { buyback_paths.clone() } else { BUY_PATHS.iter().collect() };
        for path in &paths {
            measured.push((case, path.name.to_string(), curve_buy(case, path, opening, burns)));
        }
        // A lent opening's `SetAuthority` adds the same units on every path: measured on the heaviest.
        if opening == Opening::Owned {
            let heaviest = paths.last().unwrap();
            measured.push((case, format!("{}/lent-opening", heaviest.name), curve_buy(case, heaviest, Opening::Lent, burns)));
        }
    }
    check(&measured);
}

/// Every token the vector's buy sold: the wallet's balance, which a full sale empties.
const SALE_OF_EVERY_TOKEN: &str = "equity, after a 100 USDC buy: a sale of every token it sold";
/// A partial sale: 1,000,000 tokens of that balance.
const PARTIAL_SALE: u64 = 1_000_000 * 1_000_000;

/// A curve sale: the wallet's USDC account opened in the message as `opening` says, its token account
/// closed as `close` says (the whole balance sold), else a partial sale.
fn curve_sell(case: &'static str, opening: Opening, close: Close) -> Landed {
    let v = vector(SALE_OF_EVERY_TOKEN);
    let VectorOp::Sell { amount: held } = v.op else { panic!("a sale") };
    let mut env = bench();
    let curve = curve_at(&mut env, &v.state, NOW, false);
    let (wallet, sponsor) = (wallet().pubkey(), sponsor().pubkey());
    let token = ata(&wallet, &curve.mint);
    let close_authority = if close == Close::Sponsor { COption::Some(sponsor) } else { COption::None };
    env.put_token_account(token, curve.mint, wallet, held, close_authority);
    if opening == Opening::None {
        env.usdc_account(&wallet);
    }
    let mut ixs = opening_ixs(opening, &wallet, &USDC_MINT);
    let tokens_in = if close == Close::None { PARTIAL_SALE } else { held };
    let quote = quote_sell(&v.state, tokens_in).unwrap();
    assert!(quote.platform_fee > 0 && quote.proceeds > SPONSOR_SHARE + FEE_SHARE);
    ixs.push(sell_exact_in(&env, &curve.mint, &wallet, tokens_in, quote.proceeds));
    ixs.extend(close_ix(&wallet, &curve.mint, close));
    ixs.extend(top_up(&env, &wallet));
    let landed = land(&mut env, case, ixs);
    let usdc = env.token_account(&ata(&wallet, &USDC_MINT));
    assert_eq!(usdc.amount, quote.proceeds - SPONSOR_SHARE - FEE_SHARE);
    assert_eq!(usdc.close_authority, close_authority_after(opening), "{case}");
    assert_eq!(env.exists(&token), close == Close::None, "{case}");
    landed
}

#[test]
fn every_curve_sale_lands_under_its_limit_on_every_path() {
    let mut measured = Vec::new();
    for (case, opening) in [("curve_sell", Opening::None), ("curve_sell_open", Opening::Owned)] {
        measured.push((case, "partial".to_string(), curve_sell(case, opening, Close::None)));
    }
    measured.push(("curve_sell_open", "partial/lent-opening".to_string(), curve_sell("curve_sell_open", Opening::Lent, Close::None)));
    for (case, opening) in [("curve_sell_close", Opening::None), ("curve_sell_open_close", Opening::Owned)] {
        for (path, close) in [("owner-close", Close::Owner), ("sponsor-close", Close::Sponsor)] {
            measured.push((case, path.to_string(), curve_sell(case, opening, close)));
        }
    }
    let lent = curve_sell("curve_sell_open_close", Opening::Lent, Close::Sponsor);
    measured.push(("curve_sell_open_close", "sponsor-close/lent-opening".to_string(), lent));
    check(&measured);
}

// ── The pool ─────────────────────────────────────────────────────────────────

fn cpmm_pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &RAYDIUM_CPMM_ID).0
}

/// A graduated curve's pool, as `usdc_graduation.rs` names its addresses (the SDK's `cpmm/pda.ts`).
struct Pool {
    pool_creator: Pubkey,
    authority: Pubkey,
    pool_state: Pubkey,
    lp_mint: Pubkey,
    usdc_vault: Pubkey,
    token_vault: Pubkey,
    observation: Pubkey,
}

fn pool_of(mint: &Pubkey) -> Pool {
    let pool_state = pda(&[CPMM_POOL_SEED, mint.as_ref()]);
    Pool {
        pool_creator: pda(&[POOL_CREATOR_SEED, mint.as_ref()]),
        authority: cpmm_pda(&[CPMM_AUTH_SEED]),
        pool_state,
        lp_mint: cpmm_pda(&[CPMM_POOL_LP_MINT_SEED, pool_state.as_ref()]),
        usdc_vault: cpmm_pda(&[CPMM_POOL_VAULT_SEED, pool_state.as_ref(), USDC_MINT.as_ref()]),
        token_vault: cpmm_pda(&[CPMM_POOL_VAULT_SEED, pool_state.as_ref(), mint.as_ref()]),
        observation: cpmm_pda(&[CPMM_OBSERVATION_SEED, pool_state.as_ref()]),
    }
}

/// `graduate_usdc_pool` for the curve of `mint`, on mainnet's 1% tier.
fn graduate_ix(caller: &Pubkey, mint: &Pubkey) -> Instruction {
    let pool = pool_of(mint);
    let curve = curve_pda(mint);
    ix(
        pepper_curve::accounts::GraduateUsdcPool {
            caller: *caller,
            usdc_config: usdc_config_pda(),
            curve,
            usdc_vault: usdc_vault_pda(mint),
            token_vault: ata(&curve, mint),
            usdc_mint: USDC_MINT,
            token_mint: *mint,
            pool_creator: pool.pool_creator,
            pool_creator_usdc: ata(&pool.pool_creator, &USDC_MINT),
            pool_creator_token: ata(&pool.pool_creator, mint),
            cpmm_program: RAYDIUM_CPMM_ID,
            amm_config: MAINNET_AMM_CONFIG,
            cpmm_authority: pool.authority,
            pool_state: pool.pool_state,
            lp_mint: pool.lp_mint,
            pool_creator_lp: ata(&pool.pool_creator, &pool.lp_mint),
            pool_usdc_vault: pool.usdc_vault,
            pool_token_vault: pool.token_vault,
            create_pool_fee: MAINNET_CREATE_POOL_FEE,
            observation: pool.observation,
            token_program: spl_token::ID,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: system_program::ID,
            rent: sysvar::rent::ID,
        },
        pepper_curve::instruction::GraduateUsdcPool { extra_lamports: 0 },
    )
}

/// The bank with mainnet's CPMM, its 1% tier and fee receiver, a config naming them, and the curve of
/// `mint` graduated into its pool by `graduate_usdc_pool`; the clock a minute later, past the pool's open
/// time and its observation's 15 seconds, so the swap writes a new observation (CPMM's heavier path).
fn pool_bench(mint: &Pubkey) -> Env {
    let mut env = bench();
    let cpmm = std::fs::read(fixture_path(RAYDIUM_CPMM_SO)).expect("scripts/solana/dump-litesvm-fixtures.sh");
    load_upgradeable_program(&mut env.svm, RAYDIUM_CPMM_ID, &cpmm, None);
    assert_eq!(env.load_fixture_account(AMM_CONFIG_FIXTURE), MAINNET_AMM_CONFIG);
    assert_eq!(env.load_fixture_account(CREATE_POOL_FEE_FIXTURE), MAINNET_CREATE_POOL_FEE);
    let config = env.usdc_config_with_raydium();
    env.put_usdc_config(&config);
    let VectorOutcome::Bought(quote) = vector(EQUITY_REACHES_THE_THRESHOLD).outcome else { panic!("a buy") };
    assert!(quote.graduates);
    let mut curve = env.curve_usdc(*mint, &quote.after);
    curve.phase = PHASE_GRADUATING;
    env.put_curve_usdc(&curve);
    env.set_time(NOW);
    let keeper = env.funded_wallet(10 * SOL);
    let budget = ComputeBudgetInstruction::set_compute_unit_limit(400_000);
    env.send_paid_by(&keeper, &[budget, graduate_ix(&keeper.pubkey(), mint)], &[]).expect("the graduation opens the pool");
    assert_eq!(env.svm.get_account(&pool_of(mint).pool_state).unwrap().owner, RAYDIUM_CPMM_ID);
    env.set_time(NOW + 60);
    env
}

/// CPMM's `swap_base_input` as `usdcPoolSwapIx` builds it (`makeSwapCpmmBaseInInstruction`): the wallet
/// its payer and the owner of both accounts.
fn pool_swap_ix(mint: &Pubkey, wallet: &Pubkey, buy: bool, amount_in: u64, min_out: u64) -> Instruction {
    let pool = pool_of(mint);
    let (usdc, token) = (ata(wallet, &USDC_MINT), ata(wallet, mint));
    let (input, output) = if buy { ((usdc, USDC_MINT, pool.usdc_vault), (token, *mint, pool.token_vault)) } else { ((token, *mint, pool.token_vault), (usdc, USDC_MINT, pool.usdc_vault)) };
    let mut data = vec![143, 190, 90, 218, 196, 30, 51, 222];
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&min_out.to_le_bytes());
    Instruction {
        program_id: RAYDIUM_CPMM_ID,
        accounts: vec![
            AccountMeta::new_readonly(*wallet, true),
            AccountMeta::new_readonly(pool.authority, false),
            AccountMeta::new_readonly(MAINNET_AMM_CONFIG, false),
            AccountMeta::new(pool.pool_state, false),
            AccountMeta::new(input.0, false),
            AccountMeta::new(output.0, false),
            AccountMeta::new(input.2, false),
            AccountMeta::new(output.2, false),
            AccountMeta::new_readonly(spl_token::ID, false),
            AccountMeta::new_readonly(spl_token::ID, false),
            AccountMeta::new_readonly(input.1, false),
            AccountMeta::new_readonly(output.1, false),
            AccountMeta::new(pool.observation, false),
        ],
        data,
    }
}

/// A pool buy of 100 USDC, and what a buyback burns of it: its minimum output, the build's rule.
const POOL_BUY: u64 = 100 * USDC;
const POOL_BURN: u64 = 1_000_000;
/// What the wallet holds before a pool sale, and a partial sale of it.
const POOL_HELD: u64 = 2_000_000 * 1_000_000;

/// A pool buy of `mint`: the token account opened in the message as `opening` says, `POOL_BURN` burned
/// when `burns`.
fn pool_buy(case: &'static str, mint: &Pubkey, opening: Opening, burns: bool) -> Landed {
    let mut env = pool_bench(mint);
    let wallet = wallet().pubkey();
    let usdc = env.usdc_account(&wallet);
    env.mint_usdc(&usdc, POOL_BUY + USDC);
    if opening == Opening::None {
        open_ata(&mut env, &wallet, mint);
    }
    let mut ixs = opening_ixs(opening, &wallet, mint);
    ixs.push(pool_swap_ix(mint, &wallet, true, POOL_BUY, if burns { POOL_BURN } else { 1 }));
    if burns {
        ixs.push(burn(&wallet, mint, POOL_BURN));
    }
    ixs.extend(top_up(&env, &wallet));
    let landed = land(&mut env, case, ixs);
    let token = env.token_account(&ata(&wallet, mint));
    assert!(token.amount > 0, "{case}: the swap paid tokens");
    assert_eq!(token.close_authority, close_authority_after(opening), "{case}");
    assert_eq!(env.token_amount(&usdc), USDC - SPONSOR_SHARE - FEE_SHARE, "{case}");
    landed
}

/// A pool sale of `mint`: the USDC account opened in the message as `opening` says, the token account
/// closed as `close` says (the whole balance sold), else half of it.
fn pool_sell(case: &'static str, mint: &Pubkey, opening: Opening, close: Close) -> Landed {
    let mut env = pool_bench(mint);
    let (wallet, sponsor) = (wallet().pubkey(), sponsor().pubkey());
    let token = ata(&wallet, mint);
    let close_authority = if close == Close::Sponsor { COption::Some(sponsor) } else { COption::None };
    env.put_token_account(token, *mint, wallet, POOL_HELD, close_authority);
    if opening == Opening::None {
        env.usdc_account(&wallet);
    }
    let mut ixs = opening_ixs(opening, &wallet, &USDC_MINT);
    let tokens_in = if close == Close::None { POOL_HELD / 2 } else { POOL_HELD };
    ixs.push(pool_swap_ix(mint, &wallet, false, tokens_in, SPONSOR_SHARE + FEE_SHARE));
    ixs.extend(close_ix(&wallet, mint, close));
    ixs.extend(top_up(&env, &wallet));
    let landed = land(&mut env, case, ixs);
    assert_eq!(env.exists(&token), close == Close::None, "{case}");
    assert_eq!(env.token_account(&ata(&wallet, &USDC_MINT)).close_authority, close_authority_after(opening), "{case}");
    landed
}

#[test]
fn every_pool_trade_lands_under_its_limit_on_either_side_of_the_pair() {
    let wallet = wallet().pubkey();
    let mut measured = Vec::new();
    for (side, below) in [("below", true), ("above", false)] {
        let mint = pool_mint(below);
        println!(
            "{side}: mint {mint}, tries: the wallet's token account {}, its USDC account {}",
            ata_tries(&wallet, &mint),
            ata_tries(&wallet, &USDC_MINT)
        );
        for (case, opening, burns) in [
            ("pool_buy", Opening::None, false),
            ("pool_buy_open", Opening::Owned, false),
            ("pool_buy_open", Opening::Lent, false),
            ("pool_buyback", Opening::None, true),
            ("pool_buyback_open", Opening::Owned, true),
            ("pool_buyback_open", Opening::Lent, true),
        ] {
            let path = if opening == Opening::Lent { format!("{side}/lent-opening") } else { side.to_string() };
            measured.push((case, path, pool_buy(case, &mint, opening, burns)));
        }
        for (case, opening) in [("pool_sell", Opening::None), ("pool_sell_open", Opening::Owned)] {
            measured.push((case, side.to_string(), pool_sell(case, &mint, opening, Close::None)));
        }
        measured.push(("pool_sell_open", format!("{side}/lent-opening"), pool_sell("pool_sell_open", &mint, Opening::Lent, Close::None)));
        for (case, opening) in [("pool_sell_close", Opening::None), ("pool_sell_open_close", Opening::Owned)] {
            for (path, close) in [("owner-close", Close::Owner), ("sponsor-close", Close::Sponsor)] {
                measured.push((case, format!("{side}/{path}"), pool_sell(case, &mint, opening, close)));
            }
        }
        let lent = pool_sell("pool_sell_open_close", &mint, Opening::Lent, Close::Sponsor);
        measured.push(("pool_sell_open_close", format!("{side}/sponsor-close/lent-opening"), lent));
    }
    check(&measured);
}
