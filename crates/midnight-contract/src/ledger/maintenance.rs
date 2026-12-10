//! A contract maintenance update.

use std::collections::HashMap;
use std::sync::Arc;

use midnight_helpers::{
    BuildContext, ContractMaintenanceVerifyingKey, ContractOperationVersion,
    ContractOperationVersionedVerifierKey, DefaultDB, EntryPointBuf, LedgerState,
    MaintenanceUpdate, SingleUpdate, Timestamp, UnprovenIntent, WellFormedStrictness,
};
use midnight_provider::MidnightProvider;
use midnight_typed_state::{ContractState, InMemoryDB};
use midnight_types::convert::IntoLedger;
use midnight_types::{MidnightWallet, TxEnvelope};

use super::call::INTENT_SEGMENT;
use super::deploy::{assembled, with_single_action};

use crate::error::ContractError;
use crate::maintenance::OpSpec;

/// The unsigned update that applies `specs`, in order, to the contract at
/// `address`, whose state is `state`.
///
/// Each step sees the effect of the steps before it, as the ledger applies
/// them. An insert needs the circuit to hold no verifier key, because an
/// insert never replaces a key. A removal needs the circuit to hold a key.
/// An entry with neither a v2 nor a v3 key holds none. So `remove("x")` then
/// `insert("x", ..)` rotates the key of `x` in one update.
pub(crate) fn prepare_update(
    state: &ContractState<InMemoryDB>,
    address: midnight_types::ContractAddress,
    specs: &[OpSpec],
    counter: u32,
) -> Result<MaintenanceUpdate<DefaultDB>, ContractError> {
    // A removal names the slot its key is in. A key inserted earlier in the
    // same update is the one in that slot, whatever the chain holds.
    let mut touched: HashMap<&str, Option<ContractOperationVersion>> = HashMap::new();
    let mut singles = Vec::with_capacity(specs.len());
    for spec in specs {
        singles.push(match spec {
            OpSpec::Insert {
                circuit,
                verifier_key,
            } => {
                if key_version(state, &touched, circuit).is_some() {
                    return Err(ContractError::Maintenance(format!(
                        "circuit '{circuit}' already has a verifier key; remove it before inserting"
                    )));
                }
                let operation = super::state::operation(circuit, verifier_key)?;
                touched.insert(
                    circuit,
                    Some(midnight_helpers::contract_operation_version_of(&operation)),
                );
                single_insert(circuit, versioned_verifier_key(verifier_key)?)
            }
            OpSpec::Remove { circuit } => {
                let version = key_version(state, &touched, circuit).ok_or_else(|| {
                    ContractError::Maintenance(format!(
                        "circuit '{circuit}' has no verifier key to remove"
                    ))
                })?;
                touched.insert(circuit, None);
                single_remove(circuit, version)
            }
            OpSpec::Replace {
                committee,
                threshold,
            } => single_replace_authority(committee.clone(), *threshold, counter),
        });
    }
    Ok(MaintenanceUpdate::new(
        address.into_ledger(),
        singles,
        counter,
    ))
}

/// The slot of the verifier key that `circuit` holds, or `None` when it holds
/// no key. `touched` maps each circuit that an earlier step touched to its
/// slot (`None` after a removal), and `state` decides for any other circuit.
fn key_version(
    state: &ContractState<InMemoryDB>,
    touched: &HashMap<&str, Option<ContractOperationVersion>>,
    circuit: &str,
) -> Option<ContractOperationVersion> {
    if let Some(version) = touched.get(circuit) {
        return version.clone();
    }
    let entry_point: EntryPointBuf = circuit.as_bytes().into();
    state
        .operations
        .get(&entry_point)
        .filter(|op| op.v2.is_some() || op.v3.is_some())
        .map(|op| midnight_helpers::contract_operation_version_of(&op))
}

/// The raw bytes of a compiled `*.verifier` key, in the versioned form the
/// ledger expects for `VerifierKeyInsert`. Callers check the key with
/// [`super::state::operation`] first.
fn versioned_verifier_key(
    bytes: &[u8],
) -> Result<ContractOperationVersionedVerifierKey, ContractError> {
    midnight_helpers::contract_operation_versioned_verifier_key(bytes.to_vec())
        .map_err(|e| ContractError::Maintenance(format!("invalid verifier key: {e}")))
}

fn single_insert(circuit: &str, vk: ContractOperationVersionedVerifierKey) -> SingleUpdate {
    SingleUpdate::VerifierKeyInsert(circuit.as_bytes().into(), vk)
}

