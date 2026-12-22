//! A contract deploy.

use std::sync::Arc;

use midnight_helpers::{
    BuildContext, BuildContractAction, ContractDeploy, DefaultDB, IntentInfo, OfferInfo,
    StandardTransactionInfo,
};
use midnight_provider::MidnightProvider;
use midnight_typed_state::{ContractState, InMemoryDB};
use midnight_types::MidnightWallet;
use midnight_types::build::ContractPart;
use midnight_types::convert::IntoSdk;

use crate::deploy::DeployResult;
use crate::error::ContractError;

/// Deploy `initial_state` with Dust fee payment from the provider's funded
/// wallet.
///
/// Builds the deploy, runs the helpers' fee-balancing / proving pipeline,
/// and returns a [`DeployResult`] containing the contract address and the
/// proven transaction with the inputs its build reserved. `ttl` sets the TTL
/// of the transaction, as
/// [`DeployBuilder::with_ttl`](crate::DeployBuilder::with_ttl) describes.
///
/// # Errors
///
/// Returns [`ContractError::Provider`] when the chain refuses `ttl`, when the
/// fee balancing fails, or when proving fails.
pub(crate) async fn deploy_funded<W: MidnightWallet>(
    provider: &MidnightProvider<W>,
    initial_state: &ContractState<InMemoryDB>,
    ttl: Option<std::time::Duration>,
) -> Result<DeployResult, ContractError> {
    let tx_info = provider.transaction_info().await?;
    let deploy = ContractDeploy::new(&mut rand::thread_rng(), recharged(initial_state));
    let address = deploy.address().into_sdk();

    struct DeployAction {
        deploy: ContractDeploy<DefaultDB>,
    }

    #[async_trait::async_trait]
    impl<C: midnight_helpers::BuilderContext<DefaultDB>> BuildContractAction<DefaultDB, C>
        for DeployAction
    {
        async fn build(
            &mut self,
            _rng: &mut midnight_helpers::StdRng,
            _context: Arc<C>,
            intent: &midnight_helpers::UnprovenIntent<DefaultDB>,
        ) -> midnight_helpers::UnprovenIntent<DefaultDB> {
            intent.add_deploy(self.deploy.clone())
        }
    }

    let tx_info = with_single_action(tx_info, DeployAction { deploy });
    let part = assembled(tx_info);
    let transaction = Box::pin(provider.fill(super::request(part, ttl))).await?;

    Ok(DeployResult {
        address,
        transaction,
    })
}

/// `state` with the charged keys of its data, as the ledger computes them for
/// a deploy.
///
/// The charged keys of a state that the interpreter or a simulator updated
/// come from each update in turn, and they can differ from the keys of the
/// data. The ledger refuses such a deploy with `IncorrectChargedState`.
fn recharged(state: &ContractState<InMemoryDB>) -> ContractState<InMemoryDB> {
    ContractState {
        balance: state.balance.clone(),
        ..ContractState::new(
            (*state.data.get()).clone(),
            state.operations.clone(),
            state.maintenance_authority.clone(),
        )
    }
}

/// The segment of the intent that a deploy or a maintenance update adds.
pub(super) const INTENT_SEGMENT: midnight_helpers::SegmentId =
    midnight_helpers::Segment::Fallible as midnight_helpers::SegmentId;

/// `tx_info` with one intent, at [`INTENT_SEGMENT`], that holds `action`
/// alone.
pub(super) fn with_single_action(
    mut tx_info: StandardTransactionInfo<DefaultDB, BuildContext>,
    action: impl BuildContractAction<DefaultDB, BuildContext> + 'static,
) -> StandardTransactionInfo<DefaultDB, BuildContext> {
    tx_info.add_intent(
        INTENT_SEGMENT,
        Box::new(IntentInfo {
            guaranteed_unshielded_offer: None,
            fallible_unshielded_offer: None,
            actions: vec![Box::new(action)],
        }),
    );
    tx_info
}

/// `tx_info` with an empty guaranteed offer, for the wallet to pay its fee in
/// its own intents. The wallet balances the fee against mock proofs, and one
/// proof follows.
///
/// Only a transaction with no user circuit can take this path: upstream
/// `MockProver::check` rejects a circuit that is not built in.
pub(super) fn assembled(
    mut tx_info: StandardTransactionInfo<DefaultDB, BuildContext>,
) -> ContractPart {
    tx_info.set_guaranteed_offer(OfferInfo {
        inputs: vec![],
        outputs: vec![],
        transients: vec![],
    });
    tx_info.use_mock_proofs_for_fees(true);
    ContractPart::Assembled(Box::new(tx_info))
}
