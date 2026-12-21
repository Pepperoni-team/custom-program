//! LiteSVM 0.14 behind the LiteSVM 0.6.1 API that the pepper-curve, pepper-raise and pepper-dividends suites
//! were written against (the SBPF v3 migration, 2026-12-21).
//!
//! Mainnet deploys SBPF v3 alone since 2026-12-10, and LiteSVM 0.6.1 runs Agave 2.2, which cannot load a v3
//! binary (it panics in `add_program`). LiteSVM 0.14 runs Agave 4.1, but speaks Agave 4.1's types, while the
//! suites build every instruction with Anchor 0.31.1 and solana-sdk 2.2. This crate keeps the suites as they
//! are: each takes it under the name `litesvm`, and it converts at the boundary.
//!
//! - **Accounts, keys, hashes, clocks, messages** field by field: the same bytes on both sides.
//! - **Rent**: SIMD-0194 left `exemption_threshold` as empty space in Agave 4 (`Rent::minimum_balance` reads
//!   `lamports_per_byte` alone), so a 2.2 `Rent` is written as the rate its own minimum charges,
//!   `lamports_per_byte_year × exemption_threshold`, the threshold 1.0. Mainnet's sysvar holds a threshold of
//!   1.0 already (`MAINNET_RENT`, 5,080 × 1.0, read on 2026-11-05), so the bank holds mainnet's bytes and every
//!   minimum stays what 0.6.1 computed.
//! - **Transaction errors** through bincode: both versions derive serde over the same enums, the variants
//!   appended over time, so an error 2.2 can name with the same shape keeps its variant; one it cannot name, or
//!   whose shape moved (`InstructionError::BorshIoError`, a `String` in 2.2 and a unit variant in 4.1), panics,
//!   never maps to another.
//! - **Programs**: `add_program` and `add_program_from_file` load through BPF Loader 2 (`bpf_loader`), as 0.6.1
//!   did, with no ProgramData; 0.14's own `add_program` uses the upgradeable loader and writes a ProgramData,
//!   which suites that read "no ProgramData" as "no upgrade authority" would see. A program that fails to load
//!   panics with the loader's reason (0.6.1 kept a broken one silently). ⚠️ A CPI is charged its executable
//!   accounts' data length / 250 units, and a program loaded here holds its whole ELF in that account where
//!   mainnet's upgradeable loader holds 36 bytes: where a CPI names such a program as an account, the units the
//!   suites measure exceed mainnet's by up to its ELF / 250 (about 4,675 for `pepper_curve`), upper bounds there.
//! - **Features**: `new()` is 0.14's mainnet feature set (`LiteSVM::mainnet_feature_set`), read from the cluster
//!   on 2026-07-10 (its latest activation at slot 432,000,000), where 0.6.1 took every feature on. A feature
//!   mainnet activated later is off here, `disable_sbpf_v0_v1_v2_deployment` (slot 479,952,000) among them, so
//!   the bank still loads an SBPF v0 program: that each build is v3 is `scripts/ci-onchain-tests.sh`'s check of
//!   its `e_flags`.

use std::path::Path;

use solana_sdk::account::Account;
use solana_sdk::clock::Clock;
use solana_sdk::hash::Hash;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::rent::Rent;
use solana_sdk::transaction::{TransactionError, VersionedTransaction};

pub use litesvm_real::error::LiteSVMError;

/// The results of a transaction, as LiteSVM 0.6.1 types them, in solana-sdk 2.2's types.
pub mod types {
    use solana_sdk::inner_instruction::InnerInstructionsList;
    use solana_sdk::signature::Signature;
    use solana_sdk::transaction::TransactionError;
    use solana_sdk::transaction_context::TransactionReturnData;

    #[derive(Debug, Default, Clone, PartialEq)]
    pub struct TransactionMetadata {
        pub signature: Signature,
        pub logs: Vec<String>,
        pub inner_instructions: InnerInstructionsList,
        pub compute_units_consumed: u64,
        pub return_data: TransactionReturnData,
    }

    impl TransactionMetadata {
        /// The logs, one a line.
        pub fn pretty_logs(&self) -> String {
            self.logs.join("\n")
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct FailedTransactionMetadata {
        pub err: TransactionError,
        pub meta: TransactionMetadata,
    }

    pub type TransactionResult = Result<TransactionMetadata, FailedTransactionMetadata>;
}

use types::{FailedTransactionMetadata, TransactionMetadata, TransactionResult};

/// The bank: LiteSVM 0.14, spoken to in solana-sdk 2.2's types.
#[derive(Clone)]
pub struct LiteSVM {
    inner: litesvm_real::LiteSVM,
}

impl Default for LiteSVM {
    fn default() -> Self {
        Self::new()
    }
}

impl LiteSVM {
    /// 0.14's bank: mainnet's features, its builtins and default programs, signatures and blockhashes checked.
    pub fn new() -> Self {
        Self { inner: litesvm_real::LiteSVM::new() }
    }

