use std::collections::HashSet;

use midnight_helpers::{DefaultDB, DustLocalState, Timestamp};
use midnight_types::convert::IntoSdk;
use midnight_types::{
    DustBalance, ShieldedBalance, ShieldedCoinBalance, SpendableShieldedCoin, UnshieldedUtxoInfo,
    WalletBalance,
};

use super::state::WalletState;

impl WalletState {
    pub fn balance(&self) -> WalletBalance {
        WalletBalance {
            dust: self.dust_balance(),
            unshielded: self.unshielded_balance(),
            shielded: self.shielded_balance(),
        }
    }

    fn dust_balance(&self) -> DustBalance {
        let confirmed = self.dust_wallet().dust_local_state.as_deref();
        let unreserved = self.unreserved_dust();
        let now = self
            .block_context()
            .map(|bc| bc.tblock)
            .unwrap_or_else(|| Timestamp::from_secs(0));
        let balance_speck = confirmed.map(|s| s.wallet_balance(now)).unwrap_or(0);
        let cap_speck = confirmed.map(dust_cap).unwrap_or(0);
        let spendable_speck = unreserved
            .as_ref()
            .map(|s| s.wallet_balance(now))
            .unwrap_or(0);
        let spendable_utxos = unreserved.as_ref().map(|s| s.utxos().count()).unwrap_or(0);
        // Both readings look at tNIGHT alone, because that is what generates
        // dust and what `register_dust` selects from. One pass, so they cannot
        // come to disagree.
        let (night_generates_dust, unregistered_night_utxos) = self
            .unshielded_utxos()
            .iter()
            .filter(|u| u.is_night())
            .fold((false, 0), |(any, count), u| {
                if u.is_registered_for_dust() {
                    (true, count)
                } else {
                    (any, count + 1)
                }
            });
        DustBalance {
            spendable_utxos,
            balance_speck,
            spendable_speck,
            cap_speck,
            night_generates_dust,
            unregistered_night_utxos,
        }
    }

    fn unshielded_balance(&self) -> Vec<UnshieldedUtxoInfo> {
        let reserved = self.reserved_unshielded_keys();
        self.unshielded_utxos()
            .iter()
            .map(|utxo| UnshieldedUtxoInfo {
                token_type: utxo.token_type,
                value: utxo.value,
                spendable: !reserved.contains(&utxo.spent_key()),
            })
            .collect()
    }

    fn shielded_balance(&self) -> ShieldedBalance {
        let reserved: HashSet<midnight_helpers::Nullifier> =
            self.reserved_shielded_nullifiers().into_iter().collect();
        let coins: Vec<ShieldedCoinBalance> = self
            .zswap_state()
            .coins
            .iter()
            .map(|(nullifier, coin)| ShieldedCoinBalance {
                token_type: coin.type_.into_sdk(),
                value: coin.value,
                spendable: !reserved.contains(&nullifier),
            })
            .collect();
        let total_count = coins.len();
        ShieldedBalance { coins, total_count }
    }

    /// See [`crate::Wallet::spendable_shielded_coins`].
    pub fn spendable_shielded_coins(&self) -> Vec<SpendableShieldedCoin> {
        // Exclude coins a recent still-pending build already spent, so callers
        // (and the pinned-coin validation in the contract-call builder) don't
        // re-select a coin that is no longer available.
        let reserved: HashSet<midnight_helpers::Nullifier> =
            self.reserved_shielded_nullifiers().into_iter().collect();
        self.zswap_state()
            .coins
            .iter()
            .filter(|(nullifier, _)| !reserved.contains(nullifier))
            .map(|(nullifier, coin)| SpendableShieldedCoin {
                token_type: coin.type_.into_sdk(),
                value: coin.value,
                nonce: coin.nonce.0.0,
                nullifier: nullifier.into_sdk(),
            })
            .collect()
    }
}

/// See [`DustBalance::cap_speck`].
fn dust_cap(state: &DustLocalState<DefaultDB>) -> u128 {
    let ratio = u128::from(state.params.night_dust_ratio);
    state
        .utxos()
        .filter_map(|utxo| state.generation_info(&utxo))
        // The ledger keeps `dtime` at `Timestamp::MAX` while the backing NIGHT is unspent.
        .filter(|info| info.dtime == Timestamp::MAX)
        .map(|info| info.value.saturating_mul(ratio))
        .sum()
}

#[cfg(test)]
mod tests {
    use midnight_helpers::{
        DustGenerationInfo, DustNullifier, DustPublicKey, Fr, HashOutput, INITIAL_PARAMETERS,
        InitialNonce, QualifiedDustOutput,
    };

    use super::*;

    fn with_utxo(
        state: DustLocalState<DefaultDB>,
        night_value: u128,
        dtime: Timestamp,
    ) -> DustLocalState<DefaultDB> {
        let index = state.generating_tree_first_free;
        let owner = DustPublicKey(Fr::from(1u64));
        let backing_night = InitialNonce(HashOutput([index as u8 + 1; 32]));
        let info = DustGenerationInfo {
            value: night_value,
            owner,
            nonce: backing_night,
            dtime,
        };
        let utxo = QualifiedDustOutput {
            initial_value: 0,
            owner,
            nonce: Fr::from(index),
            seq: 0,
            ctime: Timestamp::from_secs(0),
            backing_night,
            mt_index: index,
        };
        state
            .insert_generation_info(index, info, Some(backing_night))
            .unwrap()
            .add_utxo(&DustNullifier(Fr::from(index)), &utxo, None)
            .unwrap()
    }

    #[test]
    fn the_dust_cap_counts_only_the_night_that_still_generates() {
        let params = INITIAL_PARAMETERS.dust;
        let state = DustLocalState::new(params);
        let state = with_utxo(state, 3_000_000, Timestamp::from_secs(500));
        let state = with_utxo(state, 7_000_000, Timestamp::MAX);

        assert_eq!(
            dust_cap(&state),
            7_000_000 * u128::from(params.night_dust_ratio)
        );
    }
}
