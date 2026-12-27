use prost::Message;
use protocol::game::{
    PetSyncReq, PetSyncResp, ProfessionChangeReq, ProfessionChangeResp, SkillSlotsSyncReq, SkillSlotsSyncResp, StoryCompleteReq, StoryCompleteResp, WeaponSelectResp,
};
use protocol::message_map::{MessageType, decode_message, encode_message, get_message_id, get_message_size};
use protocol::types::{CommitStatus, PetInfo, PetTarget, SkillSlotInfo};

fn check_wire(id: u32, value: impl Into<MessageType>, wire: &[u8]) {
    let value = value.into();
    assert_eq!(get_message_id(&value), Some(id));
    assert_eq!(get_message_size(&value), wire.len());
    assert_eq!(encode_message(&value), Some((id, wire.to_vec())));
    let decoded = decode_message(id, wire).unwrap();
    assert_eq!(encode_message(&decoded), Some((id, wire.to_vec())));
}

// 内容为零的整行依然占据一个槽位。省略一行不能等效于清空该槽位。
fn empty_slots(tag: u8) -> (Vec<SkillSlotInfo>, Vec<u8>) {
    let slots = (1..=16).rev().map(|slot| SkillSlotInfo { slot, leaf_id: 0 }).collect();
    let wire = (1..=16).rev().flat_map(|slot| [tag, 2, 8, slot]).collect();
    (slots, wire)
}

#[test]
fn full_empty_hotbar_keeps_keys_and_expected_profession() {
    let (slots, mut wire) = empty_slots(10);
    wire.extend([16, 2, 24, 17]);
    check_wire(
        1504,
        SkillSlotsSyncReq {
            slots,
            profession_id: 2,
            character_id: 17,
        },
        &wire,
    );
    let (slots, rows) = empty_slots(42);
    let mut wire = vec![24, 17, 32, 2];
    wire.extend(rows);
    wire.extend([48, 2]);
    check_wire(
        1505,
        SkillSlotsSyncResp {
            character_id: 17,
            profession_id: 2,
            slots,
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        },
        &wire,
    );
}

#[test]
fn pet_targets_keep_independent_fields_and_retire_full_replacement_tags() {
    let req = PetSyncReq {
        character_id: 17,
        targets: vec![
            PetTarget {
                config_id: 9,
                level: Some(2),
                star: None,
            },
            PetTarget {
                config_id: 8,
                level: None,
                star: Some(0),
            },
        ],
        target_active_pet_id: None,
    };
    let wire = [24, 17, 34, 4, 8, 9, 16, 2, 34, 4, 8, 8, 24, 0];
    assert_eq!(PetSyncReq::decode(&wire[..]).unwrap(), req);
    check_wire(1506, req, &wire);
    let direct_zero = PetTarget::decode(&[8, 9, 16, 0][..]).unwrap();
    assert_eq!((direct_zero.level, direct_zero.star), (Some(0), None));
    // 旧全量行和旧跟随不能解码成新提交意图。
    let retired = [10, 6, 8, 9, 16, 2, 24, 1, 16, 9];
    assert_eq!(PetSyncReq::decode(&retired[..]).unwrap(), PetSyncReq::default());
    check_wire(
        1507,
        PetSyncResp {
            character_id: 17,
            pets: vec![PetInfo { config_id: 9, level: 2, star: 1 }, PetInfo { config_id: 8, level: 3, star: 0 }],
            active_pet_id: Some(9),
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        },
        &[24, 17, 34, 6, 8, 9, 16, 2, 24, 1, 34, 4, 8, 8, 16, 3, 40, 9, 48, 2],
    );
}

#[test]
fn follower_only_cancellation_survives_empty_target_and_result_lists() {
    assert_eq!(PetSyncReq::decode(&[24, 17][..]).unwrap().target_active_pet_id, None);
    assert_eq!(PetSyncResp::decode(&[24, 17, 48, 2][..]).unwrap().active_pet_id, None);
    check_wire(
        1506,
        PetSyncReq {
            character_id: 17,
            target_active_pet_id: Some(0),
            ..Default::default()
        },
        &[24, 17, 40, 0],
    );
    check_wire(
        1507,
        PetSyncResp {
            character_id: 17,
            active_pet_id: Some(0),
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        },
        &[24, 17, 40, 0, 48, 2],
    );
}

#[test]
fn profession_preserves_target_and_confirms_all_slots_and_actual_weapon() {
    check_wire(
        1508,
        ProfessionChangeReq {
            profession_id: 11,
            character_id: 17,
            expected_profession_id: 1,
        },
        &[8, 11, 16, 17, 24, 1],
    );
    let (slots, rows) = empty_slots(34);
    let mut wire = vec![24, 11];
    wire.extend(rows);
    wire.extend([40, 17, 48, 0, 56, 2]);
    check_wire(
        1509,
        ProfessionChangeResp {
            profession_id: 11,
            slots,
            character_id: 17,
            current_weapon_id: Some(0),
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        },
        &wire,
    );
    assert_eq!(ProfessionChangeResp::decode(&[24, 11, 40, 17, 56, 2][..]).unwrap().current_weapon_id, None);
}

#[test]
fn story_echoes_independent_64_bit_story_and_character_ids() {
    let story_id = 1_i64 << 32;
    let character_id = story_id + 1;
    check_wire(1512, StoryCompleteReq { story_id, character_id }, &[8, 128, 128, 128, 128, 16, 16, 129, 128, 128, 128, 16]);
    check_wire(
        1513,
        StoryCompleteResp {
            story_id,
            character_id,
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        },
        &[24, 128, 128, 128, 128, 16, 32, 129, 128, 128, 128, 16, 40, 2],
    );
}

#[test]
fn all_write_receipts_keep_commit_evidence_separate_from_the_same_business_code() {
    macro_rules! receipt {
        ($id:literal, $ty:ident, $character_tag:literal, $status_tag:literal) => {{
            check_wire(
                $id,
                $ty {
                    code: 401,
                    commit_status: CommitStatus::Rejected.into(),
                    ..Default::default()
                },
                &[8, 145, 3, $status_tag, 1],
            );
            for (status, raw) in [(CommitStatus::Unknown, 3), (CommitStatus::CommittedNeedsReload, 4)] {
                check_wire(
                    $id,
                    $ty {
                        code: 409,
                        character_id: 17,
                        commit_status: status.into(),
                        ..Default::default()
                    },
                    &[8, 153, 3, $character_tag, 17, $status_tag, raw],
                );
            }
            assert_eq!($ty::decode(&[][..]).unwrap().commit_status, 0);
            let unexpected = $ty::decode(&[$status_tag, 99][..]).unwrap();
            assert_eq!(unexpected.commit_status, 99);
            assert!(CommitStatus::try_from(unexpected.commit_status).is_err());
        }};
    }
    receipt!(1505, SkillSlotsSyncResp, 24, 48);
    receipt!(1507, PetSyncResp, 24, 48);
    receipt!(1509, ProfessionChangeResp, 40, 56);
    receipt!(1513, StoryCompleteResp, 32, 40);
    receipt!(1517, WeaponSelectResp, 24, 48);
}