fn single_remove(circuit: &str, version: ContractOperationVersion) -> SingleUpdate {
    SingleUpdate::VerifierKeyRemove(circuit.as_bytes().into(), version)
}

/// `ReplaceAuthority` installing `committee`/`threshold`. The new authority's
/// `counter` must be the current counter + 1 (a ledger well-formedness rule).
fn single_replace_authority(
    committee: Vec<ContractMaintenanceVerifyingKey>,
    threshold: u32,
    current_counter: u32,
) -> SingleUpdate {
    SingleUpdate::ReplaceAuthority(midnight_helpers::ContractMaintenanceAuthority {
        committee,
        threshold,
        // saturating to match the ledger's apply path (it caps at u32::MAX).
        counter: current_counter.saturating_add(1),
    })
}

/// A [`BuildContractAction`](midnight_helpers::BuildContractAction) that attaches an
/// already-signed `MaintenanceUpdate` to the intent (no signing of its own).
struct AttachMaintenance {
    update: MaintenanceUpdate<DefaultDB>,
}

#[async_trait::async_trait]
impl midnight_helpers::BuildContractAction<DefaultDB, BuildContext> for AttachMaintenance {
    async fn build(
        &mut self,
        _rng: &mut midnight_helpers::StdRng,
        _context: Arc<BuildContext>,
        intent: &midnight_helpers::UnprovenIntent<DefaultDB>,
    ) -> midnight_helpers::UnprovenIntent<DefaultDB> {
        intent.add_maintenance_update(self.update.clone())
    }
}

/// Run the ledger's own check of the signed `update` (ordering, membership,
/// signatures, threshold, counter) against `state`, the contract's state, as a
/// node runs it before it takes the update.
pub(crate) fn check(
    update: &MaintenanceUpdate<DefaultDB>,
    state: &ContractState<InMemoryDB>,
) -> Result<(), ContractError> {
    // The maintenance check reads only the contract's authority, so a ledger
    // that holds just this contract is enough.
    let mut ledger = LedgerState::new("");
    ledger.contract = ledger.contract.insert(update.address, state.clone());
    UnprovenIntent::empty(&mut rand::thread_rng(), Timestamp::from_secs(0))
        .add_maintenance_update(update.clone())
        .well_formed(
            INTENT_SEGMENT,
            &ledger,
            WellFormedStrictness::default(),
            Timestamp::from_secs(0),
        )
        .map_err(|e| ContractError::Maintenance(format!("the ledger refuses the update: {e}")))
}

/// Balance, prove, and sign the transaction of the signed `update`. A
/// maintenance update is just another intent action with no ZK proof of its
/// own, so it rides the same dust-balancing pipeline as a deploy.
pub(crate) async fn maintenance_funded<W: MidnightWallet>(
    provider: &MidnightProvider<W>,
    update: MaintenanceUpdate<DefaultDB>,
    ttl: Option<std::time::Duration>,
) -> Result<TxEnvelope, ContractError> {
    let tx_info = with_single_action(
        provider.transaction_info().await?,
        AttachMaintenance { update },
    );
    Ok(provider
        .fill(super::request(assembled(tx_info), ttl))
        .await?)
}

#[cfg(test)]
mod tests {
    use midnight_typed_state::{ContractMaintenanceAuthority, StateValue, StorageHashMap};

    use super::*;
    use crate::{ContractMaintenanceSigningKey, ecdsa};

    #[test]
    fn check_runs_the_ledger_rules_against_the_contract_state() {
        let key = ecdsa::SigningKey::sample(rand::thread_rng());
        let member = ContractMaintenanceVerifyingKey::ECDSA(key.verifying_key());
        let key = ContractMaintenanceSigningKey::ECDSA(key);
        let outsider =
            ContractMaintenanceSigningKey::ECDSA(ecdsa::SigningKey::sample(rand::thread_rng()));
        let state = ContractState::new(
            StateValue::Array(vec![].into()),
            StorageHashMap::new(),
            ContractMaintenanceAuthority {
                committee: vec![member.clone()],
                threshold: 1,
                counter: 0,
            },
        );
        let address = crate::address::parse_contract_address(&"aa".repeat(32)).unwrap();
        let update = prepare_update(
            &state,
            address,
            &[OpSpec::Replace {
                committee: vec![member],
                threshold: 1,
            }],
            0,
        )
        .unwrap();
        let signed_by = |key: &ContractMaintenanceSigningKey| {
            let signature = key.sign(&mut rand::thread_rng(), &update.data_to_sign());
            update.clone().add_signature(0, signature)
        };

        assert!(check(&signed_by(&key), &state).is_ok());
        assert!(check(&signed_by(&outsider), &state).is_err());
    }

