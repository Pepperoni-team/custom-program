//! A video curve's move into a raise (Rick, 2026-11-25; docs/superpowers/specs/2026-11-25-video-curves-to-raise-design.md):
//! `migrate_curve_to_raise` signed by the admin of both sides, then each holder's `claim_migrated_position`. The curve
//! and its USDC vault are written into the bank, as the pause suite writes the `UsdcConfig`: what is under test is the
//! raise's two handlers, not a curve's launch. Since N+5 (docs/superpowers/specs/2026-11-29-migrated-raise-open-sale-design.md)
//! the raise keeps selling to its token's objective until the token's end, `buy_open_quotas`, its purchases' 10 of 110
//! kept beside the pool's curve for the floors and the close, never moving its price (the eighth internal round, Rick
//! 2026-11-30, D27), each migrated quota keeping the yield it had on the curve, and the migration pays the creator its
//! part of the buys after its creator raise closed. Since N+6 (docs/superpowers/specs/2026-11-30-migrated-raise-one-quota-design.md)
//! the sale's quotas sell to the pool like any (D29) and the creator's 90 of 110 is held and paid by the month (D30).

mod common;

use anchor_lang::solana_program::keccak::hashv;
use anchor_lang::{AccountDeserialize, AccountSerialize, Space};
use common::*;
use pepper_curve::constants::{CURVE_SEED, FAN_LED_PLACEHOLDER_SEED, PHASE_BONDING, PHASE_MIGRATED_TO_RAISE, USDC_VAULT_SEED};
use pepper_curve::errors::FanexError;
use pepper_curve::raise::calendar::{declare_open_ts, due_ts, month_start_ts};
use pepper_curve::raise::constants::*;
use pepper_curve::raise::events::{InstalmentReleased, InstalmentsForfeited};
use pepper_curve::raise::ledger::close_fallback_ts;
use pepper_curve::raise::migration::leaf;
use pepper_curve::raise::money::close_split;
use pepper_curve::raise::pool_math::{self, sell, spot_price};
use pepper_curve::raise::state::{Month, Position, Raise, RaiseMigration, RaiseState};
use pepper_curve::state::CurveUsdc;
use pepper_curve::MigrateCurveParams;
use solana_sdk::{
    account::Account,
    compute_budget::ComputeBudgetInstruction,
    instruction::Instruction,
    program_pack::Pack,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    system_program,
};

/// What the curve's vault holds beyond its counter: a donation, which lands in the pool's vault outside `pool_usdc`.
const DONATION: u64 = 3_000_000;

struct Migrating {
    mint: Pubkey,
    curve: Pubkey,
    creator: Keypair,
    creator_usdc: Pubkey,
}

fn curve_pda(mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[CURVE_SEED, mint.as_ref()], &pepper_curve::ID)
}

fn curve_vault_pda(mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[USDC_VAULT_SEED, mint.as_ref()], &pepper_curve::ID)
}

fn migration_pda(raise: &Pubkey) -> Pubkey {
    pda(&[RAISE_MIGRATION_SEED, raise.as_ref()])
}

/// A video curve in Bonding, as mainnet holds them: `cash` µUSDC of counter, its vault holding that and `DONATION`.
fn put_curve(env: &mut Env, cash: u64, split_bps: u16, paused: bool, creator_key: Option<Pubkey>) -> Migrating {
    let mint = Pubkey::new_unique();
    let (creator, creator_usdc) = env.user(0);
    let (curve, bump) = curve_pda(&mint);
    let (vault, vault_bump) = curve_vault_pda(&mint);
    let state = CurveUsdc {
        version: 1,
        bump,
        usdc_vault_bump: vault_bump,
        phase: PHASE_BONDING,
        paused,
        migrated: true,
        mint,
        creator: creator.pubkey(),
        creator_usdc_account: Pubkey::default(),
        creator_split_bps: split_bps,
        fanex_split_bps: if split_bps > 0 { 300 } else { 0 },
        creator_target_usdc: 2_362_910_000,
        graduation_threshold_usdc: 10_000_000_000,
        creator_cap_usdc: 2_221_140_000,
        fanex_cap_usdc: 141_770_000,
        virtual_usdc_reserves: 754_000_000,
        virtual_token_reserves: 68_700_000_000_000,
        real_usdc_reserves: cash,
        real_token_reserves: 65_000_000_000_000,
        migration_token_reserves: 0,
        creator_received_usdc: 263_540_000,
        fanex_received_usdc: 16_820_000,
        created_at: OCT_1_2026 - 90 * DAY,
        graduated_at: 0,
        migrated_at: OCT_1_2026 - 30 * DAY,
        claimed_at: 0,
        reserved: [0; 120],
    };
    let mut data = Vec::with_capacity(8 + CurveUsdc::INIT_SPACE);
    state.try_serialize(&mut data).unwrap();
    let lamports = env.svm.minimum_balance_for_rent_exemption(data.len());
    env.svm.set_account(curve, Account { lamports, data, owner: pepper_curve::ID, executable: false, rent_epoch: 0 }).unwrap();

    let mut token = vec![0u8; spl_token::state::Account::LEN];
    spl_token::state::Account {
        mint: env.mint,
        owner: curve,
        amount: cash + DONATION,
        state: spl_token::state::AccountState::Initialized,
        ..Default::default()
    }
    .pack_into_slice(&mut token);
    let lamports = env.svm.minimum_balance_for_rent_exemption(token.len());
    env.svm.set_account(vault, Account { lamports, data: token, owner: spl_token::id(), executable: false, rent_epoch: 0 }).unwrap();
    if let Some(other) = creator_key {
        set_curve_creator(env, &curve, other);
    }
    Migrating { mint, curve, creator, creator_usdc }
}

fn set_curve_creator(env: &mut Env, curve: &Pubkey, creator: Pubkey) {
    let mut account = env.svm.get_account(curve).unwrap();
    let mut state = CurveUsdc::try_deserialize(&mut account.data.as_slice()).unwrap();
    state.creator = creator;
    let mut data = Vec::new();
    state.try_serialize(&mut data).unwrap();
    account.data = data;
    env.svm.set_account(*curve, account).unwrap();
}

/// A sorted-pair keccak256 tree over `leaves`, an odd node carried up as it is; the proof of each leaf.
fn tree(leaves: &[[u8; 32]]) -> ([u8; 32], Vec<Vec<[u8; 32]>>) {
    let pair = |a: [u8; 32], b: [u8; 32]| if a <= b { hashv(&[&a, &b]).0 } else { hashv(&[&b, &a]).0 };
    let mut proofs: Vec<Vec<[u8; 32]>> = vec![Vec::new(); leaves.len()];
    let mut positions: Vec<usize> = (0..leaves.len()).collect();
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        let mut next = Vec::new();
        for i in (0..level.len()).step_by(2) {
            next.push(if i + 1 < level.len() { pair(level[i], level[i + 1]) } else { level[i] });
        }
        for (leaf, at) in positions.iter_mut().enumerate() {
            let sibling = *at ^ 1;
            if sibling < level.len() {
                proofs[leaf].push(level[sibling]);
            }
            *at /= 2;
        }
        level = next;
    }
    (level[0], proofs)
}

/// The list of a migration: owners and their units, its root and proofs, for the raise at `raise`.
struct List {
    owners: Vec<Keypair>,
    owner_usdc: Vec<Pubkey>,
    units: Vec<u64>,
    root: [u8; 32],
    proofs: Vec<Vec<[u8; 32]>>,
}

fn list(env: &mut Env, raise: &Pubkey, units: &[u64]) -> List {
    let users: Vec<(Keypair, Pubkey)> = units.iter().map(|_| env.user(0)).collect();
    let leaves: Vec<[u8; 32]> = users.iter().zip(units).enumerate().map(|(i, ((owner, _), u))| leaf(raise, i as u16, &owner.pubkey(), *u)).collect();
    let (root, proofs) = tree(&leaves);
    let (owners, owner_usdc) = users.into_iter().unzip();
    List { owners, owner_usdc, units: units.to_vec(), root, proofs }
}

/// What a migration may spend. Mainnet's execute takes its limit from the fork's measure (the seventh internal round's
/// AM1-U02, docs/security/INTERNAL-AUDIT-2026-10-29.md); bare, `migrate_curve_to_raise` takes about 160,000 to 201,000
/// units here, its PDAs' bump searches 1,500 a step on fresh keys, so the default 200,000 refused it now and then as
/// `ProgramFailedToComplete` (CI on b75cf49a2, 2026-11-30; docs/solana/PEPPER-RAISE-PROGRAM.md §8).
const MIGRATE_CU_LIMIT: u32 = 400_000;

/// A migration's transaction: its compute-unit limit, then `migrate_curve_to_raise`.
fn migrate_ixs(env: &Env, admin: &Pubkey, m: &Migrating, creator: &Pubkey, params: MigrateCurveParams) -> [Instruction; 2] {
    let raise = raise_pda(creator, params.raise_id);
    [
        ComputeBudgetInstruction::set_compute_unit_limit(MIGRATE_CU_LIMIT),
        ix(
            pepper_curve::accounts::MigrateCurveToRaise {
                payer: env.admin.pubkey(),
                admin: *admin,
                config: config_pda(),
                usdc_config: pda(&[pepper_curve::constants::USDC_CONFIG_SEED]),
                usdc_mint: env.mint,
                curve: m.curve,
                curve_usdc_vault: curve_vault_pda(&m.mint).0,
                raise,
                escrow: vault(ESCROW_SEED, &raise),
                guarantee_vault: vault(GUARANTEE_SEED, &raise),
                pool_vault: vault(POOL_SEED, &raise),
                payouts_vault: vault(PAYOUTS_SEED, &raise),
                pool_position: pool_position_pda(&raise),
                migration: migration_pda(&raise),
                creator_usdc: spl_associated_token_account::get_associated_token_address(creator, &env.mint),
                token_program: spl_token::id(),
                system_program: system_program::id(),
            },
            pepper_curve::instruction::MigrateCurveToRaise { params },
        ),
    ]
}

