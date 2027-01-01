/*
 * Compatibility re-exports for the cluster handler surface.
 * Owned by: crates/cluster
 * Key deps: crate::handshake, crate::peers, crate::events
 * Invariants: Keeps existing `axiom_cluster::handlers::*` paths stable.
 */

pub use crate::events::handlers::{
    handle_event, mark_cluster_event_seen, prune_cluster_events_now, ClusterEventPacket,
};
pub use crate::events::sync::handle_sync;
pub use crate::handshake::{handle_handshake, HandshakeRequest, HandshakeResponse};
pub use crate::peers::handlers::{handle_ping, ClusterAuthHeaders};
