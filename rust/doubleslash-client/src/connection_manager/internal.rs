//! Internal connection-manager state and helpers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::file_transfer::PreparedOffer;
use crate::protocol::SignalingMessage;
use crate::quic_relay_client::QuicRelayClient;
use doubleslash_features::device::{DeviceId, MAX_LIVE_DEVICE_ROUTES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DirectEndpoint {
    pub device: Option<DeviceId>,
    pub connection_id: usize,
}

// ---------------------------------------------------------------------------
// Peer connection tracking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PeerConnectionState {
    Disconnected,
    Connecting,
    Connected,
}

/// Outbound frame from the connection manager to a live QUIC peer session.
#[derive(Debug)]
pub(super) enum PeerOutbound {
    /// Tagged frame on the long-lived reliable signaling stream
    /// (length-prefixed by the session write task).
    Reliable(Vec<u8>),
    /// Unreliable QUIC datagram (direct audio). Payload is the full wire
    /// frame including the channel tag.
    Datagram(Vec<u8>),
}

/// Keep both paths tied to the same selected device and connection.
/// Datagrams go straight to Quinn's bounded datagram buffer, even while
/// reliable writes are waiting for stream credit.
#[derive(Clone, Debug)]
pub(super) enum PeerSender {
    Live {
        reliable: mpsc::Sender<Vec<u8>>,
        connection: quinn::Connection,
    },
    #[cfg(test)]
    Capture(mpsc::Sender<PeerOutbound>),
}

impl PeerSender {
    pub(super) fn try_send(&self, msg: PeerOutbound) -> Result<(), ()> {
        match self {
            Self::Live {
                reliable,
                connection,
            } => match msg {
                PeerOutbound::Reliable(bytes) => reliable.try_send(bytes).map_err(|_| ()),
                PeerOutbound::Datagram(bytes) => {
                    connection.send_datagram(bytes.into()).map_err(|_| ())
                }
            },
            #[cfg(test)]
            Self::Capture(tx) => tx.try_send(msg).map_err(|_| ()),
        }
    }

    fn same_channel(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Live { reliable: a, .. }, Self::Live { reliable: b, .. }) => a.same_channel(b),
            #[cfg(test)]
            (Self::Capture(a), Self::Capture(b)) => a.same_channel(b),
            #[cfg(test)]
            _ => false,
        }
    }
}

#[derive(Debug)]
pub(super) struct PeerConnection {
    pub(super) peer_id: String,
    pub(super) state: PeerConnectionState,
    /// Outbound path into `run_quic_peer_session` (reliable + datagram).
    pub(super) quic_out_tx: Option<PeerSender>,
    pub(super) connected_at: Option<Instant>,
    pub(super) endpoints: BTreeMap<Option<DeviceId>, (usize, PeerSender)>,
}

impl PeerConnection {
    pub(super) fn new(peer_id: impl Into<String>) -> Self {
        Self {
            peer_id: peer_id.into(),
            state: PeerConnectionState::Disconnected,
            quic_out_tx: None,
            connected_at: None,
            endpoints: BTreeMap::new(),
        }
    }

    pub(super) fn register_endpoint(&mut self, endpoint: DirectEndpoint, tx: PeerSender) -> bool {
        if endpoint.device.is_some()
            && !self.endpoints.contains_key(&endpoint.device)
            && self
                .endpoints
                .keys()
                .filter(|device| device.is_some())
                .count()
                >= MAX_LIVE_DEVICE_ROUTES
        {
            return false;
        }
        self.endpoints
            .insert(endpoint.device, (endpoint.connection_id, tx));
        self.refresh_endpoint_state();
        true
    }

    pub(super) fn has_endpoint(&self, endpoint: DirectEndpoint) -> bool {
        self.endpoints
            .get(&endpoint.device)
            .is_some_and(|(id, _)| *id == endpoint.connection_id)
    }

    pub(super) fn remove_endpoint(&mut self, endpoint: DirectEndpoint) -> bool {
        if !self.has_endpoint(endpoint) {
            return false;
        }
        self.endpoints.remove(&endpoint.device);
        self.refresh_endpoint_state();
        true
    }

    fn refresh_endpoint_state(&mut self) {
        // A sibling arriving must not move an existing media stream.
        if !self.quic_out_tx.as_ref().is_some_and(|selected| {
            self.endpoints
                .values()
                .any(|(_, tx)| tx.same_channel(selected))
        }) {
            self.quic_out_tx = self.endpoints.values().next().map(|(_, tx)| tx.clone());
        }
        self.state = if self.quic_out_tx.is_some() {
            PeerConnectionState::Connected
        } else {
            PeerConnectionState::Disconnected
        };
    }
}

