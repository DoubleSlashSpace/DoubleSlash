use super::events::ConnectionEvent;
use super::internal::{host_from_url, is_loopback_or_wildcard};
use super::manager::{
    accept_group_key_epoch, build_room_invite_url, elected_keyer_for, group_key_request_backoff,
    is_elected_keyer, may_send_room_e2e_content, normalize_room_type, parse_quic_lan_hint,
    parse_room_invite, peer_quic_endpoint, peer_reconnect_backoff, plan_cluster_failover,
    room_scope_key, should_auto_join_on_room_created, should_fanout_peer_relay,
    should_mint_first_room_key, should_reseal_to_lagging_member, should_track_pending_materialize,
    should_use_private_room_invite, union_members_for_room, FailoverPlan, RoomInvitePayload,
    MAX_EPOCH_ADVANCE, ROOM_INVITE_SCHEMA,
};
use super::ConnectionManager;
use crate::protocol::MessageType;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

#[test]
fn device_signaling_is_rejected_until_registration_is_negotiated() {
    use crate::identity::Identity;
    use crate::protocol::SignalingMessage;
    use base64::Engine;
    let identity = Identity::generate();
    for source in [true, false] {
        let mut message = SignalingMessage::new(MessageType::Ping, identity.public_id());
        if source {
            message.source_device = Some(doubleslash_features::DeviceId([1; 32]));
        } else {
            message.target = Some(identity.public_id());
            message.target_device = Some(doubleslash_features::DeviceId([2; 32]));
        }
        message.signature = Some(
            base64::engine::general_purpose::URL_SAFE
                .encode(identity.sign(&message.canonical_bytes().unwrap())),
        );
        assert!(!ConnectionManager::verify_inbound_signature_for_test(
            &message
        ));
    }
}

#[tokio::test]
async fn portal_fetch_wait_does_not_block_relay_events() {
    let mut context = harness::test_cm();
    let mut outbound = context.cm.test_add_supernode_session("supernode");
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    tokio::time::timeout(
        Duration::from_millis(100),
        context
            .cm
            .handle_fetch_web_app("supernode".into(), "/index.html".into(), None, reply_tx),
    )
    .await
    .expect("portal fetch must yield the manager to process RelayGranted and RelayClientReady");
    assert!(outbound.try_recv().is_ok());
    assert!(matches!(
        reply_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let (second_tx, second_rx) = tokio::sync::oneshot::channel();
    context
        .cm
        .handle_fetch_web_app("supernode".into(), "/index.html".into(), None, second_tx)
        .await;
    assert!(
        outbound.try_recv().is_err(),
        "concurrent fetches share one relay request"
    );
    context
        .cm
        .spawn_relay_client_connect("supernode".into(), "127.0.0.1".into(), 1, false);
    let generation = context.cm.test_dial_generation("supernode");
    context
        .cm
        .handle_internal_event(super::internal::InternalEvent::RelayClientReady {
            generation,
            supernode_id: "supernode".into(),
            client: None,
        })
        .await;
    assert_eq!(
        reply_rx.await.unwrap().unwrap_err(),
        "relay connection failed"
    );
    assert_eq!(
        second_rx.await.unwrap().unwrap_err(),
        "relay connection failed"
    );
}

#[tokio::test(start_paused = true)]
async fn portal_fetch_timeout_allows_retry() {
    let mut context = harness::test_cm();
    let mut outbound = context.cm.test_add_supernode_session("supernode");
    for _ in 0..2 {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        context
            .cm
            .handle_fetch_web_app("supernode".into(), "/index.html".into(), None, reply_tx)
            .await;
        assert!(
            outbound.try_recv().is_ok(),
            "expired waiter must not suppress retry"
        );
        assert_eq!(
            reply_rx.await.unwrap().unwrap_err(),
            "timed out waiting for QUIC relay"
        );
    }
}

#[test]
fn file_payload_stays_on_one_transport() {
    assert!(ConnectionManager::is_ordered_file_payload(
        &MessageType::FileTransferChunk
    ));
    assert!(ConnectionManager::is_ordered_file_payload(
        &MessageType::FileTransferComplete
    ));
    assert!(ConnectionManager::is_ordered_file_payload(
        &MessageType::SfuFileChunk
    ));
    assert!(ConnectionManager::is_ordered_file_payload(
        &MessageType::SfuFileComplete
    ));
    assert!(!ConnectionManager::is_ordered_file_payload(
        &MessageType::SfuFileOffer
    ));
    assert!(!ConnectionManager::is_ordered_file_payload(
        &MessageType::ChatMessage
    ));
}

#[test]
fn parses_saved_quic_endpoints() {
    assert_eq!(
        parse_quic_lan_hint("quic://192.168.1.20:61046"),
        Some(("192.168.1.20".to_owned(), 61046))
    );
    assert_eq!(
        parse_quic_lan_hint("udp://[2001:db8::1]:61047"),
        Some(("2001:db8::1".to_owned(), 61047))
    );
    assert_eq!(parse_quic_lan_hint("quic://localhost:0"), None);
}

#[test]
fn peer_endpoint_prefers_persisted_hint() {
    let record = crate::peer_store::PeerRecord {
        relay_hints: vec!["quic://10.0.0.8:61048".to_owned()],
        quic_port: 61049,
        ..Default::default()
    };
    assert_eq!(
        peer_quic_endpoint(&record),
        Some(("10.0.0.8".to_owned(), 61048))
    );
}

#[test]
fn host_from_url_variants() {
    assert_eq!(
        host_from_url("ws://1.2.3.4:34935/sig").as_deref(),
        Some("1.2.3.4")
    );
    assert_eq!(
        host_from_url("wss://relay.example:443").as_deref(),
        Some("relay.example")
    );
    assert_eq!(
        host_from_url("https://localhost:8443").as_deref(),
        Some("localhost")
    );
    assert_eq!(
        host_from_url("relay.example:34935").as_deref(),
        Some("relay.example")
    );
    assert_eq!(
        host_from_url("ws://user@host:80/x").as_deref(),
        Some("host")
    );
    assert_eq!(host_from_url("https://[::1]:8443").as_deref(), Some("::1"));
    assert_eq!(
        host_from_url("https://[2001:db8::1]:8443").as_deref(),
        Some("2001:db8::1")
    );
    assert_eq!(host_from_url(""), None);
}

/// Reduce a minted room invite to the base64url payload `parse_room_invite`
/// consumes. Invites ship as https links, so the test cannot slice a scheme
/// prefix off the front any more.
fn room_payload(url: &str) -> String {
    let rest = doubleslash_features::normalize_app_url(url).expect("invite URL must normalize");
    rest.strip_prefix("room#")
        .expect("room invite action prefix")
        .to_owned()
}

#[test]
fn room_invite_url_round_trips() {
    let url = build_room_invite_url(
        "supernode-identity-pub",
        "wss://relay.example:443/sig",
        "room-abc",
        "Team Standup",
        "private",
        "f4052efe6d931922582f2f4ef4cec47f",
        1_800_000_000,
        "",
        "",
        "",
        "",
    );
    assert!(
        url.starts_with("https://doubleslash.space/r#"),
        "url = {url}"
    );
    let encoded = room_payload(&url);
    assert_eq!(
        parse_room_invite(&encoded).unwrap(),
        RoomInvitePayload {
            supernode_id: "supernode-identity-pub".into(),
            supernode_hint: "wss://relay.example:443/sig".into(),
            room_id: "room-abc".into(),
            room_name: "Team Standup".into(),
            room_type: "private".into(),
            invite_token: "f4052efe6d931922582f2f4ef4cec47f".into(),
            expires_at: 1_800_000_000,
            space_root: String::new(),
            space_proof: String::new(),
            space_grant: String::new(),
            room_cert: String::new(),
        }
    );
}

/// Space proof-based admission fields survive the invite round-trip as nested
/// JSON objects, so a joiner can forward them to the supernode for verification.
#[test]
fn room_invite_carries_space_fields() {
    let root = r#"{"schema":1,"space_id":"srv0","epoch":3,"root_hash":"ab","node_count":2,"issued_at":9,"signer":"OWNER","signature":"SIG"}"#;
    let proof = r#"{"schema":1,"node":{"node_id":"r","parent_id":"srv0","kind":"room","name":"R","node_type":"public","owner_pub":"OWNER","invite_policy":"","inherit":false,"key_commit":""},"leaf_index":0,"path":[],"epoch":3}"#;
    let grant = r#"{"schema":1,"node_id":"r","epoch":3,"grantee_pub":"BEE","expires_at":0,"signature":"GSIG"}"#;
    let url = build_room_invite_url(
        "sn",
        "wss://h:443",
        "r",
        "R",
        "public",
        "",
        0,
        root,
        proof,
        grant,
        "",
    );
    let encoded = room_payload(&url);
    let got = parse_room_invite(&encoded).unwrap();
    // Re-parse the extracted JSON text and compare structurally (key order may
    // differ after the round-trip, but the fields — and thus signatures — match).
    let as_val = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
    assert_eq!(as_val(&got.space_root), as_val(root));
    assert_eq!(as_val(&got.space_proof), as_val(proof));
    assert_eq!(as_val(&got.space_grant), as_val(grant));

    // An invite without space fields yields empty strings (not "null").
    let plain = build_room_invite_url(
        "sn",
        "wss://h:443",
        "r",
        "R",
        "public",
        "tok",
        0,
        "",
        "",
        "",
        "",
    );
    let plain_got = parse_room_invite(&room_payload(&plain)).unwrap();
    assert!(plain_got.space_root.is_empty() && plain_got.space_proof.is_empty());
}

/// Invites minted before `room_type` existed (and any with it blank) default to
/// private — the only kind that existed then — so the token path still runs.
#[test]
fn room_invite_defaults_room_type_to_private() {
    let bare = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        br#"{"v":1,"supernode_id":"s","room_id":"r"}"#,
    );
    assert_eq!(parse_room_invite(&bare).unwrap().room_type, "private");
}

/// Wire-format field stability guard for the room invite payload.
///
/// If you rename a field, keep the JSON key stable and update this list; a real
/// wire change must bump `ROOM_INVITE_SCHEMA` and add migration in
/// `parse_room_invite`.
#[test]
fn room_invite_wire_fields_are_stable() {
    let url = build_room_invite_url(
        "sn",
        "wss://h:443",
        "r",
        "n",
        "private",
        "tok",
        42,
        "",
        "",
        "",
        "",
    );
    let encoded = room_payload(&url);
    let json_bytes =
        base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &encoded)
            .unwrap();
    let obj: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
    for key in [
        "v",
        "supernode_id",
        "supernode_hint",
        "room_id",
        "room_name",
        "room_type",
        "invite_token",
        "expires_at",
    ] {
        assert!(
            obj.get(key).is_some(),
            "room invite wire field missing or renamed: `{key}`"
        );
    }
    assert_eq!(obj["v"].as_u64(), Some(ROOM_INVITE_SCHEMA as u64));
}

#[test]
fn room_invite_rejects_missing_required_fields() {
    // Missing supernode_id.
    let bad = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        br#"{"v":1,"room_id":"r"}"#,
    );
    assert!(parse_room_invite(&bad).is_err());
    // Unknown future schema version is refused.
    let future = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        br#"{"v":999,"supernode_id":"s","room_id":"r"}"#,
    );
    assert!(parse_room_invite(&future).is_err());
}

#[test]
fn personal_invite_url_includes_ephemeral_and_lan_hint() {
    // AcceptInvite fails closed without inviter_ephemeral_pub; generation must
    // always mint one. Also ship a lan_hint for the direct-QUIC dial path.
    let mut t = harness::test_cm();
    let url =
        t.cm.generate_invite_url()
            .expect("generate_invite_url should succeed with a QUIC endpoint");
    // Shared invites are minted as https so chat clients linkify them; the
    // payload still rides in the fragment, unchanged.
    assert!(url.starts_with("https://doubleslash.space/i#"), "url={url}");
    let rest = doubleslash_features::normalize_app_url(&url).expect("invite URL must normalize");
    let encoded = rest.strip_prefix("invite#").expect("invite action prefix");
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        encoded.trim_end_matches('='),
    )
    .expect("invite payload must be base64url");
    let payload: serde_json::Value = serde_json::from_slice(&bytes).expect("invite JSON");
    let eph = payload
        .get("inviter_ephemeral_pub")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        !eph.is_empty(),
        "personal invites must include inviter_ephemeral_pub; got {payload}"
    );
    // lan_hint is best-effort (requires a bound QUIC listener); when present it
    // must be a quic:// endpoint for the direct dial path.
    if let Some(lan) = payload.get("lan_hint").and_then(|v| v.as_str()) {
        assert!(
            lan.starts_with("quic://"),
            "lan_hint must be a quic:// URL when present; got {payload}"
        );
    }
    assert_eq!(
        payload.get("inviter_identity_pub").and_then(|v| v.as_str()),
        Some(t.identity.public_id().as_str())
    );
}