/// The month index of October 2026, the month `Env::new()`'s clock stands in.
fn october_2026() -> u32 {
    pepper_curve::raise::calendar::month_index(OCT_1_2026).unwrap()
}

/// The terms of a migration executed in October 2026 for 60 months: paid from November, its last month signed. N+4's
/// shape: nothing sold after the list, nothing owed to the creator.
fn params(id: u64, units_total: u64, allocations: u16, root: [u8; 32]) -> MigrateCurveParams {
    MigrateCurveParams {
        raise_id: id,
        share_bps: 1_115,
        term_end_month: october_2026() + 60,
        units_total,
        allocations,
        root,
        max_units: units_total,
        sale_end: 0,
        to_creator: 0,
    }
}

fn claim_ix(env: &Env, raise: &Pubkey, index: u16, owner: &Pubkey, units: u64, proof: Vec<[u8; 32]>) -> Instruction {
    ix(
        pepper_curve::accounts::ClaimMigratedPosition {
            payer: env.admin.pubkey(),
            raise: *raise,
            migration: migration_pda(raise),
            position: position_pda(raise, owner),
            migration_rent_payer: env.admin.pubkey(),
            system_program: system_program::id(),
        },
        pepper_curve::instruction::ClaimMigratedPosition { index, owner: *owner, units, proof },
    )
}

fn claim(env: &mut Env, raise: &Pubkey, l: &List, i: usize) -> Result<(), solana_sdk::transaction::TransactionError> {
    let ixn = claim_ix(env, raise, i as u16, &l.owners[i].pubkey(), l.units[i], l.proofs[i].clone());
    env.send(&[ixn], &[])
}

/// CICCO1's list of 2026-11-25 in miniature: three holders, USD 432.62 of quotas, USD 243.97 of curve cash.
const UNITS: [u64; 3] = [121_780_000, 300_000_000, 10_840_000];
const CASH: u64 = 243_970_000;

fn migrated(env: &mut Env) -> (Migrating, Pubkey, List) {
    env.put_usdc_config(&Pubkey::new_unique());
    let m = put_curve(env, CASH, 4_779, true, None);
    let raise = raise_pda(&m.creator.pubkey(), 41);
    let l = list(env, &raise, &UNITS);
    let total: u64 = UNITS.iter().sum();
    let admin = env.admin.pubkey();
    let creator = m.creator.pubkey();
    let migrate = migrate_ixs(env, &admin, &m, &creator, params(41, total, 3, l.root));
    env.send(&migrate, &[]).unwrap();
    (m, raise, l)
}

#[test]
fn a_paused_video_curve_becomes_an_active_raise_with_its_cash_in_the_guarantee_and_the_pool() {
    let mut env = Env::new();
    let (m, raise, _) = migrated(&mut env);
    let total: u64 = UNITS.iter().sum(); // 432.62 USD, a unit per µUSDC
    // The raise's split of 432.62: the creator's part 393.290909, 5% of it to the guarantee, 39.329091 to the pool.
    let guarantee = 19_664_545;
    let r = env.fetch::<Raise>(&raise);
    assert_eq!(r.state, RaiseState::Active);
    assert_eq!(r.creator, m.creator.pubkey());
    assert_eq!((r.share_bps, r.term_months), (1_115, 60));
    assert_eq!((r.max_units, r.sold_units, r.units_outstanding, r.fan_paid), (total, total, total, total));
    assert_eq!(r.guarantee_usdc, guarantee);
    // Everything else of the counter is the pool's (Rick: «Nel pool dei fan»); the donation sits in its vault, outside it.
    assert_eq!(r.pool_usdc, CASH - guarantee);
    // The pool opens at the average price, USD 1 a quota: as many virtual units as its dollars.
    assert_eq!(r.virtual_units, CASH - guarantee);
    assert_eq!(r.first_month, october_2026() + 1);
    assert_eq!(r.term_end_month, r.first_month + 59);
    // The pool's position, and the list's record until its last entry is claimed (the internal audit of 2026-11-26, AM2-F01).
    assert_eq!((r.pool_units, r.acc_per_unit, r.open_positions), (0, 0, 2));
    assert_eq!(env.balance(&vault(GUARANTEE_SEED, &raise)), guarantee);
    assert_eq!(env.balance(&vault(POOL_SEED, &raise)), CASH - guarantee + DONATION);
    assert_eq!(env.balance(&curve_vault_pda(&m.mint).0), 0);

    let curve = env.fetch::<CurveUsdc>(&m.curve);
    assert_eq!((curve.phase, curve.real_usdc_reserves), (PHASE_MIGRATED_TO_RAISE, 0));
    let record = env.fetch::<RaiseMigration>(&migration_pda(&raise));
    assert_eq!((record.curve, record.mint, record.allocations, record.claimed, record.units_total), (m.curve, m.mint, 3, 0, total));

    // The curve moves once: a second migration finds it no longer in Bonding.
    let admin = env.admin.pubkey();
    let creator = m.creator.pubkey();
    let again = migrate_ixs(&env, &admin, &m, &creator, params(42, total, 3, [7; 32]));
    expect_err(env.send(&again, &[]), code(FanexError::CurveNotMigratable));
}

#[test]
fn every_holder_claims_its_units_once_and_the_last_claim_closes_the_record() {
    let mut env = Env::new();
    let (_, raise, l) = migrated(&mut env);
    claim(&mut env, &raise, &l, 0).unwrap();
    // Replayed, or with another amount, owner or index: refused.
    expect_err(claim(&mut env, &raise, &l, 0), code(FanexError::MigrationAlreadyClaimed));
    let forged = claim_ix(&env, &raise, 1, &l.owners[1].pubkey(), l.units[1] + 1, l.proofs[1].clone());
    expect_err(env.send(&[forged], &[]), code(FanexError::MigrationProofInvalid));
    let stranger = Keypair::new().pubkey();
    let taken = claim_ix(&env, &raise, 1, &stranger, l.units[1], l.proofs[1].clone());
    expect_err(env.send(&[taken], &[]), code(FanexError::MigrationProofInvalid));
    let moved = claim_ix(&env, &raise, 2, &l.owners[1].pubkey(), l.units[1], l.proofs[1].clone());
    expect_err(env.send(&[moved], &[]), code(FanexError::MigrationProofInvalid));
    let past = claim_ix(&env, &raise, 3, &l.owners[1].pubkey(), l.units[1], l.proofs[1].clone());
    expect_err(env.send(&[past], &[]), code(FanexError::MigrationListInvalid));
    // The pool's own position is the raise's: no entry can name it.
    let pool = claim_ix(&env, &raise, 1, &raise, l.units[1], l.proofs[1].clone());
    expect_err(env.send(&[pool], &[]), code(FanexError::RaiseAccountMismatch));

    claim(&mut env, &raise, &l, 1).unwrap();
    let admin = env.admin.pubkey();
    let (before, record_rent) = (env.lamports(&admin), env.lamports(&migration_pda(&raise)));
    let position_rent = env.svm.minimum_balance_for_rent_exemption(8 + Position::INIT_SPACE);
    claim(&mut env, &raise, &l, 2).unwrap();
    for i in 0..3 {
        let position = env.fetch::<Position>(&position_pda(&raise, &l.owners[i].pubkey()));
        assert_eq!((position.units, position.paid, position.debt), (l.units[i], l.units[i], 0));
    }
    let r = env.fetch::<Raise>(&raise);
    assert_eq!(r.open_positions, 4, "the pool's and the three holders', the record released by the last claim");
    assert!(!env.exists(&migration_pda(&raise)), "the last claim closed the record");
    // Its rent went back to its payer, who paid the last position's rent and the fee.
    assert_eq!(env.lamports(&admin), before + record_rent - position_rent - 5_000);
}

#[test]
fn a_late_claim_still_collects_what_the_raise_credited_before_it() {
    let mut env = Env::new();
    let (m, raise, l) = migrated(&mut env);
    claim(&mut env, &raise, &l, 0).unwrap();
    // The creator pays USD 100 with no month declared: 97 reach the fans, over every unit outstanding.
    env.mint_to(&m.creator_usdc, 100 * USD);
    env.fund_direct(&m.creator, &m.creator_usdc, &raise, 100 * USD).unwrap();
    claim(&mut env, &raise, &l, 1).unwrap();
    let total: u64 = UNITS.iter().sum();
    let share = |units: u64| (97 * USD as u128 * units as u128 / total as u128) as u64;
    // Both collect their share of the 97, the one claimed after the payment as the one claimed before.
    for i in 0..2 {
        let (owner, owner_usdc) = (l.owners[i].pubkey(), l.owner_usdc[i]);
        env.claim(&raise, &owner, &owner_usdc).unwrap();
        let got = env.balance(&owner_usdc);
        assert!(got + 1 >= share(l.units[i]) && got <= share(l.units[i]), "holder {i}: {got} for {}", share(l.units[i]));
    }
}

