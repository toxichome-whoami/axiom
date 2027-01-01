/*
 * Cluster event broadcasting, receiving, deduplication, and catalog sync.
 * Owned by: crates/cluster (events)
 * Key deps: reqwest, axum, axiom-security, axiom-metadata
 * Invariants: Broadcasts never block data plane traffic; inbound events are signature-verified.
 */

pub mod broadcaster;
pub mod handlers;
pub mod sync;

pub use broadcaster::ClusterBroadcaster;
pub use handlers::{
    handle_event, mark_cluster_event_seen, prune_cluster_events_now, ClusterEventPacket,
};
pub use sync::handle_sync;
