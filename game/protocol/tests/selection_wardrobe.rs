use prost::Message;
use protocol::game::{BattleRejoinInfo, FashionWearReq, FashionWearResp, ReadSelectedCharacterReq, ReadSelectedCharacterResp, SelectCharacterReq, SelectCharacterResp};
use protocol::message_map::{MessageType, decode_message, encode_message, get_message_id, get_message_size};
use protocol::types::{CharacterInfo, CharacterSnapshot, CommitStatus, FashionChoice, FashionOutfit, FrozenDuelSeat, InventoryInfo, SelectionResult, Wardrobe};

fn check_route(id: u32, message: impl Into<MessageType>, wire: &[u8]) {
    let message = message.into();
    assert_eq!(get_message_id(&message), Some(id));
    assert_eq!(get_message_size(&message), wire.len());
    let encoded = encode_message(&message).unwrap();
    assert_eq!(encoded, (id, wire.to_vec()));
    let decoded = decode_message(id, wire).unwrap();
    assert_eq!(encode_message(&decoded), Some(encoded));
}

#[test]
fn select_and_read_route_the_same_owned_snapshot_under_distinct_tags() {
    let snapshot = CharacterSnapshot {
        player_id: 7,
        character: Some(CharacterInfo {
            character_id: 9,
            active_pet_id: Some(0),
            current_weapon_id: Some(0),
            ..Default::default()
        }),
        inventory: Some(InventoryInfo::default()),
    };
    check_route(1204, SelectCharacterReq { character_id: 9 }, &[8, 9]);
    check_route(1206, ReadSelectedCharacterReq { character_id: 9 }, &[8, 9]);
    let select = SelectCharacterResp {
        snapshot: Some(snapshot.clone()),
        result: SelectionResult::Enter as i32,
        ..Default::default()
    };
    check_route(1205, select, &[0x3a, 13, 8, 7, 18, 7, 8, 9, 0x78, 0, 0xa0, 1, 0, 26, 0, 0x40, 1]);
    let read = ReadSelectedCharacterResp {
        snapshot: Some(snapshot),
        ..Default::default()
    };
    check_route(1207, read, &[0x1a, 13, 8, 7, 18, 7, 8, 9, 0x78, 0, 0xa0, 1, 0, 26, 0]);
    assert!(CharacterInfo::decode(&[][..]).unwrap().active_pet_id.is_none());
    assert!(CharacterSnapshot::decode(&[][..]).unwrap().inventory.is_none());
    assert!(ReadSelectedCharacterResp::decode(&[][..]).unwrap().snapshot.is_none());
}

#[test]
fn rejoin_keeps_slot_zero_and_default_weapon_distinct_from_absence() {
    let grant = BattleRejoinInfo {
        battle_id: 7,
        room_id: 4,
        class_ids: vec![2, 1],
        seat: Some(FrozenDuelSeat {
            player_id: 11,
            character_id: 13,
            slot: Some(0),
            class_id: 2,
            profession_id: 5,
            current_weapon_id: Some(0),
            ..Default::default()
        }),
    };
    let wire = [8, 7, 16, 4, 26, 2, 2, 1, 34, 12, 8, 11, 16, 13, 24, 0, 32, 2, 40, 5, 48, 0];
    assert_eq!(grant.encode_to_vec(), wire);
    assert_eq!(BattleRejoinInfo::decode(&wire[..]).unwrap(), grant);
    let empty = FrozenDuelSeat::decode(&[][..]).unwrap();
    assert_eq!((empty.slot, empty.current_weapon_id), (None, None));
    assert!(BattleRejoinInfo::decode(&wire[..8]).unwrap().seat.is_none());
}

#[test]
fn empty_outfit_and_confirmed_empty_wardrobe_are_explicit_messages() {
    let request = FashionWearReq {
        character_id: 9,
        outfit: Some(FashionOutfit::default()),
    };
    check_route(1500, request, &[0x10, 9, 0x1a, 0]);
    let response = FashionWearResp {
        character_id: 9,
        wardrobe: Some(Wardrobe::default()),
        commit_status: CommitStatus::Confirmed as i32,
        ..Default::default()
    };
    check_route(1501, response, &[0x18, 9, 0x22, 0, 0x28, 2]);
    assert!(FashionWearReq::decode(&[0x10, 9][..]).unwrap().outfit.is_none());
    assert!(FashionWearResp::decode(&[0x18, 9, 0x28, 2][..]).unwrap().wardrobe.is_none());
}

#[test]
fn contradictory_choices_remain_visible_to_the_validator_in_both_wire_orders() {
    for bytes in [[8, 2, 16, 0, 24, 7], [8, 2, 24, 7, 16, 0]] {
        let choice = FashionChoice::decode(&bytes[..]).unwrap();
        assert_eq!((choice.position, choice.instance_id, choice.config_id), (2, Some(0), Some(7)));
    }
    let missing = FashionChoice::decode(&[8, 2][..]).unwrap();
    assert_eq!((missing.instance_id, missing.config_id), (None, None));
}

#[test]
fn retired_fields_cannot_publish_a_snapshot_or_request_an_undress() {
    let old_select = SelectCharacterResp::decode(&[0x1a, 2, 8, 9, 0x22, 0][..]).unwrap();
    assert!(old_select.snapshot.is_none());
    assert_eq!(old_select.result, SelectionResult::Unspecified as i32);
    let old_details = CharacterInfo::decode(&[0x4a, 2, 8, 7, 0x52, 2, 8, 9][..]).unwrap();
    assert_eq!(old_details, CharacterInfo::default());
    let old_outfit = FashionWearReq::decode(&[0x0a, 2, 8, 7][..]).unwrap();
    assert!(old_outfit.outfit.is_none());
    for id in [1502, 1503, 1510, 1511, 1514, 1515] {
        assert!(decode_message(id, &[]).is_err());
    }
}

#[test]
fn failures_keep_their_business_code_and_unknown_status_numbers() {
    for (value, result) in [(3, SelectionResult::Rejected), (4, SelectionResult::ResyncRequired)] {
        let response = SelectCharacterResp::decode(&[8, 0x99, 3, 0x40, value][..]).unwrap();
        assert_eq!((response.code, response.result), (409, result as i32));
        assert!(response.snapshot.is_none() && response.rejoin.is_none() && response.party.is_none());
    }
    let selection = SelectCharacterResp::decode(&[0x40, 99][..]).unwrap();
    assert_eq!(selection.result, 99);
    assert!(SelectionResult::try_from(selection.result).is_err());
    let wear = FashionWearResp::decode(&[8, 0x91, 3, 0x28, 99][..]).unwrap();
    assert_eq!((wear.code, wear.commit_status), (401, 99));
    assert!(CommitStatus::try_from(wear.commit_status).is_err());
}