#[test]
fn only_the_admin_of_both_sides_migrates_and_only_a_paused_video_curve_with_its_own_creator() {
    let mut env = Env::new();
    env.put_usdc_config(&Pubkey::new_unique());
    let total: u64 = UNITS.iter().sum();
    let try_migrate = |env: &mut Env, m: &Migrating, signer: Option<&Keypair>, p: MigrateCurveParams| {
        let admin = signer.map(|k| k.pubkey()).unwrap_or_else(|| env.admin.pubkey());
        let creator = env.fetch::<CurveUsdc>(&m.curve).creator;
        let migrate = migrate_ixs(env, &admin, m, &creator, p);
        match signer {
            Some(k) => env.send(&migrate, &[k]),
            None => env.send(&migrate, &[]),
        }
    };

    let m = put_curve(&mut env, CASH, 4_779, true, None);
    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), 1_000_000_000).unwrap();
    expect_err(try_migrate(&mut env, &m, Some(&stranger), params(1, total, 3, [1; 32])), code(FanexError::RaiseUnauthorized));
    for bad in [params(1, total, 0, [1; 32]), params(1, total, 65, [1; 32]), params(1, 0, 3, [1; 32])] {
        expect_err(try_migrate(&mut env, &m, None, bad), code(FanexError::MigrationListInvalid));
    }
    // The raise's last month, the vault's to sign: before the first paying month (November 2026), 12 months on (under the
    // 24 of a launch) or 61 (over its 60) is refused.
    for term_end_month in [0, october_2026(), october_2026() + 12, october_2026() + 61] {
        let bad = MigrateCurveParams { term_end_month, ..params(1, total, 3, [1; 32]) };
        expect_err(try_migrate(&mut env, &m, None, bad), code(FanexError::MigrationListInvalid));
    }
    // Cash below the guarantee and the pool's 10 of 110 of what the list hands out.
    let poor = put_curve(&mut env, 50_000_000, 4_779, true, None);
    expect_err(try_migrate(&mut env, &poor, None, params(2, total, 3, [1; 32])), code(FanexError::MigrationCashShort));

    let trading = put_curve(&mut env, CASH, 4_779, false, None);
    expect_err(try_migrate(&mut env, &trading, None, params(3, total, 3, [1; 32])), code(FanexError::CurveNotMigratable));
    let channel_token = put_curve(&mut env, CASH, 0, true, None);
    expect_err(try_migrate(&mut env, &channel_token, None, params(4, total, 3, [1; 32])), code(FanexError::CurveNotMigratable));
    let placeholder = Pubkey::find_program_address(&[FAN_LED_PLACEHOLDER_SEED], &pepper_curve::ID).0;
    let fan_led = put_curve(&mut env, CASH, 4_779, true, Some(placeholder));
    expect_err(try_migrate(&mut env, &fan_led, None, params(5, total, 3, [1; 32])), code(FanexError::CurveNotMigratable));

    // The refusals moved nothing: the first curve still migrates.
    try_migrate(&mut env, &m, None, params(1, total, 3, [1; 32])).unwrap();
}

/// The first round's review (2026-11-26): nothing on chain tied the migration to its month. A Squads v4 proposal has no
/// expiry, so one approved in the month its list was computed for and executed a month later paid one month past the
/// token's last (against D4). The term must end on the token's last month whenever the vault executes: a month late
/// pays a month less, and a migration that would leave the raise under 24 months is refused.
#[test]
fn a_migration_executed_a_month_late_ends_on_the_tokens_last_month_with_one_month_less() {
    let mut env = Env::new();
    env.put_usdc_config(&Pubkey::new_unique());
    let total: u64 = UNITS.iter().sum();
    let admin = env.admin.pubkey();
    // The list computed for a migration in October 2026: 25 months paid from November, to the token's last month.
    let october = october_2026();
    let last = october + 25;
    let computed_for_october = |id: u64| MigrateCurveParams { term_end_month: last, ..params(id, total, 3, [1; 32]) };

    // Executed on 4 November: paid from December to the same last month, a month less.
    env.set_time(OCT_1_2026 + 34 * DAY);
    let m = put_curve(&mut env, CASH, 4_779, true, None);
    let creator = m.creator.pubkey();
    let migrate = migrate_ixs(&env, &admin, &m, &creator, computed_for_october(41));
    env.send(&migrate, &[]).unwrap();
    let r = env.fetch::<Raise>(&raise_pda(&creator, 41));
    assert_eq!((r.first_month, r.term_end_month, r.term_months), (october + 2, last, 24));

    // Executed in December, the same list would leave 23 months, under the raise's 24: refused, the curve untouched.
    env.set_time(OCT_1_2026 + 64 * DAY);
    let late = put_curve(&mut env, CASH, 4_779, true, None);
    let creator = late.creator.pubkey();
    let migrate = migrate_ixs(&env, &admin, &late, &creator, computed_for_october(42));
    expect_err(env.send(&migrate, &[]), code(FanexError::MigrationListInvalid));
    assert_eq!(env.fetch::<CurveUsdc>(&late.curve).phase, PHASE_BONDING);
}

/// The internal audit of 2026-11-26, AM2-F01: an entry never claimed kept no account the raise counted, so once every
/// position and month was closed `close_raise_accounts` swept what its units had earned to the fee wallet and left the
/// record's rent behind. The record now counts as an open account until its last entry is claimed: the raise cannot
/// finish before, and the late claim is paid to the µUSDC.
#[test]
fn an_unclaimed_entry_keeps_the_raise_from_finishing_until_it_is_claimed() {
    let mut env = Env::new();
    let (m, raise, l) = migrated(&mut env);
    claim(&mut env, &raise, &l, 0).unwrap();
    claim(&mut env, &raise, &l, 1).unwrap();
    env.mint_to(&m.creator_usdc, 100 * USD);
    env.fund_direct(&m.creator, &m.creator_usdc, &raise, 100 * USD).unwrap();
    env.declare_zero_months_to_term_end(&raise);
    let r = env.fetch::<Raise>(&raise);
    for month in r.first_month..=r.term_end_month {
        env.settle(&raise, month).unwrap();
    }
    env.close_raise(&raise, &m.creator_usdc).unwrap();
    for month in r.first_month..=r.term_end_month {
        env.close_month(&raise, month).unwrap();
    }
    let r = env.fetch::<Raise>(&raise);
    let owed = (l.units[2] as u128 * r.acc_per_unit / pepper_curve::raise::accrual::ACC_SCALE) as u64;
    assert!(owed > 0);
    for i in 0..2 {
        env.close_position(&raise, &l.owners[i].pubkey(), &l.owner_usdc[i]).unwrap();
    }
    env.close_position(&raise, &raise, &vault(POOL_SEED, &raise)).unwrap();
    // Every position and month is gone, but entry 2 is not claimed: the raise is not finished.
    expect_err(env.close_raise_accounts(&raise), code(FanexError::RaiseNotFinished));

    claim(&mut env, &raise, &l, 2).unwrap();
    assert!(!env.exists(&migration_pda(&raise)), "the last claim closed the record");
    let before = env.balance(&l.owner_usdc[2]);
    env.close_position(&raise, &l.owners[2].pubkey(), &l.owner_usdc[2]).unwrap();
    assert_eq!(env.balance(&l.owner_usdc[2]) - before, owed, "the late claim is paid everything its units earned");
    env.close_raise_accounts(&raise).unwrap();
    assert!(!env.exists(&raise));
}

// ── N+5: the migrated raise keeps selling (the spec 2026-11-29) ──

/// The open sale's end, D19: the token's end, the first second of the month after its last (`params`' 60 months).
fn sale_end() -> i64 {
    month_start_ts(october_2026() + 61)
}

/// The quotas of a full raise at `share_bps`, so each of the list's quotas keeps the yield it had on the curve:
/// `put_curve`'s creator raise received 263.54 of 2,362.91, a share today of 1,115 points (AN5-F02's bound).
fn max_for(total: u64, share_bps: u16) -> u64 {
    ((total as u128 * share_bps as u128).div_ceil(1_115)) as u64
}

/// D18 on `UNITS`: the quotas of a full raise, so a share of 94% pays at first what today's 11.15% pays.
fn full_units(total: u64) -> u64 {
    max_for(total, 9_400)
}

/// `migrated`, with a sale up to the quotas `share_bps` makes, until the token's end, and `to_creator` paid out of
/// the cash. A share of 1,128 points leaves about five quotas to sell, a sale one purchase sells out.
fn migrated_with_sale(env: &mut Env, share_bps: u16, to_creator: u64) -> (Migrating, Pubkey, List) {
    env.put_usdc_config(&Pubkey::new_unique());
    let m = put_curve(env, CASH, 4_779, true, None);
    let raise = raise_pda(&m.creator.pubkey(), 41);
    let l = list(env, &raise, &UNITS);
    let total: u64 = UNITS.iter().sum();
    let admin = env.admin.pubkey();
    let creator = m.creator.pubkey();
    let p = MigrateCurveParams { share_bps, max_units: max_for(total, share_bps), sale_end: sale_end(), to_creator, ..params(41, total, 3, l.root) };
    let migrate = migrate_ixs(env, &admin, &m, &creator, p);
    env.send(&migrate, &[]).unwrap();
    (m, raise, l)
}

