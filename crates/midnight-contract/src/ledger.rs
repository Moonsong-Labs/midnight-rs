//! Contract transactions, built from the ledger's types.

use std::time::Duration;

use midnight_types::TransactionRequest;
use midnight_types::build::ContractPart;

pub(crate) mod call;
pub(crate) mod deploy;
pub(crate) mod maintenance;
mod resolver;
pub(crate) mod state;

/// The request that fills `part`, with the TTL of `ttl` when it holds one.
fn request(part: ContractPart, ttl: Option<Duration>) -> TransactionRequest {
    let request = TransactionRequest::contract(part);
    match ttl {
        Some(ttl) => request.with_ttl(ttl),
        None => request,
    }
}
