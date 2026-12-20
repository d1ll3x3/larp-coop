//! Session logic shared by the CLI and the integration tests.
pub mod client;
pub mod global_cache;
pub mod inspect;
pub mod replay;
#[cfg(test)]
mod traj_eval;
