//! Versioned evidence, semantic probes, and reproducible performance investigations.
pub mod analysis;
pub mod artifacts;
#[cfg(feature = "cli")]
pub mod cli;
pub mod config;
pub mod evidence;
pub mod imports;
pub mod probe;
pub mod process;
pub mod report;
#[cfg(feature = "cli")]
pub mod runner;
pub mod statistics;
#[cfg(feature = "cli")]
pub mod store;
