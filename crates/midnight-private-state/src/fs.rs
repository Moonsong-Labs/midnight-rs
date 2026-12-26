//! Filesystem-backed [`PrivateStateProvider`].
//!
//! Layout (one store root per wallet, one file per contract address):
//!
//! ```text
//! <base>/
//!   <sha256(wallet_address)>/         # the store root of one wallet
//!     journal.lock                    # locked around each journal change
//!     states/
//!       <sha256(address)>.json        # the journal of one contract
//!         { address, snapshots: [{ extrinsicHash, blockHash?, data: base64 }] }
//! ```
//!
//! On Unix, the store creates its directories 0700 and its files 0600.
//!
//! Each change writes the whole journal to a `.tmp` sibling, which is synced
//! to disk and `rename`d into place, and on Unix the directory is synced after
//! the rename. So a reader sees the journal before the change or after it, and
//! a crash or a power loss never leaves a half-written file. The wallet uses
//! the same discipline.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use crate::{
    EncryptedExport, ExportOptions, FORMAT_STATES, ImportOptions, ImportResult, PrivateStateError,
    PrivateStateProvider, Snapshot, crypto,
};

const STATES_SUBDIR: &str = "states";
const JOURNAL_LOCK: &str = "journal.lock";

/// The journal of one contract. An export holds one per contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    address: String,
    /// Oldest first. Each snapshot builds on the one before it.
    snapshots: Vec<Snapshot>,
}

impl Journal {
    fn position(&self, extrinsic_hash: [u8; 32]) -> Result<usize, PrivateStateError> {
        self.snapshots
            .iter()
            .position(|s| s.extrinsic_hash == extrinsic_hash)
            .ok_or_else(|| PrivateStateError::SnapshotNotFound {
                address: self.address.clone(),
                extrinsic_hash: hex::encode(extrinsic_hash),
            })
    }

    fn append_pending(
        &mut self,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError> {
        if self.position(extrinsic_hash).is_ok() {
            return Err(PrivateStateError::SnapshotAlreadyExists {
                address: self.address.clone(),
                extrinsic_hash: hex::encode(extrinsic_hash),
            });
        }
        let head = self.snapshots.last().map(|s| s.extrinsic_hash);
        if head != depends_on {
            return Err(PrivateStateError::JournalConflict {
                address: self.address.clone(),
                expected: depends_on.map(hex::encode),
                found: head.map(hex::encode),
            });
        }
        self.snapshots.push(Snapshot {
            extrinsic_hash,
            block_hash: None,
            data: state.to_vec(),
        });
        Ok(())
    }

    fn confirm(
        &mut self,
        extrinsic_hash: [u8; 32],
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError> {
        let position = self.position(extrinsic_hash)?;
        let snapshot = &mut self.snapshots[position];
        if snapshot.block_hash.is_some_and(|known| known != block_hash) {
            return Err(self.confirmed_error(position));
        }
        snapshot.block_hash = Some(block_hash);
        // Keep a confirmed snapshot after a pending one: a `mark_failed` of
        // the pending one drops both.
        let settled = self
            .snapshots
            .iter()
            .take_while(|s| s.block_hash.is_some())
            .count();
        self.snapshots.drain(..settled.saturating_sub(1));
        Ok(())
    }

    fn mark_failed(&mut self, extrinsic_hash: [u8; 32]) -> Result<(), PrivateStateError> {
        let position = self.position(extrinsic_hash)?;
        if self.snapshots[position].block_hash.is_some() {
            return Err(self.confirmed_error(position));
        }
        self.snapshots.truncate(position);
        Ok(())
    }

    fn confirmed_error(&self, position: usize) -> PrivateStateError {
        let snapshot = &self.snapshots[position];
        PrivateStateError::SnapshotConfirmed {
            address: self.address.clone(),
            extrinsic_hash: hex::encode(snapshot.extrinsic_hash),
            block_hash: snapshot.block_hash.map(hex::encode).unwrap_or_default(),
        }
    }
}

/// Filesystem [`PrivateStateProvider`] for one wallet.
///
/// State lives under `<root>/states/` (one file per contract address),
/// plaintext at rest and owner-only on Unix.
/// [`Self::for_wallet`] puts the root at `<base>/<sha256(wallet_address)>`, and
/// [`Self::with_default_dir`] uses `~/.midnight/private-state/` as the base.
///
/// `forget_all` and `export_private_states` act on this one wallet's store.
/// They do not touch the store of another wallet under the same base.
///
/// Every change to a journal, `forget` and `forget_all` included, holds an
/// exclusive lock on `<root>/journal.lock`. So stores on one root, in one
/// process or in several, never lose a change of each other. A call that waits
/// for the lock of another store blocks its thread. A call that takes the lock
/// creates the root and the lock file when they do not exist. A read takes no
/// lock.
///
/// Clones of one store share a mutex, which each change takes before the
/// file lock. So a call that waits for a change of a clone does not block
/// its thread. Where the platform or the filesystem has no file lock, the
/// store makes the change without it. Then only clones of one store wait for
/// each other.
#[derive(Debug, Clone)]
pub struct FsPrivateStateProvider {
    root: PathBuf,
    /// The mutex that clones share; see the type docs.
    change_lock: Arc<tokio::sync::Mutex<()>>,
}

/// `~/.midnight/private-state/`, the base that holds one store per wallet.
fn default_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".midnight").join("private-state"))
}

