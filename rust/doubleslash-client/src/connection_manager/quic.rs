//! QUIC peer session task.
//!
//! Transport contract for a direct peer session:
//! - **Reliable signaling** rides one long-lived unidirectional stream per
//!   direction, with 4-byte big-endian length-prefixed tagged frames
//!   (control / chat / file).
//! - **Direct audio** (`core.audio.opus`) rides QUIC **datagrams** (same
//!   `[AUDIO_TAG][id_len][peer_id][opus]` layout as before) so frames are not
//!   head-of-line blocked and do not open a stream per 20 ms packet.
//!
//! Inbound still accepts additional uni/bi streams (interop / older peers that
//! open one stream per message) and datagrams.

use crate::quic_relay_client::{next_uplink_frame, VoiceUplinkHold};
use crate::quic_tls::{write_signaling, SIGNAL_PROGRESS_TIMEOUT};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::internal::{DirectEndpoint, InternalEvent, PeerSender};

// ---------------------------------------------------------------------------
// QUIC peer session task
// ---------------------------------------------------------------------------

type Packet = crate::quic_relay_client::TimedDatagram<InternalEvent>;

#[derive(Clone)]
pub(super) struct MediaSenders {
    pub voice: mpsc::Sender<Packet>,
    pub video: mpsc::Sender<Packet>,
    pub content_audio: mpsc::Sender<Packet>,
}

impl MediaSenders {
    fn enqueue(&self, bytes: &[u8], peer_id: &str, endpoint: DirectEndpoint) {
        use doubleslash_features::channel_frame::{AUDIO_TAG, CONTENT_AUDIO_TAG, VIDEO_TAG};
        let lane = match bytes.first().copied() {
            Some(AUDIO_TAG) => &self.voice,
            Some(VIDEO_TAG) => &self.video,
            Some(CONTENT_AUDIO_TAG) => &self.content_audio,
            _ => return,
        };
        // Never wait behind video or occupy a reliable signaling slot.
        if let Ok(slot) = lane.try_reserve() {
            slot.send((
                std::time::Instant::now(),
                InternalEvent::QuicSignalingData {
                    peer_id: peer_id.to_owned(),
                    endpoint,
                    data: bytes.to_vec(),
                },
            ));
        }
    }
}

