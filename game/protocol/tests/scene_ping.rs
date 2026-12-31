use protocol::message_map::{MessageType, decode_message, encode_message};

#[test]
fn scene_ping_ids_and_empty_payloads_roundtrip_without_battle_frame_changes() {
    for (message, expected) in [
        (protocol::gateway_client::GatewayPingReq {}.into(), 4),
        (protocol::gateway_client::GatewayPingResp {}.into(), 5),
        (protocol::town::TownPingReq {}.into(), 30006),
        (protocol::town::TownPingResp {}.into(), 30007),
    ] {
        let (id, payload) = encode_message(&message).unwrap();
        assert_eq!(id, expected);
        assert!(payload.is_empty());
        let decoded = decode_message(id, &payload).unwrap();
        assert!(!matches!(decoded, MessageType::None));
        assert_eq!(encode_message(&decoded).unwrap(), (id, payload));
    }
}