#[tokio::test]
async fn personal_invite_sends_init_via_shared_supernode_when_online() {
    // Two local peers sharing a supernode must complete trust without LAN QUIC.
    use crate::protocol::MessageType;
    use serde_json::Value;

    let mut inviter = harness::test_cm();
    let mut joiner = harness::test_cm();

    let url = inviter
        .cm
        .generate_invite_url()
        .expect("inviter generates personal invite");

    // Both already online on the same supernode (room co-presence case).
    let sn_id = "SN-SHARED";
    let mut inviter_ws = inviter.cm.test_add_supernode_session(sn_id);
    let mut joiner_ws = joiner.cm.test_add_supernode_session(sn_id);

    joiner.cm.handle_accept_invite(url).await;

    // Joiner must emit InviteHandshakeInit targeted at inviter identity via
    // supernode fan-out (no direct QUIC session exists in this harness).
    let outbound = harness::drain_ws(&mut joiner_ws);
    let init = outbound
        .iter()
        .find(|m| m.msg_type == MessageType::InviteHandshakeInit)
        .expect("joiner must send InviteHandshakeInit over supernode relay");
    assert_eq!(
        init.target.as_deref(),
        Some(inviter.identity.public_id().as_str()),
        "INIT must target inviter public_id for supernode socket lookup"
    );
    let invite_id = init
        .payload
        .get("invite_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    assert!(!invite_id.is_empty());

    // Deliver INIT to the inviter (what the supernode would relay).
    inviter.cm.handle_inbound(init.clone()).await;

    assert!(
        inviter
            .store
            .read()
            .get_by_identity(&joiner.identity.public_id())
            .is_some(),
        "inviter PeerStore must list the joiner after INIT"
    );

    // ACCEPT is peer-targeted after the inviter has just trusted the joiner, so
    // dispatch_outbound may wrap it in EncryptedSignal for supernode opacity.
    // Deliver the raw outbound frame(s) to the joiner the same way a supernode
    // would (opaque relay) — handle_inbound unwraps EncryptedSignal itself.
    let inviter_out = harness::drain_ws(&mut inviter_ws);
    assert!(
        !inviter_out.is_empty(),
        "inviter must emit at least one reply frame after INIT"
    );
    let mut joiner_trusted = false;
    for frame in inviter_out {
        assert_eq!(
            frame.target.as_deref(),
            Some(joiner.identity.public_id().as_str()),
            "replies must target joiner public_id for supernode relay; got {:?}",
            frame.msg_type
        );
        joiner.cm.handle_inbound(frame).await;
        if joiner
            .store
            .read()
            .get_by_identity(&inviter.identity.public_id())
            .is_some()
        {
            joiner_trusted = true;
            break;
        }
    }
    assert!(
        joiner_trusted,
        "joiner PeerStore must list the inviter after ACCEPT (invite_id={invite_id})"
    );
}

#[test]
fn loopback_detection() {
    for h in ["localhost", "127.0.0.1", "0.0.0.0", "::1", "::"] {
        assert!(
            is_loopback_or_wildcard(h),
            "{h} should be loopback/wildcard"
        );
    }
    for h in ["1.2.3.4", "relay.example", "example.com"] {
        assert!(!is_loopback_or_wildcard(h), "{h} should be routable");
    }
}

#[test]
fn trusted_sender_gate_resolves_and_excludes() {
    use crate::identity::Identity;
    use crate::peer_store::{PeerRecord, PeerStore};
    use parking_lot::RwLock;
    use std::sync::Arc;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let id = Identity::generate();
    let mut store = PeerStore::open(&id, Some(&dir.path().join("peers.dat"))).unwrap();

    store.upsert(PeerRecord {
        peer_id: "hexpeerid".to_owned(),
        identity_pub: "base64identity".to_owned(),
        handle: "Trusted".to_owned(),
        ..Default::default()
    });
    store.upsert(PeerRecord {
        peer_id: "hexblocked".to_owned(),
        identity_pub: "base64blocked".to_owned(),
        blocked: true,
        ..Default::default()
    });
    store.upsert(PeerRecord {
        peer_id: "hexrevoked".to_owned(),
        identity_pub: "base64revoked".to_owned(),
        revoked: true,
        ..Default::default()
    });

    let store = Arc::new(RwLock::new(store));

    assert!(ConnectionManager::is_trusted_sender(
        &store,
        "base64identity"
    ));
    assert!(ConnectionManager::is_trusted_sender(&store, "hexpeerid"));
    assert!(!ConnectionManager::is_trusted_sender(&store, "stranger"));
    assert!(!ConnectionManager::is_trusted_sender(
        &store,
        "base64blocked"
    ));
    assert!(!ConnectionManager::is_trusted_sender(
        &store,
        "base64revoked"
    ));
}

#[test]
fn verify_inbound_signature_rejects_stale_and_future_timestamps() {
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use base64::Engine;

    const MAX_AGE: f64 = 300.0;
    let id = Identity::generate();

    let signed = |timestamp: f64| -> SignalingMessage {
        let mut msg = SignalingMessage::new(MessageType::ChatMessage, id.public_id());
        msg.timestamp = timestamp;
        msg.target = Some("peer-target".to_owned());
        let canonical = msg.canonical_bytes().expect("canonical");
        let sig = id.sign(&canonical);
        msg.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
        msg
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    assert!(ConnectionManager::verify_inbound_signature_for_test(
        &signed(now)
    ));
    assert!(!ConnectionManager::verify_inbound_signature_for_test(
        &signed(now - MAX_AGE - 1.0)
    ));
    assert!(!ConnectionManager::verify_inbound_signature_for_test(
        &signed(now + MAX_AGE + 1.0)
    ));
}

/// End-to-end guard for the supernode-relay `EncryptedSignal` envelope: two
/// paired peers derive the same pairwise key, the wrapped wire form leaks no
/// plaintext, and the inner message survives the round-trip with its own
/// signature intact. Mirrors the format produced by `maybe_wrap_for_relay`
/// and consumed by the inbound `EncryptedSignal` arm.
#[test]
fn encrypted_signal_envelope_round_trips_and_hides_plaintext() {
    use crate::crypto::{b64url_decode, b64url_encode, decrypt_blob, encrypt_blob};
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use base64::Engine;
    use serde_json::Value;

    let alice = Identity::generate();
    let bob = Identity::generate();

    // Alice builds + signs an inner ChatMessage targeted at Bob.
    let mut inner = SignalingMessage::new(MessageType::ChatMessage, alice.public_id());
    inner.target = Some(bob.public_id());
    inner
        .payload
        .insert("body".into(), Value::String("secret hi".into()));
    inner
        .payload
        .insert("message_id".into(), Value::String("m1".into()));
    let canonical = inner.canonical_bytes().unwrap();
    inner.signature =
        Some(base64::engine::general_purpose::URL_SAFE.encode(alice.sign(&canonical)));
    let inner_json = inner.to_json().unwrap();

    // Alice wraps it for the relay (same steps as `maybe_wrap_for_relay`).
    let key_a = alice.derive_pairwise_relay_key(&bob.public_id()).unwrap();
    let ct = encrypt_blob(&key_a, inner_json.as_bytes()).unwrap();
    let mut env = SignalingMessage::new(MessageType::EncryptedSignal, alice.public_id());
    env.target = Some(bob.public_id());
    env.payload
        .insert("ciphertext".into(), Value::String(b64url_encode(&ct)));
    let env_canon = env.canonical_bytes().unwrap();
    env.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(alice.sign(&env_canon)));

    // The relayed wire form exposes neither the inner type nor its content.
    assert_eq!(env.msg_type, MessageType::EncryptedSignal);
    assert!(!env.payload.contains_key("body"));
    let env_wire = env.to_json().unwrap();
    assert!(!env_wire.contains("secret hi"));
    assert!(!env_wire.contains("chat_message"));
    // The envelope itself is signature-valid + fresh (supernode relays it as-is).
    assert!(ConnectionManager::verify_inbound_signature_for_test(&env));

    // Bob derives the identical key, decrypts, and recovers the inner message.
    let key_b = bob.derive_pairwise_relay_key(&alice.public_id()).unwrap();
    assert_eq!(key_a, key_b);
    let ct_b = b64url_decode(env.payload.get("ciphertext").unwrap().as_str().unwrap()).unwrap();
    let recovered = decrypt_blob(&key_b, &ct_b).unwrap();
    let inner2 = SignalingMessage::from_json(std::str::from_utf8(&recovered).unwrap()).unwrap();
    assert_eq!(inner2.msg_type, MessageType::ChatMessage);
    assert_eq!(
        inner2.payload.get("body").unwrap().as_str().unwrap(),
        "secret hi"
    );
    assert_eq!(inner2.sender, alice.public_id());
    // Inner signature still verifies after the round-trip (defense in depth).
    assert!(ConnectionManager::verify_inbound_signature_for_test(
        &inner2
    ));

    // A third party who is not the paired peer cannot decrypt.
    let eve = Identity::generate();
    let eve_key = eve.derive_pairwise_relay_key(&alice.public_id()).unwrap();
    assert!(decrypt_blob(&eve_key, &ct_b).is_err());
}

/// Regression: room group-key distribution must **sign** the inner
/// `SfuGroupKey` before sealing it in `EncryptedSignal`. The receiver unwraps
/// the envelope and re-dispatches the inner through the full inbound pipeline
/// (signature + freshness + replay). An unsigned inner is dropped as
/// "signature missing", so the peer never installs the epoch key, stays on the
/// deterministic fallback, and E2E room audio is silenced for both sides
/// (keyer seals under the real key; peer cannot open). Mirrors
/// `distribute_group_key` + the inbound `EncryptedSignal` → `SfuGroupKey` path.
#[test]
fn sfu_group_key_inner_must_be_signed_to_install() {
    use crate::crypto::{b64url_decode, b64url_encode, decrypt_blob, encrypt_blob};
    use crate::group_key::{open_voice_frame, seal_voice_frame, SenderKeysGroup};
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use base64::Engine;
    use serde_json::Value;

    let alice = Identity::generate();
    let bob = Identity::generate();
    let room_id = "default";
    let epoch_key = [0x42u8; 32];

    // --- Bug path: unsigned inner is rejected by the inbound pipeline ---
    let mut unsigned = SignalingMessage::new(MessageType::SfuGroupKey, alice.public_id());
    unsigned
        .payload
        .insert("room_id".into(), Value::String(room_id.into()));
    unsigned
        .payload
        .insert("epoch".into(), Value::Number(0u64.into()));
    unsigned
        .payload
        .insert("key".into(), Value::String(b64url_encode(&epoch_key)));
    assert!(
        !ConnectionManager::verify_inbound_signature_for_test(&unsigned),
        "unsigned SfuGroupKey must fail verify_inbound_signature (the silent-room bug)"
    );

    // --- Fixed path: sign inner, seal, unwrap, verify, install, open audio ---
    let mut inner = unsigned.clone();
    let canonical = inner.canonical_bytes().unwrap();
    inner.signature =
        Some(base64::engine::general_purpose::URL_SAFE.encode(alice.sign(&canonical)));
    assert!(
        ConnectionManager::verify_inbound_signature_for_test(&inner),
        "signed SfuGroupKey must pass the inbound signature + freshness checks"
    );

    let key_a = alice.derive_pairwise_relay_key(&bob.public_id()).unwrap();
    let ct = encrypt_blob(&key_a, inner.to_json().unwrap().as_bytes()).unwrap();
    let mut env = SignalingMessage::new(MessageType::EncryptedSignal, alice.public_id());
    env.target = Some(bob.public_id());
    env.payload
        .insert("ciphertext".into(), Value::String(b64url_encode(&ct)));
    let env_canon = env.canonical_bytes().unwrap();
    env.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(alice.sign(&env_canon)));
    assert!(ConnectionManager::verify_inbound_signature_for_test(&env));

    // Bob unwraps the envelope (same steps as the EncryptedSignal arm).
    let key_b = bob.derive_pairwise_relay_key(&alice.public_id()).unwrap();
    assert_eq!(key_a, key_b);
    let ct_b = b64url_decode(env.payload.get("ciphertext").unwrap().as_str().unwrap()).unwrap();
    let recovered = decrypt_blob(&key_b, &ct_b).unwrap();
    let inner2 = SignalingMessage::from_json(std::str::from_utf8(&recovered).unwrap()).unwrap();
    assert_eq!(inner2.msg_type, MessageType::SfuGroupKey);
    assert!(
        ConnectionManager::verify_inbound_signature_for_test(&inner2),
        "unwrapped SfuGroupKey must still verify after EncryptedSignal round-trip"
    );

    // Install on both sides and prove voice E2E opens both ways.
    let mut alice_keys = SenderKeysGroup::new();
    let mut bob_keys = SenderKeysGroup::new();
    alice_keys.install(room_id, 0, epoch_key);
    let key_bytes = b64url_decode(inner2.payload.get("key").unwrap().as_str().unwrap()).unwrap();
    let mut installed = [0u8; 32];
    installed.copy_from_slice(&key_bytes);
    bob_keys.install(room_id, 0, installed);

    let opus = b"fake-opus-frame";
    let sealed = seal_voice_frame(&alice_keys, room_id, &alice.public_id(), 1, opus).unwrap();
    let opened = open_voice_frame(&bob_keys, room_id, &alice.public_id(), 1, &sealed).unwrap();
    assert_eq!(opened, opus);

    // Without install, Bob still on deterministic fallback cannot open Alice's real-key frame.
    let bob_fallback = SenderKeysGroup::new();
    assert!(
        open_voice_frame(&bob_fallback, room_id, &alice.public_id(), 1, &sealed).is_none(),
        "uninstalled peer must not open real-key E2E audio (would hear silence in production)"
    );
}

/// Elected-keyer gate rejects group keys from non-keyer room members.
#[test]
fn elected_keyer_ignores_base64_padding() {
    // The same identity reaching the roster from two sources: the relay path
    // strips base64 padding, SFU/signaling keep it.
    let padded = "GHy8U9mJvdrk9ozKF35f42xNz3mQIc0T-0U1A4pSPsg=".to_owned();
    let unpadded = padded.trim_end_matches('=').to_owned();
    let other = "VkR20VqcIw23mCzMdsqj9FP_SjdbIIdx642dzdGJQJ8=".to_owned();

    // Compared raw, `unpadded` sorts before `padded` and the rightful keyer
    // would conclude it is not elected — and a receiver holding both forms
    // would reject its key.
    let members = vec![padded.clone(), unpadded, other.clone()];
    assert!(
        is_elected_keyer(&members, &padded),
        "the lexicographically smallest identity must be elected regardless of padding",
    );
    assert!(
        !is_elected_keyer(&members, &other),
        "a later identity must not consider itself elected",
    );
}

#[test]
fn elected_keyer_agrees_across_padding_spellings() {
    // Both spellings of the same identity must reach the same verdict, which
    // is what stops two peers electing different keyers.
    let padded = "AAAA1111bbbbCCCCddddEEEEffffGGGGhhhhIIIIjjj=".to_owned();
    let other = "ZZZZ9999yyyyXXXXwwwwVVVVuuuuTTTTssssRRRRqqq=".to_owned();
    let members = vec![padded.clone(), other];

    assert!(is_elected_keyer(&members, &padded));
    assert!(is_elected_keyer(&members, padded.trim_end_matches('=')));
}

#[test]
fn accept_group_key_requires_elected_keyer() {
    // is_elected_keyer is the sole membership check used by accept_group_key_from
    // for the "who may install" question — cover the predicate here; epoch
    // policy is unit-tested separately via `accept_group_key_epoch`.
    let members = vec!["alice".to_owned(), "bob".to_owned(), "carol".to_owned()];
    assert!(is_elected_keyer(&members, "alice"));
    assert!(!is_elected_keyer(&members, "bob"));
    assert!(!is_elected_keyer(&members, "carol"));
    // Hostile "bob" must not be able to claim keyer status.
    assert!(!is_elected_keyer(&members, "bob"));
}

/// Epoch policy for installing a sealed SfuGroupKey from the elected keyer.
#[test]
fn accept_group_key_epoch_allows_bootstrap_and_forward_only() {
    // No real key yet → first install accepts any offered epoch.
    assert!(accept_group_key_epoch(false, 0, 0));
    assert!(accept_group_key_epoch(false, 0, 7));
    assert!(accept_group_key_epoch(false, 0, 255));

    // With real key at epoch 3: same epoch (reseal) and anything ahead in reach.
    assert!(accept_group_key_epoch(true, 3, 3));
    assert!(accept_group_key_epoch(true, 3, 4));
    assert!(accept_group_key_epoch(true, 3, 5));
    assert!(accept_group_key_epoch(true, 3, 3 + MAX_EPOCH_ADVANCE));
    assert!(!accept_group_key_epoch(true, 3, 3 + MAX_EPOCH_ADVANCE + 1));

    // Rollbacks.
    assert!(!accept_group_key_epoch(true, 3, 2));
    assert!(!accept_group_key_epoch(true, 3, 0));

    // u8 wrap: current 255, the next rotations are 0, 1, ...
    assert!(accept_group_key_epoch(true, 255, 255));
    assert!(accept_group_key_epoch(true, 255, 0));
    assert!(accept_group_key_epoch(true, 255, 1));
    assert!(!accept_group_key_epoch(true, 0, 255));
}

/// The 2026-09-12 split: a desktop held epoch 1 while the keyer rotated
/// `default` to 5 without it. It refused 4 and 5 as jumps, the keyer gave up
/// resending, and it stayed deaf both ways to everyone keyed since.
#[test]
fn a_member_that_missed_rotations_takes_the_rooms_epoch() {
    assert!(accept_group_key_epoch(true, 1, 4));
    assert!(accept_group_key_epoch(true, 1, 5));
}

/// When the keyer reopens distribution to a member still on an old epoch.
#[test]
fn keyer_reseals_only_to_a_member_left_behind() {
    let settled = Duration::from_secs(60);
    assert!(
        should_reseal_to_lagging_member(1, 5, settled),
        "left behind"
    );
    assert!(!should_reseal_to_lagging_member(5, 5, settled), "current");
    assert!(
        !should_reseal_to_lagging_member(6, 5, settled),
        "ahead of us is not behind"
    );
    assert!(
        !should_reseal_to_lagging_member(1, 5, Duration::from_millis(200)),
        "just after a rotation an old epoch is a frame in flight"
    );
    assert!(
        !should_reseal_to_lagging_member(0, MAX_EPOCH_ADVANCE + 1, settled),
        "too far behind to take the offer"
    );
}

/// An identity whose `public_id` sorts after `than`, making `than` the elected
/// keyer of any room the two share.
fn identity_sorting_after(than: &str) -> crate::identity::Identity {
    loop {
        let id = crate::identity::Identity::generate();
        if id.public_id().trim_end_matches('=') > than.trim_end_matches('=') {
            return id;
        }
    }
}

/// An identity whose `public_id` sorts before `than`, electing it over `than`.
fn identity_sorting_before(than: &str) -> crate::identity::Identity {
    loop {
        let id = crate::identity::Identity::generate();
        if id.public_id().trim_end_matches('=') < than.trim_end_matches('=') {
            return id;
        }
    }
}

/// Signed room audio from `sender` whose frame claims `epoch`. The body is not a
/// real seal: the keyer only reads the epoch, and cannot open it either way.
fn room_audio_on_epoch(
    sender: &crate::identity::Identity,
    room_id: &str,
    epoch: u8,
) -> crate::protocol::SignalingMessage {
    use base64::Engine;
    use serde_json::Value;
    let mut frame = vec![epoch];
    frame.extend_from_slice(&[0u8; 12 + 32]);
    let mut msg = crate::protocol::SignalingMessage::new(MessageType::SfuAudio, sender.public_id());
    msg.payload.insert(
        "audio".into(),
        Value::String(base64::engine::general_purpose::URL_SAFE.encode(&frame)),
    );
    msg.payload.insert("e2e".into(), Value::Bool(true));
    msg.payload
        .insert("room_id".into(), Value::String(room_id.into()));
    msg.payload.insert("seq".into(), Value::Number(1u64.into()));
    harness::sign(sender, &mut msg);
    msg
}

/// Epochs of the `SfuGroupKey`s in `sent` that were sealed to `member`.
fn group_key_epochs_sealed_to(
    member: &crate::identity::Identity,
    sent: &[crate::protocol::SignalingMessage],
) -> Vec<u64> {
    let id = member.public_id();
    sent.iter()
        .filter(|m| {
            m.msg_type == MessageType::EncryptedSignal && m.target.as_deref() == Some(id.as_str())
        })
        .filter_map(|env| {
            let key = member.derive_pairwise_relay_key(&env.sender).ok()?;
            let ct = crate::crypto::b64url_decode(env.payload.get("ciphertext")?.as_str()?).ok()?;
            let plain = crate::crypto::decrypt_blob(&key, &ct).ok()?;
            let inner =
                crate::protocol::SignalingMessage::from_json(std::str::from_utf8(&plain).ok()?)
                    .ok()?;
            if inner.msg_type != MessageType::SfuGroupKey {
                return None;
            }
            inner.payload.get("epoch")?.as_u64()
        })
        .collect()
}

/// A member that outlasted every reseal of a rotation is re-armed from its own
/// frames, rather than left on the old epoch until membership next changes.
#[tokio::test]
async fn keyer_reseals_the_current_epoch_to_a_member_still_on_an_old_one() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let member = identity_sorting_after(&t.identity.public_id());
    t.cm.test_set_room_members("SN-A", "room", &[member.public_id()]);
    t.cm.test_mint_group_key("room");
    let epoch = t.cm.test_rotate_group_key("room");
    t.cm.test_age_group_key("room", Duration::from_secs(60));

    t.cm.handle_inbound(room_audio_on_epoch(&member, "room", 0))
        .await;
    assert_eq!(
        group_key_epochs_sealed_to(&member, &harness::drain_ws(&mut sn)),
        vec![u64::from(epoch)],
        "the member must be offered the room's epoch"
    );

    // Still on its way: more stale frames must not pile on more seals.
    t.cm.handle_inbound(room_audio_on_epoch(&member, "room", 0))
        .await;
    assert!(group_key_epochs_sealed_to(&member, &harness::drain_ws(&mut sn)).is_empty());
}

/// Right after a rotation, frames sealed under the old epoch are still in
/// flight. Answering each with a reseal would trail every rotation with a burst
/// of redundant ones.
#[tokio::test]
async fn keyer_leaves_frames_in_flight_across_a_rotation_alone() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let member = identity_sorting_after(&t.identity.public_id());
    t.cm.test_set_room_members("SN-A", "room", &[member.public_id()]);
    t.cm.test_mint_group_key("room");
    t.cm.test_rotate_group_key("room");

    t.cm.handle_inbound(room_audio_on_epoch(&member, "room", 0))
        .await;
    assert!(group_key_epochs_sealed_to(&member, &harness::drain_ws(&mut sn)).is_empty());
}

/// The member half of the 2026-09-12 split, through the real inbound pipeline:
/// holding epoch 1, it installs the elected keyer's epoch 5 and acks it.
#[tokio::test]
async fn member_on_an_old_epoch_installs_the_keyers_current_one() {
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let keyer = identity_sorting_before(&t.identity.public_id());
    t.cm.test_set_room_members("SN-A", "default", &[keyer.public_id()]);
    let slot = t.cm.test_key_slot("SN-A", "default");
    t.cm.test_mint_group_key(&slot);
    t.cm.test_rotate_group_key(&slot);
    assert_eq!(t.cm.test_group_key_epoch(&slot), 1);

    let mut offer =
        crate::protocol::SignalingMessage::new(MessageType::SfuGroupKey, keyer.public_id());
    offer
        .payload
        .insert("room_id".into(), Value::String("default".into()));
    offer
        .payload
        .insert("epoch".into(), Value::Number(5u64.into()));
    offer.payload.insert(
        "key".into(),
        Value::String(crate::crypto::b64url_encode(&[7u8; 32])),
    );
    harness::sign(&keyer, &mut offer);
    t.cm.handle_inbound(offer).await;

    assert_eq!(t.cm.test_group_key_epoch(&slot), 5);
    let keyer_id = keyer.public_id();
    assert!(
        harness::drain_ws(&mut sn).iter().any(|m| {
            m.msg_type == MessageType::EncryptedSignal
                && m.target.as_deref() == Some(keyer_id.as_str())
        }),
        "the install must be acked so the keyer stops resending"
    );
}

/// Solo key defer closes the dual-keyer bootstrap race (architecture + opacity).
#[test]
fn should_mint_first_room_key_defers_when_solo_or_not_elected() {
    // Elected + no real key + another member present → mint.
    assert!(should_mint_first_room_key(true, false, 1));
    assert!(should_mint_first_room_key(true, false, 3));

    // Alone (union empty of others) → wait (fail-closed until peer arrives).
    assert!(!should_mint_first_room_key(true, false, 0));

    // Already have real key → not a "first mint".
    assert!(!should_mint_first_room_key(true, true, 1));

    // Non-elected never mints.
    assert!(!should_mint_first_room_key(false, false, 2));
    assert!(!should_mint_first_room_key(false, false, 0));
}