// ---------------------------------------------------------------------------
// Internal QUIC / WebSocket events (task → connection manager)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) enum InternalEvent {
    QuicConnected {
        peer_id: String,
        endpoint: DirectEndpoint,
        out_tx: PeerSender,
    },
    QuicDisconnected {
        peer_id: String,
        endpoint: Option<DirectEndpoint>,
    },
    QuicStats {
        peer_id: String,
        rtt_ms: f64,
        packet_loss_pct: f64,
        jitter_ms: f64,
        bandwidth_kbps: f64,
    },
    QuicSignalingData {
        peer_id: String,
        endpoint: DirectEndpoint,
        data: Vec<u8>,
    },
    WsConnected {
        generation: u64,
        peer_id: String,
    },
    DeviceRoutingUnsupported {
        generation: u64,
        peer_id: String,
    },
    WsDisconnected {
        generation: u64,
        peer_id: String,
    },
    WsSignalingMessage {
        generation: u64,
        /// Identity pubkey of the supernode that delivered this frame.
        supernode_id: String,
        msg: SignalingMessage,
    },

    RelayClientReady {
        generation: u64,
        supernode_id: String,
        client: Option<Arc<QuicRelayClient>>,
    },

    /// The coordinated moment to dial a peer for NAT hole punching has
    /// arrived. Posted by the timer task spawned when `PUNCH_READY` lands,
    /// because the punch is only useful if both sides send their first packet
    /// at roughly the same time — a dial issued when the message arrives would
    /// be too early for whichever peer the supernode reached first.
    PunchNow {
        peer_id: String,
        host: String,
        port: u16,
    },

    /// A UPnP gateway told us the router's external address. Only a hint:
    /// behind carrier-grade NAT this is still a private address, so it is
    /// used until something that observes us from outside disagrees.
    UpnpGateway {
        external_ip: String,
    },

    /// A file the user is sending has been hashed off the loop.
    OfferPrepared {
        target: OfferTarget,
        rel_path: String,
        transfer_id: String,
        purpose: String,
        /// Advertisement window copied from the share command. A later
        /// settings change does not rewrite an offer already being hashed.
        offer_ttl_secs: f64,
        result: Result<PreparedOffer, String>,
    },
    /// A streamed download's `.part` file has been hashed off the loop.
    FileHashed {
        transfer_id: String,
        /// The download belongs to the room file manager, not the 1:1 one.
        room: bool,
        result: Result<String, String>,
    },
}

/// Where a file being prepared will be offered.
#[derive(Debug)]
pub(super) enum OfferTarget {
    Peer {
        peer_id: String,
    },
    Room {
        supernode_id: String,
        room_id: String,
    },
}

// ---------------------------------------------------------------------------
// Channel-drop metrics
// ---------------------------------------------------------------------------

/// Process-wide counters for messages dropped because a bounded channel was
/// full (`try_send` on hot paths). Purely diagnostic: senders stay non-blocking
/// (the manager must never await into its own worker tasks — see the WS task's
/// awaited sends in the other direction), but drops become countable and are
/// warn!-logged at power-of-two totals instead of vanishing silently.
pub(super) mod drop_metrics {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// ConnectionManager → app-layer [`super::super::events::ConnectionEvent`] channel.
    pub(in crate::connection_manager) static APP_EVENTS: AtomicU64 = AtomicU64::new(0);
    /// ConnectionManager → supernode WebSocket outbound channel.
    pub(in crate::connection_manager) static WS_OUTBOUND: AtomicU64 = AtomicU64::new(0);
    /// ConnectionManager → direct QUIC peer-session outbound channel.
    pub(in crate::connection_manager) static PEER_OUTBOUND: AtomicU64 = AtomicU64::new(0);

    /// Record one drop; returns the running total so callers can rate-limit
    /// their logging (`total.is_power_of_two()`).
    pub(in crate::connection_manager) fn note(counter: &AtomicU64) -> u64 {
        counter.fetch_add(1, Ordering::Relaxed) + 1
    }
}

// ---------------------------------------------------------------------------
// SupernodeSession
// ---------------------------------------------------------------------------