    /// A `verifier-key[v6]`, which the ledger keeps in the v2 slot.
    fn v6_key() -> Vec<u8> {
        let mut bytes = Vec::new();
        midnight_serialize::tagged_serialize(
            &*midnight_helpers::mn_ledger::dust::SPEND_VK,
            &mut bytes,
        )
        .unwrap();
        bytes
    }

    /// A `verifier-key[v7]`, which the ledger keeps in the v3 slot.
    fn v7_key() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../devnet/contracts/counter/compiled/keys/increment.verifier"),
        )
        .unwrap()
    }

    fn state_with(
        circuit: &str,
        op: midnight_helpers::ContractOperation,
    ) -> ContractState<InMemoryDB> {
        let mut state = ContractState::default();
        state.operations = state.operations.insert(circuit.as_bytes().into(), op);
        state
    }

    fn state_with_key(circuit: &str) -> ContractState<InMemoryDB> {
        state_with(
            circuit,
            crate::ledger::state::operation(circuit, &v6_key()).unwrap(),
        )
    }

    fn insert(circuit: &str) -> OpSpec {
        OpSpec::Insert {
            circuit: circuit.into(),
            verifier_key: v6_key(),
        }
    }

    fn remove(circuit: &str) -> OpSpec {
        OpSpec::Remove {
            circuit: circuit.into(),
        }
    }

    fn prepare(
        state: &ContractState<InMemoryDB>,
        specs: &[OpSpec],
    ) -> Result<MaintenanceUpdate<DefaultDB>, ContractError> {
        let address = crate::address::parse_contract_address(&"aa".repeat(32)).unwrap();
        prepare_update(state, address, specs, 0)
    }

    const PRESENT: &str = "already has a verifier key; remove it before inserting";
    const ABSENT: &str = "has no verifier key to remove";

    #[track_caller]
    fn assert_refused(result: Result<MaintenanceUpdate<DefaultDB>, ContractError>, reason: &str) {
        match result {
            Err(ContractError::Maintenance(message)) => {
                assert!(message.contains(reason), "{message}");
            }
            Err(other) => panic!("expected a maintenance refusal, got {other:?}"),
            Ok(_) => panic!("expected a maintenance refusal, got an update"),
        }
    }

    #[test]
    fn an_insert_needs_an_absent_key_and_a_removal_a_present_one() {
        let empty = ContractState::default();
        let present = state_with_key("increment");

        assert!(prepare(&empty, &[insert("increment")]).is_ok());
        assert_refused(prepare(&present, &[insert("increment")]), PRESENT);
        assert!(prepare(&present, &[remove("increment")]).is_ok());
        assert_refused(prepare(&empty, &[remove("increment")]), ABSENT);
    }

    /// The ledger refuses a removal from an entry with no key at apply, after
    /// it takes the fee. It accepts an insert into that entry.
    #[test]
    fn an_entry_with_no_key_counts_as_absent() {
        let keyless = state_with(
            "increment",
            midnight_helpers::ContractOperation::new(None, None),
        );
        assert_refused(prepare(&keyless, &[remove("increment")]), ABSENT);
        assert!(prepare(&keyless, &[insert("increment")]).is_ok());
    }

    #[test]
    fn each_step_sees_the_steps_before_it() {
        let empty = ContractState::default();
        let present = state_with_key("increment");

        assert!(prepare(&present, &[remove("increment"), insert("increment")]).is_ok());
        assert!(prepare(&empty, &[insert("new"), remove("new")]).is_ok());
        assert_refused(prepare(&empty, &[insert("x"), insert("x")]), PRESENT);
        assert_refused(
            prepare(&present, &[remove("increment"), remove("increment")]),
            ABSENT,
        );
        assert_refused(
            prepare(&empty, &[insert("x"), remove("x"), remove("x")]),
            ABSENT,
        );
    }

    /// The ledger refuses a removal from the other slot at apply, after it
    /// takes the fee.
    #[test]
    fn a_removal_names_the_slot_of_the_key_that_the_circuit_holds() {
        let update = prepare(
            &state_with_key("increment"),
            &[
                remove("increment"),
                OpSpec::Insert {
                    circuit: "increment".into(),
                    verifier_key: v7_key(),
                },
                remove("increment"),
            ],
        )
        .unwrap();
        let removed: Vec<ContractOperationVersion> = update
            .updates
            .iter_deref()
            .filter_map(|single| match single {
                SingleUpdate::VerifierKeyRemove(_, version) => Some(version.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            removed,
            [ContractOperationVersion::V3, ContractOperationVersion::V4]
        );
    }
}