/// The on-disk name of `s`: the hex of its sha256.
fn hashed_name(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

impl FsPrivateStateProvider {
    /// A store rooted at `root`.
    ///
    /// The root belongs to one wallet. Every caller that opens it reads every
    /// journal under it. Use [`Self::for_wallet`] to give each wallet its own
    /// root under one base.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            change_lock: Arc::default(),
        }
    }

    /// A store for one wallet under `base`. Two wallets never share a journal.
    ///
    /// The root is `<base>/<sha256(wallet_address)>`. Give the wallet's
    /// unshielded address: its bech32 prefix names the network, so each
    /// network also gets its own store.
    pub fn for_wallet(base: impl AsRef<Path>, wallet_address: &str) -> Self {
        Self::new(base.as_ref().join(hashed_name(wallet_address)))
    }

    /// [`Self::for_wallet`] under `~/.midnight/private-state/`. `None` when no
    /// home directory is known.
    pub fn with_default_dir(wallet_address: &str) -> Option<Self> {
        default_dir().map(|base| Self::for_wallet(base, wallet_address))
    }

    /// Runs `f` under the mutex that clones share, then under the exclusive
    /// lock on `<root>/journal.lock` (see the type docs). `f` is synchronous
    /// because the file lock blocks the thread. If a holder awaited, a waiter
    /// could block the one worker thread that the holder needs.
    ///
    /// Runs `f` with no file lock when the platform or the filesystem has
    /// none (`ErrorKind::Unsupported`).
    async fn with_journal_lock<T>(
        &self,
        f: impl FnOnce() -> Result<T, PrivateStateError>,
    ) -> Result<T, PrivateStateError> {
        let _guard = self.change_lock.lock().await;
        create_private_dir(&self.root)?;
        let path = self.root.join(JOURNAL_LOCK);
        let lock_error = |e| PrivateStateError::Io(format!("lock {}: {e}", path.display()));
        let lock_file = open_lock_file(&path).map_err(lock_error)?;
        if let Err(e) = lock_file.lock()
            && e.kind() != std::io::ErrorKind::Unsupported
        {
            return Err(lock_error(e));
        }
        f()
    }

    fn states_dir(&self) -> PathBuf {
        self.root.join(STATES_SUBDIR)
    }

    fn journal_path(&self, address: &str) -> PathBuf {
        self.states_dir()
            .join(format!("{}.json", hashed_name(address)))
    }

    /// The journal of the contract at `address`, empty when the store holds
    /// none.
    fn load(&self, address: &str) -> Result<Journal, PrivateStateError> {
        let journal = read_journal(&self.journal_path(address))?;
        Ok(journal.unwrap_or_else(|| Journal {
            address: address.to_owned(),
            snapshots: Vec::new(),
        }))
    }

    /// Replaces the file of `journal`, or removes it for an empty journal.
    fn save(&self, journal: &Journal) -> Result<(), PrivateStateError> {
        let path = self.journal_path(&journal.address);
        if journal.snapshots.is_empty() {
            return remove_file(&path);
        }
        create_private_dir(&self.states_dir())?;
        let json = serde_json::to_vec_pretty(journal)
            .map_err(|e| PrivateStateError::Serialize(e.to_string()))?;
        write_atomic(&path, &json)
    }

    /// Export the journal of every contract in this store as a
    /// password-encrypted envelope.
    ///
    /// # Errors
    ///
    /// - [`PrivateStateError::PasswordTooShort`] when the password is too
    ///   short.
    /// - Another [`PrivateStateError`] when the store cannot read a journal.
    pub async fn export_private_states(
        &self,
        opts: &ExportOptions,
    ) -> Result<EncryptedExport, PrivateStateError> {
        opts.check_password()?;
        let mut journals = Vec::new();
        for path in list_dir(&self.states_dir())? {
            if path.extension().is_some_and(|e| e == "json") {
                journals.extend(read_journal(&path)?);
            }
        }
        let export = crypto::seal(FORMAT_STATES, opts, &journals)?;
        debug!(count = journals.len(), "exported journals");
        Ok(export)
    }

    /// Restore the journals of an envelope that
    /// [`Self::export_private_states`] made. The [`ConflictStrategy`] of
    /// `opts` decides for each contract that this store already holds a
    /// journal for.
    ///
    /// # Errors
    ///
    /// - [`PrivateStateError::Decrypt`] for a wrong password or a changed
    ///   envelope.
    /// - [`PrivateStateError::InvalidFormat`] for an envelope of another
    ///   format.
    /// - [`PrivateStateError::ImportConflict`] under
    ///   [`ConflictStrategy::Error`]. The import then writes nothing.
    /// - Another [`PrivateStateError`] when the store fails. A failed write
    ///   keeps the journals that the import already wrote.
    ///
    /// [`ConflictStrategy`]: crate::ConflictStrategy
    /// [`ConflictStrategy::Error`]: crate::ConflictStrategy::Error
    pub async fn import_private_states(
        &self,
        data: &EncryptedExport,
        opts: &ImportOptions,
    ) -> Result<ImportResult, PrivateStateError> {
        let journals: Vec<Journal> = crypto::open(FORMAT_STATES, data, opts)?;
        self.with_journal_lock(|| {
            let mut result = ImportResult::default();
            let mut admitted = Vec::new();
            for journal in journals {
                let exists = !self.load(&journal.address)?.snapshots.is_empty();
                if result.admit(exists, opts.conflict, &journal.address)? {
                    admitted.push(journal);
                }
            }
            for journal in &admitted {
                self.save(journal)?;
            }
            Ok(result)
        })
        .await
    }
}

