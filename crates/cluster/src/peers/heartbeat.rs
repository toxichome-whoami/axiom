/*
 * Background heartbeat prober for cluster peers.
 * Owned by: crates/cluster (peers)
 * Key deps: reqwest, tokio, crate::signing, axiom-metadata
 * Invariants: Probes run every 30 seconds; status writes are throttled to changes or 5-minute refreshes.
 */

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::events::broadcaster::HTTP_CLIENT;
use crate::signing::sign_outbound_packet;
use axiom_metadata::MetadataStore;

impl crate::events::broadcaster::ClusterBroadcaster {
    /// Background heartbeat prober that verifies peer connectivity and measures latency every 30 seconds.
    pub async fn run_heartbeat_loop() {
        let mut interval = tokio::time::interval(Duration::from_secs(30));

        loop {
            interval.tick().await;

            let peers = match MetadataStore::list_peers_cached().await {
                Ok(p) => p,
                Err(_) => continue,
            };

            if peers.is_empty() {
                continue;
            }

            let identity = match MetadataStore::get_or_create_cluster_identity().await {
                Ok(id) => id,
                Err(_) => continue,
            };
            let (my_node_id, _moniker, cluster_secret) = identity;
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;

            for peer in peers.iter() {
                let peer_url = peer.url.clone();
                let peer_node_id = peer.node_id.clone();
                let prev_status = peer.status.clone();
                let prev_seen = peer.last_seen_at;
                let my_id = my_node_id.clone();
                let secret = cluster_secret.clone();

                tokio::spawn(async move {
                    let target_url = format!(
                        "{}/internal/v1/cluster/ping",
                        peer_url.trim_end_matches('/')
                    );
                    let (node_header, ts_header, nonce_header, sig_header) =
                        sign_outbound_packet(&my_id, &secret, b"");

                    let start = Instant::now();
                    let res = HTTP_CLIENT
                        .get(&target_url)
                        .header("X-Axiom-Node-Id", node_header)
                        .header("X-Axiom-Timestamp", ts_header.to_string())
                        .header("X-Axiom-Nonce", nonce_header)
                        .header("X-Axiom-Signature", sig_header)
                        .send()
                        .await;

                    let latency_ms = start.elapsed().as_millis() as i64;
                    let next_status = match res {
                        Ok(resp) if resp.status().is_success() => "connected",
                        _ => "unreachable",
                    };

                    // Persist to SQLite only when status changes or every 5 minutes for latency refresh
                    if prev_status != next_status || now_unix.saturating_sub(prev_seen) >= 300 {
                        let _ = MetadataStore::update_peer_status(
                            &peer_node_id,
                            next_status,
                            latency_ms,
                        )
                        .await;
                    }
                });
            }
        }
    }
}