/// Outbound room audio/chat/file must not ship under the deterministic fallback.
#[test]
fn may_send_room_e2e_content_requires_real_key() {
    assert!(!may_send_room_e2e_content(false));
    assert!(may_send_room_e2e_content(true));
}

// ── Group-key request: the unkeyed-member strand ───────────────────────────
//
// A member that restarts loses its in-memory epochs while staying in the room's
// cluster-wide union. No join/leave edge fires, so the keyer's diff-driven
// reseal never runs; and it cannot reveal itself by sending, because every room
// send fails closed without a key. `SfuGroupKeyRequest` is the only way out.

/// The request has to be addressed to the same peer everyone else elects, in
/// the spelling membership uses — a padded and an un-padded id are one identity
/// but not one routing key.
#[test]
fn elected_keyer_for_agrees_with_is_elected_keyer() {
    let members = vec![
        "VkR20VqcIw23".to_owned(),
        "GHy8U9mJvdrk".to_owned(),
        "Zzz".to_owned(),
    ];
    let winner = elected_keyer_for(&members).expect("non-empty set elects someone");
    assert_eq!(winner, "GHy8U9mJvdrk");
    assert!(is_elected_keyer(&members, winner));
    for m in &members {
        assert_eq!(is_elected_keyer(&members, m), m == winner);
    }
}

/// Padding must not decide the election, and the winner must come back spelled
/// the way membership spelled it so the envelope routes.
#[test]
fn elected_keyer_for_ignores_padding_but_preserves_spelling() {
    // Un-padded "AAA" sorts before padded "AAA=" compared raw, so a naive min
    // would pick whichever copy of the *same* identity happened to be present.
    let members = vec!["BBB".to_owned(), "AAA=".to_owned()];
    let winner = elected_keyer_for(&members).expect("elects someone");
    assert_eq!(
        winner, "AAA=",
        "returns the membership spelling, not a trim"
    );
    assert!(is_elected_keyer(&members, winner));
}

#[test]
fn elected_keyer_for_is_none_when_nobody_is_present() {
    assert!(elected_keyer_for(&[]).is_none());
}

/// Backoff doubles and then holds. It must never stop: giving up is exactly the
/// failure the request exists to fix.
#[test]
fn group_key_request_backoff_grows_then_saturates() {
    let first = group_key_request_backoff(0);
    assert_eq!(first, Duration::from_millis(3_000));
    assert_eq!(group_key_request_backoff(1), Duration::from_millis(6_000));
    assert_eq!(group_key_request_backoff(2), Duration::from_millis(12_000));

    let ceiling = Duration::from_millis(60_000);
    assert_eq!(group_key_request_backoff(5), ceiling);
    // Far past the ceiling: still a finite, sane delay — no overflow, no zero
    // (a zero would turn the retry tick into a request flood).
    for attempts in [16u32, 64, 1_000, u32::MAX] {
        let d = group_key_request_backoff(attempts);
        assert_eq!(d, ceiling, "attempt {attempts} must clamp, not wrap");
    }
    assert!(group_key_request_backoff(u32::MAX) >= first);
}

/// The strand itself: a member is in the union, holds no key, and the keyer sees
/// no edge. Nothing in the diff-driven paths fires, which is why the request
/// exists.
#[test]
fn a_restarted_member_produces_no_membership_edge_to_rekey_it() {
    let member = "VkR20VqcIw23".to_owned();
    let keyer = "GHy8U9mJvdrk".to_owned();

    // The keyer's view before and after the member restarts. It is multi-homed
    // to several cluster nodes, so a restart never clears every node's snapshot
    // at once — the member stays in the union throughout.
    let before = snap(&[
        ("A:default", &[member.as_str()]),
        ("B:default", &[member.as_str()]),
    ]);
    let after = snap(&[
        ("A:default", &[member.as_str()]),
        ("B:default", &[member.as_str()]),
    ]);

    let union_old = union_members_for_room(&before, "default");
    let union_new = union_members_for_room(&after, "default");
    let added: Vec<&String> = union_new.difference(&union_old).collect();
    let removed = union_old.difference(&union_new).count();

    assert!(
        added.is_empty(),
        "no join edge: nothing reseals to the member"
    );
    assert_eq!(removed, 0, "no leave edge: nothing rotates either");

    // And the keyer is still the keyer, so the member cannot mint for itself.
    let mut present: Vec<String> = union_new.into_iter().collect();
    present.push(keyer.clone());
    assert!(is_elected_keyer(&present, &keyer));
    assert!(!is_elected_keyer(&present, &member));

    // So the member's only move is to ask, and it must ask the elected keyer.
    assert_eq!(
        elected_keyer_for(&present).expect("someone is elected"),
        &keyer
    );
}

/// The request rides the same sealed envelope as the key and the ack, so the
/// supernode forwards it blind and needs no redeploy.
#[test]
fn group_key_request_wire_string_is_stable() {
    assert_eq!(
        MessageType::SfuGroupKeyRequest.as_wire_str(),
        "sfu_group_key_request"
    );
    // Distinct from the other two legs of the exchange.
    assert_ne!(
        MessageType::SfuGroupKeyRequest.as_wire_str(),
        MessageType::SfuGroupKeyAck.as_wire_str()
    );
    assert_ne!(
        MessageType::SfuGroupKeyRequest.as_wire_str(),
        MessageType::SfuGroupKey.as_wire_str()
    );
}

