//! Per-contract private state storage.
//!
//! Some Compact contracts use stateful witnesses: the value a witness feeds
//! the circuit depends on data kept off-chain between calls. This crate
//! provides a durable journal of private-state snapshots per contract, one
//! snapshot per submitted transaction.
//!
//! The transaction that produced a [`Snapshot`] identifies it. The snapshot is
//! pending until the chain finalizes and applies that transaction, and then it
//! is confirmed in the block that holds the transaction. The journal keeps the
//! last confirmed snapshot and every snapshot that still depends on a verdict.
//!
//! See `docs/private-state.md` for the call flow and recovery semantics.

mod crypto;
mod fs;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use fs::FsPrivateStateProvider;

/// Minimum length of an export password, in characters.
const MIN_PASSWORD_LEN: usize = 16;

const FORMAT_STATES: &str = "midnight-rs-private-state-journal-export-v2";

/// Errors surfaced by a [`PrivateStateProvider`].
#[derive(Debug, thiserror::Error)]
pub enum PrivateStateError {
    #[error("storage I/O error: {0}")]
    Io(String),

    #[error("serialization error: {0}")]
    Serialize(String),

    #[error("export password must be at least {MIN_PASSWORD_LEN} characters")]
    PasswordTooShort,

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

    /// The journal of this contract already holds a snapshot of this
    /// transaction.
    #[error("snapshot already exists: address={address}, extrinsic_hash={extrinsic_hash}")]
    SnapshotAlreadyExists {
        address: String,
        extrinsic_hash: String,
    },

    /// The snapshot is confirmed in `block_hash`. A finalized block does not
    /// change, so the store refuses a `mark_failed` of the snapshot and a
    /// `confirm` in another block.
    #[error(
        "snapshot is already confirmed: address={address}, extrinsic_hash={extrinsic_hash}, \
         block_hash={block_hash}"
    )]
    SnapshotConfirmed {
        address: String,
        extrinsic_hash: String,
        block_hash: String,
    },

    /// `append_pending`'s `depends_on` is not the journal's current head:
    /// another append advanced the head between the caller reading its
    /// baseline and this write. Re-read the head (rebuild on the fresh
    /// baseline) and retry. This is what stops two concurrent calls on the
    /// same contract from losing a state.
    #[error("journal conflict: address={address}, depends_on={expected:?}, current head={found:?}")]
    JournalConflict {
        address: String,
        expected: Option<String>,
        found: Option<String>,
    },
}

/// One recorded snapshot of a contract's private state.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Snapshot {
    /// The extrinsic hash (subxt's) of the transaction that recorded the
    /// snapshot. It identifies the snapshot.
    #[serde(with = "hex::serde")]
    pub extrinsic_hash: [u8; 32],
    /// The hash of the finalized block in which the chain applied the
    /// transaction. `None` while the snapshot is pending.
    ///
    /// A pending snapshot is the SDK's best guess at the state after the call.
    /// The next call can build on it, and a `mark_failed` of it then also
    /// drops the snapshot of that call.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_hash"
    )]
    pub block_hash: Option<[u8; 32]>,
    /// Opaque post-call state bytes, which the witness layer replays for the
    /// next call.
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
}

// The private state can hold secret keys, so `Debug` prints only its length.
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("extrinsic_hash", &hex::encode(self.extrinsic_hash))
            .field("block_hash", &self.block_hash.map(hex::encode))
            .field("data_len", &self.data.len())
            .finish_non_exhaustive()
    }
}

