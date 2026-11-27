//! A video curve's move into a raise (Rick, 2026-11-25; docs/superpowers/specs/2026-11-25-video-curves-to-raise-design.md):
//! `migrate_curve_to_raise` signed by the admin of both sides, then each holder's `claim_migrated_position`. The curve
//! and its USDC vault are written into the bank, as the pause suite writes the `UsdcConfig`: what is under test is the
//! raise's two handlers, not a curve's launch.

mod common;

use anchor_lang::solana_program::keccak::hashv;
use anchor_lang::{AccountDeserialize, AccountSerialize, Space};
use common::*;
use pepper_curve::constants::{CURVE_SEED, FAN_LED_PLACEHOLDER_SEED, PHASE_BONDING, PHASE_MIGRATED_TO_RAISE, USDC_VAULT_SEED};
use pepper_curve::errors::FanexError;
use pepper_curve::raise::constants::*;
use pepper_curve::raise::migration::leaf;
use pepper_curve::raise::state::{Position, Raise, RaiseMigration, RaiseState};
use pepper_curve::state::CurveUsdc;
use pepper_curve::MigrateCurveParams;
use solana_sdk::{
    account::Account,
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

fn migrate_ix(env: &Env, admin: &Pubkey, m: &Migrating, creator: &Pubkey, params: MigrateCurveParams) -> Instruction {
    let raise = raise_pda(creator, params.raise_id);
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
            token_program: spl_token::id(),
            system_program: system_program::id(),
        },
        pepper_curve::instruction::MigrateCurveToRaise { params },
    )
}

/// The month index of October 2026, the month `Env::new()`'s clock stands in.
fn october_2026() -> u32 {
    pepper_curve::raise::calendar::month_index(OCT_1_2026).unwrap()
}

/// The terms of a migration executed in October 2026 for 60 months: paid from November, its last month signed.
fn params(id: u64, units_total: u64, allocations: u16, root: [u8; 32]) -> MigrateCurveParams {
    MigrateCurveParams { raise_id: id, share_bps: 1_115, term_end_month: october_2026() + 60, units_total, allocations, root }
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
    let migrate = migrate_ix(env, &admin, &m, &creator, params(41, total, 3, l.root));
    env.send(&[migrate], &[]).unwrap();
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
    let again = migrate_ix(&env, &admin, &m, &creator, params(42, total, 3, [7; 32]));
    expect_err(env.send(&[again], &[]), code(FanexError::CurveNotMigratable));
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
        let migrate = migrate_ix(env, &admin, m, &creator, p);
        match signer {
            Some(k) => env.send(&[migrate], &[k]),
            None => env.send(&[migrate], &[]),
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
    let migrate = migrate_ix(&env, &admin, &m, &creator, computed_for_october(41));
    env.send(&[migrate], &[]).unwrap();
    let r = env.fetch::<Raise>(&raise_pda(&creator, 41));
    assert_eq!((r.first_month, r.term_end_month, r.term_months), (october + 2, last, 24));

    // Executed in December, the same list would leave 23 months, under the raise's 24: refused, the curve untouched.
    env.set_time(OCT_1_2026 + 64 * DAY);
    let late = put_curve(&mut env, CASH, 4_779, true, None);
    let creator = late.creator.pubkey();
    let migrate = migrate_ix(&env, &admin, &late, &creator, computed_for_october(42));
    expect_err(env.send(&[migrate], &[]), code(FanexError::MigrationListInvalid));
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
