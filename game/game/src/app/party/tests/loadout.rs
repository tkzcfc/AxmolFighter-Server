use super::*;
use crate::account::SelectionRef;
use crate::app::battle_spec::battle_player_spec;
use crate::tables::ProfessionId;
use protocol::types::{CharacterSnapshot, InventoryInfo};

fn advance(shared: &GameShared, sid: u32) -> SelectionRef {
    let id = shared.account.ready_selection_ref_for_session(sid).unwrap();
    let original = shared.account.character_for_session(sid).unwrap();
    let slots = shared.tables.default_hotbar_full(ProfessionId(12)).unwrap();
    assert!(
        shared
            .account
            .selections
            .lock()
            .unwrap()
            .confirm(id, &original, |next| {
                next.character.profession_id = 12;
                next.character.current_weapon_id = Some(3001);
                next.character.skill_slots = slots;
            })
    );
    id
}

#[tokio::test]
async fn profession_uses_latest_party_revision_and_one_push_per_member_before_room_setup() {
    let (shared, original, presence) = join_fixture();
    let member = join_delegate(&shared, 200, 8);
    let party_id = Some(original.party_id);
    let handed_off = shared
        .transfer_party_captain(7, &original, 100, 200, &presence)
        .unwrap();
    let id = advance(&shared, 8);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    assert!(member.project_party_profession(id, party_id));
    let confirmed = shared.domain.party.party_for_player(200).unwrap();
    assert_eq!(confirmed.revision, handed_off.revision + 1);
    assert_eq!(confirmed.leader_player_id, 200);
    assert_eq!(confirmed.members[0], original.members[0]);
    assert_eq!(confirmed.members[1].profession_id, 12);
    for session in [7, 8] {
        let (frame, MessageType::GamePartyStatePush(push), serial, None) =
            transport_message(&receiver.try_recv().unwrap())
        else {
            panic!("expected party state push");
        };
        assert_eq!((frame.session_id, frame.msg_id, serial), (session, 1421, 0));
        assert_eq!(
            (push.party_id, push.revision, push.leader_player_id),
            (confirmed.party_id, confirmed.revision, 200)
        );
        assert_eq!(push.members, confirmed.member_info());
    }
    assert!(member.project_party_profession(id, party_id));
    assert!(receiver.try_recv().is_err());
    assert_eq!(
        shared.domain.party.party_for_player(200).unwrap(),
        confirmed
    );
    let character = shared.account.character_for_session(8).unwrap();
    let spec = battle_player_spec(&shared.tables, 8, 200, &character, 1, 2).unwrap();
    assert_eq!(
        (
            spec.character_id,
            spec.profession_id,
            spec.class_id,
            spec.current_weapon_id
        ),
        (
            id.character_id,
            confirmed.members[1].profession_id,
            1,
            Some(3001)
        )
    );
    assert_eq!(
        spec.hotbar,
        shared.tables.default_hotbar(ProfessionId(12)).unwrap()
    );
    assert_eq!(
        spec.appearance.unwrap(),
        member.build_town_appearance().unwrap()
    );
}

#[tokio::test]
async fn late_profession_does_not_touch_a_new_party_reselected_character_or_new_session() {
    let (shared, original, presence) = join_fixture();
    let member = join_delegate(&shared, 200, 8);
    let id = advance(&shared, 8);
    let old = Some(original.party_id);
    shared.remove_party_member(200).unwrap();
    assert!(member.project_party_profession(id, old));
    assert!(shared.domain.party.party_for_player(200).is_none());
    let latest = shared.account.character_for_session(8).unwrap();
    let new = shared
        .create_party(
            "New".into(),
            party_member(200, &latest.character),
            &presence,
        )
        .unwrap();
    assert_ne!(original.party_id, new.party_id);
    assert_eq!(new.members[0].profession_id, 12);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    // 模拟队员再次转职，先前队伍的通知不能替新队发布这次结果。
    assert!(
        shared
            .account
            .selections
            .lock()
            .unwrap()
            .confirm(id, &latest, |next| next.character.profession_id = 1)
    );
    assert!(member.project_party_profession(id, old));
    assert_eq!(shared.domain.party.party_for_player(200).unwrap(), new);
    shared
        .account
        .seed_selection_for_test(200, 8, (*latest).clone());
    assert!(!member.project_party_profession(id, Some(new.party_id)));
    let current = shared.account.ready_selection_ref_for_session(8).unwrap();
    member.revoke_identity();
    assert!(!member.project_party_profession(current, Some(new.party_id)));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn reselect_after_disconnect_publishes_profession_and_presence_in_one_revision() {
    let (shared, original, _) = join_fixture();
    let mut character = shared
        .account
        .character_for_session(7)
        .unwrap()
        .character
        .clone();
    shared.on_session_offline(7);
    let offline = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(offline.revision, original.revision + 1);
    assert!(!offline.members[0].online);
    shared.bind_account(11, 100).await;
    let player = join_delegate(&shared, 100, 11);
    character.profession_id = 12;
    character.skill_slots = shared.tables.default_hotbar_full(ProfessionId(12)).unwrap();
    let response = player.finish_select_character(
        100,
        character.character_id,
        None,
        CharacterSnapshot {
            player_id: 100,
            character: Some(character),
            inventory: Some(InventoryInfo::default()),
            prologue: Some(crate::player::character::prologue::PrologueMark::NotApplicable.into()),
            profession_skill_authorization: Some(Default::default()),
        },
        None,
    );
    assert_eq!(response.code, 0);
    let current = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(response.party, Some(current.to_info()));
    assert_eq!(current.revision, offline.revision + 1);
    assert_eq!(current.leader_player_id, 200);
    assert_eq!(current.members[0].profession_id, 12);
    assert!(current.members[0].online);
    assert!(
        !shared
            .domain
            .party
            .party_has_offline_member(current.party_id)
    );
}