/// Wire reason strings the client rolls back on (`SfuJoinResult` / create deny)
/// stay stable — renames would break UX without a protocol bump.
#[test]
fn sfu_deny_and_join_result_wire_strings_are_stable() {
    use crate::protocol::MessageType;
    assert_eq!(MessageType::SfuJoinResult.as_wire_str(), "sfu_join_result");
    assert_eq!(
        MessageType::SfuRoomCreated.as_wire_str(),
        "sfu_room_created"
    );
    // Reason tokens (supernode → client) used by RoomJoinRejected / create deny.
    for reason in [
        "room_absent",
        "not_allowed",
        "room_full",
        "join_failed",
        "public_rooms_disabled",
        "private_rooms_disabled",
    ] {
        assert!(!reason.is_empty());
        assert!(reason.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
    }
}

/// Deterministic seal still works without real key — which is exactly why
/// `may_send_room_e2e_content` must gate outbound paths before seal.
#[test]
fn deterministic_seal_without_real_key_is_why_outbound_gate_exists() {
    use crate::group_key::{seal_voice_frame, SenderKeysGroup};
    let keys = SenderKeysGroup::new();
    assert!(!keys.has_real_key("room-x"));
    // Seal would succeed under the non-opaque deterministic key if we allowed it.
    let sealed = seal_voice_frame(&keys, "room-x", "sender", 1, b"opus");
    assert!(
        sealed.is_some(),
        "deterministic fallback still seals — outbound must check has_real_key first"
    );
    assert!(
        !may_send_room_e2e_content(keys.has_real_key("room-x")),
        "gate must block before that seal is ever transmitted"
    );
}

// ── Materialize / auto-join / private-invite policy ─────────────────────────
//
// Regression surface for: reconnect rematerialize must not auto-join voice;
// user create must auto-join; denied create must no-op; invite path only for
// non-creator private rooms with a token and not yet admitted.

#[test]
fn room_scope_key_is_stable_composite() {
    assert_eq!(room_scope_key("sn-A", "room-1"), "sn-A:room-1");
}

#[test]
fn normalize_room_type_private_or_public() {
    assert_eq!(normalize_room_type("private"), "private");
    assert_eq!(normalize_room_type("PRIVATE"), "private");
    assert_eq!(normalize_room_type(" private "), "private");
    assert_eq!(normalize_room_type("public"), "public");
    assert_eq!(normalize_room_type(""), "public");
    assert_eq!(normalize_room_type("garbage"), "public");
}

#[test]
fn pending_materialize_tracking_requires_id_and_flag() {
    assert!(should_track_pending_materialize(true, Some("abc")));
    assert!(!should_track_pending_materialize(true, Some("")));
    assert!(!should_track_pending_materialize(true, None));
    assert!(!should_track_pending_materialize(false, Some("abc")));
}

/// Regression: rematerialize can legitimately fire twice for the same room
/// before either `SfuRoomCreated` reply lands (e.g. connect + a racing
/// cluster-roster update both call `CreateRoom(materialize_only: true)`).
/// A bare set-membership flag would have the *second* reply find nothing
/// pending and fall through to a real, unwanted voice join — this is
/// exactly the "single click silently joins voice" bug. A count must let
/// both replies independently see "yes, this was materialize-only".
#[test]
fn pending_materialize_survives_two_in_flight_creates() {
    let mut t = harness::test_cm();
    t.cm.test_seed_pending_materialize("SN-AAAA", "room-1", 2);

    assert!(
        t.cm.test_take_pending_materialize("SN-AAAA", "room-1"),
        "first SfuRoomCreated reply must see the pending materialize"
    );
    assert!(
        t.cm.test_take_pending_materialize("SN-AAAA", "room-1"),
        "second SfuRoomCreated reply must ALSO see it — this is the bug \
         a plain HashSet would fail to catch"
    );
    assert!(
        !t.cm.test_take_pending_materialize("SN-AAAA", "room-1"),
        "a third, unexpected reply has nothing left to consume"
    );
}

#[test]
fn auto_join_on_room_created_decision_table() {
    // User-initiated create → auto-join.
    assert!(should_auto_join_on_room_created(false, false, false));
    // Materialize-only reconnect → list only, no join.
    assert!(!should_auto_join_on_room_created(false, false, true));
    // Denied create → never join.
    assert!(!should_auto_join_on_room_created(true, false, false));
    assert!(!should_auto_join_on_room_created(true, false, true));
    // Empty room_id → never join.
    assert!(!should_auto_join_on_room_created(false, true, false));
    assert!(!should_auto_join_on_room_created(false, true, true));
}

#[test]
fn private_room_invite_path_decision_table() {
    // Non-creator private with token → always invite path (cold cluster members
    // rematerialize the token; "already admitted" is not host-scoped).
    assert!(should_use_private_room_invite(false, true, false, true));
    assert!(should_use_private_room_invite(true, true, false, true));
    // Creator → plain join (self-admit via creator_id on any cluster member).
    assert!(!should_use_private_room_invite(false, true, true, true));
    // Public room → plain join.
    assert!(!should_use_private_room_invite(false, false, false, true));
    // Private non-creator but no token → plain join (may be denied server-side).
    assert!(!should_use_private_room_invite(false, true, false, false));
}

/// Wire type + signed-ack envelope for group-key install confirmation.
/// Mirrors the SfuGroupKeyAck path: member signs an ack, seals it to the
/// keyer under the pairwise key (same as SfuGroupKey distribution).
#[test]
fn sfu_group_key_ack_round_trips_sealed() {
    use crate::crypto::{b64url_decode, b64url_encode, decrypt_blob, encrypt_blob};
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use base64::Engine;
    use serde_json::Value;

    assert_eq!(
        MessageType::SfuGroupKeyAck.as_wire_str(),
        "sfu_group_key_ack"
    );

    let keyer = Identity::generate();
    let member = Identity::generate();

    let mut ack = SignalingMessage::new(MessageType::SfuGroupKeyAck, member.public_id());
    ack.payload
        .insert("room_id".into(), Value::String("default".into()));
    ack.payload
        .insert("epoch".into(), Value::Number(0u64.into()));
    let canon = ack.canonical_bytes().unwrap();
    ack.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(member.sign(&canon)));
    assert!(ConnectionManager::verify_inbound_signature_for_test(&ack));

    let key = member
        .derive_pairwise_relay_key(&keyer.public_id())
        .unwrap();
    let ct = encrypt_blob(&key, ack.to_json().unwrap().as_bytes()).unwrap();
    let mut env = SignalingMessage::new(MessageType::EncryptedSignal, member.public_id());
    env.target = Some(keyer.public_id());
    env.payload
        .insert("ciphertext".into(), Value::String(b64url_encode(&ct)));
    let env_canon = env.canonical_bytes().unwrap();
    env.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(member.sign(&env_canon)));

    let key_k = keyer
        .derive_pairwise_relay_key(&member.public_id())
        .unwrap();
    assert_eq!(key, key_k);
    let recovered = decrypt_blob(
        &key_k,
        &b64url_decode(env.payload.get("ciphertext").unwrap().as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let inner = SignalingMessage::from_json(std::str::from_utf8(&recovered).unwrap()).unwrap();
    assert_eq!(inner.msg_type, MessageType::SfuGroupKeyAck);
    assert_eq!(
        inner.payload.get("room_id").unwrap().as_str().unwrap(),
        "default"
    );
    assert_eq!(inner.payload.get("epoch").unwrap().as_u64().unwrap(), 0);
    assert!(ConnectionManager::verify_inbound_signature_for_test(&inner));
}

/// Room group-key "elected keyer" tie-break (`is_elected_keyer`), the fix for
/// the reliability gap in `backlog.md` "Crypto — group key reliability": any
/// member holding real key material can distribute it, chosen deterministically
/// (lexicographically smallest `public_id` present) so every member agrees on
/// a single actor without a fixed room "creator" — the property that lets the
/// built-in ownerless `default` room get keyed at all.
#[test]
fn elected_keyer_is_the_lexicographically_smallest_member() {
    let members = vec!["bob".to_owned(), "alice".to_owned(), "carol".to_owned()];
    assert!(is_elected_keyer(&members, "alice"));
    assert!(!is_elected_keyer(&members, "bob"));
    assert!(!is_elected_keyer(&members, "carol"));
}

#[test]
fn elected_keyer_requires_membership() {
    let members = vec!["bob".to_owned(), "carol".to_owned()];
    // Not present in the room at all → never the keyer, even if our id would
    // otherwise sort first.
    assert!(!is_elected_keyer(&members, "alice"));
}

#[test]
fn elected_keyer_is_unique_for_a_given_snapshot() {
    // Every member of the same snapshot must agree on exactly one keyer.
    let members = vec!["zeta".to_owned(), "mid".to_owned(), "aaa".to_owned()];
    let winners: Vec<&str> = members
        .iter()
        .filter(|m| is_elected_keyer(&members, m))
        .map(String::as_str)
        .collect();
    assert_eq!(winners, vec!["aaa"]);
}

#[test]
fn elected_keyer_recomputes_when_the_smallest_member_leaves() {
    // Simulates the keyer departing: the next-smallest remaining member takes
    // over automatically on the next membership snapshot (default-room
    // continuity + reconnect-after-drop, without a fixed owner).
    let before = vec!["aaa".to_owned(), "mid".to_owned(), "zeta".to_owned()];
    assert!(is_elected_keyer(&before, "aaa"));

    let after_aaa_left = vec!["mid".to_owned(), "zeta".to_owned()];
    assert!(!is_elected_keyer(&after_aaa_left, "aaa"));
    assert!(is_elected_keyer(&after_aaa_left, "mid"));
}

#[test]
fn single_member_room_is_its_own_keyer() {
    // The very first member of a room (e.g. the built-in `default` room,
    // which has no client-side creator) bootstraps its own real key.
    let members = vec!["solo".to_owned()];
    assert!(is_elected_keyer(&members, "solo"));
}

// ── Cluster-wide room membership union (`union_members_for_room`) ────────────
//
// The regression these guard against: with cluster multi-homing the same room
// has one membership snapshot per supernode. Diffing a single node's snapshot
// made a peer that simply hadn't joined on THIS node yet look like it had left,
// firing a spurious group-key rotation that stranded that peer on a stale epoch
// and silenced E2E audio. Keyer decisions must diff the union across nodes.

fn snap(pairs: &[(&str, &[&str])]) -> HashMap<String, HashSet<String>> {
    pairs
        .iter()
        .map(|(k, members)| {
            (
                (*k).to_owned(),
                members.iter().map(|m| (*m).to_owned()).collect(),
            )
        })
        .collect()
}

#[test]
fn room_union_merges_members_across_supernode_snapshots() {
    // peer2 is joined on A and C but not yet on B — the union still has it, so
    // no node's lagging snapshot can make it look departed.
    let snaps = snap(&[
        ("A:default", &["peer2"]),
        ("B:default", &[]),
        ("C:default", &["peer2", "peer3"]),
    ]);
    let mut got: Vec<String> = union_members_for_room(&snaps, "default")
        .into_iter()
        .collect();
    got.sort();
    assert_eq!(got, vec!["peer2".to_owned(), "peer3".to_owned()]);
}

#[test]
fn room_union_does_not_leak_other_rooms() {
    // A room-id suffix match must not pull members from a different room on the
    // same supernode.
    let snaps = snap(&[("A:room-aaa", &["peerX"]), ("A:room-bbb", &["peerY"])]);
    let got = union_members_for_room(&snaps, "room-aaa");
    assert_eq!(got, HashSet::from(["peerX".to_owned()]));
}

#[test]
fn room_union_is_empty_when_room_absent() {
    let snaps = snap(&[("A:default", &["peer2"])]);
    assert!(union_members_for_room(&snaps, "unheard-of").is_empty());
}

// ── Cluster failover selection (`plan_cluster_failover`) ────────────────────
//
// The regression these guard against: eager multi-homing opens a session to
// every sibling up front, so a failover selector that *excludes* siblings we
// already have a session with finds nothing and the room is silently dropped
// when its host dies. Failover must instead prefer exactly those live sessions.

fn targets(ids: &[&str]) -> Vec<(String, String)> {
    ids.iter()
        .map(|id| ((*id).to_owned(), format!("ws://{id}.example:34935")))
        .collect()
}

#[test]
fn failover_fans_out_to_every_live_sibling() {
    // Both siblings have live sessions (eager multi-homing). Because a denied
    // join is silent, we can't know which one still holds the room, so both are
    // attempted at once and none are left cold.
    let t = targets(&["B", "C"]);
    let plan = plan_cluster_failover(&t, |_| Some(true));
    assert_eq!(
        plan,
        FailoverPlan::Fanout {
            live: vec!["B".to_owned(), "C".to_owned()],
            cold: vec![],
        }
    );
}

#[test]
fn failover_regression_live_sibling_is_never_excluded() {
    // The original bug: the selector excluded siblings we already had a session
    // with, and eager multi-homing meant that was *all* of them — so failover
    // found nothing and the room was silently dropped. A live sibling must now
    // always appear in `live`, never be filtered away.
    let t = targets(&["B", "C"]);
    let plan = plan_cluster_failover(&t, |id| match id {
        "B" => Some(true), // already have a live session — must still be a target
        _ => None,
    });
    let FailoverPlan::Fanout { live, cold } = plan else {
        panic!("expected a fan-out plan, got {plan:?}");
    };
    assert_eq!(live, vec!["B".to_owned()]);
    assert_eq!(
        cold,
        vec![("C".to_owned(), "ws://C.example:34935".to_owned())]
    );
}

#[test]
fn failover_treats_a_down_session_as_cold() {
    // A sibling whose session exists but is disconnected can't accept a join
    // now, so it is armed as cold (a live one, C, is attempted immediately).
    let t = targets(&["B", "C"]);
    let plan = plan_cluster_failover(&t, |id| match id {
        "B" => Some(false), // session exists but down
        "C" => Some(true),
        _ => None,
    });
    assert_eq!(
        plan,
        FailoverPlan::Fanout {
            live: vec!["C".to_owned()],
            cold: vec![("B".to_owned(), "ws://B.example:34935".to_owned())],
        }
    );
}

#[test]
fn failover_all_cold_when_none_are_live() {
    // Whole cluster momentarily unreachable: no live attempt, every sibling is
    // armed cold so the first to reconnect resumes the room.
    let t = targets(&["B", "C"]);
    let plan = plan_cluster_failover(&t, |id| match id {
        "B" => Some(false), // session exists but down
        _ => None,          // never dialed
    });
    assert_eq!(
        plan,
        FailoverPlan::Fanout {
            live: vec![],
            cold: t,
        }
    );
}

#[test]
fn failover_without_a_roster_is_a_noop() {
    // A standalone (non-clustered) supernode has no siblings to move to.
    let plan = plan_cluster_failover(&[], |_| None);
    assert_eq!(plan, FailoverPlan::None);
}

#[test]
fn failover_preserves_roster_order_within_live_and_cold() {
    // Determinism: siblings keep roster order within each bucket, so all clients
    // sharing the roster attempt the same members in the same order.
    let t = targets(&["B", "C", "D"]);
    let plan = plan_cluster_failover(&t, |id| match id {
        "B" => Some(true),
        "D" => Some(true),
        _ => None, // C is cold
    });
    assert_eq!(
        plan,
        FailoverPlan::Fanout {
            live: vec!["B".to_owned(), "D".to_owned()],
            cold: vec![("C".to_owned(), "ws://C.example:34935".to_owned())],
        }
    );
}

// ---------------------------------------------------------------------------
// Sprint A: peer-relay fan-out + direct-QUIC reconnect backoff
// ---------------------------------------------------------------------------

#[test]
fn peer_relay_fanout_for_ordinary_peers_not_supernodes() {
    // Peer-targeted traffic that missed direct QUIC must fan out so multi-homed
    // recipients are not stranded on a wrong cluster member.
    assert!(should_fanout_peer_relay(true, false));
    // Supernode-targeted messages stay single-homed (room create/list/join).
    assert!(!should_fanout_peer_relay(true, true));
    // Untargeted broadcasts use first-successful delivery, not full fan-out.
    assert!(!should_fanout_peer_relay(false, false));
    assert!(!should_fanout_peer_relay(false, true));
}

#[test]
fn peer_reconnect_backoff_doubles_then_caps() {
    assert_eq!(peer_reconnect_backoff(0), Duration::from_secs(1));
    assert_eq!(peer_reconnect_backoff(1), Duration::from_secs(2));
    assert_eq!(peer_reconnect_backoff(2), Duration::from_secs(4));
    assert_eq!(peer_reconnect_backoff(3), Duration::from_secs(8));
    assert_eq!(peer_reconnect_backoff(5), Duration::from_secs(32));
    assert_eq!(peer_reconnect_backoff(6), Duration::from_secs(60));
    assert_eq!(peer_reconnect_backoff(10), Duration::from_secs(60));
    assert_eq!(peer_reconnect_backoff(100), Duration::from_secs(60));
}

// ---------------------------------------------------------------------------
// Sprint C: in-process integration harness — outbound routing matrix and the
// direct-call → private-room fallback flow, driven against a real
// ConnectionManager with fake supernode WS sessions (no network).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Presence
// ---------------------------------------------------------------------------

/// Build a peer whose `peer_id` and `identity_pub` differ the way real ones do:
/// a hex SHA-256 of the key versus base64url of the key itself.
fn presence_peer(peer_id: &str, identity_pub: &str) -> crate::peer_store::PeerRecord {
    crate::peer_store::PeerRecord {
        peer_id: peer_id.to_owned(),
        identity_pub: identity_pub.to_owned(),
        auto_connect: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn presence_from_an_identity_key_resolves_to_the_list_peer_id() {
    let mut context = harness::test_cm();
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity"));

    // A reply, so the manager records it without answering back.
    context
        .cm
        .note_peer_presence("base64identity", "online", true)
        .await;

    let event = context.events.try_recv().expect("presence event");
    match event {
        ConnectionEvent::PresenceUpdated { peer_id, status } => {
            // The UIs key their lists on peer_id; emitting the raw sender here
            // is the bug this test exists to catch — it matches nothing.
            assert_eq!(peer_id, "hexpeerid");
            assert_eq!(status, "online");
        }
        other => panic!("expected PresenceUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn presence_tolerates_the_relay_padding_split() {
    let mut context = harness::test_cm();
    // Stored padded, announced bare — the relay strips `=` while signaling
    // keeps it, so the same key arrives both ways depending on the path.
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity=="));

    context
        .cm
        .note_peer_presence("base64identity", "online", true)
        .await;

    match context.events.try_recv().expect("presence event") {
        ConnectionEvent::PresenceUpdated { peer_id, .. } => assert_eq!(peer_id, "hexpeerid"),
        other => panic!("expected PresenceUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn presence_from_an_unknown_peer_is_ignored() {
    let mut context = harness::test_cm();
    context
        .cm
        .note_peer_presence("nobody-we-know", "online", true)
        .await;
    assert!(
        context.events.try_recv().is_err(),
        "an untrusted announce must not create a peer-list entry"
    );
}

#[tokio::test]
async fn a_peer_that_stops_announcing_ages_out() {
    let mut context = harness::test_cm();
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity"));
    context
        .cm
        .note_peer_presence("base64identity", "online", true)
        .await;
    let _ = context.events.try_recv();

    // Still inside the window: nothing retires.
    context.cm.test_set_presence_age(
        "hexpeerid",
        Duration::from_secs(super::manager::PRESENCE_TTL_S / 2),
    );
    context.cm.expire_stale_presence();
    assert!(context.events.try_recv().is_err());
    assert!(context.cm.test_presence_is_fresh("hexpeerid"));

    // Past it: a peer that closed its laptop sends no farewell, so only the
    // sweep can ever turn the dot off.
    context.cm.test_set_presence_age(
        "hexpeerid",
        Duration::from_secs(super::manager::PRESENCE_TTL_S + 1),
    );
    context.cm.expire_stale_presence();
    match context.events.try_recv().expect("offline event") {
        ConnectionEvent::PresenceUpdated { peer_id, status } => {
            assert_eq!(peer_id, "hexpeerid");
            assert_eq!(status, "offline");
        }
        other => panic!("expected PresenceUpdated, got {other:?}"),
    }
    assert!(!context.cm.test_presence_is_fresh("hexpeerid"));
}

#[tokio::test]
async fn an_announce_is_answered_once_and_an_answer_is_not() {
    let mut context = harness::test_cm();
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity"));
    let mut outbound = context.cm.test_add_supernode_session("supernode");

    // First contact: answer immediately so the peer sees us without waiting
    // out a full interval.
    context
        .cm
        .note_peer_presence("base64identity", "online", false)
        .await;
    assert!(
        outbound.try_recv().is_ok(),
        "a first-contact announce must be answered"
    );

    // Answering an answer is what would loop forever.
    context
        .cm
        .note_peer_presence("base64identity", "online", true)
        .await;
    assert!(
        outbound.try_recv().is_err(),
        "an answer must not be answered back"
    );
}

#[tokio::test]
async fn presence_is_addressed_to_the_identity_the_relay_routes_on() {
    let context = harness::test_cm();
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity"));
    context.store.write().upsert(crate::peer_store::PeerRecord {
        peer_id: "hexblocked".to_owned(),
        identity_pub: "base64blocked".to_owned(),
        blocked: true,
        ..Default::default()
    });
    context.store.write().upsert(crate::peer_store::PeerRecord {
        peer_id: "hexsupernode".to_owned(),
        identity_pub: "base64supernode".to_owned(),
        is_supernode: true,
        ..Default::default()
    });

    let targets = context.cm.presence_targets();
    // identity_pub, not peer_id: the supernode keys its sockets by identity,
    // so a peer_id target resolves to nothing and is dropped in silence.
    assert_eq!(targets, vec!["base64identity".to_owned()]);
}

#[tokio::test]
async fn no_announces_are_sent_while_nothing_can_carry_them() {
    let mut context = harness::test_cm();
    context
        .store
        .write()
        .upsert(presence_peer("hexpeerid", "base64identity"));

    // No supernode session and no direct peer: the dispatcher would warn once
    // per trusted peer per tick, so the sweep has to stay quiet instead.
    assert!(!context.cm.has_any_outbound_path());
    context.cm.broadcast_presence().await;

    let mut outbound = context.cm.test_add_supernode_session("supernode");
    assert!(context.cm.has_any_outbound_path());
    context.cm.broadcast_presence().await;
    assert!(
        outbound.try_recv().is_ok(),
        "an announce goes out as soon as a path exists"
    );
}

/// Seed a small room offer from `origin` and mark it requested, as
/// `accept_room_file` does before it sends `SfuFileRequest`.
fn seed_room_pull(t: &mut harness::TestCm, origin: &str, tid: &str) {
    let mgr = t.cm.test_room_file_mgr();
    mgr.on_offer_received_with_room(
        origin,
        "default",
        "SN-A",
        tid,
        "a.bin",
        "00",
        16,
        1,
        "room_file",
        false,
        false,
        "",
    );
    mgr.accept_transfer_locally(tid);
}

/// The reason of the first `FileFailed` for `tid` still queued, if any.
fn file_failed_reason(
    events: &mut tokio::sync::mpsc::Receiver<ConnectionEvent>,
    tid: &str,
) -> Option<String> {
    while let Ok(ev) = events.try_recv() {
        if let ConnectionEvent::FileFailed {
            transfer_id,
            reason,
            ..
        } = ev
        {
            if transfer_id == tid {
                return Some(reason);
            }
        }
    }
    None
}

fn signed_room_file_msg(
    from: &crate::identity::Identity,
    msg_type: MessageType,
    tid: &str,
    to: &str,
) -> crate::protocol::SignalingMessage {
    use serde_json::Value;
    let mut msg = crate::protocol::SignalingMessage::new(msg_type, from.public_id());
    for (k, v) in [("room_id", "default"), ("transfer_id", tid), ("to", to)] {
        msg.payload
            .insert(k.to_owned(), Value::String(v.to_owned()));
    }
    harness::sign(from, &mut msg);
    msg
}

/// The originator refusing one request, for an offer it withdrew or let
/// expire, must fail that pull. Ignoring every targeted refuse left the
/// requester's chip pending with nothing to end it.
#[tokio::test]
async fn a_targeted_refusal_from_the_originator_fails_the_pull() {
    use crate::identity::Identity;
    let mut t = harness::test_cm();
    let me = t.identity.public_id();
    let origin = Identity::generate();
    seed_room_pull(&mut t, &origin.public_id(), "tid-gone");

    // Someone who did not offer the file cannot cancel it.
    let stranger = Identity::generate();
    t.cm.handle_inbound(signed_room_file_msg(
        &stranger,
        MessageType::SfuFileRevoke,
        "tid-gone",
        &me,
    ))
    .await;
    assert!(t.cm.test_room_file_mgr().has_inbound("tid-gone"));
    assert_eq!(file_failed_reason(&mut t.events, "tid-gone"), None);

    t.cm.handle_inbound(signed_room_file_msg(
        &origin,
        MessageType::SfuFileRevoke,
        "tid-gone",
        &me,
    ))
    .await;
    assert!(!t.cm.test_room_file_mgr().has_inbound("tid-gone"));
    assert_eq!(
        file_failed_reason(&mut t.events, "tid-gone").as_deref(),
        Some("no longer shared")
    );
}

/// Offers are held in memory only. Accepting one this process does not know —
/// a bubble left over from before a restart — must fail visibly, not do
/// nothing.
#[tokio::test]
async fn accepting_an_unknown_offer_fails_visibly() {
    let mut t = harness::test_cm();
    t.cm.test_accept_file("tid-stale").await;
    assert_eq!(
        file_failed_reason(&mut t.events, "tid-stale").as_deref(),
        Some("offer no longer available")
    );
}

/// Device routing delivers a pull request to every endpoint of the offering
/// identity. The endpoint that withdrew the offer refuses it; one that never
/// held it must stay silent, or it cancels a live download from its sibling.
#[tokio::test]
async fn only_the_device_that_withdrew_an_offer_refuses_a_pull() {
    use crate::identity::Identity;
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let requester = Identity::generate();
    let refusals = |sent: Vec<crate::protocol::SignalingMessage>, tid: &str| {
        sent.into_iter()
            .filter(|m| {
                m.msg_type == MessageType::SfuFileRevoke
                    && m.payload.get("transfer_id").and_then(Value::as_str) == Some(tid)
            })
            .collect::<Vec<_>>()
    };

    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_file_msg(&requester, MessageType::SfuFileRequest, "tid-never", &me),
    )
    .await;
    assert!(
        refusals(harness::drain_ws(&mut sn), "tid-never").is_empty(),
        "an endpoint that never held the offer must not refuse it"
    );

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![1u8; 64]).unwrap();
    t.cm.test_room_file_mgr()
        .offer_file_from_path_with_id(
            "default",
            "a.bin",
            &src,
            "room_file",
            false,
            Some("tid-withdrawn"),
        )
        .unwrap();
    assert!(t.cm.test_room_file_mgr().revoke_outbound("tid-withdrawn"));
    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_file_msg(
            &requester,
            MessageType::SfuFileRequest,
            "tid-withdrawn",
            &me,
        ),
    )
    .await;
    let refused = refusals(harness::drain_ws(&mut sn), "tid-withdrawn");
    assert_eq!(refused.len(), 1, "the withdrawing endpoint must refuse");
    assert_eq!(
        refused[0].payload.get("to").and_then(Value::as_str),
        Some(requester.public_id().as_str())
    );
}

/// A pull nobody answers — the originator restarted, or only a sibling that
/// never held the offer heard the request — re-asks three times, then keeps
/// the partial and waits for Retry.
#[tokio::test]
async fn an_unanswered_room_pull_resumes_then_waits() {
    let mut t = harness::test_cm();
    seed_room_pull(&mut t, "origin", "tid-silent");

    t.cm.resume_interrupted_transfers().await;
    assert_eq!(
        file_failed_reason(&mut t.events, "tid-silent"),
        None,
        "a fresh pull keeps waiting"
    );

    for _ in 0..crate::file_transfer::MAX_AUTO_RESUME {
        t.cm.test_room_file_mgr().test_backdate_pull(
            "tid-silent",
            crate::file_transfer::PULL_ANSWER_TIMEOUT_SECS + 1.0,
        );
        t.cm.resume_interrupted_transfers().await;
        assert_eq!(
            file_failed_reason(&mut t.events, "tid-silent"),
            None,
            "automatic resume does not fail the pull"
        );
        assert!(t.cm.test_room_file_mgr().has_inbound("tid-silent"));
    }

    t.cm.test_room_file_mgr().test_backdate_pull(
        "tid-silent",
        crate::file_transfer::PULL_ANSWER_TIMEOUT_SECS + 1.0,
    );
    t.cm.resume_interrupted_transfers().await;
    assert_eq!(
        file_failed_reason(&mut t.events, "tid-silent").as_deref(),
        Some(crate::file_transfer::INTERRUPTED_REASON)
    );
    assert!(
        t.cm.test_room_file_mgr().has_inbound("tid-silent"),
        "giving up keeps the inbound partial"
    );
}

fn signed_room_offer(
    from: &crate::identity::Identity,
    tid: &str,
) -> crate::protocol::SignalingMessage {
    use serde_json::Value;
    let mut msg =
        crate::protocol::SignalingMessage::new(MessageType::SfuFileOffer, from.public_id());
    for (k, v) in [
        ("room_id", "default"),
        ("transfer_id", tid),
        ("sha256", "00"),
        ("rel_path", "a.png"),
        ("purpose", "room_file"),
    ] {
        msg.payload
            .insert(k.to_owned(), Value::String(v.to_owned()));
    }
    msg.payload
        .insert("origin_id".to_owned(), Value::String(from.public_id()));
    msg.payload.insert("size".to_owned(), Value::from(16u64));
    msg.payload
        .insert("total_chunks".to_owned(), Value::from(1u64));
    harness::sign(from, &mut msg);
    msg
}

/// A room file posted from our other device must arrive here as something to
/// download, like anyone else's — not as an echo of a send this device made.
#[tokio::test]
async fn an_offer_from_our_other_device_is_inbound_here() {
    let mut t = harness::test_cm();
    let _sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();

    t.cm.handle_inbound_from_supernode("SN-A".into(), signed_room_offer(&t.identity, "tid-sib"))
        .await;
    assert!(t.cm.test_room_file_mgr().has_inbound("tid-sib"));
    let mut offered = None;
    while let Ok(ev) = t.events.try_recv() {
        if let ConnectionEvent::FileOffered {
            transfer_id,
            is_self,
            origin_id,
            ..
        } = ev
        {
            offered = Some((transfer_id, is_self, origin_id));
        }
    }
    let (tid, is_self, origin) = offered.expect("FileOffered");
    assert_eq!(tid, "tid-sib");
    assert!(!is_self, "another device's offer is not this device's echo");
    assert_eq!(origin, me, "but it is still ours");
}

/// An offer this device is serving can come back to it; it must not turn
/// into an inbound copy of our own file.
#[tokio::test]
async fn our_own_offer_coming_back_is_ignored() {
    let mut t = harness::test_cm();
    let _sn = t.cm.test_add_supernode_session("SN-A");
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.png");
    std::fs::write(&src, vec![1u8; 16]).unwrap();
    t.cm.test_room_file_mgr()
        .offer_file_from_path_with_id(
            "default",
            "a.png",
            &src,
            "room_file",
            false,
            Some("tid-own"),
        )
        .unwrap();

    t.cm.handle_inbound_from_supernode("SN-A".into(), signed_room_offer(&t.identity, "tid-own"))
        .await;
    assert!(!t.cm.test_room_file_mgr().has_inbound("tid-own"));
    while let Ok(ev) = t.events.try_recv() {
        assert!(
            !matches!(ev, ConnectionEvent::FileOffered { .. }),
            "no offer event for our own file"
        );
    }
}

/// Our other device pulls a file this one posted by naming our own identity
/// as `to`; this device must serve it, addressed back to that identity.
#[tokio::test]
async fn our_other_device_can_pull_a_file_we_posted() {
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let slot = t.cm.test_key_slot("SN-A", "default");
    t.cm.test_mint_group_key(&slot);
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![1u8; 64]).unwrap();
    t.cm.test_room_file_mgr()
        .offer_file_from_path_with_id(
            "default",
            "a.bin",
            &src,
            "room_file",
            false,
            Some("tid-mine"),
        )
        .unwrap();

    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_file_msg(&t.identity, MessageType::SfuFileRequest, "tid-mine", &me),
    )
    .await;
    let chunks: Vec<_> = harness::drain_ws(&mut sn)
        .into_iter()
        .filter(|m| m.msg_type == MessageType::SfuFileChunk)
        .collect();
    assert!(
        !chunks.is_empty(),
        "the request from our own identity must be served"
    );
    assert!(chunks
        .iter()
        .all(|m| m.payload.get("to").and_then(Value::as_str) == Some(me.as_str())));
}

/// A requester that offers acknowledgements is paced by them, end to end. Our
/// offer says we accept them, an acknowledgement opens the window without
/// restarting the stream, and a requester that offered none is not held.
#[tokio::test]
async fn a_room_download_is_paced_by_the_requesters_acknowledgements() {
    use crate::file_transfer::{CHUNK_SIZE, ROOM_PULL_ACK_EVERY, ROOM_PULL_WINDOW_CHUNKS};
    use crate::identity::Identity;
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let slot = t.cm.test_key_slot("SN-A", "default");
    t.cm.test_mint_group_key(&slot);
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big.bin");
    std::fs::write(&src, vec![3u8; CHUNK_SIZE * ROOM_PULL_WINDOW_CHUNKS * 3]).unwrap();
    let tid = "tid-paced";
    t.cm.test_send_room_file("SN-A", "default", src.to_str().unwrap(), tid);
    t.cm.test_handle_next_internal_event().await;
    let offer = harness::drain_ws(&mut sn)
        .into_iter()
        .find(|m| m.msg_type == MessageType::SfuFileOffer)
        .expect("the offer goes out");
    assert_eq!(offer.payload.get("pull_acks"), Some(&Value::Bool(true)));

    let chunk_indexes = |sent: Vec<crate::protocol::SignalingMessage>| -> Vec<u64> {
        sent.into_iter()
            .filter(|m| m.msg_type == MessageType::SfuFileChunk)
            .filter_map(|m| m.payload.get("chunk_index").and_then(Value::as_u64))
            .collect()
    };
    let requester = Identity::generate();
    let mut request = signed_room_file_msg(&requester, MessageType::SfuFileRequest, tid, &me);
    request.payload.insert("acks".to_owned(), Value::Bool(true));
    harness::sign(&requester, &mut request);
    t.cm.handle_inbound_from_supernode("SN-A".into(), request)
        .await;
    let mut sent = chunk_indexes(harness::drain_ws(&mut sn));
    for _ in 0..20 {
        t.cm.test_pump_files().await;
        sent.extend(chunk_indexes(harness::drain_ws(&mut sn)));
    }
    assert_eq!(
        sent.len(),
        ROOM_PULL_WINDOW_CHUNKS,
        "the window holds the rest"
    );

    let mut ack = signed_room_file_msg(&requester, MessageType::SfuFileRequest, tid, &me);
    ack.payload
        .insert("ack".to_owned(), Value::from(ROOM_PULL_ACK_EVERY as u64));
    harness::sign(&requester, &mut ack);
    t.cm.handle_inbound_from_supernode("SN-A".into(), ack).await;
    let mut more = chunk_indexes(harness::drain_ws(&mut sn));
    for _ in 0..20 {
        t.cm.test_pump_files().await;
        more.extend(chunk_indexes(harness::drain_ws(&mut sn)));
    }
    assert_eq!(
        more,
        (ROOM_PULL_WINDOW_CHUNKS..ROOM_PULL_WINDOW_CHUNKS + ROOM_PULL_ACK_EVERY)
            .map(|i| i as u64)
            .collect::<Vec<_>>(),
        "an acknowledgement continues the stream; it does not restart it"
    );

    // A requester that offered no acknowledgements gets the whole file.
    let older = Identity::generate();
    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_file_msg(&older, MessageType::SfuFileRequest, tid, &me),
    )
    .await;
    let mut unpaced = chunk_indexes(harness::drain_ws(&mut sn));
    for _ in 0..40 {
        t.cm.test_pump_files().await;
        unpaced.extend(chunk_indexes(harness::drain_ws(&mut sn)));
    }
    assert!(
        unpaced.len() >= ROOM_PULL_WINDOW_CHUNKS * 3,
        "{} chunks reached the unpaced requester",
        unpaced.len()
    );
}

/// The requester of a paced offer acknowledges as chunks arrive, with a
/// request that carries `ack` and nothing that would restart the stream.
#[tokio::test]
async fn a_requester_acknowledges_a_paced_offer_as_chunks_arrive() {
    use crate::file_transfer::{CHUNK_SIZE, ROOM_PULL_ACK_EVERY};
    use crate::identity::Identity;
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let origin = Identity::generate();
    let slot = t.cm.test_key_slot("SN-A", "default");
    t.cm.test_mint_group_key(&slot);
    let total = ROOM_PULL_ACK_EVERY * 3;
    let mut offer = signed_room_file_msg(&origin, MessageType::SfuFileOffer, "tid-ack", "");
    offer.payload.remove("to");
    for (k, v) in [
        ("rel_path", Value::from("a.bin")),
        ("sha256", Value::from("00")),
        ("size", Value::from((CHUNK_SIZE * total) as u64)),
        ("total_chunks", Value::from(total as u64)),
        ("purpose", Value::from("room_file")),
        ("pull_acks", Value::Bool(true)),
    ] {
        offer.payload.insert(k.to_owned(), v);
    }
    harness::sign(&origin, &mut offer);
    t.cm.handle_inbound_from_supernode("SN-A".into(), offer)
        .await;
    assert!(t.cm.test_room_file_mgr().inbound_pull_acks("tid-ack"));
    t.cm.test_accept_file("tid-ack").await;
    let request = harness::drain_ws(&mut sn)
        .into_iter()
        .find(|m| m.msg_type == MessageType::SfuFileRequest)
        .expect("accepting sends a request");
    assert_eq!(request.payload.get("acks"), Some(&Value::Bool(true)));

    for index in 0..ROOM_PULL_ACK_EVERY * 2 {
        let (epoch, sealed) =
            t.cm.test_seal_room_chunk(
                &slot,
                &origin.public_id(),
                "tid-ack",
                index as u64,
                &vec![0u8; CHUNK_SIZE],
            )
            .unwrap();
        let mut chunk = signed_room_file_msg(&origin, MessageType::SfuFileChunk, "tid-ack", &me);
        use base64::Engine;
        chunk.payload.insert(
            "data".to_owned(),
            Value::from(base64::engine::general_purpose::STANDARD.encode(sealed)),
        );
        chunk
            .payload
            .insert("chunk_index".to_owned(), Value::from(index as u64));
        chunk.payload.insert("e2e".to_owned(), Value::Bool(true));
        chunk
            .payload
            .insert("epoch".to_owned(), Value::from(epoch as u64));
        harness::sign(&origin, &mut chunk);
        t.cm.handle_inbound_from_supernode("SN-A".into(), chunk)
            .await;
    }
    let acks: Vec<_> = harness::drain_ws(&mut sn)
        .into_iter()
        .filter(|m| m.msg_type == MessageType::SfuFileRequest)
        .collect();
    let acked: Vec<u64> = acks
        .iter()
        .filter_map(|m| m.payload.get("ack").and_then(Value::as_u64))
        .collect();
    assert_eq!(
        acked,
        vec![ROOM_PULL_ACK_EVERY as u64, (ROOM_PULL_ACK_EVERY * 2) as u64]
    );
    assert!(acks.iter().all(|m| !m.payload.contains_key("resume_from")
        && m.payload.get("to").and_then(Value::as_str) == Some(origin.public_id().as_str())));
    t.cm.test_room_file_mgr().discard_inbound("tid-ack");
}

fn signed_room_pull(
    from: &crate::identity::Identity,
    tid: &str,
    to: &str,
    resume_from: Option<u64>,
) -> crate::protocol::SignalingMessage {
    use serde_json::Value;
    let mut msg = signed_room_file_msg(from, MessageType::SfuFileRequest, tid, to);
    if let Some(from_chunk) = resume_from {
        msg.payload
            .insert("resume_from".to_owned(), Value::from(from_chunk));
        harness::sign(from, &mut msg);
    }
    msg
}

/// A member who already asked keeps receiving after the advertisement window.
/// Someone who has not asked yet is refused, and only they get a revoke.
#[tokio::test]
async fn a_pull_already_started_continues_after_the_offer_window() {
    use crate::identity::Identity;
    use serde_json::Value;
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let slot = t.cm.test_key_slot("SN-A", "default");
    t.cm.test_mint_group_key(&slot);
    let requester = Identity::generate();
    let other = Identity::generate();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![1u8; 64]).unwrap();
    t.cm.test_room_file_mgr()
        .offer_file_from_path_with_id(
            "default",
            "a.bin",
            &src,
            "room_file",
            false,
            Some("tid-live"),
        )
        .unwrap();

    let chunks_of = |sent: Vec<crate::protocol::SignalingMessage>| {
        sent.into_iter()
            .filter(|m| m.msg_type == MessageType::SfuFileChunk)
            .count()
    };
    // A 64-byte file is one chunk. Resuming at chunk 1 is still an answer:
    // the sender emits COMPLETE and no further chunk.
    let completes_of = |sent: Vec<crate::protocol::SignalingMessage>| {
        sent.into_iter()
            .filter(|m| m.msg_type == MessageType::SfuFileComplete)
            .count()
    };
    let revokes_of = |sent: Vec<crate::protocol::SignalingMessage>, who: &str| {
        sent.into_iter()
            .filter(|m| {
                m.msg_type == MessageType::SfuFileRevoke
                    && m.payload.get("transfer_id").and_then(Value::as_str) == Some("tid-live")
                    && m.payload.get("to").and_then(Value::as_str) == Some(who)
            })
            .count()
    };

    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_pull(&requester, "tid-live", &me, None),
    )
    .await;
    let first = harness::drain_ws(&mut sn);
    assert!(chunks_of(first) > 0, "the first request starts the pull");

    t.cm.test_room_file_mgr()
        .test_backdate_offer("tid-live", crate::file_transfer::OFFER_TTL_SECS + 1.0);
    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_pull(&requester, "tid-live", &me, Some(1)),
    )
    .await;
    let again = harness::drain_ws(&mut sn);
    assert!(
        chunks_of(again.clone()) + completes_of(again.clone()) > 0,
        "the same member is still served"
    );
    assert_eq!(revokes_of(again, &requester.public_id()), 0);

    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_pull(&other, "tid-live", &me, None),
    )
    .await;
    let late = harness::drain_ws(&mut sn);
    assert_eq!(chunks_of(late.clone()) + completes_of(late.clone()), 0);
    assert_eq!(revokes_of(late, &other.public_id()), 1);
}

