/*
 * Ban registry and ban event hook modules.
 * Owned by: crates/security (bans)
 * Key deps: dashmap, once_cell
 * Invariants: Suspended entities reject traffic immediately.
 */

pub mod ban_list;
pub mod events;

pub use ban_list::BanList;
pub use events::{emit_ban_event, set_ban_event_sink, BanEvent, BanEventSink};
