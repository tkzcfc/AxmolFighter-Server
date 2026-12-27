use prost::Message;
use protocol::game::{CreateCharacterReq, CreateCharacterResp, FetchCharacterListReq, FetchCharacterListResp, LoginReq, LoginResp, RegisterReq, RegisterResp};
use protocol::message_map::{MessageType, decode_message, encode_message, get_message_id};
use protocol::types::{AccountInfo, CharacterRoster, CharacterSummary, CommitStatus, LoginResult, ServerConfig};

fn check_route(id: u32, message: impl Into<MessageType>, wire: &[u8]) {
    let message = message.into();
    assert_eq!(get_message_id(&message), Some(id));
    assert_eq!(encode_message(&message), Some((id, wire.to_vec())));
    let decoded = decode_message(id, wire).unwrap();
    assert_eq!(encode_message(&decoded), Some((id, wire.to_vec())));
}

#[test]
fn account_and_roster_routes_keep_their_ids_and_use_new_reply_fields() {
    check_route(1000, LoginReq::default(), &[]);
    check_route(1002, RegisterReq::default(), &[]);
    check_route(1200, CreateCharacterReq::default(), &[]);
    check_route(1202, FetchCharacterListReq::default(), &[]);
    let login = LoginResp {
        server_config: Some(ServerConfig { max_character_count: 3 }),
        account_info: Some(AccountInfo {
            player_id: 7,
            ..Default::default()
        }),
        result: LoginResult::Authenticated as i32,
        ..Default::default()
    };
    check_route(1001, login, &[0x2a, 2, 8, 3, 0x32, 2, 8, 7, 0x38, 1]);
    let registered = RegisterResp {
        player_id: 7,
        commit_status: CommitStatus::Confirmed as i32,
        ..Default::default()
    };
    check_route(1003, registered, &[0x18, 7, 0x20, 2]);
    let created = CreateCharacterResp {
        summary: Some(CharacterSummary {
            character_id: 9,
            current_weapon_id: Some(0),
            ..Default::default()
        }),
        player_id: 7,
        commit_status: CommitStatus::Confirmed as i32,
        ..Default::default()
    };
    check_route(1201, created, &[0x22, 4, 8, 9, 0x48, 0, 0x28, 7, 0x30, 2]);
    let empty = FetchCharacterListResp {
        roster: Some(CharacterRoster { player_id: 7, characters: vec![] }),
        ..Default::default()
    };
    check_route(1203, empty, &[0x22, 2, 8, 7]);
}

#[test]
fn retired_fields_cannot_supply_identity_or_preview_data() {
    let old_login = LoginResp::decode(&[0x18, 7, 0x22, 1, b'x'][..]).unwrap();
    assert!(old_login.account_info.is_none());
    assert_eq!(old_login.result, LoginResult::Unspecified as i32);
    let old_character = &[0x1a, 2, 8, 9][..];
    assert!(CreateCharacterResp::decode(old_character).unwrap().summary.is_none());
    assert!(FetchCharacterListResp::decode(old_character).unwrap().roster.is_none());
}

#[test]
fn roster_presence_and_default_weapon_survive_round_trip() {
    assert!(FetchCharacterListResp::decode(&[][..]).unwrap().roster.is_none());
    let empty = FetchCharacterListResp::decode(&[0x22, 2, 8, 7][..]).unwrap().roster.unwrap();
    assert_eq!(empty.player_id, 7);
    assert!(empty.characters.is_empty());
    let roster = CharacterRoster {
        player_id: 7,
        characters: [None, Some(0), Some(41)]
            .into_iter()
            .enumerate()
            .map(|(i, weapon)| CharacterSummary {
                character_id: 9 + i as i64,
                current_weapon_id: weapon,
                ..Default::default()
            })
            .collect(),
    };
    assert_eq!(CharacterRoster::decode(roster.encode_to_vec().as_slice()).unwrap(), roster);
}

#[test]
fn unknown_enum_numbers_remain_distinct_from_unspecified_and_success() {
    let login = LoginResp::decode(&[0x38, 99][..]).unwrap();
    assert_eq!(login.result, 99);
    assert!(LoginResult::try_from(login.result).is_err());
    let registration = RegisterResp::decode(&[0x20, 99][..]).unwrap();
    let creation = CreateCharacterResp::decode(&[0x30, 99][..]).unwrap();
    for status in [registration.commit_status, creation.commit_status] {
        assert_eq!(status, 99);
        assert!(CommitStatus::try_from(status).is_err());
    }
    assert_eq!(RegisterResp::default().commit_status, CommitStatus::Unspecified as i32);
    assert_eq!(CreateCharacterResp::default().commit_status, CommitStatus::Unspecified as i32);
}