    /// The feature set `new()` runs: mainnet's as LiteSVM 0.14 lists it, read from the cluster on 2026-07-10.
    pub fn mainnet_feature_set() -> agave_feature_set::FeatureSet {
        litesvm_real::LiteSVM::mainnet_feature_set()
    }

    pub fn with_sigverify(self, sigverify: bool) -> Self {
        Self { inner: self.inner.with_sigverify(sigverify) }
    }

    pub fn with_log_bytes_limit(self, limit: Option<usize>) -> Self {
        Self { inner: self.inner.with_log_bytes_limit(limit) }
    }

    pub fn minimum_balance_for_rent_exemption(&self, data_len: usize) -> u64 {
        self.inner.minimum_balance_for_rent_exemption(data_len)
    }

    pub fn get_account(&self, pubkey: &Pubkey) -> Option<Account> {
        self.inner.get_account(&address(pubkey)).map(account_from)
    }

    pub fn set_account(&mut self, pubkey: Pubkey, data: Account) -> Result<(), LiteSVMError> {
        self.inner.set_account(address(&pubkey), account_into(data))
    }

    pub fn get_balance(&self, pubkey: &Pubkey) -> Option<u64> {
        self.inner.get_balance(&address(pubkey))
    }

    pub fn latest_blockhash(&self) -> Hash {
        Hash::new_from_array(self.inner.latest_blockhash().to_bytes())
    }

    pub fn expire_blockhash(&mut self) {
        self.inner.expire_blockhash();
    }

    pub fn warp_to_slot(&mut self, slot: u64) {
        self.inner.warp_to_slot(slot);
    }

    pub fn set_sysvar<T: CompatSysvar>(&mut self, sysvar: &T) {
        sysvar.write(&mut self.inner);
    }

    pub fn get_sysvar<T: CompatSysvar>(&self) -> T {
        T::read(&self.inner)
    }

    pub fn airdrop(&mut self, pubkey: &Pubkey, lamports: u64) -> TransactionResult {
        result_from(self.inner.airdrop(&address(pubkey), lamports))
    }

    /// Loads `program_bytes` at `program_id` through BPF Loader 2, with no ProgramData, as 0.6.1 did.
    pub fn add_program(&mut self, program_id: Pubkey, program_bytes: &[u8]) {
        self.inner
            .add_program_with_loader(address(&program_id), program_bytes, solana_sdk_ids::bpf_loader::id())
            .unwrap_or_else(|e| panic!("LiteSVM 0.14 refuses to load the program at {program_id}: {e}"));
    }

    pub fn add_program_from_file(&mut self, program_id: Pubkey, path: impl AsRef<Path>) -> Result<(), std::io::Error> {
        let bytes = std::fs::read(path)?;
        self.add_program(program_id, &bytes);
        Ok(())
    }

    pub fn send_transaction(&mut self, tx: impl Into<VersionedTransaction>) -> TransactionResult {
        result_from(self.inner.send_transaction(transaction_into(tx.into())))
    }
}

/// A sysvar the suites read and write, as solana-sdk 2.2 names it.
pub trait CompatSysvar: Sized {
    #[doc(hidden)]
    fn write(&self, svm: &mut litesvm_real::LiteSVM);
    #[doc(hidden)]
    fn read(svm: &litesvm_real::LiteSVM) -> Self;
}

impl CompatSysvar for Clock {
    fn write(&self, svm: &mut litesvm_real::LiteSVM) {
        svm.set_sysvar(&solana_clock::Clock {
            slot: self.slot,
            epoch_start_timestamp: self.epoch_start_timestamp,
            epoch: self.epoch,
            leader_schedule_epoch: self.leader_schedule_epoch,
            unix_timestamp: self.unix_timestamp,
        });
    }

    fn read(svm: &litesvm_real::LiteSVM) -> Self {
        let c: solana_clock::Clock = svm.get_sysvar();
        Clock {
            slot: c.slot,
            epoch_start_timestamp: c.epoch_start_timestamp,
            epoch: c.epoch,
            leader_schedule_epoch: c.leader_schedule_epoch,
            unix_timestamp: c.unix_timestamp,
        }
    }
}

impl CompatSysvar for Rent {
    #[allow(deprecated)]
    fn write(&self, svm: &mut litesvm_real::LiteSVM) {
        let rate = self.lamports_per_byte_year as f64 * self.exemption_threshold;
        assert!(rate.fract() == 0.0 && rate >= 0.0, "a rent whose minimum is no whole lamport rate: {self:?}");
        svm.set_sysvar(&solana_rent::Rent {
            lamports_per_byte: rate as u64,
            exemption_threshold: 1.0f64.to_le_bytes(),
            burn_percent: self.burn_percent,
        });
    }

