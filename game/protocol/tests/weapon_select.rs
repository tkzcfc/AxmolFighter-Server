use prost::Message;
use protocol::game::{WeaponSelectReq, WeaponSelectResp};
use protocol::message_map::{MessageType, decode_message, encode_message, get_message_id};
use protocol::types::{BattlePlayerSpec, CharacterInfo, CommitStatus, TownAppearance};

#[test]
fn missing_weapon_is_distinct_from_explicit_default() {
    macro_rules! check_presence {
        ($ty:ident, $wire:expr) => {{
            assert_eq!($ty::decode(&[][..]).unwrap().current_weapon_id, None);
            let explicit = $ty {
                current_weapon_id: Some(0),
                ..Default::default()
            };
            assert_eq!(explicit.encode_to_vec(), $wire);
            assert_eq!($ty::decode(&$wire[..]).unwrap(), explicit);
        }};
    }
    check_presence!(CharacterInfo, [0xa0, 0x01, 0]);
    check_presence!(TownAppearance, [0x40, 0]);
    check_presence!(BattlePlayerSpec, [0x68, 0]);
    check_presence!(WeaponSelectReq, [0x18, 0]);
    check_presence!(WeaponSelectResp, [0x28, 0]);
}

#[test]
fn weapon_routes_preserve_identity_and_retire_old_ids() {
    let request = WeaponSelectReq {
        character_id: 17,
        profession_id: 2,
        current_weapon_id: Some(9),
    };
    let response = WeaponSelectResp {
        code: 0,
        message: String::new(),
        character_id: request.character_id,
        profession_id: request.profession_id,
        current_weapon_id: request.current_weapon_id,
        commit_status: CommitStatus::Confirmed as i32,
    };
    for (id, message, wire) in [
        (1516, MessageType::from(request), &[8, 17, 16, 2, 24, 9][..]),
        (1517, MessageType::from(response), &[24, 17, 32, 2, 40, 9, 48, 2][..]),
    ] {
        assert_eq!(get_message_id(&message), Some(id));
        assert_eq!(encode_message(&message), Some((id, wire.to_vec())));
        let decoded = decode_message(id, wire).unwrap();
        assert_eq!(encode_message(&decoded), Some((id, wire.to_vec())));
    }
    for id in [1502, 1503, 1510, 1511, 1514, 1515] {
        assert!(decode_message(id, &[]).is_err());
    }
    for id in [1504, 1505, 1508, 1509] {
        assert!(decode_message(id, &[]).is_ok());
    }
}