#[allow(clippy::too_many_arguments)]
fn buy_open_ix(
    env: &Env,
    raise: &Pubkey,
    buyer: &Pubkey,
    buyer_usdc: &Pubkey,
    attester: &Pubkey,
    max_cost: u64,
    min_units: u64,
) -> Instruction {
    ix(
        pepper_curve::accounts::BuyOpenQuotas {
            payer: env.admin.pubkey(),
            buyer: *buyer,
            attester: *attester,
            config: config_pda(),
            usdc_mint: env.mint,
            raise: *raise,
            position: position_pda(raise, buyer),
            buyer_usdc: *buyer_usdc,
            escrow: vault(ESCROW_SEED, raise),
            guarantee_vault: vault(GUARANTEE_SEED, raise),
            pool_vault: vault(POOL_SEED, raise),
            fee_usdc: env.fee_usdc,
            token_program: spl_token::id(),
            system_program: system_program::id(),
        },
        pepper_curve::instruction::BuyOpenQuotas { max_cost, min_units },
    )
}

fn buy_open(
    env: &mut Env,
    raise: &Pubkey,
    buyer: &Keypair,
    buyer_usdc: &Pubkey,
    max_cost: u64,
) -> Result<(), solana_sdk::transaction::TransactionError> {
    let attester = env.attester.insecure_clone();
    let buy = buy_open_ix(env, raise, &buyer.pubkey(), buyer_usdc, &attester.pubkey(), max_cost, 0);
    env.send(&[buy], &[buyer, &attester])
}

/// D30 (the spec 2026-11-30, Rick: «A rate»): Fanex's 5, the guarantee's 5 and the pool's 10 move at once; the creator's
/// 90 stays in the escrow, held for its instalments, on the raise and on the buyer's position with the months left.
#[test]
fn a_migrated_raise_sells_quotas_at_a_dollar_and_holds_the_creators_part_for_its_instalments() {
    let mut env = Env::new();
    let total: u64 = UNITS.iter().sum();
    let max = full_units(total);
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let before = env.fetch::<Raise>(&raise);
    assert_eq!((before.max_units, before.sold_units, before.sale_end, before.share_bps), (max, total, sale_end(), 9_400));
    assert_eq!((before.tiers[0].units, before.tiers[0].sold, before.fan_max), (max, total, max));

    let (fan, fan_usdc) = env.user(100 * USD);
    let fee_usdc = env.fee_usdc;
    let (guarantee, pool) = (vault(GUARANTEE_SEED, &raise), vault(POOL_SEED, &raise));
    let (creator_before, fee_before) = (env.balance(&m.creator_usdc), env.balance(&fee_usdc));
    let (guarantee_before, pool_before) = (env.balance(&guarantee), env.balance(&pool));
    buy_open(&mut env, &raise, &fan, &fan_usdc, 100 * USD).unwrap();

    // 5 to Fanex, 5 to the guarantee, 10 into the pool, to the base unit, at once; the creator's 90 held in the escrow.
    let split = close_split(100 * USD).unwrap();
    assert_eq!(env.balance(&fan_usdc), 0);
    assert_eq!(env.balance(&m.creator_usdc), creator_before, "nothing reaches the creator at a purchase");
    assert_eq!(env.balance(&fee_usdc) - fee_before, split.to_fanex);
    assert_eq!(env.balance(&guarantee) - guarantee_before, split.to_guarantee);
    assert_eq!(env.balance(&pool) - pool_before, split.to_pool);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), split.to_creator);
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.sold_units, r.units_outstanding, r.fan_paid), (total + 100 * Q, total + 100 * Q, total + 100 * USD));
    assert_eq!(r.guarantee_usdc, before.guarantee_usdc + split.to_guarantee);
    assert_eq!(r.creator_part, before.creator_part + split.creator_part);
    assert_eq!((r.tiers[0].sold, r.creator_unpaid), (total + 100 * Q, 0));
    // The pool's 10 of 110 waits beside the curve, for the floors and the close (D27; Rick, 2026-11-30, «Fuori dalla
    // curva»): the curve is the one before the purchase, to the base unit, so its price never moves.
    assert_eq!(r.pool_aside, before.pool_aside + split.to_pool);
    assert_eq!(r.pool(), before.pool());
    assert_eq!((r.creator_held, r.months_to_release()), (split.to_creator, 60));
    let p = env.fetch::<Position>(&position_pda(&raise, &fan.pubkey()));
    assert_eq!((p.units, p.sale_units, p.paid, p.from_pool, p.debt), (100 * Q, 100 * Q, 100 * USD, 0, 0));
    assert_eq!((p.held, p.held_months), (split.to_creator, 60));

    // The creator's account plays no part in a purchase: frozen, nothing changes.
    env.set_frozen(&m.creator_usdc, true);
    let (late, late_usdc) = env.user(10 * USD);
    buy_open(&mut env, &raise, &late, &late_usdc, 10 * USD).unwrap();
    let held = split.to_creator + close_split(10 * USD).unwrap().to_creator;
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_held, r.creator_unpaid), (held, 0));
    vaults_match(&env, &raise);
}

/// The escrow holds exactly the creator's held instalments and what its account could not take, the pool's vault its
/// curve's USDC, the aside and the curve's gift (N+6, D30; D27).
fn vaults_match(env: &Env, raise: &Pubkey) {
    let r = env.fetch::<Raise>(raise);
    assert_eq!(env.balance(&vault(ESCROW_SEED, raise)), r.creator_held + r.creator_unpaid, "the escrow");
    assert_eq!(env.balance(&vault(POOL_SEED, raise)), r.pool_usdc + r.pool_aside + DONATION, "the pool's vault");
}

#[test]
fn the_open_sale_sells_only_within_its_rules_and_until_its_end() {
    let mut env = Env::new();
    let total: u64 = UNITS.iter().sum();
    let max = full_units(total);
    let (_, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let (fan, fan_usdc) = env.user(1_000 * USD);
    // A wallet past 10% of a full raise, a purchase under USD 2, a fill under the buyer's bound.
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, max / 10 + 2 * USD), code(FanexError::WalletLimitExceeded));
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, USD), code(FanexError::BelowMinimumPurchase));
    let attester = env.attester.insecure_clone();
    let tight = buy_open_ix(&env, &raise, &fan.pubkey(), &fan_usdc, &attester.pubkey(), 10 * USD, 10 * Q + 1);
    expect_err(env.send(&[tight], &[&fan, &attester]), code(FanexError::RaiseSlippageExceeded));
    // Another key in the attester's place, and the pause.
    let stranger = Keypair::new();
    let forged = buy_open_ix(&env, &raise, &fan.pubkey(), &fan_usdc, &stranger.pubkey(), 10 * USD, 0);
    expect_err(env.send(&[forged], &[&fan, &stranger]), code(FanexError::RaiseUnauthorized));
    env.set_paused(true).unwrap();
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, 10 * USD), code(FanexError::RaiseGloballyPaused));
    env.set_paused(false).unwrap();
    buy_open(&mut env, &raise, &fan, &fan_usdc, 10 * USD).unwrap();
    // Over at its end, the token's.
    env.set_time(sale_end() - 1);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 10 * USD).unwrap();
    env.set_time(sale_end());
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, 10 * USD), code(FanexError::SaleClosed));
}

#[test]
fn the_sale_closes_once_sold_out_and_a_raise_with_none_never_sells() {
    let mut env = Env::new();
    let total: u64 = UNITS.iter().sum();
    let (_, raise, _) = migrated_with_sale(&mut env, 1_128, 0);
    let left = max_for(total, 1_128) - total;
    assert!(left > 5 * Q && left < 6 * Q, "about five quotas to sell: {left}");
    let (fan, fan_usdc) = env.user(20 * USD);
    // The last quotas: a budget of 20 buys and pays what is left, a µUSDC a unit, and sells the raise out.
    buy_open(&mut env, &raise, &fan, &fan_usdc, 20 * USD).unwrap();
    assert_eq!(env.balance(&fan_usdc), 20 * USD - left);
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, 5 * USD), code(FanexError::SaleClosed));

    // N+4's shape, a migration with nothing left to sell, never sells.
    let mut env = Env::new();
    let (_, raise, _) = migrated(&mut env);
    let (fan, fan_usdc) = env.user(20 * USD);
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, 5 * USD), code(FanexError::SaleClosed));

    // Nor does a launched raise after its close.
    let mut env = Env::new();
    let (_, _, raise, _) = env.active_raise(7);
    let (fan, fan_usdc) = env.user(20 * USD);
    expect_err(buy_open(&mut env, &raise, &fan, &fan_usdc, 5 * USD), code(FanexError::SaleClosed));
}

