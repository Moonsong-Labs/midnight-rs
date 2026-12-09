//! Facade over Midnight's low-level crypto crates.
//!
//! Re-exports [`midnight_base_crypto`], [`midnight_curves`], and
//! [`midnight_transient_crypto`] as namespaced modules so downstream
//! consumers (e.g. validator implementations that need
//! `PersistentHashWriter`, `JubjubSubgroup`, `EmbeddedGroupAffine`,
//! `transient_hash`, etc.) don't have to take direct dependencies on
//! each.

pub use midnight_base_crypto as base;
pub use midnight_curves as curves;
pub use midnight_transient_crypto as transient;
