//! Graft library — P2P node, gateway, and supporting modules.
//! The CLI binary and Tauri desktop both link this crate.

// Protocol handlers and the node constructor take explicit, flat parameter lists (one per
// shared subsystem); bundling them into ad-hoc structs would only hide the wiring.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

/// `sim_event` log lines feed the Shadow result parser. They are compiled out of release
/// builds (the condition is a constant, so the arguments are still type-checked).
macro_rules! sim_info {
    ($($t:tt)*) => {
        if cfg!(feature = "sim") {
            ::tracing::info!($($t)*)
        }
    };
}
macro_rules! sim_warn {
    ($($t:tt)*) => {
        if cfg!(feature = "sim") {
            ::tracing::warn!($($t)*)
        }
    };
}

pub mod adversary;
pub mod audit;
pub mod comments;
pub mod compute;
pub mod discovery;
pub mod escrow;
pub mod gateway;
pub mod lease;
pub mod manifest;
pub mod moderation;
pub mod p2p;
pub mod pex;
pub mod pow;
pub mod reciprocity;
pub mod relay;
pub mod reputation;
#[cfg(feature = "sim")]
pub mod sim_driver;
pub mod storage;
pub mod sync;
pub mod util;
pub mod vanguard;
pub mod vanguard_registry;
pub mod whisper;

pub use p2p::{
    FeedItem, GraftRelayMode, ItemDetail, LibrarySnapshot, NatKind, Node, NodeApiStatus,
    NodeConfig, NodeStatus, StoragePinResult, TranscodeUploadResult, parse_peer_addr,
};