/// A 1:1 resume after the window is still served. A first accept is refused,
/// and an accept for an id this device never held stays silent.
#[tokio::test]
async fn a_direct_resume_continues_after_the_offer_window() {
    use crate::identity::Identity;
    use crate::peer_store::PeerRecord;
    use crate::protocol::SignalingMessage;
    use serde_json::Value;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let peer = Identity::generate();
    t.store.write().upsert(PeerRecord {
        peer_id: peer.peer_id(),
        identity_pub: peer.public_id(),
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![7u8; 64]).unwrap();
    t.cm.test_file_mgr()
        .offer_file_from_path_with_id("peer", "a.bin", &src, "file", false, Some("tid-direct"))
        .unwrap();

    // A second accept with the same payload is a replay unless its timestamp
    // differs. Nudge each one. A refuse addressed to a trusted peer leaves as
    // EncryptedSignal; open that envelope before looking at the reason.
    let relay_key = t
        .identity
        .derive_pairwise_relay_key(&peer.public_id())
        .expect("paired relay key");
    let mut stamp = 0.0f64;
    let mut accept = |tid: &str, resume: Option<u64>| {
        stamp += 0.001;
        let mut msg = SignalingMessage::new(MessageType::FileTransferAccept, peer.public_id());
        msg.timestamp += stamp;
        msg.payload
            .insert("transfer_id".to_owned(), Value::String(tid.to_owned()));
        if let Some(from) = resume {
            msg.payload
                .insert("resume_from".to_owned(), Value::from(from));
        }
        harness::sign(&peer, &mut msg);
        msg
    };
    let open = |sent: Vec<SignalingMessage>| {
        use crate::crypto::{b64url_decode, decrypt_blob};
        sent.into_iter()
            .map(|m| {
                if m.msg_type != MessageType::EncryptedSignal {
                    return m;
                }
                let Some(ct) = m.payload.get("ciphertext").and_then(Value::as_str) else {
                    return m;
                };
                let Ok(raw) = b64url_decode(ct) else {
                    return m;
                };
                let Ok(plain) = decrypt_blob(&relay_key, &raw) else {
                    return m;
                };
                let Ok(text) = std::str::from_utf8(&plain) else {
                    return m;
                };
                SignalingMessage::from_json(text).unwrap_or(m)
            })
            .collect::<Vec<_>>()
    };
    let kinds = |sent: Vec<SignalingMessage>| {
        open(sent)
            .into_iter()
            .map(|m| m.msg_type)
            .collect::<Vec<_>>()
    };

    t.cm.handle_inbound(accept("tid-never", None)).await;
    assert!(
        !kinds(harness::drain_ws(&mut sn)).contains(&MessageType::FileTransferError),
        "an id this device never held stays silent"
    );

    t.cm.handle_inbound(accept("tid-direct", None)).await;
    assert!(
        kinds(harness::drain_ws(&mut sn)).contains(&MessageType::FileTransferChunk),
        "the first accept starts the send"
    );

    t.cm.test_file_mgr()
        .test_backdate_offer("tid-direct", crate::file_transfer::OFFER_TTL_SECS + 1.0);
    t.cm.handle_inbound(accept("tid-direct", Some(0))).await;
    let resumed = kinds(harness::drain_ws(&mut sn));
    assert!(resumed.contains(&MessageType::FileTransferChunk));
    assert!(!resumed.contains(&MessageType::FileTransferError));

    t.cm.handle_inbound(accept("tid-direct", None)).await;
    let refused = open(harness::drain_ws(&mut sn));
    assert!(refused.iter().any(|m| {
        m.msg_type == MessageType::FileTransferError
            && m.payload.get("reason").and_then(Value::as_str) == Some("no longer shared")
    }));
}

fn offered_files(
    events: &mut tokio::sync::mpsc::Receiver<ConnectionEvent>,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let ConnectionEvent::FileOffered {
            transfer_id, size, ..
        } = ev
        {
            out.push((transfer_id, size));
        }
    }
    out
}

/// Sending a file hashes all of it, seconds for a large one, so the manager
/// hashes off its loop and offers the file when the hash comes back.
#[tokio::test]
async fn a_room_file_is_offered_once_its_hash_finishes() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![1u8; 64]).unwrap();

    t.cm.test_send_room_file("SN-A", "default", src.to_str().unwrap(), "tid-hashing");
    assert!(
        !t.cm.test_room_file_mgr().has_outbound("tid-hashing"),
        "nothing is offered before the hash returns"
    );
    assert!(offered_files(&mut t.events).is_empty());

    t.cm.test_handle_next_internal_event().await;
    assert!(t.cm.test_room_file_mgr().has_outbound("tid-hashing"));
    assert_eq!(
        offered_files(&mut t.events),
        vec![("tid-hashing".to_owned(), 64)]
    );
    assert!(harness::drain_ws(&mut sn)
        .iter()
        .any(|m| m.msg_type == MessageType::SfuFileOffer));
}

/// Deleting the message while its file is still being hashed must stop the
/// offer from ever going out.
#[tokio::test]
async fn a_file_withdrawn_while_it_hashes_is_never_offered() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-A");
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.bin");
    std::fs::write(&src, vec![1u8; 64]).unwrap();

    t.cm.test_send_room_file("SN-A", "default", src.to_str().unwrap(), "tid-early");
    assert!(t.cm.test_withdraw_offer_in_preparation("tid-early"));
    t.cm.test_handle_next_internal_event().await;

    assert!(!t.cm.test_room_file_mgr().has_outbound("tid-early"));
    assert!(offered_files(&mut t.events).is_empty());
    assert!(!harness::drain_ws(&mut sn)
        .iter()
        .any(|m| m.msg_type == MessageType::SfuFileOffer));
}

/// The last COMPLETE of a streamed download hands the file to a blocking
/// thread to hash; the download finishes when that hash comes back.
#[tokio::test]
async fn a_streamed_room_download_completes_after_its_hash() {
    use crate::file_transfer::{TransferPayload, CHUNK_SIZE, INLINE_MAX};
    use crate::identity::Identity;
    use sha2::Digest as _;
    let mut t = harness::test_cm();
    let _sn = t.cm.test_add_supernode_session("SN-A");
    let me = t.identity.public_id();
    let origin = Identity::generate();
    let data = vec![7u8; INLINE_MAX + 1];
    let sha = hex::encode(sha2::Sha256::digest(&data));

    let mgr = t.cm.test_room_file_mgr();
    mgr.on_offer_received_with_room(
        &origin.public_id(),
        "default",
        "SN-A",
        "tid-big",
        "big.bin",
        &sha,
        data.len(),
        data.len().div_ceil(CHUNK_SIZE),
        "room_file",
        false,
        false,
        "",
    );
    mgr.accept_transfer_locally("tid-big");
    for (i, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
        mgr.on_chunk_bytes_received("tid-big", i, chunk.to_vec());
    }

    t.cm.handle_inbound_from_supernode(
        "SN-A".into(),
        signed_room_file_msg(&origin, MessageType::SfuFileComplete, "tid-big", &me),
    )
    .await;
    let mut early = Vec::new();
    while let Ok(ev) = t.events.try_recv() {
        early.push(ev);
    }
    assert!(
        !early
            .iter()
            .any(|ev| matches!(ev, ConnectionEvent::FileComplete { .. })),
        "the hash has not run yet"
    );

    t.cm.test_handle_next_internal_event().await;
    let mut saved = None;
    while let Ok(ev) = t.events.try_recv() {
        if let ConnectionEvent::FileComplete {
            transfer_id,
            room_id,
            payload: TransferPayload::SavedAt { path, len },
            ..
        } = ev
        {
            saved = Some((transfer_id, room_id, path, len));
        }
    }
    let (tid, room, path, len) = saved.expect("FileComplete after the hash");
    assert_eq!(tid, "tid-big");
    assert_eq!(room, "default");
    assert_eq!(len, data.len() as u64);
    let _ = std::fs::remove_file(path);
}

