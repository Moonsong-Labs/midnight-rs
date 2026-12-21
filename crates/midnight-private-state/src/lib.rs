//! Per-contract private state storage.
//!
//! Some Compact contracts use stateful witnesses: the value a witness feeds
//! the circuit depends on data kept off-chain between calls. This crate
//! provides a durable, contract-scoped journal of private-state snapshots,
//! one per submitted transaction.
//!
//! Each snapshot is keyed by the transaction that produced it
//! (`extrinsic_hash`) and, once the chain finalizes that transaction, by the
//! block it landed in (`block_height` + `block_hash`). Snapshots progress
//! through a small lifecycle:
//!
//! - [`SnapshotStatus::Pending`]: submitted, not yet finalized.
//! - [`SnapshotStatus::Confirmed`]: finalized and applied by the chain.
//!
//! See `docs/private-state.md` for the call flow and recovery semantics.

mod crypto;
mod fs;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use fs::FsPrivateStateProvider;

/// Maximum number of snapshots a single export may contain. A guard against
/// memory-exhaustion on import.
pub(crate) const MAX_EXPORT_ENTRIES: usize = 10_000;

/// Minimum length of an export password, in characters.
const MIN_PASSWORD_LEN: usize = 16;

const FORMAT_STATES: &str = "midnight-rs-private-state-journal-export-v1";

/// Errors surfaced by a [`PrivateStateProvider`].
#[derive(Debug, thiserror::Error)]
pub enum PrivateStateError {
    #[error("storage I/O error: {0}")]
    Io(String),

    #[error("serialization error: {0}")]
    Serialize(String),

    #[error("export password must be at least {MIN_PASSWORD_LEN} characters")]
    PasswordTooShort,

    #[error("export exceeds the maximum of {MAX_EXPORT_ENTRIES} entries")]
    TooManyEntries,

    #[error("encryption failed: {0}")]
    Encrypt(String),

    #[error("decryption failed: wrong password or corrupted data")]
    Decrypt,

    #[error("key derivation failed: {0}")]
    KeyDerivation(String),

    #[error("invalid export format: {0}")]
    InvalidFormat(String),

    #[error("import conflict for {0}")]
    ImportConflict(String),

    /// A snapshot the caller named was not found.
    #[error("snapshot not found: address={address}, extrinsic_hash={extrinsic_hash}")]
    SnapshotNotFound {
        address: String,
        extrinsic_hash: String,
    },

    /// A snapshot with this extrinsic_hash already exists at this address.
    /// `append_pending` rejects duplicates rather than recording two files
    /// for the same tx (which would leave `confirm` / `mark_failed` walking
    /// an ambiguous match set).
    #[error("snapshot already exists: address={address}, extrinsic_hash={extrinsic_hash}")]
    SnapshotAlreadyExists {
        address: String,
        extrinsic_hash: String,
    },

    /// `append_pending`'s `depends_on` no longer matches the journal's
    /// current leaf: another append advanced the head between the caller
    /// reading its baseline and this write. Re-read the head (rebuild on
    /// the fresh baseline) and retry. This is what stops two concurrent
    /// calls on the same contract from branching the journal.
    #[error("journal conflict: address={address}, depends_on={expected:?}, current leaf={found:?}")]
    JournalConflict {
        address: String,
        expected: Option<String>,
        found: Option<String>,
    },
}

/// Lifecycle state of a snapshot in the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotStatus {
    /// The transaction has been submitted but has not yet finalized. The
    /// snapshot is the SDK's best guess at the post-call state.
    /// Subsequent calls may chain off this snapshot's bytes; a later
    /// `mark_failed` will cascade-roll back this and any descendants.
    Pending,
    /// The transaction is finalized on chain AND the `Midnight` pallet
    /// reported `TxApplied` (every fallible segment applied) for the
    /// extrinsic. `PendingCall::get_receipt` reads the pallet's outcome events
    /// from the finalized block, so a tx that finalized with
    /// `PartialSuccess` or `Failure` is never promoted to `Confirmed`: the
    /// contract path cascade-drops the pending snapshot via `mark_failed`
    /// and surfaces `ContractError::TransactionFailed`. Callers that later
    /// learn out of band that a `Confirmed` snapshot should be reverted
    /// can still invoke `mark_failed` manually.
    Confirmed,
}

/// One recorded snapshot of a contract's private state.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    pub status: SnapshotStatus,
    /// Hex of the 32-byte extrinsic hash (subxt's) of the transaction that
    /// recorded the snapshot. It identifies the snapshot.
    pub extrinsic_hash: String,
    /// Hex of the 32-byte block hash. [`PrivateStateProvider::confirm`] sets
    /// it once the tx is finalized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_hash: Option<String>,
    /// [`PrivateStateProvider::confirm`] sets it once the tx is finalized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_height: Option<u64>,
    /// Extrinsic hash of the previous snapshot at this address, which the
    /// new state was built on, or `None` for the first snapshot. Rollbacks
    /// cascade along it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<String>,
    /// Opaque post-call state bytes, which the witness layer replays for the
    /// next call.
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
}