/// D29 and D30 (the spec 2026-11-30): a quota bought in the open sale sells to the pool like any, and its sale hands the
/// pool's aside the creator's part of its price not yet paid. The design's round trip, a quota bought at USD 1 and sold
/// straight back, pays the creator nothing and loses the buyer the difference, while the sale is open and once it is
/// sold out (the eighth internal round's AN5-F01, which N+5 closed by locking the units: with the creator paid at once,
/// USD 58 to an ordinary wallet and 250 to a creator on CICCO1's figures). Units bought from the pool go first, with no
/// forfeit.
#[test]
fn a_quota_bought_in_the_open_sale_sells_to_the_pool_and_hands_the_aside_its_held_part() {
    let mut env = Env::new();
    let (m, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    claim(&mut env, &raise, &l, 0).unwrap();
    env.sell_to_pool(&raise, &l.owners[0], &l.owner_usdc[0], 10 * Q).unwrap();

    let (fan, fan_usdc) = env.user(200 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 100 * USD).unwrap();
    let held = close_split(100 * USD).unwrap().to_creator;
    env.buy_from_pool(&raise, &fan, &fan_usdc, Q, 2 * USD).unwrap();
    let spent = 200 * USD - env.balance(&fan_usdc);
    // Two units: the one bought from the pool first, then one of the sale's, which forfeits a hundredth of the part held.
    let aside = env.fetch::<Raise>(&raise).pool_aside;
    let logs = env.sell_to_pool_logged(&raise, &fan, &fan_usdc, 2 * Q).unwrap();
    let e = event::<InstalmentsForfeited>(&logs);
    assert_eq!((e.seller, e.sale_units, e.amount), (fan.pubkey(), Q, held / 100));
    let p = env.fetch::<Position>(&position_pda(&raise, &fan.pubkey()));
    assert_eq!((p.units, p.from_pool, p.sale_units, p.held), (99 * Q, 0, 99 * Q, held - held / 100));
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_held, e.creator_held, e.pool_aside), (held - held / 100, r.creator_held, r.pool_aside));
    assert!(r.pool_aside >= aside, "the forfeit lands beside the curve");
    vaults_match(&env, &raise);
    // The other 99 forfeit the rest: nothing held, nothing paid to the creator, and the trip lost.
    env.sell_to_pool(&raise, &fan, &fan_usdc, 99 * Q).unwrap();
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_held, env.balance(&m.creator_usdc)), (0, 0));
    let back = env.balance(&fan_usdc) - (200 * USD - spent);
    assert!(back < spent, "bought for {spent}, sold back for {back}");
    vaults_match(&env, &raise);

    // The audit's trip: the last quotas, which sell the raise out, sold straight back.
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 1_128, 0);
    let (fan, fan_usdc) = env.user(20 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 20 * USD).unwrap();
    let spent = 20 * USD - env.balance(&fan_usdc);
    let r = env.fetch::<Raise>(&raise);
    assert_eq!(r.sold_units, r.max_units, "sold out");
    let units = env.fetch::<Position>(&position_pda(&raise, &fan.pubkey())).units;
    let before = env.balance(&fan_usdc);
    env.sell_to_pool(&raise, &fan, &fan_usdc, units).unwrap();
    let back = env.balance(&fan_usdc) - before;
    assert!(back < spent, "bought for {spent}, sold back for {back}");
    // Any quota's price, on the pool and the aside as they stood before the sale: its own forfeit counts for nothing.
    let beside = pool_math::Beside { aside: r.pool_aside, pending: pool_math::Pending::NONE };
    let quoted = pool_math::sell_position_beside(r.pool(), units, 0, POOL_FEE_BPS, r.units_outstanding - r.pool_units, beside).unwrap();
    assert_eq!(back, quoted.net);
    assert_eq!((env.fetch::<Raise>(&raise).creator_held, env.balance(&m.creator_usdc)), (0, 0));
    vaults_match(&env, &raise);
}

/// D23: a quota of the sale joins at the accumulator, so it takes no credit made before its purchase, every one after.
#[test]
fn a_quota_bought_in_the_sale_earns_only_the_credits_made_after_it() {
    let mut env = Env::new();
    let total: u64 = UNITS.iter().sum();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    env.mint_to(&m.creator_usdc, 200 * USD);
    // USD 100 paid before the purchase: 97 over the list's quotas alone.
    env.fund_direct(&m.creator, &m.creator_usdc, &raise, 100 * USD).unwrap();
    let (fan, fan_usdc) = env.user(100 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 100 * USD).unwrap();
    // USD 100 paid after it: 97 over the list's quotas and the fan's.
    env.fund_direct(&m.creator, &m.creator_usdc, &raise, 100 * USD).unwrap();
    env.claim(&raise, &fan.pubkey(), &fan_usdc).unwrap();
    let expected = (97 * USD as u128 * (100 * Q) as u128 / (total + 100 * Q) as u128) as u64;
    let got = env.balance(&fan_usdc);
    assert!(got + 1 >= expected && got <= expected, "{got} for {expected}");
}