mod harness {
    use super::super::events::ConnectionEvent;
    use super::super::ConnectionManager;
    use crate::identity::Identity;
    use crate::peer_store::PeerStore;
    use crate::protocol::SignalingMessage;
    use parking_lot::RwLock;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    pub(super) struct TestCm {
        pub cm: ConnectionManager,
        pub events: mpsc::Receiver<ConnectionEvent>,
        pub identity: Arc<Identity>,
        pub store: Arc<RwLock<PeerStore>>,
        // Keeps the peer-store file alive for the duration of the test.
        _dir: tempfile::TempDir,
    }

    pub(super) fn test_cm() -> TestCm {
        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(Identity::generate());
        let store = PeerStore::open(&identity, Some(&dir.path().join("peers.dat"))).unwrap();
        let store = Arc::new(RwLock::new(store));
        let (cm, events) =
            ConnectionManager::new_for_test(Arc::clone(&identity), Arc::clone(&store));
        TestCm {
            cm,
            events,
            identity,
            store,
            _dir: dir,
        }
    }

    /// Ed25519-sign `msg` in place the same way peers/supernodes do on the wire.
    pub(super) fn sign(identity: &Identity, msg: &mut SignalingMessage) {
        use base64::Engine;
        let canonical = msg.canonical_bytes().unwrap();
        let sig = identity.sign(&canonical);
        msg.signature = Some(base64::engine::general_purpose::URL_SAFE.encode(sig));
    }

    /// Drain everything currently queued on a fake supernode WS session and
    /// parse the Text frames back into `SignalingMessage`s.
    pub(super) fn drain_ws(rx: &mut mpsc::Receiver<WsMessage>) -> Vec<SignalingMessage> {
        let mut out = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let WsMessage::Text(text) = frame {
                if let Ok(msg) = SignalingMessage::from_json(&text) {
                    out.push(msg);
                }
            }
        }
        out
    }
}

#[tokio::test]
async fn routing_fans_out_peer_traffic_and_single_homes_supernode_traffic() {
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();
    let mut sn_a = t.cm.test_add_supernode_session("SN-AAAA");
    let mut sn_b = t.cm.test_add_supernode_session("SN-BBBB");

    // Peer-targeted chat with no direct QUIC session must fan out to every
    // connected supernode — a multi-homed recipient may be live on only one.
    let mut chat = SignalingMessage::new(MessageType::ChatMessage, t.identity.public_id());
    chat.target = Some("some-remote-peer".to_owned());
    chat.payload
        .insert("message_id".to_owned(), Value::String("m1".to_owned()));
    chat.payload
        .insert("body".to_owned(), Value::String("hello".to_owned()));
    t.cm.dispatch_outbound(chat).await;

    let got_a = harness::drain_ws(&mut sn_a);
    let got_b = harness::drain_ws(&mut sn_b);
    assert_eq!(got_a.len(), 1, "fan-out must reach supernode A");
    assert_eq!(got_b.len(), 1, "fan-out must reach supernode B");

    // Supernode-targeted signaling stays single-homed on that session.
    let mut list = SignalingMessage::new(MessageType::SfuRoomList, t.identity.public_id());
    list.target = Some("SN-AAAA".to_owned());
    t.cm.dispatch_outbound(list).await;

    let got_a = harness::drain_ws(&mut sn_a);
    let got_b = harness::drain_ws(&mut sn_b);
    assert_eq!(
        got_a.len(),
        1,
        "supernode-targeted message must reach its target"
    );
    assert_eq!(got_a[0].msg_type, MessageType::SfuRoomList);
    assert!(
        got_b.is_empty(),
        "supernode-targeted message must not fan out"
    );
}

#[tokio::test]
async fn chat_without_any_route_fails_fast_with_event() {
    use super::events::ConnectionEvent;
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();
    // No supernode sessions, no direct QUIC: the send must fail immediately
    // with ChatSendFailed rather than vanishing.
    let mut chat = SignalingMessage::new(MessageType::ChatMessage, t.identity.public_id());
    chat.target = Some("unreachable-peer".to_owned());
    chat.payload
        .insert("message_id".to_owned(), Value::String("m2".to_owned()));
    t.cm.dispatch_outbound(chat).await;

    match t.events.try_recv() {
        Ok(ConnectionEvent::ChatSendFailed {
            peer_id,
            message_id,
            reason,
        }) => {
            assert_eq!(peer_id, "unreachable-peer");
            assert_eq!(message_id, "m2");
            assert_eq!(reason, "peer is offline");
        }
        other => panic!("expected ChatSendFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn voice_hold_keeps_file_payloads_off_the_websocket() {
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;
    use std::time::Duration;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_hold_voice(Duration::from_secs(30));

    let mut chunk = SignalingMessage::new(MessageType::SfuFileChunk, t.identity.public_id());
    chunk.target = Some("SN-AAAA".to_owned());
    chunk.payload.insert(
        "transfer_id".to_owned(),
        Value::String("room-chunk".to_owned()),
    );
    assert!(
        !t.cm.dispatch_outbound(chunk).await,
        "a room file chunk must wait, not ride the WebSocket, while voice holds"
    );
    assert!(harness::drain_ws(&mut sn).is_empty());

    let mut direct = SignalingMessage::new(MessageType::FileTransferChunk, t.identity.public_id());
    direct.target = Some("some-peer".to_owned());
    direct.payload.insert(
        "transfer_id".to_owned(),
        Value::String("direct-chunk".to_owned()),
    );
    assert!(!t.cm.dispatch_outbound(direct).await);
    assert!(harness::drain_ws(&mut sn).is_empty());

    let mut chat = SignalingMessage::new(MessageType::SfuChat, t.identity.public_id());
    chat.target = Some("SN-AAAA".to_owned());
    chat.payload
        .insert("body".to_owned(), Value::String("hi".to_owned()));
    assert!(t.cm.dispatch_outbound(chat).await);
    let got = harness::drain_ws(&mut sn);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].msg_type, MessageType::SfuChat);

    t.cm.test_release_voice_hold();
    let mut again = SignalingMessage::new(MessageType::SfuFileChunk, t.identity.public_id());
    again.target = Some("SN-AAAA".to_owned());
    again.payload.insert(
        "transfer_id".to_owned(),
        Value::String("room-chunk".to_owned()),
    );
    assert!(t.cm.dispatch_outbound(again).await);
    assert_eq!(
        harness::drain_ws(&mut sn)[0].msg_type,
        MessageType::SfuFileChunk
    );

    t.cm.test_set_voice_ws_cooldown(true);
    t.cm.test_release_voice_wire();
    let mut during_cooldown =
        SignalingMessage::new(MessageType::SfuFileComplete, t.identity.public_id());
    during_cooldown.target = Some("SN-AAAA".to_owned());
    during_cooldown.payload.insert(
        "transfer_id".to_owned(),
        Value::String("room-chunk".to_owned()),
    );
    assert!(
        !t.cm.dispatch_outbound(during_cooldown).await,
        "file completion stays off the WebSocket while room voice is on it"
    );
    assert!(harness::drain_ws(&mut sn).is_empty());
}

#[tokio::test]
async fn voice_hold_stops_the_file_pump() {
    use std::time::Duration;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.bin");
    std::fs::write(&path, vec![3u8; 70_000]).unwrap();
    let offer = crate::file_transfer::prepare_path_offer(&path, "file", Some("hold-pump")).unwrap();
    let (tid, _) =
        t.cm.test_file_mgr()
            .insert_prepared("peer-1", "a.bin", offer, false, 3600.0);
    assert!(t
        .cm
        .test_file_mgr()
        .start_stream_for(&tid, "peer-1", 0)
        .is_empty());

    t.cm.test_hold_voice(Duration::from_secs(30));
    t.cm.test_pump_files().await;
    let (cursor, stalls, retry_after) =
        t.cm.test_file_mgr().test_outbound_send_state(&tid).unwrap();
    assert_eq!(cursor, 0, "voice hold must not hand file bytes to the path");
    assert_eq!(stalls, 0, "a paused pump must not count as a failed send");
    assert_eq!(retry_after, 0.0);
    assert!(harness::drain_ws(&mut sn).is_empty());

    t.cm.test_release_voice_hold();
    t.cm.test_pump_files().await;
    let (cursor, stalls, _) = t.cm.test_file_mgr().test_outbound_send_state(&tid).unwrap();
    assert!(
        cursor > 0,
        "the transfer resumes when voice releases the uplink"
    );
    assert_eq!(stalls, 0);
    assert!(harness::drain_ws(&mut sn)
        .iter()
        .any(|msg| msg.msg_type == crate::protocol::MessageType::FileTransferChunk));
}

#[tokio::test]
async fn direct_call_fallback_creates_private_room_then_invites_peer() {
    use super::events::ConnectionEvent;
    use crate::identity::Identity;
    use crate::peer_store::PeerRecord;
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();

    // A trusted supernode with a live (fake) session.
    let sn_identity = Identity::generate();
    let sn_id = sn_identity.public_id();
    {
        let mut store = t.store.write();
        store.upsert(PeerRecord {
            peer_id: sn_identity.peer_id(),
            identity_pub: sn_id.clone(),
            is_supernode: true,
            ..Default::default()
        });
    }
    let mut sn_rx = t.cm.test_add_supernode_session(&sn_id);

    // 1) Kick off the fallback: a private `direct-…` room create must go to
    //    the trusted supernode.
    t.cm.start_direct_call_fallback("remote-callee").await;
    let sent = harness::drain_ws(&mut sn_rx);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].msg_type, MessageType::SfuRoomCreate);
    let room_id = sent[0].payload["room_id"].as_str().unwrap().to_owned();
    assert!(room_id.starts_with("direct-"), "temp room id: {room_id}");
    assert_eq!(sent[0].payload["room_type"], "private");

    // Re-entrancy guard: a second start for the same peer is a no-op.
    t.cm.start_direct_call_fallback("remote-callee").await;
    assert!(harness::drain_ws(&mut sn_rx).is_empty());

    // 2) The supernode acks the create. The manager must auto-join and send
    //    the callee a CallRequest carrying the room coordinates + token.
    let mut ack = SignalingMessage::new(MessageType::SfuRoomCreated, sn_id.clone());
    for (k, v) in [
        ("room_id", room_id.as_str()),
        ("room_name", "Direct call"),
        ("room_type", "private"),
        ("invite_token", "tok-123"),
    ] {
        ack.payload
            .insert(k.to_owned(), Value::String(v.to_owned()));
    }
    harness::sign(&sn_identity, &mut ack);
    t.cm.handle_inbound_from_supernode(sn_id.clone(), ack).await;

    let sent = harness::drain_ws(&mut sn_rx);
    let kinds: Vec<_> = sent.iter().map(|m| m.msg_type.clone()).collect();
    assert!(
        kinds.contains(&MessageType::SfuJoin),
        "must join the temp room, got {kinds:?}"
    );
    let call_req = sent
        .iter()
        .find(|m| m.msg_type == MessageType::CallRequest)
        .expect("CallRequest with fallback coordinates must be relayed");
    assert_eq!(call_req.target.as_deref(), Some("remote-callee"));
    assert_eq!(call_req.payload["fallback_supernode_id"], sn_id.as_str());
    assert_eq!(call_req.payload["fallback_room_id"], room_id.as_str());
    assert_eq!(call_req.payload["fallback_invite_token"], "tok-123");

    // 3) The caller UI is told to switch to room audio; the temp room must NOT
    //    surface as a normal RoomCreated (no sidebar / room-store entry).
    let mut saw_fallback_ready = false;
    while let Ok(ev) = t.events.try_recv() {
        match ev {
            ConnectionEvent::CallFallbackRoomReady {
                peer_id,
                supernode_id,
                room_id: rid,
            } => {
                assert_eq!(peer_id, "remote-callee");
                assert_eq!(supernode_id, sn_id);
                assert_eq!(rid, room_id);
                saw_fallback_ready = true;
            }
            ConnectionEvent::RoomCreated { .. } => {
                panic!("temp direct-call room must not emit RoomCreated")
            }
            _ => {}
        }
    }
    assert!(saw_fallback_ready, "CallFallbackRoomReady must be emitted");
}

#[tokio::test]
async fn inbound_call_request_surfaces_fallback_room_coordinates() {
    use super::events::ConnectionEvent;
    use crate::identity::Identity;
    use crate::peer_store::PeerRecord;
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();

    // Callee side: the caller must be a trusted peer (Call* trust gate).
    let caller = Identity::generate();
    {
        let mut store = t.store.write();
        store.upsert(PeerRecord {
            peer_id: caller.peer_id(),
            identity_pub: caller.public_id(),
            ..Default::default()
        });
    }

    let mut req = SignalingMessage::new(MessageType::CallRequest, caller.public_id());
    req.target = Some(t.identity.public_id());
    for (k, v) in [
        ("fallback_supernode_id", "SN-XYZ"),
        ("fallback_room_id", "direct-abc-def-1"),
        ("fallback_invite_token", "tok-9"),
    ] {
        req.payload
            .insert(k.to_owned(), Value::String(v.to_owned()));
    }
    harness::sign(&caller, &mut req);
    t.cm.handle_inbound(req).await;

    match t.events.try_recv() {
        Ok(ConnectionEvent::CallRequest {
            peer_id,
            fallback_supernode_id,
            fallback_room_id,
            fallback_invite_token,
        }) => {
            assert_eq!(peer_id, caller.peer_id());
            assert_eq!(fallback_supernode_id, "SN-XYZ");
            assert_eq!(fallback_room_id, "direct-abc-def-1");
            assert_eq!(fallback_invite_token, "tok-9");
        }
        other => panic!("expected CallRequest event, got {other:?}"),
    }
}

/// `room_absent` means the room lives on another cluster member and hasn't
/// been gossiped to this one yet (see `cluster_link::RoomRoster`) — a
/// transient condition right after that member restarts. It must be retried
/// on the same supernode, not surfaced as an immediate hard failure.
#[tokio::test]
async fn sfu_join_result_room_absent_is_retried_not_surfaced() {
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();
    let sn_identity = Identity::generate();
    let sn_id = sn_identity.public_id();
    let mut sn_ws = t.cm.test_add_supernode_session(&sn_id);

    let mut deny = SignalingMessage::new(MessageType::SfuJoinResult, sn_id.clone());
    deny.payload
        .insert("room_id".to_owned(), Value::String("room-1".to_owned()));
    deny.payload
        .insert("accepted".to_owned(), Value::Bool(false));
    deny.payload
        .insert("reason".to_owned(), Value::String("room_absent".to_owned()));
    harness::sign(&sn_identity, &mut deny);
    t.cm.handle_inbound(deny).await;

    assert!(
        t.events.try_recv().is_err(),
        "room_absent must be retried silently, not surfaced as RoomJoinRejected"
    );

    // Fast-forward past the retry's backoff (real time isn't advanced in a
    // unit test) and confirm the join gets replayed to the same supernode.
    t.cm.test_arm_room_join_retry(
        &sn_id,
        "room-1",
        0,
        std::time::Instant::now() - Duration::from_secs(1),
    );
    t.cm.test_retry_pending_room_joins().await;
    let sent = harness::drain_ws(&mut sn_ws);
    assert!(
        sent.iter().any(|m| m.msg_type == MessageType::SfuJoin
            && m.payload.get("room_id").and_then(Value::as_str) == Some("room-1")),
        "expected a retried SfuJoin for room-1, got {sent:?}"
    );
}

/// Non-transient deny reasons (room full, not on the ACL, ...) must still
/// surface immediately — only `room_absent` gets the silent-retry treatment.
#[tokio::test]
async fn sfu_join_result_not_allowed_surfaces_rejection_immediately() {
    use super::events::ConnectionEvent;
    use crate::identity::Identity;
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();
    let sn_identity = Identity::generate();
    let sn_id = sn_identity.public_id();
    let _sn_ws = t.cm.test_add_supernode_session(&sn_id);

    let mut deny = SignalingMessage::new(MessageType::SfuJoinResult, sn_id.clone());
    deny.payload
        .insert("room_id".to_owned(), Value::String("room-1".to_owned()));
    deny.payload
        .insert("accepted".to_owned(), Value::Bool(false));
    deny.payload
        .insert("reason".to_owned(), Value::String("not_allowed".to_owned()));
    harness::sign(&sn_identity, &mut deny);
    t.cm.handle_inbound(deny).await;

    match t.events.try_recv() {
        Ok(ConnectionEvent::RoomJoinRejected {
            supernode_id,
            room_id,
            reason,
        }) => {
            assert_eq!(supernode_id, sn_id);
            assert_eq!(room_id, "room-1");
            assert_eq!(reason, "not_allowed");
        }
        other => panic!("expected RoomJoinRejected, got {other:?}"),
    }
}

/// A `room_absent` retry that never resolves must stop after
/// `ROOM_JOIN_MAX_ATTEMPTS` and surface the failure the UI never got —
/// otherwise a permanently roomless node retries forever with no feedback.
#[tokio::test]
async fn room_join_retry_gives_up_after_max_attempts() {
    use super::events::ConnectionEvent;
    use super::manager::ROOM_JOIN_MAX_ATTEMPTS;
    use crate::protocol::MessageType;

    let mut t = harness::test_cm();
    let sn_id = "SN-STALE".to_owned();
    let mut sn_ws = t.cm.test_add_supernode_session(&sn_id);
    t.cm.test_arm_room_join_retry(
        &sn_id,
        "room-1",
        ROOM_JOIN_MAX_ATTEMPTS,
        std::time::Instant::now(),
    );
    t.cm.test_retry_pending_room_joins().await;

    match t.events.try_recv() {
        Ok(ConnectionEvent::RoomJoinRejected {
            supernode_id,
            room_id,
            reason,
        }) => {
            assert_eq!(supernode_id, sn_id);
            assert_eq!(room_id, "room-1");
            assert_eq!(reason, "room_absent");
        }
        other => panic!("expected RoomJoinRejected after exhausting retries, got {other:?}"),
    }
    let sent = harness::drain_ws(&mut sn_ws);
    assert!(
        !sent.iter().any(|m| m.msg_type == MessageType::SfuJoin),
        "must not resend once retries are exhausted, got {sent:?}"
    );
}

// ── Transport matrix: {direct P2P, SFU room} x {text, voice, video} ──────────
//
// Every cell must ride DoubleSlash's own transport over QUIC. These tests pin the
// *routing decision* — which lane a payload leaves by, and with which channel
// tag — because that is where this feature set has repeatedly broken silently:
// a path with a live handler but no emitter, or a sender gated on room state it
// does not have, produces no error anywhere. It simply never sends.

