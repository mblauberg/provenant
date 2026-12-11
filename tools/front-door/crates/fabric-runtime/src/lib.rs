//! Fabric identity, home-host coordination and bounded federation.
#![forbid(unsafe_code)]
pub mod chairs;
pub mod config;
pub mod control;
pub mod coordination;
pub mod custody;
pub mod git_transport;
pub mod graph;
pub mod handoff;
pub mod home;
pub mod hosts;
pub mod identity;
pub mod inbox;
pub mod notes;
pub mod peer_agent;
pub mod read_roots;
pub mod relay;
pub use provenant_records::result_capture;
pub mod runs;
#[cfg(test)]
mod test_support;

/// Store failures shared with host composition edges.
pub use provenant_fabric_store::Error as StoreError;