    #[allow(deprecated)]
    fn read(svm: &litesvm_real::LiteSVM) -> Self {
        let r: solana_rent::Rent = svm.get_sysvar();
        Rent {
            lamports_per_byte_year: r.lamports_per_byte,
            exemption_threshold: f64::from_le_bytes(r.exemption_threshold),
            burn_percent: r.burn_percent,
        }
    }
}

fn address(pubkey: &Pubkey) -> solana_address::Address {
    solana_address::Address::new_from_array(pubkey.to_bytes())
}

fn pubkey(address: &solana_address::Address) -> Pubkey {
    Pubkey::new_from_array(address.to_bytes())
}

fn hash_into(hash: &Hash) -> solana_hash::Hash {
    solana_hash::Hash::new_from_array(hash.to_bytes())
}

fn account_into(a: Account) -> solana_account::Account {
    solana_account::Account { lamports: a.lamports, data: a.data, owner: address(&a.owner), executable: a.executable, rent_epoch: a.rent_epoch }
}

fn account_from(a: solana_account::Account) -> Account {
    Account { lamports: a.lamports, data: a.data, owner: pubkey(&a.owner), executable: a.executable, rent_epoch: a.rent_epoch }
}

fn header_into(h: solana_sdk::message::MessageHeader) -> solana_message::MessageHeader {
    solana_message::MessageHeader {
        num_required_signatures: h.num_required_signatures,
        num_readonly_signed_accounts: h.num_readonly_signed_accounts,
        num_readonly_unsigned_accounts: h.num_readonly_unsigned_accounts,
    }
}

fn instructions_into(ixs: Vec<solana_sdk::instruction::CompiledInstruction>) -> Vec<solana_message::compiled_instruction::CompiledInstruction> {
    ixs.into_iter()
        .map(|ix| solana_message::compiled_instruction::CompiledInstruction { program_id_index: ix.program_id_index, accounts: ix.accounts, data: ix.data })
        .collect()
}

fn transaction_into(tx: VersionedTransaction) -> solana_transaction::versioned::VersionedTransaction {
    use solana_sdk::message::VersionedMessage;
    let message = match tx.message {
        VersionedMessage::Legacy(m) => solana_message::VersionedMessage::Legacy(solana_message::Message {
            header: header_into(m.header),
            account_keys: m.account_keys.iter().map(address).collect(),
            recent_blockhash: hash_into(&m.recent_blockhash),
            instructions: instructions_into(m.instructions),
        }),
        VersionedMessage::V0(m) => solana_message::VersionedMessage::V0(solana_message::v0::Message {
            header: header_into(m.header),
            account_keys: m.account_keys.iter().map(address).collect(),
            recent_blockhash: hash_into(&m.recent_blockhash),
            instructions: instructions_into(m.instructions),
            address_table_lookups: m
                .address_table_lookups
                .into_iter()
                .map(|l| solana_message::v0::MessageAddressTableLookup {
                    account_key: address(&l.account_key),
                    writable_indexes: l.writable_indexes,
                    readonly_indexes: l.readonly_indexes,
                })
                .collect(),
        }),
    };
    let signatures = tx
        .signatures
        .iter()
        .map(|s| solana_signature::Signature::from(<[u8; 64]>::try_from(s.as_ref()).expect("a signature of 64 bytes")))
        .collect();
    solana_transaction::versioned::VersionedTransaction { signatures, message }
}

fn error_from(err: solana_transaction_error::TransactionError) -> TransactionError {
    let bytes = bincode::serialize(&err).expect("a transaction error serializes");
    bincode::deserialize(&bytes).unwrap_or_else(|_| panic!("a transaction error solana-sdk 2.2 cannot name: {err:?}"))
}

fn meta_from(m: litesvm_real::types::TransactionMetadata) -> TransactionMetadata {
    use solana_sdk::inner_instruction::InnerInstruction;
    use solana_sdk::instruction::CompiledInstruction;
    TransactionMetadata {
        signature: solana_sdk::signature::Signature::from(<[u8; 64]>::try_from(m.signature.as_ref()).expect("a signature of 64 bytes")),
        logs: m.logs,
        inner_instructions: m
            .inner_instructions
            .into_iter()
            .map(|level| {
                level
                    .into_iter()
                    .map(|inner| InnerInstruction {
                        instruction: CompiledInstruction {
                            program_id_index: inner.instruction.program_id_index,
                            accounts: inner.instruction.accounts,
                            data: inner.instruction.data,
                        },
                        stack_height: inner.stack_height,
                    })
                    .collect()
            })
            .collect(),
        compute_units_consumed: m.compute_units_consumed,
        return_data: solana_sdk::transaction_context::TransactionReturnData { program_id: pubkey(&m.return_data.program_id), data: m.return_data.data },
    }
}

fn result_from(result: litesvm_real::types::TransactionResult) -> TransactionResult {
    match result {
        Ok(meta) => Ok(meta_from(meta)),
        Err(failed) => Err(FailedTransactionMetadata { err: error_from(failed.err), meta: meta_from(failed.meta) }),
    }
}
