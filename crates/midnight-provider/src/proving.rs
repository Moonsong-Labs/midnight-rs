//! `RemoteProofServer` as the ledger's `ProofProvider`, and the proof server
//! client it proves through.

use std::sync::Arc;

use async_trait::async_trait;
use midnight_helpers::midnight_serialize::tagged_deserialize;
use midnight_helpers::mn_ledger::structure::{ProofPreimageVersioned, ProofVersioned};
use midnight_helpers::transient_crypto::curve::Fr;
use midnight_helpers::transient_crypto::proofs::{Proof, ProofPreimage, ProvingProvider};
use midnight_helpers::{
    CostModel, DB, ProofProvider, ProofServerProvider, ProvenTransaction, Resolver, ResolverTrait,
    StdRng, UnprovenTransaction,
};
use tokio::sync::Semaphore;
use tracing::info;

use crate::remote_prover::{
    ProofServerError, REQUEST_TIMEOUT, RemoteProofServer, http_client, post,
};

#[async_trait]
impl<D: DB + Clone> ProofProvider<D> for RemoteProofServer {
    async fn prove(
        &self,
        tx: UnprovenTransaction<D>,
        _rng: StdRng,
        resolver: &'static Resolver,
        cost_model: CostModel,
    ) -> ProvenTransaction<D> {
        info!(url = %crate::provider::redact_url(self.url.as_str()), "remote proving");
        let url = self.url.clone();
        let permits = Arc::clone(&self.permits);

        // A ledger 9 proof is not `Send`, so it runs to completion on a thread
        // of its own, as the upstream local prover does. The HTTP client lives
        // on that thread's runtime too: a pooled connection is bound to the
        // runtime that opened it, and this one ends with the proof. The
        // permits are shared by every proof: a semaphore works across
        // runtimes.
        let proving = tokio::task::spawn_blocking(move || {
            let client = ProofServerClient {
                // This client sends the requests, so the upstream base URL stays unused.
                server: ProofServerProvider {
                    base_url: String::new(),
                    resolver,
                },
                url,
                http: http_client(),
                permits,
            };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime with I/O and timers")
                .block_on(async {
                    match tx.prove(client, &cost_model).await {
                        Ok(proven) => proven,
                        // Unwind without the panic hook: the build reports
                        // this unwind as `WalletError::Proving`, so stderr
                        // must not show a panic. `{:#}` keeps the cause, such
                        // as a timeout.
                        Err(err) => std::panic::resume_unwind(Box::new(format!("{err:#}"))),
                    }
                })
        });
        match proving.await {
            Ok(proven) => proven,
            // Re-raise on this task, so the caller's unwind handler sees the
            // prover's own message.
            Err(err) => std::panic::resume_unwind(err.into_panic()),
        }
    }
}

/// One-shot `ProvingProvider` that speaks the proof server's `/check` and
/// `/prove` HTTP protocol. The ledger's `ProofServerProvider` builds each
/// request body, and this client sends it.
#[derive(Clone)]
struct ProofServerClient<'a> {
    server: ProofServerProvider<'a>,
    url: reqwest::Url,
    http: reqwest::Client,
    permits: Arc<Semaphore>,
}

impl ProofServerClient<'_> {
    /// `ProvingProvider::check`, over the proof server's `/check`.
    async fn check_preimage(
        &self,
        preimage: &ProofPreimage,
    ) -> Result<Vec<Option<usize>>, anyhow::Error> {
        let ser = self
            .server
            .check_request_body(&ProofPreimageVersioned::V2(Arc::new(preimage.clone())))
            .await?;
        let bytes = post(
            &self.http,
            &self.permits,
            &self.url,
            "/check",
            ser,
            REQUEST_TIMEOUT,
        )
        .await?;
        let res: Vec<Option<u64>> = tagged_deserialize(bytes.as_slice())?;
        Ok(res.into_iter().map(|i| i.map(|i| i as usize)).collect())
    }

    /// `ProvingProvider::prove`, over the proof server's `/prove`.
    async fn prove_preimage(
        self,
        preimage: &ProofPreimage,
        overwrite_binding_input: Option<Fr>,
    ) -> Result<Proof, anyhow::Error> {
        let ser = self
            .server
            .proving_request_body(
                &ProofPreimageVersioned::V2(Arc::new(preimage.clone())),
                overwrite_binding_input,
            )
            .await?;
        let bytes = post(
            &self.http,
            &self.permits,
            &self.url,
            "/prove",
            ser,
            REQUEST_TIMEOUT,
        )
        .await?;
        let proof: ProofVersioned = tagged_deserialize(bytes.as_slice())?;
        match proof {
            ProofVersioned::V2(proof) => Ok(proof),
            other => Err(ProofServerError::UnsupportedProofVersion(format!("{other:?}")).into()),
        }
    }
}

impl ProvingProvider for ProofServerClient<'_> {
    async fn check(&self, preimage: &ProofPreimage) -> Result<Vec<Option<usize>>, anyhow::Error> {
        self.check_preimage(preimage).await
    }

    async fn prove(
        self,
        preimage: &ProofPreimage,
        overwrite_binding_input: Option<Fr>,
    ) -> Result<Proof, anyhow::Error> {
        self.prove_preimage(preimage, overwrite_binding_input).await
    }

    fn split(&mut self) -> Self {
        self.clone()
    }

    fn resolver(&self) -> &impl ResolverTrait {
        self.server.resolver
    }
}
