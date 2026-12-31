//! One consistency story: **whole rows, last writer wins, intents replayed in order.** No
//! field-level merge, which makes rows `tasks::update` would refuse and nothing catches.

pub mod apply;
pub mod auto;
pub mod blobs;
pub mod http;
pub mod leases;
pub mod outbox;
pub mod pair;
pub mod reconcile;
pub mod snapshot;
pub mod state;
pub mod sweep;
pub mod tables;
