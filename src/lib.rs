//! Graft library — P2P node, gateway, and supporting modules.
//! The CLI binary and Tauri desktop both link this crate.

// Protocol handlers and the node constructor take explicit, flat parameter lists (one per
// shared subsystem); bundling them into ad-hoc structs would only hide the wiring.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

pub mod audit;
pub mod comments;
pub mod compute;
pub mod escrow;
pub mod gateway;
pub mod gateway_ui;
pub mod lease;
pub mod manifest;
pub mod moderation;
pub mod p2p;
pub mod pex;
pub mod pow;
pub mod reciprocity;
pub mod relay;
pub mod sim_driver;
pub mod storage;
pub mod sync;
pub mod vanguard;
pub mod whisper;

pub use p2p::{
    FeedItem, GraftRelayMode, ItemDetail, LibrarySnapshot, NatKind, Node, NodeApiStatus,
    NodeConfig, NodeStatus, StoragePinResult, TranscodeUploadResult, parse_peer_addr,
};