mod optional_hash {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Hash(#[serde(with = "hex::serde")] [u8; 32]);

    pub fn serialize<S: Serializer>(hash: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        hash.map(Hash).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
        Ok(Option::<Hash>::deserialize(d)?.map(|hash| hash.0))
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

/// How [`FsPrivateStateProvider::import_private_states`] resolves a contract
/// that already has a journal in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictStrategy {
    /// Keep the existing journal; ignore the imported one.
    Skip,
    /// Replace the existing journal with the imported one.
    Overwrite,
    /// Fail the whole import if any conflict is detected.
    #[default]
    Error,
}

/// Options for an encrypted export.
#[derive(Clone)]
pub struct ExportOptions {
    password: String,
}

impl ExportOptions {
    pub fn new(password: impl Into<String>) -> Self {
        Self {
            password: password.into(),
        }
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
}

impl ImportOptions {
    pub fn new(password: impl Into<String>) -> Self {
        Self {
            password: password.into(),
            conflict: ConflictStrategy::default(),
        }
    }

    pub fn with_conflict(mut self, strategy: ConflictStrategy) -> Self {
        self.conflict = strategy;
        self
    }
}

// The password opens every export, so `Debug` must not print it.
impl std::fmt::Debug for ExportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportOptions")
            .field("password", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Debug for ImportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportOptions")
            .field("password", &"<redacted>")
            .field("conflict", &self.conflict)
            .finish()
    }
}

/// The number of contracts for each outcome of an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub overwritten: usize,
}

impl ImportResult {
    /// Count the contract at `address` under `strategy` and decide whether to
    /// write its imported journal.
    ///
    /// Returns `true` when the contract is new, or when it `exists` and
    /// `strategy` is [`ConflictStrategy::Overwrite`]. Errors with
    /// [`PrivateStateError::ImportConflict`] when it `exists` and `strategy`
    /// is [`ConflictStrategy::Error`].
    pub(crate) fn admit(
        &mut self,
        exists: bool,
        strategy: ConflictStrategy,
        address: &str,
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
            (true, ConflictStrategy::Error) => {
                Err(PrivateStateError::ImportConflict(address.to_owned()))
            }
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
/// Each circuit call that changes the private state appends a [`Snapshot`]
/// tagged with its transaction. The next call reads the data of the last
/// snapshot, the journal head, as its witness baseline. So each snapshot
/// builds on the one before it.
///
/// The journal keeps only what a verdict can still change: the last confirmed
/// snapshot, and every snapshot from the first pending one on.
#[async_trait]
pub trait PrivateStateProvider: Send + Sync {
    /// Append a new pending snapshot. `extrinsic_hash` is the unique tx id;
    /// `depends_on` should be the current head's extrinsic_hash (or `None`
    /// if this is the first snapshot at this address).
    ///
    /// # Errors
    ///
    /// The journal holds no snapshot of the transaction after an error.
    ///
    /// - [`PrivateStateError::SnapshotAlreadyExists`] when the journal holds a
    ///   snapshot with `extrinsic_hash`.
    /// - [`PrivateStateError::JournalConflict`] when `depends_on` is not the
    ///   current head.
    async fn append_pending(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError>;

    /// Promote a pending snapshot to confirmed in the finalized block
    /// `block_hash`, and drop the confirmed snapshot that it replaces.
    ///
    /// An older snapshot that is still pending stays, with every snapshot
    /// after it. A second confirm in the same block does nothing.
    ///
    /// # Errors
    ///
    /// - [`PrivateStateError::SnapshotNotFound`] when the journal holds no
    ///   snapshot with `extrinsic_hash`.
    /// - [`PrivateStateError::SnapshotConfirmed`] when the snapshot is
    ///   confirmed in another block.
    async fn confirm(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError>;

    /// Drop a pending snapshot whose transaction the chain did not apply, and
    /// every snapshot after it, a confirmed one too.
    ///
    /// # Errors
    ///
    /// - [`PrivateStateError::SnapshotNotFound`] when the journal holds no
    ///   snapshot with `extrinsic_hash`.
    /// - [`PrivateStateError::SnapshotConfirmed`] when the snapshot is
    ///   confirmed. The journal holds no older state to return to.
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

    /// The snapshots that the journal of `address` holds, oldest first.
    async fn snapshots(&self, address: &str) -> Result<Vec<Snapshot>, PrivateStateError>;

    /// Drop the journal of `address`.
    async fn forget(&self, address: &str) -> Result<(), PrivateStateError>;

    /// Drop the journal of every address.
    async fn forget_all(&self) -> Result<(), PrivateStateError>;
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
            extrinsic_hash: [1; 32],
            block_hash: None,
            data: data.clone(),
        };
        let debug = format!("{snapshot:?}");
        assert!(!debug.contains(&format!("{data:?}")), "{debug}");
    }
}