/// Manages a single QUIC peer connection.
///
/// - Opens a long-lived outbound uni stream for reliable signaling.
/// - Forwards reliable frames with length-prefix framing.
/// - Routes media directly via `Connection::send_datagram`.
/// - Reads inbound streams + datagrams into `InternalEvent::QuicSignalingData`.
/// - Emits `QuicConnected` once outbound channels are ready; `QuicDisconnected`
///   when the session ends.
pub(super) async fn run_quic_peer_session(
    connection: quinn::Connection,
    peer_id: String,
    internal_tx: mpsc::Sender<InternalEvent>,
    media: MediaSenders,
    voice_hold: Arc<VoiceUplinkHold>,
) {
    let device = connection
        .peer_identity()
        .and_then(|identity| {
            identity
                .downcast::<Vec<rustls::pki_types::CertificateDer>>()
                .ok()
        })
        .and_then(|certs| {
            certs
                .first()
                .and_then(crate::quic_tls::device_from_cert_der)
        });
    let endpoint = DirectEndpoint {
        device,
        connection_id: connection.stable_id(),
    };
    let (reliable, mut out_rx) = mpsc::channel(128);
    let out_tx = PeerSender::Live {
        reliable,
        connection: connection.clone(),
    };

    let _ = internal_tx
        .send(InternalEvent::QuicConnected {
            peer_id: peer_id.clone(),
            endpoint,
            out_tx,
        })
        .await;

    // Sample QUIC transport stats for the connection stats overlay.
    let stats_conn = connection.clone();
    let stats_tx = internal_tx.clone();
    let stats_peer = peer_id.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        let mut prev_bytes: u64 = 0;
        let mut prev_rtt_ms: Option<f64> = None;
        loop {
            interval.tick().await;
            if stats_conn.close_reason().is_some() {
                break;
            }
            let s = stats_conn.stats();
            let rtt_ms = s.path.rtt.as_secs_f64() * 1000.0;
            let sent = s.path.sent_packets;
            let lost = s.path.lost_packets;
            let packet_loss_pct = if sent > 0 {
                (lost as f64 / sent as f64) * 100.0
            } else {
                0.0
            };
            let jitter_ms = prev_rtt_ms.map(|prev| (rtt_ms - prev).abs()).unwrap_or(0.0);
            prev_rtt_ms = Some(rtt_ms);
            let bytes = s.udp_tx.bytes;
            let bandwidth_kbps = if prev_bytes > 0 && bytes >= prev_bytes {
                ((bytes - prev_bytes) * 8) as f64 / 2000.0
            } else {
                0.0
            };
            prev_bytes = bytes;
            let _ = stats_tx.try_send(InternalEvent::QuicStats {
                peer_id: stats_peer.clone(),
                rtt_ms,
                packet_loss_pct,
                jitter_ms,
                bandwidth_kbps,
            });
        }
    });

    let peer_id_w = peer_id.clone();
    let peer_id_r = peer_id.clone();

    // Outbound: one long-lived uni for reliable frames only.
    let write_conn = connection.clone();
    let mut write_task = tokio::spawn(async move {
        let mut send_stream: Option<quinn::SendStream> = None;
        // File chunks stay in `out_rx` while voice datagrams are using this
        // connection. Dropping the task (session end) cancels the park.
        let mut deferred = None;
        loop {
            let Some(bytes) = next_uplink_frame(&mut out_rx, &mut deferred, &voice_hold).await
            else {
                break;
            };
            for attempt in 0..2 {
                if send_stream.is_none() {
                    let Ok(Ok(stream)) =
                        tokio::time::timeout(SIGNAL_PROGRESS_TIMEOUT, write_conn.open_uni()).await
                    else {
                        warn!("QUIC signaling stream unavailable");
                        return;
                    };
                    send_stream = Some(stream);
                }
                let Some(stream) = send_stream.as_mut() else {
                    return;
                };
                let result = async {
                    write_signaling(
                        stream,
                        &(bytes.len() as u32).to_be_bytes(),
                        SIGNAL_PROGRESS_TIMEOUT,
                    )
                    .await?;
                    write_signaling(stream, &bytes, SIGNAL_PROGRESS_TIMEOUT).await
                }
                .await;
                match result {
                    Ok(()) => break,
                    Err(e) => {
                        // Never append another frame to a partial one. A credit
                        // timeout retires this route via the session select.
                        let _ = stream.reset(0u32.into());
                        if attempt == 1 || e.kind() == std::io::ErrorKind::TimedOut {
                            warn!("QUIC signaling write failed: {e}");
                            return;
                        }
                        send_stream = None;
                    }
                }
            }
        }
        if let Some(mut stream) = send_stream.take() {
            let _ = stream.finish();
        }
        debug!(
            "QUIC write task ended for {}",
            &peer_id_w[..8.min(peer_id_w.len())]
        );
    });

    // Accept loop: spawn a reader per inbound stream so long-lived signaling
    // streams do not head-of-line-block datagram reception (direct audio).
    let mut readers = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = readers.join_next(), if !readers.is_empty() => {
                if !matches!(result, Some(Ok(true))) { break; }
            }
            _ = &mut write_task => break,
            stream = connection.accept_uni() => {
                match stream {
                    Ok(recv_stream) => {
                        let peer = peer_id_r.clone();
                        let tx = internal_tx.clone();
                        readers.spawn(async move {
                            read_quic_signaling_stream(recv_stream, &peer, endpoint, &tx).await
                        });
                    }
                    Err(_) => break,
                }
            }
            stream = connection.accept_bi() => {
                match stream {
                    Ok((_send_stream, recv_stream)) => {
                        let peer = peer_id_r.clone();
                        let tx = internal_tx.clone();
                        readers.spawn(async move {
                            read_quic_signaling_stream(recv_stream, &peer, endpoint, &tx).await
                        });
                    }
                    Err(_) => break,
                }
            }
            dgram = connection.read_datagram() => {
                match dgram {
                    Ok(bytes) => media.enqueue(&bytes, &peer_id_r, endpoint),
                    Err(_) => break,
                }
            }
        }
    }

    readers.abort_all();
    write_task.abort();
    connection.close(0u32.into(), b"bye");
    let _ = internal_tx
        .send(InternalEvent::QuicDisconnected {
            peer_id: peer_id_r,
            endpoint: Some(endpoint),
        })
        .await;
}

/// Read length-prefixed frames until the stream ends.
///
/// Returns `false` only on a protocol hard-fail (frame too large) so the
/// session should tear down; stream EOF returns `true` (session may continue
/// on other streams / datagrams).
async fn read_quic_signaling_stream(
    mut recv_stream: quinn::RecvStream,
    peer_id: &str,
    endpoint: DirectEndpoint,
    internal_tx: &mpsc::Sender<InternalEvent>,
) -> bool {
    let mut len_buf = [0u8; 4];
    loop {
        match recv_stream.read_exact(&mut len_buf).await {
            Ok(()) => {}
            Err(_) => return true,
        }
        let frame_len = u32::from_be_bytes(len_buf) as usize;
        if frame_len > 4 * 1024 * 1024 {
            warn!(
                "QUIC signaling frame too large ({frame_len} bytes) from {}",
                &peer_id[..8.min(peer_id.len())]
            );
            return false;
        }
        let mut payload = vec![0u8; frame_len];
        match recv_stream.read_exact(&mut payload).await {
            Ok(()) => {
                let _ = internal_tx
                    .send(InternalEvent::QuicSignalingData {
                        peer_id: peer_id.to_owned(),
                        endpoint,
                        data: payload,
                    })
                    .await;
            }
            Err(_) => return true,
        }
    }
}
