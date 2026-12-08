//! Graft library — P2P node, gateway, and supporting modules.
//! The CLI binary and Tauri desktop both link this crate.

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
pub mod vanguard;
pub mod whisper;

pub use p2p::{
    parse_peer_addr, FeedItem, GraftRelayMode, ItemDetail, LibrarySnapshot, NatKind, Node,
    NodeApiStatus, NodeConfig, NodeStatus, StoragePinResult, TranscodeUploadResult,
};
