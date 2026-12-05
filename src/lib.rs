//! The TOON Protocol blob app: a Blossom server behind connector routes.
//!
//! Two listeners share one [`state::AppState`]: the write port, reached only by the connector,
//! and the public port, which serves blob reads for free. The app validates no payment; it records
//! the statement the connector makes and trusts it.

pub mod acceptance;
pub mod auth;
pub mod backing;
mod blob_files;
pub mod config;
pub mod copy;
pub mod descriptor;
pub mod error;
pub mod funding;
pub mod hash;
mod headers;
mod holdings;
pub mod keeping;
pub mod media;
pub mod mirror;
pub mod payment;
pub mod public;
pub mod report;
pub mod reports;
pub mod state;
pub mod sunset;
pub mod sweep;
pub mod upload;
