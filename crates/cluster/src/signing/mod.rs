/*
 * Cryptographic signatures and replay protection for internal cluster communication.
 * Owned by: crates/cluster (signing)
 * Key deps: blake3, dashmap, uuid
 * Invariants: Timestamps must fall within 30-second skew window; nonces must be unique within replay window.
 */

pub mod nonces;
pub mod signatures;

pub use nonces::prune_nonces_now;
pub use signatures::{
    compute_cluster_mac, constant_time_str_eq, sign_outbound_packet, verify_inbound_packet,
    ClusterAuthError,
};