/// The eighth internal round's AN5-F05 (Rick, 2026-11-30: «Verso $1 + quota a piena», then «Fuori dalla curva»): a list
/// holder who sells to the pool before the open sale's purchases and buys back after them never pays less than its sale
/// took, with one purchase between, half the sale or all of it. The sale's floor is the holder's share once the sale is
/// full, never today's undiluted one, and the purchases leave the pool's price where the holder's sale put it (D27).
/// Before, the holder kept its 300 quotas and USD 99 of those who stayed on CICCO1's figures.
#[test]
fn a_list_holder_who_sells_before_the_sales_purchases_never_buys_back_for_less_after() {
    // Each run: the list's 300-quota holder sells them all at the sale's start, `sold` quotas sell in the open sale,
    // then the holder buys its 300 back.
    for sold in [364u64, 500, 3_214] {
        let mut env = Env::new();
        let (_, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
        claim(&mut env, &raise, &l, 1).unwrap();
        let (holder, holder_usdc) = (l.owners[1].insecure_clone(), l.owner_usdc[1]);
        env.sell_to_pool(&raise, &holder, &holder_usdc, 300 * Q).unwrap();
        let took = env.balance(&holder_usdc);
        let low = spot_price(env.fetch::<Raise>(&raise).pool()).unwrap();
        assert!(low < 1_000_000, "the holder's sale lowered the pool's price: {low}");

        let mut left = sold;
        let mut first = true;
        while left > 0 {
            let quotas = left.min(364);
            let (fan, fan_usdc) = env.user(quotas * USD);
            buy_open(&mut env, &raise, &fan, &fan_usdc, quotas * USD).unwrap();
            if first {
                // The purchase leaves the pool's price where the holder's sale put it.
                assert_eq!(spot_price(env.fetch::<Raise>(&raise).pool()).unwrap(), low);
                first = false;
            }
            left -= quotas;
        }

        env.mint_to(&holder_usdc, 1_000 * USD);
        let before = env.balance(&holder_usdc);
        match env.buy_from_pool(&raise, &holder, &holder_usdc, 300 * Q, 1_000 * USD) {
            Ok(()) => {
                let paid = before - env.balance(&holder_usdc);
                assert!(paid >= took, "{sold} quotas sold between: sold for {took}, bought back for {paid}");
            }
            refused => expect_err(refused, code(FanexError::PoolPriceUnderShare)),
        }
    }
}

/// Sells `units` in the open sale to new buyers, 364 quotas at most each (a wallet's 10% of a full raise).
fn sell_in_open_sale(env: &mut Env, raise: &Pubkey, units: u64) {
    let mut left = units;
    while left > 0 {
        let chunk = left.min(364 * Q);
        let (fan, fan_usdc) = env.user(chunk);
        buy_open(env, raise, &fan, &fan_usdc, chunk).unwrap();
        left -= chunk;
    }
}

/// The eighth internal round's AN5-F06 (Rick, 2026-11-30: «Fuori dalla curva»): a wallet with no quota buys from a pool
/// a list holder's sale lowered, the open sale fills, and the wallet sells back. The purchases never move the pool's
/// price, their 10 of 110 kept beside it for the floors and the close (`Raise.pool_aside`), so the trip only pays the
/// two fees. When each purchase lifted a pool under USD 1 toward it, the trip took up to USD 50.04 of those who stayed
/// on CICCO1's figures (a 300-quota sale, 364 sold, 300 bought then sold back). Since D28 the pool sells nothing while
/// its price is under the fans' share, so after the 300-quota sales the trip cannot start; after the 100-quota one it
/// runs, and loses.
#[test]
fn a_wallet_buying_from_the_pool_before_the_sales_purchases_never_sells_after_for_more() {
    for (exit, before, u) in [(300 * Q, 364 * Q, 300 * Q), (300 * Q, 1_000 * Q, 200 * Q), (100 * Q, 364 * Q, 100 * Q)] {
        let mut env = Env::new();
        let (_, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
        claim(&mut env, &raise, &l, 1).unwrap();
        env.sell_to_pool(&raise, &l.owners[1], &l.owner_usdc[1], exit).unwrap();
        sell_in_open_sale(&mut env, &raise, before);

        let (w, w_usdc) = env.user(1_000 * USD);
        let bought = env.buy_from_pool(&raise, &w, &w_usdc, u, 1_000 * USD);
        let paid = 1_000 * USD - env.balance(&w_usdc);
        let r = env.fetch::<Raise>(&raise);
        let price = spot_price(r.pool()).unwrap();
        sell_in_open_sale(&mut env, &raise, r.max_units - r.sold_units);
        assert_eq!(spot_price(env.fetch::<Raise>(&raise).pool()).unwrap(), price, "the sale's purchases never move the pool's price");

        match bought {
            Ok(()) => {
                let held = env.balance(&w_usdc);
                env.sell_to_pool(&raise, &w, &w_usdc, u).unwrap();
                let got = env.balance(&w_usdc) - held;
                assert!(got < paid, "exit {exit} before {before} u {u}: paid {paid}, sold back for {got}");
            }
            refused => {
                assert!(exit == 300 * Q, "exit {exit} before {before} u {u}: only the 300-quota sales leave the price under the share");
                expect_err(refused, code(FanexError::PoolPriceUnderShare));
            }
        }
    }
}

/// D27: a list holder's sale its share pays takes its part of the aside with its part of the curve's USDC, in proportion,
/// so the vault keeps holding exactly both (and the gift) and each quota left keeps its share of them.
#[test]
fn a_floored_sale_takes_its_part_of_the_aside_and_the_vault_still_matches_the_counters() {
    let mut env = Env::new();
    let (_, raise, l) = migrated_with_sale(&mut env, 1_128, 0);
    // The five quotas left, which sells the raise out: the floor is today's share, of the curve's USDC and the aside.
    let (fan, fan_usdc) = env.user(20 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 20 * USD).unwrap();
    claim(&mut env, &raise, &l, 1).unwrap();
    let before = env.fetch::<Raise>(&raise);
    assert!(before.pool_aside > 0 && before.sold_units == before.max_units);
    let held = env.balance(&l.owner_usdc[1]);
    env.sell_to_pool(&raise, &l.owners[1], &l.owner_usdc[1], 300 * Q).unwrap();
    let got = env.balance(&l.owner_usdc[1]) - held;

    let after = env.fetch::<Raise>(&raise);
    let fans = (before.units_outstanding - before.pool_units) as u128;
    let (both_before, both_after) = ((before.pool_usdc + before.pool_aside) as u128, (after.pool_usdc + after.pool_aside) as u128);
    // The share paid, above the curve, and part of it came from the aside, in proportion.
    assert!(got > sell(before.pool(), 300 * Q, 100).unwrap().net, "the share pays");
    let taken = (before.pool_aside - after.pool_aside) as u128;
    assert!(taken > 0 && taken <= got as u128 * before.pool_aside as u128 / both_before);
    assert_eq!(both_before - both_after, got as u128);
    assert!(both_after * fans >= both_before * (fans - (300 * Q) as u128), "each quota left keeps its share");
    assert_eq!(env.balance(&vault(POOL_SEED, &raise)), after.pool_usdc + after.pool_aside + DONATION);
}

/// D27: a purchase from the pool pays at least the fans' share of the curve's USDC and the aside together, which the
/// close shares over their units. Once the list's holders have all sold to the pool and 700 quotas sold in the open
/// sale, the curve prices a quota at about 0.12, over the curve's own 0.11 a fan quota and under its 0.20 with the
/// aside: refused, so nobody buys at the curve a share of what the purchases set aside for those who stay.
#[test]
fn a_purchase_from_the_pool_pays_at_least_the_share_of_the_curve_and_the_aside() {
    let mut env = Env::new();
    let (_, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    for (i, units) in UNITS.iter().enumerate() {
        claim(&mut env, &raise, &l, i).unwrap();
        env.sell_to_pool(&raise, &l.owners[i], &l.owner_usdc[i], *units).unwrap();
    }
    sell_in_open_sale(&mut env, &raise, 700 * Q);
    let r = env.fetch::<Raise>(&raise);
    let fans = (r.units_outstanding - r.pool_units) as u128;
    let curve = sell(r.pool(), Q, 0).unwrap().gross as u128;
    assert!(r.pool_usdc as u128 * Q as u128 <= curve * fans, "over the curve's own share");
    assert!((r.pool_usdc + r.pool_aside) as u128 * Q as u128 > curve * fans * 3 / 2, "well under the share with the aside");
    let (w, w_usdc) = env.user(10 * USD);
    expect_err(env.buy_from_pool(&raise, &w, &w_usdc, Q, 2 * USD), code(FanexError::PoolPriceUnderShare));
}

/// The eighth internal round's AN5-F07 (Rick, 2026-11-30: «Minimo sul prezzo attuale», D28): the pool sells only while its
/// price now, before the purchase moves it, reaches the fans' share, whatever the order's size. An order large enough
/// that its average passed the share used to go through, and its excess sold straight back at the curve it had just
/// lifted left the wallet holding quotas bought under the share the close pays them (the auditor's trip: up to USD 6.44
/// a raise on the six tokens' figures). Here the 300 quotas a wallet may buy average 0.22 against a share of 0.20, the
/// pool's price being 0.12: refused like the single quota.
#[test]
fn an_order_whose_average_passes_the_share_is_refused_while_the_price_is_under_it() {
    let mut env = Env::new();
    let (_, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    for (i, units) in UNITS.iter().enumerate() {
        claim(&mut env, &raise, &l, i).unwrap();
        env.sell_to_pool(&raise, &l.owners[i], &l.owner_usdc[i], *units).unwrap();
    }
    sell_in_open_sale(&mut env, &raise, 700 * Q);
    let r = env.fetch::<Raise>(&raise);
    let fans = (r.units_outstanding - r.pool_units) as u128;
    let share = (r.pool_usdc + r.pool_aside) as u128 * (300 * Q) as u128 / fans;
    let average = pool_math::buy(r.pool(), 300 * Q, 100).unwrap().gross as u128;
    assert!(average > share, "the order's average passes the share: {average} against {share}");
    let (w, w_usdc) = env.user(1_000 * USD);
    expect_err(env.buy_from_pool(&raise, &w, &w_usdc, 300 * Q, 1_000 * USD), code(FanexError::PoolPriceUnderShare));
    assert_eq!(env.balance(&w_usdc), 1_000 * USD, "nothing bought, nothing paid");
}

/// D27: what the open sale set aside waits in the pool's vault, beside the curve, and the close shares it with the
/// curve's USDC over every quota the fans hold, the list's and the sale's alike; the counters end at zero.
#[test]
fn the_open_sales_aside_is_shared_at_the_close() {
    let mut env = Env::new();
    let (m, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    for i in 0..3 {
        claim(&mut env, &raise, &l, i).unwrap();
    }
    let (fan, fan_usdc) = env.user(100 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 100 * USD).unwrap();
    let r = env.fetch::<Raise>(&raise);
    assert_eq!(r.pool_aside, close_split(100 * USD).unwrap().to_pool);
    let pool_cash = env.balance(&vault(POOL_SEED, &raise));
    assert_eq!(pool_cash, r.pool_usdc + r.pool_aside + DONATION, "the curve's USDC, the aside and the gift");

    env.declare_zero_months_to_term_end(&raise);
    for month in r.first_month..=r.term_end_month {
        env.settle(&raise, month).unwrap();
    }
    env.close_raise(&raise, &m.creator_usdc).unwrap();
    let closed = env.fetch::<Raise>(&raise);
    assert_eq!((closed.pool_usdc, closed.pool_aside, closed.pool_units), (0, 0, 0));
    assert_eq!(env.balance(&vault(POOL_SEED, &raise)), 0);
    // The fan's 100 quotas take their share of all of it.
    env.claim(&raise, &fan.pubkey(), &fan_usdc).unwrap();
    let expected = (pool_cash as u128 * (100 * Q) as u128 / r.units_outstanding as u128) as u64;
    let got = env.balance(&fan_usdc);
    assert!(got + 2 >= expected && got <= expected + 2, "{got} for {expected}");
}

/// `buy_open_quotas`' `init_if_needed` on a `Position` that exists (the eighth internal round's AN5-F04,
/// SOLANA-BEST-PRACTICES.md §2): a list holder buying twice is counted once, keeps its owner, rent payer and bump, and
/// keeps every credit made before its purchases; a new buyer's two purchases open one position, its units, paid and
/// open-sale units adding up.
#[test]
fn a_list_holder_buying_in_the_sale_is_counted_once_and_keeps_what_it_accrued() {
    let mut env = Env::new();
    let total: u64 = UNITS.iter().sum();
    let (m, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    claim(&mut env, &raise, &l, 0).unwrap();
    // USD 100 paid while the list's quotas are all there is: 97 over them.
    env.mint_to(&m.creator_usdc, 100 * USD);
    env.fund_direct(&m.creator, &m.creator_usdc, &raise, 100 * USD).unwrap();

    let (owner, owner_usdc) = (l.owners[0].insecure_clone(), l.owner_usdc[0]);
    env.mint_to(&owner_usdc, 20 * USD);
    let opened = env.fetch::<Raise>(&raise).open_positions;
    let before = env.fetch::<Position>(&position_pda(&raise, &owner.pubkey()));
    buy_open(&mut env, &raise, &owner, &owner_usdc, 10 * USD).unwrap();
    buy_open(&mut env, &raise, &owner, &owner_usdc, 10 * USD).unwrap();

    let after = env.fetch::<Position>(&position_pda(&raise, &owner.pubkey()));
    assert_eq!(env.fetch::<Raise>(&raise).open_positions, opened, "no position counted twice");
    assert_eq!((after.owner, after.raise, after.rent_payer, after.bump), (before.owner, before.raise, before.rent_payer, before.bump));
    assert_eq!((after.units, after.sale_units, after.paid), (before.units + 20 * Q, 20 * Q, before.paid + 20 * USD));
    // Its share of the 97, earned before the purchases, is all it claims now.
    env.claim(&raise, &owner.pubkey(), &owner_usdc).unwrap();
    let expected = (97 * USD as u128 * UNITS[0] as u128 / total as u128) as u64;
    let got = env.balance(&owner_usdc);
    assert!(got + 1 >= expected && got <= expected, "{got} for {expected}");

    // A new buyer's two purchases: the first opens its position and counts it, the second finds it and counts
    // nothing; units, paid and open-sale units add up, the owner and the rent payer stay.
    let (fan, fan_usdc) = env.user(30 * USD);
    let opened = env.fetch::<Raise>(&raise).open_positions;
    buy_open(&mut env, &raise, &fan, &fan_usdc, 10 * USD).unwrap();
    let first = env.fetch::<Position>(&position_pda(&raise, &fan.pubkey()));
    assert_eq!(env.fetch::<Raise>(&raise).open_positions, opened + 1, "the first purchase opens one position");
    buy_open(&mut env, &raise, &fan, &fan_usdc, 20 * USD).unwrap();
    let second = env.fetch::<Position>(&position_pda(&raise, &fan.pubkey()));
    assert_eq!(env.fetch::<Raise>(&raise).open_positions, opened + 1, "the second finds it");
    assert_eq!((second.units, second.paid, second.sale_units), (30 * Q, 30 * USD, 30 * Q));
    assert_eq!((second.owner, second.rent_payer, second.bump), (first.owner, first.rent_payer, first.bump));
    assert_eq!(second.owner, fan.pubkey());
}

// ── N+6: the creator's instalments (the spec 2026-11-30, D30) ──

/// Declares `month` owing `due`, has the creator pay `paid` of it before its due date, and moves the clock to that date.
fn month_paid(env: &mut Env, m: &Migrating, raise: &Pubkey, month: u32, due: u64, paid: u64) {
    env.set_time(declare_open_ts(month));
    env.declare(raise, month, due).unwrap();
    if paid > 0 {
        env.mint_to(&m.creator_usdc, paid);
        env.fund_month(&m.creator, &m.creator_usdc, raise, month, paid).unwrap();
    }
    env.set_time(due_ts(month));
}

/// D30: each settlement takes the month's instalment, what is held over the months left, out of the escrow: to the
/// creator for the part of the month it paid, the whole of it for a month that owed nothing, the rest beside the pool's
/// curve for the fans; into the escrow as `creator_unpaid` when the creator's account cannot take it, and never into an
/// account the caller picks.
#[test]
fn each_settlement_pays_the_creator_its_instalment_for_the_part_of_the_month_it_paid() {
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let (fan, fan_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 110 * USD).unwrap();
    let held = close_split(110 * USD).unwrap().to_creator;
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((held, r.creator_held, r.months_to_release()), (90 * USD, held, 60));
    let first = r.first_month;

    // November, paid in full: a sixtieth to the creator, into its own account and no other.
    month_paid(&mut env, &m, &raise, first, 10 * USD, 10 * USD);
    let mut elsewhere = env.settle_ix(&raise, first);
    elsewhere.accounts.last_mut().unwrap().pubkey = fan_usdc;
    expect_err(env.send(&[elsewhere], &[]), code(FanexError::RaiseAccountMismatch));
    let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first).unwrap());
    assert_eq!((e.month, e.instalment, e.to_creator, e.to_fans, e.deferred), (first, 1_500_000, 1_500_000, 0, 0));
    assert_eq!(env.balance(&m.creator_usdc), 1_500_000);
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_held, r.months_to_release(), e.creator_held), (88_500_000, 59, 88_500_000));
    vaults_match(&env, &raise);

    // December, half paid and the guarantee covering the rest: half its instalment to the creator, half to the fans.
    let aside = r.pool_aside;
    month_paid(&mut env, &m, &raise, first + 1, 10 * USD, 5 * USD);
    let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first + 1).unwrap());
    assert_eq!((e.instalment, e.to_creator, e.to_fans), (1_500_000, 750_000, 750_000));
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((env.balance(&m.creator_usdc), r.pool_aside), (2_250_000, aside + 750_000));
    vaults_match(&env, &raise);

    // January, unpaid and covered: its whole instalment to the fans.
    month_paid(&mut env, &m, &raise, first + 2, 10 * USD, 0);
    let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first + 2).unwrap());
    assert_eq!((e.instalment, e.to_creator, e.to_fans), (1_500_000, 0, 1_500_000));
    assert_eq!(env.fetch::<Month>(&month_pda(&raise, first + 2)).covered, 10 * USD);
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((env.balance(&m.creator_usdc), r.pool_aside, r.creator_held), (2_250_000, aside + 2_250_000, 85_500_000));
    vaults_match(&env, &raise);

    // February owed nothing: the whole instalment the creator's, kept in the escrow while its account is frozen.
    env.set_frozen(&m.creator_usdc, true);
    month_paid(&mut env, &m, &raise, first + 3, 0, 0);
    let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first + 3).unwrap());
    assert_eq!((e.instalment, e.to_creator, e.to_fans, e.deferred), (1_500_000, 1_500_000, 0, 1_500_000));
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_unpaid, r.creator_held, r.months_to_release()), (1_500_000, 84_000_000, 56));
    vaults_match(&env, &raise);
    env.set_frozen(&m.creator_usdc, false);
    env.pay_creator_unpaid(&raise, &m.creator_usdc).unwrap();
    assert_eq!(env.balance(&m.creator_usdc), 3_750_000);
    vaults_match(&env, &raise);
}

