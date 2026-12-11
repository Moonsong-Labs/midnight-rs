//! Decode a Midnight shielded, unshielded or Dust address.
//!
//! A [`Seed`](crate::hd::Seed) derives its own addresses and keys. This module
//! reads them back from an address string that someone else shared.

use std::str::FromStr;

use midnight_helpers::{DefaultDB, DustWallet, ShieldedWallet, UnshieldedWallet, WalletAddress};

use crate::convert::IntoSdk;
use crate::{DustPublicKey, Network, ShieldedRecipient, UnshieldedRecipient, WalletError};

/// Payload length of a shielded address: a 32-byte coin public key followed by
/// the 32-byte serialized encryption public key.
const SHIELDED_ADDRESS_DATA_LEN: usize = 64;

/// Decode a `mn_shield-addr_*` bech32 string into the keys it carries.
///
/// `network` is the network that the address must belong to, usually the
/// network of the wallet that spends.
///
/// # Errors
///
/// [`WalletError::AddressNetworkMismatch`] for an address of any other
/// network, and [`WalletError::InvalidAddress`] for a string that is not a
/// shielded address.
pub fn parse_shielded_recipient(
    s: &str,
    network: impl Into<Network>,
) -> Result<ShieldedRecipient, WalletError> {
    let address = parse_wallet_address(s, &network.into())?;
    // Upstream asserts this length rather than returning its `InvalidCoinKeyLen`
    // variant, so a truncated address would abort the process.
    let len = address.data().len();
    if len != SHIELDED_ADDRESS_DATA_LEN {
        return Err(WalletError::InvalidAddress(format!(
            "shielded address payload is {len} bytes, expected {SHIELDED_ADDRESS_DATA_LEN}"
        )));
    }
    let wallet = ShieldedWallet::<DefaultDB>::try_from(&address)
        .map_err(|e| WalletError::InvalidAddress(format!("not a shielded address: {e:?}")))?;
    Ok(shielded_recipient(&wallet))
}

/// Decode a `mn_addr_*` bech32 string into the user address it carries.
///
/// `network` is the network that the address must belong to, usually the
/// network of the wallet that spends.
///
/// # Errors
///
/// [`WalletError::AddressNetworkMismatch`] for an address of any other
/// network, and [`WalletError::InvalidAddress`] for a string that is not an
/// unshielded address.
pub fn parse_unshielded_recipient(
    s: &str,
    network: impl Into<Network>,
) -> Result<UnshieldedRecipient, WalletError> {
    let address = parse_wallet_address(s, &network.into())?;
    let wallet = UnshieldedWallet::try_from(&address)
        .map_err(|e| WalletError::InvalidAddress(format!("not an unshielded address: {e:?}")))?;
    Ok(wallet.user_address.into_sdk())
}

/// Decode a `mn_dust_*` bech32 string into the Dust public key it carries.
///
/// `network` is the network that the address must belong to, usually the
/// network of the wallet that registers its tNIGHT to the address.
///
/// # Errors
///
/// [`WalletError::AddressNetworkMismatch`] for an address of any other
/// network, and [`WalletError::InvalidAddress`] for a string that is not a
/// Dust address.
pub fn parse_dust_address(
    s: &str,
    network: impl Into<Network>,
) -> Result<DustPublicKey, WalletError> {
    let address = parse_wallet_address(s, &network.into())?;
    let wallet = DustWallet::<DefaultDB>::try_from(&address)
        .map_err(|e| WalletError::InvalidAddress(format!("not a Dust address: {e:?}")))?;
    Ok(wallet.public_key.into_sdk())
}

/// The two public keys of a shielded wallet.
pub(crate) fn shielded_recipient(wallet: &ShieldedWallet<DefaultDB>) -> ShieldedRecipient {
    ShieldedRecipient {
        coin_public_key: wallet.coin_public_key.into_sdk(),
        enc_public_key: wallet.enc_public_key.into_sdk(),
    }
}

fn parse_wallet_address(s: &str, network: &Network) -> Result<WalletAddress, WalletError> {
    let addr = WalletAddress::from_str(s)
        .map_err(|e| WalletError::InvalidAddress(format!("bech32 decode: {e}")))?;
    check_address_network(&addr, network)?;
    Ok(addr)
}

/// Reject an address minted for a different network.
///
/// The HRP carries the network as a third `_`-separated segment, which mainnet
/// omits entirely (`mn_shield-addr1…`, per upstream `network_suffix`). The
/// upstream `TryFrom<&WalletAddress>` impls check the `mn` prefix and the
/// credential segment but never the network, so without this an address for
/// another chain decodes cleanly and builds a transfer to a key nobody here
/// controls.
fn check_address_network(addr: &WalletAddress, expected: &Network) -> Result<(), WalletError> {
    let hrp = addr.human_readable_part();
    // Compare the whole rest of the HRP, not only its third segment: a
    // `Network` name has no `_`, so an HRP with a fourth segment matches none.
    let actual = hrp.splitn(3, '_').nth(2);
    let want = match expected {
        Network::Mainnet => None,
        other => Some(other.as_str()),
    };
    if actual != want {
        return Err(WalletError::AddressNetworkMismatch {
            expected: expected.as_str().to_string(),
            actual: actual.unwrap_or(Network::Mainnet.as_str()).to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use midnight_helpers::{DefaultDB, IntoWalletAddress, ShieldedWallet};

    use crate::convert::IntoLedger;
    use crate::hd::Seed;
    use crate::{Network, WalletError};

    fn seed() -> Seed {
        Seed::from_bytes(&[7; 32]).unwrap()
    }

    /// Upstream makes the HRP `mn_shield-addr_dev_1` for the network id
    /// `dev_1`. A check that reads only the third segment, as JS does, takes
    /// it for an address of `dev`.
    #[test]
    fn an_hrp_with_a_fourth_segment_matches_no_network() {
        let address = ShieldedWallet::<DefaultDB>::default(seed().into_ledger())
            .address("dev_1")
            .to_bech32();
        let dev: Network = "dev".parse().unwrap();
        let err = super::parse_shielded_recipient(&address, dev).unwrap_err();
        assert!(
            matches!(err, WalletError::AddressNetworkMismatch { .. }),
            "got {err:?}"
        );
    }

    /// A parse that reads another owner from the wallet's own address names a
    /// user address nobody holds. The chain pays that address without an
    /// error.
    #[test]
    fn a_parsed_unshielded_address_names_the_owner_its_wallet_tracks() {
        let address = seed().unshielded_address(Network::Undeployed);
        let recipient = super::parse_unshielded_recipient(&address, Network::Undeployed).unwrap();
        assert_eq!(recipient, seed().unshielded_recipient());
    }
}