// The private state can hold secret keys, so `Debug` prints only its length.
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("status", &self.status)
            .field("extrinsic_hash", &self.extrinsic_hash)
            .field("block_hash", &self.block_hash)
            .field("block_height", &self.block_height)
            .field("depends_on", &self.depends_on)
            .field("data_len", &self.data.len())
            .finish_non_exhaustive()
    }
}

mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&BASE64.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        BASE64.decode(s).map_err(serde::de::Error::custom)
    }
}

/// How [`import_private_states`](PrivateStateProvider::import_private_states)
/// resolves an entry that already exists in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictStrategy {
    /// Keep the existing snapshot; ignore the imported one.
    Skip,
    /// Replace the existing snapshot with the imported one.
    Overwrite,
    /// Fail the whole import if any conflict is detected.
    #[default]
    Error,
}

/// Options for an encrypted export.
#[derive(Clone)]
pub struct ExportOptions {
    password: String,
    max_entries: usize,
}

impl ExportOptions {
    pub fn new(password: impl Into<String>) -> Self {
        Self {
            password: password.into(),
            max_entries: MAX_EXPORT_ENTRIES,
        }
    }

    pub fn with_max_entries(mut self, max: usize) -> Self {
        self.max_entries = max.min(MAX_EXPORT_ENTRIES);
        self
    }

    /// Errors with [`PrivateStateError::PasswordTooShort`] when the password
    /// has fewer than [`MIN_PASSWORD_LEN`] characters.
    pub(crate) fn check_password(&self) -> Result<(), PrivateStateError> {
        if self.password.chars().count() < MIN_PASSWORD_LEN {
            return Err(PrivateStateError::PasswordTooShort);
        }
        Ok(())
    }
}

/// Options for an encrypted import.
#[derive(Clone)]
pub struct ImportOptions {
    password: String,
    conflict: ConflictStrategy,
    max_entries: usize,
}

impl ImportOptions {
    pub fn new(password: impl Into<String>) -> Self {
        Self {
            password: password.into(),
            conflict: ConflictStrategy::default(),
            max_entries: MAX_EXPORT_ENTRIES,
        }
    }

    pub fn with_conflict(mut self, strategy: ConflictStrategy) -> Self {
        self.conflict = strategy;
        self
    }

    pub fn with_max_entries(mut self, max: usize) -> Self {
        self.max_entries = max.min(MAX_EXPORT_ENTRIES);
        self
    }
}

// The password opens every export, so `Debug` must not print it.
impl std::fmt::Debug for ExportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportOptions")
            .field("password", &"<redacted>")
            .field("max_entries", &self.max_entries)
            .finish()
    }
}

impl std::fmt::Debug for ImportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportOptions")
            .field("password", &"<redacted>")
            .field("conflict", &self.conflict)
            .field("max_entries", &self.max_entries)
            .finish()
    }
}

/// Outcome counts from an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub overwritten: usize,
}

impl ImportResult {
    /// Count one imported entry under `strategy` and decide whether to write
    /// it.
    ///
    /// Returns `true` when the entry is new, or when it `exists` and
    /// `strategy` is [`ConflictStrategy::Overwrite`]. Errors with
    /// [`PrivateStateError::ImportConflict`], which names the entry with
    /// `label`, when it `exists` and `strategy` is [`ConflictStrategy::Error`].
    pub(crate) fn admit(
        &mut self,
        exists: bool,
        strategy: ConflictStrategy,
        label: impl FnOnce() -> String,
    ) -> Result<bool, PrivateStateError> {
        match (exists, strategy) {
            (false, _) => {
                self.imported += 1;
                Ok(true)
            }
            (true, ConflictStrategy::Skip) => {
                self.skipped += 1;
                Ok(false)
            }
            (true, ConflictStrategy::Overwrite) => {
                self.overwritten += 1;
                Ok(true)
            }
            (true, ConflictStrategy::Error) => Err(PrivateStateError::ImportConflict(label())),
        }
    }
}

/// Encrypted, JSON-serializable envelope of a private-state export. The
/// `format` tag names the export format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedExport {
    pub format: String,
    pub salt: String,
    pub ciphertext: String,
}

