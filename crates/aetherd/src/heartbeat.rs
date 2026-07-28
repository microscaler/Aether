// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Node-side heartbeat (deadman switch).
//!
//! After a node registers, it must periodically renew its lease with the
//! aggregator via `SendHeartbeat`. A node that stops heartbeating is pruned from
//! the registry and — if it hosts workloads — fenced (STONITH) so its VMs can be
//! safely recovered elsewhere. This is the workload-plane liveness signal: it
//! answers "is this daemon alive?", complementing out-of-band hardware liveness
//! (iLO / HPE OneView), which the fencer consults before actually powering a
//! node off.

use std::time::Duration;

use aether_auth::proto::aether_aggregator_client::AetherAggregatorClient;
use aether_auth::proto::HeartbeatRequest;
use tonic::transport::Channel;

/// Default heartbeat cadence. Kept well under the aggregator's prune threshold
/// (15s) so a couple of dropped beats don't trigger a false-positive fence.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Spawn a background task that renews this node's lease every `interval`.
///
/// The task runs for the life of the process. Transient failures are logged and
/// retried on the next tick rather than aborting the loop, so a brief aggregator
/// blip doesn't permanently stop heartbeating.
pub fn spawn_heartbeat(
    client: AetherAggregatorClient<Channel>,
    node_id: String,
    token: String,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut client = client;
        let mut ticker = tokio::time::interval(interval);
        // If a beat is delayed, don't burst to catch up — just resume cadence.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let request = tonic::Request::new(HeartbeatRequest {
                node_id: node_id.clone(),
                token: token.clone(),
            });
            if let Err(e) = client.send_heartbeat(request).await {
                log::warn!("heartbeat failed for {node_id}: {e}");
            }
        }
    })
}
