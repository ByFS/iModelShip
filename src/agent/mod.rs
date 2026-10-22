//! ims-agent: the transfer-plane half of iModelShip. Runs on (or beside)
//! the model source node, polls the dispatcher for work, and drives
//! source->target transfers over SSH/rsync.
//!
//! This module tree is only reachable from the `ims-agent` binary; the
//! dispatcher binary never links it.

pub mod catalog;
pub mod client;
pub mod config;
pub mod exec;
pub mod probe;
pub mod worker;