/// The ninth internal round's AN6-F01 (Rick, 2026-12-01, «Conta tutto ciò che paga»): a creator that owes the guarantee
/// a month it skipped and pays the next month's due on time sees the payment refill the guarantee first, which then
/// covers the month. What it paid counts all the same: the instalment is the one a payment on the due date releases,
/// and the guarantee's and the fans' figures end the same either way.
#[test]
fn a_month_paid_on_time_while_the_guarantee_is_owed_releases_its_instalment_as_a_late_payment_does() {
    let mut figures = Vec::new();
    for late in [false, true] {
        let mut env = Env::new();
        let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
        let (fan, fan_usdc) = env.user(110 * USD);
        buy_open(&mut env, &raise, &fan, &fan_usdc, 110 * USD).unwrap();
        let first = env.fetch::<Raise>(&raise).first_month;
        // November skipped: the guarantee covers it and is owed its 10.
        month_paid(&mut env, &m, &raise, first, 10 * USD, 0);
        env.settle(&raise, first).unwrap();
        assert_eq!(env.fetch::<Raise>(&raise).guarantee_owed, 10 * USD);
        // December's 10, paid the day before its due date or on it, before the settlement.
        env.set_time(declare_open_ts(first + 1));
        env.declare(&raise, first + 1, 10 * USD).unwrap();
        env.mint_to(&m.creator_usdc, 10 * USD);
        env.set_time(if late { due_ts(first + 1) } else { due_ts(first + 1) - DAY });
        env.fund_month(&m.creator, &m.creator_usdc, &raise, first + 1, 10 * USD).unwrap();
        env.set_time(due_ts(first + 1));
        let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first + 1).unwrap());
        assert_eq!((e.instalment, e.to_creator, e.to_fans), (1_500_000, 1_500_000, 0), "paid late: {late}");
        let r = env.fetch::<Raise>(&raise);
        figures.push((r.guarantee_usdc, r.guarantee_owed, r.credited_total, r.pool_aside, env.balance(&m.creator_usdc)));
        vaults_match(&env, &raise);
    }
    assert_eq!(figures[0], figures[1], "on time and late end the same");
}

/// The ninth internal round's U01 (Rick, 2026-12-01, «Niente rata con arretrati»): a month that owed nothing pays the
/// creator no instalment while an older month is still open, unpaid beyond what the guarantee could cover: its
/// instalment goes to the fans, as a month the creator did not pay.
#[test]
fn a_month_that_owed_nothing_pays_no_instalment_while_an_older_month_is_in_arrears() {
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let (fan, fan_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 110 * USD).unwrap();
    let first = env.fetch::<Raise>(&raise).first_month;
    // November owes 100, unpaid: the guarantee covers what it holds and the rest stays open.
    month_paid(&mut env, &m, &raise, first, 100 * USD, 0);
    env.settle(&raise, first).unwrap();
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.oldest_open_month, r.guarantee_usdc), (first, 0), "November in arrears");
    // December owed nothing.
    month_paid(&mut env, &m, &raise, first + 1, 0, 0);
    let e = event::<InstalmentReleased>(&env.settle_logged(&raise, first + 1).unwrap());
    assert_eq!((e.instalment, e.to_creator, e.to_fans), (1_500_000, 0, 1_500_000));
    assert_eq!(env.balance(&m.creator_usdc), 0);
    vaults_match(&env, &raise);
}

/// D30: each purchase is released over its own months, so a sale forfeits exactly what its units still hold: three of
/// sixty months after the first purchase, its quotas forfeit 57 sixtieths of its part, and a purchase made then, sold
/// straight back, the whole of its own, never an average of the two. Nothing is left held.
#[test]
fn a_sale_forfeits_what_its_own_purchase_still_holds_never_an_average() {
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let held = close_split(110 * USD).unwrap().to_creator;
    let (early, early_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &early, &early_usdc, 110 * USD).unwrap();
    let first = env.fetch::<Raise>(&raise).first_month;
    for month in first..first + 3 {
        month_paid(&mut env, &m, &raise, month, USD, USD);
        env.settle(&raise, month).unwrap();
    }
    assert_eq!(env.balance(&m.creator_usdc), held * 3 / 60);

    let (late, late_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &late, &late_usdc, 110 * USD).unwrap();
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.creator_held, r.months_to_release()), (held * 57 / 60 + held, 57));
    let e = event::<InstalmentsForfeited>(&env.sell_to_pool_logged(&raise, &late, &late_usdc, 110 * Q).unwrap());
    assert_eq!((e.sale_units, e.amount), (110 * Q, held));
    let e = event::<InstalmentsForfeited>(&env.sell_to_pool_logged(&raise, &early, &early_usdc, 110 * Q).unwrap());
    assert_eq!((e.sale_units, e.amount, e.creator_held), (110 * Q, held * 57 / 60, 0));
    assert_eq!(env.balance(&m.creator_usdc), held * 3 / 60, "the creator kept the three months it paid");
    vaults_match(&env, &raise);
}

