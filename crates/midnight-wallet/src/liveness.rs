//! The check of the wallet's indexer against the node's finalized chain.
//!
//! The wallet syncs from the indexer and pins its chain to the node. An
//! indexer that stalls, or that follows another chain with the same network
//! id, gives a sync that looks like a quiet wallet. So each sync compares the
//! indexer's latest block with the node's finalized head, at the lower of the
//! two heights.
//!
//! - Different blocks at that height fail the sync with
//!   [`WalletError::IndexerChainMismatch`]. Both sides hold that height as
//!   finalized, and a finalized block cannot be reorged away, so the two
//!   follow different chains. A side with no block there counts as a
//!   different block.
//! - An indexer that trails the node's head by more than [`MAX_LAG`] blocks
//!   logs a warning and does not fail the sync. Each funding syncs first, so
//!   a failure there stops every build while the indexer catches up.
//! - When the node cannot answer, the sync skips the check, as it does for
//!   the chain pin.

use midnight_indexer_client::{Block, BlockOffset, IndexerEndpoint};
use midnight_types::chain_pin::ChainView;
use midnight_types::{BlockHash, WalletError};
use tracing::warn;

use crate::replay::{block_at, latest_block};

/// The most blocks that the indexer can trail the node's finalized head and
/// count as in sync. About a minute of 6-second blocks, so an indexer that
/// catches up after a short pause logs nothing.
const MAX_LAG: u64 = 10;

const NO_BLOCK: &str = "no block";

/// The indexer's latest block height and the node's finalized height.
#[derive(Debug, Clone, Copy)]
struct Tips {
    indexer: u64,
    finalized: u64,
}

/// What the check finds about an indexer on the node's chain.
#[derive(Debug, PartialEq, Eq)]
enum Liveness {
    /// The indexer is at most [`MAX_LAG`] blocks behind the node's finalized
    /// head, or ahead of it.
    InSync,
    /// The indexer trails the node's finalized head by `lag` blocks, more
    /// than [`MAX_LAG`].
    Behind { lag: u64 },
}

impl Tips {
    /// The height to compare at: the newest block that both sides hold as
    /// finalized. Above its finalized head, the node holds no block yet, or
    /// one that a fork can still replace, so a comparison there can read as
    /// another chain.
    fn shared_height(self) -> u64 {
        self.indexer.min(self.finalized)
    }

    /// Judge the indexer from the block that each side names at
    /// [`Self::shared_height`]: `indexer` as the indexer serves it, or `None`
    /// when it serves no block there, and `node` as the node reports it.
    fn judge(self, indexer: Option<&str>, node: &[BlockHash]) -> Result<Liveness, WalletError> {
        let parsed = indexer.and_then(|hash| hash.parse::<BlockHash>().ok());
        if !parsed.is_some_and(|hash| node.contains(&hash)) {
            return Err(WalletError::IndexerChainMismatch {
                height: self.shared_height(),
                indexer: parsed
                    .map(|hash| format!("{hash:#x}"))
                    .or_else(|| indexer.map(str::to_owned))
                    .unwrap_or_else(|| NO_BLOCK.to_owned()),
                node: node
                    .first()
                    .map_or_else(|| NO_BLOCK.to_owned(), |hash| format!("{hash:#x}")),
            });
        }
        let lag = self.finalized.saturating_sub(self.indexer);
        Ok(if lag > MAX_LAG {
            Liveness::Behind { lag }
        } else {
            Liveness::InSync
        })
    }
}

/// Compare the indexer at `indexer` with the node of `chain`, as the module
/// docs describe.
///
/// # Errors
///
/// [`WalletError::IndexerChainMismatch`] when the two name different blocks,
/// [`WalletError::Sync`] when the indexer reports a negative height, and the
/// error of an indexer query that fails.
pub(crate) async fn check_indexer(
    indexer: &IndexerEndpoint,
    chain: &dyn ChainView,
) -> Result<(), WalletError> {
    let tip = latest_block(indexer).await?;
    let Some(finalized) = chain.finalized_height().await else {
        warn!("the node could not answer for its finalized height; skipping the indexer check");
        return Ok(());
    };
    let tips = Tips {
        indexer: height(&tip)?,
        finalized,
    };
    let at = tips.shared_height();
    let Some(node) = chain.block_hashes_at(at).await else {
        warn!(
            height = at,
            "the node could not answer for its block; skipping the indexer check"
        );
        return Ok(());
    };
    let indexer_hash = if at == tips.indexer {
        Some(tip.hash)
    } else {
        let offset =
            i64::try_from(at).expect("the shared height is below the indexer's i64 height");
        block_at(indexer, Some(BlockOffset::height(offset)))
            .await?
            .map(|block| block.hash)
    };
    if let Liveness::Behind { lag } = tips.judge(indexer_hash.as_deref(), &node)? {
        warn!(
            lag,
            indexer_height = tips.indexer,
            finalized_height = tips.finalized,
            "the indexer trails the node's finalized head"
        );
    }
    Ok(())
}

/// The height of an indexer block, which a chain never reports as negative.
fn height(block: &Block) -> Result<u64, WalletError> {
    u64::try_from(block.height).map_err(|_| {
        WalletError::Sync(format!("the indexer reports block height {}", block.height))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The block of the test chain at `height`.
    fn block(height: u64) -> BlockHash {
        BlockHash::from_low_u64_be(height + 1)
    }

    /// A hash as the indexer serves it: hex with no `0x` prefix.
    fn served(hash: BlockHash) -> String {
        hex::encode(hash.as_bytes())
    }

    /// The answer of a node whose chain ends at `finalized`: its block up to
    /// that height, and no block above it.
    fn node_at(finalized: u64, height: u64) -> Vec<BlockHash> {
        if height <= finalized {
            vec![block(height)]
        } else {
            Vec::new()
        }
    }

    /// A node that trails the indexer has no block at the indexer's height,
    /// so a check there reads a healthy indexer as another chain.
    #[test]
    fn a_node_that_trails_the_indexer_is_compared_at_its_own_head() {
        let tips = Tips {
            indexer: 105,
            finalized: 100,
        };
        let at = tips.shared_height();
        match tips.judge(Some(&served(block(at))), &node_at(100, at)) {
            Ok(liveness) => assert_eq!(liveness, Liveness::InSync),
            Err(err) => panic!("the indexer is on the node's chain, got {err}"),
        }
    }

    /// A check of the heights alone passes an indexer of another chain.
    #[test]
    fn another_block_at_the_shared_height_fails_the_sync() {
        let tips = Tips {
            indexer: 90,
            finalized: 100,
        };
        let other = served(BlockHash::repeat_byte(0xee));
        match tips.judge(Some(&other), &node_at(100, 90)) {
            Err(WalletError::IndexerChainMismatch { height: 90, .. }) => {}
            other => panic!("expected IndexerChainMismatch at height 90, got {other:?}"),
        }
    }

    /// Each funding syncs first, so a failure on a lag would stop every build
    /// while the indexer catches up.
    #[test]
    fn an_indexer_that_trails_the_node_is_a_lag_not_a_failure() {
        for (indexer, expected) in [(80, Liveness::Behind { lag: 20 }), (95, Liveness::InSync)] {
            let tips = Tips {
                indexer,
                finalized: 100,
            };
            let at = tips.shared_height();
            match tips.judge(Some(&served(block(at))), &node_at(100, at)) {
                Ok(liveness) => assert_eq!(liveness, expected, "indexer at {indexer}"),
                Err(err) => panic!("indexer at {indexer}: {err}"),
            }
        }
    }
}