/// Direct 1:1 text goes out on the peer's QUIC reliable stream, not the
/// supernode, whenever a direct session exists.
#[tokio::test]
async fn p2p_text_prefers_direct_quic_over_the_supernode() {
    use crate::protocol::{MessageType, SignalingMessage};
    use doubleslash_features::channel_frame;
    use serde_json::Value;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    let mut peer = t.cm.test_add_peer_session("peer-direct");

    let mut chat = SignalingMessage::new(MessageType::ChatMessage, t.identity.public_id());
    chat.target = Some("peer-direct".to_owned());
    chat.payload
        .insert("message_id".to_owned(), Value::String("m1".to_owned()));
    chat.payload
        .insert("body".to_owned(), Value::String("hi".to_owned()));
    t.cm.dispatch_outbound(chat).await;

    let frame = peer.try_recv().expect("direct QUIC must carry the chat");
    let bytes = match frame {
        super::internal::PeerOutbound::Reliable(b) => b,
        other => panic!("chat must use the reliable stream, got {other:?}"),
    };
    assert_eq!(
        bytes[0],
        channel_frame::CHAT_TAG,
        "direct chat must ride the chat channel tag"
    );
    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "a live direct session must not also relay through the supernode"
    );
}

/// Direct voice rides an unreliable QUIC datagram under the audio tag.
/// Reliability is deliberately not wanted: a retransmitted Opus frame arrives
/// too late to play and only adds latency behind it.
#[tokio::test]
async fn p2p_voice_uses_a_quic_datagram_with_the_audio_tag() {
    use doubleslash_features::channel_frame;

    let mut t = harness::test_cm();
    let mut peer = t.cm.test_add_peer_session("peer-direct");

    t.cm.test_send_audio_datagram("peer-direct", vec![0xAA; 80])
        .await;

    let frame = peer.try_recv().expect("audio must reach the peer");
    match frame {
        super::internal::PeerOutbound::Datagram(b) => {
            assert_eq!(b[0], channel_frame::AUDIO_TAG);
        }
        other => panic!("audio must be a datagram, got {other:?}"),
    }
}

/// Direct video rides QUIC datagrams under the video tag, fragmented — one
/// encoded frame does not fit a single datagram the way an Opus frame does.
#[tokio::test]
async fn p2p_video_fragments_across_quic_datagrams_with_the_video_tag() {
    use doubleslash_features::channel_frame;

    let mut t = harness::test_cm();
    let mut peer = t.cm.test_add_peer_session("peer-direct");

    // Comfortably larger than one datagram, so fragmentation is exercised.
    t.cm.test_send_video_datagram("peer-direct", vec![0x5A; 8000], true)
        .await;

    let mut fragments = 0usize;
    while let Ok(frame) = peer.try_recv() {
        match frame {
            super::internal::PeerOutbound::Datagram(b) => {
                assert_eq!(
                    b[0],
                    channel_frame::VIDEO_TAG,
                    "direct video must ride the direct video tag, not the room one"
                );
                assert!(
                    b.len() <= crate::video::PORTABLE_MAX_DATAGRAM,
                    "fragment of {} bytes exceeds the datagram budget",
                    b.len()
                );
                fragments += 1;
            }
            other => panic!("video must be datagrams, got {other:?}"),
        }
    }
    assert!(
        fragments > 1,
        "an 8000-byte frame must fragment; got {fragments}"
    );
}

/// A direct peer that is not connected must not silently swallow video.
#[tokio::test]
async fn p2p_video_without_a_session_sends_nothing() {
    let mut t = harness::test_cm();
    let mut peer = t.cm.test_add_peer_session("peer-direct");
    // A different peer id: nothing is connected for this one.
    t.cm.test_send_video_datagram("peer-absent", vec![0x11; 4000], true)
        .await;
    assert!(
        peer.try_recv().is_err(),
        "video for an absent peer must not leak onto another peer's session"
    );
}

/// Room text is supernode-targeted, so it leaves via the supernode lane rather
/// than any direct peer session that happens to exist — and only once the room
/// is keyed.
#[tokio::test]
async fn sfu_text_targets_the_supernode_not_a_direct_peer() {
    use crate::protocol::MessageType;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    let mut peer = t.cm.test_add_peer_session("peer-direct");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_mint_group_key("room-1");

    t.cm.test_send_sfu_chat("SN-AAAA", "room-1", "hello room", "me", "msg-1")
        .await;

    let sent = harness::drain_ws(&mut sn);
    let chat = sent
        .iter()
        .find(|m| m.msg_type == MessageType::SfuChat)
        .unwrap_or_else(|| panic!("room chat must reach the supernode, got {sent:?}"));
    // The body on the wire is sealed under the room key, never the plaintext.
    let body = chat
        .payload
        .get("body")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    assert!(
        !body.contains("hello room"),
        "room chat body must be sealed, not cleartext: {body}"
    );
    assert_eq!(
        chat.payload.get("e2e").and_then(serde_json::Value::as_bool),
        Some(true),
        "room chat must be flagged e2e"
    );
    assert!(
        peer.try_recv().is_err(),
        "room chat must not be sent down a direct peer session"
    );
}

/// Room chat fails **closed** before keying. The deterministic fallback key can
/// still seal, but it is not confidential against the supernode (which knows
/// the room id), so sending under it would be worse than not sending — the user
/// would believe the message was private.
#[tokio::test]
async fn sfu_text_is_dropped_until_the_room_is_keyed() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");
    // Deliberately no test_mint_group_key here.

    t.cm.test_send_sfu_chat("SN-AAAA", "room-1", "secret", "me", "msg-1")
        .await;

    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "unkeyed room chat must be dropped rather than sent"
    );
}

/// Direct content audio rides QUIC datagrams under `CONTENT_AUDIO_TAG` as a
/// single (unfragmented) frame — one Opus packet always fits a datagram. The
/// tag must be the direct one, not the room tag, or a peer session would never
/// classify the frame.
#[tokio::test]
async fn p2p_content_audio_rides_the_content_audio_tag() {
    use doubleslash_features::channel_frame;

    let mut t = harness::test_cm();
    let mut peer = t.cm.test_add_peer_session("peer-direct");

    t.cm.test_send_content_audio_datagram("peer-direct", vec![0xAA; 80], 1_234)
        .await;

    let frame = peer
        .try_recv()
        .expect("direct content audio must leave on the peer session");
    match frame {
        super::internal::PeerOutbound::Datagram(b) => {
            assert_eq!(
                b[0],
                channel_frame::CONTENT_AUDIO_TAG,
                "direct content audio must ride CONTENT_AUDIO_TAG, not the room tag"
            );
            assert!(b.len() > 1, "frame must carry a body after the channel tag");
            let parsed = crate::content_audio::parse_frame(&b[1..])
                .expect("payload after the tag must be a valid content-audio frame");
            assert_eq!(parsed.pts_us, 1_234);
            assert_eq!(parsed.payload, vec![0xAA; 80]);
        }
        other => panic!("content audio must be a datagram, got {other:?}"),
    }
    assert!(
        peer.try_recv().is_err(),
        "one Opus frame is one datagram; nothing else should have been sent"
    );
}

/// A direct peer that is not connected must not leak content audio onto another
/// peer's session (same isolation rule as direct video).
#[tokio::test]
async fn p2p_content_audio_without_a_session_sends_nothing() {
    let mut t = harness::test_cm();
    let mut peer = t.cm.test_add_peer_session("peer-direct");
    t.cm.test_send_content_audio_datagram("peer-absent", vec![0x11; 40], 500)
        .await;
    assert!(
        peer.try_recv().is_err(),
        "content audio for an absent peer must not leak onto another peer's session"
    );
}

/// Content audio must fail closed exactly as room chat, voice, file and video
/// do. It is the newest room content type and the easiest to forget: the
/// deterministic fallback key is derived from the room id, so a supernode could
/// re-derive it, and emitting under it would hand the relay content it is not
/// trusted with.
#[tokio::test]
async fn unkeyed_room_content_audio_is_dropped_not_sent() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    t.cm.test_send_room_content_audio(vec![0xAA; 80], 1_000)
        .await;

    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "unkeyed room content audio must be dropped rather than sent"
    );
}

/// Content audio joins room voice and video on the relay-datagram-only rule.
/// It exists to be synchronised with video, so a frame delivered late by a
/// reliable retry is worse than one never delivered — it drags the timeline.
#[tokio::test]
async fn content_audio_does_not_fall_back_to_websocket() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    t.cm.test_send_room_content_audio(vec![0xAA; 80], 2_000)
        .await;

    let sent = harness::drain_ws(&mut sn);
    assert!(
        sent.is_empty(),
        "content audio must not be emitted as WebSocket signaling, got {sent:?}"
    );
}

/// A burst of relay grants must spawn exactly one dial.
///
/// `quic_relays` only fills in once a connect *completes*, so it cannot
/// de-dupe concurrent dials: every grant in a join burst saw an empty map and
/// spawned its own. The supernode keeps only the newest connection it accepts
/// and the client only the last one to finish, so the two settle on different
/// connections and room audio is written into a socket the server already
/// dropped — while WebSocket signaling keeps working, making it look like
/// everyone is present but nobody can be heard.
#[tokio::test]
async fn concurrent_relay_grants_spawn_a_single_dial() {
    let mut t = harness::test_cm();

    // Four grants back-to-back, as a room join produces. Nothing is awaited
    // between them, so no spawned dial can resolve and clear its marker.
    for _ in 0..4 {
        t.cm.spawn_relay_client_connect("SN-AAAA".to_owned(), "127.0.0.1".to_owned(), 1, false);
    }

    assert_eq!(
        t.cm.test_relay_connects_in_flight(),
        1,
        "a burst of grants must collapse to one in-flight dial"
    );
}

/// Room voice and video are relay-datagram only. With no QUIC relay session
/// they must drop rather than fall back to the WebSocket: the WS lane cannot
/// carry binary media frames, and silently "succeeding" there would look like
/// working audio that no one receives.
#[tokio::test]
async fn sfu_media_does_not_fall_back_to_websocket() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    t.cm.test_send_room_audio(vec![0xAA; 80]).await;
    t.cm.test_send_room_video(vec![0x5A; 4000], true).await;

    let sent = harness::drain_ws(&mut sn);
    assert!(
        sent.is_empty(),
        "room media must not be emitted as WebSocket signaling, got {sent:?}"
    );
}