#[async_trait]
impl PrivateStateProvider for FsPrivateStateProvider {
    async fn append_pending(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        depends_on: Option<[u8; 32]>,
        state: &[u8],
    ) -> Result<(), PrivateStateError> {
        self.with_journal_lock(|| {
            let before = self.load(address)?;
            let mut journal = before.clone();
            journal.append_pending(extrinsic_hash, depends_on, state)?;
            if let Err(err) = self.save(&journal) {
                // An error tells the caller that no snapshot exists, but a
                // failed directory sync comes after the rename.
                if let Err(restore) = self.save(&before) {
                    warn!(
                        address,
                        error = %restore,
                        "the journal can hold the snapshot of a failed append; \
                         check its head before the next call"
                    );
                }
                return Err(err);
            }
            debug!(
                address,
                extrinsic_hash = %hex::encode(extrinsic_hash),
                "appended pending snapshot"
            );
            Ok(())
        })
        .await
    }

    async fn confirm(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
        block_hash: [u8; 32],
    ) -> Result<(), PrivateStateError> {
        self.with_journal_lock(|| {
            let mut journal = self.load(address)?;
            journal.confirm(extrinsic_hash, block_hash)?;
            self.save(&journal)
        })
        .await?;
        debug!(address, extrinsic_hash = %hex::encode(extrinsic_hash), "confirmed snapshot");
        Ok(())
    }

