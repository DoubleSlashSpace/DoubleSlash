//! Connection manager — signaling, QUIC transport, and invite handshake.
//!
//! Architecture:
//! - One [`ConnectionManager`] per session, owned by the application.
//! - An async `tokio::task` drives the WebSocket signaling loop.
//! - A `quinn::Endpoint` handles peer-to-peer QUIC connections.
//! - `mpsc` channels carry inbound events to the application layer.
//!
//! The manager itself is split under [`manager`]: routing, inbound dispatch,
//! room/group-key sessions, direct peer QUIC, and invite handshake — still one
//! type and one `run_inner` loop.

mod events;
mod internal;
pub mod manager;
mod quic;
mod ws;

#[cfg(test)]
mod tests;

pub use events::{ConnectionCommand, ConnectionEvent};
pub use manager::{should_use_private_room_invite, ConnectionManager};

/// Persist a new owner credential and wait for its live host to acknowledge it.
pub async fn reset_room_invites(
    rooms: std::sync::Arc<parking_lot::RwLock<crate::room_store::RoomStore>>,
    identity: std::sync::Arc<crate::identity::Identity>,
    tx: tokio::sync::mpsc::Sender<ConnectionCommand>,
    supernode_id: String,
    room_id: String,
) -> Result<(), String> {
    let room_store = std::sync::Arc::clone(&rooms);
    let owner = identity.public_id();
    let (room_cert, invite_token) = tokio::task::spawn_blocking(move || {
        room_store.write().rotate_room_secret(&room_id, &identity)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let pending =
        "The new invite is saved on this device. Reconnect to the room’s supernode to publish it.";
    tx.try_send(ConnectionCommand::PublishRoomSecretRotation {
        supernode_id,
        room_cert,
        invite_token,
        reply_tx,
    })
    .map_err(|_| pending.to_owned())?;
    match tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx).await {
        Ok(Ok(Ok(()))) => {
            let snapshot = rooms.read().own_device_snapshot(&owner);
            let _ = tx.try_send(ConnectionCommand::SyncOwnRooms {
                snapshot,
                reply_wanted: false,
            });
            Ok(())
        }
        Ok(Ok(Err(reason))) => Err(format!("{reason}. {pending}")),
        _ => Err(pending.to_owned()),
    }
}
