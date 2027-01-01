/*
 * Decoupled ban/unban event hook so the security crate can notify cluster fanout
 * without depending on the cluster or API crates.
 * Owned by: crates/security
 */

use once_cell::sync::Lazy;
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug)]
pub enum BanEvent {
    BanIp {
        ip: String,
        reason: String,
        ttl_secs: u64,
    },
    UnbanIp {
        ip: String,
    },
    BanKey {
        key_name: String,
        reason: String,
        ttl_secs: u64,
    },
    UnbanKey {
        key_name: String,
    },
}

pub type BanEventSink = Arc<dyn Fn(BanEvent) + Send + Sync>;

static BAN_EVENT_SINK: Lazy<RwLock<Option<BanEventSink>>> = Lazy::new(|| RwLock::new(None));

/// Registers the cluster broadcast sink for ban/unban events.
pub fn set_ban_event_sink(sink: BanEventSink) {
    if let Ok(mut guard) = BAN_EVENT_SINK.write() {
        *guard = Some(sink);
    }
}

/// Emits a ban event to the registered sink, if any.
pub fn emit_ban_event(event: BanEvent) {
    let sink = BAN_EVENT_SINK
        .read()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(sink) = sink {
        sink(event);
    }
}
