//! tierstore: local-first storage manager that uses cloud storage as a verified extension of
//! local disk. See docs/ARCHITECTURE.md for the contracts and safety invariants.

pub mod access;
pub mod agent;
pub mod agent_tools;
pub mod alerts;
pub mod archive;
pub mod backend;
pub mod brand;
pub mod bundle;
pub mod chunks;
pub mod classify;
pub mod compress;
pub mod config;
pub mod context;
pub mod daemon;
pub mod db;
pub mod engine;
pub mod failpoint;
pub mod fsutil;
pub mod hash;
pub mod inspect;
pub mod integrations;
pub mod journal;
pub mod mcp;
pub mod memory;
pub mod onboard;
pub mod paths;
pub mod plan;
pub mod policy;
pub mod power;
pub mod project;
pub mod proposals;
pub mod recovery;
pub mod repro;
pub mod restore;
pub mod scan;
pub mod scoring;
pub mod server;
pub mod service;
pub mod setup;
pub mod status;
pub mod transfer;
pub mod util;

pub use engine::Engine;

/// Package version plus the git commit it was built from (`-dirty` if the tree had changes).
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("TIER_GIT"), ")");