/// D30: a sale of open-sale quotas is priced as any quota's, on the curve and the aside as they stood before it, and its
/// forfeit joins the aside after: a seller its share pays never takes back part of its own forfeit. Two of the list's
/// holders have sold to the pool, so the curve prices a quota far under the fans' share, which pays.
#[test]
fn a_floored_sale_of_open_sale_quotas_never_shares_in_its_own_forfeit() {
    let mut env = Env::new();
    let (_, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    let (fan, fan_usdc) = env.user(100 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 100 * USD).unwrap();
    for i in 0..2 {
        claim(&mut env, &raise, &l, i).unwrap();
        env.sell_to_pool(&raise, &l.owners[i], &l.owner_usdc[i], l.units[i]).unwrap();
    }
    // The sale over, the floor is today's share.
    env.set_time(sale_end());
    let r = env.fetch::<Raise>(&raise);
    let beside = pool_math::Beside { aside: r.pool_aside, pending: pool_math::Pending::NONE };
    let quoted = pool_math::sell_position_beside(r.pool(), 50 * Q, 0, POOL_FEE_BPS, r.units_outstanding - r.pool_units, beside).unwrap();
    assert!(quoted.net > sell(r.pool(), 50 * Q, POOL_FEE_BPS).unwrap().net, "the share pays");
    let held = close_split(100 * USD).unwrap().to_creator;
    let e = event::<InstalmentsForfeited>(&env.sell_to_pool_logged(&raise, &fan, &fan_usdc, 50 * Q).unwrap());
    assert_eq!((env.balance(&fan_usdc), e.amount), (quoted.net, held / 2));
    assert_eq!(env.fetch::<Raise>(&raise).pool_aside, r.pool_aside - quoted.from_aside + held / 2);
    vaults_match(&env, &raise);
}

/// D30 at the close (the spec 2026-11-30, §4): while the open sale holds the creator's instalments, the raise closes
/// only once every declared month is settled, each settlement deciding whose its instalment is. Sixty months that owed
/// nothing pay the creator all of it. A close 90 days after the term with no month declared shares what is still held
/// with the pool's USDC over the fans' quotas.
#[test]
fn the_close_waits_for_the_settlements_and_shares_what_is_still_held() {
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 0);
    let (fan, fan_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 110 * USD).unwrap();
    env.declare_zero_months_to_term_end(&raise);
    expect_err(env.close_raise(&raise, &m.creator_usdc), code(FanexError::MonthsUnsettled));
    let r = env.fetch::<Raise>(&raise);
    for month in r.first_month..r.term_end_month {
        env.settle(&raise, month).unwrap();
    }
    expect_err(env.close_raise(&raise, &m.creator_usdc), code(FanexError::MonthsUnsettled));
    env.settle(&raise, r.term_end_month).unwrap();
    assert_eq!((env.balance(&m.creator_usdc), env.fetch::<Raise>(&raise).creator_held), (90 * USD, 0));
    let guarantee = env.balance(&vault(GUARANTEE_SEED, &raise));
    env.close_raise(&raise, &m.creator_usdc).unwrap();
    assert_eq!(env.balance(&m.creator_usdc), 90 * USD + guarantee);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), 0);

    // Nothing declared, closed 90 days after the term: the held money joins the pool's USDC for the fans.
    let mut env = Env::new();
    let (m, raise, l) = migrated_with_sale(&mut env, 9_400, 0);
    for i in 0..3 {
        claim(&mut env, &raise, &l, i).unwrap();
    }
    let (fan, fan_usdc) = env.user(110 * USD);
    buy_open(&mut env, &raise, &fan, &fan_usdc, 110 * USD).unwrap();
    let r = env.fetch::<Raise>(&raise);
    let pool_cash = env.balance(&vault(POOL_SEED, &raise));
    let guarantee = env.balance(&vault(GUARANTEE_SEED, &raise));
    env.set_time(close_fallback_ts(r.term_end_month));
    let e = event::<InstalmentReleased>(&env.close_raise_logs(&raise, &m.creator_usdc).unwrap());
    assert_eq!((e.month, e.instalment, e.to_creator, e.to_fans, e.creator_held), (u32::MAX, 90 * USD, 0, 90 * USD, 0));
    assert_eq!((env.balance(&vault(ESCROW_SEED, &raise)), env.balance(&m.creator_usdc)), (0, guarantee));
    env.claim(&raise, &fan.pubkey(), &fan_usdc).unwrap();
    let expected = ((pool_cash + 90 * USD) as u128 * (110 * Q) as u128 / r.units_outstanding as u128) as u64;
    let got = env.balance(&fan_usdc);
    assert!(got + 2 >= expected && got <= expected + 2, "{got} for {expected}");
}

#[test]
fn the_migration_holds_its_sale_and_the_creators_part_to_their_bounds() {
    let mut env = Env::new();
    env.put_usdc_config(&Pubkey::new_unique());
    let total: u64 = UNITS.iter().sum();
    let admin = env.admin.pubkey();
    let token_end = month_start_ts(october_2026() + 61);
    let try_migrate = |env: &mut Env, m: &Migrating, p: MigrateCurveParams| {
        let creator = m.creator.pubkey();
        let migrate = migrate_ixs(env, &admin, m, &creator, p);
        env.send(&migrate, &[])
    };
    let m = put_curve(&mut env, CASH, 4_779, true, None);
    let base = MigrateCurveParams { share_bps: 9_400, max_units: full_units(total), sale_end: token_end, ..params(1, total, 3, [1; 32]) };
    for bad in [
        // Fewer quotas than the list hands out.
        MigrateCurveParams { max_units: total - 1, sale_end: 0, ..base.clone() },
        // Quotas to sell and no sale, a sale already over, one ending a second before or after the token's end (D19).
        MigrateCurveParams { sale_end: 0, ..base.clone() },
        MigrateCurveParams { sale_end: OCT_1_2026, ..base.clone() },
        MigrateCurveParams { sale_end: token_end - 1, ..base.clone() },
        MigrateCurveParams { sale_end: token_end + 1, ..base.clone() },
        // Nothing to sell and a sale.
        MigrateCurveParams { max_units: total, ..base.clone() },
        // Each list quota keeps the yield it had on the curve (D18; the eighth internal round's AN5-F02): a full raise
        // one unit off it either way, today's share beside D18's quotas, a share under today's with nothing to sell.
        MigrateCurveParams { max_units: full_units(total) + 1, ..base.clone() },
        MigrateCurveParams { max_units: full_units(total) - 1, ..base.clone() },
        MigrateCurveParams { share_bps: 1_115, ..base.clone() },
        MigrateCurveParams { share_bps: 1_114, max_units: total, sale_end: 0, ..base.clone() },
    ] {
        expect_err(try_migrate(&mut env, &m, bad), code(FanexError::MigrationListInvalid));
    }
    // The creator's part is counted first: the cash must still cover the guarantee and the pool's 10 of 110.
    let split = close_split(total).unwrap();
    let room = CASH - split.to_guarantee - split.to_pool;
    let short = MigrateCurveParams { to_creator: room + 1, ..base.clone() };
    expect_err(try_migrate(&mut env, &m, short), code(FanexError::MigrationCashShort));
    // Both at their bound: a sale ending at the token's end, the cash covering to the base unit.
    try_migrate(&mut env, &m, MigrateCurveParams { sale_end: token_end, to_creator: room, ..base }).unwrap();
    let r = env.fetch::<Raise>(&raise_pda(&m.creator.pubkey(), 1));
    assert_eq!((r.sale_end, r.pool_usdc), (token_end, CASH - room - split.to_guarantee));
}

#[test]
fn the_migration_pays_the_creator_its_part_of_the_buys_after_its_raise_closed() {
    let total: u64 = UNITS.iter().sum();
    let guarantee = close_split(total).unwrap().to_guarantee;
    let mut env = Env::new();
    let (m, raise, _) = migrated_with_sale(&mut env, 9_400, 10 * USD);
    assert_eq!(env.balance(&m.creator_usdc), 10 * USD);
    let r = env.fetch::<Raise>(&raise);
    assert_eq!((r.pool_usdc, r.creator_unpaid), (CASH - 10 * USD - guarantee, 0));
    assert_eq!(env.balance(&vault(POOL_SEED, &raise)), CASH - 10 * USD - guarantee + DONATION);
    assert_eq!(env.balance(&curve_vault_pda(&m.mint).0), 0);

    // Kept in the escrow when the creator's account cannot take it, then paid once it can.
    let mut env = Env::new();
    env.put_usdc_config(&Pubkey::new_unique());
    let m = put_curve(&mut env, CASH, 4_779, true, None);
    env.set_frozen(&m.creator_usdc, true);
    let (admin, creator) = (env.admin.pubkey(), m.creator.pubkey());
    let p = MigrateCurveParams { share_bps: 9_400, max_units: full_units(total), sale_end: sale_end(), to_creator: 10 * USD, ..params(41, total, 3, [1; 32]) };
    let migrate = migrate_ixs(&env, &admin, &m, &creator, p);
    env.send(&migrate, &[]).unwrap();
    let raise = raise_pda(&creator, 41);
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, 10 * USD);
    assert_eq!(env.balance(&vault(ESCROW_SEED, &raise)), 10 * USD);
    env.set_frozen(&m.creator_usdc, false);
    env.pay_creator_unpaid(&raise, &m.creator_usdc).unwrap();
    assert_eq!(env.balance(&m.creator_usdc), 10 * USD);
    assert_eq!(env.fetch::<Raise>(&raise).creator_unpaid, 0);
}
