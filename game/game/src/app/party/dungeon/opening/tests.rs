use std::time::{Duration, Instant};

use backend_framework::codec::try_extract_frame;
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME};
use backend_framework::session::BackendSession;
use bytes::BytesMut;
use protocol::gateway_internal::{BindServiceResp, UnbindServiceResp};
use protocol::message_map::{MessageType, decode_message};
use protocol::types::CharacterInfo;
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::app::party::{mapping::party_member, tests::reply};
use crate::domain::party::PartyDungeonMemberReturn;
use crate::domain::phase_one_evidence::ReleaseVersion;
use crate::player::character::prologue::{PrologueMark, ProloguePresetId};
use crate::tables::{ProfessionId, tests::repository_profession_tables};

mod entry;

fn fixture() -> (PlayerSessionDelegate, PartySnapshot) {
    let shared = GameShared::new(
        PgPoolOptions::new().connect_lazy("postgres://test:test@127.0.0.1/test").unwrap(),
        Arc::new(repository_profession_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    solo(shared)
}

fn original_hero(tables: &crate::tables::GameTables) -> CharacterInfo {
    CharacterInfo {
        character_id: 71, name: "Original".into(), class_id: 1, profession_id: 1, level: 100, exp: 40,
        active_pet_id: Some(0), current_weapon_id: Some(0),
        skill_slots: tables.default_hotbar_full(ProfessionId(1)).unwrap(),
        ..Default::default()
    }
}

fn solo(shared: Arc<GameShared>) -> (PlayerSessionDelegate, PartySnapshot) {
    let (identity, owner) = ConnectionIdentity::issue_owned(7);
    let delegate = PlayerSessionDelegate::new(7, shared.clone(), identity);
    delegate.bind_fixture_identity(owner);
    *delegate.account_id.lock().unwrap() = Some(100);
    let hero = original_hero(&shared.tables);
    shared.account.account_sessions.lock().unwrap().insert(100, 7);
    shared.domain.town.bind_town_session(7, 3);
    shared.account.seed_selection_for_test(100, 7, SelectedCharacter::for_test(hero.clone()));
    let party = shared.domain.party.party_authority.lock().unwrap()
        .create("Solo".into(), party_member(100, &hero)).unwrap();
    (delegate, party)
}

fn mark_pending(shared: &GameShared, player: i64, sid: u32) {
    let mut next = (*shared.account.character_for_session(sid).unwrap()).clone();
    next.prologue = PrologueMark::Pending { preset_id: ProloguePresetId::new(73).unwrap() };
    shared.account.seed_selection_for_test(player, sid, next);
}

fn request(copy_id: i32, room_id: i32) -> PartyEnterDungeonReq {
    PartyEnterDungeonReq { copy_id, room_id, mainline_departure: None }
}

fn departure(party: &PartySnapshot, copy_id: i32, room_id: i32) -> PartyEnterDungeonReq {
    PartyEnterDungeonReq {
        copy_id, room_id,
        mainline_departure: Some(protocol::game::PartyMainlineDeparture {
            party_id: party.party_id,
            party_revision: party.revision,
            character_id: party.members[0].character_id,
        }),
    }
}

#[tokio::test]
async fn configured_solo_stops_before_town_or_reservation_but_other_routes_remain_ordinary() {
    let (delegate, party) = fixture();
    let shared = &delegate.shared;
    shared.pool.close().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let mut permit = Some(shared.account.account_gate.acquire(100).await);
    for req in [request(101, 2010101), request(102, 2010201), departure(&party, 101, 2010101)] {
        let response = tokio::select! {
            result = delegate.handle_party_enter_dungeon(req, &mut permit) => result,
            _ = rx.recv() => panic!("unexpected transport before admission"),
        };
        assert_eq!((response.code, response.message.as_str()), (503, UNAVAILABLE));
        assert!(rx.is_empty());
        assert_eq!(shared.domain.party.inspect_party(party.party_id).as_ref(), Some(&party));
    }
    assert_eq!(ordinary_entry(&delegate, &party, &request(103, 2010301)), Ok(()));
    let mut member = (*shared.account.character_for_session(7).unwrap()).clone();
    member.character.character_id = 72;
    member.character.name = "Second".into();
    shared.account.account_sessions.lock().unwrap().insert(200, 8);
    shared.account.seed_selection_for_test(200, 8, member.clone());
    let pair = {
        let mut parties = shared.domain.party.party_authority.lock().unwrap();
        let now = Instant::now();
        parties.invite(100, 200, now).unwrap();
        parties.respond(200, 100, party.party_id, true, party_member(200, &member.character), now)
            .unwrap().unwrap();
        parties.party_for(100).unwrap()
    };
    let configured = request(102, 2010201);
    assert_eq!(ordinary_entry(&delegate, &pair, &configured), Ok(()));
    mark_pending(shared, 200, 8);
    assert_eq!(ordinary_entry(&delegate, &pair, &configured), Err((409, PENDING)));
}

fn original_member() -> PartyDungeonMemberReturn {
    PartyDungeonMemberReturn {
        player_id: 100, session_id: 7, town_instance_id: 3, enter_id: 1, return_enter_id: 2,
        standing_return: None, scene: Default::default(), movement: Default::default(),
    }
}

fn reserve(shared: &GameShared, party: &PartySnapshot) -> PartySnapshot {
    shared.domain.party.party_authority.lock().unwrap()
        .set_in_dungeon(party.party_id, 100, true).unwrap()
}

#[tokio::test]
async fn isolated_pre_create_requires_original_route_selection_and_authority() {
    let (delegate, party) = fixture();
    let shared = &delegate.shared;
    let _guard = shared.account.try_begin_transition(&[7]).unwrap();
    let req = request(102, 2010201);
    let capture = || PersonalOpening::capture(&delegate, &party, &req).unwrap().unwrap();
    let [no_route, no_authority, stale] = std::array::from_fn(|_| capture());
    let reservation = reserve(shared, &party);
    let presence = PartyPresence { participants: vec![(100, 7)], town_instance_id: 3 };
    let run = PartyDungeonRecord {
        reservation_id: reservation.reservation_id.unwrap(), battle_id: 51, battle_instance_id: 4,
        party_dungeon_id: 99, copy_id: req.copy_id, room_id: req.room_id,
        members: vec![original_member()],
    };
    let inputs = RuntimeInputs {
        release: ReleaseVersion { fingerprint: [1; 32], version: 1u64.try_into().unwrap() },
        digest: [2; 32],
    };
    assert!(shared.enroll_party_dungeon(shared.domain.battle.battle_enrollment_epoch(), run.clone()));
    let spec = battle_player_spec(&shared.tables, 7, 100, &no_route.selected, 0, 2).unwrap();
    assert_eq!(no_route.admit(&delegate, &reservation, &presence, &run, &spec, inputs, None).await.unwrap_err(),
        AdmissionDenial::LocalOwnershipChanged);
    assert!(shared.try_mark_party_battle_route_attempt(&run, 7));
    assert_eq!(no_authority.admit(&delegate, &reservation, &presence, &run, &spec, inputs, None).await.unwrap_err(),
        AdmissionDenial::NoIsolatedAuthority);
    shared.account.seed_selection_for_test(100, 7, (*stale.selected).clone());
    assert_eq!(stale.admit(&delegate, &reservation, &presence, &run, &spec, inputs, None).await.unwrap_err(),
        AdmissionDenial::LocalOwnershipChanged);
}

#[tokio::test]
async fn pending_after_preselection_only_unbinds_original_route_without_create_or_cancel() {
    let (delegate, party) = fixture();
    let shared = &delegate.shared;
    let _guard = shared.account.try_begin_transition(&[7]).unwrap();
    let mut permit = Some(shared.account.account_gate.acquire(100).await);
    let selected = shared.account.character_for_session(7).unwrap();
    let spec = battle_player_spec(&shared.tables, 7, 100, &selected, 0, 2).unwrap();
    let reservation = reserve(shared, &party);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let entry = delegate.start_party_dungeon(
        request(103, 2010301), reservation, vec![original_member()], vec![spec], 51, 99,
        Duration::from_secs(10), &mut permit,
    );
    tokio::pin!(entry);
    let mut binds = Vec::new();
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let data = tokio::select! {
                biased;
                data = rx.recv() => data.unwrap(),
                result = &mut entry => break result,
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref())).unwrap().unwrap();
            let response: MessageType = match decode_message(frame.msg_id as u32, &frame.payload).unwrap() {
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!((req.session_id, req.service_id, req.target_instance_id), (7, SERVICE_ID_BATTLE, -1));
                    binds.push(true);
                    mark_pending(shared, 100, 7);
                    BindServiceResp { session_id: 7, service_id: SERVICE_ID_BATTLE, instance_id: 4, ..Default::default() }.into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!((req.session_id, req.service_id), (7, SERVICE_ID_BATTLE));
                    binds.push(false);
                    UnbindServiceResp { session_id: 7, service_id: SERVICE_ID_BATTLE, ..Default::default() }.into()
                }
                MessageType::GamePartyStatePush(_) => continue,
                _ => panic!("unexpected transport for unsent Create"),
            };
            reply(&shared.session, frame.serial, response, None);
        }
    }).await.unwrap();
    assert_eq!((response.code, response.message.as_str()), (409, PENDING));
    assert_eq!(binds, [true, false]);
    while let Ok(data) = rx.try_recv() {
        let frame = try_extract_frame(&mut BytesMut::from(data.as_ref())).unwrap().unwrap();
        assert!(matches!(decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
            MessageType::GamePartyStatePush(_)));
    }
    assert!(shared.domain.party.party_dungeon(51).is_none());
    assert_eq!(shared.domain.party.lock_route_attempts().instance_for(51, 7), None);
    assert!(!shared.domain.party.inspect_party(party.party_id).unwrap().in_dungeon());
    assert_eq!(shared.domain.town.town_instance_for_session(7), Some(3));
}
