//! Independent headless differential oracle for verifying `hexomuxd` and `hexomux` CLI strictly
//! over Wire Protocol v1 (`hexomux-proto`) with zero dependency on daemon internals.

pub mod grid;
pub mod suite;

pub use suite::{run_suite, CheckOutcome, OracleConfig};