/// A journaled key-value store for contract private state.
///
/// Private states form a per-address append-only journal: each circuit call
/// records a [`Snapshot`] tagged with the transaction that produced it.
/// Subsequent calls read the latest snapshot's `data` as their witness
/// baseline. The journal supports rollback (cascading through `depends_on`)
/// so a reorg or post-finalization failure can unwind dependent pending
/// snapshots.
#[async_trait]
pub trait PrivateStateProvider: Send + Sync {
    /// Append a new pending snapshot. `extrinsic_hash` is the unique tx id;
    /// `depends_on` should be the current head's extrinsic_hash (or `None`
    /// if this is the first snapshot at this address).
    async fn append_pending(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError>;

    /// Promote a pending snapshot to confirmed, recording the block it
    /// landed in. `block_height` is optional, since some subxt code paths
    /// only know the block hash and would otherwise have to pass a sentinel
    /// that's indistinguishable from a genuine genesis-block confirmation.
    ///
    /// Errors with [`PrivateStateError::SnapshotNotFound`] if no snapshot
    /// with `extrinsic_hash` exists at `address`. Re-confirming a snapshot
    /// that is already [`SnapshotStatus::Confirmed`] succeeds only when the
    /// new `(block_height, block_hash)` matches the existing record; a
    /// conflicting re-confirm errors with
    /// [`PrivateStateError::InvalidFormat`] instead of silently overwriting
    /// the durable record.
    async fn confirm(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        block_height: Option<u64>,
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError>;

    /// Mark a snapshot as failed and remove it. Cascading: any snapshots
    /// that transitively `depends_on` this one are removed too.
    ///
    /// Errors with [`PrivateStateError::SnapshotNotFound`] if no snapshot
    /// with `extrinsic_hash` exists at `address`, matching the semantics of
    /// [`Self::confirm`] so callers see a consistent error variant when
    /// addressing a missing snapshot.
    async fn mark_failed(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
    ) -> Result<(), PrivateStateError>;

    /// The most recent snapshot's `data` together with its `extrinsic_hash`,
    /// obtained from a single read of the underlying store. This is the
    /// primitive every backend must implement so the atomicity contract
    /// holds for every consumer: calling `head` and `head_extrinsic`
    /// separately could otherwise produce a torn read where the baseline
    /// data and the parent extrinsic_hash come from different journal
    /// versions.
    async fn head_with_extrinsic(
        &self,
        address: &str,
    ) -> Result<Option<(Vec<u8>, [u8; 32])>, PrivateStateError>;

    /// The most recent snapshot's `data` (the next call's witness baseline),
    /// or `None` if no snapshots are recorded. Convenience over
    /// [`Self::head_with_extrinsic`]; backends should not override.
    async fn head(&self, address: &str) -> Result<Option<Vec<u8>>, PrivateStateError> {
        Ok(self.head_with_extrinsic(address).await?.map(|(d, _)| d))
    }

    /// The most recent snapshot's `extrinsic_hash`, for use as the next
    /// call's `depends_on`. Convenience over [`Self::head_with_extrinsic`];
    /// backends should not override.
    async fn head_extrinsic(&self, address: &str) -> Result<Option<[u8; 32]>, PrivateStateError> {
        Ok(self.head_with_extrinsic(address).await?.map(|(_, e)| e))
    }

    /// All snapshots recorded for `address`, oldest first.
    async fn snapshots(&self, address: &str) -> Result<Vec<Snapshot>, PrivateStateError>;

    /// Drop every snapshot for `address`.
    async fn forget(&self, address: &str) -> Result<(), PrivateStateError>;

    /// Drop every snapshot for every address.
    async fn forget_all(&self) -> Result<(), PrivateStateError>;

    /// Export the full snapshot journal (every address, every snapshot) as
    /// a password-encrypted envelope.
    async fn export_private_states(
        &self,
        opts: &ExportOptions,
    ) -> Result<EncryptedExport, PrivateStateError>;

    /// Restore a snapshot journal from an envelope produced by
    /// [`Self::export_private_states`].
    async fn import_private_states(
        &self,
        data: &EncryptedExport,
        opts: &ImportOptions,
    ) -> Result<ImportResult, PrivateStateError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `{:?}` of the options reaches logs and panic messages. A derived
    /// `Debug` prints the password.
    #[test]
    fn the_debug_of_the_options_hides_the_password() {
        const PASSWORD: &str = "correct-horse-battery-staple";
        let export = format!("{:?}", ExportOptions::new(PASSWORD));
        let import = format!("{:?}", ImportOptions::new(PASSWORD));
        for debug in [export, import] {
            assert!(!debug.contains(PASSWORD), "{debug}");
        }
    }

    /// `snapshots` returns every private state of a journal, and a `{:?}` of
    /// it reaches logs and panic messages.
    #[test]
    fn the_debug_of_a_snapshot_hides_the_private_state() {
        let data = vec![0xde, 0xad, 0xbe, 0xef];
        let snapshot = Snapshot {
            status: SnapshotStatus::Pending,
            extrinsic_hash: "01".repeat(32),
            block_hash: None,
            block_height: None,
            depends_on: None,
            data: data.clone(),
        };
        let debug = format!("{snapshot:?}");
        assert!(!debug.contains(&format!("{data:?}")), "{debug}");
    }
}
