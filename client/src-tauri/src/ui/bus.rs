//! Node work runs on the Tokio runtime. Results land on the GTK thread.

use std::future::Future;

use graft::p2p::{FeedItem, ItemDetail, LibrarySnapshot, NodeApiStatus};
use gtk::glib;

pub enum UiMsg {
    NodeStarted(Result<(), String>),
    Feed(Result<Vec<FeedItem>, String>),
    Thumb { id: String, bytes: Vec<u8> },
    Item(Result<ItemDetail, String>),
    Library(Result<LibrarySnapshot, String>),
    Status(Result<NodeApiStatus, String>),
    Ticket(Result<String, String>),
    Publish(Result<String, String>),
    Note(String),
}

pub fn spawn(rt: &tokio::runtime::Handle, tx: &glib::Sender<UiMsg>, fut: impl Future<Output = UiMsg> + Send + 'static) {
    let tx = tx.clone();
    rt.spawn(async move {
        let msg = fut.await;
        let _ = tx.send(msg);
    });
}

