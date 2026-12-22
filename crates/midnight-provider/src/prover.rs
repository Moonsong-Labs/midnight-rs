//! [`Prover`]: where a [`MidnightProvider`](crate::MidnightProvider) proves.

use std::sync::Arc;

use midnight_helpers::{DefaultDB, ProofProvider};
use tracing::warn;

use crate::local_prover::LocalProver;
use crate::provider::clear_text_remote_host;
use crate::remote_prover::RemoteProofServer;

/// Where proofs are made.
///
/// Set it with [`MidnightProvider::with_prover`](crate::MidnightProvider::with_prover).
/// The provider proves every transaction with it: each `TransactionRequest`,
/// and the deploys, calls and maintenance updates of a `Contract` on the
/// provider.
pub struct Prover(Backend);

enum Backend {
    Local,
    /// The server, or the refusal of its URL.
    Remote(Result<Arc<RemoteProofServer>, String>),
    #[cfg(feature = "test-util")]
    Custom(Arc<dyn ProofProvider<DefaultDB>>),
}

impl Prover {
    /// Prove in this process. The default.
    ///
    /// The local prover proves circuits compiled for ZKIR v2 and for ZKIR v3.
    /// The first proof of each circuit size downloads its public parameters
    /// when the cache does not hold them. The first proof with a built-in
    /// Zswap or Dust key downloads that key in the same way. The source is
    /// `MIDNIGHT_PARAM_SOURCE` (default `https://srs.midnight.network/`). The
    /// cache is the directory that upstream `MidnightDataProvider` picks,
    /// `MIDNIGHT_PP` first. For offline or container use, fill that cache once
    /// with network access. Then point `MIDNIGHT_PP` at it. The SDK has no
    /// call that fills the cache without a proof. Upstream
    /// `MidnightDataProvider::fetch` and `MidnightDataProvider::fetch_k` of
    /// `midnight-base-crypto` fill it, as the start-up of the ledger's
    /// `proof-server` does.
    pub fn local() -> Self {
        Self(Backend::Local)
    }

    /// Prove on the HTTP proof server at `url`, its base URL such as
    /// `http://localhost:6300`.
    ///
    /// The server must prove ledger 9 transactions, as the `proof-server`
    /// image of the devnet does. It downloads none of the files of
    /// [`Self::local`]. At most 10 requests of this prover wait at the server
    /// at once, the size of its default job queue. Each `/check` or `/prove`
    /// request has a deadline of 300 s, the wait for its turn included. A full
    /// queue (429) is retried until that deadline. Another transient failure
    /// is retried up to three times within it. Each retry waits for the
    /// server's `Retry-After`, or for a backoff that starts at 1 s and doubles
    /// up to 10 s.
    /// The client follows no redirect, so `url` must name the server itself.
    /// A failed proof fails the fill with
    /// [`WalletError::Proving`](midnight_types::WalletError::Proving).
    ///
    /// Each request goes to `/check` or `/prove` under the path of `url`, and
    /// keeps the query of `url` after that path. So a hosted proof server can
    /// take a token in the query. The provider keeps the query, the user name
    /// and the password of `url` out of its logs, its errors and its `Debug`.
    ///
    /// The provider refuses a `url` that does not parse, or whose scheme is
    /// not `http` or `https`. Each transaction then fails with
    /// `WalletError::Proving`, before the wallet funds it. The fill of a
    /// `TransactionRequest` fails before it queries the node.
    ///
    /// An `http://` URL to a host other than loopback logs a warning, because
    /// each proof request sends the witness values in clear text.
    ///
    /// ```rust,no_run
    /// # const NODE_URL: &str = "ws://localhost:9944";
    /// use midnight_provider::{MidnightProvider, Prover};
    ///
    /// let provider =
    ///     MidnightProvider::new(NODE_URL).with_prover(Prover::remote("http://localhost:6300"));
    /// ```
    pub fn remote(url: &str) -> Self {
        if let Some(host) = clear_text_remote_host(url) {
            warn!(host, "proof requests to a remote host are not encrypted");
        }
        Self(Backend::Remote(RemoteProofServer::new(url).map(Arc::new)))
    }

    /// Prove with `prover`, such as a test prover that counts or fails
    /// proofs.
    #[cfg(feature = "test-util")]
    pub fn custom(prover: Arc<dyn ProofProvider<DefaultDB>>) -> Self {
        Self(Backend::Custom(prover))
    }

    /// The ledger's prover behind this one, or the refusal of the URL of
    /// [`Self::remote`].
    pub(crate) fn proof_provider(&self) -> Result<Arc<dyn ProofProvider<DefaultDB>>, String> {
        Ok(match &self.0 {
            Backend::Local => Arc::new(LocalProver),
            Backend::Remote(Ok(server)) => server.clone(),
            Backend::Remote(Err(refusal)) => return Err(refusal.clone()),
            #[cfg(feature = "test-util")]
            Backend::Custom(prover) => prover.clone(),
        })
    }
}

impl std::fmt::Debug for Prover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Backend::Local => f.write_str("Prover::Local"),
            Backend::Remote(server) => f.debug_tuple("Prover::Remote").field(server).finish(),
            #[cfg(feature = "test-util")]
            Backend::Custom(_) => f.write_str("Prover::Custom"),
        }
    }
}

/// A test prover can wrap a [`Prover`], such as [`Prover::local`], and pass
/// the proofs that it does not change through to it.
#[cfg(feature = "test-util")]
#[async_trait::async_trait]
impl ProofProvider<DefaultDB> for Prover {
    async fn prove(
        &self,
        tx: midnight_helpers::UnprovenTransaction<DefaultDB>,
        rng: midnight_helpers::StdRng,
        resolver: &'static midnight_helpers::Resolver,
        cost_model: midnight_helpers::CostModel,
    ) -> midnight_helpers::ProvenTransaction<DefaultDB> {
        // Unwind as a failed remote proof does, so the build reports the
        // refusal as `WalletError::Proving`.
        let prover = self
            .proof_provider()
            .unwrap_or_else(|refusal| std::panic::resume_unwind(Box::new(refusal)));
        prover.prove(tx, rng, resolver, cost_model).await
    }
}
