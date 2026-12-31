//! K-LOCALAGENT: nubi-agent as a background service on its owner's laptop
//! (doc 490h v6). Additive: none of this runs unless `nubi-agent service
//! run` (or `detect`) is called.

pub mod auth;
pub mod codex;
pub mod config;
pub mod detect;
pub mod gitwrap;
#[cfg(test)]
mod golden;
pub mod intake;
pub mod keychain;
pub mod osauth;
pub mod pin;
pub mod policy;
pub mod proc;
pub mod proof;
pub mod proxy;
pub mod service;
pub mod tier;
pub mod workdir;