pub(super) struct SupernodeSession {
    pub generation: u64,
    pub(super) peer_id: String,
    pub(super) ws_url: String,
    /// Dial list the WebSocket task rotates through. The manager appends a
    /// hostname learned from `SupernodeInfo` so the next retry can use it.
    pub(super) ws_candidates: Arc<Mutex<Vec<String>>>,
    pub(super) send_tx: mpsc::Sender<WsMessage>,
    pub(super) connected: bool,
    pub(super) ws_task: tokio::task::JoinHandle<()>,
    /// Raised when the platform reports the local network moved under us.
    ///
    /// Wakes the session's `supernode_ws_task` whether it is running a socket
    /// or waiting out a reconnect backoff. A socket left on a vanished source
    /// address never errors, so without an outside nudge the only thing that
    /// recovers it is the task's own idle deadline.
    pub(super) reconnect_now: Arc<Notify>,
}

#[cfg(test)]
pub(super) fn host_from_url(url: &str) -> Option<String> {
    let after_scheme = url.split("://").last().unwrap_or(url);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

#[cfg(test)]
pub(super) fn is_loopback_or_wildcard(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "::")
}

// ---------------------------------------------------------------------------
// PendingInvite
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(super) struct PendingInvite {
    pub(super) inviter_peer_id: String,
    pub(super) inviter_identity_pub: String,
    pub(super) invite_id: String,
    pub(super) relay_hint: String,
    pub(super) lan_hint: String,
    pub(super) is_supernode: bool,
    pub(super) created_at: Instant,
    /// When the inviter refused this handshake, if it has.
    ///
    /// Provisional: every device signed in as the inviter receives the INIT,
    /// and only the one that minted the invite recognises it — a sibling's
    /// refusal can arrive just before the minting device's accept. So a refusal
    /// only fails the invite once [`INVITE_REJECT_GRACE`] passes without one.
    pub(super) rejected_at: Option<Instant>,
    pub(super) reject_reason: String,
}

pub(super) const INVITE_TTL: Duration = Duration::from_secs(5 * 60);

/// How long a refused invite waits for an accept from another of the
/// inviter's devices before it is reported as failed.
pub(super) const INVITE_REJECT_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub(super) struct PeerTransportStats {
    pub(super) rtt_ms: f64,
    pub(super) packet_loss_pct: f64,
    pub(super) jitter_ms: f64,
    pub(super) bandwidth_kbps: f64,
}

/// Application-level Ping/Pong RTT tracking for supernode WebSocket sessions.
#[derive(Debug, Clone, Default)]
pub(super) struct SupernodePingTracker {
    pending_since: Option<Instant>,
    pings_sent: u32,
    pongs_recv: u32,
    last_rtt_ms: f64,
    prev_rtt_ms: Option<f64>,
}

impl SupernodePingTracker {
    pub(super) fn note_ping_sent(&mut self) {
        self.pings_sent = self.pings_sent.saturating_add(1);
        self.pending_since = Some(Instant::now());
    }

    pub(super) fn note_pong(&mut self) -> Option<PeerTransportStats> {
        let sent_at = self.pending_since.take()?;
        self.pongs_recv = self.pongs_recv.saturating_add(1);
        let rtt_ms = sent_at.elapsed().as_secs_f64() * 1000.0;
        let jitter_ms = self
            .prev_rtt_ms
            .or_else(|| (self.last_rtt_ms > 0.0).then_some(self.last_rtt_ms))
            .map(|prev| (rtt_ms - prev).abs())
            .unwrap_or(0.0);
        self.prev_rtt_ms = Some(self.last_rtt_ms);
        self.last_rtt_ms = rtt_ms;
        let packet_loss_pct = if self.pings_sent > 0 {
            ((self.pings_sent.saturating_sub(self.pongs_recv)) as f64 / self.pings_sent as f64)
                * 100.0
        } else {
            0.0
        };
        if self.pings_sent > 20 {
            self.pings_sent = 10;
            self.pongs_recv = (self.pongs_recv / 2).max(1);
        }
        Some(PeerTransportStats {
            rtt_ms,
            packet_loss_pct,
            jitter_ms,
            bandwidth_kbps: 0.0,
        })
    }
}

#[cfg(test)]
mod ping_tracker_tests {
    use super::*;

    #[test]
    fn supernode_ping_tracker_rtt_and_loss() {
        let mut t = SupernodePingTracker::default();
        t.note_ping_sent();
        std::thread::sleep(Duration::from_millis(5));
        let stats = t.note_pong().expect("pong");
        assert!(stats.rtt_ms >= 4.0);
        assert_eq!(stats.packet_loss_pct, 0.0);

        t.note_ping_sent();
        let stats2 = t.note_pong().expect("second pong");
        assert!(stats2.jitter_ms >= 0.0);

        t.note_ping_sent();
        t.note_ping_sent();
        let stats3 = t.note_pong().expect("third pong");
        assert!(stats3.packet_loss_pct >= 0.0 && stats3.packet_loss_pct <= 100.0);
    }
}