    async fn mark_failed(
        &self,
        address: &str,
        extrinsic_hash: [u8; 32],
    ) -> Result<(), PrivateStateError> {
        self.with_journal_lock(|| {
            let mut journal = self.load(address)?;
            journal.mark_failed(extrinsic_hash)?;
            self.save(&journal)
        })
        .await?;
        debug!(address, extrinsic_hash = %hex::encode(extrinsic_hash), "marked snapshot failed");
        Ok(())
    }

    async fn head_with_extrinsic(
        &self,
        address: &str,
    ) -> Result<Option<(Vec<u8>, [u8; 32])>, PrivateStateError> {
        let head = self.load(address)?.snapshots.pop();
        Ok(head.map(|s| (s.data, s.extrinsic_hash)))
    }

    async fn snapshots(&self, address: &str) -> Result<Vec<Snapshot>, PrivateStateError> {
        Ok(self.load(address)?.snapshots)
    }

    async fn forget(&self, address: &str) -> Result<(), PrivateStateError> {
        self.with_journal_lock(|| remove_file(&self.journal_path(address)))
            .await
    }

    async fn forget_all(&self) -> Result<(), PrivateStateError> {
        let dir = self.states_dir();
        self.with_journal_lock(|| not_found_as_none(fs::remove_dir_all(&dir), "clear", &dir))
            .await?;
        Ok(())
    }
}

/// The journal in the file at `path`, or `None` when no file exists.
fn read_journal(path: &Path) -> Result<Option<Journal>, PrivateStateError> {
    not_found_as_none(fs::read(path), "read", path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|e| PrivateStateError::Serialize(format!("{}: {e}", path.display())))
        })
        .transpose()
}

/// The paths of the entries in `dir`, or none when `dir` does not exist. Any
/// other failure surfaces, so a store that cannot be listed never exports as
/// an empty backup.
fn list_dir(dir: &Path) -> Result<Vec<PathBuf>, PrivateStateError> {
    let io_err =
        |e: std::io::Error| PrivateStateError::Io(format!("read dir {}: {e}", dir.display()));
    let Some(entries) = not_found_as_none(fs::read_dir(dir), "read dir", dir)? else {
        return Ok(Vec::new());
    };
    entries
        .map(|entry| entry.map(|e| e.path()).map_err(io_err))
        .collect()
}

/// Opens the lock file at `path`, created with mode 0600 on Unix.
///
/// The store never removes or replaces this file: a waiter on the old file
/// and a holder of the new one would both run.
fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // `create_new` never creates a file through a link that another user put
    // at `path`. Reopen for writing: on an NFS mount, Linux emulates flock
    // with fcntl locks, and an exclusive fcntl lock needs a write handle.
    match options.open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().write(true).open(path)
        }
        created => created,
    }
}

fn create_private_dir(dir: &Path) -> Result<(), PrivateStateError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|e| PrivateStateError::Io(format!("create dir {}: {e}", dir.display())))
}