/// Video subscriptions carry the whole set, are suppressed when unchanged, and
/// are replayed after a failover.
///
/// The replay is the part worth pinning: the supernode's copy is per-connection,
/// so a sibling that takes the room over defaults to forwarding *every* sender.
/// Without the replay a failover silently undoes the saving and nothing would
/// ever restore it, because the local set has not changed and the suppression
/// below would swallow any re-send.
#[tokio::test]
async fn video_subscriptions_replace_suppress_and_replay() {
    use crate::protocol::MessageType;

    fn subscriptions(sent: &[crate::protocol::SignalingMessage]) -> Vec<Vec<String>> {
        sent.iter()
            .filter(|m| m.msg_type == MessageType::SfuVideoSubscribe)
            .map(|m| {
                m.payload
                    .get("senders")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    // Sorted on the way out, so an unchanged set is recognisable whatever
    // order the UI happened to list its tiles in.
    t.cm.test_set_video_subscriptions(vec!["bob".into(), "alice".into()])
        .await;
    assert_eq!(
        subscriptions(&harness::drain_ws(&mut sn)),
        vec![vec!["alice".to_owned(), "bob".to_owned()]],
        "the first announcement must go out, sorted"
    );

    // Same set, different order and with a duplicate: nothing on the wire.
    t.cm.test_set_video_subscriptions(vec!["bob".into(), "alice".into(), "bob".into()])
        .await;
    assert!(
        subscriptions(&harness::drain_ws(&mut sn)).is_empty(),
        "an unchanged set must not be re-sent"
    );

    // Closing every tile is a real subscription, not an absence of one.
    t.cm.test_set_video_subscriptions(vec![]).await;
    assert_eq!(
        subscriptions(&harness::drain_ws(&mut sn)),
        vec![Vec::<String>::new()],
        "an empty set must be announced — it is what stops the fan-out"
    );

    // Failover: re-sent even though the set is identical, because the node
    // being told is a different one.
    t.cm.test_resend_video_subscriptions().await;
    assert_eq!(
        subscriptions(&harness::drain_ws(&mut sn)),
        vec![Vec::<String>::new()],
        "failover must re-announce to a supernode that has never heard it"
    );
}

/// An unchanged set is only unchanged *within one room*. Each room's supernode
/// starts out forwarding every sender, so "watch nobody" said in the last room
/// must still be said in this one — suppressing it as a repeat leaves the new
/// room's fan-out running at full rate, which on a phone is the downlink the
/// subscription exists to save.
#[tokio::test]
async fn the_same_set_is_announced_again_in_a_new_room() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    let announced = |sent: &[crate::protocol::SignalingMessage]| {
        sent.iter()
            .filter(|m| m.msg_type == crate::protocol::MessageType::SfuVideoSubscribe)
            .filter_map(|m| m.payload.get("room_id").and_then(|v| v.as_str()))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_set_video_subscriptions(vec![]).await;
    assert_eq!(announced(&harness::drain_ws(&mut sn)), vec!["room-1"]);

    t.cm.test_set_room("SN-AAAA", "room-2");
    t.cm.test_set_video_subscriptions(vec![]).await;
    assert_eq!(
        announced(&harness::drain_ws(&mut sn)),
        vec!["room-2"],
        "the new room's supernode has never heard this set"
    );

    t.cm.test_set_video_subscriptions(vec![]).await;
    assert!(
        announced(&harness::drain_ws(&mut sn)).is_empty(),
        "within one room an unchanged set is still suppressed"
    );
}

/// The desktop publishes an empty watch set as soon as the window exists,
/// which is before any voice room. That set has to be remembered and sent
/// once a room exists: until the supernode hears it, it forwards every sender.
#[tokio::test]
async fn a_watch_set_published_before_the_room_is_announced_on_join() {
    use crate::protocol::MessageType;

    fn announced(sent: &[crate::protocol::SignalingMessage]) -> Vec<Vec<String>> {
        sent.iter()
            .filter(|m| m.msg_type == MessageType::SfuVideoSubscribe)
            .map(|m| {
                m.payload
                    .get("senders")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");

    t.cm.test_set_video_subscriptions(vec![]).await;
    assert!(
        announced(&harness::drain_ws(&mut sn)).is_empty(),
        "there is no room yet, so the empty set stays local"
    );

    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_resend_video_subscriptions().await;
    assert_eq!(
        announced(&harness::drain_ws(&mut sn)),
        vec![Vec::<String>::new()],
        "joining voice must announce the empty set the UI already published"
    );

    // A later join of another room hears it too. The first room's supernode
    // already has the set; this one does not.
    t.cm.test_set_room("SN-AAAA", "room-2");
    t.cm.test_resend_video_subscriptions().await;
    assert_eq!(
        announced(&harness::drain_ws(&mut sn)),
        vec![Vec::<String>::new()]
    );
}

/// Before the UI has said anything there is no set to replay, and announcing an
/// empty one would be wrong: the supernode's default is "forward everything",
/// which is exactly right until the first tile decision is made.
#[tokio::test]
async fn a_failover_before_any_subscription_announces_nothing() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    t.cm.test_resend_video_subscriptions().await;
    let sent = harness::drain_ws(&mut sn);
    assert!(
        !sent
            .iter()
            .any(|m| m.msg_type == crate::protocol::MessageType::SfuVideoSubscribe),
        "nothing to replay yet, so nothing may be sent"
    );
}

/// Camera-state announcements pick their lane from the session kind. Both are
/// covered because the direct arm was missing entirely at first: the sender was
/// gated on being in a room, so a 1:1 call announced nothing and the peer's
/// indicator never lit.
#[tokio::test]
async fn video_state_announces_on_whichever_lane_is_live() {
    use crate::protocol::MessageType;

    // Room session: announcement goes to the supernode.
    {
        let mut t = harness::test_cm();
        let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
        t.cm.test_set_room("SN-AAAA", "room-1");
        t.cm.test_send_video_state(true, None).await;
        let sent = harness::drain_ws(&mut sn);
        assert!(
            sent.iter()
                .any(|m| m.msg_type == MessageType::SfuVideoState),
            "room camera state must reach the supernode, got {sent:?}"
        );
    }

    // Direct call: announcement goes to the peer over QUIC.
    {
        let mut t = harness::test_cm();
        let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
        let mut peer = t.cm.test_add_peer_session("peer-direct");
        t.cm.test_send_video_state(true, Some("peer-direct".to_owned()))
            .await;
        assert!(
            peer.try_recv().is_ok(),
            "direct camera state must be sent to the peer"
        );
        assert!(
            harness::drain_ws(&mut sn).is_empty(),
            "a direct announcement must not also go to the supernode"
        );
    }
}

/// The join-time replay. `SfuVideoState` is one message per toggle, so without
/// this a member who joined while we were already streaming would show us as
/// camera-off for the rest of the session.
#[tokio::test]
async fn a_peer_joining_mid_stream_is_told_the_camera_is_on() {
    use crate::protocol::MessageType;

    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_send_video_state(true, None).await;
    let _ = harness::drain_ws(&mut sn); // The original toggle.

    t.cm.test_reannounce_video_state("room-1").await;

    let sent = harness::drain_ws(&mut sn);
    let replay = sent
        .iter()
        .find(|m| m.msg_type == MessageType::SfuVideoState)
        .expect("a join must replay the camera state");
    assert_eq!(
        replay.payload.get("active").and_then(|v| v.as_bool()),
        Some(true)
    );
}

/// How many camera-state announcements reached one supernode session.
fn video_states_sent(
    rx: &mut tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>,
) -> usize {
    harness::drain_ws(rx)
        .iter()
        .filter(|m| m.msg_type == MessageType::SfuVideoState)
        .count()
}

/// A cluster homes one room on several nodes, and `SfuPeerJoined` reaches only
/// the members attached to the node that took the join. Someone joining
/// through a sibling shows up to us only as that sibling's bigger roster, and
/// that has to replay the camera too — or they see us as not streaming.
#[tokio::test]
async fn a_member_joining_through_another_node_is_told_the_camera_is_on() {
    let mut t = harness::test_cm();
    let mut ours = t.cm.test_add_supernode_session("SN-AAAA");
    let _sibling = t.cm.test_add_supernode_session("SN-BBBB");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_send_video_state(true, None).await;
    let _ = harness::drain_ws(&mut ours);

    let bob = crate::identity::Identity::generate().public_id();
    t.cm.test_apply_room_rosters(
        "SN-BBBB",
        "room-1",
        std::slice::from_ref(&bob),
        std::slice::from_ref(&bob),
    )
    .await;
    assert_eq!(
        video_states_sent(&mut ours),
        1,
        "a member new to the room on any node must be told"
    );

    // The same member, unpadded, on another node: not news.
    let bare = bob.trim_end_matches('=').to_owned();
    t.cm.test_apply_room_rosters("SN-AAAA", "room-1", &[], &[bare])
        .await;
    assert_eq!(video_states_sent(&mut ours), 0, "already known to the room");
}

/// Voice and text are separate edges. A member who only read the room and now
/// joins voice gets a replay: a client drops what it knows about cameras when
/// its own voice session ends, and rejoining voice is the only sign we see.
#[tokio::test]
async fn a_text_member_stepping_into_voice_is_told_the_camera_is_on() {
    let mut t = harness::test_cm();
    let mut ours = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_send_video_state(true, None).await;
    let bob = crate::identity::Identity::generate().public_id();

    t.cm.test_apply_room_rosters("SN-BBBB", "room-1", &[], std::slice::from_ref(&bob))
        .await;
    let _ = harness::drain_ws(&mut ours);

    t.cm.test_apply_room_rosters(
        "SN-BBBB",
        "room-1",
        std::slice::from_ref(&bob),
        std::slice::from_ref(&bob),
    )
    .await;
    assert_eq!(video_states_sent(&mut ours), 1);

    // Left voice and came back: told again.
    t.cm.test_apply_room_rosters("SN-BBBB", "room-1", &[], std::slice::from_ref(&bob))
        .await;
    assert_eq!(video_states_sent(&mut ours), 0, "a departure is not news");
    t.cm.test_apply_room_rosters(
        "SN-BBBB",
        "room-1",
        std::slice::from_ref(&bob),
        std::slice::from_ref(&bob),
    )
    .await;
    assert_eq!(video_states_sent(&mut ours), 1);
}

/// A join on our own node arrives as `SfuPeerJoined` and then the node's
/// `SfuMembers`. One replay covers it; the second would be a duplicate signed
/// message fanned to the whole room.
#[tokio::test]
async fn a_join_on_our_own_node_replays_once() {
    let mut t = harness::test_cm();
    let mut ours = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_send_video_state(true, None).await;
    let _ = harness::drain_ws(&mut ours);

    let bob = crate::identity::Identity::generate().public_id();
    t.cm.test_apply_room_peer_joined("SN-AAAA", "room-1", &bob)
        .await;
    t.cm.test_apply_room_rosters(
        "SN-AAAA",
        "room-1",
        std::slice::from_ref(&bob),
        std::slice::from_ref(&bob),
    )
    .await;
    assert_eq!(video_states_sent(&mut ours), 1);
}

/// Our own entry in a roster is never a newcomer.
#[tokio::test]
async fn our_own_roster_entry_replays_nothing() {
    let mut t = harness::test_cm();
    let mut ours = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");
    t.cm.test_send_video_state(true, None).await;
    let _ = harness::drain_ws(&mut ours);

    let me = t.cm.test_public_id();
    t.cm.test_apply_room_rosters(
        "SN-BBBB",
        "room-1",
        std::slice::from_ref(&me),
        std::slice::from_ref(&me),
    )
    .await;
    assert_eq!(video_states_sent(&mut ours), 0);
}

/// Only "on" is replayed, and only for the room we are actually in. A member
/// who never heard from us already assumes camera-off, so announcing it on
/// every join would be a signed message per join conveying nothing.
#[tokio::test]
async fn a_join_replays_nothing_when_the_camera_is_off_or_the_room_differs() {
    let mut t = harness::test_cm();
    let mut sn = t.cm.test_add_supernode_session("SN-AAAA");
    t.cm.test_set_room("SN-AAAA", "room-1");

    // Never streamed.
    t.cm.test_reannounce_video_state("room-1").await;
    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "camera-off must not be replayed on join"
    );

    // Streaming, but the join is in some other room we also subscribe to.
    t.cm.test_send_video_state(true, None).await;
    let _ = harness::drain_ws(&mut sn);
    t.cm.test_reannounce_video_state("room-2").await;
    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "a join in another room must not announce our camera"
    );

    // Turned off again: a later join learns nothing.
    t.cm.test_send_video_state(false, None).await;
    let _ = harness::drain_ws(&mut sn);
    t.cm.test_reannounce_video_state("room-1").await;
    assert!(
        harness::drain_ws(&mut sn).is_empty(),
        "a stopped camera must not be replayed as on"
    );
}

/// Network moves (Wi-Fi to cellular) must not end a voice room.
///
/// The platform's network-change signal redials every supernode WebSocket,
/// and each redial starts with a `WsDisconnected`. Treated as a lost node, it
/// cleared the voice room and closed the QUIC relay voice was flowing over, so
/// nothing was sent again until the user rejoined — even though the relay can
/// follow the device to the new network and the node keeps a member whose
/// WebSocket the same device replaces.
mod network_handover {
    use super::harness;
    use crate::connection_manager::internal::InternalEvent;
    use crate::protocol::MessageType;
    use crate::quic_relay_client::{QuicRelayClient, RelayInboundSinks};
    use crate::quic_tls::make_quic_endpoint;
    use ed25519_dalek::SigningKey;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;

    const NODE: &str = "SN-AAAA";
    const ROOM: &str = "room-1";

    /// A real relay connection to a stand-in node: the client handle, the
    /// node's side of the connection, and both endpoints (kept alive).
    async fn relay_pair() -> (
        Arc<QuicRelayClient>,
        quinn::Connection,
        [quinn::Endpoint; 2],
    ) {
        let server = make_quic_endpoint(&SigningKey::from_bytes(&[71; 32]), 0).unwrap();
        let client = make_quic_endpoint(&SigningKey::from_bytes(&[72; 32]), 0).unwrap();
        let port = server.local_addr().unwrap().port();
        let (signaling, _) = mpsc::channel(1);
        let (voice, _) = mpsc::channel(1);
        let sinks = RelayInboundSinks {
            signaling,
            voice,
            game: None,
            video: None,
            content_audio: None,
        };
        let (relay, connection) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                QuicRelayClient::connect(
                    &client,
                    NODE,
                    "127.0.0.1",
                    port,
                    sinks,
                    false,
                    crate::quic_relay_client::VoiceUplinkHold::new(),
                ),
                async { server.accept().await.unwrap().await.unwrap() }
            )
        })
        .await
        .expect("relay handshake timed out");
        // Let the handshake's trailing packets land, so a later count change
        // means something the test sent.
        tokio::time::sleep(Duration::from_millis(300)).await;
        (Arc::new(relay.unwrap()), connection, [server, client])
    }

    #[tokio::test]
    async fn stale_socket_events_cannot_replace_or_disconnect_current_session() {
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        t.cm.test_set_room(NODE, ROOM);
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            peer_id: NODE.into(),
            generation: 1,
        })
        .await;
        assert_eq!(t.cm.test_current_room(), (NODE.to_owned(), ROOM.to_owned()));
        t.cm.remove_supernode(NODE).await;
        t.cm.handle_internal_event(InternalEvent::WsConnected {
            peer_id: NODE.into(),
            generation: 0,
        })
        .await;
        assert!(
            !std::iter::from_fn(|| t.events.try_recv().ok()).any(|event| matches!(
                event,
                crate::connection_manager::ConnectionEvent::SupernodeConnected(_)
            ))
        );
    }

    #[tokio::test]
    async fn late_relay_completion_closes_only_the_obsolete_connection() {
        let (relay, _remote, _endpoints) = relay_pair().await;
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        t.cm.spawn_relay_client_connect(NODE.into(), "127.0.0.1".into(), 1, false);
        let generation = t.cm.test_dial_generation(NODE);
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            peer_id: NODE.into(),
            generation: 0,
        })
        .await;
        assert_eq!(t.cm.test_relay_connects_in_flight(), 0);
        t.cm.spawn_relay_client_connect(NODE.into(), "127.0.0.1".into(), 1, false);
        let current = t.cm.test_dial_generation(NODE);
        t.cm.handle_internal_event(InternalEvent::RelayClientReady {
            supernode_id: NODE.into(),
            generation,
            client: Some(relay.clone()),
        })
        .await;
        assert!(!relay.is_alive());
        assert!(!t.cm.test_has_relay(NODE));
        assert_eq!(current, t.cm.test_dial_generation(NODE));
    }

    #[tokio::test]
    async fn full_grant_during_guest_dial_opens_full_signaling_on_new_target() {
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        let server = make_quic_endpoint(&SigningKey::from_bytes(&[73; 32]), 0).unwrap();
        t.cm.spawn_relay_client_connect(NODE.into(), "127.0.0.1".into(), 1, true);
        let generation = t.cm.test_dial_generation(NODE);
        t.cm.spawn_relay_client_connect(
            NODE.into(),
            "127.0.0.1".into(),
            server.local_addr().unwrap().port(),
            false,
        );
        assert_eq!(generation, t.cm.test_dial_generation(NODE));
        t.cm.handle_internal_event(InternalEvent::RelayClientReady {
            supernode_id: NODE.into(),
            generation,
            client: None,
        })
        .await;
        assert_ne!(generation, t.cm.test_dial_generation(NODE));
        tokio::time::timeout(Duration::from_secs(5), async {
            let conn = server.accept().await.unwrap().await.unwrap();
            let _streams = conn.accept_bi().await.unwrap();
            while !t.cm.test_has_relay(NODE) {
                t.cm.test_handle_next_internal_event().await;
            }
        })
        .await
        .expect("full relay did not open signaling");
    }

    #[tokio::test]
    async fn a_websocket_drop_during_a_move_keeps_the_room_and_rejoins_on_return() {
        let mut t = harness::test_cm();
        let mut ws = t.cm.test_add_supernode_session(NODE);
        t.cm.test_set_room(NODE, ROOM);

        t.cm.handle_network_changed();
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        assert_eq!(
            t.cm.test_current_room(),
            (NODE.to_owned(), ROOM.to_owned()),
            "the move must not end the voice room"
        );

        harness::drain_ws(&mut ws);
        t.cm.handle_internal_event(InternalEvent::WsConnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        let sent = harness::drain_ws(&mut ws);
        assert!(
            sent.iter().any(|m| m.msg_type == MessageType::SfuJoin
                && m.payload.get("room_id").and_then(|v| v.as_str()) == Some(ROOM)),
            "the node must be asked to confirm the room on return, got {:?}",
            sent.iter().map(|m| &m.msg_type).collect::<Vec<_>>()
        );
    }

    /// The built-in room id is `default` on every cluster. Coming back to the
    /// node the user is still voicing still confirms that room.
    #[tokio::test]
    async fn returning_to_the_same_default_room_still_rejoins() {
        let mut t = harness::test_cm();
        let mut ws = t.cm.test_add_supernode_session(NODE);
        t.cm.test_set_room(NODE, "default");

        t.cm.handle_network_changed();
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        harness::drain_ws(&mut ws);
        t.cm.handle_internal_event(InternalEvent::WsConnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;

        let sent = harness::drain_ws(&mut ws);
        assert_eq!(
            t.cm.test_current_room(),
            (NODE.to_owned(), "default".to_owned())
        );
        assert!(
            sent.iter().any(|m| m.msg_type == MessageType::SfuJoin
                && m.payload.get("room_id").and_then(|v| v.as_str()) == Some("default")),
            "the same public room must be confirmed, got {:?}",
            sent.iter().map(|m| &m.msg_type).collect::<Vec<_>>()
        );
    }

    /// Switching to another cluster's public room while this node redials must
    /// not be undone when it comes back. Both rooms are named `default`.
    #[tokio::test]
    async fn returning_to_one_clusters_default_does_not_pull_voice_off_another() {
        let mut t = harness::test_cm();
        let mut ws_a = t.cm.test_add_supernode_session(NODE);
        let _ws_b = t.cm.test_add_supernode_session("SN-BBBB");
        t.cm.test_set_room(NODE, "default");

        t.cm.handle_network_changed();
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        t.cm.test_set_room("SN-BBBB", "default");

        harness::drain_ws(&mut ws_a);
        t.cm.handle_internal_event(InternalEvent::WsConnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;

        let sent = harness::drain_ws(&mut ws_a);
        assert_eq!(
            t.cm.test_current_room(),
            ("SN-BBBB".to_owned(), "default".to_owned()),
            "voice stays on the room the user joined"
        );
        assert!(
            !sent.iter().any(|m| m.msg_type == MessageType::SfuJoin),
            "must not rejoin the room the user left, got {:?}",
            sent.iter().map(|m| &m.msg_type).collect::<Vec<_>>()
        );
    }

    /// Without a move, a dropped node is still a lost node: the room ends here
    /// and cluster failover takes over, as before.
    #[tokio::test]
    async fn a_websocket_drop_without_a_move_still_ends_the_room() {
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        t.cm.test_set_room(NODE, ROOM);

        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        assert_eq!(t.cm.test_current_room(), (String::new(), String::new()));
    }

    /// A node that does not come back within the window is lost after all.
    #[tokio::test]
    async fn a_node_that_misses_the_window_is_treated_as_lost() {
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        t.cm.test_set_room(NODE, ROOM);
        let (relay, _node_side, _endpoints) = relay_pair().await;
        t.cm.test_install_relay(NODE, relay);

        t.cm.handle_network_changed();
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        assert!(
            t.cm.test_has_relay(NODE),
            "a live relay is kept through the move"
        );

        t.cm.test_expire_network_handover().await;
        assert_eq!(t.cm.test_current_room(), (String::new(), String::new()));
        assert!(
            !t.cm.test_has_relay(NODE),
            "the lost node's relay is dropped"
        );
    }

    /// While the node redials, voice keeps going out over its relay.
    #[tokio::test]
    async fn voice_keeps_flowing_over_the_relay_while_the_node_redials() {
        let mut t = harness::test_cm();
        let _ws = t.cm.test_add_supernode_session(NODE);
        // A connected cluster sibling: the route a WebSocket-only lookup would
        // switch to, although it never admitted us to the room.
        let _sibling = t.cm.test_add_supernode_session("SN-BBBB");
        t.cm.test_set_room(NODE, ROOM);
        t.cm.test_mint_group_key(ROOM);
        let (relay, node_side, _endpoints) = relay_pair().await;
        t.cm.test_install_relay(NODE, relay);

        t.cm.handle_network_changed();
        t.cm.handle_internal_event(InternalEvent::WsDisconnected {
            generation: 0,
            peer_id: NODE.to_owned(),
        })
        .await;
        t.cm.test_send_room_audio(vec![0xAA; 80]).await;

        let datagram = tokio::time::timeout(Duration::from_secs(5), node_side.read_datagram())
            .await
            .expect("no voice reached the node while it redialed")
            .unwrap();
        assert_eq!(
            datagram[1],
            doubleslash_features::channel_frame::ROOM_AUDIO_TAG
        );
    }

    /// A relay that has heard nothing from its node since the move is on a
    /// stranded path, however open quinn thinks it is. One that has heard
    /// from it followed the move and stays.
    #[tokio::test]
    async fn a_relay_is_kept_on_return_only_if_its_node_answered_since_the_move() {
        for answered in [false, true] {
            let mut t = harness::test_cm();
            let _ws = t.cm.test_add_supernode_session(NODE);
            t.cm.test_set_room(NODE, ROOM);
            let (relay, node_side, _endpoints) = relay_pair().await;
            t.cm.test_install_relay(NODE, Arc::clone(&relay));

            t.cm.handle_network_changed();
            t.cm.handle_internal_event(InternalEvent::WsDisconnected {
                generation: 0,
                peer_id: NODE.to_owned(),
            })
            .await;
            if answered {
                let before = relay.datagrams_received();
                node_side
                    .send_datagram(bytes::Bytes::from_static(&[0xFF, 0x00]))
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while relay.datagrams_received() == before {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the node's datagram never arrived");
            }
            t.cm.handle_internal_event(InternalEvent::WsConnected {
                generation: 0,
                peer_id: NODE.to_owned(),
            })
            .await;
            assert_eq!(
                t.cm.test_has_relay(NODE),
                answered,
                "answered={answered}: wrong relay decision on return"
            );
        }
    }
}

/// A trusted supernode with a live (fake) session, for room signaling tests.
fn trusted_supernode(
    t: &mut harness::TestCm,
) -> (
    crate::identity::Identity,
    tokio::sync::mpsc::Receiver<tokio_tungstenite::tungstenite::Message>,
) {
    use crate::identity::Identity;
    use crate::peer_store::PeerRecord;

    let sn_identity = Identity::generate();
    t.store.write().upsert(PeerRecord {
        peer_id: sn_identity.peer_id(),
        identity_pub: sn_identity.public_id(),
        is_supernode: true,
        ..Default::default()
    });
    let rx = t.cm.test_add_supernode_session(&sn_identity.public_id());
    (sn_identity, rx)
}

/// Accepting a private room invite opens the room's text chat only: the token
/// is presented, and its acceptance subscribes to chat rather than joining
/// voice.
#[tokio::test]
async fn text_only_room_invite_subscribes_without_joining_voice() {
    use crate::protocol::{MessageType, SignalingMessage};
    use serde_json::Value;

    let mut t = harness::test_cm();
    let (sn_identity, mut sn) = trusted_supernode(&mut t);
    let sn_id = sn_identity.public_id();

    t.cm.subscribe_room_chat(&sn_id, "room-x", "tok-1").await;
    let sent = harness::drain_ws(&mut sn);
    let kinds: Vec<_> = sent.iter().map(|m| m.msg_type.clone()).collect();
    assert_eq!(kinds, vec![MessageType::SfuRoomInvite], "got {kinds:?}");
    assert_eq!(sent[0].payload["room_id"], "room-x");
    assert_eq!(sent[0].payload["invite_token"], "tok-1");

    let mut result = SignalingMessage::new(MessageType::SfuRoomInviteResult, sn_id.clone());
    result
        .payload
        .insert("room_id".to_owned(), Value::String("room-x".to_owned()));
    result
        .payload
        .insert("accepted".to_owned(), Value::Bool(true));
    harness::sign(&sn_identity, &mut result);
    t.cm.handle_inbound_from_supernode(sn_id.clone(), result)
        .await;

    let kinds: Vec<_> = harness::drain_ws(&mut sn)
        .iter()
        .map(|m| m.msg_type.clone())
        .collect();
    assert!(
        kinds.contains(&MessageType::SfuSubscribe),
        "admission must subscribe to chat, got {kinds:?}"
    );
    assert!(
        !kinds.contains(&MessageType::SfuJoin),
        "a text-only admission must not join voice, got {kinds:?}"
    );
}

/// A room with no credential to present subscribes at once.
#[tokio::test]
async fn text_only_room_without_a_credential_subscribes_at_once() {
    use crate::protocol::MessageType;

    let mut t = harness::test_cm();
    let (sn_identity, mut sn) = trusted_supernode(&mut t);

    t.cm.subscribe_room_chat(&sn_identity.public_id(), "room-y", "")
        .await;
    let kinds: Vec<_> = harness::drain_ws(&mut sn)
        .iter()
        .map(|m| m.msg_type.clone())
        .collect();
    assert!(kinds.contains(&MessageType::SfuSubscribe), "got {kinds:?}");
    assert!(
        !kinds.contains(&MessageType::SfuRoomInvite),
        "got {kinds:?}"
    );
    assert!(!kinds.contains(&MessageType::SfuJoin), "got {kinds:?}");
}