/// Write `contents` to a `.tmp` sibling of `path`, rename it into place and
/// sync the directory (see the module docs).
fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), PrivateStateError> {
    let tmp = path.with_extension("tmp");
    create_owner_only_file(&tmp, contents)
        .map_err(|e| PrivateStateError::Io(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, path)
        .map_err(|e| PrivateStateError::Io(format!("rename into {}: {e}", path.display())))?;
    sync_parent(path)
}

/// Removes the file at `path`, when it exists, and syncs its directory.
fn remove_file(path: &Path) -> Result<(), PrivateStateError> {
    match not_found_as_none(fs::remove_file(path), "remove", path)? {
        Some(()) => sync_parent(path),
        None => Ok(()),
    }
}

/// Writes `contents` to a new file at `path` and syncs it to disk. On Unix, the
/// file gets mode 0600.
///
/// The call removes an existing file at `path`, and the create fails if one
/// appears again. So the contents never go into a file or a symbolic link that
/// another user put there.
fn create_owner_only_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Syncs the directory of `path` to disk, so a rename or a removal of `path`
/// persists after a power loss. Other platforms skip it, because
/// `File::open` fails on a directory on Windows.
fn sync_parent(path: &Path) -> Result<(), PrivateStateError> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| PrivateStateError::Io(format!("sync {}: {e}", dir.display())))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// `None` when `result` failed with `NotFound`. Any other error becomes
/// [`PrivateStateError::Io`] that names `op` and `path`.
fn not_found_as_none<T>(
    result: std::io::Result<T>,
    op: &str,
    path: &Path,
) -> Result<Option<T>, PrivateStateError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PrivateStateError::Io(format!(
            "{op} {}: {e}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConflictStrategy;

    const PW: &str = "a-sufficiently-long-password";
    const ADDRESS: &str = "0200aa";

    fn provider() -> (tempfile::TempDir, FsPrivateStateProvider) {
        let dir = tempfile::TempDir::new().unwrap();
        let p = FsPrivateStateProvider::new(dir.path());
        (dir, p)
    }

    fn ext(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    /// A store whose journal at [`ADDRESS`] holds the pending snapshots `1`
    /// to `count`.
    async fn store_with_pending(count: u8) -> (tempfile::TempDir, FsPrivateStateProvider) {
        let (dir, p) = provider();
        for seed in 1..=count {
            let parent = (seed > 1).then(|| ext(seed - 1));
            p.append_pending(ADDRESS, ext(seed), parent, &[seed])
                .await
                .unwrap();
        }
        (dir, p)
    }

    async fn hashes(p: &FsPrivateStateProvider) -> Vec<[u8; 32]> {
        let snapshots = p.snapshots(ADDRESS).await.unwrap();
        snapshots.into_iter().map(|s| s.extrinsic_hash).collect()
    }

    #[tokio::test]
    async fn mark_failed_drops_every_later_snapshot() {
        let (_dir, p) = store_with_pending(3).await;
        p.mark_failed(ADDRESS, ext(2)).await.unwrap();
        assert_eq!(hashes(&p).await, [ext(1)]);
    }

    /// The verdicts of two calls can come in the other order. A confirm that
    /// drops every older snapshot also drops the pending one of the first
    /// call, whose verdict then finds nothing to settle.
    #[tokio::test]
    async fn a_confirm_keeps_an_older_snapshot_that_is_still_pending() {
        let (_dir, p) = store_with_pending(3).await;

        p.confirm(ADDRESS, ext(2), ext(9)).await.unwrap();
        assert_eq!(hashes(&p).await, [ext(1), ext(2), ext(3)]);

        p.confirm(ADDRESS, ext(1), ext(9)).await.unwrap();
        assert_eq!(hashes(&p).await, [ext(2), ext(3)]);
    }

    /// The store keeps no state from before a confirmed snapshot, so a drop
    /// of one makes the next call start from the default state.
    #[tokio::test]
    async fn mark_failed_refuses_a_confirmed_snapshot() {
        let (_dir, p) = store_with_pending(1).await;
        p.confirm(ADDRESS, ext(1), ext(9)).await.unwrap();

        let err = p.mark_failed(ADDRESS, ext(1)).await.unwrap_err();
        assert!(
            matches!(err, PrivateStateError::SnapshotConfirmed { .. }),
            "got {err:?}"
        );
        assert_eq!(hashes(&p).await, [ext(1)]);
    }

    #[tokio::test]
    async fn confirm_is_idempotent_but_refuses_another_block() {
        let (_dir, p) = store_with_pending(1).await;
        p.confirm(ADDRESS, ext(1), [0xbb; 32]).await.unwrap();
        p.confirm(ADDRESS, ext(1), [0xbb; 32]).await.unwrap();

        let err = p.confirm(ADDRESS, ext(1), [0xcc; 32]).await.unwrap_err();
        assert!(
            matches!(err, PrivateStateError::SnapshotConfirmed { ref block_hash, .. }
                if *block_hash == "bb".repeat(32)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn mark_failed_errors_on_unknown_hash() {
        // Matches `confirm`'s SnapshotNotFound semantics so a typo doesn't
        // silently no-op.
        let (_dir, p) = store_with_pending(1).await;
        let err = p.mark_failed(ADDRESS, ext(42)).await.unwrap_err();
        assert!(
            matches!(err, PrivateStateError::SnapshotNotFound { .. }),
            "expected SnapshotNotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn append_pending_rejects_duplicate_extrinsic_hash() {
        // The second append names the head as its parent, as a retry after a
        // read of the journal does, so only the check of the hash refuses it.
        let (_dir, p) = store_with_pending(1).await;
        let err = p
            .append_pending(ADDRESS, ext(1), Some(ext(1)), b"retry")
            .await
            .unwrap_err();
        assert!(
            matches!(err, PrivateStateError::SnapshotAlreadyExists { .. }),
            "expected SnapshotAlreadyExists, got {err:?}"
        );
        assert_eq!(hashes(&p).await, [ext(1)]);
    }

    /// The caller of a failed append submits nothing. A snapshot that stays
    /// is the head of a transaction that never existed, and the next call
    /// builds on it. A directory that the store cannot read makes the sync
    /// after the rename fail.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_append_that_fails_after_the_rename_leaves_no_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, p) = store_with_pending(1).await;
        let states = p.states_dir();
        let set_mode =
            |mode| fs::set_permissions(&states, fs::Permissions::from_mode(mode)).unwrap();

        set_mode(0o300);
        let result = p.append_pending(ADDRESS, ext(2), Some(ext(1)), b"s2").await;
        set_mode(0o700);

        assert!(
            matches!(result, Err(PrivateStateError::Io(ref m)) if m.starts_with("sync")),
            "got {result:?}"
        );
        assert_eq!(hashes(&p).await, [ext(1)]);
    }

    #[tokio::test]
    async fn concurrent_appends_keep_one_head() {
        // Two stores on one root, as in two processes, race to extend the
        // same baseline. Exactly one wins and the other gets JournalConflict,
        // so no append is lost.
        //
        // One race can miss the overlap, so the test runs many rounds.
        for round in 0..50 {
            let (dir, p) = store_with_pending(1).await;
            // A std barrier releases both threads together. A tokio barrier
            // queues the woken task behind the other append on one worker.
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let append = |hash: u8| {
                let p = FsPrivateStateProvider::new(dir.path());
                let barrier = barrier.clone();
                let rt = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    rt.block_on(p.append_pending(ADDRESS, ext(hash), Some(ext(1)), &[hash]))
                })
            };
            let (a, b) = (append(2), append(3));
            let (ra, rb) = (a.await.unwrap(), b.await.unwrap());
            let winner = match (&ra, &rb) {
                (Ok(()), Err(PrivateStateError::JournalConflict { .. })) => ext(2),
                (Err(PrivateStateError::JournalConflict { .. }), Ok(())) => ext(3),
                _ => panic!("round {round}: expected one winner and one conflict: {ra:?} / {rb:?}"),
            };
            assert_eq!(hashes(&p).await, [ext(1), winner], "round {round}");
        }
    }

    /// A `forget` between the read and the write of another store's append is
    /// lost: the append writes the forgotten journal again.
    #[tokio::test]
    async fn forget_and_forget_all_wait_for_the_journal_lock() {
        let (dir, p) = store_with_pending(1).await;
        let held = open_lock_file(&dir.path().join(JOURNAL_LOCK)).unwrap();
        held.lock().unwrap();

        let rt = tokio::runtime::Handle::current();
        let forget = {
            let (p, rt) = (p.clone(), rt.clone());
            std::thread::spawn(move || rt.block_on(p.forget(ADDRESS)))
        };
        let forget_all = {
            let p = FsPrivateStateProvider::new(dir.path());
            std::thread::spawn(move || rt.block_on(p.forget_all()))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            p.head(ADDRESS).await.unwrap().is_some(),
            "a forget ran while another store held the lock"
        );

        drop(held);
        forget.join().unwrap().unwrap();
        forget_all.join().unwrap().unwrap();
        assert!(p.head(ADDRESS).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn forget_drops_the_journal_of_one_address() {
        let (_dir, p) = store_with_pending(1).await;
        p.append_pending("0200bb", ext(2), None, b"other")
            .await
            .unwrap();
        p.forget(ADDRESS).await.unwrap();
        assert!(p.head(ADDRESS).await.unwrap().is_none());
        assert_eq!(p.head("0200bb").await.unwrap(), Some(b"other".to_vec()));
    }

    #[tokio::test]
    async fn an_import_restores_the_exported_journal() {
        let (_src_dir, src) = store_with_pending(2).await;
        src.confirm(ADDRESS, ext(1), [0xee; 32]).await.unwrap();
        let export = src
            .export_private_states(&ExportOptions::new(PW))
            .await
            .unwrap();

        let (_dst_dir, dst) = provider();
        let result = dst
            .import_private_states(&export, &ImportOptions::new(PW))
            .await
            .unwrap();

        assert_eq!(result.imported, 1);
        let restored = dst.snapshots(ADDRESS).await.unwrap();
        assert_eq!(restored, src.snapshots(ADDRESS).await.unwrap());
        assert_eq!(restored[0].block_hash, Some([0xee; 32]));
    }

    /// The contract that conflicts comes second, so an import that writes
    /// before it meets the conflict leaves the first one behind.
    #[tokio::test]
    async fn an_import_conflict_writes_nothing() {
        let journal = |address: &str| {
            let mut journal = Journal {
                address: address.to_owned(),
                snapshots: Vec::new(),
            };
            journal.append_pending(ext(2), None, b"new").unwrap();
            journal
        };
        let journals = [journal("0200bb"), journal(ADDRESS)];
        let export = crypto::seal(FORMAT_STATES, &ExportOptions::new(PW), &journals).unwrap();
        let (_dir, dst) = store_with_pending(1).await;

        let opts = ImportOptions::new(PW);
        let err = dst.import_private_states(&export, &opts).await.unwrap_err();
        assert!(
            matches!(err, PrivateStateError::ImportConflict(ref a) if a == ADDRESS),
            "got {err:?}"
        );
        assert!(dst.head("0200bb").await.unwrap().is_none());
        assert_eq!(hashes(&dst).await, [ext(1)]);

        let opts = opts.with_conflict(ConflictStrategy::Overwrite);
        let result = dst.import_private_states(&export, &opts).await.unwrap();
        assert_eq!((result.imported, result.overwritten), (1, 1));
        assert_eq!(hashes(&dst).await, [ext(2)]);
    }

    /// One seed's private state can hold its secrets, so a second wallet on
    /// the same machine must start from an empty journal.
    #[tokio::test]
    async fn for_wallet_isolates_wallets_and_survives_a_restart() {
        let base = tempfile::TempDir::new().unwrap();
        let a = FsPrivateStateProvider::for_wallet(base.path(), "wallet-a");
        a.append_pending(ADDRESS, ext(1), None, b"a-secret")
            .await
            .unwrap();
        a.confirm(ADDRESS, ext(1), ext(9)).await.unwrap();

        let b = FsPrivateStateProvider::for_wallet(base.path(), "wallet-b");
        assert_eq!(b.head(ADDRESS).await.unwrap(), None);

        let a2 = FsPrivateStateProvider::for_wallet(base.path(), "wallet-a");
        assert_eq!(a2.head(ADDRESS).await.unwrap(), Some(b"a-secret".to_vec()));
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The journals are plaintext. Written at the process umask, they are
    /// readable by every local user.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_store_is_owner_only() {
        let base = tempfile::TempDir::new().unwrap();
        let p = FsPrivateStateProvider::for_wallet(base.path(), "wallet-a");
        p.append_pending(ADDRESS, ext(1), None, b"s1")
            .await
            .unwrap();

        for (path, mode) in [
            (p.root.clone(), 0o700),
            (p.root.join(JOURNAL_LOCK), 0o600),
            (p.states_dir(), 0o700),
            (p.journal_path(ADDRESS), 0o600),
        ] {
            let actual = mode_of(&path);
            assert_eq!(
                actual,
                mode,
                "{} reads {actual:o}, expected {mode:o}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_does_not_follow_a_planted_link() {
        let base = tempfile::TempDir::new().unwrap();
        let p = FsPrivateStateProvider::for_wallet(base.path(), "wallet-a");
        fs::create_dir_all(p.states_dir()).unwrap();
        let target = base.path().join("target");
        fs::write(&target, b"keep").unwrap();
        let tmp = p.journal_path(ADDRESS).with_extension("tmp");
        std::os::unix::fs::symlink(&target, tmp).unwrap();

        p.append_pending(ADDRESS, ext(1), None, b"s1")
            .await
            .unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }
}
